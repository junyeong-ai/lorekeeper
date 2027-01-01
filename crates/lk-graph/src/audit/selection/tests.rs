use super::*;

#[test]
fn an_audit_screens_only_its_bounded_roster_of_each_query() {
    let fixture = Fixture::new(crate::audit::AUDIT_CANDIDATES_PER_QUERY + 5);
    let candidate = fixture.candidate();
    let discovery = candidate.discovery.as_ref().unwrap();
    assert_eq!(
        discovery.matches.len(),
        crate::audit::AUDIT_CANDIDATES_PER_QUERY,
        "matches beyond the per-query roster are neither screened nor read"
    );
    assert_eq!(
        discovery.selection.unknown,
        crate::audit::AUDIT_CANDIDATES_PER_QUERY
    );
    assert_eq!(
        candidate.scope.screening.as_ref().unwrap().candidates,
        crate::audit::AUDIT_CANDIDATES_PER_QUERY
    );
}

#[test]
fn a_recipe_stored_without_screening_state_screens_its_bounded_roster() {
    let count = crate::audit::AUDIT_CANDIDATES_PER_QUERY + 2;
    let fixture = Fixture::new(count);
    let recorded = fixture.candidate();
    let (_, receipts) = crate::audit::load(&fixture.root).unwrap();
    let mut stored = serde_json::to_value(&receipts).unwrap();
    stored["discovery"][SUBJECT]
        .as_object_mut()
        .unwrap()
        .remove("selection")
        .unwrap();
    fixture.write(
        crate::audit::STATE,
        &serde_json::to_string(&stored).unwrap(),
    );
    let candidate = fixture.candidate();
    assert_eq!(
        candidate.input_revision, recorded.input_revision,
        "a recipe that decided no candidate is the default screening plan"
    );
    let discovery = candidate.discovery.as_ref().unwrap();
    assert_eq!(
        discovery.matches.len(),
        crate::audit::AUDIT_CANDIDATES_PER_QUERY
    );
    assert_eq!(
        discovery.selection.unknown,
        crate::audit::AUDIT_CANDIDATES_PER_QUERY
    );
    assert!(candidate.related_pages.is_empty());
    assert!(candidate.scope.screening.is_some());
}

#[test]
fn a_new_match_keeps_a_screened_receipt_current_and_waits_for_its_screening() {
    let fixture = Fixture::new(1);
    let packet = fixture.packet(20, false);
    assert!(
        fixture
            .record(output(&packet, ScreeningDecision::Inspect))
            .unwrap()
    );
    let screened = fixture.candidate();
    assert_eq!(
        screened
            .related_pages
            .iter()
            .map(|page| page.path.as_str())
            .collect::<Vec<_>>(),
        ["wiki/documents/candidate-000.md"],
        "a candidate screened for inspection is read in full"
    );
    let corpus = crate::audit::AuditCorpus {
        kinds: &BTreeSet::from([
            crate::audit::AuditSubjectKind::Concept,
            crate::audit::AuditSubjectKind::Document,
        ]),
        min_sources: 0,
    };
    let assessment = |candidate: &AuditCandidate| {
        AuditResults::from(vec![AuditAssessment {
            path: SUBJECT.into(),
            file_revision: candidate.file_revision.clone(),
            input_revision: candidate.input_revision.clone(),
            disposition: AuditDisposition::Reviewed,
            reason: "The subject agrees with its screened context.".into(),
            reviews: vec![],
            review_refs: vec![],
            resolutions: vec![],
        }])
    };
    crate::audit::record(
        &MutationSession::acquire(&fixture.root).unwrap(),
        &fixture.dirs,
        corpus,
        &fixture.pages(),
        assessment(&screened),
        u64::MAX,
    )
    .unwrap();
    fixture.write(
        "wiki/documents/candidate-001.md",
        "---\ntype: document\ntitle: Candidate 1\n---\nScreen protocol 1 has another declared scope.\n",
    );
    let matched = fixture.candidate();
    assert_eq!(matched.currency_revision, screened.currency_revision);
    assert_eq!(matched.reason, crate::audit::AuditReason::Current);
    assert_ne!(matched.input_revision, screened.input_revision);
    assert_eq!(
        matched.discovery.as_ref().unwrap().selection.unknown,
        1,
        "the new match is a candidate to screen the next time the subject is audited"
    );
    let before = std::fs::read(fixture.root.join(crate::audit::STATE)).unwrap();
    assert!(
        crate::audit::record(
            &MutationSession::acquire(&fixture.root).unwrap(),
            &fixture.dirs,
            corpus,
            &fixture.pages(),
            assessment(&screened),
            u64::MAX,
        )
        .is_err(),
        "an assessment of the earlier reads does not record"
    );
    assert_eq!(
        std::fs::read(fixture.root.join(crate::audit::STATE)).unwrap(),
        before
    );
}

#[cfg(unix)]
#[test]
fn an_owner_matched_through_two_spellings_is_one_candidate_of_every_query_it_matched() {
    let fixture = Fixture::new(0);
    // One query matches the owner's own address, the other only its alias's name.
    fixture.write(
        "wiki/documents/owner.md",
        "---\ntype: document\n---\nScreen protocol has a declared scope.\n",
    );
    std::fs::create_dir_all(fixture.root.join("wiki/concepts")).unwrap();
    std::os::unix::fs::symlink(
        "../documents/owner.md",
        fixture.root.join("wiki/concepts/zeta.md"),
    )
    .unwrap();
    let (_, mut receipts) = crate::audit::load(&fixture.root).unwrap();
    let plan = receipts.discovery.get_mut(SUBJECT).unwrap();
    plan.queries.push(DiscoveryQuery {
        query: "zeta".into(),
        phrase: true,
        spacing: false,
    });
    let queries = plan.queries.clone();
    fixture.write(
        crate::audit::STATE,
        &serde_json::to_string(&receipts).unwrap(),
    );

    let candidate = fixture.candidate();
    let discovery = candidate.discovery.as_ref().unwrap();
    assert_eq!(
        discovery
            .matches
            .iter()
            .map(|citation| citation.path.as_str())
            .collect::<Vec<_>>(),
        ["wiki/documents/owner.md"]
    );
    let row = &discovery.selection.rows[0];
    assert_eq!(row.input.path, "wiki/documents/owner.md");
    assert_eq!(
        row.input.queries, queries,
        "the alias's query is the owner's too"
    );

    // The packet's cards agree with the plan, so screening proceeds.
    let packet = fixture.packet(20, false);
    let request = packet.request.as_ref().unwrap();
    assert_eq!(request.candidates.len(), 1);
    assert_eq!(
        request.candidates[0].candidate.path,
        "wiki/documents/owner.md"
    );
    assert!(
        fixture
            .record(output(&packet, ScreeningDecision::Inspect))
            .unwrap()
    );
    assert!(fixture.candidate().discovery.unwrap().selection.is_ready());
}

