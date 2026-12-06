# ADR-075: Opt-in Clock Predicates in WHERE (`relax` mode)

## Status
Accepted

Extends [ADR-065](ADR-065-function-catalog-and-admission.md).

## Context
[ADR-065](ADR-065-function-catalog-and-admission.md) admits `SETTINGS_STABLE_FUNCTIONS` (`now()`, `transaction_timestamp()`, `statement_timestamp()`, etc.) only in the outer `SELECT` list, under `ShapeGate::Recompute`. Every `now()` call inside `WHERE` is rejected (`NonImmutableFunction`) and forwarded to origin, because a predicate whose boundary moves with wall-clock time would become stale without generating WAL/CDC events.

This blocks a common pattern: using PostgreSQL as a TTL-aware key-value store (`SELECT value FROM kv WHERE key = $1 AND expires_at < now()` or `expires_at > now()`, often pre-warmed with `pinned_tables = ["kv"]`), or time-window queries over active rows.

Notice a crucial asymmetry between inequality directions:
- `expires_at > now()` shrinks as time advances, so a population floor could theoretically hold a superset.
- `col < now()` (`expires_at < now()`, `available_at < now()`, or `OR` predicates such as `expires_at IS NULL OR expires_at > now()`) **grows** as time advances: a row inserted with `col` in the future would be excluded by a frozen timestamp floor and later enter the result set silently without any CDC event.

Freezing `now()` to a timestamp at population time is therefore unsound for `<` and `OR` predicates. Instead, **relaxing** (dropping) the clock conjunct from population, CDC maintenance, and subsumption — while keeping the full original predicate in `serve_shape` under `ShapeGate::Recompute` — handles all comparison directions (`<`, `<=`, `>`, `>=`, `OR`) uniformly, provided population row count is bounded.

## Decision
- **Opt-in configuration (`[clock_predicates]`, default `off`).**
  - `clock_predicates.mode = "off" | "relax"` (CLI `--clock_predicates_mode`, TOML `[clock_predicates] mode`). Defaults to `off` so upstream behavior is unchanged unless opted in.
  - Optional `clock_predicates.tables = [...]` (CLI `--clock_predicates_tables`): restricts clock predicates to listed `table` or `schema.table` entries using the same matching rules as `allowed_tables`/`excluded_tables`. Omitted or empty admits all tables when `mode != off`.
- **Cacheability scope (`ExprContext::ClockWhere`).**
  - When `mode = "relax"` and the query is a single base-table `SELECT` without CTEs on an allowed table, top-level `WHERE` conjuncts containing a zero-arg builtin clock call (`now()`, `transaction_timestamp()`, `statement_timestamp()`) are admitted in `ExprContext::ClockWhere`.
  - Subqueries inside a clock conjunct are rejected so no extra table reference can hide inside a relaxed conjunct. Non-clock `STABLE` functions (e.g. `pg_backend_pid()`, `to_char()`) and `VOLATILE` functions remain rejected. `HAVING`, `ORDER BY`, `JOIN ON`, derived tables, CTEs, subqueries, and set operations never admit clock calls.
- **Serve vs. population/CDC split.**
  - `serve_shape` keeps the original SQL with `now()`. Because `query_tree_has_stable_call` detects `now()`, `ShapeGate::Recompute` is forced automatically — disabling both MV materialization and in-process `ResultMemo`, so every hit re-evaluates `now()` on the cache database.
  - The writer strips top-level clock conjuncts into `relaxed` (`query_clock_predicates_relax`) and uses `relaxed` for `subsumption_check`, `subsumption_pending_parent`, `update_queries_register`, `population`, `ReadFacts`, generation stamping (`subsumed_ready_mark`), and CLOCK second-chance bumps (`cache_query_generation_bump`).
  - `max_limit` and `mv_limit` are forced to `None` when `relaxed` is present so rows ageing across the clock boundary cannot shrink a capped top-N population.
- **Bounded-population guardrail (`ClockPredicateUnbounded`).**
  - Relaxing a clock conjunct without bounds would load an entire large table. When `relaxed` is present and no Ready or populating subsumption parent covers it (such as `pinned_tables = ["kv"]`), the writer admits the query only if the remaining non-clock predicates fix every primary-key column via `Equal` or `InSet` (Cartesian product `<= 64` combinations, or `Empty`). Otherwise registration fails cleanly with `CacheError::ClockPredicateUnbounded` and the read forwards to origin.
