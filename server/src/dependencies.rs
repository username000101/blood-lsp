use std::collections::HashSet;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::workspace::canonical_path;

/// Discover read-only dependency roots for the opened workspace.
///
/// Blood does not vendor fetched packages into the project. `package.blood`
/// declares dependencies, `package.lock` pins their content hash, and the
/// extracted sources live in the global package cache under that hash.
/// Local path dependencies and workspace members are returned as well, so a
/// dependency outside the opened editor folder still participates in
/// completion, hover, signature help, and go-to-definition.
pub fn discover_dependency_roots(workspace_roots: &[PathBuf]) -> Vec<PathBuf> {
    let cache_roots = package_cache_roots();
    discover_dependency_roots_with_cache(workspace_roots, &cache_roots)
}

fn discover_dependency_roots_with_cache(
    workspace_roots: &[PathBuf],
    cache_roots: &[PathBuf],
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();

    for manifest_dir in manifest_dirs(workspace_roots) {
        if let Ok(lock) = std::fs::read_to_string(manifest_dir.join("package.lock")) {
            for hash in locked_hashes(&lock) {
                for cache_root in cache_roots {
                    push_existing(&mut roots, &mut seen, cache_root.join(&hash));
                }
            }
        }

        if let Ok(manifest) = std::fs::read_to_string(manifest_dir.join("package.blood")) {
            for path in path_dependency_paths(&manifest) {
                push_existing(&mut roots, &mut seen, manifest_dir.join(path));
            }
        }

        if let Ok(workspace) = std::fs::read_to_string(manifest_dir.join("workspace.blood")) {
            for member in workspace_members(&workspace) {
                for path in expand_member_glob(&manifest_dir, &member) {
                    push_existing(&mut roots, &mut seen, path);
                }
            }
        }
    }

    // A dependency already inside an opened workspace is indexed as ordinary
    // editable workspace code; do not downgrade it to read-only dependency
    // code merely because another package depends on it.
    roots.retain(|root| {
        !workspace_roots
            .iter()
            .any(|workspace_root| root.starts_with(canonical_path(workspace_root)))
    });
    roots
}

fn push_existing(roots: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: PathBuf) {
    if !path.is_dir() {
        return;
    }
    let path = canonical_path(&path);
    if seen.insert(path.clone()) {
        roots.push(path);
    }
}

fn manifest_dirs(workspace_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();

    for root in workspace_roots {
        let root = canonical_path(root);

        // The editor may open a subdirectory of a package.
        let mut current = Some(root.as_path());
        while let Some(dir) = current {
            if has_manifest(dir) {
                push_dir(&mut dirs, &mut seen, dir.to_path_buf());
                break;
            }
            current = dir.parent();
        }

        let walker = WalkDir::new(&root)
            .follow_links(false)
            .max_depth(8)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 || !entry.file_type().is_dir() {
                    return true;
                }
                !matches!(
                    entry.file_name().to_string_lossy().as_ref(),
                    ".blood" | ".git" | "target" | "node_modules" | "dist" | "out"
                )
            });
        for entry in walker.flatten() {
            if entry.file_type().is_dir() && has_manifest(entry.path()) {
                push_dir(&mut dirs, &mut seen, entry.path().to_path_buf());
            }
        }
    }

    dirs
}

fn push_dir(dirs: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: PathBuf) {
    let path = canonical_path(&path);
    if seen.insert(path.clone()) {
        dirs.push(path);
    }
}

fn has_manifest(dir: &Path) -> bool {
    dir.join("package.blood").is_file()
        || dir.join("workspace.blood").is_file()
        || dir.join("package.lock").is_file()
}

fn locked_hashes(lock: &str) -> Vec<String> {
    let mut hashes = Vec::new();
    let mut rest = lock;
    while let Some(start) = rest.find("blake3:") {
        let tail = &rest[start + "blake3:".len()..];
        let hash: String = tail.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        if hash.len() == 64 && !hashes.contains(&hash) {
            hashes.push(hash);
        }
        rest = tail;
    }
    hashes
}

fn path_dependency_paths(manifest: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut rest = manifest;
    while let Some(start) = rest.find(".Path") {
        let tail = &rest[start + ".Path".len()..];
        // Only look inside this source expression, not at a later field that
        // happens to be called `path`.
        let window = &tail[..tail.len().min(240)];
        if let Some(path_at) = window.find("path:") {
            if let Some(value) = quoted_value(&window[path_at + "path:".len()..]) {
                if !paths.contains(&value) {
                    paths.push(value);
                }
            }
        }
        rest = tail;
    }
    paths
}

