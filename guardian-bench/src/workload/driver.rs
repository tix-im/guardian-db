//! Load and run phases.

use super::keys::{KeyChooser, KeyDist, Keyspace, splitmix64};
use super::mix::{Mix, Op};
use super::{Client, Target};
use crate::Result;
use crate::hist::LatencyHist;
use crate::on_own_thread;
use crate::resources::{Sampler, Usage};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, mpsc};

/// Scans read 1 to this many records, as in YCSB.
const MAX_SCAN: usize = 100;

const MAX_ERROR_SAMPLES: usize = 3;

#[derive(Debug, Clone)]
pub struct Plan {
    pub mix: Mix,
    pub records: u64,
    pub value_bytes: usize,
    pub key_dist: KeyDist,
    pub bound: Bound,
    pub warmup: Option<Duration>,
    /// Total operations per second; `None` runs a closed loop.
    pub rate: Option<f64>,
    pub sample_interval: Duration,
    pub seed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Bound {
    Ops(u64),
    Duration(Duration),
}

impl fmt::Display for Bound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ops(ops) => write!(f, "{ops} ops"),
            Self::Duration(duration) => write!(f, "{duration:?}"),
        }
    }
}

#[derive(Debug)]
pub struct PhaseResult {
    /// All successful operations.
    pub combined: LatencyHist,
    pub per_op: Vec<(Op, LatencyHist)>,
    pub elapsed: Duration,
    pub errors: u64,
    pub error_samples: Vec<String>,
    /// Reads that found nothing although no operation of the mix deletes are errors;
    /// with deletes they are expected races and counted here.
    pub misses: u64,
    /// Open loop only: operations that were due but not started before giving up.
    pub unfinished: u64,
    pub usage: Usage,
}

/// Inserts the initial records with a single client, timing each insert.
pub async fn load<T: Target>(target: &T, plan: &Plan) -> Result<(Arc<Keyspace>, PhaseResult)> {
    let mut client = target.client().await?;
    let mut hist = LatencyHist::default();
    let sampler = Sampler::start(plan.sample_interval);
    let start = Instant::now();
    for index in 0..plan.records {
        let value = client.value(index, 0, plan.value_bytes);
        let begin = Instant::now();
        // A hole in the data set would silently turn later reads into misses.
        client
            .insert(index, value)
            .await
            .map_err(|e| format!("loading record {index}: {e}"))?;
        hist.record(begin.elapsed());
    }
    let elapsed = start.elapsed();
    let result = PhaseResult {
        per_op: vec![(Op::Insert, hist.clone())],
        combined: hist,
        elapsed,
        usage: sampler.stop(),
        ..Default::default()
    };
    Ok((Arc::new(Keyspace::new(plan.records)), result))
}

/// Warms up if asked to, then runs the mix with `clients` concurrent clients.
pub async fn run<T: Target>(
    target: &T,
    plan: &Plan,
    keyspace: Arc<Keyspace>,
    clients: u32,
) -> Result<PhaseResult> {
    if let Some(warmup) = plan.warmup.filter(|d| !d.is_zero()) {
        let warmup_plan = Plan {
            bound: Bound::Duration(warmup),
            // Different keys and payloads than the measured phase.
            seed: splitmix64(plan.seed),
            ..plan.clone()
        };
        phase(target, &warmup_plan, &keyspace, clients, 1).await?;
    }
    phase(target, plan, &keyspace, clients, 2).await
}

