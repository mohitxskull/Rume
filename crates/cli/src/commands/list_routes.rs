//! List registered routes for `rume list:routes`.
//!
//! Boots the application in `Inspect` mode with `RUME_INSPECT=routes`
//! and extracts the canonical route inventory from the application's
//! [`rume::routing::RouteRegistry`].
//!
//! This completely eliminates source-code heuristic parsing and ensures
//! nested, grouped, resource, and merged routes are represented with 100%
//! runtime fidelity.

use crate::ui::table::TableBuilder;
use comfy_table::Color;
use rume::routing::RouteInfo;
use std::process::Command;

pub fn run(bin: Option<&str>, json_output: bool) {
    let mut args = vec!["run", "--quiet"];
    if let Some(b) = bin {
        args.push("--bin");
        args.push(b);
    }
    args.extend(["--", "--rume-inspect-routes"]);

    let output = match Command::new("cargo")
        .args(&args)
        .env("RUME_INSPECT", "routes")
        .output()
    {
        Ok(o) => o,
        Err(err) => {
            eprintln!("error: failed to execute cargo to inspect routes: {err}");
            std::process::exit(1);
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        eprintln!("error: failed to inspect application routes.\n{stderr}\n{stdout}");
        std::process::exit(output.status.code().unwrap_or(1));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);

    let json_str = match extract_routes_json(&stdout) {
        Some(s) => s,
        None => {
            eprintln!("error: application did not produce route inspection metadata.\n{stdout}");
            std::process::exit(1);
        }
    };

    let routes: Vec<RouteInfo> = match parse_routes(json_str) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: failed to parse route inspection JSON: {err}\nPayload: {json_str}");
            std::process::exit(1);
        }
    };

    if json_output {
        println!("{}", routes_to_json(&routes));
        return;
    }

    if routes.is_empty() {
        println!("No routes registered in application.");
        return;
    }

    let mut table = TableBuilder::new();
    table.head(&["METHOD", "NAME", "PARAMS", "PATH"]);

    for route in &routes {
        let method_str = route.method.as_str();
        let color = match method_str {
            "GET" => Some(Color::Green),
            "POST" => Some(Color::Blue),
            "PUT" => Some(Color::Yellow),
            "PATCH" => Some(Color::Cyan),
            "DELETE" => Some(Color::Red),
            _ => None,
        };

        let name = route.name.as_deref().unwrap_or("-");
        let params = params_display(&route.params);

        table.row_colored(&[
            (method_str, color),
            (name, None),
            (&params, None),
            (&route.path, None),
        ]);
    }

    table.render();
}

const START_TAG: &str = "__RUME_ROUTES_JSON_START__";
const END_TAG: &str = "__RUME_ROUTES_JSON_END__";

/// Extracts the machine-readable route payload embedded between marker tags.
fn extract_routes_json(stdout: &str) -> Option<&str> {
    stdout.find(START_TAG).and_then(|start| {
        let after_start = &stdout[start + START_TAG.len()..];
        after_start
            .find(END_TAG)
            .map(|end| after_start[..end].trim())
    })
}

fn parse_routes(json: &str) -> Result<Vec<RouteInfo>, serde_json::Error> {
    serde_json::from_str(json)
}

fn routes_to_json(routes: &[RouteInfo]) -> String {
    serde_json::to_string_pretty(routes).unwrap_or_else(|_| "[]".to_string())
}

fn params_display(params: &[String]) -> String {
    if params.is_empty() {
        "[]".to_string()
    } else {
        format!("[{}]", params.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_routes_json_requires_both_markers_in_order() {
        assert_eq!(
            extract_routes_json(
                "noise __RUME_ROUTES_JSON_START__ [1] __RUME_ROUTES_JSON_END__ tail"
            ),
            Some("[1]")
        );
        assert_eq!(extract_routes_json("__RUME_ROUTES_JSON_START__ [1]"), None);
        assert_eq!(extract_routes_json("[1] __RUME_ROUTES_JSON_END__"), None);
        assert_eq!(
            extract_routes_json("__RUME_ROUTES_JSON_START__ __RUME_ROUTES_JSON_END__"),
            Some("")
        );
    }

    #[test]
    fn parse_routes_rejects_malformed_payloads() {
        assert!(parse_routes("not json").is_err());
        assert!(parse_routes(r#"{"method":"GET"}"#).is_err());
        assert!(parse_routes("[]").unwrap().is_empty());
    }

    #[test]
    fn routes_to_json_round_trips_empty_and_populated_lists() {
        assert_eq!(routes_to_json(&[]), "[]");

        use rume::routing::RouteSpec;

        let routes = vec![
            RouteSpec::get("/users/:id")
                .r#as("users.show")
                .into_route_info(),
        ];
        let rendered = routes_to_json(&routes);
        let parsed: Vec<RouteInfo> = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].path, "/users/:id");
        assert_eq!(parsed[0].params, vec!["id".to_string()]);
    }

    #[test]
    fn params_display_renders_empty_and_joined_lists() {
        assert_eq!(params_display(&[]), "[]");
        assert_eq!(
            params_display(&["id".to_string(), "slug".to_string()]),
            "[id, slug]"
        );
    }
}
