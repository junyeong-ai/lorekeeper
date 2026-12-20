use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use miette::IntoDiagnostic;
use serde::{Deserialize, Serialize};

use super::application::{
    Proposal, ProposalSnapshot, PublicationRejection, RejectionKind, RejectionScope, TaskIdentity,
};
use crate::commands::work::host::{DamagedHold, DamagedRecords, Retirement};

mod history;

/// Whether processed history can hold `row` as a retained reference.
pub(super) fn is_retainable(row: &str) -> bool {
    history::reference(row).is_ok()
}
mod recovery;
#[cfg(unix)]
pub(in crate::commands) use recovery::recover_sections_controlled;

const DIRECTORY: &str = ".lorekeeper/queue/rejections";
const SCHEMA: &str = "queue-application-rejection-v1";

fn validation_policy() -> String {
    let mut hasher = blake3::Hasher::new();
    for source in [
        include_str!("../queue.rs"),
        include_str!("synthesis.rs"),
        include_str!("application.rs"),
        include_str!("classification.rs"),
        include_str!("rejections.rs"),
        include_str!("../../../../lk-core/src/json.rs"),
        include_str!("../work.rs"),
        include_str!("../work/selection.rs"),
        include_str!("../work/publication.rs"),
        include_str!("../work/resources.rs"),
        include_str!("../work/section.rs"),
        include_str!("../../../../lk-pipeline/src/lib.rs"),
        include_str!("../../../../lk-pipeline/src/concept_draft.rs"),
    ] {
        hasher.update(source.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: String,
    validation_policy: String,
    config_revision: String,
    task_revision: String,
    identity: TaskIdentity,
    proposals: Vec<Proposal>,
    scope: RejectionScope,
    kind: RejectionKind,
    reason: String,
}

#[cfg(any(unix, test))]
pub(in crate::commands) struct BlockedTask {
    /// The target owner its receipt recorded; none for a damaged receipt, which recorded
    /// nothing a current owner could be compared with.
    pub owner: Option<String>,
    pub reason: String,
    pub needs_revalidation: bool,
}

fn digest(value: &impl Serialize) -> miette::Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(value).into_diagnostic()?)
        .to_hex()
        .to_string())
}

fn path(task_id: &str, cache_hash: &str) -> miette::Result<PathBuf> {
    Ok(Path::new(DIRECTORY).join(format!("{}.json", digest(&(task_id, cache_hash))?)))
}

fn is_revision(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn relative_address(value: &str) -> bool {
    let path = Path::new(value);
    !value.is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn decode(path: &Path, raw: &str) -> miette::Result<Receipt> {
    let value = lk_core::json::decode_object(raw.as_bytes()).into_diagnostic()?;
    let receipt: Receipt = serde_json::from_value(value).into_diagnostic()?;
    if receipt.schema != SCHEMA
        || !is_revision(&receipt.validation_policy)
        || path != self::path(&receipt.identity.task_id, &receipt.identity.cache_hash)?
        || receipt.reason.trim().is_empty()
        || !receipt.identity.is_valid()
        || !is_revision(&receipt.config_revision)
        || !is_revision(&receipt.task_revision)
        || !receipt.scope.is_valid()
        || receipt.proposals.is_empty()
        || receipt.proposals.windows(2).any(|pair| pair[0] >= pair[1])
        || receipt.proposals.iter().any(|proposal| {
            !relative_address(&proposal.path)
                || !Path::new(&proposal.path).starts_with(".lorekeeper/queue/results")
                || Path::new(&proposal.path).parent()
                    != Some(Path::new(".lorekeeper/queue/results"))
                || !is_revision(&proposal.revision)
        })
    {
        return Err(miette::miette!(
            "invalid queue rejection receipt identity, scope or schema"
        ));
    }
    Ok(receipt)
}

/// The text of the record at `path` under `read` (`host::read_record`).
fn read_text(
    root: &Path,
    path: &Path,
    read: &lk_vault::ReadControl,
) -> miette::Result<Option<String>> {
    read.check().into_diagnostic()?;
    let raw = crate::commands::work::host::read_record(root, path, None);
    read.check().into_diagnostic()?;
    raw
}

/// The receipt at `path` with its exact text, or `None` while none stands there. One that does
/// not read as this store writes it is a `DamagedHold`: it holds only the task its path names.
fn read_receipt(
    root: &Path,
    path: &Path,
    read: &lk_vault::ReadControl,
) -> miette::Result<Option<(String, Receipt)>> {
    let Some(raw) = read_text(root, path, read)? else {
        return Ok(None);
    };
    let receipt = decode(path, &raw).map_err(|error| DamagedHold::report(path, error))?;
    Ok(Some((raw, receipt)))
}

/// The store's receipts, and the entries in it that are no receipt this store writes. A damaged
/// entry decides nothing about any other receipt.
struct Inventory {
    receipts: Vec<(PathBuf, String, Receipt)>,
    damaged: Vec<DamagedHold>,
}

fn inventory(root: &Path) -> miette::Result<Inventory> {
    inventory_controlled(root, &lk_vault::ReadControl::default())
}

fn inventory_controlled(root: &Path, read: &lk_vault::ReadControl) -> miette::Result<Inventory> {
    let mut inventory = Inventory {
        receipts: Vec::new(),
        damaged: Vec::new(),
    };
    read.check().into_diagnostic()?;
    let directory = lk_vault::page_path(root, Path::new(DIRECTORY)).into_diagnostic()?;
    let metadata = lk_core::fs::symlink_metadata(&directory);
    read.check().into_diagnostic()?;
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(inventory),
        Err(error) => return Err(error).into_diagnostic(),
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(miette::miette!(
            "rejection store must be a direct directory"
        ));
    }
    let directory_entries = std::fs::read_dir(directory);
    read.check().into_diagnostic()?;
    let mut entries = Vec::new();
    for entry in directory_entries.into_diagnostic()? {
        read.check().into_diagnostic()?;
        entries.push(entry.into_diagnostic()?);
    }
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = Path::new(DIRECTORY).join(entry.file_name());
        if path.extension().is_none_or(|extension| extension != "json") {
            inventory.damaged.push(DamagedHold {
                path,
                detail: "the store writes only JSON receipts".into(),
            });
            continue;
        }
        match read_receipt(root, &path, read) {
            Ok(Some((raw, receipt))) => inventory.receipts.push((path, raw, receipt)),
            Ok(None) => return Err(miette::miette!("rejection receipt disappeared")),
            Err(error) => inventory.damaged.push(error.downcast::<DamagedHold>()?),
        }
    }
    read.check().into_diagnostic()?;
    Ok(inventory)
}

/// Refuses a rejection store that is not a direct directory, before apply or its preview
/// plans anything a receipt's retirement would join.
pub(super) fn require_store(root: &Path) -> miette::Result<()> {
    let directory = lk_vault::page_path(root, Path::new(DIRECTORY)).into_diagnostic()?;
    match lk_core::fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(miette::miette!(
            "rejection store must be a direct directory"
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).into_diagnostic(),
    }
}

pub(super) fn observe_scope(
    root: &Path,
    config: &lk_core::config::Config,
    config_revision: &str,
    task: &lk_queue::QueueTask,
    snapshots: &[ProposalSnapshot],
) -> miette::Result<(RejectionScope, BTreeMap<PathBuf, lk_vault::Pinned>)> {
    observe_scope_controlled(
        root,
        config,
        config_revision,
        task,
        snapshots,
        &lk_vault::ReadControl::default(),
    )
}

