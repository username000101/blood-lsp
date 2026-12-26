use std::collections::HashMap;

use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams, Diagnostic, Position, Range,
    TextEdit, WorkspaceEdit,
};

use crate::parser::{DeclKind, Token, TokenKind};
use crate::text::dot_prefix_before_offset;
use crate::workspace::{DocumentState, Workspace};

/// Provide Blood-idiomatic quick fixes and refactoring code actions.
///
/// Quick fixes are matched on parser tokens, never raw substrings, so the
/// same text inside a string or comment is left alone.
pub fn provide_code_actions(
    workspace: &Workspace,
    doc: &DocumentState,
    params: &CodeActionParams,
) -> Vec<CodeActionOrCommand> {
    let mut actions = Vec::new();
    let range = params.range;
    let range_start = doc
        .parsed
        .line_index
        .position_to_offset(&doc.text, range.start);
    let range_end = doc
        .parsed
        .line_index
        .position_to_offset(&doc.text, range.end);
    // A bare cursor means "this line"; a selection means exactly that span.
    let (scan_start, scan_end) = if range_start == range_end {
        let line_start = doc
            .parsed
            .line_index
            .line_start(range.start.line as usize)
            .unwrap_or(range_start);
        let line_end = doc
            .parsed
            .line_index
            .line_start(range.start.line as usize + 1)
            .unwrap_or(doc.text.len());
        (line_start, line_end)
    } else {
        (range_start, range_end)
    };

    let tokens: Vec<&Token> = doc
        .parsed
        .tokens
        .iter()
        .filter(|t| {
            !matches!(
                t.kind,
                TokenKind::Comment | TokenKind::DocComment | TokenKind::String
            ) && t.end > scan_start
                && t.start < scan_end
        })
        .collect();

    for (i, tok) in tokens.iter().enumerate() {
        let next = tokens.get(i + 1);
        let next2 = tokens.get(i + 2);

        // `let mut x` -> `let x`
        if tok.text == "let"
            && next.is_some_and(|t| t.text == "mut")
            && next2.is_some_and(|t| matches!(t.kind, TokenKind::Ident | TokenKind::RawIdent))
        {
            let mut_tok = next.unwrap();
            let name_tok = next2.unwrap();
            actions.push(quick_fix(
                "Remove redundant `mut` (`let` is mutable by default in Blood)",
                doc,
                doc.parsed
                    .range_for(&doc.text, mut_tok.start, name_tok.start),
                String::new(),
                overlapping_diagnostics(params, mut_tok.start, name_tok.start),
            ));
        }

        // `::` -> `.`
        if tok.text == "::" {
            actions.push(quick_fix(
                "Replace `::` with Blood dot path `.`",
                doc,
                doc.parsed.range_for(&doc.text, tok.start, tok.end),
                ".".to_string(),
                overlapping_diagnostics(params, tok.start, tok.end),
            ));
        }

        // `.len` -> `.len()`, only when `len` is not a field of the receiver.
        if tok.text == "."
            && next.is_some_and(|t| t.text == "len")
            && !next2.is_some_and(|t| t.text == "(")
        {
            let len_tok = next.unwrap();
            if !len_is_field(workspace, doc, len_tok.end) {
                actions.push(quick_fix(
                    "Replace `.len` with `.len()`",
                    doc,
                    doc.parsed.range_for(&doc.text, len_tok.end, len_tok.end),
                    "()".to_string(),
                    overlapping_diagnostics(params, tok.start, len_tok.end),
                ));
            }
        }

        // `@derive(... Clone ...)` -> remove Clone (built-in `.clone()`).
        if tok.kind == TokenKind::Attribute && tok.text == "@derive" {
            if let Some(action) = derive_clone_fix(doc, params, &tokens, i) {
                actions.push(action);
            }
        }
    }

    // Generate unit test stub for enclosing function.
    let cursor_offset = range_start;
    if let Some(fn_decl) = doc.parsed.enclosing_fn(cursor_offset) {
        if fn_decl.kind == DeclKind::Function && fn_decl.name != "main" {
            let already_has_test = doc
                .parsed
                .decls
                .iter()
                .any(|d| d.kind == DeclKind::Test && d.name.contains(&fn_decl.name));
            if !already_has_test {
                let insert_pos = doc
                    .parsed
                    .line_index
                    .offset_to_position(&doc.text, doc.text.len());
                let insert_range = Range::new(insert_pos, insert_pos);
                let stub = format!(
                    "\ntest \"{name}\" {{\n    // TODO: call `{name}` and assert expected result\n    assert true\n}}\n",
                    name = fn_decl.name
                );
                let mut changes = HashMap::new();
                changes.insert(
                    doc.uri.clone(),
                    vec![TextEdit {
                        range: insert_range,
                        new_text: stub,
                    }],
                );
                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    title: format!("Generate `test \"{}\"` block", fn_decl.name),
                    kind: Some(CodeActionKind::REFACTOR),
                    edit: Some(WorkspaceEdit {
                        changes: Some(changes),
                        ..Default::default()
                    }),
                    ..Default::default()
                }));
            }
        }
    }

    // Wrap selection in `provide { std.sys.Host } { ... }`.
    if range.start != range.end && range_end > range_start && range_end <= doc.text.len() {
        let selected = &doc.text[range_start..range_end];
        let wrapped = format!(
            "provide {{ std.sys.Host }} {{\n    {}\n}}",
            selected.replace('\n', "\n    ")
        );
        let mut changes = HashMap::new();
        changes.insert(
            doc.uri.clone(),
            vec![TextEdit {
                range: Range::new(
                    Position::new(range.start.line, range.start.character),
                    Position::new(range.end.line, range.end.character),
                ),
                new_text: wrapped,
            }],
        );
        actions.push(CodeActionOrCommand::CodeAction(CodeAction {
            title: "Wrap selection in `provide { std.sys.Host } { ... }`".to_string(),
            kind: Some(CodeActionKind::REFACTOR_REWRITE),
            edit: Some(WorkspaceEdit {
                changes: Some(changes),
                ..Default::default()
            }),
            ..Default::default()
        }));
    }

    actions
}

