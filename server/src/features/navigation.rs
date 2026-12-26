use tower_lsp::lsp_types::{
    DocumentHighlight, DocumentHighlightKind, DocumentSymbol, FoldingRange, Location, Position,
    SymbolInformation, SymbolKind, Url,
};

use crate::parser::{Decl, DeclKind, FieldDecl, IdentOccurrence, TokenKind, VariantDecl};
use crate::text::word_at_offset;
use crate::workspace::{DocumentState, Workspace};

#[derive(Debug, Clone)]
pub enum SymbolTarget {
    Local {
        name: String,
        name_start: usize,
        name_end: usize,
        scope_start: usize,
        scope_end: usize,
    },
    Param {
        name: String,
        name_start: usize,
        name_end: usize,
        fn_start: usize,
        fn_end: usize,
    },
    Decl {
        uri: Url,
        decl: Decl,
    },
    Field {
        uri: Url,
        owner: Decl,
        field: FieldDecl,
    },
    Variant {
        uri: Url,
        owner: Decl,
        variant: VariantDecl,
    },
}

impl SymbolTarget {
    pub fn name(&self) -> &str {
        match self {
            Self::Local { name, .. } | Self::Param { name, .. } => name,
            Self::Decl { decl, .. } => &decl.name,
            Self::Field { field, .. } => &field.name,
            Self::Variant { variant, .. } => &variant.name,
        }
    }

    fn declaration(&self) -> (Option<&Url>, usize, usize) {
        match self {
            Self::Local {
                name_start,
                name_end,
                ..
            }
            | Self::Param {
                name_start,
                name_end,
                ..
            } => (None, *name_start, *name_end),
            Self::Decl { uri, decl } => (Some(uri), decl.name_start, decl.name_end),
            Self::Field { uri, field, .. } => (Some(uri), field.name_start, field.name_end),
            Self::Variant { uri, variant, .. } => (Some(uri), variant.name_start, variant.name_end),
        }
    }

    fn identity(&self) -> String {
        match self {
            Self::Local { name_start, .. } => format!("local:{name_start}"),
            Self::Param { name_start, .. } => format!("param:{name_start}"),
            Self::Decl { uri, decl } => format!(
                "decl:{uri}:{:?}:{:?}:{:?}:{}:{}",
                decl.kind, decl.namespace, decl.receiver_type, decl.name, decl.name_start
            ),
            Self::Field { uri, owner, field } => {
                format!("field:{uri}:{}:{}", owner.name, field.name)
            }
            Self::Variant {
                uri,
                owner,
                variant,
            } => {
                format!("variant:{uri}:{}:{}", owner.name, variant.name)
            }
        }
    }
}

fn unique_target(mut targets: Vec<SymbolTarget>) -> Option<SymbolTarget> {
    targets.sort_by_key(|t| t.identity());
    targets.dedup_by(|a, b| a.identity() == b.identity());
    if targets.len() == 1 {
        targets.into_iter().next()
    } else {
        None
    }
}

fn type_base(ty: &str) -> &str {
    let ty = ty.trim();
    let ty = ty.strip_prefix("view ").unwrap_or(ty).trim();
    let ty = ty.split('<').next().unwrap_or(ty).trim();
    ty.rsplit('.').next().unwrap_or(ty).trim()
}

