//! `lore status` — the one command that answers "is anything wrong, and what do I run".
//!
//! One row per subsystem, each verdict computed by the code its owning command exits on, each
//! naming that command. It reports and does not gate: the owning command's exit code is the
//! verdict a caller acts on, so a summary that also failed the shell would be one more gate
//! rather than a front door.

use std::fmt::Write as _;

use serde::Serialize;

use super::{find_config, load_config};

/// What the rows that read the whole vault or a whole store report. None of them writes, so they
/// are read at once, over one scan whose page texts they share.
struct Surveys {
    extracts: miette::Result<Vec<super::extract::ProjectState>>,
    #[cfg(unix)]
    outages: miette::Result<Vec<super::work::host::Outage>>,
    pages: super::doctor::AuditReport,
    graph: miette::Result<lk_graph::output::LintReport>,
    reviews: Result<Vec<lk_vault::ReviewReport>, lk_vault::VaultError>,
    /// Receipt coverage of the subject kinds automatic audits plan. It is a ratio, not a
    /// verdict: the row marks only state `lore wiki audit-plan` would refuse to read.
    coverage: Result<lk_graph::audit::AuditCoverage, lk_graph::GraphError>,
}

impl Surveys {
    fn read(
        config: &lk_core::config::Config,
        root: &std::path::Path,
        today: jiff::civil::Date,
    ) -> Self {
        fn join<T>(survey: std::thread::ScopedJoinHandle<'_, T>) -> T {
            survey
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        }
        let read = lk_vault::ReadControl::default().with_page_reuse(root);
        let pages =
            lk_graph::scan::scan_vault_controlled(root, config.graph.scope.follow_links, &read);
        std::thread::scope(|scope| {
            let coverage = scope.spawn(|| {
                pages.and_then(|pages| {
                    lk_graph::audit::coverage(
                        root,
                        &config.vault.dirs,
                        lk_graph::audit::AuditCorpus::from(&config.graph.audit),
                        &pages,
                        &read,
                    )
                })
            });
            let extracts = scope.spawn(|| super::extract::survey(root, today));
            #[cfg(unix)]
            let outages = scope.spawn(|| super::work::host::outages(root));
            let pages = scope.spawn(|| {
                super::doctor::audit(
                    &super::doctor::managed_roots(root, &config.vault.dirs),
                    root,
                    &super::queue::work_in_flight(root).keys,
                    &read,
                )
            });
            let graph = scope.spawn(|| super::graph::lint_controlled(config, root, &read));
            let reviews =
                scope.spawn(|| lk_vault::list_reviews_controlled(root, &config.vault.dirs, &read));
            Self {
                extracts: join(extracts),
                #[cfg(unix)]
                outages: join(outages),
                pages: join(pages),
                graph: join(graph),
                reviews: join(reviews),
                coverage: join(coverage),
            }
        })
    }
}

#[derive(Serialize)]
struct Subsystem {
    name: &'static str,
    ok: bool,
    state: String,
    next: &'static str,
}

