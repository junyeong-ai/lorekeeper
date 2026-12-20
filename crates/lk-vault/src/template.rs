use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use minijinja::{Environment, value::Serde};

use crate::VaultError;

pub type TemplateInputs = BTreeMap<String, Option<String>>;

/// Default templates, compiled into the binary. A user template directory overrides any
/// of these by name; otherwise these are used — so a binary-only install (no repo, no
/// templates dir) always has every template and never falls back to ad-hoc rendering.
const EMBEDDED: &[(&str, &str)] = &[
    (
        "_daily_base.md.jinja",
        include_str!("../../../templates/_daily_base.md.jinja"),
    ),
    (
        "annual-review.md.jinja",
        include_str!("../../../templates/annual-review.md.jinja"),
    ),
    (
        "concept.md.jinja",
        include_str!("../../../templates/concept.md.jinja"),
    ),
    (
        "confluence.md.jinja",
        include_str!("../../../templates/confluence.md.jinja"),
    ),
    (
        "document.md.jinja",
        include_str!("../../../templates/document.md.jinja"),
    ),
    (
        "gmail.md.jinja",
        include_str!("../../../templates/gmail.md.jinja"),
    ),
    (
        "google-calendar.md.jinja",
        include_str!("../../../templates/google-calendar.md.jinja"),
    ),
    (
        "jira.md.jinja",
        include_str!("../../../templates/jira.md.jinja"),
    ),
    (
        "monthly-review.md.jinja",
        include_str!("../../../templates/monthly-review.md.jinja"),
    ),
    (
        "quarterly-review.md.jinja",
        include_str!("../../../templates/quarterly-review.md.jinja"),
    ),
    (
        "rss.md.jinja",
        include_str!("../../../templates/rss.md.jinja"),
    ),
    (
        "slack-channel.md.jinja",
        include_str!("../../../templates/slack-channel.md.jinja"),
    ),
    (
        "slack-search.md.jinja",
        include_str!("../../../templates/slack-search.md.jinja"),
    ),
    (
        "tasks.md.jinja",
        include_str!("../../../templates/tasks.md.jinja"),
    ),
    (
        "weekly-review.md.jinja",
        include_str!("../../../templates/weekly-review.md.jinja"),
    ),
    (
        "weekly-synthesis.md.jinja",
        include_str!("../../../templates/weekly-synthesis.md.jinja"),
    ),
    (
        "work-log.md.jinja",
        include_str!("../../../templates/work-log.md.jinja"),
    ),
];

/// The template set compiled into the binary, as `(name, source)`.
///
/// Exposed so `lk-dist` can write the same bytes to the directory a `--template-dir` run
/// starts from. The set a render resolves against and the set a deploy writes are then one
/// embedding, so a customization can be compared to what it customized.
pub fn embedded_templates() -> &'static [(&'static str, &'static str)] {
    EMBEDDED
}

fn embedded(name: &str) -> Option<String> {
    EMBEDDED
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, src)| (*src).to_string())
}

pub struct TemplateEngine {
    env: Environment<'static>,
    user_dir: Option<PathBuf>,
    render_claim: Mutex<()>,
    requested: Arc<Mutex<Option<TemplateCapture>>>,
}

#[derive(Default)]
struct TemplateCapture {
    names: BTreeSet<String>,
    loaded: TemplateInputs,
    conflicted: bool,
}

impl TemplateCapture {
    fn observe_source(&mut self, name: &str, source: Option<&str>) -> Result<(), minijinja::Error> {
        let revision = source.map(|source| blake3::hash(source.as_bytes()).to_hex().to_string());
        if self
            .loaded
            .get(name)
            .is_some_and(|previous| previous != &revision)
        {
            self.conflicted = true;
            return Err(minijinja::Error::new(
                minijinja::ErrorKind::InvalidOperation,
                format!("template {name} changed during rendering"),
            ));
        }
        self.loaded.insert(name.into(), revision);
        Ok(())
    }
}