#[test]
fn an_owner_the_audit_reads_as_a_direct_link_takes_no_context_place() {
    let fixture = Fixture::build(
        crate::audit::AUDIT_CONTEXT_PAGES + 2,
        "---\ntype: document\ntitle: Subject\n---\nAudit the deployment proposal against [the first candidate](candidate-000.md).\n",
    );
    let packet = fixture.packet(20, false);
    assert_eq!(
        packet.progress.unknown,
        crate::audit::AUDIT_CONTEXT_PAGES + 2
    );
    assert!(
        fixture
            .record(output(&packet, ScreeningDecision::Inspect))
            .unwrap()
    );
    let candidate = fixture.candidate();
    assert_eq!(
        candidate
            .linked_pages
            .iter()
            .map(|page| page.path.as_str())
            .collect::<Vec<_>>(),
        ["wiki/documents/candidate-000.md"]
    );
    assert_eq!(
        (candidate.scope.context_pages, candidate.scope.context_cards),
        (crate::audit::AUDIT_CONTEXT_PAGES, 1),
        "the linked owner is read once, and every context place reads another owner"
    );
    assert!(
        candidate
            .context_cards
            .iter()
            .all(|card| card.path != "wiki/documents/candidate-000.md" && !card.title.is_empty())
    );
}

#[test]
fn a_dependency_edited_after_its_candidate_was_derived_is_typed_input_drift() {
    for edited in [SUBJECT, "wiki/documents/candidate-000.md"] {
        let fixture = Fixture::new(2);
        let packet = fixture.packet(20, false);
        assert!(
            fixture
                .record(output(&packet, ScreeningDecision::Inspect))
                .unwrap()
        );
        let candidate = fixture.candidate();
        let raw = std::fs::read_to_string(fixture.root.join(edited)).unwrap();
        fixture.write(edited, &format!("{raw}\nAn authored addition.\n"));
        assert!(
            matches!(
                crate::audit::guard_candidate(&mut MutationPlan::default(), &fixture.root, &candidate),
                Err(GraphError::AuditInputChanged(path)) if path == edited
            ),
            "{edited}"
        );
    }
}

#[test]
fn a_packet_is_answered_by_its_own_record_until_its_subject_changes() {
    let fixture = Fixture::new(3);
    let first = fixture.packet(1, false);
    let request = first.request.as_ref().unwrap();
    let status =
        || recorded_packet_status(&fixture.root, request, &ReadControl::default()).unwrap();
    let edit = |address: &str| {
        let raw = std::fs::read_to_string(fixture.root.join(address)).unwrap();
        fixture.write(address, &(raw + "\nAn authored change.\n"));
    };
    assert!(matches!(status(), PacketStatus::Unrecorded));
    fixture
        .record(output(&first, ScreeningDecision::Defer))
        .unwrap();
    assert!(matches!(status(), PacketStatus::Recorded));
    let next = fixture.packet(20, false);
    assert_eq!(next.request.as_ref().unwrap().candidates.len(), 2);
    fixture
        .record(output(&next, ScreeningDecision::NotSelected))
        .unwrap();
    assert!(fixture.packet(20, false).request.is_none());
    edit(&request.candidates[0].input.path);
    assert!(
        matches!(status(), PacketStatus::Recorded),
        "a later edit of its candidate leaves the packet answered"
    );
    edit(SUBJECT);
    assert!(
        matches!(status(), PacketStatus::Changed),
        "a new subject revision is another purpose"
    );
}

#[test]
fn a_subject_that_no_longer_reads_as_a_page_changes_its_packet() {
    let fixture = Fixture::new(1);
    let packet = fixture.packet(20, false);
    let request = packet.request.as_ref().unwrap();
    let status =
        || recorded_packet_status(&fixture.root, request, &ReadControl::default()).unwrap();
    fixture.write(
        SUBJECT,
        "---\ntype: [document\n---\nAudit the deployment proposal.\n",
    );
    assert!(matches!(status(), PacketStatus::Changed));
    std::fs::remove_file(fixture.root.join(SUBJECT)).unwrap();
    assert!(matches!(status(), PacketStatus::Changed));
    std::fs::create_dir(fixture.root.join(SUBJECT)).unwrap();
    assert!(matches!(status(), PacketStatus::Changed));
}

#[test]
fn a_bookkeeping_edit_of_the_subject_changes_its_unrecorded_packet() {
    let fixture = Fixture::new(2);
    let packet = fixture.packet(20, false);
    let request = packet.request.as_ref().unwrap();
    let raw = std::fs::read_to_string(fixture.root.join(SUBJECT)).unwrap();
    let bookkept = raw.replacen(
        "title: Subject\n",
        "title: Subject\nupdated: 2026-12-05\n",
        1,
    );
    assert_eq!(
        lk_core::concept::source_revision(&lk_vault::parse_page(&bookkept).unwrap()),
        lk_core::concept::source_revision(&lk_vault::parse_page(&raw).unwrap()),
        "the edit leaves the packet's purpose unchanged"
    );
    fixture.write(SUBJECT, &bookkept);
    assert!(matches!(
        recorded_packet_status(&fixture.root, request, &ReadControl::default()).unwrap(),
        PacketStatus::Changed
    ));
    assert!(
        fixture
            .record(output(&packet, ScreeningDecision::Inspect))
            .is_err()
    );
}