pub async fn run(opts: &super::GlobalOptions, json: bool) -> miette::Result<()> {
    let config = load_config(&find_config(opts)?)?;
    let vault_root = config.vault.root_path();
    let now = jiff::Timestamp::now();
    let mut subsystems = Vec::new();

    let installation = lk_dist::Installation::detect().map_err(|e| miette::miette!("{e}"))?;
    let schema = super::installation::schema_state(&config);
    let install = lk_dist::InstallationReport::build(&installation, schema);
    subsystems.push(Subsystem {
        name: "install",
        ok: install.stale() == 0,
        state: match install.stale() {
            0 => "current".to_string(),
            1 => "1 deployed copy differs".to_string(),
            n => format!("{n} deployed copies differ"),
        },
        next: install.repair(),
    });

    // Every row below reads the vault, and over an absent one each would call an empty plane
    // healthy or unreadable.
    if !super::vault_exists(&vault_root) {
        subsystems.push(Subsystem {
            name: "vault",
            ok: false,
            state: "not at this path".into(),
            next: "vault.root in config.yaml if it moved, or lore schema for a new vault",
        });
        return report(json, &vault_root, &subsystems, serde_json::Map::new());
    }

    let today = now.to_zoned_datetime(config.vault.timezone()).date();
    let surveys = Surveys::read(&config, &vault_root, today);

    // `lore agenda` is a view that always succeeds, so this row's mark is the board's own
    // judgment that a person has something to do: a page a write cannot land on, or tasks no
    // rule can reach.
    if let Some(board) = super::task::IntentPlane::survey(opts) {
        subsystems.push(Subsystem {
            name: "board",
            ok: board.ok,
            state: board.state,
            next: "lore agenda",
        });
    }

    let freshness = super::health::freshness(&config, &vault_root, now).await?;
    let mut currency = format!("{} fresh", freshness.fresh());
    for (count, state) in [
        (freshness.stale(), "stale"),
        (freshness.never(), "never ingested"),
        (freshness.refused(), "refused"),
        (freshness.failed(), "failed last time"),
    ] {
        if count > 0 {
            let _ = write!(currency, " · {count} {state}");
        }
    }
    subsystems.push(Subsystem {
        name: "sources",
        ok: freshness.ok(),
        state: currency,
        next: "lore health",
    });

    // The deterministic half of extraction currency: whether the repository moved under the
    // paths each manifest declared. Judging the extracted knowledge needs `/lore-extract audit`.
    let extracts = surveys.extracts?;
    if !extracts.is_empty() {
        let tally = super::extract::tally(&extracts);
        subsystems.push(Subsystem {
            name: "extract",
            ok: tally.behind == 0,
            state: super::extract::coverage(&tally),
            next: "lore extract status",
        });
    }

    let queue = super::queue::check::inspect(&vault_root)?;
    let (state, next) = queue_row(&queue);
    subsystems.push(Subsystem {
        name: "queue",
        ok: queue.is_settled(),
        state,
        next,
    });

    #[cfg(unix)]
    let automation = config.execution.automation.as_ref().map(|policy| {
        let (row, snapshot) = automation_row(&vault_root, policy);
        subsystems.push(row);
        snapshot
    });
    #[cfg(not(unix))]
    let automation = config.execution.automation.as_ref().map(|_| {
        subsystems.push(Subsystem {
            name: "automation",
            ok: false,
            state: "native jobs require Unix".into(),
            next: "lore schedule --help",
        });
        serde_json::json!({"state":"unsupported"})
    });

    #[cfg(unix)]
    let hosts = {
        let outages = surveys.outages;
        match &outages {
            Ok(outages) if outages.is_empty() => {}
            Ok(outages) => subsystems.push(Subsystem {
                name: "hosts",
                ok: false,
                state: outages
                    .iter()
                    .map(|outage| outage.summary(&config.vault.timezone()))
                    .collect::<Vec<_>>()
                    .join("; "),
                next: "check that profile's login and model, then lore run process",
            }),
            Err(error) => subsystems.push(Subsystem {
                name: "hosts",
                ok: false,
                state: format!("unreadable: {error}"),
                next: "lore run process",
            }),
        }
        outages.ok()
    };

    let audit = surveys.pages;
    let mut pages = match (audit.defects(), audit.errors()) {
        (0, 0) => format!("{} clean", audit.scanned),
        (n, _) => format!("{n} defect(s) in {} pages", audit.scanned),
    };
    if audit.errors() > 0 {
        let _ = write!(pages, " · {} check error(s)", audit.errors());
    }
    if audit.credentials() > 0 {
        let _ = write!(pages, " · {} credential form(s)", audit.credentials());
    }
    subsystems.push(Subsystem {
        name: "pages",
        ok: audit.defects() == 0 && audit.errors() == 0,
        state: pages,
        next: "lore doctor",
    });

    // `lore graph` resolves its own root and scope, so the row reuses that resolution and
    // stays the verdict `lore graph lint` exits on.
    let (ok, state) = match surveys.graph {
        Ok(report) if !report.errors.is_empty() => {
            (false, format!("incomplete: {}", report.errors.join("; ")))
        }
        Ok(report) => match report.violations.count() {
            0 => (
                true,
                format!("sound · {} pages, {} links", report.pages, report.links),
            ),
            n => (false, format!("{n} violation(s)")),
        },
        Err(e) => (false, format!("unreadable: {e}")),
    };
    subsystems.push(Subsystem {
        name: "graph",
        ok,
        state,
        next: "lore graph lint",
    });

    match surveys.reviews {
        Ok(reports) if reports.is_empty() => {}
        Ok(reports) => {
            let health = lk_vault::ReviewHealth::from_reports(&reports);
            subsystems.push(Subsystem {
                name: "reviews",
                ok: !health.requires_attention(),
                state: review_state(&health),
                next: "lore wiki reviews --check",
            });
        }
        Err(e) => subsystems.push(Subsystem {
            name: "reviews",
            ok: false,
            state: format!("unreadable: {e}"),
            next: "lore wiki reviews --check",
        }),
    }

    let coverage = surveys.coverage;
    match &coverage {
        Ok(coverage)
            if coverage.total
                + coverage.below_min_sources.total
                + coverage.held
                + coverage.excluded_by_kind.values().sum::<usize>()
                == 0 => {}
        Ok(coverage) => subsystems.push(Subsystem {
            name: "audit",
            ok: true,
            state: audit_state(coverage),
            next: "lore wiki audit-plan",
        }),
        Err(error) => subsystems.push(Subsystem {
            name: "audit",
            ok: false,
            state: format!("unreadable: {error}"),
            next: "lore wiki audit-plan",
        }),
    }

    let mut detail = serde_json::Map::new();
    if let Some(automation) = automation {
        detail.insert("automation".into(), automation);
    }
    #[cfg(unix)]
    if let Some(hosts) = &hosts {
        detail.insert(
            "host_outages".into(),
            serde_json::to_value(hosts).map_err(|e| miette::miette!("{e}"))?,
        );
    }
    if let Ok(coverage) = &coverage {
        detail.insert(
            "audit".into(),
            serde_json::to_value(coverage).map_err(|e| miette::miette!("{e}"))?,
        );
    }
    report(json, &vault_root, &subsystems, detail)
}

