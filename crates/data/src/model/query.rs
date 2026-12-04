//! Typed, parameterized query builder for [`Model`] types.

use core::marker::PhantomData;

use crate::persistence::backend::{DatabaseBackend, DbValue};
use crate::persistence::builder::{BuiltQuery, SqlDialect};
use crate::persistence::error::PersistenceError;
use crate::persistence::{OffsetPage, OffsetPageRequest};

use super::Model;
use super::column::{Aggregate, Order};
use super::condition::{Condition, quote_ident};

/// A typed `SELECT` builder for a [`Model`].
///
/// Every value is bound as a parameter and every identifier comes from the
/// model's typed columns or table constant. Build with [`ModelQuery::build`] for
/// inspection/snapshots, or execute with [`ModelQuery::get`],
/// [`ModelQuery::first`], and [`ModelQuery::count`].
///
/// ```
/// use rume_macros::Model;
///
/// #[derive(Model)]
/// #[model(table = "posts", crate = "rume_data::model")]
/// struct Post {
///     #[key]
///     id: i64,
///     title: String,
/// }
///
/// let _query = Post::query()
///     .filter(Post::id.gt(10))
///     .order_by(Post::title.asc())
///     .limit(5);
/// ```
pub struct ModelQuery<M: Model> {
    filters: Vec<Condition>,
    orders: Vec<Order>,
    limit: Option<u64>,
    offset: Option<u64>,
    tenant_scope_satisfied: bool,
    marker: PhantomData<fn() -> M>,
}

impl<M: Model> ModelQuery<M> {
    /// Creates an empty query for `M`.
    pub const fn new() -> Self {
        Self {
            filters: Vec::new(),
            orders: Vec::new(),
            limit: None,
            offset: None,
            tenant_scope_satisfied: false,
            marker: PhantomData,
        }
    }

    /// Adds a condition, combined with the previous filters using `AND`.
    #[must_use]
    pub fn filter(mut self, condition: Condition) -> Self {
        self.filters.push(condition);
        self
    }

    /// Adds an `ORDER BY` term.
    #[must_use]
    pub fn order_by(mut self, order: Order) -> Self {
        self.orders.push(order);
        self
    }

    /// Eagerly loads a relationship after fetching rows.
    ///
    /// The returned [`EagerQuery`](super::EagerQuery) batches the child query
    /// for every parent row instead of loading per parent.
    #[must_use]
    pub fn with<R: super::EagerLoad<M>>(self, relationship: R) -> super::EagerQuery<M, R> {
        super::EagerQuery::new(self, relationship)
    }

    /// Sets the `LIMIT` (replacing any previous limit).
    #[must_use]
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Sets the `OFFSET` (replacing any previous offset).
    ///
    /// A limit must also be set; `build` rejects a bare offset because SQLite
    /// requires `LIMIT` with `OFFSET`.
    #[must_use]
    pub fn offset(mut self, offset: u64) -> Self {
        self.offset = Some(offset);
        self
    }

    /// Adds the tenant predicate for a tenant-scoped model.
    ///
    /// # Errors
    /// Returns an error when the model declares no tenant column.
    pub fn for_tenant(mut self, scope: &super::TenantScope<M>) -> Result<Self, PersistenceError> {
        let condition = M::tenant_condition(scope.tenant_id()).ok_or_else(|| {
            PersistenceError::QueryFailed(format!("model '{}' has no tenant column", M::TABLE))
        })?;
        self.filters.push(condition);
        self.tenant_scope_satisfied = true;
        Ok(self)
    }

    /// Explicitly bypasses the tenant-scope requirement.
    ///
    /// Intended for administrative jobs and migrations. The caller owns the
    /// isolation decision.
    #[must_use]
    pub fn unscoped(mut self) -> Self {
        self.tenant_scope_satisfied = true;
        self
    }

    fn require_tenant_scope(&self) -> Result<(), PersistenceError> {
        if M::TENANT_COLUMN.is_some() && !self.tenant_scope_satisfied {
            return Err(PersistenceError::QueryFailed(format!(
                "model '{}' requires tenant scope: call for_tenant(...) or unscoped()",
                M::TABLE
            )));
        }
        Ok(())
    }

