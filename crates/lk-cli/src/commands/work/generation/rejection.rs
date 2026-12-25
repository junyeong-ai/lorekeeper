use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use lk_queue::QueueTask;
use miette::IntoDiagnostic;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::host::{
    DamagedHold, HeldRequest, HoldIdentity, HoldScope, HostAnswers, PendingHold,
};
use super::super::rejudgment::Judged;
use super::super::state::InvocationFailure;
use super::super::{Subject, Work};

const DIRECTORY: &str = ".lorekeeper/queue/generation-rejections";
const MAX_BYTES: usize = 65_536;
const MAX_REPLY_BYTES: usize = 16_384;

/// Why Rust refused a decoded proposal for its current input.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "reason", rename_all = "kebab-case", deny_unknown_fields)]
pub(in crate::commands) enum ProposalRejection {
    UnknownOwnerReference,
    /// The reply answering this task breaks its result contract (a missing or malformed
    /// field, an unknown state, a result over its byte bound).
    InvalidReply {
        detail: String,
    },
    /// Publication guards refused the assembled result although its captured input was current.
    PublicationGuard {
        kind: crate::commands::queue::application::RejectionKind,
        detail: String,
    },
}

impl ProposalRejection {
    /// The longest contract detail a rejection keeps, at a character boundary.
    const MAX_DETAIL_BYTES: usize = 1024;

    pub(in crate::commands) fn invalid_reply(detail: impl std::fmt::Display) -> Self {
        let mut detail = detail.to_string();
        if detail.len() > Self::MAX_DETAIL_BYTES {
            let mut end = Self::MAX_DETAIL_BYTES - '…'.len_utf8();
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            detail.truncate(end);
            detail.push('…');
        }
        Self::InvalidReply { detail }
    }
}

impl std::fmt::Display for ProposalRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownOwnerReference => {
                f.write_str("native reuse reference is outside the admitted owner roster")
            }
            Self::InvalidReply { detail } => {
                write!(f, "native reply breaks its result contract: {detail}")
            }
            Self::PublicationGuard { detail, .. } => {
                write!(
                    f,
                    "publication guards refused the result for its current input: {detail}"
                )
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Schema {
    #[serde(rename = "native-generation-rejection-v2")]
    V2,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: Schema,
    task_id: String,
    cache_hash: String,
    input_revision: String,
    input: Input,
    request_revision: String,
    cause: Cause,
}

/// Why an unchanged task input is held: Rust refused a decoded proposal, or the
/// tool-enabled host returned no reply.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(in crate::commands::work) enum Cause {
    Proposal {
        rejection: ProposalRejection,
        reply_revision: String,
        reply_bytes: usize,
        /// The reply itself when it fits `MAX_REPLY_BYTES`, null beyond it: `reply_bytes`
        /// tells which, so a reply that was itself null reads back as that reply.
        reply: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judged: Option<Judged>,
    },
    Invocation {
        failure: InvocationFailure,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        exhausted: bool,
    },
}

impl Cause {
    pub(in crate::commands::work) fn invocation(failure: InvocationFailure) -> Self {
        Self::Invocation {
            failure,
            exhausted: false,
        }
    }

    pub(in crate::commands::work) fn proposal(
        reply: Value,
        rejection: ProposalRejection,
    ) -> miette::Result<Self> {
        let reply_bytes = serde_json::to_vec(&reply).into_diagnostic()?.len();
        Ok(Self::Proposal {
            rejection,
            reply_revision: super::digest(&reply)?,
            reply_bytes,
            reply: if reply_bytes <= MAX_REPLY_BYTES {
                reply
            } else {
                Value::Null
            },
            judged: None,
        })
    }