async fn phase<T: Target>(
    target: &T,
    plan: &Plan,
    keyspace: &Arc<Keyspace>,
    clients: u32,
    generation: u64,
) -> Result<PhaseResult> {
    let chooser = KeyChooser::new(plan.key_dist, plan.records);
    // Connect everyone before the clock starts.
    let mut handles = Vec::new();
    for _ in 0..clients {
        handles.push(target.client().await?);
    }

    let sampler = Sampler::start(plan.sample_interval);
    let start = Instant::now();
    let pacing = Arc::new(match plan.rate {
        None => Pacing::closed(plan.bound, start),
        Some(rate) => Pacing::open(plan.bound, start, rate),
    });

    let mut tasks = Vec::new();
    for (id, client) in handles.into_iter().enumerate() {
        let worker = Worker {
            client,
            keyspace: keyspace.clone(),
            pacing: pacing.clone(),
            chooser: chooser.clone(),
            mix: plan.mix.clone(),
            value_bytes: plan.value_bytes,
            rng: fastrand::Rng::with_seed(splitmix64(plan.seed).wrapping_add(id as u64)),
            // Unique per phase, client and operation, and never the version 0 written by
            // the load phase.
            version: (generation << 56) | ((id as u64) << 40),
            stats: Stats::default(),
        };
        tasks.push(tokio::spawn(async move {
            if T::WRITES_BLOCK {
                on_own_thread(worker.run()).await
            } else {
                Ok(worker.run().await)
            }
        }));
    }
    let mut total = Stats::default();
    for task in tasks {
        total.merge(task.await??);
    }
    let elapsed = start.elapsed();
    let usage = sampler.stop();

    let mut combined = LatencyHist::default();
    let mut per_op = Vec::new();
    for (op, hist) in Op::ALL.into_iter().zip(total.per_op) {
        if let Some(hist) = hist {
            combined.merge(&hist);
            per_op.push((op, hist));
        }
    }
    Ok(PhaseResult {
        combined,
        per_op,
        elapsed,
        errors: total.errors,
        error_samples: total.error_samples,
        misses: total.misses,
        unfinished: pacing.unfinished().await,
        usage,
    })
}

/// Decides when the next operation may start, and when to stop.
enum Pacing {
    /// Each client issues its next operation as soon as the previous one returned.
    ClosedOps {
        /// Goes negative once every client has found the work finished.
        remaining: AtomicI64,
    },
    ClosedDuration {
        deadline: Instant,
    },
    /// Operations are due at fixed points in time, whether or not a client is free.
    /// Latency counts from the due time: a stall delays all operations due during it, and
    /// measuring only from when they were finally sent would hide that (the "coordinated
    /// omission" problem).
    Open {
        due: Mutex<mpsc::UnboundedReceiver<Instant>>,
        give_up: Option<Instant>,
    },
}

impl Pacing {
    fn closed(bound: Bound, start: Instant) -> Self {
        match bound {
            Bound::Ops(ops) => Self::ClosedOps {
                remaining: AtomicI64::new(i64::try_from(ops).unwrap_or(i64::MAX)),
            },
            Bound::Duration(duration) => Self::ClosedDuration {
                deadline: start + duration,
            },
        }
    }

    fn open(bound: Bound, start: Instant, rate: f64) -> Self {
        let (sender, due) = mpsc::unbounded_channel();
        // A thread of its own: tokio timers tick in milliseconds, which is longer than
        // many of the operations being scheduled, while the OS wakes a sleeping thread
        // within some tens of microseconds.
        std::thread::Builder::new()
            .name("gdb-bench-pacer".to_string())
            .spawn(move || {
                for i in 0u64.. {
                    let offset = Duration::from_secs_f64(i as f64 / rate);
                    let done = match bound {
                        Bound::Ops(ops) => i >= ops,
                        Bound::Duration(duration) => offset >= duration,
                    };
                    if done {
                        break;
                    }
                    let due = start + offset;
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    if sender.send(due).is_err() {
                        break;
                    }
                }
            })
            .expect("failed to spawn the pacer thread");
        Self::Open {
            due: Mutex::new(due),
            // An overloaded store falls ever further behind. The backlog is worked off
            // for as long again as the run took, then abandoned and reported.
            give_up: match bound {
                Bound::Ops(_) => None,
                Bound::Duration(duration) => Some(start + duration * 2),
            },
        }
    }

