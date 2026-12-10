//! Shared Markdown structure and text-cleanliness contracts.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag};

mod fragment;
mod html;
pub use fragment::{FragmentError, render_fragment};

/// The Markdown dialect used to determine page and embedded-section boundaries.
pub const OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_FOOTNOTES);

/// Serialize structured Markdown without promoting link/image metadata into syntax.
///
/// Formatting no delimiter form can express where it stands, such as strikethrough closing
/// between punctuation and a letter in unspaced scripts, is written as inline HTML (`<del>`,
/// `<strong>`, `<em>`), which CommonMark readers render with the same meaning; a document
/// whose formatting delimiters can express keeps them. That form stands only where each block
/// holding such a tag reads back as written, as the writer checks each block holding
/// delimiters; other blocks are judged as they are without formatting.
pub fn serialize(
    events: &[Event<'_>],
    parser_options: Options,
    formatting: pulldown_cmark_to_cmark::Options<'_>,
) -> Result<String, pulldown_cmark_to_cmark::Error> {
    use pulldown_cmark::{CowStr, TagEnd};
    match serialize_events(events, parser_options, formatting.clone()) {
        Err(pulldown_cmark_to_cmark::Error::Unrepresentable) => {
            let html = |tag: &'static str| Event::InlineHtml(CowStr::Borrowed(tag));
            let mut formatted = false;
            let events = events
                .iter()
                .map(|event| {
                    let replacement = match event {
                        Event::Start(Tag::Emphasis) => html("<em>"),
                        Event::End(TagEnd::Emphasis) => html("</em>"),
                        Event::Start(Tag::Strong) => html("<strong>"),
                        Event::End(TagEnd::Strong) => html("</strong>"),
                        Event::Start(Tag::Strikethrough) => html("<del>"),
                        Event::End(TagEnd::Strikethrough) => html("</del>"),
                        event => return event.clone(),
                    };
                    formatted = true;
                    replacement
                })
                .collect::<Vec<_>>();
            if !formatted {
                return Err(pulldown_cmark_to_cmark::Error::Unrepresentable);
            }
            let output = serialize_events(&events, parser_options, formatting)?;
            if formatted_blocks_read_back(&output, &events, parser_options) {
                Ok(output)
            } else {
                Err(pulldown_cmark_to_cmark::Error::Unrepresentable)
            }
        }
        result => result,
    }
}

/// One of the inline HTML tags [`serialize`] writes for formatting.
fn is_formatting_tag(event: &Event<'_>) -> bool {
    matches!(event, Event::InlineHtml(tag) if matches!(
        tag.as_ref(),
        "<em>" | "</em>" | "<strong>" | "</strong>" | "<del>" | "</del>"
    ))
}

/// Whether `output` holds the top-level blocks of `events`, each block holding a formatting tag
/// reading back as written, with adjacent text merged.
fn formatted_blocks_read_back(output: &str, events: &[Event<'_>], parser_options: Options) -> bool {
    use pulldown_cmark::utils::TextMergeStream;
    let written = blocks(TextMergeStream::new(
        events.iter().cloned().map(Event::into_static),
    ));
    let input = MarkdownInput::from_text(output);
    let read = blocks(TextMergeStream::new(
        input.events(parser_options).map(Event::into_static),
    ));
    written.len() == read.len()
        && written
            .iter()
            .zip(&read)
            .all(|(written, read)| !written.iter().any(is_formatting_tag) || written == read)
}

/// `events` split into their top-level blocks.
fn blocks(events: impl Iterator<Item = Event<'static>>) -> Vec<Vec<Event<'static>>> {
    let mut blocks = Vec::new();
    let mut block = Vec::new();
    let mut depth = 0_usize;
    for event in events {
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        block.push(event);
        if depth == 0 {
            blocks.push(std::mem::take(&mut block));
        }
    }
    if !block.is_empty() {
        blocks.push(block);
    }
    blocks
}

fn serialize_events(
    events: &[Event<'_>],
    parser_options: Options,
    formatting: pulldown_cmark_to_cmark::Options<'_>,
) -> Result<String, pulldown_cmark_to_cmark::Error> {
    use pulldown_cmark::{LinkType, Tag, TagEnd};
    use pulldown_cmark_to_cmark::Error;

    /// A link's or image's metadata, and whether a table cell holds it, where an unescaped pipe
    /// ends the cell.
    struct Metadata<'e> {
        destination: &'e str,
        title: &'e str,
        in_table: bool,
    }
    impl Metadata<'_> {
        fn needs_encoding(&self) -> bool {
            self.title.contains(['\r', '\n'])
                || self
                    .destination
                    .chars()
                    .any(|character| character.is_whitespace() || character.is_control())
                || self.in_table && (self.destination.contains('|') || self.title.contains('|'))
        }
    }
    let mut tables = 0_usize;
    let metadata = events
        .iter()
        .filter_map(|event| match event {
            Event::Start(Tag::Table(_)) => {
                tables += 1;
                None
            }
            Event::End(TagEnd::Table) => {
                tables = tables.saturating_sub(1);
                None
            }
            Event::Start(
                Tag::Link {
                    dest_url, title, ..
                }
                | Tag::Image {
                    dest_url, title, ..
                },
            ) => Some(Metadata {
                destination: dest_url.as_ref(),
                title: title.as_ref(),
                in_table: tables > 0,
            }),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut output = String::new();
    if !metadata.iter().any(Metadata::needs_encoding) {
        pulldown_cmark_to_cmark::cmark_with_options(
            events,
            &mut output,
            parser_options,
            formatting,
        )?;
        return Ok(output);
    }
    const DESTINATION: &str = "lorekeeper-inline";
    let mut links = metadata.iter();
    let safe_events = events.iter().cloned().map(|mut event| {
        if let Event::Start(
            Tag::Link {
                dest_url,
                title,
                link_type,
                id,
            }
            | Tag::Image {
                dest_url,
                title,
                link_type,
                id,
            },
        ) = &mut event
            && links.next().is_some_and(Metadata::needs_encoding)
        {
            *dest_url = DESTINATION.into();
            *title = "".into();
            *link_type = LinkType::Inline;
            *id = "".into();
        }
        event
    });
    pulldown_cmark_to_cmark::cmark_with_options(
        safe_events,
        &mut output,
        parser_options,
        formatting,
    )?;
    let input = MarkdownInput::from_text(&output);
    let ranges = input
        .offset_events(parser_options)
        .filter_map(|(event, range)| {
            matches!(event, Event::Start(Tag::Link { .. } | Tag::Image { .. })).then_some(range)
        })
        .collect::<Vec<_>>();
    if ranges.len() != metadata.len() {
        return Err(Error::Unrepresentable);
    }
    let suffix = format!("({DESTINATION})");
    let mut replacements = Vec::new();
    for (range, link) in ranges.into_iter().zip(&metadata) {
        if link.needs_encoding() {
            if !output[range.clone()].ends_with(&suffix) {
                return Err(Error::Unrepresentable);
            }
            let at = range.end - suffix.len();
            let mut encoded = format!("({}", crate::link::escape_destination(link.destination));
            crate::link::push_title(&mut encoded, link.title);
            encoded.push(')');
            if link.in_table {
                encoded = encoded.replace('|', "&#124;");
            }
            replacements.push((at..range.end, encoded));
        }
    }
    // Events list a link before the image it holds, while the text writes the image's metadata
    // first, so restore in text order, in one forward copy that moves each byte once.
    replacements.sort_by_key(|(range, _)| range.start);
    let mut restored = String::with_capacity(output.len());
    let mut copied = 0;
    for (range, metadata) in replacements {
        restored.push_str(&output[copied..range.start]);
        restored.push_str(&metadata);
        copied = range.end;
    }
    restored.push_str(&output[copied..]);
    let output = restored;
    // The encoded metadata bypassed the writer's checks, so every link and image must read back
    // with exactly the destination and title written for it.
    let written = MarkdownInput::from_text(&output)
        .events(parser_options)
        .filter_map(|event| match event {
            Event::Start(
                Tag::Link {
                    dest_url, title, ..
                }
                | Tag::Image {
                    dest_url, title, ..
                },
            ) => Some((dest_url.into_string(), title.into_string())),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !written
        .iter()
        .map(|(destination, title)| (destination.as_str(), title.as_str()))
        .eq(metadata.iter().map(|link| (link.destination, link.title)))
    {
        return Err(Error::Unrepresentable);
    }
    Ok(output)
}

/// Render a plain scalar as single-line Markdown text.
pub fn inline_text(value: &str) -> String {
    let mut output = String::new();
    for word in value.split_whitespace() {
        if !output.is_empty() {
            output.push(' ');
        }
        for c in word.chars() {
            if matches!(
                c,
                '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '&' | '#' | '!' | '|' | '~'
            ) {
                output.push('\\');
            }
            output.push(c);
        }
    }
    output
}

/// Raw CommonMark lines, including LF, CRLF or CR terminators without normalizing bytes.
pub fn lines_with_endings(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let end = text.find(['\r', '\n']).map_or(text.len(), |at| {
            at + if text[at..].starts_with("\r\n") { 2 } else { 1 }
        });
        let (line, rest) = text.split_at(end);
        text = rest;
        Some(line)
    })
}

/// Byte-aligned parser input. Original Markdown remains authoritative; the parser's
/// LF-only block scanners receive LF in place of bare CR, leaving CRLF unchanged.
/// Events are parsed CommonMark values for presentation; ranges index original bytes.
pub struct MarkdownInput<'a> {
    parsed: Cow<'a, str>,
}

impl<'a> MarkdownInput<'a> {
    pub fn from_text(original: &'a str) -> Self {
        let has_bare_cr =
            original.as_bytes().iter().enumerate().any(|(at, byte)| {
                *byte == b'\r' && original.as_bytes().get(at + 1) != Some(&b'\n')
            });
        let parsed = if has_bare_cr {
            let mut parsed = String::with_capacity(original.len());
            for line in lines_with_endings(original) {
                if let Some(line) = line.strip_suffix('\r') {
                    parsed.push_str(line);
                    parsed.push('\n');
                } else {
                    parsed.push_str(line);
                }
            }
            Cow::Owned(parsed)
        } else {
            Cow::Borrowed(original)
        };
        Self { parsed }
    }

    /// Parsed values retain CommonMark decoding and line-ending semantics.
    pub fn events(&self, options: Options) -> impl Iterator<Item = Event<'_>> {
        self.offset_events(options).map(|(event, _)| event)
    }

    /// Every returned byte range indexes the original input, not a normalized document.
    pub fn offset_events(
        &self,
        options: Options,
    ) -> impl Iterator<Item = (Event<'_>, Range<usize>)> {
        Parser::new_ext(&self.parsed, options).into_offset_iter()
    }

    pub fn has_reference_definitions(&self, options: Options) -> bool {
        Parser::new_ext(&self.parsed, options)
            .reference_definitions()
            .iter()
            .next()
            .is_some()
    }
}

/// A root-level heading's complete source range, including its line terminator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownHeading {
    pub level: HeadingLevel,
    pub range: Range<usize>,
}

/// Read headings outside nested blocks, code and raw HTML. Input is a Markdown body,
/// without YAML frontmatter; offsets address the original UTF-8 bytes.
pub fn root_headings(markdown: &str) -> Vec<MarkdownHeading> {
    let mut headings = Vec::new();
    let mut depth = 0;
    let input = MarkdownInput::from_text(markdown);
    for (event, range) in input.offset_events(OPTIONS) {
        match event {
            Event::Start(tag) => {
                if depth == 0
                    && let Tag::Heading { level, .. } = tag
                {
                    let start = markdown[..range.start]
                        .rfind(['\r', '\n'])
                        .map_or(0, |end| end + 1);
                    headings.push(MarkdownHeading {
                        level,
                        range: start..range.end,
                    });
                }
                depth += 1;
            }
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
    headings
}

/// The byte ranges of the block quotes at the document root, in order. A quote's line
/// prefixes are inside its range; a `>` line inside a code block or HTML is no quote.
pub fn root_block_quotes(markdown: &str) -> Vec<std::ops::Range<usize>> {
    let mut quotes = Vec::new();
    let mut depth = 0;
    let input = MarkdownInput::from_text(markdown);
    for (event, range) in input.offset_events(OPTIONS) {
        match event {
            Event::Start(tag) => {
                if depth == 0 && matches!(tag, Tag::BlockQuote(_)) {
                    quotes.push(range);
                }
                depth += 1;
            }
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
    quotes
}

/// Whether appending a sibling section leaves its heading outside the fragment.
/// This checks the parser's actual termination rules, including EOF-closed blocks.
pub fn has_sibling_boundary(fragment: &str) -> bool {
    let offset = fragment.len() + 2;
    let probe = format!("{fragment}\n\n## boundary\n");
    root_headings(&probe)
        .iter()
        .any(|heading| heading.level == HeadingLevel::H2 && heading.range.start == offset)
}

/// Whether `fragment` defines a link reference or footnote label. CommonMark resolves each
/// label against its first definition in the whole document, so a fragment that defines one
/// can change where the links and footnotes of fragments placed beside it point.
pub fn has_document_definitions(fragment: &str) -> bool {
    let input = MarkdownInput::from_text(fragment);
    input.has_reference_definitions(OPTIONS)
        || input
            .events(OPTIONS)
            .any(|event| matches!(event, Event::Start(Tag::FootnoteDefinition(_))))
}

/// Whether a link, image or footnote reference inside `range` of `markdown` resolves through a
/// label, which a definition anywhere in `markdown` supplies. A fragment defining no label
/// (`has_document_definitions`) resolves one only through a definition outside it, so placed
/// in a page its link points wherever another section of the page says; bracketed text that
/// resolves nowhere stays text.
pub fn resolves_labels(markdown: &str, range: Range<usize>) -> bool {
    use pulldown_cmark::LinkType::{Collapsed, Reference, Shortcut};

    MarkdownInput::from_text(markdown)
        .offset_events(OPTIONS)
        .any(|(event, at)| {
            range.start <= at.start
                && at.end <= range.end
                && matches!(
                    event,
                    Event::Start(
                        Tag::Link {
                            link_type: Reference | Collapsed | Shortcut,
                            ..
                        } | Tag::Image {
                            link_type: Reference | Collapsed | Shortcut,
                            ..
                        }
                    ) | Event::FootnoteReference(_)
                )
        })
}

/// Whether every raw HTML element `fragment` opens is closed within it, innermost first, and no
/// end tag in it closes an element it did not open. Placed in a page, an element left open holds
/// everything after the fragment (a hidden `<div>` hides the rest of the page) and a stray end
/// tag closes one opened before it, whatever Markdown boundaries lie between them.
pub fn has_balanced_html(fragment: &str) -> bool {
    let input = MarkdownInput::from_text(fragment);
    let markup = input
        .events(OPTIONS)
        .filter_map(|event| match event {
            Event::Html(text) | Event::InlineHtml(text) => Some(text),
            _ => None,
        })
        .fold(String::new(), |mut markup, text| {
            markup.push_str(&text);
            markup
        });
    markup.is_empty() || html::is_balanced(&markup)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SectionBodyError {
    #[error("section content must not introduce a sibling or parent heading")]
    Heading,
    #[error("section content does not preserve the surrounding Markdown boundary")]
    Boundary,
    #[error(
        "section content must write its links inline: a link reference or footnote definition resolves across the whole page"
    )]
    Definition,
    #[error(
        "section content must write its links inline: a reference it uses resolves through a definition elsewhere on its page"
    )]
    Reference,
    #[error("section content must close every HTML element it opens and close none it did not")]
    Html,
}

/// Validate semantic prose for insertion beneath an H2 without altering its meaning.
/// Empty answers and valid HTML are allowed; headings within nested blocks are local.
pub fn validate_section_body(body: &str) -> Result<(), SectionBodyError> {
    if root_headings(body)
        .iter()
        .any(|heading| matches!(heading.level, HeadingLevel::H1 | HeadingLevel::H2))
    {
        return Err(SectionBodyError::Heading);
    }
    if !has_sibling_boundary(body) {
        return Err(SectionBodyError::Boundary);
    }
    Ok(())
}

/// Validate a body just generated for its section: its containment (`validate_section_body`),
/// and that nothing in it reaches the rest of the page, through a link reference or footnote
/// definition or an HTML element it leaves open or closes. Bodies already on a page are checked
/// for containment alone, so a page published before this rule still renders as it was.
pub fn validate_generated_body(body: &str) -> Result<(), SectionBodyError> {
    validate_section_body(body)?;
    if has_document_definitions(body) {
        return Err(SectionBodyError::Definition);
    }
    if !has_balanced_html(body) {
        return Err(SectionBodyError::Html);
    }
    Ok(())
}

/// A way a materialized vault page violates the text-cleanliness contract the
/// pipeline guarantees. Each variant names an EXACT property — never a heuristic
/// guess — so a hit is always a real defect: text no honest converter could emit,
/// or a page written before the guarantee existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextDefect {
    /// An inlined `data:` URI. Every rich-text converter degrades these to alt text
    /// because an embedded base64 payload is encoded bytes, not retrievable
    /// knowledge, and bloats both the page and every LLM task that reads it.
    InlineDataUri,
}

impl TextDefect {
    /// One-line human description for `lore doctor` output.
    pub fn description(self) -> &'static str {
        match self {
            TextDefect::InlineDataUri => {
                "inlined data: URI — encoded bytes, not knowledge; converters strip these"
            }
        }
    }
}