    fn validate(&self) -> miette::Result<()> {
        match self {
            Self::Proposal {
                rejection,
                reply_revision,
                reply_bytes,
                reply,
                ..
            } => {
                if !is_revision(reply_revision, 64)
                    || *reply_bytes == 0
                    || matches!(rejection, ProposalRejection::PublicationGuard { detail, .. } | ProposalRejection::InvalidReply { detail } if detail.trim().is_empty())
                {
                    return Err(miette::miette!(
                        "invalid native generation rejection identity"
                    ));
                }
                let retained = *reply_bytes <= MAX_REPLY_BYTES;
                if retained
                    && (serde_json::to_vec(reply).into_diagnostic()?.len() != *reply_bytes
                        || super::digest(reply)? != *reply_revision)
                {
                    return Err(miette::miette!(
                        "native generation rejection reply differs from its guard"
                    ));
                }
                if !retained && !reply.is_null() {
                    return Err(miette::miette!(
                        "native generation rejection retained a reply beyond its bound"
                    ));
                }
                Ok(())
            }
            Self::Invocation { failure, .. } => failure.validate(),
        }
    }
}

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Proposal { rejection, .. } => rejection.fmt(f),
            Self::Invocation { failure, .. } => failure.fmt(f),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(in crate::commands::work) enum Input {
    Selected,
    Work {
        work_id: String,
        /// The `result_revision` of the completion its request read: the reduced root's output
        /// or the frontier's proof.
        completion: String,
    },
}

impl Input {
    /// The input of a bounded finalizer request reading `completed`.
    pub(in crate::commands::work) fn work(work: &Work, completed: &Value) -> miette::Result<Self> {
        Ok(Self::Work {
            work_id: work.plan.id.clone(),
            completion: completion(completed)?.to_owned(),
        })
    }

    /// Whether this receipt holds a request reading `completion` (none for a selected
    /// request): each receipt holds only its own route's request, and a bounded one only the
    /// completion it read, so a held frontier leaves the reductions after it and the root they
    /// reach to fresh requests.
    fn holds(&self, completion: Option<&str>) -> bool {
        match self {
            Self::Selected => completion.is_none(),
            Self::Work {
                completion: held, ..
            } => completion == Some(held.as_str()),
        }
    }
}

/// The completion revision a bounded finalizer request reads.
pub(in crate::commands::work) fn completion(completed: &Value) -> miette::Result<&str> {
    completed["result_revision"]
        .as_str()
        .filter(|revision| is_revision(revision, 64))
        .ok_or_else(|| miette::miette!("bounded finalizer completion has no result revision"))
}

fn path(task: &QueueTask) -> PathBuf {
    identity_path(&task.task_id, &task.cache_hash)
}

pub(in crate::commands::work) fn identity_path(task_id: &str, cache_hash: &str) -> PathBuf {
    let identity = serde_json::to_vec(&(task_id, cache_hash)).expect("identity serializes");
    Path::new(DIRECTORY).join(format!("{}.json", blake3::hash(&identity).to_hex()))
}

