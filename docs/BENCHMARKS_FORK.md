# Fork-only Benchmarks

These cover APIs that exist in this fork but not in upstream `wmaslonek/guardian-db`. They are
kept in separate files and commits so that the rest of the suite can go upstream unchanged.
Everything in [BENCHMARKS.md](BENCHMARKS.md) applies to them too.

| What | Run with |
|---|---|
| Signing and verifying log entries, signed appends | `cargo bench --bench fork_entry_signing_benchmarks` |
| Graph and vector stores | `cargo bench --bench fork_graph_vector_benchmarks` |
| Mixed load on the graph and vector stores | `cargo run -p guardian-bench --release --features fork-stores -- workload graph` (or `vector`) |
| Instruction counts of signing and verifying | `cargo bench -p guardian-bench --features "callgrind fork-stores" --bench cg_fork_entry_signing` |

- The vector store holds opaque bytes and does no similarity search. Search is measured by
  `vector_index_benchmarks`.
- The graph store keeps its data in the event log, so writes slow down as it grows.
