//! CRUD workloads in the style of YCSB and crud-bench.
//!
//! Every client count is measured against a freshly loaded store: several kinds grow
//! while they run (an event log even gets slower with every append), so reusing one store
//! would make each result depend on the ones before it.

pub mod document;
pub mod driver;
pub mod eventlog;
#[cfg(feature = "fork-stores")]
pub mod graph;
pub mod keys;
pub mod kv;
pub mod mix;
pub mod noop;
#[cfg(feature = "pgwire")]
pub mod pgwire;
#[cfg(feature = "sql")]
pub mod sql;
#[cfg(feature = "fork-stores")]
pub mod vector;

use crate::cli::parse_duration;
use crate::common::node::{BenchNode, NodeOptions};
use crate::common::{knobs, rt};
use crate::envelope::{Envelope, Metric, measure};
use crate::resources::{Usage, dir_size};
use crate::{Context, Outcome, Result};
use clap::{Args, ValueEnum};
use driver::{Bound, PhaseResult, Plan};
use keys::KeyDist;
use mix::Mix;
use serde_json::{Value, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Args)]
pub struct WorkloadArgs {
    /// What to measure.
    #[arg(value_enum)]
    pub kind: Kind,
    /// Operation mix: load, a (50 read/50 update), b (95/5), c (read only), d (95 read/5
    /// insert, latest), e (95 scan/5 insert), f (50 read/50 read-modify-write) or
    /// custom:r=N,u=N,i=N,s=N,d=N. `load` runs the insert phase only.
    #[arg(long, value_name = "M", default_value = "a")]
    pub mix: Mix,
    /// Records loaded before the run phase [default: per kind and profile].
    #[arg(long, value_name = "N")]
    pub records: Option<u64>,
    /// Operations in the run phase [default: 30s, or 2000 operations for eventlog; less
    /// with smoke, more with full].
    #[arg(long, value_name = "N", conflicts_with = "duration")]
    pub ops: Option<u64>,
    /// Run phase length, as an alternative to --ops (500ms, 30s, 2m).
    #[arg(long, value_name = "DUR", value_parser = parse_duration)]
    pub duration: Option<Duration>,
    /// Run the mix for this long before measuring [default: none].
    #[arg(long, value_name = "DUR", value_parser = parse_duration)]
    pub warmup: Option<Duration>,
    /// Concurrent clients; one measured run per value.
    #[arg(
        long,
        value_name = "LIST",
        value_delimiter = ',',
        default_value = "1",
        value_parser = clap::value_parser!(u32).range(1..=4096)
    )]
    pub clients: Vec<u32>,
    /// Payload size of every record.
    #[arg(long, value_name = "N", default_value_t = 1024, value_parser = clap::value_parser!(u64).range(1..))]
    pub value_bytes: u64,
    /// uniform, zipfian[:THETA] or latest [default: latest for d, zipfian for the other
    /// YCSB mixes, uniform for custom].
    #[arg(long, value_name = "D")]
    pub key_dist: Option<KeyDist>,
    /// Open loop: issue this many operations per second in total and measure latency from
    /// the time each was due. Omit for a closed loop.
    #[arg(long, value_name = "OPS", value_parser = parse_rate)]
    pub rate: Option<f64>,
    /// Resource sampling period.
    #[arg(long, value_name = "DUR", default_value = "500ms", value_parser = parse_duration)]
    pub sample_interval: Duration,
    /// Connect to this PostgreSQL-compatible server (tokio-postgres connection string)
    /// instead of starting one in process. Only for `pgwire`; needs that feature. The
    /// table `guardian_bench` is dropped and recreated.
    #[arg(long, value_name = "CONN")]
    pub pg_conn: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Kind {
    /// No-op operation: the overhead of the harness itself.
    Noop,
    /// `GuardianDB::key_value`.
    Kv,
    /// `GuardianDB::docs`.
    Document,
    /// `GuardianDB::log`.
    Eventlog,
    /// SQL engine on in-memory storage (feature `sql`).
    Sql,
    /// SQL engine on a replicated document store (feature `sql`).
    SqlReplicated,
    /// SQL over the PostgreSQL wire protocol (feature `pgwire`).
    Pgwire,
    /// `GuardianDB::graph`.
    #[cfg(feature = "fork-stores")]
    Graph,
    /// `GuardianDB::vector`.
    #[cfg(feature = "fork-stores")]
    Vector,
}

