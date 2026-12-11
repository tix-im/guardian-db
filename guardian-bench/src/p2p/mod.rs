//! Replication benchmarks over several nodes.
//!
//! One scenario implementation ([`scenario`]) drives a set of peers through a small
//! request/response protocol ([`protocol`]). `p2p local` runs the peers in this process;
//! `p2p drive` reaches peers started with `p2p serve`, normally on other machines, over
//! their TCP control sockets. The control network carries no benchmark data, so it can be
//! separate from the (shaped, partitioned) network under test.

pub mod clock;
pub mod link;
pub mod peer;
pub mod protocol;
pub mod scenario;
pub mod serve;

use crate::cli::parse_duration;
use crate::common::node::{BenchNode, NodeOptions};
use crate::common::{knobs, rt};
use crate::{Context, Outcome, Result};
use clap::{Args, Subcommand, ValueEnum};
use link::Link;
use peer::Peer;
use protocol::{Detect, StoreKind};
use scenario::{Plan, Scenario, Topology};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Subcommand)]
pub enum P2pCommand {
    /// Run every node in this process, connected over loopback.
    Local(LocalArgs),
    /// Run one node and let a driver control it.
    Serve(serve::ServeArgs),
    /// Run a scenario on peers started with `p2p serve`.
    Drive(DriveArgs),
}

/// Options shared by `local` and `drive`.
#[derive(Debug, Args)]
pub struct ScenarioArgs {
    #[arg(long, value_enum)]
    pub store: StoreKind,
    /// propagation: rate-limited writes, latency of each to every reader. convergence: a
    /// burst at full speed, time until everyone has it. late-join: time for a new node to
    /// catch up. partition: write on every node while separated, time to converge once
    /// healed.
    #[arg(long, value_enum)]
    pub scenario: Scenario,
    /// Entries written. For `partition`, an upper limit per node [default: per profile].
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..=1_000_000))]
    pub count: Option<u64>,
    /// Size of each value, including a 32-byte header (64 in documents).
    #[arg(long, value_name = "N", default_value_t = 256, value_parser = clap::value_parser!(u64).range(64..=16_777_216))]
    pub value_bytes: u64,
    /// Writes per second for `propagation`, and per node for `partition` [default: 20].
    #[arg(long, value_name = "R", value_parser = clap::value_parser!(f64))]
    pub rate: Option<f64>,
    /// Limit for each wait: readiness, full replication, convergence [default: 120s; 60s
    /// with smoke].
    #[arg(long, value_name = "DUR", value_parser = parse_duration)]
    pub timeout: Option<Duration>,
}

#[derive(Debug, Args)]
pub struct LocalArgs {
    #[command(flatten)]
    pub scenario: ScenarioArgs,
    /// Number of nodes.
    #[arg(long, value_name = "N", default_value_t = 2, value_parser = clap::value_parser!(u32).range(2..=64))]
    pub nodes: u32,
    /// Who is connected to whom. Node 0 writes; it is the hub of a star and the head of
    /// a chain.
    #[arg(long, value_enum, default_value_t = Topology::Mesh)]
    pub topology: Topology,
}

#[derive(Debug, Args)]
pub struct DriveArgs {
    #[command(flatten)]
    pub scenario: ScenarioArgs,
    /// Control addresses (IP:PORT) of the peers.
    #[arg(
        long,
        value_name = "CTL1,CTL2,...",
        value_delimiter = ',',
        required = true
    )]
    pub peers: Vec<SocketAddr>,
    /// Index of the writing peer in --peers.
    #[arg(long, value_name = "I", default_value_t = 0)]
    pub writer: usize,
    /// How arrivals are detected: `event` uses the store's sync events (eventlog only),
    /// `poll` looks the entries up every 200 µs, `auto` prefers events.
    #[arg(long, value_enum, default_value_t = Detect::Auto)]
    pub detect: Detect,
    /// Index of the peer that joins late in `late-join` [default: the last one].
    #[arg(long, value_name = "I")]
    pub joiner: Option<usize>,
    /// Shell command, run on this machine, that separates the peers (`partition`).
    #[arg(long, value_name = "SH")]
    pub partition_cmd: Option<String>,
    /// Shell command that reconnects them. Also run if the scenario fails midway.
    #[arg(long, value_name = "SH")]
    pub heal_cmd: Option<String>,
    /// How long to write while separated [default: 10; 2 with smoke].
    #[arg(long, value_name = "N")]
    pub partition_secs: Option<u64>,
    /// Tell the peers to exit afterwards, whatever the outcome.
    #[arg(long)]
    pub shutdown_peers: bool,
}