fn workspace_members(workspace: &str) -> Vec<String> {
    let Some(members_at) = workspace.find("members:") else {
        return Vec::new();
    };
    let tail = &workspace[members_at + "members:".len()..];
    let Some(open) = tail.find('[') else {
        return Vec::new();
    };
    let Some(close) = tail[open..].find(']') else {
        return Vec::new();
    };
    quoted_values(&tail[open + 1..open + close])
}

fn quoted_values(text: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut rest = text;
    while let Some(value) = quoted_value(rest) {
        let consumed = rest.find(&format!("\"{value}\"")).unwrap_or(0) + value.len() + 2;
        values.push(value);
        rest = &rest[consumed.min(rest.len())..];
    }
    values
}

fn quoted_value(text: &str) -> Option<String> {
    let start = text.find('"')? + 1;
    let tail = &text[start..];
    let end = tail.find('"')?;
    Some(tail[..end].to_string())
}

fn expand_member_glob(root: &Path, member: &str) -> Vec<PathBuf> {
    if let Some(prefix) = member.strip_suffix("/**") {
        let base = root.join(prefix);
        let mut out = Vec::new();
        for entry in WalkDir::new(base).max_depth(8).into_iter().flatten() {
            if entry.file_type().is_dir() && entry.path().join("package.blood").is_file() {
                out.push(entry.path().to_path_buf());
            }
        }
        return out;
    }
    if let Some(prefix) = member.strip_suffix("/*") {
        let base = root.join(prefix);
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(base) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    out.push(entry.path());
                }
            }
        }
        return out;
    }
    vec![root.join(member)]
}

fn package_cache_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(cache) = std::env::var_os("BLOOD_PKG_CACHE") {
        roots.push(PathBuf::from(cache));
    }
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME") {
        roots.push(PathBuf::from(cache).join("blood").join("v1").join("pkgs"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(
            PathBuf::from(home)
                .join(".cache")
                .join("blood")
                .join("v1")
                .join("pkgs"),
        );
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        roots.push(
            PathBuf::from(local_app_data)
                .join("blood")
                .join("cache")
                .join("v1")
                .join("pkgs"),
        );
    }
    // When ~/.cache/blood is group/other-writable Blood falls back to a
    // per-user temporary cache. Mirror that location so completion still
    // works on shared machines and in containers.
    if let Some(uid) = current_uid() {
        roots.push(
            std::env::temp_dir()
                .join(format!("blood-cache-{uid}"))
                .join("v1")
                .join("pkgs"),
        );
    }
    roots
}

fn current_uid() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("Uid:")
            .and_then(|rest| rest.split_whitespace().next())
            .map(ToString::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_locked_cache_and_path_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let local = dir.path().join("local-lib");
        let cache = dir.path().join("cache");
        let hash = "a".repeat(64);
        let cached = cache.join(&hash);
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&cached).unwrap();
        std::fs::write(
            app.join("package.blood"),
            "Package { name: \"app\" deps: [Dep { name: \"local\", source: .Path { path: \"../local-lib\" } }] }\n",
        )
        .unwrap();
        std::fs::write(
            app.join("package.lock"),
            format!("Lock {{ deps: [LockedDep {{ hash: \"blake3:{hash}\" }}] }}\n"),
        )
        .unwrap();
        std::fs::write(local.join("package.blood"), "Package { name: \"local\" }\n").unwrap();
        std::fs::write(cached.join("package.blood"), "Package { name: \"csv\" }\n").unwrap();

        let roots = discover_dependency_roots_with_cache(&[app], &[cache]);
        assert!(roots.contains(&canonical_path(&local)));
        assert!(roots.contains(&canonical_path(&cached)));
    }

    #[test]
    fn workspace_members_inside_open_root_stay_editable() {
        let dir = tempfile::tempdir().unwrap();
        let member = dir.path().join("pkg").join("lib");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            dir.path().join("workspace.blood"),
            "Workspace { members: [\"pkg/*\"] }\n",
        )
        .unwrap();
        std::fs::write(member.join("package.blood"), "Package { name: \"lib\" }\n").unwrap();

        let roots = discover_dependency_roots_with_cache(&[dir.path().to_path_buf()], &[]);
        assert!(roots.is_empty());
    }
}