impl Kind {
    fn name(self) -> String {
        self.to_possible_value()
            .expect("no kind is skipped")
            .get_name()
            .to_string()
    }

    /// Default number of records and run bound. Smoke takes seconds, default about a
    /// minute, full several.
    ///
    /// The run phase is bounded by time: a durable write costs anything from microseconds
    /// (tmpfs) to hundreds of milliseconds (SD card), so a fixed count would finish
    /// instantly on one machine and take hours on another. The event log is the
    /// exception. It slows down as it grows, so only runs that append equally often are
    /// comparable.
    fn default_size(self) -> (u64, Bound) {
        const RUN: Duration = Duration::from_secs(30);
        const FULL_RUN: Duration = Duration::from_secs(120);
        let records = match self {
            Self::Noop => knobs::pick(1_000, 100_000, 1_000_000),
            Self::Kv | Self::Document => knobs::pick(100, 1_000, 10_000),
            Self::Eventlog => knobs::pick(50, 500, 2_000),
            Self::Sql | Self::Pgwire => knobs::pick(200, 2_000, 10_000),
            Self::SqlReplicated => knobs::pick(50, 500, 2_000),
            #[cfg(feature = "fork-stores")]
            Self::Graph => knobs::pick(25, 250, 1_000),
            #[cfg(feature = "fork-stores")]
            Self::Vector => knobs::pick(100, 1_000, 10_000),
        };
        let bound = match self {
            Self::Noop => knobs::pick(
                Bound::Ops(50_000),
                Bound::Duration(RUN / 6),
                Bound::Duration(RUN),
            ),
            Self::Eventlog => knobs::pick(Bound::Ops(100), Bound::Ops(2_000), Bound::Ops(5_000)),
            // An oplog like the event log's.
            #[cfg(feature = "fork-stores")]
            Self::Graph => knobs::pick(Bound::Ops(100), Bound::Ops(2_000), Bound::Ops(5_000)),
            _ => knobs::pick(
                Bound::Ops(200),
                Bound::Duration(RUN),
                Bound::Duration(FULL_RUN),
            ),
        };
        (records, bound)
    }
}

fn parse_rate(value: &str) -> std::result::Result<f64, String> {
    match value.parse::<f64>() {
        Ok(rate) if rate.is_finite() && rate > 0.0 => Ok(rate),
        _ => Err(format!("expected a positive rate, got `{value}`")),
    }
}

/// Settings a target may need when it is opened.
#[derive(Debug, Clone)]
pub struct OpenOptions {
    /// Empty directory owned by the target.
    pub dir: PathBuf,
    pub pg_conn: Option<String>,
}

/// A system under test.
pub trait Target: Sized + Send + Sync + 'static {
    type Client: Client;

    fn open(options: &OpenOptions) -> impl Future<Output = Result<Self>> + Send;

    /// A handle for one concurrent client.
    fn client(&self) -> impl Future<Output = Result<Self::Client>> + Send;

    /// Whether the target stores data below [`OpenOptions::dir`].
    const PERSISTENT: bool;

    /// Whether writes block the calling thread, so that clients must not run on runtime
    /// workers (see [`crate::on_own_thread`]).
    const WRITES_BLOCK: bool = false;

    /// How operations map onto the API where that is not obvious.
    const NOTES: &'static [&'static str] = &[];

    fn close(self) -> impl Future<Output = ()> + Send;
}

/// Operations of one client. Records are identified by index; each target derives its own
/// key from it.
pub trait Client: Send + 'static {
    type Value: Send;

    /// Builds the payload of a record. Not part of the measured operation. Versions of a
    /// record differ in content, because identical blobs are deduplicated by the storage
    /// layer and would make updates look free.
    fn value(&self, index: u64, version: u64, bytes: usize) -> Self::Value;

    fn insert(&mut self, index: u64, value: Self::Value)
    -> impl Future<Output = Result<()>> + Send;

    /// Whether the record was found.
    fn read(&mut self, index: u64) -> impl Future<Output = Result<bool>> + Send;

    fn update(&mut self, index: u64, value: Self::Value)
    -> impl Future<Output = Result<()>> + Send;

    /// Reads up to `count` records in key order from `start`; returns how many.
    fn scan(&mut self, start: u64, count: usize) -> impl Future<Output = Result<usize>> + Send;

    fn delete(&mut self, index: u64) -> impl Future<Output = Result<()>> + Send;
}

