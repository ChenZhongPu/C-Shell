//! Bind step references to persistent `clang-repl` storage slots.
//!
//! User `#define` macros are expanded in-memory before tree-sitter walks the
//! step body, so macros such as `#define INCREMENT() (++x)` respect local
//! shadowing and struct member namespaces without invoking an external C
//! preprocessor.

use crate::lex;
use std::collections::{HashMap, HashSet};
use tree_sitter::{Node, Parser};

#[derive(Clone, Debug)]
struct UserMacro {
    params: Option<Vec<String>>,
    body: String,
}

fn is_ident_start(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphabetic()
}

fn is_ident_continue(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphanumeric()
}

/// Join backslash-newline continuations into single logical preprocessor lines.
fn logical_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for raw in text.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(prefix) = line.strip_suffix('\\') {
            current.push_str(prefix);
            current.push(' ');
        } else {
            current.push_str(line);
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Replace C comments (`//...` and `/*...*/`) with spaces (ISO C phase 3)
/// while preserving string and character literals unchanged.
fn strip_c_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_chr = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str || in_chr {
            if b == b'\\' && i + 1 < bytes.len() {
                let ch = text[i + 1..].chars().next().expect("char");
                out.push('\\');
                out.push(ch);
                i += 1 + ch.len_utf8();
                continue;
            }
            if (in_str && b == b'"') || (in_chr && b == b'\'') {
                in_str = false;
                in_chr = false;
            }
            let ch = text[i..].chars().next().expect("char");
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    break;
                }
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if b == b'"' {
            in_str = true;
        } else if b == b'\'' {
            in_chr = true;
        }
        let ch = text[i..].chars().next().expect("char");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn parse_user_macros(directives: &[&str]) -> HashMap<String, UserMacro> {
    let mut table = HashMap::new();
    for directive in directives {
        for line in logical_lines(directive) {
            let trimmed = line.trim_start();
            let Some(after_hash) = trimmed.strip_prefix('#') else {
                continue;
            };
            let after_hash = after_hash.trim_start();
            if let Some(rest) = after_hash.strip_prefix("undef") {
                if rest
                    .as_bytes()
                    .first()
                    .is_some_and(|b| !b.is_ascii_whitespace())
                {
                    continue;
                }
                let name = rest
                    .trim_start()
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or("");
                if !name.is_empty() {
                    table.remove(name);
                }
                continue;
            }
            let Some(rest) = after_hash.strip_prefix("define") else {
                continue;
            };
            if rest
                .as_bytes()
                .first()
                .is_some_and(|b| !b.is_ascii_whitespace())
            {
                continue;
            }
            let rest = rest.trim_start();
            let bytes = rest.as_bytes();
            if !bytes.first().copied().is_some_and(is_ident_start) {
                continue;
            }
            let name_end = bytes
                .iter()
                .position(|&b| !is_ident_continue(b))
                .unwrap_or(bytes.len());
            let name = &rest[..name_end];
            let tail = &rest[name_end..];
            // Function-like macros require `(` immediately after the name
            // with no intervening whitespace.
            let (params, raw_body) = if let Some(after_open) = tail.strip_prefix('(') {
                let Some(close) = after_open.find(')') else {
                    continue;
                };
                let raw_params = after_open[..close].trim();
                let mut params = Vec::new();
                let mut supported = true;
                if !raw_params.is_empty() {
                    for part in raw_params.split(',') {
                        let p = part.trim();
                        if p.is_empty()
                            || p == "..."
                            || !p.as_bytes().first().copied().is_some_and(is_ident_start)
                            || !p.bytes().all(is_ident_continue)
                        {
                            supported = false;
                            break;
                        }
                        params.push(p.to_string());
                    }
                }
                if !supported {
                    table.remove(name);
                    continue;
                }
                (Some(params), after_open[close + 1..].trim())
            } else if tail.is_empty() || tail.as_bytes()[0].is_ascii_whitespace() {
                (None, tail.trim())
            } else {
                continue;
            };
            let body = strip_c_comments(raw_body).trim().to_string();
            // Leave stringification (`#`) and token-pasting (`##`) to
            // clang-repl's real preprocessor rather than approximating them.
            if has_code_hash(&body) {
                table.remove(name);
                continue;
            }
            table.insert(name.to_string(), UserMacro { params, body });
        }
    }
    table
}

fn has_code_hash(text: &str) -> bool {
    let scan = lex::scan(text);
    text.bytes()
        .enumerate()
        .any(|(i, b)| scan.code[i] && b == b'#')
}

fn substitute_params(body: &str, params: &[String], args: &[String]) -> String {
    if params.is_empty() {
        return body.to_string();
    }
    let map: HashMap<&str, &str> = params
        .iter()
        .zip(args.iter())
        .map(|(p, a)| (p.as_str(), a.as_str()))
        .collect();
    let scan = lex::scan(body);
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if scan.code[i] && is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && scan.code[i] && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let ident = &body[start..i];
            if let Some(arg) = map.get(ident) {
                out.push_str(arg);
            } else {
                out.push_str(ident);
            }
        } else {
            let ch = body[i..].chars().next().expect("char");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Parse balanced macro call arguments starting at the `(` at `open_paren`.
/// Returns `(args, byte_after_close_paren)` when well-formed.
fn parse_call_args(source: &str, code: &[bool], open_paren: usize) -> Option<(Vec<String>, usize)> {
    let bytes = source.as_bytes();
    if bytes.get(open_paren) != Some(&b'(') {
        return None;
    }
    let mut args = Vec::new();
    let mut arg_start = open_paren + 1;
    let mut depth = 1usize;
    let mut i = open_paren + 1;
    while i < bytes.len() {
        if !code[i] {
            i += 1;
            continue;
        }
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    let tail = source[arg_start..i].trim();
                    if !(args.is_empty() && tail.is_empty()) {
                        args.push(tail.to_string());
                    }
                    return Some((args, i + 1));
                }
            }
            b',' if depth == 1 => {
                args.push(source[arg_start..i].trim().to_string());
                arg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn expand_with_table(
    source: &str,
    table: &HashMap<String, UserMacro>,
    active: &mut HashSet<String>,
    depth: usize,
) -> String {
    const MAX_EXPANSION_DEPTH: usize = 32;
    if table.is_empty() || depth >= MAX_EXPANSION_DEPTH {
        return source.to_string();
    }
    let scan = lex::scan(source);
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if scan.code[i] && is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && scan.code[i] && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let ident = &source[start..i];
            if !active.contains(ident)
                && let Some(mac) = table.get(ident)
            {
                match &mac.params {
                    None => {
                        active.insert(ident.to_string());
                        let expanded = expand_with_table(&mac.body, table, active, depth + 1);
                        active.remove(ident);
                        out.push_str(&expanded);
                        continue;
                    }
                    Some(params) => {
                        let mut next = i;
                        while next < bytes.len()
                            && (!scan.code[next] || bytes[next].is_ascii_whitespace())
                        {
                            next += 1;
                        }
                        if next < bytes.len()
                            && scan.code[next]
                            && bytes[next] == b'('
                            && let Some((args, after_close)) =
                                parse_call_args(source, &scan.code, next)
                            && args.len() == params.len()
                        {
                            let expanded_args: Vec<String> = args
                                .iter()
                                .map(|arg| expand_with_table(arg, table, active, depth + 1))
                                .collect();
                            let substituted = substitute_params(&mac.body, params, &expanded_args);
                            active.insert(ident.to_string());
                            let expanded =
                                expand_with_table(&substituted, table, active, depth + 1);
                            active.remove(ident);
                            out.push_str(&expanded);
                            i = after_close;
                            continue;
                        }
                    }
                }
            }
            out.push_str(ident);
        } else {
            let ch = source[i..].chars().next().expect("char");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Returns `true` when any currently active user `#define` uses `#`, `##`, or
/// variadic parameters that `expand_user_macros` leaves to `clang-repl`.
pub(super) fn has_opaque_user_macros(directives: &[&str]) -> bool {
    let mut opaque = HashSet::new();
    for directive in directives {
        for line in logical_lines(directive) {
            let trimmed = line.trim_start();
            let Some(after_hash) = trimmed.strip_prefix('#') else {
                continue;
            };
            let after_hash = after_hash.trim_start();
            if let Some(rest) = after_hash.strip_prefix("undef") {
                if rest
                    .as_bytes()
                    .first()
                    .is_some_and(|b| !b.is_ascii_whitespace())
                {
                    continue;
                }
                let name = rest
                    .trim_start()
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or("");
                if !name.is_empty() {
                    opaque.remove(name);
                }
                continue;
            }
            let Some(rest) = after_hash.strip_prefix("define") else {
                continue;
            };
            if rest
                .as_bytes()
                .first()
                .is_some_and(|b| !b.is_ascii_whitespace())
            {
                continue;
            }
            let rest = rest.trim_start();
            let bytes = rest.as_bytes();
            if !bytes.first().copied().is_some_and(is_ident_start) {
                continue;
            }
            let name_end = bytes
                .iter()
                .position(|&b| !is_ident_continue(b))
                .unwrap_or(bytes.len());
            let name = &rest[..name_end];
            let tail = &rest[name_end..];
            let is_opaque = if let Some(after_open) = tail.strip_prefix('(') {
                match after_open.find(')') {
                    None => true,
                    Some(close) => {
                        after_open[..close].contains("...")
                            || has_code_hash(&strip_c_comments(&after_open[close + 1..]))
                    }
                }
            } else {
                has_code_hash(&strip_c_comments(tail))
            };
            if is_opaque {
                opaque.insert(name.to_string());
            } else {
                opaque.remove(name);
            }
        }
    }
    !opaque.is_empty()
}

/// Expand user-defined `#define` / `#undef` macros across `source`, leaving
/// comments, literals, and unknown macros untouched.
pub(super) fn expand_user_macros(source: &str, directives: &[&str]) -> String {
    if directives.is_empty() {
        return source.to_string();
    }
    let table = parse_user_macros(directives);
    if table.is_empty() {
        return source.to_string();
    }
    let mut active = HashSet::new();
    expand_with_table(source, &table, &mut active, 0)
}

pub(super) fn rewrite(source: &str, fn_name: &str, bindings: &[(String, String)]) -> String {
    if bindings.is_empty() {
        return source.to_string();
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_c::LANGUAGE.into())
        .expect("C grammar");
    let tree = parser.parse(source, None).expect("C syntax tree");
    let mut cursor = tree.root_node().walk();
    let entry = tree.root_node().named_children(&mut cursor).find(|node| {
        node.kind() == "function_definition"
            && node
                .child_by_field_name("declarator")
                .and_then(declared_name)
                .is_some_and(|id| &source[id.byte_range()] == fn_name)
    });
    let Some(body) = entry.and_then(|node| node.child_by_field_name("body")) else {
        return source.to_string();
    };
    let mut resolver = Resolver {
        source,
        bindings: bindings
            .iter()
            .map(|(p, n)| (p.as_str(), n.as_str()))
            .collect(),
        scopes: vec![HashMap::new()],
        edits: Vec::new(),
    };
    resolver.visit(body);
    let mut result = source.to_string();
    for (start, end, text) in resolver.edits.into_iter().rev() {
        result.replace_range(start..end, &text);
    }
    result
}

fn declared_name(mut node: Node<'_>) -> Option<Node<'_>> {
    loop {
        if matches!(node.kind(), "identifier" | "type_identifier") {
            return Some(node);
        }
        node = node
            .child_by_field_name("declarator")
            .or_else(|| node.named_child(0))?;
    }
}

struct Resolver<'a> {
    source: &'a str,
    bindings: HashMap<&'a str, &'a str>,
    /// None means a local declaration hides a persistent name.
    scopes: Vec<HashMap<String, Option<String>>>,
    edits: Vec<(usize, usize, String)>,
}

impl Resolver<'_> {
    fn bind(&mut self, name: Node<'_>) {
        let name = &self.source[name.byte_range()];
        let scope = self.scopes.last_mut().expect("scope");
        scope.insert(name.to_string(), None);
        if let Some(original) = self.bindings.get(name) {
            scope.insert((*original).to_string(), Some(format!("(*{name})")));
        }
    }

    fn children(&mut self, node: Node<'_>) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit(child);
        }
    }

    fn declarator(&mut self, node: Node<'_>, name: Option<Node<'_>>) {
        if Some(node) == name {
            return;
        }
        if node.kind() == "parameter_list" {
            self.scopes.push(HashMap::new());
            self.children(node);
            self.scopes.pop();
            return;
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if Some(child) == name
                || child.child_by_field_name("declarator").is_some()
                || matches!(child.kind(), "parameter_list" | "parenthesized_declarator")
            {
                self.declarator(child, name);
            } else {
                self.visit(child);
            }
        }
    }

    fn declaration(&mut self, node: Node<'_>) {
        let mut cursor = node.walk();
        for (index, child) in node.children(&mut cursor).enumerate() {
            if node.field_name_for_child(index as u32) != Some("declarator") {
                if child.is_named() {
                    self.visit(child);
                }
                continue;
            }
            let decl = if child.kind() == "init_declarator" {
                child.child_by_field_name("declarator").unwrap_or(child)
            } else {
                child
            };
            let name = declared_name(decl);
            // An object's scope begins after its declarator, before its init.
            self.declarator(decl, name);
            if let Some(name) = name {
                self.bind(name);
            }
            if let Some(value) = child.child_by_field_name("value") {
                self.visit(value);
            }
        }
    }

    fn visit(&mut self, node: Node<'_>) {
        match node.kind() {
            "compound_statement" | "for_statement" => {
                self.scopes.push(HashMap::new());
                self.children(node);
                self.scopes.pop();
            }
            "declaration" | "type_definition" | "parameter_declaration" => self.declaration(node),
            "enumerator" => {
                if let Some(name) = node.child_by_field_name("name") {
                    self.bind(name);
                }
                if let Some(value) = node.child_by_field_name("value") {
                    self.visit(value);
                }
            }
            "identifier" => {
                let name = &self.source[node.byte_range()];
                if let Some(Some(replacement)) =
                    self.scopes.iter().rev().find_map(|scope| scope.get(name))
                {
                    self.edits
                        .push((node.start_byte(), node.end_byte(), replacement.clone()));
                }
            }
            // Members and labels have separate C namespaces.
            "field_identifier" | "statement_identifier" | "type_identifier" => {}
            _ => self.children(node),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_storage_and_preserves_member_and_local_names() {
        let source = "void cs_step_0(void) { int (*cs_p0) = cs_slot[0]; x++; p.x++; { int x = 9; x++; } x++; }";
        assert_eq!(
            rewrite(source, "cs_step_0", &[("cs_p0".into(), "x".into())]),
            "void cs_step_0(void) { int (*cs_p0) = cs_slot[0]; (*cs_p0)++; p.x++; { int x = 9; x++; } (*cs_p0)++; }"
        );
    }

    #[test]
    fn binds_inferred_array_storage() {
        let src = "void cs_step_0(void) { int (*cs_p0)[sizeof((int[]){1, 2}) / sizeof(((int[]){1, 2})[0])]; cs_p0 = cs_slot[0]; int *p = &a[1]; }";
        let got = rewrite(src, "cs_step_0", &[("cs_p0".into(), "a".into())]);
        assert!(got.contains("&(*cs_p0)[1]"), "{got}");
    }

    #[test]
    fn expands_user_macros_while_respecting_literals_and_local_shadowing() {
        let directives = [
            "#define MEMBER(v) ((v).x)",
            "#define INCREMENT() (++x)",
            "#define SELF SELF + 1",
        ];
        let expanded = expand_user_macros(
            "MEMBER(p); INCREMENT(); { int x = 9; INCREMENT(); } \"INCREMENT()\"; SELF;",
            &directives,
        );
        assert_eq!(
            expanded,
            "((p).x); (++x); { int x = 9; (++x); } \"INCREMENT()\"; SELF + 1;"
        );
        let src = format!(
            "void cs_step_0(void) {{ struct P (*cs_p0) = cs_slot[0]; int (*cs_p1) = cs_slot[1]; {expanded} }}"
        );
        let bound = rewrite(
            &src,
            "cs_step_0",
            &[("cs_p0".into(), "p".into()), ("cs_p1".into(), "x".into())],
        );
        assert!(bound.contains("(((*cs_p0)).x);"), "{bound}");
        assert!(bound.contains("(++(*cs_p1));"), "{bound}");
        assert!(bound.contains("{ int x = 9; (++x); }"), "{bound}");
    }

    #[test]
    fn detects_opaque_user_macros_conservatively() {
        assert!(!has_opaque_user_macros(&[
            "#define INCREMENT() (++x)",
            "#define STR \"#not_a_hash\"",
        ]));
        assert!(has_opaque_user_macros(&["#define JOIN(a, b) a ## b"]));
        assert!(has_opaque_user_macros(&["#define STRINGIFY(x) #x"]));
        assert!(has_opaque_user_macros(&[
            "#define LOG(fmt, ...) printf(fmt, __VA_ARGS__)"
        ]));
        assert!(!has_opaque_user_macros(&[
            "#define JOIN(a, b) a ## b",
            "#undef JOIN",
        ]));
        assert!(!has_opaque_user_macros(&[
            "#define JOIN(a, b) a ## b",
            "#define JOIN(a, b) ((a) + (b))",
        ]));
    }

    #[test]
    fn strips_comments_from_macro_bodies_without_touching_string_literals() {
        let directives = [
            "#define ANSWER 42 // trailing line comment",
            "#define SUM 10 /* block */ + 2",
            "#define LABEL \"a // b /* c */\"",
        ];
        assert_eq!(expand_user_macros("ANSWER + 1", &directives), "42 + 1");
        assert_eq!(expand_user_macros("SUM * 2", &directives), "10   + 2 * 2");
        assert_eq!(
            expand_user_macros("puts(LABEL);", &directives),
            "puts(\"a // b /* c */\");"
        );
    }
}
