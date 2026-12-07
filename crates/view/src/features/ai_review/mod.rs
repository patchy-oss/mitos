//! Editor-level coordinator for AI change attribution, hunk accept/reject,
//! human-edit rebasing, and Dirty-Delta VCS reconciliation.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Weak,
    },
};

use ai_review::{
    AiReviewLedger, AttributionKind, CommentId, FileReviewSummary, Provenance, ReviewComment,
};
use anyhow::{ensure, Result};
use editor_core::{ChangeSet, Rope, Transaction};
use event::register_hook;
use parking_lot::Mutex;
use workspace::trust::TrustQuery;

use crate::{
    callbacks::EditorCallbackSender,
    editor::Action,
    events::DocumentDidChange,
    features::change_review::AiReviewRequest,
    DocumentId, Editor,
};

pub(crate) mod snapshot;

#[derive(Clone)]
pub struct Handler {
    pub(crate) ledger: Arc<Mutex<AiReviewLedger>>,
    pub(crate) suppress_human_edits: Arc<AtomicUsize>,
    pub(crate) human_touched_during_turn: Arc<Mutex<HashSet<PathBuf>>>,
    callbacks: Arc<EditorCallbackSender>,
}

impl Handler {
    pub(crate) fn new(callbacks: EditorCallbackSender) -> Self {
        Self {
            ledger: Arc::new(Mutex::new(AiReviewLedger::default())),
            suppress_human_edits: Arc::new(AtomicUsize::new(0)),
            human_touched_during_turn: Arc::new(Mutex::new(HashSet::new())),
            callbacks: Arc::new(callbacks),
        }
    }

    pub(crate) fn trigger(&self) -> AiReviewTrigger {
        AiReviewTrigger {
            ledger: self.ledger.clone(),
            suppress_human_edits: self.suppress_human_edits.clone(),
            human_touched_during_turn: self.human_touched_during_turn.clone(),
            callbacks: Arc::downgrade(&self.callbacks),
        }
    }
}

pub(crate) struct AiReviewTrigger {
    ledger: Arc<Mutex<AiReviewLedger>>,
    suppress_human_edits: Arc<AtomicUsize>,
    human_touched_during_turn: Arc<Mutex<HashSet<PathBuf>>>,
    callbacks: Weak<EditorCallbackSender>,
}

impl AiReviewTrigger {
    fn on_document_change(
        &self,
        path: &Path,
        old_text: &Rope,
        changes: &ChangeSet,
        new_text: &Rope,
    ) {
        if self.suppress_human_edits.load(Ordering::Acquire) > 0 || changes.is_empty() {
            return;
        }
        let path = stdx::path::canonicalize(path);
        self.human_touched_during_turn.lock().insert(path.clone());
        let had_record = {
            let mut ledger = self.ledger.lock();
            let existed = ledger.get(&path).is_some();
            if existed {
                ledger.on_human_edit(&path, old_text, changes, new_text);
            }
            existed
        };
        if had_record && let Some(callbacks) = self.callbacks.upgrade() {
            let owner = self.callbacks.clone();
            callbacks.send_blocking(move |editor| {
                if owner.ptr_eq(&Arc::downgrade(&editor.handlers.ai_review.callbacks)) {
                    editor.refresh_ai_reviews_for_path(&path);
                }
            });
        }
    }
}

#[derive(Default)]
pub(crate) struct AiReviewState {
    pub(crate) active_snapshot: Option<snapshot::TurnSnapshot>,
    pub(crate) baseline_shifted: bool,
}

pub(crate) struct SuppressGuard {
    counter: Arc<AtomicUsize>,
}

impl SuppressGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self { counter }
    }
}

impl Drop for SuppressGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) fn register_hooks(events: &event::EventHub, hooks: crate::handlers::DocumentHooks) {
    register_hook!(events => move |event: &mut DocumentDidChange<'_>| {
        if !event.doc.is_content_readonly()
            && let Some(path) = event.doc.path()
            && let Some(services) = hooks.upgrade()
            && let Some(services) = services.get()
        {
            services.ai_review.on_document_change(
                path,
                event.old_text,
                event.changes,
                event.doc.text(),
            );
        }
        Ok(())
    });
}