/// Scan a materialized page's text for cleanliness-contract violations, returning
/// each defect with its 1-based line number (empty result = clean). The SINGLE
/// SOURCE OF TRUTH for the contract: the rich-text converters uphold it
/// (`lk_source::markdown::html_to_markdown` degrades data: URIs to alt text),
/// property tests assert it on converter output, and `lore doctor` checks it on
/// pages at rest — all three call THIS, so they can never disagree about what
/// "clean vault text" means. New invariants are added as `TextDefect` variants,
/// extending every enforcement point at once.
pub fn scan_defects(text: &str) -> Vec<(usize, TextDefect)> {
    lines_with_endings(text)
        .map(|line| line.trim_end_matches(['\r', '\n']))
        .enumerate()
        .filter(|(_, line)| has_inline_data_uri(line))
        .map(|(i, _)| (i + 1, TextDefect::InlineDataUri))
        .collect()
}

/// Exact `data:`-URI signatures with zero false positives on prose: a markdown
/// image/link target (`](data:`) and an autolink (`<data:`) — the only shapes a
/// converter could emit. Matched case-insensitively to mirror the conversion-time
/// `lk_source::markdown` `is_data_uri` check (which strips `DATA:` too), so the
/// checker and the converter never disagree about a page's cleanliness.
fn has_inline_data_uri(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("](data:") || lower.contains("<data:")
}

/// A string in a namespace its issuer RESERVED for credentials.
///
/// A NAME for a shape, not a claim about validity. Whether a matched string was ever issued,
/// and whether it still works, is knowable only at the issuer — AWS publishes
/// `AKIAIOSFODNN7EXAMPLE` in its own documentation, and a vault holding that page carries the
/// shape without carrying a key. The report says which shape matched and leaves the judgment
/// where the evidence is.
///
/// Reading the shape is all that is decidable. A 40-character base64 run is a key or a hash
/// and nothing in the text distinguishes them, so only forms whose ISSUER publishes a grammar
/// are read: a reserved prefix no other string may take, followed by a run of that issuer's
/// alphabet at the width it mints. An unprefixed key is out of scope BY CONSTRUCTION, and a
/// clean scan is therefore not a statement that a page holds no secret. Saying so is the
/// point — an inferred check fires on every commit id in the vault, and findings nobody
/// believes are findings nobody reads.
///
/// The set grows as issuers publish; it does not aspire to completeness, and no rule here is
/// ever inferred from a string's appearance.
///
/// Deliberately ABSENT: every form whose issuer publishes a reserved prefix and then a body
/// over an alphabet that admits `-`, with no inner structure to require — Anthropic, OpenAI
/// project and admin keys, PyPI, GitLab. English hyphenates, so such a body IS the alphabet
/// of prose, and each approximation tried against that was defeated by ordinary vault text:
/// a length floor by a long sentence, a longest-run floor by a single compound word. Slack
/// stays because Slack publishes the field shape (`xoxb-<team id>-<app id>-<secret>`), which
/// is a rule rather than a threshold. Missing a key is a cost paid once; a check that fires
/// on a message about rotating keys is one whose findings stop being read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialForm {
    GitHubToken,
    GitHubFineGrainedToken,
    SlackToken,
    SlackAppToken,
    AwsAccessKeyId,
    GoogleApiKey,
    StripeSecretKey,
    StripeRestrictedKey,
    NpmToken,
    StripeWebhookSecret,
    PrivateKeyBlock,
}

impl CredentialForm {
    /// One-line human description for `lore doctor` output.
    pub fn description(self) -> &'static str {
        match self {
            CredentialForm::GitHubToken => "GitHub access token",
            CredentialForm::GitHubFineGrainedToken => "GitHub fine-grained personal access token",
            CredentialForm::SlackToken => "Slack API token",
            CredentialForm::SlackAppToken => "Slack app-level token",
            CredentialForm::AwsAccessKeyId => "AWS access key id",
            CredentialForm::GoogleApiKey => "Google API key",
            CredentialForm::StripeSecretKey => "Stripe live secret key",
            CredentialForm::StripeRestrictedKey => "Stripe live restricted key",
            CredentialForm::NpmToken => "npm access token",
            CredentialForm::StripeWebhookSecret => "Stripe webhook signing secret",
            CredentialForm::PrivateKeyBlock => "private key block",
        }
    }
}

