use std::collections::HashSet;

use tower_lsp::lsp_types::{
    CompletionItem, CompletionItemKind, Documentation, InsertTextFormat, MarkupContent, MarkupKind,
    Position,
};

use crate::parser::{DeclKind, BLOOD_SCALAR_TYPES};
use crate::stdlib::{current_std_index, methods_for_type, ATTR_DOCS, KEYWORD_DOCS};
use crate::text::{clamp_char_boundary, dot_prefix_before_offset};
use crate::workspace::{DocumentState, Workspace};

pub fn provide_completions(
    workspace: &Workspace,
    doc: &DocumentState,
    pos: Position,
) -> Vec<CompletionItem> {
    let offset = doc.parsed.line_index.position_to_offset(&doc.text, pos);
    let prefix = &doc.text[..clamp_char_boundary(&doc.text, offset)];

    // 1. Attribute completion right after `@`
    if is_after_attribute_at(prefix) {
        return complete_attributes();
    }

    // 2. Effect service completion inside `needs { ... }` or `provide { ... }`
    if is_inside_clause(prefix, "needs") || is_inside_clause(prefix, "provide") {
        if let Some((receiver, _)) = dot_prefix_before_offset(&doc.text, offset) {
            return complete_dot_chain(workspace, doc, &receiver, offset);
        }
        return complete_services(workspace);
    }

    // 3. Failure type completion inside `fails { ... }`
    if is_inside_clause(prefix, "fails") {
        if let Some((receiver, _)) = dot_prefix_before_offset(&doc.text, offset) {
            return complete_dot_chain(workspace, doc, &receiver, offset);
        }
        return complete_errors(workspace);
    }

    // 4. Member / module / variant completion after `.`
    if let Some((receiver, _partial)) = dot_prefix_before_offset(&doc.text, offset) {
        return complete_dot_chain(workspace, doc, &receiver, offset);
    }

    // 5. General scope completions: locals, parameters, workspace decls, prelude, scalars, keywords
    complete_general_scope(workspace, doc, offset)
}

fn is_after_attribute_at(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    let mut i = bytes.len();
    while i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
        i -= 1;
    }
    i > 0 && bytes[i - 1] == b'@'
}

