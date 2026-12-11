//! One node taking part in a replication benchmark, and the operations a driver can ask
//! of it.

use super::clock::now_ns;
use super::protocol::{
    CollectReply, CountReply, Detect, Detection, Empty, Header, HelloReply, OpenReply, PeerAddr,
    Request, SeqRange, StatsReply, StoreKind, TimeReply, WaitReply, WriteReply, encode_reply,
};
use crate::Result;
use crate::common::node::BenchNode;
use crate::common::payload;
use crate::on_own_thread;
use crate::resources::{Snapshot, dir_size};
use guardian_db::guardian::error::GuardianError;
use guardian_db::log::entry::Entry;
use guardian_db::stores::operation::parse_operation;
use guardian_db::stores::sync_observer::SyncEvent;
use guardian_db::traits::{DocumentStore, EventLogStore, KeyValueStore, Store};
use iroh::{EndpointAddr, EndpointId, TransportAddr};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::Thread;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, broadcast};

const POLL_INTERVAL: Duration = Duration::from_micros(200);

/// Missing entries looked up in every polling round. Entries arrive roughly in order, so
/// the oldest few cover the next arrivals; looking for all of them each time would make
/// the poller compete with the store it watches.
const POLL_WINDOW: usize = 64;

/// Every this many rounds all missing entries are looked up, for those that overtook a
/// full window.
const FULL_POLL_EVERY: u64 = 64;

const STOP_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Peer {
    node: BenchNode,
    /// Address other machines reach this node at; `None` for loopback.
    advertise: Option<IpAddr>,
    registered: Mutex<HashSet<(String, Vec<SocketAddr>)>>,
    open: tokio::sync::RwLock<Option<OpenStore>>,
}

struct OpenStore {
    store: AnyStore,
    run_id: u64,
    recorder: Arc<Recorder>,
    poller: Option<Poller>,
}

impl Peer {
    pub fn new(node: BenchNode, advertise: Option<IpAddr>) -> Self {
        Self {
            node,
            advertise,
            registered: Mutex::default(),
            open: tokio::sync::RwLock::new(None),
        }
    }

    /// Executes a request and encodes the reply as one line of JSON.
    pub async fn handle(&self, request: Request) -> String {
        match request {
            Request::Hello => encode_reply(self.hello().await),
            Request::AddPeers { peers } => encode_reply(self.add_peers(&peers).await),
            Request::OpenStore {
                kind,
                name,
                run_id,
                detect,
            } => encode_reply(self.open_store(kind, &name, run_id, detect).await),
            Request::ConnectStore { node_id } => encode_reply(self.connect_store(&node_id).await),
            Request::Observe { range } => encode_reply(self.observe(range).await),
            Request::Write {
                range,
                value_bytes,
                rate,
            } => encode_reply(self.write(range, value_bytes, rate).await),
            Request::WaitObserved { ranges, timeout_ms } => {
                encode_reply(self.wait_observed(&ranges, timeout_ms).await)
            }
            Request::Collect { ranges } => encode_reply(self.collect(&ranges).await),
            Request::Count => encode_reply(self.count().await),
            Request::Time => encode_reply(Ok(TimeReply { now_ns: now_ns() })),
            Request::Stats => encode_reply(Ok(self.stats())),
            // The server acts on it; in process there is nothing to stop yet.
            Request::Shutdown => encode_reply(Ok(Empty {})),
        }
    }

    pub async fn hello(&self) -> Result<HelloReply> {
        let addr = match self.advertise {
            Some(ip) => self.node.addr_on(ip).await,
            None => self.node.addr().await,
        };
        let addrs: Vec<SocketAddr> = addr
            .addrs
            .iter()
            .filter_map(|addr| match addr {
                TransportAddr::Ip(socket) => Some(*socket),
                _ => None,
            })
            .collect();
        if addrs.is_empty() {
            return Err(format!("the node has no socket reachable at {:?}", self.advertise).into());
        }
        Ok(HelloReply {
            node_id: self.node.id().to_string(),
            addrs,
            version: env!("GUARDIAN_BENCH_LIBRARY_VERSION").to_string(),
            pid: std::process::id(),
        })
    }

    async fn add_peers(&self, peers: &[PeerAddr]) -> Result<Empty> {
        for peer in peers {
            let id = parse_id(&peer.node_id)?;
            let addr =
                EndpointAddr::from_parts(id, peer.addrs.iter().copied().map(TransportAddr::Ip));
            // Every registration adds a lookup service to the endpoint for good.
            let key = (peer.node_id.clone(), peer.addrs.clone());
            let known = !lock(&self.registered).insert(key);
            if known {
                self.node.client.connect_gossip(id).await?;
            } else {
                self.node.dial(addr).await?;
            }
        }
        Ok(Empty {})
    }

