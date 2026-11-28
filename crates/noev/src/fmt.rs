//! Comment-preserving source formatter for Noev (`noev fmt`).
//!
//! Operates directly on the lexer token stream plus inter-token trivia (line breaks and
//! comments) so comments, doc comments, blank-line grouping, kets/bras, closures, and
//! generics are preserved losslessly and formatting is idempotent.

use noev_syntax::{TokenKind, lex, parse};

/// Formats a Noev source file. Returns `Err` if the file has lexical errors or if the
/// formatted output fails syntax verification.
pub fn format_source(source: &str) -> Result<String, String> {
    let lexed = lex(source);
    if !lexed.diagnostics.is_empty() {
        return Err(lexed.diagnostics[0].message.clone());
    }
    let orig_parses = parse(source).diagnostics.is_empty();

    // Extract raw tokens (excluding synthetic `Newline` and `Eof`), along with any comments,
    // line breaks, and whether there was horizontal whitespace immediately before each token.
    #[derive(Clone, Debug)]
    enum Piece<'a> {
        Tok(TokenKind, &'a str, bool),
        LineComment(&'a str),
        BlockComment(&'a str),
        Newline,
    }

    let mut pieces: Vec<Piece<'_>> = Vec::new();
    let mut cursor = 0usize;

    fn push_trivia<'a>(gap: &'a str, pieces: &mut Vec<Piece<'a>>) -> bool {
        let bytes = gap.as_bytes();
        let mut i = 0;
        let mut had_space = false;
        while i < bytes.len() {
            match bytes[i] {
                b' ' | b'\t' | b'\r' => {
                    had_space = true;
                    i += 1;
                }
                b'\n' => {
                    pieces.push(Piece::Newline);
                    had_space = false;
                    i += 1;
                }
                b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                    pieces.push(Piece::LineComment(gap[start..i].trim_end()));
                    had_space = false;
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
                    had_space = true;
                }
                _ => i += 1,
            }
        }
        had_space
    }

    for tok in &lexed.tokens {
        if matches!(tok.kind, TokenKind::Newline | TokenKind::Eof) {
            continue;
        }
        let start = tok.span.start as usize;
        let end = tok.span.end as usize;
        let had_space = if start > cursor {
            push_trivia(&source[cursor..start], &mut pieces)
        } else {
            false
        };
        pieces.push(Piece::Tok(tok.kind, &source[start..end], had_space));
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
                Piece::Tok(TokenKind::RBrace | TokenKind::RBracket | TokenKind::RParen, _, _) => {
                    leading_closes += 1;
                }
                _ => break,
            }
        }
        let line_indent = indent.saturating_sub(leading_closes);
        for _ in 0..line_indent {
            out.push_str("    ");
        }

        // Collect tokens on this line for lookahead.
        let line_toks: Vec<(TokenKind, &str, bool)> = line
            .iter()
            .filter_map(|p| match *p {
                Piece::Tok(k, t, sp) => Some((k, t, sp)),
                _ => None,
            })
            .collect();

        let mut tok_pos = 0usize;
        let mut prev_tok: Option<(TokenKind, &str)> = None;
        let mut prev_prev_tok: Option<(TokenKind, &str)> = None;
        let mut prev_was_comment = false;
        let mut prev_closed_generic = false;
        let mut prev_closed_closure = false;
        let mut in_use_line = false;
        let mut closure_pipes = false;
        let mut braket_depth: usize = 0;

        for piece in line {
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
                Piece::Tok(kind, text, had_space) => {
                    let next_tok = line_toks.get(tok_pos + 1).map(|&(k, t, _)| (k, t));
                    if prev_tok.is_none() && kind == TokenKind::Use {
                        in_use_line = true;
                    }

                    // Detect bra/braket openers:
                    // - `<prep|...>` starts with `Lt` in unary context (when closed by `|` or `>` on this line).
                    // - `<0|...>` starts with `Bra` when followed by `|`..`>` or an immediate ket tail (`<+|->`, `<0|1>`).
                    let starts_braket_lt = kind == TokenKind::Lt
                        && is_unary_context(prev_tok)
                        && has_braket_close(&line_toks[tok_pos + 1..]);
                    let starts_braket_bra = kind == TokenKind::Bra
                        && (line_toks
                            .get(tok_pos + 1)
                            .is_some_and(|&(_, _, next_sp)| !next_sp)
                            || has_braket_close(&line_toks[tok_pos + 1..]));

                    let opens_generic = !starts_braket_lt
                        && kind == TokenKind::Lt
                        && is_generic_lt(prev_prev_tok, prev_tok, next_tok);

                    let closes_braket = braket_depth > 0
                        && matches!(kind, TokenKind::Gt | TokenKind::Arrow)
                        && (kind == TokenKind::Gt
                            || prev_tok.is_some_and(|(pk, _)| pk == TokenKind::Bra));

                    if let Some((pk, pt)) = prev_tok {
                        let space = if braket_depth > 0 {
                            needs_space_in_braket(
                                prev_prev_tok,
                                (pk, pt),
                                (kind, text, had_space),
                                closes_braket,
                            )
                        } else if pk == TokenKind::Bra && !had_space {
                            false
                        } else {
                            needs_space(
                                prev_prev_tok,
                                (pk, pt),
                                (kind, text),
                                angle_depth,
                                opens_generic,
                                prev_closed_generic,
                                in_use_line,
                                closure_pipes,
                            )
                        };
                        if space {
                            out.push(' ');
                        }
                    } else if prev_was_comment {
                        out.push(' ');
                    }

                    // Update braket / generic / closure tracking after deciding spacing.
                    let mut closed_generic = false;
                    let mut closed_closure = false;

                    if starts_braket_lt || starts_braket_bra {
                        braket_depth += 1;
                    } else if closes_braket {
                        braket_depth -= 1;
                    } else if opens_generic {
                        angle_depth += 1;
                    } else if kind == TokenKind::Gt && angle_depth > 0 {
                        angle_depth -= 1;
                        closed_generic = true;
                    } else if kind == TokenKind::Shr && angle_depth >= 2 {
                        angle_depth -= 2;
                        closed_generic = true;
                    }

                    if braket_depth == 0 && kind == TokenKind::Pipe {
                        if closure_pipes {
                            closure_pipes = false;
                            closed_closure = true;
                        } else if (is_closure_start(prev_tok) || prev_closed_closure)
                            && looks_like_closure_pipes(&line_toks[tok_pos + 1..])
                        {
                            closure_pipes = true;
                        }
                    }

                    out.push_str(text);
                    prev_prev_tok = prev_tok;
                    prev_tok = Some((kind, text));
                    prev_was_comment = false;
                    prev_closed_generic = closed_generic;
                    prev_closed_closure = closed_closure;
                    tok_pos += 1;
                }
                Piece::Newline => {}
            }
        }
        out.push('\n');

        // Reset generic angle depth across lines unless the line clearly continues a header.
        if !line_toks
            .last()
            .is_some_and(|&(k, _, _)| matches!(k, TokenKind::Comma | TokenKind::Lt))
        {
            angle_depth = 0;
        }

        // Update indentation for subsequent lines.
        let mut opens = 0usize;
        let mut closes = 0usize;
        for p in line {
            if let Piece::Tok(k, _, _) = p {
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

    // Safety check: refuse to return formatted output if it breaks parsing or alters non-trivia tokens.
    let new_lexed = lex(&out);
    if !new_lexed.diagnostics.is_empty() {
        return Err(format!(
            "formatter produced invalid tokens ({}); refusing to modify source",
            new_lexed.diagnostics[0].message
        ));
    }
    let orig_tokens: Vec<&str> = lexed
        .tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Newline | TokenKind::Eof))
        .map(|t| &source[t.span.start as usize..t.span.end as usize])
        .collect();
    let new_tokens: Vec<&str> = new_lexed
        .tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Newline | TokenKind::Eof))
        .map(|t| &out[t.span.start as usize..t.span.end as usize])
        .collect();
    if orig_tokens != new_tokens {
        return Err("formatter altered non-trivia tokens; refusing to modify source".into());
    }
    if orig_parses {
        let reparsed = parse(&out);
        if !reparsed.diagnostics.is_empty() {
            return Err(format!(
                "formatter produced invalid syntax ({}); refusing to modify source",
                reparsed.diagnostics[0].message
            ));
        }
    }

    Ok(out)
}

