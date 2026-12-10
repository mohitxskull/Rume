//! Typed write builders for [`Model`] rows.
//!
//! [`ModelCreate`] and [`ModelUpdate`] collect column values by name, validate
//! that every value names a real model column, enforce required columns before
//! executing, and hydrate the resulting row back into the model.
//!
//! They are normally driven by the `PostCreate`/`PostUpdate` wrappers that
//! `#[derive(Model)]` generates, which expose one typed setter per field.

use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;

use sea_query::{BinOper, Expr, ExprTrait, InsertStatement, Query};

use crate::persistence::backend::{DatabaseTransaction, DbValue, QueryExecutor};
use crate::persistence::builder::{
    BuiltQuery, DynamicInsert, DynamicSelect, DynamicUpdate, SqlDialect, db_value_to_sea_value,
};
use crate::persistence::error::PersistenceError;

use super::Model;
use super::condition::{CompareOp, Condition, alias};

/// MySQL query returning the auto-increment key of the last inserted row.
const MYSQL_LAST_INSERT_ID: &str = include_str!("../../sql/mysql/last_insert_id.sql");

fn validate_columns<M: Model>(
    columns: impl Iterator<Item = &'static str>,
) -> Result<(), PersistenceError> {
    for column in columns {
        if !M::COLUMNS.contains(&column) {
            return Err(PersistenceError::QueryFailed(format!(
                "column '{column}' is not part of model '{}'",
                M::TABLE
            )));
        }
    }
    Ok(())
}

/// Builder for inserting one model row.
pub struct ModelCreate<M: Model> {
    values: BTreeMap<&'static str, DbValue>,
    required: BTreeSet<&'static str>,
    unscoped: bool,
    marker: PhantomData<fn() -> M>,
}

impl<M: Model> ModelCreate<M> {
    /// Creates a builder that requires `required` columns before executing.
    pub fn new(required: impl IntoIterator<Item = &'static str>) -> Self {
        Self {
            values: BTreeMap::new(),
            required: required.into_iter().collect(),
            unscoped: false,
            marker: PhantomData,
        }
    }

    /// Sets a column value.
    pub fn set(mut self, column: &'static str, value: impl Into<DbValue>) -> Self {
        self.values.insert(column, value.into());
        self
    }

    /// Populates the tenant column from `scope`.
    ///
    /// # Errors
    /// Returns an error when the model declares no tenant column.
    pub fn for_tenant(mut self, scope: &super::TenantScope<M>) -> Result<Self, PersistenceError> {
        scope.condition()?;
        let Some(column) = M::TENANT_COLUMN else {
            return Err(PersistenceError::QueryFailed(format!(
                "model '{}' has no tenant column",
                M::TABLE
            )));
        };
        self.values
            .insert(column, DbValue::Text(scope.tenant_id().to_string()));
        Ok(self)
    }

    /// Explicitly bypasses the tenant-column requirement for inserts.
    ///
    /// Intended for administrative jobs and migrations. The caller owns the
    /// isolation decision.
    #[must_use]
    pub fn unscoped(mut self) -> Self {
        self.unscoped = true;
        self
    }

    /// Returns a column value, if set.
    pub fn value(&self, column: &str) -> Option<&DbValue> {
        self.values.get(column)
    }

