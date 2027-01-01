//! The pages nearest a query that no page is named by or opens with.
//!
//! They are ranked by BM25 over ASCII word stems and, elsewhere, pairs of adjacent characters: a
//! Korean noun carries its particle and a compound drops its spaces, so `게이트를` meets `게이트가`
//! and `품절된상품` meets `품절된 상품` in their pairs, not in their words. The order is a guess at
//! relevance. It claims neither that a page answers the query nor that the vault holds an answer.

use std::collections::BTreeMap;

use aho_corasick::AhoCorasick;

use super::*;

const LIMIT: usize = 5;
/// How many occurrences in prose one in a page's names or opening statement is worth.
const EMPHASIS: usize = 3;
/// BM25's customary saturation of repeated wording and discount for long pages.
const SATURATION: f64 = 1.2;
const LENGTH_DISCOUNT: f64 = 0.75;

/// What a query's text is compared by. A token's index orders every count and weight of it.
struct Wording {
    pairs: AhoCorasick,
    pair_count: usize,
    stems: BTreeMap<String, usize>,
}

impl Wording {
    fn new(query: &str) -> Self {
        let query = fold(query);
        let mut pairs = std::collections::BTreeSet::new();
        for run in
            query.split(|character: char| character.is_ascii() || !character.is_alphanumeric())
        {
            let characters = run.chars().collect::<Vec<_>>();
            pairs.extend(
                characters
                    .windows(2)
                    .map(|pair| pair.iter().collect::<String>()),
            );
        }
        let pair_count = pairs.len();
        let stems = ascii_words(&query)
            .map(word_stem)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .zip(pair_count..)
            .collect();
        Self {
            pairs: AhoCorasick::new(pairs).expect("a query's pairs build a matcher"),
            pair_count,
            stems,
        }
    }

    fn len(&self) -> usize {
        self.pair_count + self.stems.len()
    }

    /// Adds to `counts` how often folded `text` holds each token, each occurrence `worth` times.
    fn count(&self, text: &str, worth: usize, counts: &mut [usize]) {
        for found in self.pairs.find_overlapping_iter(text) {
            counts[found.pattern().as_usize()] += worth;
        }
        for word in ascii_words(text) {
            // A stem keeps its word's first letter, so other words need no stemming.
            if self
                .stems
                .keys()
                .any(|stem| stem.as_bytes()[0] == word.as_bytes()[0])
                && let Some(token) = self.stems.get(&word_stem(word))
            {
                counts[*token] += worth;
            }
        }
    }
}

fn word_stem(word: &str) -> String {
    stem(word).unwrap_or_else(|| word.to_owned())
}

struct Candidate<'p> {
    page: Cow<'p, Page>,
    counts: Vec<usize>,
    bytes: usize,
}

/// The nearest pages of one query, best first, and the wording they share with it.
pub(crate) struct Nearest<'p> {
    wording: Wording,
    weights: Vec<f64>,
    pages: Vec<Cow<'p, Page>>,
}

impl<'p> Nearest<'p> {
    /// Whether the complete matches in `result` leave the query without a page it names or opens.
    pub(crate) fn is_wanted(options: &SearchOptions<'_>, result: &SearchResult) -> bool {
        options.query.is_some()
            && !options.phrase
            && options.offset == 0
            && result
                .hits
                .iter()
                .all(|hit| hit.matched == MatchField::Text)
    }

