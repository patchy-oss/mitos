//! Dirty-Delta VCS snapshot capture and reconciliation for capturing
//! indirect shell / tool edits (`sed`, formatters, scripts) without touching `.git`.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use ai_review::Provenance;
use editor_core::Rope;
use vcs::{ChangedFileScope, ComparisonKind, DiffProviderRegistry, FileChange, MAX_REVIEW_BYTES};

#[derive(Debug, Clone)]
pub(crate) struct TurnSnapshot {
    pub workspace: PathBuf,
    pub pre_head: Option<String>,
    pub pre_dirty: HashMap<PathBuf, Option<Rope>>,
    pub open_snapshots: HashMap<PathBuf, Rope>,
    pub provenance: Provenance,
}

#[derive(Debug)]
pub(crate) struct IndirectChange {
    pub path: PathBuf,
    pub before: Option<Rope>,
    pub after: Option<Rope>,
}

#[derive(Debug)]
pub(crate) enum ReconcileOutcome {
    BaselineShifted,
    Changes(Vec<IndirectChange>),
}

/// Capture pre-turn VCS head revision and snapshots of currently dirty/untracked files
/// (plus unmodified open buffers as fallback outside VCS repos).
pub(crate) fn capture_blocking(
    providers: &DiffProviderRegistry,
    workspace: PathBuf,
    trust_full: bool,
    open_snapshots: HashMap<PathBuf, Rope>,
    provenance: Provenance,
) -> TurnSnapshot {
    let pre_head = providers.head_revision(&workspace, trust_full);
    let mut pre_dirty = HashMap::new();

    if let Ok(statuses) =
        providers.collect_file_statuses(&ChangedFileScope::Repository(workspace.clone()), trust_full)
    {
        for status in statuses {
            let path = stdx::path::canonicalize(status.path());
            if let Some(text) = read_text_file_bounded(&path) {
                pre_dirty.insert(path, text);
            }
        }
    }

    TurnSnapshot {
        workspace,
        pre_head,
        pre_dirty,
        open_snapshots,
        provenance,
    }
}

/// Compare post-turn/post-tool repository state against `snapshot`, returning
/// indirect AI modifications not already attributed via `fs/write_text_file` or human edits.
pub(crate) fn reconcile_blocking(
    snapshot: &TurnSnapshot,
    providers: &DiffProviderRegistry,
    trust_full: bool,
    direct_snapshots: &HashMap<PathBuf, Rope>,
    human_touched: &HashSet<PathBuf>,
) -> ReconcileOutcome {
    let post_head = providers.head_revision(&snapshot.workspace, trust_full);
    if snapshot.pre_head != post_head {
        return ReconcileOutcome::BaselineShifted;
    }

    let mut statuses_by_path = HashMap::new();
    if let Ok(statuses) = providers.collect_file_statuses(
        &ChangedFileScope::Repository(snapshot.workspace.clone()),
        trust_full,
    ) {
        for status in statuses {
            let path = stdx::path::canonicalize(status.path());
            statuses_by_path.insert(path, status);
        }
    }

    let mut candidate_paths: HashSet<PathBuf> = statuses_by_path.keys().cloned().collect();
    candidate_paths.extend(snapshot.pre_dirty.keys().cloned());
    candidate_paths.extend(snapshot.open_snapshots.keys().cloned());

    let mut changes = Vec::new();
    for path in candidate_paths {
        if human_touched.contains(&path) {
            continue;
        }
        let Some(after) = read_text_file_bounded(&path) else {
            // Binary or oversized file — skip text diff attribution.
            continue;
        };

        if let Some(after_rope) = &after
            && direct_snapshots.get(&path) == Some(after_rope)
        {
            continue;
        }

        let before = if let Some(pre) = snapshot.pre_dirty.get(&path) {
            pre.clone()
        } else if let Some(open) = snapshot.open_snapshots.get(&path) {
            Some(open.clone())
        } else if let Some(status) = statuses_by_path.get(&path) {
            match status.change() {
                FileChange::Untracked { .. } | FileChange::Added { .. } => None,
                _ => match providers.read_comparison(status, ComparisonKind::HeadToWorktree, trust_full)
                {
                    Ok(cmp) => {
                        if cmp.before.is_empty() {
                            None
                        } else {
                            decode_bytes_bounded(&cmp.before)
                        }
                    }
                    Err(_) => continue,
                },
            }
        } else {
            continue;
        };

        if before != after {
            changes.push(IndirectChange {
                path,
                before,
                after,
            });
        }
    }

    ReconcileOutcome::Changes(changes)
}

/// Returns `Some(None)` if the file does not exist, `Some(Some(rope))` for readable text,
/// and `None` for binary, special, or oversized files.
pub(crate) fn read_text_file_bounded(path: &Path) -> Option<Option<Rope>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    };
    if !metadata.is_file() || metadata.len() as usize > MAX_REVIEW_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    Some(decode_bytes_bounded(&bytes))
}

fn decode_bytes_bounded(bytes: &[u8]) -> Option<Rope> {
    if bytes.len() > MAX_REVIEW_BYTES
        || stdx::file::has_binary_signature(bytes)
        || stdx::file::is_binary(bytes)
    {
        return None;
    }
    let (rope, _, _) = text_io::from_reader(&mut &*bytes, None).ok()?;
    (rope.len() <= MAX_REVIEW_BYTES).then_some(rope)
}
