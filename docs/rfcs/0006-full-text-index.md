# Guardian Full-Text Index: tantivy-backed `gin`, BM25 Extras, Generated Columns and Store Search

**Status:** implemented (M0–M6). Feature `fts-index` (+ `text-analysis`, which `sql` pulls in). Generated columns ship under `sql`. This document is the as-built record: where the build differs from the original design, the text below describes what was built.
**Scope:** the `sql` feature family (SQL index, planner, functions, generated columns) and the native document store (full-text search API).
**Relates to:** [RFC 0005](0005-vector-search.md) (vector search). This RFC reuses its model: a lazy, local, derived index that is reconciled against rows.
**Upstream/prior art:**
- [tantivy](https://github.com/quickwit-oss/tantivy) 0.27 is the inverted index and BM25 engine adopted here.
- PostgreSQL `tsvector`/`gin` defines the SQL surface.
- [ParadeDB](https://github.com/paradedb/paradedb) `pg_search` showed the BM25-in-SQL ergonomics. It was not adopted: it is a Postgres extension, not an embeddable engine.

---

## 1. Overview

GuardianDB already had Postgres full-text search semantics in `src/sql/fts.rs` and `src/relational/fts.rs`: `tsvector`/`tsquery`, `to_tsvector`, `@@`, `ts_rank`, `ts_headline`, and 28 text-search configurations. What it lacked was any index:

1. **`CREATE INDEX … USING gin (tsv)` was a no-op in practice.** It built the engine's ordered btree over whole tsvector values, so every `@@` ran a full scan with a per-row match.
2. **Expression indexes were rejected** (`0A000`), so `USING gin (to_tsvector('english', body))` failed.
3. **`GENERATED ALWAYS AS (…) STORED` was parsed and silently ignored.** A generated `tsv` column stayed NULL.
4. **Native stores (document, kv, graph, vector) had no text search at all.**

This RFC closes the first three and adds native text search for document stores.
Native text search for kv, graph, and vector stores remains follow-up work.

## 2. Scope boundaries

- **No replicated index structure.** The tantivy index is never gossiped or serialized into the oplog. Rows replicate as data, and each node derives its own index. As in RFC 0005, rebuilding from rows is the correctness anchor.
- **No new SQL store type.** The index is attached to the catalog `Index` record (`method = 'gin'`).
- **Postgres surface first.** Standard `@@` and `ts_rank` keep exact Postgres semantics, and the index only selects candidates. The BM25 and query-language extras are GuardianDB-specific functions with a `guardian_` prefix.

## 3. Architecture

### 3.1 One analyzer

tantivy's tokenizers and stemmers are never used. The SQL tokenizer is the only analyzer: compound URL, email and hyphenated-word rules, a hand-rolled Porter stemmer for `english`, rust-stemmers for the other languages, and synonym/thesaurus dictionaries. It lives in `src/text/analyzer.rs` behind the `text-analysis` feature.

- **SQL indexes** pass tantivy pre-tokenized lexemes taken directly from the `tsvector`: one token per (lexeme, position), sorted by position. A lexeme with no positions becomes a single token, so the fieldnorm is Σ positions.
- **Native stores** wrap the same analyzer as a tantivy `Tokenizer` that reports byte offsets. This is what snippets need.
- **`ANALYZER_VERSION`** is bumped on any change to tokenization or stemming. A bump forces every persisted index to rebuild.

### 3.2 Query AST with two evaluators

`FtsQuery` has terms, phrases, prefixes, fuzzy terms (edit distance ≤ 2), AND/OR/NOT, boosts, and `field:` scoping (stores only). A `tsquery` lowers into it. There are two evaluators:

- **(a) an exact per-document evaluator** over lexeme lists. It powers `apply_where`, plans that don't use the index, transaction-private rows, and the in-memory delta.
- **(b) a compiler to tantivy queries**, mapped as follows:

| `FtsQuery` | tantivy query |
|---|---|
| Term | `TermQuery` |
| Phrase of 2+ terms | `PhraseQuery::new_with_offset` |
| Phrase of 1 term | `TermQuery` |
| Prefix | `InvertedIndexRangeQuery`, which has no expansion cap |
| Fuzzy | `FuzzyTermQuery` with transpositions costing 1 |
| AND/OR/NOT | `BooleanQuery` |
| Pure negation | `AllQuery` + `MustNot` |

**Leaf analysis.** Terms and phrase words go through the index analyzer, so they are stemmed like the indexed text. Prefix and fuzzy leaves are only lower-cased, never stemmed, and they match against the indexed (stemmed) lexemes: `jump*` matches `jump` (from "jumps", "jumping"), and `runing~1` matches the stem `run` only if it is within the distance. Both evaluators behave identically here.

**Phrase under negation.** tantivy 0.27's `Exclude` probes its exclusion scorer with `seek_danger` for targets below the scorer's current document, which `PhraseScorer` rejects with a `debug_assert!` (release builds answer correctly). A phrase inside a `MustNot` subtree is therefore compiled as a two-arm `Should` union of itself; the union scorer uses the default, target-agnostic `seek_danger`, and scores do not matter under `MustNot`.

**Empty documents.** A row whose lexeme list is empty is still indexed as a zero-token document, so a pure negation matches it, as in the exact evaluator. A SQL NULL has no document at all.

Planner hooks only return a superset of candidates. The complete WHERE clause is always re-applied, so results with the index are identical to a full scan.

### 3.3 BM25 that is the same with and without the index

The per-row score mirrors tantivy's scorer tree exactly:

| Node | Score |
|---|---|
| Term | `Bm25Weight::for_one_term(df, N, avgdl).score(fieldnorm_id, tf)` |
| Phrase | `Bm25Weight::for_terms(all terms)` scored on the phrase frequency |
| Prefix, fuzzy, all | `1.0` |
| Boolean | Sum of the matching children |
| Boost | Multiplies the child's score |

Statistics come from a custom `Bm25StatisticsProvider`. It takes the committed searcher's statistics and adds the in-memory delta. Deleted docs count until they are merged, as in tantivy itself. It clamps `df ≤ N` and guards the `N = 0` case.

Both the index path and the per-row path use the same snapshot. As a result, `TopDocs` gives an exact top-k, and `SET enable_indexscan = off` produces identical results. `ts_rank` stays the Postgres formula, computed over the candidate rows.

### 3.4 Change detection and the write path

**Change detection.**
- Row versions repeat: a re-insert or a primary-key relocation restarts at 1, and concurrent peer writes can collide. The index therefore keys change detection on `BLAKE3(indexed source)`, truncated to a u64.
- Reconcile diffs `(rid, hash)` against the loaded table view, so local writes, peer replication, TRUNCATE and catalog changes are all picked up without event wiring.
- The same flaw in RFC 0005's ANN fingerprint shortcut is fixed by the shared `LoadedTable::fingerprint()`.

**Write path.**
- Changed docs go into an in-memory delta and are queued to a process-wide background committer.
- Searches merge committed hits minus delta-shadowed rids with delta docs matched by evaluator (a).
- A commit runs at 4096 delta rows (`DEFAULT_DELTA_COMMIT_ROWS`), on VACUUM (`FtsRuntime::flush_all`) and on `Database::close()`. Statements never fsync.
- **Bulk build.** A cold index (nothing known yet) whose first reconcile has at least 4096 changes skips the delta: the ops are applied to the writer in chunks of 4096 and committed synchronously before the statement continues.
- Writers use 1 indexing thread, 1 merge thread and a 32 MB memory budget. An LRU cap keeps at most 8 writers open (`set_max_open_writers`); a cold writer is closed through `wait_merging_threads` on the committer thread, never dropped implicitly.
- Native store indexes are additionally committed by a 500 ms debounce task (`COMMIT_DEBOUNCE`) and synchronously on store `close()`.
- The SQL reconcile is a full diff of the statement's table view against the known `(rid, hash)` map. With the view fingerprint unchanged it is skipped ("reconcile fast"). Otherwise its cost is linear in the table size even for one changed row: ≈40 ms for the engine diff at 100k rows, ≈0.5–0.7 s end to end once the view fingerprint and per-row source hashes are included (see §8).

### 3.5 Persistence and identity

- **Directory.** With an index directory set, the index uses `MmapDirectory`. Otherwise it uses `RamDirectory` and is rebuilt per process.
- **Commit payload.** `{format, analyzer_version, spec_hash, fingerprint, rows}`. Any mismatch wipes and rebuilds the index, taking the writer lock first.
- **`spec_hash`.** Covers the table's storage collection (`__gdb_sql_rows_<table oid>`, which a table rename keeps), the index kind (column or expression), the column ordinal and type, the canonical expression with the column replaced by its ordinal (which carries the config), and the content of the text-search dictionaries (synonym and thesaurus entries, order-independent). Index, table and column names are excluded, so a rename keeps the index. The engine adds the field count and the snippet config to the payload identity.
- **Store indexes.** The identity of a native index is `(config, field paths)`. Boosts and `store_on_disk` are not part of it: a boost change swaps the query tables but keeps the engine.
- **Shared handles.** Index handles live in a process-wide registry keyed by canonical directory, so several `Database` instances share one writer.
- **Collisions and stale indexes.** Slots are keyed by `(oid, spec_hash)`, because index oids are allocated locally and the catalog is last-writer-wins. Slots and directories are swept against the catalog on load, which removes indexes a peer dropped.
- **Encryption.** Stores with a payload codec default to a RAM index, because an index on disk holds plaintext. Opting in is explicit: `store_on_disk = Some(true)`.

### 3.6 Transactions

The shared index never sees uncommitted data. A statement passes the rids the transaction has changed so far (from the session overlay and from earlier writes in the same statement) as an exclusion set. Those rows are evaluated exactly. If the transaction truncated the table, the hook declines and the query runs a full scan.

## 4. SQL surface

```sql
CREATE INDEX docs_tsv ON docs USING gin (tsv);                              -- tsvector column
CREATE INDEX docs_body ON docs USING gin (to_tsvector('english', body));    -- expression index
CREATE TABLE d (body text,
  tsv tsvector GENERATED ALWAYS AS (to_tsvector('english', body)) STORED);  -- generated column

SELECT * FROM docs WHERE tsv @@ to_tsquery('english', 'fat & (cat | rat)');
SELECT id, guardian_fts_score(tsv, '"quick brown" fox~1 jump*') AS s
  FROM docs WHERE guardian_fts_match(tsv, '"quick brown" fox~1 jump*')
  ORDER BY s DESC LIMIT 10;
```

**Index rules.**
- Rejected with `0A000`: UNIQUE, INCLUDE, partial and multi-column gin indexes; a non-constant configuration or a non-column argument in `to_tsvector(…)`; any other index expression.
- Rejected with `42P17`: one-argument `to_tsvector` in an index expression (it depends on `default_text_search_config`, so it is not IMMUTABLE).
- Rejected with `42804`: `to_tsvector('<config>', col)` where `col` is not `text`, `varchar`, `char` or `citext`.
- Rejected with `42704`, as in PostgreSQL: an unknown text-search configuration, or an operator class other than `tsvector_ops`.
- Rejected with `22023`: any storage parameter other than `fastupdate` and `gin_pending_list_limit`, which are accepted and ignored.
- A gin index on any other type keeps the old btree behaviour.

**GUCs.** `guardian.enable_fts_index` turns the index path off. `enable_indexscan = off` also disables it.

**Top-k.** `ORDER BY guardian_fts_score(target, q) DESC LIMIT k` (with or without a match conjunct, also through a select-list alias) asks tantivy for `max(2k, 16)` hits. The candidates are re-filtered by the full WHERE clause and scored exactly. The loop stops when the k-th surviving score is strictly above a bound: tantivy's lowest fetched score plus a float margin (`s + |s|·1e-3 + 1e-6`), or `0` once every match has been fetched (rows outside the candidates are then non-matches and score `0`). Otherwise the fetch size doubles. If every match has been fetched and fewer than `k` rows score above zero, the hook declines and the statement runs the full scan (or the match candidates, when a match conjunct exists), so NULL and zero-score rows sort exactly as without the index.

**EXPLAIN.** EXPLAIN runs the same hooks (it reconciles the index) and reports one note:
- `Fts Index Scan using <index> on <table> (candidates N, delta D, <reconcile>)`;
- `Fts Top-K Scan using <index> on <table> (k K, fetched F, candidates N, delta D, <reconcile>)`;
- `Seq Scan on <table> (fts abandoned: <reason>)` when the hook declines after trying (index error, a table truncated in the transaction, too few positive scores for top-k).

`<reconcile>` is `reconcile fast` (fingerprint matched), `reconcile unchanged`, `reconcile +A ~U -R`, `bulk build N` or `reconcile skipped`.

**Error codes.** Query-time errors from the guardian query language use `42601` (syntax), `0A000` (phrase slop and other recognised but unsupported constructs) and `22023` (fuzzy distance above 2, unknown field). Generated columns add `428C9`. No full-text code path ever raises `42883` or `42P01`, so a failure never routes the statement to the Postgres sidecar. `42704` appears only where PostgreSQL itself raises it (unknown configuration or operator class). An index failure at query time (tantivy or I/O error, writer lock held by another process) fails open to the sequential scan with a `Seq Scan (fts abandoned: …)` note.

## 5. Native document-store API

```rust
use guardian_db::traits::{DocumentStore, FullTextSearch, SearchOptions, TextField, TextIndexSpec};

let store = db.docs("notes", None).await?;
let fts = store.full_text().expect("fts-index feature");
fts.ensure_text_index(
    TextIndexSpec::new("notes", "english")
        .field(TextField::new("/title").boost(2.0))
        .field(TextField::new("/body")),
).await?;
let hits = fts
    .search("notes", "title:rust AND async*", SearchOptions::default().limit(20).snippets(true))
    .await?;
```

The `FullTextSearch` trait also has `drop_text_index`, `text_indexes` and `text_index_stats`. `SearchOptions` carries `limit` (default 10), `offset`, `with_documents` and `snippets` (`<b>…</b>`, HTML-escaped, per matching field). Hits are BM25-ranked, ties broken by key.

**Fields.** A field is an RFC 6901 JSON pointer. Strings are indexed, arrays of strings are joined with spaces, and any other value contributes nothing. In queries a field is named by its pointer with the leading `/` dropped and `/` replaced by `.` (`/meta/tags` → `meta.tags`), or by its last segment (`tags`) when no other field of the index shares it. Paths that are not identifiers get no query name. An unknown `field:` is `InvalidArgument`. Unscoped terms search every field, weighted by the boosts.

**Undecodable documents.** Documents are decoded with the store's payload codec and parsed as JSON. A document that cannot be decoded or parsed is indexed as an empty document (it matches only pure negations), so reconcile does not churn on it.

**Index definitions are local.** They are not replicated. Tixim calls `ensure_text_index` on every open, and the call is idempotent.

**Keeping the index current.**
- Local writes are indexed from `add_operation`.
- Peer replication flows through an incremental `refresh_doc_index` keyed on content hashes. It also removes the old full re-download on every remote event.

**Layout.** Each index lives in `<guardian dir>/fts/<namespace id hex>/<index name>/`. SQL indexes live in `<guardian dir>/sql-index/<database>/fts/idx-<oid>-<spec hash>/` when opened through `open_sql`.

## 6. Generated columns

STORED generated columns are computed:
- on INSERT and on INSERT…SELECT;
- on ON CONFLICT DO UPDATE;
- on UPDATE and UPDATE…FROM, after BEFORE triggers;
- on foreign-key CASCADE, SET NULL and SET DEFAULT rewrites;
- in `Database::patch_row`.

**Restrictions.**
- VIRTUAL generated columns are rejected with `0A000`.
- A generation expression that calls a non-immutable function, or references another table or another generated column, is rejected with `42P17`. A subquery is `0A000`, an aggregate `42803`, a window function `42P20`, an unknown column `42703`.
- The value is computed after defaults and BEFORE ROW triggers, and before NOT NULL, CHECK and UNIQUE enforcement (PostgreSQL's order).
- Writing a value other than DEFAULT into a generated column fails with `428C9`.

**DDL interactions.**
- ADD COLUMN backfills existing rows.
- DROP of a column referenced by a generation expression fails with `2BP01` unless CASCADE is given.
- RENAME rewrites references inside generation expressions.

## 7. Known limits / follow-ups

- **Lazy table loading.** On the GuardianDB backend, every statement still decodes the whole table (`generation()` returns `None`). The index saves the per-row matching, `to_tsvector` and sorting work, but not the scan. The fix is to feed SQL derived indexes from per-key document-store deltas and fetch only the candidate rows. ANN would benefit too.
- **Reconcile after a write is O(table).** The first full-text statement after any write recomputes the view fingerprint and the source hash of every row, then diffs the whole known map, even when one row changed. Feeding the index from the per-key write stream would make this O(changed rows).
- **Candidate re-check.** The full WHERE clause is re-evaluated on every candidate, so an expression index pays `to_tsvector` per candidate row. Broad queries (thousands of candidates) spend most of their time there; a `tsvector` column avoids the re-analysis.
- **More Postgres query syntax.** `<->`, `phraseto_tsquery`, `websearch_to_tsquery` and `:*` can be built on the positional index.
- **Phrase slop** (`"…"~N`) returns `0A000` in v1.
- **Index coverage.** UPDATE and DELETE with `@@` don't use the index, and neither do joins.

## 8. Benchmark

Recorded with `examples/fts_index_bench.rs`:

```
cargo run --release --features sql,fts-index --example fts_index_bench -- 100000 10000
# FTS_BENCH_ROWS=1000000 (or a first argument of 1000000) for the 1M-row run
```

**Machine.** AMD Ryzen Threadripper PRO 9995WX (96 cores, `nproc` = 180), 456 GiB RAM, Linux 7.3.6, rustc 1.100.0, release profile, on-disk indexes on the local temp directory. The machine was shared, and repeated runs varied by up to about ±50% on the statement-level numbers. Read them as orders of magnitude.

**Corpus.** Synthetic prose: a 30k-word pseudo-English vocabulary drawn with a Zipf distribution (s = 1.07), 20–120 words per document, about 50 distinct lexemes per document after the `english` analyzer. Seeded, so every run sees the same data. The query mix:
- **term**: a single word of frequency rank 200–2000 (≈900 hits at 100k);
- **and**: a frequent word AND a mid-frequency one (≈230 hits);
- **or**: two mid-frequency words (≈5900 hits).

Latencies are p50 (p95) over 10 queries per kind on the index path and 3–5 on the sequential path.

### 8.1 Index core (`FtsIndex`, no SQL), 100k documents

| Measure | Result |
|---|---|
| Analyze (shared analyzer) | 1.70 s (58.8k docs/s) |
| Bulk build through `reconcile`, incl. commit | 5.78 s (17.3k docs/s) |
| Index size on disk | 15.7 MiB |
| Candidates: term / and / or | 2.6 (6.9) / 0.7 (2.4) / 23 (42) ms |
| BM25 top-10: term / and / or | 0.06 (0.08) / 0.07 (0.10) / 0.15 (0.22) ms |
| Reconcile, 1 changed row of 100k (full diff) | 41 (55) ms |
| Search with a 200-row delta | 1.7 (1.9) ms |
| Commit of 200 delta entries (fsync) | 191 ms |
| Close, then reopen + reconcile 100k unchanged rows | 76 ms, then 0.50 s (vs 5.78 s rebuild) |

### 8.2 End-to-end SQL on `MemoryStorage`, 100k rows

Expression index `USING gin (to_tsvector('english', body))`; seq = `SET enable_indexscan = off`.

| Query | Index | Seq scan | Speed-up |
|---|---|---|---|
| `@@` term | 24 (54) ms | 3431 ms | 141× |
| `@@` and | 6 (29) ms | 3279 ms | 578× |
| `@@` or (≈5.9k matches) | 189 (385) ms | 3135 ms | 17× |
| `guardian_fts_score` top-10 (or) | 54 (83) ms | 3920 ms | 73× |

| Write path / lifecycle | Result |
|---|---|
| First `@@` after CREATE INDEX: bulk build of 100k + commit | 7.7 s |
| `SELECT count(*)`, every row through the pipeline (reference) | 143 ms |
| INSERT of one row | 454 (558) ms |
| Next statement after the INSERT (PK lookup, table reload, no full-text work) | 1319 ms |
| Then `@@`: reconcile `+1` (fingerprint, 100k source hashes, diff) and delta search | 735 (929) ms |
| `flush_all` (commit of 20 delta rows) | 0.23–0.72 s |
| `Database::close()` | 93 ms |
| First query after close (reopen on-disk index + reconcile) | 0.61 s (vs 7.7 s cold build) |

### 8.3 End-to-end SQL on the GuardianDB backend, 10k rows

`open_sql` on a temporary node, rows seeded with direct document-store puts (280 s for 10k, ≈28 ms per replicated put, which is why this part is smaller).

| Query | Index | Seq scan | Speed-up |
|---|---|---|---|
| `@@` term | 89 (103) ms | 264 ms | 2.9× |
| `@@` and | 64 (76) ms | 257 ms | 4.0× |
| `@@` or | 95 (109) ms | 276 ms | 2.9× |
| `guardian_fts_score` top-10 | 89 (120) ms | 336 ms | 3.8× |

| Write path / lifecycle | Result |
|---|---|
| `SELECT count(*)` (reference) | 65 ms |
| First `@@`: bulk build of 10k + commit | 909 ms |
| INSERT of one row / next `@@` (reload + reconcile + delta) | 66 (89) / 81 (112) ms |
| `flush_all` (20 delta rows) / `close()` | 236 / 26 ms |
| First query after close (reopen + reconcile) | 177 ms (vs 909 ms cold build) |

### 8.4 Reading the numbers

- **The index removes the full-text work.** Selective queries are 2–3 orders of magnitude faster than the scan on `MemoryStorage`. What is left is the statement pipeline plus the exact re-check of every candidate: with an expression index that re-check runs `to_tsvector` once per candidate, so the broad `or` query (≈5.9k candidates) costs ≈190 ms against 6–24 ms for the selective ones.
- **BM25 top-k is cheap in the engine** (≈0.1 ms) and adds only the pipeline and the re-check of the ≈20 fetched candidates.
- **On the GuardianDB backend** every statement decodes the whole table from the document store (`generation()` is `None`, §7), so the index saves the full-text work (≈200 ms at 10k) but not the load. Lazy table loading is the follow-up that changes this.
- **Writes are dominated by the engine, not by the index.** After a write the next statement reloads the table (1.3 s at 100k on `MemoryStorage`). The index's own share, ≈0.5–0.7 s, is the O(table) fingerprint and source-hash pass in front of a one-row reconcile (§7). The commit itself (≈0.2–0.7 s, an fsync) runs off the statement path, on the background committer.
- **Restart reuses the index.** Reopening and reconciling 100k unchanged rows takes ≈0.5 s instead of a 7.7 s rebuild.
- **1M rows** were not recorded. At 100k the bulk build takes 7.7 s and a sequential query ≈3.5 s, and both scale linearly, so a 1M run takes tens of minutes, mostly in the sequential reference queries.
