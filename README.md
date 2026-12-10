# Rume

Rume is an explicit, typed, production-ready application shell for [Axum](https://github.com/tokio-rs/axum).

> **Work in progress — not stable.** Rume is pre-1.0 (`0.1.0`, Rust Edition 2024, MSRV `1.96`). Public APIs, configuration schemas, and behavioral contracts may change between releases without notice.

## What Rume provides

Rume is an application shell, not a magic runtime container:

- **Progressive complexity** — start with a minimal Axum-backed app, add typed modules, persistence, and background workers when needed
- **Explicit by construction** — dependencies, transactions, middleware, and lifecycle hooks live in plain Rust code (no classpath scanning, no AOP, no hidden DI container)
- **First-class modules** — bounded domains with encapsulated state, explicit DAG dependencies, route collision checks, and topological startup/shutdown lifecycle
- **HTTP, TLS & real-time** — `RouteSpec` routing with path/query matchers, RFC 9457 Problem Details, OpenAPI v3.1 & Docs UI, native TLS / HTTP/2 / ACME, WebSockets & SSE (`RealtimeHub`), static file serving (`static-embed`), HTTP caching (`ETag` / `304`), and API versioning (`Sunset` / `Deprecation`)
- **Typed configuration & secrets** — layered TOML/env config validated at boot, `secrecy` redaction in logs/diagnostics, and dynamic `SecretProvider` caching/rotation
- **Persistence & storage** — backend traits for SQLite, PostgreSQL, and MySQL with transactional migrations, checksums, rollback ordering, SQL validation (`sqlparser`), and S3 / local object storage
- **Messaging & resilience** — `EventBus`, transactional outbox, background job worker with lease heartbeats and DLQ, cron scheduler, NATS & RabbitMQ brokers, HMAC-signed webhooks, transactional mailer, distributed locks/leader election, circuit breaker (`TrialPermit`), sliding-window rate limiter, and singleflight cache
- **Security & multi-tenancy** — session/API-key/bearer/OIDC auth, CSRF & security headers, tenant-scoped caching/quotas, feature flags, and usage metering
- **Observability** — OpenTelemetry tracing/metrics/logs (`tracing-opentelemetry`, W3C trace propagation, Prometheus/OTLP), PII redaction, and structured health/readiness probes
- **Enterprise & RPC** — optional SAML 2.0, SCIM 2.0, Saga workflows, gRPC (`rume-grpc`), and GraphQL (`rume-graphql`)
- **CLI & developer experience** — `rume` CLI for scaffolding (`new`), diagnostics (`doctor`), live reload (`dev`), one-off app tasks (`task`), OpenAPI export & TypeScript SDK codegen (`openapi`), migrations (`db`, `make:migration`), SQL checks (`sql:check`), route inspection (`list:routes`), manifest inspection (`inspect`), MCP server (`mcp`), AI rules/context/prompts (`ai:rules`, `ai:context`, `ai:prompt`), package scaffolding/testing (`package`), durable workflow operations (`workflow`), IDE integration (`skill install`), codegen (`codegen`, `generate`), and config/env inspection (`config`, `env`, `completions`)

## Quick start

```rust
use rume::Rume;

#[tokio::main]
async fn main() -> Result<(), std::io::Error> {
    Rume::new()
        .get("/", || async { "Hello, Rume!" })
        .run()
        .await
}
```

Or scaffold a new project with the CLI:

```bash
cargo run -p rume-cli -- new my-app --dialect sqlite # or postgres, mysql
```

## Feature flags (`rume`)

Default features: `sqlite`, `password`, `jwt-rsa`, `jwt-ecdsa`, `mfa`, `realtime`,
`http-data`, `tenancy`.

| Feature | Enables |
|---|---|
| `sqlite` | SQLite persistence, migrations, and outbox |
| `postgres` | PostgreSQL persistence, migrations, outbox, and distributed coordination |
| `mysql` | MySQL/MariaDB persistence, migrations, and outbox |
| `redis` | Redis caching, distributed locks/leader election, rate limiting, sessions, and quotas |
| `otel` | OpenTelemetry OTLP/metrics integration in `rume-observability` |
| `testing` | `rume-testing` (`TestApp`, `TestServer`, database/container harnesses) |
| `http-client` | Outbound HTTP client (`rume-http::client`) plus OIDC/JWKS support in `rume-security`; implies `webhooks` |
| `webhooks` | Outbound webhook delivery transport in `rume-messaging` |
| `password` | Argon2id password hashing (`rume-security`) |
| `jwt-rsa` | RSA JWK parsing and RS256/384/512 JWT verification (`rume-security`) |
| `jwt-ecdsa` | ECDSA JWK parsing and ES256/ES384 JWT verification (`rume-security`) |
| `mfa` | TOTP, recovery codes, and WebAuthn helpers (`rume-security`) |
| `realtime` | WebSocket/SSE hub, presence, and tickets (`rume-realtime`) |
| `http-data` | Persistence-backed HTTP helpers: response cache and pagination |
| `tenancy` | Tenant-aware request identity in `rume-http` middleware and cache keys |
| `dns-srv` | DNS SRV service discovery in `rume-http` |
| `nats` | NATS messaging transport in `rume-messaging` |
| `rabbitmq` | RabbitMQ (AMQP) messaging transport in `rume-messaging` |
| `s3` | S3-compatible object storage backend in `rume-data` |
| `tls` | Native TLS (`rustls`) and HTTP/2 server support in `rume-app` and `rume-http` |
| `acme` | Automatic ACME / Let's Encrypt TLS certificate provisioning (implies `tls`) |
| `static-embed` | Embedded static asset serving (`rust-embed`) in `rume-app` and `rume-http` |
| `mailer` | Transactional SMTP emailer and MiniJinja templates in `rume-messaging` |
| `saml` | *(Experimental)* SAML 2.0 assertion parsing & validation via caller-supplied `SamlSignatureVerifier` |
| `scim` | SCIM 2.0 user/group provisioning routes and filters in `rume-http` |
| `enterprise` | *(Experimental)* `saml` + SCIM models and Saga orchestration |
| `grpc` | Optional gRPC server/interceptor integration (`rume-grpc`) |
| `graphql` | Optional GraphQL schema/route integration (`rume-graphql`) |
| `schemars` | JSON Schema generation support in `rume-foundation` |
| `model` | Typed model/query layer and the `#[derive(Model)]`/`Fill` derives |
| `views` | HTML view layer (`rume-views`): trusted markup, layouts, streaming |
| `ui` | Accessible UI primitives (`rume-ui`, implies `views`) |
| `workflow` | Durable, replayable workflows, tenant-scoped runs, and the Saga coordinator (`rume-workflow`) |

Capability bundles are pure unions: `web` (`model` + `views`), `auth`
(`password` + `jwt-rsa` + `jwt-ecdsa` + `mfa`), and `observability` (`otel`).
Enable several at once with `full` (everything except `testing`). A minimal
stateless app can opt out of all backends:

```toml
rume = { version = "0.1", default-features = false }
```

With no default features the facade pulls none of `libsqlite3-sys`, `sqlx`,
`reqwest`, `opentelemetry_sdk`, `argon2`, `rsa`, or `bergshamra`. Cold
`cargo check -j 4` on the development machine:

| Build | Wall time | Target dir |
|---|---|---|
| `-p rume --no-default-features` | 70 s | 553 MiB |
| `-p rume --all-features` | 127 s | 1.5 GiB |

These are `cargo check` artifacts, not a full `cargo build`; the linked
all-features debug build is considerably larger.

## Workspace layout

The framework is a 22-crate acyclic DAG under `crates/`, from low-level
foundation crates up to the `rume` facade.

| Path | Crate / Purpose |
|---|---|
| `crates/foundation/` | `rume-foundation` — errors, config, env/secrets, health state, time, utilities |
| `crates/observability/` | `rume-observability` — W3C trace context, OTel layer, metrics registry, Prometheus, redaction |
| `crates/data/` | `rume-data` — SQL backends, migrations, typed models, cache, locks/leader election, object storage |
| `crates/security/` | `rume-security` — auth schemes, RBAC/ABAC, multi-tenancy, CSRF, headers, flags, metering |
| `crates/messaging/` | `rume-messaging` — event bus, outbox, job queue/worker, cron, NATS/RabbitMQ, mailer, webhooks |
| `crates/enterprise/` | `rume-enterprise` — SAML 2.0 and SCIM 2.0 (experimental) |
| `crates/http/` | `rume-http` — routing, extractors, OpenAPI, validation, resilience, caching, static files, TLS |
| `crates/grpc/` | `rume-grpc` — Tonic gRPC mounting and trace propagation |
| `crates/graphql/` | `rume-graphql` — `async-graphql` Axum integration and `AppError` mapping |
| `crates/workflow/` | `rume-workflow` — durable workflows, tenant-scoped runs, and the Saga coordinator |
| `crates/app/` | `rume-app` — `Rume` builder, modules, lifecycle, tasks, inspect/manifest, TLS/ACME |
| `crates/manifest/` | `rume-manifest` — versioned, redacted application manifest consumed by tooling |
| `crates/ai/` | `rume-ai` — MCP protocol types/server and `ai:*` rule/context/prompt renderers |
| `crates/realtime/` | `rume-realtime` — WebSocket/SSE hub, presence, distributed fan-out |
| `crates/views/` | `rume-views` — `html!` markup, layouts, streaming/suspense, live fragments |
| `crates/ui/` | `rume-ui` — accessible, unstyled form/table/dialog primitives on `rume-views` |
| `crates/testing/` | `rume-testing` — `TestApp`/`TestServer`, DB and container harnesses |
| `crates/core/` | `rume` — public facade, feature wiring, integration/container suites |
| `crates/macro/` | `rume-macros` — `html!`, `#[live]`, `FromRow`, `Model`, `Fill`, `HasOpenApiSchema`, `sql_assets!`, `embed_migrations!` |
| `crates/cli/` | `rume-cli` — the `rume` binary |
| `crates/crash/` | `rume-crash` — internal crash-recovery harness (`publish = false`) |
| `crates/xtask/` | `xtask` — workspace automation |
| `apps/docs/` | `rume-docs-site` + docs MCP server |
| `extensions/` | First-party add-ons built on the facade (none ship yet) |
| `skills/rume/` | Agent skill describing the framework conventions |
| `workbench/{simple-api,modular-monolith,multi-instance}/` | Reference applications |
| `fuzz/`, `benchmarks/load/` | Excluded workspaces: fuzz targets and the Goose load harness |

Full documentation lives in [docs/index.md](docs/index.md).

## Why Rume?

| | Raw Axum | Rume | Loco.rs | Pavex |
|---|---|---|---|---|
| Core model | Minimal router + extractors | Axum-compatible shell with explicit modules | Rails-inspired full-stack framework | Compile-time dependency injection |
| Structure | You choose everything | First-class `Module` DAG with fail-closed preflight | Convention-driven MVC | Blueprint-driven wiring |
| Persistence | Bring your own | SQL-first backends + migrations, typed models opt-in | SeaORM by default | Bring your own |
| Background work | Bring your own | Outbox, job queue/worker, cron, brokers | Background workers | Bring your own |
| Production concerns | Compose crates yourself | Auth, tenancy, resilience, observability, ops/dev surfaces | Batteries included | Focused on DI/build |
| Extension style | Crate ecosystem | Facade features + one-way `extensions/` tree | Plugins/generators | Blueprints |

Rume keeps Axum's explicitness (no runtime IoC container, no hidden callbacks)
while adding the operational pieces a production service needs, each opt-in
through Cargo features. Its stateful engines are covered by deterministic
simulation tests and a `SIGKILL` crash-recovery suite, and hot-path overhead is
tracked in [BENCHMARKS.md](BENCHMARKS.md).

## Verification & testing

Requires **Rust 1.96+** (Edition 2024). Building the gRPC crates or
`--all-features` also needs `protoc` (`protobuf-compiler`) on `PATH`.

```bash
# Format + strict Clippy across all workspace targets and features
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings

# Unit, integration, and doc tests
cargo test --workspace --lib --all-features
cargo test -p rume --test integration --all-features
cargo test --workspace --doc --all-features

# Feature-isolated checks (matches CI backend isolation matrix)
for feat in "sqlite,testing" "postgres,testing" "mysql,testing" "redis,testing"; do
  cargo clippy -p rume --all-targets --no-default-features --features "$feat" -- -D warnings
done

# Hot-path Criterion micro-benchmarks
cargo bench -p rume --all-features --bench hot_path

# Continuous fuzzing (requires nightly + cargo-fuzz)
cargo +nightly fuzz run saml_parser -- -max_total_time=30
```

CI (`.github/workflows/ci.yml`) runs `rustfmt`, `clippy` (`-D warnings`), `doc & doctests`, `cargo audit`, MSRV (`1.96`), all-features and feature-isolated backend test matrices (`sqlite`, `postgres`, `mysql`, `redis`), `rume-cli`, `rume-macros`, all three `workbench` apps, and a Docker Compose multi-instance qualification suite. CodeQL runs via `.github/workflows/codeql.yml`.

## Benchmarks & load testing

See [BENCHMARKS.md](BENCHMARKS.md) for measured Criterion hot-path numbers (`raw_axum_router` vs. `ObservabilityLayer`, `CircuitBreaker`, `RateLimiter`, `TenantScopedCache`, 64-task singleflight contention), the `workbench` multi-instance system baseline, and the Goose 80/20 load-testing harness.

## License

MIT
