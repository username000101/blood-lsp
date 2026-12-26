use std::collections::HashSet;

use tower_lsp::lsp_types::{
    SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokens, SemanticTokensLegend,
};

use crate::parser::{DeclKind, TokenKind};
use crate::workspace::{DocumentState, Workspace};

pub const TOKEN_TYPES: &[SemanticTokenType] = &[
    SemanticTokenType::NAMESPACE,   // 0
    SemanticTokenType::TYPE,        // 1
    SemanticTokenType::STRUCT,      // 2
    SemanticTokenType::ENUM,        // 3
    SemanticTokenType::ENUM_MEMBER, // 4
    SemanticTokenType::INTERFACE,   // 5 (trait / service)
    SemanticTokenType::FUNCTION,    // 6
    SemanticTokenType::METHOD,      // 7
    SemanticTokenType::PROPERTY,    // 8
    SemanticTokenType::PARAMETER,   // 9
    SemanticTokenType::VARIABLE,    // 10
    SemanticTokenType::KEYWORD,     // 11
    SemanticTokenType::DECORATOR,   // 12 (@attribute)
    SemanticTokenType::STRING,      // 13
    SemanticTokenType::NUMBER,      // 14
    SemanticTokenType::COMMENT,     // 15
    SemanticTokenType::OPERATOR,    // 16
];

pub const TOKEN_MODIFIERS: &[SemanticTokenModifier] = &[
    SemanticTokenModifier::DECLARATION,     // bit 0
    SemanticTokenModifier::DOCUMENTATION,   // bit 1
    SemanticTokenModifier::DEFAULT_LIBRARY, // bit 2
];

pub fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: TOKEN_TYPES.to_vec(),
        token_modifiers: TOKEN_MODIFIERS.to_vec(),
    }
}

pub fn provide_semantic_tokens(workspace: &Workspace, doc: &DocumentState) -> SemanticTokens {
    // Collect known type, enum, trait, function, and parameter names for semantic disambiguation
    let mut struct_names = HashSet::new();
    let mut enum_names = HashSet::new();
    let mut interface_names = HashSet::new();
    let mut fn_names = HashSet::new();
    let mut decl_starts = HashSet::new();

    for d in &doc.parsed.decls {
        decl_starts.insert(d.name_start);
        for field in &d.fields {
            decl_starts.insert(field.name_start);
        }
        for variant in &d.variants {
            decl_starts.insert(variant.name_start);
        }
        for param in &d.params {
            decl_starts.insert(param.name_start);
        }
    }
    for local in &doc.parsed.locals {
        decl_starts.insert(local.name_start);
    }

    for entry in workspace.docs.iter() {
        for d in &entry.value().parsed.decls {
            match d.kind {
                DeclKind::Struct => {
                    struct_names.insert(d.name.clone());
                }
                DeclKind::Enum => {
                    enum_names.insert(d.name.clone());
                }
                DeclKind::Trait | DeclKind::Service => {
                    interface_names.insert(d.name.clone());
                }
                DeclKind::Function | DeclKind::Method => {
                    fn_names.insert(d.name.clone());
                }
                _ => {}
            }
        }
    }

    let mut data = Vec::new();
    let mut prev_line = 0u32;
    let mut prev_start = 0u32;

    let tokens = &doc.parsed.tokens;
    for (i, tok) in tokens.iter().enumerate() {
        let prev_text = i.checked_sub(1).map(|p| tokens[p].text.as_str());
        let next_text = tokens.get(i + 1).map(|t| t.text.as_str());

        let (token_type, mut modifiers) = match tok.kind {
            TokenKind::DocComment => (15u32, 1u32 << 1),
            TokenKind::Comment => (15, 0),
            TokenKind::String => (13, 0),
            TokenKind::Number => (14, 0),
            TokenKind::Bool => (11, 0),
            TokenKind::Keyword => (11, 0),
            TokenKind::TypeBuiltin => (1, 1 << 2),
            TokenKind::Attribute => (12, 0),
            TokenKind::Operator => (16, 0),
            TokenKind::Punct => continue,
            TokenKind::Ident | TokenKind::RawIdent => {
                if tok.text == "std" {
                    (0, 1 << 2)
                } else if matches!(
                    tok.text.as_str(),
                    "Vec" | "Map" | "Set" | "Option" | "Result" | "Box" | "OrderedMap" | "Bytes"
                ) {
                    (1, 1 << 2)
                } else if is_namespace_segment(tokens, i) {
                    (0, 0)
                } else if doc.parsed.find_local_at(&tok.text, tok.start).is_some() {
                    (10, 0)
                } else if is_parameter_at(doc, tok) {
                    (9, 0)
                } else if struct_names.contains(&tok.text) {
                    (2, 0)
                } else if enum_names.contains(&tok.text) {
                    (3, 0)
                } else if interface_names.contains(&tok.text) {
                    (5, 0)
                } else if prev_text == Some(".") {
                    if next_text == Some("(") {
                        (7, 0) // method call
                    } else if tok
                        .text
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_uppercase())
                    {
                        (4, 0) // enum variant or nested type
                    } else {
                        (8, 0) // property / field
                    }
                } else if next_text == Some("(") || fn_names.contains(&tok.text) {
                    (6, 0) // function
                } else if tok
                    .text
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_uppercase())
                {
                    (1, 0)
                } else {
                    (10, 0)
                }
            }
        };

        if decl_starts.contains(&tok.start) {
            modifiers |= 1; // DECLARATION
        }

        // Semantic tokens cannot span lines: emit one segment per line,
        // which keeps block strings and multi-line comments highlighted.
        let mut segment_start = tok.start;
        while segment_start < tok.end {
            let line_end = doc.text[segment_start..tok.end]
                .find('\n')
                .map(|offset| segment_start + offset)
                .unwrap_or(tok.end);
            if line_end > segment_start {
                let start_pos = doc
                    .parsed
                    .line_index
                    .offset_to_position(&doc.text, segment_start);
                let end_pos = doc
                    .parsed
                    .line_index
                    .offset_to_position(&doc.text, line_end);
                let length = end_pos.character.saturating_sub(start_pos.character);
                if length > 0 {
                    let delta_line = start_pos.line - prev_line;
                    let delta_start = if delta_line == 0 {
                        start_pos.character - prev_start
                    } else {
                        start_pos.character
                    };
                    data.push(SemanticToken {
                        delta_line,
                        delta_start,
                        length,
                        token_type,
                        token_modifiers_bitset: modifiers,
                    });
                    prev_line = start_pos.line;
                    prev_start = start_pos.character;
                }
            }
            segment_start = line_end + 1;
        }
    }

    SemanticTokens {
        result_id: None,
        data,
    }
}