/// One issuer-published credential grammar: a reserved prefix, the alphabet the issuer mints
/// the rest from, and how long that run is. The run is taken MAXIMALLY and its length must
/// land in `body_len`, which is what separates a credential from a mention of its prefix in
/// prose — `sk-ant-` in a sentence is followed by a space, not by twenty more base62
/// characters.
struct CredentialGrammar {
    form: CredentialForm,
    prefixes: &'static [&'static str],
    body: fn(char) -> bool,
    body_len: std::ops::RangeInclusive<usize>,
    /// The issuer mints this form with a NUMERIC first field, so the body must open with a
    /// digit. Slack's `xoxb-<team id>-…` is the shape; `xoxb-please-rotate-…` in a message
    /// about rotating tokens is not, and no length rule separates the two because English
    /// hyphenates.
    /// The body is `-`-separated fields: at least `min_fields` of them, the first
    /// `numeric_fields` digits only and each at least `numeric_field_digits` long, and the
    /// longest of those PAST the ids at least `min_unbroken_run` characters.
    ///
    /// Slack publishes that shape — `xoxb-<team id>-<app id>-<secret>` — and requiring it is
    /// what tells a token from a sentence about tokens. Nothing weaker does: English
    /// hyphenates, so a body alphabet admitting `-` IS the alphabet of prose, and every
    /// approximation tried against that has been defeated by ordinary text. A leading digit
    /// admits `xoxb-1-please-rotate-…`; a longest-run floor admits any sentence carrying one
    /// long compound word.
    min_fields: usize,
    numeric_fields: usize,
    numeric_field_digits: usize,
    min_unbroken_run: usize,
}

fn base62(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

fn base62_extended(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn base62_underscore(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn upper_alnum(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}

/// The grammars, each as its issuer publishes it. Exact lengths where the issuer mints a
/// fixed width; a floor elsewhere, because a prefix a vendor reserved is a finding whatever
/// length follows it and pinning a width the vendor later changes would miss real keys.
fn credential_grammars() -> [CredentialGrammar; 11] {
    [
        CredentialGrammar {
            form: CredentialForm::GitHubToken,
            prefixes: &["ghp_", "gho_", "ghu_", "ghs_", "ghr_"],
            body: base62,
            body_len: 36..=255,
            min_fields: 0,
            numeric_fields: 0,
            numeric_field_digits: 0,
            min_unbroken_run: 0,
        },
        CredentialGrammar {
            form: CredentialForm::GitHubFineGrainedToken,
            prefixes: &["github_pat_"],
            body: base62_underscore,
            body_len: 40..=255,
            min_fields: 0,
            numeric_fields: 0,
            numeric_field_digits: 0,
            min_unbroken_run: 0,
        },
        // The rotating forms nest the bot/user prefix behind `xoxe.`, so they are listed in
        // their own right: the scan takes the LONGEST prefix at a position, which is what
        // keeps one token from being read as the shorter form it contains.
        // One PREFIX carries as many published shapes as the issuer mints, and each is its own
        // grammar: a prefix that fails one falls through to the next. A shape filed under a
        // grammar that cannot express it is silently uncovered behind a prefix that looks
        // covered — which is how the three-id `xoxe-` below and the legacy two-field `xoxb-`
        // were both missed while their prefixes matched other shapes fine.
        //
        // Slack's LEGACY bot token — one id then an alphanumeric secret — is absent for the
        // reason the list above it is: one numeric field followed by a bare run is a reserved
        // prefix and then an alphabet with nothing inner to require, and no floor closes it.
        // Eight digits is a date, which a nine-digit floor rules out, but the numbers that
        // actually sit beside `xoxb-` in notes about Slack tooling are epoch timestamps and
        // object ids, and those clear any floor a real workspace id also clears. The secret
        // cannot help either: its published range is eighteen to twenty-six characters, which
        // is exactly where compound words live — `authenticationflow` is 18,
        // `workspacemigrationplan` 22. So `xoxb-<a ten-digit epoch>-workspacemigrationplan` would be a
        // finding, and the form it buys is one Slack discontinued.
        //
        // `xoxc-` and `xoxs-` are deliberately absent. Neither of the two widely-deployed
        // scanners covers either: `xoxc-` is a browser session token, and what circulates for
        // it is a catch-all over any alphabet, which is not a grammar in this module's sense.
        // `xoxs-` appears in one rule, shared with `xoxo-`, that bounds nothing —
        // `xox[os]-\d+-\d+-\d+-[a-fA-F\d]+` — so every floor it was declared with here was
        // invented. Both were carried on assumed widths, which is the thing this module says
        // it does not do.
        CredentialGrammar {
            form: CredentialForm::SlackToken,
            prefixes: &["xoxb-", "xoxp-", "xoxe-"],
            body: base62_extended,
            body_len: 30..=255,
            // Two ids and a secret, or three and a secret — a user token carries a third. The
            // floors describe the leading two either way, so both shapes land here, and
            // `xoxe-` belongs among them because a user token may carry that prefix too.
            min_fields: 3,
            numeric_fields: 2,
            // Requiring the WIDTH of the two ids and not merely digit-ness is what closes the
            // last prose shape a field rule alone admits: `xoxb-2026-01-tokenrotationrunbookforus`
            // has two numeric fields and a long final one, and is a sentence. A year and a
            // month are the numbers prose writes; a workspace id is not.
            //
            // Slack's ids run ten to thirteen digits. The floor sits one below the shortest of
            // those rather than on it, so a narrower mint is still caught, and a workspace
            // older than any of them is a silent miss — the same trade the AWS width makes
            // below.
            numeric_field_digits: 9,
            min_unbroken_run: 20,
        },
        // The rotating forms carry ONE short version field before the secret, so they cannot
        // sit in the two-id group above — left there, every real refresh token went
        // unreported. Longest prefix wins at a position, which is what keeps `xoxe.xoxb-…`
        // from being read as the plain form inside it.
        //
        // A one-digit version field is the whole shape here, so neither field count nor id
        // width can separate `xoxe-1-<secret>` from `xoxe-1-<compound word>` — and `xoxe-1-`
        // is exactly what a rotation runbook writes out. What separates them is the SECRET,
        // which Slack mints far longer than a word: 146 characters for a refresh token and
        // 163–166 for a configuration access token. The floor sits well under both rather
        // than on either, so a re-mint at another width is still caught; a form shortened
        // past sixty would be a silent miss.
        //
        // The legacy WORKSPACE tokens `xoxa-`/`xoxr-` are deliberately absent. They are a
        // different grammar — an optional one-digit version then eight to forty-eight
        // alphanumerics — from a beta Slack discontinued, and the two halves of it need two
        // grammars: the unversioned form ends at the first `-`, the versioned one does not.
        // Neither is separable from prose at an eight-character floor, and narrowing one far
        // enough to be believed would miss most of the range it was declared for. `xoxo-` is
        // absent for a plainer reason: people sign messages with it.
        CredentialGrammar {
            form: CredentialForm::SlackToken,
            prefixes: &["xoxe.xoxb-", "xoxe.xoxp-", "xoxe-"],
            body: base62_extended,
            body_len: 62..=255,
            min_fields: 2,
            numeric_fields: 1,
            numeric_field_digits: 1,
            min_unbroken_run: 60,
        },
        CredentialGrammar {
            form: CredentialForm::SlackAppToken,
            prefixes: &["xapp-"],
            body: base62_extended,
            body_len: 30..=255,
            // Four fields: version, app id, ticket, secret. `xapp-2-<one long word>` is two,
            // which is the shape a runbook sentence takes.
            min_fields: 4,
            numeric_fields: 1,
            numeric_field_digits: 1,
            min_unbroken_run: 20,
        },
        // Two deliberate narrowings, both trading recall for a finding a reader believes.
        // `ASIA` (temporary keys) is dropped because it is an English word and the rest of the
        // grammar is sixteen more uppercase characters, which all-caps product codes,
        // conference names and document ids reach. And the width is pinned at the twenty
        // characters AWS MINTS rather than the sixteen-to-128 its docs permit: widening it
        // makes every long all-caps run beginning `AKIA` a finding, and an IAM key of another
        // length is a miss this accepts. A form whose findings a reader learns to scroll past
        // protects nothing.
        CredentialGrammar {
            form: CredentialForm::AwsAccessKeyId,
            prefixes: &["AKIA"],
            body: upper_alnum,
            body_len: 16..=16,
            min_fields: 0,
            numeric_fields: 0,
            numeric_field_digits: 0,
            min_unbroken_run: 0,
        },
        CredentialGrammar {
            form: CredentialForm::GoogleApiKey,
            prefixes: &["AIza"],
            body: base62_extended,
            body_len: 35..=35,
            min_fields: 0,
            numeric_fields: 0,
            numeric_field_digits: 0,
            min_unbroken_run: 0,
        },
        CredentialGrammar {
            form: CredentialForm::StripeSecretKey,
            prefixes: &["sk_live_"],
            body: base62,
            body_len: 24..=255,
            min_fields: 0,
            numeric_fields: 0,
            numeric_field_digits: 0,
            min_unbroken_run: 0,
        },
        CredentialGrammar {
            form: CredentialForm::StripeRestrictedKey,
            prefixes: &["rk_live_"],
            body: base62,
            body_len: 24..=255,
            min_fields: 0,
            numeric_fields: 0,
            numeric_field_digits: 0,
            min_unbroken_run: 0,
        },
        CredentialGrammar {
            form: CredentialForm::StripeWebhookSecret,
            prefixes: &["whsec_"],
            body: base62,
            body_len: 24..=255,
            min_fields: 0,
            numeric_fields: 0,
            numeric_field_digits: 0,
            min_unbroken_run: 0,
        },
        // Stripe's TEST forms are deliberately absent. They appear verbatim in Stripe's own
        // documentation, grant nothing, and cannot leak anything — so every hit is a finding
        // with no action behind it, which is the dilution this module exists to avoid.
        CredentialGrammar {
            form: CredentialForm::NpmToken,
            prefixes: &["npm_"],
            body: base62,
            body_len: 36..=255,
            min_fields: 0,
            numeric_fields: 0,
            numeric_field_digits: 0,
            min_unbroken_run: 0,
        },
    ]
}

/// A grammar flattened to one prefix, so the scan can order every prefix by length.
struct PrefixRule {
    prefix: &'static str,
    form: CredentialForm,
    body: fn(char) -> bool,
    body_len: std::ops::RangeInclusive<usize>,
    min_fields: usize,
    numeric_fields: usize,
    numeric_field_digits: usize,
    min_unbroken_run: usize,
}

/// Every prefix any grammar declares, LONGEST first. Length order is what makes a nested
/// form read as itself: `xoxe.xoxb-…` contains `xoxb-`, and taking the shorter prefix would
/// both mislabel it and leave the outer form unmatched.
struct PrefixRules {
    rules: Vec<PrefixRule>,
    /// Where any prefix begins. No rule can match anywhere else, so the scan moves from one
    /// such position to the next instead of through every character.
    starts: aho_corasick::AhoCorasick,
}

fn prefix_rules() -> &'static PrefixRules {
    static RULES: LazyLock<PrefixRules> = LazyLock::new(|| {
        let mut rules: Vec<PrefixRule> = credential_grammars()
            .into_iter()
            .flat_map(|grammar| {
                grammar.prefixes.iter().map(move |prefix| PrefixRule {
                    prefix,
                    form: grammar.form,
                    body: grammar.body,
                    body_len: grammar.body_len.clone(),
                    min_fields: grammar.min_fields,
                    numeric_fields: grammar.numeric_fields,
                    numeric_field_digits: grammar.numeric_field_digits,
                    min_unbroken_run: grammar.min_unbroken_run,
                })
            })
            .collect();
        rules.sort_by_key(|rule| std::cmp::Reverse(rule.prefix.len()));
        let starts = aho_corasick::AhoCorasick::builder()
            .match_kind(aho_corasick::MatchKind::LeftmostFirst)
            .build(rules.iter().map(|rule| rule.prefix))
            .expect("credential prefixes are a small literal set");
        PrefixRules { rules, starts }
    });
    &RULES
}

/// The `-----BEGIN …-----` labels that name private key material, as their specifications
/// publish them (RFC 7468, OpenSSH, OpenPGP).
///
/// A label SET, not a suffix test. `PGP PRIVATE KEY BLOCK` does not end in `PRIVATE KEY`, so
/// a suffix would miss it, while `THIS IS NOT A PRIVATE KEY` does end that way and a suffix
/// would name it one. Neither is possible against a closed list.
const PRIVATE_KEY_LABELS: &[&str] = &[
    "PRIVATE KEY",
    "RSA PRIVATE KEY",
    "DSA PRIVATE KEY",
    "EC PRIVATE KEY",
    "ENCRYPTED PRIVATE KEY",
    "OPENSSH PRIVATE KEY",
    "PGP PRIVATE KEY BLOCK",
    "SSH2 ENCRYPTED PRIVATE KEY",
];

/// Every credential form named in `text`, each with its 1-based line number. A line carrying
/// two of them yields two entries: an operator acts on what the report lists, so collapsing
/// them would hide the second.
///
/// A page is REPORTED, never rewritten. The vault is the record of what a source said, and
/// editing a message to remove a key would leave a page asserting something nobody wrote
/// while the key stayed live at its issuer. Rotating it is the repair; what to do with the
/// text is a decision about the record.
pub fn scan_credentials(text: &str) -> Vec<(usize, CredentialForm)> {
    let rules = prefix_rules();
    let mut found = Vec::new();
    for (i, line) in lines_with_endings(text)
        .map(|line| line.trim_end_matches(['\r', '\n']))
        .enumerate()
    {
        let line_no = i + 1;
        if is_private_key_header(line) {
            found.push((line_no, CredentialForm::PrivateKeyBlock));
        }
        found.extend(scan_line(line, rules).map(|(_, form)| (line_no, form)));
    }
    found
}

/// `text` with every credential `scan_credentials` names replaced by its description, for a
/// diagnostic that is reported rather than a page that is a record: a page is never rewritten,
/// but a host's own error output carries no such authority. A private key block is masked
/// from its header through its `-----END` line, or to the end of the text without one.
pub fn mask_credentials(text: &str) -> String {
    let mut stream = CredentialStream::default();
    let mut masked = String::with_capacity(text.len());
    for line in lines_with_endings(text) {
        let content = line.trim_end_matches(['\r', '\n']);
        masked.push_str(&stream.mask_line(content));
        masked.push_str(&line[content.len()..]);
    }
    masked
}

/// [`mask_credentials`] one line at a time, for a consumer that retains only part of a stream:
/// the private key block state carries across lines, so a block's body stays masked however
/// the stream is later cut, and each line is masked before it is kept.
#[derive(Clone, Debug, Default)]
pub struct CredentialStream {
    in_key: bool,
}

impl CredentialStream {
    /// The masked form of one line without its line ending: a private key header becomes the
    /// block's description, and the lines through its `-----END` line become empty.
    pub fn mask_line(&mut self, line: &str) -> String {
        if self.in_key || is_private_key_header(line) {
            let opened = !self.in_key;
            self.in_key = !strip_markdown_quoting(line).trim().starts_with("-----END ");
            return if opened {
                format!("[{}]", CredentialForm::PrivateKeyBlock.description())
            } else {
                String::new()
            };
        }
        let mut masked = String::with_capacity(line.len());
        let mut cursor = 0;
        for (span, form) in scan_line(line, prefix_rules()) {
            masked.push_str(&line[cursor..span.start]);
            masked.push_str(&format!("[{}]", form.description()));
            cursor = span.end;
        }
        masked.push_str(&line[cursor..]);
        masked
    }

    /// Whether the stream is inside a private key block, so an unfinished line is key body.
    pub fn is_in_key(&self) -> bool {
        self.in_key
    }
}

/// Walk one line left to right, taking the longest prefix that matches at each position and
/// skipping past the credential it names, so a token is counted once and a nested form is not
/// also read as the shorter one inside it.
fn scan_line<'a>(
    line: &'a str,
    prefixes: &'a PrefixRules,
) -> impl Iterator<Item = (std::ops::Range<usize>, CredentialForm)> + 'a {
    let mut cursor = 0;
    std::iter::from_fn(move || {
        while let Some(start) = prefixes
            .starts
            .find(aho_corasick::Input::new(line).span(cursor..line.len()))
        {
            cursor = start.start();
            // A prefix reached over alphanumerics is the tail of a longer word, not a prefix.
            // The test is alphanumeric rather than the grammar's own alphabet: several
            // alphabets admit `_` and `-`, and treating those as a left boundary would hide
            // a whole credential written after one (`leak_sk-proj-…`).
            let after_word = line[..cursor]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            let rest = &line[cursor..];
            let matched = (!after_word).then(|| {
                prefixes.rules.iter().find_map(|rule| {
                    let tail = rest.strip_prefix(rule.prefix)?;
                    // A form the issuer mints with a numeric first field opens with a digit.
                    // English hyphenates, so for a grammar whose alphabet admits `-` this is
                    // what tells a token from a sentence naming one — length cannot.
                    let body: usize = tail
                        .chars()
                        .take_while(|c| (rule.body)(*c))
                        .map(char::len_utf8)
                        .sum();
                    let matched = &tail[..body];
                    if !fields_match(matched, rule) {
                        return None;
                    }
                    let run = matched.chars().count();
                    rule.body_len
                        .contains(&run)
                        .then_some((rule.form, rule.prefix.len() + body))
                })
            });
            match matched.flatten() {
                Some((form, span)) => {
                    let start = cursor;
                    cursor += span;
                    return Some((start..cursor, form));
                }
                None => {
                    cursor += rest.chars().next().map_or(1, char::len_utf8);
                }
            }
        }
        None
    })
}