    /// Returns the required columns still missing.
    pub fn missing(&self) -> Vec<&'static str> {
        self.required
            .iter()
            .filter(|column| !self.values.contains_key(**column))
            .copied()
            .collect()
    }

    /// Compiles the `INSERT` statement without executing it.
    pub fn build_insert(&self, dialect: SqlDialect) -> Result<BuiltQuery, PersistenceError> {
        Ok(DynamicInsert::new(self.insert_statement(false)?).build(dialect))
    }

    /// Builds the `INSERT` statement, optionally appending `RETURNING`.
    fn insert_statement(&self, returning: bool) -> Result<InsertStatement, PersistenceError> {
        validate_columns::<M>(self.values.keys().copied())?;
        if self.values.is_empty() {
            return Err(PersistenceError::QueryFailed(format!(
                "no columns to insert for model '{}'",
                M::TABLE
            )));
        }
        if let Some(tenant_column) = M::TENANT_COLUMN
            && !self.unscoped
        {
            match self.values.get(tenant_column) {
                Some(DbValue::Text(tenant_id)) => super::validate_tenant_id(tenant_id)?,
                Some(DbValue::Null) | None => {
                    return Err(PersistenceError::QueryFailed(format!(
                        "model '{}' requires tenant column '{tenant_column}' for inserts: set it or call unscoped()",
                        M::TABLE
                    )));
                }
                Some(_) => {
                    return Err(PersistenceError::QueryFailed(format!(
                        "model '{}' tenant column '{tenant_column}' must be a text tenant ID",
                        M::TABLE
                    )));
                }
            }
        }

        let mut stmt = Query::insert();
        stmt.into_table(alias(M::TABLE)?);
        stmt.columns(
            self.values
                .keys()
                .map(|column| alias(column))
                .collect::<Result<Vec<_>, _>>()?,
        );
        stmt.values(
            self.values
                .values()
                .map(|value| Expr::value(db_value_to_sea_value(value)))
                .collect::<Vec<_>>(),
        )
        .map_err(|err| {
            PersistenceError::QueryFailed(format!(
                "failed to build INSERT for model '{}': {err}",
                M::TABLE
            ))
        })?;
        if returning {
            stmt.returning(
                Query::returning().columns(
                    M::COLUMNS
                        .iter()
                        .map(|column| alias(column))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
            );
        }
        Ok(stmt)
    }

    /// Executes the insert and hydrates the stored row.
    ///
    /// Accepts a backend or an open transaction through
    /// [`QueryExecutor`](crate::persistence::QueryExecutor).
    pub async fn execute<E: QueryExecutor>(&self, executor: E) -> Result<M, PersistenceError> {
        let missing = self.missing();
        if !missing.is_empty() {
            return Err(PersistenceError::QueryFailed(format!(
                "missing required column(s) for model '{}': {}",
                M::TABLE,
                missing.join(", ")
            )));
        }

        let dialect = executor.dialect();

        if dialect != SqlDialect::MySql {
            let query = DynamicInsert::new(self.insert_statement(true)?).build(dialect);
            let row = executor
                .fetch_optional(&query.sql, &query.params)
                .await?
                .ok_or_else(|| {
                    PersistenceError::QueryFailed(
                        "INSERT ... RETURNING produced no row".to_string(),
                    )
                })?;
            return M::from_row(&row);
        }

        let tenant_id = M::TENANT_COLUMN
            .and_then(|column| self.values.get(column))
            .and_then(|value| match value {
                DbValue::Text(tenant_id) => Some(tenant_id.as_str()),
                _ => None,
            });

        // Why: MySQL's `LAST_INSERT_ID()` is session-scoped. The INSERT, the id
        // lookup, and the reload must share one pinned connection; inside a
        // caller transaction we reuse it, otherwise we open (and own) one.
        if let Some(tx) = executor.transaction() {
            return self.insert_and_reload_mysql(tx, tenant_id).await;
        }

        let tx = executor.begin().await?;
        let result = self.insert_and_reload_mysql(tx.as_ref(), tenant_id).await;
        match &result {
            Ok(_) => {
                tx.commit().await?;
            }
            Err(_) => {
                let _ = tx.rollback().await;
            }
        }
        result
    }

    async fn insert_and_reload_mysql<T: DatabaseTransaction + ?Sized>(
        &self,
        tx: &T,
        tenant_id: Option<&str>,
    ) -> Result<M, PersistenceError> {
        let query = self.build_insert(SqlDialect::MySql)?;
        tx.execute_params(&query.sql, &query.params).await?;

        let key = match self.values.get(M::PRIMARY_KEY) {
            Some(value) => value.clone(),
            None => {
                let generated = tx
                    .query_scalar(MYSQL_LAST_INSERT_ID)
                    .await?
                    .ok_or_else(|| {
                        PersistenceError::QueryFailed(
                            "MySQL did not return LAST_INSERT_ID()".to_string(),
                        )
                    })?;
                DbValue::Text(generated)
            }
        };

        fetch_by_key_in_tx::<M, T>(tx, key, tenant_id)
            .await?
            .ok_or_else(|| PersistenceError::QueryFailed("inserted row not found".to_string()))
    }
}

impl<M: Model> Default for ModelCreate<M> {
    fn default() -> Self {
        Self::new([])
    }
}

impl<M: Model> core::fmt::Debug for ModelCreate<M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ModelCreate")
            .field("table", &M::TABLE)
            .field("columns", &self.values.keys().collect::<Vec<_>>())
            .field("missing", &self.missing())
            .finish()
    }
}

/// Builder for updating one model row by primary key.
pub struct ModelUpdate<M: Model> {
    key_column: &'static str,
    key: DbValue,
    values: BTreeMap<&'static str, DbValue>,
    tenant_id: Option<String>,
    tenant_checked: bool,
    marker: PhantomData<fn() -> M>,
}

impl<M: Model> ModelUpdate<M> {
    /// Creates an update targeting `key_column = key`.
    pub fn new(key_column: &'static str, key: impl Into<DbValue>) -> Self {
        Self {
            key_column,
            key: key.into(),
            values: BTreeMap::new(),
            tenant_id: None,
            tenant_checked: false,
            marker: PhantomData,
        }
    }

    /// Sets a column value.
    pub fn set(mut self, column: &'static str, value: impl Into<DbValue>) -> Self {
        self.values.insert(column, value.into());
        self
    }

    /// Adds the tenant predicate for `scope` to the update.
    ///
    /// # Errors
    /// Returns an error when the model declares no tenant column.
    pub fn for_tenant(mut self, scope: &super::TenantScope<M>) -> Result<Self, PersistenceError> {
        scope.condition()?;
        self.tenant_id = Some(scope.tenant_id().to_string());
        self.tenant_checked = true;
        Ok(self)
    }

