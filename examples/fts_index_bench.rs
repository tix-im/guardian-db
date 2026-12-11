//! Benchmark for the tantivy-backed full-text index (RFC 0006).
//!
//! Three layers, measured separately on purpose:
//!
//! - **Part A — index core** (`FtsIndex`, no SQL): bulk build through
//!   `reconcile`, candidate and BM25 top-k latency straight on the index, the
//!   single-row delta path and the commit (`flush`) cost.
//! - **Part B — end-to-end SQL on `MemoryStorage`**: an expression index
//!   `USING gin (to_tsvector('english', body))`, queried through the full
//!   statement pipeline, index vs `SET enable_indexscan = off`. The engine
//!   reloads and decodes the whole table per statement (its local-first
//!   "refresh then operate" model), so a `count(*)` baseline is printed to
//!   attribute cost between the full-text stage and the pipeline itself.
//! - **Part C — end-to-end SQL on the GuardianDB backend** (`open_sql` on a
//!   temporary node), at a smaller size: the same queries over the
//!   replicated document store.
//!
//! The corpus is synthetic but shaped like prose: a 30k-word pseudo-English
//! vocabulary drawn with a Zipf (s ≈ 1.07) distribution, 20–120 words per
//! document, seeded `fastrand` so every run sees the same data.
//!
//! Usage:
//!   cargo run --release --features sql,fts-index --example fts_index_bench
//!   cargo run --release --features sql,fts-index --example fts_index_bench -- \
//!       <rows> <guardian_rows>        (defaults: 100000 10000; 0 skips a part)
//!   FTS_BENCH_ROWS=1000000 cargo run --release ... (same as the first arg)

use guardian_db::fts::{
    FtsDoc, FtsIndex, FtsIndexOptions, ParseOptions, Plan, ViewRow, parse_query,
};
use guardian_db::relational::RelationalStorage;
use guardian_db::sql::engine::{Database, Session};
use guardian_db::sql::{ExecResult, MemoryStorage};
use guardian_db::text::analyzer::TsConfig;
use std::sync::Arc;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let env_rows = std::env::var("FTS_BENCH_ROWS")
        .ok()
        .and_then(|v| v.parse().ok());
    let rows: usize = args
        .get(1)
        .and_then(|a| a.parse().ok())
        .or(env_rows)
        .unwrap_or(100_000);
    let guardian_rows: usize = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(10_000);

    println!("== full-text index benchmark (RFC 0006) ==");
    println!("rows: {rows}   guardian rows: {guardian_rows}\n");

    let corpus = Corpus::new(rows.max(guardian_rows), 42);
    if rows > 0 {
        part_a_core(&corpus, rows);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            if rows > 0 {
                part_b_memory(&corpus, rows).await;
            }
            if guardian_rows > 0 {
                part_c_guardian(&corpus, guardian_rows).await;
            }
        });
    println!("done.");
}

// ---------------------------------------------------------------------------
// Corpus: Zipf-distributed pseudo-English, deterministic.
// ---------------------------------------------------------------------------

const VOCAB: usize = 30_000;
const SYLLABLES: &[&str] = &[
    "ka", "lo", "mi", "ter", "san", "vel", "dor", "pra", "ne", "qui", "ros", "tal", "ben", "cu",
    "fir", "gal", "hom", "jun", "lex", "mor", "nat", "pel", "rin", "sol", "tor", "ul", "ver",
    "wan", "yel", "zor",
];

struct Corpus {
    words: Vec<String>,
    /// Cumulative Zipf weights over `words` (rank order).
    cdf: Vec<f64>,
    docs: Vec<String>,
}

impl Corpus {
    fn new(n: usize, seed: u64) -> Self {
        let mut rng = fastrand::Rng::with_seed(seed);
        // Distinct pseudo-words: rank `r` spelled as `r + 30` in bijective
        // base-30 syllables, so frequent ranks get the short (2-syllable)
        // words and rare ranks 3–4 syllables, like real text.
        let b = SYLLABLES.len();
        let words: Vec<String> = (0..VOCAB)
            .map(|r| {
                let mut x = r + b;
                let mut parts = Vec::new();
                while x > 0 {
                    x -= 1;
                    parts.push(SYLLABLES[x % b]);
                    x /= b;
                }
                parts.reverse();
                parts.concat()
            })
            .collect();
        let mut acc = 0.0;
        let cdf: Vec<f64> = (1..=VOCAB)
            .map(|r| {
                acc += 1.0 / (r as f64).powf(1.07);
                acc
            })
            .collect();
        let mut c = Corpus {
            words,
            cdf,
            docs: Vec::new(),
        };
        c.docs = (0..n)
            .map(|_| {
                let len = 20 + rng.usize(..100);
                let mut d = String::with_capacity(len * 8);
                for i in 0..len {
                    if i > 0 {
                        d.push(' ');
                    }
                    d.push_str(c.sample(&mut rng));
                }
                d
            })
            .collect();
        c
    }

