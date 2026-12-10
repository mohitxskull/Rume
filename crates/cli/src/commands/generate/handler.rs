use std::fs;

pub fn run(name: &str) {
    super::require_valid_identifier(name, "handler");

    let module_name = name.to_ascii_lowercase().replace('-', "_");
    let struct_name = rume::util::pascal_case(&module_name);

    let handler_path = format!("src/handlers/{module_name}.rs");
    if std::path::Path::new(&handler_path).exists() {
        eprintln!("error: handler `{module_name}` already exists");
        std::process::exit(1);
    }

    // Pre-flight check: ensure routes.rs is present and has the marker BEFORE creating files
    let routes_path = "src/routes.rs";
    let route_lines = [format!(
        "    router = router.get(\"/{module_name}\", crate::handlers::{module_name}::index);\n"
    )];
    let routes_content = match fs::read_to_string(routes_path) {
        Ok(existing) => {
            if matches!(
                super::plan_route_registration(&existing, &route_lines),
                super::RoutePlan::MissingMarker
            ) {
                eprintln!(
                    "error: could not find route marker `// rume:routes` in {routes_path}; \
                     add the marker or register the route manually"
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

#[derive(Serialize)]
pub struct {struct_name}Response {{
    pub message: &'static str,
}}

/// Returns a typed payload; failures go through `AppError` so clients always
/// receive RFC 9457 Problem Details.
pub async fn index() -> Result<Json<{struct_name}Response>, AppError> {{
    Ok(Json({struct_name}Response {{ message: "ok" }}))
}}
"#
    );

    if let Err(err) = fs::write(&handler_path, content) {
        eprintln!("error: failed to create {handler_path}: {err}");
        std::process::exit(1);
    }

    // Register the module with cleanup on failure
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

    // Register the route with cleanup on failure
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

    let test_path = write_test(&module_name, &struct_name, "index", "ok");

    println!("Generated handler `{name}`");
    println!("  created {handler_path}");
    println!("  updated {mod_path}");
    println!("  updated {routes_path}");
    println!("  created {test_path}");
}

/// Writes `tests/<module>.rs` asserting the generated handler responds, and
/// returns its path.
fn write_test(module_name: &str, struct_name: &str, handler: &str, message: &str) -> String {
    let dir = "tests";
    if let Err(err) = fs::create_dir_all(dir) {
        eprintln!("error: failed to create directory {dir}: {err}");
        std::process::exit(1);
    }
    let test_path = format!("{dir}/{module_name}.rs");
    let crate_name = super::current_crate_name();
    let content = format!(
        r#"use rume::prelude::*;
use rume::testing::TestApp;
use {crate_name}::handlers::{module_name}::{handler};

fn app() -> TestApp {{
    TestApp::new(Router::new().route("/{module_name}", axum::routing::get({handler})))
}}

#[tokio::test]
async fn {module_name}_{handler}_responds() {{
    app()
        .client()
        .get("/{module_name}")
        .await
        .assert_ok()
        .assert_json_fragment(serde_json::json!({{ "message": "{message}" }}));
}}
"#
    );
    if let Err(err) = fs::write(&test_path, content) {
        eprintln!("error: failed to create {test_path}: {err}");
        std::process::exit(1);
    }
    let _ = struct_name;
    test_path
}