/// Seed for the payload of one version of one record.
pub(crate) fn content_seed(index: u64, version: u64) -> u64 {
    keys::splitmix64(knobs::seed() ^ keys::splitmix64(index) ^ version.rotate_left(32))
}

/// Starts a node whose data lives in `dir`.
pub(crate) async fn start_node(dir: &Path) -> Result<BenchNode> {
    BenchNode::with_options(NodeOptions {
        port: 0,
        data_dir: Some(dir.to_path_buf()),
    })
    .await
}

/// Stops a node completely. `IrohClient::shutdown`, which the shared fixture calls, only
/// logs; without stopping the backend, the endpoint and the databases would stay open and
/// compete with the next run.
pub(crate) async fn stop_node(node: BenchNode) {
    if let Err(error) = node.client.backend().shutdown().await {
        eprintln!("warning: node did not shut down cleanly: {error}");
    }
    node.shutdown().await;
}

pub fn run(context: &Context, args: &WorkloadArgs) -> Result<Outcome> {
    if args.pg_conn.is_some() && args.kind != Kind::Pgwire {
        return Err("--pg-conn only applies to the pgwire workload".into());
    }
    if args.mix.is_load_only()
        && (args.ops.is_some()
            || args.duration.is_some()
            || args.warmup.is_some()
            || args.rate.is_some())
    {
        return Err("mix `load` has no run phase: use --records to size it".into());
    }
    let runtime = rt::multi_thread();
    runtime.block_on(async {
        match args.kind {
            Kind::Noop => run_kind::<noop::Noop>(context, args).await,
            Kind::Kv => run_kind::<kv::Kv>(context, args).await,
            Kind::Document => run_kind::<document::Documents>(context, args).await,
            Kind::Eventlog => run_kind::<eventlog::EventLog>(context, args).await,
            #[cfg(feature = "sql")]
            Kind::Sql => run_kind::<sql::InMemory>(context, args).await,
            #[cfg(feature = "sql")]
            Kind::SqlReplicated => run_kind::<sql::Replicated>(context, args).await,
            #[cfg(feature = "pgwire")]
            Kind::Pgwire => run_kind::<pgwire::PgWire>(context, args).await,
            #[cfg(feature = "fork-stores")]
            Kind::Graph => run_kind::<graph::Graph>(context, args).await,
            #[cfg(feature = "fork-stores")]
            Kind::Vector => run_kind::<vector::Vectors>(context, args).await,
            #[allow(unreachable_patterns)]
            kind => Err(format!(
                "this guardian-bench was built without the cargo feature for `{}`",
                kind.name()
            )
            .into()),
        }
    })
}

async fn run_kind<T: Target>(context: &Context, args: &WorkloadArgs) -> Result<Outcome> {
    let mut envelope = context.envelope()?;
    let (default_records, default_bound) = args.kind.default_size();
    let plan = Plan {
        mix: args.mix.clone(),
        records: args.records.unwrap_or(default_records),
        value_bytes: usize::try_from(args.value_bytes)?,
        key_dist: args.key_dist.unwrap_or_else(|| args.mix.default_key_dist()),
        bound: match (args.ops, args.duration) {
            (Some(ops), _) => Bound::Ops(ops),
            (None, Some(duration)) => Bound::Duration(duration),
            (None, None) => default_bound,
        },
        warmup: args.warmup,
        rate: args.rate,
        sample_interval: args.sample_interval,
        seed: knobs::seed(),
    };
    if plan.records == 0 {
        return Err("--records must be at least 1".into());
    }

    let kind = args.kind.name();
    let mut failures = Vec::new();
    for (i, &clients) in args.clients.iter().enumerate() {
        let options = OpenOptions {
            dir: context.run_dir()?.join(format!("{kind}-{i}-c{clients}")),
            pg_conn: args.pg_conn.clone(),
        };
        std::fs::create_dir_all(&options.dir)?;
        let target = T::open(&options).await?;

        eprintln!("{kind}: loading {} records", plan.records);
        let (keyspace, loaded) = driver::load(&target, &plan).await?;
        // The load phase is the same for every client count; the first one is reported.
        let load_name = (i == 0).then(|| format!("workload/{kind}/load"));
        let load_only = plan.mix.is_load_only();

        let run = if load_only {
            None
        } else {
            let name = format!("workload/{kind}/{}/c{clients}", plan.mix);
            eprintln!("{name}: {}", plan.bound);
            let result = driver::run(&target, &plan, keyspace, clients).await?;
            Some((name, result))
        };

        // Closing first lets the databases flush, so the size is the settled one.
        target.close().await;
        let disk = T::PERSISTENT.then(|| dir_size(&options.dir));
        if let Some(name) = load_name {
            let disk = disk.filter(|_| load_only);
            failures.extend(record::<T>(
                &mut envelope,
                &name,
                &loaded,
                &plan,
                None,
                disk,
            ));
        }
        if let Some((name, result)) = run {
            failures.extend(record::<T>(
                &mut envelope,
                &name,
                &result,
                &plan,
                Some(clients),
                disk,
            ));
        }
        if load_only {
            break;
        }
    }
    Ok(Outcome::with_failures(envelope, &failures))
}

