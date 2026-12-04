//! Source-quality ratchets for inline SQL and string-built HTML.
//!
//! Counts per-file occurrences in non-test Rust source and compares them with a
//! committed baseline. Counts may go down freely; any increase fails the check.
//! Test modules and `tests/` directories are excluded.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::util::workspace_root;

/// File recording the accepted per-file counts.
pub const BASELINE_FILE: &str = "quality-baseline.txt";

/// Runs the quality audit, optionally rewriting the baseline.
pub fn run_quality(update: bool) -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace_root()?;
    let mut counts = BTreeMap::new();
    for tree in ["crates", "extensions", "apps", "workbench"] {
        collect(&root, &root.join(tree), &mut counts)?;
    }
    counts.retain(|_, count| *count > 0);

    let baseline_path = root.join(BASELINE_FILE);
    if update {
        let mut lines: Vec<String> = counts
            .iter()
            .map(|(key, count)| format!("{key}={count}"))
            .collect();
        lines.sort();
        fs::write(&baseline_path, format!("{}\n", lines.join("\n")))?;
        println!(
            "wrote {} entries to {}",
            counts.len(),
            baseline_path.display()
        );
        return Ok(());
    }

    let baseline = read_baseline(&baseline_path)?;
    let mut regressions = Vec::new();
    for (key, count) in &counts {
        let accepted = baseline.get(key).copied().unwrap_or(0);
        if *count > accepted {
            regressions.push(format!("{key}: {count} (baseline {accepted})"));
        }
    }
    if regressions.is_empty() {
        println!("quality ok: {} tracked files within baseline", counts.len());
        Ok(())
    } else {
        for regression in &regressions {
            eprintln!("quality regression: {regression}");
        }
        Err(format!(
            "{} file(s) regressed; reduce inline SQL/HTML or run `xtask quality --update` after review",
            regressions.len()
        )
        .into())
    }
}

fn read_baseline(path: &Path) -> Result<BTreeMap<String, u64>, Box<dyn std::error::Error>> {
    let mut baseline = BTreeMap::new();
    if !path.exists() {
        return Ok(baseline);
    }
    for line in fs::read_to_string(path)?.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, count)) = line.rsplit_once('=') else {
            continue;
        };
        baseline.insert(key.to_string(), count.parse()?);
    }
    Ok(baseline)
}

fn collect(
    root: &Path,
    directory: &Path,
    counts: &mut BTreeMap<String, u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !directory.exists() {
        return Ok(());
    }
    let mut pending = vec![directory.to_path_buf()];
    while let Some(path) = pending.pop() {
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                if path.file_name().is_some_and(|name| name == "target") {
                    continue;
                }
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && !path.components().any(|part| part.as_os_str() == "tests")
            {
                scan(root, &path, counts)?;
            }
        }
    }
    Ok(())
}

fn scan(
    root: &Path,
    path: &Path,
    counts: &mut BTreeMap<String, u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let relative = path
        .strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string();
    let text = fs::read_to_string(path)?;
    let mut in_tests = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("#[cfg(test)]") || trimmed == "mod tests {" {
            in_tests = true;
        }
        if in_tests {
            continue;
        }
        if contains_sql(line) {
            *counts.entry(format!("sql:{relative}")).or_default() += 1;
        }
        if contains_html(line) {
            *counts.entry(format!("html:{relative}")).or_default() += 1;
        }
    }
    Ok(())
}

fn contains_sql(line: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "SELECT ",
        "INSERT ",
        "UPDATE ",
        "DELETE ",
        "CREATE TABLE",
        "ALTER TABLE",
    ];
    KEYWORDS.iter().any(|keyword| {
        line.contains(&format!("\"{keyword}")) || line.contains(&format!("r#\"{keyword}"))
    })
}

fn contains_html(line: &str) -> bool {
    let markers = [
        "format!(\"<",
        "push_str(\"<",
        "format!(r#\"<",
        "push_str(r#\"<",
    ];
    markers.iter().any(|marker| line.contains(marker))
}