- **In-transaction fail-closed.**
  - Inside an explicit transaction block (`TransactionStatus::InTransaction`), PostgreSQL's `now()` returns `transaction_timestamp()` (origin's transaction start time), which can differ arbitrarily from the cache database's wall clock. `CacheableQuery::has_clock_where` marks such queries so `transaction_serve_check` forwards them to origin whenever inside a transaction block.
- **Phase 2 roadmap (future).**
  - A future `sliding_window` mode can add frozen lower-bound `t_floor` population with periodic generation rollover for unbounded time-series tables (`created_at >= now() - interval '2 hours'`) that do not fit in `pinned_tables`.

## Rationale
- **Relaxation over timestamp freezing** handles `col < now()`, `col > now()`, and `expires_at IS NULL OR expires_at > now()` identically without rollover complexity or stale misses on future-dated rows.
- **Synergy with `pinned_tables` (ADR-023) and `LocalEval` (ADR-027)**: pinning `kv` (`SELECT * FROM kv`) immediately subsumes `WHERE key = $1 AND expires_at < now()` via `relaxed` (`WHERE key = $1`), serving first-ever reads from cache with zero origin round-trips while keeping CDC maintenance in Rust's `LocalEval` fast path.
- **Stamping `relaxed` instead of `bound`** during subsumption and CLOCK bumps ensures rows currently outside the clock predicate (e.g., future `available_at` or not-yet-expired rows) remain stamped under the query's generation so generation GC (ADR-044) does not reclaim them prematurely.
- **Opt-in default `off`** preserves strict fail-closed semantics on clock skew between origin and cache unless the operator explicitly opts in.

## Consequences

### Positive
- TTL-based KV lookups (`WHERE key = $1 AND expires_at < now()` / `> now()`) and `pinned_tables`-backed caches work with full CDC consistency and per-hit expiration on the cache database.
- `pgcache-fit` shares the same `CacheableQuery` analysis surface (default `off`, or configurable via `ClockPredicatesSettings`) with `--no-default-features` intact.

### Negative
- Reads with clock predicates evaluate `now()` against the cache host's wall clock rather than origin's; significant clock skew between origin and cache shifts the effective cutoff by that skew.
- Queries without a covering parent (`pinned_tables`) or primary-key equality/`IN` filter still forward to origin in `relax` mode until `sliding_window` lands.
- Every distinct KV key literal still registers its own `CachedQuery` fingerprint (subsumed without origin population when `pinned_tables` is used, but paying a writer registration on first sight of each key).

## Implementation Notes
- Settings: `src/settings/clock_predicates.rs` (`ClockPredicatesMode`, `ClockPredicatesSettings`), `src/settings/table_filter.rs` (`TableEntry` shared matching), `src/settings/mod.rs`, `src/settings/cli.rs`, `src/settings/toml_file.rs`.
- Catalog & Transform: `src/catalog/function.rs` (`is_clock_predicate_function`), `src/query/constraints/subsume.rs` (`TableRanges::pk_fixed_max_rows`), `src/query/transform/clock_relax.rs` (`query_clock_predicates_relax`, `resolved_query_fixes_primary_key`).
- Cacheability & Proxy: `src/cache/query/cacheability.rs` (`ExprContext::ClockWhere`), `src/cache/query.rs` (`has_clock_where`, `cacheable_with`, `try_new_with`, `classify_with`), `src/proxy/query.rs`, `src/proxy/server.rs`, `src/proxy/connection/{mod,extended,relay,transaction_isolation}.rs` (`TransactionForwardReason::ClockPredicate`).
- Writer: `src/cache/mod.rs` (`ClockPredicateUnbounded`), `src/cache/types.rs` (`CachedQuery::relaxed`), `src/cache/writer/core.rs` (`clock_predicates_mode_for`), `src/cache/writer/registration/{mod,resolve,register,lifecycle,waiting}.rs`, `src/cache/writer/subsumption.rs`, `src/cache/writer/eviction.rs`.
- Tests: unit tests in `src/settings/tests.rs`, `src/cache/query/cacheability.rs`, `src/query/transform/clock_relax.rs`, `src/proxy/query.rs`; integration tests in `tests/clock_predicates_test.rs`.