    /// Waits for the next operation. Returns the time its latency counts from, or `None`
    /// when the phase is over.
    async fn next(&self) -> Option<Option<Instant>> {
        match self {
            Self::ClosedOps { remaining } => {
                (remaining.fetch_sub(1, Ordering::Relaxed) > 0).then_some(None)
            }
            Self::ClosedDuration { deadline } => (Instant::now() < *deadline).then_some(None),
            Self::Open { due, give_up } => {
                if give_up.is_some_and(|t| Instant::now() >= t) {
                    return None;
                }
                due.lock().await.recv().await.map(Some)
            }
        }
    }

    async fn unfinished(&self) -> u64 {
        match self {
            Self::Open { due, .. } => due.lock().await.len() as u64,
            _ => 0,
        }
    }
}

#[derive(Debug, Default)]
struct Stats {
    per_op: [Option<LatencyHist>; 6],
    errors: u64,
    error_samples: Vec<String>,
    misses: u64,
}

impl Stats {
    fn record(&mut self, op: Op, latency: Duration) {
        self.per_op[op as usize]
            .get_or_insert_default()
            .record(latency);
    }

    fn error(&mut self, op: Op, error: impl fmt::Display) {
        self.errors += 1;
        if self.error_samples.len() < MAX_ERROR_SAMPLES {
            self.error_samples.push(format!("{}: {error}", op.as_str()));
        }
    }

    fn merge(&mut self, other: Self) {
        for (mine, theirs) in self.per_op.iter_mut().zip(other.per_op) {
            if let Some(theirs) = theirs {
                mine.get_or_insert_default().merge(&theirs);
            }
        }
        self.errors += other.errors;
        self.error_samples.extend(other.error_samples);
        self.error_samples.truncate(MAX_ERROR_SAMPLES);
        self.misses += other.misses;
    }
}

struct Worker<C: Client> {
    client: C,
    keyspace: Arc<Keyspace>,
    pacing: Arc<Pacing>,
    chooser: KeyChooser,
    mix: Mix,
    value_bytes: usize,
    rng: fastrand::Rng,
    version: u64,
    stats: Stats,
}

impl<C: Client> Worker<C> {
    async fn run(mut self) -> Stats {
        while let Some(due) = self.pacing.next().await {
            let op = self.mix.choose(&mut self.rng);
            self.execute(op, due).await;
        }
        self.stats
    }

