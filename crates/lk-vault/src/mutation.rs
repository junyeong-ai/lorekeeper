use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::VaultError;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MutationPlan {
    steps: Vec<Step>,
}

/// What a guard pins, which decides what a difference found at preflight or recovery means.
/// Every guard names one (`MutationPlan::require`), so no dependency is guarded without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pin {
    /// A file a writer may change: a page, a queue file or Lore state that is rewritten in
    /// place. Finding it different or gone is that writer's `VaultError::MutationConflict`.
    Editable,
    /// A capture its store never rewrites while a plan depends on it: an evidence archive, an
    /// RSS original's payload or manifest, a retained input, a screening packet or sealed
    /// roster, an audit screening state or packet, or a Work's manifest, observations, seal
    /// and publication receipts. Finding it different or gone is the integrity failure
    /// `VaultError::RetainedCaptureChanged`.
    Retained,
}

/// Bytes a capture read, with what they pin once a plan guards them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pinned {
    pub raw: String,
    pub pin: Pin,
}

impl Pinned {
    pub fn new(raw: String, pin: Pin) -> Self {
        Self { raw, pin }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum Step {
    RequireAbsent {
        path: PathBuf,
    },
    /// An immutable capture (an archive, a retained RSS manifest or payload, a retained input)
    /// that must hold exactly `expected`: no writer edits it, so a difference is an integrity
    /// failure (`VaultError::RetainedCaptureChanged`), never a conflict with a writer.
    RequireRetained {
        path: PathBuf,
        expected: String,
    },
    Create {
        path: PathBuf,
        after: String,
    },
    Edit {
        path: PathBuf,
        before: String,
        after: String,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
        expected: String,
    },
    Remove {
        path: PathBuf,
        expected: String,
    },
}

impl Step {
    fn is_guard(&self) -> bool {
        match self {
            Self::RequireAbsent { .. } | Self::RequireRetained { .. } => true,
            Self::Edit { before, after, .. } => before == after,
            _ => false,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    plan: MutationPlan,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Progress {
    plan_revision: String,
    completed: usize,
    checksum: String,
}

impl Progress {
    fn new(plan_revision: String, completed: usize) -> Self {
        let checksum = Self::checksum(&plan_revision, completed);
        Self {
            plan_revision,
            completed,
            checksum,
        }
    }

    fn checksum(plan_revision: &str, completed: usize) -> String {
        lk_core::concept::file_revision(&format!("{plan_revision}:{completed}"))
    }
}

impl MutationPlan {
    pub fn has_changes(&self) -> bool {
        self.steps.iter().any(|step| !step.is_guard())
    }

    /// Check publication address ownership without publishing or recovering a plan.
    /// Missing names are tested in disposable directory-only probes on their target filesystem.
    pub fn validate_addresses(&self, root: &Path) -> Result<(), VaultError> {
        validate_addresses(&lk_core::fs::canonicalize(root)?, self)
    }

    /// The plan's one change, when it makes no other. Publishing it is atomic by itself.
    fn sole_change(&self) -> Option<&Step> {
        let mut changes = self.steps.iter().filter(|step| !step.is_guard());
        changes.next().filter(|_| changes.next().is_none())
    }

    /// Append a validated publication/dependency group, preserving its step order.
    pub fn extend(&mut self, other: MutationPlan) {
        self.steps.extend(other.steps);
    }

    pub fn require_absent(&mut self, path: impl Into<PathBuf>) {
        self.steps.push(Step::RequireAbsent { path: path.into() });
    }

    pub fn create(&mut self, path: impl Into<PathBuf>, after: String) {
        self.steps.push(Step::Create {
            path: path.into(),
            after,
        });
    }

    pub fn publish(
        &mut self,
        root: &Path,
        path: impl Into<PathBuf>,
        after: String,
    ) -> Result<(), VaultError> {
        let path = path.into();
        let full = crate::writable_page_path(root, &path)?;
        crate::writer::refuse_format_change(&full, &after)?;
        match fs::read_to_string(full) {
            Ok(before) => self.edit(path, before, after),
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.create(path, after),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    /// Publish from the snapshot that produced the output, never a newly read baseline.
    pub fn publish_expected(
        &mut self,
        root: &Path,
        path: impl Into<PathBuf>,
        before: Option<String>,
        after: String,
    ) -> Result<(), VaultError> {
        let path = path.into();
        let full = crate::writable_page_path(root, &path)?;
        crate::writer::refuse_format_change(&full, &after)?;
        match before {
            Some(before) => self.edit(path, before, after),
            None => self.create(path, after),
        }
        Ok(())
    }

    pub fn edit(&mut self, path: impl Into<PathBuf>, before: String, after: String) {
        if before != after {
            self.steps.push(Step::Edit {
                path: path.into(),
                before,
                after,
            });
        }
    }

    /// Edit `path` from `before`, the bytes earlier steps may pin as an editable dependency:
    /// an edit from exactly those bytes guards them itself, so it takes their pins' place.
    pub fn edit_pinned(&mut self, path: impl Into<PathBuf>, before: String, after: String) {
        let path = path.into();
        self.steps.retain(|step| {
            !matches!(step, Step::Edit { path: pinned, before: from, after: to }
                if *pinned == path && *from == before && *to == before)
        });
        self.edit(path, before, after);
    }

    /// Pin an existing dependency even when no replacement is needed: it must hold `expected`
    /// through the rest of the plan and recovery. An editable file is an equal-before/after
    /// edit, so a difference is a writer's conflict; a retained capture is
    /// `Step::RequireRetained`, so a difference is an integrity failure.
    pub fn require(&mut self, path: impl Into<PathBuf>, expected: String, pin: Pin) {
        let path = path.into();
        self.steps.push(match pin {
            Pin::Editable => Step::Edit {
                path,
                before: expected.clone(),
                after: expected,
            },
            Pin::Retained => Step::RequireRetained { path, expected },
        });
    }

    /// `require` with bytes a capture read and what they pin.
    pub fn require_pinned(&mut self, path: impl Into<PathBuf>, pinned: Pinned) {
        self.require(path, pinned.raw, pinned.pin);
    }

    pub fn rename(&mut self, from: impl Into<PathBuf>, to: impl Into<PathBuf>, expected: String) {
        self.steps.push(Step::Rename {
            from: from.into(),
            to: to.into(),
            expected,
        });
    }

    pub fn remove(&mut self, path: impl Into<PathBuf>, expected: String) {
        self.steps.push(Step::Remove {
            path: path.into(),
            expected,
        });
    }
}

/// Excludes cooperating writers without reading or recovering pending mutations.
pub struct MutationClaim {
    root: PathBuf,
    journal: PathBuf,
    _lock: File,
}

#[cfg(unix)]
impl std::os::fd::AsFd for MutationClaim {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self._lock)
    }
}

impl MutationClaim {
    pub fn acquire(root: &Path) -> Result<Self, VaultError> {
        Self::acquire_with_wait(root, false)
    }

    pub fn acquire_waiting(root: &Path) -> Result<Self, VaultError> {
        Self::acquire_with_wait(root, true)
    }

    fn acquire_with_wait(root: &Path, wait: bool) -> Result<Self, VaultError> {
        let root = lk_core::fs::canonicalize(root)?;
        let state = root.join(".lorekeeper/mutation");
        if !lk_core::fs::canonical_prefix(&state).starts_with(&root) {
            return Err(io::Error::other("mutation state escapes vault").into());
        }
        create_directories(&state)?;
        let state = lk_core::fs::canonicalize(state)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
        }
        let lock = lk_core::fs::open_lock_file(
            &state.join("lock"),
            lk_core::fs::LockFileAccess::ReadWrite,
            Some(0o666),
        )?;
        if wait {
            lock.lock()?;
        } else {
            match lock.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Err(VaultError::MutationBusy),
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        Ok(Self {
            root,
            journal: state.join("pending.json"),
            _lock: lock,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn into_session(self) -> Result<MutationSession, VaultError> {
        MutationSession::from_claim(self)
    }
}

/// Serializes cooperating graph mutations and resumes their durable write plans.
pub struct MutationSession {
    root: PathBuf,
    addresses: PlanAddresses,
    journal: PathBuf,
    _lock: File,
    precondition: Option<Precondition>,
}

type Precondition = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

impl MutationSession {
    pub fn acquire(root: &Path) -> Result<Self, VaultError> {
        Self::acquire_with_wait(root, false)
    }

    pub fn acquire_waiting(root: &Path) -> Result<Self, VaultError> {
        Self::acquire_with_wait(root, true)
    }

    fn acquire_with_wait(root: &Path, wait: bool) -> Result<Self, VaultError> {
        Self::from_claim(MutationClaim::acquire_with_wait(root, wait)?)
    }

    fn from_claim(claim: MutationClaim) -> Result<Self, VaultError> {
        let MutationClaim {
            root,
            journal,
            _lock,
        } = claim;
        let session = Self {
            addresses: PlanAddresses::new(&root)?,
            root,
            journal,
            _lock,
            precondition: None,
        };
        match fs::read(&session.journal) {
            Ok(bytes) => {
                let journal: Journal = serde_json::from_slice(&bytes)
                    .map_err(|e| io::Error::other(format!("invalid mutation journal: {e}")))?;
                if journal.version != 1 {
                    return Err(io::Error::other("unsupported or invalid mutation journal").into());
                }
                session.recover(&journal)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => session.clear_progress()?,
            Err(e) => return Err(e.into()),
        }
        Ok(session)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Require `precondition` before every plan this session publishes. It runs under the
    /// writer lock after preflight and immediately before the plan's first write, so a refusal
    /// publishes nothing: a selection checked only when the lock was taken cannot change under
    /// a plan that is still being derived or verified.
    pub fn with_precondition(
        mut self,
        precondition: impl Fn() -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.precondition = Some(Box::new(precondition));
        self
    }

    /// Run the precondition alone, immediately before a write this session's holder makes
    /// outside the journal (retention of discarded state). Like the check inside
    /// [`Self::apply`], it answers for the moment it runs.
    pub fn validate(&self) -> Result<(), VaultError> {
        match &self.precondition {
            Some(precondition) => precondition().map_err(VaultError::PublicationRefused),
            None => Ok(()),
        }
    }

    /// Publishes `plan` whole or, when a guard or target no longer holds its expected bytes, not
    /// at all. Several changes go through the journal, which a later session completes after an
    /// interruption; a single one is published atomically and leaves nothing to complete.
    pub fn apply(&self, plan: MutationPlan) -> Result<(), VaultError> {
        if lk_core::fs::try_exists(&self.journal)? {
            return Err(io::Error::other(
                "a mutation is pending; recover it before starting another plan",
            )
            .into());
        }
        if plan.steps.is_empty() {
            return Ok(());
        }
        self.preflight(&plan)?;
        self.validate()?;
        if let Some(change) = plan.sole_change() {
            return self.perform(change);
        }
        self.clear_progress()?;
        let journal = Journal { version: 1, plan };
        self.save(&journal)?;
        self.complete(&journal, &Self::plan_revision(&journal)?, 0)
    }

    fn path(&self, relative: &Path) -> Result<PathBuf, VaultError> {
        self.addresses.file(relative)
    }

    fn read(&self, path: &Path) -> Result<Option<String>, VaultError> {
        match fs::read_to_string(self.path(path)?) {
            Ok(content) => Ok(Some(content)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn same_entry(&self, from: &Path, to: &Path) -> Result<bool, VaultError> {
        Ok(lk_core::fs::canonicalize(self.path(from)?)?
            == lk_core::fs::canonicalize(self.path(to)?)?)
    }

    fn conflict(path: &Path) -> VaultError {
        io::Error::other(format!("mutation conflict at {}; preserve the journal and reconcile the changed file before retrying", path.display())).into()
    }

    fn preflight(&self, plan: &MutationPlan) -> Result<(), VaultError> {
        validate_addresses(&self.root, plan)?;
        Self::validate_retained_guards(plan)?;
        let mut state: HashMap<PathBuf, Option<String>> = HashMap::new();
        for step in &plan.steps {
            let paths: Vec<&Path> = match step {
                Step::RequireAbsent { path }
                | Step::RequireRetained { path, .. }
                | Step::Create { path, .. }
                | Step::Edit { path, .. }
                | Step::Remove { path, .. } => {
                    vec![path]
                }
                Step::Rename { from, to, .. } => vec![from, to],
            };
            for &path in &paths {
                if !state.contains_key(path) {
                    state.insert(path.to_owned(), self.read(path)?);
                }
            }
            match step {
                Step::RequireAbsent { path } => {
                    if state[path].is_some() {
                        return Err(VaultError::MutationConflict(path.clone()));
                    }
                }
                Step::RequireRetained { path, expected } => {
                    if state[path].as_ref() != Some(expected) {
                        return Err(VaultError::RetainedCaptureChanged(path.clone()));
                    }
                }
                Step::Create { path, after } => {
                    if state[path].is_some() {
                        return Err(VaultError::MutationConflict(path.clone()));
                    }
                    state.insert(path.clone(), Some(after.clone()));
                }
                Step::Edit {
                    path,
                    before,
                    after,
                } => {
                    if state[path].as_ref() != Some(before) {
                        return Err(VaultError::MutationConflict(path.clone()));
                    }
                    state.insert(path.clone(), Some(after.clone()));
                }
                Step::Rename { from, to, expected } => {
                    if state[from].as_ref() != Some(expected) {
                        return Err(VaultError::MutationConflict(from.clone()));
                    }
                    if state[to].is_some() && from != to && !self.same_entry(from, to)? {
                        return Err(VaultError::MutationConflict(to.clone()));
                    }
                    state.insert(from.clone(), None);
                    state.insert(to.clone(), Some(expected.clone()));
                }
                Step::Remove { path, expected } => {
                    if state[path].as_ref() != Some(expected) {
                        return Err(VaultError::MutationConflict(path.clone()));
                    }
                    state.insert(path.clone(), None);
                }
            }
        }
        Ok(())
    }

    fn validate_retained_guards(plan: &MutationPlan) -> Result<(), VaultError> {
        let mut retained: HashMap<&Path, Option<&str>> = HashMap::new();
        for step in &plan.steps {
            let states: Vec<(&Path, Option<&str>)> = match step {
                Step::RequireAbsent { path } | Step::Remove { path, .. } => vec![(path, None)],
                Step::Create { path, after }
                | Step::Edit { path, after, .. }
                | Step::RequireRetained {
                    path,
                    expected: after,
                } => {
                    vec![(path, Some(after))]
                }
                Step::Rename { from, to, expected } if from == to => vec![(to, Some(expected))],
                Step::Rename { from, to, expected } => vec![(from, None), (to, Some(expected))],
            };
            for (path, after) in states {
                if let Some(expected) = retained.get(path)
                    && after != *expected
                {
                    return Err(Self::conflict(path));
                }
            }
            match step {
                Step::RequireAbsent { path } => {
                    retained.insert(path, None);
                }
                Step::Edit {
                    path,
                    before,
                    after,
                } if before == after => {
                    retained.insert(path, Some(before));
                }
                Step::RequireRetained { path, expected } => {
                    retained.insert(path, Some(expected));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn save(&self, journal: &Journal) -> Result<(), VaultError> {
        let bytes =
            serde_json::to_vec(journal).map_err(|e| VaultError::Serialization(e.to_string()))?;
        lk_core::fs::write_atomic(&self.journal, &bytes, Some(0o600))?;
        Ok(())
    }

    fn plan_revision(journal: &Journal) -> Result<String, VaultError> {
        let plan = serde_json::to_string(&journal.plan)
            .map_err(|e| VaultError::Serialization(e.to_string()))?;
        Ok(lk_core::concept::file_revision(&plan))
    }

    fn progress_path(&self) -> PathBuf {
        self.journal.with_file_name("progress.json")
    }

    /// Completes the journaled plan an interrupted session left.
    fn recover(&self, journal: &Journal) -> Result<(), VaultError> {
        validate_addresses(&self.root, &journal.plan)?;
        Self::validate_retained_guards(&journal.plan)?;
        let plan_revision = Self::plan_revision(journal)?;
        let mut completed = 0;
        match fs::read(self.progress_path()) {
            Ok(bytes) => {
                let progress: Progress = serde_json::from_slice(&bytes)
                    .map_err(|e| io::Error::other(format!("invalid mutation progress: {e}")))?;
                if progress.plan_revision != plan_revision
                    || progress.checksum
                        != Progress::checksum(&progress.plan_revision, progress.completed)
                    || progress.completed > journal.plan.steps.len()
                {
                    return Err(
                        io::Error::other("mutation progress does not match its plan").into(),
                    );
                }
                completed = progress.completed;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        for step in &journal.plan.steps[..completed] {
            if let Step::RequireAbsent { path } = step
                && self.read(path)?.is_some()
            {
                return Err(Self::conflict(path));
            }
            if let Step::Edit {
                path,
                before,
                after,
            } = step
                && before == after
                && self.read(path)?.as_ref() != Some(before)
            {
                return Err(Self::conflict(path));
            }
            if let Step::RequireRetained { path, expected } = step
                && self.read(path)?.as_ref() != Some(expected)
            {
                return Err(VaultError::RetainedCaptureChanged(path.clone()));
            }
        }
        self.complete(journal, &plan_revision, completed)
    }

    /// Takes the journaled plan from its `completed` step to its end and retires the journal.
    fn complete(
        &self,
        journal: &Journal,
        plan_revision: &str,
        mut completed: usize,
    ) -> Result<(), VaultError> {
        let steps = &journal.plan.steps;
        let last_change = steps.iter().rposition(|step| !step.is_guard());
        while let Some(step) = steps.get(completed) {
            self.perform(step).map_err(|error| match error {
                VaultError::MutationConflict(path) => Self::conflict(&path),
                error => error,
            })?;
            completed += 1;
            // Replaying the last change changes nothing, so only one that another follows is
            // recorded as done.
            if step.is_guard() || last_change < Some(completed) {
                continue;
            }
            let progress = Progress::new(plan_revision.to_owned(), completed);
            let bytes = serde_json::to_vec(&progress)
                .map_err(|e| VaultError::Serialization(e.to_string()))?;
            lk_core::fs::write_atomic(&self.progress_path(), &bytes, Some(0o600))?;
        }
        // The plan goes first: progress without its plan is discarded, while a plan without its
        // progress would replay early steps over the state later ones left.
        fs::remove_file(&self.journal)?;
        sync_parent(&self.journal)?;
        self.clear_progress()
    }

    /// Checks a guard, or makes a change unless it is already made.
    fn perform(&self, step: &Step) -> Result<(), VaultError> {
        let conflict = |path: &Path| Err(VaultError::MutationConflict(path.to_path_buf()));
        match step {
            Step::RequireAbsent { path } => {
                if self.read(path)?.is_some() {
                    return conflict(path);
                }
            }
            Step::RequireRetained { path, expected } => {
                if self.read(path)?.as_ref() != Some(expected) {
                    return Err(VaultError::RetainedCaptureChanged(path.clone()));
                }
            }
            Step::Create { path, after } => {
                let current = self.read(path)?;
                if current.as_ref() != Some(after) {
                    if current.is_some() {
                        return conflict(path);
                    }
                    let absolute = self.path(path)?;
                    if let Some(parent) = absolute.parent() {
                        create_directories(parent)?;
                    }
                    lk_core::fs::write_atomic(&absolute, after.as_bytes(), None)?;
                }
            }
            Step::Edit {
                path,
                before,
                after,
            } => {
                let current = self.read(path)?;
                if current.as_ref() != Some(after) {
                    if current.as_ref() != Some(before) {
                        return conflict(path);
                    }
                    lk_core::fs::write_atomic(&self.path(path)?, after.as_bytes(), None)?;
                }
            }
            Step::Rename { from, to, expected } => {
                let source = self.read(from)?;
                let target = self.read(to)?;
                if source.is_none() && target.as_ref() == Some(expected) {
                    return Ok(());
                }
                if source.as_ref() != Some(expected) {
                    return conflict(from);
                }
                if target.is_some() && !self.same_entry(from, to)? {
                    return conflict(to);
                }
                let from = self.path(from)?;
                let to = self.path(to)?;
                lk_core::fs::sync_file(&File::open(&from)?)?;
                if let Some(parent) = to.parent() {
                    create_directories(parent)?;
                }
                fs::rename(&from, &to)?;
                sync_parent(&from)?;
                sync_parent(&to)?;
            }
            Step::Remove { path, expected } => {
                if let Some(current) = self.read(path)? {
                    if &current != expected {
                        return conflict(path);
                    }
                    let path = self.path(path)?;
                    fs::remove_file(&path)?;
                    sync_parent(&path)?;
                }
            }
        }
        Ok(())
    }

    /// Progress a crash leaves behind without its plan is discarded by the next session, so its
    /// removal need not be durable.
    fn clear_progress(&self) -> Result<(), VaultError> {
        match fs::remove_file(self.progress_path()) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

/// The addresses a plan may name in one vault: files inside it that no symlink of their own
/// reaches, outside the recovery state.
struct PlanAddresses {
    vault: crate::VaultRoot,
    recovery: PathBuf,
}

impl PlanAddresses {
    fn new(root: &Path) -> io::Result<Self> {
        Ok(Self {
            vault: crate::VaultRoot::new(root)?,
            recovery: crate::address::destination(&root.join(".lorekeeper/mutation"))?,
        })
    }

    fn file(&self, relative: &Path) -> Result<PathBuf, VaultError> {
        if self
            .vault
            .destination(relative)?
            .starts_with(&self.recovery)
        {
            return Err(io::Error::other("mutation cannot replace its recovery state").into());
        }
        let path = self.vault.root().join(relative);
        if lk_core::fs::symlink_metadata(&path).is_ok_and(|entry| entry.is_symlink()) {
            return Err(io::Error::other(format!(
                "mutation requires a direct file address: {}",
                relative.display()
            ))
            .into());
        }
        Ok(path)
    }
}

fn validate_addresses(root: &Path, plan: &MutationPlan) -> Result<(), VaultError> {
    let mut entries = PlannedEntries::new(root)?;
    let validation = plan.steps.iter().try_for_each(|step| entries.add(step));
    entries.close()?;
    validation
}

/// The file entries a plan's steps address, resolved as the destination filesystem names them,
/// so that publication refuses two steps that reach one entry under different spellings, or a
/// file and a directory that overlap.
pub(crate) struct PlannedEntries {
    addresses: PlanAddresses,
    /// Each entry with the addresses that reach it and whether a step writes it.
    owners: std::collections::BTreeMap<PathBuf, (std::collections::BTreeSet<PathBuf>, bool)>,
    resolver: crate::address::PlannedAddressResolver,
}

impl PlannedEntries {
    pub(crate) fn new(root: &Path) -> io::Result<Self> {
        Ok(Self {
            addresses: PlanAddresses::new(root)?,
            owners: Default::default(),
            resolver: Default::default(),
        })
    }

    /// Entries planned around `plan`'s steps.
    pub(crate) fn around(root: &Path, plan: &MutationPlan) -> Result<Self, VaultError> {
        let mut entries = Self::new(&lk_core::fs::canonicalize(root)?)?;
        match plan.steps.iter().try_for_each(|step| entries.add(step)) {
            Ok(()) => Ok(entries),
            Err(error) => {
                entries.close()?;
                Err(error)
            }
        }
    }

    fn add(&mut self, step: &Step) -> Result<(), VaultError> {
        let (paths, writes): (Vec<&Path>, bool) = match step {
            Step::RequireAbsent { path } | Step::RequireRetained { path, .. } => {
                (vec![path], false)
            }
            Step::Edit {
                path,
                before,
                after,
            } => (vec![path], before != after),
            Step::Create { path, .. } | Step::Remove { path, .. } => (vec![path], true),
            Step::Rename { from, to, .. } => (vec![from, to], true),
        };
        let mut previous = None;
        for path in paths {
            let resolved = self.resolve(path)?;
            if let Some(addresses) = self.overlap(&resolved, writes) {
                return Err(io::Error::other(format!(
                    "mutation file paths {} and {} overlap as file and directory",
                    addresses.first().expect("registered address").display(),
                    path.display()
                ))
                .into());
            }
            if matches!(step, Step::Rename { .. }) && previous.as_ref() == Some(&resolved) {
                let owner = self
                    .owners
                    .get_mut(&resolved)
                    .expect("registered rename source");
                owner.0.clear();
                owner.0.insert(path.to_owned());
                continue;
            }
            let (addresses, has_writes) = self.owners.entry(resolved.clone()).or_default();
            if let Some(prior) = addresses.iter().find(|prior| prior.as_path() != path)
                && (writes || *has_writes)
            {
                return Err(io::Error::other(format!(
                    "mutation paths {} and {} address the same file entry; use one exact address",
                    prior.display(),
                    path.display()
                ))
                .into());
            }
            addresses.insert(path.to_owned());
            *has_writes |= writes;
            previous = Some(resolved);
        }
        Ok(())
    }

    /// Plans `path` as an absence a step guards.
    pub(crate) fn guard_absent(&mut self, path: &Path) -> Result<(), VaultError> {
        self.add(&Step::RequireAbsent {
            path: path.to_path_buf(),
        })
    }

    /// Whether a new file at `path` reaches no entry a step addresses, under any spelling, and
    /// overlaps none as file and directory; if so it is planned, so a later file cannot take it.
    pub(crate) fn admit_new_file(&mut self, path: &Path) -> Result<bool, VaultError> {
        let resolved = self.resolve(path)?;
        if self.owners.contains_key(&resolved) || self.overlap(&resolved, true).is_some() {
            return Ok(false);
        }
        self.owners
            .insert(resolved, ([path.to_owned()].into(), true));
        Ok(true)
    }

    /// Whether a step addresses a directory above `path`, under any spelling, so that no new file
    /// beside `path` can be planned either.
    pub(crate) fn is_enclosed(&mut self, path: &Path) -> Result<bool, VaultError> {
        let resolved = self.resolve(path)?;
        Ok(resolved
            .ancestors()
            .skip(1)
            .any(|ancestor| self.owners.contains_key(ancestor)))
    }

    fn resolve(&mut self, path: &Path) -> Result<PathBuf, VaultError> {
        Ok(self.resolver.resolve(&self.addresses.file(path)?)?)
    }

    /// The addresses of a planned entry that is an ancestor or a descendant of `resolved`, when
    /// either it or `resolved` is written.
    fn overlap(
        &self,
        resolved: &Path,
        writes: bool,
    ) -> Option<&std::collections::BTreeSet<PathBuf>> {
        let ancestor = resolved.ancestors().skip(1).find_map(|parent| {
            self.owners
                .get(parent)
                .filter(|(_, prior_writes)| writes || *prior_writes)
        });
        let descendant = self
            .owners
            .range(resolved.to_path_buf()..)
            .take_while(|(candidate, _)| candidate.starts_with(resolved))
            .find_map(|(candidate, owner)| {
                (candidate.as_path() != resolved && (writes || owner.1)).then_some(owner)
            });
        ancestor.or(descendant).map(|(addresses, _)| addresses)
    }

    /// Removes the directory-only probes that resolved missing names.
    pub(crate) fn close(self) -> Result<(), VaultError> {
        Ok(self.resolver.close()?)
    }
}

/// Creates `path` and its missing ancestors, each durable in its parent.
fn create_directories(path: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    for directory in path.ancestors() {
        if lk_core::fs::try_exists(directory)? {
            break;
        }
        missing.push(directory);
    }
    fs::create_dir_all(path)?;
    missing.into_iter().try_for_each(sync_parent)
}

fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        lk_core::fs::sync_directory(parent)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unusable_lock_is_not_reported_as_contention() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(".lorekeeper/mutation/lock")).unwrap();
        assert!(matches!(
            MutationClaim::acquire(root.path()),
            Err(VaultError::Io(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_mutation_lock_symlink_refuses_without_recovery() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(".lorekeeper/mutation");
        fs::create_dir_all(&state).unwrap();
        let target = root.path().join("target");
        fs::write(&target, b"retained").unwrap();
        fs::write(state.join("pending.json"), b"unverified journal").unwrap();
        std::os::unix::fs::symlink(&target, state.join("lock")).unwrap();
        assert!(matches!(
            MutationClaim::acquire(root.path()),
            Err(VaultError::Io(_))
        ));
        assert_eq!(fs::read(target).unwrap(), b"retained");
        assert_eq!(
            fs::read(state.join("pending.json")).unwrap(),
            b"unverified journal"
        );
    }

    fn plan() -> MutationPlan {
        let mut p = MutationPlan::default();
        p.rename("Old.md", "new.md", "original".into());
        p.edit("links.md", "Old.md".into(), "new.md".into());
        p
    }

    #[test]
    fn a_mutation_claim_preserves_pending_work_until_a_session_recovers_it() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.create("page.md", "new".into());
        let revision = lk_core::concept::file_revision(&serde_json::to_string(&plan).unwrap());
        session.save(&Journal { version: 1, plan }).unwrap();
        let journal = session.journal.clone();
        let progress = journal.with_file_name("progress.json");
        fs::write(
            &progress,
            serde_json::to_vec(&Progress::new(revision, 0)).unwrap(),
        )
        .unwrap();
        let pending_bytes = fs::read(&journal).unwrap();
        let progress_bytes = fs::read(&progress).unwrap();
        drop(session);

        let claim = MutationClaim::acquire(root.path()).unwrap();
        assert_eq!(claim.root(), root.path().canonicalize().unwrap());
        assert!(matches!(
            MutationClaim::acquire(root.path()),
            Err(VaultError::MutationBusy)
        ));
        assert!(matches!(
            MutationSession::acquire(root.path()),
            Err(VaultError::MutationBusy)
        ));
        assert!(!root.path().join("page.md").exists());
        assert_eq!(fs::read(&journal).unwrap(), pending_bytes);
        assert_eq!(fs::read(&progress).unwrap(), progress_bytes);
        let session = claim.into_session().unwrap();
        assert!(matches!(
            MutationClaim::acquire(root.path()),
            Err(VaultError::MutationBusy)
        ));
        assert_eq!(
            fs::read_to_string(root.path().join("page.md")).unwrap(),
            "new"
        );
        assert!(!journal.exists());
        assert!(!progress.exists());
        drop(session);
        assert!(MutationClaim::acquire(root.path()).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn alias_writes_refuse_before_journaling_but_read_guards_can_share_an_entry() {
        for scenario in ["edits", "guard-edit", "create", "guards"] {
            let root = tempfile::tempdir().unwrap();
            fs::create_dir(root.path().join("real")).unwrap();
            std::os::unix::fs::symlink("real", root.path().join("alias")).unwrap();
            fs::write(root.path().join("real/page.md"), "before").unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let mut plan = MutationPlan::default();
            match scenario {
                "edits" => {
                    plan.edit("alias/page.md", "before".into(), "first".into());
                    plan.edit("real/page.md", "before".into(), "second".into());
                }
                "guard-edit" => {
                    plan.require("alias/page.md", "before".into(), crate::Pin::Editable);
                    plan.edit("real/page.md", "before".into(), "after".into());
                }
                "create" => {
                    plan.create("alias/new/deep.md", "first".into());
                    plan.create("real/new/deep.md", "second".into());
                }
                "guards" => {
                    plan.require("alias/page.md", "before".into(), crate::Pin::Editable);
                    plan.require("real/page.md", "before".into(), crate::Pin::Editable);
                }
                _ => unreachable!(),
            }
            assert_eq!(
                session.apply(plan).is_ok(),
                scenario == "guards",
                "{scenario}"
            );
            assert_eq!(
                fs::read_to_string(root.path().join("real/page.md")).unwrap(),
                "before"
            );
            assert!(!root.path().join("real/new").exists());
            assert!(!session.journal.exists());
            assert!(!session.journal.with_file_name("progress.json").exists());
        }
    }

    #[test]
    fn preflight_preserves_sequential_edits_renames_and_distinct_hard_links() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("Old.md"), "before").unwrap();
        fs::hard_link(root.path().join("Old.md"), root.path().join("hard.md")).unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.edit("Old.md", "before".into(), "first".into());
        plan.rename("Old.md", "old.md", "first".into());
        plan.edit("old.md", "first".into(), "second".into());
        plan.require("old.md", "second".into(), crate::Pin::Editable);
        plan.rename("old.md", "old.md", "second".into());
        plan.edit("hard.md", "before".into(), "independent".into());
        plan.create("new.md", "retained".into());
        plan.require("new.md", "retained".into(), crate::Pin::Editable);
        session.apply(plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("old.md")).unwrap(),
            "second"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("hard.md")).unwrap(),
            "independent"
        );
        assert!(!session.journal.exists());
    }

    #[test]
    fn an_edit_from_pinned_bytes_takes_their_pins_place() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("r.md"), "read").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.require("r.md", "read".into(), crate::Pin::Editable);
        plan.edit_pinned("r.md", "read".into(), "resolved".into());
        session.apply(plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("r.md")).unwrap(),
            "resolved"
        );
        let mut plan = MutationPlan::default();
        plan.require("r.md", "resolved".into(), crate::Pin::Editable);
        plan.edit("r.md", "resolved".into(), "again".into());
        assert!(
            session.apply(plan).is_err(),
            "an ordinary edit never overrides a pin"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("r.md")).unwrap(),
            "resolved"
        );
    }

    #[test]
    fn missing_address_collisions_refuse_before_any_publication() {
        for (first, second) in [
            ("Review.md", "review.md"),
            ("caf\u{e9}.md", "cafe\u{301}.md"),
            ("Group/page.md", "group/page.md"),
            ("Group/one.md", "group/two.md"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let probe = tempfile::tempdir_in(root.path()).unwrap();
            let full = probe.path().join(first);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, "probe").unwrap();
            let aliases = probe.path().join(second).exists();
            probe.close().unwrap();
            fs::write(root.path().join("existing.md"), "before").unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let mut plan = MutationPlan::default();
            plan.edit("existing.md", "before".into(), "after".into());
            plan.create(first, "first".into());
            plan.create(second, "second".into());
            assert_eq!(session.apply(plan).is_ok(), !aliases, "{first}, {second}");
            assert_eq!(
                fs::read_to_string(root.path().join("existing.md")).unwrap(),
                if aliases { "before" } else { "after" }
            );
            assert_eq!(root.path().join(first).exists(), !aliases);
            assert_eq!(root.path().join(second).exists(), !aliases);
            assert!(!session.journal.exists());
            assert!(!session.journal.with_file_name("progress.json").exists());
            assert!(walkdir::WalkDir::new(root.path()).into_iter().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".lorekeeper-address-")
            }));
            drop(session);
            MutationSession::acquire(root.path()).unwrap();
        }
    }

    #[test]
    fn planned_files_cannot_also_be_directories_and_invalid_names_leave_no_probes() {
        for (first, second) in [
            ("new.md", "new.md/child.md"),
            ("new.md/child.md", "new.md"),
            ("valid.md", "invalid\0.md"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let mut plan = MutationPlan::default();
            plan.create(first, "first".into());
            plan.create(second, "second".into());
            assert!(session.apply(plan).is_err(), "{first}, {second}");
            assert!(!root.path().join(first).exists());
            assert!(!session.journal.exists());
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn retained_guards_cannot_be_invalidated_by_later_owned_writes() {
        for scenario in ["edit", "restore", "create"] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let mut plan = MutationPlan::default();
            if scenario != "create" {
                fs::write(root.path().join("page.md"), "before").unwrap();
                plan.require("page.md", "before".into(), crate::Pin::Editable);
                plan.edit("page.md", "before".into(), "after".into());
                if scenario == "restore" {
                    plan.edit("page.md", "after".into(), "before".into());
                }
            } else {
                plan.require_absent("page.md");
                plan.create("page.md", "after".into());
            }
            assert!(session.apply(plan).is_err());
            assert!(!session.journal.exists());
            assert_eq!(
                fs::read_to_string(root.path().join("page.md"))
                    .ok()
                    .as_deref(),
                if scenario != "create" {
                    Some("before")
                } else {
                    None
                }
            );
        }
    }

    #[test]
    fn recovery_refuses_legacy_plans_that_invalidate_retained_guards() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("page.md"), "before").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.require("page.md", "before".into(), crate::Pin::Editable);
        plan.edit("page.md", "before".into(), "after".into());
        session.save(&Journal { version: 1, plan }).unwrap();
        let path = session.journal.clone();
        let original = fs::read(&path).unwrap();
        drop(session);
        assert!(MutationSession::acquire(root.path()).is_err());
        assert_eq!(
            fs::read_to_string(root.path().join("page.md")).unwrap(),
            "before"
        );
        assert_eq!(fs::read(path).unwrap(), original);
    }

    #[test]
    fn absence_guards_refuse_creation_before_publication_and_during_recovery() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("gate.md"), "expected").unwrap();
        fs::write(root.path().join("target.md"), "before").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.require_absent("missing.md");
        plan.edit("gate.md", "expected".into(), "done".into());
        plan.edit("target.md", "before".into(), "after".into());
        fs::write(root.path().join("missing.md"), "external").unwrap();
        assert!(session.preflight(&plan).is_err());
        assert!(!session.journal.exists());
        fs::remove_file(root.path().join("missing.md")).unwrap();
        let journal = Journal { version: 1, plan };
        session.save(&journal).unwrap();
        fs::write(root.path().join("gate.md"), "external").unwrap();
        assert!(session.recover(&journal).is_err());
        fs::write(root.path().join("missing.md"), "external").unwrap();
        fs::write(root.path().join("gate.md"), "expected").unwrap();
        drop(session);
        assert!(MutationSession::acquire(root.path()).is_err());
        assert_eq!(
            fs::read_to_string(root.path().join("target.md")).unwrap(),
            "before"
        );
        fs::remove_file(root.path().join("missing.md")).unwrap();
        let _session = MutationSession::acquire(root.path()).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("target.md")).unwrap(),
            "after"
        );
    }

    #[test]
    fn recovery_uses_small_progress_receipts_without_rewriting_the_plan() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("page.md"), "a").unwrap();
        fs::write(root.path().join("guard.md"), "expected").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.edit("page.md", "a".into(), "b".into());
        plan.edit("page.md", "b".into(), "c".into());
        plan.edit("guard.md", "expected".into(), "done".into());
        let journal = Journal { version: 1, plan };
        session.save(&journal).unwrap();
        let original = fs::read(&session.journal).unwrap();
        fs::write(root.path().join("guard.md"), "external").unwrap();
        assert!(session.recover(&journal).is_err());
        assert_eq!(fs::read(&session.journal).unwrap(), original);
        let receipt: Progress = serde_json::from_slice(
            &fs::read(session.journal.with_file_name("progress.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(receipt.completed, 2);
        drop(session);
        fs::write(root.path().join("guard.md"), "expected").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("page.md")).unwrap(),
            "c"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("guard.md")).unwrap(),
            "done"
        );
        assert!(!session.journal.exists());
        assert!(!session.journal.with_file_name("progress.json").exists());
    }

    #[test]
    fn assertions_before_a_failed_transition_do_not_create_progress() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("dependency.md"), "retained").unwrap();
        fs::write(root.path().join("gate.md"), "expected").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.require("dependency.md", "retained".into(), crate::Pin::Editable);
        plan.require_absent("missing.md");
        plan.require("dependency.md", "retained".into(), crate::Pin::Editable);
        plan.edit("gate.md", "expected".into(), "done".into());
        session.preflight(&plan).unwrap();
        let journal = Journal { version: 1, plan };
        session.save(&journal).unwrap();
        let bytes = fs::read(&session.journal).unwrap();
        fs::write(root.path().join("gate.md"), "external").unwrap();
        assert!(session.recover(&journal).is_err());
        assert_eq!(fs::read(&session.journal).unwrap(), bytes);
        assert!(!session.journal.with_file_name("progress.json").exists());
        fs::write(root.path().join("gate.md"), "expected").unwrap();
        fs::write(root.path().join("dependency.md"), "changed").unwrap();
        drop(session);
        assert!(MutationSession::acquire(root.path()).is_err());
        assert_eq!(
            fs::read_to_string(root.path().join("gate.md")).unwrap(),
            "expected"
        );
        fs::write(root.path().join("dependency.md"), "retained").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("gate.md")).unwrap(),
            "done"
        );
        assert!(!session.journal.exists());
    }

    #[test]
    fn guard_runs_preserve_the_last_transition_checkpoint_and_replay_the_suffix() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("dependency.md"), "retained").unwrap();
        fs::write(root.path().join("gate.md"), "expected").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.require("dependency.md", "retained".into(), crate::Pin::Editable);
        plan.require_absent("missing.md");
        plan.create("published.md", "published".into());
        plan.require("published.md", "published".into(), crate::Pin::Editable);
        plan.require("dependency.md", "retained".into(), crate::Pin::Editable);
        plan.edit("gate.md", "expected".into(), "done".into());
        let journal = Journal { version: 1, plan };
        session.save(&journal).unwrap();
        fs::write(root.path().join("gate.md"), "external").unwrap();
        assert!(session.recover(&journal).is_err());
        let path = session.journal.with_file_name("progress.json");
        let bytes = fs::read(&path).unwrap();
        assert_eq!(
            serde_json::from_slice::<Progress>(&bytes)
                .unwrap()
                .completed,
            3
        );
        fs::write(root.path().join("dependency.md"), "changed").unwrap();
        fs::write(root.path().join("gate.md"), "expected").unwrap();
        drop(session);
        assert!(MutationSession::acquire(root.path()).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(
            fs::read_to_string(root.path().join("published.md")).unwrap(),
            "published"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("gate.md")).unwrap(),
            "expected"
        );
        fs::write(root.path().join("dependency.md"), "retained").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("gate.md")).unwrap(),
            "done"
        );
        assert!(!session.journal.exists());
        assert!(!path.exists());
    }

    #[test]
    fn recovery_accepts_legacy_progress_inside_guard_runs_and_rechecks_their_inputs() {
        for (completed, missing) in [1, 2, 4, 5]
            .into_iter()
            .flat_map(|completed| [false, true].map(|missing| (completed, missing)))
        {
            let root = tempfile::tempdir().unwrap();
            fs::write(root.path().join("dependency.md"), "retained").unwrap();
            fs::write(root.path().join("gate.md"), "expected").unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let mut plan = MutationPlan::default();
            plan.require("dependency.md", "retained".into(), crate::Pin::Editable);
            plan.require_absent("missing.md");
            plan.create("published.md", "published".into());
            plan.require("published.md", "published".into(), crate::Pin::Editable);
            plan.require("dependency.md", "retained".into(), crate::Pin::Editable);
            plan.edit("gate.md", "expected".into(), "done".into());
            let revision = lk_core::concept::file_revision(&serde_json::to_string(&plan).unwrap());
            session.save(&Journal { version: 1, plan }).unwrap();
            let progress = session.journal.with_file_name("progress.json");
            let bytes = serde_json::to_vec(&Progress::new(revision, completed)).unwrap();
            lk_core::fs::write_atomic(&progress, &bytes, Some(0o600)).unwrap();
            fs::write(root.path().join("published.md"), "published").unwrap();
            let changed = if missing {
                "missing.md"
            } else {
                "dependency.md"
            };
            fs::write(root.path().join(changed), "changed").unwrap();
            drop(session);
            assert!(MutationSession::acquire(root.path()).is_err());
            assert_eq!(fs::read(&progress).unwrap(), bytes);
            assert_eq!(
                fs::read_to_string(root.path().join("gate.md")).unwrap(),
                "expected"
            );
            if missing {
                fs::remove_file(root.path().join(changed)).unwrap();
            } else {
                fs::write(root.path().join(changed), "retained").unwrap();
            }
            let session = MutationSession::acquire(root.path()).unwrap();
            assert_eq!(
                fs::read_to_string(root.path().join("gate.md")).unwrap(),
                "done"
            );
            assert!(!session.journal.exists());
            assert!(!progress.exists());
        }
    }

    #[test]
    fn recovery_replays_a_pure_guard_tail_after_a_checkpointed_transition() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("page.md"), "before").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.edit("page.md", "before".into(), "after".into());
        plan.require("page.md", "after".into(), crate::Pin::Editable);
        plan.require_absent("missing.md");
        let revision = lk_core::concept::file_revision(&serde_json::to_string(&plan).unwrap());
        session.save(&Journal { version: 1, plan }).unwrap();
        let journal = session.journal.clone();
        let bytes = fs::read(&journal).unwrap();
        let progress = journal.with_file_name("progress.json");
        lk_core::fs::write_atomic(
            &progress,
            &serde_json::to_vec(&Progress::new(revision, 1)).unwrap(),
            Some(0o600),
        )
        .unwrap();
        fs::write(root.path().join("page.md"), "after").unwrap();
        fs::write(root.path().join("missing.md"), "external").unwrap();
        drop(session);
        assert!(MutationSession::acquire(root.path()).is_err());
        assert_eq!(fs::read(&journal).unwrap(), bytes);
        assert_eq!(
            fs::read_to_string(root.path().join("page.md")).unwrap(),
            "after"
        );
        fs::remove_file(root.path().join("missing.md")).unwrap();
        let _session = MutationSession::acquire(root.path()).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("page.md")).unwrap(),
            "after"
        );
        assert!(!journal.exists());
        assert!(!progress.exists());
    }

    #[test]
    fn recovery_rechecks_preserved_dependencies_before_retiring_originals() {
        for damaged in [None, Some("archive.md"), Some("receipt.json")] {
            for remove in [false, true] {
                let root = tempfile::tempdir().unwrap();
                fs::write(root.path().join("original.md"), "original").unwrap();
                fs::write(root.path().join("sentinel.md"), "expected").unwrap();
                let session = MutationSession::acquire(root.path()).unwrap();
                let mut plan = MutationPlan::default();
                for path in ["archive.md", "receipt.json"] {
                    plan.create(path, "preserved".into());
                    plan.require(path, "preserved".into(), crate::Pin::Editable);
                }
                plan.edit("sentinel.md", "expected".into(), "done".into());
                plan.remove("original.md", "original".into());
                let journal = Journal { version: 1, plan };
                session.save(&journal).unwrap();
                fs::write(root.path().join("sentinel.md"), "external").unwrap();
                assert!(session.recover(&journal).is_err());
                let progress_path = session.journal.with_file_name("progress.json");
                let progress_bytes = fs::read(&progress_path).unwrap();
                let progress: Progress = serde_json::from_slice(&progress_bytes).unwrap();
                assert_eq!(progress.completed, 3);
                let journal_path = session.journal.clone();
                let journal_bytes = fs::read(&journal_path).unwrap();
                if let Some(path) = damaged {
                    if remove {
                        fs::remove_file(root.path().join(path)).unwrap();
                    } else {
                        fs::write(root.path().join(path), "changed").unwrap();
                    }
                }
                fs::write(root.path().join("sentinel.md"), "expected").unwrap();
                drop(session);
                let resumed = MutationSession::acquire(root.path());
                if damaged.is_some() {
                    assert!(resumed.is_err());
                    assert_eq!(
                        fs::read_to_string(root.path().join("original.md")).unwrap(),
                        "original"
                    );
                    assert_eq!(
                        fs::read_to_string(root.path().join("sentinel.md")).unwrap(),
                        "expected"
                    );
                    assert_eq!(fs::read(&journal_path).unwrap(), journal_bytes);
                    assert_eq!(fs::read(&progress_path).unwrap(), progress_bytes);
                } else {
                    assert!(resumed.is_ok());
                    assert!(!root.path().join("original.md").exists());
                    assert!(!journal_path.exists());
                    assert!(!progress_path.exists());
                }
            }
        }
    }

    #[test]
    fn rss_selection_recovery_rechecks_completed_object_and_membership_guards() {
        for damage in [None, Some("payload"), Some("membership")] {
            let root = tempfile::tempdir().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let event: lk_core::event::Event = serde_json::from_value(serde_json::json!({"id":"feed:2026-10-18:0000000000000001","source_id":"feed","source_type":"rss","timestamp":"2026-10-18T00:00:00Z","date":"2026-10-18","title":"Original","body":"Explicit mechanism","url":null,"author":null,"labels":[],"category":null,"performance_category":null,"is_self":false,"is_personal":false,"metadata":{}})).unwrap();
            let capture =
                lk_core::rss_original::RssOriginalCapture::from_events(&[&event]).unwrap();
            let reference = crate::publish_rss_original(&session, &capture).unwrap();
            let origin = Path::new("daily/feed/2026-10-18.md");
            let concept = Path::new("wiki/concepts/alpha.md");
            fs::create_dir_all(root.path().join(origin.parent().unwrap())).unwrap();
            fs::create_dir_all(root.path().join(concept.parent().unwrap())).unwrap();
            let source = format!(
                "---\ntype: daily\nsource: feed\ncreated: 2026-10-18\nsource_record: {}\n---\n# Daily\n\n## Related Concepts\n\n- [Alpha](../../wiki/concepts/alpha.md)\n",
                serde_json::json!({"rss_original":reference})
            );
            let selection = lk_core::rss_evidence::RssEventSelection {
                event_id: event.id.to_string(),
                revision: capture.manifest.events[0].revision.clone(),
            };
            let source = crate::accumulate_rss_evidence(
                root.path(),
                origin,
                &source,
                Some(&capture.manifest),
                &[(concept.to_string_lossy().into(), vec![selection.clone()])],
            )
            .unwrap();
            fs::write(root.path().join(origin), &source).unwrap();
            let before = "---\ntype: concept\n---\n# Alpha\nBefore.";
            fs::write(root.path().join(concept), before).unwrap();
            let citation = lk_core::concept::Citation {
                path: origin.to_string_lossy().into(),
                revision: selection.revision.clone(),
                rss_event: Some(lk_core::rss_evidence::RssEventSelector {
                    schema: lk_core::rss_evidence::RSS_EVIDENCE_SCHEMA.into(),
                    event_id: selection.event_id,
                }),
            };
            let mut plan = MutationPlan::default();
            crate::guard_rss_citation(&mut plan, root.path(), concept, &citation).unwrap();
            plan.edit(concept, before.into(), before.replace("Before", "After"));
            let journal = Journal { version: 1, plan };
            session.save(&journal).unwrap();
            fs::write(root.path().join(concept), "external edit").unwrap();
            assert!(session.recover(&journal).is_err());
            let progress_path = session.journal.with_file_name("progress.json");
            assert!(!progress_path.exists());
            let journal_bytes = fs::read(&session.journal).unwrap();
            if damage == Some("payload") {
                fs::write(
                    root.path().join(format!(
                        "{}/events/{}.json",
                        lk_core::rss_original::RSS_ORIGINAL_STORE,
                        selection.revision
                    )),
                    "corrupt",
                )
                .unwrap();
            } else if damage == Some("membership") {
                fs::write(
                    root.path().join(origin),
                    source.replace("[Alpha]", "[Changed]"),
                )
                .unwrap();
            }
            fs::write(root.path().join(concept), before).unwrap();
            drop(session);
            let resumed = MutationSession::acquire(root.path());
            if damage.is_some() {
                assert!(resumed.is_err());
                assert_eq!(
                    fs::read_to_string(root.path().join(concept)).unwrap(),
                    before
                );
                assert!(!progress_path.exists());
                assert_eq!(
                    fs::read(root.path().join(".lorekeeper/mutation/pending.json")).unwrap(),
                    journal_bytes
                );
            } else {
                assert!(resumed.is_ok());
                assert!(
                    fs::read_to_string(root.path().join(concept))
                        .unwrap()
                        .contains("After")
                );
            }
        }
    }

    #[test]
    fn orphaned_progress_is_removed_before_a_new_plan() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let progress = session.journal.with_file_name("progress.json");
        fs::write(&progress, "orphaned").unwrap();
        drop(session);
        let session = MutationSession::acquire(root.path()).unwrap();
        assert!(!progress.exists());
        let mut plan = MutationPlan::default();
        plan.create("page.md", "new".into());
        session.apply(plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("page.md")).unwrap(),
            "new"
        );
    }

    #[test]
    fn mismatched_progress_preserves_the_pending_plan() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.create("page.md", "new".into());
        session.save(&Journal { version: 1, plan }).unwrap();
        let receipt = Progress::new("different".into(), 1);
        fs::write(
            session.journal.with_file_name("progress.json"),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        drop(session);
        assert!(MutationSession::acquire(root.path()).is_err());
        assert!(!root.path().join("page.md").exists());
        assert!(
            root.path()
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
    }

    #[test]
    fn a_corrupt_cursor_cannot_skip_unfinished_writes() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.create("page.md", "new".into());
        let revision = lk_core::concept::file_revision(&serde_json::to_string(&plan).unwrap());
        session.save(&Journal { version: 1, plan }).unwrap();
        let mut receipt = Progress::new(revision, 0);
        receipt.completed = 1;
        fs::write(
            session.journal.with_file_name("progress.json"),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        drop(session);
        assert!(MutationSession::acquire(root.path()).is_err());
        assert!(!root.path().join("page.md").exists());
        assert!(
            root.path()
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
    }

    #[test]
    fn a_pending_plan_cannot_be_overwritten_by_the_next_result() {
        let root = tempfile::tempdir().unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut first = MutationPlan::default();
        first.create("first.md", "first".into());
        session
            .save(&Journal {
                version: 1,
                plan: first,
            })
            .unwrap();
        let pending = fs::read(&session.journal).unwrap();
        let mut next = MutationPlan::default();
        next.create("next.md", "next".into());
        assert!(session.apply(next).is_err());
        assert_eq!(fs::read(&session.journal).unwrap(), pending);
        assert!(!root.path().join("next.md").exists());
        drop(session);
        let _session = MutationSession::acquire(root.path()).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("first.md")).unwrap(),
            "first"
        );
    }

    #[test]
    fn rename_does_not_accept_a_distinct_hard_link_as_a_spelling_alias() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("old.md"), "original").unwrap();
        fs::hard_link(root.path().join("old.md"), root.path().join("new.md")).unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.rename("old.md", "new.md", "original".into());
        assert!(session.apply(plan).is_err());
        assert!(root.path().join("old.md").exists());
        assert!(root.path().join("new.md").exists());
        assert!(!session.journal.exists());
    }

    #[test]
    fn a_changed_retained_capture_is_an_integrity_failure_and_a_changed_page_a_conflict() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("page.md"), "page").unwrap();
        fs::write(root.path().join("capture.json"), "capture").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let plan = || {
            let mut plan = MutationPlan::default();
            plan.require("page.md", "page".into(), crate::Pin::Editable);
            plan.require("capture.json", "capture".into(), crate::Pin::Retained);
            plan.create("result.md", "result".into());
            plan
        };
        fs::write(root.path().join("capture.json"), "replaced").unwrap();
        assert!(matches!(
            session.apply(plan()),
            Err(VaultError::RetainedCaptureChanged(path)) if path == Path::new("capture.json")
        ));
        fs::remove_file(root.path().join("capture.json")).unwrap();
        assert!(matches!(
            session.apply(plan()),
            Err(VaultError::RetainedCaptureChanged(_))
        ));
        fs::write(root.path().join("capture.json"), "capture").unwrap();
        fs::write(root.path().join("page.md"), "edited").unwrap();
        assert!(matches!(
            session.apply(plan()),
            Err(VaultError::MutationConflict(path)) if path == Path::new("page.md")
        ));
        fs::write(root.path().join("page.md"), "page").unwrap();
        session.apply(plan()).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("result.md")).unwrap(),
            "result"
        );
    }

    #[test]
    fn creation_recovery_keeps_the_original_before_a_later_conflict() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("origin.md"), "original").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        let mut plan = MutationPlan::default();
        plan.create("new.md", "concept".into());
        plan.edit("origin.md", "original".into(), "linked".into());
        session.save(&Journal { version: 1, plan }).unwrap();
        fs::write(root.path().join("new.md"), "concept").unwrap();
        fs::write(root.path().join("origin.md"), "user edit").unwrap();
        drop(session);
        assert!(MutationSession::acquire(root.path()).is_err());
        assert_eq!(
            fs::read_to_string(root.path().join("origin.md")).unwrap(),
            "user edit"
        );
        fs::write(root.path().join("origin.md"), "original").unwrap();
        let _session = MutationSession::acquire(root.path()).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("origin.md")).unwrap(),
            "linked"
        );
    }

    #[test]
    fn journaled_rename_prepares_missing_parents_and_preserves_retention_metadata() {
        for stage in ["fresh", "journaled", "directories", "renamed"] {
            let root = tempfile::tempdir().unwrap();
            let from = root.path().join("original.jsonl");
            let to = root.path().join("processed/nested/archive.jsonl");
            fs::write(&from, "exact retained history\r\n").unwrap();
            let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
            File::options()
                .write(true)
                .open(&from)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(modified))
                .unwrap();
            let modified = fs::metadata(&from).unwrap().modified().unwrap();
            let session = MutationSession::acquire(root.path()).unwrap();
            let mut plan = MutationPlan::default();
            plan.rename(
                "original.jsonl",
                "processed/nested/archive.jsonl",
                "exact retained history\r\n".into(),
            );
            if stage == "fresh" {
                session.apply(plan).unwrap();
            } else {
                session.save(&Journal { version: 1, plan }).unwrap();
                if matches!(stage, "directories" | "renamed") {
                    fs::create_dir_all(to.parent().unwrap()).unwrap();
                }
                if stage == "renamed" {
                    fs::rename(&from, &to).unwrap();
                }
                drop(session);
                let _recovered = MutationSession::acquire(root.path()).unwrap();
            }
            assert!(!from.exists(), "{stage}");
            assert_eq!(fs::read(&to).unwrap(), b"exact retained history\r\n");
            assert_eq!(fs::metadata(&to).unwrap().modified().unwrap(), modified);
            assert!(
                !root
                    .path()
                    .join(".lorekeeper/mutation/pending.json")
                    .exists()
            );
        }
    }

    #[test]
    fn recovery_resumes_a_rename_without_a_progress_receipt() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("Old.md"), "original").unwrap();
        fs::write(root.path().join("links.md"), "Old.md").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        session
            .save(&Journal {
                version: 1,
                plan: plan(),
            })
            .unwrap();
        fs::rename(root.path().join("Old.md"), root.path().join("new.md")).unwrap();
        drop(session);
        let session = MutationSession::acquire(root.path()).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("links.md")).unwrap(),
            "new.md"
        );
        assert!(!session.journal.exists());
    }

    #[test]
    fn recovery_preserves_external_edits_and_the_pending_plan() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("Old.md"), "original").unwrap();
        fs::write(root.path().join("links.md"), "Old.md").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        session
            .save(&Journal {
                version: 1,
                plan: plan(),
            })
            .unwrap();
        fs::rename(root.path().join("Old.md"), root.path().join("new.md")).unwrap();
        fs::write(root.path().join("links.md"), "user edit").unwrap();
        drop(session);
        assert!(MutationSession::acquire(root.path()).is_err());
        assert_eq!(
            fs::read_to_string(root.path().join("links.md")).unwrap(),
            "user edit"
        );
        assert!(
            root.path()
                .join(".lorekeeper/mutation/pending.json")
                .exists()
        );
    }

    #[test]
    fn preflight_checks_the_entire_plan_before_any_write() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("Old.md"), "original").unwrap();
        fs::write(root.path().join("links.md"), "changed").unwrap();
        let session = MutationSession::acquire(root.path()).unwrap();
        assert!(session.apply(plan()).is_err());
        assert!(root.path().join("Old.md").exists());
        assert!(!root.path().join("new.md").exists());
        assert!(!session.journal.exists());
        assert!(MutationSession::acquire(root.path()).is_err());
    }

    #[test]
    fn a_refused_precondition_publishes_and_journals_nothing() {
        let root = tempfile::tempdir().unwrap();
        let current = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let selection = std::sync::Arc::clone(&current);
        let session = MutationSession::acquire(root.path())
            .unwrap()
            .with_precondition(move || {
                if selection.load(std::sync::atomic::Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err("selection changed".into())
                }
            });
        let plan = || {
            let mut plan = MutationPlan::default();
            plan.create("page.md", "body".into());
            plan
        };
        assert!(matches!(
            session.apply(plan()),
            Err(VaultError::PublicationRefused(reason)) if reason == "selection changed"
        ));
        assert!(!root.path().join("page.md").exists());
        assert!(!session.journal.exists());
        assert!(matches!(
            session.validate(),
            Err(VaultError::PublicationRefused(reason)) if reason == "selection changed"
        ));

        current.store(true, std::sync::atomic::Ordering::SeqCst);
        session.validate().unwrap();
        session.apply(plan()).unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("page.md")).unwrap(),
            "body"
        );
    }
}
