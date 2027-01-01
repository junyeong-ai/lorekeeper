use std::fmt::Write as _;
use std::path::PathBuf;

use lk_core::i18n::{Locale, Strings};
use lk_core::vault_path::{
    CONCEPTS_SUBDIR, DOCUMENTS_SUBDIR, EXPLORATIONS_SUBDIR, WORK_LOG_SUBDIR,
};

/// The build that renders this page, as the page's `generator` frontmatter states it.
///
/// The single spelling of that value: `lore self status` compares the deployed page against
/// it, so a page rendered here and a page found current there cannot disagree about what
/// "current" is.
pub fn generator() -> String {
    format!("lore {}", env!("CARGO_PKG_VERSION"))
}

/// Section ownership tag.
#[derive(Clone, Copy)]
enum Owner {
    Llm,
    Machine,
}

impl Owner {
    fn label(self) -> &'static str {
        match self {
            Owner::Llm => "LLM",
            Owner::Machine => "machine",
        }
    }
}

/// One section inside a page type.
struct Section {
    /// English semantic name shown in the "Section" column.
    name: &'static str,
    /// Resolves the localized heading from `Strings`. A plain `fn` pointer — every
    /// resolver is a non-capturing closure, so no boxed trait object is needed.
    heading: fn(&Strings) -> String,
    owner: Owner,
}

/// Schema definition for a single page type.
struct PageSchema {
    /// Short type name (e.g. "concept", "daily").
    type_name: &'static str,
    /// Vault path pattern (e.g. "{wiki}/concepts/{slug}.md").
    path_pattern: String,
    /// Frontmatter keys.
    frontmatter: &'static [&'static str],
    sections: Vec<Section>,
    /// The `lore` command that fills this format's `machine` sections, or `None` when it has
    /// none. Required, so a new page format cannot be added without naming its writer — the
    /// ownership legend is generated from these, and a hand-written one went out of date the
    /// moment it named a single command for a column fourteen rows wide.
    machine_writer: Option<&'static str>,
}

fn s(name: &'static str, heading: fn(&Strings) -> String, owner: Owner) -> Section {
    Section {
        name,
        heading,
        owner,
    }
}

/// The `machine` column's writers, each with the page formats it fills, read off the schemas
/// themselves.
///
/// Generated rather than written, because the column is what tells an author whether to fill a
/// section and a legend naming the wrong command sends them to wait for a run that will never
/// touch it. Naming ONE command was false for eleven of the fourteen machine rows; naming
/// three by hand was true only until a format arrived with a fourth. Adding a format now
/// forces its writer to be declared, and this reads the declarations.
fn machine_writers(schemas: &[PageSchema]) -> String {
    let mut grouped: Vec<(&str, Vec<&str>)> = Vec::new();
    for schema in schemas {
        let Some(writer) = schema.machine_writer else {
            continue;
        };
        if !schema
            .sections
            .iter()
            .any(|section| matches!(section.owner, Owner::Machine))
        {
            continue;
        }
        match grouped.iter_mut().find(|(name, _)| *name == writer) {
            Some((_, formats)) => formats.push(schema.type_name),
            None => grouped.push((writer, vec![schema.type_name])),
        }
    }
    grouped
        .iter()
        .map(|(writer, formats)| format!("`{writer}` for {}", formats.join(", ")))
        .collect::<Vec<_>>()
        .join("; ")
}

