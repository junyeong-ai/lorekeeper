use lk_core::semantic::{SemanticAuthority, SemanticResource};
use serde_json::{Value, json};

use super::Work;

/// The most bytes a page's complete JSON takes. A tool-using host shows a command's output
/// whole only within its own budget (Codex counts tokens, Claude Code's Bash characters) and
/// elides the middle of anything longer, so a longer read ends here with its continuation
/// rather than arriving truncated.
const MAX_PAGE_BYTES: usize = 16 * 1024;

/// The page bound of `work`: the host's, or its input bound when that is smaller.
fn max_page_bytes(work: &Work) -> usize {
    work.max_input_bytes.min(MAX_PAGE_BYTES)
}

/// What a page read by `--find` carries from its match on, unless the caller asks for more: the
/// passage, not the rest of the resource.
const PASSAGE_CHARACTERS: usize = 4000;

/// The read a finalizer completes its observations with. Every finalizer that reasons from
/// observations carries it: one without it opens the vault's files instead, which are not always
/// the text that was observed.
#[cfg(unix)]
pub(super) fn descriptor(work: &Work) -> miette::Result<Value> {
    let default = retained_source(&work.plan.resources, |guard| guard.authority)?;
    Ok(
        json!({"command":["lore","work","source",work.plan.id],"default_resource":default,
        "use":READING}),
    )
}

#[cfg(unix)]
const READING: &str = "The observations are the complete reading of every inspected resource, reviews included: none needs rereading to confirm it. Use this command only for a detail your answer turns on that they leave out. --resource INDEX picks an inspected resource, default_resource otherwise, and --find 'literal text' starts the page at a passage. next_offset means that the resource goes on: continue with --offset while you still need what follows. Take evidence from this command, not from vault files: only it serves exactly the text that was observed.";

/// The index of the Work's single retained task source, if it has one.
fn retained_source<T>(
    resources: &[T],
    authority: impl Fn(&T) -> SemanticAuthority,
) -> miette::Result<Option<usize>> {
    let mut sources = resources
        .iter()
        .enumerate()
        .filter(|(_, resource)| authority(resource) == SemanticAuthority::RetainedInput);
    let source = sources.next().map(|(index, _)| index);
    if sources.next().is_some() {
        return Err(miette::miette!(
            "this Work has ambiguous retained task sources"
        ));
    }
    Ok(source)
}

/// The planned resource a read names: `resource` by its index in the Work's plan, by default
/// the Work's retained task source.
pub(super) fn resource_index(work: &Work, resource: Option<usize>) -> miette::Result<usize> {
    let planned = &work.plan.resources;
    match resource {
        Some(index) if index < planned.len() => Ok(index),
        Some(index) => Err(miette::miette!(
            "resource {index} is not one of this Work's {} planned resources",
            planned.len()
        )),
        None => retained_source(planned, |guard| guard.authority)?.ok_or_else(|| {
            miette::miette!("this Work has no retained task source; choose a planned resource")
        }),
    }
}

/// A read page of the planned resource at `index`, whose text is `source`: a current view of
/// it, never an observation or completion receipt.
pub(super) fn read(
    work: &Work,
    index: usize,
    source: &SemanticResource,
    offset: usize,
    limit: Option<usize>,
    find: Option<&str>,
) -> miette::Result<Value> {
    let limit = limit.unwrap_or(match find {
        Some(_) => PASSAGE_CHARACTERS,
        None => lk_core::semantic::INSPECTION_CHARACTERS.get(),
    });
    if limit == 0 || limit > lk_core::semantic::INSPECTION_CHARACTERS.get() {
        return Err(miette::miette!(
            "source limit must be between 1 and {} Unicode scalars",
            lk_core::semantic::INSPECTION_CHARACTERS
        ));
    }
    if find.is_some_and(|query| query.trim().is_empty()) {
        return Err(miette::miette!(
            "source find requires nonblank literal text"
        ));
    }
    let guard = &work.plan.resources[index];
    if offset > guard.characters {
        return Err(miette::miette!(
            "source offset exceeds its Unicode scalar length"
        ));
    }
    let byte_offset = source
        .text
        .char_indices()
        .nth(offset)
        .map_or(source.text.len(), |(byte, _)| byte);
    let suffix = &source.text[byte_offset..];
    let (start, suffix) = match find {
        None => (offset, suffix),
        Some(query) => match suffix.find(query) {
            Some(byte) => (offset + suffix[..byte].chars().count(), &suffix[byte..]),
            None => {
                let value = json!({"schema":"work-source-v1","status":"not-found",
                    "work_id":work.plan.id,"context_revision":work.plan.subject_revision,
                    "resource":index,"guard":guard,"searched_from":offset,"find":query});
                ensure_fits(work, &value)?;
                return Ok(value);
            }
        },
    };
    let text = suffix.chars().take(limit).collect::<String>();
    let boundaries = text
        .char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(text.len()))
        .collect::<Vec<_>>();
    let page = |characters: usize| {
        let end = start + characters;
        json!({"schema":"work-source-v1","status":"page",
            "work_id":work.plan.id,"context_revision":work.plan.subject_revision,
            "resource":index,"guard":guard,
            "range":{"resource":index,"start":start,"end":end},
            "text":&text[..boundaries[characters]],
            "next_offset":(end < guard.characters).then_some(end)})
    };
    let requested = boundaries.len() - 1;
    let value = page(requested);
    if bytes(&value) <= max_page_bytes(work) {
        return Ok(value);
    }
    let mut low = 0;
    let mut high = requested;
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        if bytes(&page(middle)) <= max_page_bytes(work) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    if low == 0 {
        ensure_fits(work, &page(usize::from(requested > 0)))?;
    }
    Ok(page(low))
}

