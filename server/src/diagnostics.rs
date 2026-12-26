use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range, Url};
use walkdir::WalkDir;

use crate::workspace::{canonical_path, canonical_uri};

/// Find directories worth running `blood check` in for the given workspace
/// roots: the root itself when it is a package/workspace, the nearest
/// enclosing package when the editor opened a subdirectory, or nested
/// packages in a monorepo root.
pub fn discover_check_roots(workspace_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in workspace_roots {
        let root = canonical_path(root);
        if has_manifest(&root) {
            push_unique(&mut roots, root);
            continue;
        }
        if let Some(enclosing) = enclosing_package(&root) {
            push_unique(&mut roots, enclosing);
            continue;
        }
        let nested = nested_packages(&root);
        if nested.is_empty() {
            push_unique(&mut roots, root);
        } else {
            for package in nested {
                push_unique(&mut roots, package);
            }
        }
    }
    roots.truncate(32);
    roots
}

fn push_unique(roots: &mut Vec<PathBuf>, root: PathBuf) {
    if !roots.contains(&root) {
        roots.push(root);
    }
}

fn has_manifest(dir: &Path) -> bool {
    dir.join("package.blood").is_file() || dir.join("workspace.blood").is_file()
}

fn enclosing_package(root: &Path) -> Option<PathBuf> {
    let mut current = root.parent();
    for _ in 0..6 {
        let dir = current?;
        if has_manifest(dir) {
            return Some(canonical_path(dir));
        }
        current = dir.parent();
    }
    None
}

fn nested_packages(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let walker = WalkDir::new(root)
        .follow_links(false)
        .max_depth(4)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() > 0 && entry.file_type().is_dir() {
                let name = entry.file_name().to_string_lossy();
                return !name.starts_with('.')
                    && !matches!(name.as_ref(), "target" | "node_modules" | "dist" | "out");
            }
            true
        });
    for entry in walker.flatten() {
        if entry.file_type().is_dir() && entry.depth() > 0 && has_manifest(entry.path()) {
            push_unique(&mut out, canonical_path(entry.path()));
            if out.len() >= 32 {
                break;
            }
        }
    }
    out
}

/// Run `blood check` for every root and collect diagnostics by canonical URI.
pub async fn run_repo_check(
    blood_bin: &str,
    workspace_roots: &[PathBuf],
) -> HashMap<Url, Vec<Diagnostic>> {
    let mut all: HashMap<Url, Vec<Diagnostic>> = HashMap::new();
    for root in discover_check_roots(workspace_roots) {
        let output = tokio::time::timeout(
            Duration::from_secs(60),
            tokio::process::Command::new(blood_bin)
                .args(["--json", "--all-errors", "check"])
                .current_dir(&root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await;
        let Ok(Ok(output)) = output else {
            continue;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        for (uri, diagnostic) in parse_check_output(&root, &stdout) {
            all.entry(uri).or_default().push(diagnostic);
        }
    }
    all
}

/// Parse `blood --json check` output. Diagnostics are strings such as
/// `[check] rejected type_mismatch: expected i64 (demo.f) at main.blood:3:5`.
pub fn parse_check_output(root: &Path, stdout: &str) -> Vec<(Url, Diagnostic)> {
    let mut messages: Vec<String> = Vec::new();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        if let Some(diagnostics) = value.get("diagnostics").and_then(|d| d.as_array()) {
            messages.extend(
                diagnostics
                    .iter()
                    .filter_map(|d| d.as_str().map(ToString::to_string)),
            );
        }
    }
    if messages.is_empty() {
        // Compact/plain output fallback: one diagnostic per `[check]` line.
        messages.extend(
            stdout
                .lines()
                .filter(|line| line.contains("[check]"))
                .map(ToString::to_string),
        );
    }
    messages
        .iter()
        .filter_map(|message| parse_diagnostic_message(root, message))
        .collect()
}

fn parse_diagnostic_message(root: &Path, message: &str) -> Option<(Url, Diagnostic)> {
    let first_line = message.lines().next()?.trim();
    let (head, location) = first_line.rsplit_once(" at ")?;
    let location = location
        .split_whitespace()
        .next()
        .unwrap_or(location)
        .trim();
    let mut parts = location.rsplitn(3, ':');
    let column: u32 = parts.next()?.parse().ok()?;
    let line: u32 = parts.next()?.parse().ok()?;
    let file = parts.next()?;
    if file.is_empty() || line == 0 || column == 0 {
        return None;
    }
    let path = if Path::new(file).is_absolute() {
        PathBuf::from(file)
    } else {
        root.join(file)
    };
    let uri = canonical_uri(&Url::from_file_path(&path).ok()?);

    let text = head
        .strip_prefix("[check]")
        .unwrap_or(head)
        .trim()
        .strip_prefix("rejected")
        .map(str::trim)
        .unwrap_or(head.trim());
    let code = text
        .split_once(':')
        .map(|(code, _)| code.trim().to_string())
        .filter(|code| {
            !code.is_empty() && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });

    let start = Position::new(line - 1, column - 1);
    let end = Position::new(line - 1, column);
    Some((
        uri,
        Diagnostic {
            range: Range::new(start, end),
            severity: Some(DiagnosticSeverity::ERROR),
            code: code.map(NumberOrString::String),
            source: Some("blood check".to_string()),
            message: text.to_string(),
            ..Default::default()
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_check_diagnostics_for_closed_files() {
        let root = Path::new("/tmp/demo");
        let stdout = r#"{"ok":false,"diagnostics":["[check] rejected type_mismatch: expected `i64`, found `str` (demo.broken) at main.blood:15:26 (expr 0)\n  --> main.blood:15:26","[check] rejected unknown_name: no such thing at sub/other.blood:3:5"]}"#;
        let parsed = parse_check_output(root, stdout);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0.as_str(), "file:///tmp/demo/main.blood");
        assert_eq!(parsed[0].1.range.start, Position::new(14, 25));
        assert_eq!(
            parsed[0].1.code,
            Some(NumberOrString::String("type_mismatch".to_string()))
        );
        assert_eq!(parsed[1].0.as_str(), "file:///tmp/demo/sub/other.blood");
    }

    #[test]
    fn discovers_nested_packages() {
        let dir = tempfile::tempdir().unwrap();
        for package in ["a", "b/nested"] {
            let path = dir.path().join(package);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("package.blood"), "Package {}\n").unwrap();
        }
        let roots = discover_check_roots(&[dir.path().to_path_buf()]);
        assert_eq!(roots.len(), 2);
    }
}