impl Editor {
    pub(crate) fn suppress_ai_human_tracking(&self) -> SuppressGuard {
        SuppressGuard::new(self.handlers.ai_review.suppress_human_edits.clone())
    }

    pub(crate) fn record_ai_write(
        &mut self,
        path: PathBuf,
        before: Option<Rope>,
        after: Option<Rope>,
        kind: AttributionKind,
        provenance: Provenance,
    ) {
        let path = stdx::path::canonicalize(path);
        self.handlers
            .ai_review
            .ledger
            .lock()
            .record_ai_write(path.clone(), before, after, kind, provenance);
        self.refresh_ai_reviews_for_path(&path);
        self.redraw().request();
    }

    pub(crate) fn ai_review_snapshot_for(&self, path: &Path) -> Option<(Rope, Rope)> {
        let path = stdx::path::canonicalize(path);
        let ledger = self.handlers.ai_review.ledger.lock();
        let record = ledger.get(&path)?;
        let baseline = record.effective_base();
        let current = if record.deleted_by_ai {
            Rope::new()
        } else {
            self.document_by_path(&path)
                .map(|doc| doc.text().clone())
                .unwrap_or_else(|| record.latest_ai.clone())
        };
        Some((baseline, current))
    }

    /// Return summaries of all files with pending AI changes.
    pub fn ai_review_files(&self) -> Vec<FileReviewSummary> {
        self.handlers.ai_review.ledger.lock().summaries(|path| {
            self.document_by_path(path)
                .map(|doc| doc.text().clone())
                .or_else(|| snapshot::read_text_file_bounded(path).flatten())
        })
    }

    /// Whether the most recent indirect VCS reconciliation detected a branch/commit shift.
    pub fn ai_review_baseline_shifted(&self) -> bool {
        self.ai_review.baseline_shifted
    }

    /// List line-anchored review comments for `path`.
    pub fn ai_review_comments(&self, path: &Path) -> Vec<ReviewComment> {
        let path = stdx::path::canonicalize(path);
        self.handlers
            .ai_review
            .ledger
            .lock()
            .comments_for(&path)
            .to_vec()
    }

    /// Open a native read-only [`ReviewDocument`] displaying AI changes for `path`.
    pub fn open_ai_review(&mut self, path: &Path, action: Action) -> Result<DocumentId> {
        let path = stdx::path::canonicalize(path);
        let (baseline, current) = self
            .ai_review_snapshot_for(&path)
            .ok_or_else(|| anyhow::anyhow!("No pending AI changes for {}", path.display()))?;
        let request = AiReviewRequest::capture(self, &path, baseline, current);
        Ok(self.open_ai_review_document(request, action))
    }

    /// Accept one hunk of AI changes for `path`, advancing the in-memory AI baseline
    /// without altering Git or the live document. Returns `true` if the file cleared.
    pub fn accept_ai_hunk(&mut self, path: &Path, hunk_idx: usize) -> Result<bool> {
        let path = stdx::path::canonicalize(path);
        let current = self.current_text_for_ai_review(&path)?;
        let cleared = self
            .handlers
            .ai_review
            .ledger
            .lock()
            .accept_hunk(&path, &current, hunk_idx)?;
        self.refresh_ai_reviews_for_path(&path);
        self.redraw().request();
        Ok(cleared)
    }

    /// Reject one hunk of AI changes for `path`, restoring pre-AI text as a single
    /// undoable buffer edit (or updating the file on disk if closed).
    pub fn reject_ai_hunk(&mut self, path: &Path, hunk_idx: usize) -> Result<()> {
        let path = stdx::path::canonicalize(path);
        let current = self.current_text_for_ai_review(&path)?;
        let rejection = self
            .handlers
            .ai_review
            .ledger
            .lock()
            .reject_hunk_plan(&path, &current, hunk_idx)?;

        let new_text = if let Some(doc_id) = self.document_id_by_path(&path) {
            let doc = self.documents.get(&doc_id).unwrap();
            let tx = ai_review::restore_hunk_transaction(
                doc.text(),
                &rejection.base,
                &rejection.hunk,
            )?;
            let version = doc.version();
            {
                let _guard = self.suppress_ai_human_tracking();
                self.apply_document_changes(doc_id, version, tx.changes())?;
            }
            let text = self.documents.get(&doc_id).unwrap().text().clone();
            if self.config().acp.auto_save_ai_writes {
                self.save(doc_id, None::<PathBuf>, false)?;
            }
            text
        } else {
            let tx = ai_review::restore_hunk_transaction(&current, &rejection.base, &rejection.hunk)?;
            let mut updated = current;
            ensure!(tx.apply(&mut updated), "Failed to apply hunk rejection");
            std::fs::write(&path, updated.to_string())?;
            updated
        };

        self.handlers
            .ai_review
            .ledger
            .lock()
            .reconcile_after_reject(&path, &new_text);
        self.refresh_ai_reviews_for_path(&path);
        self.redraw().request();
        Ok(())
    }