/// Prints the rows, with `detail` beside them in the JSON form.
fn report(
    json: bool,
    vault_root: &std::path::Path,
    subsystems: &[Subsystem],
    detail: serde_json::Map<String, serde_json::Value>,
) -> miette::Result<()> {
    if json {
        let mut data = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "vault": vault_root.display().to_string(),
            "subsystems": subsystems,
        });
        data.as_object_mut()
            .expect("an object literal")
            .extend(detail);
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({"ok": true, "data": data}))
                .map_err(|e| miette::miette!("{e}"))?
        );
        return Ok(());
    }
    eprintln!(
        "lore {}  {}",
        env!("CARGO_PKG_VERSION"),
        vault_root.display()
    );
    let name_width = subsystems
        .iter()
        .map(|subsystem| unicode_width::UnicodeWidthStr::width(subsystem.name))
        .max()
        .unwrap_or_default();
    for subsystem in subsystems {
        eprintln!("{}", line(subsystem, name_width));
    }
    Ok(())
}

#[cfg(unix)]
fn automation_row(
    root: &std::path::Path,
    policy: &lk_core::execution::AutomationConfig,
) -> (Subsystem, serde_json::Value) {
    use lk_core::execution::ExecutionOperation;
    match super::run::automation::status(root, policy) {
        Ok(status) => {
            let mut state = match status.max_calls_per_day {
                Some(limit) => format!(
                    "{}/{} reservations · UTC {}",
                    status.reserved_calls, limit, status.utc_date
                ),
                None => format!(
                    "{} reservations · daily limit unlimited · UTC {}",
                    status.reserved_calls, status.utc_date
                ),
            };
            if !status.paused.is_empty() {
                let operations = status
                    .paused
                    .iter()
                    .map(|(operation, pause)| {
                        let operation = match operation {
                            ExecutionOperation::Daily => "daily",
                            ExecutionOperation::Process => "process",
                            ExecutionOperation::Knowledge => "knowledge",
                        };
                        format!("{operation} at {}", pause.cause.stage)
                    })
                    .collect::<Vec<_>>();
                let _ = write!(state, " · paused: {}", operations.join(", "));
            } else if status.remaining_calls == Some(0) {
                state.push_str(" · day limit reached");
            }
            (
                Subsystem {
                    name: "automation",
                    ok: status.paused.is_empty(),
                    state,
                    next: if status.paused.is_empty() {
                        "lore schedule"
                    } else {
                        "/lore-process"
                    },
                },
                serde_json::json!({"state":"available","usage":status}),
            )
        }
        Err(error) => {
            let reason = error.to_string();
            (
                Subsystem {
                    name: "automation",
                    ok: false,
                    state: format!("unavailable: {reason}"),
                    next: "inspect .lorekeeper/automation-usage.json",
                },
                serde_json::json!({"state":"unavailable","usage":null,"reason":reason}),
            )
        }
    }
}

