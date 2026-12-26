use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod agenda;
mod audit;
pub mod brief;
pub mod config;
pub mod doctor;
pub mod document_identity;
pub(crate) mod drift;
#[cfg(unix)]
mod execution;
pub mod extract;
pub mod fetch;
pub mod graph;
pub mod health;
pub mod ingest;
pub mod init;
pub mod input;
pub mod installation;
pub mod maintenance;
pub mod performance;
mod private_directory;
mod publication;
pub mod queue;
pub mod resolve;
pub mod run;
pub mod schedule;
pub mod schema;
pub mod status;
pub mod synthesis;
pub mod task;
pub mod validate;
pub mod wiki;
pub mod work;
pub mod workflow;

/// `error` as a report its handlers can still downcast to the error's own type.
/// `IntoDiagnostic::into_diagnostic`, `Report::from_err` and `miette!` keep only the message,
/// so a library error whose variant decides handling (input drift in `GraphError` or
/// `VaultError`) converts here.
pub(crate) fn typed_error<E>(error: E) -> miette::Report
where
    E: std::fmt::Display + std::fmt::Debug + Send + Sync + 'static,
{
    miette::Report::msg(error)
}

pub struct GlobalOptions {
    pub config: Option<PathBuf>,
    pub template_dir: Option<PathBuf>,
}

#[derive(Clone)]
pub(super) enum ConfigurationPin {
    Absent,
    Loaded { path: PathBuf, revision: String },
}

impl ConfigurationPin {
    pub fn from_loaded(path: PathBuf, revision: String) -> Self {
        Self::Loaded { path, revision }
    }

    pub fn validate(&self) -> miette::Result<()> {
        workflow::validate_context()?;
        let Self::Loaded { path, revision } = self else {
            return Ok(());
        };
        let selected = lk_core::fs::canonicalize(path)
            .map_err(|error| miette::miette!("selected configuration is unavailable: {error}"))?;
        if selected != *path {
            return Err(miette::miette!("selected configuration path changed"));
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|error| miette::miette!("selected configuration is unavailable: {error}"))?;
        if lk_core::concept::file_revision(&raw) != *revision {
            return Err(miette::miette!(
                "selected configuration changed during the job; unfinished work is retained"
            ));
        }
        Ok(())
    }
}

pub fn find_config(opts: &GlobalOptions) -> miette::Result<PathBuf> {
    find_optional_config(opts)?.ok_or_else(|| {
        let create = match xdg_config_path() {
            Some(user) => format!("./config.yaml or {}", user.display()),
            None => "./config.yaml".to_string(),
        };
        miette::miette!(
            "No config found. Create {create} \
             (copy config.starter.yaml; config.example.yaml lists optional sources), \
             or pass --config / set LORE_CONFIG."
        )
    })
}

/// `None` means neither an explicit selection nor a discovered config exists. Errors
/// finding/reading a selected path are never absence, including dangling symlinks.
pub(crate) fn find_optional_config(opts: &GlobalOptions) -> miette::Result<Option<PathBuf>> {
    let Some(path) = locate_config(opts)? else {
        return Ok(None);
    };
    // Canonicalize at this single I/O boundary so the returned path is always absolute
    // (and symlink-resolved). `Config::load` resolves a relative `vault.root` against the
    // config file's parent dir; an absolute parent makes the vault root — and every path
    // derived from it, in every crate — independent of the process CWD by construction,
    // so no downstream consumer has to reason about CWD. lk-core stays pure (no `current_dir`).
    lk_core::fs::canonicalize(&path)
        .map(Some)
        .map_err(|e| miette::miette!("resolve config path {}: {e}", path.display()))
}