/// Resolve the identifier under the cursor to one symbol, or `None` when it
/// is not an identifier token or the name is ambiguous. Returning `None` is
/// deliberately safer than the old name-only behaviour, which could rename
/// every same-spelled field, method, local, and function in the workspace.
pub fn resolve_symbol(
    workspace: &Workspace,
    doc: &DocumentState,
    pos: Position,
) -> Option<SymbolTarget> {
    let offset = doc.parsed.line_index.position_to_offset(&doc.text, pos);
    doc.parsed.ident_token_at(offset)?;
    let (word, w_start, _w_end) = word_at_offset(&doc.text, offset)?;

    // Exact declarations in this document.
    for decl in &doc.parsed.decls {
        if decl.name == word && offset >= decl.name_start && offset <= decl.name_end {
            return Some(SymbolTarget::Decl {
                uri: doc.uri.clone(),
                decl: decl.clone(),
            });
        }
        for field in &decl.fields {
            if field.name == word && offset >= field.name_start && offset <= field.name_end {
                return Some(SymbolTarget::Field {
                    uri: doc.uri.clone(),
                    owner: decl.clone(),
                    field: field.clone(),
                });
            }
        }
        for variant in &decl.variants {
            if variant.name == word && offset >= variant.name_start && offset <= variant.name_end {
                return Some(SymbolTarget::Variant {
                    uri: doc.uri.clone(),
                    owner: decl.clone(),
                    variant: variant.clone(),
                });
            }
        }
    }

    let occurrence = doc
        .parsed
        .occurrences
        .iter()
        .find(|occ| occ.start == w_start && occ.name == word);

    // Bare identifiers may be locals or parameters. Member names never are.
    if occurrence.is_none_or(|occ| !occ.is_member) {
        if let Some(local) = doc.parsed.find_local_at(&word, offset) {
            // A struct-literal field label is not a local reference even when
            // a local with the same name is in scope.
            if struct_literal_label_owner(doc, w_start).is_none() {
                return Some(SymbolTarget::Local {
                    name: word.clone(),
                    name_start: local.name_start,
                    name_end: local.name_end,
                    scope_start: local.scope_start,
                    scope_end: local.scope_end,
                });
            }
        }
        if let Some(enclosing) = doc.parsed.enclosing_fn(offset) {
            if let Some(param) = enclosing.params.iter().find(|p| p.name == word) {
                if struct_literal_label_owner(doc, w_start).is_none() {
                    return Some(SymbolTarget::Param {
                        name: word.clone(),
                        name_start: param.name_start,
                        name_end: param.name_end,
                        fn_start: enclosing.start,
                        fn_end: enclosing.end,
                    });
                }
            }
        }
    }

    let mut targets = Vec::new();

    if let Some(owner_name) = struct_literal_label_owner(doc, w_start) {
        if let Some((uri, owner)) = workspace.find_type_decl(&owner_name) {
            if let Some(field) = owner.fields.iter().find(|f| f.name == word) {
                targets.push(SymbolTarget::Field {
                    uri,
                    owner: owner.clone(),
                    field: field.clone(),
                });
            }
        }
        return unique_target(targets);
    }

    if let Some(occ) = occurrence.filter(|occ| occ.is_member) {
        match &occ.receiver {
            None => {
                // Implicit enum variant: `.Some`, `.Line { .. }`.
                for entry in workspace.docs.iter() {
                    for decl in &entry.value().parsed.decls {
                        for variant in &decl.variants {
                            if variant.name == word {
                                targets.push(SymbolTarget::Variant {
                                    uri: entry.key().clone(),
                                    owner: decl.clone(),
                                    variant: variant.clone(),
                                });
                            }
                        }
                    }
                }
            }
            Some(receiver) => {
                let receiver_last = receiver.rsplit('.').next().unwrap_or(receiver);
                let inferred = workspace
                    .infer_expr_type(doc, receiver, w_start)
                    .map(|ty| type_base(&ty).to_string());

                for entry in workspace.docs.iter() {
                    for decl in &entry.value().parsed.decls {
                        if decl.name == receiver_last
                            || inferred.as_deref() == Some(decl.name.as_str())
                        {
                            for field in &decl.fields {
                                if field.name == word
                                    && inferred.as_deref() == Some(decl.name.as_str())
                                {
                                    targets.push(SymbolTarget::Field {
                                        uri: entry.key().clone(),
                                        owner: decl.clone(),
                                        field: field.clone(),
                                    });
                                }
                            }
                            for variant in &decl.variants {
                                if variant.name == word && decl.name == receiver_last {
                                    targets.push(SymbolTarget::Variant {
                                        uri: entry.key().clone(),
                                        owner: decl.clone(),
                                        variant: variant.clone(),
                                    });
                                }
                            }
                        }
                        if decl.kind == DeclKind::Method
                            && decl.name == word
                            && (decl.receiver_type.as_deref() == Some(receiver_last)
                                || decl.receiver_type.as_deref() == inferred.as_deref())
                        {
                            targets.push(SymbolTarget::Decl {
                                uri: entry.key().clone(),
                                decl: decl.clone(),
                            });
                        }
                        if decl.kind != DeclKind::Method
                            && decl.name == word
                            && decl.namespace.as_deref() == Some(receiver.as_str())
                        {
                            targets.push(SymbolTarget::Decl {
                                uri: entry.key().clone(),
                                decl: decl.clone(),
                            });
                        }
                    }
                }
            }
        }
        return unique_target(targets);
    }

    // Bare top-level name: only declarations visible from this namespace (or
    // the same file) count. Same-spelled declarations elsewhere are ambiguity,
    // not references.
    for (uri, decl) in workspace.find_decls_by_name(&word, Some(&doc.uri)) {
        if decl.kind == DeclKind::Method {
            continue;
        }
        let visible =
            uri == doc.uri || decl.namespace.is_none() || decl.namespace == doc.parsed.namespace;
        if visible {
            targets.push(SymbolTarget::Decl { uri, decl });
        }
    }
    unique_target(targets)
}

