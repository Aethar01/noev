//! `noev lsp`: a language server for editors, over standard input and output.
//!
//! It runs the compiler's checks on every change and reports their diagnostics, and answers
//! hover (types and signatures), go to definition and document symbols from the checked
//! program. Documents are synced whole, and checking is fast. A file in a package is checked
//! with the rest of its package, open documents read from the editor instead of from disk.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use lsp_server::{Connection, Message, Notification, Request, Response};
use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, Notification as _,
    PublishDiagnostics,
};
use lsp_types::request::{
    CodeActionRequest, Completion, DocumentSymbolRequest, Formatting, GotoDefinition, HoverRequest,
    InlayHintRequest, References, Rename, Request as _, SemanticTokensFullRequest,
    SignatureHelpRequest, WorkspaceSymbolRequest,
};
use lsp_types::{
    CodeActionProviderCapability, CompletionOptions, Diagnostic, DiagnosticRelatedInformation,
    DiagnosticSeverity, DocumentSymbol, DocumentSymbolResponse, GotoDefinitionResponse, Hover,
    HoverContents, HoverProviderCapability, InitializeParams, Location, MarkupContent, MarkupKind,
    NumberOrString, OneOf, Position, PositionEncodingKind, PublishDiagnosticsParams, Range,
    SemanticTokensFullOptions, SemanticTokensLegend, SemanticTokensOptions,
    SemanticTokensServerCapabilities, ServerCapabilities, SignatureHelpOptions, SymbolKind,
    TextDocumentSyncCapability, TextDocumentSyncKind, Uri,
};
use noev_sema::check::{Callee, Res};
use noev_sema::{Circuits, Ty, TyKind, Typed};

mod docs;
mod features;
use noev_syntax::ast::{ExprId, ExprKind, FnId, ItemKind, PatData, PatKind, TypeKind, VariantData};
use noev_syntax::{Ast, Severity, SourceMap, Span};

/// Runs the server until the editor shuts it down.
pub fn serve() -> Result<(), String> {
    let (connection, io) = Connection::stdio();
    let (id, params) = connection.initialize_start().map_err(|e| e.to_string())?;
    let params: InitializeParams = serde_json::from_value(params).map_err(|e| e.to_string())?;
    // Positions in UTF-8 when the editor can, which is what the compiler counts in.
    let utf8 = params
        .capabilities
        .general
        .and_then(|g| g.position_encodings)
        .is_some_and(|e| e.contains(&PositionEncodingKind::UTF8));
    let capabilities = ServerCapabilities {
        position_encoding: Some(if utf8 {
            PositionEncodingKind::UTF8
        } else {
            PositionEncodingKind::UTF16
        }),
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        definition_provider: Some(OneOf::Left(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        workspace_symbol_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        rename_provider: Some(OneOf::Left(true)),
        completion_provider: Some(CompletionOptions {
            trigger_characters: Some(vec![".".into(), ":".into()]),
            ..CompletionOptions::default()
        }),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(vec!["(".into(), ",".into()]),
            ..SignatureHelpOptions::default()
        }),
        code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
        inlay_hint_provider: Some(OneOf::Left(true)),
        document_formatting_provider: Some(OneOf::Left(true)),
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                legend: SemanticTokensLegend {
                    token_types: features::SEMANTIC_TOKEN_TYPES.to_vec(),
                    token_modifiers: Vec::new(),
                },
                full: Some(SemanticTokensFullOptions::Bool(true)),
                range: Some(false),
                ..SemanticTokensOptions::default()
            },
        )),
        ..ServerCapabilities::default()
    };
    let result = serde_json::json!({
        "capabilities": capabilities,
        "serverInfo": { "name": "noev", "version": env!("CARGO_PKG_VERSION") },
    });
    connection
        .initialize_finish(id, result)
        .map_err(|e| e.to_string())?;

    let mut server = Server {
        connection: &connection,
        documents: HashMap::new(),
        open: HashMap::new(),
        utf8,
    };
    server.run()?;
    drop(connection);
    io.join().map_err(|e| e.to_string())
}

struct Server<'c> {
    connection: &'c Connection,
    /// Open documents by URI, with their latest analysis.
    documents: HashMap<String, (Uri, Document)>,
    /// The text of every open document that is a file, by path: a package's files are read
    /// from here when they are open.
    open: HashMap<PathBuf, String>,
    /// Whether positions are counted in UTF-8 bytes rather than UTF-16 units.
    utf8: bool,
}