/// Whether `rest` contains a matching `>` (or `->` after `<+|`) on the same line, indicating
/// an overlap/amplitude/expectation expression `<...|...>` rather than a `<` comparison.
fn has_braket_close(rest: &[(TokenKind, &str, bool)]) -> bool {
    let mut paren = 0usize;
    let mut saw_pipe = false;
    for &(k, _, _) in rest {
        match k {
            TokenKind::LParen | TokenKind::LBracket => paren += 1,
            TokenKind::RParen | TokenKind::RBracket => paren = paren.saturating_sub(1),
            TokenKind::Pipe if paren == 0 => saw_pipe = true,
            TokenKind::Gt if paren == 0 => return true,
            TokenKind::Semi | TokenKind::LBrace | TokenKind::RBrace if paren == 0 => return false,
            _ => {}
        }
    }
    saw_pipe && false
}

fn needs_space_in_braket(
    prev_prev: Option<(TokenKind, &str)>,
    prev: (TokenKind, &str),
    cur: (TokenKind, &str, bool),
    closes_braket: bool,
) -> bool {
    use TokenKind::*;
    let (pk, pt) = prev;
    let (ck, _, had_space) = cur;
    if closes_braket {
        return false;
    }
    // Opening `<` or `Bra` followed tightly by its state/prep: preserve original adjacency.
    if pk == Lt && is_unary_context(prev_prev) {
        return false;
    }
    if pk == Bra {
        return had_space;
    }
    // Preserve adjacency around `|` (so `<bell()|bell()>`, `<bell()|00>`, `<0| X(0) |1>` stay valid).
    if pk == Pipe || ck == Pipe {
        return had_space;
    }
    // Preserve tight ket-label groupings like `(+i)` / `(-i)`.
    if matches!(pk, LParen | Plus | Minus) && !had_space {
        return false;
    }
    if ck == RParen {
        return false;
    }
    if matches!(ck, Comma | Colon | ColonColon | Dot | RBracket | RParen) {
        return false;
    }
    if matches!(pk, LParen | LBracket | ColonColon | Dot | Tilde | Bang) {
        return false;
    }
    if ck == LParen
        && matches!(pk, Ident | SelfType | SelfValue | RParen | RBracket)
        && !matches!(pt, "ctrl" | "adj" | "mv" | "rev" | "with" | "do" | "const")
    {
        return false;
    }
    if ck == LBracket && matches!(pk, Ident | RParen | RBracket | SelfValue | Ket) {
        return false;
    }
    if pk == Minus && is_unary_context(prev_prev) {
        return false;
    }
    true
}

