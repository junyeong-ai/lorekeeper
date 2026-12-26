use std::path::{Path, PathBuf};

use miette::IntoDiagnostic;

const LIMIT: u64 = 10 << 20;

/// Moves each of `names` in `directory` that is larger than `LIMIT` to its `.1` name, over the
/// copy already there. A job still running keeps writing to the file it opened, now the copy, and
/// launchd creates the log again for the next one.
pub(super) fn rotate(
    directory: &Path,
    names: &[String],
    dry_run: bool,
) -> miette::Result<Vec<PathBuf>> {
    let mut rotated = Vec::new();
    for name in names {
        let log = directory.join(name);
        let metadata = match lk_core::fs::symlink_metadata(&log) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).into_diagnostic(),
        };
        if !metadata.is_file() || metadata.len() <= LIMIT {
            continue;
        }
        if !dry_run {
            std::fs::rename(&log, directory.join(format!("{name}.1"))).into_diagnostic()?;
        }
        rotated.push(log);
    }
    Ok(rotated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_log_replaces_its_earlier_copy_while_smaller_logs_and_other_files_stay() {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name);
        let fill = |name: &str, length: u64| {
            std::fs::File::create(path(name))
                .unwrap()
                .set_len(length)
                .unwrap();
        };
        fill("process.log", LIMIT + 1);
        fill("process.log.1", 1);
        fill("ingest.log", LIMIT);
        fill("other.log", LIMIT + 1);
        let names = ["process.log", "ingest.log", "absent.log"].map(str::to_owned);

        assert_eq!(
            rotate(directory.path(), &names, true).unwrap(),
            [path("process.log")]
        );
        assert!(path("process.log").exists());

        rotate(directory.path(), &names, false).unwrap();
        assert!(!path("process.log").exists());
        let length = |name: &str| std::fs::metadata(path(name)).unwrap().len();
        assert_eq!(length("process.log.1"), LIMIT + 1);
        assert_eq!(length("ingest.log"), LIMIT);
        assert_eq!(length("other.log"), LIMIT + 1);
    }
}
