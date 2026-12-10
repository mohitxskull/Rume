mod handler;
mod middleware;
mod model;
mod module;
mod resource;
mod service;

pub(crate) fn is_valid_identifier(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphabetic() && first != '_' {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return false;
    }
    // Why: reject underscore-only identifiers like `"_"` or `"___"`, which are not valid
    // Rust module/struct names (`RC-39`).
    if !name.chars().any(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    let normalized = name.to_ascii_lowercase().replace('-', "_");
    // Rust 2024 reserved keywords (lowercased; `Self` is unreachable after lowercasing).
    const RESERVED_KEYWORDS: &[&str] = &[
        "as", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn",
        "for", "gen", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
        "ref", "return", "self", "static", "struct", "super", "trait", "true", "type", "unsafe",
        "use", "where", "while", "async", "await", "dyn", "abstract", "become", "box", "do",
        "final", "macro", "override", "priv", "typeof", "unsized", "virtual", "yield", "try",
    ];
    !RESERVED_KEYWORDS.contains(&normalized.as_str())
}

/// Validates a generator identifier.
///
/// Pure: returns the user-facing message on failure instead of printing or
/// exiting. [`require_valid_identifier`] is the command-boundary wrapper.
pub(crate) fn validate_identifier(name: &str, entity_type: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(format!("{entity_type} name cannot be empty"));
    }
    if !is_valid_identifier(name) {
        return Err(format!(
            "{entity_type} name `{name}` must be a valid Rust identifier and not a reserved keyword"
        ));
    }
    Ok(())
}

/// Renders an invalid identifier and exits; called from `run`.
pub(crate) fn require_valid_identifier(name: &str, entity_type: &str) {
    if let Err(message) = validate_identifier(name, entity_type) {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}

pub fn run(kind: Option<&str>, name: Option<&str>) {
    let Some(kind) = kind else {
        println!("Available generators:");
        println!("  handler <name>     Generate an HTTP handler and register its route");
        println!("  service <name>     Generate a service struct");
        println!("  model <name>       Generate a model struct");
        println!("  middleware <name>  Generate a middleware function");
        println!("  resource <name>    Generate RESTful resource handlers and routes");
        println!("  module <name>      Generate a Module with its own router and test");
        println!();
        println!("Usage:");
        println!("  rume generate handler users");
        println!("  rume generate service users");
        println!("  rume generate model user");
        println!("  rume generate middleware auth");
        println!("  rume generate resource users");
        println!("  rume generate module billing");
        return;
    };

    let name = match name {
        Some(n) => n.to_string(),
        None => {
            let prompted = crate::prompts::ask(&format!("{} name", kind));
            if prompted.is_empty() {
                eprintln!("error: name is required");
                std::process::exit(1);
            }
            prompted
        }
    };

    match kind {
        "handler" => {
            handler::run(&name);
        }
        "service" => {
            service::run(&name);
        }
        "model" => {
            model::run(&name);
        }
        "middleware" => {
            middleware::run(&name);
        }
        "resource" => {
            resource::run(&name);
        }
        "module" => {
            module::run(&name);
        }
        _ => {
            eprintln!("error: unknown generator `{kind}`");
            eprintln!(
                "available generators: handler, service, model, middleware, resource, module"
            );
            std::process::exit(1);
        }
    }
}

/// Plans where a `mod`/`pub mod` statement is inserted into an entry file.
///
/// Pure: returns `Some(updated)` only when the statement is missing, or `None`
/// when it is already declared. Existing lines and their order are preserved.
pub(crate) fn insert_module_statement(
    content: &str,
    module_name: &str,
    is_pub: bool,
) -> Option<String> {
    let mod_stmt = if is_pub {
        format!("pub mod {module_name};")
    } else {
        format!("mod {module_name};")
    };
    if content.lines().any(|l| l.trim() == mod_stmt) {
        return None;
    }

    let lines: Vec<&str> = content.lines().collect();
    let last_mod_pos = lines.iter().rposition(|l| {
        let trimmed = l.trim();
        (trimmed.starts_with("mod ") || trimmed.starts_with("pub mod ")) && trimmed.ends_with(';')
    });
    Some(match last_mod_pos {
        Some(pos) => {
            let mut res = String::new();
            for (i, line) in lines.iter().enumerate() {
                res.push_str(line);
                res.push('\n');
                if i == pos {
                    res.push_str(&mod_stmt);
                    res.push('\n');
                }
            }
            res
        }
        None => format!("{mod_stmt}\n{content}"),
    })
}

/// The current crate's Rust name (`my-app` -> `my_app`), read from
/// `Cargo.toml`. Generated integration tests live in `tests/` and must refer
/// to the library through this path. Falls back to `crate` when unavailable.
pub(crate) fn current_crate_name() -> String {
    std::fs::read_to_string("Cargo.toml")
        .ok()
        .and_then(|manifest| {
            manifest.parse::<toml::Table>().ok().and_then(|table| {
                table
                    .get("package")?
                    .get("name")?
                    .as_str()
                    .map(str::to_string)
            })
        })
        .map(|name| name.replace('-', "_"))
        .unwrap_or_else(|| "crate".to_string())
}

pub(crate) fn ensure_main_mod(module_name: &str) {
    let (target_path, is_pub) = if std::path::Path::new("src/lib.rs").is_file() {
        ("src/lib.rs", true)
    } else {
        ("src/main.rs", false)
    };
    if let Ok(content) = std::fs::read_to_string(target_path)
        && let Some(new_content) = insert_module_statement(&content, module_name, is_pub)
        && let Err(err) = std::fs::write(target_path, new_content)
    {
        eprintln!("error: failed to update {target_path}: {err}");
        std::process::exit(1);
    }
}

/// Planned route registration for `generate handler|resource`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RoutePlan {
    /// The first route line is already registered; nothing to write.
    AlreadyRegistered,
    /// The route is absent and the `// rume:routes` marker is missing.
    MissingMarker,
    /// Insert these lines before the marker, producing the given content.
    Insert(String),
}