/// Checks whether a `|` starts a closure parameter list (`|x, y: Int|`) rather than a match
/// arm pattern (`| 1 | 2 =>`) or bitwise OR (`a | b`).
fn looks_like_closure_pipes(rest: &[(TokenKind, &str, bool)]) -> bool {
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    for (i, &(k, _, _)) in rest.iter().enumerate() {
        match k {
            TokenKind::Pipe if angle == 0 && paren == 0 && bracket == 0 => {
                // Match arms end with `=>` after patterns (`| A | B =>`).
                let next_is_fat_arrow = rest
                    .get(i + 1)
                    .is_some_and(|&(nk, _, _)| nk == TokenKind::FatArrow);
                if next_is_fat_arrow {
                    return false;
                }
                // Check if a `=>` appears at top level later before any `{`, indicating a match arm.
                for &(lk, _, _) in &rest[i + 1..] {
                    if lk == TokenKind::FatArrow {
                        return false;
                    }
                    if matches!(lk, TokenKind::LBrace | TokenKind::Semi) {
                        break;
                    }
                }
                return true;
            }
            TokenKind::Lt => angle += 1,
            TokenKind::Gt => angle = angle.saturating_sub(1),
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::FatArrow | TokenKind::Semi | TokenKind::LBrace | TokenKind::RBrace
                if angle == 0 && paren == 0 && bracket == 0 =>
            {
                return false;
            }
            _ => {}
        }
    }
    false
}

