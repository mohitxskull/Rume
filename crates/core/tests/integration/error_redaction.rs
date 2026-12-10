use serde::Deserialize;
use std::fs;
use tempfile::tempdir;

#[derive(Debug, Deserialize)]
struct TypedEnvSecret {
    #[allow(dead_code)]
    api_key: u32,
}

#[derive(Debug, Deserialize)]
struct TypedEnvDbUrl {
    #[allow(dead_code)]
    database_url: u32,
}

#[derive(Debug, Deserialize)]
struct TypedConfigSecret {
    #[allow(dead_code)]
    secret_token: u32,
}

#[derive(Debug, Deserialize)]
struct TypedConfigDbUrl {
    #[allow(dead_code)]
    db_url: u32,
}

#[derive(Debug, Deserialize)]
struct TypedEnvPort {
    #[allow(dead_code)]
    port: u16,
}

#[test]
fn typed_env_with_invalid_secret_field_does_not_disclose_secret() {
    let dir = tempdir().unwrap();
    let secret = "top_secret_api_key_abc_123";
    fs::write(dir.path().join(".env"), format!("API_KEY={secret}\n")).unwrap();

    let err = rume::env::load_in::<TypedEnvSecret>(dir.path()).unwrap_err();
    let msg = err.to_string();

    assert!(
        !msg.contains(secret),
        "secret was exposed in env validation error"
    );
    assert!(
        msg.contains("[REDACTED]"),
        "error message should indicate redaction"
    );
}

#[test]
fn typed_env_with_invalid_credential_url_does_not_disclose_password() {
    let dir = tempdir().unwrap();
    let password = "super_secret_db_pass_999";
    let url = format!("postgres://admin:{password}@localhost:5432/app");
    fs::write(dir.path().join(".env"), format!("DATABASE_URL={url}\n")).unwrap();

    let err = rume::env::load_in::<TypedEnvDbUrl>(dir.path()).unwrap_err();
    let msg = err.to_string();

    assert!(
        !msg.contains(password),
        "database password was exposed in env error"
    );
    assert!(
        msg.contains("[REDACTED]"),
        "error message should indicate redacted URL password"
    );
}

#[test]
fn typed_config_with_invalid_secret_field_does_not_disclose_secret() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    let secret = "my_confidential_token_xyz_789";
    fs::write(
        config_dir.join("app.toml"),
        format!("secret_token = \"{secret}\"\n"),
    )
    .unwrap();

    let err = rume::config::load_in::<TypedConfigSecret>(dir.path()).unwrap_err();
    let msg = err.to_string();

    assert!(
        !msg.contains(secret),
        "secret token was exposed in config validation error"
    );
    assert!(
        msg.contains("[REDACTED]"),
        "error message should indicate redaction"
    );
}

#[test]
fn typed_config_with_credential_url_does_not_disclose_password() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    let password = "secret_mysql_pass_456";
    let url = format!("mysql://root:{password}@127.0.0.1:3306/db");
    fs::write(config_dir.join("app.toml"), format!("db_url = \"{url}\"\n")).unwrap();

    let err = rume::config::load_in::<TypedConfigDbUrl>(dir.path()).unwrap_err();
    let msg = err.to_string();

    assert!(
        !msg.contains(password),
        "mysql password was exposed in config error"
    );
    assert!(
        msg.contains("[REDACTED]"),
        "error message should indicate redacted password"
    );
}

#[test]
fn non_secret_error_retains_diagnostic_clarity() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join(".env"), "PORT=not_a_valid_number\n").unwrap();

    let err = rume::env::load_in::<TypedEnvPort>(dir.path()).unwrap_err();
    let msg = err.to_string();

    assert!(
        msg.contains("not_a_valid_number"),
        "non-secret error should retain input diagnostic"
    );
    assert!(
        !msg.contains("[REDACTED]"),
        "non-secret error should not be redacted"
    );
}

mod internal_error_leaks {
    use rume::error::AppError;
    use rume_foundation::state::Environment;

    /// Renders the HTTP problem-details body exactly as a client would see it.
    async fn detail(err: AppError) -> String {
        let response = err.into_response_in_env(&Environment::new("development"));
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("problem json");
        value["detail"].as_str().unwrap_or_default().to_string()
    }

    #[tokio::test]
    async fn persistence_error_hides_driver_details() {
        let raw = "connection to db.internal:5432 failed: password=hunter2";
        let app: AppError = rume::persistence::PersistenceError::QueryFailed(raw.into()).into();
        let detail = detail(app).await;
        assert_eq!(detail, "Internal Error: database operation failed");
        assert!(!detail.contains("db.internal") && !detail.contains("hunter2"));
    }

    #[tokio::test]
    async fn auth_provider_error_is_opaque() {
        let app: AppError =
            rume::auth::AuthError::ProviderError("oidc host oidp.internal: invalid".into()).into();
        let detail = detail(app).await;
        assert_eq!(detail, "Internal Error: authentication service unavailable");
        assert!(!detail.contains("oidp.internal"));
    }

    #[tokio::test]
    async fn tenant_internal_error_is_opaque() {
        let app: AppError =
            rume::tenant::TenantError::Internal("redis://user:pass@cache.internal".into()).into();
        let detail = detail(app).await;
        assert_eq!(detail, "Internal Error: tenant service unavailable");
        assert!(!detail.contains("cache.internal") && !detail.contains("pass"));
    }

    #[tokio::test]
    async fn resilience_backend_error_is_opaque() {
        let app: AppError =
            rume::resilience::ResilienceError::Backend("redis://secret@limiter.internal".into())
                .into();
        let detail = detail(app).await;
        assert_eq!(detail, "Internal Error: rate limiter backend unavailable");
        assert!(!detail.contains("limiter.internal") && !detail.contains("secret"));
    }

    #[cfg(feature = "grpc")]
    #[tokio::test]
    async fn grpc_peer_precondition_and_aborted_messages_are_opaque() {
        for status in [
            tonic::Status::failed_precondition("raw peer db error: host pg.internal"),
            tonic::Status::aborted("raw peer tx error: password=hunter2"),
        ] {
            let app = rume::grpc::error::status_to_app_error(&status);
            let detail = detail(app).await;
            assert!(!detail.contains("pg.internal"), "{detail}");
            assert!(!detail.contains("hunter2"), "{detail}");
            assert!(!detail.contains("raw peer"), "{detail}");
        }
    }

    #[cfg(feature = "saml")]
    #[test]
    fn saml_replay_store_error_is_opaque() {
        let rendered = rume_enterprise::saml::SamlError::ReplayStoreUnavailable.to_string();
        assert_eq!(rendered, "SAML replay protection is unavailable");
    }
}
