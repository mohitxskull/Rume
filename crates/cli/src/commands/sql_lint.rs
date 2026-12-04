//! Dialect-aware migration safety linter over the `sqlparser` AST.
//!
//! The linter is advisory: it never connects to a database and never rewrites
//! SQL. It inspects parsed statements and reports operations that take
//! long-lived locks, rewrite tables, or fail on existing rows. Each finding has
//! a stable rule ID, a severity, the source line from [`Spanned`], and a safe
//! rewrite suggestion.
//!
//! It runs from `rume sql:check --production` and from `rume doctor`.

use serde::Serialize;
use sqlparser::ast::{
    AlterColumnOperation, AlterTableAlgorithm, AlterTableLock, AlterTableOperation, ColumnDef,
    ColumnOption, Expr, Spanned, Statement, TableConstraint, Value,
};

/// Severity of a lint finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LintSeverity {
    /// Risky but not always wrong; `--strict` makes it fail.
    Warning,
    /// Almost always an outage or a failed migration.
    Error,
}

/// One migration safety finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Lint {
    /// Stable rule ID (e.g. `pg:create-index-lock`).
    pub rule: &'static str,
    /// Severity.
    pub severity: LintSeverity,
    /// 1-based source line of the statement.
    pub line: usize,
    /// What is risky.
    pub message: String,
    /// A safe rewrite or mitigation.
    pub help: String,
}

impl Lint {
    fn new(
        rule: &'static str,
        severity: LintSeverity,
        line: usize,
        message: impl Into<String>,
        help: impl Into<String>,
    ) -> Self {
        Self {
            rule,
            severity,
            line,
            message: message.into(),
            help: help.into(),
        }
    }
}

/// SQL dialect the migration targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LintDialect {
    /// PostgreSQL.
    Postgres,
    /// MySQL / MariaDB.
    MySql,
    /// SQLite.
    Sqlite,
    /// Unknown; no dialect-specific rules run.
    Generic,
}

impl LintDialect {
    /// Resolves from a CLI/config dialect name.
    pub fn from_name(name: Option<&str>) -> Self {
        match name {
            Some("postgres") | Some("postgresql") | Some("pg") => Self::Postgres,
            Some("mysql") | Some("mariadb") => Self::MySql,
            Some("sqlite") | Some("sqlite3") => Self::Sqlite,
            _ => Self::Generic,
        }
    }

    /// Resolves from a database URL scheme.
    pub fn from_url(url: &str) -> Self {
        if url.starts_with("postgres") {
            Self::Postgres
        } else if url.starts_with("mysql") || url.starts_with("mariadb") {
            Self::MySql
        } else if url.starts_with("sqlite") || url.ends_with(".db") || url.ends_with(".sqlite") {
            Self::Sqlite
        } else {
            Self::Generic
        }
    }

    /// Stable lowercase name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::MySql => "mysql",
            Self::Sqlite => "sqlite",
            Self::Generic => "generic",
        }
    }
}

/// Lints parsed statements for `dialect`.
pub fn lint_statements(statements: &[Statement], dialect: LintDialect) -> Vec<Lint> {
    let mut lints = Vec::new();

    for statement in statements {
        let line = statement.span().start.line as usize;
        match dialect {
            LintDialect::Postgres => lint_postgres(statement, line, &mut lints),
            LintDialect::MySql => lint_mysql(statement, line, &mut lints),
            LintDialect::Sqlite => lint_sqlite(statement, line, &mut lints),
            LintDialect::Generic => {}
        }
    }

    lints
}