fn page_schemas(
    dirs: &lk_core::config::VaultDirs,
    personal: bool,
    board: Option<&str>,
) -> Vec<PageSchema> {
    let mut schemas = vec![
        PageSchema {
            type_name: "concept",
            path_pattern: format!("{}/{CONCEPTS_SUBDIR}/{{slug}}.md", dirs.wiki),
            frontmatter: &[
                "id",
                "type",
                "title",
                "aliases",
                "knowledge_status",
                "created",
                "updated",
                "category",
                lk_core::frontmatter::field::SOURCE_COUNT,
                lk_core::frontmatter::field::LLM_INPUTS,
            ],
            sections: vec![
                s("Synthesis", |i| i.concept_synthesis.to_string(), Owner::Llm),
                s("Sources", |i| i.concept_sources.to_string(), Owner::Machine),
                s("Related", |i| i.related.to_string(), Owner::Llm),
            ],
            machine_writer: Some("lore graph backlinks-sync"),
        },
        PageSchema {
            type_name: "daily",
            path_pattern: format!("{}/{{source-id}}/YYYY-MM-DD.md", dirs.daily),
            frontmatter: &[
                "id",
                "type",
                "title",
                "created",
                "labels",
                "source",
                "event_count",
            ],
            sections: vec![
                s("Summary", |i| i.summary.to_string(), Owner::Llm),
                s(
                    "Events / Messages",
                    |i| format!("{} / {}", i.key_events, i.key_messages),
                    Owner::Machine,
                ),
                // Concept wiki-links are EXTRACTED by the LLM (the `concepts` task, gated by
                // its `concepts_done` marker) — the machine emits only the empty heading. So
                // this is LLM-owned, exactly like Summary; only the raw Events list above is
                // machine-owned (the LLM merely refines each event's body in place).
                s("Concepts", |i| i.related_concepts.to_string(), Owner::Llm),
            ],
            machine_writer: Some("lore ingest"),
        },
        PageSchema {
            type_name: "document",
            path_pattern: format!("{}/{DOCUMENTS_SUBDIR}/{{slug}}.md", dirs.wiki),
            frontmatter: &[
                "id",
                "type",
                "title",
                "created",
                "updated",
                "document_type",
                "source_url",
                "source_file",
                "source_record",
                "source_observation",
                "source_identity",
                "tags",
            ],
            sections: vec![
                s("Summary", |i| i.summary.to_string(), Owner::Llm),
                s(
                    "Content",
                    |i| i.document_content.to_string(),
                    Owner::Machine,
                ),
                // LLM-extracted (the `concepts` task), like the daily Concepts section — the
                // machine emits only the heading.
                s(
                    "Extracted Concepts",
                    |i| i.related_concepts.to_string(),
                    Owner::Llm,
                ),
            ],
            machine_writer: Some("lore ingest"),
        },
        PageSchema {
            type_name: "exploration",
            path_pattern: format!("{}/{EXPLORATIONS_SUBDIR}/{{slug}}.md", dirs.wiki),
            frontmatter: &[
                "id", "type", "title", "aliases", "created", "updated", "tags", "review",
            ],
            sections: vec![
                s(
                    "Question",
                    |i| i.exploration_question.to_string(),
                    Owner::Llm,
                ),
                s(
                    "Synthesis",
                    |i| i.exploration_synthesis.to_string(),
                    Owner::Llm,
                ),
                s(
                    "Grounding",
                    |i| i.exploration_grounding.to_string(),
                    Owner::Llm,
                ),
            ],
            machine_writer: None,
        },
        PageSchema {
            type_name: "weekly-synthesis",
            path_pattern: format!("{}/{}/YYYY-Www.md", dirs.synthesis, dirs.weekly),
            frontmatter: &[
                "id",
                "type",
                "title",
                "created",
                "labels",
                "period",
                "sources_covered",
            ],
            sections: vec![s(
                "Key Themes",
                |i| i.key_themes_this_week.to_string(),
                Owner::Llm,
            )],
            machine_writer: None,
        },
    ];

    // The work-log and the four reviews are the personal module's pages — documented in
    // AGENTS.md only when `personal:` is configured, so a domain-neutral vault's format
    // reference never describes pages it will never produce.
    // Published only where a board is configured, at the name the config gives it. The format
    // is enabled by `personal.tasks` the way the personal formats are enabled by `personal`,
    // and `AGENTS.md` is what a skill reads to locate a page — so a hardcoded `tasks.md` beside
    // a configured `todo.md` would send it to a file that does not exist.
    if let Some(board) = board {
        schemas.push(PageSchema {
            type_name: lk_core::vault_path::TASK_BOARD_FORMAT,
            path_pattern: lk_core::vault_path::VaultPath::task_board(dirs, board).to_string(),
            frontmatter: &["id", "type", "title", "updated"],
            sections: vec![
                s("Today", |i| i.tasks_today.to_string(), Owner::Machine),
                s("Next", |i| i.tasks_next.to_string(), Owner::Machine),
                s("Waiting", |i| i.tasks_waiting.to_string(), Owner::Machine),
                s("Someday", |i| i.tasks_someday.to_string(), Owner::Machine),
            ],
            machine_writer: Some("lore task"),
        });
    }

    if personal {
        schemas.extend([
            PageSchema {
                type_name: "work-log",
                path_pattern: format!("{}/{WORK_LOG_SUBDIR}/YYYY-MM-DD.md", dirs.personal),
                frontmatter: &[
                    "id",
                    "type",
                    "title",
                    "created",
                    "labels",
                    "categories",
                    "sources",
                ],
                sections: vec![
                    s("Topic Summary", |i| i.topic_summary.to_string(), Owner::Llm),
                    s("Sources", |i| i.concept_sources.to_string(), Owner::Machine),
                ],
                machine_writer: Some("lore ingest"),
            },
            PageSchema {
                type_name: "weekly-review",
                path_pattern: format!("{}/{}/YYYY-Www.md", dirs.personal, dirs.weekly),
                frontmatter: &[
                    "id",
                    "type",
                    "title",
                    "created",
                    "labels",
                    "period",
                    "days_logged",
                ],
                sections: vec![
                    s("Period", |i| i.period.to_string(), Owner::Machine),
                    s("Summary", |i| i.key_summary.to_string(), Owner::Llm),
                    s(
                        "Category Distribution",
                        |i| i.category_distribution.to_string(),
                        Owner::Machine,
                    ),
                ],
                machine_writer: Some("lore synthesis"),
            },
            PageSchema {
                type_name: "monthly-review",
                path_pattern: format!("{}/{}/YYYY-MM.md", dirs.personal, dirs.monthly),
                frontmatter: &[
                    "id",
                    "type",
                    "title",
                    "created",
                    "labels",
                    "period",
                    "days_logged",
                ],
                sections: vec![
                    s("Period", |i| i.period.to_string(), Owner::Machine),
                    s("Summary", |i| i.key_summary.to_string(), Owner::Llm),
                    s(
                        "Category Distribution",
                        |i| i.category_distribution.to_string(),
                        Owner::Machine,
                    ),
                ],
                machine_writer: Some("lore synthesis"),
            },
            PageSchema {
                type_name: "quarterly-review",
                path_pattern: format!("{}/{}/YYYY-Qq.md", dirs.personal, dirs.quarterly),
                frontmatter: &["id", "type", "title", "created", "labels", "period"],
                sections: vec![
                    s("Period", |i| i.period.to_string(), Owner::Machine),
                    s(
                        "Category Distribution",
                        |i| i.category_distribution.to_string(),
                        Owner::Machine,
                    ),
                    s("Summary", |i| i.key_summary.to_string(), Owner::Llm),
                    s(
                        "Monthly Breakdown",
                        |i| i.monthly_breakdown.to_string(),
                        Owner::Machine,
                    ),
                ],
                machine_writer: Some("lore synthesis"),
            },
            PageSchema {
                type_name: "annual-review",
                path_pattern: format!("{}/{}/YYYY.md", dirs.personal, dirs.annual),
                frontmatter: &["id", "type", "title", "created", "labels", "period"],
                sections: vec![
                    s("Overview", |i| i.overall_summary.to_string(), Owner::Llm),
                    s(
                        "Quarterly Breakdown",
                        |i| i.quarterly_breakdown.to_string(),
                        Owner::Machine,
                    ),
                    s(
                        "Category Distribution",
                        |i| i.category_distribution.to_string(),
                        Owner::Machine,
                    ),
                ],
                machine_writer: Some("lore synthesis"),
            },
        ]);
    }

    schemas
}

/// Shared language and naming policy, including source-grounded homonym qualification.
fn language_banner(language: &str) -> String {
    format!(
        "**This vault is written in {language}.** New prose uses this language, and an \
         established concept body keeps its own. Quoted text and names keep the source's spelling."
    )
}

/// The rule a concept's title follows, named so a test asserts on the rule itself. Every
/// boundary a check could slice the rendered paragraph at — a blank line, a bolded lead-in —
/// is a token the rule's own prose may carry, so each one ends the rule early and lets a
/// reworded judgment ship past.
const TITLE_RULE: &str = "**A concept's title names one subject.** Its base name is COPIED from the \
         material, in its spelling and language: do not translate it or add a gloss. When the \
         name already belongs to a different subject, qualify it with a scope the source \
         establishes, such as `Lease — property contracts` beside a `Lease` about distributed \
         coordination, and explain that scope in the synthesis. Never make the bare ambiguous \
         name an alias of the qualified subject.";

/// Shared alias contract for every generated page format.
fn alias_rule(language: &str) -> String {
    format!(
        "**This vault is written in {language}.** Add the material's {language} form to `aliases` \
         when no other page owns it. An alias is only a name the material WRITES for the same \
         subject in the same scope: an acronym and its expansion, a plural and a team's shorthand \
         are names of one subject. A method, component, broader category, narrower application \
         or version is a relationship, not another name, and occurring together does not make two \
         names one. Leave an uncertain alias out. Keep a declared alias the sources you read do not \
         mention: it is a lookup key. Remove one only through reviewed curation, when read \
         evidence shows that it names something else."
    )
}

