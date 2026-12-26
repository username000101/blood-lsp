use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use dashmap::DashMap;
use tower_lsp::lsp_types::{TextDocumentContentChangeEvent, Url};
use walkdir::WalkDir;

use crate::parser::{parse_document, Decl, DeclKind, ParsedDoc};
use crate::text::LineIndex;

#[derive(Debug, Clone)]
pub struct DocumentState {
    pub uri: Url,
    pub text: String,
    pub version: Option<i32>,
    pub is_open: bool,
    pub parsed: Arc<ParsedDoc>,
}

/// Canonicalise a filesystem path for use as a document identity.
///
/// Existing paths go through the OS canonicaliser, which resolves symlinks.
/// For a path that does not exist yet, the nearest existing ancestor is
/// canonicalised and the remainder is normalised lexically, so `a/../b`,
/// `./b`, and a symlinked spelling of the same file share one key.
pub fn canonical_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return strip_windows_verbatim_prefix(canonical);
    }
    let mut ancestor = path;
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while let Some(parent) = ancestor.parent() {
        if let Some(name) = ancestor.file_name() {
            suffix.push(name.to_os_string());
        }
        ancestor = parent;
        if let Ok(canonical) = std::fs::canonicalize(ancestor) {
            let mut out = strip_windows_verbatim_prefix(canonical);
            for part in suffix.iter().rev() {
                if part == ".." {
                    out.pop();
                } else if part != "." {
                    out.push(part);
                }
            }
            return out;
        }
    }
    normalize_path_lexically(path)
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    // `\\?\C:\...` and `C:\...` are the same file; keep the plain spelling
    // so URIs built from it match what editors send.
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

/// Canonicalise a document URI. File URIs are rebuilt from the canonical
/// path, which also normalises percent-encoding, `file://localhost/`, and
/// Windows drive-letter case. Non-file URIs are returned unchanged.
pub fn canonical_uri(uri: &Url) -> Url {
    if uri.scheme() != "file" {
        return uri.clone();
    }
    match uri.to_file_path() {
        Ok(path) => Url::from_file_path(canonical_path(&path)).unwrap_or_else(|_| uri.clone()),
        Err(_) => uri.clone(),
    }
}

/// Multi-file Blood workspace index with live open-document overlays.
#[derive(Debug, Default)]
pub struct Workspace {
    pub docs: DashMap<Url, DocumentState>,
    root_path: std::sync::RwLock<Option<PathBuf>>,
}

impl Workspace {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_root(&self, root: PathBuf) {
        if let Ok(mut guard) = self.root_path.write() {
            *guard = Some(root);
        }
    }

    pub fn root(&self) -> Option<PathBuf> {
        self.root_path.read().ok().and_then(|g| g.clone())
    }