#[test]
fn an_edited_removed_or_unreadable_candidate_changes_its_unrecorded_packet() {
    for change in ["edited", "removed", "unreadable"] {
        let fixture = Fixture::new(2);
        let packet = fixture.packet(20, false);
        let request = packet.request.as_ref().unwrap();
        let status = || recorded_packet_status(&fixture.root, request, &ReadControl::default());
        assert!(matches!(status().unwrap(), PacketStatus::Unrecorded));
        let path = fixture.root.join(&request.candidates[0].candidate.owner);
        match change {
            "edited" => {
                let raw = std::fs::read_to_string(&path).unwrap();
                std::fs::write(&path, raw + "\nAn authored change.\n").unwrap();
            }
            "removed" => std::fs::remove_file(&path).unwrap(),
            _ => std::fs::write(&path, [0xff]).unwrap(),
        }
        assert!(
            matches!(status().unwrap(), PacketStatus::Changed),
            "{change}"
        );
        assert!(
            fixture
                .record(output(&packet, ScreeningDecision::Inspect))
                .is_err()
        );
    }
}

#[test]
fn a_row_another_packet_decided_settles_the_packet_that_assigned_it() {
    let fixture = Fixture::new(2);
    let wide = fixture.packet(20, false).request.unwrap();
    let narrow = fixture.packet(1, false);
    assert_eq!(wide.candidates.len(), 2);
    assert_eq!(narrow.request.as_ref().unwrap().candidates.len(), 1);
    let status =
        || recorded_packet_status(&fixture.root, &wide, &lk_vault::ReadControl::default()).unwrap();
    assert!(matches!(status(), PacketStatus::Unrecorded));
    fixture
        .record(output(&narrow, ScreeningDecision::Inspect))
        .unwrap();
    assert!(matches!(status(), PacketStatus::Changed));
}

#[test]
fn packet_guard_pins_the_validated_subject_and_candidate_bytes() {
    for subject in [true, false] {
        let fixture = Fixture::new(2);
        let packet = fixture.packet(1, false);
        let request = packet.request.as_ref().unwrap();
        let mut mutation = MutationPlan::default();
        assert!(matches!(
            guard_packet(
                &fixture.root,
                &fixture.dirs,
                &fixture.candidate(),
                request,
                &mut mutation,
                &ReadControl::default()
            )
            .unwrap(),
            PacketStatus::Unrecorded
        ));
        mutation.create(".lorekeeper/guard-proof.json", "must remain absent".into());
        let path = if subject {
            SUBJECT
        } else {
            &request.candidates[0].candidate.path
        };
        let before = std::fs::read_to_string(fixture.root.join(path)).unwrap();
        fixture.write(path, &(before + "\nA changed authored scope.\n"));
        let session = MutationSession::acquire(&fixture.root).unwrap();
        assert!(session.apply(mutation).is_err());
        assert!(!fixture.root.join(".lorekeeper/guard-proof.json").exists());
    }
}

#[test]
fn scope_capacity_counts_the_complete_roster_without_discarding_paid_decisions() {
    let fixture = Fixture::new(5);
    let mut limits = fixture.limits();
    limits.max_candidates = 2;
    limits.max_batches = Some(2);
    let preview = || {
        candidates(
            &fixture.root,
            &fixture.dirs,
            &fixture.pages(),
            SUBJECT,
            limits,
            false,
            &ReadControl::default(),
        )
        .unwrap()
    };
    let first = preview();
    assert_eq!(first.scope_batches, Some(3));
    assert_eq!(first.admission.as_ref().unwrap().required_batches, 3);
    fixture
        .record(output(&first, ScreeningDecision::NotSelected))
        .unwrap();
    let partial = preview();
    assert_eq!(partial.progress.not_selected, 2);
    assert_eq!(partial.scope_batches, Some(3));
    assert!(partial.admission.is_some());
    while fixture.packet(20, false).request.is_some() {
        fixture
            .record(output(
                &fixture.packet(20, false),
                ScreeningDecision::NotSelected,
            ))
            .unwrap();
    }
    let complete = preview();
    assert!(complete.progress.is_ready());
    assert!(complete.request.is_none());
    assert!(complete.admission.is_none());
}

fn retained_generations() -> (Fixture, StateReference, StateReference, StateReference) {
    let fixture = Fixture::new(1);
    fixture
        .record(output(
            &fixture.packet(20, false),
            ScreeningDecision::NotSelected,
        ))
        .unwrap();
    let first = state_reference(&fixture.candidate()).unwrap().unwrap();
    fixture.write(
        "wiki/documents/added.md",
        "---\ntype: document\ntitle: Added\n---\nScreen protocol has another scoped claim.\n",
    );
    fixture
        .record(output(
            &fixture.packet(20, false),
            ScreeningDecision::NotSelected,
        ))
        .unwrap();
    let second = state_reference(&fixture.candidate()).unwrap().unwrap();
    let path = "wiki/documents/candidate-000.md";
    let raw = std::fs::read_to_string(fixture.root.join(path)).unwrap();
    fixture.write(path, &(raw + "\nAn authored scope change.\n"));
    fixture
        .record(output(
            &fixture.packet(20, false),
            ScreeningDecision::NotSelected,
        ))
        .unwrap();
    let current = state_reference(&fixture.candidate()).unwrap().unwrap();
    (fixture, first, second, current)
}