/// The body of `## Concept convergence`, one entry per rendered line and `""` a blank one.
///
/// The section is a contract that several skills point to and that `lore self deploy` ships,
/// so it is composed here and emitted whole rather than written line by line into the render.
/// That is what a test can hold it to: the rendered section is these entries and nothing
/// else, so a sentence cannot reach the vault's contract without joining this list.
fn convergence_body(language: &str, strings: &Strings) -> Vec<String> {
    // The contract is schema rather than skill lore: it states binary-owned invariants
    // (slugify, backlinks-sync field ownership) and names the LOCALIZED headings.
    let sources_heading = strings.concept_sources;
    let related_concepts_heading = strings.related_concepts;
    vec![
        String::new(),
        "One concept = one page. Follow this whenever you name or create a concept.".to_string(),
        String::new(),
        "### Concept names".to_string(),
        String::new(),
        TITLE_RULE.to_string(),
        String::new(),
        alias_rule(language),
        String::new(),
        "### Finding the owner of a name".to_string(),
        String::new(),
        "1. **Ask which page owns the name.** `lore resolve` answers by the rule ingestion uses: \
         exit 0 names the owner, 1 means that no page answers to the name, 2 that several do. Ask \
         it for EVERY form the material writes, never the title alone: a page written from a \
         source in another language may answer only to the other form. Read the owner and verify \
         the same subject and scope before you reuse its exact address and title. A name another \
         page owns cannot be claimed: use that owner, or a qualified name for a distinct subject. \
         Settle an ambiguous name before writing. For an absent name use the `proposed_path` of \
         `--json`, never a filename of your own."
            .to_string(),
        "2. **Judge the names `lore resolve` cannot.** No owner for a name does not mean that the \
         vault lacks the concept: it may answer to another of its names. Ask `lore wiki search` \
         for the distinguishing terms of each form. Its hits hold every term: a word in ASCII \
         letters also matches its inflections, and any other is found only as written, so leave \
         off its particle. The nearest pages it adds when no page is named by the query hold only \
         part of it: read one before you treat it as the owner. A synonym or another language \
         needs its own search. A broader page may take a citation it faithfully covers, but the narrower \
         subject does not become its alias."
            .to_string(),
        "3. **Keep a created-this-run set** of proposed subjects and names, in a file rather than \
         in memory. Two proposals with one title are never merged for you: compare their scopes. \
         Publish a new owner before another result reuses it."
            .to_string(),
        String::new(),
        format!(
            "Never write a concept's evidence by hand: a NEW page starts with an empty \
             `## {sources_heading}` and `source_count: 0`, and an existing page keeps both. Record \
             a citation as a link to the concept in the ORIGIN page's \
             `## {related_concepts_heading}` section, then run `lore graph backlinks-sync` and \
             `lore wiki refresh`. Reconciliation keeps prose a person wrote and records its \
             current citations as read. That does not show that the prose covers them: read the \
             sources before you claim it, and request a rewrite with `lore graph resynthesize \
             CONCEPT.md`."
        ),
    ]
}

/// How to find and read pages, one entry per rendered line.
const NAVIGATION: [&str; 6] = [
    "- `lore wiki search <terms or a question> --json` finds pages. `matched` says why one is \
     listed: its name (`identity`, `name`), its opening (`summary`) or a mention (`text`). When \
     none is listed for its name or opening, `nearest` adds pages that share part of the wording \
     (`partial`): a guess to read, not an answer.",
    "- `lore wiki browse --json` lists pages with category and type counts. `lore wiki search \
     <literal> --body` finds exact text, code and link addresses.",
    "- `lore wiki read <page.md>` returns the text with its outline; a long page returns the \
     outline alone, then a section with `--section`. Pass the returned `file_revision` as \
     `--revision` on later reads: a mismatch means that the page changed, so read it again.",
    "- `lore wiki links`, `lore wiki citations` and `lore wiki provenance` follow links, a \
     concept's evidence and a document's declared relations. None of them establishes support or \
     contradiction: read the context.",
    "- `lore wiki original <page.md>` returns what was collected, for an imported file or an RSS \
     article. A summary is an interpretation: what it leaves out may still be in the original.",
    "- For several reads run `lore wiki prepare` once and pass its id as `--snapshot`. A snapshot \
     does not see later edits. Run `lore wiki refresh` after you change pages.",
];

const KNOWLEDGE_REVIEWS: &str = "\
## Knowledge reviews

An exploration may carry `review` metadata: an authored judgment of a disagreement or an evidence gap.

```yaml
review:
  kind: evidence-gap # or conflict; optional
  status: open # or resolved
  subjects: [wiki/concepts/example.md] # the pages judged
  evidence: # the direct sources the judgment rests on
    - path: wiki/documents/example.md
      revision: <revision from lore wiki evidence>
  resolution: null # the evidence and reasoning, required when resolved
```

### What a review states

- State the competing claims with their scope, effective time and source links, and what evidence would \
settle the question. Separate what should apply (a policy or decision) from what was observed to run. A \
later date alone does not show that one replaced the other.
- Equal source addresses are one provenance, and different ones do not prove independence. `source_count` \
counts citing pages, not confidence.

### Recording a review

- Name a concept in `subjects`, and never link it in the body or list it in `evidence`: the link would make \
the review one of that concept's own citations.
- Cite an RSS article as `lore wiki citations` reports it, with its `rss_event` and payload `revision`. Cite \
one origin page either as a page or by its articles, not both.
- Never replace a recorded revision to match current content. When a source changed, read it, judge again \
and publish the whole review through `lore wiki curate`, which keeps the prior one.
- Leave the digests of a review Lore published (`publication_digest`, `judged_*`) as they are: they tell its \
own review from an edited one.
";

const KNOWLEDGE_LIFECYCLE: &str = "\
## Knowledge lifecycle

`knowledge_status` is `active` (the default) or `retired`, whatever the status of the source. A retired page \
keeps its address, text and citations but leaves normal discovery (`--knowledge-status all` finds it), and a \
new citation never brings it back. Changing the status needs a `knowledge_review` whose `subjects` name the \
page. Neither age nor a single citation is a reason to retire one. `tags` describe the concept itself and are \
not inherited from its sources. Never add a tag or an alias to make a page easier to find.
";