fn is_generic_lt(
    prev_prev: Option<(TokenKind, &str)>,
    prev: Option<(TokenKind, &str)>,
    next: Option<(TokenKind, &str)>,
) -> bool {
    let Some((pk, pt)) = prev else {
        return false;
    };
    if matches!(pk, TokenKind::ColonColon | TokenKind::Impl) {
        return true;
    }
    if pk == TokenKind::Ident {
        // Explicit generic declaration header: `fn foo<T>`, `struct Bar<T>`, `enum Baz<T>`, `trait Q<T>`, `type A<T>`.
        if let Some((ppk, _)) = prev_prev
            && matches!(
                ppk,
                TokenKind::Fn
                    | TokenKind::Struct
                    | TokenKind::Enum
                    | TokenKind::Trait
                    | TokenKind::Type
            )
        {
            return true;
        }
        // PascalCase type name (`Vec<T>`, `Option<Int>`, `Reg<4>`, `Oracle<N>`), excluding
        // ALL-CAPS const parameter comparisons like `N < 10` or `K < N`.
        let is_pascal_type =
            pt.chars().next().is_some_and(char::is_uppercase) && pt.chars().any(char::is_lowercase);
        if is_pascal_type {
            return next.is_some_and(|(nk, nt)| {
                nt == "const"
                    || matches!(
                        nk,
                        TokenKind::Int
                            | TokenKind::LBrace
                            | TokenKind::LBracket
                            | TokenKind::LParen
                            | TokenKind::SelfType
                            | TokenKind::Ref
                            | TokenKind::Mut
                            | TokenKind::Ident
                    )
            });
        }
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
                    | TokenKind::Arrow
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
                    | TokenKind::AndAnd
                    | TokenKind::OrOr
                    | TokenKind::Not
                    | TokenKind::Assert
                    | TokenKind::Bra
            ) || (k == TokenKind::Ident && matches!(t, "ctrl" | "adj" | "mv"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn needs_space(
    prev_prev: Option<(TokenKind, &str)>,
    prev: (TokenKind, &str),
    cur: (TokenKind, &str),
    angle_depth: usize,
    opens_generic: bool,
    prev_closed_generic: bool,
    in_use_line: bool,
    closure_pipes: bool,
) -> bool {
    use TokenKind::*;
    let (pk, pt) = prev;
    let (ck, ct) = cur;

    // `Foo { a, .. }` keeps a space before `..` after `,` or `{`.
    if matches!(ck, DotDot | DotDotEq) {
        return matches!(pk, Comma | LBrace);
    }

    // Never put space before these punctuation tokens.
    if matches!(
        ck,
        Comma | Semi | Colon | ColonColon | Dot | Question | RParen | RBracket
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

    // Closures: no space immediately inside `|...|`, and `||` gets a space before its body.
    if closure_pipes && pk == Pipe {
        return false;
    }
    if closure_pipes && ck == Pipe {
        return false;
    }
    if pk == OrOr
        && matches!(
            ck,
            LParen | Ident | Int | Float | Ket | Str | LBrace | Minus
        )
    {
        return true;
    }

    // Generic `<` and `>`: no spaces inside `<...>`.
    if opens_generic {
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

    // `(` after function/type/callable name (or closed generic `foo::<Int>(x)`) has no space.
    if ck == LParen {
        if (matches!(
            pk,
            Ident | SelfType | SelfValue | RParen | RBracket | Question
        ) || prev_closed_generic)
            && !matches!(pt, "ctrl" | "adj" | "mv" | "rev" | "with" | "do" | "const")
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
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    #[test]
    fn preserves_comments_kets_generics_closures_and_ranges() {
        let input = "// leading comment\nuse std::collections::{Map,Set}\nfn demo<const N:Int>(r:mut [Qubit;N]){\nfor i in 0..=N{\nctrl !r[i]{r[i].x()} // inline\n}\nlet f=|x:Int| x+1\nlet g=|| -1\nlet q=|0>\nlet cmp=i<N and a>(b+c)\n}\n";
        let formatted = format_source(input).unwrap();
        assert!(formatted.contains("// leading comment"));
        assert!(formatted.contains("use std::collections::{Map, Set}"));
        assert!(formatted.contains("fn demo<const N: Int>(r: mut [Qubit; N]) {"));
        assert!(formatted.contains("for i in 0..=N {"));
        assert!(formatted.contains("ctrl !r[i] { r[i].x() } // inline"));
        assert!(formatted.contains("let f = |x: Int| x + 1"));
        assert!(formatted.contains("let g = || -1"));
        assert!(formatted.contains("let q = |0>"));
        assert!(formatted.contains("let cmp = i < N and a > (b + c)"));
        assert_eq!(format_source(&formatted).unwrap(), formatted);
        let diags = noev_syntax::parse(&formatted).diagnostics;
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn preserves_bras_and_amplitudes() {
        let input = "fn f() {\n    assert <+|-> == 0.0 + 0.0i\n    assert (<bell()|bell()> - 1.0).abs() < 1e-12\n    assert <bell()|11> == <bell()|00>\n    assert (<phased()|(+i)> - 1.0).abs() < 1e-12\n    assert <0| X(0) |1>.re() == 1.0\n    let ok = <+| mv q\n}\n";
        let formatted = format_source(input).unwrap();
        assert!(formatted.contains("<+|->"), "{formatted}");
        assert!(formatted.contains("<bell()|bell()>"), "{formatted}");
        assert!(
            formatted.contains("<bell()|11> == <bell()|00>"),
            "{formatted}"
        );
        assert!(formatted.contains("<phased()|(+i)>"), "{formatted}");
        assert!(formatted.contains("<0| X(0) |1>"), "{formatted}");
        assert!(formatted.contains("<+| mv q"), "{formatted}");
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    #[test]
    fn corpus_examples_pass_and_run_are_idempotent_and_parse() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for rel in ["examples", "tests/ui/pass", "tests/run"] {
            let dir = root.join(rel);
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|e| e.to_str()) != Some("nv") {
                    continue;
                }
                let src = std::fs::read_to_string(&path).unwrap();
                let once = format_source(&src)
                    .unwrap_or_else(|e| panic!("failed to format {}: {e}", path.display()));
                let twice = format_source(&once)
                    .unwrap_or_else(|e| panic!("second format failed on {}: {e}", path.display()));
                assert_eq!(once, twice, "not idempotent on {}", path.display());
            }
        }
    }
}