    fn sample(&self, rng: &mut fastrand::Rng) -> &str {
        let x = rng.f64() * self.cdf[self.cdf.len() - 1];
        let i = self.cdf.partition_point(|&c| c < x);
        &self.words[i.min(self.words.len() - 1)]
    }

    /// A word of the given frequency rank (0 = most frequent).
    fn rank(&self, r: usize) -> &str {
        &self.words[r]
    }

    /// Query mix: (label, tsquery text, guardian query text). Ranks chosen
    /// for a spread of selectivities on a Zipf corpus.
    fn queries(&self) -> Vec<(String, String, String)> {
        let mut rng = fastrand::Rng::with_seed(7);
        let mut out = Vec::new();
        for _ in 0..10 {
            // Selective single term (rank 200..2000: ~0.1–1% of docs).
            let w = self.rank(200 + rng.usize(..1800));
            out.push(("term".into(), w.to_string(), w.to_string()));
        }
        for _ in 0..10 {
            // AND of a frequent and a mid term.
            let a = self.rank(10 + rng.usize(..90));
            let b = self.rank(100 + rng.usize(..900));
            out.push(("and".into(), format!("{a} & {b}"), format!("{a} AND {b}")));
        }
        for _ in 0..10 {
            // OR of two mid terms (~5% of docs).
            let a = self.rank(50 + rng.usize(..450));
            let b = self.rank(50 + rng.usize(..450));
            out.push(("or".into(), format!("{a} | {b}"), format!("{a} OR {b}")));
        }
        out
    }
}

fn pcts(mut samples: Vec<f64>) -> (f64, f64) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let p = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
    (p(0.50), p(0.95))
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

// ---------------------------------------------------------------------------
// Part A — index core
// ---------------------------------------------------------------------------

