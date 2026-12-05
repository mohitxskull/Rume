---
title: Persistence
description: Database pools, explicit transactions, embedded migrations, and compile-time SQL assets.
tags: [persistence, database, sqlite, postgres, mysql, migrations, transactions]
crate: rume-data
capability: persistence
version: 0.1
summary: rume-data provides DatabaseConfig, backend types for SQLite, PostgreSQL, and MySQL, and DatabasePool with explicit transaction boundaries. Migrations are embedded with embed_migrations! and run through a Migrator, while sql_assets! compiles .sql files into typed query constants.
---

# Persistence

`rume::persistence` re-exports `rume-data`'s database layer. Enable a backend
feature: `sqlite` (default), `postgres`, or `mysql`.

## Build a pool

```rust
use rume::persistence::config::DatabaseConfig;
use rume::persistence::pool::DatabasePool;
use rume::persistence::sqlite::SqliteBackend;

async fn setup() -> Result<DatabasePool<SqliteBackend>, Box<dyn std::error::Error>> {
    let db_config = DatabaseConfig::new("sqlite://app.db")
        .with_max_connections(5);
    let backend = SqliteBackend::new(&db_config).await?;
    Ok(DatabasePool::new(backend, db_config))
}
```

`DatabaseConfig` carries the URL plus pool sizing, connect timeout, idle
timeout, and auto-migrate settings. `PostgresBackend` and `MysqlBackend`
follow the same shape.

## Queries and transactions

```rust
let count: Option<String> = pool.query_scalar("SELECT count(*) FROM items").await?;
let affected = pool
    .execute_params("DELETE FROM items WHERE id = ?", &rume::params!["1"])
    .await?;

let created = pool
    .transaction(|tx| async move {
        // multiple statements share one transaction
        Ok::<_, rume::persistence::PersistenceError>(())
    })
    .await?;
```

The transaction commits when the closure returns `Ok` and rolls back on `Err`
or panic. Use explicit transactions rather than implicit per-statement ones for
multi-step invariants.

## Migrations

```rust
use rume::persistence::migration::Migrator;

pub fn migrator() -> Migrator {
    rume::embed_migrations!("migrations").with_rume_core("sqlite")
}

async fn migrate(
    pool: &rume::persistence::pool::DatabasePool<rume::persistence::sqlite::SqliteBackend>,
) -> Result<(), Box<dyn std::error::Error>> {
    migrator().run_pending(pool.backend()).await?;
    Ok(())
}
```

Migrations are paired `<version>_<name>.up.sql` / `.down.sql` files checked by
checksum. The runner also exposes `pending_migrations`, `applied_migrations`,
`rollback_last`, `verify_no_pending`, and `verify_applied_checksums`.

From the CLI:

```bash
rume make:migration create_users_table
rume db status
rume db migrate
rume db rollback
rume db seed --path seeds --only users,roles
```

## Choosing a query path

Two paths, with a clear boundary:

- **Runtime-composed SQL** (filters, ordering, pagination, dynamic columns,
  aggregates, tenant predicates, `IN` lists) is built with `sea-query`
  statements and rendered through the dialect-aware `Dynamic*` wrappers in
  `persistence::builder`. The typed model layer (`ModelQuery`, `ModelCreate`,
  `ModelUpdate`) is the reference implementation.
- **Fixed SQL and DDL** live in `.sql` assets loaded with
  `include_str!`/`sql_assets!`.

Hand-written SQL strings are reserved for what `sea-query` cannot express
cleanly (backend DDL, locking clauses, dialect-specific upsert,
`BEGIN IMMEDIATE`). Identifiers are validated before quoting and values are
always bound parameters.

## Compile-time SQL assets

```rust
rume::sql_assets! { pub mod queries from "sql"; }
```

Each `.sql` file becomes a constant usable with the query builder. Dialect
subdirectories (`sql/postgres/...`, `sql/sqlite/...`) are namespaced, and
placeholders are validated per backend.

## Validating SQL

```bash
rume sql:check --path sql
rume sql:check --migrations --dialect postgres --production --strict
rume sql:check --db --format json
```

`--production` enables locking/rewriting DDL lint rules, `--strict` fails on
warnings, and `--db` verifies statements against a live database via `EXPLAIN`.

## Related

- [Configuration](../concepts/configuration.md)
- [Testing](testing.md)
- [CLI](../reference/cli.md)