/// Locate the config file (possibly as a relative path); `find_config` absolutizes it.
fn locate_config(opts: &GlobalOptions) -> miette::Result<Option<PathBuf>> {
    if let Some(p) = opts.config.as_ref() {
        // Explicit selection remains selection even when the path cannot be resolved.
        return Ok(Some(p.clone()));
    }
    // Project/dev checkout: config next to the working directory.
    // Binary-only install (no repo): the standard XDG config location. A vault-relative
    // path can't be auto-discovered — the vault path itself lives inside the config.
    for path in std::iter::once(PathBuf::from("config.yaml")).chain(xdg_config_path()) {
        match lk_core::fs::symlink_metadata(&path) {
            Ok(_) => return Ok(Some(path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(miette::miette!(
                    "inspect config path {}: {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(None)
}

/// `$XDG_CONFIG_HOME/lorekeeper/config.yaml`, falling back to `~/.config/lorekeeper/...`.
/// On Windows (no `HOME`) it falls back to `%USERPROFILE%\.config\lorekeeper\...` so a
/// binary-only install auto-discovers its config there too — ONE config-location convention
/// across platforms (install.ps1 drops config.example.yaml into the same dir to match).
fn xdg_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("lorekeeper").join("config.yaml"))
}

pub fn load_config(path: &Path) -> miette::Result<lk_core::config::Config> {
    load_config_with_revision(path).map(|(config, _)| config)
}

pub(super) const CONFIG_REVISION_ENV: &str = "LORE_CONFIG_REVISION";
pub(super) const EXECUTION_PROFILE_ENV: &str = "LORE_EXECUTION_PROFILE";

/// The selected configuration and the pin its writers' sessions revalidate before publishing.
pub(super) fn load_pinned_config(
    opts: &GlobalOptions,
) -> miette::Result<(lk_core::config::Config, ConfigurationPin)> {
    let path = find_config(opts)?;
    let (config, revision) = load_config_with_revision(&path)?;
    Ok((config, ConfigurationPin::from_loaded(path, revision)))
}

pub(super) fn load_config_with_revision(
    path: &Path,
) -> miette::Result<(lk_core::config::Config, String)> {
    let mut loaded =
        lk_core::config::Config::load_with_revision(path).map_err(|e| miette::miette!("{e}"))?;
    match std::env::var(CONFIG_REVISION_ENV) {
        Ok(expected) => {
            let selected = std::env::var_os("LORE_CONFIG").map(PathBuf::from);
            if loaded.1 != expected || selected.as_deref() != Some(path) {
                return Err(miette::miette!(
                    "selected configuration changed during the workflow; unfinished work is retained; start a new workflow with the intended configuration"
                ));
            }
        }
        Err(std::env::VarError::NotPresent) => {}
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(miette::miette!("invalid workflow configuration revision"));
        }
    }
    match std::env::var(EXECUTION_PROFILE_ENV) {
        Ok(name) => loaded
            .0
            .execution
            .select_profile(&name)
            .map_err(|error| miette::miette!("{error}"))?,
        Err(std::env::VarError::NotPresent) => {}
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(miette::miette!("invalid execution profile context"));
        }
    }
    loaded.0.vault.root = workflow::bind_root(loaded.0.vault.root_path())?;
    Ok(loaded)
}

/// A resolved vault root plus the config that governs it — the single source for every
/// command that takes a `--root` override (`wiki`, `schema`, `graph`).
pub(crate) struct RootConfig {
    /// The effective vault root (the `--root` override, or `vault.root` from config).
    pub root: PathBuf,
    /// `None` ONLY when an explicit `--root` was given AND no config file exists at all
    /// (binary-only use: run on the root with defaults). A config that EXISTS but fails to
    /// parse/validate propagates the error instead of silently degrading to defaults —
    /// otherwise a typo'd config would make the command read/write the WRONG dirs/locale.
    pub config: Option<lk_core::config::Config>,
    pub pin: ConfigurationPin,
}

/// Resolve `(root, config)` for a `--root`-capable command. The ONE place the override
/// semantics live, so every such command behaves identically: an explicit `--root` runs
/// even without a config (defaults fill in), a present config always drives dirs/locale/etc.
/// even under `--root` (only the root is overridden), and a present-but-broken config fails
/// loudly. Without `--root`, a config is mandatory and its `vault.root` is used.
pub(crate) fn resolve_root_config(
    opts: &GlobalOptions,
    root_override: Option<PathBuf>,
) -> miette::Result<RootConfig> {
    let override_root = root_override.map(resolve_root_override).transpose()?;
    let selected = if override_root.is_some() {
        find_optional_config(opts)?
    } else {
        Some(find_config(opts)?)
    };
    let (config, pin) = match selected {
        Some(path) => {
            let (config, revision) = load_config_with_revision(&path)?;
            (Some(config), ConfigurationPin::from_loaded(path, revision))
        }
        None => (None, ConfigurationPin::Absent),
    };
    let root = match override_root {
        Some(root) => root,
        None => config
            .as_ref()
            .expect("mandatory config was loaded")
            .vault
            .root_path(),
    };
    let root = workflow::bind_root(root)?;
    Ok(RootConfig { root, config, pin })
}

/// Whether a vault is there to read. A path that cannot be examined is reported by the command
/// that reads it.
pub(crate) fn vault_exists(root: &Path) -> bool {
    lk_core::fs::try_exists(root).unwrap_or(true)
}

/// Refuse a vault that is not there. Only `lore schema` starts one: any other command that did
/// would answer a moved vault or an unmounted volume with an empty one, and collect and pay for
/// everything again.
pub(crate) fn require_vault(root: &Path) -> miette::Result<()> {
    if vault_exists(root) {
        return Ok(());
    }
    Err(miette::miette!(
        "no vault at {}. If it moved, set `vault.root` in config.yaml to its folder; run `lore schema` only to start a new vault there",
        root.display()
    ))
}

/// Spell a `--root` the way `vault.root` is spelled, against the process CWD.
///
/// The flag is typed in a shell, so it arrives with a shell's conventions and none of them
/// applied: a quoted `~/vault` — which is what a script variable always produces — created a
/// directory literally named `~`, and a relative `--root rel` made `lore config schema-path`
/// print a relative path into a contract the skills pass from one command to the next.
pub(crate) fn resolve_root_override(root: PathBuf) -> miette::Result<PathBuf> {
    let cwd = std::env::current_dir().map_err(|e| {
        miette::miette!("--root is relative and the working directory is unknown: {e}")
    })?;
    Ok(lk_core::config::resolve_vault_root(&root, &cwd))
}

/// Atomically write `contents` to an absolute `path` from an async command handler.
/// Routes through the single `lk_core::fs::write_atomic` (temp + fsync + rename) on the
/// blocking pool — so command-level full-file rewrites (the ingest log, AGENTS.md) get the
/// same durability/atomicity as every other writer, never a torn `tokio::fs::write`.
pub(crate) async fn write_atomic(path: PathBuf, contents: Vec<u8>) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || lk_core::fs::write_atomic(&path, &contents, None))
        .await
        .map_err(std::io::Error::other)?
}