fn observe_scope_controlled(
    root: &Path,
    config: &lk_core::config::Config,
    config_revision: &str,
    task: &lk_queue::QueueTask,
    snapshots: &[ProposalSnapshot],
    read: &lk_vault::ReadControl,
) -> miette::Result<(RejectionScope, BTreeMap<PathBuf, lk_vault::Pinned>)> {
    read.check().into_diagnostic()?;
    let canonical_root = lk_core::fs::canonicalize(root).into_diagnostic()?;
    let root = canonical_root.as_path();
    let mut recipes = BTreeMap::new();
    let mut destinations = BTreeSet::new();
    for snapshot in snapshots {
        read.check().into_diagnostic()?;
        let (queries, selection, bodies) = if snapshot
            .proposal
            .path
            .ends_with(lk_queue::SECTION_RESULT_SUFFIX)
        {
            let result: lk_queue::SectionResult =
                serde_json::from_str(&snapshot.raw).into_diagnostic()?;
            (Vec::new(), None, vec![result.body])
        } else if snapshot
            .proposal
            .path
            .ends_with(lk_queue::SYNTHESIS_RESULT_SUFFIX)
        {
            let result: lk_queue::SynthesisResult =
                serde_json::from_str(&snapshot.raw).into_diagnostic()?;
            (
                Vec::new(),
                None,
                std::iter::once(result.synthesis)
                    .chain(result.related)
                    .collect(),
            )
        } else {
            let result: lk_queue::TaskResult =
                serde_json::from_str(&snapshot.raw).into_diagnostic()?;
            (result.discovery, result.selection, Vec::new())
        };
        for body in bodies {
            read.check().into_diagnostic()?;
            destinations.extend(lk_core::link::extract_dests(&body));
        }
        recipes.insert(
            serde_json::to_vec(&(&queries, &selection)).into_diagnostic()?,
            (queries, selection),
        );
    }
    let mut revisions = Vec::new();
    let mut owners = BTreeSet::new();
    let mut pages = BTreeMap::new();
    for (recipe, (queries, selection)) in recipes {
        read.check().into_diagnostic()?;
        let scope = crate::commands::work::publication_scope_controlled(
            root,
            config,
            config_revision,
            &task.task_id,
            &queries,
            selection.as_ref(),
            read,
        )?;
        revisions.push((recipe, scope.revision));
        for owner in scope.owners {
            owners.insert(
                owner
                    .to_str()
                    .ok_or_else(|| miette::miette!("rejection scope owner is not UTF-8"))?
                    .to_owned(),
            );
        }
        for (path, raw) in scope.pages {
            if pages
                .insert(path, raw.clone())
                .is_some_and(|prior| prior != raw)
            {
                return Err(miette::miette!(
                    "rejection scopes captured conflicting page bytes"
                ));
            }
        }
    }
    let mut links = Vec::new();
    for destination in destinations {
        read.check().into_diagnostic()?;
        let Some(path) =
            lk_core::link::resolve_dest(Path::new(&task.target.vault_path), &destination)
                .filter(|path| !path.as_os_str().is_empty())
        else {
            links.push((destination, None, None));
            continue;
        };
        let full = lk_vault::page_path(root, &path).into_diagnostic()?;
        let state = match lk_core::fs::metadata(&full) {
            Ok(metadata) => {
                let owner = lk_core::fs::canonicalize(&full).into_diagnostic()?;
                let owner = owner.strip_prefix(root).into_diagnostic()?.to_path_buf();
                if metadata.is_file() {
                    owners.insert(
                        owner
                            .to_str()
                            .ok_or_else(|| miette::miette!("link owner is not UTF-8"))?
                            .to_owned(),
                    );
                }
                Some((metadata.is_file(), owner))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).into_diagnostic(),
        };
        links.push((destination, Some(path), state));
    }
    read.check().into_diagnostic()?;
    Ok((
        RejectionScope {
            revision: digest(&(revisions, links))?,
            owners: owners.into_iter().collect(),
        },
        pages,
    ))
}

pub(super) fn record(
    session: &lk_vault::MutationSession,
    config: &lk_core::config::Config,
    config_revision: &str,
    task: &lk_queue::QueueTask,
    snapshots: &[ProposalSnapshot],
    rejection: &PublicationRejection,
) -> miette::Result<(String, RejectionScope)> {
    let root = session.root();
    let before = prior(root, task)?;
    let (scope, pages) = observe_scope(root, config, config_revision, task, snapshots)?;
    let identity = TaskIdentity::capture(root, task)?;
    let mut proposals = snapshots
        .iter()
        .map(|snapshot| snapshot.proposal.clone())
        .collect::<Vec<_>>();
    proposals.sort();
    let receipt = Receipt {
        schema: SCHEMA.into(),
        validation_policy: validation_policy(),
        config_revision: config_revision.into(),
        task_revision: digest(task)?,
        identity,
        proposals,
        scope: scope.clone(),
        kind: rejection.kind,
        reason: rejection.detail.clone(),
    };
    let path = self::path(&task.task_id, &task.cache_hash)?;
    let after = serde_json::to_string(&receipt).into_diagnostic()?;
    decode(&path, &after)?;
    let mut plan = lk_vault::MutationPlan::default();
    for (path, raw) in pages {
        plan.require_pinned(path, raw);
    }
    for snapshot in snapshots {
        plan.require(
            &snapshot.proposal.path,
            snapshot.raw.clone(),
            lk_vault::Pin::Editable,
        );
    }
    plan.publish_expected(root, &path, before, after)
        .into_diagnostic()?;
    session.apply(plan).map_err(crate::commands::typed_error)?;
    Ok((path.to_string_lossy().into_owned(), scope))
}

/// The exact text of `task`'s standing receipt, which a new rejection replaces. A damaged one
/// is a `DamagedHold`: replacing it would discard what no reader can tell, so the group that
/// meets it stays staged until an operator repairs or removes it.
pub(super) fn prior(root: &Path, task: &lk_queue::QueueTask) -> miette::Result<Option<String>> {
    let path = self::path(&task.task_id, &task.cache_hash)?;
    Ok(read_receipt(root, &path, &lk_vault::ReadControl::default())?.map(|(raw, _)| raw))
}

/// Plans the retirement of `task`'s receipt with the publication or retirement answering it,
/// damaged or not (`host::retired_record`).
pub(super) fn remove_matching(
    root: &Path,
    task: &lk_queue::QueueTask,
    plan: &mut lk_vault::MutationPlan,
) -> miette::Result<()> {
    let path = self::path(&task.task_id, &task.cache_hash)?;
    if let Retirement::Remove(raw) = crate::commands::work::host::retired_record(root, &path)? {
        plan.remove(path, raw);
    }
    Ok(())
}