    /// Scan all `.blood` files under `root` (excluding `.blood/`, `.git/`, `target/`, `node_modules/`).
    pub fn index_root(&self, root: &Path) {
        let root = canonical_path(root);
        self.set_root(root.clone());
        let walker = WalkDir::new(&root)
            .follow_links(false)
            .max_depth(12)
            .into_iter()
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                if e.depth() > 0 && e.file_type().is_dir() {
                    return !matches!(
                        name.as_ref(),
                        ".blood" | ".git" | "target" | "node_modules" | "dist" | "out"
                    );
                }
                true
            });

        for entry in walker.flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("blood") {
                continue;
            }
            let Ok(uri) = Url::from_file_path(canonical_path(path)) else {
                continue;
            };
            // Don't overwrite already-open editor buffers
            if self.docs.get(&uri).is_some_and(|d| d.is_open) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(path) {
                let parsed = Arc::new(parse_document(&text));
                self.docs.insert(
                    uri.clone(),
                    DocumentState {
                        uri,
                        text,
                        version: None,
                        is_open: false,
                        parsed,
                    },
                );
            }
        }
    }

    pub fn open_doc(&self, uri: Url, text: String, version: i32) {
        let uri = canonical_uri(&uri);
        let parsed = Arc::new(parse_document(&text));
        self.docs.insert(
            uri.clone(),
            DocumentState {
                uri,
                text,
                version: Some(version),
                is_open: true,
                parsed,
            },
        );
    }

    pub fn update_doc(&self, uri: &Url, text: String, version: i32) {
        let _ = self.apply_changes(
            uri,
            &[TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text,
            }],
            version,
        );
    }

    /// Apply a `didChange` notification and return the resulting full text.
    ///
    /// The server advertises FULL sync, but incremental changes are applied
    /// correctly instead of treating a fragment as the whole document.
    /// Stale versions are ignored so an out-of-order notification cannot
    /// resurrect old text.
    pub fn apply_changes(
        &self,
        uri: &Url,
        changes: &[TextDocumentContentChangeEvent],
        version: i32,
    ) -> Option<String> {
        let canonical = canonical_uri(uri);
        let uri = &canonical;
        let mut text = match self.docs.get(uri) {
            Some(existing) => {
                if existing.is_open && existing.version.is_some_and(|current| version <= current) {
                    return None;
                }
                existing.text.clone()
            }
            None => String::new(),
        };

        for change in changes {
            match change.range {
                None => text = change.text.clone(),
                Some(range) => {
                    let index = LineIndex::new(&text);
                    let start = index.position_to_offset(&text, range.start);
                    let end = index.position_to_offset(&text, range.end);
                    if start > end || end > text.len() {
                        return None;
                    }
                    text.replace_range(start..end, &change.text);
                }
            }
        }

        let parsed = Arc::new(parse_document(&text));
        self.docs.insert(
            uri.clone(),
            DocumentState {
                uri: uri.clone(),
                text: text.clone(),
                version: Some(version),
                is_open: true,
                parsed,
            },
        );
        Some(text)
    }

    pub fn open_docs(&self) -> Vec<DocumentState> {
        let mut docs: Vec<_> = self
            .docs
            .iter()
            .filter(|entry| entry.value().is_open)
            .map(|entry| entry.value().clone())
            .collect();
        docs.sort_by(|a, b| a.uri.as_str().cmp(b.uri.as_str()));
        docs
    }

    /// Refresh a closed file after an external change. Open editor buffers
    /// always win over disk contents.
    pub fn refresh_external(&self, uri: &Url, deleted: bool) {
        let canonical = canonical_uri(uri);
        let uri = &canonical;
        if self.docs.get(uri).is_some_and(|doc| doc.is_open) {
            return;
        }
        if deleted {
            self.docs.remove(uri);
            return;
        }
        let Ok(path) = uri.to_file_path() else {
            return;
        };
        if path.extension().and_then(|e| e.to_str()) != Some("blood") {
            return;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let parsed = Arc::new(parse_document(&text));
                self.docs.insert(
                    uri.clone(),
                    DocumentState {
                        uri: uri.clone(),
                        text,
                        version: None,
                        is_open: false,
                        parsed,
                    },
                );
            }
            Err(_) => {
                self.docs.remove(uri);
            }
        }
    }

    pub fn remove_root(&self, root: &Path) {
        let root = canonical_path(root);
        let uris: Vec<Url> = self
            .docs
            .iter()
            .filter(|entry| !entry.value().is_open)
            .filter(|entry| {
                entry
                    .key()
                    .to_file_path()
                    .is_ok_and(|path| canonical_path(&path).starts_with(&root))
            })
            .map(|entry| entry.key().clone())
            .collect();
        for uri in uris {
            self.docs.remove(&uri);
        }
    }

    pub fn close_doc(&self, uri: &Url) {
        let canonical = canonical_uri(uri);
        let uri = &canonical;
        if let Ok(path) = uri.to_file_path() {
            if let Ok(disk_text) = std::fs::read_to_string(&path) {
                let parsed = Arc::new(parse_document(&disk_text));
                self.docs.insert(
                    uri.clone(),
                    DocumentState {
                        uri: uri.clone(),
                        text: disk_text,
                        version: None,
                        is_open: false,
                        parsed,
                    },
                );
                return;
            }
        }
        self.docs.remove(uri);
    }

    pub fn get(&self, uri: &Url) -> Option<DocumentState> {
        self.docs.get(&canonical_uri(uri)).map(|r| r.clone())
    }

    pub fn is_open(&self, uri: &Url) -> bool {
        self.docs
            .get(&canonical_uri(uri))
            .is_some_and(|doc| doc.is_open)
    }

    /// Find all declarations matching `name` across the workspace (prioritizing `current_uri`).
    pub fn find_decls_by_name(&self, name: &str, current_uri: Option<&Url>) -> Vec<(Url, Decl)> {
        let mut results = Vec::new();
        for entry in self.docs.iter() {
            let uri = entry.key();
            for d in &entry.value().parsed.decls {
                if d.name == name {
                    results.push((uri.clone(), d.clone()));
                }
            }
        }
        if let Some(cur) = current_uri {
            let cur = canonical_uri(cur);
            results.sort_by_key(|(u, _)| if *u == cur { 0 } else { 1 });
        }
        results
    }

    /// Find a struct or enum declaration by type name across the workspace.
    pub fn find_type_decl(&self, type_name: &str) -> Option<(Url, Decl)> {
        let clean = strip_generic_and_view(type_name);
        let short = clean.rsplit('.').next().unwrap_or(clean);
        for entry in self.docs.iter() {
            for d in &entry.value().parsed.decls {
                if matches!(d.kind, DeclKind::Struct | DeclKind::Enum | DeclKind::Trait)
                    && d.name == short
                {
                    return Some((entry.key().clone(), d.clone()));
                }
            }
        }
        None
    }

    /// Find all methods declared for `type_name` (via `fn Type.method(...)` or `impl Type { ... }`).
    pub fn find_methods_for_type(&self, type_name: &str) -> Vec<(Url, Decl)> {
        let clean = strip_generic_and_view(type_name);
        let short = clean.rsplit('.').next().unwrap_or(clean);
        let mut out = Vec::new();
        for entry in self.docs.iter() {
            for d in &entry.value().parsed.decls {
                if d.kind == DeclKind::Method && d.receiver_type.as_deref() == Some(short) {
                    out.push((entry.key().clone(), d.clone()));
                }
            }
        }
        out
    }

    /// Infer the type of an expression or identifier `expr` at `offset` within `doc`.
    pub fn infer_expr_type(
        &self,
        doc: &DocumentState,
        expr: &str,
        offset: usize,
    ) -> Option<String> {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Parenthesised receiver: `(expr)`.
        if trimmed.starts_with('(') && trimmed.ends_with(')') {
            return self.infer_expr_type(doc, &trimmed[1..trimmed.len() - 1], offset);
        }
        // Indexed receiver: `xs[i]`, `map[key]`.
        if trimmed.ends_with(']') {
            if let Some(open) = matching_open_bracket(trimmed) {
                if let Some(base_ty) = self.infer_expr_type(doc, &trimmed[..open], offset) {
                    if let Some(elem) = element_type(&base_ty) {
                        return Some(elem);
                    }
                }
            }
        }
        // Check local variable bindings first
        if let Some(local) = doc.parsed.find_local_at(trimmed, offset) {
            if let Some(ty) = &local.inferred_type {
                return Some(ty.clone());
            }
            // Try inferring from RHS function call return type
            if let Some(call_name) = extract_callee_name(&local.rhs_expr) {
                if let Some((_, decl)) = self.find_decls_by_name(&call_name, Some(&doc.uri)).first()
                {
                    if let Some(ret) = &decl.return_type {
                        return Some(ret.clone());
                    }
                }
            }
        }
        // Check enclosing function parameters
        if let Some(enclosing) = doc.parsed.enclosing_fn(offset) {
            if let Some(param) = enclosing.params.iter().find(|p| p.name == trimmed) {
                if !param.ty.is_empty() {
                    return Some(param.ty.clone());
                }
            }
        }
        // Check literal or constructor
        if let Some(ty) = crate::parser::infer_literal_type(trimmed) {
            return Some(ty);
        }
        // Check direct function call `foo(...)`
        if let Some(call_name) = extract_callee_name(trimmed) {
            if let Some((_, decl)) = self.find_decls_by_name(&call_name, Some(&doc.uri)).first() {
                if let Some(ret) = &decl.return_type {
                    return Some(ret.clone());
                }
            }
        }
        // Check chained field access `a.b`
        if let Some((base, field)) = trimmed.rsplit_once('.') {
            if let Some(base_ty) = self.infer_expr_type(doc, base, offset) {
                if let Some((_, struct_decl)) = self.find_type_decl(&base_ty) {
                    if let Some(f) = struct_decl.fields.iter().find(|f| f.name == field) {
                        return Some(f.ty.clone());
                    }
                }
            }
        }
        // Check if `trimmed` is itself a type name
        if self.find_type_decl(trimmed).is_some() {
            return Some(trimmed.to_string());
        }
        None
    }
}