pub fn build_llm_client(
    config: &lk_core::config::Config,
    vault_root: &Path,
) -> miette::Result<Arc<dyn lk_queue::LlmClient>> {
    Ok(build_llm_client_for(config.llm.provider, vault_root))
}

/// The client a provider names. Split from [`build_llm_client`] because `lore graph` resolves
/// its own configuration and holds no `Config` — the provider is the only part of it that
/// decides where deferred work goes.
pub fn build_llm_client_for(
    provider: lk_core::config::LlmProvider,
    vault_root: &Path,
) -> Arc<dyn lk_queue::LlmClient> {
    match provider {
        lk_core::config::LlmProvider::Queue => {
            let queue_dir = vault_root.join(".lorekeeper").join("queue");
            Arc::new(lk_queue::QueueLlmClient::new(queue_dir))
        }
        lk_core::config::LlmProvider::Noop => Arc::new(lk_queue::NoopLlmClient),
    }
}

/// Say that a concept page was minted beside one that already answers to a name it claimed.
///
/// Printed by whoever WROTE the page, in the same step: both pages the merge names are on
/// disk by then, and a report made once at the end of a batch loses every refusal whose page
/// was written before a later failure — the retry finds those established and records
/// nothing, so the only moment it was knowable has passed. Reported rather than gated:
/// folding two concept pages is a judgment, and the page is materialized either way.
pub fn report_refusals(page: &lk_pipeline::RenderResult, dry_run: bool) {
    for refused in &page.refused {
        let (alias, owner, minted) = (&refused.alias, &refused.owner, &refused.minted);
        if dry_run {
            eprintln!(
                "[dry-run] `{alias}` already answers to `{owner}`, so `{minted}` would be \
                 minted beside it"
            );
        } else {
            eprintln!(
                "! `{alias}` already answers to `{owner}`, so `{minted}` was minted beside \
                 it — compare both concepts and their evidence, then preview with \
                 `lore graph merge {minted} {owner} --dry-run`"
            );
        }
    }
}

/// Pad `text` to `width` COLUMNS, not to `width` characters.
///
/// Rust's `{:<n}` counts `char`s, and a Hangul syllable, a CJK ideograph, a kana and an emoji
/// each occupy two columns in every terminal — so a Korean vault's every list came out ragged,
/// with the annotation column landing wherever the titles happened to end. Measured through
/// UAX#11 rather than a range table written here: "which characters are wide" is a Unicode
/// question that gains a few answers per release, and a table copied into this repository would
/// be right on the day it was written.
///
/// Over-long text is returned whole rather than cut. A truncated title is a title someone
/// cannot search for, and a line that runs past the column is legible in a way a clipped one is
/// not — the column exists to align the common case, not to enforce a width.
pub fn pad(text: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let used = UnicodeWidthStr::width(text);
    format!("{text}{}", " ".repeat(width.saturating_sub(used)))
}