fn is_revision(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn read(root: &Path, path: &Path) -> miette::Result<Option<(String, Receipt)>> {
    let Some(raw) = super::super::host::read_record(root, path, Some(MAX_BYTES))? else {
        return Ok(None);
    };
    let receipt = parse(&raw, path).map_err(|error| DamagedHold::report(path, error))?;
    Ok(Some((raw, receipt)))
}

/// The receipt `raw` holds at `path`, checked as every reader checks it; a writer checks its
/// own bytes the same way, so it never stores a receipt that reads back as corrupt.
fn parse(raw: &str, path: &Path) -> miette::Result<Receipt> {
    if raw.len() > MAX_BYTES {
        return Err(miette::miette!(
            "native generation rejection exceeds its storage bound"
        ));
    }
    let value = lk_core::json::decode_object(raw.as_bytes()).into_diagnostic()?;
    let receipt: Receipt = serde_json::from_value(value).into_diagnostic()?;
    if receipt.task_id.trim().is_empty()
        || !is_revision(&receipt.cache_hash, 32)
        || !is_revision(&receipt.input_revision, 64)
        || !is_revision(&receipt.request_revision, 64)
        || identity_path(&receipt.task_id, &receipt.cache_hash) != path
        || matches!(&receipt.input, Input::Work { work_id, completion }
            if !is_revision(work_id, 64) || !is_revision(completion, 64))
    {
        return Err(miette::miette!(
            "invalid native generation rejection identity"
        ));
    }
    receipt.cause.validate()?;
    Ok(receipt)
}

/// The hold on the task's input, a damaged receipt included (`DamagedHold`).
pub(in crate::commands::work) fn held(
    root: &Path,
    task: &QueueTask,
    input_revision: &str,
    completion: Option<&str>,
) -> miette::Result<Option<String>> {
    let retained = match read(root, &path(task)) {
        Ok(retained) => retained,
        Err(error) => return DamagedHold::reason(&error).map(Some).ok_or(error),
    };
    let Some((_, receipt)) = retained.filter(|(_, receipt)| {
        receipt.input_revision == input_revision && receipt.input.holds(completion)
    }) else {
        return Ok(None);
    };
    let retry = format!(
        "lore work retry-generation --task-id {} --input-revision {}",
        receipt.task_id, receipt.input_revision
    );
    Ok(match &receipt.cause {
        Cause::Invocation { failure, exhausted } => HostAnswers::load(root)?
            .standing(&identity(&receipt), failure, *exhausted)
            .reason(failure, &retry),
        Cause::Proposal { judged, .. } => super::super::rejudgment::standing(
            *judged,
            format!(
                "{}; retained native generation input {}; use {retry} after diagnosis",
                receipt.cause, receipt.input_revision
            ),
        ),
    })
}

/// The judgment a refused proposal of `receipt`'s request records: a renewal of the one
/// `prior` kept for the same task input, whichever contract asked it, or a first judgment.
fn proposal_judgment(prior: Option<&Receipt>, receipt: &Receipt) -> Judged {
    let input =
        |receipt: &Receipt| serde_json::to_string(&receipt.input).expect("input serializes");
    match prior {
        Some(prior)
            if prior.task_id == receipt.task_id
                && prior.cache_hash == receipt.cache_hash
                && prior.input_revision == receipt.input_revision
                && input(prior) == input(receipt) =>
        {
            match &prior.cause {
                Cause::Proposal { judged, .. } => Judged::renew(*judged),
                Cause::Invocation { .. } => Judged::first(),
            }
        }
        _ => Judged::first(),
    }
}

fn identity(receipt: &Receipt) -> HoldIdentity {
    HoldIdentity::Generation {
        task_id: receipt.task_id.clone(),
        cache_hash: receipt.cache_hash.clone(),
    }
}

/// Plans the removal of the task's receipt when it holds a request of the Work `work_id`, whose
/// newly recorded observation supersedes the completion that request read.
pub(in crate::commands::work) fn plan_supersede(
    root: &Path,
    task_id: &str,
    cache_hash: &str,
    work_id: &str,
    plan: &mut lk_vault::MutationPlan,
) -> miette::Result<()> {
    let destination = identity_path(task_id, cache_hash);
    // A damaged receipt names no Work it could be bound to; it keeps holding its task.
    let retained = match read(root, &destination) {
        Err(error) if DamagedHold::reason(&error).is_some() => return Ok(()),
        retained => retained?,
    };
    if let Some((raw, receipt)) = retained
        && matches!(&receipt.input, Input::Work { work_id: held, .. } if held == work_id)
    {
        plan.remove(destination, raw);
    }
    Ok(())
}

/// Every pending unanswered generation hold, for choosing a probe.
pub(in crate::commands::work) fn pending_holds(root: &Path) -> miette::Result<Vec<PendingHold>> {
    let mut holds = Vec::new();
    for destination in super::super::host::store_entries(root, Path::new(DIRECTORY))? {
        let Some((_, receipt)) = (match read(root, &destination) {
            Err(error) if DamagedHold::reason(&error).is_some() => continue,
            read => read?,
        }) else {
            continue;
        };
        if let Cause::Invocation {
            failure,
            exhausted: false,
        } = &receipt.cause
            && failure.is_unanswered()
        {
            holds.push(PendingHold {
                identity: identity(&receipt),
                engine: Some(failure.engine()),
                scope: HoldScope::Queue {
                    task_id: receipt.task_id.clone(),
                    cache_hash: receipt.cache_hash.clone(),
                },
                host: failure.host().cloned(),
                refusal: failure.refusal(),
                request: match &receipt.input {
                    Input::Selected => HeldRequest::Selected,
                    Input::Work { work_id, .. } => HeldRequest::Finalization {
                        work_id: work_id.clone(),
                    },
                },
            });
        }
    }
    Ok(holds)
}

fn entries(root: &Path) -> miette::Result<Vec<PathBuf>> {
    let absolute = lk_vault::page_path(root, Path::new(DIRECTORY)).into_diagnostic()?;
    match lk_core::fs::symlink_metadata(&absolute) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(miette::miette!(
                "native generation rejection store must be a direct directory"
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).into_diagnostic(),
    }
    std::fs::read_dir(absolute)
        .into_diagnostic()?
        .map(|entry| Ok(Path::new(DIRECTORY).join(entry.into_diagnostic()?.file_name())))
        .collect()
}

pub(in crate::commands::work) struct Binding<'a> {
    pub task: &'a QueueTask,
    pub work: &'a Work,
    pub input: Input,
    pub request: &'a Value,
}

