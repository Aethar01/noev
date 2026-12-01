//! Extended LSP features: completions, signature help, references, rename, code actions,
//! inlay hints, semantic tokens, workspace symbols, and formatting.

use std::collections::{HashMap, HashSet};

use lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CompletionItem, CompletionItemKind, InlayHint,
    InlayHintKind, InlayHintLabel, Location, ParameterInformation, ParameterLabel, Position, Range,
    SemanticToken, SemanticTokenType, SemanticTokens, SemanticTokensResult, SignatureHelp,
    SignatureInformation, SymbolInformation, TextEdit, Uri, WorkspaceEdit,
};
use noev_sema::check::{Adjust, Callee};
use noev_sema::{Ty, TyKind};
use noev_syntax::ast::{ExprId, ExprKind, ExternKind, ItemKind, PatKind, StmtKind, TestKind};
use noev_syntax::{Span, TokenKind};

use super::Document;

/// Legend of semantic token types advertised in `ServerCapabilities`.
pub const SEMANTIC_TOKEN_TYPES: &[SemanticTokenType] = &[
    SemanticTokenType::KEYWORD,   // 0
    SemanticTokenType::TYPE,      // 1
    SemanticTokenType::FUNCTION,  // 2
    SemanticTokenType::VARIABLE,  // 3
    SemanticTokenType::NUMBER,    // 4
    SemanticTokenType::STRING,    // 5
    SemanticTokenType::OPERATOR,  // 6
    SemanticTokenType::MACRO,     // 7 (kets/bras)
    SemanticTokenType::PARAMETER, // 8
    SemanticTokenType::PROPERTY,  // 9
];

impl Document {
    /// Document formatting via `noev::fmt::format_source`.
    pub(super) fn format_edits(&self) -> Option<Vec<TextEdit>> {
        let formatted = noev::fmt::format_source(&self.text).ok()?;
        if formatted == self.text {
            return Some(Vec::new());
        }
        let end = self.position(self.base + self.text.len() as u32);
        Some(vec![TextEdit {
            range: Range::new(Position::new(0, 0), end),
            new_text: formatted,
        }])
    }

