use std::fs;

pub fn run(name: &str) {
    super::require_valid_identifier(name, "resource");

    let module_name = name.to_ascii_lowercase().replace('-', "_");
    let struct_name = rume::util::pascal_case(&module_name);

    let handler_path = format!("src/handlers/{module_name}.rs");
    if std::path::Path::new(&handler_path).exists() {
        eprintln!("error: handler `{module_name}` already exists");
        std::process::exit(1);
    }

    // Pre-flight check: ensure routes.rs is present and has the marker BEFORE creating files
    let routes_path = "src/routes.rs";
    let route_lines = [
        format!(
            "    router = router.get(\"/{module_name}\", crate::handlers::{module_name}::index);\n"
        ),
        format!(
            "    router = router.get(\"/{module_name}/{{id}}\", crate::handlers::{module_name}::show);\n"
        ),
        format!(
            "    router = router.post(\"/{module_name}\", crate::handlers::{module_name}::create);\n"
        ),
        format!(
            "    router = router.put(\"/{module_name}/{{id}}\", crate::handlers::{module_name}::update);\n"
        ),
        format!(
            "    router = router.delete(\"/{module_name}/{{id}}\", crate::handlers::{module_name}::destroy);\n"
        ),
    ];
    let routes_content = match fs::read_to_string(routes_path) {
        Ok(existing) => {
            if matches!(
                super::plan_route_registration(&existing, &route_lines),
                super::RoutePlan::MissingMarker
            ) {
                eprintln!(
                    "error: could not find route marker `// rume:routes` in {routes_path}; \
                     add the marker or register the routes manually"
                );
                std::process::exit(1);
            }
            Some(existing)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            eprintln!("error: failed to read {routes_path}: {err}");
            std::process::exit(1);
        }
    };

    let content = format!(
        r#"use rume::prelude::*;

#[derive(Debug, Deserialize, garde::Validate)]
pub struct {struct_name}CreateRequest {{
    #[garde(length(min = 1))]
    pub message: Option<String>,
}}

#[derive(Debug, Deserialize, garde::Validate)]
pub struct {struct_name}UpdateRequest {{
    #[garde(length(min = 1))]
    pub message: Option<String>,
}}

#[derive(Serialize)]
pub struct {struct_name}IndexResponse {{
    pub items: Vec<String>,
}}

pub async fn index() -> Result<Json<{struct_name}IndexResponse>, AppError> {{
    Ok(Json({struct_name}IndexResponse {{ items: Vec::new() }}))
}}

pub async fn show(Path(id): Path<String>) -> Result<Json<serde_json::Value>, AppError> {{
    if id.is_empty() {{
        return Err(AppError::not_found("resource not found"));
    }}
    Ok(Json(serde_json::json!({{ "id": id }})))
}}

pub async fn create(
    ValidatedJson(payload): ValidatedJson<{struct_name}CreateRequest>,
) -> Result<Json<serde_json::Value>, AppError> {{
    Ok(Json(serde_json::json!({{ "message": payload.message }})))
}}

pub async fn update(
    Path(id): Path<String>,
    ValidatedJson(payload): ValidatedJson<{struct_name}UpdateRequest>,
) -> Result<Json<serde_json::Value>, AppError> {{
    Ok(Json(
        serde_json::json!({{ "id": id, "message": payload.message }}),
    ))
}}

pub async fn destroy(Path(id): Path<String>) -> Result<Json<serde_json::Value>, AppError> {{
    Ok(Json(serde_json::json!({{ "deleted": id }})))
}}
"#,
        struct_name = struct_name
    );

    if let Err(err) = fs::write(&handler_path, content) {
        eprintln!("error: failed to create {handler_path}: {err}");
        std::process::exit(1);
    }

    // Register the module with rollback on error.
    let mod_path = "src/handlers/mod.rs";
    let mod_entry = format!("pub mod {module_name};\n");
    let prev_mod_content = match fs::read_to_string(mod_path) {
        Ok(existing) => {
            if !existing.contains(&mod_entry)
                && let Err(err) = fs::write(mod_path, format!("{existing}{mod_entry}"))
            {
                let _ = fs::remove_file(&handler_path);
                eprintln!("error: failed to update {mod_path}: {err}");
                std::process::exit(1);
            }
            Some(existing)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Err(err) = fs::write(mod_path, &mod_entry) {
                let _ = fs::remove_file(&handler_path);
                eprintln!("error: failed to create {mod_path}: {err}");
                std::process::exit(1);
            }
            None
        }
        Err(err) => {
            let _ = fs::remove_file(&handler_path);
            eprintln!("error: failed to read {mod_path}: {err}");
            std::process::exit(1);
        }
    };

    // Register the routes with rollback on error.
    if let Some(existing) = routes_content
        && let super::RoutePlan::Insert(updated) =
            super::plan_route_registration(&existing, &route_lines)
        && let Err(err) = fs::write(routes_path, updated)
    {
        let _ = fs::remove_file(&handler_path);
        if let Some(prev) = prev_mod_content {
            let _ = fs::write(mod_path, prev);
        }
        eprintln!("error: failed to update {routes_path}: {err}");
        std::process::exit(1);
    }

    let test_path = write_test(&module_name);

    println!("Generated resource `{name}`");
    println!("  created {handler_path}");
    println!("  updated {mod_path}");
    println!("  updated {routes_path}");
    println!("  created {test_path}");
}