/// Plans the receipt holding the task's input for `cause`, a refused proposal judged with it, and
/// returns its reason.
pub(in crate::commands::work) fn plan_record(
    root: &Path,
    binding: Binding<'_>,
    cause: Cause,
    plan: &mut lk_vault::MutationPlan,
) -> miette::Result<String> {
    let Binding {
        task,
        work,
        input,
        request,
    } = binding;
    let destination = path(task);
    let prior = read(root, &destination)?;
    // A held task is judged by its own request, so regrouping its batch partners neither
    // resets its exhaustion nor its failed probes; a change to that task's request does.
    let request_revision = match input {
        Input::Selected => super::digest(&super::super::native::selected_task_request(
            request,
            &task.task_id,
        )?)?,
        Input::Work { .. } => super::digest(request)?,
    };
    let mut cause = cause;
    if let Cause::Invocation {
        failure, exhausted, ..
    } = &mut cause
        && let Some((
            _,
            Receipt {
                input_revision,
                request_revision: prior_request,
                cause:
                    Cause::Invocation {
                        failure: prior_failure,
                        exhausted: prior_exhausted,
                    },
                ..
            },
        )) = &prior
        && *input_revision == work.plan.subject_revision
        && *prior_request == request_revision
    {
        *exhausted =
            HostAnswers::load(root)?.settle(failure, Some((prior_failure, *prior_exhausted)));
    }
    let mut receipt = Receipt {
        schema: Schema::V2,
        task_id: task.task_id.clone(),
        cache_hash: task.cache_hash.clone(),
        input_revision: work.plan.subject_revision.clone(),
        input,
        request_revision,
        cause,
    };
    let judgment = proposal_judgment(prior.as_ref().map(|(_, prior)| prior), &receipt);
    if let Cause::Proposal { judged, .. } = &mut receipt.cause {
        *judged = Some(judgment);
    }
    let before = prior.map(|(raw, _)| raw);
    let raw = serde_json::to_string(&receipt).into_diagnostic()?;
    parse(&raw, &destination)?;
    let reason = format!(
        "{}; retained native generation input {}",
        receipt.cause, receipt.input_revision
    );
    plan.publish_expected(root, destination, before, raw)
        .into_diagnostic()?;
    Ok(reason)
}

/// Plans the removal of the task's receipt.
pub(in crate::commands::work) fn plan_retry(
    root: &Path,
    config: &lk_core::config::Config,
    config_revision: &str,
    task_id: &str,
    input_revision: &str,
) -> miette::Result<lk_vault::MutationPlan> {
    let task = crate::commands::queue::current_task(root, task_id)?;
    let destination = path(&task);
    let (raw, receipt) = read(root, &destination)?
        .ok_or_else(|| miette::miette!("no retained native generation rejection for this task"))?;
    let (work, prepared) = match &receipt.input {
        Input::Selected => {
            let mut prepared =
                super::super::task_for_plan(root, config, config_revision, task_id, None)?;
            let work = super::super::expected(root, &mut prepared, config, config_revision)?;
            (work, prepared)
        }
        Input::Work { work_id, .. } => super::super::load(root, config, config_revision, work_id)?,
    };
    if receipt.input_revision != input_revision
        || work.plan.subject_revision != input_revision
        || !matches!(&prepared.subject, Subject::Queue { task_id, cache_hash, .. } if *task_id == task.task_id && *cache_hash == task.cache_hash)
    {
        return Err(miette::miette!(
            "native generation retry differs from the current input revision"
        ));
    }
    let mut plan = lk_vault::MutationPlan::default();
    prepared.guard_pages(&mut plan);
    plan.remove(destination, raw);
    Ok(plan)
}