#[test]
fn selection_retention_keeps_current_assessed_and_work_references() {
    let (fixture, first, second, current) = retained_generations();
    let cutoff = jiff::Timestamp::now().as_second() + 3600;
    let (_, mut receipts) = crate::audit::load(&fixture.root).unwrap();
    receipts
        .selection_assessments
        .insert(SUBJECT.into(), second.clone());
    fixture.write(
        crate::audit::STATE,
        &serde_json::to_string(&receipts).unwrap(),
    );
    let session = MutationSession::acquire(&fixture.root).unwrap();
    let protected = BTreeSet::from([first.clone()]);
    let report = prune(
        &fixture.root,
        Some(&session),
        &protected,
        MutationPlan::default(),
        cutoff,
    )
    .unwrap();
    assert_eq!((report.states, report.packets), (0, 0));
    assert!(fixture.root.join(first.path().unwrap()).exists());
    drop(session);
    let before = fixture.snapshot();
    let dry = prune(
        &fixture.root,
        None,
        &BTreeSet::new(),
        MutationPlan::default(),
        cutoff,
    )
    .unwrap();
    assert_eq!((dry.states, dry.packets), (1, 0));
    assert_eq!(fixture.snapshot(), before);
    let session = MutationSession::acquire(&fixture.root).unwrap();
    let report = prune(
        &fixture.root,
        Some(&session),
        &BTreeSet::new(),
        MutationPlan::default(),
        cutoff,
    )
    .unwrap();
    assert_eq!((report.states, report.packets), (1, 0));
    assert!(!fixture.root.join(first.path().unwrap()).exists());
    assert!(fixture.root.join(second.path().unwrap()).exists());
    let (_, mut receipts) = crate::audit::load(&fixture.root).unwrap();
    receipts.selection_assessments.clear();
    fixture.write(
        crate::audit::STATE,
        &serde_json::to_string(&receipts).unwrap(),
    );
    let report = prune(
        &fixture.root,
        Some(&session),
        &BTreeSet::new(),
        MutationPlan::default(),
        cutoff,
    )
    .unwrap();
    assert_eq!((report.states, report.packets), (1, 1));
    assert!(fixture.root.join(current.path().unwrap()).exists());
    let (_, mut receipts) = crate::audit::load(&fixture.root).unwrap();
    receipts.discovery.clear();
    fixture.write(
        crate::audit::STATE,
        &serde_json::to_string(&receipts).unwrap(),
    );
    let young = prune(
        &fixture.root,
        Some(&session),
        &BTreeSet::new(),
        MutationPlan::default(),
        jiff::Timestamp::now().as_second() - 3600,
    )
    .unwrap();
    assert_eq!((young.states, young.packets), (0, 0));
    let report = prune(
        &fixture.root,
        Some(&session),
        &BTreeSet::new(),
        MutationPlan::default(),
        cutoff,
    )
    .unwrap();
    assert_eq!((report.states, report.packets), (1, 2));
    assert!(!fixture.root.join(DIRECTORY).exists());
}

#[test]
fn unknown_or_missing_selection_references_refuse_before_retention_deletes() {
    for defect in [
        "missing-reference",
        "unknown-artifact",
        "changed-artifact",
        "pending-journal",
    ] {
        let (fixture, first, _, _) = retained_generations();
        let mut references = BTreeSet::new();
        match defect {
            "missing-reference" => {
                references.insert(StateReference {
                    subject: SUBJECT.into(),
                    revision: "0".repeat(64),
                });
            }
            "unknown-artifact" => {
                fixture.write(&format!("{DIRECTORY}/unknown.txt"), "Unknown owner.")
            }
            "changed-artifact" => fixture.write(first.path().unwrap().to_str().unwrap(), "{}"),
            "pending-journal" => fixture.write(".lorekeeper/mutation/pending.json", "{}"),
            _ => unreachable!(),
        }
        let before = fixture.snapshot();
        assert!(
            prune(
                &fixture.root,
                None,
                &references,
                MutationPlan::default(),
                jiff::Timestamp::now().as_second() + 3600
            )
            .is_err(),
            "{defect}"
        );
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn retained_work_manifest_and_audit_root_guards_precede_retention_replay() {
    for changed in ["work", "audit"] {
        let (fixture, _, _, _) = retained_generations();
        fixture.write("work-reference.json", "Original retained manifest.");
        let mut guards = MutationPlan::default();
        guards.require(
            "work-reference.json",
            "Original retained manifest.".into(),
            lk_vault::Pin::Editable,
        );
        let planned = super::retention::plan_prune(
            &fixture.root,
            &BTreeSet::new(),
            guards,
            jiff::Timestamp::now().as_second() + 3600,
        )
        .unwrap();
        match changed {
            "work" => fixture.write("work-reference.json", "Externally changed manifest."),
            "audit" => {
                let (_, mut receipts) = crate::audit::load(&fixture.root).unwrap();
                receipts.discovery.clear();
                fixture.write(
                    crate::audit::STATE,
                    &serde_json::to_string(&receipts).unwrap(),
                );
            }
            _ => unreachable!(),
        }
        let artifacts = fixture
            .snapshot()
            .into_iter()
            .filter(|(path, _)| path.starts_with(DIRECTORY))
            .collect::<BTreeMap<_, _>>();
        let journal = serde_json::json!({"version":1,"plan":planned.mutation}).to_string();
        fixture.write(".lorekeeper/mutation/pending.json", &journal);
        assert!(
            MutationSession::acquire(&fixture.root).is_err(),
            "{changed}"
        );
        for (path, raw) in artifacts {
            assert_eq!(std::fs::read(fixture.root.join(path)).unwrap(), raw);
        }
    }
}

use crate::audit::{AuditAssessment, AuditDisposition, AuditResults, DiscoveryPlan, Receipts};

const SUBJECT: &str = "wiki/documents/subject.md";

struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    dirs: lk_core::config::VaultDirs,
}
impl Fixture {
    fn new(count: usize) -> Self {
        Self::build(
            count,
            "---\ntype: document\ntitle: Subject\n---\nAudit the deployment proposal.\n",
        )
    }
    /// `count` screenable candidates and a subject of `subject` bytes whose discovery is current.
    fn build(count: usize, subject: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let fixture = Self {
            _directory: directory,
            root,
            dirs: Default::default(),
        };
        fixture.write(SUBJECT, subject);
        for index in 0..count {
            fixture.write(&format!("wiki/documents/candidate-{index:03}.md"),
                &format!("---\ntype: document\ntitle: Candidate {index}\n---\nScreen protocol {index} has a declared scope.\n"));
        }
        let raw = std::fs::read_to_string(fixture.root.join(SUBJECT)).unwrap();
        let mut receipts = Receipts::default();
        receipts.discovery.insert(
            SUBJECT.into(),
            DiscoveryPlan {
                subject_revision: lk_core::concept::source_revision(
                    &lk_vault::parse_page(&raw).unwrap(),
                ),
                queries: vec![DiscoveryQuery {
                    query: "screen protocol".into(),
                    phrase: false,
                    spacing: false,
                }],
                selection: SelectionPlan::default(),
            },
        );
        fixture.write(
            crate::audit::STATE,
            &serde_json::to_string(&receipts).unwrap(),
        );
        fixture
    }
    fn write(&self, path: &str, raw: &str) {
        let full = self.root.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, raw).unwrap();
    }
    fn pages(&self) -> std::sync::Arc<crate::scan::VaultPages> {
        crate::scan::scan_vault(&self.root, true).unwrap()
    }
    fn limits(&self) -> ScreeningLimits {
        ScreeningLimits {
            max_input_bytes: 65536,
            max_result_bytes: 32768,
            max_candidates: 20,
            max_batches: None,
        }
    }
    fn packet(&self, limit: usize, reassess: bool) -> CandidatePacket {
        let mut limits = self.limits();
        limits.max_candidates = limit;
        candidates(
            &self.root,
            &self.dirs,
            &self.pages(),
            SUBJECT,
            limits,
            reassess,
            &ReadControl::default(),
        )
        .unwrap()
    }
    fn candidate(&self) -> AuditCandidate {
        crate::audit::load_selected_inputs(&self.root, &self.dirs, &self.pages(), &[SUBJECT.into()])
            .unwrap()
            .remove(0)
    }
    fn record(&self, output: ScreeningOutput) -> Result<bool, GraphError> {
        record(
            &MutationSession::acquire(&self.root).unwrap(),
            &self.dirs,
            &self.pages(),
            output,
            self.limits(),
            &ReadControl::default(),
        )
    }
    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        walkdir::WalkDir::new(&self.root)
            .into_iter()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| {
                (
                    entry.path().strip_prefix(&self.root).unwrap().into(),
                    std::fs::read(entry.path()).unwrap(),
                )
            })
            .collect()
    }
}
fn output(packet: &CandidatePacket, decision: ScreeningDecision) -> ScreeningOutput {
    let request = packet.request.as_ref().expect("unrecorded packet");
    ScreeningOutput::Record {
        path: request.subject.clone(),
        purpose_revision: request.purpose_revision.clone(),
        packet_revision: packet.request_revision.clone().unwrap(),
        reassess: request.reassess,
        decisions: request
            .candidates
            .iter()
            .map(|card| CandidateDecision {
                candidate_key: card.candidate_key.clone(),
                decision,
                reason: "The assigned card has an independently assessed scope.".into(),
            })
            .collect(),
    }
}