fn audit_state(coverage: &lk_graph::audit::AuditCoverage) -> String {
    let mut state = format!("{}/{} current", coverage.reviewed_current, coverage.total);
    if coverage.changed > 0 {
        let _ = write!(state, " · {} changed", coverage.changed);
    }
    if coverage.below_min_sources.total > 0 {
        let _ = write!(
            state,
            " · {} under {} sources",
            coverage.below_min_sources.total, coverage.min_sources
        );
    }
    if coverage.held > 0 {
        let _ = write!(state, " · {} held", coverage.held);
    }
    let excluded = coverage.excluded_by_kind.values().sum::<usize>();
    if excluded > 0 {
        let _ = write!(state, " · {excluded} excluded");
    }
    state
}

/// The verdict `lore queue check` exits on. An interrupted publication, a staged result or an
/// unreadable task is unsettled without being work a drain picks up, so those states route to
/// `queue check`; only waiting work routes to the drain.
fn queue_row(queue: &super::queue::check::QueueSettlement) -> (String, &'static str) {
    let mut parts = Vec::new();
    if queue.current > 0 {
        parts.push(format!(
            "{} task(s) waiting for an LLM session",
            queue.current
        ));
    }
    if queue.unreadable > 0 {
        parts.push(format!("{} unreadable", queue.unreadable));
    }
    if queue.invalid_request > 0 {
        parts.push(format!("{} invalid request(s)", queue.invalid_request));
    }
    if queue.invalid_target > 0 {
        parts.push(format!("{} invalid target(s)", queue.invalid_target));
    }
    if queue.unparseable_lines > 0 {
        parts.push(format!("{} unparseable line(s)", queue.unparseable_lines));
    }
    if !queue.staged_results.is_empty() {
        parts.push(format!("{} staged result(s)", queue.staged_results.len()));
    }
    if queue.pending_mutation {
        parts.push("interrupted publication".to_string());
    }
    if parts.is_empty() {
        return ("drained".to_string(), "/lore-process");
    }
    let only_waiting = queue.unreadable == 0
        && queue.invalid_request == 0
        && queue.invalid_target == 0
        && queue.unparseable_lines == 0
        && queue.staged_results.is_empty()
        && !queue.pending_mutation;
    let next = if only_waiting {
        "/lore-process"
    } else {
        "lore queue check"
    };
    (parts.join(" · "), next)
}

fn review_state(health: &lk_vault::ReviewHealth) -> String {
    [
        (health.needs_reassessment, "need reassessment"),
        (health.held, "held"),
        (health.invalid, "invalid"),
        (health.open, "open"),
        (health.resolved, "resolved"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, label)| format!("{count} {label}"))
    .collect::<Vec<_>>()
    .join(" · ")
}

