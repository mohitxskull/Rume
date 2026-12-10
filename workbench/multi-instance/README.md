# workbench-multi-instance

A multi-tenant Rume reference application: one API deployed as several
instances sharing PostgreSQL and Redis. It exercises tenant resolution, bearer
auth, row-level isolation, a background job worker, and a transactional outbox.

## Prerequisites

- Rust 1.96+ (the workspace MSRV)
- Docker (for PostgreSQL and Redis, or bring your own)

## Run

Start the dependencies (PostgreSQL on `127.0.0.1:5433`, Redis on `127.0.0.1:6380`):

```sh
docker compose up -d postgres redis
```

Then run the app (migrations are embedded and applied automatically at boot):

```sh
DATABASE_URL=postgres://postgres:postgres@localhost:5433/workbench \
REDIS_URL=redis://localhost:6380 \
RUST_LOG=info,workbench=debug cargo run -p workbench-multi-instance
```

The server listens on `HOST:PORT` (default `127.0.0.1:8080`). Check it with:

```sh
curl -f http://127.0.0.1:8080/health
```

`config/app.toml` supplies the application name and non-secret defaults;
`.env` supplies secrets and environment-specific URLs. Environment variables
override file values.

## Two instances

`docker-compose.yml` runs two API containers (`workbench-1` on host port 8081,
`workbench-2` on 8082) against one PostgreSQL and one Redis:

```sh
docker compose up --build
```

Both instances share the same database and Redis, so tenant-scoped data,
background jobs, and realtime fan-out stay consistent across instances.

## Tests

Unit and integration tests use an in-process server:

```sh
cargo test -p workbench-multi-instance
```

The Compose system test needs the running stack and is skipped by default:

```sh
cargo test -p workbench-multi-instance -- --skip compose_system_test
```

## Migrations

Migrations live in `migrations/*.up.sql` / `*.down.sql` and are embedded with
`rume::embed_migrations!` (`src/migrations.rs`). Rume applies pending
migrations on startup (`auto_migrate`), and the CLI can inspect or roll them
back:

```sh
rume db status
rume db migrate
rume db rollback
```