fn struct_literal_label_owner(doc: &DocumentState, offset: usize) -> Option<String> {
    let tokens = &doc.parsed.tokens;
    let idx = tokens.iter().position(|t| t.start == offset)?;
    // Only `field:` labels; shorthand is a local binding/reference.
    if tokens.get(idx + 1).map(|t| t.text.as_str()) != Some(":") {
        return None;
    }
    let mut depth = 0i32;
    let mut i = idx;
    while i > 0 {
        i -= 1;
        match tokens[i].text.as_str() {
            "}" | ")" | "]" => depth += 1,
            "{" if depth == 0 => {
                let owner = tokens.get(i.checked_sub(1)?)?;
                if matches!(
                    owner.kind,
                    TokenKind::Ident | TokenKind::RawIdent | TokenKind::Keyword
                ) {
                    return Some(owner.text.clone());
                }
                return None;
            }
            "(" | "[" if depth == 0 => return None,
            "{" | "(" | "[" => depth -= 1,
            _ => {}
        }
    }
    None
}

fn is_other_declaration(doc: &DocumentState, occ: &IdentOccurrence, target: &SymbolTarget) -> bool {
    let (target_uri, target_start, target_end) = target.declaration();
    let is_target = target_uri.is_none_or(|uri| uri == &doc.uri)
        && occ.start == target_start
        && occ.end == target_end;
    if is_target {
        return false;
    }
    doc.parsed.decls.iter().any(|decl| {
        (occ.start == decl.name_start && occ.end == decl.name_end)
            || decl
                .fields
                .iter()
                .any(|f| occ.start == f.name_start && occ.end == f.name_end)
            || decl
                .variants
                .iter()
                .any(|v| occ.start == v.name_start && occ.end == v.name_end)
    })
}

fn is_shadowed(doc: &DocumentState, occ: &IdentOccurrence) -> bool {
    if doc.parsed.find_local_at(&occ.name, occ.start).is_some() {
        return true;
    }
    doc.parsed
        .enclosing_fn(occ.start)
        .is_some_and(|f| f.params.iter().any(|p| p.name == occ.name))
}