fn is_namespace_segment(tokens: &[crate::parser::Token], idx: usize) -> bool {
    // `namespace foo.bar`: both segments are namespaces, not properties.
    let mut i = idx;
    loop {
        if i == 0 {
            return false;
        }
        let prev = tokens[i - 1].text.as_str();
        if prev == "namespace" {
            return true;
        }
        if prev == "." && i >= 2 {
            i -= 2;
            continue;
        }
        return false;
    }
}

fn is_parameter_at(doc: &DocumentState, tok: &crate::parser::Token) -> bool {
    doc.parsed
        .enclosing_fn(tok.start)
        .is_some_and(|decl| decl.params.iter().any(|param| param.name == tok.text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::Url;

    fn decoded(src: &str) -> Vec<(u32, u32, u32, u32)> {
        let ws = Workspace::new();
        let uri = Url::parse("file:///tmp/main.blood").unwrap();
        ws.open_doc(uri.clone(), src.to_string(), 1);
        let doc = ws.get(&uri).unwrap();
        let tokens = provide_semantic_tokens(&ws, &doc);
        let mut line = 0;
        let mut start = 0;
        tokens
            .data
            .iter()
            .map(|token| {
                line += token.delta_line;
                if token.delta_line == 0 {
                    start += token.delta_start;
                } else {
                    start = token.delta_start;
                }
                (line, start, token.length, token.token_type)
            })
            .collect()
    }

    #[test]
    fn parameters_are_scoped_and_block_strings_are_split() {
        let src = "namespace foo.bar\n\npub fn a(value: i64) -> i64 { value }\npub fn b() -> i64 {\n    let value = 1\n    value\n}\npub fn c() -> str { \"\"\"one\ntwo\"\"\" }\n";
        let tokens = decoded(src);
        // foo and bar are namespaces (type 0).
        assert!(tokens.contains(&(0, 10, 3, 0)), "{tokens:?}");
        assert!(tokens.contains(&(0, 14, 3, 0)), "{tokens:?}");
        // Parameter value in a() is type 9; local value in b() is type 10.
        assert!(tokens.iter().any(|t| t.0 == 2 && t.3 == 9), "{tokens:?}");
        assert!(
            !tokens.iter().any(|t| (t.0 == 4 || t.0 == 5) && t.3 == 9),
            "{tokens:?}"
        );
        // Block string contributes a string segment on both lines.
        assert!(tokens.iter().any(|t| t.0 == 7 && t.3 == 13), "{tokens:?}");
        assert!(tokens.iter().any(|t| t.0 == 8 && t.3 == 13), "{tokens:?}");
    }
}