impl ScenarioArgs {
    fn plan(&self, topology: Topology) -> Result<Plan> {
        if self.rate.is_some_and(|r| !(r.is_finite() && r > 0.0)) {
            return Err("--rate must be positive".into());
        }
        Ok(Plan {
            store: self.store,
            scenario: self.scenario,
            topology,
            count: self.count.unwrap_or_else(|| self.scenario.default_count()),
            value_bytes: usize::try_from(self.value_bytes)?,
            rate: self.rate.unwrap_or(20.0),
            timeout: self
                .timeout
                .unwrap_or_else(|| Duration::from_secs(knobs::pick(60, 120, 300))),
            writer: 0,
            joiner: None,
            detect: Detect::Auto,
            partition: None,
        })
    }
}

/// Runs a subcommand. `serve` produces no results and returns `None`.
pub fn run(context: &Context, command: &P2pCommand) -> Result<Option<Outcome>> {
    let runtime = rt::multi_thread();
    let result = runtime.block_on(async {
        match command {
            P2pCommand::Local(args) => local(context, args).await.map(Some),
            P2pCommand::Serve(args) => serve::run(context, args).await.map(|()| None),
            P2pCommand::Drive(args) => drive(context, args).await.map(Some),
        }
    });
    // Library tasks blocked on a vanished peer must not hold up the exit.
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

async fn local(context: &Context, args: &LocalArgs) -> Result<Outcome> {
    let plan = args.scenario.plan(args.topology)?;
    if plan.scenario == Scenario::Partition {
        return Err(
            "the partition scenario cuts real links: run the nodes with `p2p serve` and use \
             `p2p drive` with --partition-cmd and --heal-cmd"
                .into(),
        );
    }
    let mut links = Vec::new();
    for i in 0..args.nodes {
        let node = BenchNode::with_options(NodeOptions {
            port: 0,
            data_dir: Some(context.run_dir()?.join(format!("node-{i}"))),
        })
        .await?;
        links.push(Link::Local(Arc::new(Peer::new(node, None))));
    }
    let outcome = scenario::run(context.envelope()?, &links, plan).await;
    for link in &links {
        link.shutdown().await;
    }
    Ok(outcome)
}

async fn drive(context: &Context, args: &DriveArgs) -> Result<Outcome> {
    let mut plan = args.scenario.plan(Topology::Mesh)?;
    let peers = args.peers.len();
    if peers < 2 {
        return Err("--peers needs at least two control addresses".into());
    }
    if args.writer >= peers || args.joiner.is_some_and(|j| j >= peers) {
        return Err(format!("--writer and --joiner must be below {peers}").into());
    }
    plan.writer = args.writer;
    plan.joiner = args.joiner;
    plan.detect = args.detect;
    match (plan.scenario, &args.partition_cmd, &args.heal_cmd) {
        (Scenario::Partition, Some(partition), Some(heal)) => {
            plan.partition = Some(scenario::PartitionPlan {
                partition_cmd: partition.clone(),
                heal_cmd: heal.clone(),
                duration: Duration::from_secs(
                    args.partition_secs.unwrap_or(knobs::pick(2, 10, 30)),
                ),
            });
        }
        (Scenario::Partition, ..) => {
            return Err("the partition scenario needs --partition-cmd and --heal-cmd".into());
        }
        (_, None, None) => {}
        _ => return Err("--partition-cmd/--heal-cmd only apply to --scenario partition".into()),
    }

    let links: Vec<Link> = args.peers.iter().map(|addr| Link::Remote(*addr)).collect();
    let outcome = scenario::run(context.envelope()?, &links, plan).await;
    if args.shutdown_peers {
        for link in &links {
            link.shutdown().await;
        }
    }
    Ok(outcome)
}

impl ValueEnum for StoreKind {
    fn value_variants<'a>() -> &'a [Self] {
        &[Self::Eventlog, Self::Kv, Self::Document]
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.as_str()))
    }
}
