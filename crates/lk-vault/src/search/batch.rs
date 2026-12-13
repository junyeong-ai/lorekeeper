//! Evaluate discovery plans against the same projected fields as single-query search.

use aho_corasick::{AhoCorasick, AhoCorasickKind};

use super::*;

pub(crate) struct BatchMatcher<'a> {
    queries: Vec<BatchQuery<'a>>,
    exact: Patterns,
    spacing: Patterns,
}

impl<'plans> BatchMatcher<'plans> {
    pub(crate) fn build(
        options: &[SearchOptions<'_>],
        plans: &'plans [QueryPlan],
        read: &crate::ReadControl,
    ) -> Result<Self, VaultError> {
        let mut exact = PatternKeys::default();
        let mut spacing = PatternKeys::default();
        let mut compact_keys = BTreeMap::new();
        let queries = options
            .iter()
            .zip(plans)
            .map(|(options, plan)| {
                read.check()?;
                let query = MatchQuery::new(
                    options,
                    &plan.spellings,
                    &plan.terms,
                    plan.identity.as_deref(),
                );
                let phrase = query
                    .phrase
                    .as_deref()
                    .and_then(|phrase| exact.insert(phrase));
                let needles = query
                    .needles()
                    .iter()
                    .map(|needle| {
                        let compact = if query.spacing {
                            *compact_keys
                                .entry(needle.as_str())
                                .or_insert_with(|| spacing.insert(&spacing_key(needle)))
                        } else {
                            None
                        };
                        Needle {
                            exact: exact.insert(needle),
                            compact,
                        }
                    })
                    .collect();
                Ok(BatchQuery {
                    phrase,
                    needles,
                    any_needle: !query.spellings.is_empty(),
                    spacing: query.spacing,
                    name: query.name,
                })
            })
            .collect::<Result<_, VaultError>>()?;
        Ok(Self {
            queries,
            exact: exact.compile(true)?,
            spacing: spacing.compile(false)?,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.queries.len()
    }

    /// Return ranks in the supplied query index order. The forms the page is matched
    /// through (names, compacted spacing, stems) live only for this call; the page keeps
    /// only its projection.
    pub(crate) fn match_page<'a>(
        &self,
        page: &Page,
        projection: &MatchProjection,
        indexes: &[usize],
        scratch: &'a mut MatchScratch,
        read: &crate::ReadControl,
    ) -> Result<&'a [Option<MatchRank>], VaultError> {
        let names = page.names().map(NameKeys::new).collect::<Vec<_>>();
        let name_text = joined_names(&names);
        let texts = [
            name_text.as_str(),
            projection.summary.as_str(),
            projection.text.as_str(),
        ];
        scratch.ranks.clear();
        scratch.exact.reset(self.exact.edges.len());
        for &index in indexes {
            read.check()?;
            let query = &self.queries[index];
            let name = query.name.field(&names);
            scratch
                .ranks
                .push(name.map(|field| MatchRank::new(field, false, false)));
            if name.is_none() {
                scratch.exact.require(query.phrase);
                for needle in &query.needles {
                    scratch.exact.require(needle.exact);
                }
            }
        }

        if !scratch.exact.active.is_empty() {
            for (field, text) in texts.iter().enumerate() {
                self.exact
                    .scan(text, &[], field, &mut scratch.exact, read)?;
                let bit = 1 << field;
                let mut stems = None;
                for &pattern in &scratch.exact.active {
                    let hit = &mut scratch.exact.patterns[pattern];
                    if hit.fields & bit == 0
                        && let Some(stem) = &self.exact.stems[pattern]
                        && stems.get_or_insert_with(|| text_stems(text)).contains(stem)
                    {
                        hit.fields |= bit;
                    }
                }
            }
        }

        scratch.spacing.reset(self.spacing.edges.len());
        for (&index, rank) in indexes.iter().zip(&mut scratch.ranks) {
            read.check()?;
            if rank.is_some() {
                continue;
            }
            let query = &self.queries[index];
            let exact = match_term_fields(
                query.any_needle,
                query
                    .needles
                    .iter()
                    .map(|needle| best_field(scratch.exact.get(needle.exact))),
            );
            if let Some(field) = exact {
                *rank = Some(query.rank(field, &scratch.exact, false));
            } else if query.spacing {
                for needle in &query.needles {
                    scratch.spacing.require(needle.compact);
                }
            }
        }

        if !scratch.spacing.active.is_empty() {
            for (field, text) in texts.iter().enumerate() {
                read.check()?;
                let compact = SpacingText::new(text);
                self.spacing.scan(
                    &compact.text,
                    &compact.gaps,
                    field,
                    &mut scratch.spacing,
                    read,
                )?;
            }
            for (&index, rank) in indexes.iter().zip(&mut scratch.ranks) {
                read.check()?;
                let query = &self.queries[index];
                if rank.is_none() && query.spacing {
                    let spaced = match_term_fields(
                        query.any_needle,
                        query
                            .needles
                            .iter()
                            .map(|needle| best_field(scratch.spacing.get(needle.compact))),
                    );
                    *rank = spaced.map(|field| query.rank(field, &scratch.exact, true));
                }
            }
        }
        Ok(&scratch.ranks)
    }
}

struct BatchQuery<'a> {
    phrase: Option<usize>,
    needles: Vec<Needle>,
    any_needle: bool,
    spacing: bool,
    name: QueryName<'a>,
}