fn occurrence_matches(
    workspace: &Workspace,
    doc: &DocumentState,
    occ: &IdentOccurrence,
    target: &SymbolTarget,
) -> bool {
    if occ.name != target.name() {
        return false;
    }
    let (target_uri, target_start, target_end) = target.declaration();
    if target_uri.is_none_or(|uri| uri == &doc.uri)
        && occ.start == target_start
        && occ.end == target_end
    {
        return true;
    }
    if is_other_declaration(doc, occ, target) {
        return false;
    }

    match target {
        SymbolTarget::Local {
            name_start,
            scope_start,
            scope_end,
            ..
        } => {
            !occ.is_member
                && occ.start >= *scope_start
                && occ.end <= *scope_end
                && doc
                    .parsed
                    .find_local_at(&occ.name, occ.start)
                    .is_some_and(|l| l.name_start == *name_start)
        }
        SymbolTarget::Param {
            fn_start, fn_end, ..
        } => {
            !occ.is_member
                && occ.start >= *fn_start
                && occ.end <= *fn_end
                && doc.parsed.find_local_at(&occ.name, occ.start).is_none()
        }
        SymbolTarget::Field { owner, .. } => {
            if struct_literal_label_owner(doc, occ.start).as_deref() == Some(owner.name.as_str()) {
                return true;
            }
            if !occ.is_member {
                return false;
            }
            let Some(receiver) = &occ.receiver else {
                return false;
            };
            workspace
                .infer_expr_type(doc, receiver, occ.start)
                .is_some_and(|ty| type_base(&ty) == owner.name)
        }
        SymbolTarget::Variant { owner, .. } => {
            if !occ.is_member {
                return false;
            }
            match &occ.receiver {
                None => true,
                Some(receiver) => receiver.rsplit('.').next().unwrap_or(receiver) == owner.name,
            }
        }
        SymbolTarget::Decl { decl, .. } if decl.kind == DeclKind::Method => {
            if !occ.is_member {
                return false;
            }
            let Some(receiver) = &occ.receiver else {
                return false;
            };
            let receiver_last = receiver.rsplit('.').next().unwrap_or(receiver);
            decl.receiver_type.as_deref() == Some(receiver_last)
                || workspace
                    .infer_expr_type(doc, receiver, occ.start)
                    .is_some_and(|ty| decl.receiver_type.as_deref() == Some(type_base(&ty)))
        }
        SymbolTarget::Decl { uri, decl } => {
            if struct_literal_label_owner(doc, occ.start).is_some() {
                return false;
            }
            if occ.is_member {
                return occ.receiver.as_deref() == decl.namespace.as_deref()
                    && decl.namespace.is_some();
            }
            if is_shadowed(doc, occ) {
                return false;
            }
            &doc.uri == uri || decl.namespace.is_none() || decl.namespace == doc.parsed.namespace
        }
    }
}

/// Local go-to-definition fallback (used when upstream `blood lsp` returns null or is disabled).
pub fn provide_local_definition(
    workspace: &Workspace,
    doc: &DocumentState,
    pos: Position,
) -> Option<Location> {
    let target = resolve_symbol(workspace, doc, pos)?;
    let (uri, start, end) = target.declaration();
    let uri = uri.cloned().unwrap_or_else(|| doc.uri.clone());
    let target_doc = workspace.get(&uri)?;
    Some(Location::new(
        uri,
        target_doc.parsed.range_for(&target_doc.text, start, end),
    ))
}

/// Workspace-wide `textDocument/references` across all indexed `.blood` files.
pub fn provide_references(
    workspace: &Workspace,
    doc: &DocumentState,
    pos: Position,
    include_declaration: bool,
) -> Vec<Location> {
    let Some(target) = resolve_symbol(workspace, doc, pos) else {
        return Vec::new();
    };
    let (target_uri, target_start, target_end) = target.declaration();

    let mut locs = Vec::new();
    for entry in workspace.docs.iter() {
        let uri = entry.key();
        let dstate = entry.value();
        // Locals and parameters cannot be referenced from another file.
        if matches!(
            target,
            SymbolTarget::Local { .. } | SymbolTarget::Param { .. }
        ) && uri != &doc.uri
        {
            continue;
        }
        for occ in &dstate.parsed.occurrences {
            if !occurrence_matches(workspace, dstate, occ, &target) {
                continue;
            }
            let is_declaration = target_uri.is_none_or(|u| u == uri)
                && occ.start == target_start
                && occ.end == target_end;
            if is_declaration && !include_declaration {
                continue;
            }
            locs.push(Location::new(
                uri.clone(),
                dstate.parsed.range_for(&dstate.text, occ.start, occ.end),
            ));
        }
    }

    locs.sort_by(|a, b| {
        a.uri
            .as_str()
            .cmp(b.uri.as_str())
            .then_with(|| a.range.start.line.cmp(&b.range.start.line))
            .then_with(|| a.range.start.character.cmp(&b.range.start.character))
    });
    locs.dedup();
    locs
}