    async fn execute(&mut self, op: Op, due: Option<Instant>) {
        self.version += 1;
        // With nothing left to delete, insert: the next delete then has a victim.
        let victim = match op {
            Op::Delete => self.keyspace.take_oldest(),
            _ => None,
        };
        let op = match (op, victim) {
            (Op::Delete, None) => Op::Insert,
            _ => op,
        };
        let index = match op {
            Op::Insert => self.keyspace.begin_insert(),
            Op::Delete => victim.expect("a delete has a victim"),
            _ => self.chooser.choose(&self.keyspace, &mut self.rng),
        };
        let value = matches!(op, Op::Insert | Op::Update | Op::ReadModifyWrite)
            .then(|| self.client.value(index, self.version, self.value_bytes));
        let scan = self.rng.usize(1..=MAX_SCAN);

        let begin = due.unwrap_or_else(Instant::now);
        let client = &mut self.client;
        let result: Result<bool> = match (op, value) {
            (Op::Insert, Some(value)) => client.insert(index, value).await.map(|()| true),
            (Op::Update, Some(value)) => client.update(index, value).await.map(|()| true),
            (Op::ReadModifyWrite, Some(value)) => match client.read(index).await {
                Ok(found) => client.update(index, value).await.map(|()| found),
                Err(error) => Err(error),
            },
            (Op::Scan, _) => client.scan(index, scan).await.map(|rows| rows > 0),
            (Op::Delete, _) => client.delete(index).await.map(|()| true),
            (_, _) => client.read(index).await,
        };
        let latency = begin.elapsed();

        if op == Op::Insert {
            self.keyspace.finish_insert(index);
        }
        match result {
            Ok(true) => self.stats.record(op, latency),
            Ok(false) if self.mix.weight(Op::Delete) > 0 => {
                self.stats.misses += 1;
                self.stats.record(op, latency);
            }
            // Without deletes every chosen record exists. Not finding it means the store
            // lost it or the harness is wrong; a fast "not found" must not pass as a
            // fast read.
            Ok(false) => self.stats.error(op, format!("record {index} not found")),
            Err(error) => self.stats.error(op, error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload::noop::Noop;
    use crate::workload::{Client, OpenOptions};

    fn plan(mix: &str, bound: Bound, rate: Option<f64>) -> Plan {
        Plan {
            mix: mix.parse().unwrap(),
            records: 100,
            value_bytes: 16,
            key_dist: KeyDist::Uniform,
            bound,
            warmup: None,
            rate,
            sample_interval: Duration::from_millis(100),
            seed: 1,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn executes_exactly_the_requested_operations() {
        for clients in [1, 5] {
            let plan = plan("custom:r=5,u=1,i=1,s=1,d=1", Bound::Ops(1003), None);
            let (keyspace, loaded) = load(&Noop, &plan).await.unwrap();
            assert_eq!(loaded.combined.len(), 100);
            let result = run(&Noop, &plan, keyspace, clients).await.unwrap();
            assert_eq!(result.combined.len(), 1003);
            assert_eq!(result.errors, 0);
            assert_eq!(result.per_op.len(), 5);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn duration_bound_stops() {
        let plan = plan("c", Bound::Duration(Duration::from_millis(50)), None);
        let result = run(&Noop, &plan, Arc::new(Keyspace::new(100)), 2)
            .await
            .unwrap();
        assert!(result.elapsed >= Duration::from_millis(50));
        assert!(!result.combined.is_empty());
    }

    /// Stalls once for 100 ms; everything else is instant.
    struct Stalling;
    struct StallingClient {
        calls: u32,
    }

    impl Target for Stalling {
        type Client = StallingClient;
        const PERSISTENT: bool = false;
        async fn open(_: &OpenOptions) -> Result<Self> {
            Ok(Self)
        }
        async fn client(&self) -> Result<StallingClient> {
            Ok(StallingClient { calls: 0 })
        }
        async fn close(self) {}
    }

    impl Client for StallingClient {
        type Value = ();
        fn value(&self, _: u64, _: u64, _: usize) {}
        async fn insert(&mut self, _: u64, (): ()) -> Result<()> {
            Ok(())
        }
        async fn read(&mut self, _: u64) -> Result<bool> {
            self.calls += 1;
            if self.calls == 10 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(true)
        }
        async fn update(&mut self, _: u64, (): ()) -> Result<()> {
            Ok(())
        }
        async fn scan(&mut self, _: u64, _: usize) -> Result<usize> {
            Ok(0)
        }
        async fn delete(&mut self, _: u64) -> Result<()> {
            Err("nope".into())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_loop_charges_a_stall_to_every_delayed_operation() {
        // 1000/s: about 100 operations fall due during the stall.
        let late = |result: &PhaseResult| {
            let buckets = result.combined.to_json();
            buckets["buckets"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|b| b[0].as_u64().unwrap() > 20_000_000)
                .map(|b| b[1].as_u64().unwrap())
                .sum::<u64>()
        };
        let keyspace = || Arc::new(Keyspace::new(100));
        let open = plan("c", Bound::Ops(300), Some(1000.0));
        let result = run(&Stalling, &open, keyspace(), 1).await.unwrap();
        assert_eq!(result.combined.len(), 300);
        assert!(late(&result) >= 50, "only {} were late", late(&result));

        let closed = plan("c", Bound::Ops(300), None);
        let result = run(&Stalling, &closed, keyspace(), 1).await.unwrap();
        assert_eq!(late(&result), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failures_are_counted_not_timed() {
        // Scans return nothing and deletes fail; neither may show up as a latency.
        let scans = plan("custom:s=1", Bound::Ops(10), None);
        let result = run(&Stalling, &scans, Arc::new(Keyspace::new(100)), 1)
            .await
            .unwrap();
        assert_eq!((result.combined.len(), result.errors), (0, 10));
        assert_eq!(result.error_samples.len(), MAX_ERROR_SAMPLES);
    }
}
