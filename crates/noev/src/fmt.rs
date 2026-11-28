//! Comment-preserving source formatter for Noev (`noev fmt`).
//!
//! Operates directly on the lexer token stream plus inter-token trivia (line breaks and
//! comments) so comments, doc comments, blank-line grouping, kets/bras, closures, and
//! generics are preserved losslessly and formatting is idempotent.

use noev_syntax::{TokenKind, lex};

/// Formats a Noev source file. Returns `Err` if the file has lexical errors.
pub fn format_source(source: &str) -> Result<String, String> {
    let lexed = lex(source);
    if !lexed.diagnostics.is_empty() {
        return Err(lexed.diagnostics[0].message.clone());
    }

    // Extract raw tokens (excluding synthetic `Newline` and `Eof`), along with any comments
    // and line breaks appearing in the gaps between tokens.
    #[derive(Clone, Debug)]
    enum Piece<'a> {
        Tok(TokenKind, &'a str),
        LineComment(&'a str),
        BlockComment(&'a str),
        Newline,
    }

    let mut pieces: Vec<Piece<'_>> = Vec::new();
    let mut cursor = 0usize;

    fn push_trivia<'a>(gap: &'a str, pieces: &mut Vec<Piece<'a>>) {
        let bytes = gap.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b' ' | b'\t' | b'\r' => i += 1,
                b'\n' => {
                    pieces.push(Piece::Newline);
                    i += 1;
                }
                b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                    pieces.push(Piece::LineComment(gap[start..i].trim_end()));
                }
                b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                    let start = i;
                    i += 2;
                    let mut depth = 1usize;
                    while i < bytes.len() && depth > 0 {
                        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                            depth += 1;
                            i += 2;
                        } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                            depth -= 1;
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    pieces.push(Piece::BlockComment(&gap[start..i]));
                }
                _ => i += 1,
            }
        }
    }

    for tok in &lexed.tokens {
        if matches!(tok.kind, TokenKind::Newline | TokenKind::Eof) {
            continue;
        }
        let start = tok.span.start as usize;
        let end = tok.span.end as usize;
        if start > cursor {
            push_trivia(&source[cursor..start], &mut pieces);
        }
        pieces.push(Piece::Tok(tok.kind, &source[start..end]));
        cursor = end;
    }
    if cursor < source.len() {
        push_trivia(&source[cursor..], &mut pieces);
    }

    // Split pieces into raw lines.
    let mut lines: Vec<Vec<Piece<'_>>> = vec![Vec::new()];
    for piece in pieces {
        if matches!(piece, Piece::Newline) {
            lines.push(Vec::new());
        } else {
            lines.last_mut().expect("non-empty").push(piece);
        }
    }
    // Trim leading/trailing blank lines.
    while lines.first().is_some_and(Vec::is_empty) {
        lines.remove(0);
    }
    while lines.last().is_some_and(Vec::is_empty) {
        lines.pop();
    }

    let mut out = String::with_capacity(source.len() + 64);
    let mut indent: usize = 0;
    let mut prev_blank = false;
    let mut angle_depth: usize = 0;

    for line in &lines {
        if line.is_empty() {
            if !prev_blank && !out.is_empty() {
                out.push('\n');
                prev_blank = true;
            }
            continue;
        }
        prev_blank = false;

        // Count leading closing delimiters to dedent this line.
        let mut leading_closes = 0usize;
        for p in line {
            match p {
                Piece::Tok(TokenKind::RBrace | TokenKind::RBracket | TokenKind::RParen, _) => {
                    leading_closes += 1;
                }
                _ => break,
            }
        }
        let line_indent = indent.saturating_sub(leading_closes);
        for _ in 0..line_indent {
            out.push_str("    ");
        }

        // Render tokens & inline comments on this line.
        let mut prev_tok: Option<(TokenKind, &str)> = None;
        let mut prev_was_comment = false;
        let mut in_use_line = false;
        let mut closure_pipes = false;
        let mut prev_prev_tok: Option<(TokenKind, &str)> = None;

        for (idx, piece) in line.iter().enumerate() {
            let next_tok = line[idx + 1..].iter().find_map(|p| match *p {
                Piece::Tok(k, t) => Some((k, t)),
                _ => None,
            });
            match *piece {
                Piece::LineComment(c) => {
                    if prev_tok.is_some() || prev_was_comment {
                        out.push(' ');
                    }
                    out.push_str(c);
                    prev_was_comment = true;
                }
                Piece::BlockComment(c) => {
                    if prev_tok.is_some() || prev_was_comment {
                        out.push(' ');
                    }
                    out.push_str(c);
                    prev_was_comment = true;
                }
                Piece::Tok(kind, text) => {
                    if prev_tok.is_none() && kind == TokenKind::Use {
                        in_use_line = true;
                    }
                    if let Some((pk, pt)) = prev_tok
                        && needs_space(
                            prev_prev_tok,
                            (pk, pt),
                            (kind, text),
                            next_tok,
                            angle_depth,
                            in_use_line,
                            closure_pipes,
                        )
                    {
                        out.push(' ');
                    } else if prev_was_comment {
                        out.push(' ');
                    }

                    // Track generic angle depth (`Foo<T>`, `fn f<T>`, `Vec::<Int>`).
                    if kind == TokenKind::Lt && is_generic_lt(prev_tok, next_tok) {
                        angle_depth += 1;
                    } else if kind == TokenKind::Gt && angle_depth > 0 {
                        angle_depth -= 1;
                    } else if kind == TokenKind::Shr && angle_depth >= 2 {
                        angle_depth -= 2;
                    }

                    // Track closure parameter pipes `|x, y|`.
                    if kind == TokenKind::Pipe {
                        if closure_pipes {
                            closure_pipes = false;
                        } else if is_closure_start(prev_tok) {
                            closure_pipes = true;
                        }
                    }

                    out.push_str(text);
                    prev_prev_tok = prev_tok;
                    prev_tok = Some((kind, text));
                    prev_was_comment = false;
                }
                Piece::Newline => {}
            }
        }
        out.push('\n');

        // Update indentation for subsequent lines.
        let mut opens = 0usize;
        let mut closes = 0usize;
        for p in line {
            if let Piece::Tok(k, _) = p {
                match k {
                    TokenKind::LBrace | TokenKind::LBracket | TokenKind::LParen => opens += 1,
                    TokenKind::RBrace | TokenKind::RBracket | TokenKind::RParen => {
                        if opens > 0 {
                            opens -= 1;
                        } else {
                            closes += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        indent = indent.saturating_sub(closes) + opens;
    }

    Ok(out)
}

fn is_generic_lt(prev: Option<(TokenKind, &str)>, next: Option<(TokenKind, &str)>) -> bool {
    let Some((pk, pt)) = prev else {
        return false;
    };
    if pk == TokenKind::ColonColon {
        return true;
    }
    if matches!(pk, TokenKind::Impl) {
        return true;
    }
    if pk == TokenKind::Ident {
        // Generic type/trait/fn name: either PascalCase, or `next` is `const` / PascalCase / `_`
        let is_pascal = pt.chars().next().is_some_and(char::is_uppercase);
        let next_looks_generic = next.is_some_and(|(nk, nt)| {
            nt == "const"
                || matches!(nk, TokenKind::Int | TokenKind::LBrace | TokenKind::SelfType)
                || (nk == TokenKind::Ident && nt.chars().next().is_some_and(char::is_uppercase))
        });
        return is_pascal || next_looks_generic;
    }
    false
}

fn is_closure_start(prev: Option<(TokenKind, &str)>) -> bool {
    match prev {
        None => true,
        Some((k, t)) => {
            matches!(
                k,
                TokenKind::LParen
                    | TokenKind::LBracket
                    | TokenKind::LBrace
                    | TokenKind::Comma
                    | TokenKind::Eq
                    | TokenKind::FatArrow
                    | TokenKind::Return
                    | TokenKind::Break
                    | TokenKind::Semi
            ) || (k == TokenKind::Ident && t == "mv")
        }
    }
}

fn is_unary_context(prev: Option<(TokenKind, &str)>) -> bool {
    match prev {
        None => true,
        Some((k, t)) => {
            matches!(
                k,
                TokenKind::LParen
                    | TokenKind::LBracket
                    | TokenKind::LBrace
                    | TokenKind::Comma
                    | TokenKind::Semi
                    | TokenKind::Colon
                    | TokenKind::Eq
                    | TokenKind::PlusEq
                    | TokenKind::MinusEq
                    | TokenKind::StarEq
                    | TokenKind::SlashEq
                    | TokenKind::PercentEq
                    | TokenKind::AmpEq
                    | TokenKind::PipeEq
                    | TokenKind::CaretEq
                    | TokenKind::ShlEq
                    | TokenKind::ShrEq
                    | TokenKind::Plus
                    | TokenKind::Minus
                    | TokenKind::Star
                    | TokenKind::Slash
                    | TokenKind::Percent
                    | TokenKind::Amp
                    | TokenKind::Pipe
                    | TokenKind::Caret
                    | TokenKind::Shl
                    | TokenKind::Shr
                    | TokenKind::EqEq
                    | TokenKind::NotEq
                    | TokenKind::Lt
                    | TokenKind::Le
                    | TokenKind::Gt
                    | TokenKind::Ge
                    | TokenKind::DotDot
                    | TokenKind::DotDotEq
                    | TokenKind::Arrow
                    | TokenKind::FatArrow
                    | TokenKind::Return
                    | TokenKind::Break
                    | TokenKind::If
                    | TokenKind::While
                    | TokenKind::In
                    | TokenKind::And
                    | TokenKind::Or
                    | TokenKind::Not
                    | TokenKind::Assert
            ) || (k == TokenKind::Ident && matches!(t, "ctrl" | "adj" | "mv"))
        }
    }
}

fn needs_space(
    prev_prev: Option<(TokenKind, &str)>,
    prev: (TokenKind, &str),
    cur: (TokenKind, &str),
    next: Option<(TokenKind, &str)>,
    angle_depth: usize,
    in_use_line: bool,
    closure_pipes: bool,
) -> bool {
    use TokenKind::*;
    let (pk, pt) = prev;
    let (ck, ct) = cur;

    // Never put space before these punctuation tokens.
    if matches!(
        ck,
        Comma | Semi | Colon | ColonColon | Dot | Question | RParen | RBracket | DotDot | DotDotEq
    ) {
        return false;
    }

    // Never put space after these prefix/delimiter tokens.
    if matches!(
        pk,
        LParen | LBracket | ColonColon | Dot | DotDot | DotDotEq | Tilde | Bang
    ) {
        return false;
    }

    // Unary minus: no space between `-` and its operand.
    if pk == Minus && is_unary_context(prev_prev) {
        return false;
    }

    // Closures: no space immediately inside `|...|`, and `||` stays tight.
    if closure_pipes && pk == Pipe {
        return false;
    }
    if closure_pipes && ck == Pipe {
        return false;
    }
    if pk == OrOr && matches!(ck, LParen | Ident | Int | Float | Ket | Str | LBrace) {
        return true;
    }

    // Generic `<` and `>`: no spaces inside `<...>`.
    if ck == Lt && is_generic_lt(Some(prev), next) {
        return false;
    }
    if pk == Lt && angle_depth > 0 {
        return false;
    }
    if matches!(ck, Gt | Shr) && angle_depth > 0 {
        return false;
    }

    // `{` and `}` spacing.
    if ck == LBrace {
        if in_use_line || matches!(pk, LParen | LBracket | LBrace | ColonColon) {
            return false;
        }
        return true;
    }
    if pk == LBrace {
        if ck == RBrace || in_use_line {
            return false;
        }
        return true;
    }
    if ck == RBrace {
        if in_use_line || pk == LBrace {
            return false;
        }
        return true;
    }

    // `(` after function/type/callable name has no space; after keywords has space.
    if ck == LParen {
        if matches!(
            pk,
            Ident | SelfType | SelfValue | RParen | RBracket | Gt | Question
        ) && !matches!(pt, "ctrl" | "adj" | "mv" | "rev" | "with" | "do" | "const")
        {
            return false;
        }
        return true;
    }

    // `[` for indexing has no space after operand; otherwise space.
    if ck == LBracket {
        if matches!(pk, Ident | RParen | RBracket | SelfValue | Ket)
            && !matches!(
                pt,
                "mv" | "ctrl" | "adj" | "with" | "do" | "rev" | "const" | "within"
            )
        {
            return false;
        }
        return true;
    }

    // `!` in `ctrl !q`: space before `!`, none after.
    if ck == Bang {
        return true;
    }

    // Everything else gets a single space.
    let _ = ct;
    true
}

#[cfg(test)]
mod tests {
    use super::format_source;

    #[test]
    fn formats_spacing_and_indentation() {
        let input = "fn   add(a:Int,b:Int)->Int{\nlet x=a+b\nreturn x\n}\n";
        let expected = "fn add(a: Int, b: Int) -> Int {\n    let x = a + b\n    return x\n}\n";
        let formatted = format_source(input).unwrap();
        assert_eq!(formatted, expected);
        // Idempotent:
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    #[test]
    fn preserves_comments_kets_generics_closures_and_ranges() {
        let input = "// leading comment\nuse std::collections::{Map,Set}\nfn demo<const N:Int>(r:mut [Qubit;N]){\nfor i in 0..=N{\nctrl !r[i]{r[i].x()} // inline\n}\nlet f=|x:Int| x+1\nlet q=|0>\n}\n";
        let formatted = format_source(input).unwrap();
        assert!(formatted.contains("// leading comment"));
        assert!(formatted.contains("use std::collections::{Map, Set}"));
        assert!(formatted.contains("fn demo<const N: Int>(r: mut [Qubit; N]) {"));
        assert!(formatted.contains("for i in 0..=N {"));
        assert!(formatted.contains("ctrl !r[i] { r[i].x() } // inline"));
        assert!(formatted.contains("let f = |x: Int| x + 1"));
        assert!(formatted.contains("let q = |0>"));
        // Idempotent and parses cleanly:
        assert_eq!(format_source(&formatted).unwrap(), formatted);
        let diags = noev_syntax::parse(&formatted).diagnostics;
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn examples_are_idempotent_and_parse_after_formatting() {
        let examples_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        for entry in std::fs::read_dir(&examples_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("nv") {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            let once = format_source(&src).unwrap();
            let twice = format_source(&once).unwrap();
            assert_eq!(once, twice, "not idempotent on {}", path.display());
            let diags = noev_syntax::parse(&once).diagnostics;
            assert!(
                diags.is_empty(),
                "formatted {} failed to parse: {diags:?}\n---\n{once}",
                path.display()
            );
        }
    }
}