    async fn open_store(
        &self,
        kind: StoreKind,
        name: &str,
        run_id: u64,
        detect: Detect,
    ) -> Result<OpenReply> {
        let by_event = match (kind, detect) {
            (StoreKind::Eventlog, Detect::Auto | Detect::Event) => true,
            (_, Detect::Auto | Detect::Poll) => false,
            (_, Detect::Event) => {
                return Err(format!(
                    "{} stores emit no event for replicated entries, use --detect poll",
                    kind.as_str()
                )
                .into());
            }
        };

        let mut open = self.open.write().await;
        if let Some(previous) = open.take() {
            self.close_store(previous).await;
        }

        let recorder = Arc::new(Recorder::new(run_id));
        // Subscribed before the store exists, so not even the first entry can slip by.
        let events = if by_event {
            Some(
                self.node
                    .db
                    .base()
                    .event_bus()
                    .subscribe::<SyncEvent>()
                    .await?,
            )
        } else {
            None
        };
        let db = &self.node.db;
        let store = match kind {
            StoreKind::Eventlog => AnyStore::Eventlog(db.log(name, None).await?),
            StoreKind::Kv => AnyStore::Kv(db.key_value(name, None).await?),
            StoreKind::Document => AnyStore::Document(db.docs(name, None).await?),
        };
        let address = store.as_store().address().to_string();

        let (poller, detection) = match events {
            Some(events) => {
                tokio::spawn(record_events(events, recorder.clone()));
                (None, Detection::Event)
            }
            None => (
                Some(Poller::start(store.clone(), recorder.clone())),
                Detection::Poll {
                    interval_ns: POLL_INTERVAL.as_nanos() as u64,
                },
            ),
        };
        *open = Some(OpenStore {
            store,
            run_id,
            recorder,
            poller,
        });
        Ok(OpenReply {
            // Replicas find each other by the last segment: it names both the gossip
            // topic and the namespace ticket. The rest differs per node by design.
            replication_key: address.rsplit('/').next().unwrap_or_default().to_string(),
            address,
            detection,
        })
    }

    /// Closes the store and forgets it. Both matter: every open event log of a node
    /// republishes the writes of all others (the write events share one bus and are not
    /// filtered by store), and `connect_to_peer` synchronises only one of the stores it
    /// finds registered.
    async fn close_store(&self, open: OpenStore) {
        open.recorder.stop();
        drop(open.poller);
        let address = open.store.as_store().address().to_string();
        if let Err(error) = open.store.as_store().close().await {
            eprintln!("warning: closing {address}: {error}");
        }
        self.node.db.base().delete_store(&address);
    }

    async fn connect_store(&self, node_id: &str) -> Result<Empty> {
        self.node.db.connect_to_peer(parse_id(node_id)?).await?;
        Ok(Empty {})
    }

    async fn observe(&self, range: SeqRange) -> Result<Empty> {
        self.with_open(|open| {
            open.recorder.expect(range);
            if let Some(poller) = &open.poller {
                poller.thread.unpark();
            }
        })
        .await?;
        Ok(Empty {})
    }

    async fn write(
        &self,
        range: SeqRange,
        value_bytes: usize,
        rate: Option<f64>,
    ) -> Result<WriteReply> {
        let (store, run_id) = self
            .with_open(|open| (open.store.clone(), open.run_id))
            .await?;
        on_own_thread(async move {
            let start = Instant::now();
            let mut commit_ns = Vec::new();
            let first_ns = now_ns();
            for (i, seq) in range.iter().enumerate() {
                if let Some(rate) = rate {
                    let due = start + Duration::from_secs_f64(i as f64 / rate);
                    tokio::time::sleep_until(due.into()).await;
                }
                let begin = Instant::now();
                store.write(run_id, seq, value_bytes).await?;
                commit_ns.push(begin.elapsed().as_nanos() as u64);
            }
            Ok(WriteReply {
                first_ns,
                last_ns: now_ns(),
                commit_ns,
            })
        })
        .await?
    }