/// Plans the removal of receipts no pending, staged or processed task references; damaged
/// entries are kept in `damaged`.
pub(super) fn plan_prune(
    root: &Path,
    retained: Option<&BTreeSet<(String, String)>>,
    mutation: &mut lk_vault::MutationPlan,
    damaged: &mut DamagedRecords,
) -> miette::Result<usize> {
    let root = lk_core::fs::canonicalize(root).into_diagnostic()?;
    let Inventory {
        receipts,
        damaged: kept,
    } = inventory(&root)?;
    for entry in kept {
        damaged.push(entry);
    }
    if receipts.is_empty() && !recovery::has_store(&root)? {
        return Ok(0);
    }
    let retained = retained
        .ok_or_else(|| miette::miette!("unknown pending references prevent rejection cleanup"))?;
    let active = active_proposals(&root)?;
    let mut identities = retained.clone();
    let mut plan = lk_vault::MutationPlan::default();
    let relative = Path::new(".lorekeeper/queue").join(lk_queue::PROCESSED_SUBDIR);
    lk_vault::page_path(&root, &relative).into_diagnostic()?;
    let processed = root.join(relative);
    for path in super::pending_queue_files(&processed)? {
        let relative = path.strip_prefix(&root).into_diagnostic()?;
        let full = lk_vault::page_path(&root, relative).into_diagnostic()?;
        let metadata = lk_core::fs::symlink_metadata(&path).into_diagnostic()?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(miette::miette!(
                "retained queue identity requires direct regular files"
            ));
        }
        let raw = std::fs::read_to_string(full).into_diagnostic()?;
        for line in raw
            .split('\n')
            .filter(|line| !line.bytes().all(|byte| byte.is_ascii_whitespace()))
        {
            identities.insert(history::reference(line)?);
        }
        plan.require(
            path.strip_prefix(&root).into_diagnostic()?.to_path_buf(),
            raw,
            lk_vault::Pin::Editable,
        );
    }
    for snapshots in active.values() {
        for snapshot in snapshots {
            plan.require(
                &snapshot.proposal.path,
                snapshot.raw.clone(),
                lk_vault::Pin::Editable,
            );
        }
    }
    let mut removed = recovery::plan_prune(&root, &identities, &active, &mut plan, damaged)?;
    for (path, raw, receipt) in receipts {
        let key = (receipt.identity.task_id, receipt.identity.cache_hash);
        if !identities.contains(&key) && !active.contains_key(&key) {
            plan.remove(path, raw);
            removed += 1;
        } else {
            plan.require(path, raw, lk_vault::Pin::Editable);
        }
    }
    if removed != 0 {
        mutation.extend(plan);
    }
    Ok(removed)
}

#[cfg(test)]
fn prune(root: &Path, session: Option<&lk_vault::MutationSession>) -> miette::Result<usize> {
    let mut retained = BTreeSet::new();
    let mut plan = lk_vault::MutationPlan::default();
    for path in super::pending_queue_files(&root.join(".lorekeeper/queue"))? {
        let (raw, read) = lk_queue::read_tasks_snapshot(&path).into_diagnostic()?;
        if !read.is_rewritable() {
            return Err(miette::miette!(
                "unparseable retained queue lines prevent rejection cleanup"
            ));
        }
        for task in read.tasks {
            task.validate_retained_input()
                .map_err(|error| miette::miette!("{error}"))?;
            task.generation_policy()
                .map_err(|error| miette::miette!("{error}"))?;
            retained.insert((task.task_id, task.cache_hash));
        }
        plan.require(
            path.strip_prefix(root).into_diagnostic()?.to_path_buf(),
            String::from_utf8(raw).into_diagnostic()?,
            lk_vault::Pin::Editable,
        );
    }
    let removed = plan_prune(
        root,
        Some(&retained),
        &mut plan,
        &mut DamagedRecords::default(),
    )?;
    if removed != 0
        && let Some(session) = session
    {
        session.apply(plan).map_err(crate::commands::typed_error)?;
    }
    Ok(removed)
}

#[cfg(test)]
pub(in crate::commands) fn blocked_tasks(
    root: &Path,
    config: &lk_core::config::Config,
    config_revision: &str,
) -> miette::Result<BTreeMap<(String, String), BlockedTask>> {
    blocked_tasks_controlled(
        root,
        config,
        config_revision,
        &lk_vault::ReadControl::default(),
    )
}

#[cfg(any(unix, test))]
pub(in crate::commands) fn blocked_tasks_controlled(
    root: &Path,
    config: &lk_core::config::Config,
    config_revision: &str,
    read: &lk_vault::ReadControl,
) -> miette::Result<BTreeMap<(String, String), BlockedTask>> {
    read.check().into_diagnostic()?;
    let root = lk_core::fs::canonicalize(root).into_diagnostic()?;
    let pending = super::read_pending_tasks_controlled(&root.join(".lorekeeper/queue"), read)?;
    if pending.unparseable != 0 {
        return Err(miette::miette!(
            "unknown pending task targets prevent rejection inspection"
        ));
    }
    let mut task_ids = BTreeSet::new();
    if pending
        .tasks
        .values()
        .any(|task| !task_ids.insert(&task.task_id))
    {
        return Err(miette::miette!(
            "ambiguous pending task id prevents rejection inspection"
        ));
    }
    let active = active_proposals_controlled(&root, read)?;
    let validation_policy = validation_policy();
    let mut blocked = BTreeMap::new();
    let mut revisions = BTreeMap::new();
    // Each staged task's own receipt is read at its address, as apply reads it, so it holds
    // that task under whatever spelling the filesystem keeps it, damaged or not.
    for (key, snapshots) in &active {
        read.check().into_diagnostic()?;
        let receipt = match read_receipt(&root, &path(&key.0, &key.1)?, read) {
            Ok(Some((_, receipt))) => Ok(receipt),
            Ok(None) => continue,
            Err(error) => Err(error.downcast::<DamagedHold>()?),
        };
        let task = pending.tasks.get(key).ok_or_else(|| {
            miette::miette!("active rejected proposal has no trusted pending task")
        })?;
        let held = |receipt: Result<Receipt, DamagedHold>| match receipt {
            Ok(receipt) => BlockedTask {
                owner: Some(receipt.identity.owner),
                reason: receipt.reason,
                needs_revalidation: false,
            },
            Err(damaged) => BlockedTask {
                owner: None,
                reason: damaged.to_string(),
                needs_revalidation: false,
            },
        };
        match super::classify_task_controlled(&root, task, &mut revisions, read)? {
            super::TaskStatus::Current => {}
            super::TaskStatus::Done
            | super::TaskStatus::Stale
            | super::TaskStatus::MissingTarget
            | super::TaskStatus::InvalidTarget => continue,
            // Its scope cannot be compared, so the rejection stands.
            super::TaskStatus::Unreadable | super::TaskStatus::InvalidRequest => {
                blocked.insert(key.clone(), held(receipt));
                continue;
            }
        }
        let receipt = match receipt {
            Ok(receipt) => receipt,
            Err(damaged) => {
                blocked.insert(key.clone(), held(Err(damaged)));
                continue;
            }
        };
        let current = TaskIdentity::capture(&root, task);
        read.check().into_diagnostic()?;
        let current = current?;
        let scope =
            match observe_scope_controlled(&root, config, config_revision, task, snapshots, read) {
                Ok((scope, _)) => scope,
                Err(error) => match error.downcast_ref::<super::SynthesisHeld>() {
                    Some(held) => {
                        blocked.insert(
                            key.clone(),
                            BlockedTask {
                                owner: Some(current.owner),
                                reason: held.to_string(),
                                needs_revalidation: false,
                            },
                        );
                        continue;
                    }
                    None => return Err(error),
                },
            };
        let proposals = snapshots
            .iter()
            .map(|snapshot| snapshot.proposal.clone())
            .collect::<Vec<_>>();
        let needs_revalidation = receipt.validation_policy != validation_policy
            || receipt.task_revision != digest(task)?
            || receipt.config_revision != config_revision
            || current != receipt.identity
            || proposals != receipt.proposals
            || scope != receipt.scope;
        blocked.insert(
            key.clone(),
            BlockedTask {
                owner: Some(current.owner),
                reason: receipt.reason,
                needs_revalidation,
            },
        );
    }
    read.check().into_diagnostic()?;
    Ok(blocked)
}