fn part_a_core(corpus: &Corpus, n: usize) {
    println!("-- Part A: index core (FtsIndex, no SQL, {n} docs) --");
    let config = TsConfig::English;
    let t = Instant::now();
    let mut docs: Vec<FtsDoc> = corpus.docs[..n]
        .iter()
        .map(|d| FtsDoc::from_texts(config, &[d]))
        .collect();
    let analyze = t.elapsed().as_secs_f64();
    let lexemes: usize = docs.iter().map(|d| d.fields[0].len()).sum();
    println!(
        "analyze: {:.2}s ({:.0} docs/s, {:.1} distinct lexemes/doc)",
        analyze,
        n as f64 / analyze,
        lexemes as f64 / n as f64
    );
    let rids: Vec<String> = (0..n).map(|i| i.to_string()).collect();
    let hashes: Vec<u64> = docs.iter().map(FtsDoc::content_hash).collect();

    let dir = std::env::temp_dir().join(format!("gdb-fts-bench-core-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let opts = FtsIndexOptions::new(vec!["body".into()], config, 1).with_dir(&dir);
    let index = FtsIndex::open(opts).expect("open");
    let t = Instant::now();
    let out = index
        .reconcile(
            rids.iter().zip(&hashes).map(|(rid, h)| ViewRow {
                rid,
                hash: Some(*h),
            }),
            &|_| false,
            None,
            |rid| docs[rid.parse::<usize>().unwrap()].clone(),
        )
        .expect("reconcile");
    let build = t.elapsed().as_secs_f64();
    println!(
        "bulk build (reconcile, on disk, incl. commit): {build:.2}s ({:.0} docs/s, bulk={})",
        n as f64 / build,
        out.bulk
    );
    let bytes = dir_size(&dir);
    println!("index size: {:.1} MiB", bytes as f64 / (1024.0 * 1024.0));

    let popts = ParseOptions::new(config);
    let plans: Vec<(String, Plan)> = corpus
        .queries()
        .into_iter()
        .map(|(label, _, gq)| {
            let q = parse_query(&gq, &popts).expect("parse");
            (label, Plan::lower_single(q.as_ref()).expect("plan"))
        })
        .collect();
    for kind in ["term", "and", "or"] {
        let mut cand = Vec::new();
        let mut top = Vec::new();
        let mut hits = 0usize;
        for (_, p) in plans.iter().filter(|(l, _)| l == kind) {
            let t = Instant::now();
            hits += index.candidates(p).expect("candidates").len();
            cand.push(ms(t));
            let t = Instant::now();
            let _ = index.top_k(p, 10).expect("top_k");
            top.push(ms(t));
        }
        let (c50, c95) = pcts(cand);
        let (t50, t95) = pcts(top);
        println!(
            "{kind:<4}: candidates p50 {c50:.3} ms p95 {c95:.3} ms (avg {} hits)   \
             top-10 BM25 p50 {t50:.3} ms p95 {t95:.3} ms",
            hits / 10
        );
    }

    // Delta path: one changed row per reconcile (the per-statement write
    // pattern), then a search that merges committed hits with the delta.
    let writes = 200.min(n);
    let mut rec = Vec::new();
    let mut search = Vec::new();
    let mut hashes = hashes;
    let probe = &plans[0].1;
    for i in 0..writes {
        let new_doc = FtsDoc::from_texts(config, &[&corpus.docs[(i * 7919) % n]]);
        docs[i] = new_doc;
        hashes[i] = docs[i].content_hash();
        let t = Instant::now();
        index
            .reconcile(
                rids.iter().zip(&hashes).map(|(rid, h)| ViewRow {
                    rid,
                    hash: Some(*h),
                }),
                &|_| false,
                None,
                |rid| docs[rid.parse::<usize>().unwrap()].clone(),
            )
            .expect("reconcile");
        rec.push(ms(t));
        let t = Instant::now();
        let _ = index.candidates(probe).expect("candidates");
        search.push(ms(t));
    }
    let (r50, r95) = pcts(rec);
    let (s50, s95) = pcts(search);
    println!(
        "delta: reconcile 1 changed row of {n} p50 {r50:.2} ms p95 {r95:.2} ms (full diff of \
         the view); search with delta p50 {s50:.3} ms p95 {s95:.3} ms"
    );
    let delta = index.stats().delta_entries;
    let t = Instant::now();
    index.flush().expect("flush");
    println!(
        "commit (flush {delta} delta entries, fsync): {:.1} ms",
        ms(t)
    );
    let t = Instant::now();
    index.close().expect("close");
    drop(index);
    let close = ms(t);
    let t = Instant::now();
    let reopened =
        FtsIndex::open(FtsIndexOptions::new(vec!["body".into()], config, 1).with_dir(&dir))
            .expect("reopen");
    let out = reopened
        .reconcile(
            rids.iter().zip(&hashes).map(|(rid, h)| ViewRow {
                rid,
                hash: Some(*h),
            }),
            &|_| false,
            None,
            |rid| docs[rid.parse::<usize>().unwrap()].clone(),
        )
        .expect("reconcile");
    println!(
        "close {close:.1} ms; reopen + reconcile against {n} rows: {:.1} ms (changed {}, \
         vs {build:.2}s rebuild)",
        ms(t),
        out.changed()
    );
    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);
    println!();
}

fn dir_size(p: &std::path::Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else {
        return 0;
    };
    rd.filter_map(|e| e.ok())
        .map(|e| {
            let m = e.metadata().ok();
            match m {
                Some(m) if m.is_dir() => dir_size(&e.path()),
                Some(m) => m.len(),
                None => 0,
            }
        })
        .sum()
}

// ---------------------------------------------------------------------------
// Parts B and C — end-to-end SQL
// ---------------------------------------------------------------------------

async fn exec<S: RelationalStorage + 'static>(s: &mut Session<S>, sql: &str) -> Vec<ExecResult> {
    s.execute(sql)
        .await
        .unwrap_or_else(|e| panic!("`{sql}` failed: {e}"))
}

async fn col<S: RelationalStorage + 'static>(s: &mut Session<S>, sql: &str) -> Vec<String> {
    match exec(s, sql).await.pop() {
        Some(ExecResult::Rows { rows, .. }) => rows
            .into_iter()
            .map(|r| r.first().and_then(|v| v.to_text()).unwrap_or_default())
            .collect(),
        other => panic!("`{sql}` did not produce rows: {other:?}"),
    }
}

async fn timed<S: RelationalStorage + 'static>(s: &mut Session<S>, sql: &str) -> f64 {
    let t = Instant::now();
    let _ = exec(s, sql).await;
    ms(t)
}

const TSV: &str = "to_tsvector('english', body)";

fn match_sql(tsq: &str) -> String {
    format!("SELECT count(*) FROM docs WHERE {TSV} @@ to_tsquery('english', '{tsq}')")
}