    /// Accept all pending AI changes for `path`.
    pub fn accept_ai_file(&mut self, path: &Path) -> bool {
        let path = stdx::path::canonicalize(path);
        let removed = self.handlers.ai_review.ledger.lock().accept_file(&path);
        if removed {
            self.refresh_ai_reviews_for_path(&path);
            self.redraw().request();
        }
        removed
    }

    /// Reject all pending AI changes for `path`, restoring the pre-AI baseline
    /// (or removing a file newly created by AI).
    pub fn reject_ai_file(&mut self, path: &Path) -> Result<()> {
        let path = stdx::path::canonicalize(path);
        let (baseline, created_by_ai) = self
            .handlers
            .ai_review
            .ledger
            .lock()
            .reject_file_plan(&path)
            .ok_or_else(|| anyhow::anyhow!("No pending AI changes for {}", path.display()))?;

        if created_by_ai {
            if let Some(doc_id) = self.document_id_by_path(&path) {
                let _guard = self.suppress_ai_human_tracking();
                let doc = self.documents.get(&doc_id).unwrap();
                let tx = Transaction::change(
                    doc.text(),
                    std::iter::once((0, doc.text().len_chars(), None)),
                );
                let version = doc.version();
                self.apply_document_changes(doc_id, version, tx.changes())?;
            }
            if path.exists() {
                std::fs::remove_file(&path)?;
            }
        } else if let Some(base) = baseline {
            if let Some(doc_id) = self.document_id_by_path(&path) {
                let _guard = self.suppress_ai_human_tracking();
                let doc = self.documents.get(&doc_id).unwrap();
                let tx = text_diff::compare_ropes(doc.text(), &base);
                let version = doc.version();
                self.apply_document_changes(doc_id, version, tx.changes())?;
                if self.config().acp.auto_save_ai_writes {
                    self.save(doc_id, None::<PathBuf>, false)?;
                }
            } else {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, base.to_string())?;
            }
        }