pub(super) fn plan_prune(
    root: &Path,
    pending: &BTreeSet<(String, String)>,
    plan: &mut lk_vault::MutationPlan,
    damaged: &mut super::super::host::DamagedRecords,
) -> miette::Result<usize> {
    let mut removed = 0;
    for destination in entries(root)? {
        let (raw, receipt) = match read(root, &destination) {
            Ok(Some(read)) => read,
            Ok(None) => {
                return Err(miette::miette!(
                    "native generation rejection disappeared during retention"
                ));
            }
            Err(error) => {
                damaged.keep(error)?;
                continue;
            }
        };
        if pending.contains(&(receipt.task_id, receipt.cache_hash)) {
            plan.require(destination, raw, lk_vault::Pin::Editable);
        } else {
            plan.remove(destination, raw);
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> (tempfile::TempDir, QueueTask, PathBuf, Value) {
        let directory = tempfile::tempdir().unwrap();
        let task: QueueTask = serde_json::from_value(json!({
            "task_id":"task", "created_at":"2026-10-24T00:00:00Z", "kind":"extract-concepts", "cache_hash":"a".repeat(32),
            "target":{"vault_path":"wiki/documents/source.md","kind":"document-concepts","anchor":"## Related Concepts"},"input":{}
        })).unwrap();
        let reply = json!({"status":"complete","value":{"concepts":[]}});
        let receipt = json!({
            "schema":"native-generation-rejection-v2", "task_id":task.task_id, "cache_hash":task.cache_hash,
            "input":{"kind":"selected"}, "input_revision":"b".repeat(64), "request_revision":"c".repeat(64),
            "cause":{"kind":"proposal", "rejection":{"reason":"unknown-owner-reference"},
                "reply_revision":super::super::digest(&reply).unwrap(),
                "reply_bytes":serde_json::to_vec(&reply).unwrap().len(), "reply":reply,
                "judged":Judged::first()},
        });
        let destination = path(&task);
        std::fs::create_dir_all(directory.path().join(destination.parent().unwrap())).unwrap();
        (directory, task, destination, receipt)
    }

    #[test]
    fn a_refused_proposal_is_asked_again_once_its_rejudgment_is_due() {
        let (directory, task, destination, receipt) = fixture();
        let root = directory.path();
        std::fs::write(
            root.join(&destination),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        let reason = held(root, &task, &"b".repeat(64), None).unwrap().unwrap();
        assert!(
            reason.contains("asked again automatically after"),
            "{reason}"
        );
        super::super::super::rejudgment::age(
            &root.join(&destination),
            jiff::SignedDuration::from_hours(24),
        );
        assert_eq!(held(root, &task, &"b".repeat(64), None).unwrap(), None);
    }

    #[test]
    fn current_input_holds_ignore_contract_changes_and_retention_protects_pending_tasks() {
        let (directory, task, destination, mut receipt) = fixture();
        let root = directory.path();
        for contract in ["c", "d"] {
            receipt["request_revision"] = json!(contract.repeat(64));
            let raw = serde_json::to_vec(&receipt).unwrap();
            std::fs::write(root.join(&destination), &raw).unwrap();
            assert!(held(root, &task, &"b".repeat(64), None).unwrap().is_some());
            assert!(held(root, &task, &"e".repeat(64), None).unwrap().is_none());
            assert_eq!(std::fs::read(root.join(&destination)).unwrap(), raw);
        }
        let session = lk_vault::MutationSession::acquire(root).unwrap();
        let mut keep = lk_vault::MutationPlan::default();
        assert_eq!(
            plan_prune(
                root,
                &BTreeSet::from([(task.task_id, task.cache_hash)]),
                &mut keep,
                &mut Default::default()
            )
            .unwrap(),
            0
        );
        session.apply(keep).unwrap();
        assert!(root.join(&destination).exists());
        let mut prune = lk_vault::MutationPlan::default();
        assert_eq!(
            plan_prune(root, &BTreeSet::new(), &mut prune, &mut Default::default()).unwrap(),
            1
        );
        session.apply(prune).unwrap();
        assert!(!root.join(destination).exists());
    }

    #[test]
    fn invocation_failures_hold_their_input_only_in_strict_receipts() {
        let (directory, task, destination, proposal) = fixture();
        let root = directory.path();
        let mut receipt = json!({
            "schema":"native-generation-rejection-v2", "task_id":task.task_id, "cache_hash":task.cache_hash,
            "input":{"kind":"selected"}, "input_revision":"b".repeat(64),
            "request_revision":"c".repeat(64),
            "cause":{"kind":"invocation","failure":{"kind":"exited","engine":"codex","code":7}},
        });
        std::fs::write(
            root.join(&destination),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        let reason = held(root, &task, &"b".repeat(64), None).unwrap().unwrap();
        assert!(reason.contains("exited with status 7"), "{reason}");
        assert!(reason.contains("retried automatically"), "{reason}");
        assert!(held(root, &task, &"e".repeat(64), None).unwrap().is_none());
        crate::commands::work::host::record_answer(
            root,
            lk_core::execution::AgentEngine::Codex,
            "codex",
            None,
            jiff::Timestamp::now(),
        )
        .unwrap();
        assert!(
            held(root, &task, &"b".repeat(64), None).unwrap().is_none(),
            "a hold recorded without its failure time is released by any later answer"
        );
        receipt["cause"]["exhausted"] = json!(true);
        std::fs::write(
            root.join(&destination),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        assert!(
            held(root, &task, &"b".repeat(64), None).unwrap().is_none(),
            "an exhausted hold that kept no failure time is due for re-judgment at once"
        );
        receipt["cause"]["failure"]["host"] =
            json!({"profile":"codex","at":jiff::Timestamp::now()});
        std::fs::write(
            root.join(&destination),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        let reason = held(root, &task, &"b".repeat(64), None).unwrap().unwrap();
        assert!(reason.contains("again after the host answered"), "{reason}");
        assert!(
            reason.contains("asked again automatically after"),
            "{reason}"
        );
        let mut guarded = json!({"kind":"proposal","reply_revision":proposal["cause"]["reply_revision"],
            "reply_bytes":proposal["cause"]["reply_bytes"],"reply":proposal["cause"]["reply"],
            "rejection":{"reason":"publication-guard","kind":"evidence-scope-changed","detail":"owner left the captured scope"},
            "judged":Judged::first()});
        receipt["cause"] = guarded.clone();
        std::fs::write(
            root.join(&destination),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        let reason = held(root, &task, &"b".repeat(64), None).unwrap().unwrap();
        assert!(reason.contains("owner left the captured scope"), "{reason}");
        guarded["rejection"]["detail"] = json!(" ");
        for cause in [
            json!({"kind":"invocation","failure":{"kind":"exited","engine":"codex","code":0}}),
            json!({"kind":"proposal","rejection":proposal["cause"]["rejection"]}),
            guarded,
            json!({"kind":"unknown"}),
        ] {
            receipt["cause"] = cause;
            std::fs::write(
                root.join(&destination),
                serde_json::to_vec(&receipt).unwrap(),
            )
            .unwrap();
            assert!(
                held(root, &task, &"b".repeat(64), None)
                    .unwrap()
                    .unwrap()
                    .contains("hold record"),
                "{receipt}"
            );
        }
        let mut retired = proposal["cause"].clone();
        let retired = retired.as_object_mut().unwrap();
        retired.remove("kind");
        for (field, value) in [
            ("schema", json!("native-generation-rejection-v1")),
            ("task_id", json!(task.task_id)),
            ("cache_hash", json!(task.cache_hash)),
            ("input", json!({"kind":"selected"})),
            ("input_revision", json!("b".repeat(64))),
            ("request_revision", json!("c".repeat(64))),
        ] {
            retired.insert(field.into(), value);
        }
        std::fs::write(
            root.join(&destination),
            serde_json::to_vec(&retired).unwrap(),
        )
        .unwrap();
        assert!(
            held(root, &task, &"b".repeat(64), None)
                .unwrap()
                .unwrap()
                .contains("hold record"),
            "the retired proposal-only layout is no receipt: it holds its task until removed"
        );
    }

    #[test]
    fn a_bounded_receipt_holds_only_the_completion_its_request_read() {
        let (directory, task, destination, _) = fixture();
        let root = directory.path();
        let write = |input: Value| {
            let receipt = json!({
                "schema":"native-generation-rejection-v2", "task_id":task.task_id, "cache_hash":task.cache_hash,
                "input":input, "input_revision":"b".repeat(64), "request_revision":"c".repeat(64),
                "cause":{"kind":"invocation","failure":{"kind":"exited","engine":"codex","code":7}},
            });
            std::fs::write(
                root.join(&destination),
                serde_json::to_vec(&receipt).unwrap(),
            )
            .unwrap();
        };
        let input = &"b".repeat(64);
        write(json!({"kind":"work","work_id":"d".repeat(64),"completion":"f".repeat(64)}));
        assert!(
            held(root, &task, input, Some(&"f".repeat(64)))
                .unwrap()
                .is_some()
        );
        assert!(
            held(root, &task, input, Some(&"a".repeat(64)))
                .unwrap()
                .is_none(),
            "a reduction past the held frontier reaches a fresh request"
        );
        assert!(held(root, &task, input, None).unwrap().is_none());
        assert_eq!(pending_holds(root).unwrap().len(), 1);
        write(json!({"kind":"selected"}));
        assert!(held(root, &task, input, None).unwrap().is_some());
        assert!(
            held(root, &task, input, Some(&"f".repeat(64)))
                .unwrap()
                .is_none(),
            "a selected request's hold leaves the bounded route's requests"
        );
        write(json!({"kind":"work","work_id":"d".repeat(64)}));
        assert!(
            held(root, &task, input, Some(&"f".repeat(64)))
                .unwrap()
                .unwrap()
                .contains("hold record"),
            "a bounded receipt names the completion its request read"
        );
        write(json!({"kind":"work","work_id":"d".repeat(64),"completion":"unknown"}));
        assert!(
            held(root, &task, input, Some(&"f".repeat(64)))
                .unwrap()
                .unwrap()
                .contains("hold record")
        );
    }

    #[test]
    fn an_observation_supersedes_only_the_receipt_of_its_own_work() {
        let (directory, task, destination, _) = fixture();
        let root = directory.path();
        let receipt = json!({
            "schema":"native-generation-rejection-v2", "task_id":task.task_id, "cache_hash":task.cache_hash,
            "input":{"kind":"work","work_id":"d".repeat(64),"completion":"f".repeat(64)},
            "input_revision":"b".repeat(64), "request_revision":"c".repeat(64),
            "cause":{"kind":"invocation","failure":{"kind":"exited","engine":"codex","code":7}},
        });
        std::fs::write(
            root.join(&destination),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        let session = lk_vault::MutationSession::acquire(root).unwrap();
        let mut other = lk_vault::MutationPlan::default();
        plan_supersede(
            root,
            &task.task_id,
            &task.cache_hash,
            &"e".repeat(64),
            &mut other,
        )
        .unwrap();
        session.apply(other).unwrap();
        assert!(root.join(&destination).exists());
        let mut own = lk_vault::MutationPlan::default();
        plan_supersede(
            root,
            &task.task_id,
            &task.cache_hash,
            &"d".repeat(64),
            &mut own,
        )
        .unwrap();
        session.apply(own).unwrap();
        assert!(!root.join(&destination).exists());
        assert!(pending_holds(root).unwrap().is_empty());
    }

    #[test]
    fn invalid_or_ambiguous_receipts_never_become_an_unheld_input() {
        let (directory, task, destination, receipt) = fixture();
        let root = directory.path();
        for (field, value) in [
            ("/schema", json!("unknown")),
            ("/input_revision", json!("unknown")),
            ("/task_id", json!("another-task")),
            ("/cause/rejection", json!({"reason":"unknown"})),
            ("/cause/reply", Value::Null),
            ("/cause/reply_bytes", json!(0)),
            ("/cause/reply_revision", json!("f".repeat(64))),
        ] {
            let mut invalid = receipt.clone();
            *invalid.pointer_mut(field).unwrap() = value;
            std::fs::write(
                root.join(&destination),
                serde_json::to_vec(&invalid).unwrap(),
            )
            .unwrap();
            assert!(
                held(root, &task, &"b".repeat(64), None)
                    .unwrap()
                    .unwrap()
                    .contains("hold record"),
                "a damaged receipt holds its task: {field}"
            );
        }
        let raw = serde_json::to_string(&receipt).unwrap().replacen(
            "\"concepts\":[]",
            "\"concepts\":[],\"concepts\":[]",
            1,
        );
        std::fs::write(root.join(&destination), raw).unwrap();
        assert!(
            held(root, &task, &"b".repeat(64), None)
                .unwrap()
                .unwrap()
                .contains("hold record")
        );
        std::fs::write(root.join(&destination), " ".repeat(MAX_BYTES + 1)).unwrap();
        assert!(
            held(root, &task, &"b".repeat(64), None)
                .unwrap()
                .unwrap()
                .contains("hold record")
        );
    }

    #[test]
    fn a_reply_with_a_long_decimal_reads_back_under_the_digest_it_was_stored_with() {
        let (_directory, task, destination, _) = fixture();
        let reply: Value = serde_json::from_str(
            r#"{"status":"complete","value":1.00000000000000070,"reason":null}"#,
        )
        .unwrap();
        let receipt = Receipt {
            schema: Schema::V2,
            task_id: task.task_id.clone(),
            cache_hash: task.cache_hash.clone(),
            input_revision: "b".repeat(64),
            input: Input::Selected,
            request_revision: "c".repeat(64),
            cause: Cause::proposal(
                reply,
                ProposalRejection::invalid_reply("value is no result"),
            )
            .unwrap(),
        };
        parse(&serde_json::to_string(&receipt).unwrap(), &destination).unwrap();
    }

    #[test]
    fn a_null_reply_reads_back_as_written_and_an_oversized_reply_is_never_retained() {
        let (directory, task, destination, _) = fixture();
        let root = directory.path();
        let oversized = Value::String("x".repeat(MAX_REPLY_BYTES));
        for reply in [Value::Null, oversized.clone()] {
            let mut receipt = Receipt {
                schema: Schema::V2,
                task_id: task.task_id.clone(),
                cache_hash: task.cache_hash.clone(),
                input_revision: "b".repeat(64),
                input: Input::Selected,
                request_revision: "c".repeat(64),
                cause: Cause::proposal(
                    reply,
                    ProposalRejection::invalid_reply("missing native result field: status"),
                )
                .unwrap(),
            };
            if let Cause::Proposal { judged, .. } = &mut receipt.cause {
                *judged = Some(Judged::first());
            }
            let raw = serde_json::to_string(&receipt).unwrap();
            parse(&raw, &destination).unwrap();
            std::fs::write(root.join(&destination), &raw).unwrap();
            let reason = held(root, &task, &"b".repeat(64), None).unwrap().unwrap();
            assert!(reason.contains("breaks its result contract"), "{reason}");
        }
        let mut receipt: Value =
            serde_json::from_slice(&std::fs::read(root.join(&destination)).unwrap()).unwrap();
        receipt["cause"]["reply"] = oversized;
        std::fs::write(
            root.join(&destination),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        assert!(
            held(root, &task, &"b".repeat(64), None)
                .unwrap()
                .unwrap()
                .contains("hold record")
        );
    }
}
