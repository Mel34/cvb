use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::commit::journal::{
    EntryExt, Journal, JournalExt, JournalFileEntry, JournalState, ProjectState, check_replay_id,
    find_unfinished_journal, read_journal_ext, transition_journal_state,
    write_journal_with_ext_atomic,
};
use crate::commit::lock::{LockError, ProjectLock};
use crate::commit::plan::validate_relative_path;
use crate::commit::plan::{Plan, PlannedFile};

/// The digest recorded for "this file does not exist". It can never equal a
/// real SHA-256 hex digest, so a file's state is always either this sentinel
/// or the digest of its bytes. An added file is absent before the transaction;
/// a deleted file is absent after it.
pub(crate) const ABSENT_DIGEST: &str = "absent";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChangeKind {
    Update,
    Add,
    Delete,
}

/// The kind of change a plan entry describes, derived from its digests.
/// `None` means the entry is absent both before and after: it changes nothing.
pub(crate) fn change_kind(original_digest: &str, proposed_digest: &str) -> Option<ChangeKind> {
    match (
        original_digest == ABSENT_DIGEST,
        proposed_digest == ABSENT_DIGEST,
    ) {
        (false, false) => Some(ChangeKind::Update),
        (true, false) => Some(ChangeKind::Add),
        (false, true) => Some(ChangeKind::Delete),
        (true, true) => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitCrashPoint {
    JournalPrepared,
    /// Reached only when a transaction created directories for added files.
    DirectoriesCreated,
    TempWrite(usize),
    Rename(usize),
    BeforeRename(usize),
    ReadBack,
    Committed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileClassification {
    Original,
    Planned,
    Other { actual_digest: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileConflict {
    pub path: String,
    pub expected_original: String,
    pub expected_planned: String,
    pub found_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecoveryOutcome {
    NothingToDo(JournalState),
    RolledForward,
    RolledBack,
    Conflict(Vec<FileConflict>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum ExitStatus {
    Applied = 0,
    RejectedBeforeCommit = 2,
    UserDeclined = 3,
    CommitFailure = 4,
}

impl ExitStatus {
    pub(crate) fn code(&self) -> i32 {
        *self as i32
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileRestorationStatus {
    Restored,
    NotRestorable { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileReport {
    pub path: String,
    pub status: FileRestorationStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommitFailureReport {
    pub message: String,
    pub files: Vec<FileReport>,
}

impl std::fmt::Display for CommitFailureReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "CVB: commit failed (E-IO): {}", self.message)?;
        for file in &self.files {
            match &file.status {
                FileRestorationStatus::Restored => {
                    writeln!(f, "  {}: restored to original bytes", file.path)?;
                }
                FileRestorationStatus::NotRestorable { reason } => {
                    writeln!(f, "  {}: not restorable: {reason}", file.path)?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApplyError {
    Lock(LockError),
    Recover {
        journal_path: PathBuf,
        id: String,
    },
    Replay {
        id: String,
    },
    Stale {
        path: String,
        expected_digest: String,
        actual_digest: String,
    },
    Io {
        path: Option<String>,
        message: String,
    },
    CommitFailed(CommitFailureReport),
    FaultInjected(String),
}

impl ApplyError {
    pub(crate) fn exit_status(&self) -> ExitStatus {
        match self {
            ApplyError::Lock(_)
            | ApplyError::Recover { .. }
            | ApplyError::Replay { .. }
            | ApplyError::Stale { .. } => ExitStatus::RejectedBeforeCommit,
            ApplyError::Io { .. } | ApplyError::CommitFailed(_) | ApplyError::FaultInjected(_) => {
                ExitStatus::CommitFailure
            }
        }
    }
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyError::Lock(err) => write!(f, "{err}"),
            ApplyError::Recover { journal_path, id } => {
                write!(
                    f,
                    "CVB: unfinished transaction '{id}' found in '{}' (E-RECOVER); run recovery or resolve before continuing",
                    journal_path.display()
                )
            }
            ApplyError::Replay { id } => {
                write!(
                    f,
                    "CVB: patch id '{id}' has already been applied to this project (E-REPLAY)"
                )
            }
            ApplyError::Stale {
                path,
                expected_digest,
                actual_digest,
            } => {
                write!(
                    f,
                    "CVB: target file '{path}' has changed since the plan was created (E-STALE): expected digest {expected_digest}, actual {actual_digest}"
                )
            }
            ApplyError::Io {
                path: Some(p),
                message,
            } => {
                write!(f, "CVB: target file '{p}' I/O error: {message}")
            }
            ApplyError::Io {
                path: None,
                message,
            } => {
                write!(f, "CVB: I/O error: {message}")
            }
            ApplyError::CommitFailed(report) => {
                write!(f, "{report}")
            }
            ApplyError::FaultInjected(point) => {
                write!(f, "CVB: simulated crash at '{point}'")
            }
        }
    }
}

impl std::error::Error for ApplyError {}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn io_err(path: &str, error: &std::io::Error) -> ApplyError {
    ApplyError::Io {
        path: Some(path.to_string()),
        message: error.to_string(),
    }
}

/// The digest of `path`'s bytes, or the absent sentinel when it does not exist.
fn current_state_digest(path: &Path) -> std::io::Result<String> {
    match fs::read(path) {
        Ok(bytes) => Ok(sha256_hex(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ABSENT_DIGEST.to_string()),
        Err(e) => Err(e),
    }
}

/// The kind of every plan entry. Plans that only edit existing files (all that
/// surgery produces) skip every extra check here, so their behavior is unchanged.
fn plan_kinds(plan: &Plan) -> Result<Vec<ChangeKind>, ApplyError> {
    let mut kinds = Vec::with_capacity(plan.files.len());
    for file in &plan.files {
        let kind = change_kind(&file.original_digest, &file.proposed_digest).ok_or_else(|| {
            ApplyError::Io {
                path: Some(file.path.clone()),
                message: "plan entry is absent both before and after, so it changes nothing"
                    .to_string(),
            }
        })?;
        kinds.push(kind);
    }

    if kinds.iter().any(|kind| *kind != ChangeKind::Update) {
        let mut seen = HashSet::new();
        for file in &plan.files {
            if validate_relative_path(&file.path).is_err() {
                return Err(ApplyError::Io {
                    path: Some(file.path.clone()),
                    message: "invalid or unsafe relative path".to_string(),
                });
            }
            if !seen.insert(file.path.as_str()) {
                return Err(ApplyError::Io {
                    path: Some(file.path.clone()),
                    message: "path appears more than once in the plan".to_string(),
                });
            }
        }
    }

    Ok(kinds)
}

/// The directories an added file needs that do not exist yet, shallowest first.
/// Every existing ancestor must be a plain directory (not a symlink, not a file).
fn missing_parent_dirs(
    root: &Path,
    relative: &str,
    reported: &str,
) -> Result<Vec<String>, ApplyError> {
    let segments: Vec<&str> = relative.split('/').collect();
    let mut missing: Vec<String> = Vec::new();
    let mut current = String::new();

    for segment in &segments[..segments.len().saturating_sub(1)] {
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(segment);

        if !missing.is_empty() {
            missing.push(current.clone());
            continue;
        }
        match fs::symlink_metadata(root.join(&current)) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(ApplyError::Io {
                    path: Some(reported.to_string()),
                    message: format!("path component '{current}' is not a plain directory"),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(current.clone()),
            Err(e) => return Err(io_err(reported, &e)),
        }
    }

    Ok(missing)
}

/// Gathers what the journal must remember beyond the ordinary per-file data: the
/// mode of every file about to be deleted, and the directories each added file
/// causes to be created (each directory is owned by the first entry needing it).
/// Plans without added or deleted files get an empty extension.
fn build_ext(
    project_state: &ProjectState,
    plan: &Plan,
    kinds: &[ChangeKind],
) -> Result<JournalExt, ApplyError> {
    if kinds.iter().all(|kind| *kind == ChangeKind::Update) {
        return Ok(JournalExt::default());
    }

    let mut claimed: HashSet<String> = HashSet::new();
    let mut entries = Vec::with_capacity(plan.files.len());

    for (file, kind) in plan.files.iter().zip(kinds) {
        let mut entry = EntryExt::default();
        let target = project_state.canonical_root.join(&file.path);

        match kind {
            ChangeKind::Update => {}
            ChangeKind::Delete => {
                let meta = fs::symlink_metadata(&target).map_err(|e| io_err(&file.path, &e))?;
                if !meta.is_file() {
                    return Err(ApplyError::Io {
                        path: Some(file.path.clone()),
                        message: "only a regular file can be deleted".to_string(),
                    });
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    entry.mode = meta.permissions().mode() & 0o777;
                }
                #[cfg(not(unix))]
                {
                    entry.mode = 0o644;
                }
            }
            ChangeKind::Add => {
                for dir in
                    missing_parent_dirs(&project_state.canonical_root, &file.path, &file.path)?
                {
                    if claimed.insert(dir.clone()) {
                        entry.created_dirs.push(dir);
                    }
                }
            }
        }
        entries.push(entry);
    }

    Ok(JournalExt { entries })
}

/// Verifies that `file`'s target is exactly as the plan expects before the
/// change: absent for an added file, the original digest otherwise.
fn ensure_expected_state(
    project_state: &ProjectState,
    file: &PlannedFile,
    kind: ChangeKind,
) -> Result<(), ApplyError> {
    let target = project_state.canonical_root.join(&file.path);

    if kind == ChangeKind::Add {
        return match fs::symlink_metadata(&target) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            // A file or symlink in place of a directory: the target is not there, and
            // `missing_parent_dirs` reports which path component is in the way.
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => Ok(()),
            Err(e) => Err(io_err(&file.path, &e)),
            Ok(_) => Err(ApplyError::Stale {
                path: file.path.clone(),
                expected_digest: ABSENT_DIGEST.to_string(),
                actual_digest: current_state_digest(&target)
                    .unwrap_or_else(|_| "unreadable".to_string()),
            }),
        };
    }

    let current_bytes = fs::read(&target).map_err(|e| io_err(&file.path, &e))?;
    let current_digest = sha256_hex(&current_bytes);
    if current_digest != file.original_digest {
        return Err(ApplyError::Stale {
            path: file.path.clone(),
            expected_digest: file.original_digest.clone(),
            actual_digest: current_digest,
        });
    }
    Ok(())
}

/// Checks pipeline Step 4 preconditions before any mutations occur:
/// 1. Unfinished earlier transaction (E-RECOVER)
/// 2. Replay of previously applied patch id (E-REPLAY)
/// 3. Target file freshness against original plan digests (E-STALE); a file
///    the plan adds must not exist yet
pub(crate) fn check_pipeline_preconditions(
    project_state: &ProjectState,
    plan: &Plan,
) -> Result<(), ApplyError> {
    if let Some(unfinished) =
        find_unfinished_journal(&project_state.dir).map_err(|e| ApplyError::Io {
            path: None,
            message: e.to_string(),
        })?
    {
        let journal_path = project_state.dir.join(format!("{}.journal", unfinished.id));
        return Err(ApplyError::Recover {
            journal_path,
            id: unfinished.id,
        });
    }

    if check_replay_id(&project_state.dir, &plan.id).map_err(|e| ApplyError::Io {
        path: None,
        message: e.to_string(),
    })? {
        return Err(ApplyError::Replay {
            id: plan.id.clone(),
        });
    }

    let kinds = plan_kinds(plan)?;
    for (file, kind) in plan.files.iter().zip(&kinds) {
        ensure_expected_state(project_state, file, *kind)?;
    }

    Ok(())
}

/// Applies a planned surgery transaction under the advisory project lock.
pub(crate) fn apply_plan(project_state: &ProjectState, plan: &Plan) -> Result<Journal, ApplyError> {
    let _lock = ProjectLock::acquire(&project_state.dir).map_err(ApplyError::Lock)?;
    commit_plan(project_state, plan)
}

/// Applies a planned surgery transaction under the advisory lock with a fault-injection hook.
pub(crate) fn apply_plan_with_hook<F>(
    project_state: &ProjectState,
    plan: &Plan,
    hook: F,
) -> Result<Journal, ApplyError>
where
    F: FnMut(CommitCrashPoint) -> Result<(), ApplyError>,
{
    let _lock = ProjectLock::acquire(&project_state.dir).map_err(ApplyError::Lock)?;
    commit_plan_with_hook(project_state, plan, hook)
}

/// Executes the commit sequence for `plan` against `project_state`.
pub(crate) fn commit_plan(
    project_state: &ProjectState,
    plan: &Plan,
) -> Result<Journal, ApplyError> {
    commit_plan_with_hook(project_state, plan, |_| Ok(()))
}

/// Executes the commit sequence with a fault-injection hook called between steps.
pub(crate) fn commit_plan_with_hook<F>(
    project_state: &ProjectState,
    plan: &Plan,
    hook: F,
) -> Result<Journal, ApplyError>
where
    F: FnMut(CommitCrashPoint) -> Result<(), ApplyError>,
{
    commit_plan_inner(project_state, plan, &HashMap::new(), hook)
}

/// Applies a plan under the project lock. A file the plan adds and that is named
/// in `add_modes` gets exactly that permission mode (not filtered by the umask),
/// which lets a moved file keep the mode of its source.
pub(crate) fn apply_plan_with_modes(
    project_state: &ProjectState,
    plan: &Plan,
    add_modes: &HashMap<String, u32>,
) -> Result<Journal, ApplyError> {
    let _lock = ProjectLock::acquire(&project_state.dir).map_err(ApplyError::Lock)?;
    commit_plan_inner(project_state, plan, add_modes, |_| Ok(()))
}

fn commit_plan_inner<F>(
    project_state: &ProjectState,
    plan: &Plan,
    add_modes: &HashMap<String, u32>,
    mut hook: F,
) -> Result<Journal, ApplyError>
where
    F: FnMut(CommitCrashPoint) -> Result<(), ApplyError>,
{
    check_pipeline_preconditions(project_state, plan)?;
    let kinds = plan_kinds(plan)?;
    let ext = build_ext(project_state, plan, &kinds)?;

    let mut journal = Journal {
        state: JournalState::Prepared,
        id: plan.id.clone(),
        canonical_root: project_state.canonical_root.clone(),
        dev: project_state.dev,
        ino: project_state.ino,
        files: plan
            .files
            .iter()
            .map(|f| JournalFileEntry {
                path: f.path.clone(),
                original_digest: f.original_digest.clone(),
                planned_digest: f.proposed_digest.clone(),
                original_bytes: f.original.as_bytes().to_vec(),
            })
            .collect(),
    };

    write_journal_with_ext_atomic(&project_state.dir, &journal, &ext).map_err(|e| {
        ApplyError::Io {
            path: None,
            message: e.to_string(),
        }
    })?;
    hook(CommitCrashPoint::JournalPrepared)?;

    // One entry per file; `None` for a deleted file, which needs no temporary.
    let mut temp_paths: Vec<Option<PathBuf>> = Vec::with_capacity(plan.files.len());

    let commit_result: Result<(), ApplyError> = (|| {
        // Create the directories that added files need. They are already recorded
        // in the journal, so a crash from here on can remove them again.
        let mut created_any = false;
        for (i, file) in plan.files.iter().enumerate() {
            for dir in &ext.entry(i).created_dirs {
                fs::create_dir(project_state.canonical_root.join(dir)).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        ApplyError::Io {
                            path: Some(file.path.clone()),
                            message: format!(
                                "directory '{dir}' appeared while the transaction was being prepared"
                            ),
                        }
                    } else {
                        io_err(&file.path, &e)
                    }
                })?;
                created_any = true;
            }
        }
        if created_any {
            hook(CommitCrashPoint::DirectoriesCreated)?;
        }

        // Step 2: Write proposed content to temp files in each target's directory.
        // An updated file keeps its mode; an added file gets the mode a new file
        // normally gets (the umask applies); a deleted file needs no temp file.
        for (i, (file, kind)) in plan.files.iter().zip(&kinds).enumerate() {
            if *kind == ChangeKind::Delete {
                temp_paths.push(None);
                hook(CommitCrashPoint::TempWrite(i))?;
                continue;
            }

            let target_path = project_state.canonical_root.join(&file.path);
            let target_dir = target_path.parent().ok_or_else(|| ApplyError::Io {
                path: Some(file.path.clone()),
                message: "target has no parent directory".to_string(),
            })?;
            let update_meta = if *kind == ChangeKind::Update {
                Some(fs::metadata(&target_path).map_err(|e| io_err(&file.path, &e))?)
            } else {
                None
            };

            let temp_path = target_dir.join(format!(
                ".surgery.{}.{}.{}.tmp",
                plan.id,
                i,
                std::process::id()
            ));
            let mut options = fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                use std::os::unix::fs::PermissionsExt;
                options.mode(
                    update_meta
                        .as_ref()
                        .map_or(0o666, |meta| meta.permissions().mode() & 0o777),
                );
            }

            let mut temp_file = options
                .open(&temp_path)
                .map_err(|e| io_err(&file.path, &e))?;
            // `OpenOptions::mode` is filtered through the process umask, so a strict
            // umask (such as 077) would silently tighten the file. Set the exact
            // mode explicitly; fchmod is not subject to the umask.
            #[cfg(unix)]
            if *kind == ChangeKind::Add
                && let Some(mode) = add_modes.get(&file.path)
            {
                use std::os::unix::fs::PermissionsExt;
                temp_file
                    .set_permissions(fs::Permissions::from_mode(mode & 0o777))
                    .map_err(|e| io_err(&file.path, &e))?;
            }
            #[cfg(unix)]
            if let Some(meta) = &update_meta {
                use std::os::unix::fs::PermissionsExt;
                temp_file
                    .set_permissions(fs::Permissions::from_mode(
                        meta.permissions().mode() & 0o777,
                    ))
                    .map_err(|e| io_err(&file.path, &e))?;
            }
            use std::io::Write;
            temp_file
                .write_all(file.proposed.as_bytes())
                .map_err(|e| io_err(&file.path, &e))?;
            temp_file.sync_all().map_err(|e| io_err(&file.path, &e))?;
            drop(temp_file);
            temp_paths.push(Some(temp_path));
            hook(CommitCrashPoint::TempWrite(i))?;
        }

        // Recheck every target after preparation and before the first change.
        for (file, kind) in plan.files.iter().zip(&kinds) {
            ensure_expected_state(project_state, file, *kind)?;
        }

        // Step 3: Per-file recheck, then publish. Updated files are renamed into
        // place; an added file is hard-linked, which fails instead of replacing a
        // file that appeared in the meantime; a deleted file is unlinked.
        for (i, ((file, kind), temp_path)) in
            plan.files.iter().zip(&kinds).zip(&temp_paths).enumerate()
        {
            let target_path = project_state.canonical_root.join(&file.path);
            ensure_expected_state(project_state, file, *kind)?;

            hook(CommitCrashPoint::BeforeRename(i))?;
            match kind {
                ChangeKind::Update | ChangeKind::Add => {
                    let temp = temp_path.as_ref().ok_or_else(|| ApplyError::Io {
                        path: Some(file.path.clone()),
                        message: "temporary file is missing".to_string(),
                    })?;
                    if *kind == ChangeKind::Update {
                        fs::rename(temp, &target_path).map_err(|e| io_err(&file.path, &e))?;
                    } else {
                        fs::hard_link(temp, &target_path).map_err(|e| {
                            if e.kind() == std::io::ErrorKind::AlreadyExists {
                                ApplyError::Stale {
                                    path: file.path.clone(),
                                    expected_digest: ABSENT_DIGEST.to_string(),
                                    actual_digest: current_state_digest(&target_path)
                                        .unwrap_or_else(|_| "unreadable".to_string()),
                                }
                            } else {
                                io_err(&file.path, &e)
                            }
                        })?;
                        let _ = fs::remove_file(temp);
                    }
                }
                ChangeKind::Delete => {
                    fs::remove_file(&target_path).map_err(|e| io_err(&file.path, &e))?;
                }
            }
            hook(CommitCrashPoint::Rename(i))?;
        }

        // Step 4: Fsync directories and re-read verification
        let mut parent_dirs = HashSet::new();
        for (i, file) in plan.files.iter().enumerate() {
            let target_path = project_state.canonical_root.join(&file.path);
            if let Some(parent) = target_path.parent() {
                parent_dirs.insert(parent.to_path_buf());
            }
            for dir in &ext.entry(i).created_dirs {
                if let Some(parent) = project_state.canonical_root.join(dir).parent() {
                    parent_dirs.insert(parent.to_path_buf());
                }
            }
        }
        for dir in parent_dirs {
            if let Ok(d) = fs::File::open(dir) {
                let _ = d.sync_all();
            }
        }

        for (file, kind) in plan.files.iter().zip(&kinds) {
            let target_path = project_state.canonical_root.join(&file.path);
            if *kind == ChangeKind::Delete {
                match fs::symlink_metadata(&target_path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Ok(_) => {
                        return Err(ApplyError::Io {
                            path: Some(file.path.clone()),
                            message: "file still present after commit".to_string(),
                        });
                    }
                    Err(e) => return Err(io_err(&file.path, &e)),
                }
                continue;
            }
            let read_back = fs::read_to_string(&target_path).map_err(|e| io_err(&file.path, &e))?;
            if read_back != file.proposed {
                return Err(ApplyError::Io {
                    path: Some(file.path.clone()),
                    message: "read-back content mismatch after commit rename".to_string(),
                });
            }
        }
        hook(CommitCrashPoint::ReadBack)?;

        Ok(())
    })();

    if let Err(err) = commit_result {
        if matches!(err, ApplyError::FaultInjected(_)) {
            return Err(err);
        }

        // Clean up remaining temporary files
        for temp in temp_paths.iter().flatten() {
            let _ = fs::remove_file(temp);
        }

        // Execute recovery to roll back any files already renamed
        let outcome = recover_journal(project_state, &mut journal);

        // Build structured per-file failure report
        let mut file_reports = Vec::new();
        match outcome {
            Ok(RecoveryOutcome::Conflict(conflicts)) => {
                let conflict_map: std::collections::HashMap<_, _> = conflicts
                    .into_iter()
                    .map(|c| (c.path, c.found_digest))
                    .collect();

                for f in &plan.files {
                    if let Some(actual) = conflict_map.get(&f.path) {
                        file_reports.push(FileReport {
                            path: f.path.clone(),
                            status: FileRestorationStatus::NotRestorable {
                                reason: format!(
                                    "conflict with unknown content (digest {actual}, untouched)"
                                ),
                            },
                        });
                    } else {
                        file_reports.push(FileReport {
                            path: f.path.clone(),
                            status: FileRestorationStatus::Restored,
                        });
                    }
                }
            }
            Ok(RecoveryOutcome::RolledBack) => {
                for f in &plan.files {
                    file_reports.push(FileReport {
                        path: f.path.clone(),
                        status: FileRestorationStatus::Restored,
                    });
                }
            }
            Ok(RecoveryOutcome::RolledForward) => {
                for f in &plan.files {
                    file_reports.push(FileReport {
                        path: f.path.clone(),
                        status: FileRestorationStatus::NotRestorable {
                            reason: "transaction was rolled forward to planned content".to_string(),
                        },
                    });
                }
            }
            Ok(RecoveryOutcome::NothingToDo(_)) => {
                for f in &plan.files {
                    file_reports.push(FileReport {
                        path: f.path.clone(),
                        status: FileRestorationStatus::Restored,
                    });
                }
            }
            Err(rec_err) => {
                for f in &plan.files {
                    file_reports.push(FileReport {
                        path: f.path.clone(),
                        status: FileRestorationStatus::NotRestorable {
                            reason: format!("recovery failed: {rec_err}"),
                        },
                    });
                }
            }
        }

        return Err(ApplyError::CommitFailed(CommitFailureReport {
            message: err.to_string(),
            files: file_reports,
        }));
    }

    // Step 5: Mark journal Committed
    transition_journal_state(&project_state.dir, &mut journal, JournalState::Committed).map_err(
        |e| ApplyError::Io {
            path: None,
            message: e.to_string(),
        },
    )?;
    hook(CommitCrashPoint::Committed)?;

    Ok(journal)
}

/// Restores a single target file back to its original bytes using atomic temp write + rename.
fn restore_file_to_original(
    project_state: &ProjectState,
    entry: &JournalFileEntry,
) -> Result<(), ApplyError> {
    let target_path = project_state.canonical_root.join(&entry.path);
    let target_dir = target_path.parent().ok_or_else(|| ApplyError::Io {
        path: Some(entry.path.clone()),
        message: "target has no parent directory".to_string(),
    })?;

    let meta = fs::metadata(&target_path).map_err(|e| ApplyError::Io {
        path: Some(entry.path.clone()),
        message: e.to_string(),
    })?;

    let temp_path = target_dir.join(format!(
        ".restore.{}.{}.tmp",
        entry.path.replace('/', "_"),
        std::process::id()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::fs::PermissionsExt;
        options.mode(meta.permissions().mode() & 0o777);
    }

    let mut temp_file = options.open(&temp_path).map_err(|e| ApplyError::Io {
        path: Some(entry.path.clone()),
        message: e.to_string(),
    })?;
    // See the commit path: set the exact mode, the umask must not change it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp_file
            .set_permissions(fs::Permissions::from_mode(
                meta.permissions().mode() & 0o777,
            ))
            .map_err(|e| ApplyError::Io {
                path: Some(entry.path.clone()),
                message: e.to_string(),
            })?;
    }
    use std::io::Write;
    temp_file
        .write_all(&entry.original_bytes)
        .map_err(|e| ApplyError::Io {
            path: Some(entry.path.clone()),
            message: e.to_string(),
        })?;
    temp_file.sync_all().map_err(|e| ApplyError::Io {
        path: Some(entry.path.clone()),
        message: e.to_string(),
    })?;
    drop(temp_file);

    let current_bytes = fs::read(&target_path).map_err(|e| ApplyError::Io {
        path: Some(entry.path.clone()),
        message: e.to_string(),
    })?;
    let mut hasher = Sha256::new();
    hasher.update(&current_bytes);
    let current_digest = format!("{:x}", hasher.finalize());

    if current_digest != entry.planned_digest {
        let _ = fs::remove_file(&temp_path);
        return Err(ApplyError::Stale {
            path: entry.path.clone(),
            expected_digest: entry.planned_digest.clone(),
            actual_digest: current_digest,
        });
    }

    fs::rename(&temp_path, &target_path).map_err(|e| ApplyError::Io {
        path: Some(entry.path.clone()),
        message: e.to_string(),
    })?;

    if let Ok(dir) = fs::File::open(target_dir) {
        let _ = dir.sync_all();
    }

    Ok(())
}

/// Safely removes temporary commit files belonging to this journal transaction.
/// Only checks each target's parent directory and only removes files
/// whose names match `.surgery.<journal.id>.<index>.*.tmp`.
fn cleanup_journal_temp_files(project_state: &ProjectState, journal: &Journal) {
    for (i, entry) in journal.files.iter().enumerate() {
        let target_path = project_state.canonical_root.join(&entry.path);
        let Some(target_dir) = target_path.parent() else {
            continue;
        };
        let Ok(read_dir) = fs::read_dir(target_dir) else {
            continue;
        };
        let prefix = format!(".surgery.{}.{}.", journal.id, i);
        for dir_entry in read_dir.flatten() {
            let file_name = dir_entry.file_name();
            let name = file_name.to_string_lossy();
            if name.starts_with(&prefix) && name.ends_with(".tmp") {
                let _ = fs::remove_file(dir_entry.path());
            }
        }
    }
}

/// Executes recovery on a journal per protocol 6.3.
pub(crate) fn recover_journal(
    project_state: &ProjectState,
    journal: &mut Journal,
) -> Result<RecoveryOutcome, ApplyError> {
    for f in &journal.files {
        if validate_relative_path(&f.path).is_err() {
            return Err(ApplyError::Io {
                path: Some(f.path.clone()),
                message: "journal contains invalid or tampered relative path".to_string(),
            });
        }
    }

    if journal.state == JournalState::Committed || journal.state == JournalState::RolledBack {
        cleanup_journal_temp_files(project_state, journal);
        return Ok(RecoveryOutcome::NothingToDo(journal.state));
    }

    // Mode of deleted files and directories created for added files; empty for
    // transactions that only edited existing files.
    let ext = read_journal_ext(&project_state.dir, &journal.id).map_err(|e| ApplyError::Io {
        path: None,
        message: e.to_string(),
    })?;

    let mut classifications = Vec::with_capacity(journal.files.len());
    for f in &journal.files {
        let target_path = project_state.canonical_root.join(&f.path);
        // Only a file the transaction adds or deletes may legitimately be missing;
        // for an edited file a missing target stays an error, as it always was.
        let may_be_absent = f.original_digest == ABSENT_DIGEST || f.planned_digest == ABSENT_DIGEST;
        let actual_digest = match fs::read(&target_path) {
            Ok(bytes) => sha256_hex(&bytes),
            Err(e) if may_be_absent && e.kind() == std::io::ErrorKind::NotFound => {
                ABSENT_DIGEST.to_string()
            }
            Err(e) => return Err(io_err(&f.path, &e)),
        };

        if actual_digest == f.original_digest {
            classifications.push(FileClassification::Original);
        } else if actual_digest == f.planned_digest {
            classifications.push(FileClassification::Planned);
        } else {
            classifications.push(FileClassification::Other { actual_digest });
        }
    }

    let has_other = classifications
        .iter()
        .any(|c| matches!(c, FileClassification::Other { .. }));

    if has_other {
        let mut conflicts = Vec::new();
        for (i, (entry, class)) in journal.files.iter().zip(&classifications).enumerate() {
            match class {
                FileClassification::Other { actual_digest } => {
                    conflicts.push(FileConflict {
                        path: entry.path.clone(),
                        expected_original: entry.original_digest.clone(),
                        expected_planned: entry.planned_digest.clone(),
                        found_digest: actual_digest.clone(),
                    });
                }
                FileClassification::Planned => {
                    restore_entry(project_state, entry, &ext.entry(i))?;
                }
                FileClassification::Original => {}
            }
        }
        return Ok(RecoveryOutcome::Conflict(conflicts));
    }

    let all_planned = classifications
        .iter()
        .all(|c| matches!(c, FileClassification::Planned));

    if all_planned {
        transition_journal_state(&project_state.dir, journal, JournalState::Committed).map_err(
            |e| ApplyError::Io {
                path: None,
                message: e.to_string(),
            },
        )?;
        cleanup_journal_temp_files(project_state, journal);
        return Ok(RecoveryOutcome::RolledForward);
    }

    let all_original = classifications
        .iter()
        .all(|c| matches!(c, FileClassification::Original));

    if all_original {
        transition_journal_state(&project_state.dir, journal, JournalState::RolledBack).map_err(
            |e| ApplyError::Io {
                path: None,
                message: e.to_string(),
            },
        )?;
        cleanup_journal_temp_files(project_state, journal);
        remove_created_dirs(project_state, &ext);
        return Ok(RecoveryOutcome::RolledBack);
    }

    for (i, (entry, class)) in journal.files.iter().zip(&classifications).enumerate() {
        if matches!(class, FileClassification::Planned) {
            restore_entry(project_state, entry, &ext.entry(i))?;
        }
    }

    transition_journal_state(&project_state.dir, journal, JournalState::RolledBack).map_err(
        |e| ApplyError::Io {
            path: None,
            message: e.to_string(),
        },
    )?;
    cleanup_journal_temp_files(project_state, journal);
    remove_created_dirs(project_state, &ext);

    Ok(RecoveryOutcome::RolledBack)
}

/// Undoes one file's planned change. An edited file gets its original bytes
/// back; an added file is removed; a deleted file is recreated with its
/// original bytes and mode.
fn restore_entry(
    project_state: &ProjectState,
    entry: &JournalFileEntry,
    ext: &EntryExt,
) -> Result<(), ApplyError> {
    if entry.original_digest == ABSENT_DIGEST {
        remove_added_file(project_state, entry)
    } else if entry.planned_digest == ABSENT_DIGEST {
        recreate_deleted_file(project_state, entry, ext)
    } else {
        restore_file_to_original(project_state, entry)
    }
}

/// Removes a file the transaction added, but only while it still has the planned
/// content; anything else is somebody else's file and is left alone.
fn remove_added_file(
    project_state: &ProjectState,
    entry: &JournalFileEntry,
) -> Result<(), ApplyError> {
    let target_path = project_state.canonical_root.join(&entry.path);
    let current = match fs::read(&target_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_err(&entry.path, &e)),
    };
    let current_digest = sha256_hex(&current);
    if current_digest != entry.planned_digest {
        return Err(ApplyError::Stale {
            path: entry.path.clone(),
            expected_digest: entry.planned_digest.clone(),
            actual_digest: current_digest,
        });
    }
    fs::remove_file(&target_path).map_err(|e| io_err(&entry.path, &e))?;
    if let Some(dir) = target_path.parent().and_then(|d| fs::File::open(d).ok()) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Recreates a deleted file from the journaled bytes with its recorded mode. It
/// never replaces a file that is there now: the new file is hard-linked into
/// place, which fails if the name has been taken.
fn recreate_deleted_file(
    project_state: &ProjectState,
    entry: &JournalFileEntry,
    ext: &EntryExt,
) -> Result<(), ApplyError> {
    let target_path = project_state.canonical_root.join(&entry.path);
    let target_dir = target_path.parent().ok_or_else(|| ApplyError::Io {
        path: Some(entry.path.clone()),
        message: "target has no parent directory".to_string(),
    })?;

    match current_state_digest(&target_path) {
        Ok(digest) if digest == ABSENT_DIGEST => {}
        Ok(digest) if digest == entry.original_digest => return Ok(()),
        Ok(digest) => {
            return Err(ApplyError::Stale {
                path: entry.path.clone(),
                expected_digest: ABSENT_DIGEST.to_string(),
                actual_digest: digest,
            });
        }
        Err(e) => return Err(io_err(&entry.path, &e)),
    }

    let temp_path = target_dir.join(format!(
        ".restore.{}.{}.tmp",
        entry.path.replace('/', "_"),
        std::process::id()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(ext.mode & 0o777);
    }
    let mut temp_file = options
        .open(&temp_path)
        .map_err(|e| io_err(&entry.path, &e))?;
    // Exact mode, independent of the umask (see the commit path).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp_file
            .set_permissions(fs::Permissions::from_mode(ext.mode & 0o777))
            .map_err(|e| io_err(&entry.path, &e))?;
    }
    #[cfg(not(unix))]
    let _ = ext;
    use std::io::Write;
    temp_file
        .write_all(&entry.original_bytes)
        .map_err(|e| io_err(&entry.path, &e))?;
    temp_file.sync_all().map_err(|e| io_err(&entry.path, &e))?;
    drop(temp_file);

    let linked = fs::hard_link(&temp_path, &target_path);
    let _ = fs::remove_file(&temp_path);
    linked.map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            ApplyError::Stale {
                path: entry.path.clone(),
                expected_digest: ABSENT_DIGEST.to_string(),
                actual_digest: current_state_digest(&target_path)
                    .unwrap_or_else(|_| "unreadable".to_string()),
            }
        } else {
            io_err(&entry.path, &e)
        }
    })?;

    if let Ok(dir) = fs::File::open(target_dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Removes the directories a rolled-back transaction created, deepest first. A
/// directory that is not empty (somebody put something in it) is left alone.
fn remove_created_dirs(project_state: &ProjectState, ext: &JournalExt) {
    for entry in ext.entries.iter().rev() {
        for dir in entry.created_dirs.iter().rev() {
            let path = project_state.canonical_root.join(dir);
            if let (true, Some(parent)) = (
                fs::remove_dir(&path).is_ok(),
                path.parent().and_then(|p| fs::File::open(p).ok()),
            ) {
                let _ = parent.sync_all();
            }
        }
    }
}

/// Finds and recovers any unfinished transaction for `project_state`.
pub(crate) fn recover_project(
    project_state: &ProjectState,
) -> Result<Option<RecoveryOutcome>, ApplyError> {
    if let Some(mut journal) =
        find_unfinished_journal(&project_state.dir).map_err(|e| ApplyError::Io {
            path: None,
            message: e.to_string(),
        })?
    {
        let outcome = recover_journal(project_state, &mut journal)?;
        Ok(Some(outcome))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commit::journal::{
        init_project_state, read_journal, transition_journal_state, write_journal_atomic,
    };
    use crate::commit::plan::PlannedFile;
    use std::fs;

    fn make_test_plan(id: &str, files: Vec<(&str, &str, &str)>) -> Plan {
        let mut planned_files = Vec::new();
        for (path, orig, prop) in files {
            let mut h1 = Sha256::new();
            h1.update(orig.as_bytes());
            let orig_dig = format!("{:x}", h1.finalize());

            let mut h2 = Sha256::new();
            h2.update(prop.as_bytes());
            let prop_dig = format!("{:x}", h2.finalize());

            planned_files.push(PlannedFile {
                path: path.to_string(),
                original: orig.to_string(),
                original_digest: orig_dig,
                proposed: prop.to_string(),
                proposed_digest: prop_dig,
            });
        }

        Plan {
            id: id.to_string(),
            digest: "plan-digest".to_string(),
            files: planned_files,
        }
    }

    #[test]
    fn test_pipeline_preconditions_happy_path() {
        let base = std::env::temp_dir().join(format!("cvb-precond-happy-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let target_file = project_dir.join("src").join("main.rs");
        fs::create_dir_all(target_file.parent().unwrap()).unwrap();
        let contents = "fn main() {\n    println!(\"hello\");\n}\n";
        fs::write(&target_file, contents).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan("happy-id", vec![("src/main.rs", contents, "new content")]);

        let res = check_pipeline_preconditions(&state, &plan);
        assert!(
            res.is_ok(),
            "preconditions should pass on fresh matching state"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_pipeline_preconditions_rejects_unfinished_prepared_journal() {
        let base = std::env::temp_dir().join(format!("cvb-precond-recover-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let target_file = project_dir.join("file.txt");
        fs::write(&target_file, "orig\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();

        let unfinished = Journal {
            state: JournalState::Prepared,
            id: "unfinished-surgery".to_string(),
            canonical_root: state.canonical_root.clone(),
            dev: state.dev,
            ino: state.ino,
            files: vec![],
        };
        write_journal_atomic(&state.dir, &unfinished).unwrap();

        let plan = make_test_plan("fresh-id", vec![("file.txt", "orig\n", "prop\n")]);

        match check_pipeline_preconditions(&state, &plan) {
            Err(ApplyError::Recover { id, journal_path }) => {
                assert_eq!(id, "unfinished-surgery");
                assert!(journal_path.ends_with("unfinished-surgery.journal"));
            }
            other => panic!("expected ApplyError::Recover, got: {other:?}"),
        }

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_pipeline_preconditions_rejects_replayed_id_committed() {
        let base = std::env::temp_dir().join(format!("cvb-precond-replay-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let target_file = project_dir.join("file.txt");
        fs::write(&target_file, "orig\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();

        let journal = Journal {
            state: JournalState::Committed,
            id: "replayed-id".to_string(),
            canonical_root: state.canonical_root.clone(),
            dev: state.dev,
            ino: state.ino,
            files: vec![],
        };
        write_journal_atomic(&state.dir, &journal).unwrap();

        let plan = make_test_plan("replayed-id", vec![("file.txt", "orig\n", "prop\n")]);

        match check_pipeline_preconditions(&state, &plan) {
            Err(ApplyError::Replay { id }) => {
                assert_eq!(id, "replayed-id");
            }
            other => panic!("expected ApplyError::Replay, got: {other:?}"),
        }

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_pipeline_preconditions_allows_replayed_id_rolled_back() {
        let base =
            std::env::temp_dir().join(format!("cvb-precond-rollback-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let target_file = project_dir.join("file.txt");
        fs::write(&target_file, "orig\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();

        let mut journal = Journal {
            state: JournalState::Prepared,
            id: "reused-id".to_string(),
            canonical_root: state.canonical_root.clone(),
            dev: state.dev,
            ino: state.ino,
            files: vec![],
        };
        write_journal_atomic(&state.dir, &journal).unwrap();
        transition_journal_state(&state.dir, &mut journal, JournalState::RolledBack).unwrap();

        let plan = make_test_plan("reused-id", vec![("file.txt", "orig\n", "prop\n")]);

        let res = check_pipeline_preconditions(&state, &plan);
        assert!(
            res.is_ok(),
            "rolled-back journal must not block reuse of its id"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_pipeline_preconditions_rejects_stale_file_digest() {
        let base = std::env::temp_dir().join(format!("cvb-precond-stale-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let target_file = project_dir.join("file.txt");
        fs::write(&target_file, "disk modified content\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();

        let plan = make_test_plan(
            "stale-id",
            vec![("file.txt", "expected original content\n", "new content")],
        );

        match check_pipeline_preconditions(&state, &plan) {
            Err(ApplyError::Stale { path, .. }) => {
                assert_eq!(path, "file.txt");
            }
            other => panic!("expected ApplyError::Stale, got: {other:?}"),
        }

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_pipeline_preconditions_rejects_missing_file() {
        let base = std::env::temp_dir().join(format!("cvb-precond-missing-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();

        let plan = make_test_plan(
            "missing-id",
            vec![("nonexistent.txt", "expected\n", "new\n")],
        );

        match check_pipeline_preconditions(&state, &plan) {
            Err(ApplyError::Io {
                path: Some(ref p), ..
            }) => {
                assert_eq!(p, "nonexistent.txt");
            }
            other => panic!("expected ApplyError::Io for missing file, got: {other:?}"),
        }

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_commit_plan_happy_path_single_file() {
        let base = std::env::temp_dir().join(format!("cvb-commit-single-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let target_file = project_dir.join("src").join("main.rs");
        fs::create_dir_all(target_file.parent().unwrap()).unwrap();
        let orig = "fn main() {\n    println!(\"hello\");\n}\n";
        let prop = "fn main() {\n    println!(\"world\");\n}\n";
        fs::write(&target_file, orig).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan("single-commit", vec![("src/main.rs", orig, prop)]);

        let journal = commit_plan(&state, &plan).unwrap();
        assert_eq!(journal.state, JournalState::Committed);

        let on_disk = fs::read_to_string(&target_file).unwrap();
        assert_eq!(on_disk, prop);

        let j_path = state.dir.join("single-commit.journal");
        let read_j = read_journal(&j_path).unwrap();
        assert_eq!(read_j.state, JournalState::Committed);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_commit_plan_happy_path_multi_file() {
        let base = std::env::temp_dir().join(format!("cvb-commit-multi-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file1 = project_dir.join("src").join("a.rs");
        let file2 = project_dir.join("b.txt");
        fs::create_dir_all(file1.parent().unwrap()).unwrap();

        fs::write(&file1, "orig a\n").unwrap();
        fs::write(&file2, "orig b\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "multi-commit",
            vec![
                ("src/a.rs", "orig a\n", "prop a\n"),
                ("b.txt", "orig b\n", "prop b\n"),
            ],
        );

        let journal = commit_plan(&state, &plan).unwrap();
        assert_eq!(journal.state, JournalState::Committed);

        assert_eq!(fs::read_to_string(&file1).unwrap(), "prop a\n");
        assert_eq!(fs::read_to_string(&file2).unwrap(), "prop b\n");

        let _ = fs::remove_dir_all(base);
    }

    /// Characterization test: the order of commit steps for a two-file update.
    /// Crash-point tests and any later extension depend on this sequence.
    #[test]
    fn test_commit_hook_sequence_for_two_file_update() {
        let base = std::env::temp_dir().join(format!("cvb-commit-seq-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(project_dir.join("a.txt"), "orig a\n").unwrap();
        fs::write(project_dir.join("b.txt"), "orig b\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "seq-commit",
            vec![
                ("a.txt", "orig a\n", "prop a\n"),
                ("b.txt", "orig b\n", "prop b\n"),
            ],
        );

        let mut seen = Vec::new();
        let journal = commit_plan_with_hook(&state, &plan, |point| {
            seen.push(point);
            Ok(())
        })
        .unwrap();

        assert_eq!(journal.state, JournalState::Committed);
        assert_eq!(
            seen,
            vec![
                CommitCrashPoint::JournalPrepared,
                CommitCrashPoint::TempWrite(0),
                CommitCrashPoint::TempWrite(1),
                CommitCrashPoint::BeforeRename(0),
                CommitCrashPoint::Rename(0),
                CommitCrashPoint::BeforeRename(1),
                CommitCrashPoint::Rename(1),
                CommitCrashPoint::ReadBack,
                CommitCrashPoint::Committed,
            ]
        );

        let _ = fs::remove_dir_all(base);
    }

    /// Characterization test: a successful commit leaves exactly the target
    /// files in the project, with no temporary or backup files behind.
    #[test]
    fn test_commit_plan_leaves_no_stray_files() {
        let base = std::env::temp_dir().join(format!("cvb-commit-clean-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(project_dir.join("src")).unwrap();
        fs::write(project_dir.join("src").join("a.rs"), "orig a\n").unwrap();
        fs::write(project_dir.join("b.txt"), "orig b\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "clean-commit",
            vec![
                ("src/a.rs", "orig a\n", "prop a\n"),
                ("b.txt", "orig b\n", "prop b\n"),
            ],
        );
        commit_plan(&state, &plan).unwrap();

        fn names(dir: &std::path::Path) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        assert_eq!(names(&project_dir), vec!["b.txt", "src"]);
        assert_eq!(names(&project_dir.join("src")), vec!["a.rs"]);

        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn test_commit_plan_preserves_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("cvb-commit-perms-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let script = project_dir.join("run.sh");
        fs::write(&script, "#!/bin/sh\necho hello\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "script-commit",
            vec![(
                "run.sh",
                "#!/bin/sh\necho hello\n",
                "#!/bin/sh\necho world\n",
            )],
        );

        commit_plan(&state, &plan).unwrap();

        let meta = fs::metadata(&script).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o755,
            "target file must preserve executable 0755 permissions"
        );

        let _ = fs::remove_dir_all(base);
    }

    /// 0o775 has a group-write bit that the common umasks (022 and 077) clear,
    /// so this fails on a typical machine if the mode passes through the umask.
    #[cfg(unix)]
    #[test]
    fn test_commit_plan_mode_is_not_filtered_by_umask() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("cvb-commit-umask-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let target = project_dir.join("shared.sh");
        fs::write(&target, "old\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o775)).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan("umask-commit", vec![("shared.sh", "old\n", "new\n")]);
        commit_plan(&state, &plan).unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), "new\n");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o775,
            "commit must keep the exact mode regardless of the umask"
        );

        let _ = fs::remove_dir_all(base);
    }

    /// Same check for the rollback path, which also writes through a temp file.
    #[cfg(unix)]
    #[test]
    fn test_restore_file_mode_is_not_filtered_by_umask() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("cvb-restore-umask-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let target = project_dir.join("shared.sh");
        fs::write(&target, "new\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o775)).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        // Restore only overwrites a file whose digest is the planned one.
        let mut hasher = Sha256::new();
        hasher.update(b"new\n");
        let entry = JournalFileEntry {
            path: "shared.sh".to_string(),
            original_digest: "unused".to_string(),
            planned_digest: format!("{:x}", hasher.finalize()),
            original_bytes: b"old\n".to_vec(),
        };
        restore_file_to_original(&state, &entry).unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), "old\n");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o775,
            "restore must keep the exact mode regardless of the umask"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_commit_plan_rechecks_digest_before_rename() {
        let base = std::env::temp_dir().join(format!("cvb-commit-recheck-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("file.txt");
        fs::write(&file, "orig content\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "recheck-commit",
            vec![("file.txt", "orig content\n", "new\n")],
        );

        let target_clone = file.clone();
        let res = commit_plan_with_hook(&state, &plan, move |point| {
            if matches!(point, CommitCrashPoint::TempWrite(0)) {
                fs::write(&target_clone, "interfering writer content\n").unwrap();
            }
            Ok(())
        });

        match res {
            Err(ApplyError::CommitFailed(report)) => {
                assert!(report.message.contains("E-STALE"));
            }
            other => panic!("expected ApplyError::CommitFailed with Stale, got: {other:?}"),
        }

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_commit_plan_rechecks_all_targets_before_first_rename() {
        let base =
            std::env::temp_dir().join(format!("cvb-commit-all-recheck-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file_a = project_dir.join("a.rs");
        let file_b = project_dir.join("b.rs");
        let orig_a = "orig a\n";
        let orig_b = "orig b\n";
        let foreign_b = "foreign edit to b\n";
        fs::write(&file_a, orig_a).unwrap();
        fs::write(&file_b, orig_b).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "all-target-recheck",
            vec![("a.rs", orig_a, "new a\n"), ("b.rs", orig_b, "new b\n")],
        );

        let target_b = file_b.clone();
        let res = commit_plan_with_hook(&state, &plan, move |point| {
            if point == CommitCrashPoint::TempWrite(1) {
                fs::write(&target_b, foreign_b).unwrap();
            }
            Ok(())
        });

        match res {
            Err(ApplyError::CommitFailed(report)) => {
                assert!(
                    report.message.contains("E-STALE"),
                    "expected stale-target failure, got: {}",
                    report.message
                );
            }
            other => panic!("expected CommitFailed with stale-target error, got: {other:?}"),
        }

        assert_eq!(
            fs::read_to_string(&file_a).unwrap(),
            orig_a,
            "first target must not be renamed before all-target verification"
        );
        assert_eq!(
            fs::read_to_string(&file_b).unwrap(),
            foreign_b,
            "foreign content must remain untouched"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_commit_plan_records_journal_with_original_bytes() {
        let base = std::env::temp_dir().join(format!("cvb-commit-journal-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("main.rs");
        let orig = "original code\n";
        fs::write(&file, orig).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan("journal-check", vec![("main.rs", orig, "new code\n")]);

        let committed = commit_plan(&state, &plan).unwrap();
        assert_eq!(committed.files.len(), 1);
        assert_eq!(committed.files[0].original_bytes, orig.as_bytes());

        let j_path = state.dir.join("journal-check.journal");
        let read_j = read_journal(&j_path).unwrap();
        assert_eq!(read_j.files[0].original_bytes, orig.as_bytes());

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_crash_recovery_after_journal_prepared() {
        let base = std::env::temp_dir().join(format!("cvb-crash-prep-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("main.rs");
        let orig = "orig\n";
        fs::write(&file, orig).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan("crash-prep", vec![("main.rs", orig, "new\n")]);

        let _ = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::JournalPrepared {
                return Err(ApplyError::FaultInjected(
                    "crash after prepared".to_string(),
                ));
            }
            Ok(())
        });

        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        let outcome = recover_project(&fresh_state).unwrap();

        assert_eq!(outcome, Some(RecoveryOutcome::RolledBack));
        assert_eq!(fs::read_to_string(&file).unwrap(), orig);

        let j = read_journal(&fresh_state.dir.join("crash-prep.journal")).unwrap();
        assert_eq!(j.state, JournalState::RolledBack);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_crash_recovery_after_temp_write() {
        let base = std::env::temp_dir().join(format!("cvb-crash-temp-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("main.rs");
        let orig = "orig\n";
        fs::write(&file, orig).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan("crash-temp", vec![("main.rs", orig, "new\n")]);

        let _ = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::TempWrite(0) {
                return Err(ApplyError::FaultInjected(
                    "crash after temp write".to_string(),
                ));
            }
            Ok(())
        });

        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        let outcome = recover_project(&fresh_state).unwrap();

        assert_eq!(outcome, Some(RecoveryOutcome::RolledBack));
        assert_eq!(fs::read_to_string(&file).unwrap(), orig);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_crash_recovery_after_partial_rename_mix() {
        let base = std::env::temp_dir().join(format!("cvb-crash-partial-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file1 = project_dir.join("a.rs");
        let file2 = project_dir.join("b.rs");
        let orig1 = "orig a\n";
        let orig2 = "orig b\n";
        fs::write(&file1, orig1).unwrap();
        fs::write(&file2, orig2).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "crash-partial",
            vec![("a.rs", orig1, "new a\n"), ("b.rs", orig2, "new b\n")],
        );

        let _ = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::Rename(0) {
                return Err(ApplyError::FaultInjected(
                    "crash after first rename".to_string(),
                ));
            }
            Ok(())
        });

        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        let outcome = recover_project(&fresh_state).unwrap();

        assert_eq!(outcome, Some(RecoveryOutcome::RolledBack));
        assert_eq!(
            fs::read_to_string(&file1).unwrap(),
            orig1,
            "modified file must be restored to original"
        );
        assert_eq!(fs::read_to_string(&file2).unwrap(), orig2);

        let j = read_journal(&fresh_state.dir.join("crash-partial.journal")).unwrap();
        assert_eq!(j.state, JournalState::RolledBack);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_crash_recovery_after_all_renames_rolls_forward() {
        let base = std::env::temp_dir().join(format!("cvb-crash-renamed-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file1 = project_dir.join("a.rs");
        let file2 = project_dir.join("b.rs");
        let orig1 = "orig a\n";
        let orig2 = "orig b\n";
        fs::write(&file1, orig1).unwrap();
        fs::write(&file2, orig2).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "crash-all-renames",
            vec![("a.rs", orig1, "new a\n"), ("b.rs", orig2, "new b\n")],
        );

        let _ = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::Rename(1) {
                return Err(ApplyError::FaultInjected(
                    "crash after all renames".to_string(),
                ));
            }
            Ok(())
        });

        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        let outcome = recover_project(&fresh_state).unwrap();

        assert_eq!(outcome, Some(RecoveryOutcome::RolledForward));
        assert_eq!(fs::read_to_string(&file1).unwrap(), "new a\n");
        assert_eq!(fs::read_to_string(&file2).unwrap(), "new b\n");

        let j = read_journal(&fresh_state.dir.join("crash-all-renames.journal")).unwrap();
        assert_eq!(j.state, JournalState::Committed);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_crash_recovery_after_read_back_rolls_forward() {
        let base = std::env::temp_dir().join(format!("cvb-crash-readback-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("main.rs");
        fs::write(&file, "orig\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan("crash-readback", vec![("main.rs", "orig\n", "new\n")]);

        let _ = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::ReadBack {
                return Err(ApplyError::FaultInjected(
                    "crash after read back".to_string(),
                ));
            }
            Ok(())
        });

        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        let outcome = recover_project(&fresh_state).unwrap();

        assert_eq!(outcome, Some(RecoveryOutcome::RolledForward));
        assert_eq!(fs::read_to_string(&file).unwrap(), "new\n");

        let j = read_journal(&fresh_state.dir.join("crash-readback.journal")).unwrap();
        assert_eq!(j.state, JournalState::Committed);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_crash_recovery_after_second_temp_write_rolls_back() {
        let base = std::env::temp_dir().join(format!("cvb-crash-temp2-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file1 = project_dir.join("a.rs");
        let file2 = project_dir.join("b.rs");
        let orig1 = "orig a\n";
        let orig2 = "orig b\n";
        fs::write(&file1, orig1).unwrap();
        fs::write(&file2, orig2).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "crash-temp2",
            vec![("a.rs", orig1, "new a\n"), ("b.rs", orig2, "new b\n")],
        );

        let res = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::TempWrite(1) {
                return Err(ApplyError::FaultInjected(
                    "crash after second temp write".to_string(),
                ));
            }
            Ok(())
        });
        assert!(matches!(res, Err(ApplyError::FaultInjected(_))));

        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        let outcome = recover_project(&fresh_state).unwrap();

        assert_eq!(outcome, Some(RecoveryOutcome::RolledBack));
        assert_eq!(fs::read_to_string(&file1).unwrap(), orig1);
        assert_eq!(fs::read_to_string(&file2).unwrap(), orig2);

        let j = read_journal(&fresh_state.dir.join("crash-temp2.journal")).unwrap();
        assert_eq!(j.state, JournalState::RolledBack);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_crash_recovery_after_committed_transition_preserves_committed() {
        let base = std::env::temp_dir().join(format!("cvb-crash-committed-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("main.rs");
        let orig = "orig\n";
        let planned = "planned\n";
        fs::write(&file, orig).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan("crash-committed", vec![("main.rs", orig, planned)]);

        let res = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::Committed {
                return Err(ApplyError::FaultInjected(
                    "crash immediately after committed transition".to_string(),
                ));
            }
            Ok(())
        });
        assert!(matches!(res, Err(ApplyError::FaultInjected(_))));

        // General project recovery should find no unfinished journals
        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        let outcome = recover_project(&fresh_state).unwrap();
        assert_eq!(outcome, None);

        // Direct recovery on the committed journal is a no-op
        let mut journal = read_journal(&fresh_state.dir.join("crash-committed.journal")).unwrap();
        assert_eq!(journal.state, JournalState::Committed);
        let direct_outcome = recover_journal(&fresh_state, &mut journal).unwrap();
        assert_eq!(
            direct_outcome,
            RecoveryOutcome::NothingToDo(JournalState::Committed)
        );

        // Planned target bytes are preserved
        assert_eq!(fs::read_to_string(&file).unwrap(), planned);

        // Replay protection remains active
        let replay_res = apply_plan(&fresh_state, &plan);
        assert!(matches!(replay_res, Err(ApplyError::Replay { .. })));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_crash_recovery_cleans_up_stale_temp_files() {
        let base = std::env::temp_dir().join(format!("cvb-stale-temp-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file1 = project_dir.join("a.rs");
        let file2 = project_dir.join("b.rs");
        let orig1 = "orig a\n";
        let orig2 = "orig b\n";
        fs::write(&file1, orig1).unwrap();
        fs::write(&file2, orig2).unwrap();

        // Place an unrelated temp file belonging to a different transaction
        let other_temp = project_dir.join(".surgery.other-tx.0.99999.tmp");
        fs::write(&other_temp, "unrelated temp content\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "stale-temp-tx",
            vec![("a.rs", orig1, "new a\n"), ("b.rs", orig2, "new b\n")],
        );

        // Crash after both temp files are written
        let res = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::TempWrite(1) {
                return Err(ApplyError::FaultInjected(
                    "crash after temp writes".to_string(),
                ));
            }
            Ok(())
        });
        assert!(matches!(res, Err(ApplyError::FaultInjected(_))));

        // Confirm the transaction's temp files exist prior to recovery
        let temp_files_before: Vec<_> = fs::read_dir(&project_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".surgery.stale-temp-tx."))
            .collect();
        assert!(
            !temp_files_before.is_empty(),
            "expected temp files to exist before recovery"
        );

        // Run recovery on a fresh state
        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        let outcome = recover_project(&fresh_state).unwrap();
        assert_eq!(outcome, Some(RecoveryOutcome::RolledBack));

        // The transaction's temp files must be removed
        let temp_files_after: Vec<_> = fs::read_dir(&project_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".surgery.stale-temp-tx."))
            .collect();
        assert!(
            temp_files_after.is_empty(),
            "expected transaction temp files to be cleaned up after recovery, found: {temp_files_after:?}"
        );

        // The unrelated transaction's temp file must be preserved
        assert!(
            other_temp.exists(),
            "unrelated temp file was unexpectedly deleted"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_crash_recovery_conflict_leaves_unknown_content_untouched() {
        let base = std::env::temp_dir().join(format!("cvb-crash-conflict-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file1 = project_dir.join("a.rs");
        let file2 = project_dir.join("b.rs");
        let orig1 = "orig a\n";
        let orig2 = "orig b\n";
        fs::write(&file1, orig1).unwrap();
        fs::write(&file2, orig2).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "crash-conflict",
            vec![
                ("a.rs", "orig a\n", "new a\n"),
                ("b.rs", "orig b\n", "new b\n"),
            ],
        );

        let _ = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::Rename(0) {
                return Err(ApplyError::FaultInjected(
                    "crash after first rename".to_string(),
                ));
            }
            Ok(())
        });

        let alien_content = "unknown foreign edits by user/editor\n";
        fs::write(&file2, alien_content).unwrap();

        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        let outcome = recover_project(&fresh_state).unwrap();

        match outcome {
            Some(RecoveryOutcome::Conflict(conflicts)) => {
                assert_eq!(conflicts.len(), 1);
                assert_eq!(conflicts[0].path, "b.rs");
            }
            other => panic!("expected Conflict outcome, got: {other:?}"),
        }

        assert_eq!(
            fs::read_to_string(&file2).unwrap(),
            alien_content,
            "unknown content must NEVER be overwritten on recovery"
        );

        assert_eq!(fs::read_to_string(&file1).unwrap(), "orig a\n");

        let j = read_journal(&fresh_state.dir.join("crash-conflict.journal")).unwrap();
        assert_eq!(j.state, JournalState::Prepared);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_recovery_already_committed_or_rolled_back_is_noop() {
        let base = std::env::temp_dir().join(format!("cvb-crash-noop-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let mut journal = Journal {
            state: JournalState::Committed,
            id: "noop-j".to_string(),
            canonical_root: state.canonical_root.clone(),
            dev: state.dev,
            ino: state.ino,
            files: vec![],
        };

        let outcome = recover_journal(&state, &mut journal).unwrap();
        assert_eq!(
            outcome,
            RecoveryOutcome::NothingToDo(JournalState::Committed)
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_crash_recovery_conflict_propagates_restore_failure() {
        let base = std::env::temp_dir().join(format!(
            "cvb-crash-conflict-restore-fail-{}",
            std::process::id()
        ));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file1 = project_dir.join("a.rs");
        let file2 = project_dir.join("b.rs");
        fs::write(&file1, "orig a\n").unwrap();
        fs::write(&file2, "orig b\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "crash-conflict-restore-fail",
            vec![
                ("a.rs", "orig a\n", "new a\n"),
                ("b.rs", "orig b\n", "new b\n"),
            ],
        );

        let _ = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::Rename(0) {
                return Err(ApplyError::FaultInjected(
                    "crash after first rename".to_string(),
                ));
            }
            Ok(())
        });

        let alien_content = "unknown foreign edits by user/editor\n";
        fs::write(&file2, alien_content).unwrap();

        // Force restoration of a.rs to fail when opening its temporary file.
        let restore_temp = project_dir.join(format!(".restore.a.rs.{}.tmp", std::process::id()));
        fs::create_dir(&restore_temp).unwrap();

        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        let recovery = recover_project(&fresh_state);

        assert!(
            matches!(recovery, Err(ApplyError::Io { .. })),
            "expected restore I/O failure to propagate, got: {recovery:?}"
        );

        assert_eq!(fs::read_to_string(&file1).unwrap(), "new a\n");
        assert_eq!(fs::read_to_string(&file2).unwrap(), alien_content);

        let journal =
            read_journal(&fresh_state.dir.join("crash-conflict-restore-fail.journal")).unwrap();
        assert_eq!(journal.state, JournalState::Prepared);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_concurrency_simultaneous_runs_lock_or_replay() {
        let base =
            std::env::temp_dir().join(format!("cvb-concurrency-lock-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("main.rs");
        let orig = "fn main() {}\n";
        let prop = "fn main() { println!(\"applied\"); }\n";
        fs::write(&file, orig).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan("conc-tx-01", vec![("main.rs", orig, prop)]);

        let lock = ProjectLock::acquire(&state.dir).unwrap();

        let res = apply_plan(&state, &plan);
        match res {
            Err(ApplyError::Lock(LockError::Locked)) => {}
            other => panic!("expected ApplyError::Lock(Locked), got: {other:?}"),
        }

        drop(lock);

        let res_first = apply_plan(&state, &plan);
        assert!(res_first.is_ok());

        let res_second = apply_plan(&state, &plan);
        match res_second {
            Err(ApplyError::Replay { id }) => {
                assert_eq!(id, "conc-tx-01");
            }
            other => panic!("expected ApplyError::Replay, got: {other:?}"),
        }

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_ordinary_rename_failure_rolls_back_earlier_renames() {
        let base =
            std::env::temp_dir().join(format!("cvb-ordinary-rename-fail-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file_a = project_dir.join("a.rs");
        let file_b = project_dir.join("b.rs");
        let orig_a = "orig a\n";
        let orig_b = "orig b\n";
        fs::write(&file_a, orig_a).unwrap();
        fs::write(&file_b, orig_b).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "ordinary-rename-fail",
            vec![("a.rs", orig_a, "new a\n"), ("b.rs", orig_b, "new b\n")],
        );

        let res = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::BeforeRename(1) {
                return Err(ApplyError::Io {
                    path: Some("b.rs".to_string()),
                    message: "injected ordinary rename failure".to_string(),
                });
            }
            Ok(())
        });

        match res {
            Err(ApplyError::CommitFailed(report)) => {
                assert!(
                    report.message.contains("injected ordinary rename failure"),
                    "expected injected rename failure, got: {}",
                    report.message
                );
                assert_eq!(report.files.len(), 2);
                assert_eq!(report.files[0].path, "a.rs");
                assert_eq!(report.files[0].status, FileRestorationStatus::Restored);
                assert_eq!(report.files[1].path, "b.rs");
                assert_eq!(report.files[1].status, FileRestorationStatus::Restored);
            }
            other => panic!("expected CommitFailed after injected rename failure, got: {other:?}"),
        }

        assert_eq!(fs::read_to_string(&file_a).unwrap(), orig_a);
        assert_eq!(fs::read_to_string(&file_b).unwrap(), orig_b);

        let journal =
            crate::commit::journal::read_journal(&state.dir.join("ordinary-rename-fail.journal"))
                .unwrap();
        assert_eq!(journal.state, JournalState::RolledBack);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_ordinary_rename_failure_reports_restore_failure() {
        let base =
            std::env::temp_dir().join(format!("cvb-ordinary-restore-fail-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file_a = project_dir.join("a.rs");
        let file_b = project_dir.join("b.rs");
        let orig_a = "orig a\n";
        let orig_b = "orig b\n";
        fs::write(&file_a, orig_a).unwrap();
        fs::write(&file_b, orig_b).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "ordinary-restore-fail",
            vec![("a.rs", orig_a, "new a\n"), ("b.rs", orig_b, "new b\n")],
        );

        let res = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::BeforeRename(1) {
                fs::create_dir(
                    project_dir.join(format!(".restore.a.rs.{}.tmp", std::process::id())),
                )
                .unwrap();
                return Err(ApplyError::Io {
                    path: Some("b.rs".to_string()),
                    message: "injected ordinary rename failure".to_string(),
                });
            }
            Ok(())
        });

        match res {
            Err(ApplyError::CommitFailed(report)) => {
                assert!(
                    report.message.contains("injected ordinary rename failure"),
                    "expected injected rename failure, got: {}",
                    report.message
                );
                assert_eq!(report.files.len(), 2);
                for file in &report.files {
                    assert!(
                        matches!(
                            &file.status,
                            FileRestorationStatus::NotRestorable { reason }
                                if reason.contains("recovery failed")
                        ),
                        "expected restoration failure for {}, got: {:?}",
                        file.path,
                        file.status
                    );
                }
            }
            other => panic!("expected CommitFailed after restoration failure, got: {other:?}"),
        }

        assert_eq!(fs::read_to_string(&file_a).unwrap(), "new a\n");
        assert_eq!(fs::read_to_string(&file_b).unwrap(), orig_b);

        let journal =
            crate::commit::journal::read_journal(&state.dir.join("ordinary-restore-fail.journal"))
                .unwrap();
        assert_eq!(journal.state, JournalState::Prepared);
        assert_eq!(journal.files.len(), 2);
        assert_eq!(journal.files[0].original_bytes, orig_a.as_bytes());
        assert_eq!(journal.files[1].original_bytes, orig_b.as_bytes());

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_concurrency_file_modified_before_rename_rolls_back_earlier_renames() {
        let base =
            std::env::temp_dir().join(format!("cvb-concurrency-rollback-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file1 = project_dir.join("a.txt");
        let file2 = project_dir.join("b.txt");
        let orig1 = "first original\n";
        let orig2 = "second original\n";
        fs::write(&file1, orig1).unwrap();
        fs::write(&file2, orig2).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "rollback-per-rename",
            vec![
                ("a.txt", orig1, "first new\n"),
                ("b.txt", orig2, "second new\n"),
            ],
        );

        let f2_clone = file2.clone();
        let res = apply_plan_with_hook(&state, &plan, move |point| {
            if point == CommitCrashPoint::Rename(0) {
                fs::write(&f2_clone, "interfering modified content\n").unwrap();
            }
            Ok(())
        });

        match res {
            Err(ApplyError::CommitFailed(report)) => {
                assert!(report.message.contains("E-STALE"));
                assert_eq!(report.files.len(), 2);
                assert_eq!(report.files[0].path, "a.txt");
                assert_eq!(report.files[0].status, FileRestorationStatus::Restored);
                assert_eq!(report.files[1].path, "b.txt");
                assert!(matches!(
                    report.files[1].status,
                    FileRestorationStatus::NotRestorable { .. }
                ));
            }
            other => panic!("expected ApplyError::CommitFailed, got: {other:?}"),
        }

        assert_eq!(
            fs::read_to_string(&file1).unwrap(),
            orig1,
            "earlier renamed file must be rolled back to original"
        );

        assert_eq!(
            fs::read_to_string(&file2).unwrap(),
            "interfering modified content\n",
            "modified file must never be overwritten"
        );

        let j = read_journal(&state.dir.join("rollback-per-rename.journal")).unwrap();
        assert_eq!(j.state, JournalState::Prepared);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_unknown_content_modified_before_temp_write_never_overwritten() {
        let base =
            std::env::temp_dir().join(format!("cvb-unknown-before-temp-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("main.rs");
        let modified = "user modified content before surgery\n";
        fs::write(&file, modified).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "stale-before-temp",
            vec![("main.rs", "planned old\n", "planned new\n")],
        );

        let res = apply_plan(&state, &plan);
        assert!(matches!(res, Err(ApplyError::Stale { .. })));

        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            modified,
            "modified content before temp write must never be overwritten"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_concurrency_true_simultaneous_runs_race_lock_or_replay() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let base =
            std::env::temp_dir().join(format!("cvb-concurrency-race-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("main.rs");
        let orig = "fn main() {}\n";
        let prop = "fn main() { println!(\"applied\"); }\n";
        fs::write(&file, orig).unwrap();

        let state = Arc::new(init_project_state(&state_dir, &project_dir).unwrap());
        let plan = Arc::new(make_test_plan("race-tx-01", vec![("main.rs", orig, prop)]));

        let barrier = Arc::new(Barrier::new(2));

        let state1 = Arc::clone(&state);
        let plan1 = Arc::clone(&plan);
        let barrier1 = Arc::clone(&barrier);
        let h1 = thread::spawn(move || {
            barrier1.wait();
            apply_plan(&state1, &plan1)
        });

        let state2 = Arc::clone(&state);
        let plan2 = Arc::clone(&plan);
        let barrier2 = Arc::clone(&barrier);
        let h2 = thread::spawn(move || {
            barrier2.wait();
            apply_plan(&state2, &plan2)
        });

        let res1 = h1.join().expect("thread 1 panicked");
        let res2 = h2.join().expect("thread 2 panicked");

        let outcomes = [res1, res2];
        let successes = outcomes.iter().filter(|r| r.is_ok()).count();
        let failures: Vec<_> = outcomes.into_iter().filter_map(|r| r.err()).collect();

        assert_eq!(successes, 1, "exactly one concurrent apply must succeed");
        assert_eq!(failures.len(), 1, "competing apply must fail");

        match &failures[0] {
            ApplyError::Lock(LockError::Locked) => {}
            ApplyError::Replay { id } => {
                assert_eq!(id, "race-tx-01");
            }
            other => panic!("expected ApplyError::Lock(Locked) or Replay, got: {other:?}"),
        }

        assert_eq!(fs::read_to_string(&file).unwrap(), prop);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_unknown_content_modified_before_rename_never_overwritten() {
        let base =
            std::env::temp_dir().join(format!("cvb-unknown-before-rename-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("main.rs");
        let orig = "original\n";
        fs::write(&file, orig).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "stale-before-rename",
            vec![("main.rs", orig, "planned new\n")],
        );

        let file_clone = file.clone();
        let foreign = "foreign edit right before rename\n";
        let res = apply_plan_with_hook(&state, &plan, move |point| {
            if point == CommitCrashPoint::TempWrite(0) {
                fs::write(&file_clone, foreign).unwrap();
            }
            Ok(())
        });

        match res {
            Err(ApplyError::CommitFailed(report)) => {
                assert!(report.message.contains("E-STALE"));
            }
            other => panic!("expected ApplyError::CommitFailed, got: {other:?}"),
        }

        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            foreign,
            "foreign content before rename must never be overwritten"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_unknown_content_modified_after_rename_never_overwritten() {
        let base =
            std::env::temp_dir().join(format!("cvb-unknown-after-rename-{}", std::process::id()));
        let state_dir = base.join("state");
        let project_dir = base.join("project");

        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        fs::create_dir_all(&project_dir).unwrap();

        let file = project_dir.join("main.rs");
        let orig = "original\n";
        fs::write(&file, orig).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_test_plan(
            "stale-after-rename",
            vec![("main.rs", orig, "planned new\n")],
        );

        let file_clone = file.clone();
        let foreign = "foreign edit right after rename\n";
        let res = apply_plan_with_hook(&state, &plan, move |point| {
            if point == CommitCrashPoint::Rename(0) {
                fs::write(&file_clone, foreign).unwrap();
            }
            Ok(())
        });

        match res {
            Err(ApplyError::CommitFailed(report)) => {
                assert!(report.files[0].path == "main.rs");
                assert!(matches!(
                    report.files[0].status,
                    FileRestorationStatus::NotRestorable { .. }
                ));
            }
            other => panic!("expected ApplyError::CommitFailed, got: {other:?}"),
        }

        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            foreign,
            "foreign content after rename must never be overwritten"
        );

        let outcome = recover_project(&state).unwrap();
        assert!(matches!(outcome, Some(RecoveryOutcome::Conflict(_))));

        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            foreign,
            "recovery must preserve unknown content untouched"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_exit_status_codes() {
        assert_eq!(ExitStatus::Applied.code(), 0);
        assert_eq!(ExitStatus::RejectedBeforeCommit.code(), 2);
        assert_eq!(ExitStatus::UserDeclined.code(), 3);
        assert_eq!(ExitStatus::CommitFailure.code(), 4);
    }

    #[test]
    fn test_apply_error_exit_status_mapping() {
        let lock_err = ApplyError::Lock(LockError::Locked);
        assert_eq!(lock_err.exit_status(), ExitStatus::RejectedBeforeCommit);

        let recover_err = ApplyError::Recover {
            journal_path: PathBuf::from("/tmp/x"),
            id: "tx-1".to_string(),
        };
        assert_eq!(recover_err.exit_status(), ExitStatus::RejectedBeforeCommit);

        let replay_err = ApplyError::Replay {
            id: "tx-2".to_string(),
        };
        assert_eq!(replay_err.exit_status(), ExitStatus::RejectedBeforeCommit);

        let stale_err = ApplyError::Stale {
            path: "f.rs".to_string(),
            expected_digest: "a".to_string(),
            actual_digest: "b".to_string(),
        };
        assert_eq!(stale_err.exit_status(), ExitStatus::RejectedBeforeCommit);

        let fail_err = ApplyError::CommitFailed(CommitFailureReport {
            message: "I/O error".to_string(),
            files: vec![],
        });
        assert_eq!(fail_err.exit_status(), ExitStatus::CommitFailure);
    }

    #[test]
    fn test_commit_failure_report_all_restored() {
        let report = CommitFailureReport {
            message: "write failed on second target".to_string(),
            files: vec![
                FileReport {
                    path: "src/a.rs".to_string(),
                    status: FileRestorationStatus::Restored,
                },
                FileReport {
                    path: "src/b.rs".to_string(),
                    status: FileRestorationStatus::Restored,
                },
            ],
        };

        let formatted = report.to_string();
        assert!(formatted.contains("CVB: commit failed (E-IO): write failed on second target"));
        assert!(formatted.contains("src/a.rs: restored to original bytes"));
        assert!(formatted.contains("src/b.rs: restored to original bytes"));
    }

    #[test]
    fn test_commit_failure_report_conflict_not_restorable() {
        let report = CommitFailureReport {
            message: "disk content mismatch".to_string(),
            files: vec![
                FileReport {
                    path: "src/good.rs".to_string(),
                    status: FileRestorationStatus::Restored,
                },
                FileReport {
                    path: "src/alien.rs".to_string(),
                    status: FileRestorationStatus::NotRestorable {
                        reason: "conflict with unknown content (digest deadbeef, untouched)"
                            .to_string(),
                    },
                },
            ],
        };

        let formatted = report.to_string();
        assert!(formatted.contains("src/good.rs: restored to original bytes"));
        assert!(formatted.contains("src/alien.rs: not restorable: conflict with unknown content (digest deadbeef, untouched)"));
    }

    // ---------------------------------------------------------------------
    // Added and deleted files
    // ---------------------------------------------------------------------

    use crate::commit::journal::{encode_journal, list_project_journals};

    /// Entries are `(path, original, proposed)`. `None` means the file is absent
    /// on that side: an added file has no original, a deleted file no proposed.
    fn make_change_plan(id: &str, files: Vec<(&str, Option<&str>, Option<&str>)>) -> Plan {
        fn digest(text: Option<&str>) -> String {
            match text {
                Some(text) => sha256_hex(text.as_bytes()),
                None => ABSENT_DIGEST.to_string(),
            }
        }
        Plan {
            id: id.to_string(),
            digest: "plan-digest".to_string(),
            files: files
                .into_iter()
                .map(|(path, original, proposed)| PlannedFile {
                    path: path.to_string(),
                    original: original.unwrap_or("").to_string(),
                    original_digest: digest(original),
                    proposed: proposed.unwrap_or("").to_string(),
                    proposed_digest: digest(proposed),
                })
                .collect(),
        }
    }

    /// A clean temporary project; returns (base, state_dir, project_dir).
    fn fresh_project(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("cvb-{name}-{}", std::process::id()));
        if base.exists() {
            let _ = fs::remove_dir_all(&base);
        }
        let project_dir = base.join("project");
        fs::create_dir_all(&project_dir).unwrap();
        (base.clone(), base.join("state"), project_dir)
    }

    /// Sorted names of the entries directly inside `dir`.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// True when no leftover temporary file exists anywhere under `dir`.
    fn has_no_temp_files(dir: &Path) -> bool {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".surgery.") || name.starts_with(".restore.") {
                return false;
            }
            if path.is_dir() && !has_no_temp_files(&path) {
                return false;
            }
        }
        true
    }

    #[test]
    fn test_add_creates_file_in_existing_directory() {
        let (base, state_dir, project_dir) = fresh_project("add-existing-dir");
        fs::create_dir_all(project_dir.join("src")).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("add-one", vec![("src/new.rs", None, Some("fn new() {}\n"))]);
        let journal = commit_plan(&state, &plan).unwrap();

        assert_eq!(journal.state, JournalState::Committed);
        assert_eq!(
            fs::read_to_string(project_dir.join("src/new.rs")).unwrap(),
            "fn new() {}\n"
        );
        assert_eq!(names_in(&project_dir.join("src")), vec!["new.rs"]);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_add_creates_missing_directories() {
        let (base, state_dir, project_dir) = fresh_project("add-new-dirs");

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("add-deep", vec![("a/b/c.txt", None, Some("deep\n"))]);
        commit_plan(&state, &plan).unwrap();

        assert_eq!(
            fs::read_to_string(project_dir.join("a/b/c.txt")).unwrap(),
            "deep\n"
        );
        assert!(has_no_temp_files(&project_dir));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_add_rejects_existing_target_and_touches_nothing() {
        let (base, state_dir, project_dir) = fresh_project("add-exists");
        fs::write(project_dir.join("x.txt"), "mine\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("add-existing", vec![("x.txt", None, Some("other\n"))]);
        let err = commit_plan(&state, &plan).unwrap_err();

        match err {
            ApplyError::Stale {
                path,
                expected_digest,
                ..
            } => {
                assert_eq!(path, "x.txt");
                assert_eq!(expected_digest, ABSENT_DIGEST);
            }
            other => panic!("expected Stale, got {other:?}"),
        }
        assert_eq!(
            fs::read_to_string(project_dir.join("x.txt")).unwrap(),
            "mine\n"
        );
        assert!(list_project_journals(&state.dir).unwrap().is_empty());

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_add_never_overwrites_a_file_created_before_publish() {
        let (base, state_dir, project_dir) = fresh_project("add-race");

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("add-race", vec![("late.txt", None, Some("ours\n"))]);
        let late = project_dir.join("late.txt");

        let result = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::BeforeRename(0) {
                fs::write(&late, "theirs\n").unwrap();
            }
            Ok(())
        });

        assert!(matches!(result, Err(ApplyError::CommitFailed(_))));
        assert_eq!(fs::read_to_string(&late).unwrap(), "theirs\n");
        assert_eq!(names_in(&project_dir), vec!["late.txt"]);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_add_rejects_symlinked_ancestor() {
        let (base, state_dir, project_dir) = fresh_project("add-symlink");
        fs::create_dir_all(project_dir.join("real")).unwrap();
        std::os::unix::fs::symlink(project_dir.join("real"), project_dir.join("link")).unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("add-link", vec![("link/f.txt", None, Some("x\n"))]);
        let err = commit_plan(&state, &plan).unwrap_err();

        assert!(err.to_string().contains("not a plain directory"), "{err}");
        assert!(names_in(&project_dir.join("real")).is_empty());
        assert!(list_project_journals(&state.dir).unwrap().is_empty());

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_add_rejects_a_file_where_a_directory_is_needed() {
        let (base, state_dir, project_dir) = fresh_project("add-file-in-way");
        fs::write(project_dir.join("a"), "plain file\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("add-blocked", vec![("a/b.txt", None, Some("x\n"))]);
        let err = commit_plan(&state, &plan).unwrap_err();

        assert!(err.to_string().contains("not a plain directory"), "{err}");
        assert_eq!(
            fs::read_to_string(project_dir.join("a")).unwrap(),
            "plain file\n"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_delete_removes_file() {
        let (base, state_dir, project_dir) = fresh_project("delete-one");
        fs::write(project_dir.join("gone.txt"), "bye\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("del-one", vec![("gone.txt", Some("bye\n"), None)]);
        let journal = commit_plan(&state, &plan).unwrap();

        assert_eq!(journal.state, JournalState::Committed);
        assert!(!project_dir.join("gone.txt").exists());

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_delete_rejects_a_modified_file() {
        let (base, state_dir, project_dir) = fresh_project("delete-stale");
        fs::write(project_dir.join("gone.txt"), "changed since planning\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("del-stale", vec![("gone.txt", Some("bye\n"), None)]);

        assert!(matches!(
            commit_plan(&state, &plan),
            Err(ApplyError::Stale { .. })
        ));
        assert_eq!(
            fs::read_to_string(project_dir.join("gone.txt")).unwrap(),
            "changed since planning\n"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_delete_rolls_back_with_original_bytes_and_mode() {
        use std::os::unix::fs::PermissionsExt;

        let (base, state_dir, project_dir) = fresh_project("delete-rollback");
        let script = project_dir.join("gone.sh");
        fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(project_dir.join("keep.txt"), "a\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan(
            "del-rollback",
            vec![
                ("gone.sh", Some("#!/bin/sh\necho hi\n"), None),
                ("keep.txt", Some("a\n"), Some("b\n")),
            ],
        );

        let result = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::BeforeRename(1) {
                return Err(ApplyError::Io {
                    path: None,
                    message: "simulated failure".to_string(),
                });
            }
            Ok(())
        });

        assert!(matches!(result, Err(ApplyError::CommitFailed(_))));
        assert_eq!(fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho hi\n");
        assert_eq!(
            fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o750,
            "a deleted file must come back with its original mode"
        );
        assert_eq!(
            fs::read_to_string(project_dir.join("keep.txt")).unwrap(),
            "a\n"
        );
        assert!(has_no_temp_files(&project_dir));

        let _ = fs::remove_dir_all(base);
    }

    /// A project holding one file to update and one to delete, plus a plan that
    /// also adds a file in two new directories.
    fn mixed_project(name: &str) -> (PathBuf, PathBuf, PathBuf, Plan) {
        use std::os::unix::fs::PermissionsExt;

        let (base, state_dir, project_dir) = fresh_project(name);
        fs::write(project_dir.join("u.txt"), "u-old\n").unwrap();
        fs::write(project_dir.join("d.txt"), "d-old\n").unwrap();
        fs::set_permissions(project_dir.join("d.txt"), fs::Permissions::from_mode(0o750)).unwrap();

        let plan = make_change_plan(
            "mixed-tx",
            vec![
                ("new/sub/added.txt", None, Some("added\n")),
                ("u.txt", Some("u-old\n"), Some("u-new\n")),
                ("d.txt", Some("d-old\n"), None),
            ],
        );
        (base, state_dir, project_dir, plan)
    }

    #[test]
    fn test_mixed_add_update_delete_commits_together() {
        let (base, state_dir, project_dir, plan) = mixed_project("mixed-commit");

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let journal = commit_plan(&state, &plan).unwrap();

        assert_eq!(journal.state, JournalState::Committed);
        assert_eq!(
            fs::read_to_string(project_dir.join("new/sub/added.txt")).unwrap(),
            "added\n"
        );
        assert_eq!(
            fs::read_to_string(project_dir.join("u.txt")).unwrap(),
            "u-new\n"
        );
        assert!(!project_dir.join("d.txt").exists());
        assert!(has_no_temp_files(&project_dir));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_mixed_failure_rolls_back_as_a_unit() {
        let (base, state_dir, project_dir, plan) = mixed_project("mixed-rollback");

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let result = commit_plan_with_hook(&state, &plan, |point| {
            // The add and the update are already published; the delete is not.
            if point == CommitCrashPoint::BeforeRename(2) {
                return Err(ApplyError::Io {
                    path: None,
                    message: "simulated failure".to_string(),
                });
            }
            Ok(())
        });

        assert!(matches!(result, Err(ApplyError::CommitFailed(_))));
        assert!(
            !project_dir.join("new").exists(),
            "created directories are removed"
        );
        assert_eq!(
            fs::read_to_string(project_dir.join("u.txt")).unwrap(),
            "u-old\n"
        );
        assert_eq!(
            fs::read_to_string(project_dir.join("d.txt")).unwrap(),
            "d-old\n"
        );
        assert!(has_no_temp_files(&project_dir));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_two_adds_share_one_new_directory_and_roll_back_together() {
        let (base, state_dir, project_dir) = fresh_project("add-shared-dir");

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan(
            "add-shared",
            vec![
                ("shared/a.txt", None, Some("a\n")),
                ("shared/b.txt", None, Some("b\n")),
            ],
        );

        let result = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::BeforeRename(1) {
                return Err(ApplyError::Io {
                    path: None,
                    message: "simulated failure".to_string(),
                });
            }
            Ok(())
        });

        assert!(matches!(result, Err(ApplyError::CommitFailed(_))));
        assert!(
            names_in(&project_dir).is_empty(),
            "the shared directory is gone too"
        );

        // The same plan succeeds when nothing fails.
        let plan = make_change_plan(
            "add-shared-ok",
            vec![
                ("shared/a.txt", None, Some("a\n")),
                ("shared/b.txt", None, Some("b\n")),
            ],
        );
        commit_plan(&state, &plan).unwrap();
        assert_eq!(
            names_in(&project_dir.join("shared")),
            vec!["a.txt", "b.txt"]
        );

        let _ = fs::remove_dir_all(base);
    }

    /// Crash the mixed transaction at every step it takes and check that recovery
    /// always leaves the tree entirely as it was or entirely as planned.
    #[test]
    fn test_crash_matrix_for_mixed_transaction_is_all_or_nothing() {
        use std::os::unix::fs::PermissionsExt;

        // Record the steps of an uninterrupted run.
        let (base, state_dir, project_dir, plan) = mixed_project("matrix-record");
        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let mut points = Vec::new();
        commit_plan_with_hook(&state, &plan, |point| {
            points.push(point);
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(base);

        assert!(points.contains(&CommitCrashPoint::DirectoriesCreated));
        assert!(
            points.len() >= 10,
            "unexpectedly short step list: {points:?}"
        );

        for (crash_at, crash_point) in points.iter().enumerate() {
            let name = format!("matrix-{crash_at}");
            let (base, state_dir, project_dir, plan) = mixed_project(&name);
            let state = init_project_state(&state_dir, &project_dir).unwrap();

            let mut seen = 0;
            let result = commit_plan_with_hook(&state, &plan, |_point| {
                let current = seen;
                seen += 1;
                if current == crash_at {
                    return Err(ApplyError::FaultInjected(format!("step {current}")));
                }
                Ok(())
            });
            assert!(
                matches!(result, Err(ApplyError::FaultInjected(_))),
                "step {crash_at} ({:?}) did not crash",
                crash_point
            );

            let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
            let outcome = recover_project(&fresh_state).unwrap();

            let added = project_dir.join("new/sub/added.txt");
            let u = fs::read_to_string(project_dir.join("u.txt")).unwrap();
            let d_path = project_dir.join("d.txt");

            let is_original = !project_dir.join("new").exists()
                && u == "u-old\n"
                && fs::read_to_string(&d_path).ok().as_deref() == Some("d-old\n")
                && fs::metadata(&d_path).unwrap().permissions().mode() & 0o777 == 0o750;
            let is_planned = fs::read_to_string(&added).ok().as_deref() == Some("added\n")
                && u == "u-new\n"
                && !d_path.exists();

            assert!(
                is_original ^ is_planned,
                "crash at step {crash_at} ({:?}): tree is neither fully original nor fully planned",
                crash_point
            );
            match outcome {
                Some(RecoveryOutcome::RolledBack) => assert!(is_original, "step {crash_at}"),
                Some(RecoveryOutcome::RolledForward) | None => {
                    assert!(is_planned, "step {crash_at}")
                }
                other => panic!("step {crash_at}: unexpected outcome {other:?}"),
            }
            assert!(
                has_no_temp_files(&project_dir),
                "crash at step {crash_at} ({:?}) left temporary files",
                crash_point
            );

            let _ = fs::remove_dir_all(base);
        }
    }

    #[test]
    fn test_recovery_leaves_foreign_content_at_an_added_path() {
        let (base, state_dir, project_dir) = fresh_project("recover-foreign");

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("add-foreign", vec![("x.txt", None, Some("ours\n"))]);
        let _ = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::Rename(0) {
                return Err(ApplyError::FaultInjected("crash after publish".to_string()));
            }
            Ok(())
        });

        // Somebody replaces our file before recovery runs.
        fs::write(project_dir.join("x.txt"), "theirs\n").unwrap();

        let fresh_state = init_project_state(&state_dir, &project_dir).unwrap();
        match recover_project(&fresh_state).unwrap() {
            Some(RecoveryOutcome::Conflict(conflicts)) => {
                assert_eq!(conflicts.len(), 1);
                assert_eq!(conflicts[0].path, "x.txt");
            }
            other => panic!("expected a conflict, got {other:?}"),
        }
        assert_eq!(
            fs::read_to_string(project_dir.join("x.txt")).unwrap(),
            "theirs\n"
        );

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_update_only_journal_has_no_extension_block() {
        let (base, state_dir, project_dir) = fresh_project("ext-none");
        fs::write(project_dir.join("a.txt"), "old\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("ext-none", vec![("a.txt", Some("old\n"), Some("new\n"))]);
        let _ = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::JournalPrepared {
                return Err(ApplyError::FaultInjected("crash".to_string()));
            }
            Ok(())
        });

        let path = state.dir.join("ext-none.journal");
        let raw = fs::read(&path).unwrap();
        assert_eq!(raw, encode_journal(&read_journal(&path).unwrap()));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_journal_records_modes_and_created_directories() {
        let (base, state_dir, project_dir, plan) = mixed_project("ext-recorded");

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let _ = commit_plan_with_hook(&state, &plan, |point| {
            if point == CommitCrashPoint::JournalPrepared {
                return Err(ApplyError::FaultInjected("crash".to_string()));
            }
            Ok(())
        });

        let ext = read_journal_ext(&state.dir, "mixed-tx").unwrap();
        assert_eq!(ext.entries.len(), 3);
        assert_eq!(ext.entries[0].created_dirs, vec!["new", "new/sub"]);
        assert_eq!(ext.entries[1], EntryExt::default());
        assert_eq!(ext.entries[2].mode, 0o750);

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_plan_entry_that_changes_nothing_is_rejected() {
        let (base, state_dir, project_dir) = fresh_project("no-change");

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan("nothing", vec![("x.txt", None, None)]);
        assert!(matches!(
            commit_plan(&state, &plan),
            Err(ApplyError::Io { .. })
        ));

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_plan_naming_a_path_twice_is_rejected() {
        let (base, state_dir, project_dir) = fresh_project("dup-path");
        fs::write(project_dir.join("same.txt"), "x\n").unwrap();

        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan(
            "dup",
            vec![
                ("same.txt", Some("x\n"), None),
                ("same.txt", None, Some("y\n")),
            ],
        );
        let err = commit_plan(&state, &plan).unwrap_err();

        assert!(err.to_string().contains("more than once"), "{err}");
        assert_eq!(
            fs::read_to_string(project_dir.join("same.txt")).unwrap(),
            "x\n"
        );

        let _ = fs::remove_dir_all(base);
    }

    /// Recovery classifies a file before it restores it; these two tests call the
    /// restore helpers directly to pin their own guard against the file changing
    /// in between.
    fn journal_entry_for(
        path: &str,
        original: Option<&str>,
        planned: Option<&str>,
    ) -> JournalFileEntry {
        let digest = |text: Option<&str>| match text {
            Some(text) => sha256_hex(text.as_bytes()),
            None => ABSENT_DIGEST.to_string(),
        };
        JournalFileEntry {
            path: path.to_string(),
            original_digest: digest(original),
            planned_digest: digest(planned),
            original_bytes: original.unwrap_or("").as_bytes().to_vec(),
        }
    }

    #[test]
    fn test_remove_added_file_refuses_content_that_is_not_ours() {
        let (base, state_dir, project_dir) = fresh_project("remove-added-guard");
        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let entry = journal_entry_for("x.txt", None, Some("ours\n"));

        // Somebody else's content: left alone, reported as stale.
        fs::write(project_dir.join("x.txt"), "theirs\n").unwrap();
        assert!(matches!(
            remove_added_file(&state, &entry),
            Err(ApplyError::Stale { .. })
        ));
        assert_eq!(
            fs::read_to_string(project_dir.join("x.txt")).unwrap(),
            "theirs\n"
        );

        // Our content: removed. Already gone: fine.
        fs::write(project_dir.join("x.txt"), "ours\n").unwrap();
        remove_added_file(&state, &entry).unwrap();
        assert!(!project_dir.join("x.txt").exists());
        remove_added_file(&state, &entry).unwrap();

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn test_recreate_deleted_file_never_replaces_an_existing_file() {
        let (base, state_dir, project_dir) = fresh_project("recreate-guard");
        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let entry = journal_entry_for("gone.txt", Some("original\n"), None);
        let ext = EntryExt {
            mode: 0o640,
            created_dirs: Vec::new(),
        };

        // A different file took the name: untouched, reported as stale.
        fs::write(project_dir.join("gone.txt"), "someone else's\n").unwrap();
        assert!(matches!(
            recreate_deleted_file(&state, &entry, &ext),
            Err(ApplyError::Stale { .. })
        ));
        assert_eq!(
            fs::read_to_string(project_dir.join("gone.txt")).unwrap(),
            "someone else's\n"
        );

        // The original bytes are already back: nothing to do.
        fs::write(project_dir.join("gone.txt"), "original\n").unwrap();
        recreate_deleted_file(&state, &entry, &ext).unwrap();

        // Truly missing: recreated with the original bytes and no temp file left.
        fs::remove_file(project_dir.join("gone.txt")).unwrap();
        recreate_deleted_file(&state, &entry, &ext).unwrap();
        assert_eq!(
            fs::read_to_string(project_dir.join("gone.txt")).unwrap(),
            "original\n"
        );
        assert!(has_no_temp_files(&project_dir));

        let _ = fs::remove_dir_all(base);
    }

    /// An added file named in `add_modes` gets exactly that mode, whatever the
    /// umask; one that is not named gets the default.
    #[test]
    fn test_apply_plan_with_modes_sets_the_exact_mode_of_added_files() {
        use std::os::unix::fs::PermissionsExt;
        let (base, state_dir, project_dir) = fresh_project("add-modes");
        let state = init_project_state(&state_dir, &project_dir).unwrap();
        let plan = make_change_plan(
            "add-modes",
            vec![
                ("tool.sh", None, Some("#!/bin/sh\n")),
                ("plain.txt", None, Some("x\n")),
            ],
        );
        let mut modes = HashMap::new();
        modes.insert("tool.sh".to_string(), 0o775);

        apply_plan_with_modes(&state, &plan, &modes).unwrap();

        let mode = |name: &str| {
            fs::metadata(project_dir.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("tool.sh"), 0o775);
        // Not named: the default 0o666 filtered by the umask, never executable.
        assert_eq!(mode("plain.txt") & 0o111, 0);
        assert!(has_no_temp_files(&project_dir));
        let _ = fs::remove_dir_all(base);
    }
}