#[test]
fn candidate_decisions_resume_without_repeating_unchanged_inputs() {
    let fixture = Fixture::new(6);
    let before = fixture.snapshot();
    let first = fixture.packet(2, false);
    assert_eq!(
        fixture.snapshot(),
        before,
        "read-only candidate inspection writes no sidecars"
    );
    assert_eq!(first.progress.unknown, 6);
    let decision = output(&first, ScreeningDecision::NotSelected);
    assert!(fixture.record(decision.clone()).unwrap());
    assert!(
        !fixture.record(decision).unwrap(),
        "an exact repeated submission acknowledges its existing receipt"
    );
    let prior = fixture
        .snapshot()
        .into_iter()
        .filter(|(path, _)| path.starts_with(DIRECTORY))
        .collect::<BTreeMap<_, _>>();
    fixture.write(
        "wiki/documents/candidate-001-new.md",
        "---\ntype: document\ntitle: Another candidate\n---\nScreen protocol has another scope.\n",
    );
    let next = fixture.packet(20, false);
    assert_eq!(next.progress.total, 7);
    assert_eq!(next.progress.not_selected, 2);
    assert_eq!(next.progress.unknown, 5);
    assert_eq!(next.request.as_ref().unwrap().candidates.len(), 5);
    assert!(
        fixture
            .record(output(&next, ScreeningDecision::Inspect))
            .unwrap()
    );
    let current = fixture.candidate();
    assert!(current.discovery.as_ref().unwrap().selection.is_ready());
    assert_eq!(current.discovery.as_ref().unwrap().matches.len(), 7);
    assert_eq!(
        current.related_pages.len(),
        crate::audit::AUDIT_CONTEXT_PAGES,
        "unselected discovery bodies are outside the full read scope, and of the five selected \
         owners only the first `AUDIT_CONTEXT_PAGES` are read in full"
    );
    assert_eq!(
        current.context_cards.len(),
        1,
        "the fifth selected owner is a card"
    );
    assert_eq!(
        (
            current.scope.context_pages,
            current.scope.context_cards,
            current.scope.screening.as_ref().unwrap().candidates
        ),
        (crate::audit::AUDIT_CONTEXT_PAGES, 1, 7)
    );
    for (path, raw) in prior {
        assert_eq!(std::fs::read(fixture.root.join(path)).unwrap(), raw);
    }
    let path = "wiki/documents/candidate-003.md";
    let raw = std::fs::read_to_string(fixture.root.join(path)).unwrap();
    fixture.write(path, &(raw + "\nThe authored scope changed.\n"));
    let changed = fixture.packet(20, false);
    assert_eq!(changed.progress.unknown, 1);
    assert_eq!(changed.request.as_ref().unwrap().candidates.len(), 1);
}

#[test]
fn decisions_bind_the_read_subject_not_its_evidence_or_other_queries() {
    let fixture = Fixture::new(3);
    let hub = "wiki/concepts/hub.md";
    let body =
        "---\ntype: concept\ntitle: Hub\n---\n## Synthesis\nThe hub states a rollout rule.\n";
    fixture.write(hub, body);
    let cite = |name: &str, note: &str| {
        fixture.write(
            &format!("wiki/documents/{name}.md"),
            &format!("---\ntype: document\n---\n{note}\n\n## Related Concepts\n- [Hub](../concepts/hub.md)\n"),
        );
    };
    cite("source-a", "A first observation.");
    let discover = |raw: &str, queries: &[&str]| {
        crate::audit::record_discovery(
            &MutationSession::acquire(&fixture.root).unwrap(),
            &fixture.dirs,
            &fixture.pages(),
            crate::audit::AuditDiscoveryRequest {
                path: hub.into(),
                file_revision: file_revision(raw),
                queries: queries
                    .iter()
                    .map(|query| DiscoveryQuery {
                        query: (*query).into(),
                        phrase: false,
                        spacing: false,
                    })
                    .collect(),
            },
        )
        .unwrap();
    };
    let packet = || {
        candidates(
            &fixture.root,
            &fixture.dirs,
            &fixture.pages(),
            hub,
            fixture.limits(),
            false,
            &ReadControl::default(),
        )
        .unwrap()
    };
    let subject = || {
        crate::audit::load_selected_inputs(
            &fixture.root,
            &fixture.dirs,
            &fixture.pages(),
            &[hub.into()],
        )
        .unwrap()
        .remove(0)
    };
    discover(body, &["screen protocol"]);
    let first = packet();
    assert_eq!(first.progress.unknown, 3);
    assert!(
        fixture
            .record(output(&first, ScreeningDecision::NotSelected))
            .unwrap()
    );
    let decided = subject();

    cite("source-a", "A revised observation.");
    cite("source-b", "A new citing source.");
    let cited = subject();
    assert_eq!(cited.evidence.len(), 2);
    assert_ne!(cited.input_revision, decided.input_revision);
    let progress = cited.discovery.unwrap().selection;
    assert_eq!(
        progress.purpose_revision,
        decided.discovery.unwrap().selection.purpose_revision
    );
    assert!(
        progress.is_ready(),
        "new and revised citations keep every candidate decision"
    );

    fixture.write(
        "wiki/documents/other.md",
        "---\ntype: document\n---\nA retention schedule applies.\n",
    );
    discover(body, &["screen protocol", "retention schedule"]);
    let widened = packet();
    assert_eq!(
        (
            widened.progress.total,
            widened.progress.not_selected,
            widened.progress.unknown
        ),
        (4, 3, 1),
        "an added query asks only about the candidate it adds"
    );

    let changed = body.replace("a rollout rule", "a different rule");
    fixture.write(hub, &changed);
    discover(&changed, &["screen protocol"]);
    assert_eq!(
        packet().progress.unknown,
        3,
        "a changed subject is read anew"
    );
}