    /// Explicitly bypasses the tenant-scope requirement for updates.
    ///
    /// Intended for administrative jobs and migrations. The caller owns the
    /// isolation decision.
    #[must_use]
    pub fn unscoped(mut self) -> Self {
        self.tenant_checked = true;
        self
    }

    /// Compiles the `UPDATE` statement without executing it.
    pub fn build_update(&self, dialect: SqlDialect) -> Result<BuiltQuery, PersistenceError> {
        validate_columns::<M>(self.values.keys().copied())?;
        if self.values.is_empty() {
            return Err(PersistenceError::QueryFailed(format!(
                "no columns to update for model '{}'",
                M::TABLE
            )));
        }
        if M::TENANT_COLUMN.is_some() && !self.tenant_checked {
            return Err(PersistenceError::QueryFailed(format!(
                "model '{}' requires tenant scope for updates: call for_tenant(...) or unscoped()",
                M::TABLE
            )));
        }

        // Why: a tenant-scoped update must not move the row to another tenant.
        // Reassigning the tenant column is only allowed through `unscoped()`.
        if let Some(tenant_column) = M::TENANT_COLUMN
            && self.tenant_id.is_some()
            && self.values.contains_key(tenant_column)
        {
            return Err(PersistenceError::QueryFailed(format!(
                "model '{}' cannot change tenant column '{tenant_column}' in a tenant-scoped update: call unscoped() explicitly",
                M::TABLE
            )));
        }

        let mut stmt = Query::update();
        stmt.table(alias(M::TABLE)?);
        for (column, value) in &self.values {
            stmt.value(alias(column)?, Expr::value(db_value_to_sea_value(value)));
        }
        stmt.and_where(Expr::col(alias(self.key_column)?).binary(
            BinOper::Equal,
            Expr::value(db_value_to_sea_value(&self.key)),
        ));
        if let Some(tenant_id) = &self.tenant_id {
            stmt.and_where(super::tenant_condition::<M>(tenant_id)?.to_expr()?);
        }

        Ok(DynamicUpdate::new(stmt).build(dialect))
    }

    /// Executes the update and reloads the row.
    pub async fn execute<E: QueryExecutor>(&self, executor: E) -> Result<M, PersistenceError> {
        let dialect = executor.dialect();
        let query = self.build_update(dialect)?;
        executor.execute_params(&query.sql, &query.params).await?;

        let row = match &self.tenant_id {
            Some(tenant_id) => {
                let key =
                    Condition::compare(M::TABLE, self.key_column, CompareOp::Eq, self.key.clone());
                M::query()
                    .with_tenant_id(tenant_id)?
                    .filter(key)
                    .first(executor)
                    .await?
            }
            // Why: reload by the column the UPDATE targeted; the primary key is
            // only correct when `key_column` happens to be it.
            None => fetch_by_column::<M, E>(executor, self.key_column, self.key.clone()).await?,
        };
        row.ok_or_else(|| PersistenceError::QueryFailed("updated row not found".to_string()))
    }
}

impl<M: Model> core::fmt::Debug for ModelUpdate<M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ModelUpdate")
            .field("table", &M::TABLE)
            .field("key_column", &self.key_column)
            .field("columns", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Fetches a row by an arbitrary key column.
async fn fetch_by_column<M: Model, E: QueryExecutor>(
    executor: E,
    key_column: &'static str,
    key: DbValue,
) -> Result<Option<M>, PersistenceError> {
    let mut stmt = Query::select();
    for column in M::COLUMNS {
        stmt.column(alias(column)?);
    }
    stmt.from(alias(M::TABLE)?);
    stmt.and_where(
        Expr::col(alias(key_column)?)
            .binary(BinOper::Equal, Expr::value(db_value_to_sea_value(&key))),
    );

    let query = DynamicSelect::new(stmt).build(executor.dialect());
    match executor.fetch_optional(&query.sql, &query.params).await? {
        Some(row) => M::from_row(&row).map(Some),
        None => Ok(None),
    }
}

/// Fetches a row by primary key inside `tx`, optionally narrowed to one tenant.
async fn fetch_by_key_in_tx<M: Model, T: DatabaseTransaction + ?Sized>(
    tx: &T,
    key: DbValue,
    tenant_id: Option<&str>,
) -> Result<Option<M>, PersistenceError> {
    let mut stmt = Query::select();
    for column in M::COLUMNS {
        stmt.column(alias(column)?);
    }
    stmt.from(alias(M::TABLE)?);
    stmt.and_where(
        Expr::col(alias(M::PRIMARY_KEY)?)
            .binary(BinOper::Equal, Expr::value(db_value_to_sea_value(&key))),
    );
    if let Some(tenant_id) = tenant_id {
        stmt.and_where(super::tenant_condition::<M>(tenant_id)?.to_expr()?);
    }

    let query = DynamicSelect::new(stmt).build(tx.dialect());
    match tx.fetch_optional(&query.sql, &query.params).await? {
        Some(row) => M::from_row(&row).map(Some),
        None => Ok(None),
    }
}