    /// Context-aware completions (member `.`, path `::`, or in-scope items/locals/keywords).
    pub(super) fn completions(&self, offset: u32) -> Vec<CompletionItem> {
        let mut local = offset.saturating_sub(self.base).min(self.text.len() as u32) as usize;
        while local > 0 && !self.text.is_char_boundary(local) {
            local -= 1;
        }
        let before = &self.text[..local];
        // Strip partial identifier currently being typed (UTF-8 safe).
        let prefix_start = before
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let prefix = &before[prefix_start..];
        let head = before[..prefix_start].trim_end();

        let mut items = Vec::new();
        let mut seen = HashSet::new();
        let mut push = |label: &str, kind: CompletionItemKind, detail: Option<String>| {
            if !prefix.is_empty()
                && !label
                    .to_ascii_lowercase()
                    .starts_with(&prefix.to_ascii_lowercase())
            {
                return;
            }
            if seen.insert(label.to_string()) {
                items.push(CompletionItem {
                    label: label.to_string(),
                    kind: Some(kind),
                    detail,
                    ..CompletionItem::default()
                });
            }
        };

        if let Some(dot_head) = head.strip_suffix('.') {
            // Member completion: inspect receiver expression ending right before `.`
            let recv_offset = self.base + dot_head.len().saturating_sub(1) as u32;
            let recv_ty = self
                .expr_at(recv_offset)
                .map(|e| self.typed.types.deref(self.typed.ty(e)));
            if let Some(ty) = recv_ty {
                self.member_completions(ty, &mut push);
            } else {
                // Fallback common methods if expression didn't typecheck yet.
                for g in [
                    "h",
                    "x",
                    "y",
                    "z",
                    "s",
                    "t",
                    "rx",
                    "ry",
                    "rz",
                    "p",
                    "measure",
                    "measure_reset",
                    "discard",
                ] {
                    push(g, CompletionItemKind::METHOD, Some("Qubit gate/op".into()));
                }
            }
            return items;
        }

        if let Some(path_head) = head.strip_suffix("::") {
            if path_head.ends_with("std") {
                for m in [
                    "quantum",
                    "testing",
                    "collections",
                    "iter",
                    "convert",
                    "ops",
                    "cmp",
                    "io",
                    "env",
                    "fs",
                    "net",
                    "state",
                    "debug",
                    "fourier",
                    "observables",
                    "backend",
                ] {
                    push(m, CompletionItemKind::MODULE, Some(format!("std::{m}")));
                }
                return items;
            }
            if path_head.ends_with("std::testing") {
                for (name, sig) in [
                    ("assert_approx", "fn(Float, Float, Float)"),
                    ("assert_complex_approx", "fn(Complex, Complex, Float)"),
                    ("assert_state_close", "fn<const N: Int>([Complex; N], [Complex; N], Float)"),
                    ("assert_unitary_close", "fn<const N: Int>([[Complex; N]; N], [[Complex; N]; N], Float)"),
                ] {
                    push(name, CompletionItemKind::FUNCTION, Some(sig.into()));
                }
                return items;
            }
            if path_head.ends_with("std::quantum") {
                for (name, kind) in [
                    ("Oracle", CompletionItemKind::INTERFACE),
                    ("Ansatz", CompletionItemKind::INTERFACE),
                    ("Hamiltonian", CompletionItemKind::INTERFACE),
                    ("QInt", CompletionItemKind::STRUCT),
                    ("prepare_ansatz", CompletionItemKind::FUNCTION),
                    ("vqe_energy", CompletionItemKind::FUNCTION),
                    ("uniform", CompletionItemKind::FUNCTION),
                    ("qft", CompletionItemKind::FUNCTION),
                    ("iqft", CompletionItemKind::FUNCTION),
                    ("phase_oracle", CompletionItemKind::FUNCTION),
                    ("grover_diffuse", CompletionItemKind::FUNCTION),
                    ("grover_search", CompletionItemKind::FUNCTION),
                ] {
                    push(name, kind, Some("std::quantum".into()));
                }
                return items;
            }
            if path_head.ends_with("Float") {
                for c in ["PI", "TAU", "E"] {
                    push(c, CompletionItemKind::CONSTANT, Some("Float".into()));
                }
                return items;
            }
            // Enum variants or struct associated functions matching the trailing segment.
            let seg = path_head
                .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .next()
                .unwrap_or("");
            for (idx, s) in self.typed.types.structs.iter().enumerate() {
                if self.ast.name(s.name) == seg {
                    if let Some(variants) = &s.variants {
                        for v in variants {
                            push(self.ast.name(v.name), CompletionItemKind::ENUM_MEMBER, None);
                        }
                    }
                    let sid = noev_sema::ty::StructId::from_index(idx);
                    for (f_idx, finfo) in self.typed.fns.iter().enumerate() {
                        if finfo.owner == Some(sid) && finfo.sig.receiver.is_none() {
                            let f_id = noev_syntax::ast::FnId::from_index(f_idx);
                            let name = self.ast.name(self.ast.function(f_id).name);
                            push(
                                name,
                                CompletionItemKind::FUNCTION,
                                Some(self.signature(f_id)),
                            );
                        }
                    }
                }
            }
            return items;
        }

        // General scope completions: items, locals, prelude types, keywords.
        for item in self.ast.all_items() {
            match item.kind {
                ItemKind::Fn(f) => {
                    let decl = self.ast.function(f);
                    if decl.test == TestKind::None {
                        push(
                            self.ast.name(decl.name),
                            CompletionItemKind::FUNCTION,
                            Some(self.signature(f)),
                        );
                    }
                }
                ItemKind::Struct { name, .. } => {
                    push(self.ast.name(name), CompletionItemKind::STRUCT, None);
                }
                ItemKind::Enum { name, .. } => {
                    push(self.ast.name(name), CompletionItemKind::ENUM, None);
                }
                ItemKind::Trait { name, .. } => {
                    push(self.ast.name(name), CompletionItemKind::INTERFACE, None);
                }
                ItemKind::Const { name, .. } => {
                    push(self.ast.name(name), CompletionItemKind::CONSTANT, None);
                }
                ItemKind::Type { name, .. } => {
                    push(
                        self.ast.name(name),
                        CompletionItemKind::TYPE_PARAMETER,
                        None,
                    );
                }
                _ => {}
            }
        }
        // Locals defined in the current file.
        for local_info in &self.typed.locals {
            if self.in_file(local_info.span) {
                let name = self.ast.name(local_info.name);
                if name != "_" && name != "self" {
                    push(
                        name,
                        CompletionItemKind::VARIABLE,
                        Some(self.show(local_info.ty)),
                    );
                }
            }
        }
        // Built-in prelude types & functions.
        for ty in [
            "Int",
            "Float",
            "Bool",
            "Bit",
            "String",
            "Qubit",
            "Observable",
            "Distribution",
            "Vec",
            "Option",
            "Result",
            "Complex",
            "f32",
            "f64",
            "c32",
            "c64",
            "i8",
            "i16",
            "i32",
            "i64",
            "u8",
            "u16",
            "u32",
            "u64",
        ] {
            push(
                ty,
                CompletionItemKind::TYPE_PARAMETER,
                Some("prelude".into()),
            );
        }
        for f in [
            "print",
            "eprint",
            "discard",
            "measure",
            "measure_reset",
            "split",
            "concat",
            "Some",
            "None",
            "Ok",
            "Err",
            "X",
            "Y",
            "Z",
            "I",
        ] {
            push(f, CompletionItemKind::FUNCTION, Some("prelude".into()));
        }
        for kw in [
            "fn", "rev", "circuit", "let", "mut", "ref", "mv", "if", "else", "for", "in", "while",
            "loop", "break", "continue", "match", "return", "struct", "enum", "trait", "impl",
            "type", "const", "use", "pub", "ctrl", "adj", "with", "do", "sample", "assert",
            "unsafe", "test", "true", "false", "and", "or", "not",
        ] {
            push(kw, CompletionItemKind::KEYWORD, None);
        }
        items
    }

