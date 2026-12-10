//! Typed, parameterized query builder for [`Model`] types.

use core::marker::PhantomData;

use sea_query::{Asterisk, Expr, ExprTrait, Order as SeaOrder, Query, SelectStatement};

use crate::persistence::backend::QueryExecutor;
use crate::persistence::builder::{BuiltQuery, DynamicSelect, SqlDialect};
use crate::persistence::error::PersistenceError;
use crate::persistence::{OffsetPage, OffsetPageRequest};

use super::Model;
use super::column::{Aggregate, Order, OrderDirection};
use super::condition::{Condition, alias};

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
        let condition = scope.condition()?;
        self.filters.push(condition);
        self.tenant_scope_satisfied = true;
        Ok(self)
    }

    /// Applies the tenant predicate for `tenant_id` and marks the scope satisfied.
    ///
    /// Shared by `for_tenant` and internal callers (writes, relationships) that
    /// already hold a validated tenant ID.
    pub(crate) fn with_tenant_id(mut self, tenant_id: &str) -> Result<Self, PersistenceError> {
        self.filters.push(super::tenant_condition::<M>(tenant_id)?);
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

        let mut stmt = Query::select();
        for column in M::COLUMNS {
            stmt.column(alias(column)?);
        }
        stmt.from(alias(M::TABLE)?);
        self.apply_filters(&mut stmt)?;
        self.apply_orders(&mut stmt)?;

        if let Some(limit) = self.limit {
            i64::try_from(limit).map_err(|err| {
                PersistenceError::QueryFailed(format!("LIMIT exceeds i64::MAX ({limit}): {err}"))
            })?;
            stmt.limit(limit);
        }

        if let Some(offset) = self.offset {
            if self.limit.is_none() {
                return Err(PersistenceError::QueryFailed(
                    "OFFSET requires LIMIT".to_string(),
                ));
            }
            i64::try_from(offset).map_err(|err| {
                PersistenceError::QueryFailed(format!("OFFSET exceeds i64::MAX ({offset}): {err}"))
            })?;
            stmt.offset(offset);
        }

        Ok(DynamicSelect::new(stmt).build(dialect))
    }

    /// Executes the query and hydrates every matching row.
    pub async fn get<E: QueryExecutor>(&self, executor: E) -> Result<Vec<M>, PersistenceError> {
        self.get_with(&executor).await
    }

    async fn get_with<E: QueryExecutor + ?Sized>(
        &self,
        executor: &E,
    ) -> Result<Vec<M>, PersistenceError> {
        let dialect = executor.dialect();
        let query = self.build(dialect)?;
        let rows = executor.fetch_all(&query.sql, &query.params).await?;
        rows.iter().map(M::from_row).collect()
    }

    /// Executes the query with `LIMIT 1` and hydrates the first matching row.
    pub async fn first<E: QueryExecutor>(
        &self,
        executor: E,
    ) -> Result<Option<M>, PersistenceError> {
        let dialect = executor.dialect();
        let mut query = self.clone();
        query.limit = Some(1);
        let query = query.build(dialect)?;
        match executor.fetch_optional(&query.sql, &query.params).await? {
            Some(row) => M::from_row(&row).map(Some),
            None => Ok(None),
        }
    }

    /// Counts matching rows, ignoring `ORDER BY` and `LIMIT`.
    pub async fn count<E: QueryExecutor>(&self, executor: E) -> Result<u64, PersistenceError> {
        self.count_with(&executor).await
    }

    async fn count_with<E: QueryExecutor + ?Sized>(
        &self,
        executor: &E,
    ) -> Result<u64, PersistenceError> {
        self.require_tenant_scope()?;

        let mut stmt = Query::select();
        stmt.expr(Expr::col(Asterisk).count())
            .from(alias(M::TABLE)?);
        self.apply_filters(&mut stmt)?;

        let query = DynamicSelect::new(stmt).build(executor.dialect());
        let Some(raw) = executor
            .query_scalar_params(&query.sql, &query.params)
            .await?
        else {
            return Ok(0);
        };
        raw.parse::<u64>()
            .or_else(|_| {
                raw.parse::<i64>()
                    .map(|value| u64::try_from(value).unwrap_or(0))
            })
            .map_err(|err| {
                PersistenceError::QueryFailed(format!(
                    "failed to parse COUNT(*) result '{raw}' as an integer: {err}"
                ))
            })
    }

    /// Returns whether any row matches.
    pub async fn exists<E: QueryExecutor>(&self, executor: E) -> Result<bool, PersistenceError> {
        self.require_tenant_scope()?;

        let mut inner = Query::select();
        inner.expr(Expr::value(1)).from(alias(M::TABLE)?);
        self.apply_filters(&mut inner)?;

        let mut stmt = Query::select();
        stmt.expr(Expr::exists(inner));

        let query = DynamicSelect::new(stmt).build(executor.dialect());
        let raw = executor
            .query_scalar_params(&query.sql, &query.params)
            .await?;
        Ok(matches!(raw.as_deref(), Some("1" | "true" | "t")))
    }

    /// Executes one aggregate over the filtered rows.
    ///
    /// `V` is the Rust type to parse the scalar result into, so callers choose
    /// `i64` for sums/counts and `f64` for averages.
    pub async fn aggregate<E, V>(
        &self,
        executor: E,
        aggregate: Aggregate,
    ) -> Result<Option<V>, PersistenceError>
    where
        E: QueryExecutor,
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

        let mut stmt = Query::select();
        // Why: SUM/AVG/MIN/MAX over BIGINT return NUMERIC on Postgres and
        // NEWDECIMAL/DOUBLE on MySQL, which the scalar extractors cannot decode
        // uniformly. Casting to text makes every dialect return one string form
        // that the caller parses as `V`.
        let aggregate_expr = aggregate.to_expr()?;
        let aggregate_expr = match executor.dialect() {
            // MySQL has no TEXT cast target; CHAR(65,535) covers every scalar.
            SqlDialect::MySql => aggregate_expr.cast_as(sea_query::Alias::new("CHAR")),
            SqlDialect::Postgres | SqlDialect::Sqlite => {
                aggregate_expr.cast_as(sea_query::Alias::new("TEXT"))
            }
        };
        stmt.expr(aggregate_expr).from(alias(M::TABLE)?);
        self.apply_filters(&mut stmt)?;

        let query = DynamicSelect::new(stmt).build(executor.dialect());
        match executor
            .query_scalar_params(&query.sql, &query.params)
            .await?
        {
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
    pub async fn paginate<E: QueryExecutor>(
        &self,
        executor: E,
        request: OffsetPageRequest,
    ) -> Result<OffsetPage<M>, PersistenceError> {
        let total = self.count_with(&executor).await?;
        let items = self
            .clone()
            .limit(request.limit())
            .offset(request.offset())
            .get_with(&executor)
            .await?;
        Ok(OffsetPage::new(items, total, &request))
    }

    fn apply_filters(&self, stmt: &mut SelectStatement) -> Result<(), PersistenceError> {
        for filter in &self.filters {
            filter.validate_table(M::TABLE)?;
            stmt.and_where(filter.to_expr()?);
        }
        Ok(())
    }

    fn apply_orders(&self, stmt: &mut SelectStatement) -> Result<(), PersistenceError> {
        for order in &self.orders {
            if order.table != M::TABLE {
                return Err(PersistenceError::QueryFailed(format!(
                    "model order references table '{}' but the query targets '{}'",
                    order.table,
                    M::TABLE
                )));
            }
            stmt.order_by(
                (alias(order.table)?, alias(order.column)?),
                match order.direction {
                    OrderDirection::Asc => SeaOrder::Asc,
                    OrderDirection::Desc => SeaOrder::Desc,
                },
            );
        }
        Ok(())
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
