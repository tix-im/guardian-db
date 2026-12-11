# GuardianDB Benchmarks

The suite has three layers. Pick the one that answers your question.

| Layer | Where | Answers | Noise |
|---|---|---|---|
| Criterion benches | `benches/` | How long does one operation take? | wall clock; needs a quiet machine |
| Instruction counts | `guardian-bench/benches/cg_*` | Did this change make the CPU work grow? | none to speak of; works on busy machines |
| Workloads | `guardian-bench` binary | What throughput and tail latency does a mixed load see, on one node or several? | wall clock |

Benchmark nodes are hermetic: no relay, DNS, mDNS or port mapping. They run without internet
access. The ODM has its own suite, described in [ODM_BENCHMARKS.md](ODM_BENCHMARKS.md).

## Quick start

```bash
# One bench file, or one group of it
cargo bench --bench store_benchmarks
cargo bench --bench store_benchmarks -- store/kv

# Everything
F="odm sql pgwire supabase compute vector-index encryption"
cargo bench --features "$F"

# Run every benchmark once, without measuring (what CI does)
RUST_TEST_THREADS=1 cargo test --benches --features "$F"
```

`RUST_TEST_THREADS` is an environment variable here because criterion rejects the
`--test-threads` argument.

## Criterion benches

| File | Feature | Groups |
|---|---|---|
| `serialization_benchmarks` | | Postcard entries, BLAKE3, CBOR access lists, operations |
| `crypto_benchmarks` | | ed25519, identities, sequential verification |
| `store_benchmarks` | | key-value, event log and document CRUD |
| `cache_benchmarks` | | `RedbDatastore`, `LevelDownCache`, `OptimizedCache` |
| `access_control_benchmarks` | | simple, GuardianDB and iroh access controllers |
| `concurrency_benchmarks` | | shared and independent stores, log lock, mixed load, grants |
| `sync_benchmarks` | | `SyncObserver`, `load()`, `sync()` |
| `p2p_benchmarks` | | blobs, node startup, connect, pub/sub, replication, catch-up |
| `sql_benchmarks` | `sql` | engine in memory and on replicated storage |
| `pgwire_benchmarks` | `pgwire` | connect, point select, fetching rows, concurrent clients |
| `supabase_benchmarks` | `supabase` | REST, RPC, GraphQL, key checks |
| `vector_index_benchmarks` | `vector-index` | HNSW build, search with recall, snapshots, SQL top-k |
| `compute_benchmarks` | `compute` | WASM compile and execute |

Each file's header says what is measured, what is left out and why.

### Profiles and settings

| Variable | Meaning | Default |
|---|---|---|
| `GUARDIANDB_BENCH_PROFILE` | `smoke`, `default` or `full` | `default`; `smoke` under `cargo test` |
| `GUARDIANDB_BENCH_DATA_DIR` | where nodes keep their data | system temp directory |
| `GUARDIANDB_BENCH_WORKERS` | tokio worker threads | `min(cores, 8)` |
| `GUARDIANDB_BENCH_SEED` | seed of the generated data | fixed |
| `GUARDIANDB_BENCH_SAMPLE_SIZE` | criterion samples | per profile |
| `GUARDIANDB_BENCH_MEASUREMENT_SECS` | criterion measurement time | per profile |

- `smoke` uses one tiny parameter per benchmark. It shows that the benchmark runs; its numbers
  mean nothing.
- `default` takes up to about ten minutes per file.
- `full` adds larger datasets. Expect hours, and tens of GB written by the 10,000-entry event
  log.

**Set `GUARDIANDB_BENCH_DATA_DIR` for anything that writes.** The system temp directory is
often a tmpfs, where syncing to disk is free.

## Instruction counts