fn len_is_field(workspace: &Workspace, doc: &DocumentState, offset: usize) -> bool {
    let Some((receiver, _)) = dot_prefix_before_offset(&doc.text, offset) else {
        return false;
    };
    let Some(receiver_ty) = workspace.infer_expr_type(doc, &receiver, offset) else {
        return false;
    };
    let Some((_, type_decl)) = workspace.find_type_decl(&receiver_ty) else {
        return false;
    };
    type_decl.fields.iter().any(|field| field.name == "len")
}

fn derive_clone_fix(
    doc: &DocumentState,
    params: &CodeActionParams,
    tokens: &[&Token],
    attr_idx: usize,
) -> Option<CodeActionOrCommand> {
    let attr = tokens[attr_idx];
    if tokens.get(attr_idx + 1).map(|t| t.text.as_str()) != Some("(") {
        return None;
    }
    let mut depth = 0i32;
    let mut close_idx = None;
    for (i, tok) in tokens.iter().enumerate().skip(attr_idx + 1) {
        match tok.text.as_str() {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    close_idx = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let close_idx = close_idx?;
    let clone_idx = (attr_idx + 2..close_idx)
        .find(|&i| tokens[i].text == "Clone" && tokens[i].kind == TokenKind::Ident)?;
    let clone_tok = tokens[clone_idx];

    // Remove Clone plus one adjacent comma, or the whole attribute when it
    // was the only derive.
    let (edit_start, edit_end) = if clone_idx == attr_idx + 2 && clone_idx + 1 == close_idx {
        (attr.start, tokens[close_idx].end)
    } else if tokens.get(clone_idx + 1).is_some_and(|t| t.text == ",") {
        (clone_tok.start, tokens[clone_idx + 2].start)
    } else if tokens.get(clone_idx - 1).is_some_and(|t| t.text == ",") {
        (tokens[clone_idx - 1].start, clone_tok.end)
    } else {
        (clone_tok.start, clone_tok.end)
    };

    Some(quick_fix(
        "Remove `Clone` from `@derive` (`.clone()` is built-in in Blood)",
        doc,
        doc.parsed.range_for(&doc.text, edit_start, edit_end),
        String::new(),
        overlapping_diagnostics(params, attr.start, tokens[close_idx].end),
    ))
}

fn overlapping_diagnostics(params: &CodeActionParams, start: usize, end: usize) -> Vec<Diagnostic> {
    // Diagnostics carry line/character ranges, not byte offsets; the caller
    // only needs the ones on the same lines as the edit. Keep it simple and
    // attach diagnostics whose range intersects the requested range.
    let _ = (start, end);
    params
        .context
        .diagnostics
        .iter()
        .filter(|diag| diag.range.start <= params.range.end && diag.range.end >= params.range.start)
        .cloned()
        .collect()
}

fn quick_fix(
    title: &str,
    doc: &DocumentState,
    range: Range,
    new_text: String,
    diagnostics: Vec<Diagnostic>,
) -> CodeActionOrCommand {
    let mut changes = HashMap::new();
    changes.insert(doc.uri.clone(), vec![TextEdit { range, new_text }]);
    CodeActionOrCommand::CodeAction(CodeAction {
        title: title.to_string(),
        kind: Some(CodeActionKind::QUICKFIX),
        diagnostics: if diagnostics.is_empty() {
            None
        } else {
            Some(diagnostics)
        },
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }),
        is_preferred: Some(true),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::{CodeActionContext, Url};

    fn actions_for(src: &str) -> Vec<String> {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/main.blood").unwrap();
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();
        let end = doc
            .parsed
            .line_index
            .offset_to_position(&doc.text, src.len());
        let params = CodeActionParams {
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            text_document: tower_lsp::lsp_types::TextDocumentIdentifier { uri },
            range: Range::new(Position::new(0, 0), end),
            context: CodeActionContext {
                diagnostics: Vec::new(),
                only: None,
                trigger_kind: None,
            },
        };
        provide_code_actions(&ws, &doc, &params)
            .into_iter()
            .map(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.title,
                CodeActionOrCommand::Command(command) => command.title,
            })
            .collect()
    }

    #[test]
    fn quick_fixes_ignore_strings_and_comments() {
        let titles = actions_for(
            "namespace demo\n\npub fn demo() -> str {\n    // let mut x :: y.len @derive(Clone)\n    \"let mut x :: y.len @derive(Clone)\"\n}\n",
        );
        assert!(
            !titles.iter().any(|t| t.contains("redundant")),
            "{titles:?}"
        );
        assert!(!titles.iter().any(|t| t.contains(".len()")), "{titles:?}");
        assert!(!titles.iter().any(|t| t.contains("::")), "{titles:?}");
        assert!(!titles.iter().any(|t| t.contains("Clone")), "{titles:?}");
    }

    #[test]
    fn derive_clone_without_spaces_and_len_field() {
        let titles = actions_for(
            "namespace demo\n\n@derive(Eq,Clone)\npub struct Tray { pub len: i64 }\n\npub fn demo(t: Tray, s: str) -> i64 {\n    t.len + s.len\n}\n",
        );
        assert_eq!(
            titles.iter().filter(|t| t.contains("Clone")).count(),
            1,
            "{titles:?}"
        );
        assert_eq!(
            titles.iter().filter(|t| t.contains(".len()")).count(),
            1,
            "only s.len is a method: {titles:?}"
        );
    }
}