fn load_source(user_dir: Option<&Path>, name: &str) -> Result<Option<String>, minijinja::Error> {
    if let Some(dir) = user_dir {
        match std::fs::read_to_string(dir.join(name)) {
            Ok(source) => return Ok(Some(source)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(minijinja::Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    format!("read template {name}: {error}"),
                ));
            }
        }
    }
    Ok(embedded(name))
}

fn recipe_lock_error() -> std::io::Error {
    std::io::Error::other("template dependency capture was interrupted")
}

impl TemplateEngine {
    /// `user_dir: Some` overrides embedded templates per-file from that directory;
    /// `None` uses only the embedded defaults. There is no implicit directory search —
    /// the embedded copies are the source of truth.
    pub fn build(user_dir: Option<&Path>) -> Result<Self, VaultError> {
        let mut env = Environment::new();
        env.add_filter("markdown_text", crate::fragment::inline_text);
        env.add_filter(
            "markdown_fragment",
            crate::fragment::render_markdown_fragment,
        );
        env.add_filter("markdown_link", crate::fragment::link);
        let user_dir = user_dir.map(Path::to_path_buf);
        let dir = user_dir.clone();
        let requested: Arc<Mutex<Option<TemplateCapture>>> = Arc::new(Mutex::new(None));
        let observations = requested.clone();
        env.set_loader(move |name| {
            let source = load_source(dir.as_deref(), name)?;
            let mut active = observations.lock().map_err(|_| {
                minijinja::Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    recipe_lock_error().to_string(),
                )
            })?;
            if let Some(capture) = active.as_mut() {
                capture.observe_source(name, source.as_deref())?;
            }
            Ok(source)
        });
        let dependencies = requested.clone();
        env.set_path_join_callback(move |name, _| {
            if let Ok(mut active) = dependencies.lock()
                && let Some(capture) = active.as_mut()
            {
                capture.names.insert(name.to_owned());
            }
            name.into()
        });
        Ok(Self {
            env,
            user_dir,
            render_claim: Mutex::new(()),
            requested,
        })
    }

    pub fn render(
        &self,
        template_name: &str,
        context: &serde_json::Value,
    ) -> Result<String, VaultError> {
        let _claim = self.render_claim.lock().map_err(|_| recipe_lock_error())?;
        let tmpl = self.env.get_template(template_name)?;
        Ok(tmpl.render(Serde(context))?)
    }

    /// Record actual template lookups, including ignored missing alternatives.
    /// Cached includes still pass through the environment's path-join callback.
    pub fn render_with_inputs(
        &self,
        template_name: &str,
        context: &serde_json::Value,
    ) -> Result<(String, TemplateInputs), VaultError> {
        let _claim = self.render_claim.lock().map_err(|_| recipe_lock_error())?;
        *self.requested.lock().map_err(|_| recipe_lock_error())? = Some(TemplateCapture {
            names: BTreeSet::from([template_name.into()]),
            ..Default::default()
        });
        let rendered = self
            .env
            .get_template(template_name)
            .and_then(|template| template.render(Serde(context)));
        let mut capture = self
            .requested
            .lock()
            .map_err(|_| recipe_lock_error())?
            .take()
            .ok_or_else(recipe_lock_error)?;
        let rendered = rendered?;
        if capture.conflicted {
            return Err(
                std::io::Error::other("template dependencies changed during rendering").into(),
            );
        }
        let mut inputs = BTreeMap::new();
        for name in capture.names {
            let revision = match capture.loaded.remove(&name) {
                Some(observed) => observed,
                // A requested name with no loader observation came from the compiled cache.
                None => Some(
                    blake3::hash(self.env.get_template(&name)?.source().as_bytes())
                        .to_hex()
                        .to_string(),
                ),
            };
            inputs.insert(name, revision);
        }
        Ok((rendered, inputs))
    }

    /// Check fresh loader bytes rather than this environment's compiled cache.
    pub fn inputs_current(&self, inputs: &TemplateInputs) -> Result<bool, VaultError> {
        for (name, expected) in inputs {
            let revision = load_source(self.user_dir.as_deref(), name)?
                .map(|source| blake3::hash(source.as_bytes()).to_hex().to_string());
            if &revision != expected {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `Ok(true)` only if `name` exists as a USER-provided override file (not an
    /// embedded default) and parses; `Ok(false)` if there is no such user file; `Err`
    /// if the user file exists but fails to parse. A per-source daily override must
    /// come from the user dir — an embedded template basename (e.g. `document.md.jinja`)
    /// is selected explicitly by type, never matched as a `{source_id}.md.jinja`
    /// override, so a source id colliding with a built-in name can't hijack rendering.
    pub fn has_user_override(&self, name: &str) -> Result<bool, VaultError> {
        let Some(dir) = &self.user_dir else {
            return Ok(false);
        };
        if !lk_core::fs::is_file(dir.join(name)) {
            return Ok(false);
        }
        // Present as a user file — surface a parse error rather than silently ignoring it.
        match self.env.get_template(name) {
            Ok(_) => Ok(true),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_inputs_keep_missing_lookup_when_template_appears_during_render() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("entry"),
            "{% include 'optional' ignore missing %}{{ marker | create_optional }}",
        )
        .unwrap();
        let mut engine = TemplateEngine::build(Some(directory.path())).unwrap();
        let optional = directory.path().join("optional");
        engine
            .env
            .add_filter("create_optional", move |value: String| {
                std::fs::write(&optional, "appeared during render").unwrap();
                value
            });

        let (body, inputs) = engine
            .render_with_inputs("entry", &serde_json::json!({"marker": "after"}))
            .unwrap();
        assert_eq!(body, "after");
        assert!(directory.path().join("optional").exists());
        assert_eq!(inputs["optional"], None);
        assert!(!engine.inputs_current(&inputs).unwrap());
    }

    #[test]
    fn render_inputs_refuse_changed_loader_observations_and_clear_failed_capture() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("entry"),
            "{% include 'optional' ignore missing %}{{ marker | create_optional }}{% include 'optional' %}",
        )
        .unwrap();
        std::fs::write(directory.path().join("stable"), "stable").unwrap();
        let mut engine = TemplateEngine::build(Some(directory.path())).unwrap();
        let optional = directory.path().join("optional");
        engine
            .env
            .add_filter("create_optional", move |value: String| {
                std::fs::write(&optional, "appeared during render").unwrap();
                value
            });

        let error = engine
            .render_with_inputs("entry", &serde_json::json!({"marker": "after"}))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("optional changed during rendering")
        );
        assert!(engine.requested.lock().unwrap().is_none());
        let (body, inputs) = engine
            .render_with_inputs("stable", &serde_json::json!({}))
            .unwrap();
        assert_eq!(body, "stable");
        assert_eq!(
            inputs.keys().map(String::as_str).collect::<Vec<_>>(),
            ["stable"]
        );
        assert!(engine.inputs_current(&inputs).unwrap());
    }

    #[test]
    fn render_inputs_follow_cached_dynamic_includes_and_ignored_missing_templates() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("entry"),
            "{% include chosen %}{% include 'optional' ignore missing %}",
        )
        .unwrap();
        std::fs::write(directory.path().join("a"), "A").unwrap();
        std::fs::write(directory.path().join("b"), "B").unwrap();
        let engine = TemplateEngine::build(Some(directory.path())).unwrap();
        let a = serde_json::json!({"chosen": "a"});
        let b = serde_json::json!({"chosen": "b"});
        assert_eq!(engine.render("entry", &a).unwrap(), "A");
        let first = engine.render_with_inputs("entry", &a).unwrap();
        assert_eq!(first.0, "A");
        assert_eq!(engine.render_with_inputs("entry", &a).unwrap(), first);
        let second = engine.render_with_inputs("entry", &b).unwrap();
        assert_eq!(second.0, "B");
        assert_eq!(
            second.1.keys().map(String::as_str).collect::<Vec<_>>(),
            ["b", "entry", "optional"]
        );
        assert_eq!(second.1["optional"], None);
        std::fs::write(directory.path().join("a"), "different").unwrap();
        assert!(engine.inputs_current(&second.1).unwrap());
        assert!(!engine.inputs_current(&first.1).unwrap());
        std::fs::write(directory.path().join("optional"), "now present").unwrap();
        assert!(!engine.inputs_current(&second.1).unwrap());
    }

    #[test]
    fn render_inputs_include_inheritance_imports_and_recover_after_render_error() {
        let directory = tempfile::tempdir().unwrap();
        for (name, source) in [
            ("base", "{% block body %}{% endblock %}"),
            ("macros", "{% macro label() %}value{% endmacro %}"),
            (
                "entry",
                "{% extends 'base' %}{% block body %}{% from 'macros' import label %}{{ label() }}{% endblock %}",
            ),
            ("bad", "{% include 'missing' %}"),
        ] {
            std::fs::write(directory.path().join(name), source).unwrap();
        }
        let engine = TemplateEngine::build(Some(directory.path())).unwrap();
        assert!(
            engine
                .render_with_inputs("bad", &serde_json::json!({}))
                .is_err()
        );
        assert_eq!(
            engine.render("entry", &serde_json::json!({})).unwrap(),
            "value"
        );
        let (text, inputs) = engine
            .render_with_inputs("entry", &serde_json::json!({}))
            .unwrap();
        assert_eq!(text, "value");
        assert_eq!(
            inputs.keys().map(String::as_str).collect::<Vec<_>>(),
            ["base", "entry", "macros"]
        );
        assert!(engine.inputs_current(&inputs).unwrap());
        std::fs::remove_file(directory.path().join("macros")).unwrap();
        assert!(!engine.inputs_current(&inputs).unwrap());
    }

    #[test]
    fn recipe_capture_isolated_from_concurrent_ordinary_renders_and_fallback_errors() {
        let directory = tempfile::tempdir().unwrap();
        for (name, source) in [
            ("ordinary", "{% include 'a' %}"),
            ("recipe", "{% include ['missing', 'b'] %}"),
            ("a", "A"),
            ("b", "B"),
        ] {
            std::fs::write(directory.path().join(name), source).unwrap();
        }
        let engine = Arc::new(TemplateEngine::build(Some(directory.path())).unwrap());
        let ordinary = engine.clone();
        let worker = std::thread::spawn(move || {
            for _ in 0..32 {
                assert_eq!(
                    ordinary.render("ordinary", &serde_json::json!({})).unwrap(),
                    "A"
                );
            }
        });
        for _ in 0..32 {
            let (body, inputs) = engine
                .render_with_inputs("recipe", &serde_json::json!({}))
                .unwrap();
            assert_eq!(body, "B");
            assert_eq!(
                inputs.keys().map(String::as_str).collect::<Vec<_>>(),
                ["b", "missing", "recipe"]
            );
            assert_eq!(inputs["missing"], None);
        }
        worker.join().unwrap();
        std::fs::create_dir(directory.path().join("missing")).unwrap();
        let fresh = TemplateEngine::build(Some(directory.path())).unwrap();
        assert!(
            fresh
                .render_with_inputs("recipe", &serde_json::json!({}))
                .is_err()
        );
        assert_eq!(
            fresh
                .render_with_inputs("ordinary", &serde_json::json!({}))
                .unwrap()
                .0,
            "A"
        );
    }

    #[test]
    fn rendering_preserves_injected_text_and_line_endings() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("literal.md.jinja"), "{{ content }}").unwrap();
        let engine = TemplateEngine::build(Some(directory.path())).unwrap();
        for content in [
            "```python\nvalue = \"\"\"first\n\n\nsecond\"\"\"\n```\n",
            "<pre>\n# literal heading\n\n\ntext\n</pre>\n",
            "---\nnote: |\n  first\n\n\n  second\n---\n",
            "line one\r\n\r\n\r\nline two\r",
        ] {
            let context = serde_json::json!({"content": content});
            let rendered = engine.render("literal.md.jinja", &context).unwrap();
            assert_eq!(rendered, content);
            assert_eq!(
                engine.render("literal.md.jinja", &context).unwrap(),
                rendered
            );
        }
    }

    #[test]
    fn daily_templates_preserve_literal_source_and_semantic_code() {
        let engine = TemplateEngine::build(None).unwrap();
        let code = "value = \"\"\"first\n\n\nsecond\"\"\"\n";
        let body = format!(
            "```python\n{code}```\n\n<pre>\n# literal heading\n\n\ntext\n</pre>\n\n   <div>\nIndented source.\n</div>\n"
        );
        let summary = format!("```python\n{code}```");
        let i18n = serde_json::to_value(lk_core::i18n::Locale::En.strings()).unwrap();
        let mut context = daily_context(&i18n);
        context["events"][0]["body"] = body.into();
        context["summary"] = summary.clone().into();
        for (name, source) in EMBEDDED {
            if !source.contains(DAILY_BASE) {
                continue;
            }
            let output = engine.render(name, &context).unwrap();
            assert!(output.contains(code), "{name}: {output}");
            assert!(output.contains("<pre>\n# literal heading\n\n\ntext\n</pre>"));
            assert!(output.contains("   <div>\nIndented source.\n</div>\n"));
            assert_eq!(
                crate::section_body(&output, "Summary").unwrap().trim(),
                summary,
                "{name}: {output}"
            );
            assert_eq!(engine.render(name, &context).unwrap(), output);
        }
    }

    /// Page templates the pipeline renders by name, as opposed to the per-source ones a
    /// `SourceType` descriptor selects.
    const RENDERED_BY_NAME: &[&str] = &[
        "concept.md.jinja",
        "document.md.jinja",
        "work-log.md.jinja",
        "weekly-synthesis.md.jinja",
        "weekly-review.md.jinja",
        "monthly-review.md.jinja",
        "quarterly-review.md.jinja",
        "annual-review.md.jinja",
    ];

    #[test]
    fn concept_and_document_addresses_round_trip_through_native_frontmatter() {
        let engine = TemplateEngine::build(None).unwrap();
        let i18n = serde_json::to_value(lk_core::i18n::Locale::En.strings()).unwrap();
        let title = "주제: \"인용\"\n\n## Summary\n\n둘째 줄";
        for address in [
            "AI: Agents/owner",
            "지식/소유자",
            "quoted \"folder\"/owner's [draft] #1",
            "line\nbreak/owner",
            "null",
            "[draft]",
        ] {
            let context = serde_json::json!({
                "slug": address,
                "name": title,
                "title": title,
                "aliases": [title],
                "category": "ai-ml",
                "first_seen": "2026-10-19",
                "last_seen": "2026-10-19",
                "created": "2026-10-19",
                "updated": "2026-10-19",
                "source_count": 0,
                "document_type": "markdown",
                "tags": ["document"],
                "summary": "Summary.",
                "content": "Body.",
                "concepts": [],
                "extract_concepts": false,
                "llm_inputs": {"summary": "hash"},
                "i18n": i18n,
            });
            for template in ["concept.md.jinja", "document.md.jinja"] {
                let output = engine.render(template, &context).unwrap();
                let page = lk_core::frontmatter::parse_page(&output)
                    .unwrap_or_else(|error| panic!("{template}, {address:?}: {error}\n{output}"));
                assert_eq!(
                    page.frontmatter.get("id").and_then(|value| value.as_str()),
                    Some(address),
                    "{template}: address must remain an exact string"
                );
                assert_eq!(
                    page.frontmatter
                        .get("title")
                        .and_then(|value| value.as_str()),
                    Some(title)
                );
                let headings = pulldown_cmark::Parser::new(&page.body)
                    .filter(|event| {
                        matches!(
                            event,
                            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Heading {
                                level: pulldown_cmark::HeadingLevel::H2,
                                ..
                            })
                        )
                    })
                    .count();
                assert_eq!(
                    headings,
                    if template == "concept.md.jinja" { 3 } else { 2 },
                    "{output}"
                );
            }
        }
    }

    #[test]
    fn daily_source_addresses_round_trip_through_native_frontmatter() {
        let engine = TemplateEngine::build(None).unwrap();
        let i18n = serde_json::to_value(lk_core::i18n::Locale::En.strings()).unwrap();
        for source in [
            "AI: Agents",
            "수집 \"원본\"",
            "line\nbreak",
            "null",
            "[draft]",
        ] {
            let mut context = daily_context(&i18n);
            context["source_id"] = source.into();
            let output = engine.render("rss.md.jinja", &context).unwrap();
            let page = lk_core::frontmatter::parse_page(&output)
                .unwrap_or_else(|error| panic!("{source:?}: {error}\n{output}"));
            assert_eq!(
                page.frontmatter.get("id").and_then(|value| value.as_str()),
                Some(format!("{source}-2026-06-14").as_str())
            );
            assert_eq!(
                page.frontmatter
                    .get("source")
                    .and_then(|value| value.as_str()),
                Some(source)
            );
        }
    }

    /// Every embedded template must be reachable by some renderer: a `SourceType` default, a
    /// `RENDERED_BY_NAME` entry, or a `_`-prefixed partial that daily templates extend. One
    /// that is reachable by none cannot be rendered at all, yet still reads as a machine
    /// writer to anyone documenting the page format — which is exactly how the exploration
    /// format came to advertise a machine-owned Grounding section that no command fills.
    #[test]
    fn every_embedded_template_has_a_renderer() {
        use strum::IntoEnumIterator;
        let mut reachable: std::collections::HashSet<&str> =
            RENDERED_BY_NAME.iter().copied().collect();
        for st in lk_core::config::SourceType::iter() {
            reachable.insert(st.descriptor().default_template);
        }
        for (name, _) in EMBEDDED {
            assert!(
                name.starts_with('_') || reachable.contains(name),
                "{name} is embedded but no renderer names it"
            );
        }
        for name in RENDERED_BY_NAME {
            assert!(
                EMBEDDED.iter().any(|(n, _)| n == name),
                "{name} is rendered by name but not embedded"
            );
        }
    }

    /// Every `SourceType`'s `descriptor().default_template` must be an embedded template.
    /// Adding a source type is compiler-forced everywhere EXCEPT here — the template file
    /// and its `EMBEDDED` entry — so a missing one would otherwise only surface as a render
    /// failure at runtime. Iterating `SourceType` (not a hand-list) keeps this drift-proof.
    #[test]
    fn every_source_type_default_template_is_embedded() {
        use strum::IntoEnumIterator;
        let engine = TemplateEngine::build(None).unwrap();
        for st in lk_core::config::SourceType::iter() {
            let name = st.descriptor().default_template;
            assert!(
                EMBEDDED.iter().any(|(n, _)| *n == name),
                "{st:?}: default_template {name:?} is not in EMBEDDED"
            );
            engine
                .env
                .get_template(name)
                .unwrap_or_else(|e| panic!("{st:?}: default_template {name:?} unresolved: {e}"));
        }
    }

    /// Every daily template extends `_daily_base.md.jinja` via blocks, so a typo in any
    /// child's `{% block %}` (or the base's `self.title()` wiring) only surfaces at render
    /// time. Render each with a representative context to catch inheritance breakage —
    /// the integration tests otherwise only exercise the Gmail and RSS templates.
    ///
    /// Which templates those are is derived by partitioning `EMBEDDED`, because a hand-written
    /// list of the daily children silently omitted `confluence.md.jinja`: renaming its
    /// `{% block title %}` left every Confluence page taking the base's generic summary title
    /// in both its frontmatter and its heading, and the whole suite passed. [`NOT_DAILY`] is
    /// the other half of the partition, so a template added to either side must be accounted
    /// for in one of them.
    /// The template every daily child extends, named once so both tests below select by it.
    const DAILY_BASE: &str = "_daily_base.md.jinja";

    /// A representative render context for a daily page, with `i18n` supplied by the caller so a
    /// locale-sensitive assertion can vary it.
    fn daily_context(i18n: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "source_id": "s",
            "date": "2026-06-14",
            "labels": ["x"],
            "event_count": 1,
            "events": [{"title": "T", "body": "B", "author": "a", "url": "https://x"}],
            "summary": "sum",
            "concepts": ["- [C1](../../wiki/concepts/c1.md)", "- [C2](../../wiki/concepts/c2.md)"],
            "extract_concepts": true,
            "highlights": [{"label": "HL", "items": [{"subject": "Subj", "sender": "me"}]}],
            "i18n": i18n,
            "llm_inputs": {"summary": "h1", "refine_events": "h2"},
        })
    }

    #[test]
    fn every_daily_template_renders_with_expected_frontmatter() {
        let engine = TemplateEngine::build(None).unwrap();
        let i18n = serde_json::to_value(lk_core::i18n::Locale::En.strings()).unwrap();
        let context = daily_context(&i18n);

        // The daily-page frontmatter contract — kept in lockstep with lk-cli schema.rs's
        // "daily" page type and lk-pipeline render.rs. A child that drifts the base
        // frontmatter (adds/drops a key) fails here.
        let expected_keys = [
            "id:",
            "type: daily",
            "title:",
            "created:",
            "labels:",
            "source:",
            "event_count:",
        ];

        let mut rendered = 0;
        for (name, _) in EMBEDDED {
            // A partial is rendered only through its children, and the standalone page formats
            // take a different context entirely.
            if name.starts_with('_') || NOT_DAILY.contains(name) {
                continue;
            }
            rendered += 1;
            let out = engine
                .render(name, &context)
                .unwrap_or_else(|e| panic!("{name} failed to render: {e}"));

            assert!(
                out.starts_with("---\n"),
                "{name}: missing frontmatter:\n{out}"
            );
            for key in expected_keys {
                assert!(
                    out.contains(key),
                    "{name}: frontmatter missing `{key}`:\n{out}"
                );
            }
            // Each child names the page after its own source; the base's `{% block title %}`
            // default is the generic summary word, which is what renders when a child's block
            // is misspelled. The key is still present then, so only comparing against the
            // default catches it — in the frontmatter and, through `self.title()`, the heading.
            let generic = format!(
                "title: \"{} 2026-06-14\"",
                lk_core::i18n::Locale::En.strings().summary
            );
            assert!(
                !out.contains(&generic),
                "{name}: the child's `title` block did not apply, so the base default \
                 rendered:\n{out}"
            );
            assert!(
                out.contains(&format!(
                    "## {}",
                    lk_core::i18n::Locale::En.strings().summary
                )),
                "{name}: missing summary heading:\n{out}"
            );
            // The concept list is a TIGHT markdown list (no blank line between entries) —
            // uniform across all daily templates via the shared base loop. Entries arrive
            // FULLY prerendered including their bullet (`render::concept_links`), because the
            // section has a second writer — `lore queue apply` — and a bullet stated here as
            // well would be a second answer to what a citation looks like.
            assert!(
                out.contains(
                    "- [C1](../../wiki/concepts/c1.md)\n- [C2](../../wiki/concepts/c2.md)"
                ),
                "{name}: concept links must render as a tight list:\n{out}"
            );
            assert_eq!(
                out.matches("### T").count(),
                1,
                "{name}: event rendered the wrong number of times:\n{out}"
            );
        }
        assert_eq!(
            rendered,
            EMBEDDED
                .iter()
                .filter(|(name, source)| !name.starts_with('_') && source.contains(DAILY_BASE))
                .count(),
            "the partition must select exactly the templates that extend the daily base"
        );
    }

    /// The heading a source's events land under is decided twice: the template renders
    /// `{% block items_heading %}`, and the pipeline computes
    /// `descriptor().item_kind.heading(strings)` to tell the drain which section to fill. Nothing
    /// compared them, so misspelling the block name in `slack-channel.md.jinja` left the page
    /// headed "Key Events" while the queued task named "Key Messages" — a section the page does
    /// not have, which is semantic work dropped or re-enqueued forever, with the whole suite green.
    ///
    /// Driven by `SourceType`, so a new source type is covered by existing.
    #[test]
    fn every_source_renders_the_events_heading_its_pipeline_will_look_for() {
        use strum::IntoEnumIterator;

        let engine = TemplateEngine::build(None).unwrap();
        for locale in lk_core::i18n::Locale::ALL {
            let strings = locale.strings();
            let context = daily_context(&serde_json::to_value(strings).unwrap());
            for source_type in lk_core::config::SourceType::iter() {
                let name = source_type.descriptor().default_template;
                if !EMBEDDED
                    .iter()
                    .any(|(candidate, source)| *candidate == name && source.contains(DAILY_BASE))
                {
                    continue;
                }
                let out = engine
                    .render(name, &context)
                    .unwrap_or_else(|e| panic!("{name} failed to render: {e}"));
                let expected = source_type.descriptor().item_kind.heading(strings);
                assert!(
                    out.contains(&format!("## {expected}")),
                    "{source_type} renders no `## {expected}` heading, which is the section its \
                     queued refine-events task names:\n{out}"
                );
            }
        }
    }

    /// The embedded templates that are NOT daily children: each renders from its own context,
    /// so the daily loop above would fail on them. Naming them rather than naming the daily
    /// children means a new daily template joins that loop by default, and a new standalone
    /// page format has to be admitted here deliberately.
    const NOT_DAILY: [&str; 8] = [
        "annual-review.md.jinja",
        "concept.md.jinja",
        "document.md.jinja",
        "monthly-review.md.jinja",
        "quarterly-review.md.jinja",
        "weekly-review.md.jinja",
        "weekly-synthesis.md.jinja",
        "work-log.md.jinja",
    ];

    /// A document page carries the same second-writer section as a daily page, through its own
    /// template rather than the shared base — so the daily loop above proves nothing about it,
    /// and a bullet restated here would double every citation on every document page with no
    /// test to notice.
    #[test]
    fn a_document_renders_its_concept_links_exactly_as_a_daily_page_does() {
        let engine = TemplateEngine::build(None).unwrap();
        let i18n = serde_json::to_value(lk_core::i18n::Locale::En.strings()).unwrap();
        let out = engine
            .render(
                "document.md.jinja",
                &serde_json::json!({
                    "slug": "d",
                    "title": "D",
                    "created": "2026-06-14",
                    "updated": "2026-06-14",
                    "document_type": "note",
                    "tags": ["document"],
                    "summary": "sum",
                    "content": "body",
                    "concepts": ["- [C1](../concepts/c1.md)", "- [C2](../concepts/c2.md)"],
                    "extract_concepts": true,
                    "i18n": i18n,
                    "llm_inputs": {"summary": "h1", "concepts": "h2"},
                }),
            )
            .expect("document.md.jinja renders");
        assert!(
            out.contains("- [C1](../concepts/c1.md)\n- [C2](../concepts/c2.md)"),
            "concept links must render as a tight list of the prerendered entries:\n{out}"
        );
    }

    /// A configured highlight renders ABOVE the event list on any daily source — the loop
    /// lives in the shared base, no longer a Gmail special-case.
    #[test]
    fn highlights_render_on_any_daily_source_from_the_base() {
        let engine = TemplateEngine::build(None).unwrap();
        let i18n = serde_json::to_value(lk_core::i18n::Locale::En.strings()).unwrap();
        let context = serde_json::json!({
            "source_id": "s",
            "date": "2026-06-14",
            "labels": [],
            "event_count": 1,
            "events": [{"title": "T", "body": "B", "author": null, "url": null}],
            "summary": "sum",
            "concepts": [],
            "extract_concepts": false,
            "highlights": [{"label": "Action Required", "items": [{"subject": "Ship it", "sender": "a@b"}]}],
            "i18n": i18n,
            "llm_inputs": {"summary": "h1", "refine_events": "h2"},
        });
        // jira (a non-Gmail source) proves highlights are a base feature.
        let out = engine.render("jira.md.jinja", &context).unwrap();
        assert!(
            out.contains("## Action Required"),
            "highlight section missing:\n{out}"
        );
        assert!(
            out.contains("- **Ship it** — a@b"),
            "highlight item missing:\n{out}"
        );
    }
}
