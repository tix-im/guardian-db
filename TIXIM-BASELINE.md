# tixim integration baseline

Branch `tixim-integration`, forked from upstream tag `v0.19.0`
(`d9be447` era; base commit = tag `v0.19.0`). Recorded before any tixim-side
consumption (spec 064-guardian-db-primitive, WP01/T005).

## Toolchain

- rustc 1.93.1 (tixim devshell, `nix develop` at the tixim repo)
- `rust-version` lowered `1.97.0` → `1.93` on this branch; full-workspace
  `cargo check` passes on 1.93.1, so the upstream pin was aspirational —
  no 1.94+ language features are in use.

## Test-suite results

### Default features (`cargo nextest run --no-fail-fast`)

```
Summary [24.534s] 857 tests run: 857 passed, 5 skipped
```

- 0 failures, 0 flaky on this machine (Linux, warm local network).
- The 5 skips are upstream `#[ignore]` tests (iroh-environment-dependent,
  see upstream test docs — expected skips per 064 research audit E022).

### Extended features (`--features sentinel,sql,pgwire`)

```
Summary [25.445s] 1366 tests run: 1366 passed, 10 skipped
```

Recorded on the same toolchain after the dependency-hygiene commit
(Cargo.toml feature wiring only, no code changes). 0 failures, 0 flaky.

## Branch deltas vs v0.19.0

1. `rust-version = "1.93"` (validated, see above).
2. Dependency hygiene:
   - `tempfile` moved to dev-dependencies (all usages are `#[cfg(test)]`).
   - `ratatui` made optional, folded into the `sentinel` feature (only
     `src/bin/guardian-sentinel.rs` uses it; the bin already had
     `required-features = ["sentinel"]`). Default-feature consumers no longer
     pull ratatui.
3. `serde_cbor` (RUSTSEC-2021-0127, unmaintained) is **kept**: it is the
   load-bearing wire + persistence codec (db manifests, ACL manifests,
   direct-channel p2p messages). Swapping the CBOR implementation risks
   byte-level compatibility of stored/replicated data and needs a dedicated,
   test-fenced migration — tracked as a fork issue, not done in WP01.

## Notes for tixim consumers

- Upstream `default = []`; everything heavy (sentinel/sql/pgwire/supabase/
  compute) is opt-in. tix-guardian should enable only what it consumes.
- TLS policy: the build graph is rustls/aws-lc only — `cargo tree -i
  openssl-sys` matches nothing for default or sentinel/sql/pgwire feature
  sets. CAVEAT for the WP01/T003 derivation assertion: `Cargo.lock` DOES
  textually contain `openssl-sys`/`native-tls` entries via `ureq 3.3.0`
  (an optional of the `compute-nn` onnx-download path that tixim never
  enables). A plain lockfile grep therefore false-positives; assert on the
  resolved graph (`cargo tree -e normal -i openssl-sys` failing to match, or
  a `cargo metadata` check for the built feature set) instead.

## Branches

`integration` tracks `origin/main` (upstream) and holds no commits of its own,
only merges of the branches below. Change a feature with
`git loom commit -b <branch>`, and move onto new upstream commits with
`git loom update`.

Stacked branches form a straight line and only the top one is merged into
`integration`. Do not fork two branches off the same feature branch: git-loom
would replay the shared commits twice.

| Branch | Based on | Upstream? |
|---|---|---|
| `fix/clean-shutdown` | `main` | yes |
| `fix/prefix-free-keys` | `fix/clean-shutdown` | yes |
| `fix/guardian-acl-persistence` | `fix/prefix-free-keys` | yes |
| `feat/fts-index` (RFC 0006 + generated columns) | `fix/guardian-acl-persistence` | yes |
| `feat/graph-vector-stores` | `feat/fts-index` | yes |
| `feat/signed-entries` | `main` | yes, after `fix/guardian-acl-persistence` |
| `fix/client-config-discovery` | `main` | yes |
| `fix/hnsw-deadlock` | `main` | yes |
| `test/iroh-cache-stats` | `main` | yes |
| `feat/benchmarks` | `main` | yes |
| `tixim/benchmarks` | `feat/benchmarks` | fork-only; builds only in `integration` |
| `tixim/baseline` | `main` | fork-only |

Once per clone, so that changelog entries and repeated conflicts resolve
themselves:

```sh
git config rerere.enabled true
git config rerere.autoupdate true
echo 'CHANGELOG.md merge=union' >> "$(git rev-parse --git-path info/attributes)"
```