impl BatchQuery<'_> {
    fn rank(&self, field: MatchField, exact: &PatternHits, spacing: bool) -> MatchRank {
        // The folded phrase cannot cross a newline separating two declared names.
        let phrase = exact.get(self.phrase) & 0b101 != 0;
        MatchRank::new(field, phrase, spacing)
    }
}

struct Needle {
    exact: Option<usize>,
    compact: Option<usize>,
}

#[derive(Default)]
struct PatternKeys(BTreeMap<String, usize>);

impl PatternKeys {
    fn insert(&mut self, text: &str) -> Option<usize> {
        if text.is_empty() {
            return None;
        }
        let index = self.0.len();
        Some(match self.0.get(text) {
            Some(&index) => index,
            None => {
                self.0.insert(text.to_owned(), index);
                index
            }
        })
    }

    fn compile(self, include_stems: bool) -> Result<Patterns, VaultError> {
        let mut keys = self.0.into_iter().collect::<Vec<_>>();
        keys.sort_unstable_by_key(|&(_, index)| index);
        let automaton = if keys.is_empty() {
            None
        } else {
            // Each pattern byte adds at most one trie state. Bound the input to
            // explicit DFA construction, whose states have up to 256 transitions.
            let bytes = keys.iter().map(|(text, _)| text.len()).sum::<usize>();
            let kind = (bytes <= 16 << 10).then_some(AhoCorasickKind::DFA);
            Some(
                AhoCorasick::builder()
                    .kind(kind)
                    .build(keys.iter().map(|(text, _)| text))
                    .map_err(std::io::Error::other)?,
            )
        };
        let stems = if include_stems {
            keys.iter().map(|(text, _)| stem(text)).collect()
        } else {
            Vec::new()
        };
        let edges = keys.iter().map(|(text, _)| TermEdges::new(text)).collect();
        Ok(Patterns {
            automaton,
            edges,
            stems,
        })
    }
}

struct Patterns {
    automaton: Option<AhoCorasick>,
    edges: Vec<TermEdges>,
    stems: Vec<Option<String>>,
}

impl Patterns {
    fn scan(
        &self,
        text: &str,
        gaps: &[bool],
        field: usize,
        hits: &mut PatternHits,
        read: &crate::ReadControl,
    ) -> Result<(), VaultError> {
        read.check()?;
        let Some(automaton) = &self.automaton else {
            return Ok(());
        };
        let bit = 1 << field;
        let mut remaining = hits.active.len();
        for &pattern in &hits.active {
            hits.patterns[pattern].next_start = 0;
        }
        for (index, found) in automaton.find_overlapping_iter(text).enumerate() {
            if index % 1024 == 0 {
                read.check()?;
            }
            let pattern = found.pattern().as_usize();
            let hit = &mut hits.patterns[pattern];
            if !hit.active || hit.fields & bit != 0 || found.start() < hit.next_start {
                continue;
            }
            // The literal matcher advances past even a boundary-rejected occurrence
            // of this needle. Other needles advance independently.
            hit.next_start = found.end();
            if self.edges[pattern].allow(text, gaps, found.start(), found.end()) {
                hit.fields |= bit;
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
        }
        read.check()
    }
}

fn text_stems(text: &str) -> HashSet<String> {
    let words = ascii_words(text)
        .filter(|word| is_stemmable(word))
        .collect::<HashSet<_>>();
    let stemmer = english();
    words
        .into_iter()
        .map(|word| stemmer.stem(word).into_owned())
        .collect()
}

#[derive(Default)]
pub(crate) struct MatchScratch {
    exact: PatternHits,
    spacing: PatternHits,
    ranks: Vec<Option<MatchRank>>,
}

#[derive(Default)]
struct PatternHits {
    patterns: Vec<PatternHit>,
    active: Vec<usize>,
}

#[derive(Clone, Copy, Default)]
struct PatternHit {
    active: bool,
    fields: u8,
    next_start: usize,
}

impl PatternHits {
    /// Clear the previous match before resizing: its active entries index the table it had.
    fn reset(&mut self, patterns: usize) {
        for pattern in self.active.drain(..) {
            self.patterns[pattern] = PatternHit::default();
        }
        self.patterns.resize(patterns, PatternHit::default());
    }