#[test]
fn deferred_cards_are_read_without_repeating_or_hiding_later_unknown_candidates() {
    let fixture = Fixture::new(3);
    let first = fixture.packet(1, false);
    fixture
        .record(output(&first, ScreeningDecision::Defer))
        .unwrap();
    let deferred = first.request.as_ref().unwrap().candidates[0]
        .input
        .owner
        .clone();
    let next = fixture.packet(20, false);
    assert_eq!(next.request.as_ref().unwrap().candidates.len(), 2);
    fixture
        .record(output(&next, ScreeningDecision::NotSelected))
        .unwrap();
    let decided = fixture.packet(20, false);
    assert!(decided.request.is_none());
    assert_eq!(decided.progress.unknown, 0);
    assert_eq!(decided.progress.deferred, 1);
    assert!(decided.progress.is_ready());
    assert_eq!(
        decided.progress.selected_owners().unwrap(),
        BTreeSet::from([deferred])
    );
    let explicit = fixture.packet(20, true);
    assert_eq!(explicit.request.as_ref().unwrap().candidates.len(), 1);
    fixture
        .record(output(&explicit, ScreeningDecision::NotSelected))
        .unwrap();
    let reassessed = fixture.packet(20, false).progress;
    assert!(reassessed.is_ready());
    assert!(reassessed.selected_owners().unwrap().is_empty());
}

#[test]
fn candidate_recording_rejects_partial_duplicate_unknown_and_stale_packets() {
    for defect in [
        "partial",
        "duplicate",
        "unknown",
        "escaped-reason",
        "changed-page",
    ] {
        let fixture = Fixture::new(2);
        let packet = fixture.packet(20, false);
        let mut response = output(&packet, ScreeningDecision::NotSelected);
        if let ScreeningOutput::Record { decisions, .. } = &mut response {
            match defect {
                "partial" => {
                    decisions.pop();
                }
                "duplicate" => decisions.push(decisions[0].clone()),
                "unknown" => decisions[0].candidate_key = "0".repeat(64),
                "escaped-reason" => decisions[0].reason = "\u{1}".repeat(60),
                "changed-page" => {
                    let path = &packet.request.as_ref().unwrap().candidates[0]
                        .candidate
                        .path;
                    let raw = std::fs::read_to_string(fixture.root.join(path)).unwrap();
                    fixture.write(path, &(raw + "\nA changed claim.\n"));
                }
                _ => unreachable!(),
            }
        }
        let before = fixture.snapshot();
        assert!(fixture.record(response).is_err(), "{defect}");
        for (path, raw) in before {
            assert_eq!(std::fs::read(fixture.root.join(path)).unwrap(), raw);
        }
        assert!(!fixture.root.join(DIRECTORY).exists());
    }
}

#[test]
fn a_reply_settles_each_candidate_in_whatever_order_it_lists_them() {
    let fixture = Fixture::new(3);
    let packet = fixture.packet(20, false);
    let mut response = output(&packet, ScreeningDecision::NotSelected);
    let ScreeningOutput::Record { decisions, .. } = &mut response else {
        unreachable!()
    };
    decisions[0].decision = ScreeningDecision::Inspect;
    let inspected = decisions[0].candidate_key.clone();
    decisions.reverse();
    assert!(fixture.record(response.clone()).unwrap());
    let progress = fixture.packet(20, false).progress;
    assert!(progress.is_ready());
    assert_eq!(
        progress
            .decisions
            .iter()
            .filter(|(_, decision)| **decision == ScreeningDecision::Inspect)
            .map(|(key, _)| key)
            .collect::<Vec<_>>(),
        [&inspected]
    );
    assert!(
        !fixture.record(response).unwrap(),
        "the same reply acknowledges its existing receipt"
    );
}

#[test]
fn rejected_candidate_bytes_remain_publication_guards() {
    for recover in [false, true] {
        let fixture = Fixture::new(1);
        fixture
            .record(output(
                &fixture.packet(20, false),
                ScreeningDecision::NotSelected,
            ))
            .unwrap();
        let candidate = fixture.candidate();
        assert!(candidate.related_pages.is_empty());
        let mut mutation = MutationPlan::default();
        guard_ready(
            &fixture.root,
            &fixture.dirs,
            &candidate,
            &mut mutation,
            &ReadControl::default(),
        )
        .unwrap();
        mutation.create("sentinel.md", "This publication must refuse.".into());
        fixture.write(
            "wiki/documents/candidate-000.md",
            "---\ntype: document\n---\nAn externally changed page.\n",
        );
        if recover {
            let pending = serde_json::json!({"version":1,"plan":mutation}).to_string();
            fixture.write(".lorekeeper/mutation/pending.json", &pending);
            assert!(MutationSession::acquire(&fixture.root).is_err());
        } else {
            assert!(
                MutationSession::acquire(&fixture.root)
                    .unwrap()
                    .apply(mutation)
                    .is_err()
            );
        }
        assert!(!fixture.root.join("sentinel.md").exists());
    }
}