        self.handlers.ai_review.ledger.lock().accept_file(&path);
        self.refresh_ai_reviews_for_path(&path);
        self.redraw().request();
        Ok(())
    }

    pub fn add_ai_comment(
        &mut self,
        path: &Path,
        lines: Range<usize>,
        body: impl Into<String>,
    ) -> Result<CommentId> {
        let path = stdx::path::canonicalize(path);
        let id = self
            .handlers
            .ai_review
            .ledger
            .lock()
            .add_comment(&path, lines, body)?;
        self.redraw().request();
        Ok(id)
    }

    pub fn remove_ai_comment(&mut self, path: &Path, id: CommentId) -> bool {
        let path = stdx::path::canonicalize(path);
        let removed = self
            .handlers
            .ai_review
            .ledger
            .lock()
            .remove_comment(&path, id);
        if removed {
            self.redraw().request();
        }
        removed
    }

    /// Format all pending AI review comments (or only those for `filter_path`) and
    /// submit them back to the ACP session as a follow-up prompt.
    pub fn send_ai_feedback(
        &mut self,
        agent_id: acp::AgentId,
        filter_path: Option<&Path>,
    ) -> Result<()> {
        let filter_path = filter_path.map(stdx::path::canonicalize);
        let feedback = self
            .handlers
            .ai_review
            .ledger
            .lock()
            .take_formatted_feedback(filter_path.as_deref())
            .ok_or_else(|| anyhow::anyhow!("No pending AI review comments to send"))?;
        self.acp_send_prompt(agent_id, feedback)?;
        Ok(())
    }

    fn current_text_for_ai_review(&self, path: &Path) -> Result<Rope> {
        if let Some(doc) = self.document_by_path(path) {
            return Ok(doc.text().clone());
        }
        if let Some(Some(disk)) = snapshot::read_text_file_bounded(path) {
            return Ok(disk);
        }
        let ledger = self.handlers.ai_review.ledger.lock();
        ledger
            .get(path)
            .map(|r| r.latest_ai.clone())
            .ok_or_else(|| anyhow::anyhow!("No pending AI changes for {}", path.display()))
    }

    pub(crate) fn collect_open_ai_snapshots(&self) -> HashMap<PathBuf, Rope> {
        let mut map = HashMap::new();
        for doc in self.documents() {
            if !doc.is_content_readonly()
                && !doc.is_binary()
                && !doc.is_modified()
                && let Some(path) = doc.path()
            {
                map.insert(stdx::path::canonicalize(path), doc.text().clone());
            }
        }
        map
    }

    pub(crate) fn begin_ai_turn_snapshot(&mut self, workspace: PathBuf, provenance: Provenance) {
        self.handlers.ai_review.human_touched_during_turn.lock().clear();
        self.ai_review.baseline_shifted = false;
        let trust_full = self
            .workspace_trust
            .query(&workspace, TrustQuery::Git)
            .is_trusted();
        let open_snapshots = self.collect_open_ai_snapshots();
        let snap = snapshot::capture_blocking(
            &self.diff_providers,
            workspace,
            trust_full,
            open_snapshots,
            provenance,
        );
        self.ai_review.active_snapshot = Some(snap);
    }

    pub(crate) fn reconcile_ai_turn_snapshot(&mut self, tool_call_id: Option<String>, clear_after: bool) {
        let Some(snapshot) = (if clear_after {
            self.ai_review.active_snapshot.take()
        } else {
            self.ai_review.active_snapshot.clone()
        }) else {
            return;
        };

        let trust_full = self
            .workspace_trust
            .query(&snapshot.workspace, TrustQuery::Git)
            .is_trusted();
        let direct_snapshots = self.handlers.ai_review.ledger.lock().direct_snapshots();
        let human_touched = self
            .handlers
            .ai_review
            .human_touched_during_turn
            .lock()
            .clone();
        let providers = self.diff_providers.clone();
        let callbacks = self.callback_sender().clone();
        let owner = callbacks.clone();
        let provenance = snapshot.provenance.clone();

        tokio::spawn(async move {
            let outcome = tokio::task::spawn_blocking(move || {
                snapshot::reconcile_blocking(
                    &snapshot,
                    &providers,
                    trust_full,
                    &direct_snapshots,
                    &human_touched,
                )
            })
            .await;

            let Ok(outcome) = outcome else {
                return;
            };

            callbacks
                .send(move |editor| {
                    if !owner.same_destination(editor.callback_sender()) {
                        return;
                    }
                    editor.apply_reconcile_outcome(outcome, tool_call_id, provenance);
                })
                .await;
        });
    }

    pub(crate) fn apply_reconcile_outcome(
        &mut self,
        outcome: snapshot::ReconcileOutcome,
        tool_call_id: Option<String>,
        provenance: Provenance,
    ) {
        match outcome {
            snapshot::ReconcileOutcome::BaselineShifted => {
                self.ai_review.baseline_shifted = true;
                self.set_warning(|| {
                    "VCS base revision changed during agent turn; skipping indirect diff attribution"
                });
            }
            snapshot::ReconcileOutcome::Changes(changes) => {
                for change in changes {
                    let path = change.path;
                    if let Some(doc_id) = self.document_id_by_path(&path)
                        && self.document(doc_id).is_some_and(|d| !d.is_modified())
                    {
                        let _guard = self.suppress_ai_human_tracking();
                        if let Err(err) = self.reload_document_after_file_change(doc_id) {
                            log::debug!("Indirect AI edit reload skipped for {}: {err}", path.display());
                        }
                    }
                    let mut item_prov = provenance.clone();
                    item_prov.tool_call_id = tool_call_id.clone();
                    self.record_ai_write(
                        path,
                        change.before,
                        change.after,
                        AttributionKind::IndirectToolEdit {
                            tool_call_id: tool_call_id.clone(),
                            command: None,
                        },
                        item_prov,
                    );
                }
            }
        }
    }
}
