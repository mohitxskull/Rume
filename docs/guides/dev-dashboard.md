---
title: Dev dashboard
description: The rume dev supervisor, dashboard panels, dev-only endpoints, and local infrastructure provisioning.
tags: [dev, dashboard, supervisor, infrastructure, cli, live-reload]
crate: tooling
capability: dev
version: 0.1
summary: rume dev builds and supervises the application by role, watches source paths, runs migrations, provisions isolated local infrastructure, and serves a dashboard that proxies dev-only application endpoints. The /_rume/dev surface is token-authenticated, refuses to mount in production, and records a bounded ring of request traces.
---

# Dev dashboard

`rume dev` is the live-reload development loop: it builds the application,
supervises one or more roles, watches files, provisions local services, and
serves a dashboard.

## Command

```bash
rume dev [--bin <name>] [--watch <path>]... [--no-migrate] \
  [--debounce-ms 300] [--role server,worker,scheduler,relay] \
  [--infra auto|docker|none] [--keep] [--fresh] [--stale-after 7d] \
  [--no-ui] [--ui-addr 127.0.0.1:9400] [--app-addr <addr>]
```

`--app-addr` defaults to `HOST`/`PORT` from the project's `.env`, else
`127.0.0.1:3333` (the same default as `rume new`).

By default it watches `src`, `config`, `migrations`, `sql`, and `Cargo.toml`
using a debounced polling watcher (no OS notification dependency). A change
rebuilds and restarts the supervised stack; if the build fails, the running
server keeps serving until the next change. Pending migrations run before the
first boot unless `--no-migrate` is set.

## Supervisor

`--role` accepts `server`, `worker`, `scheduler`, and `relay` (repeatable or
comma-separated; default `server`). Children receive both `RUME_ROLE` and
`--rume-role=<role>`. Non-server roles run without binding HTTP. Ctrl-C drains
children in order; a crash loop stops the dev server with a report.

## Dashboard

With the UI enabled (default), the dashboard listens on `--ui-addr`:

- `GET /` serves the embedded dashboard page.
- `GET /api/logs` returns the CLI-side child-process log ring.
- `GET /api/*` proxies to the application's `/_rume/dev/*` endpoints.

Only `GET` is proxied, and the dev bearer token stays in the CLI process: the
browser only talks to the dashboard origin.

## Dev endpoints

The application-side surface is opt-in via `RumeBuilder::dev` and lives at
`/_rume/dev` by default:

| Endpoint | Contents |
|---|---|
| `/_rume/dev` | Index of mounted endpoints. |
| `/_rume/dev/manifest` | Redacted application manifest. |
| `/_rume/dev/info` | Service, Rume version, environment, role, build, PID, uptime, availability, lifecycle. |
| `/_rume/dev/health` | Availability, lifecycle, and the health-check report. |
| `/_rume/dev/traces?limit=N` | Bounded ring of recent request traces, newest first. |
| `/_rume/dev/probes` | Index of registered diagnostic probes. |
| `/_rume/dev/probes/{name}` | One probe's redacted snapshot. |

`DevConfig` refuses to mount when the environment is production, requires a
token, and rejects a path that is not absolute, is `/`, or contains `..` or `:`.
`DevConfig::from_env` reads `RUME_DEV_TOKEN` and `RUME_DASHBOARD_PATH`
(`RUME_DEV_PATH` is reserved for the framework checkout used by `rume new`).
`rume dev` sets `RUME_DEV_TOKEN` for its child processes. Request traces carry method, path, status, duration,
request ID, trace ID, and timestamp only; the manifest is redacted and no
secrets are recorded.

## Infrastructure provisioning

`rume dev` derives an infrastructure plan from the resolved environment and
supports PostgreSQL, MySQL, SQLite, Redis, NATS, and RabbitMQ. Child processes
receive the matching `DATABASE_URL`, `REDIS_URL`, `NATS_URL`, or `RABBITMQ_URL`.

| `--infra` | Behavior |
|---|---|
| `auto` (default) | Reuse reachable services, otherwise start Docker containers, otherwise fall back locally. |
| `docker` | Require Docker-backed services; fail closed when Docker is unavailable. |
| `none` | Never start or probe anything; use the environment as-is. |

Each project path plus git branch gets its own namespace, so worktrees never
share ports or data. State lives in `.rume/dev/<namespace>.json` (mode `0600` on
Unix) and records endpoints and container ids, never credentials. Connection
URLs reach children through their environment only.

## --fresh and stale GC

- `--fresh` discards this namespace's containers and state, then provisions
  from scratch.
- `--keep` leaves provisioned containers running on exit.
- `--stale-after` (default `7d`; accepts `s`, `m`, `h`, `d`) sweeps inactive dev
  namespaces on the next managed run. The active namespace is never swept, the
  sweep is skipped with `--keep` or `--infra none`, and corrupt state files are
  reported and left alone.

## Related

- [Runtime and services](runtime-and-services.md)
- [Ops surface](ops.md)
- [CLI reference](../reference/cli.md)