pub(super) struct ProposalInventory {
    pub groups: BTreeMap<(String, String), Vec<ProposalSnapshot>>,
    pub unreadable: Vec<(PathBuf, String)>,
}

fn active_proposals(
    root: &Path,
) -> miette::Result<BTreeMap<(String, String), Vec<ProposalSnapshot>>> {
    active_proposals_controlled(root, &lk_vault::ReadControl::default())
}

fn active_proposals_controlled(
    root: &Path,
    read: &lk_vault::ReadControl,
) -> miette::Result<BTreeMap<(String, String), Vec<ProposalSnapshot>>> {
    let inventory = load_proposals_controlled(root, read)?;
    if !inventory.unreadable.is_empty() {
        return Err(miette::miette!(
            "unreadable staged results have unknown task identities"
        ));
    }
    Ok(inventory.groups)
}

/// The task identities staged results answer. An unreadable result refuses by path, since
/// its task is unknown; `queue apply` quarantines it.
pub(super) fn staged_identities(root: &Path) -> miette::Result<BTreeSet<(String, String)>> {
    let inventory = load_proposals(root)?;
    if !inventory.unreadable.is_empty() {
        let paths = inventory
            .unreadable
            .iter()
            .map(|(path, _)| path.display().to_string())
            .collect::<Vec<_>>();
        return Err(miette::miette!(
            "unreadable staged results have unknown task identities: {}; `lore queue apply` quarantines them",
            paths.join(", ")
        ));
    }
    Ok(inventory.groups.into_keys().collect())
}

pub(super) fn load_proposals(root: &Path) -> miette::Result<ProposalInventory> {
    load_proposals_controlled(root, &lk_vault::ReadControl::default())
}