fn topk_sql(gq: &str) -> String {
    format!(
        "SELECT id, guardian_fts_score({TSV}, '{gq}') AS s FROM docs \
         WHERE guardian_fts_match({TSV}, '{gq}') ORDER BY s DESC, id LIMIT 10"
    )
}

/// Seed `docs` with direct storage puts (the path replicated writes take);
/// statement-level INSERTs reload the table each time, which would
/// benchmark the DML pipeline instead of the index.
async fn seed<S: RelationalStorage + 'static>(
    s: &mut Session<S>,
    storage: &S,
    corpus: &Corpus,
    n: usize,
) -> String {
    exec(s, "CREATE TABLE docs (id int PRIMARY KEY, body text)").await;
    let oid = col(
        s,
        "SELECT oid FROM pg_class WHERE relname = 'docs' AND relkind = 'r'",
    )
    .await
    .pop()
    .expect("table oid");
    let collection = format!("__gdb_sql_rows_{oid}");
    let t = Instant::now();
    for (i, body) in corpus.docs[..n].iter().enumerate() {
        let doc = serde_json::json!({
            "_id": i.to_string(),
            "__schema": "public",
            "__table": "docs",
            "__version": 1,
            "__deleted": false,
            "id": i,
            "body": body,
        });
        storage
            .put(&collection, &i.to_string(), &doc)
            .await
            .expect("seed put");
    }
    println!(
        "seed: {n} docs in {:.2}s (direct storage puts)",
        t.elapsed().as_secs_f64()
    );
    collection
}

/// The shared SQL measurement over a seeded `docs` table.
async fn sql_suite<S: RelationalStorage + 'static>(
    s: &mut Session<S>,
    db: &Database<S>,
    corpus: &Corpus,
    n: usize,
    seq_samples: usize,
) {
    let mut base = Vec::new();
    for _ in 0..3 {
        base.push(timed(s, "SELECT count(*) FROM docs").await);
    }
    let (base_p50, _) = pcts(base);
    println!(
        "baseline SELECT count(*) (every row through the pipeline, no full-text work): \
         {base_p50:.0} ms"
    );

    let t = Instant::now();
    exec(
        s,
        &format!("CREATE INDEX docs_fts ON docs USING gin ({TSV})"),
    )
    .await;
    println!("CREATE INDEX (catalog only): {:.0} ms", ms(t));

    let queries = corpus.queries();
    let cold = timed(s, &match_sql(&queries[0].1)).await;
    println!("first @@ query (bulk build of {n} rows + commit): {cold:.0} ms");
    let plan = col(s, &format!("EXPLAIN {}", match_sql(&queries[1].1))).await;
    println!(
        "plan: {}",
        plan.iter()
            .find(|l| l.contains("Fts"))
            .map(String::as_str)
            .unwrap_or("(no Fts note!)")
    );

    // @@ latency, index vs exact seq scan.
    for kind in ["term", "and", "or"] {
        let qs: Vec<&String> = queries
            .iter()
            .filter(|(l, _, _)| l == kind)
            .map(|(_, tsq, _)| tsq)
            .collect();
        let mut idx = Vec::new();
        for q in &qs {
            idx.push(timed(s, &match_sql(q)).await);
        }
        exec(s, "SET enable_indexscan = off").await;
        let mut seq = Vec::new();
        for q in qs.iter().take(seq_samples) {
            seq.push(timed(s, &match_sql(q)).await);
        }
        exec(s, "SET enable_indexscan = on").await;
        let (i50, i95) = pcts(idx);
        let (s50, _) = pcts(seq);
        println!(
            "@@ {kind:<4}: index p50 {i50:.0} ms p95 {i95:.0} ms | seq p50 {s50:.0} ms  → {:.1}x",
            s50 / i50
        );
    }

    // BM25 top-10, index vs seq.
    let gqs: Vec<&String> = queries
        .iter()
        .filter(|(l, _, _)| l == "or")
        .map(|(_, _, gq)| gq)
        .collect();
    let plan = col(s, &format!("EXPLAIN {}", topk_sql(gqs[0]))).await;
    println!(
        "plan: {}",
        plan.iter()
            .find(|l| l.contains("Fts"))
            .map(String::as_str)
            .unwrap_or("(no Fts note!)")
    );
    let mut idx = Vec::new();
    for q in &gqs {
        idx.push(timed(s, &topk_sql(q)).await);
    }
    exec(s, "SET enable_indexscan = off").await;
    let mut seq = Vec::new();
    for q in gqs.iter().take(seq_samples) {
        seq.push(timed(s, &topk_sql(q)).await);
    }
    exec(s, "SET enable_indexscan = on").await;
    let (i50, i95) = pcts(idx);
    let (s50, _) = pcts(seq);
    println!(
        "guardian_fts_score top-10: index p50 {i50:.0} ms p95 {i95:.0} ms | seq p50 {s50:.0} ms \
         → {:.1}x",
        s50 / i50
    );

    // Write + query cycles: each INSERT lands in the in-memory delta on the
    // next reconcile; the query merges committed hits with the delta. A PK
    // lookup between the two pays the post-write table reload without any
    // full-text work, so the @@ time after it is the index's own share
    // (fingerprint + per-row source hash + diff + delta search).
    let cycles = 20;
    let mut ins = Vec::new();
    let mut pk = Vec::new();
    let mut q = Vec::new();
    for i in 0..cycles {
        let body = &corpus.docs[(i * 7919) % n];
        ins.push(timed(s, &format!("INSERT INTO docs VALUES ({}, '{body}')", n + i)).await);
        pk.push(timed(s, &format!("SELECT id FROM docs WHERE id = {}", n + i)).await);
        if i == 0 {
            let t = Instant::now();
            let plan = col(s, &format!("EXPLAIN {}", match_sql(&queries[0].1))).await;
            println!(
                "after 1 INSERT: EXPLAIN {:.0} ms: {}",
                ms(t),
                plan.iter()
                    .find(|l| l.contains("Fts"))
                    .map(String::as_str)
                    .unwrap_or("(no Fts note!)")
            );
            continue;
        }
        q.push(timed(s, &match_sql(&queries[i % 10].1)).await);
    }
    let (w50, w95) = pcts(ins);
    let (k50, _) = pcts(pk);
    let (q50, q95) = pcts(q);
    println!(
        "write cycle: INSERT p50 {w50:.0} ms p95 {w95:.0} ms; PK lookup after it (table reload) \
         p50 {k50:.0} ms; then @@ (reconcile 1 row + delta search) p50 {q50:.0} ms p95 {q95:.0} ms"
    );
    let t = Instant::now();
    db.fts().flush_all();
    println!("commit (flush_all, {cycles} delta rows): {:.1} ms", ms(t));
    let t = Instant::now();
    db.close();
    println!("close (flush + close writers): {:.1} ms", ms(t));
    let reopen = timed(s, &match_sql(&queries[2].1)).await;
    println!(
        "first query after close (reopen on-disk index + reconcile): {reopen:.0} ms \
         (vs {cold:.0} ms cold build)"
    );
}

