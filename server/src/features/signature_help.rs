use tower_lsp::lsp_types::{
    Documentation, MarkupContent, MarkupKind, ParameterInformation, ParameterLabel, Position,
    SignatureHelp, SignatureInformation,
};

use crate::parser::DeclKind;
use crate::stdlib::current_std_index;
use crate::text::clamp_char_boundary;
use crate::workspace::{DocumentState, Workspace};

pub fn provide_signature_help(
    workspace: &Workspace,
    doc: &DocumentState,
    pos: Position,
) -> Option<SignatureHelp> {
    let offset = doc.parsed.line_index.position_to_offset(&doc.text, pos);
    let prefix = &doc.text[..clamp_char_boundary(&doc.text, offset)];

    let (callee_expr, active_param) = find_active_call(prefix)?;

    // 1. Check qualified stdlib signature (`std.sys.Fs.read_text`, `std.text.join`, ...)
    let index = current_std_index();
    if let Some(entry) = index.lookup(&callee_expr) {
        let params = extract_sig_params(&entry.detail);
        let sig = SignatureInformation {
            label: format!("{} : {}", entry.path, entry.detail),
            documentation: Some(Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: entry.doc.to_string(),
            })),
            parameters: Some(params),
            active_parameter: Some(active_param),
        };
        return Some(SignatureHelp {
            signatures: vec![sig],
            active_signature: Some(0),
            active_parameter: Some(active_param),
        });
    }

    // 2. Check workspace declarations (functions & methods)
    let short_name = callee_expr.rsplit('.').next().unwrap_or(&callee_expr);
    let is_method_call = callee_expr.contains('.');
    let decls = workspace.find_decls_by_name(short_name, Some(&doc.uri));

    let mut signatures = Vec::new();
    for (_, d) in decls {
        if !matches!(d.kind, DeclKind::Function | DeclKind::Method) {
            continue;
        }
        let skip = if is_method_call {
            d.implicit_receiver_params()
        } else {
            0
        };
        let params: Vec<ParameterInformation> = d
            .params
            .iter()
            .skip(skip)
            .map(|p| {
                let label = match &p.modifier {
                    Some(m) => format!("{m} {}: {}", p.name, p.ty),
                    None => format!("{}: {}", p.name, p.ty),
                };
                ParameterInformation {
                    label: ParameterLabel::Simple(label),
                    documentation: None,
                }
            })
            .collect();

        signatures.push(SignatureInformation {
            label: d.signature.clone(),
            documentation: d.doc.as_ref().map(|doc_str| {
                Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: doc_str.clone(),
                })
            }),
            parameters: Some(params),
            active_parameter: Some(active_param),
        });
    }

    if signatures.is_empty() {
        return None;
    }

    Some(SignatureHelp {
        signatures,
        active_signature: Some(0),
        active_parameter: Some(active_param),
    })
}

/// Walk backwards from cursor to find the innermost unclosed `(` and count commas at depth 0.
fn find_active_call(prefix: &str) -> Option<(String, u32)> {
    let bytes = prefix.as_bytes();
    let mut depth_paren = 0i32;
    let mut depth_bracket = 0i32;
    let mut depth_brace = 0i32;
    let mut in_string = false;
    let mut commas = 0u32;
    let mut open_paren = None;

    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        let b = bytes[i];
        if b == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
            in_string = !in_string;
            continue;
        }
        if in_string {
            continue;
        }
        match b {
            b')' => depth_paren += 1,
            b'(' => {
                if depth_paren == 0 && depth_bracket == 0 && depth_brace == 0 {
                    open_paren = Some(i);
                    break;
                }
                depth_paren -= 1;
            }
            b']' => depth_bracket += 1,
            b'[' => depth_bracket = (depth_bracket - 1).max(0),
            b'}' => depth_brace += 1,
            b'{' => depth_brace = (depth_brace - 1).max(0),
            b',' if depth_paren == 0 && depth_bracket == 0 && depth_brace == 0 => {
                commas += 1;
            }
            _ => {}
        }
    }

    let open = open_paren?;
    let mut end = open;
    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    // Skip optional generic `<T>` right before `(`
    if end > 0 && bytes[end - 1] == b'>' {
        let mut g = 0i32;
        while end > 0 {
            end -= 1;
            if bytes[end] == b'>' {
                g += 1;
            } else if bytes[end] == b'<' {
                g -= 1;
                if g == 0 {
                    break;
                }
            }
        }
    }

    let mut start = end;
    while start > 0 {
        let c = bytes[start - 1] as char;
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '#') {
            start -= 1;
        } else {
            break;
        }
    }
    if start == end {
        return None;
    }

    Some((prefix[start..end].to_string(), commas))
}

fn extract_sig_params(sig: &str) -> Vec<ParameterInformation> {
    let Some(open) = sig.find('(') else {
        return Vec::new();
    };

    // Find the matching close paren and split only on top-level commas, so
    // generic, tuple, slice, and closure parameter types stay intact.
    let mut params = Vec::new();
    let mut paren_depth = 0i32;
    let mut bracket_depth = 0i32;
    let mut brace_depth = 0i32;
    let mut angle_depth = 0i32;
    let mut start = open + 1;

    for (offset, ch) in sig[open..].char_indices() {
        let idx = open + offset;
        match ch {
            '(' => paren_depth += 1,
            ')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    let param = sig[start..idx].trim();
                    if !param.is_empty() {
                        params.push(ParameterInformation {
                            label: ParameterLabel::Simple(param.to_string()),
                            documentation: None,
                        });
                    }
                    return params;
                }
            }
            '[' => bracket_depth += 1,
            ']' => bracket_depth = (bracket_depth - 1).max(0),
            '{' => brace_depth += 1,
            '}' => brace_depth = (brace_depth - 1).max(0),
            '<' => angle_depth += 1,
            '>' => angle_depth = (angle_depth - 1).max(0),
            ',' if paren_depth == 1
                && bracket_depth == 0
                && brace_depth == 0
                && angle_depth == 0 =>
            {
                let param = sig[start..idx].trim();
                if !param.is_empty() {
                    params.push(ParameterInformation {
                        label: ParameterLabel::Simple(param.to_string()),
                        documentation: None,
                    });
                }
                start = idx + 1;
            }
            _ => {}
        }
    }

    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_nested_call_and_param_index() {
        let s = "std.text.join(parts, ";
        assert_eq!(find_active_call(s), Some(("std.text.join".to_string(), 1)));

        let s2 = "area(foo(1, 2), ";
        assert_eq!(find_active_call(s2), Some(("area".to_string(), 1)));
    }

    #[test]
    fn extracts_parameters_with_nested_types() {
        let params = extract_sig_params(
            "fn(m: Map<str, Vec<i64>>, f: (i64, i64) -> i64, xs: [u8], n: u64) -> bool",
        );
        let labels: Vec<String> = params
            .into_iter()
            .map(|p| match p.label {
                ParameterLabel::Simple(label) => label,
                ParameterLabel::LabelOffsets(_) => panic!("unexpected label offsets"),
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "m: Map<str, Vec<i64>>",
                "f: (i64, i64) -> i64",
                "xs: [u8]",
                "n: u64",
            ]
        );
    }
}