    fn member_completions(
        &self,
        ty: Ty,
        push: &mut impl FnMut(&str, CompletionItemKind, Option<String>),
    ) {
        match self.typed.types.kind(ty).clone() {
            TyKind::Qubit => {
                for (name, sig) in [
                    ("h", "fn h(mut self) -> mut Qubit"),
                    ("x", "fn x(mut self) -> mut Qubit"),
                    ("y", "fn y(mut self) -> mut Qubit"),
                    ("z", "fn z(mut self) -> mut Qubit"),
                    ("s", "fn s(mut self) -> mut Qubit"),
                    ("t", "fn t(mut self) -> mut Qubit"),
                    ("rx", "fn rx(mut self, theta: Float) -> mut Qubit"),
                    ("ry", "fn ry(mut self, theta: Float) -> mut Qubit"),
                    ("rz", "fn rz(mut self, theta: Float) -> mut Qubit"),
                    ("p", "fn p(mut self, theta: Float) -> mut Qubit"),
                    (
                        "u",
                        "fn u(mut self, theta: Float, phi: Float, lam: Float) -> mut Qubit",
                    ),
                    ("measure", "fn measure(mv self) -> Bit"),
                    ("measure_reset", "fn measure_reset(mut self) -> Bit"),
                    ("reset", "fn reset(mut self) -> mut Qubit"),
                    ("discard", "fn discard(mv self)"),
                ] {
                    push(name, CompletionItemKind::METHOD, Some(sig.into()));
                }
            }
            TyKind::Array(elem, _) | TyKind::SizedArray(elem, _) => {
                if elem == Ty::QUBIT {
                    push(
                        "measure",
                        CompletionItemKind::METHOD,
                        Some("fn measure(mv self) -> [Bit; N]".into()),
                    );
                    push(
                        "measure_reset",
                        CompletionItemKind::METHOD,
                        Some("fn measure_reset(mut self) -> [Bit; N]".into()),
                    );
                }
                push(
                    "split",
                    CompletionItemKind::METHOD,
                    Some("fn split<const K: Int>(mv self) -> ([T; K], [T; N - K])".into()),
                );
                push(
                    "concat",
                    CompletionItemKind::METHOD,
                    Some("fn concat(mv self, other: [T; M]) -> [T; N + M]".into()),
                );
            }
            TyKind::Distribution(_) => {
                for (name, sig) in [
                    ("shots", "fn shots(ref self) -> Int"),
                    ("len", "fn len(ref self) -> Int"),
                    ("count", "fn count(ref self, value: T) -> Int"),
                    ("probability", "fn probability(ref self, value: T) -> Float"),
                    ("most_likely", "fn most_likely(ref self) -> T"),
                    ("outcomes", "fn outcomes(ref self) -> Vec<(T, Int)>"),
                    (
                        "combine",
                        "fn combine(ref self, other: Distribution<T>) -> Distribution<T>",
                    ),
                ] {
                    push(name, CompletionItemKind::METHOD, Some(sig.into()));
                }
            }
            TyKind::String => {
                for name in [
                    "len",
                    "is_empty",
                    "contains",
                    "starts_with",
                    "ends_with",
                    "find",
                    "trim",
                    "replace",
                    "substring",
                    "to_uppercase",
                    "to_lowercase",
                    "repeat",
                    "split",
                    "lines",
                    "chars",
                    "as_bytes",
                    "parse_int",
                    "parse_float",
                ] {
                    push(
                        name,
                        CompletionItemKind::METHOD,
                        Some("String method".into()),
                    );
                }
            }
            TyKind::Vec(_) => {
                for name in [
                    "len", "is_empty", "get", "push", "pop", "set", "clear", "extend", "clone",
                ] {
                    push(name, CompletionItemKind::METHOD, Some("Vec method".into()));
                }
            }
            TyKind::Struct(sid) => {
                let s = &self.typed.types.structs[sid.index()];
                let template = s.template.unwrap_or(sid);
                for &(fname, fty) in &s.fields {
                    push(
                        self.ast.name(fname),
                        CompletionItemKind::FIELD,
                        Some(self.show(fty)),
                    );
                }
                for (f_idx, finfo) in self.typed.fns.iter().enumerate() {
                    if (finfo.owner == Some(sid) || finfo.owner == Some(template))
                        && finfo.sig.receiver.is_some()
                    {
                        let f_id = noev_syntax::ast::FnId::from_index(f_idx);
                        let name = self.ast.name(self.ast.function(f_id).name);
                        push(name, CompletionItemKind::METHOD, Some(self.signature(f_id)));
                    }
                }
            }
            _ => {}
        }
    }

