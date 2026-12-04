---
title: Data models
description: The optional Model derive, typed columns, composable conditions, and the ModelQuery builder.
tags: [data, models, query-builder, sql, derive]
crate: rume-data
capability: data-models
version: 0.1
summary: With the model feature, rume-data adds a typed layer over its SQL-first persistence. #[derive(Model)] generates table metadata, typed column constants, and find, while ModelQuery composes parameterized SELECTs with filters, ordering, limits, and counts. Raw SQL and sql_assets! remain first-class.
---

# Data models

The `model` feature (facade feature `model`, backed by `rume-data/model`) adds
compile-time checked columns, composable conditions, and a small query builder
on top of `DatabaseBackend` and `FromRow`. Raw SQL and `sql_assets!` remain
first-class and can be mixed freely with models.

## Define a model

```rust
use rume::model::Model;

#[derive(Model)]
#[model(table = "posts")]
struct Post {
    #[key]
    id: i64,
    title: String,
    #[column("view_count")]
    #[default]
    views: i64,
}
```

The struct-level `#[model(table = "...")]` attribute is required. Exactly one
field must be marked `#[key]`; `#[column("...")]` overrides the SQL column name,
and `#[default]` falls back to `Default::default()` when a column is missing or
SQL NULL. `#[model(crate = "...")]` overrides the generated code's runtime path
(default `::rume::model`). Models must be structs with named fields and no
generics.

## Generated items

The derive generates:

- `TABLE`, `COLUMNS`, and `PRIMARY_KEY` constants.
- One typed column constant per field, e.g. `Post::views`.
- `Post::query()`, returning `ModelQuery<Post>`.
- `Post::find(&backend, key)`, returning `Option<Post>`.
- `impl Model` and `impl FromRow`.

Field names `query`, `find`, `TABLE`, `COLUMNS`, and `PRIMARY_KEY` collide with
generated items and are rejected. Table and column identifiers must match
`^[a-zA-Z_][a-zA-Z0-9_]{0,62}$`.

## Typed columns

`Column<T>` carries the field's Rust type, so comparing a column to the wrong
type is a compile error. Comparisons are `eq`, `ne`, `lt`, `le`, `gt`, and `ge`;
`eq(null)`/`ne(null)` become `IS NULL`/`IS NOT NULL`. `is_in`, `is_not_in`,
`is_null`, and `is_not_null` cover the remaining predicates, and `asc`/`desc`
produce `Order` terms.

`Condition` values compose with `and`, `or`, and `negate`, or with the `&`, `|`,
and `!` operators. Every value is bound as a parameter; identifiers are quoted
from the model's typed columns or table constant.

## Querying

```rust
let posts = Post::query()
    .filter(Post::views.gt(100))
    .order_by(Post::id.desc())
    .limit(10)
    .get(&pool)
    .await?;

let one = Post::query().filter(Post::id.eq(7)).first(&pool).await?;
let total = Post::query().filter(Post::title.is_not_null()).count(&pool).await?;
let built = Post::query().filter(Post::id.eq(1)).build(SqlDialect::Postgres)?;
```

`ModelQuery` filters combine with `AND`; `get` hydrates every matching row,
`first` adds `LIMIT 1`, and `count` ignores ordering and limits. `build` compiles
the query without executing it. Placeholders are `$N` for PostgreSQL and `?` for
SQLite and MySQL. A filter or order term that references another table fails
closed instead of rendering.

## Relationships

Relationship fields are explicit handles: nothing loads on field access.
`#[belongs_to]` stores the foreign key on this table; `#[has_one]` and
`#[has_many]` point at children by the parent key. The foreign key defaults to
`<field>_id` for belongs-to and `<parent model>_id` for has relationships, and
can be overridden with `column = "..."` or `foreign_key = "..."`.

```rust
#[derive(Model)]
#[model(table = "blogs")]
struct Blog {
    #[key]
    id: i64,
    title: String,
    #[has_many]
    entries: HasMany<Entry>,
    #[has_one(foreign_key = "featured_blog_id")]
    featured: HasOne<Entry>,
}

#[derive(Model)]
#[model(table = "entries")]
struct Entry {
    #[key]
    id: i64,
    #[column("blog_id")]
    blog: i64,
    #[belongs_to(column = "author_id")]
    author: BelongsTo<User>,
}
```

`BelongsTo::load`, `HasOne::load`, and `HasMany::load` run one query for one
parent; `HasMany::first` limits to a single child. Unset handles return
`None`/an empty list without touching the database.

### Eager loading

`.with(...)` batches a relationship for every parent row: one child query per
relationship, grouped by foreign key, no N+1 queries.

```rust
let blogs = Blog::query()
    .with(Blog::eager_entries())
    .with(Blog::eager_featured())
    .order_by(Blog::id.asc())
    .get(&pool)
    .await?;

for blog in &blogs {
    blog.entries.with_loaded(|entries| {
        // already in memory; no I/O happens here
    });
}
```

`eager_<field>()` is generated for every relationship, loaders chain with
another `.with(...)`, and `EagerQuery` also supports `first`. Eager loading of a
tenant-scoped child mirrors the parent's tenant values and fails closed when the
parent has no tenant column, so it never widens the tenant boundary. `Clone` on
a handle shares its loaded state.

## Limits

`ModelQuery` builds `SELECT` and `COUNT`; inserts and updates go through the
generated `create()` and `update()` builders. Joins are not part of the model
API: use raw SQL or `sql_assets!` for complex reads. `find` requires the key type
to implement `Into<DbValue>`.

## Related

- [Persistence](persistence.md)
- [CLI reference](../reference/cli.md)
- [Testing](testing.md)