fn is_inside_clause(prefix: &str, keyword: &str) -> bool {
    let Some(open_brace) = prefix.rfind('{') else {
        return false;
    };
    if prefix[open_brace..].contains('}') {
        return false;
    }
    let before = prefix[..open_brace].trim_end();
    before
        .rsplit_once(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .map(|(_, w)| w)
        .unwrap_or(before)
        == keyword
}

fn complete_attributes() -> Vec<CompletionItem> {
    ATTR_DOCS
        .iter()
        .map(|a| CompletionItem {
            label: a.name.to_string(),
            kind: Some(CompletionItemKind::PROPERTY),
            detail: Some(a.detail.to_string()),
            documentation: Some(markdown_doc(a.doc)),
            insert_text: Some(a.snippet.to_string()),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            ..Default::default()
        })
        .collect()
}

fn complete_services(workspace: &Workspace) -> Vec<CompletionItem> {
    let index = current_std_index();
    let mut items: Vec<CompletionItem> = index
        .services()
        .into_iter()
        .map(|e| CompletionItem {
            label: e.label.to_string(),
            kind: Some(e.kind),
            detail: Some(e.detail.to_string()),
            documentation: Some(markdown_doc(&e.doc)),
            sort_text: Some(format!("{}_{}", e.completion_rank(), e.label)),
            ..Default::default()
        })
        .collect();

    // Also include workspace-defined services/layers/bundles
    for entry in workspace.docs.iter() {
        for d in &entry.value().parsed.decls {
            if matches!(
                d.kind,
                DeclKind::Service | DeclKind::Layer | DeclKind::Bundle
            ) {
                let label = match &d.namespace {
                    Some(ns) => format!("{ns}.{}", d.name),
                    None => d.name.clone(),
                };
                items.push(CompletionItem {
                    label,
                    kind: Some(CompletionItemKind::INTERFACE),
                    detail: Some(d.signature.clone()),
                    documentation: d.doc.as_deref().map(markdown_doc),
                    ..Default::default()
                });
            }
        }
    }
    items
}

fn complete_errors(workspace: &Workspace) -> Vec<CompletionItem> {
    let index = current_std_index();
    let mut items: Vec<CompletionItem> = index
        .errors()
        .into_iter()
        .map(|e| CompletionItem {
            label: e.label.to_string(),
            kind: Some(e.kind),
            detail: Some(e.detail.to_string()),
            documentation: Some(markdown_doc(&e.doc)),
            sort_text: Some(format!("{}_{}", e.completion_rank(), e.label)),
            ..Default::default()
        })
        .collect();

    for entry in workspace.docs.iter() {
        for d in &entry.value().parsed.decls {
            if matches!(d.kind, DeclKind::Struct | DeclKind::Enum) {
                items.push(CompletionItem {
                    label: d.name.clone(),
                    kind: Some(if d.kind == DeclKind::Enum {
                        CompletionItemKind::ENUM
                    } else {
                        CompletionItemKind::STRUCT
                    }),
                    detail: Some(d.signature.clone()),
                    documentation: d.doc.as_deref().map(markdown_doc),
                    ..Default::default()
                });
            }
        }
    }
    items
}

fn complete_dot_chain(
    workspace: &Workspace,
    doc: &DocumentState,
    receiver: &str,
    offset: usize,
) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();

    // 1. Implicit enum variant `.Some`, `.None`, `.Ok`, `.Err`, plus workspace enum variants
    if receiver.is_empty() {
        for (label, detail, snippet) in [
            ("Some", "Option<T>.Some(T)", Some("Some(${1:value})")),
            ("None", "Option<T>.None", None),
            ("Ok", "Result<T, E>.Ok(T)", Some("Ok(${1:value})")),
            ("Err", "Result<T, E>.Err(E)", Some("Err(${1:err})")),
        ] {
            seen.insert(label.to_string());
            items.push(CompletionItem {
                label: label.to_string(),
                kind: Some(CompletionItemKind::ENUM_MEMBER),
                detail: Some(detail.to_string()),
                insert_text: snippet.map(ToString::to_string),
                insert_text_format: snippet.map(|_| InsertTextFormat::SNIPPET),
                sort_text: Some(format!("0_{label}")),
                ..Default::default()
            });
        }
        for entry in workspace.docs.iter() {
            for d in &entry.value().parsed.decls {
                if d.kind == DeclKind::Enum {
                    for v in &d.variants {
                        if seen.insert(v.name.clone()) {
                            items.push(CompletionItem {
                                label: v.name.clone(),
                                kind: Some(CompletionItemKind::ENUM_MEMBER),
                                detail: Some(format!(
                                    "{}.{}{}",
                                    d.name,
                                    v.name,
                                    v.payload.as_deref().unwrap_or("")
                                )),
                                documentation: v.doc.as_deref().map(markdown_doc),
                                ..Default::default()
                            });
                        }
                    }
                }
            }
        }
        return items;
    }

    // 2. Stdlib module or prelude path (`std.`, `std.sys.`, `std.sys.Fs.`, `Vec.`, ...)
    let index = current_std_index();
    for entry in index.children_of(receiver) {
        if seen.insert(entry.label.to_string()) {
            items.push(CompletionItem {
                label: entry.label.to_string(),
                kind: Some(entry.kind),
                detail: Some(entry.detail.to_string()),
                documentation: Some(markdown_doc(&entry.doc)),
                insert_text: entry.insert_text.clone(),
                insert_text_format: entry
                    .insert_text
                    .as_ref()
                    .map(|_| InsertTextFormat::SNIPPET),
                sort_text: Some(format!("{}_{}", entry.completion_rank(), entry.label)),
                ..Default::default()
            });
        }
    }

    // 3. Workspace namespace members (`hello.` -> functions/structs/enums in namespace `hello`)
    for entry in workspace.docs.iter() {
        let parsed = &entry.value().parsed;
        if parsed.namespace.as_deref() == Some(receiver) {
            for d in &parsed.decls {
                if d.kind != DeclKind::Test
                    && d.kind != DeclKind::Impl
                    && seen.insert(d.name.clone())
                {
                    items.push(decl_to_completion(d));
                }
            }
        }
    }

    // 4. Static type members (enum variants `Shape.Line`, `Point.new`)
    if let Some((_, type_decl)) = workspace.find_type_decl(receiver) {
        for v in &type_decl.variants {
            if seen.insert(v.name.clone()) {
                items.push(CompletionItem {
                    label: v.name.clone(),
                    kind: Some(CompletionItemKind::ENUM_MEMBER),
                    detail: Some(format!(
                        "{}.{}{}",
                        type_decl.name,
                        v.name,
                        v.payload.as_deref().unwrap_or("")
                    )),
                    documentation: v.doc.as_deref().map(markdown_doc),
                    sort_text: Some(format!("0_{}", v.name)),
                    ..Default::default()
                });
            }
        }
        for (_, m) in workspace.find_methods_for_type(&type_decl.name) {
            if seen.insert(m.name.clone()) {
                items.push(decl_to_completion(&m));
            }
        }
    }

    // 5. Instance fields & methods from inferred receiver type
    if let Some(inferred_ty) = workspace.infer_expr_type(doc, receiver, offset) {
        if let Some((_, type_decl)) = workspace.find_type_decl(&inferred_ty) {
            for f in &type_decl.fields {
                if seen.insert(f.name.clone()) {
                    items.push(CompletionItem {
                        label: f.name.clone(),
                        kind: Some(CompletionItemKind::FIELD),
                        detail: Some(format!("{}: {}", f.name, f.ty)),
                        documentation: f.doc.as_deref().map(markdown_doc),
                        sort_text: Some(format!("0_{}", f.name)),
                        ..Default::default()
                    });
                }
            }
            for (_, m) in workspace.find_methods_for_type(&type_decl.name) {
                if seen.insert(m.name.clone()) {
                    items.push(decl_to_completion(&m));
                }
            }
        }

        // Trait methods available through generic bounds, e.g.
        // `fn add<T: Addable>(left: T, ...) { left. }` -> `plus`.
        if let Some(enclosing) = doc.parsed.enclosing_fn(offset) {
            let generic_name = inferred_ty
                .trim()
                .strip_prefix("view ")
                .unwrap_or(inferred_ty.trim())
                .split('<')
                .next()
                .unwrap_or("")
                .trim();
            for (name, bounds) in &enclosing.generic_bounds {
                if name != generic_name {
                    continue;
                }
                for bound in bounds {
                    let trait_name = bound
                        .split('<')
                        .next()
                        .unwrap_or(bound)
                        .rsplit('.')
                        .next()
                        .unwrap_or(bound)
                        .trim();
                    for (_, method) in workspace.find_methods_for_type(trait_name) {
                        if seen.insert(method.name.clone()) {
                            items.push(decl_to_completion(&method));
                        }
                    }
                    for entry in current_std_index().methods_for_type(bound) {
                        if seen.insert(entry.label.clone()) {
                            items.push(CompletionItem {
                                label: entry.label.clone(),
                                kind: Some(CompletionItemKind::METHOD),
                                detail: Some(entry.detail.clone()),
                                documentation: Some(markdown_doc(&entry.doc)),
                                insert_text: entry.insert_text.clone(),
                                insert_text_format: entry
                                    .insert_text
                                    .as_ref()
                                    .map(|_| InsertTextFormat::SNIPPET),
                                sort_text: Some(format!(
                                    "{}_{}",
                                    entry.completion_rank() + 1,
                                    entry.label
                                )),
                                ..Default::default()
                            });
                        }
                    }
                }
            }
        }

        // Generated std methods for the inferred type.
        for entry in current_std_index().methods_for_type(&inferred_ty) {
            if seen.insert(entry.label.clone()) {
                items.push(CompletionItem {
                    label: entry.label.clone(),
                    kind: Some(CompletionItemKind::METHOD),
                    detail: Some(entry.detail.clone()),
                    documentation: Some(markdown_doc(&entry.doc)),
                    insert_text: entry.insert_text.clone(),
                    insert_text_format: entry
                        .insert_text
                        .as_ref()
                        .map(|_| InsertTextFormat::SNIPPET),
                    sort_text: Some(format!("{}_{}", entry.completion_rank() + 1, entry.label)),
                    ..Default::default()
                });
            }
        }

        // Builtin methods for `str`, `Vec`, `Map`, `Set`, `Bytes`, `Option`, `Result`, numbers
        for m in methods_for_type(&inferred_ty) {
            if seen.insert(m.name.to_string()) {
                items.push(CompletionItem {
                    label: m.name.to_string(),
                    kind: Some(CompletionItemKind::METHOD),
                    detail: Some(m.signature.to_string()),
                    documentation: Some(markdown_doc(m.doc)),
                    insert_text: Some(m.snippet.to_string()),
                    insert_text_format: Some(InsertTextFormat::SNIPPET),
                    sort_text: Some(format!("1_{}", m.name)),
                    ..Default::default()
                });
            }
        }
    }

    items
}