fn lint_postgres(statement: &Statement, line: usize, out: &mut Vec<Lint>) {
    match statement {
        Statement::CreateIndex(index) if !index.concurrently => out.push(Lint::new(
            "pg:create-index-lock",
            LintSeverity::Error,
            line,
            format!(
                "`CREATE INDEX` on `{}` takes a SHARE lock and blocks writes",
                index.table_name
            ),
            "Use `CREATE INDEX CONCURRENTLY` in its own non-transactional migration, or accept the lock during a maintenance window.",
        )),
        Statement::AlterTable(alter) => {
            for operation in &alter.operations {
                match operation {
                    AlterTableOperation::AddColumn { column_def, .. } => {
                        let not_null = column_has(column_def, |option| {
                            matches!(option, ColumnOption::NotNull)
                        });
                        let has_default = column_default(column_def).is_some();
                        if not_null && !has_default {
                            out.push(Lint::new(
                                "pg:add-not-null-without-default",
                                LintSeverity::Error,
                                line,
                                format!(
                                    "adding NOT NULL column `{}` without a default fails on non-empty tables",
                                    column_def.name
                                ),
                                "Add the column as nullable, backfill it, then `SET NOT NULL` (optionally guarded by a CHECK constraint).",
                            ));
                        }
                    }
                    AlterTableOperation::AlterColumn {
                        column_name,
                        op: AlterColumnOperation::SetDataType { .. },
                    } => out.push(Lint::new(
                        "pg:alter-column-type",
                        LintSeverity::Error,
                        line,
                        format!("changing the type of `{column_name}` rewrites the table under ACCESS EXCLUSIVE"),
                        "Add a new column, backfill in batches, swap with a short lock, then drop the old column.",
                    )),
                    AlterTableOperation::AlterColumn {
                        column_name,
                        op: AlterColumnOperation::SetNotNull,
                    } => out.push(Lint::new(
                        "pg:set-not-null",
                        LintSeverity::Warning,
                        line,
                        format!("`SET NOT NULL` on `{column_name}` scans the table under ACCESS EXCLUSIVE"),
                        "Add a `CHECK (column IS NOT NULL) NOT VALID`, validate it, then `SET NOT NULL` for a shorter lock.",
                    )),
                    AlterTableOperation::AddConstraint {
                        constraint,
                        not_valid,
                    } => match constraint {
                        TableConstraint::ForeignKey(_) if !not_valid => out.push(Lint::new(
                            "pg:add-foreign-key-not-valid",
                            LintSeverity::Error,
                            line,
                            "adding a foreign key validates every row while holding locks",
                            "`ADD CONSTRAINT ... FOREIGN KEY ... NOT VALID`, then `VALIDATE CONSTRAINT` separately.",
                        )),
                        TableConstraint::Check(_) if !not_valid => out.push(Lint::new(
                            "pg:add-check-not-valid",
                            LintSeverity::Error,
                            line,
                            "adding a CHECK constraint validates every row while holding locks",
                            "`ADD CONSTRAINT ... CHECK (...) NOT VALID`, then `VALIDATE CONSTRAINT` separately.",
                        )),
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
        Statement::Vacuum(vacuum) if vacuum.full => out.push(Lint::new(
            "pg:vacuum-full",
            LintSeverity::Error,
            line,
            "`VACUUM FULL` rewrites the table and takes an ACCESS EXCLUSIVE lock",
            "Use plain `VACUUM` or let autovacuum run; reserve `VACUUM FULL` for maintenance windows.",
        )),
        _ => {}
    }
}

fn lint_mysql(statement: &Statement, line: usize, out: &mut Vec<Lint>) {
    let Statement::AlterTable(alter) = statement else {
        return;
    };

    let online_algorithm = alter.operations.iter().any(|operation| {
        matches!(
            operation,
            AlterTableOperation::Algorithm {
                algorithm: AlterTableAlgorithm::Inplace | AlterTableAlgorithm::Instant,
                ..
            }
        )
    });
    let lock_none = alter.operations.iter().any(|operation| {
        matches!(
            operation,
            AlterTableOperation::Lock {
                lock: AlterTableLock::None,
                ..
            }
        )
    });
    let has_potentially_blocking = alter.operations.iter().any(|operation| {
        matches!(
            operation,
            AlterTableOperation::AddColumn { .. }
                | AlterTableOperation::DropColumn { .. }
                | AlterTableOperation::AlterColumn { .. }
                | AlterTableOperation::AddConstraint { .. }
                | AlterTableOperation::ModifyColumn { .. }
                | AlterTableOperation::ChangeColumn { .. }
        )
    });

    if has_potentially_blocking && !(online_algorithm || lock_none) {
        out.push(Lint::new(
            "mysql:alter-without-online",
            LintSeverity::Warning,
            line,
            format!(
                "`ALTER TABLE {}` does not request an online algorithm",
                alter.name
            ),
            "Add `ALGORITHM=INPLACE, LOCK=NONE` when the operation supports it, and verify against a production-sized copy.",
        ));
    }

    for operation in &alter.operations {
        let column_name = match operation {
            AlterTableOperation::AlterColumn {
                column_name,
                op: AlterColumnOperation::SetDataType { .. },
            } => Some(column_name),
            AlterTableOperation::ModifyColumn { col_name, .. } => Some(col_name),
            AlterTableOperation::ChangeColumn { new_name, .. } => Some(new_name),
            _ => None,
        };

        if let Some(column_name) = column_name {
            out.push(Lint::new(
                "mysql:modify-column-type",
                LintSeverity::Error,
                line,
                format!("changing the type of `{column_name}` often rebuilds the table"),
                "Add a new column, backfill, swap, and drop the old one; or schedule an online schema change.",
            ));
        }
    }
}

fn lint_sqlite(statement: &Statement, line: usize, out: &mut Vec<Lint>) {
    let Statement::AlterTable(alter) = statement else {
        return;
    };

    for operation in &alter.operations {
        match operation {
            AlterTableOperation::AddColumn { column_def, .. } => {
                let not_null =
                    column_has(column_def, |option| matches!(option, ColumnOption::NotNull));
                let has_default = column_default(column_def).is_some();
                if not_null && !has_default {
                    out.push(Lint::new(
                        "sqlite:add-column-not-null-no-default",
                        LintSeverity::Error,
                        line,
                        format!(
                            "SQLite rejects adding NOT NULL column `{}` without a default to a non-empty table",
                            column_def.name
                        ),
                        "Add it as nullable with a default, or rebuild the table with the 12-step procedure.",
                    ));
                }

                if let Some(default) = column_default(column_def)
                    && !is_constant_default(default)
                {
                    out.push(Lint::new(
                        "sqlite:add-column-non-constant-default",
                        LintSeverity::Error,
                        line,
                        format!(
                            "SQLite requires a constant default for added column `{}`",
                            column_def.name
                        ),
                        "Use a literal default, or rebuild the table and compute the value in the migration.",
                    ));
                }
            }
            AlterTableOperation::DropColumn { .. } => out.push(Lint::new(
                "sqlite:drop-column",
                LintSeverity::Warning,
                line,
                "`DROP COLUMN` requires SQLite 3.35+ and may rebuild the table",
                "Verify the bundled SQLite version; otherwise use the 12-step table rebuild.",
            )),
            AlterTableOperation::AddConstraint { .. }
            | AlterTableOperation::DropConstraint { .. } => out.push(Lint::new(
                "sqlite:alter-constraint",
                LintSeverity::Error,
                line,
                "SQLite cannot add or drop table constraints with ALTER TABLE",
                "Use the documented 12-step table rebuild.",
            )),
            _ => {}
        }
    }
}

fn column_has(column: &ColumnDef, predicate: impl Fn(&ColumnOption) -> bool) -> bool {
    column
        .options
        .iter()
        .any(|option| predicate(&option.option))
}

fn column_default(column: &ColumnDef) -> Option<&Expr> {
    column
        .options
        .iter()
        .find_map(|option| match &option.option {
            ColumnOption::Default(expr) => Some(expr),
            _ => None,
        })
}

fn is_constant_default(expr: &Expr) -> bool {
    match expr {
        Expr::Value(value) => matches!(
            value.value,
            Value::Null | Value::Number(_, _) | Value::SingleQuotedString(_) | Value::Boolean(_)
        ),
        Expr::UnaryOp { expr, .. } => is_constant_default(expr),
        Expr::Nested(expr) => is_constant_default(expr),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};
    use sqlparser::parser::Parser;

    use super::*;

    fn parse(sql: &str, dialect: &dyn sqlparser::dialect::Dialect) -> Vec<Statement> {
        Parser::parse_sql(dialect, sql).expect("parses")
    }

    fn rules(
        sql: &str,
        dialect: &dyn sqlparser::dialect::Dialect,
        lint: LintDialect,
    ) -> Vec<&'static str> {
        lint_statements(&parse(sql, dialect), lint)
            .into_iter()
            .map(|lint| lint.rule)
            .collect()
    }

    #[test]
    fn postgres_flags_locking_ddl() {
        assert_eq!(
            rules(
                "CREATE INDEX idx_users_email ON users (email);",
                &PostgreSqlDialect {},
                LintDialect::Postgres
            ),
            ["pg:create-index-lock"]
        );
        assert!(
            rules(
                "CREATE INDEX CONCURRENTLY idx_users_email ON users (email);",
                &PostgreSqlDialect {},
                LintDialect::Postgres
            )
            .is_empty()
        );
        assert_eq!(
            rules(
                "ALTER TABLE users ADD COLUMN tenant_id BIGINT NOT NULL;",
                &PostgreSqlDialect {},
                LintDialect::Postgres
            ),
            ["pg:add-not-null-without-default"]
        );
        assert_eq!(
            rules(
                "ALTER TABLE users ADD CONSTRAINT fk_team FOREIGN KEY (team_id) REFERENCES teams (id);",
                &PostgreSqlDialect {},
                LintDialect::Postgres
            ),
            ["pg:add-foreign-key-not-valid"]
        );
        assert!(
            rules(
                "ALTER TABLE users ADD CONSTRAINT fk_team FOREIGN KEY (team_id) REFERENCES teams (id) NOT VALID;",
                &PostgreSqlDialect {},
                LintDialect::Postgres
            )
            .is_empty()
        );
        assert_eq!(
            rules(
                "ALTER TABLE users ALTER COLUMN email SET NOT NULL;",
                &PostgreSqlDialect {},
                LintDialect::Postgres
            ),
            ["pg:set-not-null"]
        );
        assert_eq!(
            rules(
                "VACUUM FULL users;",
                &PostgreSqlDialect {},
                LintDialect::Postgres
            ),
            ["pg:vacuum-full"]
        );
    }

    #[test]
    fn mysql_flags_missing_online_algorithm_and_type_changes() {
        assert_eq!(
            rules(
                "ALTER TABLE users ADD COLUMN nickname VARCHAR(64);",
                &MySqlDialect {},
                LintDialect::MySql
            ),
            ["mysql:alter-without-online"]
        );
        assert!(
            rules(
                "ALTER TABLE users ADD COLUMN nickname VARCHAR(64), ALGORITHM=INPLACE, LOCK=NONE;",
                &MySqlDialect {},
                LintDialect::MySql
            )
            .is_empty()
        );
        assert_eq!(
            rules(
                "ALTER TABLE users MODIFY COLUMN email TEXT;",
                &MySqlDialect {},
                LintDialect::MySql
            ),
            ["mysql:alter-without-online", "mysql:modify-column-type"]
        );
    }

    #[test]
    fn sqlite_flags_unsupported_alter_operations() {
        assert_eq!(
            rules(
                "ALTER TABLE users ADD COLUMN tenant_id BIGINT NOT NULL;",
                &SQLiteDialect {},
                LintDialect::Sqlite
            ),
            ["sqlite:add-column-not-null-no-default"]
        );
        assert_eq!(
            rules(
                "ALTER TABLE users ADD COLUMN created_at TEXT DEFAULT CURRENT_TIMESTAMP;",
                &SQLiteDialect {},
                LintDialect::Sqlite
            ),
            ["sqlite:add-column-non-constant-default"]
        );
        assert!(
            rules(
                "ALTER TABLE users ADD COLUMN nickname TEXT DEFAULT 'anon';",
                &SQLiteDialect {},
                LintDialect::Sqlite
            )
            .is_empty()
        );
    }

    #[test]
    fn dialect_resolution_is_stable() {
        assert_eq!(
            LintDialect::from_name(Some("postgres")),
            LintDialect::Postgres
        );
        assert_eq!(
            LintDialect::from_url("mysql://localhost/app"),
            LintDialect::MySql
        );
        assert_eq!(
            LintDialect::from_url("sqlite://app.db"),
            LintDialect::Sqlite
        );
        assert_eq!(LintDialect::from_name(Some("mariadb")), LintDialect::MySql);
        assert_eq!(LintDialect::from_name(None), LintDialect::Generic);
    }
}