/// Plans insertion of `route_lines` before the `// rume:routes` marker.
///
/// Pure: callers render [`RoutePlan::MissingMarker`] as an error and write
/// [`RoutePlan::Insert`] content.
pub(crate) fn plan_route_registration(existing: &str, route_lines: &[String]) -> RoutePlan {
    if route_lines
        .first()
        .is_some_and(|line| existing.contains(line))
    {
        return RoutePlan::AlreadyRegistered;
    }

    match existing.find("    // rume:routes") {
        Some(marker) => {
            let added: usize = route_lines.iter().map(|line| line.len()).sum();
            let mut updated = String::with_capacity(existing.len() + added);
            updated.push_str(&existing[..marker]);
            for line in route_lines {
                updated.push_str(line);
            }
            updated.push_str(&existing[marker..]);
            RoutePlan::Insert(updated)
        }
        None => RoutePlan::MissingMarker,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_valid_identifier_rejects_underscore_only_and_keywords() {
        assert!(!is_valid_identifier("_"));
        assert!(!is_valid_identifier("___"));
        assert!(!is_valid_identifier("_-"));
        assert!(!is_valid_identifier(""));
        assert!(!is_valid_identifier("type"));
        assert!(is_valid_identifier("user"));
        assert!(is_valid_identifier("_internal_1"));
        assert!(is_valid_identifier("user-profile"));
    }

    #[test]
    fn validate_identifier_returns_messages_without_exiting() {
        assert_eq!(
            validate_identifier("", "model"),
            Err("model name cannot be empty".to_string())
        );
        assert_eq!(
            validate_identifier("type", "service"),
            Err(
                "service name `type` must be a valid Rust identifier and not a reserved keyword"
                    .to_string()
            )
        );
        assert_eq!(validate_identifier("users", "handler"), Ok(()));
        assert!(validate_identifier("_", "resource").is_err());
    }

    #[test]
    fn insert_module_statement_appends_after_last_mod() {
        let cases = [
            (
                "fn main() {}\n",
                "user",
                false,
                Some("mod user;\nfn main() {}\n"),
            ),
            (
                "mod a;\nmod b;\n\nfn main() {}\n",
                "user",
                false,
                Some("mod a;\nmod b;\nmod user;\n\nfn main() {}\n"),
            ),
            (
                "pub mod a;\n",
                "user",
                true,
                Some("pub mod a;\npub mod user;\n"),
            ),
            ("mod a;\n", "user", true, Some("mod a;\npub mod user;\n")),
        ];
        for (content, module, is_pub, expected) in cases {
            assert_eq!(
                insert_module_statement(content, module, is_pub).as_deref(),
                expected,
                "content={content:?} module={module} is_pub={is_pub}"
            );
        }
    }

    #[test]
    fn insert_module_statement_is_a_noop_when_already_declared() {
        assert_eq!(insert_module_statement("mod user;\n", "user", false), None);
        assert_eq!(
            insert_module_statement("  pub mod user;  \n", "user", true),
            None
        );
        assert!(insert_module_statement("mod other;\n", "user", false).is_some());
    }

    #[test]
    fn plan_route_registration_inserts_before_marker() {
        let existing =
            "fn routes() {\n    router = router.get(\"/health\", health);\n    // rume:routes\n}\n";
        let lines = vec![
            "    router = router.get(\"/users\", users::index);\n".to_string(),
            "    router = router.post(\"/users\", users::create);\n".to_string(),
        ];
        assert_eq!(
            plan_route_registration(existing, &lines),
            RoutePlan::Insert(
                "fn routes() {\n    router = router.get(\"/health\", health);\n    router = router.get(\"/users\", users::index);\n    router = router.post(\"/users\", users::create);\n    // rume:routes\n}\n".to_string()
            )
        );
    }

    #[test]
    fn plan_route_registration_detects_existing_and_missing_marker() {
        let lines = vec!["    router = router.get(\"/users\", users::index);\n".to_string()];
        assert_eq!(
            plan_route_registration(
                "    router = router.get(\"/users\", users::index);\n",
                &lines
            ),
            RoutePlan::AlreadyRegistered
        );
        assert_eq!(
            plan_route_registration("fn routes() {}\n", &lines),
            RoutePlan::MissingMarker
        );
    }
}
