use std::collections::HashSet;

use tower_lsp::lsp_types::{
    CompletionItem, CompletionItemKind, CompletionItemLabelDetails, Documentation,
    InsertTextFormat, MarkupContent, MarkupKind, Position,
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
            ) && d.visibility.as_deref() != Some("priv")
            {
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
            if matches!(d.kind, DeclKind::Struct | DeclKind::Enum)
                && d.visibility.as_deref() != Some("priv")
            {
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

    // 3. Workspace and dependency namespace members. A child namespace is
    // offered as one module segment (`http.` -> `tls`, then `http.tls.` ->
    // its declarations), while exact namespace members are offered directly.
    for entry in workspace.docs.iter() {
        let parsed = &entry.value().parsed;
        let Some(namespace) = parsed.namespace.as_deref() else {
            continue;
        };
        if let Some(child) = namespace
            .strip_prefix(receiver)
            .and_then(|rest| rest.strip_prefix('.'))
        {
            let segment = child.split('.').next().unwrap_or(child);
            if seen.insert(segment.to_string()) {
                items.push(CompletionItem {
                    label: segment.to_string(),
                    kind: Some(CompletionItemKind::MODULE),
                    detail: Some(format!("namespace {receiver}.{segment}")),
                    sort_text: Some(format!("1_{segment}")),
                    ..Default::default()
                });
            }
        }
        if namespace == receiver {
            for d in &parsed.decls {
                if d.kind != DeclKind::Test
                    && d.kind != DeclKind::Impl
                    && d.kind != DeclKind::Method
                    && d.visibility.as_deref() != Some("priv")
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
        for (uri, m) in workspace.find_methods_for_type(&type_decl.name) {
            if !method_visible(doc, &uri, &m) {
                continue;
            }
            if seen.insert(m.name.clone()) {
                items.push(decl_to_completion(&m));
            }
        }
    }

    // 5. Instance fields & methods from inferred receiver type
    if let Some(inferred_ty) = workspace.infer_expr_type(doc, receiver, offset) {
        if let Some((type_uri, type_decl)) = workspace.find_type_decl(&inferred_ty) {
            for f in &type_decl.fields {
                if f.visibility.as_deref() == Some("priv")
                    && type_uri != doc.uri
                    && type_decl.namespace != doc.parsed.namespace
                {
                    continue;
                }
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
            for (uri, m) in workspace.find_methods_for_type(&type_decl.name) {
                if !method_visible(doc, &uri, &m) {
                    continue;
                }
                if seen.insert(m.name.clone()) {
                    items.push(decl_to_completion(&m));
                }
            }
        }

        // Trait methods available through generic bounds, e.g.
        // `fn add<T: Addable>(left: T, ...) { left. }` -> `plus`.
        {
            let bounds = generic_bounds_for(workspace, doc, offset, &inferred_ty);
            {
                for bound in &bounds {
                    let trait_name = bound
                        .split('<')
                        .next()
                        .unwrap_or(bound)
                        .rsplit('.')
                        .next()
                        .unwrap_or(bound)
                        .trim();
                    for (uri, method) in workspace.find_methods_for_type(trait_name) {
                        if !method_visible(doc, &uri, &method) {
                            continue;
                        }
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

        // `.clone()` is built into the language rather than declared as a
        // method. Concrete values can clone; a type parameter needs an
        // explicit `std.Clone` bound.
        let generic_bounds = generic_bounds_for(workspace, doc, offset, &inferred_ty);
        let is_generic = doc.parsed.enclosing_fn(offset).is_some_and(|enclosing| {
            let generic_name = inferred_ty
                .trim()
                .strip_prefix("view ")
                .unwrap_or(inferred_ty.trim())
                .split('<')
                .next()
                .unwrap_or("")
                .trim();
            enclosing
                .generic_bounds
                .iter()
                .any(|(name, _)| name == generic_name)
                || generic_name == "Self"
        });
        let clone_allowed = if !is_generic {
            true
        } else {
            generic_bounds.iter().any(|bound| {
                bound
                    .split('<')
                    .next()
                    .unwrap_or(bound)
                    .rsplit('.')
                    .next()
                    .unwrap_or(bound)
                    .trim()
                    == "Clone"
            })
        };
        let linear_type = workspace
            .find_type_decl(&inferred_ty)
            .is_some_and(|(_, decl)| decl.modifiers.iter().any(|m| m == "linear"))
            || matches!(
                inferred_ty
                    .split('<')
                    .next()
                    .unwrap_or("")
                    .rsplit('.')
                    .next()
                    .unwrap_or("")
                    .trim(),
                "Task" | "Shared" | "Fd"
            );
        if clone_allowed && !linear_type && seen.insert("clone".to_string()) {
            items.push(CompletionItem {
                label: "clone".to_string(),
                kind: Some(CompletionItemKind::METHOD),
                detail: Some(format!("fn(self: {inferred_ty}) -> {inferred_ty}")),
                documentation: Some(markdown_doc("Built-in deep clone.")),
                insert_text: Some("clone()".to_string()),
                insert_text_format: Some(InsertTextFormat::SNIPPET),
                sort_text: Some("2_clone".to_string()),
                ..Default::default()
            });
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

    sort_completion_items(&mut items);
    items
}

fn method_visible(
    doc: &DocumentState,
    decl_uri: &tower_lsp::lsp_types::Url,
    decl: &crate::parser::Decl,
) -> bool {
    // A private method is file-local in Blood. Other private items are
    // visible by bare name inside their namespace/package; without package
    // boundaries in the index, namespace equality is the safe approximation.
    if decl.visibility.as_deref() != Some("priv") {
        return true;
    }
    decl_uri == &doc.uri || decl.namespace == doc.parsed.namespace && decl.kind != DeclKind::Method
}

fn generic_bounds_for(
    workspace: &Workspace,
    doc: &DocumentState,
    offset: usize,
    inferred_ty: &str,
) -> Vec<String> {
    let generic_name = inferred_ty
        .trim()
        .strip_prefix("view ")
        .unwrap_or(inferred_ty.trim())
        .split('<')
        .next()
        .unwrap_or("")
        .trim();
    let mut out = Vec::new();
    let mut push = |bounds: &[String]| {
        for bound in bounds {
            if !out.contains(bound) {
                out.push(bound.clone());
            }
        }
    };
    if let Some(enclosing) = doc.parsed.enclosing_fn(offset) {
        for (name, bounds) in &enclosing.generic_bounds {
            if name == generic_name {
                push(bounds);
            }
        }
        // Bounds declared on a generic container used by a parameter, e.g.
        // `struct Box<T: Named>` + `fn Box.label(b: Box<T>)`.
        let mut containers: Vec<String> = Vec::new();
        if let Some(receiver) = &enclosing.receiver_type {
            containers.push(receiver.clone());
        }
        for param in &enclosing.params {
            let base = param
                .ty
                .trim()
                .strip_prefix("view ")
                .unwrap_or(param.ty.trim())
                .split('<')
                .next()
                .unwrap_or("")
                .rsplit('.')
                .next()
                .unwrap_or("")
                .trim();
            if !base.is_empty() {
                containers.push(base.to_string());
            }
        }
        for container in containers {
            if let Some((_, decl)) = workspace.find_type_decl(&container) {
                for (name, bounds) in &decl.generic_bounds {
                    if name == generic_name {
                        push(bounds);
                    }
                }
            }
        }
        // Supertrait bounds for `Self` inside a trait.
        if generic_name == "Self" {
            if let Some(receiver) = &enclosing.receiver_type {
                if let Some((_, decl)) = workspace.find_type_decl(receiver) {
                    for (name, bounds) in &decl.generic_bounds {
                        if name == "Self" {
                            push(bounds);
                        }
                    }
                }
            }
        }
    }
    out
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

    sort_completion_items(&mut items);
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

    let mut annotations = Vec::new();
    if !d.needs.is_empty() {
        annotations.push(format!("needs {{{}}}", d.needs.join(", ")));
    }
    if !d.fails.is_empty() {
        annotations.push(format!("fails {{{}}}", d.fails.join(", ")));
    }
    if d.modifiers.iter().any(|m| m == "linear") {
        annotations.push("linear".to_string());
    }
    if d.params
        .first()
        .is_some_and(|p| p.modifier.as_deref() == Some("move"))
    {
        annotations.push("consumes receiver".to_string());
    } else if d
        .params
        .first()
        .is_some_and(|p| p.modifier.as_deref() == Some("mut"))
    {
        annotations.push("mut receiver".to_string());
    }
    CompletionItem {
        label: d.name.clone(),
        label_details: (!annotations.is_empty()).then(|| CompletionItemLabelDetails {
            detail: None,
            description: Some(annotations.join(" · ")),
        }),
        kind: Some(kind),
        detail: Some(d.signature.clone()),
        documentation: d.doc.as_deref().map(markdown_doc),
        insert_text,
        insert_text_format,
        sort_text: Some(format!("1_{}", d.name)),
        ..Default::default()
    }
}

fn sort_completion_items(items: &mut [CompletionItem]) {
    const EVERYDAY: &[&str] = &[
        "len",
        "is_empty",
        "push",
        "pop",
        "get",
        "get_view",
        "get_cloned",
        "contains",
        "clear",
        "sort",
        "name",
        "show",
        "eq",
        "cmp",
        "hash",
    ];
    for item in items.iter_mut() {
        if let Some(pos) = EVERYDAY.iter().position(|name| *name == item.label) {
            if item.kind == Some(CompletionItemKind::METHOD) {
                item.sort_text = Some(format!("1_{pos:02}_{}", item.label));
            }
        }
    }
    items.sort_by(|a, b| {
        a.sort_text
            .as_deref()
            .unwrap_or("9")
            .cmp(b.sort_text.as_deref().unwrap_or("9"))
            .then_with(|| a.label.cmp(&b.label))
    });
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
    fn completion_offers_builtin_clone_where_valid() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/test.blood").unwrap();
        let src = r#"namespace demo

pub struct Point { pub x: i64, pub y: i64 }

pub fn demo() {
    let p = Point { x: 1, y: 2 }
    let a = p.
    let n = 42u64
    let b = n.
}

pub fn plain<T>(x: T) {
    x.
}

pub fn cloneable<T: std.Clone>(x: T) {
    x.
}
"#;
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();
        let labels_at = |needle: &str| {
            let pos = doc
                .parsed
                .line_index
                .offset_to_position(&doc.text, src.find(needle).unwrap() + needle.len());
            provide_completions(&ws, &doc, pos)
                .into_iter()
                .map(|item| item.label)
                .collect::<Vec<_>>()
        };

        assert!(labels_at("p.\n").contains(&"clone".to_string()));
        assert!(labels_at("n.\n").contains(&"clone".to_string()));
        assert!(!labels_at("x.\n}\n\npub fn cloneable").contains(&"clone".to_string()));
        let pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.rfind("x.").unwrap() + 2);
        let labels: Vec<String> = provide_completions(&ws, &doc, pos)
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert!(labels.contains(&"clone".to_string()), "{labels:?}");
    }

    #[test]
    fn completion_infers_chains_generics_and_impl_traits() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/test.blood").unwrap();
        let src = r#"namespace demo

pub struct Point { pub x: i64, pub y: i64 }
pub fn Point.len_sq(p: Point) -> i64 { p.x * p.x + p.y * p.y }
pub trait Named { fn name(x: Self) -> str }
impl Named for Point { fn name(x: Point) -> str { "point" } }
pub struct Box<T: Named> { pub value: T }
pub fn identity<T>(move x: T) -> T { x }
pub fn make_point() -> Point { Point { x: 1, y: 2 } }

pub fn demo(pts: Vec<Point>, boxed: Box<Point>) {
    let a = make_point().
    let b = identity(move make_point()).
    let c = pts[0].
    let d = boxed.value.
    let e = boxed.
}
"#;
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();
        for needle in [
            "make_point().\n",
            "identity(move make_point()).\n",
            "pts[0].\n",
            "boxed.value.\n",
        ] {
            let pos = doc
                .parsed
                .line_index
                .offset_to_position(&doc.text, src.find(needle).unwrap() + needle.len() - 1);
            let labels: Vec<String> = provide_completions(&ws, &doc, pos)
                .into_iter()
                .map(|item| item.label)
                .collect();
            assert!(
                labels.contains(&"len_sq".to_string()),
                "{needle}: {labels:?}"
            );
            assert!(labels.contains(&"name".to_string()), "{needle}: {labels:?}");
            assert!(
                labels.contains(&"clone".to_string()),
                "{needle}: {labels:?}"
            );
        }
        let pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.rfind("boxed.").unwrap() + 6);
        let labels: Vec<String> = provide_completions(&ws, &doc, pos)
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert!(labels.contains(&"value".to_string()), "{labels:?}");
    }

    #[test]
    fn completion_infers_pattern_and_closure_bindings() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/test.blood").unwrap();
        let src = r#"namespace demo

pub struct Point { pub x: i64, pub y: i64 }
pub fn Point.len_sq(p: Point) -> i64 { p.x * p.x + p.y * p.y }

pub fn demo(pts: Vec<Point>, maybe: Option<Point>) {
    for p in pts {
        p.
    }
    match maybe {
        .Some(p) => p.,
        .None => 0,
    }
    pts.filter { p: Point => p. }
}
"#;
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();
        let mut search_from = src.find("pub fn demo").unwrap();
        for _ in 0..3 {
            let offset = src[search_from..].find("p.").unwrap() + search_from + 2;
            search_from = offset;
            let pos = doc.parsed.line_index.offset_to_position(&doc.text, offset);
            let labels: Vec<String> = provide_completions(&ws, &doc, pos)
                .into_iter()
                .map(|item| item.label)
                .collect();
            assert!(
                labels.contains(&"len_sq".to_string()),
                "offset {offset}: {labels:?}; locals: {:?}",
                doc.parsed.locals
            );
            assert!(labels.contains(&"x".to_string()), "{labels:?}");
        }
    }

    #[test]
    fn completion_uses_impl_struct_and_trait_bounds() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/test.blood").unwrap();
        let src = r#"namespace demo

pub trait Named { fn name(x: Self) -> str }
pub trait Loud: Named { fn shout(x: Self) -> str { x. } }
pub struct Box<T: Named> { pub value: T }
pub fn Box.label<T>(b: Box<T>) -> str { b.value. }
impl<T: Named> Box<T> {
    fn label2(b: Box<T>) -> str { b.value. }
}
"#;
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();
        let mut search_from = src.find("pub trait Loud").unwrap();
        for needle in ["x.", "b.value.", "b.value."] {
            let offset = src[search_from..].find(needle).unwrap() + search_from + needle.len();
            search_from = offset;
            let pos = doc.parsed.line_index.offset_to_position(&doc.text, offset);
            let labels: Vec<String> = provide_completions(&ws, &doc, pos)
                .into_iter()
                .map(|item| item.label)
                .collect();
            assert!(
                labels.contains(&"name".to_string()),
                "offset {offset}: {labels:?}"
            );
        }
    }

    #[test]
    fn completion_filters_private_and_linear_and_annotates_effects() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/test.blood").unwrap();
        let other_uri = Url::parse("file:///tmp/other.blood").unwrap();
        ws.open_doc(
            other_uri,
            "namespace other\npub struct Secret { priv token: str, pub name: str }\npriv fn Secret.hidden(s: Secret) -> str { s.token }\npub fn Secret.reveal(s: Secret) -> str needs { std.sys.Stdio } fails { std.sys.IoError } { s.name }\nlinear pub struct Handle { pub id: u64 }\n"
                .to_string(),
            1,
        );
        let src = "namespace demo\npub fn demo(secret: Secret, handle: Handle) {\n    secret.\n    handle.\n}\n";
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();
        let pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.find("secret.").unwrap() + 7);
        let items = provide_completions(&ws, &doc, pos);
        let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
        assert!(labels.contains(&"name"), "{labels:?}");
        assert!(!labels.contains(&"token"), "{labels:?}");
        assert!(!labels.contains(&"hidden"), "{labels:?}");
        let reveal = items.iter().find(|item| item.label == "reveal").unwrap();
        assert!(
            reveal
                .label_details
                .as_ref()
                .and_then(|details| details.description.as_deref())
                .is_some_and(|text| text.contains("needs") && text.contains("fails")),
            "{reveal:?}"
        );

        let pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.find("handle.").unwrap() + 7);
        let labels: Vec<String> = provide_completions(&ws, &doc, pos)
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert!(labels.contains(&"id".to_string()), "{labels:?}");
        assert!(!labels.contains(&"clone".to_string()), "{labels:?}");
    }

    #[test]
    fn completion_ranks_fields_and_everyday_methods_first() {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/test.blood").unwrap();
        let src = "namespace demo\npub struct Point { pub x: i64 }\npub fn Point.len_sq(p: Point) -> i64 { p.x }\npub fn demo(p: Point, xs: Vec<Point>) {\n    p.\n    xs.\n}\n";
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();
        let pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.find("p.\n").unwrap() + 2);
        let labels: Vec<String> = provide_completions(&ws, &doc, pos)
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert_eq!(labels.first().map(String::as_str), Some("x"), "{labels:?}");
        assert!(
            labels.iter().position(|label| label == "len_sq")
                < labels.iter().position(|label| label == "clone"),
            "{labels:?}"
        );

        let pos = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.find("xs.").unwrap() + 3);
        let labels: Vec<String> = provide_completions(&ws, &doc, pos)
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert_eq!(
            labels.first().map(String::as_str),
            Some("len"),
            "{labels:?}"
        );
        if let Some(zeroed) = labels.iter().position(|label| label == "zeroed_u8") {
            assert!(zeroed > labels.iter().position(|label| label == "len").unwrap());
        }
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