pub fn parse_date(
    s: Option<&str>,
    fallback: jiff::civil::Date,
) -> miette::Result<jiff::civil::Date> {
    let Some(s) = s else {
        return Ok(fallback);
    };
    // These name a day relative to the VAULT's, which is the only zone any date in this tool is
    // derived in. A script computing one instead — `date -v-1d` — answers in the machine's zone,
    // and on a host an hour the other side of `vault.timezone` that is a different day: the
    // scheduled close then declares a day that never ended, and the declared day is the very key
    // that stops one ended day being closed twice.
    //
    // All three words, because the commands taking a day point in both directions: `--closing`
    // names a day that ENDED, while `--due` and `--until` name one ahead, and a vocabulary
    // holding only the backward half left the forward flags unable to say the one word they
    // need — while guarding nothing, since the same future day was always writable as a literal.
    // What a day must be is stated where that command's meaning lives, which is where a reason
    // can be given: `rollover` refuses a day that has not ended and says so.
    match s {
        "today" => Ok(fallback),
        "yesterday" => fallback
            .yesterday()
            .map_err(|e| miette::miette!("{fallback} has no predecessor: {e}")),
        "tomorrow" => fallback
            .tomorrow()
            .map_err(|e| miette::miette!("{fallback} has no successor: {e}")),
        _ => s.parse::<jiff::civil::Date>().map_err(|e| {
            miette::miette!(
                "invalid date '{s}' ({e}) — expected YYYY-MM-DD, `today`, `yesterday` or \
                 `tomorrow`"
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// The words name a day relative to the one the caller resolved in `vault.timezone`, which
    /// is what takes a shell's `date -v-1d` — answering in the machine's zone — out of the
    /// scheduled day-close. All three of them: the commands taking a day point in both
    /// directions, and a bound belongs to the command that has a reason to give for it.
    #[test]
    fn a_day_is_named_relative_to_the_vaults_own() {
        let today = jiff::civil::date(2026, 3, 1);
        assert_eq!(parse_date(None, today).unwrap(), today);
        assert_eq!(parse_date(Some("today"), today).unwrap(), today);
        assert_eq!(
            parse_date(Some("yesterday"), today).unwrap(),
            jiff::civil::date(2026, 2, 28)
        );
        assert_eq!(
            parse_date(Some("2025-12-31"), today).unwrap(),
            jiff::civil::date(2025, 12, 31)
        );

        assert_eq!(
            parse_date(Some("tomorrow"), today).unwrap(),
            jiff::civil::date(2026, 3, 2)
        );

        let refused = parse_date(Some("next week"), today)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("YYYY-MM-DD"), "{refused}");
    }

    const VALID_CONFIG: &str = "\
vault:
  root: /tmp/v
  dirs:
    wiki: knowledge
identity:
  name: t
  email: t@t.com
sources:
  s1:
    type: gmail
";

    fn opts(config: Option<PathBuf>) -> GlobalOptions {
        GlobalOptions {
            config,
            template_dir: None,
        }
    }

    #[test]
    fn root_override_keeps_a_present_config_not_defaults() {
        // The bug this guards (was live in `graph --root`): an explicit `--root` must NOT
        // discard a present config. Only the root is overridden; dirs/locale/etc. still come
        // from the config — otherwise the command reads/writes the WRONG dirs in the WRONG locale.
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("config.yaml");
        std::fs::write(&cfg, VALID_CONFIG).unwrap();
        let rc = resolve_root_config(&opts(Some(cfg)), Some(PathBuf::from("/override"))).unwrap();
        assert_eq!(rc.root, PathBuf::from("/override"));
        let config = rc
            .config
            .expect("a present config must be loaded, never dropped");
        assert_eq!(
            config.vault.dirs.wiki, "knowledge",
            "config dirs must survive the --root override"
        );
    }

    #[test]
    fn root_override_with_a_broken_config_fails_loudly() {
        // A config that EXISTS but fails to validate must error, never silently fall back to
        // defaults (which would hide the user's mistake and act on the wrong dirs).
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("config.yaml");
        std::fs::write(
            &cfg,
            "vault:\n  root: /tmp/v\n  dirs:\n    wiki: \"../escape\"\n\
             identity:\n  name: t\n  email: t@t.com\nsources:\n  s1:\n    type: gmail\n",
        )
        .unwrap();
        assert!(
            resolve_root_config(&opts(Some(cfg)), Some(PathBuf::from("/override"))).is_err(),
            "a present-but-invalid config must propagate, not degrade to defaults"
        );
    }

    #[test]
    fn root_override_with_an_explicit_missing_config_fails_loudly() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("nope.yaml");
        assert!(
            resolve_root_config(&opts(Some(missing)), Some(PathBuf::from("/override"))).is_err()
        );
    }

    #[test]
    fn a_typed_error_report_keeps_the_variant_its_handler_matches() {
        use miette::IntoDiagnostic;
        let removed = || lk_graph::GraphError::AuditSubjectRemoved("wiki/concepts/a.md".into());
        let typed = typed_error(removed());
        assert!(matches!(
            typed.downcast_ref::<lk_graph::GraphError>(),
            Some(lk_graph::GraphError::AuditSubjectRemoved(path)) if path == "wiki/concepts/a.md"
        ));
        assert_eq!(typed.to_string(), removed().to_string());
        let erased = Err::<(), _>(removed()).into_diagnostic().unwrap_err();
        assert!(erased.downcast_ref::<lk_graph::GraphError>().is_none());
    }
}