#[test]
fn both_packet_bounds_keep_an_available_fitting_prefix() {
    let fixture = Fixture::new(2);
    let one = fixture.packet(1, false);
    let input = serde_json::to_vec(one.request.as_ref().unwrap())
        .unwrap()
        .len();
    let mut response = output(&one, ScreeningDecision::NotSelected);
    if let ScreeningOutput::Record { decisions, .. } = &mut response {
        decisions[0].reason = "x".into();
    }
    let result = serde_json::to_vec(&response).unwrap().len();
    for boundary in [CapacityBoundary::Input, CapacityBoundary::Result] {
        let mut limits = fixture.limits();
        match boundary {
            CapacityBoundary::Input => limits.max_input_bytes = input,
            CapacityBoundary::Result => limits.max_result_bytes = result,
        }
        let packet = candidates(
            &fixture.root,
            &fixture.dirs,
            &fixture.pages(),
            SUBJECT,
            limits,
            false,
            &ReadControl::default(),
        )
        .unwrap();
        assert_eq!(packet.request.as_ref().unwrap().candidates.len(), 1);
        match boundary {
            CapacityBoundary::Input => limits.max_input_bytes -= 1,
            CapacityBoundary::Result => limits.max_result_bytes -= 1,
        }
        assert!(
            matches!(candidates(&fixture.root, &fixture.dirs, &fixture.pages(), SUBJECT, limits, false, &ReadControl::default()),
            Err(GraphError::AuditScreeningCapacity { boundary: actual, .. }) if actual == boundary)
        );
    }
}

#[test]
fn changed_effective_query_spellings_reopen_only_affected_candidate_inputs() {
    let fixture = Fixture::new(2);
    let target = "wiki/documents/candidate-000.md";
    fixture.write(target, "---\ntype: document\ntitle: Candidate\n---\nOpening statement.\n\nOrbit has an earlier scope.\n\nHelios has a later scope.\n");
    fixture.write(
        "wiki/concepts/helios.md",
        "---\ntype: concept\ntitle: Helios\naliases: []\n---\nA declared identity.\n",
    );
    let (before, mut receipts) = crate::audit::load(&fixture.root).unwrap();
    let discovery = receipts.discovery.get_mut(SUBJECT).unwrap();
    discovery.queries.push(DiscoveryQuery {
        query: "Helios".into(),
        phrase: false,
        spacing: false,
    });
    discovery.queries.sort();
    fixture.write(
        crate::audit::STATE,
        &serde_json::to_string(&receipts).unwrap(),
    );
    assert!(before.is_some());
    let original = fixture.packet(20, false);
    let original_card = original
        .request
        .as_ref()
        .unwrap()
        .candidates
        .iter()
        .find(|card| card.candidate.path == target)
        .unwrap();
    let key = original_card.candidate_key.clone();
    let preview = serde_json::to_string(&original_card.candidate.card.matches).unwrap();
    fixture
        .record(output(&original, ScreeningDecision::NotSelected))
        .unwrap();
    fixture.write(
        "wiki/concepts/helios.md",
        "---\ntype: concept\ntitle: Helios\naliases: [Orbit]\n---\nA declared identity.\n",
    );
    let changed = fixture.packet(20, false);
    let changed_card = changed
        .request
        .as_ref()
        .unwrap()
        .candidates
        .iter()
        .find(|card| card.candidate.path == target)
        .unwrap();
    assert_ne!(changed_card.candidate_key, key);
    assert_ne!(
        serde_json::to_string(&changed_card.candidate.card.matches).unwrap(),
        preview
    );
    assert_eq!(
        changed.progress.not_selected, 1,
        "the separate unchanged query keeps its decision"
    );
}

fn write_evidence_only_card_review(fixture: &Fixture) -> String {
    let subject = "wiki/documents/review-subject.md";
    let evidence = "wiki/documents/review-evidence.md";
    let review = "wiki/explorations/card-review.md";
    fixture.write(
        subject,
        "---\ntype: document\n---\nAnother declared subject.\n",
    );
    fixture.write(
        evidence,
        "---\ntype: document\n---\nIndependent observation.\n",
    );
    let archived = lk_vault::archive_evidence(
        &fixture.root,
        &["wiki/documents/candidate-000.md".into(), evidence.into()],
    )
    .unwrap();
    let metadata = serde_json::json!({
        "status": "open", "subjects": [subject], "evidence": archived.citations,
    });
    let raw = format!(
        "---\ntype: exploration\ntitle: Scoped review\nreview: {metadata}\n---\nA recorded uncertainty.\n"
    );
    fixture.write(review, &raw);
    raw
}

#[test]
fn card_review_changes_reopen_only_the_affected_paid_decision() {
    let fixture = Fixture::new(2);
    let first = fixture.packet(20, false);
    fixture
        .record(output(&first, ScreeningDecision::NotSelected))
        .unwrap();
    let paid = fixture
        .snapshot()
        .into_iter()
        .filter(|(path, _)| path.starts_with(DIRECTORY))
        .collect::<BTreeMap<_, _>>();
    write_evidence_only_card_review(&fixture);
    let capture = lk_vault::capture_discovery(
        &fixture.root,
        &fixture.dirs,
        &first.request.as_ref().unwrap().candidates[0].input.queries,
    )
    .unwrap();
    let card = capture
        .candidates
        .iter()
        .find(|card| card.path == "wiki/documents/candidate-000.md")
        .unwrap();
    assert_eq!(card.card.reviews.open, 1);
    let next = fixture.packet(20, false);
    assert_eq!(next.progress.unknown, 1);
    assert_eq!(next.progress.not_selected, 1);
    let request = next.request.unwrap();
    assert_eq!(request.candidates.len(), 1);
    assert_eq!(request.candidates[0].candidate.path, card.path);
    assert!(fixture.candidate().reviews.is_empty());
    for (path, raw) in paid {
        assert_eq!(std::fs::read(fixture.root.join(path)).unwrap(), raw);
    }
}