    /// Signature help when the cursor is inside a function or method call's argument list.
    pub(super) fn signature_help(&self, offset: u32) -> Option<SignatureHelp> {
        let ast = self.ast();
        // Find the innermost call/method-call whose span covers `offset`.
        let (call_id, args_list) = ast
            .all_exprs()
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                if !(e.span.start <= offset && offset <= e.span.end) {
                    return None;
                }
                match e.kind {
                    ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => {
                        Some((ExprId::from_index(i), args, e.span.end - e.span.start))
                    }
                    _ => None,
                }
            })
            .min_by_key(|&(_, _, len)| len)
            .map(|(id, args, _)| (id, args))?;

        let Callee::Fn(fn_id) = self.typed.callees.get(call_id.index()).copied().flatten()? else {
            return None;
        };
        let label = self.signature(fn_id);
        let decl = ast.function(fn_id);
        let params: Vec<ParameterInformation> = ast
            .list(decl.params)
            .iter()
            .map(|p| {
                let pname = ast.name(p.name);
                let pty = self.span_text(ast.ty(p.ty).span);
                ParameterInformation {
                    label: ParameterLabel::Simple(format!("{pname}: {pty}")),
                    documentation: None,
                }
            })
            .collect();

        // Active parameter index = number of arguments ending before `offset`.
        let active = ast
            .list(args_list)
            .iter()
            .filter(|&&a| ast.expr(a).span.end < offset)
            .count() as u32;

        Some(SignatureHelp {
            signatures: vec![SignatureInformation {
                label,
                documentation: None,
                parameters: Some(params),
                active_parameter: Some(active),
            }],
            active_signature: Some(0),
            active_parameter: Some(active),
        })
    }

    /// Resolves the canonical declaration identifier span for the symbol at `offset`.
    pub(super) fn target_decl_span(&self, offset: u32) -> Option<Span> {
        let raw = self
            .definition(offset)
            .or_else(|| self.decl_span_at(offset))?;
        self.normalize_ident_span(raw)
    }

    /// Shrinks a field/variant declaration span (e.g. `angle: Float` or `Some(T)`) to its
    /// leading identifier token so references and renames never overwrite types or payloads.
    fn normalize_ident_span(&self, span: Span) -> Option<Span> {
        if span == Span::default() {
            return None;
        }
        let text = self.span_text(span);
        let ident_len = text
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        if ident_len == 0 {
            return None;
        }
        Some(Span::new(span.start, span.start + ident_len as u32))
    }

    /// Finds every occurrence in this document of the symbol declared at `target_span`.
    pub(super) fn references_to(
        &self,
        target_span: Span,
        target_name: &str,
        include_decl: bool,
        uri: &Uri,
    ) -> Vec<Location> {
        let mut spans: Vec<Span> = Vec::new();
        if include_decl && target_span != Span::default() && self.in_file(target_span) {
            spans.push(target_span);
        }
        // Walk every identifier token in this document whose name matches `target_name`
        // and whose resolved declaration normalizes to `target_span`.
        for tok in &self.tokens {
            if tok.kind != TokenKind::Ident {
                continue;
            }
            if self.span_text(tok.span) != target_name {
                continue;
            }
            if tok.span == target_span {
                if include_decl {
                    spans.push(tok.span);
                }
                continue;
            }
            if self
                .definition(tok.span.start)
                .and_then(|s| self.normalize_ident_span(s))
                == Some(target_span)
            {
                spans.push(tok.span);
            }
        }
        spans.sort_by_key(|s| (s.start, s.end));
        spans.dedup();
        spans
            .into_iter()
            .filter_map(|s| self.location(s, uri))
            .collect()
    }

    /// Finds every occurrence of the symbol at `offset` (definition + uses) in this document.
    pub(super) fn references(&self, offset: u32, include_decl: bool, uri: &Uri) -> Vec<Location> {
        let Some(target_span) = self.target_decl_span(offset) else {
            return Vec::new();
        };
        let target_name = self.span_text(target_span).to_string();
        let mut locs = self.references_to(target_span, &target_name, include_decl, uri);
        if include_decl
            && !self.in_file(target_span)
            && let Some(loc) = self.location(target_span, uri)
        {
            locs.push(loc);
        }
        locs
    }

    fn decl_span_at(&self, offset: u32) -> Option<Span> {
        let contains = |s: Span| s != Span::default() && s.start <= offset && offset < s.end;
        for local in &self.typed.locals {
            if contains(local.span) {
                return Some(local.span);
            }
        }
        for decl in self.ast.all_fns() {
            if contains(decl.name_span) {
                return Some(decl.name_span);
            }
        }
        for item in self.ast.all_items() {
            match item.kind {
                ItemKind::Struct {
                    name_span, fields, ..
                } => {
                    if contains(name_span) {
                        return Some(name_span);
                    }
                    for f in self.ast.list(fields) {
                        let id_span = self.normalize_ident_span(f.span).unwrap_or(f.span);
                        if contains(id_span) {
                            return Some(id_span);
                        }
                    }
                }
                ItemKind::Enum {
                    name_span,
                    variants,
                    ..
                } => {
                    if contains(name_span) {
                        return Some(name_span);
                    }
                    for v in self.ast.list(variants) {
                        let id_span = self.normalize_ident_span(v.span).unwrap_or(v.span);
                        if contains(id_span) {
                            return Some(id_span);
                        }
                    }
                }
                ItemKind::Trait { name_span, .. }
                | ItemKind::Type { name_span, .. }
                | ItemKind::Const { name_span, .. }
                    if contains(name_span) =>
                {
                    return Some(name_span);
                }
                _ => {}
            }
        }
        None
    }

    /// Quick-fix code actions for diagnostics intersecting `range`.
    #[allow(clippy::mutable_key_type)]
    pub(super) fn code_actions(&self, range: Range, uri: &Uri) -> Vec<CodeActionOrCommand> {
        let mut actions = Vec::new();
        for d in &self.found {
            let dr = self.range(d.span);
            let overlaps = dr.end.line >= range.start.line && dr.start.line <= range.end.line;
            if !overlaps {
                continue;
            }
            // Structured compiler suggestions take priority over heuristic fallbacks.
            if !d.suggestions.is_empty() {
                for s in &d.suggestions {
                    let edits: Vec<TextEdit> = s
                        .edits
                        .iter()
                        .filter(|e| self.in_file(e.span))
                        .map(|e| TextEdit {
                            range: self.range(e.span),
                            new_text: e.replacement.clone(),
                        })
                        .collect();
                    if edits.is_empty() {
                        continue;
                    }
                    let mut changes = HashMap::new();
                    changes.insert(uri.clone(), edits);
                    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                        title: s.message.clone(),
                        kind: Some(CodeActionKind::QUICKFIX),
                        is_preferred: Some(
                            s.applicability == noev_syntax::Applicability::MachineApplicable,
                        ),
                        edit: Some(WorkspaceEdit {
                            changes: Some(changes),
                            ..WorkspaceEdit::default()
                        }),
                        ..CodeAction::default()
                    }));
                }
                continue;
            }
            match d.code {
                Some("N001") => {
                    let insert_pos = dr.start;
                    let mut changes = HashMap::new();
                    changes.insert(
                        uri.clone(),
                        vec![TextEdit {
                            range: Range::new(insert_pos, insert_pos),
                            new_text: "mv ".to_string(),
                        }],
                    );
                    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                        title: "Insert `mv`".to_string(),
                        kind: Some(CodeActionKind::QUICKFIX),
                        edit: Some(WorkspaceEdit {
                            changes: Some(changes),
                            ..WorkspaceEdit::default()
                        }),
                        ..CodeAction::default()
                    }));
                }
                Some("N003") => {
                    // Extract variable name from message (typically `` `q` ... ``).
                    if let Some(name) = extract_backtick_name(&d.message)
                        && is_valid_ident(name)
                    {
                        let line = dr.start.line;
                        let line_start = Position::new(line, 0);
                        let indent: String = self
                            .lines
                            .get(line as usize)
                            .and_then(|&start| self.text.get(start as usize..))
                            .map(|s| s.chars().take_while(|&c| c == ' ' || c == '\t').collect())
                            .unwrap_or_else(|| "    ".into());
                        let body_indent = format!("{indent}    ");
                        for (title, stmt) in [
                            (
                                format!("Measure `{name}`"),
                                format!("{body_indent}let _ = mv {name}.measure()\n"),
                            ),
                            (
                                format!("Discard `{name}`"),
                                format!("{body_indent}mv {name}.discard()\n"),
                            ),
                        ] {
                            let mut changes = HashMap::new();
                            changes.insert(
                                uri.clone(),
                                vec![TextEdit {
                                    range: Range::new(line_start, line_start),
                                    new_text: stmt,
                                }],
                            );
                            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                                title,
                                kind: Some(CodeActionKind::QUICKFIX),
                                edit: Some(WorkspaceEdit {
                                    changes: Some(changes),
                                    ..WorkspaceEdit::default()
                                }),
                                ..CodeAction::default()
                            }));
                        }
                    }
                }
                _ => {}
            }
            if let Some(help) = &d.help
                && let Some(use_line) = extract_use_suggestion(help)
            {
                let mut changes = HashMap::new();
                changes.insert(
                    uri.clone(),
                    vec![TextEdit {
                        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
                        new_text: format!("{use_line}\n"),
                    }],
                );
                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    title: format!("Import `{use_line}`"),
                    kind: Some(CodeActionKind::QUICKFIX),
                    edit: Some(WorkspaceEdit {
                        changes: Some(changes),
                        ..WorkspaceEdit::default()
                    }),
                    ..CodeAction::default()
                }));
            }
        }
        actions
    }

    /// Inlay hints for inferred `let` types, implicit `ref`/`mut` lends, and inferred `rev`.
    pub(super) fn inlay_hints(&self, range: Range) -> Vec<InlayHint> {
        let mut hints = Vec::new();
        let in_range = |pos: Position| pos.line >= range.start.line && pos.line <= range.end.line;

        // 1. Inferred types on `let x = ...` statements without explicit `: Type`.
        for stmt in self.ast.all_stmts() {
            let StmtKind::Let { pat, ty: None, .. } = stmt.kind else {
                continue;
            };
            let pat_node = self.ast.pat(pat);
            if !self.in_file(pat_node.span) {
                continue;
            }
            if let PatKind::Name(name) = pat_node.kind {
                if self.ast.name(name) == "_" {
                    continue;
                }
                if let Some(local) = self.typed.locals.iter().find(|l| l.span == pat_node.span) {
                    let ty = local.ty;
                    if ty != Ty::ERROR && ty != Ty::UNIT {
                        let pos = self.position(pat_node.span.end);
                        if in_range(pos) {
                            hints.push(InlayHint {
                                position: pos,
                                label: InlayHintLabel::String(format!(": {}", self.show(ty))),
                                kind: Some(InlayHintKind::TYPE),
                                text_edits: None,
                                tooltip: None,
                                padding_left: Some(false),
                                padding_right: Some(false),
                                data: None,
                            });
                        }
                    }
                }
            }
        }

        // 2. Implicit `ref`/`mut` lends on call arguments.
        let mut call_args = HashSet::new();
        for expr in self.ast.all_exprs() {
            match expr.kind {
                ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => {
                    for &a in self.ast.list(args) {
                        call_args.insert(a);
                    }
                }
                _ => {}
            }
        }
        for (idx, adj) in self.typed.adjust.iter().enumerate() {
            let Adjust::Lend { mutable } = *adj else {
                continue;
            };
            let expr_id = ExprId::from_index(idx);
            if !call_args.contains(&expr_id) {
                continue;
            }
            let expr = self.ast.expr(expr_id);
            if !self.in_file(expr.span)
                || !matches!(
                    expr.kind,
                    ExprKind::Name(_)
                        | ExprKind::Field { .. }
                        | ExprKind::TupleIndex { .. }
                        | ExprKind::Index { .. }
                )
            {
                continue;
            }
            let pos = self.position(expr.span.start);
            if in_range(pos) {
                hints.push(InlayHint {
                    position: pos,
                    label: InlayHintLabel::String(if mutable { "mut " } else { "ref " }.into()),
                    kind: Some(InlayHintKind::PARAMETER),
                    text_edits: None,
                    tooltip: None,
                    padding_left: Some(false),
                    padding_right: Some(false),
                    data: None,
                });
            }
        }

        // 3. Inferred `rev ` on functions not explicitly annotated `rev`.
        if let Some(rev_info) = &self.reversible {
            for (idx, decl) in self.ast.all_fns().iter().enumerate() {
                if decl.body.is_none()
                    || decl.is_rev
                    || decl.is_circuit
                    || decl.test != TestKind::None
                    || decl.extern_kind != ExternKind::None
                    || self.ast.name(decl.name) == "main"
                    || !self.in_file(decl.span)
                    || !self.in_file(decl.name_span)
                {
                    continue;
                }
                if rev_info.get(idx).is_some_and(|r| r.is_none())
                    && let Some(fn_tok) = self.tokens.iter().find(|t| {
                        t.kind == TokenKind::Fn
                            && t.span.start >= decl.span.start
                            && t.span.end <= decl.name_span.start
                    })
                {
                    let pos = self.position(fn_tok.span.start);
                    if in_range(pos) {
                        hints.push(InlayHint {
                            position: pos,
                            label: InlayHintLabel::String("rev ".into()),
                            kind: Some(InlayHintKind::TYPE),
                            text_edits: None,
                            tooltip: None,
                            padding_left: Some(false),
                            padding_right: Some(false),
                            data: None,
                        });
                    }
                }
            }
        }

        hints
    }

    /// Semantic tokens (delta-encoded per LSP spec) for syntax highlighting.
    pub(super) fn semantic_tokens(&self) -> SemanticTokensResult {
        let mut raw: Vec<(u32, u32, u32, u32)> = Vec::new();
        for tok in &self.tokens {
            if !self.in_file(tok.span) || tok.span.start == tok.span.end {
                continue;
            }
            let text = self.span_text(tok.span);
            let token_type = match tok.kind {
                TokenKind::And
                | TokenKind::As
                | TokenKind::Assert
                | TokenKind::Break
                | TokenKind::Continue
                | TokenKind::Else
                | TokenKind::Enum
                | TokenKind::Extern
                | TokenKind::False
                | TokenKind::Fn
                | TokenKind::For
                | TokenKind::If
                | TokenKind::Impl
                | TokenKind::In
                | TokenKind::Let
                | TokenKind::Loop
                | TokenKind::Match
                | TokenKind::Mut
                | TokenKind::Not
                | TokenKind::Or
                | TokenKind::Pub
                | TokenKind::Ref
                | TokenKind::Return
                | TokenKind::Sample
                | TokenKind::SelfValue
                | TokenKind::Struct
                | TokenKind::Trait
                | TokenKind::True
                | TokenKind::Type
                | TokenKind::Unsafe
                | TokenKind::Use
                | TokenKind::While => Some(0), // keyword
                TokenKind::SelfType => Some(1), // type
                TokenKind::Int | TokenKind::Float | TokenKind::Imag => Some(4), // number
                TokenKind::Str => Some(5),      // string
                TokenKind::Ket | TokenKind::Bra => Some(7), // macro (quantum ket/bra)
                TokenKind::Ident => {
                    if matches!(
                        text,
                        "mv" | "rev"
                            | "adj"
                            | "ctrl"
                            | "with"
                            | "do"
                            | "const"
                            | "circuit"
                            | "test"
                    ) {
                        Some(0)
                    } else if text.chars().next().is_some_and(char::is_uppercase) {
                        Some(1)
                    } else if self
                        .expr_at(tok.span.start)
                        .and_then(|e| self.typed.callees.get(e.index()).copied().flatten())
                        .is_some()
                    {
                        Some(2)
                    } else {
                        Some(3)
                    }
                }
                _ => None,
            };
            if let Some(ty_idx) = token_type {
                let start = self.position(tok.span.start);
                let end = self.position(tok.span.end);
                if start.line == end.line && end.character > start.character {
                    raw.push((
                        start.line,
                        start.character,
                        end.character - start.character,
                        ty_idx,
                    ));
                }
            }
        }
        raw.sort_by_key(|&(line, col, _, _)| (line, col));
        let mut data = Vec::with_capacity(raw.len());
        let mut prev_line = 0u32;
        let mut prev_col = 0u32;
        for (line, col, len, ty_idx) in raw {
            let delta_line = line - prev_line;
            let delta_start = if delta_line == 0 { col - prev_col } else { col };
            data.push(SemanticToken {
                delta_line,
                delta_start,
                length: len,
                token_type: ty_idx,
                token_modifiers_bitset: 0,
            });
            prev_line = line;
            prev_col = col;
        }
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data,
        })
    }

    /// Flat workspace symbols for `workspace/symbol`, filtered by `query`.
    #[allow(deprecated)]
    pub(super) fn workspace_symbols(&self, uri: &Uri, query: &str) -> Vec<SymbolInformation> {
        let q = query.to_ascii_lowercase();
        let mut out = Vec::new();
        for sym in self.symbols() {
            if q.is_empty() || sym.name.to_ascii_lowercase().contains(&q) {
                out.push(SymbolInformation {
                    name: sym.name,
                    kind: sym.kind,
                    tags: None,
                    deprecated: None,
                    location: Location::new(uri.clone(), sym.range),
                    container_name: None,
                });
            }
        }
        out
    }
}

pub(super) fn is_valid_ident(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name != "_"
        && TokenKind::keyword(name.as_bytes()).is_none()
}

fn extract_backtick_name(msg: &str) -> Option<&str> {
    let start = msg.find('`')? + 1;
    let end = msg[start..].find('`')?;
    let name = &msg[start..start + end];
    (!name.is_empty()).then_some(name)
}

fn extract_use_suggestion(help: &str) -> Option<&str> {
    let start = help.find("`use ")? + 1;
    let end = help[start..].find('`')?;
    Some(&help[start..start + end])
}
