use std::fs;

/// Generates a `Module` implementation with its own router and a matching test.
pub fn run(name: &str) {
    super::require_valid_identifier(name, "module");

    let module_name = name.to_ascii_lowercase().replace('-', "_");
    let struct_name = rume::util::pascal_case(&module_name);

    let dir = format!("src/modules/{module_name}");
    if std::path::Path::new(&dir).exists() {
        eprintln!("error: module `{module_name}` already exists");
        std::process::exit(1);
    }
    if let Err(err) = fs::create_dir_all(&dir) {
        eprintln!("error: failed to create directory {dir}: {err}");
        std::process::exit(1);
    }

    let module_path = format!("{dir}/mod.rs");
    let content = format!(
        r#"//! The `{module_name}` module.

use rume::prelude::*;

/// Routes and lifecycle hooks owned by `{module_name}`.
#[derive(Debug, Default)]
pub struct {struct_name}Module;

impl {struct_name}Module {{
    /// Creates the module.
    pub fn new() -> Self {{
        Self
    }}
}}

impl Module for {struct_name}Module {{
    fn name(&self) -> &str {{
        "{module_name}"
    }}

    fn register_routes(&self, router: Router) -> Router {{
        router
            .route("/{module_name}", axum::routing::get(index))
    }}
}}

/// Lists the resources owned by this module.
pub async fn index() -> Result<Json<serde_json::Value>, AppError> {{
    Ok(Json(serde_json::json!({{
        "module": "{module_name}",
        "items": [],
    }})))
}}
"#
    );
    if let Err(err) = fs::write(&module_path, content) {
        let _ = fs::remove_dir_all(&dir);
        eprintln!("error: failed to create {module_path}: {err}");
        std::process::exit(1);
    }

    // Register `pub mod <name>;` in src/modules/mod.rs.
    let modules_dir = "src/modules";
    let mod_path = format!("{modules_dir}/mod.rs");
    let mod_entry = format!("pub mod {module_name};\n");
    match fs::read_to_string(&mod_path) {
        Ok(existing) if !existing.contains(&mod_entry) => {
            if let Err(err) = fs::write(&mod_path, format!("{existing}{mod_entry}")) {
                eprintln!("error: failed to update {mod_path}: {err}");
                std::process::exit(1);
            }
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Err(err) = fs::write(&mod_path, mod_entry) {
                eprintln!("error: failed to create {mod_path}: {err}");
                std::process::exit(1);
            }
        }
        Err(err) => {
            eprintln!("error: failed to read {mod_path}: {err}");
            std::process::exit(1);
        }
    }
    super::ensure_main_mod("modules");

    // Matching integration test.
    let crate_name = super::current_crate_name();
    let test_dir = "tests";
    if let Err(err) = fs::create_dir_all(test_dir) {
        eprintln!("error: failed to create directory {test_dir}: {err}");
        std::process::exit(1);
    }
    let test_path = format!("{test_dir}/{module_name}.rs");
    let test_content = format!(
        r#"use rume::prelude::*;
use rume::testing::TestApp;
use {crate_name}::modules::{module_name}::{struct_name}Module;

fn app() -> TestApp {{
    let module = {struct_name}Module::new();
    TestApp::new(module.register_routes(Router::new()))
}}

#[tokio::test]
async fn {module_name}_index_lists_items() {{
    app()
        .client()
        .get("/{module_name}")
        .await
        .assert_ok()
        .assert_json_fragment(serde_json::json!({{ "module": "{module_name}" }}));
}}
"#
    );
    if let Err(err) = fs::write(&test_path, test_content) {
        eprintln!("error: failed to create {test_path}: {err}");
        std::process::exit(1);
    }

    println!("Generated module `{name}`");
    println!("  created {module_path}");
    println!("  updated {mod_path}");
    println!("  created {test_path}");
}