#[test]
fn card_review_binding_preserves_no_review_and_subject_only_identities() {
    for has_review in [false, true] {
        let fixture = Fixture::new(1);
        let owner = "wiki/documents/candidate-000.md";
        if has_review {
            let raw = std::fs::read_to_string(fixture.root.join(owner)).unwrap();
            let metadata = serde_json::json!({
                "status": "open", "subjects": [owner],
                "evidence": [{"path": owner, "revision": lk_core::concept::source_revision(&lk_vault::parse_page(&raw).unwrap())}],
            });
            fixture.write(
                "wiki/explorations/subject-review.md",
                &format!("---\ntype: exploration\nreview: {metadata}\n---\nA scoped assessment.\n"),
            );
        }
        let packet = fixture.packet(20, false);
        let request = packet.request.as_ref().unwrap();
        let assigned = &request.candidates[0];
        let mut inventory = lk_vault::ReviewInventory::load(&fixture.root, &fixture.dirs).unwrap();
        let mut index = ReviewDependencyIndex::from_inventory(
            &fixture.root,
            &mut inventory,
            &ReadControl::default(),
        )
        .unwrap();
        let identities = index
            .by_subject
            .get(owner)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|path| {
                index
                    .dependency(&fixture.root, owner, path)
                    .unwrap()
                    .identity()
            })
            .collect::<Vec<_>>();
        let mut original = assigned.input.clone();
        original.review_revision = revision(&identities).unwrap();
        assert_eq!(assigned.input, original);
        assert_eq!(
            assigned.candidate_key,
            original.key(&request.purpose_revision).unwrap()
        );
        fixture
            .record(output(&packet, ScreeningDecision::NotSelected))
            .unwrap();
        assert!(fixture.packet(20, false).progress.is_ready());
    }
}

#[test]
fn card_review_guards_reject_review_and_other_evidence_drift() {
    let mut accepted = Vec::new();
    for change in ["review", "evidence", "missing-evidence"] {
        let fixture = Fixture::new(1);
        let review = write_evidence_only_card_review(&fixture);
        let candidate_before =
            std::fs::read(fixture.root.join("wiki/documents/candidate-000.md")).unwrap();
        let evidence_before =
            std::fs::read(fixture.root.join("wiki/documents/review-evidence.md")).unwrap();
        if change == "missing-evidence" {
            std::fs::remove_file(fixture.root.join("wiki/documents/review-evidence.md")).unwrap();
        }
        let mut inventory = lk_vault::ReviewInventory::load(&fixture.root, &fixture.dirs).unwrap();
        let mut index = crate::audit::ReviewDependencyIndex::from_inventory(
            &fixture.root,
            &mut inventory,
            &ReadControl::default(),
        )
        .unwrap();
        index
            .card_dependencies(&fixture.root, "wiki/documents/candidate-000.md")
            .unwrap();
        let dependencies = index.card_dependencies.into_values().collect::<Vec<_>>();
        assert_eq!(dependencies.len(), 1);
        assert_eq!(dependencies[0].state, crate::audit::AuditReviewState::Open);
        fixture
            .record(output(
                &fixture.packet(20, false),
                ScreeningDecision::NotSelected,
            ))
            .unwrap();
        let candidate = fixture.candidate();
        assert!(candidate.reviews.is_empty());
        let mut mutation = MutationPlan::default();
        guard_ready(
            &fixture.root,
            &fixture.dirs,
            &candidate,
            &mut mutation,
            &ReadControl::default(),
        )
        .unwrap();
        mutation.create("sentinel.md", "This transition must refuse.".into());
        if change == "review" {
            let page = lk_vault::parse_page(&review).unwrap();
            let mut metadata = page.frontmatter.get("review").unwrap().clone();
            metadata["status"] = "resolved".into();
            metadata["resolution"] = "The recorded condition is resolved.".into();
            fixture.write("wiki/explorations/card-review.md", &format!(
                "---\ntype: exploration\ntitle: Scoped review\nreview: {metadata}\n---\nA recorded uncertainty.\n"
            ));
        } else if change == "missing-evidence" {
            std::fs::write(
                fixture.root.join("wiki/documents/review-evidence.md"),
                evidence_before,
            )
            .unwrap();
        } else {
            fixture.write(
                "wiki/documents/review-evidence.md",
                "---\ntype: document\n---\nA changed observation.\n",
            );
            assert_eq!(
                std::fs::read_to_string(fixture.root.join("wiki/explorations/card-review.md"))
                    .unwrap(),
                review
            );
        }
        assert_eq!(
            std::fs::read(fixture.root.join("wiki/documents/candidate-000.md")).unwrap(),
            candidate_before
        );
        if MutationSession::acquire(&fixture.root)
            .unwrap()
            .apply(mutation)
            .is_ok()
            || fixture.root.join("sentinel.md").exists()
        {
            accepted.push(change);
        }
    }
    assert!(
        accepted.is_empty(),
        "accepted stale card dependencies: {accepted:?}"
    );
}

#[cfg(unix)]
#[test]
fn subject_aliases_exclude_their_owner_but_keep_distinct_hard_links() {
    let fixture = Fixture::new(1);
    fixture.write(
        SUBJECT,
        "---\ntype: document\ntitle: Subject\n---\nScreen protocol subject.\n",
    );
    let (_, mut receipts) = crate::audit::load(&fixture.root).unwrap();
    receipts
        .discovery
        .get_mut(SUBJECT)
        .unwrap()
        .subject_revision = lk_core::concept::source_revision(
        &lk_vault::parse_page(&std::fs::read_to_string(fixture.root.join(SUBJECT)).unwrap())
            .unwrap(),
    );
    fixture.write(
        crate::audit::STATE,
        &serde_json::to_string(&receipts).unwrap(),
    );
    let owner = fixture.root.join("wiki/documents/z-owner.md");
    std::fs::rename(fixture.root.join(SUBJECT), &owner).unwrap();
    std::os::unix::fs::symlink("z-owner.md", fixture.root.join(SUBJECT)).unwrap();
    assert_eq!(fixture.packet(20, false).progress.total, 1);
    std::fs::hard_link(owner, fixture.root.join("wiki/documents/hard.md")).unwrap();
    let packet = fixture.packet(20, false);
    assert_eq!(packet.progress.total, 2);
    fixture
        .record(output(&packet, ScreeningDecision::Inspect))
        .unwrap();
    assert_eq!(fixture.candidate().related_pages.len(), 2);
}