fn load_proposals_controlled(
    root: &Path,
    read: &lk_vault::ReadControl,
) -> miette::Result<ProposalInventory> {
    read.check().into_diagnostic()?;
    let directory = root.join(".lorekeeper/queue/results");
    let entries = std::fs::read_dir(directory);
    read.check().into_diagnostic()?;
    let entries = match entries {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ProposalInventory {
                groups: BTreeMap::new(),
                unreadable: Vec::new(),
            });
        }
        Err(error) => return Err(error).into_diagnostic(),
    };
    let mut groups: BTreeMap<_, Vec<ProposalSnapshot>> = BTreeMap::new();
    let mut unreadable = Vec::new();
    for entry in entries {
        read.check().into_diagnostic()?;
        let entry = entry.into_diagnostic()?;
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let metadata = lk_core::fs::symlink_metadata(&path);
        read.check().into_diagnostic()?;
        let metadata = metadata.into_diagnostic()?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(miette::miette!(
                "staged proposals must be direct regular files"
            ));
        }
        let raw = std::fs::read(&path);
        read.check().into_diagnostic()?;
        let raw = raw.into_diagnostic()?;
        let key = if path
            .to_string_lossy()
            .ends_with(lk_queue::SECTION_RESULT_SUFFIX)
        {
            serde_json::from_slice::<lk_queue::SectionResult>(&raw)
                .map(|result| (result.task_id, result.cache_hash))
        } else if path
            .to_string_lossy()
            .ends_with(lk_queue::SYNTHESIS_RESULT_SUFFIX)
        {
            serde_json::from_slice::<lk_queue::SynthesisResult>(&raw)
                .map(|result| (result.task_id, result.cache_hash))
        } else {
            serde_json::from_slice::<lk_queue::TaskResult>(&raw)
                .map(|result| (result.task_id, result.cache_hash))
        };
        read.check().into_diagnostic()?;
        let key = match key {
            Ok(key) => key,
            Err(error) => {
                unreadable.push((path, error.to_string()));
                continue;
            }
        };
        let snapshot = super::application::proposal_snapshot(root, &path);
        read.check().into_diagnostic()?;
        let snapshot = snapshot?;
        if snapshot.raw.as_bytes() != raw {
            return Err(miette::miette!(
                "staged result changed during identity inspection"
            ));
        }
        groups.entry(key).or_default().push(snapshot);
    }
    for snapshots in groups.values_mut() {
        read.check().into_diagnostic()?;
        snapshots.sort_by(|left, right| left.proposal.cmp(&right.proposal));
    }
    read.check().into_diagnostic()?;
    Ok(ProposalInventory { groups, unreadable })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::ConfigurationPin;

    fn receipt() -> Receipt {
        Receipt {
            schema: SCHEMA.into(),
            validation_policy: validation_policy(),
            config_revision: "a".repeat(64),
            task_revision: "b".repeat(64),
            identity: TaskIdentity {
                task_id: "task".into(),
                cache_hash: "c".repeat(32),
                target: lk_queue::TaskTarget {
                    vault_path: "wiki/documents/source.md".into(),
                    kind: lk_queue::TargetKind::DocumentSummary,
                    anchor: "## Summary".into(),
                },
                owner: "wiki/documents/source.md".into(),
            },
            proposals: vec![Proposal {
                path: ".lorekeeper/queue/results/task.section.json".into(),
                revision: "d".repeat(64),
            }],
            scope: RejectionScope {
                revision: "e".repeat(64),
                owners: vec!["wiki/documents/source.md".into()],
            },
            kind: RejectionKind::TargetChanged,
            reason: "Target changed.".into(),
        }
    }

    #[test]
    fn a_receipt_with_duplicate_fields_holds_only_its_task_until_its_publication() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let task = retained_summary(root);
        let mut receipt = receipt();
        receipt.identity.task_id.clone_from(&task.task_id);
        receipt.identity.cache_hash.clone_from(&task.cache_hash);
        let path = path(&task.task_id, &task.cache_hash).unwrap();
        let encoded = serde_json::to_string(&receipt).unwrap();
        for field in [
            "schema",
            "config_revision",
            "task_id",
            "vault_path",
            "path",
            "revision",
            "kind",
        ] {
            let key = format!("\"{field}\":");
            let ambiguous = encoded.replacen(&key, &format!("{key}\"invalid\",{key}"), 1);
            assert_ne!(ambiguous, encoded);
            write(root, &path, &ambiguous);
            assert!(decode(&path, &ambiguous).is_err(), "{field}");
            let damaged = inventory(root).unwrap().damaged;
            assert_eq!(damaged.len(), 1, "{field}");
            assert_eq!(damaged[0].path, path, "{field}");
            let error = prior(root, &task).unwrap_err();
            assert!(DamagedHold::reason(&error).is_some(), "{field}");
            let mut kept = DamagedRecords::default();
            let mut plan = lk_vault::MutationPlan::default();
            assert_eq!(
                plan_prune(root, Some(&BTreeSet::new()), &mut plan, &mut kept).unwrap(),
                0,
                "{field}"
            );
            assert_eq!(kept.len(), 1, "{field}");
            assert!(!plan.has_changes(), "{field}");
            remove_matching(root, &task, &mut plan).unwrap();
            assert!(
                plan.has_changes(),
                "the publication answering its task retires the receipt as it stands"
            );
            assert_eq!(
                std::fs::read_to_string(root.join(&path)).unwrap(),
                ambiguous
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_linked_receipt_holds_its_task_and_a_linked_store_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let task = retained_summary(&root);
        let path = path(&task.task_id, &task.cache_hash).unwrap();
        std::fs::create_dir_all(root.join(DIRECTORY)).unwrap();
        std::os::unix::fs::symlink(root.join("missing.json"), root.join(&path)).unwrap();
        let error = prior(&root, &task).unwrap_err();
        assert!(DamagedHold::reason(&error).is_some(), "{error}");
        let mut plan = lk_vault::MutationPlan::default();
        remove_matching(&root, &task, &mut plan).unwrap();
        assert!(!plan.has_changes(), "a link stays for an operator");
        let mut kept = DamagedRecords::default();
        assert_eq!(
            plan_prune(&root, Some(&BTreeSet::new()), &mut plan, &mut kept).unwrap(),
            0
        );
        assert_eq!(kept.len(), 1);
        std::fs::remove_file(root.join(&path)).unwrap();

        let backup = root.join("backup");
        std::fs::create_dir(&backup).unwrap();
        std::fs::write(backup.join(path.file_name().unwrap()), "{}").unwrap();
        std::fs::remove_dir(root.join(DIRECTORY)).unwrap();
        std::os::unix::fs::symlink(&backup, root.join(DIRECTORY)).unwrap();
        assert!(require_store(&root).is_err());
        assert!(remove_matching(&root, &task, &mut lk_vault::MutationPlan::default()).is_err());
        assert!(prior(&root, &task).is_err());
        assert!(backup.join(path.file_name().unwrap()).exists());
    }

    #[test]
    fn rejection_receipts_require_named_strict_fields_but_preserve_historical_policies() {
        let receipt = receipt();
        let path = path(&receipt.identity.task_id, &receipt.identity.cache_hash).unwrap();
        let value = serde_json::to_value(receipt).unwrap();
        decode(&path, &value.to_string()).unwrap();
        for policy in ["0".repeat(64), "f".repeat(64)] {
            let mut historical = value.clone();
            historical["validation_policy"] = policy.into();
            decode(&path, &historical.to_string()).unwrap();
        }
        let array =
            serde_json::Value::Array(value.as_object().unwrap().values().cloned().collect());
        assert!(decode(&path, &array.to_string()).is_err());
        for field in ["schema", "unknown"] {
            let mut invalid = value.clone();
            invalid[field] = "unknown".into();
            assert!(decode(&path, &invalid.to_string()).is_err());
        }
        let mut invalid = value;
        invalid["identity"]["owner"] = "../outside.md".into();
        assert!(decode(&path, &invalid.to_string()).is_err());
    }

    #[test]
    fn rejected_section_revalidates_when_only_its_missing_destination_appears() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let config_path = root.join("config.yaml");
        std::fs::write(&config_path, "vault:\n  root: .\n  locale: en\nidentity: {name: Test, email: test@example.com}\nsources:\n  notes:\n    type: manual\n    params: {inbox_dir: inbox}\n").unwrap();
        let (config, config_revision) =
            lk_core::config::Config::load_with_revision(&config_path).unwrap();
        let task = lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue")).build_task(
            "summary",
            lk_queue::TaskKind::Summarize,
            lk_queue::SummarizeRequest {
                text: "Source observations.".into(),
                max_sentences: 3,
                focus: None,
                locale: lk_core::i18n::Locale::En,
                source_type: Some(lk_core::config::SourceType::Manual),
                target: lk_queue::TaskTarget {
                    vault_path: "wiki/documents/source.md".into(),
                    kind: lk_queue::TargetKind::DocumentSummary,
                    anchor: "## Summary".into(),
                },
            },
        );
        let target = format!(
            "---\ntype: document\nllm_inputs: {{summary: {}}}\n---\n## Summary\n\n## Content\nSource observations.\n",
            task.cache_hash
        );
        std::fs::create_dir_all(root.join("wiki/documents")).unwrap();
        std::fs::write(root.join(&task.target.vault_path), &target).unwrap();
        std::fs::create_dir_all(root.join(".lorekeeper/queue/results")).unwrap();
        std::fs::write(
            root.join(".lorekeeper/queue/pending.jsonl"),
            serde_json::to_string(&task).unwrap(),
        )
        .unwrap();
        let result_path = root.join(".lorekeeper/queue/results/summary.section.json");
        let result = lk_queue::SectionResult {
            context_revision: None,
            task_id: task.task_id.clone(),
            cache_hash: task.cache_hash.clone(),
            target_revision: lk_core::concept::file_revision(&target),
            body: "See [details](missing.md).".into(),
        };
        std::fs::write(&result_path, serde_json::to_string(&result).unwrap()).unwrap();
        let snapshots =
            super::super::application::capture_group(&root, &[(result_path.clone(), result)])
                .unwrap();
        let session = lk_vault::MutationSession::acquire(&root).unwrap();
        let (receipt_path, _) = record(
            &session,
            &config,
            &config_revision,
            &task,
            &snapshots,
            &PublicationRejection {
                kind: RejectionKind::InvalidResultLink,
                detail: "Destination is missing.".into(),
            },
        )
        .unwrap();
        let key = (task.task_id.clone(), task.cache_hash.clone());
        assert!(!blocked_tasks(&root, &config, &config_revision).unwrap()[&key].needs_revalidation);
        let receipt_before = std::fs::read(root.join(&receipt_path)).unwrap();
        let read = lk_vault::ReadControl::new(std::sync::Arc::new(
            std::sync::atomic::AtomicBool::new(true),
        ));
        assert!(blocked_tasks_controlled(&root, &config, &config_revision, &read).is_err());
        assert_eq!(
            std::fs::read(root.join(&receipt_path)).unwrap(),
            receipt_before
        );
        std::fs::write(
            root.join("wiki/documents/missing.md"),
            "---\ntype: document\n---\nDetails.\n",
        )
        .unwrap();
        assert!(blocked_tasks(&root, &config, &config_revision).unwrap()[&key].needs_revalidation);
        assert_eq!(
            std::fs::read_to_string(root.join(&task.target.vault_path)).unwrap(),
            target
        );
        assert_eq!(
            std::fs::read_to_string(&result_path).unwrap(),
            snapshots[0].raw
        );
        #[cfg(unix)]
        let snapshots = {
            std::os::unix::fs::symlink(&root, root.join("wiki/documents/root-alias.md")).unwrap();
            let result = lk_queue::SectionResult {
                context_revision: None,
                task_id: task.task_id.clone(),
                cache_hash: task.cache_hash.clone(),
                target_revision: lk_core::concept::file_revision(&target),
                body: "See [alias](root-alias.md) and [root](/).".into(),
            };
            std::fs::write(&result_path, serde_json::to_string(&result).unwrap()).unwrap();
            let snapshots =
                super::super::application::capture_group(&root, &[(result_path.clone(), result)])
                    .unwrap();
            let (_, scope) = record(
                &session,
                &config,
                &config_revision,
                &task,
                &snapshots,
                &PublicationRejection {
                    kind: RejectionKind::InvalidResultLink,
                    detail: "Destination is not a page.".into(),
                },
            )
            .unwrap();
            assert!(scope.is_valid());
            assert!(scope.owners.iter().all(|owner| !owner.is_empty()));
            let raw = std::fs::read_to_string(root.join(&receipt_path)).unwrap();
            decode(Path::new(&receipt_path), &raw).unwrap();
            assert!(
                !blocked_tasks(&root, &config, &config_revision).unwrap()[&key].needs_revalidation
            );
            snapshots
        };
        let mut retirement = lk_vault::MutationPlan::default();
        remove_matching(&root, &task, &mut retirement).unwrap();
        retirement.remove(&snapshots[0].proposal.path, snapshots[0].raw.clone());
        session.apply(retirement).unwrap();
        assert!(!root.join(receipt_path).exists());
        assert!(!result_path.exists());
    }

    fn write(root: &Path, relative: &Path, raw: &str) {
        let full = root.join(relative);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, raw).unwrap();
    }

    fn retained_summary(root: &Path) -> lk_queue::QueueTask {
        lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue")).build_task(
            "summary",
            lk_queue::TaskKind::Summarize,
            lk_queue::SummarizeRequest {
                text: "Original observations.".into(),
                max_sentences: 3,
                focus: None,
                locale: lk_core::i18n::Locale::En,
                source_type: Some(lk_core::config::SourceType::Manual),
                target: lk_queue::TaskTarget {
                    vault_path: "wiki/documents/source.md".into(),
                    kind: lk_queue::TargetKind::DocumentSummary,
                    anchor: "## Summary".into(),
                },
            },
        )
    }

    #[test]
    fn rejected_task_state_is_classified_before_current_scope_capture() {
        for state in [
            "current",
            "done",
            "stale",
            "missing",
            "unreadable",
            "invalid-path",
            "invalid-input",
            "orphan",
            "ambiguous",
            "corrupt-receipt",
            "directory-receipt",
            "corrupt-proposal",
            "unparseable",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let config_path = root.join("config.yaml");
            std::fs::write(&config_path, "vault: {root: ., locale: en}\nidentity: {name: Test, email: test@example.com}\nsources:\n  notes: {type: manual, params: {inbox_dir: inbox}}\n").unwrap();
            let (config, config_revision) =
                lk_core::config::Config::load_with_revision(&config_path).unwrap();
            let mut task = retained_summary(&root);
            let target = PathBuf::from(&task.target.vault_path);
            let raw = format!(
                "---\ntype: document\nllm_inputs: {{summary: {}}}\n---\n## Summary\n\n## Content\nOriginal observations.\n",
                task.cache_hash
            );
            write(&root, &target, &raw);
            let proposal_path = Path::new(".lorekeeper/queue/results/task.section.json");
            let proposal = lk_queue::SectionResult {
                task_id: task.task_id.clone(),
                cache_hash: task.cache_hash.clone(),
                target_revision: lk_core::concept::file_revision(&raw),
                context_revision: None,
                body: "Saved interpretation.".into(),
            };
            write(
                &root,
                proposal_path,
                &serde_json::to_string(&proposal).unwrap(),
            );
            let mut receipt = receipt();
            receipt.identity = TaskIdentity::capture(&root, &task).unwrap();
            receipt.validation_policy = validation_policy();
            receipt.config_revision = config_revision.clone();
            receipt.task_revision = digest(&task).unwrap();
            receipt.proposals = vec![
                super::super::application::proposal_snapshot(&root, &root.join(proposal_path))
                    .unwrap()
                    .proposal,
            ];
            let receipt_path = path(&task.task_id, &task.cache_hash).unwrap();
            write(
                &root,
                &receipt_path,
                &serde_json::to_string(&receipt).unwrap(),
            );
            match state {
                "done" => write(
                    &root,
                    &target,
                    &raw.replace(
                        &format!("summary: {}", task.cache_hash),
                        &format!(
                            "summary: {}, summary_done: {}",
                            task.cache_hash, task.cache_hash
                        ),
                    ),
                ),
                "stale" | "ambiguous" => write(
                    &root,
                    &target,
                    &raw.replace(&task.cache_hash, &"f".repeat(32)),
                ),
                "missing" => std::fs::remove_file(root.join(&target)).unwrap(),
                "unreadable" => std::fs::write(root.join(&target), [0xff]).unwrap(),
                "invalid-path" => task.target.vault_path = "../outside.md".into(),
                "invalid-input" => {
                    task.input["max_sentences"] = "invalid".into();
                }
                "corrupt-receipt" => write(&root, &receipt_path, "{"),
                "directory-receipt" => {
                    std::fs::remove_file(root.join(&receipt_path)).unwrap();
                    std::fs::create_dir(root.join(&receipt_path)).unwrap();
                }
                "corrupt-proposal" => write(&root, proposal_path, "{"),
                _ => {}
            }
            if matches!(state, "invalid-input" | "corrupt-proposal" | "unparseable") {
                write(
                    &root,
                    &target,
                    &raw.replace(&task.cache_hash, &"f".repeat(32)),
                );
            }
            let pending_path = Path::new(".lorekeeper/queue/pending.jsonl");
            let mut pending = serde_json::to_string(&task).unwrap() + "\n";
            if state == "ambiguous" {
                let mut other = task.clone();
                other.input["text"] = "Another retained observation.".into();
                other.cache_hash = lk_queue::cache_hash(&other.input);
                pending.push_str(&serde_json::to_string(&other).unwrap());
            }
            if state == "unparseable" {
                pending.push('{');
            }
            if state != "orphan" {
                write(&root, pending_path, &pending);
            }
            let before = [proposal_path, receipt_path.as_path(), pending_path]
                .map(|path| std::fs::read(root.join(path)).ok());
            let blocked = blocked_tasks(&root, &config, &config_revision);
            match state {
                "done" | "stale" | "missing" | "invalid-path" => {
                    assert!(blocked.unwrap().is_empty(), "{state}")
                }
                "current" | "unreadable" | "invalid-input" => assert!(
                    blocked
                        .unwrap()
                        .contains_key(&(task.task_id.clone(), task.cache_hash.clone(),)),
                    "{state}"
                ),
                "corrupt-receipt" | "directory-receipt" => {
                    let blocked = blocked.unwrap();
                    let held = &blocked[&(task.task_id.clone(), task.cache_hash.clone())];
                    assert!(held.reason.contains("hold record"), "{state}");
                    assert!(!held.needs_revalidation, "{state}");
                    assert_eq!(held.owner, None, "{state}");
                }
                _ => assert!(blocked.is_err(), "{state}"),
            }
            assert_eq!(
                [proposal_path, receipt_path.as_path(), pending_path]
                    .map(|path| std::fs::read(root.join(path)).ok()),
                before,
                "{state}",
            );
        }
    }

    #[test]
    fn stale_then_orphaned_rejection_is_prunable_only_after_both_references_are_absent() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("wiki/documents")).unwrap();
        let task = retained_summary(&root);
        let mut receipt = receipt();
        receipt.identity.task_id = task.task_id.clone();
        receipt.identity.cache_hash = task.cache_hash.clone();
        let receipt_path = path(&task.task_id, &task.cache_hash).unwrap();
        let raw = serde_json::to_string(&receipt).unwrap();
        write(&root, &receipt_path, &raw);
        write(
            &root,
            Path::new(".lorekeeper/queue/pending.jsonl"),
            &serde_json::to_string(&task).unwrap(),
        );
        let result_path = Path::new(".lorekeeper/queue/results/proposal.section.json");
        write(
            &root,
            result_path,
            &serde_json::to_string(&lk_queue::SectionResult {
                context_revision: None,
                task_id: task.task_id.clone(),
                cache_hash: task.cache_hash.clone(),
                target_revision: "captured".into(),
                body: "Old interpretation.".into(),
            })
            .unwrap(),
        );
        let prune_queue = || {
            super::super::prune_queue(
                &root,
                &ConfigurationPin::Absent,
                &root.join(".lorekeeper/queue"),
                false,
            )
            .unwrap()
        };
        let summary = prune_queue();
        assert_eq!(summary.kept_staged, 1);
        assert_eq!(summary.pruned_missing_target, 0);
        assert_eq!(prune(&root, None).unwrap(), 0);
        assert_eq!(
            std::fs::read_to_string(root.join(&receipt_path)).unwrap(),
            raw
        );
        std::fs::create_dir(root.join(".lorekeeper/queue/results/orphaned")).unwrap();
        std::fs::rename(
            root.join(result_path),
            root.join(".lorekeeper/queue/results/orphaned/proposal.section.json"),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join(&receipt_path)).unwrap(),
            raw
        );
        let summary = prune_queue();
        assert_eq!(summary.kept_staged, 0);
        assert_eq!(summary.pruned_missing_target, 1);
        assert!(!root.join(receipt_path).exists());
    }

    #[test]
    #[cfg(unix)]
    fn processed_history_cannot_supply_references_from_outside_the_vault() {
        for external in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let task = retained_summary(&root);
            let mut receipt = receipt();
            receipt.identity.task_id = task.task_id.clone();
            receipt.identity.cache_hash = task.cache_hash.clone();
            let receipt_path = path(&task.task_id, &task.cache_hash).unwrap();
            let raw = serde_json::to_string(&receipt).unwrap();
            write(&root, &receipt_path, &raw);
            let history = serde_json::to_string(&task).unwrap();
            let destination = if external {
                outside.path().to_path_buf()
            } else {
                root.join("retained-history")
            };
            std::fs::create_dir_all(&destination).unwrap();
            std::fs::write(destination.join("old.jsonl"), &history).unwrap();
            std::os::unix::fs::symlink(&destination, root.join(".lorekeeper/queue/processed"))
                .unwrap();
            let result = plan_prune(
                &root,
                Some(&BTreeSet::new()),
                &mut Default::default(),
                &mut Default::default(),
            );
            if external {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), 0);
            }
            assert_eq!(
                std::fs::read_to_string(root.join(receipt_path)).unwrap(),
                raw
            );
            assert_eq!(
                std::fs::read_to_string(destination.join("old.jsonl")).unwrap(),
                history
            );
        }
    }

    #[test]
    fn processed_legacy_extraction_protects_receipts_without_semantic_adoption() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let request: lk_queue::ExtractConceptsRequest = serde_json::from_value(serde_json::json!({
            "text":"Retained source with a Unicode line separator: \u{2028}.",
            "source_id":"notes", "source_type":"manual", "date":"2026-10-23",
            "locale":"en", "concept_policy":"supported-new", "focus":null,
            "target":{"vault_path":"wiki/documents/source.md", "kind":"document-concepts", "anchor":"## Related Concepts"}
        })).unwrap();
        let mut task = lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue")).build_task(
            "legacy",
            lk_queue::TaskKind::ExtractConcepts,
            request,
        );
        task.input.remove("concept_policy");
        assert!(task.validate_retained_input().is_err());
        let mut receipt = receipt();
        receipt.identity.task_id = task.task_id.clone();
        receipt.identity.cache_hash = task.cache_hash.clone();
        let receipt_path = path(&task.task_id, &task.cache_hash).unwrap();
        let receipt_raw = serde_json::to_string(&receipt).unwrap();
        write(&root, &receipt_path, &receipt_raw);
        let history_path = Path::new(".lorekeeper/queue/processed/legacy.jsonl");
        let history = format!(" \r\n{}\r\n", serde_json::to_string(&task).unwrap());
        write(&root, history_path, &history);
        assert_eq!(prune(&root, None).unwrap(), 0);
        let session = lk_vault::MutationSession::acquire(&root).unwrap();
        assert_eq!(prune(&root, Some(&session)).unwrap(), 0);
        assert_eq!(
            std::fs::read(root.join(history_path)).unwrap(),
            history.as_bytes()
        );
        assert_eq!(
            std::fs::read_to_string(root.join(&receipt_path)).unwrap(),
            receipt_raw
        );
        assert!(task.validate_retained_input().is_err());
        drop(session);
        let pending = Path::new(".lorekeeper/queue/empty.jsonl");
        write(&root, pending, "\n");
        let original = serde_json::to_value(&task).unwrap();
        for payload in [
            serde_json::json!({}),
            serde_json::json!({"generation_policy":"old-policy","text":null,"future_metadata":[true,1,-2,3.25,null,"Unicode\u{2028}"]}),
        ] {
            let mut historical = original.clone();
            historical["input"] = payload;
            write(&root, history_path, &historical.to_string());
            assert_eq!(prune(&root, None).unwrap(), 0);
        }
        let mut invalid = Vec::new();
        for (pointer, value) in [
            ("/input", serde_json::Value::Null),
            ("/input", serde_json::json!([])),
            ("/task_id", serde_json::json!(" ")),
            ("/cache_hash", serde_json::json!("invalid")),
            ("/kind", serde_json::json!({"extract-concepts":null})),
            (
                "/target",
                serde_json::json!([
                    "wiki/documents/source.md",
                    "document-concepts",
                    "## Related Concepts"
                ]),
            ),
            (
                "/target/kind",
                serde_json::json!({"document-concepts":null}),
            ),
            (
                "/target/anchor",
                serde_json::json!("## Related Concepts\n## Sibling"),
            ),
            ("/kind", serde_json::json!("unknown-kind")),
            ("/target/kind", serde_json::json!("daily-summary")),
            ("/target/vault_path", serde_json::json!("../../escape.md")),
        ] {
            let mut row = original.clone();
            *row.pointer_mut(pointer).unwrap() = value;
            invalid.push(row.to_string());
        }
        let mut unknown = original.clone();
        unknown["future_envelope"] = serde_json::json!(true);
        invalid.push(unknown.to_string());
        let mut unknown = original.clone();
        unknown["target"]["future"] = serde_json::json!(true);
        invalid.push(unknown.to_string());
        let raw = original.to_string();
        invalid.push(raw.replacen(
            "\"source_id\":",
            "\"source_id\":\"duplicate\",\"source_id\":",
            1,
        ));
        invalid.push(raw.replacen("\"task_id\":", "\"task_id\":\"duplicate\",\"task_id\":", 1));
        invalid.push(raw.replacen(
            "\"input\":{",
            "\"input\":{\"nested\":[{\"a\":1,\"a\":2}],",
            1,
        ));
        for raw in invalid {
            write(&root, history_path, &raw);
            for dry_run in [true, false] {
                assert!(
                    super::super::prune_queue(
                        &root,
                        &ConfigurationPin::Absent,
                        &root.join(".lorekeeper/queue"),
                        dry_run
                    )
                    .is_err()
                );
                assert_eq!(std::fs::read_to_string(root.join(pending)).unwrap(), "\n");
                assert_eq!(
                    std::fs::read_to_string(root.join(&receipt_path)).unwrap(),
                    receipt_raw
                );
                assert_eq!(
                    std::fs::read_to_string(root.join(history_path)).unwrap(),
                    raw
                );
            }
        }
        write(&root, history_path, &history);
        assert_eq!(
            super::super::prune_queue(
                &root,
                &ConfigurationPin::Absent,
                &root.join(".lorekeeper/queue"),
                true
            )
            .unwrap()
            .files_deleted,
            1
        );
        assert!(root.join(pending).exists());
        assert_eq!(
            super::super::prune_queue(
                &root,
                &ConfigurationPin::Absent,
                &root.join(".lorekeeper/queue"),
                false
            )
            .unwrap()
            .files_deleted,
            1
        );
        assert!(!root.join(pending).exists());
        assert_eq!(
            std::fs::read_to_string(root.join(history_path)).unwrap(),
            history
        );
        assert_eq!(
            std::fs::read_to_string(root.join(receipt_path)).unwrap(),
            receipt_raw
        );
        let pending = Path::new(".lorekeeper/queue/legacy-pending.jsonl");
        write(&root, pending, &history);
        assert_eq!(
            super::super::classify_task(&root, &task, &mut BTreeMap::new()).unwrap(),
            super::super::TaskStatus::InvalidRequest
        );
        assert!(
            super::super::prune_queue(
                &root,
                &ConfigurationPin::Absent,
                &root.join(".lorekeeper/queue"),
                true
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(root.join(pending)).unwrap(),
            history
        );
    }

    #[test]
    fn unknown_history_refuses_before_any_pending_retirement() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let mut task = retained_summary(&root);
        let mut receipt = receipt();
        receipt.identity.task_id = task.task_id.clone();
        receipt.identity.cache_hash = task.cache_hash.clone();
        let receipt_path = path(&task.task_id, &task.cache_hash).unwrap();
        let raw = serde_json::to_string(&receipt).unwrap();
        write(&root, &receipt_path, &raw);
        task.cache_hash = "invalid".into();
        let history = Path::new(".lorekeeper/queue/processed/unknown.jsonl");
        write(&root, history, &serde_json::to_string(&task).unwrap());
        let pending = Path::new(".lorekeeper/queue/empty.jsonl");
        write(&root, pending, "\n");
        for dry_run in [true, false] {
            assert!(
                super::super::prune_queue(
                    &root,
                    &ConfigurationPin::Absent,
                    &root.join(".lorekeeper/queue"),
                    dry_run
                )
                .is_err()
            );
            assert_eq!(std::fs::read_to_string(root.join(pending)).unwrap(), "\n");
            assert_eq!(
                std::fs::read_to_string(root.join(&receipt_path)).unwrap(),
                raw
            );
        }
    }

    #[test]
    fn receipt_pruning_preserves_processed_identity_and_refuses_unknown_inventories() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let task = retained_summary(&root);
        let mut receipt = receipt();
        receipt.identity.task_id = task.task_id.clone();
        receipt.identity.cache_hash = task.cache_hash.clone();
        let receipt_path = path(&task.task_id, &task.cache_hash).unwrap();
        let raw = serde_json::to_string(&receipt).unwrap();
        write(&root, &receipt_path, &raw);
        let retained = Path::new(".lorekeeper/queue/processed/old.jsonl");
        write(&root, retained, &serde_json::to_string(&task).unwrap());
        assert_eq!(prune(&root, None).unwrap(), 0);
        let mut invalid = task.clone();
        invalid.cache_hash = "invalid".into();
        write(&root, retained, &serde_json::to_string(&invalid).unwrap());
        assert!(prune(&root, None).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join(&receipt_path)).unwrap(),
            raw
        );
        write(&root, retained, "{unknown");
        assert!(prune(&root, None).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join(&receipt_path)).unwrap(),
            raw
        );
        std::fs::remove_file(root.join(retained)).unwrap();
        let unknown_result = Path::new(".lorekeeper/queue/results/unknown.json");
        write(&root, unknown_result, "{unknown");
        assert!(prune(&root, None).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join(&receipt_path)).unwrap(),
            raw
        );
        std::fs::remove_file(root.join(unknown_result)).unwrap();
        write(&root, &receipt_path, "{}");
        let mut damaged = DamagedRecords::default();
        assert_eq!(
            plan_prune(
                &root,
                Some(&BTreeSet::new()),
                &mut Default::default(),
                &mut damaged
            )
            .unwrap(),
            0,
            "a damaged receipt is kept, not removed"
        );
        assert_eq!(damaged.len(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join(receipt_path)).unwrap(),
            "{}"
        );
    }

    #[test]
    fn concept_grounding_does_not_invent_links_relative_to_the_origin_page() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let config_path = root.join("config.yaml");
        std::fs::write(&config_path, "vault:\n  root: .\n  locale: en\nidentity: {name: Test, email: test@example.com}\nsources:\n  notes:\n    type: manual\n    params: {inbox_dir: inbox}\nexecution:\n  work: {extraction_context: full-context}\n").unwrap();
        let (config, config_revision) =
            lk_core::config::Config::load_with_revision(&config_path).unwrap();
        let task = lk_queue::QueueLlmClient::new(root.join(".lorekeeper/queue")).build_task(
            "extraction",
            lk_queue::TaskKind::ExtractConcepts,
            lk_queue::ExtractConceptsRequest {
                text: "Original observations.".into(),
                source_id: "notes".into(),
                source_type: lk_core::config::SourceType::Manual,
                date: jiff::civil::date(2026, 10, 22),
                focus: None,
                locale: lk_core::i18n::Locale::En,
                categories: vec![],
                rss_original: None,
                concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
                target: lk_queue::TaskTarget {
                    vault_path: "wiki/documents/source.md".into(),
                    kind: lk_queue::TargetKind::DocumentConcepts,
                    anchor: "## Related Concepts".into(),
                },
            },
        );
        write(
            &root,
            Path::new(&task.target.vault_path),
            &format!(
                "---\ntype: document\nllm_inputs: {{concepts: {}}}\n---\n## Content\nOriginal observations.\n\n## Related Concepts\n",
                task.cache_hash
            ),
        );
        write(
            &root,
            Path::new(".lorekeeper/queue/pending.jsonl"),
            &serde_json::to_string(&task).unwrap(),
        );
        let result = lk_queue::TaskResult {
            selection: None,
            context_revision: "uncaptured".into(),
            discovery: vec![],
            concept_policy: lk_core::config::ConceptPolicy::SupportedNew,
            target_revision: "captured".into(),
            task_id: task.task_id.clone(),
            cache_hash: task.cache_hash.clone(),
            target: task.target.clone(),
            date: jiff::civil::date(2026, 10, 22),
            concepts: vec![lk_queue::ReportedConcept {
                admission: lk_queue::ConceptAdmission::New,
                rss_evidence: vec![],
                concept: lk_core::concept::ExtractedConcept {
                    name: "Proposed concept".into(),
                    category: None,
                    aliases: vec![],
                },
                synthesis: Some("See [peer](peer.md).".into()),
            }],
        };
        let result_path = Path::new(".lorekeeper/queue/results/proposal.json");
        write(&root, result_path, &serde_json::to_string(&result).unwrap());
        let snapshots =
            super::super::application::capture_group(&root, &[(root.join(result_path), result)])
                .unwrap();
        let before = observe_scope(&root, &config, &config_revision, &task, &snapshots)
            .unwrap()
            .0;
        write(
            &root,
            Path::new("wiki/documents/peer.md"),
            "---\ntype: document\ntitle: Unrelated\n---\nUnrelated content.\n",
        );
        let after = observe_scope(&root, &config, &config_revision, &task, &snapshots)
            .unwrap()
            .0;
        assert_eq!(before, after);
        assert!(!after.owners.contains(&"wiki/documents/peer.md".into()));
    }
}