fn complete_general_scope(
    workspace: &Workspace,
    doc: &DocumentState,
    offset: usize,
) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();

    // 1. Local bindings in scope
    for local in &doc.parsed.locals {
        if local.start <= offset
            && offset >= local.scope_start
            && offset <= local.scope_end
            && seen.insert(local.name.clone())
        {
            items.push(CompletionItem {
                label: local.name.clone(),
                kind: Some(CompletionItemKind::VARIABLE),
                detail: local.inferred_type.clone(),
                sort_text: Some(format!("0_{}", local.name)),
                ..Default::default()
            });
        }
    }

    // 2. Parameters of enclosing function
    if let Some(enclosing) = doc.parsed.enclosing_fn(offset) {
        for p in &enclosing.params {
            if seen.insert(p.name.clone()) {
                let detail = match &p.modifier {
                    Some(m) => format!("{m} {}: {}", p.name, p.ty),
                    None => format!("{}: {}", p.name, p.ty),
                };
                items.push(CompletionItem {
                    label: p.name.clone(),
                    kind: Some(CompletionItemKind::VARIABLE),
                    detail: Some(detail),
                    sort_text: Some(format!("0_{}", p.name)),
                    ..Default::default()
                });
            }
        }
    }

    // 3. Declarations in current file, then rest of workspace
    for d in &doc.parsed.decls {
        if matches!(d.kind, DeclKind::Test | DeclKind::Impl) {
            continue;
        }
        if seen.insert(d.name.clone()) {
            let mut item = decl_to_completion(d);
            item.sort_text = Some(format!("1_{}", d.name));
            items.push(item);
        }
    }

    for entry in workspace.docs.iter() {
        if entry.key() == &doc.uri {
            continue;
        }
        for d in &entry.value().parsed.decls {
            if matches!(d.kind, DeclKind::Test | DeclKind::Impl) {
                continue;
            }
            if d.visibility.as_deref() == Some("priv") {
                continue;
            }
            let qualified = match &d.namespace {
                Some(ns) => format!("{ns}.{}", d.name),
                None => d.name.clone(),
            };
            if seen.insert(qualified.clone()) {
                let mut item = decl_to_completion(d);
                item.label = qualified.clone();
                item.sort_text = Some(format!("2_{qualified}"));
                items.push(item);
            }
        }
    }

    // 4. Blood prelude & root module `std`
    for (label, kind, detail) in [
        ("std", CompletionItemKind::MODULE, "Blood standard library"),
        ("Vec", CompletionItemKind::STRUCT, "std.Vec<T> (prelude)"),
        ("Map", CompletionItemKind::STRUCT, "std.Map<K, V> (prelude)"),
        ("Set", CompletionItemKind::STRUCT, "std.Set<T> (prelude)"),
        (
            "Option",
            CompletionItemKind::ENUM,
            "std.Option<T> (prelude)",
        ),
        (
            "Result",
            CompletionItemKind::ENUM,
            "std.Result<T, E> (prelude)",
        ),
        ("Box", CompletionItemKind::STRUCT, "std.Box<T> (prelude)"),
        (
            "NotFound",
            CompletionItemKind::STRUCT,
            "Standard lookup error (prelude)",
        ),
        (
            "dbg",
            CompletionItemKind::FUNCTION,
            "Debug-print value in tests",
        ),
    ] {
        if seen.insert(label.to_string()) {
            items.push(CompletionItem {
                label: label.to_string(),
                kind: Some(kind),
                detail: Some(detail.to_string()),
                sort_text: Some(format!("3_{label}")),
                ..Default::default()
            });
        }
    }

    // 5. Builtin scalar types
    for &ty in BLOOD_SCALAR_TYPES.iter().filter(|ty| {
        !matches!(
            **ty,
            "u128" | "i128" | "usize" | "isize" | "char" | "simd" | "buf" | "f16"
        )
    }) {
        if seen.insert(ty.to_string()) {
            items.push(CompletionItem {
                label: ty.to_string(),
                kind: Some(CompletionItemKind::KEYWORD),
                detail: Some("Blood built-in scalar type".to_string()),
                sort_text: Some(format!("4_{ty}")),
                ..Default::default()
            });
        }
    }

    // 6. Blood keywords & idiomatic snippets
    for kw in KEYWORD_DOCS {
        if seen.insert(kw.keyword.to_string()) {
            items.push(CompletionItem {
                label: kw.keyword.to_string(),
                kind: Some(CompletionItemKind::KEYWORD),
                detail: Some(kw.summary.to_string()),
                documentation: Some(markdown_doc(kw.detail)),
                insert_text: kw.snippet.map(ToString::to_string),
                insert_text_format: kw.snippet.map(|_| InsertTextFormat::SNIPPET),
                sort_text: Some(format!("5_{}", kw.keyword)),
                ..Default::default()
            });
        }
    }

    items
}

