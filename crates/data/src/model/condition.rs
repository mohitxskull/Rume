//! Composable, parameterized SQL conditions.

use std::ops::{BitAnd, BitOr, Not};

use sea_query::{Alias, BinOper, Expr, ExprTrait};

use crate::persistence::backend::DbValue;
use crate::persistence::builder::db_value_to_sea_value;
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
    const fn as_bin_oper(self) -> BinOper {
        match self {
            Self::Eq => BinOper::Equal,
            Self::Ne => BinOper::NotEqual,
            Self::Lt => BinOper::SmallerThan,
            Self::Le => BinOper::SmallerThanOrEqual,
            Self::Gt => BinOper::GreaterThan,
            Self::Ge => BinOper::GreaterThanOrEqual,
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

    /// Converts this condition into the `sea-query` expression tree.
    ///
    /// Identifiers are validated and quoted by the `sea-query` query builder;
    /// values stay bound parameters.
    pub(crate) fn to_expr(&self) -> Result<Expr, PersistenceError> {
        match &self.expr {
            ConditionExpr::Compare {
                table,
                column,
                op,
                value,
            } => Ok(Expr::col(column_ref(table, column)?)
                .binary(op.as_bin_oper(), Expr::value(db_value_to_sea_value(value)))),
            ConditionExpr::IsNull { table, column } => {
                Ok(Expr::col(column_ref(table, column)?).is_null())
            }
            ConditionExpr::IsNotNull { table, column } => {
                Ok(Expr::col(column_ref(table, column)?).is_not_null())
            }
            ConditionExpr::In {
                table,
                column,
                values,
                negated,
            } => {
                if values.is_empty() {
                    // Why: `IN ()` is invalid SQL. An empty `IN` can never match
                    // and an empty `NOT IN` always matches. Rendered as a
                    // constant predicate so no parameter is bound.
                    return Ok(Expr::cust(if *negated { "1 = 1" } else { "1 = 0" }));
                }
                let column = Expr::col(column_ref(table, column)?);
                let values = values
                    .iter()
                    .map(|value| Expr::value(db_value_to_sea_value(value)));
                Ok(if *negated {
                    column.is_not_in(values)
                } else {
                    column.is_in(values)
                })
            }
            ConditionExpr::And(conditions) => fold_conditions(
                conditions,
                |left, right| left.and(right),
                || Expr::value(1).eq(1),
            ),
            ConditionExpr::Or(conditions) => fold_conditions(
                conditions,
                |left, right| left.or(right),
                || Expr::value(1).eq(0),
            ),
            ConditionExpr::Not(condition) => Ok(condition.to_expr()?.not()),
        }
    }
}

fn fold_conditions(
    conditions: &[Condition],
    combine: impl Fn(Expr, Expr) -> Expr,
    empty: impl FnOnce() -> Expr,
) -> Result<Expr, PersistenceError> {
    let mut exprs = conditions.iter().map(Condition::to_expr);
    let Some(first) = exprs.next() else {
        return Ok(empty());
    };
    exprs.try_fold(first?, |acc, expr| Ok(combine(acc, expr?)))
}

/// Validates and wraps a SQL identifier for `sea-query`.
///
/// Identifiers come from generated column constants, but they are validated
/// again at render time so a manually implemented [`Model`](crate::model::Model)
/// cannot smuggle unquoted SQL through `TABLE` or a column name.
pub(crate) fn alias(ident: &str) -> Result<Alias, PersistenceError> {
    validate_sql_identifier(ident)?;
    Ok(Alias::new(ident))
}

fn column_ref(table: &str, column: &str) -> Result<(Alias, Alias), PersistenceError> {
    Ok((alias(table)?, alias(column)?))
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
    use sea_query::Query;

    use super::*;
    use crate::persistence::builder::{DynamicSelect, SqlDialect};

    fn render(condition: &Condition, dialect: SqlDialect) -> (String, Vec<DbValue>) {
        let mut stmt = Query::select();
        stmt.expr(condition.to_expr().expect("condition renders"))
            .from(Alias::new("posts"));
        let built = DynamicSelect::new(stmt).build(dialect);
        (built.sql, built.params)
    }

    fn ids() -> Vec<DbValue> {
        vec![DbValue::Int(1), DbValue::Int(2), DbValue::Int(3)]
    }

    #[test]
    fn in_list_renders_one_placeholder_per_value_per_dialect() {
        let condition = Condition::column_in("posts", "id", ids());

        assert!(
            render(&condition, SqlDialect::Postgres)
                .0
                .contains("\"posts\".\"id\" IN ($1, $2, $3)")
        );
        assert!(
            render(&condition, SqlDialect::MySql)
                .0
                .contains("`posts`.`id` IN (?, ?, ?)")
        );
        assert!(
            render(&condition, SqlDialect::Sqlite)
                .0
                .contains("\"posts\".\"id\" IN (?, ?, ?)")
        );
    }

    #[test]
    fn in_list_continues_the_bound_parameter_index() {
        let condition = Condition::compare("posts", "views", CompareOp::Gt, DbValue::Int(10)).and(
            Condition::column_in("posts", "id", vec![DbValue::Int(1), DbValue::Int(2)]),
        );

        let (sql, params) = render(&condition, SqlDialect::Postgres);
        assert!(
            sql.contains("\"posts\".\"views\" > $1 AND \"posts\".\"id\" IN ($2, $3)"),
            "{sql}"
        );
        assert_eq!(params.len(), 3);
    }

    #[test]
    fn empty_in_list_renders_constant_predicate_without_params() {
        let condition = Condition::column_in("posts", "id", Vec::new());
        let (sql, params) = render(&condition, SqlDialect::Postgres);
        assert!(sql.contains("1 = 0"), "{sql}");
        assert!(params.is_empty());

        let negated = Condition::in_list("posts", "id", Vec::new(), true);
        let (sql, params) = render(&negated, SqlDialect::Sqlite);
        assert!(sql.contains("1 = 1"), "{sql}");
        assert!(params.is_empty());
    }

    #[test]
    fn negation_renders_not_in() {
        // sea-query renders `NOT x IN (...)`; `IN` binds tighter than `NOT`,
        // so this is equivalent to the parenthesized form.
        let condition = Condition::column_in("posts", "id", ids()).negate();
        let (sql, _) = render(&condition, SqlDialect::Postgres);
        assert!(
            sql.contains("NOT \"posts\".\"id\" IN ($1, $2, $3)"),
            "{sql}"
        );
    }

    #[test]
    fn unsafe_identifiers_fail_closed() {
        let condition = Condition::column_in("posts; DROP TABLE posts", "id", ids());
        assert!(condition.to_expr().is_err());
    }
}