/// Highlight all occurrences of the symbol under the cursor in the current document,
/// distinguishing Read vs Write access.
pub fn provide_document_highlights(
    workspace: &Workspace,
    doc: &DocumentState,
    pos: Position,
) -> Vec<DocumentHighlight> {
    let Some(target) = resolve_symbol(workspace, doc, pos) else {
        return Vec::new();
    };
    doc.parsed
        .occurrences
        .iter()
        .filter(|occ| occurrence_matches(workspace, doc, occ, &target))
        .map(|occ| DocumentHighlight {
            range: doc.parsed.range_for(&doc.text, occ.start, occ.end),
            kind: Some(if occ.is_write {
                DocumentHighlightKind::WRITE
            } else {
                DocumentHighlightKind::READ
            }),
        })
        .collect()
}

/// Local hierarchical `DocumentSymbol` outline fallback.
#[allow(deprecated)]
pub fn provide_local_document_symbols(doc: &DocumentState) -> Vec<DocumentSymbol> {
    doc.parsed
        .decls
        .iter()
        .map(|d| {
            let mut children = Vec::new();
            for f in &d.fields {
                let r = doc.parsed.range_for(&doc.text, f.start, f.end);
                children.push(DocumentSymbol {
                    name: f.name.clone(),
                    detail: Some(f.ty.clone()),
                    kind: SymbolKind::FIELD,
                    tags: None,
                    deprecated: None,
                    range: r,
                    selection_range: doc.parsed.range_for(&doc.text, f.name_start, f.name_end),
                    children: None,
                });
            }
            for v in &d.variants {
                let r = doc.parsed.range_for(&doc.text, v.start, v.end);
                children.push(DocumentSymbol {
                    name: v.name.clone(),
                    detail: v.payload.clone(),
                    kind: SymbolKind::ENUM_MEMBER,
                    tags: None,
                    deprecated: None,
                    range: r,
                    selection_range: doc.parsed.range_for(&doc.text, v.name_start, v.name_end),
                    children: None,
                });
            }

            let display_name = if d.kind == DeclKind::Method {
                match &d.receiver_type {
                    Some(ty) => format!("{ty}.{}", d.name),
                    None => d.name.clone(),
                }
            } else {
                d.name.clone()
            };

            DocumentSymbol {
                name: display_name,
                detail: Some(d.signature.clone()),
                kind: d.kind.to_lsp_symbol_kind(),
                tags: None,
                deprecated: None,
                range: doc.parsed.range_for(&doc.text, d.start, d.end),
                selection_range: doc.parsed.range_for(&doc.text, d.name_start, d.name_end),
                children: if children.is_empty() {
                    None
                } else {
                    Some(children)
                },
            }
        })
        .collect()
}