    /// Compiles this query for `dialect` without executing it.
    pub fn build(&self, dialect: SqlDialect) -> Result<BuiltQuery, PersistenceError> {
        self.require_tenant_scope()?;
        if M::COLUMNS.is_empty() {
            return Err(PersistenceError::QueryFailed(format!(
                "model '{}' declares no columns",
                M::TABLE
            )));
        }

        let mut sql = String::from("SELECT ");
        for (index, column) in M::COLUMNS.iter().enumerate() {
            if index > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&quote_ident(dialect, column)?);
        }
        sql.push_str(" FROM ");
        sql.push_str(&quote_ident(dialect, M::TABLE)?);

        let mut params = Vec::new();
        self.write_filters(dialect, &mut params, &mut sql)?;
        self.write_orders(dialect, &mut sql)?;
        if let Some(limit) = self.limit {
            let limit = i64::try_from(limit).map_err(|err| {
                PersistenceError::QueryFailed(format!("LIMIT {limit} exceeds i64::MAX: {err}"))
            })?;
            sql.push_str(" LIMIT ");
            push_placeholder(&mut sql, dialect, params.len());
            params.push(DbValue::Int(limit));
        }

        if let Some(offset) = self.offset {
            if self.limit.is_none() {
                return Err(PersistenceError::QueryFailed(
                    "OFFSET requires LIMIT".to_string(),
                ));
            }
            let offset = i64::try_from(offset).map_err(|err| {
                PersistenceError::QueryFailed(format!("OFFSET {offset} exceeds i64::MAX: {err}"))
            })?;
            sql.push_str(" OFFSET ");
            push_placeholder(&mut sql, dialect, params.len());
            params.push(DbValue::Int(offset));
        }