These run under [Valgrind](https://valgrind.org) through
[gungraun](https://github.com/gungraun/gungraun) (formerly iai-callgrind). They cover work that
is pure CPU: serialization, cryptography, access checks and SQL in memory. Disk, network and
lock contention are not visible to them. On identical code the counts vary by less than 0.2%.

```bash
# Linux only; the runner version must equal the crate version
cargo install gungraun-runner --version 0.20.0 --locked

GUNGRAUN_SAVE_SUMMARY=json cargo bench -p guardian-bench --features "callgrind sql" --bench 'cg_*'
cargo run -p guardian-bench --release -- --out counts.json collect --callgrind-home target/gungraun
```

## Workloads: `guardian-bench`

```bash
cargo build -p guardian-bench --release --features "sql pgwire"
gb=target/release/guardian-bench

$gb --data-dir /mnt/disk/bench --out kv.json workload kv --mix a --clients 1,4,16
$gb --out p2p.json p2p local --store eventlog --nodes 3 --scenario propagation
$gb report kv.json p2p.json
```

`workload` loads a dataset, then runs a [YCSB](https://github.com/brianfrankcooper/YCSB)-style
mix against `kv`, `document`, `eventlog`, `sql`, `sql-replicated` or `pgwire`.

| Mix | Operations |
|---|---|
| `a` / `b` / `c` | 50/50, 95/5 and 100/0 read/update |
| `d` | 95% reads of recent records, 5% inserts |
| `e` | 95% scans, 5% inserts |
| `f` | 50% reads, 50% read-modify-write |

- `workload noop` measures the harness itself.
- `--rate` issues operations on a fixed schedule and measures each from its intended start, so
  a stall counts against every operation it delays.
- Results include tail latency, CPU, peak memory, disk I/O and the size on disk.

### Several nodes

`p2p local` runs all nodes in one process. To use several machines, start a peer on each one
and drive them from anywhere that can reach their control ports:

```bash
# on each machine
guardian-bench p2p serve --port 11204 --control 10.0.0.1:11205 --ready-file /tmp/ready.json
# once
guardian-bench --out p2p.json p2p drive --peers 10.0.0.1:11205,10.0.0.2:11205 \
  --store eventlog --scenario propagation
```

**The control port has no authentication.** Use it on a trusted network only.

| Scenario | Measures |
|---|---|
| `propagation` | time from a write until each other node has it |
| `convergence` | time until every node has a burst of writes |
| `late-join` | time for a new node to fetch existing data |
| `partition` | time to converge after a network cut; `p2p drive` only, with `--partition-cmd` and `--heal-cmd` |

The machines' clocks need not agree: the driver estimates each peer's offset. A result is marked
`low_confidence` when that estimate is too coarse for the latency measured.

## Comparing results

```bash
$gb compare before.json after.json --threshold 10% --threshold latency-p99=25%
```

The exit code is 0 without regressions, 1 with at least one, and 2 on errors. A change counts
as a regression if it exceeds the threshold and, where both results have confidence intervals,
those do not overlap.

`compare` refuses results from different machines, profiles or feature sets unless you pass
`--allow-host-mismatch`. To compare criterion runs, convert them first:

```bash
CRITERION_HOME=$PWD/target/crit cargo bench --bench store_benchmarks
$gb --out store.json collect --criterion-home target/crit
```

Start with a fresh `CRITERION_HOME`, because criterion leaves older results in place. Result
files are JSON (`guardian-bench/v1`). Their `bmf` object is plain
[Bencher Metric Format](https://bencher.dev/docs/reference/bencher-metric-format/).

Run the same code twice before trusting a difference: that shows how much your machine varies.

## CI

`.github/workflows/benchmarks.yml` has three jobs:

- **smoke**, on pushes and pull requests: every benchmark compiles, passes clippy and runs once.
- **icount**, on pull requests: fails if an instruction count grows by more than 2%.
- **full**, weekly and on demand: the whole suite, with results uploaded as JSON. Wall-clock
  numbers from shared runners are only a rough guide.

## Known limits

Some benchmarks are shaped by how the library behaves today:

- **Event log appends slow down as the log grows,** because each append rewrites the list of all
  entries. Those benchmarks state the log size and keep it bounded.
- **Event log catch-up stops working for large logs.** The whole log is sent as one gossip
  message of at most 1 MiB, so the catch-up benchmarks stay at 200 entries or fewer.
- **Keys have a fixed width.** In key-value and document stores, writing `k1` can delete `k10`,
  because iroh-docs treats a key as the prefix of longer ones.
- **`kv` and `document` often fail the `partition` scenario,** because some content written by
  several nodes at once never reaches the others. Use `eventlog` there.
- **`pgwire` reads use the simple protocol.** The server does not describe the result columns of
  a prepared `SELECT`, which `tokio-postgres` requires.
- **`vector_index_benchmarks` can hang** in `hnsw_rs`, whose parallel insert can deadlock. It is
  rare; interrupt the run and start again.

## Differences from the original plan

Issue [#7](https://github.com/wmaslonek/guardian-db/issues/7) asked for some things the code does
not have. These take their place:

| Planned | Measured instead |
|---|---|
| Sled cache | redb, which replaced it; eviction and LRU on `OptimizedCache` |
| `EventLogStore::get_by_hash` | `EventLogStore::get` |
| Batch signature validation | verifying signatures one by one, as `sync()` does |
| `GuardianDBAccessController` load | not measured: a saved controller cannot be loaded again |
| Active and inactive observer | number of subscribers; stores always create the observer |

## Adding a benchmark

1. Put it in the matching file in `benches/`, or add a file with a `[[bench]]` entry
   (`harness = false`, plus `required-features` if it needs any).
2. Take nodes, data and settings from `benches/common/`. `guardian-bench` compiles that module
   too, so it must not use criterion; criterion helpers belong in `benches/common/crit.rs`.
3. Offer a tiny `smoke` parameter with `knobs::sweep`, keep setup out of the timed part, and wait
   for replication with `node::wait_until` rather than a fixed sleep.
