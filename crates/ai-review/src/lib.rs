//! Pure Rope-based AI change attribution ledger, hunk accept/reject planning,
//! and line-anchored review comments.

use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Result};
use editor_core::{movement::Direction, Assoc, ChangeSet, Rope, Tendril, Transaction};
use stdx::rope::{RopeExt as _, LINE_TYPE};
use text_diff::{Hunk, LineDiff};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributionKind {
    DirectFsWrite,
    IndirectToolEdit {
        tool_call_id: Option<String>,
        command: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provenance {
    pub agent_label: String,
    pub session_id: String,
    pub turn_id: u64,
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommentId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewComment {
    pub id: CommentId,
    /// Zero-based half-open line range in the reviewed file.
    pub lines: Range<usize>,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct HunkRejection {
    pub base: Rope,
    pub hunk: Hunk,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileReviewSummary {
    pub path: PathBuf,
    pub hunk_count: usize,
    pub additions: usize,
    pub deletions: usize,
    pub created: bool,
    pub deleted: bool,
    pub comment_count: usize,
    pub overlap_with_human: bool,
    pub source_kind: AttributionKind,
    pub provenance: Provenance,
}

#[derive(Debug, Clone)]
pub struct AiFileRecord {
    /// Text before the AI's first unreviewed edit; `None` if AI created the file.
    pub baseline: Option<Rope>,
    /// Most recent AI-written snapshot (empty if deleted by AI).
    pub latest_ai: Rope,
    pub created_by_ai: bool,
    pub deleted_by_ai: bool,
    pub source_kind: AttributionKind,
    pub provenance: Provenance,
    pub comments: Vec<ReviewComment>,
    pub overlap_with_human: bool,
}

impl AiFileRecord {
    pub fn effective_base(&self) -> Rope {
        self.baseline.clone().unwrap_or_default()
    }
}

#[derive(Debug, Default)]
pub struct AiReviewLedger {
    records: BTreeMap<PathBuf, AiFileRecord>,
    next_comment_id: u64,
}

impl AiReviewLedger {
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn get(&self, path: &Path) -> Option<&AiFileRecord> {
        self.records.get(path)
    }

    pub fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.records.keys()
    }

    pub fn clear(&mut self) {
        self.records.clear();
    }

    /// Record an AI edit. Preserves the existing pre-AI `baseline` across multiple
    /// sequential edits so the review shows the cumulative AI delta.
    pub fn record_ai_write(
        &mut self,
        path: PathBuf,
        before: Option<Rope>,
        after: Option<Rope>,
        kind: AttributionKind,
        provenance: Provenance,
    ) {
        let deleted_by_ai = after.is_none();
        let after_rope = after.unwrap_or_default();

        match self.records.entry(path.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                let created_by_ai = before.is_none();
                // If neither created nor deleted and text is identical, skip empty record.
                if !created_by_ai && !deleted_by_ai && before.as_ref() == Some(&after_rope) {
                    return;
                }
                entry.insert(AiFileRecord {
                    baseline: before,
                    latest_ai: after_rope,
                    created_by_ai,
                    deleted_by_ai,
                    source_kind: kind,
                    provenance,
                    comments: Vec::new(),
                    overlap_with_human: false,
                });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let record = entry.get_mut();
                record.latest_ai = after_rope;
                record.deleted_by_ai = deleted_by_ai;
                record.source_kind = kind;
                record.provenance = provenance;
                if !record.created_by_ai
                    && !record.deleted_by_ai
                    && record.baseline.as_ref() == Some(&record.latest_ai)
                    && record.comments.is_empty()
                {
                    entry.remove();
                }
            }
        }
    }

    /// Compute current hunks between the pre-AI baseline and `current_text`.
    pub fn hunks_for(&self, path: &Path, current_text: &Rope) -> Vec<Hunk> {
        let Some(record) = self.records.get(path) else {
            return Vec::new();
        };
        let base = record.effective_base();
        LineDiff::new(base, current_text.clone()).hunks().collect()
    }

    /// Update comment anchors and rebase `baseline` for human edits that are
    /// disjoint from active AI hunks, keeping human typing out of the AI diff.
    pub fn on_human_edit(
        &mut self,
        path: &Path,
        old_text: &Rope,
        changes: &ChangeSet,
        new_text: &Rope,
    ) {
        if changes.is_empty() {
            return;
        }
        let Some(record) = self.records.get_mut(path) else {
            return;
        };

        map_comment_lines(&mut record.comments, old_text, changes, new_text);

        let base = record.effective_base();
        let hunks: Vec<Hunk> = LineDiff::new(base.clone(), old_text.clone())
            .hunks()
            .collect();

        if let Some(rebased) = try_rebase_baseline(&base, old_text, &hunks, changes) {
            record.baseline = Some(rebased);
            record.created_by_ai = false;
            if !record.deleted_by_ai
                && record.baseline.as_ref() == Some(new_text)
                && record.comments.is_empty()
            {
                self.records.remove(path);
            }
        } else {
            record.overlap_with_human = true;
        }
    }

    /// Accept one hunk by advancing the in-memory `baseline` to match `current_text`
    /// for that hunk. Never modifies Git or the live buffer.
    /// Returns `Ok(true)` if the file has no remaining pending changes and was cleared.
    pub fn accept_hunk(&mut self, path: &Path, current_text: &Rope, hunk_idx: usize) -> Result<bool> {
        let record = self
            .records
            .get_mut(path)
            .ok_or_else(|| anyhow::anyhow!("No pending AI changes for {}", path.display()))?;
        let base = record.effective_base();
        let hunks: Vec<Hunk> = LineDiff::new(base.clone(), current_text.clone())
            .hunks()
            .collect();
        let hunk = hunks
            .get(hunk_idx)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("AI hunk index {hunk_idx} out of range"))?;

        let new_base = apply_hunk_to_base(&base, current_text, &hunk)?;
        record.created_by_ai = false;
        record.deleted_by_ai = false;
        if &new_base == current_text && record.comments.is_empty() {
            self.records.remove(path);
            return Ok(true);
        }
        record.baseline = Some(new_base);
        Ok(false)
    }

    /// Accept all pending AI changes for `path`.
    pub fn accept_file(&mut self, path: &Path) -> bool {
        self.records.remove(path).is_some()
    }

    /// Prepare a single-hunk restoration plan `(base_rope, hunk)` compatible with
    /// `view::features::change_review::restore_hunks`.
    pub fn reject_hunk_plan(
        &self,
        path: &Path,
        current_text: &Rope,
        hunk_idx: usize,
    ) -> Result<HunkRejection> {
        let record = self
            .records
            .get(path)
            .ok_or_else(|| anyhow::anyhow!("No pending AI changes for {}", path.display()))?;
        let base = record.effective_base();
        let hunks: Vec<Hunk> = LineDiff::new(base.clone(), current_text.clone())
            .hunks()
            .collect();
        let hunk = hunks
            .get(hunk_idx)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("AI hunk index {hunk_idx} out of range"))?;
        Ok(HunkRejection { base, hunk })
    }

    /// Called after a hunk rejection transaction was applied to `current_text`.
    /// Removes the file record if `current_text` now matches `baseline`.
    pub fn reconcile_after_reject(&mut self, path: &Path, new_text: &Rope) {
        let Some(record) = self.records.get(path) else {
            return;
        };
        if !record.created_by_ai
            && record.baseline.as_ref() == Some(new_text)
            && record.comments.is_empty()
        {
            self.records.remove(path);
        }
    }

    /// Return `(baseline, created_by_ai)` for full-file rejection.
    pub fn reject_file_plan(&self, path: &Path) -> Option<(Option<Rope>, bool)> {
        self.records
            .get(path)
            .map(|r| (r.baseline.clone(), r.created_by_ai))
    }

    /// Add an inline review comment anchored to `lines` on a tracked (or open) file.
    /// Returns an error if `path` has no pending AI review record.
    pub fn add_comment(
        &mut self,
        path: &Path,
        lines: Range<usize>,
        body: impl Into<String>,
    ) -> Result<CommentId> {
        let record = self
            .records
            .get_mut(path)
            .ok_or_else(|| anyhow::anyhow!("No pending AI changes for {}", path.display()))?;
        let body = body.into();
        ensure!(!body.trim().is_empty(), "Comment body cannot be empty");
        self.next_comment_id += 1;
        let id = CommentId(self.next_comment_id);
        record.comments.push(ReviewComment { id, lines, body });
        Ok(id)
    }

    pub fn remove_comment(&mut self, path: &Path, id: CommentId) -> bool {
        let Some(record) = self.records.get_mut(path) else {
            return false;
        };
        let before = record.comments.len();
        record.comments.retain(|c| c.id != id);
        before != record.comments.len()
    }

    pub fn comments_for(&self, path: &Path) -> &[ReviewComment] {
        self.records
            .get(path)
            .map_or(&[], |record| record.comments.as_slice())
    }

    /// Drain comments (for `filter_path` or all files) and format them as structured
    /// feedback suitable for sending as an ACP follow-up prompt.
    pub fn take_formatted_feedback(&mut self, filter_path: Option<&Path>) -> Option<String> {
        let mut sections = Vec::new();
        let mut empty_paths = Vec::new();

        for (path, record) in &mut self.records {
            if let Some(target) = filter_path
                && path != target
            {
                continue;
            }
            if record.comments.is_empty() {
                continue;
            }
            let comments = std::mem::take(&mut record.comments);
            let mut block = format!("File: `{}`", path.display());
            for comment in comments {
                let start = comment.lines.start + 1;
                let end = comment.lines.end.max(start);
                if start == end {
                    block.push_str(&format!("\n- Line {start}: {}", comment.body));
                } else {
                    block.push_str(&format!("\n- Lines {start}-{end}: {}", comment.body));
                }
            }
            sections.push(block);
            if !record.created_by_ai
                && !record.deleted_by_ai
                && record.baseline.as_ref() == Some(&record.latest_ai)
            {
                empty_paths.push(path.clone());
            }
        }

        for path in empty_paths {
            self.records.remove(&path);
        }

        if sections.is_empty() {
            None
        } else {
            Some(format!(
                "Review feedback on your changes:\n\n{}",
                sections.join("\n\n")
            ))
        }
    }

    /// Summarize all pending AI-changed files using `text_lookup` (typically reading
    /// open buffers first, falling back to `latest_ai` when closed).
    pub fn summaries(&self, text_lookup: impl Fn(&Path) -> Option<Rope>) -> Vec<FileReviewSummary> {
        self.records
            .iter()
            .map(|(path, record)| {
                let current = if record.deleted_by_ai {
                    Rope::new()
                } else {
                    text_lookup(path).unwrap_or_else(|| record.latest_ai.clone())
                };
                let base = record.effective_base();
                let diff = LineDiff::new(base, current);
                let mut hunk_count = 0;
                let mut additions = 0;
                let mut deletions = 0;
                for hunk in diff.hunks() {
                    hunk_count += 1;
                    deletions += hunk.before.len();
                    additions += hunk.after.len();
                }
                FileReviewSummary {
                    path: path.clone(),
                    hunk_count,
                    additions,
                    deletions,
                    created: record.created_by_ai,
                    deleted: record.deleted_by_ai,
                    comment_count: record.comments.len(),
                    overlap_with_human: record.overlap_with_human,
                    source_kind: record.source_kind.clone(),
                    provenance: record.provenance.clone(),
                }
            })
            .collect()
    }

    /// Snapshot of `(path, latest_ai)` for deduplication against indirect VCS scans.
    pub fn direct_snapshots(&self) -> HashMap<PathBuf, Rope> {
        self.records
            .iter()
            .filter(|(_, r)| matches!(r.source_kind, AttributionKind::DirectFsWrite))
            .map(|(path, r)| (path.clone(), r.latest_ai.clone()))
            .collect()
    }
}

/// Apply one hunk's `after` lines from `current` onto `base`, returning the updated `base`.
pub fn apply_hunk_to_base(base: &Rope, current: &Rope, hunk: &Hunk) -> Result<Rope> {
    let base_start = base.line_to_char_idx(hunk.before.start as usize);
    let base_end = base.line_to_char_idx(hunk.before.end as usize);
    let after_start = current.line_to_char_idx(hunk.after.start as usize);
    let after_end = current.line_to_char_idx(hunk.after.end as usize);
    let replacement: Tendril = current.slice_chars(after_start..after_end).chunks().collect();
    let tx = Transaction::change(
        base,
        std::iter::once((
            base_start,
            base_end,
            (!replacement.is_empty()).then_some(replacement),
        )),
    );
    let mut updated = base.clone();
    ensure!(tx.apply(&mut updated), "Failed to apply AI hunk to baseline");
    Ok(updated)
}

/// Build an undoable [`Transaction`] restoring `hunk` from `base` into `current`.
pub fn restore_hunk_transaction(current: &Rope, base: &Rope, hunk: &Hunk) -> Result<Transaction> {
    let before_start = base.line_to_char_idx(hunk.before.start as usize);
    let before_end = base.line_to_char_idx(hunk.before.end as usize);
    let replacement: Tendril = base.slice_chars(before_start..before_end).chunks().collect();
    let after_start = current.line_to_char_idx(hunk.after.start as usize);
    let after_end = current.line_to_char_idx(hunk.after.end as usize);
    if after_start == after_end && replacement.is_empty() {
        bail!("Nothing to restore for empty hunk");
    }
    Ok(Transaction::change(
        current,
        std::iter::once((
            after_start,
            after_end,
            (!replacement.is_empty()).then_some(replacement),
        )),
    ))
}

fn map_comment_lines(
    comments: &mut [ReviewComment],
    old_text: &Rope,
    changes: &ChangeSet,
    new_text: &Rope,
) {
    let max_old_lines = old_text.len_lines(LINE_TYPE);
    let max_new_lines = new_text.len_lines(LINE_TYPE).saturating_sub(1);
    for comment in comments {
        let start_line = comment.lines.start.min(max_old_lines.saturating_sub(1));
        let end_line = comment.lines.end.clamp(start_line, max_old_lines);
        let start_char = old_text.line_to_char_idx(start_line);
        let end_char = old_text.line_to_char_idx(end_line);
        let mapped_start = changes.map_pos(start_char, Assoc::After);
        let mapped_end = changes.map_pos(end_char, Assoc::Before);
        let new_start = new_text
            .char_to_line_idx(mapped_start.min(new_text.len_chars()))
            .min(max_new_lines);
        let new_end = new_text
            .char_to_line_idx(mapped_end.min(new_text.len_chars()))
            .max(new_start);
        comment.lines = new_start..new_end;
    }
}

struct CharEdit {
    from: usize,
    to: usize,
    insert: Option<Tendril>,
}

fn collect_char_edits(changes: &ChangeSet) -> Vec<CharEdit> {
    use editor_core::Operation;

    let mut edits = Vec::new();
    let mut pos = 0usize;
    let ops = changes.changes();
    let mut i = 0;
    while i < ops.len() {
        match &ops[i] {
            Operation::Retain(n) => {
                pos += *n;
                i += 1;
            }
            Operation::Delete(n) => {
                let from = pos;
                let to = pos + *n;
                pos = to;
                let insert = match ops.get(i + 1) {
                    Some(Operation::Insert(text)) => {
                        i += 2;
                        Some(text.clone())
                    }
                    _ => {
                        i += 1;
                        None
                    }
                };
                edits.push(CharEdit { from, to, insert });
            }
            Operation::Insert(text) => {
                edits.push(CharEdit {
                    from: pos,
                    to: pos,
                    insert: Some(text.clone()),
                });
                i += 1;
            }
        }
    }
    edits
}

/// Attempt to translate all human edits in `changes` onto `base` if every edit falls
/// cleanly within an unchanged segment between AI `hunks`. Returns `None` on overlap.
fn try_rebase_baseline(
    base: &Rope,
    old_text: &Rope,
    hunks: &[Hunk],
    changes: &ChangeSet,
) -> Option<Rope> {
    let edits = collect_char_edits(changes);
    if edits.is_empty() {
        return Some(base.clone());
    }

    // Build unchanged segments `(base_start_char, old_start_char, old_end_char, prev_was_empty_after)`.
    let mut segments = Vec::with_capacity(hunks.len() + 1);
    let mut prev_before_end = 0usize;
    let mut prev_after_end = 0usize;
    let mut prev_empty_after = false;

    for hunk in hunks {
        let next_after_start = hunk.after.start as usize;
        segments.push((
            base.line_to_char_idx(prev_before_end),
            old_text.line_to_char_idx(prev_after_end),
            old_text.line_to_char_idx(next_after_start),
            prev_empty_after,
            true,
        ));
        prev_before_end = hunk.before.end as usize;
        prev_after_end = hunk.after.end as usize;
        prev_empty_after = hunk.after.start == hunk.after.end;
    }
    segments.push((
        base.line_to_char_idx(prev_before_end),
        old_text.line_to_char_idx(prev_after_end),
        old_text.len_chars(),
        prev_empty_after,
        false,
    ));

    let mut mapped = Vec::with_capacity(edits.len());
    for edit in edits {
        let mut found = None;
        for &(base_start, old_start, old_end, prev_empty_after, has_following_hunk) in &segments {
            let start_ok = if prev_empty_after {
                edit.from > old_start
            } else {
                edit.from >= old_start
            };
            let end_ok = if has_following_hunk {
                edit.to < old_end
            } else {
                edit.to <= old_end
            };
            if start_ok && end_ok {
                let mapped_from = base_start + (edit.from - old_start);
                let mapped_to = base_start + (edit.to - old_start);
                found = Some((mapped_from, mapped_to, edit.insert));
                break;
            }
        }
        mapped.push(found?);
    }

    let tx = Transaction::change(base, mapped.into_iter());
    let mut updated = base.clone();
    tx.apply(&mut updated).then_some(updated)
}

/// Find the hunk index containing `line` (zero-based) in `current_text`, or the next/prev
/// hunk if `direction` is given.
pub fn hunk_at_line(hunks: &[Hunk], line: usize) -> Option<usize> {
    hunks.iter().position(|hunk| {
        let start = hunk.after.start as usize;
        let end = hunk.after.end as usize;
        if start == end {
            line == start
        } else {
            (start..end).contains(&line)
        }
    })
}

pub fn adjacent_hunk(hunks: &[Hunk], line: usize, direction: Direction) -> Option<usize> {
    match direction {
        Direction::Forward => hunks.iter().position(|h| (h.after.start as usize) > line),
        Direction::Backward => hunks.iter().rposition(|h| (h.after.start as usize) < line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prov(turn_id: u64) -> Provenance {
        Provenance {
            agent_label: "test-agent".into(),
            session_id: "sess-1".into(),
            turn_id,
            tool_call_id: None,
        }
    }

    #[test]
    fn sequential_ai_writes_preserve_original_baseline() {
        let mut ledger = AiReviewLedger::default();
        let path = PathBuf::from("src/lib.rs");

        ledger.record_ai_write(
            path.clone(),
            Some(Rope::from("one\ntwo\nthree\n")),
            Some(Rope::from("one\nai-1\nthree\n")),
            AttributionKind::DirectFsWrite,
            prov(1),
        );
        ledger.record_ai_write(
            path.clone(),
            Some(Rope::from("one\nai-1\nthree\n")),
            Some(Rope::from("one\nai-2\nthree\n")),
            AttributionKind::DirectFsWrite,
            prov(2),
        );

        let rec = ledger.get(&path).unwrap();
        assert_eq!(rec.baseline.as_ref().unwrap(), "one\ntwo\nthree\n");
        assert_eq!(rec.latest_ai, "one\nai-2\nthree\n");

        // Reverting back to original clears the record.
        ledger.record_ai_write(
            path.clone(),
            Some(Rope::from("one\nai-2\nthree\n")),
            Some(Rope::from("one\ntwo\nthree\n")),
            AttributionKind::DirectFsWrite,
            prov(3),
        );
        assert!(ledger.get(&path).is_none());
    }

    #[test]
    fn disjoint_human_edits_rebase_baseline_without_polluting_ai_diff() {
        let mut ledger = AiReviewLedger::default();
        let path = PathBuf::from("main.rs");
        ledger.record_ai_write(
            path.clone(),
            Some(Rope::from("top\nold\nbottom\n")),
            Some(Rope::from("top\nai_line_1\nai_line_2\nbottom\n")),
            AttributionKind::DirectFsWrite,
            prov(1),
        );

        let old_text = Rope::from("top\nai_line_1\nai_line_2\nbottom\n");
        // Human edits line 0 ("top" -> "human_top") and line 3 ("bottom" -> "human_bottom").
        let tx = Transaction::change(
            &old_text,
            [
                (0, 3, Some("human_top".into())),
                (24, 30, Some("human_bottom".into())),
            ]
            .into_iter(),
        );
        let mut new_text = old_text.clone();
        assert!(tx.apply(&mut new_text));
        ledger.on_human_edit(&path, &old_text, tx.changes(), &new_text);

        let rec = ledger.get(&path).unwrap();
        assert!(!rec.overlap_with_human);
        assert_eq!(
            rec.baseline.as_ref().unwrap(),
            "human_top\nold\nhuman_bottom\n"
        );
        let hunks = ledger.hunks_for(&path, &new_text);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].before, 1..2);
        assert_eq!(hunks[0].after, 1..3);
    }

    #[test]
    fn overlapping_human_edit_preserves_baseline_and_flags_overlap() {
        let mut ledger = AiReviewLedger::default();
        let path = PathBuf::from("main.rs");
        ledger.record_ai_write(
            path.clone(),
            Some(Rope::from("top\nold\nbottom\n")),
            Some(Rope::from("top\nai\nbottom\n")),
            AttributionKind::DirectFsWrite,
            prov(1),
        );

        let old_text = Rope::from("top\nai\nbottom\n");
        let tx = Transaction::change(&old_text, std::iter::once((4, 6, Some("human_ai".into()))));
        let mut new_text = old_text.clone();
        assert!(tx.apply(&mut new_text));
        ledger.on_human_edit(&path, &old_text, tx.changes(), &new_text);

        let rec = ledger.get(&path).unwrap();
        assert!(rec.overlap_with_human);
        assert_eq!(rec.baseline.as_ref().unwrap(), "top\nold\nbottom\n");
    }

    #[test]
    fn hunk_accept_and_reject_cycle_clears_file_when_resolved() {
        let mut ledger = AiReviewLedger::default();
        let path = PathBuf::from("lib.rs");
        let base = Rope::from("a\nb\nc\nd\ne\nf\ng\nh\ni\n");
        let current = Rope::from("a\nAI1\nc\nd\ne\nf\ng\nAI2\ni\n");
        ledger.record_ai_write(
            path.clone(),
            Some(base),
            Some(current.clone()),
            AttributionKind::DirectFsWrite,
            prov(1),
        );

        assert_eq!(ledger.hunks_for(&path, &current).len(), 2);

        // Reject hunk 0 ("AI1" -> "b").
        let rejection = ledger.reject_hunk_plan(&path, &current, 0).unwrap();
        let tx = restore_hunk_transaction(&current, &rejection.base, &rejection.hunk).unwrap();
        let mut after_reject = current.clone();
        assert!(tx.apply(&mut after_reject));
        assert_eq!(after_reject, "a\nb\nc\nd\ne\nf\ng\nAI2\ni\n");
        ledger.reconcile_after_reject(&path, &after_reject);
        assert_eq!(ledger.hunks_for(&path, &after_reject).len(), 1);

        // Accept remaining hunk 0 ("AI2").
        let cleared = ledger.accept_hunk(&path, &after_reject, 0).unwrap();
        assert!(cleared);
        assert!(ledger.is_empty());
    }

    #[test]
    fn comments_map_across_edits_and_format_into_feedback() {
        let mut ledger = AiReviewLedger::default();
        let path = PathBuf::from("foo.rs");
        let text = Rope::from("line0\nline1\nline2\nline3\n");
        ledger.record_ai_write(
            path.clone(),
            Some(Rope::from("line0\norig\nline2\nline3\n")),
            Some(text.clone()),
            AttributionKind::DirectFsWrite,
            prov(1),
        );
        ledger
            .add_comment(&path, 2..3, "Rename this variable")
            .unwrap();

        // Insert a line at line 0.
        let tx = Transaction::change(&text, std::iter::once((0, 0, Some("new_top\n".into()))));
        let mut new_text = text.clone();
        assert!(tx.apply(&mut new_text));
        ledger.on_human_edit(&path, &text, tx.changes(), &new_text);

        let comments = ledger.comments_for(&path);
        assert_eq!(comments[0].lines, 3..4);

        let feedback = ledger.take_formatted_feedback(None).unwrap();
        assert!(feedback.contains("File: `foo.rs`"));
        assert!(feedback.contains("Line 4: Rename this variable"));
        assert!(ledger.comments_for(&path).is_empty());
    }
}