    async fn wait_observed(&self, ranges: &[SeqRange], timeout_ms: u64) -> Result<WaitReply> {
        let (recorder, store) = self
            .with_open(|open| (open.recorder.clone(), open.store.clone()))
            .await?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            // Created before checking: an arrival in between still wakes it.
            let arrival = recorder.arrival.notified();
            let mut missing = recorder.missing(ranges);
            let expired = Instant::now() >= deadline;
            // An unobserved entry is not a lost one. Look at the store itself before
            // reporting a loss, and whenever events are known to have been dropped.
            if missing > 0 && (expired || recorder.lag_unreconciled()) {
                recorder.reconcile(&store).await?;
                missing = recorder.missing(ranges);
            }
            if missing == 0 || expired {
                return Ok(WaitReply {
                    complete: missing == 0,
                    missing,
                });
            }
            let _ = tokio::time::timeout_at(deadline.into(), arrival).await;
            // Counting what is missing is linear; during a burst, do it per batch of
            // arrivals. Arrival times are recorded elsewhere and not affected.
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn collect(&self, ranges: &[SeqRange]) -> Result<CollectReply> {
        let (store, mut reply, missing) = self
            .with_open(|open| {
                let mut reply = open.recorder.collect(ranges);
                reply.poll_period_ns = open.poller.as_ref().and_then(Poller::mean_period_ns);
                (open.store.clone(), reply, open.recorder.missing_in(ranges))
            })
            .await?;
        if !missing.is_empty() && !matches!(store, AnyStore::Eventlog(_)) {
            // Tells a network problem from a store that has the data and does not show it.
            store.as_store().load(0).await?;
            let visible = missing.iter().filter(|seq| store.lookup(**seq).is_some());
            reply.stale_index = visible.count() as u64;
        }
        Ok(reply)
    }

    async fn count(&self) -> Result<CountReply> {
        let count = self.with_open(|open| open.store.count()).await?;
        Ok(CountReply { count })
    }

    fn stats(&self) -> StatsReply {
        StatsReply {
            usage: Snapshot::now(),
            disk_bytes: dir_size(self.node.path()),
        }
    }

    async fn with_open<T>(&self, f: impl FnOnce(&OpenStore) -> T) -> Result<T> {
        match &*self.open.read().await {
            Some(open) => Ok(f(open)),
            None => Err("no store is open on this peer".into()),
        }
    }

    /// Closes the store and stops the node's networking and databases. Gives up after a
    /// while: an operation that hangs holds the store, and must not keep the process from
    /// exiting.
    pub async fn stop(&self) {
        if tokio::time::timeout(STOP_TIMEOUT, self.stop_node())
            .await
            .is_err()
        {
            eprintln!("warning: node did not shut down within {STOP_TIMEOUT:?}");
        }
    }

    async fn stop_node(&self) {
        if let Some(open) = self.open.write().await.take() {
            self.close_store(open).await;
        }
        // Not `BenchNode::shutdown`: `IrohClient::shutdown` only logs.
        if let Err(error) = self.node.client.backend().shutdown().await {
            eprintln!("warning: node did not shut down cleanly: {error}");
        }
    }
}

fn parse_id(node_id: &str) -> Result<EndpointId> {
    node_id
        .parse()
        .map_err(|e| format!("invalid node id `{node_id}`: {e}").into())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The guarded data is valid after any single statement, so a panic elsewhere does not
    // corrupt it.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Clone)]
enum AnyStore {
    Eventlog(Arc<dyn EventLogStore<Error = GuardianError>>),
    Kv(Arc<dyn KeyValueStore<Error = GuardianError>>),
    Document(Arc<dyn DocumentStore<Error = GuardianError>>),
}

impl AnyStore {
    fn as_store(&self) -> &dyn Store<Error = GuardianError> {
        match self {
            Self::Eventlog(store) => store.as_ref(),
            Self::Kv(store) => store.as_ref(),
            Self::Document(store) => store.as_ref(),
        }
    }

    async fn write(&self, run_id: u64, seq: u64, value_bytes: usize) -> Result<()> {
        // Everything but the timestamp is prepared before the clock is read.
        let header = |t_send_ns| Header {
            run_id,
            seq,
            t_send_ns,
        };
        match self {
            Self::Eventlog(store) => {
                let mut value = payload::bytes(seq, value_bytes);
                value[..Header::LEN].copy_from_slice(&header(now_ns()).encode());
                store.add(value).await?;
            }
            Self::Kv(store) => {
                let key = payload::key(seq);
                let mut value = payload::bytes(seq, value_bytes);
                value[..Header::LEN].copy_from_slice(&header(now_ns()).encode());
                store.put(&key, value).await?;
            }
            Self::Document(store) => {
                let mut document = payload::document(seq, 0);
                let mut text = payload::text(seq, value_bytes);
                text.replace_range(..2 * Header::LEN, &header(now_ns()).encode_text());
                document["payload"] = json!(text);
                store.put(Box::new(document)).await?;
            }
        }
        Ok(())
    }

    /// Looks up one entry of a keyed store in its in-memory index. For documents this
    /// avoids `get`, which walks all keys.
    fn lookup(&self, seq: u64) -> Option<Header> {
        let bytes = self
            .as_store()
            .index()
            .get_bytes(&payload::key(seq))
            .ok()
            .flatten()?;
        match self {
            Self::Document(_) => {
                let document: Value = serde_json::from_slice(&bytes).ok()?;
                Header::decode_text(document["payload"].as_str()?)
            }
            _ => Header::decode(&bytes),
        }
    }

    fn count(&self) -> u64 {
        match self {
            Self::Eventlog(store) => store.op_log().read().len() as u64,
            Self::Kv(store) => store.keys().len() as u64,
            Self::Document(store) => store.index().len().unwrap_or(0) as u64,
        }
    }

    /// Headers of all entries in an event log.
    async fn log_headers(&self) -> Result<Vec<Header>> {
        match self {
            Self::Eventlog(store) => Ok(store
                .list(None)
                .await?
                .iter()
                .filter_map(|operation| Header::decode(operation.value()))
                .collect()),
            _ => Ok(Vec::new()),
        }
    }
}

/// What arrived at this peer, and when.
struct Recorder {
    run_id: u64,
    state: Mutex<Arrivals>,
    arrival: Notify,
    lagged: AtomicU64,
    reconciled_lag: AtomicU64,
    stopped: AtomicBool,
}

#[derive(Default)]
struct Arrivals {
    /// Sequence number → (writer's clock at sending, our clock at arrival).
    observed: HashMap<u64, (u64, u64)>,
    /// Found in the store, but not seen arriving.
    unobserved: HashSet<u64>,
    /// Announced and not here yet.
    expected: BTreeSet<u64>,
}

impl Recorder {
    fn new(run_id: u64) -> Self {
        Self {
            run_id,
            state: Mutex::default(),
            arrival: Notify::new(),
            lagged: AtomicU64::new(0),
            reconciled_lag: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
        }
    }

    fn arrived(&self, header: Header, now_ns: u64) {
        if header.run_id != self.run_id {
            return;
        }
        {
            let mut state = lock(&self.state);
            state.expected.remove(&header.seq);
            if state.unobserved.contains(&header.seq) || state.observed.contains_key(&header.seq) {
                return;
            }
            state
                .observed
                .insert(header.seq, (header.t_send_ns, now_ns));
        }
        self.arrival.notify_waiters();
    }

    fn expect(&self, range: SeqRange) {
        let mut state = lock(&self.state);
        let new: Vec<u64> = range
            .iter()
            .filter(|seq| !state.observed.contains_key(seq) && !state.unobserved.contains(seq))
            .collect();
        state.expected.extend(new);
    }

    fn missing(&self, ranges: &[SeqRange]) -> u64 {
        self.missing_in(ranges).len() as u64
    }

    fn missing_in(&self, ranges: &[SeqRange]) -> Vec<u64> {
        let state = lock(&self.state);
        ranges
            .iter()
            .flat_map(|range| range.iter())
            .filter(|seq| !state.observed.contains_key(seq) && !state.unobserved.contains(seq))
            .collect()
    }

    fn lag_unreconciled(&self) -> bool {
        self.lagged.load(Ordering::Relaxed) > self.reconciled_lag.load(Ordering::Relaxed)
    }

    /// Marks entries that are in the store but were not seen arriving.
    async fn reconcile(&self, store: &AnyStore) -> Result<()> {
        let lag = self.lagged.load(Ordering::Relaxed);
        let headers = store.log_headers().await?;
        let mut state = lock(&self.state);
        for header in headers.iter().filter(|h| h.run_id == self.run_id) {
            if !state.observed.contains_key(&header.seq) {
                state.unobserved.insert(header.seq);
                state.expected.remove(&header.seq);
            }
        }
        self.reconciled_lag.store(lag, Ordering::Relaxed);
        Ok(())
    }

    fn collect(&self, ranges: &[SeqRange]) -> CollectReply {
        let state = lock(&self.state);
        let mut reply = CollectReply {
            lagged: self.lagged.load(Ordering::Relaxed),
            ..Default::default()
        };
        for seq in ranges.iter().flat_map(|range| range.iter()) {
            if let Some((sent, received)) = state.observed.get(&seq) {
                reply.samples.push((seq, *sent, *received));
            } else if state.unobserved.contains(&seq) {
                reply.unobserved.push(seq);
            }
        }
        reply
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }
}

/// Records event log entries as the store merges them. `SyncEvent::Progress` is emitted
/// for each entry right after it was added to the log.
async fn record_events(mut events: broadcast::Receiver<SyncEvent>, recorder: Arc<Recorder>) {
    while !recorder.is_stopped() {
        // The bus outlives the store, so the stop flag needs checking now and then.
        let event = match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            Ok(event) => event,
            Err(_) => continue,
        };
        match event {
            Ok(SyncEvent::Progress { entry, .. }) => {
                let now = now_ns();
                if let Some(header) = entry_header(entry) {
                    recorder.arrived(header, now);
                }
            }
            Ok(_) => {}
            Err(RecvError::Lagged(count)) => {
                recorder.lagged.fetch_add(count, Ordering::Relaxed);
                recorder.arrival.notify_waiters();
            }
            Err(RecvError::Closed) => break,
        }
    }
}

fn entry_header(entry: Entry) -> Option<Header> {
    Header::decode(parse_operation(entry).ok()?.value())
}

/// Looks for expected entries at a fixed period from a thread of its own, since tokio
/// timers have millisecond resolution. Parked while nothing is expected.
struct Poller {
    thread: Thread,
    stop: Arc<AtomicBool>,
    stats: Arc<PollStats>,
}

#[derive(Default)]
struct PollStats {
    rounds: AtomicU64,
    total_ns: AtomicU64,
}

impl Poller {
    fn start(store: AnyStore, recorder: Arc<Recorder>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(PollStats::default());
        let (thread_stop, thread_stats) = (stop.clone(), stats.clone());
        let runtime = tokio::runtime::Handle::current();
        let thread = std::thread::Builder::new()
            .name("gdb-bench-poller".to_string())
            .spawn(move || {
                let mut log_len = 0;
                let mut round = 0u64;
                while !thread_stop.load(Ordering::Relaxed) {
                    let begin = Instant::now();
                    round += 1;
                    let limit = if round.is_multiple_of(FULL_POLL_EVERY) {
                        usize::MAX
                    } else {
                        POLL_WINDOW
                    };
                    let expected: Vec<u64> = lock(&recorder.state)
                        .expected
                        .iter()
                        .take(limit)
                        .copied()
                        .collect();
                    if expected.is_empty() {
                        std::thread::park_timeout(Duration::from_secs(1));
                        continue;
                    }
                    if matches!(store, AnyStore::Eventlog(_)) {
                        // Listing a log is linear; only do it when it has grown.
                        let len = store.count();
                        if len != log_len {
                            let headers = runtime.block_on(store.log_headers());
                            let now = now_ns();
                            for header in headers.unwrap_or_default() {
                                recorder.arrived(header, now);
                            }
                            log_len = len;
                        }
                    } else {
                        for seq in expected {
                            if let Some(header) = store.lookup(seq) {
                                recorder.arrived(header, now_ns());
                            }
                        }
                    }
                    std::thread::sleep(POLL_INTERVAL);
                    thread_stats.rounds.fetch_add(1, Ordering::Relaxed);
                    thread_stats
                        .total_ns
                        .fetch_add(begin.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
            })
            .expect("failed to spawn the poller thread")
            .thread()
            .clone();
        Self {
            thread,
            stop,
            stats,
        }
    }

    /// The period actually achieved, which bounds the error of each arrival time.
    fn mean_period_ns(&self) -> Option<u64> {
        let rounds = self.stats.rounds.load(Ordering::Relaxed);
        self.stats
            .total_ns
            .load(Ordering::Relaxed)
            .checked_div(rounds)
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(run_id: u64, seq: u64, t_send_ns: u64) -> Header {
        Header {
            run_id,
            seq,
            t_send_ns,
        }
    }

    #[test]
    fn recorder_keeps_the_first_arrival_of_its_own_run() {
        let recorder = Recorder::new(1);
        let all = [SeqRange { start: 0, count: 3 }];
        recorder.expect(all[0]);
        recorder.arrived(header(1, 0, 10), 15);
        recorder.arrived(header(1, 0, 10), 99);
        recorder.arrived(header(2, 1, 10), 15);
        assert_eq!(recorder.missing(&all), 2);
        assert_eq!(recorder.collect(&all).samples, [(0, 10, 15)]);
        assert_eq!(lock(&recorder.state).expected.len(), 2);
    }
}