    /// Ranks `pages`, every page in the query's scope, leaving out those `hits` already lists.
    pub(crate) fn rank(
        options: &SearchOptions<'_>,
        hits: &[SearchHit],
        pages: impl Iterator<Item = Result<Cow<'p, Page>, VaultError>>,
    ) -> Result<Self, VaultError> {
        let wording = Wording::new(options.query.unwrap_or_default());
        let mut holding = vec![0_usize; wording.len()];
        let mut candidates = Vec::new();
        let (mut scope, mut scope_bytes) = (0_usize, 0_usize);
        for page in pages {
            let mut page = page?;
            let names = page.names().map(fold_name).collect::<Vec<_>>().join("\n");
            let projection = page.match_projection();
            let mut counts = vec![0; wording.len()];
            wording.count(&names, EMPHASIS, &mut counts);
            wording.count(&projection.summary, EMPHASIS, &mut counts);
            wording.count(&projection.text, 1, &mut counts);
            let bytes = names.len() + projection.text.len();
            drop(projection);
            scope += 1;
            scope_bytes += bytes;
            for (holding, count) in holding.iter_mut().zip(&counts) {
                *holding += usize::from(*count > 0);
            }
            if counts.iter().any(|count| *count > 0) && page.matches_filters(options) {
                if let Cow::Owned(page) = &mut page {
                    page.projection = None;
                }
                candidates.push(Candidate {
                    page,
                    counts,
                    bytes,
                });
            }
        }
        let weights = holding
            .into_iter()
            .map(|holding| {
                let (scope, holding) = (scope as f64, holding as f64);
                (1.0 + (scope - holding + 0.5) / (holding + 0.5)).ln()
            })
            .collect::<Vec<_>>();
        let average = scope_bytes as f64 / scope.max(1) as f64;
        let score = |candidate: &Candidate<'_>| -> f64 {
            let length = 1.0 - LENGTH_DISCOUNT + LENGTH_DISCOUNT * candidate.bytes as f64 / average;
            candidate
                .counts
                .iter()
                .zip(&weights)
                .map(|(&count, weight)| {
                    let count = count as f64;
                    weight * count * (SATURATION + 1.0) / (count + SATURATION * length)
                })
                .sum()
        };
        let mut ranked = candidates
            .into_iter()
            .map(|candidate| {
                (
                    score(&candidate),
                    SearchTie::from_page(&candidate.page),
                    candidate,
                )
            })
            .collect::<Vec<_>>();
        ranked.sort_by(|(left, left_tie, _), (right, right_tie, _)| {
            right.total_cmp(left).then_with(|| left_tie.cmp(right_tie))
        });
        Ok(Self {
            wording,
            weights,
            pages: ranked
                .into_iter()
                .map(|(.., candidate)| candidate.page)
                .filter(|page| hits.iter().all(|hit| Path::new(&hit.path) != page.rel_path))
                .take(LIMIT.min(options.limit))
                .collect(),
        })
    }

    /// The ranked pages as hits, each excerpted from the text `body` gives for it.
    pub(crate) fn into_hits(
        self,
        mut body: impl FnMut(&Page) -> Result<String, VaultError>,
    ) -> Result<Vec<SearchHit>, VaultError> {
        self.pages
            .iter()
            .map(|page| {
                let excerpt = self.excerpt(&body(page)?, page.concept);
                Ok(SearchHit::new(
                    page,
                    MatchField::Partial,
                    false,
                    false,
                    excerpt,
                ))
            })
            .collect()
    }

    /// The block that shares the most telling wording, around the first word holding most of it.
    fn excerpt(&self, body: &str, concept: bool) -> SearchExcerpt {
        let document = VisibleDocument::build(body, concept);
        let blocks = document
            .blocks
            .iter()
            .map(|block| (block, block.text.as_str()));
        let Some(block) = self.most_telling(blocks) else {
            return SearchExcerpt::opening(document);
        };
        let words = block.text.split_whitespace().map(|word| {
            let start = word.as_ptr() as usize - block.text.as_ptr() as usize;
            (start + word.len(), word)
        });
        let end = self.most_telling(words).unwrap_or(0);
        SearchExcerpt::around(body, block, end, ExcerptKind::PartialMatch)
    }

    /// The first of `texts` that holds the most weight, if any holds some.
    fn most_telling<'t, T: Copy>(&self, texts: impl Iterator<Item = (T, &'t str)>) -> Option<T> {
        let mut best = None;
        let mut most = 0.0;
        for (item, text) in texts {
            let mut counts = vec![0; self.wording.len()];
            self.wording.count(&fold(text), 1, &mut counts);
            let weight = counts
                .iter()
                .zip(&self.weights)
                .filter(|(count, _)| **count > 0)
                .map(|(_, weight)| weight)
                .sum::<f64>();
            if weight > most {
                (best, most) = (Some(item), weight);
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vault() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let concepts = root.path().join(concepts_dir(&VaultDirs::default()));
        std::fs::create_dir_all(&concepts).unwrap();
        for (file, title, category, body) in [
            (
                "backpressure.md",
                "배압",
                "pattern",
                "소비자가 처리하는 속도에 맞춰 생산자의 전송을 늦춘다.",
            ),
            (
                "stock-badge.md",
                "재고 표지",
                "domain",
                "품절된 상품을 목록에서 구분한다.",
            ),
            (
                "retry.md",
                "Retry",
                "pattern",
                "It repeats a failed call.\n\nEach attempt waits longer than the last.",
            ),
            (
                "queue.md",
                "작업 큐",
                "pattern",
                "순서대로 처리할 일을 보관한다.\n\n배압 없이 생산자를 받으면 길이가 계속 늘어난다.",
            ),
        ] {
            std::fs::write(
                concepts.join(file),
                format!(
                    "---\ntype: concept\ntitle: {title}\ncategory: {category}\n---\n## Synthesis\n{body}\n"
                ),
            )
            .unwrap();
        }
        root
    }

    fn nearest(root: &Path, options: &SearchOptions<'_>) -> Vec<String> {
        crate::search(root, &VaultDirs::default(), options)
            .unwrap()
            .nearest
            .into_iter()
            .map(|hit| hit.path)
            .collect()
    }

    #[test]
    fn a_question_no_page_holds_whole_finds_the_page_that_shares_its_wording() {
        let root = vault();
        let dirs = VaultDirs::default();
        let session = crate::MutationSession::acquire(root.path()).unwrap();
        let prepared = crate::prepare_search(&session, &dirs).unwrap();
        for (query, path, excerpt) in [
            (
                "소비자가 느릴 때 생산자를 어떻게 늦추나?",
                "wiki/concepts/backpressure.md",
                "생산자의 전송을",
            ),
            (
                "품절된상품은 어떻게 보이나",
                "wiki/concepts/stock-badge.md",
                "품절된 상품을",
            ),
            (
                "which attempts are waiting",
                "wiki/concepts/retry.md",
                "Each attempt waits",
            ),
        ] {
            let mut options = SearchOptions {
                query: Some(query),
                ..Default::default()
            };
            let live = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(live.total, 0, "{query}");
            assert_eq!(live.nearest[0].path, path, "{query}");
            assert_eq!(live.nearest[0].matched, MatchField::Partial);
            assert!(
                live.nearest[0].excerpt.contains(excerpt),
                "{}",
                live.nearest[0].excerpt
            );
            options.snapshot = Some(&prepared.snapshot);
            let captured = crate::search(root.path(), &dirs, &options).unwrap();
            assert_eq!(
                serde_json::to_value(&live.nearest).unwrap(),
                serde_json::to_value(&captured.nearest).unwrap()
            );
        }
    }

    #[test]
    fn nearest_pages_appear_only_beside_mentions_and_within_the_filters() {
        let root = vault();
        let mention = SearchOptions {
            query: Some("생산자를 받으면"),
            ..Default::default()
        };
        assert_eq!(
            nearest(root.path(), &mention),
            ["wiki/concepts/backpressure.md"],
            "a page already listed is not repeated"
        );
        for options in [
            SearchOptions {
                query: Some("배압"),
                ..Default::default()
            },
            SearchOptions {
                phrase: true,
                ..mention
            },
            SearchOptions {
                offset: 1,
                ..mention
            },
            SearchOptions {
                category: Some("domain"),
                ..mention
            },
        ] {
            assert!(nearest(root.path(), &options).is_empty());
        }
    }
}
