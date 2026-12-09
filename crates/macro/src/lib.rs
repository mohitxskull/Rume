//! Procedural macros for Rume persistence: SQL asset embedding and migration discovery.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro::TokenStream;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::{Ident, LitStr, Token, Visibility, parse_macro_input};

mod fill;
mod from_row;
mod live;
mod model;
mod openapi_schema;
mod views;

struct SqlAssetsArgs {
    vis: Visibility,
    mod_name: Ident,
    dir_path: LitStr,
    /// Root path used for generated items (default `::rume`).
    crate_path: syn::Path,
}

/// Parses an optional trailing `crate = <path>` override.
fn parse_crate_override(input: ParseStream) -> syn::Result<Option<syn::Path>> {
    if input.is_empty() {
        return Ok(None);
    }
    let _semi: Option<Token![;]> = input.parse()?;
    if input.is_empty() {
        return Ok(None);
    }
    let keyword: Ident = input.parse()?;
    if keyword != "crate" {
        return Err(syn::Error::new(
            keyword.span(),
            "expected `crate = <path>` after the directory",
        ));
    }
    let _eq: Token![=] = input.parse()?;
    let path: syn::Path = input.parse()?;
    let _semi: Option<Token![;]> = input.parse()?;
    Ok(Some(path))
}

impl Parse for SqlAssetsArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.peek(LitStr) {
            let dir_path: LitStr = input.parse()?;
            let crate_path =
                parse_crate_override(input)?.unwrap_or_else(|| syn::parse_quote!(::rume));
            let vis = Visibility::Public(syn::token::Pub::default());
            let mod_name = Ident::new("queries", proc_macro2::Span::call_site());
            return Ok(Self {
                vis,
                mod_name,
                dir_path,
                crate_path,
            });
        }

        let vis: Visibility = input.parse()?;
        let _mod_tok: Token![mod] = input.parse()?;
        let mod_name: Ident = input.parse()?;
        let from_ident: Ident = input.parse()?;
        if from_ident != "from" {
            return Err(syn::Error::new(
                from_ident.span(),
                "expected 'from', syntax: `pub mod <name> from \"<path>\";`",
            ));
        }
        let dir_path: LitStr = input.parse()?;
        let crate_path = parse_crate_override(input)?.unwrap_or_else(|| syn::parse_quote!(::rume));

        Ok(Self {
            vis,
            mod_name,
            dir_path,
            crate_path,
        })
    }
}

#[derive(Debug)]
struct SqlFileItem {
    relative_path: String,
    dialect: Option<String>,
    namespace: String,
    query_ident: String,
    logical_name: String,
}

fn walk_sql_files(
    dir: &Path,
    span: proc_macro2::Span,
    out: &mut Vec<PathBuf>,
) -> Result<(), syn::Error> {
    // Why: `walkdir::WalkDir` with `follow_links(false)` prevents symlink cycles from
    // causing infinite recursion / stack overflow at compile time and guarantees
    // deterministic ordering via `sort_by_file_name()`.
    for entry in walkdir::WalkDir::new(dir)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry.map_err(|e| {
            syn::Error::new(
                span,
                format!("sql_assets!: failed to walk directory {dir:?}: {e}"),
            )
        })?;
        let file_type = entry.file_type();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_file() && entry.path().extension().is_some_and(|ext| ext == "sql") {
            out.push(entry.into_path());
        }
    }
    Ok(())
}

fn sanitize_ident(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c.to_ascii_uppercase());
        } else {
            out.push('_');
        }
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{out}")
    } else {
        out
    }
}

fn validate_namespace_ident(
    namespace: &str,
    rel_path: &str,
    span: proc_macro2::Span,
) -> Result<Ident, syn::Error> {
    // Why: `syn::parse_str::<Ident>("r#type")` succeeds for raw identifiers, whereas
    // `Ident::new("r#type", ...)` panics. Construct raw idents via `Ident::new_raw`
    // (or return `syn::Error` if invalid, e.g. `r#self`) so codegen never panics (`RC-18`).
    let mut ident = syn::parse_str::<Ident>(namespace).map_err(|_| {
        syn::Error::new(
            span,
            format!(
                "sql_assets!: subdirectory namespace '{namespace}' (from '{rel_path}') is not a valid Rust identifier",
            ),
        )
    })?;
    ident.set_span(span);
    Ok(ident)
}