    fn require(&mut self, pattern: Option<usize>) {
        if let Some(index) = pattern {
            let hit = &mut self.patterns[index];
            if !hit.active {
                hit.active = true;
                self.active.push(index);
            }
        }
    }

    fn get(&self, pattern: Option<usize>) -> u8 {
        pattern.map_or(0, |pattern| self.patterns[pattern].fields)
    }
}

fn best_field(bits: u8) -> Option<MatchField> {
    [MatchField::Name, MatchField::Summary, MatchField::Text]
        .get(bits.trailing_zeros() as usize)
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(body: &str) -> Page {
        let raw = format!("---\ntype: document\n---\n{body}");
        Page::from_parsed(
            Path::new("wiki/documents/a.md"),
            &raw,
            false,
            crate::parse_page(&raw).unwrap(),
        )
        .unwrap()
        .unwrap()
    }

    fn options<'a>(queries: &[&'a str]) -> Vec<SearchOptions<'a>> {
        queries
            .iter()
            .map(|&query| SearchOptions {
                query: Some(query),
                spacing: true,
                knowledge_status: None,
                ..Default::default()
            })
            .collect()
    }

    fn plans(queries: &[&str]) -> Vec<QueryPlan> {
        queries
            .iter()
            .map(|query| QueryPlan {
                spellings: Vec::new(),
                terms: query_terms(query, false),
                identity: identity_key(query),
            })
            .collect()
    }

    /// The ranks single-query search gives each of `queries`, in order.
    fn single_query_ranks(page: &Page, queries: &[&str]) -> Vec<Option<MatchRank>> {
        options(queries)
            .iter()
            .zip(plans(queries))
            .map(|(options, plan)| {
                let (field, phrase, spacing) = match_query(
                    page,
                    options,
                    &plan.spellings,
                    &plan.terms,
                    plan.identity.as_deref(),
                )?;
                Some(MatchRank::new(field, phrase, spacing))
            })
            .collect()
    }

    /// One scratch outlives the matcher and the page it last served.
    #[test]
    fn a_scratch_serves_any_matcher_and_page_after_another() {
        let read = crate::ReadControl::default();
        let wide = [
            "alpha",
            "beta gamma",
            "delta",
            "ep silon",
            "zeta",
            "eta",
            "theta",
            "iota",
        ];
        let narrow = ["alpha"];
        let first = page("## Summary\nalpha delta zeta theta\n\nep  silon iota\n");
        let second = page("## Summary\nbeta\n\ngamma eta\n");
        let (wide_plans, narrow_plans) = (plans(&wide), plans(&narrow));
        let wide_matcher = BatchMatcher::build(&options(&wide), &wide_plans, &read).unwrap();
        let narrow_matcher = BatchMatcher::build(&options(&narrow), &narrow_plans, &read).unwrap();
        let mut scratch = MatchScratch::default();
        let mut run = |matcher: &BatchMatcher<'_>, page: &Page, queries: &[&str]| {
            let indexes = (0..queries.len()).collect::<Vec<_>>();
            let ranks = matcher
                .match_page(
                    page,
                    &page.match_projection(),
                    &indexes,
                    &mut scratch,
                    &read,
                )
                .unwrap()
                .to_vec();
            assert_eq!(ranks, single_query_ranks(page, queries));
            ranks
        };
        let wide_first = run(&wide_matcher, &first, &wide);
        assert!(wide_first.iter().filter(|rank| rank.is_some()).count() >= 6);
        run(&narrow_matcher, &first, &narrow);
        run(&narrow_matcher, &second, &narrow);
        assert_eq!(run(&wide_matcher, &first, &wide), wide_first);
        run(&wide_matcher, &second, &wide);
    }
}