fn bytes(value: &Value) -> usize {
    serde_json::to_vec(value)
        .expect("source page serializes")
        .len()
}

fn ensure_fits(work: &Work, value: &Value) -> miette::Result<()> {
    let actual = bytes(value);
    if actual > max_page_bytes(work) {
        return Err(super::state::InputCapacity {
            actual_bytes: actual,
            max_bytes: max_page_bytes(work),
        }
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::work::state::WorkLimits;

    fn read(
        work: &Work,
        resources: &[SemanticResource],
        resource: Option<usize>,
        offset: usize,
        limit: usize,
        find: Option<&str>,
    ) -> miette::Result<Value> {
        let index = resource_index(work, resource)?;
        super::read(work, index, &resources[index], offset, Some(limit), find)
    }

    fn fixture(text: &str, max_input_bytes: usize) -> (Work, Vec<SemanticResource>) {
        let resources = vec![SemanticResource {
            address: "retained-input://wiki/documents/source.md/summary".into(),
            revision: lk_core::concept::file_revision(text),
            authority: SemanticAuthority::RetainedInput,
            text: text.into(),
        }];
        let work = Work::build(
            &resources,
            "scope",
            json!({"purpose":{"operation":"queue","task_kind":"summarize"}}),
            WorkLimits {
                max_input_bytes,
                max_result_bytes: 1024,
            },
        )
        .unwrap();
        (work, resources)
    }

    #[test]
    fn scalar_pages_roundtrip_under_complete_json_byte_limits() {
        let text = "한🙂e\u{301}\n\"\\".repeat(3000);
        for (max_input_bytes, bound) in [(2048, 2048), (262_144, MAX_PAGE_BYTES)] {
            let (work, resources) = fixture(&text, max_input_bytes);
            roundtrip(&work, &resources, &text, bound);
            let unlimited = |find| super::read(&work, 0, &resources[0], 0, None, find).unwrap();
            assert_eq!(
                unlimited(None),
                read(&work, &resources, None, 0, 80000, None).unwrap()
            );
            assert_eq!(
                unlimited(Some("한")),
                read(&work, &resources, None, 0, PASSAGE_CHARACTERS, None).unwrap()
            );
        }
    }

    fn roundtrip(work: &Work, resources: &[SemanticResource], text: &str, bound: usize) {
        let mut offset = 0;
        let mut reconstructed = String::new();
        loop {
            let page = read(work, resources, None, offset, 80000, None).unwrap();
            assert!(bytes(&page) <= bound);
            assert_eq!(page["status"], "page");
            assert_eq!(page["range"]["start"], offset);
            let chunk = page["text"].as_str().unwrap();
            let end = offset + chunk.chars().count();
            assert_eq!(page["range"]["end"], end);
            assert!(end > offset);
            reconstructed.push_str(chunk);
            match page["next_offset"].as_u64() {
                None => break,
                Some(next) => {
                    assert_eq!(next as usize, end);
                    offset = next as usize;
                }
            }
        }
        assert_eq!(reconstructed, text);
        let eof = read(work, resources, None, text.chars().count(), 4, None).unwrap();
        assert_eq!(eof["text"], "");
        assert!(eof["next_offset"].is_null());
    }

    #[test]
    fn any_planned_resource_reads_by_index_and_only_the_retained_source_by_default() {
        let resources = vec![
            SemanticResource {
                address: "wiki/documents/cited.md".into(),
                revision: lk_core::concept::file_revision("Cited evidence."),
                authority: SemanticAuthority::Page,
                text: "Cited evidence.".into(),
            },
            SemanticResource {
                address: "wiki/concepts/owner.md".into(),
                revision: lk_core::concept::file_revision("Owner body."),
                authority: SemanticAuthority::Context,
                text: "Owner body.".into(),
            },
        ];
        let work = Work::build(
            &resources,
            "scope",
            json!({"purpose":{"operation":"queue","task_kind":"synthesize-concept"}}),
            WorkLimits {
                max_input_bytes: 8192,
                max_result_bytes: 1024,
            },
        )
        .unwrap();
        let page = read(&work, &resources, Some(1), 0, 100, None).unwrap();
        assert_eq!(page["resource"], 1);
        assert_eq!(page["text"], "Owner body.");
        assert!(read(&work, &resources, Some(2), 0, 100, None).is_err());
        assert!(read(&work, &resources, None, 0, 100, None).is_err());
    }

    #[test]
    fn literal_seek_keeps_duplicate_matches_and_unicode_offsets_distinct() {
        let text = "한🙂Title\nfirst\nTitle\nsecond";
        let (work, resources) = fixture(text, 8192);
        let first = read(&work, &resources, None, 0, 12, Some("Title")).unwrap();
        assert_eq!(first["range"]["start"], 2);
        assert!(first["text"].as_str().unwrap().starts_with("Title\nfirst"));
        let second = read(&work, &resources, None, 3, 12, Some("Title")).unwrap();
        assert_eq!(second["range"]["start"], 14);
        assert_eq!(second["text"], "Title\nsecond");
        let missing = read(&work, &resources, None, 0, 12, Some("title")).unwrap();
        assert_eq!(missing["status"], "not-found");
        assert!(missing.get("text").is_none());
        for invalid in [0, 80001] {
            assert!(read(&work, &resources, None, 0, invalid, None).is_err());
        }
        assert!(read(&work, &resources, None, usize::MAX, 1, None).is_err());
        assert!(read(&work, &resources, None, 0, 1, Some(" \n")).is_err());
        let error = read(&work, &resources, None, 0, 1, Some(&"x".repeat(10000))).unwrap_err();
        assert!(
            error
                .downcast_ref::<super::super::state::InputCapacity>()
                .is_some()
        );
    }
}