/// Local `workspace/symbol` search fallback.
#[allow(deprecated)]
pub fn provide_local_workspace_symbols(
    workspace: &Workspace,
    query: &str,
) -> Vec<SymbolInformation> {
    let q = query.to_lowercase();
    let mut out = Vec::new();
    for entry in workspace.docs.iter() {
        let uri = entry.key();
        let dstate = entry.value();
        for d in &dstate.parsed.decls {
            let full_name = match (&d.namespace, &d.receiver_type) {
                (Some(ns), Some(ty)) => format!("{ns}.{ty}.{}", d.name),
                (Some(ns), None) => format!("{ns}.{}", d.name),
                (None, Some(ty)) => format!("{ty}.{}", d.name),
                (None, None) => d.name.clone(),
            };
            if !q.is_empty() && !full_name.to_lowercase().contains(&q) {
                continue;
            }
            out.push(SymbolInformation {
                name: full_name,
                kind: d.kind.to_lsp_symbol_kind(),
                tags: None,
                deprecated: None,
                location: Location::new(
                    uri.clone(),
                    dstate
                        .parsed
                        .range_for(&dstate.text, d.name_start, d.name_end),
                ),
                container_name: d.namespace.clone(),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn provide_local_folding_ranges(doc: &DocumentState) -> Vec<FoldingRange> {
    doc.parsed.folding_ranges.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::Url;

    fn workspace_with(src: &str) -> (Workspace, Url) {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/main.blood").unwrap();
        ws.open_doc(uri.clone(), src.to_string(), 1);
        (ws, uri)
    }

    fn pos_at(src: &str, needle: &str, occurrence: usize) -> Position {
        let mut offset = 0;
        for _ in 0..=occurrence {
            offset = src[offset..].find(needle).unwrap() + offset + needle.len();
        }
        let offset = offset - needle.len() + 1;
        let before = &src[..offset];
        Position::new(
            before.matches('\n').count() as u32,
            (offset - before.rfind('\n').map_or(0, |i| i + 1)) as u32,
        )
    }

    #[test]
    fn references_do_not_cross_same_named_methods_fields_or_locals() {
        let src = r#"namespace demo

pub struct Point { pub x: i64 }
pub struct Box { pub x: i64 }
pub fn Point.norm(p: Point) -> i64 { p.x }
pub fn Box.norm(b: Box) -> i64 { b.x }

pub fn demo() -> i64 {
    let p = Point { x: 1 }
    let b = Box { x: 2 }
    let norm = 10
    p.norm() + norm
}
"#;
        let (ws, uri) = workspace_with(src);
        let doc = ws.get(&uri).unwrap();

        let refs = provide_references(&ws, &doc, pos_at(src, "norm", 0), true);
        assert_eq!(refs.len(), 2, "Point.norm declaration and p.norm() only");

        let refs = provide_references(&ws, &doc, pos_at(src, "x", 0), true);
        assert_eq!(
            refs.len(),
            3,
            "Point.x declaration, p.x, and Point literal label"
        );
    }

    #[test]
    fn local_references_respect_shadowing_and_pattern_bindings() {
        let src = r#"namespace demo

pub fn item() -> i64 { 99 }

pub fn demo(xs: Vec<i64>) -> i64 {
    let x = 1
    let inner = {
        let x = 2
        x
    }
    let mut total = x + inner
    for item in xs {
        total += item
    }
    let doubled = xs.map { item => item * 2 }
    let picked = match doubled.get(0) {
        .Ok(item) => item,
        .Err(_) => 0,
    }
    total + picked
}
"#;
        let (ws, uri) = workspace_with(src);
        let doc = ws.get(&uri).unwrap();

        // Outer x: declaration and use after the inner block, not inner x.
        let refs = provide_references(&ws, &doc, pos_at(src, "x = 1", 0), true);
        assert_eq!(refs.len(), 2);

        // for/closure/match bindings each resolve locally, never to fn item.
        for occurrence in [1, 3, 5] {
            let refs = provide_references(&ws, &doc, pos_at(src, "item", occurrence), true);
            assert_eq!(refs.len(), 2, "binding occurrence {occurrence}: {refs:?}");
        }
    }

    #[test]
    fn references_ignore_strings_and_comments() {
        let src = "namespace demo\n\npub fn count() -> i64 { 1 }\n// count in a comment\npub fn demo() -> str { \"count in a string\" }\n";
        let (ws, uri) = workspace_with(src);
        let doc = ws.get(&uri).unwrap();
        assert!(provide_references(&ws, &doc, pos_at(src, "count", 1), true).is_empty());
        assert!(provide_references(&ws, &doc, pos_at(src, "count", 2), true).is_empty());
        assert_eq!(
            provide_references(&ws, &doc, pos_at(src, "count", 0), true).len(),
            1
        );

        let src =
            "namespace demo\n\npub fn demo(name: str) -> str { \"hi ${wrap(\"x\")} $name\" }\n";
        let (ws, uri) = workspace_with(src);
        let doc = ws.get(&uri).unwrap();
        assert_eq!(
            provide_references(&ws, &doc, pos_at(src, "name", 1), true).len(),
            2,
            "parameter declaration and $name interpolation"
        );
    }
}