async fn part_b_memory(corpus: &Corpus, n: usize) {
    println!("-- Part B: end-to-end SQL on MemoryStorage ({n} rows) --");
    let dir = std::env::temp_dir().join(format!("gdb-fts-bench-sql-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let storage = Arc::new(MemoryStorage::new());
    let db = Arc::new(Database::new(storage.clone(), "bench"));
    db.set_index_dir(&dir);
    let mut s = Session::new(db.clone(), "guardian");
    seed(&mut s, storage.as_ref(), corpus, n).await;
    sql_suite(&mut s, &db, corpus, n, 5).await;
    drop(s);
    db.close();
    let _ = std::fs::remove_dir_all(&dir);
    println!();
}

async fn part_c_guardian(corpus: &Corpus, n: usize) {
    use guardian_db::guardian::GuardianDB;
    use guardian_db::guardian::core::NewGuardianDBOptions;
    use guardian_db::p2p::network::client::IrohClient;
    use guardian_db::p2p::network::config::ClientConfig;

    println!("-- Part C: end-to-end SQL on the GuardianDB backend ({n} rows) --");
    let temp = tempfile::TempDir::new().unwrap();
    let mut cfg = ClientConfig::testing();
    cfg.data_store_path = Some(temp.path().join("iroh"));
    cfg.port = 0;
    let iroh = IrohClient::new(cfg).await.expect("iroh");
    let opts = NewGuardianDBOptions {
        directory: Some(temp.path().join("guardian")),
        backend: Some(iroh.backend().clone()),
        ..Default::default()
    };
    let node = GuardianDB::new(iroh.clone(), Some(opts))
        .await
        .expect("guardian");
    let db = guardian_db::sql::open_sql(&node, "bench")
        .await
        .expect("open_sql");
    let mut s = Session::new(db.clone(), "guardian");
    let storage = db.storage().clone();
    seed(&mut s, storage.as_ref(), corpus, n).await;
    sql_suite(&mut s, &db, corpus, n, 3).await;
    drop(s);
    db.close();
    println!();
}
