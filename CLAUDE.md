# OpenZeppelin Relayer: agent guide

Rust service (actix-web, tokio) that signs, submits and tracks transactions for EVM, Solana and
Stellar relayers. State lives in Redis or in memory; background work runs through queue backends
(Redis, SQS, RabbitMQ, Pub/Sub). Plugins are TypeScript, run in a Node worker pool (`plugins/`).

Human-facing docs: `README.md`, `CONTRIBUTING.md`, `tests/integration/README.md`,
`plugins/ARCHITECTURE.md`, `src/metrics/README.md`.

## Commands

| Task | Command |
|---|---|
| Fast verify before every PR (fmt, clippy on all targets, tests compile) | `cargo make verify` |
| Run all unit tests (parallel, about 1 minute; what CI runs) | `cargo nextest run --lib` |
| Run unit tests for one module | `cargo nextest run --lib domain::transaction::evm` |
| Run one test | `cargo test --lib test_name -- --nocapture` (substring match on the full path) |
| Redis-backed tests (starts a Redis container on 6379) | `cargo make test-redis` |
| Property tests | `cargo test --test properties` |
| Integration tests (Anvil, Docker) | see `tests/integration/README.md` |

- The toolchain is pinned in `rust-toolchain.toml`; MSRV is `rust-version` in `Cargo.toml`. CI
  checks MSRV with `cargo hack check --rust-version`, so do not use newer std APIs.
- Tests marked `#[ignore = "Requires active Redis instance"]` only run under `cargo make test-redis`
  and in the CI Redis job. If you touch a `*_redis.rs` file, run them.

## Layout

```
src/api          HTTP routes, controllers, middleware (actix-web)
src/domain       Business logic, split per network:
                 domain/relayer/{evm,solana,stellar}, domain/transaction/{evm,solana,stellar}
src/services     External clients: RPC providers, signers (KMS, Vault, Turnkey, CDP), gas, plugins
src/repositories Storage traits with *_in_memory.rs and *_redis.rs implementations
src/models       Shared types; *RepoModel is the stored shape
src/jobs         Job types and handlers (jobs/handlers); status checks live here
src/queues       Queue backends (redis, sqs, rabbitmq, pubsub) and workers
src/bootstrap    Startup: config processing, repository and worker initialization
src/metrics      Prometheus metrics and middleware
config/          Example runtime config; examples/ holds full deployment examples
```

Transaction lifecycle: request job -> prepare/sign -> submission job -> status job (retries until a
final state). Status handlers return `Ok(())` for final states and `Err` to be retried.

## Invariants

Each rule below caused a real bug (PR numbers in brackets). Follow them even when the surrounding
code does not.

### Transaction lifecycle

1. **A nonce or sequence number, once allocated, is burned unless the tx is saved.** Every
   allocation path must end in a save or a queued heal. Counter sync must be able to lower the
   counter (compare-and-set), not only raise it. A gap stalls every later tx (#831, #832, #994).
2. **Save before any external side effect.** Persist signed bytes, hash and attempt record before
   broadcasting; enqueue the status-check job before the request job. Never `serde(skip)` a field
   of a stored model that must survive a restart (#1006, #862, #655, #500).
3. **Unknown is not Failed.** Never mark a tx Failed, rejected or "nonce consumed" because of a
   null receipt, a lagging node, or an RPC/config error. Keep it and retry (#991, #1006, #831).
4. **Change status only through the state machine.** Never write a final status as a shortcut:
   final states stop resubmission, NOOP and hash recovery. Check `valid_until` on every resend path
   (#809, #1006, #612, #862).
5. **Classify RPC errors by typed code** and keep `error.data`. If you must match message text, use
   the shared pattern constants and add a negative test ("unknown transaction" contains "known
   transaction") (#696, #540, #915).

### Storage and concurrency

6. **Never hold a Redis pool connection while calling a method that takes another.** Drop or scope
   `conn` first. Nested acquisition deadlocks when the pool is exhausted (#992, #993). Every Redis
   repository has a test that runs its methods against a pool of size 1.
7. **No read-modify-write on shared state.** Use `INCR`, `pipe().atomic()`, a version-checked Lua
   script, or the DashMap `Entry` API; never get-then-set. Treat a version conflict as a normal
   outcome. Status index moves happen inside the `partial_update` Lua script (#483, #698, #994).
8. **Large integers in stored models are serialized as strings.** Redis Lua's cjson turns big
   numbers into floats. Keep the `*_serializes_as_string` tests passing when adding numeric fields.

### Queues and jobs

9. **Queue behavior must hold on every backend** (Redis, SQS, RabbitMQ, Pub/Sub). A NotFound entity
   is a terminal abort, not a retry. Take the attempt count from the stored `retry_attempt`, not the
   backend's receive count. Worker IDs are unique per process (#807, #892, #816).

### API, plugins, observability

10. **Plugin methods mirror their HTTP route:** reuse the route's ownership checks
    (`ensure_owned_by`), idempotency and error mapping (#1014, #915).
11. **Never log or return RPC URLs unmasked.** Use `utils::url::mask_url`; URLs can contain API keys
    (#916, #918).
12. **Prometheus labels must be bounded:** route patterns (`match_pattern()`) and enums, never raw
    paths, ids or user input. If you rename a metric, update `cmd/prometheus/dashboards/*.json` in
    the same PR (#950).

### Code changes

13. **Adding a field to a config or model struct:** give it `#[serde(default)]` (or an
    Option-aware deserializer) so old configs and stored records still load, then update every
    struct literal, including test helpers and `tests/integration`, plus `openapi.json`, docs and
    examples. `cargo make verify` catches the literals; `cargo check` alone does not (#890, #353).
14. **No `unwrap()` / `expect()` in request or job paths.** Return a typed error.
15. **Tests that touch env vars or global singletons are `#[serial]`.**

## Conventions

- Rust style rules: `.cursor/rules/rust_standards.mdc`.
- Commits and PR titles use Conventional Commits (`fix:`, `feat:`, `chore:`, `docs:`, `refactor:`,
  `test:`, `ci:`); CI checks the PR title. Merges are squash-only.
- Keep PRs single-purpose. Fixes for unrelated flaky tests go in their own PR.
- Network-specific behavior goes in the network's module, not behind `match network_type` in shared
  code, unless the code is already structured that way.
- Tests live next to the code (`#[cfg(test)] mod tests`). For large files, put new tests in a
  sibling file (see `domain/transaction/evm/status.rs` and its `*_tests.rs` modules).

## Before opening a PR

- [ ] `cargo make verify` passes.
- [ ] Touched a `*_redis.rs` file or a Lua script: `cargo make test-redis` passes.
- [ ] Touched nonce, status or broadcast code: re-read invariants 1 to 5.
- [ ] Changed a metric: dashboards updated.
- [ ] Changed config or API shape: `openapi.json`, docs and examples updated.