/// Writes `tests/<module>.rs` exercising the generated resource endpoints.
fn write_test(module_name: &str) -> String {
    let dir = "tests";
    if let Err(err) = fs::create_dir_all(dir) {
        eprintln!("error: failed to create directory {dir}: {err}");
        std::process::exit(1);
    }
    let test_path = format!("{dir}/{module_name}.rs");
    let crate_name = super::current_crate_name();
    let content = format!(
        r#"use rume::testing::TestApp;
use {crate_name}::handlers::{module_name};

fn app() -> TestApp {{
    TestApp::new(
        rume::routing::Router::new()
            .route("/{module_name}", axum::routing::get({module_name}::index))
            .route("/{module_name}/{{id}}", axum::routing::get({module_name}::show)),
    )
}}

#[tokio::test]
async fn {module_name}_index_responds() {{
    app()
        .client()
        .get("/{module_name}")
        .await
        .assert_ok()
        .assert_json_fragment(serde_json::json!({{ "items": [] }}));
}}

#[tokio::test]
async fn {module_name}_show_returns_the_requested_id() {{
    app()
        .client()
        .get("/{module_name}/42")
        .await
        .assert_ok()
        .assert_json_fragment(serde_json::json!({{ "id": "42" }}));
}}
"#
    );
    if let Err(err) = fs::write(&test_path, content) {
        eprintln!("error: failed to create {test_path}: {err}");
        std::process::exit(1);
    }
    test_path
}

#[cfg(test)]
mod tests {
    #[test]
    fn validate_name_rejects_empty_and_invalid() {
        assert!(!super::super::is_valid_identifier(""));
        assert!(!super::super::is_valid_identifier("bad name"));
        assert!(!super::super::is_valid_identifier("bad/name"));
        assert!(!super::super::is_valid_identifier("bad.name"));
        assert!(!super::super::is_valid_identifier("2fa"));
        assert!(!super::super::is_valid_identifier("404"));
        assert!(!super::super::is_valid_identifier("type"));
        assert!(!super::super::is_valid_identifier("match"));
    }

    #[test]
    fn validate_name_accepts_valid() {
        assert!(super::super::is_valid_identifier("users"));
        assert!(super::super::is_valid_identifier("my-resource"));
        assert!(super::super::is_valid_identifier("my_resource"));
        assert!(super::super::is_valid_identifier("User123"));
    }

    #[test]
    fn module_name_and_struct_name_derivation() {
        let cases = [
            ("users", "users", "Users"),
            ("my-resource", "my_resource", "MyResource"),
            ("user_profile", "user_profile", "UserProfile"),
            ("User123", "user123", "User123"),
        ];
        for (input, expected_module, expected_struct) in cases {
            let module_name = input.to_ascii_lowercase().replace('-', "_");
            let struct_name = rume::util::pascal_case(&module_name);
            assert_eq!(module_name, expected_module);
            assert_eq!(struct_name, expected_struct);
        }
    }
}
