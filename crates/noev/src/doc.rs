//! Documentation generator (`noev doc`): extracts `///` doc comments and item declarations
//! from `.nv` files or packages into Markdown or standalone HTML.

use std::fmt::Write as _;
use std::path::Path;

use noev_syntax::ast::{ItemKind, Vis};
use noev_syntax::{Ast, SourceFile, SourceMap, Span};

/// Output format for `noev doc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocFormat {
    /// GitHub-flavored Markdown.
    Markdown,
    /// Standalone HTML page with embedded styling.
    Html,
}

#[derive(Debug)]
struct DocItem {
    kind: &'static str,
    name: String,
    signature: String,
    docs: String,
    members: Vec<(String, String)>,
}

/// Generates documentation for all source files in `sources` / `ast`.
pub fn generate(sources: &SourceMap, ast: &Ast, format: DocFormat) -> String {
    let mut sections: Vec<(String, Vec<DocItem>)> = Vec::new();
    for file in sources.files() {
        if !file.name.ends_with(".nv") {
            continue;
        }
        let items = extract_file_items(file, ast);
        sections.push((file.name.clone(), items));
    }
    match format {
        DocFormat::Markdown => render_markdown(&sections),
        DocFormat::Html => render_html(&sections),
    }
}

/// Writes generated documentation either to `out_dir` (`index.html` or `index.md`) or stdout.
pub fn write_docs(
    sources: &SourceMap,
    ast: &Ast,
    format: DocFormat,
    out_dir: Option<&Path>,
) -> Result<Option<std::path::PathBuf>, String> {
    let rendered = generate(sources, ast, format);
    if let Some(dir) = out_dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create `{}`: {e}", dir.display()))?;
        let filename = match format {
            DocFormat::Markdown => "index.md",
            DocFormat::Html => "index.html",
        };
        let path = dir.join(filename);
        std::fs::write(&path, rendered)
            .map_err(|e| format!("cannot write `{}`: {e}", path.display()))?;
        Ok(Some(path))
    } else {
        print!("{rendered}");
        Ok(None)
    }
}

fn extract_file_items(file: &SourceFile, ast: &Ast) -> Vec<DocItem> {
    let file_start = file.start;
    let file_end = file.start + file.text.len() as u32;
    let in_file = |s: Span| s != Span::default() && s.start >= file_start && s.end <= file_end;

    let mut out = Vec::new();
    for item in ast.all_items() {
        if !in_file(item.span) {
            continue;
        }
        let docs = leading_doc_comments(&file.text, (item.span.start - file_start) as usize);
        match item.kind {
            ItemKind::Fn(fn_id) => {
                let decl = ast.function(fn_id);
                if matches!(
                    decl.test,
                    noev_syntax::ast::TestKind::Pass | noev_syntax::ast::TestKind::Fail(_)
                ) {
                    continue;
                }
                let sig = extract_header(&file.text, item.span, file_start);
                out.push(DocItem {
                    kind: "fn",
                    name: ast.name(decl.name).to_string(),
                    signature: sig,
                    docs,
                    members: Vec::new(),
                });
            }
            ItemKind::Struct {
                name,
                fields,
                methods,
                ..
            } => {
                let sig = extract_header(&file.text, item.span, file_start);
                let mut members = Vec::new();
                for f in ast.list(fields) {
                    if in_file(f.span) {
                        let mdoc =
                            leading_doc_comments(&file.text, (f.span.start - file_start) as usize);
                        let msig = slice_trimmed(&file.text, f.span, file_start);
                        members.push((msig, mdoc));
                    }
                }
                for &m_id in ast.list(methods) {
                    let decl = ast.function(m_id);
                    if in_file(decl.span) {
                        let mdoc = leading_doc_comments(
                            &file.text,
                            (decl.span.start - file_start) as usize,
                        );
                        let msig = extract_header(&file.text, decl.span, file_start);
                        members.push((msig, mdoc));
                    }
                }
                out.push(DocItem {
                    kind: "struct",
                    name: ast.name(name).to_string(),
                    signature: sig,
                    docs,
                    members,
                });
            }
            ItemKind::Enum {
                name,
                variants,
                methods,
                ..
            } => {
                let sig = extract_header(&file.text, item.span, file_start);
                let mut members = Vec::new();
                for v in ast.list(variants) {
                    if in_file(v.span) {
                        let mdoc =
                            leading_doc_comments(&file.text, (v.span.start - file_start) as usize);
                        let msig = slice_trimmed(&file.text, v.span, file_start);
                        members.push((msig, mdoc));
                    }
                }
                for &m_id in ast.list(methods) {
                    let decl = ast.function(m_id);
                    if in_file(decl.span) {
                        let mdoc = leading_doc_comments(
                            &file.text,
                            (decl.span.start - file_start) as usize,
                        );
                        let msig = extract_header(&file.text, decl.span, file_start);
                        members.push((msig, mdoc));
                    }
                }
                out.push(DocItem {
                    kind: "enum",
                    name: ast.name(name).to_string(),
                    signature: sig,
                    docs,
                    members,
                });
            }
            ItemKind::Trait { name, fns, .. } => {
                let sig = extract_header(&file.text, item.span, file_start);
                let mut members = Vec::new();
                for &m_id in ast.list(fns) {
                    let decl = ast.function(m_id);
                    if in_file(decl.span) {
                        let mdoc = leading_doc_comments(
                            &file.text,
                            (decl.span.start - file_start) as usize,
                        );
                        let msig = extract_header(&file.text, decl.span, file_start);
                        members.push((msig, mdoc));
                    }
                }
                out.push(DocItem {
                    kind: "trait",
                    name: ast.name(name).to_string(),
                    signature: sig,
                    docs,
                    members,
                });
            }
            ItemKind::Type { name, .. } => {
                let sig = slice_trimmed(&file.text, item.span, file_start);
                out.push(DocItem {
                    kind: "type",
                    name: ast.name(name).to_string(),
                    signature: sig,
                    docs,
                    members: Vec::new(),
                });
            }
            ItemKind::Const { name, .. } => {
                let sig = slice_trimmed(&file.text, item.span, file_start);
                out.push(DocItem {
                    kind: "const",
                    name: ast.name(name).to_string(),
                    signature: sig,
                    docs,
                    members: Vec::new(),
                });
            }
            ItemKind::Error
            | ItemKind::Use(_)
            | ItemKind::Impl { .. }
            | ItemKind::ExternBlock(_) => {
                let _ = Vis::Private;
            }
        }
    }
    out
}

