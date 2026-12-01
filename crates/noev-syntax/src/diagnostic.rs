//! Errors and warnings reported by every phase of the compiler.

use crate::span::Span;

/// How serious a diagnostic is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// The program is rejected.
    Error,
    /// The program is accepted, but something looks wrong.
    Warning,
}

/// How safe a [`Suggestion`] is to apply automatically (e.g. via `noev check --fix`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applicability {
    /// Safe to apply automatically without changing the programmer's intent.
    MachineApplicable,
    /// A plausible fix that still requires human or agent judgment.
    MaybeIncorrect,
}

/// A single span replacement within a [`SourceMap`](crate::SourceMap).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    /// Byte span in the source map to replace (`start == end` for pure insertion).
    pub span: Span,
    /// Replacement text.
    pub replacement: String,
}

/// A structured fix attached to a [`Diagnostic`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    /// Human-readable description of the fix.
    pub message: String,
    /// Whether this fix can be applied automatically.
    pub applicability: Applicability,
    /// Non-overlapping edits that together perform the fix.
    pub edits: Vec<TextEdit>,
}

/// A message about a span of source code, with optional extra labels, help, and structured fixes.
#[derive(Clone, Debug, PartialEq)]
pub struct Diagnostic {
    /// Error or warning.
    pub severity: Severity,
    /// The spec's error code, such as `N001`, when there is one.
    pub code: Option<&'static str>,
    /// What is wrong.
    pub message: String,
    /// Where it is wrong.
    pub span: Span,
    /// Other spans that explain the problem.
    pub labels: Vec<(Span, String)>,
    /// How to fix it.
    pub help: Option<String>,
    /// Structured fix suggestions for CLI JSON, `noev check --fix`, and LSP code actions.
    pub suggestions: Vec<Suggestion>,
}

impl Diagnostic {
    /// An error at `span`.
    pub fn error(span: Span, message: impl Into<String>) -> Self {
        Diagnostic {
            severity: Severity::Error,
            code: None,
            message: message.into(),
            span,
            labels: Vec::new(),
            help: None,
            suggestions: Vec::new(),
        }
    }

    /// Sets the error code.
    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = Some(code);
        self
    }

    /// Adds a label on another span.
    pub fn with_label(mut self, span: Span, message: impl Into<String>) -> Self {
        self.labels.push((span, message.into()));
        self
    }

    /// Sets the help text.
    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    /// Attaches a single-edit structured suggestion.
    pub fn with_suggestion(
        mut self,
        message: impl Into<String>,
        applicability: Applicability,
        span: Span,
        replacement: impl Into<String>,
    ) -> Self {
        self.suggestions.push(Suggestion {
            message: message.into(),
            applicability,
            edits: vec![TextEdit {
                span,
                replacement: replacement.into(),
            }],
        });
        self
    }

    /// Attaches a single-edit structured suggestion in place.
    pub fn push_suggestion(
        &mut self,
        message: impl Into<String>,
        applicability: Applicability,
        span: Span,
        replacement: impl Into<String>,
    ) -> &mut Self {
        self.suggestions.push(Suggestion {
            message: message.into(),
            applicability,
            edits: vec![TextEdit {
                span,
                replacement: replacement.into(),
            }],
        });
        self
    }

    /// Attaches a multi-edit structured suggestion in place.
    pub fn push_edits(
        &mut self,
        message: impl Into<String>,
        applicability: Applicability,
        edits: Vec<TextEdit>,
    ) -> &mut Self {
        self.suggestions.push(Suggestion {
            message: message.into(),
            applicability,
            edits,
        });
        self
    }
}
