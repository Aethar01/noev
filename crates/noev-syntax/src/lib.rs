//! Lexer, parser and syntax tree for Noev source files.
//!
//! Implements `spec/grammar.md`.

pub mod ast;
pub mod diagnostic;
pub mod lexer;
pub mod parser;
pub mod source;
pub mod span;
pub mod state;
pub mod symbol;
pub mod token;

pub use ast::Ast;
pub use diagnostic::{Applicability, Diagnostic, Severity, Suggestion, TextEdit};
pub use lexer::{Lexed, lex, lex_at};
pub use parser::{Parsed, parse, parse_at, parse_module};
pub use source::{FileId, SourceFile, SourceMap, TooLarge};
pub use span::Span;
pub use symbol::{FxHashMap, Interner, Symbol};
pub use token::{Token, TokenKind};