fn decl_to_completion(d: &crate::parser::Decl) -> CompletionItem {
    let kind = match d.kind {
        DeclKind::Function => CompletionItemKind::FUNCTION,
        DeclKind::Method => CompletionItemKind::METHOD,
        DeclKind::Struct => CompletionItemKind::STRUCT,
        DeclKind::Enum => CompletionItemKind::ENUM,
        DeclKind::Trait | DeclKind::Service => CompletionItemKind::INTERFACE,
        DeclKind::Const => CompletionItemKind::CONSTANT,
        DeclKind::TypeAlias => CompletionItemKind::TYPE_PARAMETER,
        _ => CompletionItemKind::TEXT,
    };

    let (insert_text, insert_text_format) =
        if matches!(d.kind, DeclKind::Function | DeclKind::Method) {
            if d.callable_params().is_empty() {
                (
                    Some(format!("{}()", d.name)),
                    Some(InsertTextFormat::SNIPPET),
                )
            } else {
                let args: Vec<String> = d
                    .callable_params()
                    .iter()
                    .enumerate()
                    .map(|(i, p)| match p.modifier.as_deref() {
                        Some("mut") => format!("mut ${{{}:{}}}", i + 1, p.name),
                        Some("move") => format!("move ${{{}:{}}}", i + 1, p.name),
                        _ => format!("${{{}:{}}}", i + 1, p.name),
                    })
                    .collect();
                (
                    Some(format!("{}({})", d.name, args.join(", "))),
                    Some(InsertTextFormat::SNIPPET),
                )
            }
        } else {
            (None, None)
        };

    CompletionItem {
        label: d.name.clone(),
        kind: Some(kind),
        detail: Some(d.signature.clone()),
        documentation: d.doc.as_deref().map(markdown_doc),
        insert_text,
        insert_text_format,
        ..Default::default()
    }
}