/// Whether a body has the field shape its issuer mints: the leading fields all digits, and a
/// secret long enough to be a secret rather than a word.
///
/// Both halves are required together. Digits alone admit `xoxb-1-please-rotate-any-token`; a
/// long run alone admits any sentence carrying a compound word. Together they describe
/// `xoxb-<team id>-<app id>-<secret>` and nothing English produces.
///
/// The run is the LONGEST field past the ids, not the last one. Measuring past the ids rather
/// than over every field is what keeps the ids from satisfying the run themselves: they are
/// already answered for by the digit rules, and a body whose only long fields are the ids
/// carries no secret at all.
///
/// Taking the longest rather than the last is a safety property, not a recall fix. The
/// evidence says Slack mints no `-` inside a secret: the scanner patterns that appear to
/// permit one are separating the id from the secret with it, the one pattern that does put it
/// in secret position is a widening of an older `[a-z0-9]{32}` rule, and the two most recently
/// documented forms are explicitly hyphen-free. So a secret split such that no piece reaches
/// the floor is a case that should not arise — and if the issuer ever changes that, this
/// degrades instead of silently hiding the token, which is the wrong way for a check to fail.
fn fields_match(body: &str, rule: &PrefixRule) -> bool {
    let fields: Vec<&str> = body.split('-').collect();
    if fields.len() < rule.min_fields || fields.len() <= rule.numeric_fields {
        return false;
    }
    if !fields[..rule.numeric_fields].iter().all(|field| {
        field.chars().count() >= rule.numeric_field_digits
            && field.chars().all(|c| c.is_ascii_digit())
    }) {
        return false;
    }
    fields[rule.numeric_fields..]
        .iter()
        .map(|field| field.chars().count())
        .max()
        .is_some_and(|longest| longest >= rule.min_unbroken_run)
}

/// The tail after an ordered-list marker (`1. `, `12) `), or `None` where there is none. A
/// numbered step is how a runbook writes the line a key was pasted into, so it reaches the
/// vault exactly as a bullet does.
fn ordered_marker(rest: &str) -> Option<&str> {
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let after = &rest[digits..];
    let tail = after
        .strip_prefix(". ")
        .or_else(|| after.strip_prefix(") "))?;
    Some(tail)
}

/// A PEM header naming private key material, tolerant of the markdown a quoted message
/// arrives in. A key pasted into an email or a Slack thread reaches the vault behind `> `,
/// and a header only recognised at column zero would miss exactly the pages this ingests.
fn is_private_key_header(line: &str) -> bool {
    let Some(label) = strip_markdown_quoting(line)
        .trim()
        .strip_prefix("-----BEGIN ")
        .and_then(|rest| rest.strip_suffix("-----"))
    else {
        return false;
    };
    PRIVATE_KEY_LABELS.contains(&label)
}

/// Drop the blockquote and list markers a quoted line carries, so the content is read as the
/// author wrote it. A marker is only a marker where markdown says one is: `>` anywhere in the
/// leading run, and a list bullet only when a space follows it — which is what keeps the
/// `-----` of a PEM header from being eaten as bullets.
fn strip_markdown_quoting(line: &str) -> &str {
    let mut rest = line.trim_start();
    loop {
        rest = match rest.strip_prefix('>') {
            Some(quoted) => quoted.trim_start(),
            None => match ordered_marker(rest) {
                Some(tail) => tail.trim_start(),
                None => match rest.split_at_checked(2) {
                    Some(("- " | "* " | "+ ", tail)) => tail.trim_start(),
                    _ => return rest,
                },
            },
        };
    }
}

