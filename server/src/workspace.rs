use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use dashmap::DashMap;
use tower_lsp::lsp_types::{TextDocumentContentChangeEvent, Url};
use walkdir::WalkDir;

use crate::parser::{parse_document, Decl, DeclKind, ParsedDoc};
use crate::text::LineIndex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentOrigin {
    Workspace,
    Dependency,
}

#[derive(Debug, Clone)]
pub struct DocumentState {
    pub uri: Url,
    pub text: String,
    pub version: Option<i32>,
    pub is_open: bool,
    pub origin: DocumentOrigin,
    pub parsed: Arc<ParsedDoc>,
}

impl DocumentState {
    pub fn is_dependency(&self) -> bool {
        self.origin == DocumentOrigin::Dependency
    }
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
    dependency_roots: std::sync::RwLock<Vec<PathBuf>>,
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
        self.index_root_with_origin(root, DocumentOrigin::Workspace);
    }

    /// Replace the read-only dependency index with `roots`.
    ///
    /// Dependency documents participate in completion, hover, signature
    /// help, type inference, and go-to-definition. They are marked so rename
    /// and reference edits never write into Blood's package cache.
    pub fn index_dependency_roots(&self, roots: &[PathBuf]) {
        let roots: Vec<PathBuf> = roots.iter().map(|root| canonical_path(root)).collect();
        {
            let mut guard = self
                .dependency_roots
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = roots.clone();
        }
        let stale: Vec<Url> = self
            .docs
            .iter()
            .filter(|entry| entry.value().is_dependency() && !entry.value().is_open)
            .filter(|entry| {
                entry.key().to_file_path().is_ok_and(|path| {
                    let path = canonical_path(&path);
                    !roots.iter().any(|root| path.starts_with(root))
                })
            })
            .map(|entry| entry.key().clone())
            .collect();
        for uri in stale {
            self.docs.remove(&uri);
        }
        for root in &roots {
            self.index_root_with_origin(root, DocumentOrigin::Dependency);
        }
    }

    fn index_root_with_origin(&self, root: &Path, origin: DocumentOrigin) {
        let root = canonical_path(root);
        if origin == DocumentOrigin::Workspace {
            self.set_root(root.clone());
        }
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
            if origin == DocumentOrigin::Dependency && is_test_file(path) {
                continue;
            }
            if entry
                .metadata()
                .is_ok_and(|metadata| metadata.len() > 4 * 1024 * 1024)
            {
                continue;
            }
            let Ok(uri) = Url::from_file_path(canonical_path(path)) else {
                continue;
            };
            // Don't overwrite already-open editor buffers. Workspace code
            // also wins over the same file reached as a dependency.
            if self.docs.get(&uri).is_some_and(|d| {
                d.is_open
                    || (origin == DocumentOrigin::Dependency
                        && d.origin == DocumentOrigin::Workspace)
            }) {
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
                        origin,
                        parsed,
                    },
                );
            }
        }
    }

    pub fn open_doc(&self, uri: Url, text: String, version: i32) {
        let uri = canonical_uri(&uri);
        let origin = self
            .docs
            .get(&uri)
            .map(|doc| doc.origin)
            .unwrap_or(DocumentOrigin::Workspace);
        let parsed = Arc::new(parse_document(&text));
        self.docs.insert(
            uri.clone(),
            DocumentState {
                uri,
                text,
                version: Some(version),
                is_open: true,
                origin,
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
        let (mut text, origin) = match self.docs.get(uri) {
            Some(existing) => {
                if existing.is_open && existing.version.is_some_and(|current| version <= current) {
                    return None;
                }
                (existing.text.clone(), existing.origin)
            }
            None => (String::new(), DocumentOrigin::Workspace),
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
                origin,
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
        let origin = self
            .docs
            .get(uri)
            .map(|doc| doc.origin)
            .unwrap_or(DocumentOrigin::Workspace);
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
                        origin,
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
            .filter(|entry| !entry.value().is_open && !entry.value().is_dependency())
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
                let origin = self
                    .docs
                    .get(uri)
                    .map(|doc| doc.origin)
                    .unwrap_or(DocumentOrigin::Workspace);
                let parsed = Arc::new(parse_document(&disk_text));
                self.docs.insert(
                    uri.clone(),
                    DocumentState {
                        uri: uri.clone(),
                        text: disk_text,
                        version: None,
                        is_open: false,
                        origin,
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
        let mut seen = std::collections::HashSet::new();
        for entry in self.docs.iter() {
            for d in &entry.value().parsed.decls {
                if d.kind == DeclKind::Method
                    && d.receiver_type.as_deref() == Some(short)
                    && seen.insert((entry.key().clone(), d.name.clone(), d.start))
                {
                    out.push((entry.key().clone(), d.clone()));
                }
            }
        }
        // Trait methods for concrete types: `impl Named for Point` makes
        // `Named.name` callable as `point.name()`, even though the trait
        // declaration's receiver is `Named`, not `Point`.
        for trait_name in self.impl_traits_for_type(type_name) {
            for entry in self.docs.iter() {
                for d in &entry.value().parsed.decls {
                    if d.kind == DeclKind::Method
                        && d.receiver_type.as_deref() == Some(trait_name.as_str())
                        && seen.insert((entry.key().clone(), d.name.clone(), d.start))
                    {
                        out.push((entry.key().clone(), d.clone()));
                    }
                }
            }
        }
        out
    }

    pub fn impl_traits_for_type(&self, type_name: &str) -> Vec<String> {
        let clean = strip_generic_and_view(type_name);
        let short = clean.rsplit('.').next().unwrap_or(clean);
        let mut out = Vec::new();
        for entry in self.docs.iter() {
            for d in &entry.value().parsed.decls {
                if d.kind != DeclKind::Impl {
                    continue;
                }
                let Some(target) = d.impl_target.as_deref() else {
                    continue;
                };
                let target_base = strip_generic_and_view(target);
                let target_short = target_base.rsplit('.').next().unwrap_or(target_base);
                if target_short != short {
                    continue;
                }
                if let Some(trait_name) = d.impl_trait.as_deref() {
                    let trait_base = strip_generic_and_view(trait_name);
                    let trait_short = trait_base.rsplit('.').next().unwrap_or(trait_base);
                    if !out.iter().any(|name: &String| name == trait_short) {
                        out.push(trait_short.to_string());
                    }
                }
            }
        }
        // `@derive(Eq, Show)` creates impls without an `impl` block.
        if let Some((_, decl)) = self.find_type_decl(type_name) {
            if let Some(start) = decl.signature.find("@derive(") {
                if let Some(end) = decl.signature[start..].find(')') {
                    for trait_name in decl.signature[start + 8..start + end].split(',') {
                        let trait_name = trait_name.trim();
                        let short = trait_name.rsplit('.').next().unwrap_or(trait_name);
                        if !short.is_empty() && !out.iter().any(|name| name == short) {
                            out.push(short.to_string());
                        }
                    }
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
        self.infer_expr_type_inner(doc, expr, offset, 0)
    }

    fn infer_expr_type_inner(
        &self,
        doc: &DocumentState,
        expr: &str,
        offset: usize,
        depth: usize,
    ) -> Option<String> {
        if depth > 16 {
            return None;
        }
        let trimmed = expr
            .trim()
            .trim_end_matches('?')
            .trim()
            .strip_prefix("move ")
            .or_else(|| expr.trim().strip_prefix("mut "))
            .unwrap_or(expr.trim())
            .trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with('(') && trimmed.ends_with(')') && matching_outer_parens(trimmed) {
            return self.infer_expr_type_inner(
                doc,
                &trimmed[1..trimmed.len() - 1],
                offset,
                depth + 1,
            );
        }
        if let Some(inner) = trimmed.strip_prefix("try ") {
            return self.infer_expr_type_inner(doc, inner, offset, depth + 1);
        }
        // `a ?? b`: prefer the left type when it is known.
        if let Some((left, right)) = split_top_level_once(trimmed, "??") {
            return self
                .infer_expr_type_inner(doc, left, offset, depth + 1)
                .or_else(|| self.infer_expr_type_inner(doc, right, offset, depth + 1));
        }
        // Indexed receiver: `xs[i]`, `map[key]`.
        if trimmed.ends_with(']') {
            if let Some(open) = matching_open_bracket(trimmed) {
                if let Some(base_ty) =
                    self.infer_expr_type_inner(doc, &trimmed[..open], offset, depth + 1)
                {
                    if let Some(elem) = element_type(&base_ty) {
                        return Some(elem);
                    }
                }
            }
        }
        // Tuple index: `pair.0`.
        if let Some((base, index)) = trimmed.rsplit_once('.') {
            if let Ok(index) = index.parse::<usize>() {
                if let Some(base_ty) = self.infer_expr_type_inner(doc, base, offset, depth + 1) {
                    let base_ty = base_ty.trim();
                    if base_ty.starts_with('(') && base_ty.ends_with(')') {
                        let parts = split_generic_args(&base_ty[1..base_ty.len() - 1]);
                        if let Some(part) = parts.get(index) {
                            return Some(part.clone());
                        }
                    }
                }
            }
        }
        // Local bindings, including inference through the RHS expression.
        if let Some(local) = doc.parsed.find_local_at(trimmed, offset) {
            if let Some(ty) = &local.inferred_type {
                if !ty.contains('_') {
                    return Some(ty.clone());
                }
            }
            if let Some(iterable) = local.rhs_expr.strip_prefix("for:") {
                if let Some(iterable_ty) =
                    self.infer_expr_type_inner(doc, iterable, local.start, depth + 1)
                {
                    if let Some(elem) = element_type(&iterable_ty) {
                        return Some(elem);
                    }
                    if iterable_ty.trim() == "str" {
                        return Some("u8".to_string());
                    }
                }
            } else if let Some(scrutinee) = local.rhs_expr.strip_prefix("pattern:") {
                if let Some(scrutinee_ty) =
                    self.infer_expr_type_inner(doc, scrutinee, local.start, depth + 1)
                {
                    if let Some(payload) = element_type(&scrutinee_ty) {
                        return Some(payload);
                    }
                }
            } else if !local.rhs_expr.is_empty() {
                if let Some(ty) =
                    self.infer_expr_type_inner(doc, &local.rhs_expr, local.start, depth + 1)
                {
                    return Some(ty);
                }
            }
            if let Some(ty) = &local.inferred_type {
                return Some(ty.clone());
            }
        }
        // Enclosing function parameters.
        if let Some(enclosing) = doc.parsed.enclosing_fn(offset) {
            if let Some(param) = enclosing.params.iter().find(|p| p.name == trimmed) {
                if !param.ty.is_empty() {
                    return Some(param.ty.clone());
                }
            }
        }
        if let Some(ty) = crate::parser::infer_literal_type(trimmed) {
            return Some(ty);
        }
        // Method call chain: `receiver.method(args)`.
        if trimmed.ends_with(')') {
            if let Some(open) = matching_open_paren(trimmed) {
                let head = trimmed[..open].trim();
                if let Some((receiver, method)) = split_last_top_level_dot(head) {
                    if let Some(receiver_ty) =
                        self.infer_expr_type_inner(doc, receiver, offset, depth + 1)
                    {
                        let args = split_call_args(&trimmed[open + 1..trimmed.len() - 1]);
                        if let Some(ret) =
                            self.method_return_type(doc, &receiver_ty, method, &args, offset, depth)
                        {
                            return Some(ret);
                        }
                    }
                }
                // Free/associated call: `foo(args)`, `demo.foo(args)`, `Point.new(args)`.
                if let Some(ret) = self.call_return_type(doc, head, trimmed, offset, depth) {
                    return Some(ret);
                }
            }
        }
        // Field access with generic substitution: `boxed.value` where
        // `boxed: Box<Point>` and `value: T` gives `Point`.
        if let Some((base, field)) = split_last_top_level_dot(trimmed) {
            if let Some(base_ty) = self.infer_expr_type_inner(doc, base, offset, depth + 1) {
                if let Some((_, struct_decl)) = self.find_type_decl(&base_ty) {
                    if let Some(f) = struct_decl.fields.iter().find(|f| f.name == field) {
                        let subst = generic_substitution(&struct_decl.generic_bounds, &base_ty);
                        return Some(substitute_type(&f.ty, &subst));
                    }
                }
                // Enum variant payload accessed through a value is not a
                // field in Blood; only struct fields resolve here.
            }
        }
        if self.find_type_decl(trimmed).is_some() {
            return Some(trimmed.to_string());
        }
        None
    }

    fn method_return_type(
        &self,
        doc: &DocumentState,
        receiver_ty: &str,
        method: &str,
        args: &[String],
        offset: usize,
        depth: usize,
    ) -> Option<String> {
        let mut candidates = self.find_methods_for_type(receiver_ty);
        // Generic receiver: methods come from its trait bounds.
        if let Some(enclosing) = doc.parsed.enclosing_fn(offset) {
            let generic_name = strip_generic_and_view(receiver_ty)
                .rsplit('.')
                .next()
                .unwrap_or(receiver_ty);
            for (name, bounds) in &enclosing.generic_bounds {
                if name == generic_name {
                    for bound in bounds {
                        candidates.extend(self.find_methods_for_type(bound));
                    }
                }
            }
        }
        let (_, decl) = candidates.into_iter().find(|(_, d)| d.name == method)?;
        let ret = decl.return_type.clone()?;
        let mut subst = HashMap::new();
        subst.insert("Self".to_string(), receiver_ty.to_string());
        if let Some((_, type_decl)) = self.find_type_decl(receiver_ty) {
            subst.extend(generic_substitution(&type_decl.generic_bounds, receiver_ty));
        }
        subst.extend(self.generic_substitution_from_args(doc, &decl, args, offset, depth));
        Some(substitute_type(&ret, &subst))
    }

    fn call_return_type(
        &self,
        doc: &DocumentState,
        head: &str,
        expr: &str,
        offset: usize,
        depth: usize,
    ) -> Option<String> {
        let open = matching_open_paren(expr)?;
        let args = split_call_args(&expr[open + 1..expr.len() - 1]);
        let (callee, explicit_generics) = split_explicit_generics(head);
        let callee_name = callee.rsplit('.').next().unwrap_or(callee).trim();
        let mut candidates = self.find_decls_by_name(callee_name, Some(&doc.uri));
        // Prefer a declaration in the namespace named by the callee path.
        if let Some((namespace, _)) = callee.rsplit_once('.') {
            candidates.sort_by_key(|(_, d)| {
                if d.namespace.as_deref() == Some(namespace) {
                    0
                } else {
                    1
                }
            });
        }
        let (_, decl) = candidates
            .into_iter()
            .find(|(_, d)| matches!(d.kind, DeclKind::Function | DeclKind::Method))?;
        let ret = decl.return_type.clone()?;
        let mut subst = HashMap::new();
        for ((name, _), arg) in decl.generic_bounds.iter().zip(explicit_generics.iter()) {
            subst.insert(name.clone(), arg.clone());
        }
        subst.extend(self.generic_substitution_from_args(doc, &decl, &args, offset, depth));
        Some(substitute_type(&ret, &subst))
    }

    fn generic_substitution_from_args(
        &self,
        doc: &DocumentState,
        decl: &Decl,
        args: &[String],
        offset: usize,
        depth: usize,
    ) -> HashMap<String, String> {
        let mut subst = HashMap::new();
        if decl.generic_bounds.is_empty() {
            return subst;
        }
        let params = decl.callable_params();
        for (param, arg) in params.iter().zip(args.iter()) {
            let Some(arg_ty) = self.infer_expr_type_inner(doc, arg, offset, depth + 1) else {
                continue;
            };
            unify_generic_type(&param.ty, &arg_ty, &decl.generic_bounds, &mut subst);
        }
        subst
    }
}

fn is_test_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name == "tests.blood" || name.ends_with("_tests.blood") || name.ends_with("_spec.blood")
}

fn matching_outer_parens(expr: &str) -> bool {
    let mut depth = 0i32;
    for (i, ch) in expr.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 && i != expr.len() - 1 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

fn matching_open_paren(expr: &str) -> Option<usize> {
    let bytes = expr.as_bytes();
    let mut depth = 0i32;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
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

fn split_top_level_once<'a>(expr: &'a str, needle: &str) -> Option<(&'a str, &'a str)> {
    let bytes = expr.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        match bytes[i] as char {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth -= 1,
            _ => {}
        }
        if depth == 0 && &expr[i..i + needle.len()] == needle {
            return Some((expr[..i].trim(), expr[i + needle.len()..].trim()));
        }
        i += 1;
    }
    None
}

fn split_last_top_level_dot(expr: &str) -> Option<(&str, &str)> {
    let bytes = expr.as_bytes();
    let mut depth = 0i32;
    let mut last = None;
    for (i, &b) in bytes.iter().enumerate() {
        match b as char {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth -= 1,
            '.' if depth == 0 => last = Some(i),
            _ => {}
        }
    }
    let i = last?;
    let right = expr[i + 1..].trim();
    if right.is_empty() || !right.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((expr[..i].trim(), right))
}

fn split_call_args(args: &str) -> Vec<String> {
    if args.trim().is_empty() {
        return Vec::new();
    }
    split_generic_args(args)
}

fn split_explicit_generics(head: &str) -> (&str, Vec<String>) {
    let head = head.trim();
    if head.ends_with('>') {
        if let Some(open) = head.find('<') {
            return (
                head[..open].trim(),
                split_generic_args(&head[open + 1..head.len() - 1]),
            );
        }
    }
    (head, Vec::new())
}

pub fn generic_substitution(
    bounds: &[(String, Vec<String>)],
    concrete_ty: &str,
) -> HashMap<String, String> {
    let mut subst = HashMap::new();
    let ty = concrete_ty.trim();
    if let Some(open) = ty.find('<') {
        if ty.ends_with('>') {
            let args = split_generic_args(&ty[open + 1..ty.len() - 1]);
            for ((name, _), arg) in bounds.iter().zip(args.iter()) {
                subst.insert(name.clone(), arg.clone());
            }
        }
    }
    subst
}

pub fn substitute_type(ty: &str, subst: &HashMap<String, String>) -> String {
    if subst.is_empty() {
        return ty.to_string();
    }
    let mut out = String::new();
    let mut current = String::new();
    for ch in ty.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            current.push(ch);
        } else {
            if let Some(replacement) = subst.get(&current) {
                out.push_str(replacement);
            } else {
                out.push_str(&current);
            }
            current.clear();
            out.push(ch);
        }
    }
    if let Some(replacement) = subst.get(&current) {
        out.push_str(replacement);
    } else {
        out.push_str(&current);
    }
    out
}

fn unify_generic_type(
    pattern: &str,
    concrete: &str,
    bounds: &[(String, Vec<String>)],
    subst: &mut HashMap<String, String>,
) {
    let pattern = pattern
        .trim()
        .strip_prefix("view ")
        .unwrap_or(pattern.trim());
    let concrete = concrete
        .trim()
        .strip_prefix("view ")
        .unwrap_or(concrete.trim());
    if bounds.iter().any(|(name, _)| name == pattern) {
        subst
            .entry(pattern.to_string())
            .or_insert_with(|| concrete.to_string());
        return;
    }
    if let (Some(p_open), Some(c_open)) = (pattern.find('<'), concrete.find('<')) {
        if pattern.ends_with('>') && concrete.ends_with('>') {
            let p_args = split_generic_args(&pattern[p_open + 1..pattern.len() - 1]);
            let c_args = split_generic_args(&concrete[c_open + 1..concrete.len() - 1]);
            for (p, c) in p_args.iter().zip(c_args.iter()) {
                unify_generic_type(p, c, bounds, subst);
            }
        }
    }
    if pattern.starts_with('[') && concrete.starts_with('[') {
        let p_inner = pattern[1..].split([';', ']']).next().unwrap_or("");
        let c_inner = concrete[1..].split([';', ']']).next().unwrap_or("");
        unify_generic_type(p_inner, c_inner, bounds, subst);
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
