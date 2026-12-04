//! Composable, parameterized SQL conditions.

use std::ops::{BitAnd, BitOr, Not};

use crate::persistence::backend::DbValue;
use crate::persistence::builder::{SqlDialect, expand_in_placeholders};
use crate::persistence::error::PersistenceError;
use crate::persistence::validate_sql_identifier;

/// Comparison operators supported by typed columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CompareOp {
    const fn as_sql(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ConditionExpr {
    Compare {
        table: &'static str,
        column: &'static str,
        op: CompareOp,
        value: DbValue,
    },
    IsNull {
        table: &'static str,
        column: &'static str,
    },
    IsNotNull {
        table: &'static str,
        column: &'static str,
    },
    In {
        table: &'static str,
        column: &'static str,
        values: Vec<DbValue>,
        negated: bool,
    },
    And(Vec<Condition>),
    Or(Vec<Condition>),
    Not(Box<Condition>),
}

/// A parameterized SQL predicate that can be composed with `&`, `|`, and `!`.
///
/// Conditions are produced by [`Column`](crate::model::Column) methods and are
/// rendered with bound parameters only; values are never interpolated into SQL.
///
/// ```
/// use rume_data::model::{Column, Condition};
///
/// const VIEWS: Column<i64> = Column::new("posts", "views");
/// let _combined: Condition = VIEWS.gt(10).or(VIEWS.eq(0)).negate();
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct Condition {
    pub(crate) expr: ConditionExpr,
}

impl Condition {
    pub(crate) fn compare(
        table: &'static str,
        column: &'static str,
        op: CompareOp,
        value: DbValue,
    ) -> Self {
        Self {
            expr: ConditionExpr::Compare {
                table,
                column,
                op,
                value,
            },
        }
    }

    pub(crate) fn is_null(table: &'static str, column: &'static str) -> Self {
        Self {
            expr: ConditionExpr::IsNull { table, column },
        }
    }

    pub(crate) fn is_not_null(table: &'static str, column: &'static str) -> Self {
        Self {
            expr: ConditionExpr::IsNotNull { table, column },
        }
    }

    pub(crate) fn in_list(
        table: &'static str,
        column: &'static str,
        values: Vec<DbValue>,
        negated: bool,
    ) -> Self {
        Self {
            expr: ConditionExpr::In {
                table,
                column,
                values,
                negated,
            },
        }
    }

    /// Builds `table.column IN (values)`.
    ///
    /// An empty list renders a valid always-false predicate, matching
    /// [`Column::is_in`](super::Column::is_in).
    pub fn column_in(table: &'static str, column: &'static str, values: Vec<DbValue>) -> Self {
        Self::in_list(table, column, values, false)
    }

    /// Combines two conditions with SQL `AND`.
    pub fn and(self, other: Self) -> Self {
        match self.expr {
            ConditionExpr::And(mut conditions) => {
                conditions.push(other);
                Self {
                    expr: ConditionExpr::And(conditions),
                }
            }
            _ => Self {
                expr: ConditionExpr::And(vec![self, other]),
            },
        }
    }

    /// Combines two conditions with SQL `OR`.
    pub fn or(self, other: Self) -> Self {
        match self.expr {
            ConditionExpr::Or(mut conditions) => {
                conditions.push(other);
                Self {
                    expr: ConditionExpr::Or(conditions),
                }
            }
            _ => Self {
                expr: ConditionExpr::Or(vec![self, other]),
            },
        }
    }

    /// Negates this condition with SQL `NOT`.
    pub fn negate(self) -> Self {
        Self {
            expr: ConditionExpr::Not(Box::new(self)),
        }
    }

    /// Fails closed when a condition references a table other than `expected`.
    pub(crate) fn validate_table(&self, expected: &str) -> Result<(), PersistenceError> {
        match &self.expr {
            ConditionExpr::Compare { table, .. }
            | ConditionExpr::IsNull { table, .. }
            | ConditionExpr::IsNotNull { table, .. }
            | ConditionExpr::In { table, .. } => {
                if *table == expected {
                    Ok(())
                } else {
                    Err(PersistenceError::QueryFailed(format!(
                        "model condition references table '{table}' but the query targets '{expected}'"
                    )))
                }
            }
            ConditionExpr::And(conditions) | ConditionExpr::Or(conditions) => {
                for condition in conditions {
                    condition.validate_table(expected)?;
                }
                Ok(())
            }
            ConditionExpr::Not(condition) => condition.validate_table(expected),
        }
    }

    /// Renders this condition into `out`, appending bound values to `params`.
    pub(crate) fn render(
        &self,
        dialect: SqlDialect,
        params: &mut Vec<DbValue>,
        out: &mut String,
    ) -> Result<(), PersistenceError> {
        match &self.expr {
            ConditionExpr::Compare {
                table,
                column,
                op,
                value,
            } => {
                write_qualified(out, dialect, table, column)?;
                out.push(' ');
                out.push_str(op.as_sql());
                out.push(' ');
                write_placeholder(out, dialect, params.len());
                params.push(value.clone());
                Ok(())
            }
            ConditionExpr::IsNull { table, column } => {
                write_qualified(out, dialect, table, column)?;
                out.push_str(" IS NULL");
                Ok(())
            }
            ConditionExpr::IsNotNull { table, column } => {
                write_qualified(out, dialect, table, column)?;
                out.push_str(" IS NOT NULL");
                Ok(())
            }
            ConditionExpr::In {
                table,
                column,
                values,
                negated,
            } => {
                if values.is_empty() {
                    // Why: `IN ()` is invalid SQL. An empty `IN` can never match
                    // and an empty `NOT IN` always matches.
                    out.push_str(if *negated { "1 = 1" } else { "1 = 0" });
                    return Ok(());
                }
                write_qualified(out, dialect, table, column)?;
                out.push_str(if *negated { " NOT IN (" } else { " IN (" });
                out.push_str(&expand_in_placeholders(
                    dialect,
                    params.len().saturating_add(1),
                    values.len(),
                ));
                params.extend(values.iter().cloned());
                out.push(')');
                Ok(())
            }
            ConditionExpr::And(conditions) => {
                render_group(conditions, dialect, params, out, " AND ", "1 = 1")
            }
            ConditionExpr::Or(conditions) => {
                render_group(conditions, dialect, params, out, " OR ", "1 = 0")
            }
            ConditionExpr::Not(condition) => {
                out.push_str("NOT (");
                condition.render(dialect, params, out)?;
                out.push(')');
                Ok(())
            }
        }
    }
}

fn render_group(
    conditions: &[Condition],
    dialect: SqlDialect,
    params: &mut Vec<DbValue>,
    out: &mut String,
    separator: &str,
    empty: &str,
) -> Result<(), PersistenceError> {
    if conditions.is_empty() {
        out.push_str(empty);
        return Ok(());
    }
    out.push('(');
    for (index, condition) in conditions.iter().enumerate() {
        if index > 0 {
            out.push_str(separator);
        }
        condition.render(dialect, params, out)?;
    }
    out.push(')');
    Ok(())
}

fn write_qualified(
    out: &mut String,
    dialect: SqlDialect,
    table: &str,
    column: &str,
) -> Result<(), PersistenceError> {
    out.push_str(&quote_ident(dialect, table)?);
    out.push('.');
    out.push_str(&quote_ident(dialect, column)?);
    Ok(())
}

fn write_placeholder(out: &mut String, dialect: SqlDialect, bound: usize) {
    out.push_str(&dialect.placeholder(bound + 1));
}

/// Validates and quotes a SQL identifier for the given dialect.
///
/// Identifiers come from generated column constants, but they are validated
/// again at render time so a manually implemented [`Model`](crate::model::Model)
/// cannot smuggle unquoted SQL through `TABLE` or a column name.
pub(crate) fn quote_ident(dialect: SqlDialect, ident: &str) -> Result<String, PersistenceError> {
    validate_sql_identifier(ident)?;
    Ok(dialect.quote_ident(ident))
}

impl BitAnd for Condition {
    type Output = Condition;

    fn bitand(self, rhs: Self) -> Self::Output {
        self.and(rhs)
    }
}

impl BitOr for Condition {
    type Output = Condition;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.or(rhs)
    }
}