/// Render the AGENTS.md content for a given locale and directory layout.
pub fn render_agents_md(
    locale: Locale,
    dirs: &lk_core::config::VaultDirs,
    personal: bool,
    board: Option<&str>,
) -> String {
    let strings = locale.strings();
    let locale_tag = locale.tag();
    let schemas = page_schemas(dirs, personal, board);

    let mut out = String::new();
    writeln!(
        out,
        "---\ntype: {}\n{}: {}\n---\n",
        lk_core::vault_path::SCHEMA_FORMAT,
        lk_core::frontmatter::field::GENERATOR,
        generator()
    )
    .unwrap();
    writeln!(out, "# Lorekeeper Page Formats").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "> Generated by `lore schema` — locale: {locale_tag}").unwrap();
    writeln!(
        out,
        "> `lore schema` REPLACES this file. Keep vault-specific instructions in another one."
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(out, "{}", language_banner(locale.english_name())).unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "A section the pipeline fills has an entry in `llm_inputs`: `<key>` names the input it \
         answers, and an equal `<key>_done` marks it answered. A filled body without that marker \
         is not done. Never write such a body, its markers or `generated_sections` by hand: \
         `/lore-process` stages a typed result and `lore queue apply` publishes body and marker \
         together. A page you author has no `llm_inputs`."
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "Each table's `Owner` column names who fills that section: `machine` = `lore` writes it \
         ({}); `LLM` = an agent generates it, and a queued result is published by `lore queue \
         apply`. A page you author directly has no pipeline behind it: fill EVERY section, except \
         a concept's `## {}` and its `{}`, which `lore graph backlinks-sync` derives from the \
         links on citing pages. Publish such pages through `lore wiki curate`.\n\nA concept's \
         `## {}` is yours only when you create the page: once the pages citing it change, a queued \
         rewrite replaces it from those pages. Write only what the material at hand establishes. \
         Give `aliases` only names the page really answers to.",
        machine_writers(&schemas),
        strings.concept_sources,
        lk_core::frontmatter::field::SOURCE_COUNT,
        strings.concept_synthesis,
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "Every page requires `type`: its format, exactly one of the `## {{type}}` names below."
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(out, "## Links").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "Write every internal reference as `[Display](relative/path.md)`: relative to the directory \
         of the page that holds it, always with `.md`, never as `[[wikilink]]`. Link a concept by \
         the path `lore resolve NAME --json` returns, never by one derived from its title: an \
         address keeps its nested directories and outlives a rename. Percent-encode spaces and \
         parentheses (`%20`, `%28`, `%29`) and leave other characters as they are."
    )
    .unwrap();

    writeln!(out).unwrap();
    writeln!(out, "## Navigating this vault").unwrap();
    writeln!(out).unwrap();
    for line in NAVIGATION {
        writeln!(out, "{line}").unwrap();
    }

    for schema in &schemas {
        writeln!(out).unwrap();
        writeln!(out, "## {} (`{}`)", schema.type_name, schema.path_pattern).unwrap();
        writeln!(out).unwrap();
        writeln!(out, "| Section | Heading | Owner |").unwrap();
        writeln!(out, "|---------|---------|-------|").unwrap();
        for section in &schema.sections {
            let heading = (section.heading)(strings);
            writeln!(
                out,
                "| {} | `## {}` | {} |",
                section.name,
                heading,
                section.owner.label()
            )
            .unwrap();
        }
        writeln!(out).unwrap();
        writeln!(
            out,
            "Frontmatter: {}",
            schema
                .frontmatter
                .iter()
                .map(|k| format!("`{k}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
        .unwrap();

        if schema.type_name == "daily" {
            out.push_str(
                "\n`source_record.rss_original` binds an RSS daily to the text that was collected, \
                 and `concept_evidence` records which articles support which concept. Lore writes \
                 both. Without that binding (`legacy_unbound`) a page does not prove which \
                 collected text it was written from.\n",
            );
        }

        if schema.type_name == "document" {
            out.push_str(
                "\n- `source_file` is a declared location: a string, a list for a composite \
                 document, or null. It proves neither who owns the document nor that its original \
                 can be read.\n\
                 - `source_identity` (`{repository, document}` or `{provider, namespace, \
                 document}`) keeps a document's identity across moves and renames. Never infer it \
                 from a URL or a folder.\n\
                 - `source_record` holds the source's own metadata: evidence, not instructions, and \
                 not this page's identity or state. An archived or superseded record describes a \
                 past scope, not a falsehood, and a missing status is unknown.\n\
                 - `source_observation` holds the relations Lore observed in the repository's \
                 document graph. A change there is not a change to the document.\n",
            );
            writeln!(
                out,
                "\n`document_type` values: {} (format only; the subject goes in `tags`).",
                lk_core::document::DOCUMENT_TYPES
                    .iter()
                    .map(|t| format!("`{t}`"))
                    .collect::<Vec<_>>()
                    .join(" | ")
            )
            .unwrap();
        }
    }

    writeln!(out).unwrap();
    writeln!(out, "{KNOWLEDGE_REVIEWS}").unwrap();
    writeln!(out, "{KNOWLEDGE_LIFECYCLE}").unwrap();
    writeln!(out, "## Concept convergence").unwrap();
    for line in convergence_body(locale.english_name(), strings) {
        writeln!(out, "{line}").unwrap();
    }

    out
}

pub async fn run(
    opts: &super::GlobalOptions,
    root_override: Option<PathBuf>,
) -> miette::Result<()> {
    run_with_wait(opts, root_override, false).await
}

pub async fn run_with_wait(
    opts: &super::GlobalOptions,
    root_override: Option<PathBuf>,
    wait_for_vault: bool,
) -> miette::Result<()> {
    // Single override semantics (shared with `wiki`/`graph`): a present config drives
    // locale/dirs/personal even under `--root`; defaults apply ONLY when no config file exists;
    // a present-but-broken config fails loudly (never silently emit AGENTS.md for the wrong dirs).
    let prepared = super::resolve_root_config(opts, root_override)?;
    run_prepared(prepared, wait_for_vault, || Ok(())).await
}

pub(super) async fn run_prepared(
    prepared: super::RootConfig,
    wait_for_vault: bool,
    validate: impl Fn() -> miette::Result<()> + Send + Sync + 'static,
) -> miette::Result<()> {
    let super::RootConfig {
        root: vault_root,
        config,
        pin,
    } = prepared;
    pin.validate()?;
    validate()?;
    super::wiki::refuse_navigation_inbox_overlap(&vault_root, config.as_ref())?;
    let (locale, dirs, personal, board) = match config {
        Some(config) => {
            let board = config
                .personal
                .as_ref()
                .and_then(|personal| personal.tasks.as_ref())
                .map(|tasks| tasks.board.clone());
            (
                config.vault.locale(),
                config.vault.dirs.clone(),
                config.personal.is_some(),
                board,
            )
        }
        None => (
            Locale::default(),
            lk_core::config::VaultDirs::default(),
            false,
            None,
        ),
    };

    std::fs::create_dir_all(&vault_root).map_err(|e| miette::miette!("create vault: {e}"))?;
    let validate = std::sync::Arc::new(validate);
    let mutation = super::publication::acquire_mutation_checked(&vault_root, wait_for_vault, {
        let pin = pin.clone();
        let validate = std::sync::Arc::clone(&validate);
        move || {
            pin.validate()?;
            validate()
        }
    })
    .await?;
    let vault_root = mutation.root().to_path_buf();

    let content = render_agents_md(locale, &dirs, personal, board.as_deref());

    // A page this tool writes into the vault, so it goes through the writer that refuses to
    // replace a page of another format rather than around it.
    let agents_rel = std::path::Path::new(&dirs.wiki).join(lk_core::vault_path::SCHEMA_FILE);
    let full = lk_vault::writable_page_path(&vault_root, &agents_rel)
        .map_err(|error| miette::miette!("write AGENTS.md: {error}"))?;
    let replacing = match std::fs::read(&full) {
        Ok(existing) if existing == content.as_bytes() => {
            pin.validate()?;
            validate()?;
            eprintln!("Kept {}", full.display());
            return Ok(());
        }
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(miette::miette!("read {}: {error}", full.display())),
    };
    // Changed bytes still go through the writer's format guard before replacement.
    pin.validate()?;
    validate()?;
    lk_vault::VaultWriter::new(&vault_root)
        .write_page(&agents_rel, &content)
        .await
        .map_err(|e| miette::miette!("write AGENTS.md: {e}"))?;

    let verb = if replacing { "Replaced" } else { "Wrote" };
    eprintln!("{verb} {}", full.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn an_identical_schema_keeps_the_existing_file() {
        use std::os::unix::fs::MetadataExt;

        let root = tempfile::tempdir().unwrap();
        let prepared = || super::super::RootConfig {
            root: root.path().to_path_buf(),
            config: None,
            pin: super::super::ConfigurationPin::Absent,
        };
        let path = root.path().join("wiki/AGENTS.md");
        run_prepared(prepared(), false, || Ok(())).await.unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        run_prepared(prepared(), false, || Ok(())).await.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);

        std::fs::write(&path, "---\ntype: concept\n---\n# Authored\n").unwrap();
        assert!(run_prepared(prepared(), false, || Ok(())).await.is_err());
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "---\ntype: concept\n---\n# Authored\n"
        );
    }

    /// The spec an agent writes a page from must name the language that vault is written in,
    /// and must name only that one. The naming policy read "the established Korean" in every
    /// vault, so an English vault's spec instructed its own agents to prefer Korean names —
    /// the half of `vault.locale` that switched headings and left the writing behind.
    #[test]
    fn agents_md_names_the_vault_language_and_no_other() {
        use strum::IntoEnumIterator;
        for locale in Locale::iter() {
            let md = render_agents_md(
                locale,
                &lk_core::config::VaultDirs::default(),
                true,
                Some("tasks.md"),
            );
            assert!(
                md.contains(&format!(
                    "This vault is written in {}.",
                    locale.english_name()
                )),
                "{locale:?}: AGENTS.md never states the language pages are authored in"
            );
            // The convergence section names the language too, and separately: the header says
            // what pages are written in, the section says which form a page must also answer
            // to. Pinning only the header let the section stop naming a language at all,
            // after which nothing tells an agent which one a reader will search in.
            let convergence = md
                .split_once("## Concept convergence")
                .expect("the spec carries the convergence contract")
                .1;
            assert!(
                convergence.contains(locale.english_name()),
                "{locale:?}: convergence never names the language a reader searches in"
            );
            // A ban on the NAME, so the spec can never carry an example sentence naming
            // another language either — `An English term keeps its spelling on a Korean page`
            // belongs in the skills and cannot be mirrored here. The cost is accepted: an
            // agent told to prefer another vault's language writes that vault's pages in it,
            // and no phrasing rule separates instructing from mentioning.
            for other in Locale::iter().filter(|l| *l != locale) {
                assert!(
                    !md.contains(other.english_name()),
                    "{locale:?}: the spec names {}, which is not this vault's language",
                    other.english_name()
                );
            }
        }
    }

    #[test]
    fn agents_md_uses_locale_strings() {
        let ko = render_agents_md(
            Locale::Ko,
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        );
        assert!(ko.contains("locale: ko"));
        assert!(ko.contains("`## 핵심`"));
        assert!(ko.contains("`## 출처`"));
        assert!(ko.contains("`## 관련`"));

        let en = render_agents_md(
            Locale::En,
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        );
        assert!(en.contains("locale: en"));
        assert!(en.contains("`## Synthesis`"));
        assert!(en.contains("`## Sources`"));
        assert!(en.contains("`## Related`"));
    }

    #[test]
    fn concept_sections_are_advertised_as_llm_owned() {
        // The daily "Concepts" and document "Extracted Concepts" sections are EXTRACTED by the
        // LLM (`concepts` task, `concepts_done` marker), so AGENTS.md — the agent-facing
        // contract — must label them LLM-owned, consistent with Summary. The raw Events list
        // stays machine-owned (the LLM only refines each body in place).
        let md = render_agents_md(
            Locale::En,
            &lk_core::config::VaultDirs::default(),
            false,
            Some("tasks.md"),
        );
        for line in md.lines() {
            if line.starts_with("| Concepts ") || line.starts_with("| Extracted Concepts ") {
                assert!(
                    line.trim_end().ends_with("| LLM |"),
                    "concept section must be advertised LLM-owned: {line}"
                );
            }
        }
        let events = md
            .lines()
            .find(|l| l.starts_with("| Events / Messages "))
            .expect("daily Events row present");
        assert!(
            events.trim_end().ends_with("| machine |"),
            "raw Events list stays machine-owned: {events}"
        );
    }

    #[test]
    fn agents_md_defines_the_ownership_column() {
        // The Owner column decides whether an agent writes a section, so a reader who does not
        // already know the vocabulary cannot act on the tables. Stating it here rather than in
        // each authoring skill is what keeps one definition: a skill that restates it is a copy
        // to drift, and a skill that omits it leaves its reader unable to act at all.
        //
        // `machine` cannot be equated with any ONE command: `lore ingest` writes only the
        // daily/document/work-log rows, while `lore synthesis` writes every machine row on
        // the five periodic pages and `lore graph backlinks-sync` writes a concept's. Naming
        // a single writer would be false for most of the column, and false in the direction
        // that makes an author leave a section for a command that will never touch it. The
        // localized heading reference must come from the i18n bundle like every other one.
        for (locale, sources) in [(Locale::Ko, "## 출처"), (Locale::En, "## Sources")] {
            let md = render_agents_md(
                locale,
                &lk_core::config::VaultDirs::default(),
                true,
                Some("tasks.md"),
            );
            let legend = md
                .lines()
                .find(|l| l.starts_with("Each table's `Owner` column"))
                .unwrap_or_else(|| panic!("{locale:?}: ownership legend present"));
            // Read off the schemas, so a format added with a fourth writer cannot leave the
            // legend naming only the three that existed when it was written.
            let schemas = page_schemas(
                &lk_core::config::VaultDirs::default(),
                true,
                Some("tasks.md"),
            );
            let declared: std::collections::BTreeSet<&str> = schemas
                .iter()
                .filter(|schema| {
                    schema
                        .sections
                        .iter()
                        .any(|section| matches!(section.owner, Owner::Machine))
                })
                .filter_map(|schema| schema.machine_writer)
                .collect();
            assert!(
                declared.len() >= 3,
                "expected several writers: {declared:?}"
            );
            for writer in &declared {
                assert!(
                    legend.contains(writer),
                    "{locale:?}: legend omits the writer {writer:?}: {legend}"
                );
            }
            // The legend states one carve-out in prose — a concept's sources section belongs
            // to `backlinks-sync` even on a hand-authored page — so the concept format must
            // declare that same writer. Generated list and prose are two statements about one
            // fact, and nothing else would notice them disagreeing.
            let concept = schemas
                .iter()
                .find(|schema| schema.type_name == "concept")
                .expect("concept format present");
            assert_eq!(
                concept.machine_writer,
                Some("lore graph backlinks-sync"),
                "the generated writer list must agree with the legend's carve-out"
            );

            // And a format whose sections are all agent-written contributes no writer.
            for schema in &schemas {
                let machine = schema
                    .sections
                    .iter()
                    .any(|section| matches!(section.owner, Owner::Machine));
                assert_eq!(
                    machine,
                    schema.machine_writer.is_some(),
                    "{}: a machine section needs a writer and only a machine section has one",
                    schema.type_name
                );
            }
            assert!(legend.contains("`LLM` = an agent generates"), "{legend}");
            assert!(
                legend.contains("published by `lore queue apply`"),
                "{legend}"
            );
            assert!(
                legend.contains(&format!("`{sources}`")),
                "{locale:?}: legend names the localized sources heading: {legend}"
            );
        }
    }

    #[test]
    fn an_exploration_records_its_grounding_once() {
        // `grounded_concepts`/`grounded_documents` restated, as bare slugs, what the Grounding
        // section already holds as links — and links are the form with readers: citations come
        // from them (`backlinks-sync`), edges come from them (`scan`), and a merge repoints
        // them. Nothing ever read the arrays and no rewriter maintained them, so a merged
        // concept left them naming a page that no longer exists. One record, in the form that
        // is checked.
        let md = render_agents_md(
            Locale::En,
            &lk_core::config::VaultDirs::default(),
            false,
            Some("tasks.md"),
        );
        let section = md
            .split("\n## exploration ")
            .nth(1)
            .expect("exploration page format present")
            .split("\n## ")
            .next()
            .unwrap();
        assert!(
            !section.contains("grounded_"),
            "grounding is recorded as links, not as frontmatter slugs: {section}"
        );
    }

    #[test]
    fn exploration_has_no_machine_owned_section() {
        // No `lore` command renders an exploration page — it is authored whole by the
        // knowledge-synthesis skill that answers the question. A `machine` owner would tell
        // that author to leave the section for a pipeline that never runs, and Grounding is
        // where the page's links live: `backlinks-sync` reads exactly those forward links to
        // derive each cited concept's sources and `source_count`, so an empty Grounding costs
        // the page its entire contribution to the graph, silently and with nothing to repair it.
        let md = render_agents_md(
            Locale::En,
            &lk_core::config::VaultDirs::default(),
            false,
            Some("tasks.md"),
        );
        let section = md
            .split("\n## exploration ")
            .nth(1)
            .expect("exploration page format present")
            .split("\n## ")
            .next()
            .unwrap();
        assert!(
            !section.contains("| machine |"),
            "exploration sections have no machine writer: {section}"
        );
    }

    #[test]
    fn agents_md_contains_all_page_types() {
        let content = render_agents_md(
            Locale::Ko,
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        );
        for schema in page_schemas(
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        ) {
            assert!(
                content.contains(&format!("## {}", schema.type_name)),
                "missing page type: {}",
                schema.type_name
            );
        }
    }

    /// The generated page carries the `document_type` vocabulary, which is what lets every skill
    /// point at it instead of restating the values. A restatement is only detectable by a
    /// windowed word search, since `data` is an ordinary English word.
    #[test]
    fn agents_md_states_the_document_type_vocabulary() {
        let content = render_agents_md(
            Locale::Ko,
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        );
        for value in lk_core::document::DOCUMENT_TYPES {
            assert!(
                content.contains(&format!("`{value}`")),
                "AGENTS.md must state the `{value}` document type — every skill is told to read \
                 the vocabulary there rather than carry its own copy"
            );
        }
    }

    /// `AGENTS.md` tells an agent which frontmatter keys a page format carries, and the template
    /// is what actually renders them. Nothing compared the two, so renaming `source_url` to
    /// `source_uri` in the schema left every author instructed to write a key the vault never
    /// reads — and the schema's own tests, which check its output against itself, all passed.
    ///
    /// One format is exempt, for a stated reason rather than because it was inconvenient:
    /// `exploration` has no template at all — the page is authored through `/lore-wiki`, which
    /// is why the template was deleted. One other renders through Rust rather than a template
    /// and is held to the same property against the renderer that actually writes it.
    #[test]
    fn every_frontmatter_key_the_schema_advertises_is_one_a_template_renders() {
        const AUTHORED_NOT_RENDERED: &[&str] = &["exploration"];
        let templates =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../templates");
        let mut checked = 0;
        for schema in page_schemas(
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        ) {
            if AUTHORED_NOT_RENDERED.contains(&schema.type_name) {
                continue;
            }
            // The task board is rendered in Rust: its lines carry a machine-readable stamp a
            // template could write and could not read back, so one function owns both
            // directions. Same property, asked of the renderer that writes it.
            if schema.type_name == lk_task::BOARD_FORMAT {
                let page = lk_task::Board::empty()
                    .render(Locale::default(), jiff::civil::date(2026, 1, 1));
                for key in schema.frontmatter {
                    assert!(
                        page.contains(&format!("{key}:")),
                        "AGENTS.md advertises `{key}` on a task-board page, and \
                         `lk_task::Board::render` never writes it"
                    );
                    checked += 1;
                }
                continue;
            }
            // Daily pages render through the shared base; every other format has its own file.
            let file = if schema.type_name == "daily" {
                "_daily_base.md.jinja".to_string()
            } else {
                format!("{}.md.jinja", schema.type_name)
            };
            let path = templates.join(&file);
            let body = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{} renders through {file}: {e}", schema.type_name));
            for key in schema.frontmatter {
                assert!(
                    body.contains(&format!("{key}:")),
                    "AGENTS.md advertises `{key}` on a {} page, and {file} never renders it",
                    schema.type_name
                );
                checked += 1;
            }
        }
        assert!(checked > 0, "no schema frontmatter keys were compared");
    }

    /// Managed formats match the published page registry plus the generated schema guide.
    #[test]
    fn every_page_format_is_a_format_the_schema_registry_defines() {
        let mut declared: Vec<&str> = page_schemas(
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        )
        .iter()
        .map(|schema| schema.type_name)
        .chain([lk_core::vault_path::SCHEMA_FORMAT])
        .collect();
        declared.sort_unstable();
        let mut admitted = lk_core::vault_path::PAGE_FORMATS.to_vec();
        admitted.sort_unstable();
        assert_eq!(
            admitted, declared,
            "PAGE_FORMATS must be exactly the formats `lore schema` publishes plus the generated \
             meta-pages"
        );
    }

    #[test]
    fn agents_md_omits_personal_pages_when_module_absent() {
        // A domain-neutral vault (no `personal:` module) must not document page formats it
        // never produces — `lore schema` passes `personal = false` in that case.
        let content = render_agents_md(
            Locale::En,
            &lk_core::config::VaultDirs::default(),
            false,
            Some("tasks.md"),
        );
        for core in [
            "concept",
            "daily",
            "document",
            "exploration",
            "weekly-synthesis",
        ] {
            assert!(
                content.contains(&format!("## {core}")),
                "core page type must still be documented: {core}"
            );
        }
        for personal in [
            "work-log",
            "weekly-review",
            "monthly-review",
            "quarterly-review",
            "annual-review",
        ] {
            assert!(
                !content.contains(&format!("## {personal}")),
                "personal page type must be omitted when the module is absent: {personal}"
            );
        }
    }

    /// The wordings that ask which form a field has settled on — the judgment a copied name
    /// exists to avoid, and the shape the superseded rule took.
    ///
    /// A literal set, lowercased, and that is the whole of what it can do: it refuses the
    /// wording that regressed, never a fresh paraphrase of the same idea. What excludes a
    /// paraphrase is review, and saying otherwise here would be the overclaim that lets one
    /// through unread.
    fn superseded_naming_judgments() -> Vec<String> {
        use strum::IntoEnumIterator;
        [
            "the field actually uses".to_string(),
            "established {language}".to_string(),
        ]
        .into_iter()
        .chain(Locale::iter().map(|l| format!("established {}", l.english_name().to_lowercase())))
        .collect()
    }

    /// The two rules an extraction cannot get wrong without splitting a concept in two. A name
    /// chosen by judging what a field has settled on has no stable answer for the term a source
    /// is introducing, and one run answering it twice mints two pages; a rival looked for by
    /// reading the whole registry is a read that outgrows the session, and a convergence step
    /// that stops running fails silently.
    ///
    /// Each check is anchored to the paragraph that carries the rule rather than run over the
    /// document: a ban on a phrase is a proxy for a judgment no check can make, and over a
    /// whole document it fires on prose that merely contains the words — `transform the field`
    /// has nothing to do with which form a field settled on.
    #[test]
    fn the_naming_and_convergence_rules_survive_a_rewording() {
        use strum::IntoEnumIterator;
        for locale in Locale::iter() {
            let md = render_agents_md(
                locale,
                &lk_core::config::VaultDirs::default(),
                true,
                Some("tasks.md"),
            );
            let (_, section) = md
                .split_once("\n## Concept convergence\n")
                .expect("the spec carries the convergence contract");
            let composed = convergence_body(locale.english_name(), locale.strings());
            let banner = language_banner(locale.english_name());

            // The banner states the same rule the section states, earlier and in one
            // sentence, and it is the first naming statement an agent reads. Checking the
            // section alone left it free to say the opposite.
            assert!(
                md.lines().any(|line| line == banner),
                "{locale:?}: no line of the spec IS the language banner, so the first \
                 statement of the naming rule is not the one composed here"
            );

            // The section IS what `convergence_body` composes, not a text those lines appear
            // somewhere inside. Containment answers whether a rule is in there and nothing
            // about what was written beside it, and a clause appended to a rule reads as part
            // of the rule to every agent downstream. What this cannot do is judge the
            // composition: a line added to `convergence_body` satisfies it by construction,
            // and only the refused wordings below stand against that.
            assert_eq!(
                section,
                format!("{}\n", composed.join("\n")),
                "{locale:?}: the rendered section is not what `convergence_body` composes — \
                 prose was written into the render around the composed lines, where a reader \
                 takes it for part of the rule"
            );

            // The named rules are the rules only while the section is composed FROM them: a
            // paragraph written back inline leaves the constant intact for the checks below
            // to read while the vault reads something else.
            for (name, rule) in [
                ("TITLE_RULE", TITLE_RULE.to_string()),
                ("alias_rule", alias_rule(locale.english_name())),
            ] {
                assert!(
                    composed.contains(&rule),
                    "{locale:?}: no line of the contract is {name}, so the rule it states is \
                     not the rule this vault ships"
                );
            }
            assert!(
                TITLE_RULE.contains("COPIED"),
                "{locale:?}: the title rule no longer says a name is copied rather than composed"
            );
            assert!(
                alias_rule(locale.english_name()).contains("the material WRITES"),
                "{locale:?}: the alias rule no longer says an alias is a name the material \
                 writes, so a sentence adding one it does not write contradicts nothing"
            );

            // Over the WHOLE document, not the paragraphs that state the rule. Narrowing
            // this to the rule's own text is what left a style note elsewhere free to say
            // the opposite, and the document has no paragraph where the superseded judgment
            // would be right. Compared lowercased, since a sentence-initial capital is both
            // the only way such a phrase legitimately opens a sentence and the only way past
            // a case-sensitive check.
            //
            // What it costs, which is real: the spec can never write `established <its own
            // language>` in an innocent sense either — `a vault already authored in Korean`
            // rather than `an established Korean vault`; it cannot state its own
            // cross-language case by naming the languages, which is why step 1 says `a page
            // written from a source in another language` instead; and it cannot QUOTE the
            // superseded wording to warn a maintainer off restoring it, so that warning
            // lives in this comment and in the commit history rather than in the document.
            let document = md.to_lowercase();
            for judgment in superseded_naming_judgments() {
                assert!(
                    !document.contains(&judgment),
                    "{locale:?}: the spec says `{judgment}` somewhere, which asks which form \
                     a field settled on — the judgment a copied name exists to avoid"
                );
            }

            let convergence = composed.join("\n");
            assert!(
                convergence.contains("EVERY form"),
                "{locale:?}: convergence no longer asks the resolver for every form the \
                 material writes, so a page written in another language is unreachable from \
                 the one name an extraction happens to carry"
            );
            assert!(
                convergence.contains("`lore wiki search`"),
                "{locale:?}: convergence never names the bounded question, so the only way to \
                 find a rival is a read that grows with the vault"
            );
        }
    }

    /// The contract as an agent reads it, pinned so a change to it is a change someone saw.
    ///
    /// Ten rounds of review each found a reworded naming rule reaching this document, and
    /// what they have in common is not the wording — it is that nobody looked at the RENDERED
    /// text. Every other check here asks whether some sentence is present or absent; this one
    /// asks nothing and states a fact, so it catches the rewording none of those checks was
    /// written for, including the ones nobody has thought of yet. Its cost is the point:
    /// editing the contract fails until `cargo insta accept` records the new text, and that
    /// acceptance lands in the diff as the sentence an agent will read rather than as a change
    /// to a `format!` string.
    ///
    /// It does not replace the refused wordings: an accepted snapshot is silent, and the ban
    /// still fails.
    #[test]
    fn the_rendered_contract_is_the_one_that_was_read() {
        use strum::IntoEnumIterator;
        // Exhaustive because every conditional in `render_agents_md` and `page_schemas` only
        // ADDS — `if personal`, `if let Some(board)` — so each rendering is a superset of the
        // one below it. A future `else`, or prose written for the absent case, is a rendering
        // no case here enters, and it has to add one.
        for locale in Locale::iter() {
            for (scope, personal, board) in [
                ("personal-board", true, Some("tasks.md")),
                ("personal", true, None),
                ("core", false, None),
            ] {
                let md = render_agents_md(
                    locale,
                    &lk_core::config::VaultDirs::default(),
                    personal,
                    board,
                );
                // The generator stamp is the binary's version, which every release changes.
                // Left in, each release would fail every case and be accepted unread — the
                // habit this test exists to prevent. Anchored to the field it belongs to: a
                // substitution matched anywhere would blank whatever prose resembled it and
                // ship that unreviewed.
                let stamp = format!(
                    "{}: {}",
                    lk_core::frontmatter::field::GENERATOR,
                    generator()
                );
                let md = md.replace(
                    &stamp,
                    &format!("{}: lore <version>", lk_core::frontmatter::field::GENERATOR),
                );
                insta::assert_snapshot!(format!("agents-{}-{scope}", locale.tag()), md);
            }
        }
    }

    /// The contract is not the only copy the binary ships, and it is not the copy that names
    /// a concept. `processing-kinds.md` restates the naming rule for the drain session that
    /// writes concept pages, so a wording the spec refuses has to be refused there too — a
    /// judgment the spec cannot state and a skill can is the same regression by a shorter
    /// path to the page.
    #[test]
    fn no_shipped_skill_states_the_superseded_naming_rule() {
        let judgments = superseded_naming_judgments();
        for skill in lk_dist::skill_names() {
            for file in lk_dist::skill_files(skill) {
                let prose = file.contents.to_lowercase();
                for judgment in &judgments {
                    assert!(
                        !prose.contains(judgment),
                        "{skill}/{}: says `{judgment}`, which asks which form a field settled \
                         on — the judgment a copied name exists to avoid, refused in every \
                         artifact this binary ships",
                        file.relative
                    );
                }
            }
        }
    }

    /// The convergence rule lives in the contract alone. A skill that has an agent resolve a name
    /// sends it there, or that agent asks for the title it happens to hold and mints a second
    /// page for a concept the vault names in another form.
    #[test]
    fn every_skill_that_resolves_names_points_to_the_convergence_contract() {
        let mut resolving = 0;
        for skill in lk_dist::skill_names() {
            for file in lk_dist::skill_files(skill) {
                if !file.contents.contains("`lore resolve") {
                    continue;
                }
                resolving += 1;
                assert!(
                    file.contents.contains("§ Concept convergence"),
                    "{skill}/{}: has an agent resolve names without naming the contract that \
                     says which forms to ask for",
                    file.relative
                );
            }
        }
        assert!(
            resolving >= 2,
            "only {resolving} skill file(s) resolve names: the anchor stopped matching and this \
             test now guards nothing"
        );
    }

    #[test]
    fn agents_md_carries_concept_convergence() {
        // The convergence contract is part of the schema: agents that create concept
        // pages read it here, and its heading references must be the LOCALIZED
        // machine-owned headings, never hardcoded English.
        let ko = render_agents_md(
            Locale::Ko,
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        );
        assert!(ko.contains("## Concept convergence"));
        assert!(ko.contains("created-this-run"));
        assert!(ko.contains("`lore resolve`"));
        assert!(ko.contains("`lore wiki search`"));
        assert!(ko.contains("backlinks-sync"));

        let en = render_agents_md(
            Locale::En,
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        );
        assert!(en.contains("## Concept convergence"));

        // The section's machine-owned-heading references must be LOCALIZED, never
        // hardcoded English — the same difference-proof as
        // agents_md_headings_never_hardcoded, scoped to the convergence section.
        let ko_section = ko.split("## Concept convergence").nth(1).unwrap();
        assert!(ko_section.contains("`## 출처`"));
        assert!(!ko_section.contains("`## Sources`"));
        let en_section = en.split("## Concept convergence").nth(1).unwrap();
        assert!(en_section.contains("`## Sources`"));
        assert!(!en_section.contains("`## 출처`"));
    }

    #[test]
    fn agents_md_headings_never_hardcoded() {
        // The Ko and En outputs must produce different headings for the same section,
        // proving they come from locale.strings() and not hardcoded strings.
        let ko = render_agents_md(
            Locale::Ko,
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        );
        let en = render_agents_md(
            Locale::En,
            &lk_core::config::VaultDirs::default(),
            true,
            Some("tasks.md"),
        );
        // concept Synthesis section differs
        assert!(ko.contains("`## 핵심`"));
        assert!(en.contains("`## Synthesis`"));
        assert!(!ko.contains("`## Synthesis`"));
        assert!(!en.contains("`## 핵심`"));
        // exploration Question section differs
        assert!(ko.contains("`## 질문`"));
        assert!(en.contains("`## Question`"));
        assert!(!ko.contains("`## Question`"));
        assert!(!en.contains("`## 질문`"));
    }
}
