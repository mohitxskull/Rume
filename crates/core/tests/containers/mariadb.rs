//! Live MariaDB conformance: shared SQL semantics plus executable-comment rejection.

#![cfg(feature = "mysql")]

use rume::persistence::{
    DatabaseBackend, DatabasePool, DatabaseTransaction, MysqlBackend, SqlDialect,
};

use crate::common;

async fn mariadb_backend() -> MysqlBackend {
    let (_db_name, mut config) = common::containers::create_isolated_mariadb_db().await;
    config.max_connections = 8;
    config.min_connections = 1;
    MysqlBackend::new(&config).expect("create MariaDB backend")
}

#[tokio::test]
async fn mariadb_passes_the_unified_database_conformance_suite() {
    let (_db_name, mut config) = common::containers::create_isolated_mariadb_db().await;
    config.max_connections = 16;
    let backend = MysqlBackend::new(&config).expect("create MariaDB backend");
    let pool = DatabasePool::new(backend, config);

    common::db_conformance::verify_database_conformance(&pool, SqlDialect::MySql)
        .await
        .expect("MariaDB database conformance suite must pass");

    pool.close_async().await;
}

#[tokio::test]
async fn mariadb_rejects_executable_comment_commit_inside_a_managed_transaction() {
    let backend = mariadb_backend().await;
    backend
        .execute("CREATE TABLE guard_probe (id INT PRIMARY KEY)")
        .await
        .expect("create probe table");

    let tx = backend
        .begin_transaction()
        .await
        .expect("begin managed transaction");
    tx.execute("INSERT INTO guard_probe (id) VALUES (1)")
        .await
        .expect("insert inside transaction");

    // Why: MariaDB executes `/*M! COMMIT */`, which would end the managed
    // transaction out from under the framework on the server side.
    let error = tx
        .execute("/*M! COMMIT */")
        .await
        .expect_err("MariaDB executable comment COMMIT must be rejected");
    assert!(
        error.to_string().contains("executable comments"),
        "unexpected error: {error}"
    );

    // The managed transaction is still usable and rolls back cleanly.
    tx.rollback().await.expect("rollback");
    let count = backend
        .query_scalar("SELECT COUNT(*) FROM guard_probe")
        .await
        .expect("count probe rows");
    assert_eq!(count.as_deref(), Some("0"));
}
