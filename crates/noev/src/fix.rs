//! Applying `MachineApplicable` structured diagnostic suggestions (`noev check --fix`).

use std::collections::BTreeMap;
use std::path::Path;

use noev_syntax::{Applicability, Diagnostic, SourceMap};

/// Outcome of one pass of applying machine-applicable diagnostic suggestions.
#[derive(Debug, Default)]
pub struct FixReport {
    /// Number of edits applied across all files.
    pub edits_applied: usize,
    /// Paths of files modified on disk (or virtual names in-memory).
    pub files_modified: Vec<String>,
}

/// Applies all non-overlapping `MachineApplicable` suggestions in `diagnostics` to `sources`,
/// returning a map of `file_index -> updated_text` and a summary report.
pub fn apply_in_memory(
    sources: &SourceMap,
    diagnostics: &[Diagnostic],
) -> (BTreeMap<usize, String>, FixReport) {
    // Group edits by file index: (local_start, local_end, replacement).
    let mut by_file: BTreeMap<usize, Vec<(usize, usize, String)>> = BTreeMap::new();
    for d in diagnostics {
        // Take the first MachineApplicable suggestion per diagnostic.
        let Some(suggestion) = d
            .suggestions
            .iter()
            .find(|s| s.applicability == Applicability::MachineApplicable && !s.edits.is_empty())
        else {
            continue;
        };
        for edit in &suggestion.edits {
            if edit.span.end < edit.span.start {
                continue;
            }
            let file_id = sources.find(edit.span.start);
            let file = sources.file(file_id);
            let local_start = edit.span.start.saturating_sub(file.start) as usize;
            let local_end = edit.span.end.saturating_sub(file.start) as usize;
            if local_end <= file.text.len()
                && file.text.is_char_boundary(local_start)
                && file.text.is_char_boundary(local_end)
            {
                by_file
                    .entry(file_id.index())
                    .or_default()
                    .push((local_start, local_end, edit.replacement.clone()));
            }
        }
    }

    let mut updated = BTreeMap::new();
    let mut report = FixReport::default();

    for (file_idx, mut edits) in by_file {
        let file = &sources.files()[file_idx];
        // Sort ascending to deduplicate and drop overlapping edits cleanly.
        edits.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        edits.dedup();

        let mut accepted: Vec<(usize, usize, String)> = Vec::with_capacity(edits.len());
        let mut last_end = 0usize;
        for edit in edits {
            // Reject overlapping spans, duplicate insertions at the same offset, and pure
            // insertions sitting right on the end boundary of a replacement edit (the next
            // `--fix` pass will re-check and place the insertion cleanly).
            if let Some(prev) = accepted.last() {
                if edit.0 < last_end
                    || (edit.0 == prev.0 && edit.1 == prev.1)
                    || (prev.0 < prev.1 && edit.0 == edit.1 && edit.0 == last_end)
                {
                    continue;
                }
            }
            last_end = edit.1;
            accepted.push(edit);
        }

        if accepted.is_empty() {
            continue;
        }

        let mut text = file.text.clone();
        // Apply from end to start so earlier byte offsets remain valid.
        for (start, end, replacement) in accepted.into_iter().rev() {
            text.replace_range(start..end, &replacement);
            report.edits_applied += 1;
        }
        if text != file.text {
            report.files_modified.push(file.name.clone());
            updated.insert(file_idx, text);
        }
    }

    (updated, report)
}

/// Applies all non-overlapping `MachineApplicable` suggestions and writes modified files to disk.
pub fn apply_to_disk(sources: &SourceMap, diagnostics: &[Diagnostic]) -> Result<FixReport, String> {
    let (updated, report) = apply_in_memory(sources, diagnostics);
    for (file_idx, text) in updated {
        let path = Path::new(&sources.files()[file_idx].name);
        std::fs::write(path, text)
            .map_err(|e| format!("cannot write `{}`: {e}", path.display()))?;
    }
    Ok(report)
}