impl Not for Condition {
    type Output = Condition;

    fn not(self) -> Self::Output {
        self.negate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(condition: &Condition, dialect: SqlDialect) -> (String, Vec<DbValue>) {
        let mut params = Vec::new();
        let mut out = String::new();
        condition
            .render(dialect, &mut params, &mut out)
            .expect("condition renders");
        (out, params)
    }

    fn ids() -> Vec<DbValue> {
        vec![DbValue::Int(1), DbValue::Int(2), DbValue::Int(3)]
    }

    #[test]
    fn in_list_renders_one_placeholder_per_value_per_dialect() {
        let condition = Condition::column_in("posts", "id", ids());

        assert_eq!(
            render(&condition, SqlDialect::Postgres).0,
            "\"posts\".\"id\" IN ($1, $2, $3)"
        );
        assert_eq!(
            render(&condition, SqlDialect::MySql).0,
            "`posts`.`id` IN (?, ?, ?)"
        );
        assert_eq!(
            render(&condition, SqlDialect::Sqlite).0,
            "\"posts\".\"id\" IN (?, ?, ?)"
        );
    }

    #[test]
    fn in_list_continues_the_bound_parameter_index() {
        let condition = Condition::compare("posts", "views", CompareOp::Gt, DbValue::Int(10)).and(
            Condition::column_in("posts", "id", vec![DbValue::Int(1), DbValue::Int(2)]),
        );

        let (sql, params) = render(&condition, SqlDialect::Postgres);
        assert_eq!(
            sql,
            "(\"posts\".\"views\" > $1 AND \"posts\".\"id\" IN ($2, $3))"
        );
        assert_eq!(params.len(), 3);
    }

    #[test]
    fn empty_in_list_renders_constant_predicate_without_params() {
        let condition = Condition::column_in("posts", "id", Vec::new());
        let (sql, params) = render(&condition, SqlDialect::Postgres);
        assert_eq!(sql, "1 = 0");
        assert!(params.is_empty());

        let negated = Condition::in_list("posts", "id", Vec::new(), true);
        let (sql, params) = render(&negated, SqlDialect::Sqlite);
        assert_eq!(sql, "1 = 1");
        assert!(params.is_empty());
    }
}