pub fn strip_generic_and_view(ty: &str) -> &str {
    let t = ty.trim();
    let t = t.strip_prefix("view ").unwrap_or(t).trim();
    t.split('<').next().unwrap_or(t).trim()
}

pub fn extract_callee_name(expr: &str) -> Option<String> {
    let paren = expr.find('(')?;
    let head = expr[..paren].trim();
    let head = head.split('<').next().unwrap_or(head).trim();
    let name = head.rsplit('.').next().unwrap_or(head).trim();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(name.to_string())
}

fn matching_open_bracket(expr: &str) -> Option<usize> {
    let bytes = expr.as_bytes();
    let mut depth = 0i32;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b']' => depth += 1,
            b'[' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn element_type(ty: &str) -> Option<String> {
    let ty = ty.trim();
    let ty = ty.strip_prefix("view ").unwrap_or(ty).trim();
    if let Some(inner) = ty.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        // `[T]` slice or `[T; N]` array.
        return Some(inner.split(';').next().unwrap_or(inner).trim().to_string());
    }
    let open = ty.find('<')?;
    let close = ty.rfind('>')?;
    let base = ty[..open].rsplit('.').next().unwrap_or(&ty[..open]);
    let args = split_generic_args(&ty[open + 1..close]);
    match base {
        "Vec" | "Set" | "Option" | "Box" => args.into_iter().next(),
        "Map" | "OrderedMap" | "SecureMap" => args.into_iter().nth(1),
        _ => None,
    }
}

fn split_generic_args(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (i, ch) in args.char_indices() {
        match ch {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                out.push(args[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = args[start..].trim();
    if !last.is_empty() {
        out.push(last.to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_uri_normalises_localhost_and_percent_encoding() {
        let plain = Url::parse("file:///tmp/my%20file.blood").unwrap();
        let localhost = Url::parse("file://localhost/tmp/my file.blood").unwrap();
        assert_eq!(canonical_uri(&plain), canonical_uri(&localhost));
        assert_eq!(
            canonical_uri(&plain).as_str(),
            "file:///tmp/my%20file.blood"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_and_real_paths_share_one_document() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.blood");
        std::fs::write(&real, "namespace demo\n").unwrap();
        let link = dir.path().join("link.blood");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let ws = Workspace::new();
        let link_uri = Url::from_file_path(&link).unwrap();
        let real_uri = Url::from_file_path(&real).unwrap();
        ws.open_doc(link_uri, "namespace demo\n".to_string(), 1);
        assert!(ws.get(&real_uri).is_some());
        assert_eq!(ws.docs.len(), 1);
    }
}