/// Tracks whether a line walker is currently inside a fenced code block. Per
/// CommonMark, an opening fence is 3+ consecutive `` ` `` or `~` characters (with
/// optional info string); a closing fence must use the same character, be at least
/// as long as the opener, and carry no info string. Headings (and other structure)
/// inside an open fence are quoted content, not document structure.
#[derive(Debug, Clone, Copy)]
pub enum FenceState {
    Closed,
    Open { marker: char, len: usize },
}

impl FenceState {
    pub fn new() -> Self {
        FenceState::Closed
    }

    pub fn is_closed(self) -> bool {
        matches!(self, FenceState::Closed)
    }

    /// Apply one line to the fence state. Returns true if the line was a fence
    /// marker (and thus must not be treated as document structure).
    pub fn apply(&mut self, line: &str) -> bool {
        let Some((marker, len, info)) = parse_fence(line) else {
            return false;
        };
        match *self {
            FenceState::Closed => {
                *self = FenceState::Open { marker, len };
                true
            }
            FenceState::Open {
                marker: open_marker,
                len: open_len,
            } => {
                // A closing fence must match the opener's character, be at least as
                // long, and carry no info string. Anything else is a marker-shaped
                // line inside the open block and the fence stays open.
                if marker == open_marker && len >= open_len && info.is_empty() {
                    *self = FenceState::Closed;
                }
                true
            }
        }
    }
}

impl Default for FenceState {
    fn default() -> Self {
        Self::new()
    }
}

/// Recognize a fence marker line. Returns `(marker char, marker length, info
/// string)`. CommonMark allows up to three spaces of leading indent before the
/// marker; the info string is everything after the marker run. A backtick fence's
/// info string MUST NOT contain a backtick (ambiguous with an inline code span),
/// so such a line is not a fence. Tilde fences have no such restriction.
pub fn parse_fence(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let marker = trimmed.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let marker_len = trimmed.chars().take_while(|c| *c == marker).count();
    if marker_len < 3 {
        return None;
    }
    let info = trimmed[marker_len..].trim();
    if marker == '`' && info.contains('`') {
        return None;
    }
    Some((marker, marker_len, info))
}

#[cfg(test)]
mod tests {
    use super::{CredentialForm, scan_credentials};

    #[test]
    fn a_diagnostic_masks_the_credentials_the_scanner_names_and_keeps_the_rest() {
        use super::mask_credentials;
        let token = shaped(&["ghp", "_0123456789abcdefghij", "klmnopqrstuvwxyz"]);
        let text = format!("auth failed for {token}; retry later\nError finding codex home\n");
        let masked = mask_credentials(&text);
        assert_eq!(
            masked,
            "auth failed for [GitHub access token]; retry later\nError finding codex home\n"
        );
        assert_eq!(
            mask_credentials("rotate xoxb-please-rotate-it"),
            "rotate xoxb-please-rotate-it"
        );
        let key = "before\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n-----END OPENSSH PRIVATE KEY-----\nafter";
        assert_eq!(
            mask_credentials(key),
            "before\n[private key block]\n\n\nafter"
        );
    }

    /// A strikethrough closing between punctuation and a letter, as in unspaced scripts, has no
    /// delimiter form and is written as inline HTML; emphasis keeps its delimiters, and every
    /// form reads back as the same text.
    #[test]
    fn strikethrough_delimiters_cannot_close_is_written_as_inline_html() {
        use super::{OPTIONS, serialize};
        use pulldown_cmark::{Event, Parser, Tag, TagEnd};
        let styled = |start: Tag<'static>, end: TagEnd, after: &'static str| {
            vec![
                Event::Start(Tag::Paragraph),
                Event::Start(start),
                Event::Text("취소.".into()),
                Event::End(end),
                Event::Text(after.into()),
                Event::End(TagEnd::Paragraph),
            ]
        };
        let text = |markdown: &str| {
            Parser::new_ext(markdown, OPTIONS)
                .filter_map(|event| match event {
                    Event::Text(text) => Some(text.into_string()),
                    _ => None,
                })
                .collect::<String>()
        };
        for (start, end, html) in [
            (Tag::Strikethrough, TagEnd::Strikethrough, true),
            (Tag::Strong, TagEnd::Strong, false),
            (Tag::Emphasis, TagEnd::Emphasis, false),
        ] {
            let output = serialize(
                &styled(start.clone(), end, "다음"),
                OPTIONS,
                Default::default(),
            )
            .unwrap();
            assert_eq!(output.starts_with('<'), html, "{output}");
            assert_eq!(text(&output), "취소.다음", "{output}");
            let spaced =
                serialize(&styled(start, end, " 다음"), OPTIONS, Default::default()).unwrap();
            assert!(!spaced.contains('<'), "{spaced}");
        }
        let output = serialize(
            &styled(Tag::Strikethrough, TagEnd::Strikethrough, "다음"),
            OPTIONS,
            Default::default(),
        )
        .unwrap();
        assert_eq!(output, "<del>취소.</del>다음");
    }