fn markdown_doc(text: &str) -> Documentation {
    Documentation::MarkupContent(MarkupContent {
        kind: MarkupKind::Markdown,
        value: text.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::Url;

    #[test]
    fn completes_std_sys_and_struct_fields() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/test.blood").unwrap();
        let src = r#"namespace demo

pub struct Point {
    pub x: i64,
    pub y: i64,
}

pub fn Point.len_sq(p: Point) -> i64 { p.x * p.x + p.y * p.y }

pub fn demo() {
    let pt = Point { x: 3, y: 4 }
    let a = pt.
    let b = std.sys.
}
"#;
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();

        let pt_pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.find("pt.").unwrap() + 3);
        let pt_items = provide_completions(&ws, &doc, pt_pos);
        let pt_labels: Vec<&str> = pt_items.iter().map(|i| i.label.as_str()).collect();
        assert!(pt_labels.contains(&"x"));
        assert!(pt_labels.contains(&"y"));
        assert!(pt_labels.contains(&"len_sq"));

        let std_pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.find("std.sys.").unwrap() + 8);
        let std_items = provide_completions(&ws, &doc, std_pos);
        let std_labels: Vec<&str> = std_items.iter().map(|i| i.label.as_str()).collect();
        assert!(std_labels.contains(&"Fs"));
        assert!(std_labels.contains(&"Stdio"));
        assert!(std_labels.contains(&"Host"));
    }

    #[test]
    fn associated_function_completion_keeps_all_parameters() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/test.blood").unwrap();
        let src = r#"namespace demo