fn slice_trimmed(text: &str, span: Span, file_start: u32) -> String {
    let s = (span.start - file_start) as usize;
    let e = (span.end - file_start).min(text.len() as u32) as usize;
    text[s..e].trim().to_string()
}

fn extract_header(text: &str, span: Span, file_start: u32) -> String {
    let full = slice_trimmed(text, span, file_start);
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    for (idx, ch) in full.char_indices() {
        match ch {
            '<' => angle += 1,
            '>' => angle = angle.saturating_sub(1),
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            '[' => bracket += 1,
            ']' => bracket = bracket.saturating_sub(1),
            '{' if angle == 0 && paren == 0 && bracket == 0 => {
                return full[..idx].trim().to_string();
            }
            _ => {}
        }
    }
    full
}

fn leading_doc_comments(text: &str, offset: usize) -> String {
    let before = &text[..offset.min(text.len())];
    // Only attach doc comments if the declaration starts its own line (so single-line
    // `struct Pair { a: Int, b: Int }` fields don't inherit the struct's doc comment).
    let Some(nl) = before.rfind('\n') else {
        return String::new();
    };
    if !before[nl + 1..].trim().is_empty() {
        return String::new();
    }
    let before_line = &before[..nl];
    let mut lines: Vec<&str> = Vec::new();
    for line in before_line.lines().rev() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("///") {
            lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        } else {
            break;
        }
    }
    lines.reverse();
    lines.join("\n")
}

fn render_markdown(sections: &[(String, Vec<DocItem>)]) -> String {
    let mut out = String::new();
    for (file, items) in sections {
        let _ = writeln!(out, "# `{file}`\n");
        if items.is_empty() {
            let _ = writeln!(out, "_No documented items._\n");
            continue;
        }
        for item in items {
            let _ = writeln!(out, "## `{} {}`\n", item.kind, item.name);
            let _ = writeln!(out, "```noev\n{}\n```\n", item.signature);
            if !item.docs.is_empty() {
                let _ = writeln!(out, "{}\n", item.docs);
            }
            if !item.members.is_empty() {
                let _ = writeln!(out, "### Members\n");
                for (sig, doc) in &item.members {
                    let _ = writeln!(out, "- `{sig}`");
                    if !doc.is_empty() {
                        let _ = writeln!(out, "  {}", doc.replace('\n', "\n  "));
                    }
                }
                out.push('\n');
            }
        }
    }
    out
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn render_html(sections: &[(String, Vec<DocItem>)]) -> String {
    let mut out = String::from(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <title>Noev Documentation</title>\n\
         <style>\n\
         body{font-family:system-ui,-apple-system,sans-serif;max-width:52rem;margin:2rem auto;padding:0 1rem;line-height:1.6;color:#111;background:#fafafa}\n\
         pre,code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;background:#f0f0f4;border-radius:4px}\n\
         pre{padding:.75rem 1rem;overflow-x:auto}\n\
         code{padding:.1rem .3rem}\n\
         .item{border-top:1px solid #e2e2e8;padding-top:1rem;margin-top:1.5rem}\n\
         .kind{color:#4f46e5;font-weight:600}\n\
         </style>\n</head>\n<body>\n",
    );
    for (file, items) in sections {
        let _ = writeln!(out, "<h1><code>{}</code></h1>", escape_html(file));
        for item in items {
            let _ = writeln!(
                out,
                "<section class=\"item\"><h2><span class=\"kind\">{}</span> {}</h2>",
                item.kind,
                escape_html(&item.name)
            );
            let _ = writeln!(
                out,
                "<pre><code>{}</code></pre>",
                escape_html(&item.signature)
            );
            if !item.docs.is_empty() {
                let _ = writeln!(
                    out,
                    "<p>{}</p>",
                    escape_html(&item.docs).replace('\n', "<br>")
                );
            }
            if !item.members.is_empty() {
                out.push_str("<ul>\n");
                for (sig, doc) in &item.members {
                    let _ = write!(out, "<li><code>{}</code>", escape_html(sig));
                    if !doc.is_empty() {
                        let _ = write!(out, " — {}", escape_html(doc));
                    }
                    out.push_str("</li>\n");
                }
                out.push_str("</ul>\n");
            }
            out.push_str("</section>\n");
        }
    }
    out.push_str("</body>\n</html>\n");
    out
}