    /// Inline HTML formatting is checked block by block, as the writer checks delimiters: a
    /// block without formatting that reads back differently, here a loose list whose
    /// one-paragraph item was written tight, converts as it would without the formatting, while
    /// a block whose tag would itself open an HTML block is refused.
    #[test]
    fn inline_html_formatting_is_checked_in_the_blocks_it_formats() {
        use super::{OPTIONS, serialize};
        use pulldown_cmark::{Event, Tag, TagEnd};
        let paragraph = |text: &'static str| {
            [
                Event::Start(Tag::Paragraph),
                Event::Text(text.into()),
                Event::End(TagEnd::Paragraph),
            ]
        };
        let mut events = vec![
            Event::Start(Tag::List(None)),
            Event::Start(Tag::Item),
            Event::Text("하나".into()),
            Event::End(TagEnd::Item),
            Event::Start(Tag::Item),
        ];
        events.extend(paragraph("둘"));
        events.extend(paragraph("셋"));
        events.extend([
            Event::End(TagEnd::Item),
            Event::End(TagEnd::List(false)),
            Event::Start(Tag::Paragraph),
            Event::Start(Tag::Strikethrough),
            Event::Text("취소.".into()),
            Event::End(TagEnd::Strikethrough),
            Event::Text("다음".into()),
            Event::End(TagEnd::Paragraph),
        ]);
        let output = serialize(&events, OPTIONS, Default::default()).unwrap();
        assert!(output.ends_with("<del>취소.</del>다음"), "{output}");
        let opening = [
            Event::Start(Tag::Paragraph),
            Event::Start(Tag::Strikethrough),
            Event::SoftBreak,
            Event::Text("x".into()),
            Event::End(TagEnd::Strikethrough),
            Event::End(TagEnd::Paragraph),
        ];
        assert!(matches!(
            serialize(&opening, OPTIONS, Default::default()),
            Err(pulldown_cmark_to_cmark::Error::Unrepresentable)
        ));
    }

    /// Inline HTML stands in only for formatting: a document the serializer cannot write for
    /// another reason, here a tight list item holding two quotes the writer must separate by the
    /// blank line that makes the list loose, is refused rather than written without that
    /// formatting's round-trip check.
    #[test]
    fn a_document_unrepresentable_beyond_its_formatting_is_refused() {
        use super::{OPTIONS, serialize};
        use pulldown_cmark::{Event, Tag, TagEnd};
        let quote = |word: &'static str| {
            [
                Event::Start(Tag::BlockQuote(None)),
                Event::Start(Tag::Paragraph),
                Event::Text(word.into()),
                Event::End(TagEnd::Paragraph),
                Event::End(TagEnd::BlockQuote(None)),
            ]
        };
        let mut events = vec![Event::Start(Tag::List(None)), Event::Start(Tag::Item)];
        events.extend(quote("a"));
        events.extend(quote("b"));
        events.extend([
            Event::End(TagEnd::Item),
            Event::Start(Tag::Item),
            Event::Start(Tag::Strong),
            Event::Text("c".into()),
            Event::End(TagEnd::Strong),
            Event::End(TagEnd::Item),
            Event::End(TagEnd::List(false)),
        ]);
        for beside in [vec![], parse("~~취소.~~다음\n")] {
            let events = [events.clone(), beside].concat();
            assert!(
                matches!(
                    serialize(&events, OPTIONS, Default::default()),
                    Err(pulldown_cmark_to_cmark::Error::Unrepresentable)
                ),
                "{events:?}"
            );
        }
    }

    /// A table cell ends at an unescaped pipe, so a link it holds writes the pipes of its
    /// destination and title as character references, and reads back with exactly that metadata
    /// in its one cell, beside delimiter formatting or formatting only inline HTML expresses.
    #[test]
    fn a_link_in_a_table_cell_keeps_the_pipes_of_its_metadata() {
        use super::{OPTIONS, serialize};
        use pulldown_cmark::{Event, Tag};
        let read = |markdown: &str| {
            let events = parse(markdown);
            let cells = events
                .iter()
                .filter(|event| matches!(event, Event::Start(Tag::TableCell)))
                .count();
            let links = events
                .into_iter()
                .filter_map(|event| match event {
                    Event::Start(Tag::Link {
                        dest_url, title, ..
                    }) => Some((dest_url.into_string(), title.into_string())),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (cells, links)
        };
        for markdown in [
            "| head |\n| --- |\n| *bold* [link](note.md \"A&#124;B\") |\n",
            "| head |\n| --- |\n| [x](https://example.com/a&#124;b \"A&#124;B&#10;C\") |\n",
            "| head |\n| --- |\n| [x](https://example.com/a&#32;b \"A&#124;B\") |\n\n~~취소.~~다음\n",
        ] {
            let output = serialize(&parse(markdown), OPTIONS, Default::default()).unwrap();
            assert_eq!(read(&output), read(markdown), "{output}");
        }
    }

    fn parse(markdown: &str) -> Vec<pulldown_cmark::Event<'static>> {
        pulldown_cmark::Parser::new_ext(markdown, super::OPTIONS)
            .map(pulldown_cmark::Event::into_static)
            .collect()
    }

    #[test]
    fn serialization_preserves_nested_image_and_link_titles_without_creating_markup() {
        use super::{MarkdownInput, OPTIONS, serialize};
        use pulldown_cmark::{Event, LinkType, Tag, TagEnd};
        let title = "first\r\n\r\n[extra](../../concepts/extra.md) & \"quoted\"";
        let events = vec![
            Event::Start(Tag::Paragraph),
            Event::Start(Tag::Link {
                link_type: LinkType::Inline,
                dest_url: "https://example.com/a".into(),
                title: title.into(),
                id: "".into(),
            }),
            Event::Start(Tag::Image {
                link_type: LinkType::Inline,
                dest_url: "image.png".into(),
                title: title.into(),
                id: "".into(),
            }),
            Event::Text("literal [label]".into()),
            Event::End(TagEnd::Image),
            Event::End(TagEnd::Link),
            Event::Text(" suffix".into()),
            Event::End(TagEnd::Paragraph),
        ];
        let output = serialize(&events, OPTIONS, Default::default()).unwrap();
        let input = MarkdownInput::from_text(&output);
        let observed = input
            .events(OPTIONS)
            .filter_map(|event| match event {
                Event::Start(
                    Tag::Link {
                        dest_url, title, ..
                    }
                    | Tag::Image {
                        dest_url, title, ..
                    },
                ) => Some((dest_url.to_string(), title.to_string())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            observed,
            [
                ("https://example.com/a".into(), title.into()),
                ("image.png".into(), title.into())
            ]
        );
        assert!(crate::link::extract_dests(&output).is_empty());
        assert!(output.ends_with(" suffix"));
    }

    #[test]
    fn serialization_preserves_link_and_image_destination_whitespace() {
        use super::{MarkdownInput, OPTIONS, serialize};
        use pulldown_cmark::{Event, LinkType, Tag};

        for destination in [
            "https://example.com/a\tb",
            "https://example.com/a\nb",
            "https://example.com/a\rb",
            "https://example.com/a\u{a0}b",
            "../name (1).md",
        ] {
            for title in ["", "ordinary title", "first\n\nlast"] {
                for image in [false, true] {
                    let tag = if image {
                        Tag::Image {
                            link_type: LinkType::Inline,
                            dest_url: destination.into(),
                            title: title.into(),
                            id: "".into(),
                        }
                    } else {
                        Tag::Link {
                            link_type: LinkType::Inline,
                            dest_url: destination.into(),
                            title: title.into(),
                            id: "".into(),
                        }
                    };
                    let end = tag.to_end();
                    let output = serialize(
                        &[
                            Event::Start(tag),
                            Event::Text("literal (lorekeeper-inline) [label]".into()),
                            Event::End(end),
                            Event::Text(" suffix".into()),
                        ],
                        OPTIONS,
                        Default::default(),
                    )
                    .unwrap();
                    let input = MarkdownInput::from_text(&output);
                    let observed = input
                        .events(OPTIONS)
                        .filter_map(|event| match event {
                            Event::Start(
                                Tag::Link {
                                    dest_url, title, ..
                                }
                                | Tag::Image {
                                    dest_url, title, ..
                                },
                            ) => Some((dest_url.into_string(), title.into_string())),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(observed, [(destination.into(), title.into())], "{output}");
                    let text = input
                        .events(OPTIONS)
                        .filter_map(|event| match event {
                            Event::Text(value) => Some(value.into_string()),
                            _ => None,
                        })
                        .collect::<String>();
                    assert_eq!(text, "literal (lorekeeper-inline) [label] suffix");
                }
            }
        }
    }

    #[test]
    fn serialization_encodes_reference_metadata_without_retaining_reference_identity() {
        use super::{MarkdownInput, OPTIONS, serialize};
        use pulldown_cmark::{Event, Tag};

        for source in [
            "[Label][ref]\n\n[ref]: <https://example.com/a b> \"ordinary\"\n",
            "![Label][ref]\n\n[ref]: <https://example.com/a b> \"ordinary\"\n",
            "[Label][]\n\n[Label]: <https://example.com/a b> \"ordinary\"\n",
            "[Label]\n\n[Label]: <https://example.com/a b> \"ordinary\"\n",
        ] {
            let input = MarkdownInput::from_text(source);
            let events = input.events(OPTIONS).collect::<Vec<_>>();
            let output = serialize(&events, OPTIONS, Default::default()).unwrap();
            let parsed = MarkdownInput::from_text(&output);
            let links = parsed
                .events(OPTIONS)
                .filter_map(|event| match event {
                    Event::Start(
                        Tag::Link {
                            dest_url, title, ..
                        }
                        | Tag::Image {
                            dest_url, title, ..
                        },
                    ) => Some((dest_url.into_string(), title.into_string())),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                links,
                [("https://example.com/a b".into(), "ordinary".into())]
            );
        }
    }

    #[test]
    fn plain_scalar_strikethrough_is_literal_with_all_supported_options() {
        use pulldown_cmark::{Event, Tag};

        let rendered = super::inline_text("~~literal~~");
        let input = super::MarkdownInput::from_text(&rendered);
        let mut text = String::new();
        for event in input.events(super::OPTIONS) {
            match event {
                Event::Start(Tag::Paragraph) | Event::End(_) => {}
                Event::Text(value) => text.push_str(&value),
                _ => panic!("plain scalar became markup: {rendered}"),
            }
        }
        assert_eq!(text, "~~literal~~");
    }

    #[test]
    fn commonmark_lines_preserve_mixed_terminators_and_original_bytes() {
        let text = "한글\r\n\rnext\nlast";
        let lines = super::lines_with_endings(text).collect::<Vec<_>>();
        assert_eq!(lines, ["한글\r\n", "\r", "next\n", "last"]);
        assert_eq!(lines.concat(), text);
        assert_eq!(super::lines_with_endings("").count(), 0);
        assert_eq!(super::lines_with_endings("one\r\n").count(), 1);
    }

    #[test]
    fn parser_projection_preserves_commonmark_values_and_original_byte_ranges() {
        use super::MarkdownInput;
        use pulldown_cmark::{Event, Options};
        for text in ["plain\n", "plain\r\n"] {
            assert!(matches!(
                MarkdownInput::from_text(text).parsed,
                std::borrow::Cow::Borrowed(_)
            ));
        }
        let raw = "```md\r[Code](code.md)\r```\r\n\r\n<div>\rLiteral &amp; text\r</div>\r\n\r\nA &amp; B\r\n";
        let input = MarkdownInput::from_text(raw);
        assert_eq!(input.parsed.len(), raw.len());
        assert_eq!(
            input.parsed,
            "```md\n[Code](code.md)\n```\r\n\r\n<div>\nLiteral &amp; text\n</div>\r\n\r\nA &amp; B\r\n"
        );
        let mut code = false;
        let mut code_text = String::new();
        let mut html = String::new();
        let mut prose = String::new();
        for (event, range) in input.offset_events(Options::empty()) {
            assert!(raw.get(range).is_some());
            match event {
                Event::Start(pulldown_cmark::Tag::CodeBlock(_)) => code = true,
                Event::End(pulldown_cmark::TagEnd::CodeBlock) => code = false,
                Event::Text(text) if code => code_text.push_str(&text),
                Event::Text(text) => prose.push_str(&text),
                Event::Html(text) | Event::InlineHtml(text) => html.push_str(&text),
                _ => {}
            }
        }
        assert_eq!(code_text, "[Code](code.md)\n");
        assert_eq!(html, "<div>\nLiteral &amp; text\n</div>\n");
        assert_eq!(prose, "A & B");
        let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
        let canonical = MarkdownInput::from_text(&normalized);
        let canonical_html = canonical
            .events(Options::empty())
            .filter_map(|event| match event {
                Event::Html(text) | Event::InlineHtml(text) => Some(text.into_string()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(html, canonical_html);
        assert!(
            MarkdownInput::from_text("[unused]: target.md\r")
                .has_reference_definitions(Options::empty())
        );
    }

    #[test]
    fn diagnostic_lines_follow_commonmark_without_changing_exact_grammars() {
        let text = "Intro\r> -----BEGIN RSA PRIVATE KEY-----\r\n![x](data:text/plain,a)\nMiddle\r![y](DATA:image/png;base64,AA)\r";
        assert_eq!(
            super::scan_credentials(text),
            [(2, CredentialForm::PrivateKeyBlock)]
        );
        assert_eq!(
            super::scan_defects(text),
            [
                (3, super::TextDefect::InlineDataUri),
                (5, super::TextDefect::InlineDataUri)
            ]
        );
    }

    #[test]
    fn root_heading_ranges_keep_cr_lf_and_crlf_boundaries_in_original_bytes() {
        let body = "# First\r  ## 둘째\r\nClaim.\n\nThird\r---\rEnd.";
        let headings = super::root_headings(body);
        assert_eq!(headings.len(), 3);
        assert_eq!(
            headings
                .iter()
                .map(|heading| &body[heading.range.clone()])
                .collect::<Vec<_>>(),
            ["# First\r", "  ## 둘째\r\n", "Third\r---\r"]
        );
        assert!(
            headings
                .windows(2)
                .all(|pair| pair[0].range.end <= pair[1].range.start)
        );
    }

    #[test]
    fn semantic_bodies_preserve_their_parent_section() {
        use super::{SectionBodyError, validate_section_body};
        for body in [
            "",
            "A completed answer.",
            "### Detail\n\nAnswer.",
            "<pre>\n```\n## literal\n</pre>",
            "<!--\n```\n-->\n\nAnswer.",
            "> ## Quoted heading\n\n- ## Nested heading",
            "```text\n## literal\n```",
            "    ## Indented code",
        ] {
            assert_eq!(validate_section_body(body), Ok(()), "{body:?}");
        }
        for body in ["# Parent", "## Sibling", "Sibling\n---", "Parent\n==="] {
            assert_eq!(
                validate_section_body(body),
                Err(SectionBodyError::Heading),
                "{body:?}"
            );
        }
        for body in ["Answer.\n\n<!--", "```rust\nlet x = 1;", "<pre>\nAnswer"] {
            assert_eq!(
                validate_section_body(body),
                Err(SectionBodyError::Boundary),
                "{body:?}"
            );
        }
    }

    fn forms(line: &str) -> Vec<CredentialForm> {
        scan_credentials(line).into_iter().map(|(_, f)| f).collect()
    }

    /// A credential-shaped string, assembled from parts.
    ///
    /// Every fixture here is built rather than written, so this file carries no literal a
    /// secret scanner reads as a live key — GitHub's push protection rejected the literal
    /// form, and it was right to: a repository holding one teaches every clone's scanner that
    /// this shape is noise. The bytes reaching `scan_credentials` are identical, so the
    /// grammar under test is unchanged.
    ///
    /// The PROSE fixtures below take the same treatment a different way: a `\` line
    /// continuation immediately after the prefix, which the compiler resolves to the
    /// contiguous string while the file never carries one. Do not rejoin them — push
    /// protection reads several of them as Slack tokens, which is the finding they exist to
    /// pin, stated by a scanner that has it.
    ///
    /// **Nothing in this module verifies that a split reproduces the string it replaced.**
    /// Every one of them is asserted NOT to match, so a botched continuation yields a
    /// different string that also matches nothing and the suite stays green — the tests
    /// answer a question the split does not raise. Changing one is checked by compiling the
    /// literal and comparing its bytes, never by a passing run.
    fn shaped(parts: &[&str]) -> String {
        parts.concat()
    }

    /// The forms an issuer publishes a grammar for, each written as that issuer mints it.
    #[test]
    fn every_published_grammar_is_named() {
        let cases: Vec<(String, CredentialForm)> = vec![
            (
                shaped(&["ghp", "_0123456789abcdefghij", "klmnopqrstuvwxyz"]),
                CredentialForm::GitHubToken,
            ),
            (
                shaped(&[
                    "github",
                    "_pat_11ABCDEFG0abcdefghij_0123456789",
                    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOP",
                ]),
                CredentialForm::GitHubFineGrainedToken,
            ),
            (
                shaped(&[
                    "xoxb",
                    "-123456789012-1234567890123-",
                    "abcdefghijklmnopqrstuvwx",
                ]),
                CredentialForm::SlackToken,
            ),
            (
                shaped(&[
                    "xapp",
                    "-1-A01234567-1234567890123-",
                    "abcdefghijklmnopqrstuvwx",
                ]),
                CredentialForm::SlackAppToken,
            ),
            (
                shaped(&["AKIA", "IOSFODNN7", "EXAMPLE"]),
                CredentialForm::AwsAccessKeyId,
            ),
            (
                shaped(&["AIza", "SyA0123456789abcdefghij", "klmnopqrstuv"]),
                CredentialForm::GoogleApiKey,
            ),
            (
                shaped(&["sk", "_live_0123456789", "abcdefghijklmnop"]),
                CredentialForm::StripeSecretKey,
            ),
            (
                shaped(&["rk", "_live_0123456789", "abcdefghijklmnop"]),
                CredentialForm::StripeRestrictedKey,
            ),
            (
                shaped(&["npm", "_0123456789abcdefghij", "klmnopqrstuvwxyz"]),
                CredentialForm::NpmToken,
            ),
            (
                shaped(&["whsec", "_0123456789abcdefghij", "klmnopqrstuvwxyz"]),
                CredentialForm::StripeWebhookSecret,
            ),
            (
                "-----BEGIN SSH2 ENCRYPTED PRIVATE KEY-----".to_owned(),
                CredentialForm::PrivateKeyBlock,
            ),
            (
                "-----BEGIN OPENSSH PRIVATE KEY-----".to_owned(),
                CredentialForm::PrivateKeyBlock,
            ),
            (
                "-----BEGIN RSA PRIVATE KEY-----".to_owned(),
                CredentialForm::PrivateKeyBlock,
            ),
            (
                "-----BEGIN PGP PRIVATE KEY BLOCK-----".to_owned(),
                CredentialForm::PrivateKeyBlock,
            ),
        ];
        for (line, form) in &cases {
            assert_eq!(forms(line), vec![*form], "{line}");
        }
    }

    /// Two keys on one line are two findings. An operator acts on what the report lists, so
    /// collapsing them hides the second — and a rotation that misses one leaves it live.
    #[test]
    fn every_credential_on_a_line_is_reported() {
        let token = shaped(&["ghp", "_0123456789abcdefghij", "klmnopqrstuvwxyz"]);
        let other = shaped(&["ghp", "_zyxwvutsrqponmlkji", "hgfedcba9876543210"]);
        let line = format!("old={token} new={other}");
        assert_eq!(
            scan_credentials(&line),
            vec![
                (1, CredentialForm::GitHubToken),
                (1, CredentialForm::GitHubToken)
            ]
        );
    }

    /// A rotating Slack token nests the bot prefix behind `xoxe.`. Taking the longest prefix
    /// at a position is what reads it as one token rather than mislabelling it and leaving
    /// the outer form unmatched.
    #[test]
    fn a_nested_prefix_is_read_as_the_form_that_contains_it() {
        let line = shaped(&[
            "xoxe.xoxb",
            "-1-abcdefghijklmnopqrstuvwxyz0123456789",
            "abcdefghijklmnopqrstuvwxyz0123456789",
        ]);
        assert_eq!(forms(&line), vec![CredentialForm::SlackToken]);
    }

    /// `xoxe-` is the prefix a rotation runbook writes out, so both directions are pinned: a
    /// token Slack minted is named, and the sentence naming its prefix is not. The version
    /// field is one digit either way — the secret's width is the whole rule.
    #[test]
    fn a_rotating_token_is_named_and_the_runbook_naming_it_is_not() {
        // A refresh token's secret, at the 146 characters Slack mints it.
        let secret: String = "abcdefghij0123456789".repeat(8)[..146].to_owned();
        let line = shaped(&["xoxe", "-1-", &secret]);
        assert_eq!(forms(&line), vec![CredentialForm::SlackToken], "{line}");

        for line in [
            "see xoxe-\
             1-tokenrotationrunbookforsharedworkspaces for details",
            "the xoxe-\
             1-token-rotation-runbook-lives-in-the-ops-wiki",
        ] {
            assert!(forms(line).is_empty(), "{line}");
        }
    }

    /// The run is measured over the longest field past the ids, not the last one. Slack's own
    /// secret alphabet admits `-`, so a hyphen landing anywhere in one would leave a short
    /// final field — and the wider the secret, the likelier that is, which would make the
    /// check fail most often on exactly the tokens it most wants to name.
    #[test]
    fn a_hyphen_inside_a_secret_does_not_hide_the_token() {
        let secret: String = "abcdefghij0123456789".repeat(8)[..146].to_owned();
        let split = format!("{}-{}", &secret[..100], &secret[100..]);
        assert_eq!(
            forms(&shaped(&["xoxe", "-1-", &split])),
            vec![CredentialForm::SlackToken],
            "a secret carrying a hyphen is still a secret"
        );

        // And a field the grammar counted as an ID never satisfies the run itself: the digit
        // rules already answer for those, and a body whose only long fields are the ids
        // carries no secret at all. `xoxp-` has one published shape, so no other grammar can
        // read this body as something else.
        assert!(
            forms(&shaped(&[
                "xoxp",
                "-1234567890123456789012345-",
                "1234567890123456789012345-x"
            ]))
            .is_empty()
        );
    }

    /// A prefix carries every shape its issuer mints, and a shape filed under a grammar that
    /// cannot express it is uncovered behind a prefix that looks covered — which is how the
    /// three-id `xoxe-` was missed while the same prefix matched the rotating form fine. Each
    /// shape is pinned here so a later narrowing cannot drop one silently the way that did.
    ///
    /// Fall-through is safe rather than lucky, and two properties make it so: every Slack
    /// grammar names the same `CredentialForm`, so a body reaching the wrong one cannot be
    /// mislabelled, and they share one body alphabet, so the span the cursor skips is the same
    /// maximal run whichever rule answered. Order decides which rule answers, never what is
    /// consumed or what is reported.
    #[test]
    fn every_published_shape_of_a_prefix_is_covered() {
        for line in [
            // A user token, which `xox[pe]` says may carry either prefix: three ids, secret 28.
            shaped(&[
                "xoxp",
                "-123456789012-123456789012-123456789012-",
                &"abcdefghij0123456789".repeat(2)[..28],
            ]),
            shaped(&[
                "xoxe",
                "-123456789012-123456789012-123456789012-",
                &"abcdefghij0123456789".repeat(2)[..28],
            ]),
            // And the rotating form the same prefix also carries.
            shaped(&["xoxe", "-1-", &"abcdefghij0123456789".repeat(8)[..146]]),
        ] {
            assert_eq!(forms(&line), vec![CredentialForm::SlackToken], "{line}");
        }
    }

    /// A prefix carried on widths nobody publishes is the thing this module says it does not
    /// do. `xoxc-` has no issuer or scanner grammar at all, and `xoxs-` shares one published
    /// rule with `xoxo-` that bounds no field — so every floor either was declared with was
    /// invented here.
    #[test]
    fn a_prefix_with_no_published_widths_is_out_of_scope() {
        for line in [
            shaped(&[
                "xoxc",
                "-123456789012-123456789012-123456789012-",
                &"abcdefghij0123456789".repeat(2)[..32],
            ]),
            shaped(&[
                "xoxs",
                "-123456789012-123456789012-123456789012-",
                "abcdef0123456789abcdef0123456789",
            ]),
        ] {
            assert!(forms(&line).is_empty(), "{line}");
        }
    }

    /// The legacy WORKSPACE tokens are out of scope, and the miss is deliberate: their
    /// published shape is an eight-to-forty-eight alphanumeric run behind an OPTIONAL
    /// one-digit version, which no single grammar here expresses and no floor that low tells
    /// from prose. Declaring the prefix on a grammar it cannot match is the worse answer —
    /// `xoxr-` sat in the two-id group, where a token carrying no ids never matched anything.
    #[test]
    fn a_legacy_workspace_token_is_out_of_scope() {
        for line in [
            shaped(&["xoxa", "-2-", &"abcdefghij0123456789".repeat(3)[..48]]),
            shaped(&["xoxr", "-", &"abcdefghij0123456789".repeat(3)[..48]]),
            shaped(&["xoxa", "-", "abcdefgh"]),
        ] {
            assert!(forms(&line).is_empty(), "{line}");
        }
    }

    /// The left boundary is alphanumeric, not the grammar's own alphabet. Several alphabets
    /// admit `_` and `-`, so testing against them would hide a whole credential written after
    /// one — while a prefix reached over letters is still the tail of a word.
    #[test]
    fn a_separator_before_a_prefix_does_not_hide_the_credential() {
        assert_eq!(
            forms(&shaped(&[
                "leak_npm",
                "_0123456789abcdefghij",
                "klmnopqrstuvwxyz"
            ])),
            vec![CredentialForm::NpmToken]
        );
        assert!(
            forms(&shaped(&[
                "xxghp",
                "_0123456789abcdefghij",
                "klmnopqrstuvwxyz"
            ]))
            .is_empty(),
            "the run continues to the left, so this is one string"
        );
    }

    /// A key pasted into an email or a Slack thread reaches the vault behind `> `. A header
    /// only recognised at column zero would miss exactly the pages this ingests.
    #[test]
    fn a_quoted_private_key_header_is_still_a_header() {
        for line in [
            "> -----BEGIN RSA PRIVATE KEY-----",
            ">> -----BEGIN OPENSSH PRIVATE KEY-----",
            "- -----BEGIN PRIVATE KEY-----",
            "1. -----BEGIN RSA PRIVATE KEY-----",
            "12) -----BEGIN DSA PRIVATE KEY-----",
            "  > - -----BEGIN EC PRIVATE KEY-----",
        ] {
            assert_eq!(forms(line), vec![CredentialForm::PrivateKeyBlock], "{line}");
        }
    }

    /// The labels are a closed set, so a line that merely ends in those words is not a key.
    /// A suffix test would name this one and miss `PGP PRIVATE KEY BLOCK`, which is the pair
    /// of errors the set removes at once.
    #[test]
    fn only_a_published_label_names_a_private_key() {
        for line in [
            "-----BEGIN THIS IS NOT A PRIVATE KEY-----",
            "-----BEGIN CERTIFICATE-----",
            "-----BEGIN PUBLIC KEY-----",
            "the file starts -----BEGIN RSA PRIVATE KEY----- as usual",
        ] {
            assert!(forms(line).is_empty(), "{line}");
        }
    }

    /// A page explaining which prefix to look for is the ordinary case in a vault about
    /// tooling, and a check that fired on it is one whose findings stop being read.
    #[test]
    fn a_prefix_written_in_prose_is_not_a_credential() {
        for line in [
            "Anthropic keys start with sk-ant-, GitHub's with ghp_.",
            "The AKIA prefix identifies a long-lived AWS key.",
            "Rotate anything matching xoxb- immediately.",
            "See github_pat_ for the fine-grained form.",
            "A row of ghp_ in a table header.",
        ] {
            assert!(forms(line).is_empty(), "{line}");
        }
    }

    /// English hyphenates, so for any grammar whose alphabet admits `-` the body run reaches
    /// whatever floor a length gate sets — a runbook sentence naming a token IS the alphabet.
    /// Length cannot separate these; the issuer's own shape can, and this is a pipeline that
    /// ingests Slack messages about rotating tokens.
    #[test]
    fn hyphenated_prose_naming_a_token_is_not_a_token() {
        // Each line carries a FULL prefix — the earlier version of this test used
        // `sk-ant-this-is-…`, which matches no prefix at all now that the key-type tag is
        // part of it, so it passed without exercising the rule it was written for.
        for line in [
            "the runbook is at xoxb-\
             2026-q1-token-rotation-plan-for-the-workspace",
            "xapp-\
             2-level-token-rotation-runbook-lives-in-the-ops-wiki-page",
            "Slack xoxb-\
             1-please-rotate-any-token-you-see before friday",
            "xoxb-\
             123456789012-please-rotate-this-one-as-well-today",
            // A compound word as the last field is what a longest-run rule alone admits;
            // the issuer's own id WIDTHS and field count are what close it.
            "see xoxb-\
             2026-01-tokenrotationrunbookforus for details",
            "xapp-\
             2-levelttokenrotationrunbookpage lives in ops",
            // One numeric field then a bare run is the legacy bot shape, and these are why
            // it is out of scope: a nine-digit floor rules out a date and nothing rules out
            // an epoch timestamp or an object id, while the published secret range is
            // exactly where compound words live.
            "log line xoxb-\
             1748000000-workspacemigrationplan",
            "ticket xoxb-\
             123456789-tokenrotationrunbook filed",
            "xoxb-\
             123456789-authenticationflow",
        ] {
            assert!(forms(line).is_empty(), "{line}");
        }
    }

    /// `ASIA` is an English word and the rest of the grammar is sixteen more uppercase
    /// characters, which all-caps product codes and document ids reach. AWS temporary keys
    /// are out of scope rather than have every such string reported.
    #[test]
    fn an_all_caps_word_is_not_an_aws_key() {
        assert!(forms("see chart in ASIAPACIFICSUM2026XY for details").is_empty());
        assert!(forms("ASIAIOSFODNN7EXAMPLE").is_empty());
    }

    /// A run the issuer would never mint is not that issuer's credential. AWS access key ids
    /// are exactly twenty characters, so a longer word beginning `AKIA` is a word.
    #[test]
    fn a_run_outside_the_published_width_is_not_a_credential() {
        assert!(forms("AKIAIOSFODNN7EXAMPLETOOLONG").is_empty());
        assert!(forms("AKIASHORT").is_empty());
        assert!(forms("AIzaTooShortForAGoogleKey").is_empty());
    }

    /// Ordinary vault text — prose, links, hashes, ids — names nothing. A hash is the shape
    /// an inferred check fires on, and the reason this one reads only reserved namespaces.
    #[test]
    fn ordinary_vault_text_names_nothing() {
        for line in [
            "The daily page links [RAG](../../wiki/concepts/rag.md).",
            "commit 0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c",
            "cache_hash: af51662a480e70911c443fbae7ca8df5",
            "Message-ID: <CAF8s0Xk9mVQ0abcdefghijklmnopqrstuvwxyz@mail.gmail.com>",
            "https://example.com/AKIAIOSFODNN7EXAMPLEISNOTHERE",
            "8비트 색상 정규화 — 한글 본문도 바이트 경계를 넘지 않는다",
            "",
        ] {
            assert!(forms(line).is_empty(), "{line}");
        }
    }

    #[test]
    fn a_credential_is_reported_with_its_line() {
        let token = shaped(&["ghp", "_0123456789abcdefghij", "klmnopqrstuvwxyz"]);
        let page = format!("# Notes\n\nsetup:\n\n    export GITHUB_TOKEN={token}\n");
        assert_eq!(
            scan_credentials(&page),
            vec![(5, CredentialForm::GitHubToken)]
        );
    }

    use super::*;

    #[test]
    fn balanced_html_closes_what_it_opens_and_nothing_else() {
        for balanced in [
            "Plain text.",
            "A <sup>1</sup> note and a <br> break.",
            "<details>\n<summary>More</summary>\n\nBody.\n\n</details>",
            "<img src=\"a.png\" alt=\"<b>\"> and <!-- <div> -->",
            "<script>if (a < b) { x = '</div>' }</script>",
            "<svg><path d=\"M0\"/></svg>",
            "<svg><![CDATA[a > <g>]]></svg>",
            "<svg><foreignObject><p>Text.</p></foreignObject></svg>",
            "<math><mi>x</mi></math>",
            "<math><mi><mglyph src=\"x.svg\" alt=\"x\"/></mi></math>",
            "A <a href=\"https://a.invalid\">link</a> and an <!-- aside -->.",
            "`<div>` and\n\n```html\n<div hidden>\n```",
            "<lore-fragment-end>Body.</lore-fragment-end>",
        ] {
            assert!(has_balanced_html(balanced), "{balanced}");
        }
        for unbalanced in [
            "<div hidden>\n\nFinding.",
            "Closing </div> an element opened before.",
            "<span/> opens a span.",
            "<b><i>crossed</b></i>",
            "</br>",
            "Note <plaintext>sample</plaintext>",
            "Note <svg><foreignObject><textarea/></foreignObject></svg>",
            "<svg><p><textarea/></p></svg>",
            "Diagram <svg><br><textarea/></svg>",
            "<div></div><textarea",
            "<div title=\"unfinished",
            "<div></div><!-- unfinished",
            "<lore-fragment-end>Body.",
            "<div></div><lore-fragment-end ",
        ] {
            assert!(!has_balanced_html(unbalanced), "{unbalanced}");
        }
    }

    #[test]
    fn labels_resolve_only_through_definitions() {
        let page = "## Events\n\nSee the [release record][release], [plain] text and a note[^n].\n\n## Notes\n\n[release]: https://elsewhere.invalid\n\n[^n]: Elsewhere.\n";
        let events = page.find("See").unwrap()..page.find("## Notes").unwrap();
        assert!(resolves_labels(page, events.clone()));
        assert!(!resolves_labels(page, events.end..page.len()));
        let alone = "See the [release record][release], [plain] text and a note[^missing].\n";
        assert!(
            !resolves_labels(alone, 0..alone.len()),
            "bracketed text that resolves nowhere stays text"
        );
        assert_eq!(
            validate_generated_body("[r]: https://a.invalid"),
            Err(SectionBodyError::Definition)
        );
        assert_eq!(
            validate_generated_body("<div hidden>\n\nFinding."),
            Err(SectionBodyError::Html)
        );
        assert!(
            validate_generated_body("A [link](https://a.invalid) and [bracketed] text.").is_ok()
        );
        assert!(
            validate_section_body("<div hidden>\n\nFinding.").is_ok(),
            "a body already on a page keeps only its containment"
        );
    }

    #[test]
    fn document_definitions_are_link_reference_and_footnote_labels() {
        for defined in ["[r]: https://a.invalid", "Text.[^1]\n\n[^1]: A note."] {
            assert!(has_document_definitions(defined), "{defined}");
        }
        for plain in [
            "[inline](https://a.invalid)",
            "A [shortcut] and a note.[^1]",
            "```\n[r]: https://a.invalid\n```",
        ] {
            assert!(!has_document_definitions(plain), "{plain}");
        }
    }

    #[test]
    fn scan_flags_inline_data_uri_image_with_line_number() {
        let page = "# Page\n\nintro\n\n![logo](data:image/png;base64,AAAA)\n\nmore\n";
        assert_eq!(scan_defects(page), vec![(5, TextDefect::InlineDataUri)]);
    }

    #[test]
    fn scan_flags_data_uri_autolink() {
        assert_eq!(
            scan_defects("see <data:text/plain,hi>\n"),
            vec![(1, TextDefect::InlineDataUri)]
        );
    }

    #[test]
    fn scan_clean_page_has_no_defects() {
        // A fetchable http image and the bare word "data" are both fine — only an
        // inlined data: URI target is a defect.
        let page = "# Page\n\n![chart](https://x.io/a.png)\n\nthe data shows growth\n";
        assert!(scan_defects(page).is_empty());
    }

    #[test]
    fn scan_is_case_insensitive_on_the_scheme() {
        // The converter strips `DATA:` (case-insensitive), so the checker must catch it
        // too — otherwise a page the pipeline cleaned could still read as defective.
        assert_eq!(
            scan_defects("![x](DATA:image/png;base64,AA)\n"),
            vec![(1, TextDefect::InlineDataUri)]
        );
    }

    #[test]
    fn scan_reports_correct_line_across_crlf_and_bom() {
        // `str::lines` strips a trailing `\r`, and a leading BOM rides on line 1, so the
        // reported line number is stable regardless of encoding quirks.
        let page = "\u{feff}# Page\r\n\r\nintro\r\n![x](data:text/plain,a)\r\n";
        assert_eq!(scan_defects(page), vec![(4, TextDefect::InlineDataUri)]);
    }

    #[test]
    fn only_root_quotes_outside_code_are_block_quotes() {
        let markdown = "> [!gap] Lead\n> - Claim\n\n```\n> [!gap] Example\n```\n\n- > nested\n";
        let quotes = root_block_quotes(markdown);
        assert_eq!(quotes.len(), 1);
        assert!(markdown[quotes[0].clone()].starts_with("> [!gap] Lead"));
    }
}