pub struct Point { pub x: i64, pub y: i64 }
pub fn Point.new(x: i64, y: i64) -> Point { Point { x, y } }
pub fn Point.len_sq(p: Point) -> i64 { p.x * p.x + p.y * p.y }

pub fn demo() {
    let a = Point.
    let pt = Point.new(3, 4)
    let b = pt.
}
"#;
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();

        let static_pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.find("Point.\n").unwrap() + 6);
        let static_items = provide_completions(&ws, &doc, static_pos);
        let new_item = static_items.iter().find(|i| i.label == "new").unwrap();
        assert_eq!(new_item.insert_text.as_deref(), Some("new(${1:x}, ${2:y})"));

        let instance_pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.rfind("pt.").unwrap() + 3);
        let instance_items = provide_completions(&ws, &doc, instance_pos);
        let len_item = instance_items.iter().find(|i| i.label == "len_sq").unwrap();
        assert_eq!(len_item.insert_text.as_deref(), Some("len_sq()"));
    }

    #[test]
    fn completion_for_generic_parameter_uses_trait_bounds() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/test.blood").unwrap();
        let src = r#"namespace demo

pub trait Addable { fn plus(x: Self, y: Self) -> Self }
impl Addable for u64 { fn plus(x: u64, y: u64) -> u64 { x + y } }

pub fn add<T: Addable>(left: T, right: T) -> T {
    left.
}

pub fn render<T: std.Show>(value: T) {
    value.
}
"#;
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();
        let pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.find("left.").unwrap() + 5);
        let labels: Vec<String> = provide_completions(&ws, &doc, pos)
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert!(labels.contains(&"plus".to_string()), "{labels:?}");

        let pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.find("value.").unwrap() + 6);
        let labels: Vec<String> = provide_completions(&ws, &doc, pos)
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert!(labels.contains(&"show".to_string()), "{labels:?}");
    }

    #[test]
    fn completion_after_indexing_uses_element_type() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/test.blood").unwrap();
        let src = r#"namespace demo

pub struct Point { pub x: i64, pub y: i64 }
pub fn Point.len_sq(p: Point) -> i64 { p.x * p.x + p.y * p.y }

pub fn demo(pts: Vec<Point>) {
    let a = pts[0].
}
"#;
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();
        let pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.find("pts[0].").unwrap() + 7);
        let labels: Vec<String> = provide_completions(&ws, &doc, pos)
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert!(labels.contains(&"x".to_string()), "{labels:?}");
        assert!(labels.contains(&"len_sq".to_string()), "{labels:?}");
        assert!(!labels.contains(&"Some".to_string()), "{labels:?}");
    }
}
