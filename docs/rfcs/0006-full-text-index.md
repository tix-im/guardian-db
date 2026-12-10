# Guardian Full-Text Index: tantivy-backed `gin`, BM25 Extras, Generated Columns and Store Search

**Status:** in progress. Feature `fts-index` (+ `text-analysis`, which `sql` pulls in). Generated columns ship under `sql`.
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

This RFC closes all four.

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
- A commit runs at 4096 delta rows, after a bulk build, on VACUUM and on `close()`. Statements never fsync.
- Writers use 1 indexing thread and 1 merge thread. An LRU cap keeps at most 8 writers open.

### 3.5 Persistence and identity

- **Directory.** With an index directory set, the index uses `MmapDirectory`. Otherwise it uses `RamDirectory` and is rebuilt per process.
- **Commit payload.** `{format, analyzer_version, spec_hash, fingerprint, rows}`. Any mismatch wipes and rebuilds the index, taking the writer lock first.
- **`spec_hash`.** Covers the index kind, column ordinal and type, the canonical expression, the config, and the dictionaries. Names are excluded, so a rename keeps the index.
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
- Rejected with `0A000`: UNIQUE, INCLUDE, partial and multi-column gin indexes.
- Rejected with `42P17`: one-argument `to_tsvector` in an index expression.
- Accepted: the `tsvector_ops` opclass.
- Accepted and ignored: the `fastupdate` and `gin_pending_list_limit` options.
- A gin index on any other type keeps the old btree behaviour.

**GUCs.** `guardian.enable_fts_index` turns the index path off. `enable_indexscan = off` also disables it.

**EXPLAIN.** Notes read `Fts Index Scan using …`, `Fts Top-K Scan …` or `Seq Scan (fts abandoned: …)`.

**Error codes.** New errors use `0A000`, `42601`, `22023`, `42P17` or `428C9`. They never use `42883`, `42704` or `42P01`, so a failure can never route the statement to the Postgres sidecar.

## 5. Native document-store API

```rust
let store = db.docs("notes", None).await?;
let fts = store.full_text().expect("fts-index feature");
fts.ensure_text_index(TextIndexSpec {
    name: "notes".into(), config: "english".into(),
    fields: vec![TextField::new("/title").boost(2.0), TextField::new("/body")],
    store_on_disk: None,
}).await?;
let hits = fts.search("notes", "title:rust AND async*", SearchOptions::default().limit(20)).await?;
```

**Index definitions are local.** They are not replicated. Tixim calls `ensure_text_index` on every open, and the call is idempotent.

**Keeping the index current.**
- Local writes are indexed from `add_operation`.
- Peer replication flows through an incremental `refresh_doc_index` keyed on content hashes. It also removes the old full re-download on every remote event.

**Layout.** Each index lives in `<guardian dir>/fts/<namespace id>/<index name>/`.

## 6. Generated columns

STORED generated columns are computed:
- on INSERT and on INSERT…SELECT;
- on ON CONFLICT DO UPDATE;
- on UPDATE and UPDATE…FROM, after BEFORE triggers;
- on foreign-key CASCADE, SET NULL and SET DEFAULT rewrites;
- in `Database::patch_row`.

**Restrictions.**
- VIRTUAL generated columns are rejected with `0A000`.
- A generation expression that is volatile, or that references another generated column, a subquery or an aggregate, is rejected with `42P17`.
- Writing a value other than DEFAULT into a generated column fails with `428C9`.

**DDL interactions.**
- ADD COLUMN backfills existing rows.
- DROP of a column referenced by a generation expression fails with `2BP01` unless CASCADE is given.
- RENAME rewrites references inside generation expressions.

## 7. Known limits / follow-ups

- **Lazy table loading.** On the GuardianDB backend, every statement still decodes the whole table (`generation()` returns `None`). The index saves the per-row matching, `to_tsvector` and sorting work, but not the scan. The fix is to feed SQL derived indexes from per-key document-store deltas and fetch only the candidate rows. ANN would benefit too.
- **More Postgres query syntax.** `<->`, `phraseto_tsquery`, `websearch_to_tsquery` and `:*` can be built on the positional index.
- **Phrase slop** (`"…"~N`) returns `0A000` in v1.
- **Index coverage.** UPDATE and DELETE with `@@` don't use the index, and neither do joins.

## 8. Benchmark

To be recorded from `examples/fts_index_bench.rs`.