impl Server<'_> {
    fn run(&mut self) -> Result<(), String> {
        for message in &self.connection.receiver {
            match message {
                Message::Request(request) => {
                    if self
                        .connection
                        .handle_shutdown(&request)
                        .map_err(|e| e.to_string())?
                    {
                        return Ok(());
                    }
                    self.request(request);
                }
                Message::Notification(notification) => self.notification(notification),
                Message::Response(_) => {}
            }
        }
        Ok(())
    }

    fn notification(&mut self, notification: Notification) {
        match notification.method.as_str() {
            DidOpenTextDocument::METHOD => {
                let Ok(params) = serde_json::from_value::<lsp_types::DidOpenTextDocumentParams>(
                    notification.params,
                ) else {
                    return;
                };
                let doc = params.text_document;
                self.update(doc.uri, doc.text);
            }
            DidChangeTextDocument::METHOD => {
                let Ok(params) = serde_json::from_value::<lsp_types::DidChangeTextDocumentParams>(
                    notification.params,
                ) else {
                    return;
                };
                // Full sync: the last change is the whole text.
                if let Some(change) = params.content_changes.into_iter().last() {
                    self.update(params.text_document.uri, change.text);
                }
            }
            DidCloseTextDocument::METHOD => {
                let Ok(params) = serde_json::from_value::<lsp_types::DidCloseTextDocumentParams>(
                    notification.params,
                ) else {
                    return;
                };
                let uri = params.text_document.uri;
                if let Some((_, document)) = self.documents.remove(uri.as_str()) {
                    if let Some(path) = uri_path(&uri) {
                        self.open.remove(&path);
                    }
                    // Files of its package see it on disk again.
                    self.recheck(document.package.as_deref(), uri.as_str());
                }
                self.publish(uri, Vec::new());
            }
            _ => {}
        }
    }

    fn update(&mut self, uri: Uri, text: String) {
        let path = uri_path(&uri);
        if let Some(path) = &path {
            self.open.insert(path.clone(), text.clone());
        }
        let document = Document::new(path.as_deref(), text, self.utf8, &self.open);
        let diagnostics = document.diagnostics(&uri);
        let package = document.package.clone();
        self.documents
            .insert(uri.as_str().to_string(), (uri.clone(), document));
        self.publish(uri.clone(), diagnostics);
        self.recheck(package.as_deref(), uri.as_str());
    }

    /// Checks again every open document of `package` but `except`, since a change to one file
    /// can change what the others mean.
    fn recheck(&mut self, package: Option<&Path>, except: &str) {
        let Some(package) = package else { return };
        let others: Vec<String> = self
            .documents
            .iter()
            .filter(|(key, (_, doc))| {
                key.as_str() != except && doc.package.as_deref() == Some(package)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in others {
            let (uri, old) = self.documents.remove(&key).expect("listed");
            let path = uri_path(&uri);
            let document = Document::new(path.as_deref(), old.text, self.utf8, &self.open);
            let diagnostics = document.diagnostics(&uri);
            self.documents.insert(key, (uri.clone(), document));
            self.publish(uri, diagnostics);
        }
    }

    fn publish(&self, uri: Uri, diagnostics: Vec<Diagnostic>) {
        let params = PublishDiagnosticsParams {
            uri,
            diagnostics,
            version: None,
        };
        self.send(Message::Notification(Notification::new(
            PublishDiagnostics::METHOD.to_string(),
            params,
        )));
    }

    fn request(&mut self, request: Request) {
        let id = request.id.clone();
        let result = match request.method.as_str() {
            HoverRequest::METHOD => self.position_request(request, |doc, offset, _| {
                serde_json::to_value(doc.hover(offset)).ok()
            }),
            GotoDefinition::METHOD => self.position_request(request, |doc, offset, uri| {
                let location = doc
                    .definition(offset)
                    .and_then(|span| doc.location(span, uri));
                serde_json::to_value(location.map(GotoDefinitionResponse::Scalar)).ok()
            }),
            DocumentSymbolRequest::METHOD => {
                let params =
                    serde_json::from_value::<lsp_types::DocumentSymbolParams>(request.params);
                params.ok().and_then(|p| {
                    let (_, doc) = self.documents.get(p.text_document.uri.as_str())?;
                    serde_json::to_value(DocumentSymbolResponse::Nested(doc.symbols())).ok()
                })
            }
            Completion::METHOD => self.position_request(request, |doc, offset, _| {
                serde_json::to_value(doc.completions(offset)).ok()
            }),
            SignatureHelpRequest::METHOD => self.position_request(request, |doc, offset, _| {
                serde_json::to_value(doc.signature_help(offset)).ok()
            }),
            References::METHOD => {
                let params =
                    serde_json::from_value::<lsp_types::ReferenceParams>(request.params).ok();
                params.and_then(|p| {
                    let uri = p.text_document_position.text_document.uri;
                    let (_, doc) = self.documents.get(uri.as_str())?;
                    let offset = doc.offset(p.text_document_position.position)?;
                    let locs =
                        self.collect_references(doc, &uri, offset, p.context.include_declaration);
                    serde_json::to_value(locs).ok()
                })
            }
            Rename::METHOD => {
                let params = serde_json::from_value::<lsp_types::RenameParams>(request.params).ok();
                params.and_then(|p| {
                    if !features::is_valid_ident(&p.new_name) {
                        return None;
                    }
                    let uri = p.text_document_position.text_document.uri;
                    let (_, doc) = self.documents.get(uri.as_str())?;
                    let offset = doc.offset(p.text_document_position.position)?;
                    let locs = self.collect_references(doc, &uri, offset, true);
                    if locs.is_empty() {
                        return None;
                    }
                    #[allow(clippy::mutable_key_type)]
                    let mut changes: HashMap<Uri, Vec<lsp_types::TextEdit>> = HashMap::new();
                    for loc in locs {
                        changes
                            .entry(loc.uri)
                            .or_default()
                            .push(lsp_types::TextEdit {
                                range: loc.range,
                                new_text: p.new_name.clone(),
                            });
                    }
                    serde_json::to_value(lsp_types::WorkspaceEdit {
                        changes: Some(changes),
                        ..lsp_types::WorkspaceEdit::default()
                    })
                    .ok()
                })
            }
            CodeActionRequest::METHOD => {
                let params =
                    serde_json::from_value::<lsp_types::CodeActionParams>(request.params).ok();
                params.and_then(|p| {
                    let uri = p.text_document.uri;
                    let (_, doc) = self.documents.get(uri.as_str())?;
                    serde_json::to_value(doc.code_actions(p.range, &uri)).ok()
                })
            }
            InlayHintRequest::METHOD => {
                let params =
                    serde_json::from_value::<lsp_types::InlayHintParams>(request.params).ok();
                params.and_then(|p| {
                    let (_, doc) = self.documents.get(p.text_document.uri.as_str())?;
                    serde_json::to_value(doc.inlay_hints(p.range)).ok()
                })
            }
            Formatting::METHOD => {
                let params =
                    serde_json::from_value::<lsp_types::DocumentFormattingParams>(request.params)
                        .ok();
                params.and_then(|p| {
                    let (_, doc) = self.documents.get(p.text_document.uri.as_str())?;
                    serde_json::to_value(doc.format_edits()?).ok()
                })
            }
            SemanticTokensFullRequest::METHOD => {
                let params =
                    serde_json::from_value::<lsp_types::SemanticTokensParams>(request.params).ok();
                params.and_then(|p| {
                    let (_, doc) = self.documents.get(p.text_document.uri.as_str())?;
                    serde_json::to_value(doc.semantic_tokens()).ok()
                })
            }
            WorkspaceSymbolRequest::METHOD => {
                let params =
                    serde_json::from_value::<lsp_types::WorkspaceSymbolParams>(request.params).ok();
                params.and_then(|p| {
                    let mut all = Vec::new();
                    for (uri, doc) in self.documents.values() {
                        all.extend(doc.workspace_symbols(uri, &p.query));
                    }
                    serde_json::to_value(all).ok()
                })
            }
            _ => {
                self.respond(Response::new_err(
                    id,
                    lsp_server::ErrorCode::MethodNotFound as i32,
                    format!("noev lsp does not handle {}", request.method),
                ));
                return;
            }
        };
        self.respond(Response::new_ok(
            id,
            result.unwrap_or(serde_json::Value::Null),
        ));
    }

    /// A request about a position in a document.
    fn position_request(
        &self,
        request: Request,
        answer: impl FnOnce(&Document, u32, &Uri) -> Option<serde_json::Value>,
    ) -> Option<serde_json::Value> {
        let params =
            serde_json::from_value::<lsp_types::TextDocumentPositionParams>(request.params).ok()?;
        let uri = params.text_document.uri;
        let (_, doc) = self.documents.get(uri.as_str())?;
        let offset = doc.offset(params.position)?;
        answer(doc, offset, &uri)
    }

    /// Collects references across `doc` and any other open documents in the same package.
    fn collect_references(
        &self,
        doc: &Document,
        uri: &Uri,
        offset: u32,
        include_decl: bool,
    ) -> Vec<Location> {
        let Some(target_span) = doc.target_decl_span(offset) else {
            return Vec::new();
        };
        let target_name = doc.span_text(target_span).to_string();
        let target_file = doc.sources.lookup(target_span.start).name.clone();
        let target_rel_start = target_span.start - doc.sources.lookup(target_span.start).start;
        let target_rel_end = target_span.end - doc.sources.lookup(target_span.start).start;

        let mut locs = doc.references(offset, include_decl, uri);
        if let Some(pkg) = &doc.package {
            for (other_key, (other_uri, other_doc)) in &self.documents {
                if other_key == uri.as_str() || other_doc.package.as_ref() != Some(pkg) {
                    continue;
                }
                // Find the same target span in `other_doc`'s SourceMap.
                if let Some(file) = other_doc
                    .sources
                    .files()
                    .iter()
                    .find(|f| f.name == target_file)
                {
                    let other_target =
                        Span::new(file.start + target_rel_start, file.start + target_rel_end);
                    locs.extend(other_doc.references_to(
                        other_target,
                        &target_name,
                        include_decl,
                        other_uri,
                    ));
                }
            }
        }
        locs.sort_by(|a, b| {
            a.uri
                .as_str()
                .cmp(b.uri.as_str())
                .then(a.range.start.line.cmp(&b.range.start.line))
                .then(a.range.start.character.cmp(&b.range.start.character))
        });
        locs.dedup();
        locs
    }

    fn respond(&self, response: Response) {
        self.send(Message::Response(response));
    }

    fn send(&self, message: Message) {
        // The editor has gone if this fails; the receive loop ends the server.
        let _ = self.connection.sender.send(message);
    }
}

/// An open document and what the compiler found in it.
struct Document {
    text: String,
    /// The byte offset of the start of each line, in `text`.
    lines: Vec<u32>,
    utf8: bool,
    /// Every file checked with this one: its package's, or just this one.
    sources: SourceMap,
    /// The offset of this file's first byte in `sources`: spans are offsets there.
    base: u32,
    /// The package this file is in, if it is in one.
    package: Option<PathBuf>,
    ast: Ast,
    tokens: Vec<noev_syntax::Token>,
    typed: Typed,
    found: Vec<noev_syntax::Diagnostic>,
    /// How each function runs, when the program passed the other checks.
    circuits: Option<Circuits>,
    /// Why each function is not reversible, when the program is well typed.
    reversible: Option<Vec<Option<(Span, String)>>>,
}

impl Document {
    /// Checks `text`, the file at `path`, as `noev check` does: with the rest of its
    /// package, if it is in one, reading the files in `open` from there instead of from disk.
    fn new(path: Option<&Path>, text: String, utf8: bool, open: &HashMap<PathBuf, String>) -> Self {
        let package = path.and_then(crate::package::package_of);
        let loaded = package
            .as_deref()
            .and_then(|dir| crate::package::load_with(dir, open).ok())
            .filter(|loaded| {
                let name = path.map(|p| p.display().to_string());
                loaded
                    .sources
                    .files()
                    .iter()
                    .any(|f| Some(&f.name) == name.as_ref())
            });
        let package = loaded.as_ref().and(package);
        let crate::package::Loaded {
            sources,
            ast,
            diagnostics: mut found,
            ..
        } = loaded.unwrap_or_else(|| {
            let sources = SourceMap::single("document.nv", text.clone());
            let parsed = noev_syntax::parse(&text);
            crate::package::Loaded {
                sources,
                ast: parsed.ast,
                diagnostics: parsed.diagnostics,
                default_backend: None,
            }
        });
        let name = path.map(|p| p.display().to_string());
        let base = sources
            .files()
            .iter()
            .find(|f| package.is_some() && Some(&f.name) == name.as_ref())
            .map_or(0, |f| f.start);
        let tokens = noev_syntax::lex_at(&text, base).tokens;
        let (typed, type_errors) = noev_sema::check(&ast);
        let mut circuits = None;
        let mut reversible = None;
        let errors = |d: &[noev_syntax::Diagnostic]| {
            d.iter().any(|d| d.severity == noev_syntax::Severity::Error)
        };
        if !errors(&found) {
            reversible = Some(noev_sema::reversibility(&ast, &typed));
            found.extend(noev_sema::check_ownership_ignoring(
                &ast,
                &typed,
                &type_errors,
            ));
            if !errors(&found) && !errors(&type_errors) {
                let (info, warnings) = noev_sema::check_circuits(&ast, &typed);
                found.extend(warnings);
                circuits = Some(info);
            }
        }
        found.extend(type_errors);
        let lines = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i as u32 + 1))
            .collect();
        let mut document = Document {
            text,
            lines,
            utf8,
            sources,
            base,
            package,
            ast,
            tokens,
            typed,
            found,
            circuits,
            reversible,
        };
        // This document shows only its own file's diagnostics; the others' are shown in theirs.
        let found = std::mem::take(&mut document.found);
        document.found = found
            .into_iter()
            .filter(|d| document.in_file(d.span))
            .collect();
        document
    }

    fn ast(&self) -> &Ast {
        &self.ast
    }

    // Positions

    /// The position of `offset`, an offset in this document's file.
    fn position(&self, offset: u32) -> Position {
        let offset = offset.saturating_sub(self.base).min(self.text.len() as u32);
        let line = self.lines.partition_point(|&start| start <= offset) - 1;
        let start = self.lines[line] as usize;
        let before = &self.text[start..offset as usize];
        let character = if self.utf8 {
            before.len()
        } else {
            before.encode_utf16().count()
        };
        Position::new(line as u32, character as u32)
    }

    fn range(&self, span: Span) -> Range {
        Range::new(self.position(span.start), self.position(span.end))
    }

    fn offset(&self, position: Position) -> Option<u32> {
        let start = *self.lines.get(position.line as usize)? as usize;
        let end = self
            .lines
            .get(position.line as usize + 1)
            .map_or(self.text.len(), |&e| e as usize);
        let raw_line = &self.text[start..end];
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let mut units = 0;
        for (i, c) in line.char_indices() {
            if units >= position.character as usize {
                return Some(self.base + (start + i) as u32);
            }
            units += if self.utf8 {
                c.len_utf8()
            } else {
                c.len_utf16()
            };
        }
        Some(self.base + (start + line.len()) as u32)
    }

    // Diagnostics

    fn diagnostics(&self, uri: &Uri) -> Vec<Diagnostic> {
        self.found
            .iter()
            .map(|d| {
                let mut message = d.message.clone();
                if let Some(help) = &d.help {
                    message.push_str("\nhelp: ");
                    message.push_str(help);
                }
                let related = d
                    .labels
                    .iter()
                    // A note on something with no source text, such as a built-in trait.
                    .filter(|(span, _)| *span != Span::default())
                    .filter_map(|(span, text)| {
                        Some(DiagnosticRelatedInformation {
                            location: self.location(*span, uri)?,
                            message: text.clone(),
                        })
                    })
                    .collect::<Vec<_>>();
                Diagnostic {
                    range: self.range(d.span),
                    severity: Some(match d.severity {
                        Severity::Error => DiagnosticSeverity::ERROR,
                        Severity::Warning => DiagnosticSeverity::WARNING,
                    }),
                    code: d.code.map(|c| NumberOrString::String(c.to_string())),
                    source: Some("noev".into()),
                    message,
                    related_information: (!related.is_empty()).then_some(related),
                    ..Diagnostic::default()
                }
            })
            .collect()
    }

    // What is at a position

    /// The smallest expression containing `offset`.
    fn expr_at(&self, offset: u32) -> Option<ExprId> {
        let ast = self.ast();
        ast.all_exprs()
            .iter()
            .enumerate()
            .filter(|(_, e)| e.span.start <= offset && offset < e.span.end.max(e.span.start + 1))
            .min_by_key(|(_, e)| e.span.end - e.span.start)
            .map(|(i, _)| ExprId::from_index(i))
    }

    /// The call whose callee is `expr`, if any.
    fn call_of(&self, expr: ExprId) -> Option<ExprId> {
        let ast = self.ast();
        ast.all_exprs()
            .iter()
            .position(|e| matches!(e.kind, ExprKind::Call { callee, .. } if callee == expr))
            .map(ExprId::from_index)
    }

    /// The function `expr` calls, or names as the callee of a call.
    fn called(&self, expr: ExprId) -> Option<FnId> {
        let call = match self.ast().expr(expr).kind {
            ExprKind::Call { .. } | ExprKind::MethodCall { .. } => expr,
            _ => self.call_of(expr)?,
        };
        match self.typed.callees.get(call.index()).copied().flatten()? {
            Callee::Fn(f) => Some(f),
            _ => None,
        }
    }

    fn show(&self, ty: Ty) -> String {
        self.typed.types.display(ty, self.ast())
    }

    /// `fn name(params) -> ret`, from the checked signature.
    fn signature(&self, f: FnId) -> String {
        let ast = self.ast();
        let decl = ast.function(f);
        let Some(info) = self.typed.fns.get(f.index()) else {
            return String::new();
        };
        let mut params: Vec<String> = Vec::new();
        if let Some(receiver) = info.sig.receiver {
            params.push(format!("{} self", receiver.as_str()));
        }
        for (param, &ty) in ast.list(decl.params).iter().zip(&info.sig.params) {
            params.push(format!("{}: {}", ast.name(param.name), self.show(ty)));
        }
        let mut words = String::new();
        if decl.is_unsafe {
            words.push_str("unsafe ");
        }
        if decl.is_rev {
            words.push_str("rev ");
        }
        if decl.is_circuit {
            words.push_str("circuit ");
        }
        let owner = info
            .owner
            .map(|s| format!("{}::", ast.name(self.typed.types.structs[s.index()].name)))
            .unwrap_or_default();
        let ret = if info.sig.ret == Ty::UNIT {
            String::new()
        } else {
            format!(" -> {}", self.show(info.sig.ret))
        };
        format!(
            "{words}fn {owner}{}({}){ret}",
            ast.name(decl.name),
            params.join(", ")
        )
    }

    /// What hover shows: code (a signature, a declaration or a type), then an explanation.
    fn hover(&self, offset: u32) -> Option<Hover> {
        let (code, docs) = self.describe(offset)?;
        let mut value = format!("```noev\n{code}\n```");
        if !docs.is_empty() {
            value.push_str("\n\n");
            value.push_str(&docs);
        }
        Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value,
            }),
            range: None,
        })
    }

    fn describe(&self, offset: u32) -> Option<(String, String)> {
        let ast = self.ast();
        if let Some(found) = self.describe_token(offset) {
            return Some(found);
        }
        if let Some(f) = self.function_named_at(offset) {
            return Some(self.describe_fn(f));
        }
        // A type in a parameter's or variable's annotation, rather than the variable.
        if let Some(name) = self.type_named_at(offset) {
            if let Some(found) = self.describe_struct(name) {
                return Some(found);
            }
            if let Some(found) = docs::builtin_type(ast.name(name)) {
                return Some(found);
            }
        }
        if let Some(local) = self.local_declared_at(offset) {
            return Some(self.describe_local(local));
        }
        if let Some((s, variant, name)) = self.field_named_at(offset) {
            return self.describe_field(s, variant, name);
        }
        if let Some(found) = self.describe_declared_struct_or_field(offset) {
            return Some(found);
        }
        if let Some((s, index)) = self.variant_pattern_at(offset) {
            return self.describe_variant(s, index);
        }
        let expr = self.expr_at(offset)?;
        let kind = ast.expr(expr).kind;
        let names_callee = matches!(
            kind,
            ExprKind::Name(_) | ExprKind::Path(_) | ExprKind::MethodCall { .. }
        );
        if names_callee {
            if let Some(f) = self.called(expr) {
                return Some(self.describe_fn(f));
            }
            if let Some(callee) = self.callee(expr) {
                match callee {
                    Callee::Builtin(b) => return Some(docs::builtin(b)),
                    Callee::Convert(ty) => {
                        return Some(docs::builtin(noev_sema::prelude::Builtin::Convert(ty)));
                    }
                    Callee::TryConvert(ty) => return Some(docs::try_convert(&self.show(ty))),
                    Callee::Variant(s, index) => return self.describe_variant(s, index),
                    Callee::Fn(_) | Callee::FnPtr | Callee::CallFn { .. } => {}
                }
            }
        }
        match (kind, self.typed.res.get(expr.index()).copied()) {
            (ExprKind::Name(_), Some(Res::Local(local))) => {
                return Some(self.describe_local(local));
            }
            (_, Some(Res::Builtin(b))) => return Some(docs::builtin(b)),
            (_, Some(Res::Variant(s, index))) => return self.describe_variant(s, index),
            (_, Some(Res::Const(item))) => {
                if let ItemKind::Const { name, ty, .. } = self.ast.item(item).kind {
                    let ty_text = self.span_text(self.ast.ty(ty).span);
                    let code = format!("const {}: {ty_text}", self.ast.name(name));
                    let doc = self
                        .doc_comment(self.ast.item(item).span)
                        .unwrap_or_default();
                    return Some((code, doc));
                }
            }
            (ExprKind::Name(name), _) => {
                if let Some(found) = self.describe_struct(name) {
                    return Some(found);
                }
            }
            (ExprKind::Field { base, name }, _) => {
                if let Some(found) = self.describe_field_of(base, name) {
                    return Some(found);
                }
            }
            _ => {}
        }
        let ty = *self.typed.expr_types.get(expr.index())?;
        (ty != Ty::ERROR).then(|| (self.show(ty), String::new()))
    }

    /// Keywords, kets and bras.
    fn describe_token(&self, offset: u32) -> Option<(String, String)> {
        use noev_syntax::TokenKind;
        let token = self
            .tokens
            .iter()
            .find(|t| t.span.start <= offset && offset < t.span.end)?;
        let text = self.span_text(token.span);
        match token.kind {
            TokenKind::Ket => Some(docs::ket(text)),
            TokenKind::Bra => Some(docs::bra(text)),
            TokenKind::Ident
            | TokenKind::Mut
            | TokenKind::Ref
            | TokenKind::Sample
            | TokenKind::Unsafe
            | TokenKind::Match
            | TokenKind::Enum
            | TokenKind::Assert => {
                // A contextual keyword used as a name is a name.
                let is_name = self
                    .ast()
                    .all_exprs()
                    .iter()
                    .any(|e| e.span == token.span && matches!(e.kind, ExprKind::Name(_)))
                    || self.typed.locals.iter().any(|l| l.span == token.span);
                if is_name {
                    return None;
                }
                let (code, doc) = docs::keyword(text)?;
                Some((code.to_string(), doc.to_string()))
            }
            _ => None,
        }
    }

    /// A function: its signature and doc comment, how it runs, and whether it is reversible.
    fn describe_fn(&self, f: FnId) -> (String, String) {
        let decl = self.ast().function(f);
        let mut notes = Vec::new();
        if let Some(doc) = self.doc_comment(decl.span) {
            notes.push(doc);
        }
        let mut facts = Vec::new();
        if let Some(info) = self.circuits.as_ref().and_then(|c| c.fns.get(f.index()))
            && info.quantum
        {
            let line = |span: Span| self.position(span.start).line + 1;
            let how = if let Some((span, what)) = &info.not_circuit {
                format!("not a circuit: {what} (line {})", line(*span))
            } else if let Some((span, why)) = &info.feedback_unsupported {
                format!(
                    "a circuit, but run shot by shot: {why} (line {})",
                    line(*span)
                )
            } else if let Some(span) = info.inspects {
                format!(
                    "a circuit, but run shot by shot: it reads amplitudes (line {})",
                    line(span)
                )
            } else if let Some(span) = info.releases {
                format!(
                    "a circuit, but run shot by shot: it calls `release` (line {})",
                    line(span)
                )
            } else {
                "a circuit: sampled from one simulation when repeated".to_string()
            };
            facts.push(format!("**Runs as** {how}."));
        }
        if let Some(reversible) = &self.reversible
            && let Some(entry) = reversible.get(f.index())
        {
            let line = |span: Span| self.position(span.start).line + 1;
            facts.push(match entry {
                None if decl.is_rev => {
                    "**Reversible** (declared `rev`): usable under `adj` and in `ctrl`.".into()
                }
                None => "**Reversible** (inferred): usable under `adj` and in `ctrl`.".into(),
                Some((span, why)) => format!("**Not reversible**: {why} (line {}).", line(*span)),
            });
        }
        if !facts.is_empty() {
            notes.push(facts.join("  \n"));
        }
        (self.signature(f), notes.join("\n\n"))
    }

    fn describe_local(&self, local: noev_sema::check::LocalId) -> (String, String) {
        let ast = self.ast();
        let info = self.typed.local(local);
        let is_param = self.typed.fns.iter().any(|f| f.params.contains(&local));
        let name = ast.name(info.name);
        let ty = self.show(info.ty);
        let code = if is_param {
            format!("{name}: {ty}")
        } else if info.mutable {
            format!("let mut {name}: {ty}")
        } else {
            format!("let {name}: {ty}")
        };
        let linear = self.typed.types.linearity(info.ty) == noev_sema::ty::Kind::Linear;
        let doc = if linear {
            "Holds qubits, so it must be consumed exactly once: measured, discarded, moved \
             (`mv`) or returned."
                .to_string()
        } else {
            String::new()
        };
        (code, doc)
    }

    /// The struct called `name`: its fields and methods, and its doc comment.
    fn describe_struct(&self, name: noev_syntax::Symbol) -> Option<(String, String)> {
        let ast = self.ast();
        ast.all_items()
            .iter()
            .find_map(|item| match item.kind {
                ItemKind::Struct {
                    name: n,
                    fields,
                    methods,
                    ..
                } if n == name => {
                    let mut code = format!("struct {} {{\n", ast.name(name));
                    for field in ast.list(fields) {
                        let ty = self.field_type(name, field.name).unwrap_or_default();
                        code.push_str(&format!("    {}: {ty}\n", ast.name(field.name)));
                    }
                    for &m in ast.list(methods) {
                        code.push_str(&format!("    {}\n", self.signature(m)));
                    }
                    code.push('}');
                    Some((code, self.doc_comment(item.span).unwrap_or_default()))
                }
                ItemKind::Enum {
                    name: n,
                    variants,
                    methods,
                    ..
                } if n == name => {
                    let mut code = format!("enum {} {{\n", ast.name(name));
                    for variant in ast.list(variants) {
                        let text = self.span_text(variant.span);
                        code.push_str(&format!("    {text}\n"));
                    }
                    for &m in ast.list(methods) {
                        code.push_str(&format!("    {}\n", self.signature(m)));
                    }
                    code.push('}');
                    Some((code, self.doc_comment(item.span).unwrap_or_default()))
                }
                ItemKind::Type { name: n, ty, .. } if n == name => {
                    let span = ast.ty(ty).span;
                    let named = self.span_text(span);
                    let code = format!("type {} = {named}", ast.name(name));
                    Some((code, self.doc_comment(item.span).unwrap_or_default()))
                }
                ItemKind::Const { name: n, ty, .. } if n == name => {
                    let span = ast.ty(ty).span;
                    let ty_text = self.span_text(span);
                    let code = format!("const {}: {ty_text}", ast.name(name));
                    Some((code, self.doc_comment(item.span).unwrap_or_default()))
                }
                _ => None,
            })
            .or_else(|| {
                // The standard library's enums.
                let def = self
                    .typed
                    .types
                    .structs
                    .iter()
                    .find(|d| d.name == name && d.span == Span::default())?;
                let variants: Vec<&str> = def
                    .variants
                    .iter()
                    .flatten()
                    .map(|v| ast.name(v.name))
                    .collect();
                let code = format!("enum {} {{ {} }}", ast.name(name), variants.join(", "));
                Some((code, docs::std_variant(ast.name(name), "")))
            })
    }

    /// A variant of the enum `s`: its declaration and the enum's doc comment.
    fn describe_variant(&self, s: noev_sema::ty::StructId, index: u32) -> Option<(String, String)> {
        let ast = self.ast();
        let def = &self.typed.types.structs[s.index()];
        let variant = def.variants.as_ref()?.get(index as usize)?;
        // The standard library's enums have no place in the file.
        if def.bare {
            let data: Vec<String> = variant
                .data
                .iter()
                .map(|&t| self.typed.types.display(t, ast))
                .collect();
            let name = ast.name(variant.name);
            let enum_ty = self
                .typed
                .types
                .display(self.typed.types.find(&TyKind::Struct(s))?, ast);
            let code = if data.is_empty() {
                format!("{name}: {enum_ty}")
            } else {
                format!("{name}({}): {enum_ty}", data.join(", "))
            };
            return Some((code, docs::std_variant(ast.name(def.name), name)));
        }
        if variant.span == Span::default() {
            let code = format!("{}::{}", ast.name(def.name), ast.name(variant.name));
            return Some((
                code,
                docs::std_variant(ast.name(def.name), ast.name(variant.name)),
            ));
        }
        let text = self.span_text(variant.span);
        let code = format!("{}::{text}", ast.name(def.name));
        let doc = self.doc_comment(variant.span).unwrap_or_default();
        Some((code, doc))
    }

    /// A struct, an enum or a variant where it is declared (fields are `field_named_at`).
    fn describe_declared_struct_or_field(&self, offset: u32) -> Option<(String, String)> {
        let ast = self.ast();
        let within = |span: Span| span.start <= offset && offset < span.end;
        for item in ast.all_items() {
            let (name, name_span) = match item.kind {
                ItemKind::Struct {
                    name, name_span, ..
                }
                | ItemKind::Enum {
                    name, name_span, ..
                }
                | ItemKind::Type {
                    name, name_span, ..
                } => (name, name_span),
                _ => continue,
            };
            if within(name_span) {
                return self.describe_struct(name);
            }
            if let ItemKind::Enum { variants, .. } = item.kind
                && let Some(index) = ast.list(variants).iter().position(|v| within(v.span))
            {
                return self.describe_variant(self.declared_type(name_span)?, index as u32);
            }
        }
        None
    }

    /// The struct or enum declared with the name at `name_span`.
    fn declared_type(&self, name_span: Span) -> Option<noev_sema::ty::StructId> {
        let index = self
            .typed
            .types
            .structs
            .iter()
            .position(|d| d.span == name_span)?;
        Some(noev_sema::ty::StructId::from_index(index))
    }

    /// The field whose name is at `offset`: in a struct's or a variant's declaration, a
    /// struct literal, or a pattern. Gives the type, the variant (for an enum) and the name.
    fn field_named_at(
        &self,
        offset: u32,
    ) -> Option<(noev_sema::ty::StructId, Option<u32>, noev_syntax::Symbol)> {
        let ast = self.ast();
        let on_name = |span: Span, name: noev_syntax::Symbol| {
            span.start <= offset && offset < span.start + ast.name(name).len() as u32
        };
        for item in ast.all_items() {
            match item.kind {
                ItemKind::Struct {
                    name_span, fields, ..
                } => {
                    if let Some(f) = ast.list(fields).iter().find(|f| on_name(f.span, f.name)) {
                        return Some((self.declared_type(name_span)?, None, f.name));
                    }
                }
                ItemKind::Enum {
                    name_span,
                    variants,
                    ..
                } => {
                    for (index, variant) in ast.list(variants).iter().enumerate() {
                        let VariantData::Fields(fields) = variant.data else {
                            continue;
                        };
                        if let Some(f) = ast.list(fields).iter().find(|f| on_name(f.span, f.name)) {
                            let s = self.declared_type(name_span)?;
                            return Some((s, Some(index as u32), f.name));
                        }
                    }
                }
                _ => {}
            }
        }
        // `Name { field: value }` and `Enum::Variant { field: value }`.
        for (i, expr) in ast.all_exprs().iter().enumerate() {
            let ExprKind::StructLit { path, fields } = expr.kind else {
                continue;
            };
            let Some(init) = ast.list(fields).iter().find(|f| on_name(f.span, f.name)) else {
                continue;
            };
            let ty = *self.typed.expr_types.get(i)?;
            let TyKind::Struct(s) = *self.typed.types.kind(ty) else {
                return None;
            };
            let variant = match self.typed.res.get(path.index()) {
                Some(Res::Variant(_, index)) => Some(*index),
                _ => None,
            };
            return Some((s, variant, init.name));
        }
        // `Enum::Variant { field: pattern }`.
        for (i, pat) in ast.all_pats().iter().enumerate() {
            let PatKind::Variant {
                data: PatData::Fields { fields, .. },
                ..
            } = pat.kind
            else {
                continue;
            };
            let Some(field) = ast.list(fields).iter().find(|f| on_name(f.span, f.name)) else {
                continue;
            };
            let ty = self.typed.types.deref(*self.typed.pat_types.get(i)?);
            let TyKind::Struct(s) = *self.typed.types.kind(ty) else {
                return None;
            };
            let variant = (*self.typed.pat_variants.get(i)?)?;
            return Some((s, Some(variant), field.name));
        }
        None
    }

    /// The field `name` of the struct `s`, or of its variant `variant`: its type and where
    /// it is declared.
    fn field_decl(
        &self,
        s: noev_sema::ty::StructId,
        variant: Option<u32>,
        name: noev_syntax::Symbol,
    ) -> Option<(Ty, Option<Span>)> {
        let ast = self.ast();
        let def = &self.typed.types.structs[s.index()];
        let Some(index) = variant else {
            let &(_, ty) = def.fields.iter().find(|(n, _)| *n == name)?;
            return Some((ty, self.field_of(def.span, name)));
        };
        let variant = def.variants.as_ref()?.get(index as usize)?;
        let position = variant.names.iter().position(|&n| n == name)?;
        let span = ast.all_items().iter().find_map(|item| match item.kind {
            ItemKind::Enum {
                name_span,
                variants,
                ..
            } if name_span == def.span => {
                let VariantData::Fields(fields) = ast.list(variants).get(index as usize)?.data
                else {
                    return None;
                };
                ast.list(fields)
                    .iter()
                    .find(|f| f.name == name)
                    .map(|f| f.span)
            }
            _ => None,
        });
        Some((variant.data[position], span))
    }

    /// A field: its type and doc comment.
    fn describe_field(
        &self,
        s: noev_sema::ty::StructId,
        variant: Option<u32>,
        name: noev_syntax::Symbol,
    ) -> Option<(String, String)> {
        let (ty, span) = self.field_decl(s, variant, name)?;
        // Only a field on a line of its own has a doc comment of its own; above
        // `Retry { attempts: Int }` is the variant's.
        let own_line = |span: Span| {
            let file = self.sources.lookup(span.start);
            let before = &file.text[..(span.start - file.start) as usize];
            before.rsplit('\n').next().unwrap_or("").trim().is_empty()
        };
        let doc = span
            .filter(|&s| own_line(s))
            .and_then(|s| self.doc_comment(s))
            .unwrap_or_default();
        Some((format!("{}: {}", self.ast().name(name), self.show(ty)), doc))
    }

    /// The field `name` of `base`'s struct.
    fn describe_field_of(
        &self,
        base: ExprId,
        name: noev_syntax::Symbol,
    ) -> Option<(String, String)> {
        let ty = self
            .typed
            .types
            .deref(*self.typed.expr_types.get(base.index())?);
        let TyKind::Struct(s) = *self.typed.types.kind(ty) else {
            return None;
        };
        let def = &self.typed.types.structs[s.index()];
        let span = self.field_of(def.span, name)?;
        let ty = self.field_type(def.name, name).unwrap_or_default();
        let doc = self.doc_comment(span).unwrap_or_default();
        Some((format!("{}: {ty}", self.ast().name(name)), doc))
    }

    fn field_type(
        &self,
        strukt: noev_syntax::Symbol,
        field: noev_syntax::Symbol,
    ) -> Option<String> {
        let def = self.typed.types.structs.iter().find(|d| d.name == strukt)?;
        let &(_, ty) = def.fields.iter().find(|(n, _)| *n == field)?;
        Some(self.show(ty))
    }

    /// The `///` lines directly above the declaration starting at `span`, in its file.
    fn doc_comment(&self, span: Span) -> Option<String> {
        let file = self.sources.lookup(span.start);
        let before = &file.text[..(span.start - file.start) as usize];
        let mut docs = Vec::new();
        // The first piece is the declaration's own line, up to it.
        for line in before.rsplit('\n').skip(1) {
            match line.trim().strip_prefix("///") {
                Some(doc) => docs.push(doc.strip_prefix(' ').unwrap_or(doc).to_string()),
                None => break,
            }
        }
        docs.reverse();
        (!docs.is_empty()).then(|| docs.join("\n"))
    }

    /// The source text `span` covers, in whichever file it is.
    fn span_text(&self, span: Span) -> &str {
        self.sources.text_of(span)
    }

    /// Whether `span` is in this document's file.
    fn in_file(&self, span: Span) -> bool {
        span != Span::default()
            && self.base <= span.start
            && span.end <= self.base + self.text.len() as u32
    }

    /// Where `span` is, in its own file: this document, or another file of the package.
    fn location(&self, span: Span, uri: &Uri) -> Option<Location> {
        if self.in_file(span) {
            return Some(Location {
                uri: uri.clone(),
                range: self.range(span),
            });
        }
        let file = self.sources.lookup(span.start);
        let at = |offset: u32| position_in(&file.text, offset - file.start, self.utf8);
        Some(Location {
            uri: path_uri(Path::new(&file.name))?,
            range: Range::new(at(span.start), at(span.end)),
        })
    }

    /// What `expr` calls, or names as the callee of a call.
    fn callee(&self, expr: ExprId) -> Option<Callee> {
        let call = match self.ast().expr(expr).kind {
            ExprKind::Call { .. } | ExprKind::MethodCall { .. } => expr,
            _ => self.call_of(expr)?,
        };
        self.typed.callees.get(call.index()).copied().flatten()
    }

    /// The function whose name is at `offset`, in its declaration.
    fn function_named_at(&self, offset: u32) -> Option<FnId> {
        self.ast()
            .all_fns()
            .iter()
            .position(|f| f.name_span.start <= offset && offset < f.name_span.end)
            .map(FnId::from_index)
    }

    /// The variable declared at `offset` (a `let` pattern or a parameter).
    fn local_declared_at(&self, offset: u32) -> Option<noev_sema::check::LocalId> {
        self.typed
            .locals
            .iter()
            .position(|l| l.span.start <= offset && offset < l.span.end)
            .map(noev_sema::check::LocalId::from_index)
    }

    fn definition(&self, offset: u32) -> Option<Span> {
        let ast = self.ast();
        // A type name in an annotation.
        for ty in ast.all_types() {
            if ty.span.start <= offset
                && offset < ty.span.end
                && let TypeKind::Path(path) = ty.kind
                && let [name] = ast.list(path)
                && let Some(span) = self.struct_named(*name)
            {
                return Some(span);
            }
        }
        if let Some((s, variant, name)) = self.field_named_at(offset) {
            return self.field_decl(s, variant, name)?.1;
        }
        if let Some(local) = self.local_declared_at(offset) {
            return Some(self.typed.local(local).span);
        }
        if let Some((s, index)) = self.variant_pattern_at(offset) {
            return self.variant_span(s, index);
        }
        let expr = self.expr_at(offset)?;
        if let Some(f) = self.called(expr) {
            return Some(ast.function(f).name_span);
        }
        if let Some(Callee::Variant(s, index)) = self.callee(expr) {
            return self.variant_span(s, index);
        }
        match ast.expr(expr).kind {
            // A variable, or the name of a struct in a struct literal.
            ExprKind::Path(_) => match self.typed.res.get(expr.index())? {
                Res::Variant(s, index) => self.variant_span(*s, *index),
                Res::Const(item) => Some(self.typed.consts.get(item)?.name_span),
                _ => None,
            },
            ExprKind::Name(name) => match self.typed.res.get(expr.index())? {
                Res::Local(local) => Some(self.typed.local(*local).span),
                Res::Const(item) => Some(self.typed.consts.get(item)?.name_span),
                _ => self.struct_named(name),
            },
            ExprKind::Field { base, name } => {
                let ty = self
                    .typed
                    .types
                    .deref(*self.typed.expr_types.get(base.index())?);
                let TyKind::Struct(s) = *self.typed.types.kind(ty) else {
                    return None;
                };
                let def = &self.typed.types.structs[s.index()];
                self.field_of(def.span, name)
            }
            _ => None,
        }
    }

    /// The struct or enum a type annotation at `offset` names, with `Self` meaning the type
    /// whose method it is in.
    fn type_named_at(&self, offset: u32) -> Option<noev_syntax::Symbol> {
        let ast = self.ast();
        let ty = ast
            .all_types()
            .iter()
            .filter(|t| t.span.start <= offset && offset < t.span.end)
            .min_by_key(|t| t.span.end - t.span.start)?;
        let TypeKind::Path(path) = ty.kind else {
            return None;
        };
        let &[name] = ast.list(path) else { return None };
        if ast.name(name) != "Self" {
            return Some(name);
        }
        let (index, _) = ast
            .all_fns()
            .iter()
            .enumerate()
            .find(|(_, f)| f.span.start <= offset && offset < f.span.end)?;
        let owner = self.typed.fns.get(index)?.owner?;
        Some(self.typed.types.structs[owner.index()].name)
    }

    /// Where variant `index` of the enum `s` is declared.
    fn variant_span(&self, s: noev_sema::ty::StructId, index: u32) -> Option<Span> {
        let def = &self.typed.types.structs[s.index()];
        let span = def.variants.as_ref()?.get(index as usize)?.span;
        (span != Span::default()).then_some(span)
    }

    /// The enum and variant a variant pattern at `offset` names.
    fn variant_pattern_at(&self, offset: u32) -> Option<(noev_sema::ty::StructId, u32)> {
        let ast = self.ast();
        ast.all_pats()
            .iter()
            .enumerate()
            .filter(|(_, p)| p.span.start <= offset && offset < p.span.end)
            .filter_map(|(i, p)| {
                let index = (*self.typed.pat_variants.get(i)?)?;
                let ty = self.typed.types.deref(self.typed.pat_types[i]);
                match *self.typed.types.kind(ty) {
                    TyKind::Struct(s) => Some((p.span.end - p.span.start, s, index)),
                    _ => None,
                }
            })
            .min_by_key(|&(len, ..)| len)
            .map(|(_, s, index)| (s, index))
    }

    /// Where the struct or enum called `name` is declared.
    fn struct_named(&self, name: noev_syntax::Symbol) -> Option<Span> {
        self.ast()
            .all_items()
            .iter()
            .find_map(|item| match item.kind {
                ItemKind::Struct {
                    name: n, name_span, ..
                }
                | ItemKind::Enum {
                    name: n, name_span, ..
                }
                | ItemKind::Type {
                    name: n, name_span, ..
                } if n == name => Some(name_span),
                _ => None,
            })
    }

    /// Where field `name` of the struct named at `struct_span` is declared.
    fn field_of(&self, struct_span: Span, name: noev_syntax::Symbol) -> Option<Span> {
        let ast = self.ast();
        ast.all_items().iter().find_map(|item| match item.kind {
            ItemKind::Struct {
                name_span, fields, ..
            } if name_span == struct_span => ast
                .list(fields)
                .iter()
                .find(|f| f.name == name)
                .map(|f| f.span),
            _ => None,
        })
    }

    #[allow(deprecated)] // `DocumentSymbol::deprecated` must still be given.
    fn symbols(&self) -> Vec<DocumentSymbol> {
        let ast = self.ast();
        let symbol =
            |name: String, detail: Option<String>, kind, span: Span, select: Span, children| {
                DocumentSymbol {
                    name,
                    detail,
                    kind,
                    tags: None,
                    deprecated: None,
                    range: self.range(span),
                    selection_range: self.range(select),
                    children,
                }
            };
        let function = |f: FnId, kind| {
            let decl = ast.function(f);
            symbol(
                ast.name(decl.name).to_string(),
                Some(self.signature(f)),
                kind,
                decl.span,
                decl.name_span,
                None,
            )
        };
        ast.list(ast.root)
            .iter()
            .filter(|&&item| self.in_file(ast.item(item).span))
            .filter_map(|&item| {
                let item = ast.item(item);
                match item.kind {
                    ItemKind::Fn(f) => Some(function(f, SymbolKind::FUNCTION)),
                    ItemKind::Type {
                        name,
                        name_span,
                        ty,
                    } => {
                        let span = ast.ty(ty).span;
                        let named = self.span_text(span).to_string();
                        Some(symbol(
                            ast.name(name).to_string(),
                            Some(named),
                            SymbolKind::TYPE_PARAMETER,
                            item.span,
                            name_span,
                            None,
                        ))
                    }
                    ItemKind::Const {
                        name,
                        name_span,
                        ty,
                        ..
                    } => {
                        let span = ast.ty(ty).span;
                        let ty_text = self.span_text(span).to_string();
                        Some(symbol(
                            ast.name(name).to_string(),
                            Some(ty_text),
                            SymbolKind::CONSTANT,
                            item.span,
                            name_span,
                            None,
                        ))
                    }
                    ItemKind::Enum {
                        name,
                        name_span,
                        variants,
                        methods,
                        ..
                    } => {
                        let mut children: Vec<DocumentSymbol> = ast
                            .list(variants)
                            .iter()
                            .map(|v| {
                                symbol(
                                    ast.name(v.name).to_string(),
                                    None,
                                    SymbolKind::ENUM_MEMBER,
                                    v.span,
                                    v.span,
                                    None,
                                )
                            })
                            .collect();
                        children.extend(
                            ast.list(methods)
                                .iter()
                                .map(|&m| function(m, SymbolKind::METHOD)),
                        );
                        Some(symbol(
                            ast.name(name).to_string(),
                            None,
                            SymbolKind::ENUM,
                            item.span,
                            name_span,
                            Some(children),
                        ))
                    }
                    ItemKind::Struct {
                        name,
                        name_span,
                        fields,
                        methods,
                        ..
                    } => {
                        let mut children: Vec<DocumentSymbol> = ast
                            .list(fields)
                            .iter()
                            .map(|f| {
                                symbol(
                                    ast.name(f.name).to_string(),
                                    None,
                                    SymbolKind::FIELD,
                                    f.span,
                                    f.span,
                                    None,
                                )
                            })
                            .collect();
                        children.extend(
                            ast.list(methods)
                                .iter()
                                .map(|&m| function(m, SymbolKind::METHOD)),
                        );
                        Some(symbol(
                            ast.name(name).to_string(),
                            None,
                            SymbolKind::STRUCT,
                            item.span,
                            name_span,
                            Some(children),
                        ))
                    }
                    _ => None,
                }
            })
            .collect()
    }
}

/// The position `offset` bytes into `text`, counted as the editor counts.
fn position_in(text: &str, offset: u32, utf8: bool) -> Position {
    let before = &text[..(offset as usize).min(text.len())];
    let line = before.matches('\n').count();
    let last = before.rfind('\n').map_or(before, |i| &before[i + 1..]);
    let character = if utf8 {
        last.len()
    } else {
        last.encode_utf16().count()
    };
    Position::new(line as u32, character as u32)
}

/// The file a `file:` URI names.
fn uri_path(uri: &Uri) -> Option<PathBuf> {
    let rest = uri.as_str().strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = rest.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    Some(PathBuf::from(String::from_utf8(decoded).ok()?))
}

/// The `file:` URI of `path`.
fn path_uri(path: &Path) -> Option<Uri> {
    let mut uri = String::from("file://");
    for byte in path.to_str()?.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.parse().ok()
}