        Ok(BuiltQuery::new(sql, params))
    }

    /// Executes the query and hydrates every matching row.
    pub async fn get<B: DatabaseBackend + ?Sized>(
        &self,
        backend: &B,
    ) -> Result<Vec<M>, PersistenceError> {
        let dialect = SqlDialect::from_str_name(backend.dialect())?;
        let query = self.build(dialect)?;
        let rows = backend.fetch_all(&query.sql, &query.params).await?;
        rows.iter().map(M::from_row).collect()
    }

    /// Executes the query with `LIMIT 1` and hydrates the first matching row.
    pub async fn first<B: DatabaseBackend + ?Sized>(
        &self,
        backend: &B,
    ) -> Result<Option<M>, PersistenceError> {
        let dialect = SqlDialect::from_str_name(backend.dialect())?;
        let mut query = self.clone();
        query.limit = Some(1);
        let query = query.build(dialect)?;
        match backend.fetch_optional(&query.sql, &query.params).await? {
            Some(row) => M::from_row(&row).map(Some),
            None => Ok(None),
        }
    }

    /// Counts matching rows, ignoring `ORDER BY` and `LIMIT`.
    pub async fn count<B: DatabaseBackend + ?Sized>(
        &self,
        backend: &B,
    ) -> Result<u64, PersistenceError> {
        self.require_tenant_scope()?;
        let dialect = SqlDialect::from_str_name(backend.dialect())?;
        let mut sql = String::from("SELECT COUNT(*) FROM ");
        sql.push_str(&quote_ident(dialect, M::TABLE)?);

        let mut params = Vec::new();
        self.write_filters(dialect, &mut params, &mut sql)?;

        let Some(raw) = backend.query_scalar_params(&sql, &params).await? else {
            return Ok(0);
        };
        raw.parse::<u64>()
            .or_else(|_| raw.parse::<i64>().map(|value| value.max(0) as u64))
            .map_err(|err| {
                PersistenceError::QueryFailed(format!(
                    "failed to parse COUNT(*) result '{raw}' as an integer: {err}"
                ))
            })
    }

    /// Returns whether any row matches.
    pub async fn exists<B: DatabaseBackend + ?Sized>(
        &self,
        backend: &B,
    ) -> Result<bool, PersistenceError> {
        self.require_tenant_scope()?;
        let dialect = SqlDialect::from_str_name(backend.dialect())?;

        let mut sql = String::from("SELECT EXISTS(SELECT 1 FROM ");
        sql.push_str(&quote_ident(dialect, M::TABLE)?);
        let mut params = Vec::new();
        self.write_filters(dialect, &mut params, &mut sql)?;
        sql.push(')');

        let raw = backend.query_scalar_params(&sql, &params).await?;
        Ok(matches!(raw.as_deref(), Some("1" | "true" | "t")))
    }

    /// Executes one aggregate over the filtered rows.
    ///
    /// `V` is the Rust type to parse the scalar result into, so callers choose
    /// `i64` for sums/counts and `f64` for averages.
    pub async fn aggregate<B, V>(
        &self,
        backend: &B,
        aggregate: Aggregate,
    ) -> Result<Option<V>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
        V: std::str::FromStr,
        V::Err: std::fmt::Display,
    {
        self.require_tenant_scope()?;
        if aggregate.table() != M::TABLE {
            return Err(PersistenceError::QueryFailed(format!(
                "aggregate references table '{}' but the query targets '{}'",
                aggregate.table(),
                M::TABLE
            )));
        }

        let dialect = SqlDialect::from_str_name(backend.dialect())?;
        let mut sql = String::from("SELECT ");
        aggregate.render(dialect, &mut sql)?;
        sql.push_str(" FROM ");
        sql.push_str(&quote_ident(dialect, M::TABLE)?);

        let mut params = Vec::new();
        self.write_filters(dialect, &mut params, &mut sql)?;

        match backend.query_scalar_params(&sql, &params).await? {
            Some(raw) => raw.parse::<V>().map(Some).map_err(|err| {
                PersistenceError::QueryFailed(format!(
                    "failed to parse aggregate result '{raw}': {err}"
                ))
            }),
            None => Ok(None),
        }
    }

    /// Counts matching rows and fetches one offset page.
    ///
    /// Runs two queries (count then page); use a transaction on the caller side
    /// when a consistent snapshot matters.
    pub async fn paginate<B: DatabaseBackend + ?Sized>(
        &self,
        backend: &B,
        request: OffsetPageRequest,
    ) -> Result<OffsetPage<M>, PersistenceError> {
        let total = self.count(backend).await?;
        let items = self
            .clone()
            .limit(request.limit())
            .offset(request.offset())
            .get(backend)
            .await?;
        Ok(OffsetPage::new(items, total, &request))
    }

    fn write_filters(
        &self,
        dialect: SqlDialect,
        params: &mut Vec<DbValue>,
        sql: &mut String,
    ) -> Result<(), PersistenceError> {
        if self.filters.is_empty() {
            return Ok(());
        }
        sql.push_str(" WHERE ");
        for (index, filter) in self.filters.iter().enumerate() {
            filter.validate_table(M::TABLE)?;
            if index > 0 {
                sql.push_str(" AND ");
            }
            filter.render(dialect, params, sql)?;
        }
        Ok(())
    }

    fn write_orders(&self, dialect: SqlDialect, sql: &mut String) -> Result<(), PersistenceError> {
        if self.orders.is_empty() {
            return Ok(());
        }
        sql.push_str(" ORDER BY ");
        for (index, order) in self.orders.iter().enumerate() {
            if order.table != M::TABLE {
                return Err(PersistenceError::QueryFailed(format!(
                    "model order references table '{}' but the query targets '{}'",
                    order.table,
                    M::TABLE
                )));
            }
            if index > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&quote_ident(dialect, order.table)?);
            sql.push('.');
            sql.push_str(&quote_ident(dialect, order.column)?);
            sql.push(' ');
            sql.push_str(order.as_sql_direction());
        }
        Ok(())
    }
}

fn push_placeholder(sql: &mut String, dialect: SqlDialect, bound: usize) {
    match dialect {
        SqlDialect::Postgres => {
            use core::fmt::Write as _;
            let _ = write!(sql, "${}", bound + 1);
        }
        SqlDialect::Sqlite | SqlDialect::MySql => sql.push('?'),
    }
}

impl<M: Model> Clone for ModelQuery<M> {
    fn clone(&self) -> Self {
        Self {
            filters: self.filters.clone(),
            orders: self.orders.clone(),
            limit: self.limit,
            offset: self.offset,
            tenant_scope_satisfied: self.tenant_scope_satisfied,
            marker: PhantomData,
        }
    }
}

impl<M: Model> Default for ModelQuery<M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M: Model> core::fmt::Debug for ModelQuery<M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ModelQuery")
            .field("table", &M::TABLE)
            .field("filters", &self.filters)
            .field("orders", &self.orders)
            .field("limit", &self.limit)
            .finish()
    }
}
