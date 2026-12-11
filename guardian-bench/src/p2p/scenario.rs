//! What a driver does with a set of peers, and what it concludes from the timestamps they
//! recorded.
//!
//! Scenarios only collect raw data. Latencies are computed at the end, when the clock
//! probes taken during the whole run are available.

use super::clock::{ClockTrack, now_ns};
use super::link::{ClockSampler, Link};
use super::protocol::{
    CollectReply, Detect, Detection, Empty, HelloReply, OpenReply, PeerAddr, Request, SeqRange,
    StatsReply, StoreKind, WaitReply, WriteReply,
};
use crate::common::knobs;
use crate::envelope::{Envelope, Metric, measure};
use crate::hist::LatencyHist;
use crate::{Outcome, Result};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashSet};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Scenario {
    Propagation,
    Convergence,
    LateJoin,
    Partition,
}

impl Scenario {
    fn as_str(self) -> &'static str {
        match self {
            Self::Propagation => "propagation",
            Self::Convergence => "convergence",
            Self::LateJoin => "late-join",
            Self::Partition => "partition",
        }
    }

    pub fn default_count(self) -> u64 {
        match self {
            Self::Propagation => knobs::pick(20, 400, 2_000),
            Self::Convergence => knobs::pick(20, 200, 1_000),
            // Not more with the full profile: the catch-up of an event log sends all
            // entries in one gossip message, and from a few hundred on it exceeds the
            // size limit and never arrives.
            Self::LateJoin => knobs::pick(20, 200, 200),
            // Bounded by the time spent partitioned.
            Self::Partition => u64::from(u32::MAX),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Topology {
    Mesh,
    Star,
    Chain,
}

impl Topology {
    fn as_str(self) -> &'static str {
        match self {
            Self::Mesh => "mesh",
            Self::Star => "star",
            Self::Chain => "chain",
        }
    }

    /// Pairs of connected peers. Every peer but the first has a neighbour with a lower
    /// index, which keyed stores rely on: a peer opening the store joins the namespace of
    /// a neighbour that already has it, or else creates a separate one.
    fn edges(self, peers: usize) -> Vec<(usize, usize)> {
        match self {
            Self::Mesh => (0..peers)
                .flat_map(|a| (a + 1..peers).map(move |b| (a, b)))
                .collect(),
            Self::Star => (1..peers).map(|b| (0, b)).collect(),
            Self::Chain => (1..peers).map(|b| (b - 1, b)).collect(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PartitionPlan {
    pub partition_cmd: String,
    pub heal_cmd: String,
    pub duration: Duration,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub store: StoreKind,
    pub scenario: Scenario,
    pub topology: Topology,
    pub count: u64,
    pub value_bytes: usize,
    pub rate: f64,
    pub timeout: Duration,
    pub writer: usize,
    pub joiner: Option<usize>,
    pub detect: Detect,
    /// Set exactly for [`Scenario::Partition`].
    pub partition: Option<PartitionPlan>,
}

/// Canary sequence numbers start here, far above any measured entry.
const CANARY_BASE: u64 = 1 << 56;

/// Missing entries listed per reader in a result.
const MAX_MISSING_LISTED: usize = 100;

/// Sequence numbers are split by writer, so concurrent writers never collide.
const WRITER_SHIFT: u32 = 40;

fn writer_range(writer: usize, count: u64) -> SeqRange {
    SeqRange {
        start: (writer as u64) << WRITER_SHIFT,
        count,
    }
}

/// While waiting for peers that should be catching up, how often to ask them to
/// synchronise again. Applications have to do the same: the library starts an exchange
/// when told to connect or when a write is gossiped, not periodically.
const RECONNECT_AFTER: Duration = Duration::from_secs(10);

/// Runs a scenario. A failure is part of the outcome, along with whatever was measured
/// before it.
pub async fn run(mut envelope: Envelope, links: &[Link], plan: Plan) -> Outcome {
    let name = format!(
        "p2p/{}/{}/{}nodes",
        plan.store.as_str(),
        plan.scenario.as_str(),
        links.len()
    );
    eprintln!("{name}");
    let mut driver = Driver {
        links,
        plan,
        run_id: fastrand::u64(..),
        hellos: Vec::new(),
        opened: vec![None; links.len()],
        metrics: Vec::new(),
        details: Map::new(),
    };
    let result = driver.execute().await;

    let mut details = driver.details;
    details.insert("kind".to_string(), json!("p2p"));
    details.insert("params".to_string(), driver.plan.to_json(links.len()));
    let failure = match result {
        Ok(failure) => failure,
        Err(error) => Some(error.to_string()),
    }
    .map(|failure| format!("{name}: {failure}"));
    if let Some(failure) = &failure {
        details.insert("error".to_string(), json!(failure));
    }
    for (measure, metric) in driver.metrics {
        envelope.set(&name, measure, metric);
    }
    envelope.details.insert(name, Value::Object(details));
    Outcome { envelope, failure }
}

impl Plan {
    fn to_json(&self, nodes: usize) -> Value {
        let mut params = json!({
            "store": self.store.as_str(),
            "scenario": self.scenario.as_str(),
            "topology": self.topology.as_str(),
            "nodes": nodes,
            "count": self.count,
            "value_bytes": self.value_bytes,
            "timeout_s": self.timeout.as_secs_f64(),
            "writer": self.writer,
        });
        match self.scenario {
            Scenario::Propagation => params["rate"] = json!(self.rate),
            Scenario::LateJoin => params["joiner"] = json!(self.joiner.unwrap_or(nodes - 1)),
            Scenario::Partition => {
                params["rate"] = json!(self.rate);
                if let Some(partition) = &self.partition {
                    params["partition_s"] = json!(partition.duration.as_secs_f64());
                    params["partition_cmd"] = json!(partition.partition_cmd);
                    params["heal_cmd"] = json!(partition.heal_cmd);
                }
            }
            Scenario::Convergence => {}
        }
        params
    }
}

struct Driver<'a> {
    links: &'a [Link],
    plan: Plan,
    run_id: u64,
    hellos: Vec<HelloReply>,
    opened: Vec<Option<OpenReply>>,
    metrics: Vec<(&'static str, Metric)>,
    details: Map<String, Value>,
}

/// What a scenario leaves for the analysis.
struct Raw {
    /// Per writing peer: what it wrote, and its timing.
    writes: Vec<(usize, SeqRange, WriteReply)>,
    /// Peers whose arrivals count, with what they should have received.
    readers: Vec<(usize, Vec<SeqRange>)>,
    /// Start of the interval that `convergence-time` ends; `None` for propagation.
    converge_from: Option<From>,
}

/// A point in time on one of the clocks involved.
enum From {
    Driver(u64),
    /// When the writer started its last write. Not when that write returned: replicas can
    /// have the entry before it is durable at the writer, and the time would be zero.
    LastWrite,
}

impl Driver<'_> {
    /// `Ok(Some(..))` is a failure after which the collected data is still worth
    /// reporting, such as peers that did not converge in time.
    async fn execute(&mut self) -> Result<Option<String>> {
        for link in self.links {
            self.hellos.push(link.ask(Request::Hello).await?);
        }
        let ids: BTreeSet<&str> = self.hellos.iter().map(|h| h.node_id.as_str()).collect();
        if ids.len() != self.hellos.len() {
            return Err("the same node was given twice as a peer".into());
        }
        let versions: BTreeSet<&str> = self.hellos.iter().map(|h| h.version.as_str()).collect();
        if versions.len() > 1 {
            eprintln!("warning: peers run different guardian-db versions: {versions:?}");
        }

        let mut samplers = Vec::new();
        for link in self.links {
            samplers.push(ClockSampler::start(link).await?);
        }
        let before = self.stats().await?;

        let raw = match self.plan.scenario {
            Scenario::Propagation => self.propagation().await,
            Scenario::Convergence => self.convergence().await,
            Scenario::LateJoin => self.late_join().await,
            Scenario::Partition => self.partition().await,
        };

        // Resource usage is worth having for a failed run too.
        let mut clocks = Vec::new();
        for sampler in samplers {
            clocks.push(sampler.finish().await?);
        }
        self.record_clocks(&clocks);
        match self.stats().await {
            Ok(after) => self.record_resources(&before, &after),
            Err(error) => eprintln!("warning: no resource usage: {error}"),
        }
        self.analyse(&raw?, &clocks).await
    }

    fn everyone(&self) -> Vec<usize> {
        (0..self.links.len()).collect()
    }

    fn others(&self, peer: usize) -> Vec<usize> {
        (0..self.links.len()).filter(|p| *p != peer).collect()
    }

    /// Edges of the topology between `members`.
    fn edges(&self, members: &[usize]) -> Vec<(usize, usize)> {
        let mut edges = self.plan.topology.edges(self.links.len());
        edges.retain(|(a, b)| members.contains(a) && members.contains(b));
        edges
    }

    // --- scenarios -------------------------------------------------------------------

    async fn propagation(&mut self) -> Result<Raw> {
        self.write_once(Some(self.plan.rate)).await
    }

    async fn convergence(&mut self) -> Result<Raw> {
        let mut raw = self.write_once(None).await?;
        raw.converge_from = Some(From::LastWrite);
        Ok(raw)
    }

    /// Connects everyone, then one peer writes while the others watch.
    async fn write_once(&mut self, rate: Option<f64>) -> Result<Raw> {
        let everyone = self.everyone();
        let writer = self.plan.writer;
        self.connect(&everyone).await?;
        self.await_ready(&everyone, &[writer]).await?;

        let range = writer_range(writer, self.plan.count);
        let readers = self.others(writer);
        self.observe(&readers, range).await?;
        let write = self.write(writer, range, rate).await?;
        let readers: Vec<_> = readers.into_iter().map(|r| (r, vec![range])).collect();
        self.wait_for(&readers, self.plan.timeout).await?;
        Ok(Raw {
            writes: vec![(writer, range, write)],
            readers,
            converge_from: None,
        })
    }

    async fn late_join(&mut self) -> Result<Raw> {
        let writer = self.plan.writer;
        let joiner = self.plan.joiner.unwrap_or(self.links.len() - 1);
        let early = self.others(joiner);
        if joiner == writer {
            return Err("the joining peer cannot be the writer".into());
        }
        if self.plan.topology == Topology::Star && joiner == 0 {
            return Err("the hub of a star cannot join late".into());
        }
        self.connect(&early).await?;
        if early.len() > 1 {
            self.await_ready(&early, &[writer]).await?;
        }

        let range = writer_range(writer, self.plan.count);
        let holders: Vec<_> = early
            .iter()
            .filter(|p| **p != writer)
            .map(|p| (*p, vec![range]))
            .collect();
        for (holder, _) in &holders {
            self.observe(&[*holder], range).await?;
        }
        let write = self.write(writer, range, None).await?;
        if !self.wait_for(&holders, self.plan.timeout).await? {
            return Err("the early peers did not receive the preloaded entries in time".into());
        }

        // From here on: everything a new node has to do to get the data.
        let start = now_ns();
        let everyone = self.everyone();
        let mut edges = self.edges(&everyone);
        edges.retain(|(a, b)| *a == joiner || *b == joiner);
        self.introduce(&edges).await?;
        let introduced = now_ns();
        self.open(joiner).await?;
        self.observe(&[joiner], range).await?;
        let opened = now_ns();
        let readers = vec![(joiner, vec![range])];
        let reconnects = self.catch_up(&readers, &edges).await?;
        self.details.insert(
            "phases".to_string(),
            json!({
                "introduce_ns": introduced - start,
                "open_store_ns": opened - introduced,
                "reconnects": reconnects,
            }),
        );
        Ok(Raw {
            writes: vec![(writer, range, write)],
            readers,
            converge_from: Some(From::Driver(start)),
        })
    }

    /// Every node writes while separated, so this is the scenario with concurrent writers.
    /// Keyed stores regularly fail it even if the commands cut nothing: the content of some
    /// entries is never transferred to a replica, and those stay missing. That is a result,
    /// not a fault of the setup; event logs converge.
    async fn partition(&mut self) -> Result<Raw> {
        let plan = self
            .plan
            .partition
            .clone()
            .ok_or("partition commands missing")?;
        let everyone = self.everyone();
        self.connect(&everyone).await?;
        self.await_ready(&everyone, &everyone).await?;

        let cut = shell(&plan.partition_cmd).await;
        let separated = now_ns();
        let written = match cut {
            Ok(()) => self.write_separated(&everyone, plan.duration).await,
            Err(error) => Err(error),
        };
        // Whatever happened, including a partition command that failed halfway, do not
        // leave the network broken.
        let healed = shell(&plan.heal_cmd).await;
        let writes = written?;
        healed?;
        let start = now_ns();

        let readers: Vec<(usize, Vec<SeqRange>)> = everyone
            .iter()
            .map(|reader| {
                let foreign = writes.iter().filter(|(writer, ..)| writer != reader);
                (*reader, foreign.map(|(_, range, _)| *range).collect())
            })
            .collect();
        let edges = self.edges(&everyone);
        let reconnects = self.catch_up(&readers, &edges).await?;
        self.details.insert(
            "phases".to_string(),
            json!({ "separated_ns": start - separated, "reconnects": reconnects }),
        );
        Ok(Raw {
            writes,
            readers,
            converge_from: Some(From::Driver(start)),
        })
    }

    /// All peers write for `duration` while they cannot reach each other.
    async fn write_separated(
        &self,
        peers: &[usize],
        duration: Duration,
    ) -> Result<Vec<(usize, SeqRange, WriteReply)>> {
        let start = Instant::now();
        let due = (duration.as_secs_f64() * self.plan.rate).ceil() as u64;
        let count = due.clamp(1, self.plan.count);
        let mut tasks = JoinSet::new();
        for &writer in peers {
            let range = writer_range(writer, count);
            for reader in self.others(writer) {
                self.observe(&[reader], range).await?;
            }
            let link = self.links[writer].clone();
            let (request, expected) = self.write_request(range, Some(self.plan.rate));
            tasks.spawn(async move {
                let reply: WriteReply = link.call(request, expected).await?;
                Result::Ok((writer, range, reply))
            });
        }
        let mut writes = Vec::new();
        while let Some(result) = tasks.join_next().await {
            writes.push(result??);
        }
        writes.sort_by_key(|(writer, ..)| *writer);
        tokio::time::sleep(duration.saturating_sub(start.elapsed())).await;
        Ok(writes)
    }

    // --- building blocks --------------------------------------------------------------

    /// Introduces `members` to each other, opens the store on them in order and starts
    /// synchronisation along the topology.
    async fn connect(&mut self, members: &[usize]) -> Result<()> {
        let edges = self.edges(members);
        self.introduce(&edges).await?;
        for &member in members {
            self.open(member).await?;
        }
        self.synchronise(&edges).await;
        Ok(())
    }

    /// Exchanges addresses both ways and opens the gossip connections.
    async fn introduce(&self, edges: &[(usize, usize)]) -> Result<()> {
        let mut tasks = JoinSet::new();
        for (from, to) in both_ways(edges) {
            let hello = &self.hellos[to];
            let request = Request::AddPeers {
                peers: vec![PeerAddr {
                    node_id: hello.node_id.clone(),
                    addrs: hello.addrs.clone(),
                }],
            };
            let link = self.links[from].clone();
            let timeout = self.plan.timeout;
            tasks.spawn(async move { link.call::<Empty>(request, timeout).await });
        }
        while let Some(result) = tasks.join_next().await {
            result??;
        }
        Ok(())
    }

    async fn open(&mut self, peer: usize) -> Result<()> {
        let reply: OpenReply = self.links[peer]
            .call(
                Request::OpenStore {
                    kind: self.plan.store,
                    // Unique per run, so peers that served an earlier one start empty.
                    name: format!("bench-{:016x}", self.run_id),
                    run_id: self.run_id,
                    detect: self.plan.detect,
                },
                self.plan.timeout,
            )
            .await?;
        if let Some(first) = self.opened.iter().flatten().next()
            && first.replication_key != reply.replication_key
        {
            return Err(format!(
                "peers opened different stores and would never replicate: `{}` and `{}`",
                first.address, reply.address
            )
            .into());
        }
        self.opened[peer] = Some(reply);
        Ok(())
    }

    /// Asks both ends of every edge to synchronise. Errors are not fatal here: whether
    /// the peers are connected is decided by data getting through.
    async fn synchronise(&self, edges: &[(usize, usize)]) {
        let mut tasks = JoinSet::new();
        for (from, to) in both_ways(edges) {
            tasks.spawn(connect_store(
                self.links[from].clone(),
                self.hellos[to].node_id.clone(),
                self.plan.timeout,
            ));
        }
        while tasks.join_next().await.is_some() {}
    }

    /// Writes canaries until each member has received one from each writer.
    async fn await_ready(&self, members: &[usize], writers: &[usize]) -> Result<()> {
        let deadline = Instant::now() + self.plan.timeout;
        for &writer in writers {
            let mut waiting: Vec<usize> =
                members.iter().copied().filter(|m| *m != writer).collect();
            let mut patience = Duration::from_millis(500);
            for attempt in 0u64.. {
                // A new canary each time: one sent before a peer had joined the gossip
                // topic is gone, and only a fresh one proves the path works now.
                let canary = SeqRange {
                    start: CANARY_BASE + writer_range(writer, 0).start + attempt,
                    count: 1,
                };
                self.observe(&waiting, canary).await?;
                self.write(writer, canary, None).await?;
                let mut tasks = JoinSet::new();
                for &reader in &waiting {
                    let link = self.links[reader].clone();
                    tasks.spawn(async move {
                        let reply = wait(link, vec![canary], patience).await?;
                        Result::Ok((reader, reply.complete))
                    });
                }
                while let Some(result) = tasks.join_next().await {
                    let (reader, complete) = result??;
                    if complete {
                        waiting.retain(|w| *w != reader);
                    }
                }
                if waiting.is_empty() {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "not ready after {:?}: peers {waiting:?} received none of {} canaries \
                         from peer {writer}",
                        self.plan.timeout,
                        attempt + 1
                    )
                    .into());
                }
                patience = (patience * 2).min(Duration::from_secs(5));
                if attempt % 3 == 2 {
                    self.synchronise(&self.edges(members)).await;
                }
            }
        }
        Ok(())
    }

    async fn observe(&self, readers: &[usize], range: SeqRange) -> Result<()> {
        for &reader in readers {
            self.links[reader]
                .ask::<Empty>(Request::Observe { range })
                .await?;
        }
        Ok(())
    }

    fn write_request(&self, range: SeqRange, rate: Option<f64>) -> (Request, Duration) {
        let request = Request::Write {
            range,
            value_bytes: self.plan.value_bytes,
            rate,
        };
        let scheduled = rate.map_or(0.0, |rate| range.count as f64 / rate);
        // Generous: writing has no deadline of its own, this only catches a dead peer.
        let per_write = Duration::from_secs(1) * u32::try_from(range.count).unwrap_or(u32::MAX);
        let expected = Duration::from_secs_f64(scheduled) + self.plan.timeout + per_write;
        (request, expected)
    }

    async fn write(&self, writer: usize, range: SeqRange, rate: Option<f64>) -> Result<WriteReply> {
        let (request, expected) = self.write_request(range, rate);
        self.links[writer].call(request, expected).await
    }

    /// Waits until every reader has its entries; `false` if the time runs out first.
    async fn wait_for(
        &self,
        readers: &[(usize, Vec<SeqRange>)],
        timeout: Duration,
    ) -> Result<bool> {
        let mut tasks = JoinSet::new();
        for (reader, ranges) in readers {
            tasks.spawn(wait(self.links[*reader].clone(), ranges.clone(), timeout));
        }
        let mut complete = true;
        while let Some(result) = tasks.join_next().await {
            complete &= result??.complete;
        }
        Ok(complete)
    }

    /// Triggers synchronisation along `edges` and waits for the readers, triggering again
    /// now and then if they do not get there. Returns how often that was necessary.
    async fn catch_up(
        &self,
        readers: &[(usize, Vec<SeqRange>)],
        edges: &[(usize, usize)],
    ) -> Result<u64> {
        let deadline = Instant::now() + self.plan.timeout;
        // Not awaited: connecting over a link that was just cut can block for long, and
        // the data may arrive through another peer meanwhile.
        let mut attempts = JoinSet::new();
        for reconnects in 0.. {
            for (from, to) in both_ways(edges) {
                attempts.spawn(connect_store(
                    self.links[from].clone(),
                    self.hellos[to].node_id.clone(),
                    self.plan.timeout,
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let complete = self
                .wait_for(readers, remaining.min(RECONNECT_AFTER))
                .await?;
            if complete || Instant::now() >= deadline {
                return Ok(reconnects);
            }
        }
        unreachable!("the loop only ends by returning")
    }

    async fn stats(&self) -> Result<Vec<StatsReply>> {
        let mut stats = Vec::new();
        for link in self.links {
            stats.push(link.ask(Request::Stats).await?);
        }
        Ok(stats)
    }

    // --- analysis ---------------------------------------------------------------------

    async fn analyse(&mut self, raw: &Raw, clocks: &[ClockTrack]) -> Result<Option<String>> {
        let mut all = LatencyHist::default();
        let mut readers = Vec::new();
        let (mut expected, mut delivered, mut negative) = (0u64, 0u64, 0u64);
        let mut stale = 0u64;
        // On the driver's clock.
        let mut last_arrival = f64::MIN;
        let mut early = 0u64;
        let converge_from = raw.converge_from.as_ref().map(|from| match from {
            From::Driver(ns) => *ns as f64,
            From::LastWrite => raw
                .writes
                .iter()
                .map(|(writer, _, reply)| {
                    let duration = reply.commit_ns.last().copied().unwrap_or(0);
                    clocks[*writer].to_driver_ns(reply.last_ns.saturating_sub(duration))
                })
                .fold(f64::MIN, f64::max),
        });

        for (reader, ranges) in &raw.readers {
            let reply: CollectReply = self.links[*reader]
                .ask(Request::Collect {
                    ranges: ranges.clone(),
                })
                .await?;
            let mut hist = LatencyHist::default();
            for (seq, sent, received) in &reply.samples {
                let writer = (seq >> WRITER_SHIFT) as usize;
                let received = clocks[*reader].to_driver_ns(*received);
                let latency = received - clocks[writer].to_driver_ns(*sent);
                // Possible when the true latency is below the clock uncertainty.
                negative += u64::from(latency < 0.0);
                hist.record_ns(latency.max(0.0) as u64);
                last_arrival = last_arrival.max(received);
                early += u64::from(converge_from.is_some_and(|from| received < from));
            }
            let wanted: u64 = ranges.iter().map(|r| r.count).sum();
            let got = (reply.samples.len() + reply.unobserved.len()) as u64;
            expected += wanted;
            delivered += got;
            stale += reply.stale_index;
            let arrived: HashSet<u64> = reply
                .samples
                .iter()
                .map(|(seq, ..)| *seq)
                .chain(reply.unobserved.iter().copied())
                .collect();
            // `[writer, n-th entry]`, which tells a lost tail from scattered losses.
            let missing: Vec<(u64, u64)> = ranges
                .iter()
                .flat_map(|range| range.iter())
                .filter(|seq| !arrived.contains(seq))
                .map(|seq| (seq >> WRITER_SHIFT, seq & ((1 << WRITER_SHIFT) - 1)))
                .take(MAX_MISSING_LISTED)
                .collect();
            readers.push(json!({
                "peer": reader,
                "expected": wanted,
                "missing": wanted - got,
                "missing_entries": missing,
                "unobserved": reply.unobserved.len(),
                "stale_index": reply.stale_index,
                "events_lagged": reply.lagged,
                "poll_period_ns": reply.poll_period_ns,
                "latency": hist.to_json(),
            }));
            all.merge(&hist);
        }

        let mut commits = LatencyHist::default();
        for (_, _, reply) in &raw.writes {
            for ns in &reply.commit_ns {
                commits.record_ns(*ns);
            }
        }
        self.detail("readers", json!(readers));
        self.detail("commit", commits.to_json());
        self.detail("negative_samples", json!(negative));
        let detections: Vec<&Detection> =
            self.opened.iter().flatten().map(|o| &o.detection).collect();
        let detection = detections.first().map_or(Value::Null, |detection| {
            let name = match detection {
                Detection::Event => "event",
                Detection::Poll { .. } => "poll",
            };
            json!(name)
        });
        let interval = detections.iter().find_map(|detection| match detection {
            Detection::Poll { interval_ns } => Some(*interval_ns),
            Detection::Event => None,
        });
        self.detail("detection", detection);
        self.detail("detection_interval_ns", json!(interval));

        let missing = expected - delivered;
        self.metric(measure::LOSS, missing as f64 / expected.max(1) as f64);

        // What the clock error is compared with: the number this scenario is about.
        let reference;
        let complete = missing == 0;
        match converge_from {
            None => {
                self.metrics.extend(all.metrics());
                self.detail("latency", all.to_json());
                reference = all.quantile_ns(0.50) as f64;
            }
            Some(from) => {
                // Entries that came through before the starting point: expected in a
                // burst, but after a partition they mean it was not one.
                self.detail("arrived_before_start", json!(early));
                self.detail("entry_latency", all.to_json());
                let time = (last_arrival - from).max(0.0);
                reference = time;
                if let Some(From::LastWrite) = raw.converge_from {
                    let committed = raw
                        .writes
                        .iter()
                        .map(|(writer, _, reply)| clocks[*writer].to_driver_ns(reply.last_ns))
                        .fold(f64::MIN, f64::max);
                    // Negative if every reader had everything before the writer's last
                    // call returned.
                    self.detail("after_last_commit_ns", json!(last_arrival - committed));
                }
                if complete && !all.is_empty() {
                    self.metric(measure::CONVERGENCE_TIME, time);
                    let begin = match raw.converge_from {
                        Some(From::LastWrite) => raw
                            .writes
                            .iter()
                            .map(|(writer, _, reply)| clocks[*writer].to_driver_ns(reply.first_ns))
                            .fold(f64::MAX, f64::min),
                        _ => from,
                    };
                    let entries: u64 = raw.writes.iter().map(|(_, range, _)| range.count).sum();
                    let seconds = (last_arrival - begin) / 1e9;
                    if self.plan.scenario != Scenario::Partition && seconds > 0.0 {
                        self.metric(measure::THROUGHPUT, entries as f64 / seconds);
                    }
                }
            }
        }

        let uncertainty = combined_uncertainty(raw, clocks);
        self.detail("uncertainty_ns", json!(uncertainty));
        let low_confidence = uncertainty > 0.1 * reference;
        self.detail("low_confidence", json!(low_confidence));
        if low_confidence && complete {
            eprintln!(
                "warning: clock uncertainty of {:.0} µs exceeds 10% of the result",
                uncertainty / 1e3
            );
        }

        let cause = if stale > 0 {
            format!(" ({stale} of them replicated, but not visible until the store was reloaded)")
        } else {
            String::new()
        };
        if missing > 0 {
            eprintln!("warning: {missing} of {expected} entries missing{cause}");
        }
        Ok(match (raw.converge_from.is_some(), missing) {
            (_, 0) => None,
            // A lost message is a finding of the propagation scenario, not a failure,
            // unless nothing got through.
            (false, _) if delivered > 0 => None,
            (false, _) => Some("no entry arrived at any reader".to_string()),
            (true, _) => Some(format!(
                "not converged within {:?}: {missing} of {expected} entries missing{cause}",
                self.plan.timeout
            )),
        })
    }

    fn metric(&mut self, measure: &'static str, value: f64) {
        self.metrics.push((measure, Metric::new(value)));
    }

    fn detail(&mut self, key: &str, value: Value) {
        self.details.insert(key.to_string(), value);
    }

    fn record_clocks(&mut self, clocks: &[ClockTrack]) {
        let shared = clocks.iter().all(ClockTrack::is_shared);
        let rtt = clocks.iter().map(ClockTrack::rtt_min_ns).max();
        self.detail("rtt_min_ns", json!(rtt));
        let peers: Vec<Value> = clocks
            .iter()
            .map(|clock| {
                json!({
                    "rtt_min_ns": clock.rtt_min_ns(),
                    "uncertainty_ns": clock.uncertainty_ns(),
                    "bursts": clock.bursts(),
                    "drift_ppm": clock.drift_ppm(),
                })
            })
            .collect();
        self.detail("clock", json!({ "shared": shared, "peers": peers }));
    }

    fn record_resources(&mut self, before: &[StatsReply], after: &[StatsReply]) {
        let peers: Vec<Value> = self
            .hellos
            .iter()
            .zip(before.iter().zip(after))
            .map(|(hello, (a, b))| {
                json!({
                    "node_id": hello.node_id,
                    "addrs": hello.addrs,
                    "version": hello.version,
                    "rss_peak_bytes": b.usage.rss_peak_bytes,
                    "cpu_user_s": b.usage.cpu_user_s - a.usage.cpu_user_s,
                    "cpu_sys_s": b.usage.cpu_sys_s - a.usage.cpu_sys_s,
                    "disk_read_bytes": b.usage.disk_read_bytes.saturating_sub(a.usage.disk_read_bytes),
                    "disk_write_bytes": b.usage.disk_write_bytes.saturating_sub(a.usage.disk_write_bytes),
                    "disk_size_bytes": b.disk_bytes,
                })
            })
            .collect();
        // Peers in one process all report that process; it must not be counted n times.
        let processes: usize = if matches!(self.links[0], Link::Local(_)) {
            1
        } else {
            peers.len()
        };
        let values = |key: &str| -> Vec<f64> {
            peers
                .iter()
                .map(|p| p[key].as_f64().unwrap_or(0.0))
                .collect()
        };
        let sum = |key: &str| values(key).iter().take(processes).sum::<f64>();
        let max = |key: &str| values(key).into_iter().fold(0.0, f64::max);
        for (measure, value) in [
            (measure::RSS_PEAK, max("rss_peak_bytes")),
            (measure::CPU_USER, sum("cpu_user_s")),
            (measure::CPU_SYS, sum("cpu_sys_s")),
            (measure::DISK_READ_BYTES, sum("disk_read_bytes")),
            (measure::DISK_WRITE_BYTES, sum("disk_write_bytes")),
            (measure::DISK_SIZE, max("disk_size_bytes")),
        ] {
            self.metric(measure, value);
        }
        self.detail("peers", json!(peers));
    }
}

/// Bound on the error of a one-way latency: the clock errors of writer and reader can add
/// up. Uses the worst pair involved.
fn combined_uncertainty(raw: &Raw, clocks: &[ClockTrack]) -> f64 {
    let mut worst: f64 = 0.0;
    for (writer, ..) in &raw.writes {
        for (reader, _) in raw.readers.iter().filter(|(r, _)| r != writer) {
            worst = worst.max(clocks[*writer].uncertainty_ns() + clocks[*reader].uncertainty_ns());
        }
    }
    worst
}

fn both_ways(edges: &[(usize, usize)]) -> impl Iterator<Item = (usize, usize)> + '_ {
    edges.iter().flat_map(|&(a, b)| [(a, b), (b, a)])
}

async fn connect_store(link: Link, node_id: String, timeout: Duration) {
    let request = Request::ConnectStore { node_id };
    if let Err(error) = link.call::<Empty>(request, timeout).await {
        eprintln!("warning: connect: {error}");
    }
}

async fn wait(link: Link, ranges: Vec<SeqRange>, timeout: Duration) -> Result<WaitReply> {
    let request = Request::WaitObserved {
        ranges,
        timeout_ms: timeout.as_millis() as u64,
    };
    link.call(request, timeout).await
}

async fn shell(command: &str) -> Result<()> {
    eprintln!("running: {command}");
    let status = tokio::process::Command::new("sh")
        .args(["-c", command])
        .stdin(std::process::Stdio::null())
        .status()
        .await
        .map_err(|e| format!("cannot run `{command}`: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{command}` failed: {status}").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topologies() {
        assert_eq!(Topology::Mesh.edges(3), [(0, 1), (0, 2), (1, 2)]);
        assert_eq!(Topology::Star.edges(4), [(0, 1), (0, 2), (0, 3)]);
        assert_eq!(Topology::Chain.edges(4), [(0, 1), (1, 2), (2, 3)]);
        for topology in [Topology::Mesh, Topology::Star, Topology::Chain] {
            let edges = topology.edges(6);
            for peer in 1..6 {
                assert!(edges.iter().any(|(a, b)| *b == peer && *a < peer));
            }
        }
    }

    #[test]
    fn writer_ranges_do_not_overlap_each_other_or_the_canaries() {
        let a = writer_range(0, u64::from(u32::MAX));
        let b = writer_range(1, 1);
        assert!(a.start + a.count <= b.start);
        assert_eq!(b.start >> WRITER_SHIFT, 1);
        assert!(writer_range(1000, 1).start < CANARY_BASE);
    }
}