fn ident_from_validated(name: &str, span: proc_macro2::Span) -> Ident {
    if let Some(raw) = name.strip_prefix("r#") {
        Ident::new_raw(raw, span)
    } else {
        Ident::new(name, span)
    }
}

/// Maps a dialect directory name to the canonical `SqlDialect` variant path.
fn sql_dialect_tokens(dialect: &str, crate_path: &syn::Path) -> Option<proc_macro2::TokenStream> {
    match dialect {
        "postgres" | "postgresql" => {
            Some(quote! { #crate_path::persistence::SqlDialect::Postgres })
        }
        "mysql" | "mariadb" => Some(quote! { #crate_path::persistence::SqlDialect::MySql }),
        "sqlite" => Some(quote! { #crate_path::persistence::SqlDialect::Sqlite }),
        _ => None,
    }
}

fn validate_query_ident(
    file_name: &str,
    query_name: &str,
    span: proc_macro2::Span,
) -> Result<String, syn::Error> {
    if syn::parse_str::<syn::Ident>(query_name).is_err() {
        return Err(syn::Error::new(
            span,
            format!(
                "sql_assets!: SQL filename '{file_name}' contains invalid Rust identifier '{query_name}'",
            ),
        ));
    }
    let query_ident = sanitize_ident(query_name);
    // Why: Unicode identifiers such as `α` pass `syn::parse_str::<Ident>`
    // before ASCII sanitization, then collapse to `"_"`, which panics in
    // `Ident::new`. Re-validate the sanitized identifier to emit a clean
    // `compile_error!` instead.
    if syn::parse_str::<syn::Ident>(&query_ident).is_err() {
        return Err(syn::Error::new(
            span,
            format!(
                "sql_assets!: sanitized identifier '{query_ident}' from SQL filename '{file_name}' is not a valid Rust identifier",
            ),
        ));
    }
    Ok(query_ident)
}

type ByDialect<'a> = BTreeMap<String, BTreeMap<String, Vec<&'a SqlFileItem>>>;
type ByNamespace<'a> = BTreeMap<String, BTreeMap<String, &'a SqlFileItem>>;

fn organize_sql_items<'a>(
    items: &'a [SqlFileItem],
    span: proc_macro2::Span,
) -> Result<(ByDialect<'a>, ByNamespace<'a>), syn::Error> {
    // Check for collision within the same dialect and namespace
    let mut seen_in_ns: BTreeSet<(Option<String>, String, String)> = BTreeSet::new();
    for item in items {
        let key = (
            item.dialect.clone(),
            item.namespace.clone(),
            item.query_ident.clone(),
        );
        if !seen_in_ns.insert(key) {
            let dialect_label = item.dialect.as_deref().unwrap_or("common");
            return Err(syn::Error::new(
                span,
                format!(
                    "sql_assets!: duplicate query identifier '{}' in dialect '{}', namespace '{}' (file: {})",
                    item.query_ident, dialect_label, item.namespace, item.relative_path
                ),
            ));
        }
    }

    // 1. Organize by dialect: dialect -> namespace -> Vec<Item>
    let mut by_dialect: ByDialect<'a> = BTreeMap::new();
    for item in items {
        if let Some(dialect) = &item.dialect {
            by_dialect
                .entry(dialect.clone())
                .or_default()
                .entry(item.namespace.clone())
                .or_default()
                .push(item);
        }
    }

    // 2. Reject dialect/namespace module collisions (e.g. `sql/postgres/postgres/list.sql`)
    // where a flat namespace submodule would have the same name as a dialect submodule.
    for item in items {
        if by_dialect.contains_key(&item.namespace) {
            return Err(syn::Error::new(
                span,
                format!(
                    "sql_assets!: namespace '{}' (file: {}) collides with dialect module '{}'",
                    item.namespace, item.relative_path, item.namespace
                ),
            ));
        }
    }

    // 3. Organize flat namespace bindings:
    // - If a generic (non-dialect) query exists for `(namespace, query_ident)`, use it.
    // - If only dialect-specific queries exist, allow a flat binding only when unambiguous
    //   (exactly one dialect defines it); reject multi-dialect ambiguity with `compile_error!`.
    let mut flat_candidates: BTreeMap<(String, String), Vec<&'a SqlFileItem>> = BTreeMap::new();
    for item in items {
        flat_candidates
            .entry((item.namespace.clone(), item.query_ident.clone()))
            .or_default()
            .push(item);
    }

    let mut by_namespace: ByNamespace<'a> = BTreeMap::new();
    for ((namespace, query_ident), candidates) in flat_candidates {
        if let Some(generic) = candidates.iter().find(|item| item.dialect.is_none()) {
            by_namespace
                .entry(namespace)
                .or_default()
                .insert(query_ident, *generic);
        } else if candidates.len() == 1 {
            by_namespace
                .entry(namespace)
                .or_default()
                .insert(query_ident, candidates[0]);
        } else {
            let dialects: Vec<&str> = candidates
                .iter()
                .filter_map(|item| item.dialect.as_deref())
                .collect();
            return Err(syn::Error::new(
                span,
                format!(
                    "sql_assets!: ambiguous flat query '{}::{}' defined in multiple dialects ({}) with no generic fallback",
                    namespace,
                    query_ident,
                    dialects.join(", ")
                ),
            ));
        }
    }

    Ok((by_dialect, by_namespace))
}

/// Resolves `raw_rel` inside `manifest_dir`, rejecting path traversal (`..`,
/// absolute paths, and symlinks that escape the crate root).
///
/// Why: proc-macros run at compile time with the caller's `CARGO_MANIFEST_DIR`;
/// canonicalizing both `manifest_dir` and the target directory guarantees
/// neither `..` segments nor symlinks can read files outside the crate.
fn resolve_manifest_subdir(
    manifest_dir: &str,
    raw_rel: &str,
    macro_name: &str,
    span: proc_macro2::Span,
) -> Result<(PathBuf, PathBuf, String), syn::Error> {
    // Why: on Unix, `\` is a literal filename character rather than a path separator.
    // Rejecting backslashes on Unix prevents `Path::join` from validating a directory
    // literally named `sql\archive` while `normalized_rel` emits `sql/archive`.
    if cfg!(unix) && raw_rel.contains('\\') {
        return Err(syn::Error::new(
            span,
            format!("{macro_name}: path '{raw_rel}' must use '/' separators on Unix"),
        ));
    }

    let rel_path = Path::new(raw_rel);
    if raw_rel.is_empty()
        || rel_path.is_absolute()
        || raw_rel.starts_with('/')
        || raw_rel.starts_with('\\')
        || rel_path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(syn::Error::new(
            span,
            format!(
                "{macro_name}: path '{raw_rel}' must be a relative path within CARGO_MANIFEST_DIR without '..' components"
            ),
        ));
    }

    let full_dir = Path::new(manifest_dir).join(rel_path);
    if !full_dir.exists() {
        return Err(syn::Error::new(
            span,
            format!("{macro_name}: directory '{raw_rel}' not found at {full_dir:?}"),
        ));
    }

    let canonical_manifest = fs::canonicalize(manifest_dir).map_err(|e| {
        syn::Error::new(
            span,
            format!(
                "{macro_name}: failed to canonicalize CARGO_MANIFEST_DIR '{manifest_dir}': {e}"
            ),
        )
    })?;
    let canonical_dir = fs::canonicalize(&full_dir).map_err(|e| {
        syn::Error::new(
            span,
            format!("{macro_name}: failed to canonicalize directory {full_dir:?}: {e}"),
        )
    })?;

    if !canonical_dir.starts_with(&canonical_manifest) {
        return Err(syn::Error::new(
            span,
            format!("{macro_name}: directory '{raw_rel}' resolves outside CARGO_MANIFEST_DIR"),
        ));
    }

    let normalized_rel = raw_rel.replace('\\', "/").trim_end_matches('/').to_string();
    Ok((canonical_manifest, canonical_dir, normalized_rel))
}

fn verify_file_within_manifest(
    path: &Path,
    canonical_manifest: &Path,
    macro_name: &str,
    span: proc_macro2::Span,
) -> Result<(), syn::Error> {
    let canonical_file = fs::canonicalize(path).map_err(|e| {
        syn::Error::new(
            span,
            format!("{macro_name}: failed to canonicalize SQL file {path:?}: {e}"),
        )
    })?;
    if !canonical_file.starts_with(canonical_manifest) {
        return Err(syn::Error::new(
            span,
            format!("{macro_name}: SQL file {path:?} resolves outside CARGO_MANIFEST_DIR"),
        ));
    }
    Ok(())
}

/// Discovers, embeds, and registers compile-time SQL query assets.
///
/// # Usage
/// ```ignore
/// rume::sql_assets! { pub mod queries from "sql"; }
/// // Or:
/// rume::sql_assets!("sql");
/// ```
#[proc_macro]
pub fn sql_assets(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as SqlAssetsArgs);
    let crate_path = &args.crate_path;
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let (canonical_manifest, full_sql_dir, sql_dir_rel) = match resolve_manifest_subdir(
        &manifest_dir,
        &args.dir_path.value(),
        "sql_assets!",
        args.dir_path.span(),
    ) {
        Ok(res) => res,
        Err(err) => return err.to_compile_error().into(),
    };

    let mut sql_paths = Vec::new();
    if let Err(err) = walk_sql_files(&full_sql_dir, args.dir_path.span(), &mut sql_paths) {
        return err.to_compile_error().into();
    }

    let mut items = Vec::new();
    for path in sql_paths {
        if let Err(err) = verify_file_within_manifest(
            &path,
            &canonical_manifest,
            "sql_assets!",
            args.dir_path.span(),
        ) {
            return err.to_compile_error().into();
        }
        if let Ok(rel) = path.strip_prefix(&full_sql_dir) {
            let components: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect();
            if components.is_empty() {
                continue;
            }

            let full_rel_from_manifest = format!(
                "{}/{}",
                sql_dir_rel,
                rel.to_string_lossy().replace('\\', "/")
            );

            let (dialect, remaining) = match components[0].as_str() {
                "postgres" | "postgresql" | "sqlite" | "mysql" | "mariadb" => {
                    (Some(components[0].clone()), &components[1..])
                }
                _ => (None, &components[..]),
            };

            if remaining.is_empty() {
                continue;
            }

            let file_name = &remaining[remaining.len() - 1];
            let query_name = file_name.trim_end_matches(".sql");
            let query_ident =
                match validate_query_ident(file_name, query_name, args.dir_path.span()) {
                    Ok(ident) => ident,
                    Err(err) => return err.to_compile_error().into(),
                };

            let namespace = if remaining.len() > 1 {
                remaining[..remaining.len() - 1].join("_")
            } else {
                "common".to_string()
            };
            if let Err(err) =
                validate_namespace_ident(&namespace, &full_rel_from_manifest, args.dir_path.span())
            {
                return err.to_compile_error().into();
            }

            let logical_name = match &dialect {
                Some(d) => format!("{d}.{namespace}.{query_name}"),
                None => format!("{namespace}.{query_name}"),
            };

            items.push(SqlFileItem {
                relative_path: full_rel_from_manifest,
                dialect,
                namespace,
                query_ident,
                logical_name,
            });
        }
    }

    let (by_dialect, by_namespace) = match organize_sql_items(&items, args.dir_path.span()) {
        Ok(res) => res,
        Err(err) => return err.to_compile_error().into(),
    };

    // Generate dialect submodules
    let dialect_mods = by_dialect.iter().map(|(dialect_name, namespaces)| {
        let dialect_ident = Ident::new(dialect_name, proc_macro2::Span::call_site());
        let ns_mods = namespaces.iter().map(|(ns_name, query_items)| {
            let ns_ident = ident_from_validated(ns_name, proc_macro2::Span::call_site());
            let query_consts = query_items.iter().map(|q| {
                let const_ident = Ident::new(&q.query_ident, proc_macro2::Span::call_site());
                let logical_name = &q.logical_name;
                let rel_path = &q.relative_path;
                let dialect_expr = match &q.dialect {
                    Some(d) => match sql_dialect_tokens(d, crate_path) {
                        Some(path) => quote! { ::core::option::Option::Some(#path) },
                        None => {
                            let msg = format!("sql_assets!: unsupported SQL dialect '{d}'");
                            quote! { ::core::compile_error!(#msg) }
                        }
                    },
                    None => quote! { ::core::option::Option::None },
                };
                quote! {
                    pub const #const_ident: #crate_path::persistence::SqlQuery<'static> =
                        #crate_path::persistence::SqlQuery::new(
                            #logical_name,
                            #rel_path,
                            #dialect_expr,
                            ::core::include_str!(::core::concat!(::core::env!("CARGO_MANIFEST_DIR"), "/", #rel_path)),
                        );
                }
            });
            quote! {
                pub mod #ns_ident {
                    #(#query_consts)*
                }
            }
        });
        quote! {
            pub mod #dialect_ident {
                #(#ns_mods)*
            }
        }
    });

    // Generate flat namespace submodules
    let flat_ns_mods = by_namespace.iter().map(|(ns_name, queries)| {
        let ns_ident = ident_from_validated(ns_name, proc_macro2::Span::call_site());
        let query_consts = queries.iter().map(|(q_ident_str, q)| {
            let const_ident = Ident::new(q_ident_str, proc_macro2::Span::call_site());
            let logical_name = &q.logical_name;
            let rel_path = &q.relative_path;
            let dialect_expr = match &q.dialect {
                Some(d) => match sql_dialect_tokens(d, crate_path) {
                    Some(path) => quote! { ::core::option::Option::Some(#path) },
                    None => {
                        let msg = format!("sql_assets!: unsupported SQL dialect '{d}'");
                        quote! { ::core::compile_error!(#msg) }
                    }
                },
                None => quote! { ::core::option::Option::None },
            };
            quote! {
                pub const #const_ident: #crate_path::persistence::SqlQuery<'static> =
                    #crate_path::persistence::SqlQuery::new(
                        #logical_name,
                        #rel_path,
                        #dialect_expr,
                        ::core::include_str!(::core::concat!(::core::env!("CARGO_MANIFEST_DIR"), "/", #rel_path)),
                    );
            }
        });
        quote! {
            pub mod #ns_ident {
                #(#query_consts)*
            }
        }
    });

    let vis = &args.vis;
    let mod_name = &args.mod_name;

    let expanded = quote! {
        #vis mod #mod_name {
            #(#dialect_mods)*
            #(#flat_ns_mods)*
        }
    };

    expanded.into()
}

fn extract_migration_version(id: &str) -> &str {
    let parts: Vec<&str> = id.split('_').collect();
    let mut version_parts_len = 0;
    for part in &parts {
        // Why: only purely-numeric underscore-separated parts count as version
        // segments. `.any(|c| c.is_ascii_digit())` treated mixed segments like
        // "001a" or "v2" as version parts because they contain a digit. `.all()`
        // requires every character in the segment to be an ASCII digit, and
        // returning "" when no leading segment is purely numeric ensures
        // "001a_add_users" is never treated as version "001a".
        if !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()) {
            version_parts_len += 1;
        } else {
            break;
        }
    }
    if version_parts_len > 0 {
        let end_idx = parts[..version_parts_len]
            .iter()
            .map(|p| p.len())
            .sum::<usize>()
            + (version_parts_len - 1);
        &id[..end_idx]
    } else {
        ""
    }
}

/// Arguments for [`embed_migrations!`]: a directory plus an optional crate path.
struct EmbedMigrationsArgs {
    dir: LitStr,
    crate_path: syn::Path,
}

impl Parse for EmbedMigrationsArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let dir: LitStr = input.parse()?;
        Ok(Self {
            dir,
            crate_path: parse_crate_override(input)?.unwrap_or_else(|| syn::parse_quote!(::rume)),
        })
    }
}

/// Discovers `.up.sql` and `.down.sql` migrations and embeds them into a `Migrator`.
///
/// # Usage
/// ```ignore
/// let migrator = rume::embed_migrations!("migrations").with_rume_core(rume::persistence::SqlDialect::Postgres);
/// // Outside the facade, point the expansion at another crate:
/// let migrator = rume::embed_migrations!("migrations", crate = rume_data);
/// ```
#[proc_macro]
pub fn embed_migrations(input: TokenStream) -> TokenStream {
    let EmbedMigrationsArgs {
        dir: dir_lit,
        crate_path,
    } = parse_macro_input!(input as EmbedMigrationsArgs);
    let crate_path = &crate_path;
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let (canonical_manifest, full_dir, dir_rel) = match resolve_manifest_subdir(
        &manifest_dir,
        &dir_lit.value(),
        "embed_migrations!",
        dir_lit.span(),
    ) {
        Ok(res) => res,
        Err(err) => return err.to_compile_error().into(),
    };

    let mut up_files: BTreeMap<String, String> = BTreeMap::new();
    let mut down_files: BTreeSet<String> = BTreeSet::new();
    let mut seen_versions: BTreeMap<String, String> = BTreeMap::new();

    let entries = match fs::read_dir(&full_dir) {
        Ok(e) => e,
        Err(err) => {
            return syn::Error::new(
                dir_lit.span(),
                format!(
                    "embed_migrations!: failed to read directory {:?}: {err}",
                    full_dir
                ),
            )
            .to_compile_error()
            .into();
        }
    };

    let mut entries_vec = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                return syn::Error::new(
                    dir_lit.span(),
                    format!(
                        "embed_migrations!: failed to read entry in {:?}: {err}",
                        full_dir
                    ),
                )
                .to_compile_error()
                .into();
            }
        };
        entries_vec.push(entry);
    }
    entries_vec.sort_by_key(|e| e.path());

    for entry in entries_vec {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }

        if path.extension().is_some_and(|ext| ext == "sql") {
            if let Err(err) = verify_file_within_manifest(
                &path,
                &canonical_manifest,
                "embed_migrations!",
                dir_lit.span(),
            ) {
                return err.to_compile_error().into();
            }
            let is_up = file_name.ends_with(".up.sql");
            let is_down = file_name.ends_with(".down.sql");
            if !is_up && !is_down {
                return syn::Error::new(
                    dir_lit.span(),
                    format!(
                        "embed_migrations!: malformed migration filename '{file_name}'. Expected format: '<version>_<name>.up.sql' or '<version>_<name>.down.sql'"
                    ),
                )
                .to_compile_error()
                .into();
            }

            let id = if is_up {
                file_name.strip_suffix(".up.sql").unwrap()
            } else {
                file_name.strip_suffix(".down.sql").unwrap()
            };

            let Some((version, name)) = id.split_once('_') else {
                return syn::Error::new(
                    dir_lit.span(),
                    format!(
                        "embed_migrations!: malformed migration filename '{file_name}'. Expected format: '<version>_<name>.up.sql'"
                    ),
                )
                .to_compile_error()
                .into();
            };

            if version.is_empty() || name.is_empty() {
                return syn::Error::new(
                    dir_lit.span(),
                    format!(
                        "embed_migrations!: malformed migration filename '{file_name}'. Expected format: '<version>_<name>.up.sql'"
                    ),
                )
                .to_compile_error()
                .into();
            }

            if is_up {
                let ver_prefix = extract_migration_version(id);
                if !ver_prefix.is_empty()
                    && let Some(existing_file) =
                        seen_versions.insert(ver_prefix.to_string(), file_name.to_string())
                {
                    return syn::Error::new(
                        dir_lit.span(),
                        format!(
                            "embed_migrations!: duplicate migration version prefix '{ver_prefix}' found in '{file_name}' and '{existing_file}'"
                        ),
                    )
                    .to_compile_error()
                    .into();
                }
                let rel_path = format!("{}/{}", dir_rel.replace('\\', "/"), file_name);
                up_files.insert(id.to_string(), rel_path);
            } else {
                down_files.insert(id.to_string());
            }
        }
    }

    // Why: a `.down.sql` without its `.up.sql` is dead weight (or a renamed
    // file) and would silently never be embedded.
    for id in &down_files {
        if !up_files.contains_key(id) {
            return syn::Error::new(
                dir_lit.span(),
                format!(
                    "embed_migrations!: orphan down migration '{id}.down.sql' has no matching '{id}.up.sql'"
                ),
            )
            .to_compile_error()
            .into();
        }
    }

    let migration_calls = up_files.iter().map(|(id, up_rel_path)| {
        let desc = id.replace('_', " ");
        if down_files.contains(id) {
            let down_rel_path = format!("{}/{}.down.sql", dir_rel.replace('\\', "/"), id);
            quote! {
                migrator = migrator.add_migration(
                    #crate_path::persistence::Migration::from_sql(
                        #id,
                        #desc,
                        ::core::include_str!(::core::concat!(::core::env!("CARGO_MANIFEST_DIR"), "/", #up_rel_path)),
                    )
                    .with_down(::core::include_str!(::core::concat!(::core::env!("CARGO_MANIFEST_DIR"), "/", #down_rel_path)))
                );
            }
        } else {
            quote! {
                migrator = migrator.add_migration(
                    #crate_path::persistence::Migration::from_sql(
                        #id,
                        #desc,
                        ::core::include_str!(::core::concat!(::core::env!("CARGO_MANIFEST_DIR"), "/", #up_rel_path)),
                    )
                );
            }
        }
    });

    let expanded = quote! {
        {
            let mut migrator = #crate_path::persistence::Migrator::new();
            #(#migration_calls)*
            migrator
        }
    };

    expanded.into()
}

/// Renders HTML with compile-time tag balancing and escaped interpolation.
///
/// Interpolated values (`{ expr }` in text position) are escaped unless they
/// are already `Html`. Attributes accept literals (`class="card"`) or
/// expressions (`data-id=(post.id)`), and are always escaped.
///
/// The expansion expects `::rume::views` to be in scope. Callers that depend on
/// `rume-views` directly can prefix the markup with `crate = rume_views;`.
#[proc_macro]
pub fn html(input: TokenStream) -> TokenStream {
    views::expand(input)
}

/// Turns an async view function into a live fragment.
///
/// ```ignore
/// #[live(room = "orders")]
/// async fn order_table(ctx: ViewContext) -> Html {
///     html! { <table id="orders"></table> }
/// }
/// ```
///
/// The function must be `async`, take exactly one plain `ViewContext`
/// argument, and return `Html` or `Result<Html, ViewError>`. Options:
/// `room = "..."` (required), `target = "..."` (defaults to the function name),
/// and `crate = path` (defaults to `::rume::views`).
#[proc_macro_attribute]
pub fn live(args: TokenStream, item: TokenStream) -> TokenStream {
    match live::expand(args.into(), item.into()) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// Derives `HasOpenApiSchema` for a struct, reflecting field types, `Option<T>`
/// optionality, `#[serde(...)]` attributes, and common `#[garde(...)]` rules.
#[proc_macro_derive(HasOpenApiSchema, attributes(openapi, serde, garde))]
pub fn derive_has_openapi_schema(input: TokenStream) -> TokenStream {
    openapi_schema::expand(input)
}

/// Derives `FromRow` for a struct with named fields.
#[proc_macro_derive(FromRow, attributes(from_row))]
pub fn derive_from_row(input: TokenStream) -> TokenStream {
    from_row::expand(input)
}

/// Derives the typed `Model` surface: table metadata, typed columns, `query`,
/// `find`, and `FromRow` hydration.
#[proc_macro_derive(
    Model,
    attributes(model, key, column, default, tenant, belongs_to, has_one, has_many)
)]
pub fn derive_model(input: TokenStream) -> TokenStream {
    model::expand(input)
}

/// Derives a `<Model>Create::fill` method from an input struct.
#[proc_macro_derive(Fill, attributes(fills, fill))]
pub fn derive_fill(input: TokenStream) -> TokenStream {
    fill::expand(input)
}

#[cfg(test)]
mod tests {
    use super::{
        SqlFileItem, extract_migration_version, ident_from_validated, organize_sql_items,
        resolve_manifest_subdir, validate_namespace_ident, validate_query_ident, walk_sql_files,
    };

    #[test]
    fn extract_migration_version_requires_all_digit_segments() {
        assert_eq!(extract_migration_version("001_add_users"), "001");
        assert_eq!(
            extract_migration_version("20261118_114500_create_users"),
            "20261118_114500"
        );
        assert_eq!(extract_migration_version("001_oauth2_tokens"), "001");
        assert_eq!(extract_migration_version("001_v2_add_users"), "001");
        assert_ne!(extract_migration_version("001a_add_users"), "001a");
        assert_eq!(extract_migration_version("001a_add_users"), "");
        assert_eq!(extract_migration_version("_add_users"), "");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_manifest_subdir_rejects_backslash_on_unix() {
        // RAII: a panic must not leave the directory (or a symlink cycle) behind.
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("sql/archive")).unwrap();
        std::fs::create_dir_all(dir.path().join(r"sql\archive")).unwrap();
        std::fs::write(dir.path().join("sql/archive/q.sql"), "SELECT 1;").unwrap();
        std::fs::write(dir.path().join(r"sql\archive/q.sql"), "SELECT 2;").unwrap();

        let err = resolve_manifest_subdir(
            dir.path().to_str().unwrap(),
            r"sql\archive",
            "sql_assets!",
            proc_macro2::Span::call_site(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("must use '/' separators on Unix"),
            "unexpected error: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_query_ident_rejects_post_sanitization_underscore_from_unicode() {
        let span = proc_macro2::Span::call_site();
        assert_eq!(
            validate_query_ident("find_user.sql", "find_user", span).unwrap(),
            "FIND_USER"
        );
        // `α` is a valid Unicode Rust Ident before sanitization, but collapses to `"_"`
        // after ASCII sanitization, which must error rather than panicking in `Ident::new`.
        let err = validate_query_ident("α.sql", "α", span).unwrap_err();
        assert!(
            err.to_string().contains("sanitized identifier '_'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn organize_sql_items_rejects_dialect_namespace_collision_and_ambiguous_flat_bindings() {
        let span = proc_macro2::Span::call_site();

        // 1. Dialect/namespace collision: `sql/postgres/postgres/list.sql`
        let colliding = vec![SqlFileItem {
            relative_path: "sql/postgres/postgres/list.sql".to_string(),
            dialect: Some("postgres".to_string()),
            namespace: "postgres".to_string(),
            query_ident: "LIST".to_string(),
            logical_name: "postgres.postgres.list".to_string(),
        }];
        let err = organize_sql_items(&colliding, span).unwrap_err();
        assert!(
            err.to_string().contains("collides with dialect module"),
            "unexpected error: {err}"
        );

        // 2. Ambiguous multi-dialect flat binding with no generic fallback
        let ambiguous = vec![
            SqlFileItem {
                relative_path: "sql/mysql/users/list.sql".to_string(),
                dialect: Some("mysql".to_string()),
                namespace: "users".to_string(),
                query_ident: "LIST".to_string(),
                logical_name: "mysql.users.list".to_string(),
            },
            SqlFileItem {
                relative_path: "sql/postgres/users/list.sql".to_string(),
                dialect: Some("postgres".to_string()),
                namespace: "users".to_string(),
                query_ident: "LIST".to_string(),
                logical_name: "postgres.users.list".to_string(),
            },
        ];
        let err = organize_sql_items(&ambiguous, span).unwrap_err();
        assert!(
            err.to_string().contains("ambiguous flat query"),
            "unexpected error: {err}"
        );

        // 3. Multi-dialect with generic fallback succeeds and binds flat to generic
        let mut with_fallback = ambiguous;
        with_fallback.push(SqlFileItem {
            relative_path: "sql/users/list.sql".to_string(),
            dialect: None,
            namespace: "users".to_string(),
            query_ident: "LIST".to_string(),
            logical_name: "users.list".to_string(),
        });
        let (by_dialect, by_namespace) =
            organize_sql_items(&with_fallback, span).expect("generic fallback resolves ambiguity");
        assert_eq!(by_dialect.len(), 2);
        assert_eq!(by_namespace["users"]["LIST"].dialect, None);
    }

    #[cfg(unix)]
    #[test]
    fn walk_sql_files_skips_directory_symlink_cycles() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("users")).unwrap();
        std::fs::write(dir.path().join("users/list.sql"), "SELECT 1;").unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("users/loop")).unwrap();

        let mut out = Vec::new();
        walk_sql_files(dir.path(), proc_macro2::Span::call_site(), &mut out)
            .expect("walk_sql_files must skip symlink cycles");
        assert_eq!(out.len(), 1);
        assert!(out[0].ends_with("users/list.sql"));
    }

    #[test]
    fn raw_ident_namespace_directory_does_not_panic() {
        let span = proc_macro2::Span::call_site();
        let validated = validate_namespace_ident("r#type", "sql/r#type/list.sql", span)
            .expect("r#type is a valid raw Rust identifier");
        assert_eq!(validated.to_string(), "r#type");

        let generated = ident_from_validated("r#type", span);
        assert_eq!(generated.to_string(), "r#type");

        // Non-raw-eligible keyword like `r#self` must return a clean syn::Error.
        assert!(validate_namespace_ident("r#self", "sql/r#self/list.sql", span).is_err());
    }
}