/// Gaps are added after padding rather than padded into, so a name or state that fills its
/// column never runs into the next one.
fn line(subsystem: &Subsystem, name_width: usize) -> String {
    let mark = if subsystem.ok { '·' } else { '!' };
    format!(
        "  {mark} {}  {}  {}",
        super::pad(subsystem.name, name_width),
        super::pad(&subsystem.state, 42),
        subsystem.next
    )
}

#[cfg(test)]
mod tests {
    use super::{Subsystem, line, queue_row, review_state};
    use crate::commands::queue::check::QueueSettlement;

    fn settled() -> QueueSettlement {
        QueueSettlement {
            current: 0,
            unreadable: 0,
            invalid_request: 0,
            invalid_target: 0,
            unparseable_lines: 0,
            staged_results: Vec::new(),
            pending_mutation: false,
            held: Vec::new(),
        }
    }

    #[test]
    fn a_settled_queue_is_drained() {
        let queue = settled();
        assert!(queue.is_settled());
        assert_eq!(queue_row(&queue), ("drained".to_string(), "/lore-process"));
    }

    #[test]
    fn waiting_work_alone_names_the_drain() {
        let queue = QueueSettlement {
            current: 3,
            ..settled()
        };
        assert!(!queue.is_settled());
        assert_eq!(
            queue_row(&queue),
            (
                "3 task(s) waiting for an LLM session".to_string(),
                "/lore-process"
            )
        );
    }

    #[test]
    fn every_unsettled_state_is_named_and_routes_to_queue_check() {
        let queue = QueueSettlement {
            current: 1,
            unreadable: 2,
            invalid_request: 5,
            invalid_target: 4,
            unparseable_lines: 3,
            staged_results: vec!["result.json".to_string()],
            pending_mutation: true,
            held: Vec::new(),
        };
        assert_eq!(
            queue_row(&queue),
            (
                "1 task(s) waiting for an LLM session · 2 unreadable · 5 invalid request(s) \
                 · 4 invalid target(s) · 3 unparseable line(s) · 1 staged result(s) · interrupted publication"
                    .to_string(),
                "lore queue check"
            )
        );
    }

    #[test]
    fn reviews_needing_attention_lead_and_empty_states_are_omitted() {
        let health = lk_vault::ReviewHealth {
            open: 2,
            resolved: 5,
            needs_reassessment: 1,
            held: 1,
            invalid: 0,
        };
        assert!(health.requires_attention());
        assert_eq!(
            review_state(&health),
            "1 need reassessment · 1 held · 2 open · 5 resolved"
        );
    }

    #[test]
    fn audit_coverage_names_current_changed_unrequired_held_and_excluded_subjects() {
        use lk_graph::audit::{AuditCounts, AuditCoverage, AuditCoverageScope, AuditSubjectKind};
        let mut coverage = AuditCoverage {
            coverage_scope: AuditCoverageScope::Corpus,
            total: 1257,
            reviewed_current: 87,
            follow_up_current: 5,
            unreviewed: 1109,
            changed: 61,
            counts_by_kind: Default::default(),
            excluded_by_kind: [(AuditSubjectKind::Document, 2318)].into(),
            min_sources: 3,
            below_min_sources: AuditCounts {
                total: 3702,
                ..AuditCounts::default()
            },
            held: 2,
        };
        assert_eq!(
            super::audit_state(&coverage),
            "87/1257 current · 61 changed · 3702 under 3 sources · 2 held · 2318 excluded"
        );
        coverage.changed = 0;
        coverage.excluded_by_kind.clear();
        coverage.below_min_sources = AuditCounts::default();
        coverage.held = 0;
        assert_eq!(super::audit_state(&coverage), "87/1257 current");
    }

    #[test]
    fn the_widest_name_keeps_a_gap_before_its_state() {
        let rows =
            [("install", "current"), ("automation", "494 reservations")].map(|(name, state)| {
                Subsystem {
                    name,
                    ok: true,
                    state: state.into(),
                    next: "lore schedule",
                }
            });
        let lines = rows.each_ref().map(|row| line(row, "automation".len()));
        assert_eq!(lines[0].find("current"), lines[1].find("494"));
        assert!(lines[1].contains("automation  494 reservations"));
    }
}