/// Adds a phase to the envelope. Returns a failure if the numbers cannot be trusted.
fn record<T: Target>(
    envelope: &mut Envelope,
    name: &str,
    result: &PhaseResult,
    plan: &Plan,
    clients: Option<u32>,
    disk: Option<u64>,
) -> Option<String> {
    let completed = result.combined.len();
    for (measure, metric) in result.combined.metrics() {
        envelope.set(name, measure, metric);
    }
    let seconds = result.elapsed.as_secs_f64();
    envelope.set(
        name,
        measure::THROUGHPUT,
        Metric::new(completed as f64 / seconds),
    );
    envelope.set(name, measure::ERRORS, Metric::new(result.errors as f64));
    result.usage.record(envelope, name);
    if let Some(disk) = disk {
        envelope.set(name, measure::DISK_SIZE, Metric::new(disk as f64));
    }

    let mut params = json!({
        "records": plan.records,
        "value_bytes": plan.value_bytes,
        "seed": plan.seed,
    });
    if let Some(clients) = clients {
        params["clients"] = json!(clients);
        params["mix"] = json!(plan.mix.to_string());
        params["mix_weights"] = plan.mix.to_json();
        params["key_dist"] = json!(plan.key_dist.to_string());
        params["bound"] = json!(plan.bound.to_string());
        params["warmup_ms"] = json!(plan.warmup.map(|d| d.as_millis() as u64));
        params["loop"] = match plan.rate {
            Some(rate) => json!({ "open": { "rate": rate } }),
            None => json!("closed"),
        };
    }
    let per_op: serde_json::Map<String, Value> = result
        .per_op
        .iter()
        .map(|(op, hist)| (op.as_str().to_string(), hist.to_json()))
        .collect();
    envelope.details.insert(
        name.to_string(),
        json!({
            "kind": "workload",
            "params": params,
            "elapsed_s": seconds,
            "completed": completed,
            "errors": result.errors,
            "error_samples": result.error_samples,
            "read_misses": result.misses,
            "unfinished": result.unfinished,
            "histogram": result.combined.to_json(),
            "ops": per_op,
            "resources": result.usage.series(),
            "notes": T::NOTES,
        }),
    );

    if result.errors == 0 {
        return None;
    }
    let message = format!(
        "{name}: {} of {} operations failed, e.g. {}",
        result.errors,
        result.errors + completed,
        result.error_samples.first().map_or("", String::as_str)
    );
    if result.errors as f64 > MAX_ERROR_FRACTION * (result.errors + completed) as f64 {
        return Some(message);
    }
    eprintln!("warning: {message}");
    None
}

/// Share of failed operations above which the run counts as failed: timings of the
/// operations that happened to work say nothing about the store any more.
const MAX_ERROR_FRACTION: f64 = 0.01;

impl Default for PhaseResult {
    fn default() -> Self {
        Self {
            combined: Default::default(),
            per_op: Vec::new(),
            elapsed: Duration::ZERO,
            errors: 0,
            error_samples: Vec::new(),
            misses: 0,
            unfinished: 0,
            usage: Usage::default(),
        }
    }
}
