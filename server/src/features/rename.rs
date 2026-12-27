use std::collections::HashMap;

use tower_lsp::lsp_types::{Position, PrepareRenameResponse, TextEdit, Url, WorkspaceEdit};

use crate::features::navigation::{provide_references, resolve_symbol};
use crate::parser::{is_keyword, is_scalar_type};
use crate::text::word_at_offset;
use crate::workspace::{DocumentState, Workspace};

pub fn prepare_rename(
    workspace: &Workspace,
    doc: &DocumentState,
    pos: Position,
) -> Option<PrepareRenameResponse> {
    let offset = doc.parsed.line_index.position_to_offset(&doc.text, pos);
    // Reject words inside strings and comments, and names we cannot resolve
    // to one symbol. Renaming an ambiguous name would corrupt other symbols.
    doc.parsed.ident_token_at(offset)?;
    let (word, start, end) = word_at_offset(&doc.text, offset)?;

    if doc.is_dependency()
        || is_keyword(&word)
        || is_scalar_type(&word)
        || matches!(word.as_str(), "std" | "true" | "false" | "self")
        || resolve_symbol(workspace, doc, pos).is_none()
    {
        return None;
    }

    let range = doc.parsed.range_for(&doc.text, start, end);
    Some(PrepareRenameResponse::RangeWithPlaceholder {
        range,
        placeholder: word,
    })
}

pub fn provide_rename(
    workspace: &Workspace,
    doc: &DocumentState,
    pos: Position,
    new_name: &str,
) -> Option<WorkspaceEdit> {
    if new_name.is_empty() || is_keyword(new_name) {
        return None;
    }
    let bare_name = new_name.strip_prefix("r#").unwrap_or(new_name);
    let valid_ident = !bare_name.is_empty()
        && bare_name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && bare_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid_ident {
        return None;
    }

    if doc.is_dependency() {
        return None;
    }
    // References may legitimately point into a dependency for navigation,
    // but a rename edit must never write into Blood's read-only package
    // cache. If the declaration itself is in a dependency, refuse entirely
    // rather than renaming only the call sites.
    let target = resolve_symbol(workspace, doc, pos)?;
    let declaration_uri = match &target {
        crate::features::navigation::SymbolTarget::Decl { uri, .. }
        | crate::features::navigation::SymbolTarget::Field { uri, .. }
        | crate::features::navigation::SymbolTarget::Variant { uri, .. } => Some(uri),
        crate::features::navigation::SymbolTarget::Local { .. }
        | crate::features::navigation::SymbolTarget::Param { .. } => None,
    };
    if declaration_uri.is_some_and(|uri| {
        workspace
            .get(uri)
            .is_some_and(|target_doc| target_doc.is_dependency())
    }) {
        return None;
    }
    let refs: Vec<_> = provide_references(workspace, doc, pos, true)
        .into_iter()
        .filter(|loc| {
            !workspace
                .get(&loc.uri)
                .is_some_and(|ref_doc| ref_doc.is_dependency())
        })
        .collect();
    if refs.is_empty() {
        return None;
    }

    let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
    for loc in refs {
        changes.entry(loc.uri).or_default().push(TextEdit {
            range: loc.range,
            new_text: new_name.to_string(),
        });
    }

    Some(WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    })
}
