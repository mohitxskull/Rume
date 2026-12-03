//! Typed, parameterized query builder for [`Model`] types.

use core::marker::PhantomData;

use crate::persistence::backend::{DatabaseBackend, DbValue};
use crate::persistence::builder::{BuiltQuery, SqlDialect};
use crate::persistence::error::PersistenceError;

use super::Model;
use super::column::Order;
use super::condition::{Condition, quote_ident};

/// A typed `SELECT` builder for a [`Model`].
///
/// Every value is bound as a parameter and every identifier comes from the
/// model's typed columns or table constant. Build with [`ModelQuery::build`] for
/// inspection/snapshots, or execute with [`ModelQuery::get`],
/// [`ModelQuery::first`], and [`ModelQuery::count`].
pub struct ModelQuery<M: Model> {
    filters: Vec<Condition>,
    orders: Vec<Order>,
    limit: Option<u64>,
    marker: PhantomData<fn() -> M>,
}

impl<M: Model> ModelQuery<M> {
    /// Creates an empty query for `M`.
    pub const fn new() -> Self {
        Self {
            filters: Vec::new(),
            orders: Vec::new(),
            limit: None,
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

    /// Sets the `LIMIT` (replacing any previous limit).
    #[must_use]
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Compiles this query for `dialect` without executing it.
    pub fn build(&self, dialect: SqlDialect) -> Result<BuiltQuery, PersistenceError> {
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
            let limit = i64::try_from(limit)
                .map_err(|_| PersistenceError::QueryFailed("LIMIT exceeds i64::MAX".to_string()))?;
            sql.push_str(" LIMIT ");
            push_placeholder(&mut sql, dialect, params.len());
            params.push(DbValue::Int(limit));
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
            .map_err(|_| {
                PersistenceError::QueryFailed(format!(
                    "failed to parse COUNT(*) result '{raw}' as an integer"
                ))
            })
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
