//! Normalize source-specific rich text into standard Markdown so downstream LLM steps and
//! the Obsidian vault receive clean, AI-friendly input instead of ADF JSON, raw HTML, or
//! Slack's `<…>` token soup. Conversions are loss-averse: any construct without a Markdown
//! equivalent degrades to its text content rather than being dropped. Tables outside
//! GFM's model retain their parsed HTML structure so cell relationships are not lost.

use std::collections::HashMap;

use htmd::element_handler::{Context, Element, HandlerResult, Handlers};
use htmd::node::{Node, NodeType};
use serde_json::Value;

/// Convert an HTML fragment to Markdown via `htmd`. `htmd::convert` reads from an
/// in-memory string, whose only fallible step is a `Read` that cannot fail, and HTML5
/// parsing always recovers from malformed markup — so conversion is infallible here; the
/// `Result` collapses to an empty string for the unreachable error case.
pub fn html_to_markdown(html: &str) -> String {
    if html.trim().is_empty() {
        return String::new();
    }
    // Dash bullets to match the ADF converter's list style (one consistent Markdown
    // dialect across all sources).
    let converter = htmd::HtmlToMarkdown::builder()
        .options(htmd::options::Options {
            bullet_list_marker: htmd::options::BulletListMarker::Dash,
            ..Default::default()
        })
        .add_handler(vec!["a"], html_link)
        .add_handler(vec!["del", "s", "strike"], strikethrough)
        .add_handler(vec!["img"], img_without_data_uris)
        .add_handler(vec!["table"], ordered_html_table)
        .add_handler(MACHINE_STATE_ELEMENTS.to_vec(), drop_element)
        .add_handler(vec!["ac:task-status"], task_checkbox)
        .add_handler(
            ATTRIBUTE_BORNE_TEXT.iter().map(|(tag, _)| *tag).collect(),
            attribute_borne_text,
        )
        .add_handler(
            vec!["ac:link-body", "ac:plain-text-link-body"],
            spaced_link_body,
        )
        .add_handler(vec!["ac:link"], trimmed_link)
        .add_handler(vec!["ac:adf-extension"], one_adf_representation)
        .build();
    converter
        .convert(normalize_storage_format(html))
        .map(|md| md.trim().to_string())
        .unwrap_or_default()
}

fn html_link(handlers: &dyn Handlers, element: &Element<'_>) -> Option<HandlerResult> {
    let content = handlers.walk_children_content(element.node, element.context);
    let Some(destination) = element.node.attr("href") else {
        return Some(content.into());
    };
    let destination = &*destination;
    let title = element.node.attr("title");
    let title = title.as_deref().unwrap_or("");
    // Whitespace at the label's edges separates the link from the words around it, so it
    // stays outside the link, as the emphasis handler keeps it outside its markers.
    let label = content.trim_ascii();
    let start = content.len() - content.trim_ascii_start().len();
    let (leading, trailing) = (&content[..start], &content[start + label.len()..]);
    let mut rendered = leading.to_owned();
    rendered.push_str(
        &lk_core::link::InlineLink {
            raw_text: label,
            raw_destination: destination,
            destination,
            title,
        }
        .render_with_destination(destination),
    );
    rendered.push_str(trailing);
    Some(rendered.into())
}

/// Struck text as GFM spells it. Whitespace at its edges stays outside the markers, as the
/// emphasis handler keeps it outside its own.
fn strikethrough(handlers: &dyn Handlers, element: &Element<'_>) -> Option<HandlerResult> {
    let content = handlers.walk_children_content(element.node, element.context);
    let text = content.trim_ascii();
    if text.is_empty() {
        return Some(content.into());
    }
    let start = content.len() - content.trim_ascii_start().len();
    Some(
        format!(
            "{}~~{text}~~{}",
            &content[..start],
            &content[start + text.len()..]
        )
        .into(),
    )
}

fn serialize_inline(events: &[pulldown_cmark::Event<'_>]) -> String {
    lk_core::markdown::serialize(
        events,
        lk_core::markdown::OPTIONS,
        pulldown_cmark_to_cmark::Options::default(),
    )
    .expect("serializing supported inline events into a String cannot fail")
}

/// GFM has one column-header row and no spanning cells. Read direct cells together,
/// in DOM order, retaining empty cells and row labels. Structures
/// GFM cannot express stay HTML instead of being flattened into a different table.
fn ordered_html_table(handlers: &dyn Handlers, element: &Element<'_>) -> Option<HandlerResult> {
    let mut rows = Vec::new();
    let mut captions = Vec::new();
    let mut header_rows = 0;
    let mut representable = true;
    for child in children(element.node) {
        match child.tag_name() {
            Some("caption") => {
                captions.push(handlers.walk_children_content(&child, Context::INLINE))
            }
            Some(section @ ("thead" | "tbody" | "tfoot")) => {
                for row in children(&child) {
                    if row.tag_name() == Some("tr") {
                        let header = section == "thead";
                        header_rows += usize::from(header);
                        rows.push((row, header));
                    }
                }
            }
            Some("tr") => rows.push((child, false)),
            Some(_) => representable = false,
            None => {}
        }
    }
    representable &= header_rows <= 1;
    let mut rendered_rows = Vec::new();
    let mut has_header = false;
    for (index, (row, in_head)) in rows.iter().enumerate() {
        let cells: Vec<_> = children(row)
            .filter(|node| matches!(node.tag_name(), Some("th" | "td")))
            .collect();
        if cells.is_empty() {
            representable = false;
        }
        let row_header = |cell: &Node<'_>| {
            cell.attr("scope").is_some_and(|scope| {
                scope.eq_ignore_ascii_case("row") || scope.eq_ignore_ascii_case("rowgroup")
            })
        };
        let column_header = |cell: &Node<'_>| cell.tag_name() == Some("th") && !row_header(cell);
        if index == 0 {
            has_header = *in_head || (!cells.is_empty() && cells.iter().all(column_header));
            // A mixed row outside thead may contain column or row headers. Preserve
            // its explicit HTML semantics rather than guessing which it is.
            if !has_header && cells.iter().any(column_header) {
                representable = false;
            }
        } else if *in_head || cells.iter().any(column_header) {
            representable = false;
        }
        if *in_head && cells.iter().any(row_header) {
            representable = false;
        }
        let mut rendered = Vec::new();
        for cell in cells {
            for attribute in ["rowspan", "colspan"] {
                if cell.attr(attribute).is_some_and(|value| value != "1") {
                    representable = false;
                }
            }
            if cell.attr("headers").is_some()
                || cell.attr("scope").is_some_and(|scope| {
                    scope.eq_ignore_ascii_case("colgroup") || scope.eq_ignore_ascii_case("rowgroup")
                })
            {
                representable = false;
            }
            // Lists, paragraphs, code blocks and nested tables cannot be flattened
            // into one GFM cell without changing their structure.
            representable &= !has_html_table_blocks(&cell);
            let content = handlers.walk_children_content(&cell, Context::INLINE);
            rendered.push(content.trim().replace('|', "\\|").replace('\n', "<br>"));
        }
        rendered_rows.push(rendered);
    }
    if !representable || rendered_rows.is_empty() {
        let mut bytes = Vec::new();
        // Writing to a Vec cannot fail. Retain real HTML cells/spans/header scopes;
        // this is an HTML block in Markdown, not a claimed GFM approximation.
        html5ever::serialize(
            &mut bytes,
            &NormalizedTableHtml(element.node),
            html5ever::serialize::SerializeOpts {
                traversal_scope: html5ever::serialize::TraversalScope::IncludeNode,
                ..Default::default()
            },
        )
        .expect("serializing HTML into a Vec cannot fail");
        return Some(HandlerResult {
            content: format!(
                "\n\n{}\n\n",
                String::from_utf8(bytes).expect("HTML serializer writes UTF-8")
            ),
            markdown_translated: false,
        });
    }
    let columns = rendered_rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut out = String::from("\n\n");
    for caption in captions {
        out.push_str(caption.trim());
        out.push_str("\n\n");
    }
    // GFM requires a header. Empty cells add no source-written heading, and keep
    // an ordinary first data row in the body instead of promoting it to a header.
    if !has_header {
        rendered_rows.insert(0, vec![String::new(); columns]);
    }
    for (index, row) in rendered_rows.iter().enumerate() {
        out.push('|');
        for column in 0..columns {
            out.push(' ');
            out.push_str(row.get(column).map(String::as_str).unwrap_or(""));
            out.push_str(" |");
        }
        out.push('\n');
        if index == 0 {
            out.push('|');
            for _ in 0..columns {
                out.push_str(" --- |");
            }
            out.push('\n');
        }
    }
    out.push('\n');
    Some(out.into())
}

/// Direct children carrying the tree's lifetime, so they outlive the borrow that found them.
fn children<'a>(node: &Node<'a>) -> impl Iterator<Item = Node<'a>> + use<'a> {
    std::iter::successors(node.first_child(), Node::next_sibling)
}

fn has_html_table_blocks(node: &Node<'_>) -> bool {
    children(node).any(|child| {
        matches!(
            child.tag_name(),
            Some(
                "table"
                    | "p"
                    | "div"
                    | "pre"
                    | "ul"
                    | "ol"
                    | "dl"
                    | "blockquote"
                    | "section"
                    | "article"
                    | "aside"
                    | "figure"
                    | "figcaption"
                    | "details"
                    | "summary"
                    | "address"
                    | "hr"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
            )
        ) || has_html_table_blocks(&child)
    })
}

/// Preserve tables outside GFM's model, using the same machine-text/data-image
/// exclusions as the Markdown handlers. The HTML serializer handles escaping. The
/// parsed DOM exposes local names only, so elements are written in the HTML namespace
/// and attributes without a namespace prefix.
struct NormalizedTableHtml<'n, 'a>(&'n Node<'a>);

impl html5ever::serialize::Serialize for NormalizedTableHtml<'_, '_> {
    fn serialize<S: html5ever::serialize::Serializer>(
        &self,
        serializer: &mut S,
        _: html5ever::serialize::TraversalScope,
    ) -> std::io::Result<()> {
        let node = self.0;
        match node.node_type() {
            NodeType::Element => {
                let tag = node.tag_name().expect("an element node has a tag name");
                if MACHINE_STATE_ELEMENTS.contains(&tag) {
                    return Ok(());
                }
                if tag == "img" && node.attr("src").is_some_and(|src| is_data_uri(&src)) {
                    return serializer.write_text(node.attr("alt").as_deref().unwrap_or_default());
                }
                let name = html5ever::QualName::new(None, html5ever::ns!(html), tag.into());
                let attrs = node.attrs();
                let attrs = attrs
                    .iter()
                    .map(|(name, value)| {
                        (
                            html5ever::QualName::new(None, html5ever::ns!(), name.into()),
                            value,
                        )
                    })
                    .collect::<Vec<_>>();
                serializer.start_elem(
                    name.clone(),
                    attrs.iter().map(|(name, value)| (name, *value)),
                )?;
                for child in children(node) {
                    NormalizedTableHtml(&child).serialize(
                        serializer,
                        html5ever::serialize::TraversalScope::IncludeNode,
                    )?;
                }
                serializer.end_elem(name)?;
            }
            NodeType::Text => {
                serializer.write_text(&node.text().expect("a text node has contents"))?
            }
            _ => {}
        }
        Ok(())
    }
}

/// Elements whose TEXT is machine state rather than prose, so the loss-averse rule above —
/// degrade an unmapped construct to its text — is wrong for them. Most come from Confluence,
/// but the rule is about what the text IS, not where it came from, so a `<style>` block out of
/// an email or a feed belongs here on the same grounds.
///
/// Confluence storage format is XHTML. A macro's `<ac:parameter>` children hold its
/// settings (a status macro's colour, a roadmap's base64 state blob) and a task's
/// `<ac:task-id>`/`<ac:task-uuid>` hold its identity. Degraded, they are emitted INLINE and
/// unseparated: a page reads `검증JTdCJTIybmFtZSUyMi…` or `170e6f1a-9cincompleteShip the
/// thing`. One real page came out 30% encoded settings.
///
/// A task's `ac:task-status` is NOT in that company — a reader sees it, as a ticked or
/// unticked box, and whether the thing was done is most of what a checklist says. It is the
/// text `complete`/`incomplete` that is machine state, so it is translated rather than
/// dropped ([`task_checkbox`]).
///
/// This is a deliberate trade, not a free win. A macro WITH a body loses nothing — the body
/// is `ac:rich-text-body`/`ac:plain-text-body` and is untouched. A macro WITHOUT one loses
/// its visible value: a `status` lozenge's label and a `jira` macro's issue key are
/// parameters, so `State: APPROVED` becomes `State:`. Keeping those would take a whitelist
/// of parameter names per macro type — real machinery, permanently incomplete — and a
/// kilobyte of base64 mid-sentence is the worse of the two costs.
const MACHINE_STATE_ELEMENTS: &[&str] = &[
    "ac:parameter",
    "ac:task-id",
    "ac:task-uuid",
    // Cloud smart-links carry their settings the same way, welding a URL onto the fallback
    // text they sit beside (`https://x.example/1fallback text`). Which of the extension's
    // representations is the human-readable one is `one_adf_representation`'s question, not
    // this list's — for a bodyless card it is the fallback, for a panel either would do.
    "ac:adf-attribute",
    // A stylesheet and a script are the same thing arriving from ordinary HTML rather than
    // from Confluence. Degraded to text they land in the page as themselves: one real vault
    // page carries `.abbel-fig { display: block; text-align: center; … }` mid-article,
    // lifted verbatim out of an RSS feed's `<style>` block.
    "style",
    "script",
];

/// A task's state as the reader saw it: a ticked or unticked box, which is most of what a
/// checklist says. The storage words `complete`/`incomplete` are the machine's spelling of it,
/// so anything else — a status this converter has no translation for — degrades to nothing
/// rather than leaking that vocabulary into the prose.
fn task_checkbox(handlers: &dyn Handlers, element: &Element<'_>) -> Option<HandlerResult> {
    let state = handlers.walk_children_content(element.node, element.context);
    Some(match state.trim() {
        "complete" => "[x] ".to_string().into(),
        "incomplete" => "[ ] ".to_string().into(),
        _ => String::new().into(),
    })
}

fn drop_element(_: &dyn Handlers, _: &Element<'_>) -> Option<HandlerResult> {
    Some(String::new().into())
}

/// The mirror of the rule above: these carry what the reader saw in an ATTRIBUTE, so
/// degrading them to their (empty) text drops the thing entirely — `See <ac:link><ri:page
/// ri:content-title="Design Notes"/></ac:link>` becomes a dangling `See`. Every
/// Confluence→Confluence cross-reference is lost that way, which is precisely the material a
/// knowledge vault wants, and an external reference, an inline date and an emoji go the same
/// way for the same reason.
///
/// Only attributes that ARE what the reader saw belong here. `ri:user` carries an opaque
/// account id, so a mention stays dropped rather than becoming `557058:abc` — emitting that
/// would commit the machine-state defect from the opposite direction.
const ATTRIBUTE_BORNE_TEXT: &[(&str, &str)] = &[
    ("ri:page", "ri:content-title"),
    ("ri:attachment", "ri:filename"),
    ("ri:url", "ri:value"),
    ("ac:emoticon", "ac:emoji-fallback"),
    ("time", "datetime"),
];

/// Render an element from [`ATTRIBUTE_BORNE_TEXT`], preferring the text it actually has.
///
/// Only `time` can carry both — `<time datetime="2020-12-25">Christmas</time>` — and there
/// the word is what the page reads. The rest are empty elements, for which this degenerates
/// to the attribute, so one rule covers both without a special case.
fn attribute_borne_text(handlers: &dyn Handlers, element: &Element<'_>) -> Option<HandlerResult> {
    let text = handlers.walk_children_content(element.node, element.context);
    if !text.trim().is_empty() {
        return Some(text.into());
    }
    // The parser keeps the `ri:`/`ac:` prefix in the attribute's local name, since storage
    // format declares no namespace an HTML parser would resolve.
    let carrier = ATTRIBUTE_BORNE_TEXT
        .iter()
        .find(|(tag, _)| *tag == element.tag)
        .map(|(_, attr)| *attr);
    let value = carrier
        .and_then(|attr| element.node.attr(attr))
        .map(|value| value.to_string())
        .unwrap_or_default();
    Some(serialize_inline(&[pulldown_cmark::Event::Text(value.into())]).into())
}

/// A link may carry BOTH halves of a reference: the label of the page it points at and the
/// display text its author typed — `<ac:link><ri:page ri:content-title="Design Notes"/>
/// <ac:plain-text-link-body><![CDATA[the notes]]></ac:plain-text-link-body></ac:link>`.
/// Rendered as plain siblings they weld into `Design Notesthe notes`, a word that is on
/// neither the page nor in any vocabulary a reader or an extractor would recognise — the same
/// defect the machine-state rule exists to prevent, arriving from the opposite direction. Both
/// halves are text the reader saw, so both are kept, separated.
///
/// The space is emitted by the BODY and trimmed off again by the LINK, which is what confines
/// it to the gap BETWEEN the two: a link with no resource label — an anchor link, the form
/// where the body stands alone — renders its body and trims the leading space away, so it
/// never gains a stray one before the sentence's next character.
fn spaced_link_body(handlers: &dyn Handlers, element: &Element<'_>) -> Option<HandlerResult> {
    let body = handlers.walk_children_content(element.node, element.context);
    let body = body.trim();
    Some(if body.is_empty() {
        String::new().into()
    } else {
        format!(" {body}").into()
    })
}

/// An ADF extension's children are ALTERNATIVE renderings of one thing, not a sequence: the
/// ADF node itself, and a fallback authored for consumers that do not read ADF. Rendering them
/// as siblings printed a Cloud panel's prose twice, once from each — and Cloud emits both for
/// every extension that has a body.
///
/// So exactly one is emitted: the NODE's own rendering, and the fallback only where the node
/// renders to nothing. A fallback is a stand-in, so it may never displace what it stands in for
/// — a Cloud extension whose fallback reads `This macro is not available.` must still say what
/// its body says. An `inlineCard` is the case from the other side: its node is nothing but
/// attributes, so it renders empty and the fallback carries the only link there is.
///
/// Asking WHICH CHILD rather than which position is the point. Position is a premise — that the
/// fallback comes second — and a premise that fails does so silently, inverting the rule into
/// exactly the stand-in-wins outcome it was chosen to prevent. Naming the children has no
/// premise to fail.
fn one_adf_representation(handlers: &dyn Handlers, element: &Element<'_>) -> Option<HandlerResult> {
    // `handle`, not `walk_children`: a child's OWN rendering, so one that is not an element
    // wrapper — bare text — is not silently skipped over.
    let render = |rendered: Node<'_>| {
        handlers
            .handle(&rendered, element.context)
            .map(|result| result.content)
            .filter(|content| !content.trim().is_empty())
    };
    let named = |name: &'static str| {
        children(element.node)
            .filter(|child| child.tag_name() == Some(name))
            .find_map(render)
    };
    let chosen = named("ac:adf-node")
        .or_else(|| named("ac:adf-fallback"))
        // An extension holding neither still says whatever it holds.
        .or_else(|| children(element.node).find_map(render))
        .unwrap_or_default();
    Some(chosen.into())
}

/// See [`spaced_link_body`] — this is the half that keeps the separator internal.
fn trimmed_link(handlers: &dyn Handlers, element: &Element<'_>) -> Option<HandlerResult> {
    Some(
        handlers
            .walk_children_content(element.node, element.context)
            .trim()
            .into(),
    )
}

/// Rewrite the parts of Confluence storage format that an HTML parser reads wrongly, so the
/// shared converter sees ordinary HTML. Three rewrites, all literal-token exact rather than
/// guesses, and an input carrying none is returned untouched.
///
/// **CDATA.** Storage format is XHTML and puts a code macro's body — and a link's display
/// text — in `<![CDATA[…]]>`. An HTML5 parser has no CDATA outside foreign content: it reads
/// the whole section as a bogus COMMENT and drops the contents, so every Confluence code
/// block arrived empty, silently, which on an engineering wiki is the most valuable text on
/// the page. CDATA cannot nest and ends at the first `]]>`.
///
/// **An empty element is empty, and a container is its HTML counterpart.** See
/// [`rewrite_tags`] — the rewrite that decides
/// whether the content after it survives at all. It runs AFTER the CDATA unwrap, which
/// escapes `<`/`>`, so tag-shaped text recovered from a code sample is never rescanned as
/// markup.
///
/// **A code body is a code block.** `<ac:plain-text-body>` is where a `code`/`noformat`
/// macro keeps its body; left as an unknown element it degrades to a paragraph, and the
/// converter then MARKDOWN-ESCAPES it — `[1, 2]` arrives as `\[1, 2\]`, backslashes
/// injected into JSON. Mapping it to `<pre><code>` is what makes the converter emit a fenced
/// block and stop escaping, which is the only form that reproduces the source text.
///
/// **A known gap, left open deliberately.** `unwrap_cdata` does not share [`rewrite_tags`]'s
/// comment and raw-text skipping, so inside a RAWTEXT element it escapes text a parser would
/// have read as text — a CDATA section that closes, and equally the bare opening token of one
/// that does not, which needs no escaping there because RAWTEXT has no bogus-comment state to
/// protect against. The exposure is the raw-text elements that are KEPT — `xmp`, `iframe`,
/// `noembed`, `noframes` and `noscript` — since `textarea`/`title` are RCDATA and decode the
/// entities back, and only `script`/`style` are
/// dropped outright. The cost is a literal `&lt;` in the text. Nothing is deleted,
/// nothing injected, no element left open, which is a different class from every other defect
/// this file records. Closing it means either a second scanner tracking the same spans — the
/// duplication that lets two scanners diverge, which is what put most of those defects here — or
/// merging the passes, which would trade a call ORDER anyone can check by reading two lines for
/// an invariant about a cursor that never rewinds. Neither is worth paying for a cosmetic gap
/// whose trigger no source is known to reach.
///
/// The ELEMENTS are reachable and it would be wrong to say otherwise — RSS full-text fetching
/// pulls arbitrary web pages, where `<iframe>` and `<noscript>` are both ordinary. What has
/// never been observed is the CONJUNCTION the gap needs: one of the five whose content ALSO
/// spells CDATA syntax. An iframe's fallback is a sentence about browsers when it is anything at
/// all, and what makes `noscript` common is the lazy-loaded `<img>` inside it, which carries no
/// CDATA. The live vault holds none of either.
pub(crate) fn normalize_storage_format(html: &str) -> std::borrow::Cow<'_, str> {
    let unwrapped = unwrap_cdata(html);
    match rewrite_tags(&unwrapped) {
        std::borrow::Cow::Borrowed(_) => unwrapped,
        std::borrow::Cow::Owned(owned) => std::borrow::Cow::Owned(owned),
    }
}

/// Storage-format containers with an exact HTML counterpart, paired with the tags to write in
/// their place. Rewriting them here rather than handling them in the converter is what gets
/// the STRUCTURE: a list has to reach the converter as a list to come out as one.
///
/// `ac:plain-text-body` is where a `code`/`noformat` macro keeps its body. Left as an unknown
/// element it degrades to a paragraph, which the converter then MARKDOWN-ESCAPES — `[1, 2]`
/// arrives as `\[1, 2\]`, backslashes injected into JSON — so it becomes the one form that
/// both fences and stops escaping.
///
/// `ac:task-list`/`ac:task` are a CHECKLIST, the construct a working wiki puts its decisions
/// and follow-ups in. Unmapped, each task degraded to bare text and three of them ran together
/// into `Rotate the signing keyUpdate the runbookNotify the on-call rota` — the list, and with
/// it which items were done, gone.
const REWRITTEN_ELEMENTS: &[(&str, &str, &str)] = &[
    ("ac:plain-text-body", "<pre><code>", "</code></pre>"),
    ("ac:task-list", "<ul>", "</ul>"),
    ("ac:task", "<li>", "</li>"),
];

/// Give every XHTML empty element an explicit end tag, because HTML has no such syntax.
///
/// `<ac:parameter ac:name="icon"/>` is an EMPTY element in XHTML. An HTML parser has no
/// self-closing form for a non-void element: it reads that as an OPEN tag and hands it every
/// following sibling as a CHILD. The handlers above answer from the element alone — one drops
/// it, the other replaces it with an attribute — so those adopted siblings are discarded
/// along with it. An empty parameter ahead of a macro's body therefore deletes the body, and
/// a self-closed `<ac:task-id/>` deletes the whole task list. Confluence writes empty elements
/// this way as a matter of course, so this is the ordinary shape of the input rather than a
/// corner case, and the loss is silent and total.
///
/// Fixing it in the parse rather than in each handler is what makes it hold for constructs
/// nobody has enumerated yet: afterwards an element the source wrote as empty IS empty, so
/// ignoring a handled element's children is correct by construction rather than by luck.
///
/// Void elements keep their form: `<br></br>` is TWO line breaks to an HTML parser, so
/// expanding those would invent content instead of preserving it. Comments and raw-text
/// elements are skipped whole, since what is inside them is text and rewriting text is how a
/// pre-parse pass corrupts a document.
fn rewrite_tags(html: &str) -> std::borrow::Cow<'_, str> {
    let rewritten = |name: &str| {
        REWRITTEN_ELEMENTS
            .iter()
            .find(|(tag, _, _)| *tag == name)
            .map(|(_, open, close)| (*open, *close))
    };
    if !html.contains("/>") && !REWRITTEN_ELEMENTS.iter().any(|(t, _, _)| html.contains(t)) {
        return std::borrow::Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0;
    let mut at = 0;
    while let Some(offset) = html[at..].find('<') {
        let lt = at + offset;
        if html[lt..].starts_with("<!--") {
            // A comment's contents are not markup, so a `/>` inside one is not a tag.
            at = skip_past(html, lt, "-->");
            continue;
        }
        if let Some(tag) = scan_end_tag(html, lt) {
            at = tag.end + 1;
            if let Some((_, close)) = rewritten(&html[tag.name.clone()]) {
                out.push_str(&html[cursor..lt]);
                out.push_str(close);
                cursor = tag.end + 1;
            }
            continue;
        }
        let Some(tag) = scan_start_tag(html, lt) else {
            at = lt + 1;
            continue;
        };
        at = tag.end + 1;
        let name = &html[tag.name.clone()];
        if is_raw_text_element(name) {
            at = skip_raw_text(html, at, name);
            continue;
        }
        if let Some((open, close)) = rewritten(name) {
            out.push_str(&html[cursor..lt]);
            out.push_str(open);
            // Written as empty, it still needs both halves, or the replacement opens an
            // element nothing closes.
            if tag.self_closing {
                out.push_str(close);
            }
            cursor = tag.end + 1;
            continue;
        }
        if !tag.self_closing || is_void_element(name) {
            continue;
        }
        out.push_str(&html[cursor..=tag.end]);
        out.push_str("</");
        out.push_str(name);
        out.push('>');
        cursor = tag.end + 1;
    }
    if cursor == 0 {
        return std::borrow::Cow::Borrowed(html);
    }
    out.push_str(&html[cursor..]);
    std::borrow::Cow::Owned(out)
}

/// Read the end tag opening at `lt`, or `None` when that is not what is there.
///
/// A rewritten element is matched by NAME on both halves. Testing for the literal
/// `<ac:plain-text-body>` while replacing every `</ac:plain-text-body>` is what let one
/// carrying an attribute go unmatched on open and matched on close, leaving an orphan
/// `</code></pre>` that closed an enclosing block early and spilled its tail into the page.
fn scan_end_tag(html: &str, lt: usize) -> Option<Tag> {
    let rest = html.get(lt + 1..)?.strip_prefix('/')?;
    if !rest.chars().next()?.is_ascii_alphabetic() {
        return None;
    }
    let name_end = rest
        .char_indices()
        .find(|(_, c)| c.is_ascii_whitespace() || *c == '>')
        .map(|(i, _)| i)?;
    let gt = name_end + rest[name_end..].find('>')?;
    Some(Tag {
        name: lt + 2..lt + 2 + name_end,
        end: lt + 2 + gt,
        self_closing: false,
    })
}

/// The index just past a LOWERCASE `needle`, or the end of the input when it never appears —
/// an unterminated comment runs to EOF, which is what a parser concludes too. Matching is
/// ASCII-case-insensitive, which leaves every byte index intact because ASCII case folding
/// cannot change a character's width.
fn skip_past(html: &str, from: usize, needle: &str) -> usize {
    debug_assert_eq!(needle, needle.to_ascii_lowercase());
    html[from..]
        .to_ascii_lowercase()
        .find(needle)
        .map_or(html.len(), |end| from + end + needle.len())
}

/// The index just past the name of the end tag that closes raw-text element `name`.
///
/// What ends a raw-text element is an end tag whose name MATCHES, and HTML decides that on the
/// character after the name — ASCII whitespace, `/` or `>`. A plain substring search does not:
/// a person typing `</textareas>` inside a text box ended the protected span at their own words,
/// so everything after them was rescanned as markup and rewritten. Text boxes are the case that
/// matters, since they hold prose someone typed and, like every raw-text element but `script` and
/// `style`, their content is kept rather than dropped.
///
/// ASCII whitespace exactly, not `char::is_whitespace`: HTML's terminator set is the five ASCII
/// ones, so a parser reads `</textarea\u{3000}>` as an unclosed span and a Unicode test reads it
/// as a closed one — the same early ending by a different route, and an ideographic space is
/// ordinary text in a CJK vault.
fn skip_raw_text(html: &str, from: usize, name: &str) -> usize {
    let close = format!("</{}", name.to_ascii_lowercase());
    let hay = html[from..].to_ascii_lowercase();
    let mut at = 0;
    while let Some(found) = hay[at..].find(&close) {
        let past_name = at + found + close.len();
        match hay[past_name..].chars().next() {
            Some(c) if c.is_ascii_whitespace() || c == '/' || c == '>' => return from + past_name,
            // A longer name (`</textareas>`) is somebody's text, not this element's end tag.
            Some(_) => at = past_name,
            None => break,
        }
    }
    html.len()
}

/// Elements whose content a parser reads as TEXT, not markup, so a `/>` inside one belongs to
/// a script, a stylesheet or a text box rather than to a tag. Rewriting there would inject
/// `</div>` into a JavaScript string — the pre-parse pass corrupting exactly the document it
/// was meant to leave alone.
fn is_raw_text_element(name: &str) -> bool {
    const RAW_TEXT: &[&str] = &[
        "script", "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes",
        // Scripting is a parser's default, and with it on this is raw text like the rest.
        // It is ordinary in email and in fetched articles — a lazy-loaded image's fallback,
        // a tracking pixel — so leaving it off meant rewriting the document's own text there.
        "noscript",
    ];
    RAW_TEXT.iter().any(|raw| name.eq_ignore_ascii_case(raw))
}

/// Elements an HTML parser closes on its own, for which `<x/>` is already the whole element.
fn is_void_element(name: &str) -> bool {
    const VOID: &[&str] = &[
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ];
    VOID.iter().any(|void| name.eq_ignore_ascii_case(void))
}

struct Tag {
    name: std::ops::Range<usize>,
    /// Index of the `>` closing the tag.
    end: usize,
    self_closing: bool,
}

/// Read the start tag opening at `lt`, following the HTML tokenizer's tag states.
///
/// Those states are exactly what decides the question this is asked, so a `/` counts as
/// self-closing only where the tokenizer would see one: `<ri:url ri:value="https://x/>y"/>`
/// closes at the LAST `>` with the quoted `/>` left alone, and an unquoted `href=/a/` keeps
/// its slash as value text instead of turning the element empty.
fn scan_start_tag(html: &str, lt: usize) -> Option<Tag> {
    enum State {
        BeforeAttrName,
        AttrName,
        BeforeAttrValue,
        Quoted(char),
        Unquoted,
        SelfClosing,
    }
    let rest = &html[lt + 1..];
    if !rest.chars().next()?.is_ascii_alphabetic() {
        return None;
    }
    let name_end = rest
        .char_indices()
        .find(|(_, c)| c.is_ascii_whitespace() || *c == '/' || *c == '>')
        .map(|(i, _)| i)?;
    let name = lt + 1..lt + 1 + name_end;

    let mut state = State::BeforeAttrName;
    for (i, c) in rest[name_end..].char_indices() {
        let end = lt + 1 + name_end + i;
        let close = |self_closing| {
            Some(Tag {
                name: name.clone(),
                end,
                self_closing,
            })
        };
        if let State::SelfClosing = state {
            if c == '>' {
                return close(true);
            }
            state = State::BeforeAttrName;
        }
        match state {
            State::Quoted(quote) => {
                if c == quote {
                    state = State::BeforeAttrName;
                }
            }
            State::Unquoted => match c {
                '>' => return close(false),
                c if c.is_ascii_whitespace() => state = State::BeforeAttrName,
                _ => {}
            },
            State::BeforeAttrValue => match c {
                '"' | '\'' => state = State::Quoted(c),
                '>' => return close(false),
                c if c.is_ascii_whitespace() => {}
                _ => state = State::Unquoted,
            },
            State::BeforeAttrName | State::AttrName => match c {
                '>' => return close(false),
                '/' => state = State::SelfClosing,
                '=' if matches!(state, State::AttrName) => state = State::BeforeAttrValue,
                c if c.is_ascii_whitespace() => state = State::BeforeAttrName,
                _ => state = State::AttrName,
            },
            State::SelfClosing => unreachable!("resolved above"),
        }
    }
    None
}

/// Replace every CDATA section with its text, escaped for HTML — see
/// [`normalize_storage_format`] for why.
fn unwrap_cdata(html: &str) -> std::borrow::Cow<'_, str> {
    const OPEN: &str = "<![CDATA[";
    const CLOSE: &str = "]]>";
    const ESCAPED_OPEN: &str = "&lt;![CDATA[";
    if !html.contains(OPEN) {
        return std::borrow::Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len()..];
        // Only a section that CLOSES is one. Every HTML source shares this converter, and an
        // unterminated `<![CDATA[` is far likelier to be prose about XML than a truncated
        // Confluence body — reading the document's remainder as its content turned the rest
        // of a newsletter into escaped literal markup (`raw token\</p>\<p>TAIL`).
        //
        // Having judged it text, ESCAPE it as text — the same thing this does to a section it
        // unwraps, for the same reason. Left as live bytes it is still markup to the parser,
        // which reads `<!…` as a bogus comment running to the next `>`: inside the `<pre><code>`
        // a code macro becomes, that `>` belongs to `</code>`, so the body vanished and the
        // element never closed, rendering the prose after it as inline code. Only the opening
        // tokens are escaped; nothing else in the remainder is touched, which is the point.
        //
        // Every LATER opener gets the same treatment, and that is a deduction rather than a
        // guess: reaching this branch means no `]]>` exists anywhere in the remainder, so each
        // one of them fails the very same test. A document that mentions CDATA once mentions it
        // twice, and escaping only the first left every other one eating to the next `>`.
        let Some(end) = after.find(CLOSE) else {
            out.push_str(ESCAPED_OPEN);
            out.push_str(&after.replace(OPEN, ESCAPED_OPEN));
            rest = "";
            break;
        };
        let (text, tail) = (&after[..end], &after[end + CLOSE.len()..]);
        for c in text.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                _ => out.push(c),
            }
        }
        rest = tail;
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

/// Whether a URL is a `data:` URI, tested on the prefix of a borrowed `&str` so a
/// multi-kilobyte base64 payload is never copied just to classify it (the case this
/// exists for). Case-insensitive and tolerant of leading whitespace, matching the
/// leniency browsers apply to the scheme.
fn is_data_uri(url: &str) -> bool {
    let url = url.trim_start();
    url.len() >= 5 && url.as_bytes()[..5].eq_ignore_ascii_case(b"data:")
}

/// `img` handler that drops `data:` URIs — upholding the `lk_core::markdown`
/// cleanliness contract (`scan_defects` finds no `InlineDataUri`) at the conversion
/// boundary. An inlined base64 image (HTML email trackers, embedded logos) converts
/// to a multi-kilobyte single line that bloats vault pages and LLM task inputs while
/// carrying zero retrievable knowledge — so it degrades to its alt text (the
/// loss-averse rule: keep the text content). A fetchable `http(s)` image keeps the
/// standard `![alt](src "title")` form.
fn img_without_data_uris(_: &dyn Handlers, element: &Element<'_>) -> Option<HandlerResult> {
    let src = element.node.attr("src")?;
    let src = &*src;
    let alt = element.node.attr("alt");
    let alt = alt.as_deref().unwrap_or_default();
    let title = element.node.attr("title");
    let title = title.as_deref().unwrap_or_default();

    use pulldown_cmark::{Event, LinkType, Tag, TagEnd};

    if is_data_uri(src) {
        return Some(serialize_inline(&[Event::Text(alt.into())]).into());
    }

    Some(
        serialize_inline(&[
            Event::Start(Tag::Image {
                link_type: LinkType::Inline,
                dest_url: src.into(),
                title: title.into(),
                id: "".into(),
            }),
            Event::Text(alt.into()),
            Event::End(TagEnd::Image),
        ])
        .into(),
    )
}

/// The readable core of a page as Markdown, with the title it stated, stripping boilerplate
/// (nav, ads, footers) via `dom_smoothie`.
///
/// Extraction is heuristic and mis-extracts on non-article pages (a sidebar, a near-empty
/// node), so a page without a core is an error naming why. The caller owns the fallback
/// because the right one differs: a feed reader keeps its known-clean summary, an importer of
/// a user-chosen file converts the whole page. Folding a full-page fallback in here would let
/// boilerplate longer than a clean summary silently replace it.
///
/// The caller also owns reference authority: `document_url` resolves the core's relative
/// references, and `convert` renders the core's HTML under the caller's dependency policy.
/// A page names itself in places a Markdown conversion cannot recover — `<title>`, Open Graph,
/// the heading readability discards as chrome — so the title is taken here, where those are
/// still visible.
pub fn readable_article(
    html: &str,
    document_url: Option<&url::Url>,
    convert: impl FnOnce(&str) -> Result<String, crate::SourceError>,
) -> Result<crate::fetch::ReadableArticle, crate::SourceError> {
    let article = dom_smoothie::Readability::new(html, document_url.map(url::Url::as_str), None)
        .and_then(|mut readability| readability.parse())
        .map_err(crate::fetch::NoArticle::from)?;
    let markdown = convert(&article.content)?;
    if markdown.trim().is_empty() {
        return Err(crate::fetch::NoArticle::Empty.into());
    }
    let title = Some(article.title.trim().to_string()).filter(|t| !t.is_empty());
    Ok(crate::fetch::ReadableArticle { title, markdown })
}

/// Convert an Atlassian Document Format node tree (Jira rich text) to Markdown.
pub fn adf_to_markdown(node: &Value) -> Result<String, crate::SourceError> {
    let mut events = Vec::new();
    render_adf(node, &mut events);
    stand_as_paragraph(&mut events, 0);
    let output = lk_core::markdown::serialize(
        &canonical_blocks(events),
        lk_core::markdown::OPTIONS,
        pulldown_cmark_to_cmark::Options {
            code_block_token_count: 3,
            list_token: '-',
            increment_ordered_list_bullets: true,
            ..Default::default()
        },
    )
    .map_err(|error| crate::SourceError::Parse(format!("ADF Markdown serialization: {error}")))?;
    Ok(output.trim_matches(['\r', '\n']).to_owned())
}

/// ADF marks can cover whitespace at a span's edges, text can end a line with spaces and a
/// paragraph can be empty. CommonMark can spell none of them and Jira displays none, so edge
/// whitespace moves outside emphasis, strong and strikethrough spans, spans and paragraphs left
/// empty disappear, and spaces and tabs ending a line drop. Those opening a task item's text
/// drop too: the writer leaves them bare after the marker, where CommonMark reads them as its
/// separator. The writer spells every line break as two spaces and a line ending, so a break
/// opening or ending a block, or a task's text, reads as nothing and a second break in a row as
/// a blank line: it ends a paragraph it stands directly in, and is one break anywhere else. A
/// heading holds one line, so a break inside it reads as a space. Code keeps its characters and takes the line endings CommonMark reads back
/// ([`code_block_text`], [`code_span_text`]).
fn representable_inlines(events: Vec<pulldown_cmark::Event<'_>>) -> Vec<pulldown_cmark::Event<'_>> {
    use pulldown_cmark::{CowStr, Event, Tag, TagEnd};

    fn append(text: &mut CowStr<'_>, suffix: &str) {
        let mut joined = text.to_string();
        joined.push_str(suffix);
        *text = joined.into();
    }
    fn push_text<'a>(output: &mut Vec<Event<'a>>, text: CowStr<'a>) {
        match output.last_mut() {
            _ if text.is_empty() => {}
            Some(Event::Text(previous)) => append(previous, &text),
            Some(Event::TaskListMarker(_)) => {
                let kept = text.trim_start_matches([' ', '\t']);
                if !kept.is_empty() {
                    output.push(Event::Text(kept.to_owned().into()));
                }
            }
            _ => output.push(Event::Text(text)),
        }
    }
    fn trim_line_end(output: &mut Vec<Event<'_>>) {
        if let Some(Event::Text(text)) = output.last_mut() {
            let kept = text.trim_end_matches([' ', '\t']).len();
            if kept == 0 {
                output.pop();
            } else {
                *text = text[..kept].to_owned().into();
            }
        }
    }
    fn take_whitespace(output: &mut Vec<Event<'_>>, at: usize, leading: bool) -> String {
        let Some(Event::Text(text)) = output.get_mut(at) else {
            return String::new();
        };
        let kept = if leading {
            text.trim_start()
        } else {
            text.trim_end()
        };
        let taken = if leading {
            &text[..text.len() - kept.len()]
        } else {
            &text[kept.len()..]
        }
        .to_owned();
        if kept.is_empty() {
            output.remove(at);
        } else {
            *text = kept.to_owned().into();
        }
        taken
    }

    let mut output = Vec::with_capacity(events.len());
    let mut spans = Vec::new();
    // The block each open tag other than a span is, innermost last: a paragraph a line break
    // may end, a heading that holds one line, or another tag.
    #[derive(PartialEq)]
    enum Open {
        Paragraph,
        Heading,
        Other,
    }
    let mut open = Vec::new();
    // The text of the open code block, whose line endings may span its text nodes.
    let mut code_block: Option<String> = None;
    // Text nodes merge first, so each run is joined once rather than copied per node.
    for event in pulldown_cmark::TextMergeStream::new(events.into_iter()) {
        match &event {
            Event::Start(tag)
                if !matches!(tag, Tag::Emphasis | Tag::Strong | Tag::Strikethrough) =>
            {
                open.push(match tag {
                    Tag::Paragraph => Open::Paragraph,
                    Tag::Heading { .. } => Open::Heading,
                    _ => Open::Other,
                });
            }
            Event::End(tag)
                if !matches!(
                    tag,
                    TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough
                ) =>
            {
                open.pop();
            }
            _ => {}
        }
        match event {
            Event::Text(text) => match code_block.as_mut() {
                Some(block) => block.push_str(&text),
                None => push_text(&mut output, text),
            },
            Event::Code(text) => output.push(Event::Code(code_span_text(text))),
            Event::Start(Tag::CodeBlock(_)) => {
                code_block = Some(String::new());
                output.push(event);
            }
            Event::End(TagEnd::CodeBlock) => {
                let text = code_block.take().unwrap_or_default();
                if !text.is_empty() {
                    output.push(Event::Text(code_block_text(&text).into()));
                }
                output.push(event);
            }
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough) => {
                spans.push(output.len());
                output.push(event);
            }
            Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                let Some(start) = spans.pop() else {
                    output.push(event);
                    continue;
                };
                let last = output.len() - 1;
                let trailing = if last > start {
                    take_whitespace(&mut output, last, false)
                } else {
                    String::new()
                };
                let leading = take_whitespace(&mut output, start + 1, true);
                if output.len() == start + 1 {
                    output.pop();
                } else {
                    output.push(event);
                }
                if !leading.is_empty() {
                    match start.checked_sub(1).and_then(|at| output.get_mut(at)) {
                        Some(Event::Text(previous)) => append(previous, &leading),
                        Some(Event::TaskListMarker(_)) => {}
                        _ => output.insert(start, Event::Text(leading.into())),
                    }
                }
                push_text(&mut output, trailing.into());
            }
            Event::HardBreak | Event::SoftBreak => {
                trim_line_end(&mut output);
                match output.last() {
                    // A break opening a block, or a task's text after its marker, reads as
                    // nothing: the writer's two-space break leaves its first line blank.
                    None
                    | Some(
                        Event::Start(
                            Tag::Paragraph | Tag::Heading { .. } | Tag::Item | Tag::TableCell,
                        )
                        | Event::TaskListMarker(_),
                    ) => {}
                    // A heading holds one line, so a break inside it reads as a space.
                    _ if open.last() == Some(&Open::Heading) => {
                        push_text(&mut output, " ".into());
                    }
                    // A second break leaves the writer's blank line, which ends a paragraph:
                    // directly in one it ends that paragraph, anywhere else it is one break.
                    Some(Event::HardBreak | Event::SoftBreak) => {
                        if spans.is_empty() && open.last() == Some(&Open::Paragraph) {
                            output.pop();
                            output.push(Event::End(TagEnd::Paragraph));
                            output.push(Event::Start(Tag::Paragraph));
                        }
                    }
                    _ => output.push(event),
                }
            }
            Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::TableCell,
            ) => {
                // A break ending a block reads as nothing, as do the spaces before it.
                trim_line_end(&mut output);
                while matches!(output.last(), Some(Event::HardBreak | Event::SoftBreak)) {
                    output.pop();
                    trim_line_end(&mut output);
                }
                if matches!(event, Event::End(TagEnd::Paragraph)) {
                    match output.as_slice() {
                        [.., Event::Start(Tag::Paragraph)] => {
                            output.pop();
                            continue;
                        }
                        // A task marker alone opens no paragraph: CommonMark reads it directly
                        // in its item, where a list nested below it stays nested.
                        [.., Event::Start(Tag::Paragraph), Event::TaskListMarker(_)] => {
                            output.remove(output.len() - 2);
                            continue;
                        }
                        _ => {}
                    }
                }
                output.push(event);
            }
            other => output.push(other),
        }
    }
    output
}

/// Code block text with the line endings CommonMark reads back: it reads CR, LF and CRLF alike,
/// each as LF.
pub(crate) fn code_block_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Code span text as CommonMark reads it back: a line ending inside a span reads as a space.
pub(crate) fn code_span_text(text: pulldown_cmark::CowStr<'_>) -> pulldown_cmark::CowStr<'_> {
    if text.contains(['\r', '\n']) {
        text.replace("\r\n", " ").replace(['\r', '\n'], " ").into()
    } else {
        text
    }
}

fn render_adf<'a>(node: &'a Value, events: &mut Vec<pulldown_cmark::Event<'a>>) {
    use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Tag};

    let tag = match node.get("type").and_then(Value::as_str).unwrap_or("") {
        "text" => {
            render_adf_text(node, events);
            return;
        }
        "hardBreak" => {
            events.push(Event::HardBreak);
            return;
        }
        "rule" => {
            events.push(Event::Rule);
            return;
        }
        "mention" | "emoji" => {
            events.push(Event::Text(
                adf_attr(node, "text")
                    .or_else(|| adf_attr(node, "shortName"))
                    .unwrap_or("")
                    .into(),
            ));
            return;
        }
        "heading" => {
            let level = match node["attrs"]["level"].as_u64().unwrap_or(1) {
                0 | 1 => HeadingLevel::H1,
                2 => HeadingLevel::H2,
                3 => HeadingLevel::H3,
                4 => HeadingLevel::H4,
                5 => HeadingLevel::H5,
                _ => HeadingLevel::H6,
            };
            Tag::Heading {
                level,
                id: None,
                classes: vec![],
                attrs: vec![],
            }
        }
        "paragraph" => Tag::Paragraph,
        "bulletList" | "taskList" | "decisionList" => Tag::List(None),
        "orderedList" => Tag::List(Some(node["attrs"]["order"].as_u64().unwrap_or(1))),
        "codeBlock" => {
            // ADF renders unsupported language labels as plain code; fence info is single-line.
            let language = adf_attr(node, "language")
                .filter(|language| !language.contains(['\r', '\n']))
                .unwrap_or("");
            let tag = Tag::CodeBlock(CodeBlockKind::Fenced(language.into()));
            events.push(Event::Start(tag));
            let mut terminated = true;
            if let Some(content) = node.get("content").and_then(Value::as_array) {
                for child in content {
                    if let Some(text) = child.get("text").and_then(Value::as_str) {
                        events.push(Event::Text(text.into()));
                        if !text.is_empty() {
                            terminated = text.ends_with(['\r', '\n']);
                        }
                    }
                }
            }
            if !terminated {
                events.push(Event::Text("\n".into()));
            }
            events.push(Event::End(pulldown_cmark::TagEnd::CodeBlock));
            return;
        }
        "blockquote" => Tag::BlockQuote(None),
        "table" => {
            render_adf_table(node, events);
            return;
        }
        _ => {
            if node.get("content").and_then(Value::as_array).is_some() {
                render_adf_children(node, events);
            } else if let Some(attrs) = node.get("attrs").and_then(Value::as_object)
                && let Some(value) = ["url", "href", "text", "title"]
                    .into_iter()
                    .find_map(|key| attrs.get(key).and_then(Value::as_str))
            {
                events.push(Event::Text(value.into()));
            }
            return;
        }
    };
    let end = tag.to_end();
    let list = matches!(tag, Tag::List(_));
    events.push(Event::Start(tag));
    if list {
        render_adf_items(node, events);
    } else {
        render_adf_children(node, events);
    }
    events.push(Event::End(end));
}

/// A node's children. Paragraphs, headings, captions and task and decision items hold inline
/// content; every other node holds blocks, where a child rendering inline content (a card's
/// link) is a paragraph of its own.
fn render_adf_children<'a>(node: &'a Value, events: &mut Vec<pulldown_cmark::Event<'a>>) {
    let blocks = !matches!(
        node["type"].as_str(),
        Some("paragraph" | "heading" | "caption" | "taskItem" | "decisionItem")
    );
    for child in adf_children(node) {
        let start = events.len();
        render_adf(child, events);
        if blocks {
            stand_as_paragraph(events, start);
        }
    }
}

/// Wraps the inline run opening `events[start..]` in a paragraph, where it stands in place of a
/// block.
fn stand_as_paragraph(events: &mut Vec<pulldown_cmark::Event<'_>>, start: usize) {
    use pulldown_cmark::{Event, Tag, TagEnd};
    let end = events[start..]
        .iter()
        .position(|event| !is_inline(event))
        .map_or(events.len(), |run| start + run);
    if end > start {
        events.insert(end, Event::End(TagEnd::Paragraph));
        events.insert(start, Event::Start(Tag::Paragraph));
    }
}

/// A list's items. A task's marker opens its first paragraph, as CommonMark reads it, or stands
/// alone in a task opening with none. A list nested directly in a list, as ADF nests a task
/// list, belongs to the item before it, where CommonMark nests it.
fn render_adf_items<'a>(list: &'a Value, events: &mut Vec<pulldown_cmark::Event<'a>>) {
    use pulldown_cmark::{Event, Tag, TagEnd};
    let mut open = false;
    for child in adf_children(list) {
        let item = matches!(
            child["type"].as_str(),
            Some("listItem" | "taskItem" | "blockTaskItem" | "decisionItem")
        );
        if item && open {
            events.push(Event::End(TagEnd::Item));
        }
        if item || !open {
            events.push(Event::Start(Tag::Item));
            open = true;
        }
        let start = events.len();
        if item {
            render_adf_children(child, events);
        } else {
            render_adf(child, events);
        }
        stand_as_paragraph(events, start);
        if matches!(child["type"].as_str(), Some("taskItem" | "blockTaskItem")) {
            let at = match events.get(start) {
                Some(Event::Start(Tag::Paragraph)) => start + 1,
                _ => start,
            };
            events.insert(
                at,
                Event::TaskListMarker(adf_attr(child, "state") == Some("DONE")),
            );
        }
    }
    if open {
        events.push(Event::End(TagEnd::Item));
    }
}

fn adf_children(node: &Value) -> impl Iterator<Item = &Value> {
    node.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// `events` in the block structure CommonMark reads back: inlines become
/// [`representable_inlines`], so a block rendering nothing is none, and a list is tight unless
/// an item holds more than one block. A loose list keeps every item's paragraphs and a tight one
/// none: two blocks of one item may need the blank line between them that makes a list loose,
/// while a single block never does.
fn canonical_blocks(events: Vec<pulldown_cmark::Event<'_>>) -> Vec<pulldown_cmark::Event<'_>> {
    tight_lists(representable_inlines(events))
}

fn is_inline(event: &pulldown_cmark::Event<'_>) -> bool {
    use pulldown_cmark::{Event, TagEnd};
    let inline_tag = |tag: TagEnd| {
        matches!(
            tag,
            TagEnd::Emphasis
                | TagEnd::Strong
                | TagEnd::Strikethrough
                | TagEnd::Superscript
                | TagEnd::Subscript
                | TagEnd::Link
                | TagEnd::Image
        )
    };
    match event {
        Event::Start(tag) => inline_tag(tag.to_end()),
        Event::End(tag) => inline_tag(*tag),
        Event::Text(_)
        | Event::Code(_)
        | Event::InlineMath(_)
        | Event::DisplayMath(_)
        | Event::InlineHtml(_)
        | Event::FootnoteReference(_)
        | Event::SoftBreak
        | Event::HardBreak
        | Event::TaskListMarker(_) => true,
        Event::Html(_) | Event::Rule => false,
    }
}

fn tight_lists(events: Vec<pulldown_cmark::Event<'_>>) -> Vec<pulldown_cmark::Event<'_>> {
    use pulldown_cmark::{Event, Tag};
    enum Open {
        List { index: usize },
        Item { blocks: usize },
        Other,
    }
    // Whether each list, in the order it opens, is loose.
    let mut loose = Vec::new();
    let mut open = Vec::new();
    for event in &events {
        if matches!(event, Event::Start(_) | Event::Rule)
            && let Some(Open::Item { blocks }) = open.last_mut()
        {
            *blocks += 1;
        }
        match event {
            Event::Start(Tag::List(_)) => {
                open.push(Open::List { index: loose.len() });
                loose.push(false);
            }
            Event::Start(Tag::Item) => open.push(Open::Item { blocks: 0 }),
            Event::Start(_) => open.push(Open::Other),
            Event::End(_) => {
                if let Some(Open::Item { blocks }) = open.pop()
                    && blocks > 1
                    && let Some(Open::List { index }) = open.last()
                {
                    loose[*index] = true;
                }
            }
            _ => {}
        }
    }

    enum Frame {
        List { tight: bool },
        Item { tight: bool },
        Unwrapped,
        Other,
    }
    let mut loose = loose.into_iter();
    let mut open = Vec::new();
    let mut output = Vec::with_capacity(events.len());
    for event in events {
        match &event {
            Event::Start(Tag::Paragraph)
                if matches!(open.last(), Some(Frame::Item { tight: true })) =>
            {
                open.push(Frame::Unwrapped);
                continue;
            }
            Event::Start(Tag::List(_)) => open.push(Frame::List {
                tight: !loose.next().unwrap_or_default(),
            }),
            Event::Start(Tag::Item) => open.push(Frame::Item {
                tight: matches!(open.last(), Some(Frame::List { tight: true })),
            }),
            Event::Start(_) => open.push(Frame::Other),
            Event::End(_) => {
                if let Some(Frame::Unwrapped) = open.pop() {
                    continue;
                }
            }
            _ => {}
        }
        output.push(event);
    }
    output
}

fn render_adf_table<'a>(node: &'a Value, events: &mut Vec<pulldown_cmark::Event<'a>>) {
    let mut html = String::from("<table>");
    for row in node
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if row["type"] != "tableRow" {
            continue;
        }
        html.push_str("<tr>");
        for cell in row
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let tag = match cell["type"].as_str() {
                Some("tableHeader") => "th",
                Some("tableCell") => "td",
                _ => continue,
            };
            html.push('<');
            html.push_str(tag);
            for attribute in ["rowspan", "colspan"] {
                if let Some(span) = cell["attrs"][attribute].as_u64().filter(|span| *span > 1) {
                    html.push_str(&format!(" {attribute}=\"{span}\""));
                }
            }
            html.push('>');
            let mut content = Vec::new();
            match cell
                .get("content")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
            {
                Some([paragraph]) if paragraph["type"] == "paragraph" => {
                    render_adf_children(paragraph, &mut content);
                }
                _ => render_adf_children(cell, &mut content),
            }
            pulldown_cmark::html::push_html(&mut html, tight_lists(content).into_iter());
            html.push_str(&format!("</{tag}>"));
        }
        html.push_str("</tr>");
    }
    html.push_str("</table>");
    // Parsed as a document ends, with a line ending, which an HTML block's text keeps.
    let markdown = format!("{}\n", html_to_markdown(&html));
    let input = lk_core::markdown::MarkdownInput::from_text(&markdown);
    for event in input.events(lk_core::markdown::OPTIONS) {
        events.push(event.into_static());
    }
}

fn adf_attr<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    node.get("attrs")
        .and_then(|a| a.get(key))
        .and_then(Value::as_str)
}

fn render_adf_text<'a>(node: &'a Value, events: &mut Vec<pulldown_cmark::Event<'a>>) {
    use pulldown_cmark::{Event, LinkType, Tag};

    let marks = node.get("marks").and_then(Value::as_array);
    let tags = marks
        .into_iter()
        .flatten()
        .rev()
        .filter_map(|mark| {
            Some(match mark["type"].as_str()? {
                "strong" => Tag::Strong,
                "em" => Tag::Emphasis,
                "strike" => Tag::Strikethrough,
                "link" => Tag::Link {
                    link_type: LinkType::Inline,
                    dest_url: adf_attr(mark, "href").unwrap_or("").into(),
                    title: adf_attr(mark, "title").unwrap_or("").into(),
                    id: "".into(),
                },
                _ => return None,
            })
        })
        .collect::<Vec<_>>();
    for tag in &tags {
        events.push(Event::Start(tag.clone()));
    }
    let text = node
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .into();
    events.push(
        if marks
            .into_iter()
            .flatten()
            .any(|mark| mark["type"] == "code")
        {
            Event::Code(text)
        } else {
            Event::Text(text)
        },
    );
    for tag in tags.into_iter().rev() {
        events.push(Event::End(tag.to_end()));
    }
}

/// Convert Slack mrkdwn through its own lexical grammar. Ordinary text and resolved
/// labels remain literal; only source-declared Slack constructs create Markdown structure.
pub fn slack_to_markdown(
    text: &str,
    users: &HashMap<String, String>,
) -> Result<String, crate::SourceError> {
    crate::slack::mrkdwn::render(text, users)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Machine state is not prose. Degraded to text it welds onto the surrounding words
    /// with no separator — a status macro's base64 state blob and a task's UUID land
    /// mid-sentence, and one real Confluence page came out 30% that. The macro's and the
    /// task's actual content must survive intact.
    #[test]
    fn machine_state_never_becomes_body_text() {
        let macro_html = concat!(
            "<p>Before</p>",
            r#"<ac:structured-macro ac:name="status">"#,
            r#"<ac:parameter ac:name="title">검증</ac:parameter>"#,
            r#"<ac:parameter ac:name="source">JTdCJTIybmFtZSUyMiUzQQ==</ac:parameter>"#,
            "<ac:rich-text-body><p>Real body</p></ac:rich-text-body>",
            "</ac:structured-macro>",
            "<p>After</p>",
        );
        let md = html_to_markdown(macro_html);
        assert!(
            !md.contains("JTdC"),
            "no encoded settings may reach the page:\n{md}"
        );
        assert!(
            !md.contains("검증"),
            "nor a parameter's display value:\n{md}"
        );
        assert!(
            md.contains("Before") && md.contains("After"),
            "prose survives:\n{md}"
        );
        assert!(
            md.contains("Real body"),
            "the macro's own content survives:\n{md}"
        );

        // A task list is far more common than a roadmap macro, and carries three of these.
        let task_html = concat!(
            "<ac:task-list><ac:task>",
            "<ac:task-id>17</ac:task-id>",
            "<ac:task-uuid>0e6f1a-9c</ac:task-uuid>",
            "<ac:task-status>incomplete</ac:task-status>",
            "<ac:task-body><span>Ship the thing</span></ac:task-body>",
            "</ac:task></ac:task-list>",
        );
        let md = html_to_markdown(task_html);
        assert_eq!(
            md, "-   [ ] Ship the thing",
            "a task keeps its prose and its state, and nothing of its identity:\n{md}"
        );
    }

    /// Storage format puts a code macro's body in CDATA, which an HTML5 parser reads as a
    /// bogus COMMENT and drops — so every Confluence code block arrived empty, silently.
    /// Recovering it is only half: left as an unknown element the body degrades to a
    /// paragraph and the converter MARKDOWN-ESCAPES it, injecting backslashes into the
    /// code. It has to arrive as a fenced block, which is the only form that reproduces
    /// the source text.
    #[test]
    fn a_code_body_survives_cdata_and_arrives_as_code_not_escaped_prose() {
        let md = html_to_markdown(concat!(
            r#"<ac:structured-macro ac:name="code">"#,
            r#"<ac:parameter ac:name="language">json</ac:parameter>"#,
            r#"<ac:plain-text-body><![CDATA[{ "a": [1, 2], "b": "x_y", "c": a < b }]]></ac:plain-text-body>"#,
            "</ac:structured-macro>",
        ));
        assert!(md.starts_with("```"), "a code body is a code block:\n{md}");
        assert!(
            md.contains(r#"{ "a": [1, 2], "b": "x_y", "c": a < b }"#),
            "reproduced verbatim — no markdown escaping, no lost `<`:\n{md}"
        );
        assert!(!md.contains("\\["), "no injected backslashes:\n{md}");
    }

    /// A Cloud smart-link carries its settings the same way a macro does, welding a URL
    /// onto the fallback text beside it. The fallback is the readable half and stays.
    #[test]
    fn a_smart_link_keeps_its_fallback_and_drops_its_settings() {
        let md = html_to_markdown(concat!(
            "<p>See <ac:adf-extension><ac:adf-node type=\"inline-card\">",
            r#"<ac:adf-attribute key="url">https://x.example/1</ac:adf-attribute>"#,
            "</ac:adf-node><ac:adf-fallback>the card</ac:adf-fallback></ac:adf-extension></p>",
        ));
        assert_eq!(md, "See the card", "settings out, fallback kept:\n{md}");
    }

    /// An extension's children are ALTERNATIVE renderings of one thing — the ADF node, and a
    /// fallback written for consumers that do not read ADF. Emitted as siblings, a Cloud
    /// panel said everything twice, and Cloud emits both halves for every bodied extension.
    #[test]
    fn an_adf_extension_is_rendered_once() {
        assert_eq!(
            html_to_markdown(concat!(
                r#"<ac:adf-extension><ac:adf-node type="panel">"#,
                r#"<ac:adf-attribute key="panel-type">warning</ac:adf-attribute>"#,
                "<ac:adf-content><p>Do not deploy on Friday.</p></ac:adf-content></ac:adf-node>",
                r#"<ac:adf-fallback><div class="panel"><p>Do not deploy on Friday.</p></div>"#,
                "</ac:adf-fallback></ac:adf-extension>",
            )),
            "Do not deploy on Friday."
        );
        // Offering no fallback, the node's own content is the only alternative there is.
        assert_eq!(
            html_to_markdown(concat!(
                r#"<ac:adf-extension><ac:adf-node type="panel">"#,
                "<ac:adf-content><p>Only copy.</p></ac:adf-content>",
                "</ac:adf-node></ac:adf-extension>",
            )),
            "Only copy."
        );
        // A fallback is what to use when the thing before it cannot be used, so a fallback
        // that is only a placeholder never displaces the body it stands in for.
        assert_eq!(
            html_to_markdown(concat!(
                r#"<ac:adf-extension><ac:adf-node type="extension">"#,
                "<ac:adf-content><p>The real macro body.</p></ac:adf-content></ac:adf-node>",
                "<ac:adf-fallback><p>This macro is not available.</p></ac:adf-fallback>",
                "</ac:adf-extension>",
            )),
            "The real macro body."
        );
        // Each child is asked for its OWN rendering, so one that is not an element wrapper
        // is not skipped over into nothing.
        assert_eq!(
            html_to_markdown("<p>Before</p><ac:adf-extension>Bare text</ac:adf-extension>"),
            "Before\n\nBare text"
        );
        // The children are asked WHICH they are, never where they sit — a rule keyed to
        // position carries the premise that the fallback comes second, and a premise that
        // fails does so silently, handing the stand-in the win it must never have.
        assert_eq!(
            html_to_markdown(concat!(
                "<ac:adf-extension><ac:adf-fallback>STAND-IN</ac:adf-fallback>",
                r#"<ac:adf-node type="panel"><ac:adf-content><p>The body.</p>"#,
                "</ac:adf-content></ac:adf-node></ac:adf-extension>",
            )),
            "The body."
        );
    }

    /// Only a section that CLOSES is one, and a document with no CDATA at all must come back
    /// untouched.
    ///
    /// Every HTML source shares this converter, so an unterminated `<![CDATA[` is far likelier
    /// to be prose about XML than a truncated Confluence body. Reading the remainder of the
    /// document as its content escaped the rest of a newsletter into literal markup.
    ///
    /// Having judged it text, it is escaped AS text. Left as live bytes it was still markup to
    /// the parser — `<!…` opens a bogus comment running to the next `>`, which inside the
    /// `<pre><code>` a code macro becomes is the one in `</code>`, so the body disappeared and
    /// the element never closed, rendering the prose after it as inline code.
    #[test]
    fn cdata_edges_are_exact() {
        assert_eq!(
            html_to_markdown("<p>raw <![CDATA[ token</p><p>Next paragraph</p>"),
            "raw <!\\[CDATA\\[ token\n\nNext paragraph"
        );
        // And every LATER opener, which is a deduction rather than a guess: no `]]>` exists
        // anywhere in the remainder, so each one fails the same test. Escaping only the first
        // left the rest eating to the next `>`, and a document that mentions CDATA once
        // mentions it twice.
        assert_eq!(
            html_to_markdown("<p>a <![CDATA[ x</p><p>b <![CDATA[ y</p><p>TAIL</p>"),
            "a <!\\[CDATA\\[ x\n\nb <!\\[CDATA\\[ y\n\nTAIL"
        );
        // The shape that corrupted: a well-formed code body whose section never closes. The
        // body survives, the fence closes, and the paragraph after it is a paragraph.
        assert_eq!(
            html_to_markdown(concat!(
                "<ac:plain-text-body><![CDATA[fn main() {}</ac:plain-text-body>",
                "<p>Next section</p>",
            )),
            "```\n<![CDATA[fn main() {}\n```\n\nNext section"
        );
        assert_eq!(html_to_markdown("<p>plain</p>"), "plain");
        assert_eq!(html_to_markdown("<p><![CDATA[]]>empty</p>"), "empty");
    }

    /// The one place the CDATA unwrap and the tag rewrite disagree, pinned so it is a decided
    /// property rather than an accident — and so anything that changes it has to say why.
    ///
    /// `unwrap_cdata` does not share the raw-text skipping, so inside a RAWTEXT element it
    /// escapes text a parser would have read as text. The exposure is the raw-text elements
    /// whose content is KEPT — `xmp`/`iframe`/`noembed`/`noframes`/`noscript`, the cases below —
    /// and the cost is a literal entity; see `normalize_storage_format` for why closing it is
    /// not worth what closing it would cost.
    #[test]
    fn cdata_inside_a_raw_text_element_keeps_its_entities() {
        assert_eq!(
            html_to_markdown("<xmp>sample <![CDATA[a < b & c]]> end</xmp>"),
            "sample a \\&lt; b \\&amp; c end"
        );
        // The same holds for the bare opening token of a section that never closes. Escaping
        // that one buys nothing here — RAWTEXT has no bogus-comment state to protect against —
        // so this is the second shape the gap takes, not a separate one.
        assert_eq!(
            html_to_markdown("<xmp>text <![CDATA[ unterminated</xmp>"),
            "text \\&lt;!\\[CDATA\\[ unterminated"
        );
        // `iframe` and `noscript` are the reachable two — RSS full-text fetching pulls arbitrary
        // pages — so both are pinned by name rather than left standing behind `xmp`. `noscript`
        // is raw text that is KEPT, which is what puts it in this set and not in the dropped one.
        assert_eq!(
            html_to_markdown("<iframe>fallback mentions <![CDATA[ never closes</iframe>"),
            "fallback mentions \\&lt;!\\[CDATA\\[ never closes"
        );
        assert_eq!(
            html_to_markdown("<noscript>alt text <![CDATA[a < b]]> end</noscript>"),
            "alt text a \\&lt; b end"
        );
        // A text box is RCDATA, so the entities decode again and nothing shows.
        assert_eq!(
            html_to_markdown("<textarea>note <![CDATA[a < b & c]]> end</textarea>"),
            "note a < b \\& c end"
        );
    }

    /// A resource identifier carries its label in an ATTRIBUTE, so degrading it to its
    /// empty text drops the reference entirely — every Confluence→Confluence
    /// cross-reference, which is exactly the material a knowledge vault wants.
    #[test]
    fn a_resource_identifier_keeps_the_label_its_attribute_carries() {
        assert_eq!(
            html_to_markdown(
                r#"<p>See <ac:link><ri:page ri:content-title="Design Notes"/></ac:link></p>"#
            ),
            "See Design Notes"
        );
        assert_eq!(
            html_to_markdown(
                r#"<p>File <ac:link><ri:attachment ri:filename="spec.pdf"/></ac:link></p>"#
            ),
            "File spec.pdf"
        );
        // An opaque account id is machine state; emitting it would be the very defect the
        // rest of this file prevents, so a user mention stays dropped.
        assert_eq!(
            html_to_markdown(
                r#"<p>Ask <ac:link><ri:user ri:account-id="557058:abc"/></ac:link></p>"#
            ),
            "Ask"
        );
    }

    /// An external reference, an inline date and an emoji carry what the reader saw in an
    /// attribute exactly as a page reference does, so degrading them to their empty text
    /// dropped them silently — a sentence lost its link, its date, or its glyph with nothing
    /// left behind to notice.
    #[test]
    fn every_attribute_borne_value_survives_its_empty_element() {
        assert_eq!(
            html_to_markdown(
                r#"<p>See <ac:link><ri:url ri:value="https://example.com/doc"/></ac:link>.</p>"#
            ),
            "See https://example.com/doc."
        );
        assert_eq!(
            html_to_markdown(r#"<p>Due <time datetime="2020-12-25"/> for review.</p>"#),
            "Due 2020-12-25 for review."
        );
        assert_eq!(
            html_to_markdown(r#"<p>Great <ac:emoticon ac:emoji-fallback="🙂"/> work</p>"#),
            "Great 🙂 work"
        );
        // Where an element carries both, its text is what the page reads.
        assert_eq!(
            html_to_markdown(r#"<p>On <time datetime="2020-12-25">Christmas</time>.</p>"#),
            "On Christmas."
        );
    }

    /// An XHTML empty element must not adopt the content that follows it. HTML has no
    /// self-closing form for a non-void element, so `<ac:parameter …/>` opens one and takes
    /// every following sibling as a child — which the handler that drops it then drops too.
    /// Confluence writes an unset parameter exactly this way and puts parameters BEFORE the
    /// body, so the macro's entire content disappeared: total, silent, and on the ordinary
    /// shape of the input rather than an exotic one.
    #[test]
    fn an_empty_element_does_not_swallow_what_follows_it() {
        assert_eq!(
            html_to_markdown(
                r#"<ac:structured-macro ac:name="info"><ac:parameter ac:name="icon"/><ac:rich-text-body><p>IMPORTANT NOTICE</p></ac:rich-text-body></ac:structured-macro>"#
            ),
            "IMPORTANT NOTICE"
        );
        // The same shape costs a code macro the body the CDATA fix exists to recover.
        assert_eq!(
            html_to_markdown(
                r#"<ac:structured-macro ac:name="code"><ac:parameter ac:name="language"/><ac:plain-text-body><![CDATA[let x = 1;]]></ac:plain-text-body></ac:structured-macro>"#
            ),
            "```\nlet x = 1;\n```"
        );
        // A task list is deleted whole, since its id opens before the body that names it.
        assert_eq!(
            html_to_markdown(
                r#"<ac:task-list><ac:task><ac:task-id/><ac:task-status>incomplete</ac:task-status><ac:task-body>Ship the thing</ac:task-body></ac:task></ac:task-list>"#
            ),
            "-   [ ] Ship the thing"
        );
        // And a resource identifier — handled by attribute, children ignored — takes the
        // rest of the paragraph with it.
        assert_eq!(
            html_to_markdown(
                r#"<p>A <ac:link><ri:page ri:content-title="T"/></ac:link> <span>and B</span></p>"#
            ),
            "A T and B"
        );
    }

    /// Void elements keep their form: an HTML parser reads `<br></br>` as TWO breaks, so
    /// expanding those would invent content instead of preserving it.
    #[test]
    fn a_void_element_is_not_given_a_closing_tag() {
        assert_eq!(html_to_markdown("<p>one<br/>two</p>"), "one  \ntwo");
        assert_eq!(
            html_to_markdown(r#"<p><img src="https://x.example/a.png" alt="ALT"/>after</p>"#),
            "![ALT](https://x.example/a.png)after"
        );
    }

    /// Each element this converter treats specially is claimed by exactly ONE rule.
    ///
    /// Registering a tag twice is silent: the later handler wins and the earlier becomes dead
    /// code that still reads as live. Naming a REWRITTEN element is silent the other way — the
    /// rewrite runs first, so by the time handlers see the document that name is gone and its
    /// handler never fires. Neither surfaces as a failure anywhere, so the overlap is what has
    /// to be impossible rather than the symptom.
    #[test]
    fn no_element_is_claimed_by_two_rules() {
        let mut claimed: Vec<&str> = Vec::new();
        for handled in [
            MACHINE_STATE_ELEMENTS,
            &["ac:task-status"],
            &["ac:link-body", "ac:plain-text-link-body"],
            &["ac:link"],
            &["ac:adf-extension"],
            &["img"],
        ] {
            claimed.extend(handled);
        }
        claimed.extend(ATTRIBUTE_BORNE_TEXT.iter().map(|(tag, _)| *tag));
        let mut seen = std::collections::HashSet::new();
        for tag in &claimed {
            assert!(seen.insert(*tag), "`{tag}` is registered by two handlers");
        }
        for (rewritten, _, _) in REWRITTEN_ELEMENTS {
            assert!(
                !seen.contains(rewritten),
                "`{rewritten}` is rewritten before any handler could see it"
            );
        }
    }

    /// A stylesheet and a script are machine state arriving from ordinary HTML rather than from
    /// Confluence, and the rule is about what the text IS. One real vault page carries
    /// `.abbel-fig { display: block; … }` mid-article, lifted out of an RSS feed's `<style>`.
    #[test]
    fn a_stylesheet_is_not_prose() {
        assert_eq!(
            html_to_markdown("<p>Lead</p><style>.fig { display: block; }</style><p>Body</p>"),
            "Lead\n\nBody"
        );
        assert_eq!(
            html_to_markdown(r#"<p>Lead</p><script>var x = "<div/>";</script><p>Body</p>"#),
            "Lead\n\nBody"
        );
        // A text box holds what a person typed, so it is prose and stays.
        assert_eq!(
            html_to_markdown("<textarea>user typed this</textarea>"),
            "user typed this"
        );
    }

    /// A checklist is where a working page keeps its decisions and follow-ups. Left unmapped,
    /// its items degraded to bare text and ran together into one string, taking the list —
    /// and with it which items were done — with them.
    #[test]
    fn a_task_list_arrives_as_a_checklist() {
        assert_eq!(
            html_to_markdown(
                r#"<ac:task-list><ac:task><ac:task-id>1</ac:task-id><ac:task-status>complete</ac:task-status><ac:task-body>Rotate the signing key</ac:task-body></ac:task><ac:task><ac:task-id>2</ac:task-id><ac:task-status>incomplete</ac:task-status><ac:task-body>Update the runbook</ac:task-body></ac:task></ac:task-list>"#
            ),
            "-   [x] Rotate the signing key\n-   [ ] Update the runbook"
        );
    }

    /// A rewritten element is matched by NAME on both halves. Testing for the bare open token
    /// while replacing every close tag left one carrying an attribute unmatched on open and
    /// matched on close, so the replacement closed an enclosing block early.
    #[test]
    fn a_rewritten_element_is_matched_with_its_attributes() {
        assert_eq!(
            html_to_markdown(
                r#"<ac:plain-text-body id="x"><![CDATA[let x = 1;]]></ac:plain-text-body>"#
            ),
            "```\nlet x = 1;\n```"
        );
    }

    /// A parser reads a script, a stylesheet and a text box as TEXT, so a `/>` inside one is
    /// not a tag. Rewriting there is a pre-parse pass corrupting the document it exists to
    /// leave alone: `var x = "<div/>"` came back carrying an injected `</div>` inside the
    /// JavaScript string.
    #[test]
    fn raw_text_content_is_never_rewritten() {
        for html in [
            r#"<p>A</p><script>var x = "<div/>";</script>"#,
            r#"<p>A</p><style>.x{content:"<i/>"}</style>"#,
            r#"<p>A</p><TEXTAREA><ac:parameter/></TEXTAREA>"#,
            // What ends the span is an end tag whose NAME matches, which HTML decides on the
            // character after it. Matching the name as a mere prefix ended the span at a
            // person's own words and rewrote everything they typed after them — and a text
            // box is the raw-text element whose content is kept rather than dropped, so
            // nothing else would have caught it.
            r#"<textarea>I typed </textareas> then <div/> too</textarea>"#,
            r#"<p>A</p><iframe>x </iframes> <div/> y</iframe>"#,
            r#"<p>A</p><textarea>never closed <div/>"#,
            // HTML ends a tag name on ASCII whitespace only, so a parser reads these as
            // unclosed spans. A Unicode whitespace test closes them instead — the same early
            // ending by another route, and an ideographic space is ordinary CJK text.
            "<textarea>t</textarea\u{3000}> x <div/> y</textarea>",
            "<textarea>t</textarea\u{00A0}> x <div/> y</textarea>",
            // Scripting is a parser's default, which makes this raw text like the rest; it is
            // ordinary in email and fetched articles as a lazy-loaded image's fallback.
            r#"<p>A</p><noscript>var x = "<div/>";</noscript><p>B</p>"#,
        ] {
            let md = html_to_markdown(html);
            assert!(
                !md.contains("</div>") && !md.contains("</i>") && !md.contains("</ac:parameter>"),
                "an end tag was injected into raw text:\n{md}"
            );
        }
        // The span still ends where it really ends, whatever the end tag's case or spacing.
        for html in [
            "<TEXTAREA>typed</TEXTAREA><p>After</p>",
            "<textarea>typed</textarea ><p>After</p>",
        ] {
            assert!(
                html_to_markdown(html).contains("After"),
                "the raw-text span swallowed the document"
            );
        }
    }

    /// The scan follows the tokenizer's tag states, so a `/>` counts only where the parser
    /// would see one — inside a quoted attribute value it is value text, and a URL ending in
    /// a slash does not turn its element empty.
    #[test]
    fn a_slash_inside_an_attribute_value_does_not_close_the_tag() {
        assert_eq!(
            html_to_markdown(r#"<p>A <ac:link><ri:page ri:content-title="a/>b"/></ac:link> B</p>"#),
            "A a/>b B"
        );
        // A comment's contents are not markup either.
        assert_eq!(
            html_to_markdown(r#"<p>A<!-- <ac:parameter ac:name="x"/> -->B</p>"#),
            "AB"
        );
    }

    /// A link can carry the label of its target AND the display text its author typed. Left
    /// as siblings they weld into one word that is on neither the page nor in any vocabulary
    /// downstream recognises — so they are separated, and a link carrying only one of the two
    /// gains no stray space from the rule.
    #[test]
    fn a_link_keeps_its_target_and_its_display_text_apart() {
        assert_eq!(
            html_to_markdown(
                r#"<p>See <ac:link><ri:page ri:content-title="Design Notes"/><ac:plain-text-link-body><![CDATA[the notes]]></ac:plain-text-link-body></ac:link>.</p>"#
            ),
            "See Design Notes the notes."
        );
        assert_eq!(
            html_to_markdown(
                r#"<p>See <ac:link ac:anchor="Sec"><ac:plain-text-link-body><![CDATA[that section]]></ac:plain-text-link-body></ac:link>.</p>"#
            ),
            "See that section."
        );
        assert_eq!(
            html_to_markdown(
                r#"<p>See <ac:link><ri:page ri:content-title="Design Notes"/></ac:link>.</p>"#
            ),
            "See Design Notes."
        );
    }

    use serde_json::json;

    fn text(text: &str, marks: &[&str]) -> Value {
        let marks = marks.iter().map(|mark| json!({"type": mark}));
        json!({"type": "text", "text": text, "marks": marks.collect::<Vec<_>>()})
    }

    fn paragraph_node(content: Vec<Value>) -> Value {
        json!({"type": "paragraph", "content": content})
    }

    /// `adf` as Markdown, checked to convert as well beside a strikethrough only inline HTML can
    /// express: that form reads the whole document back, so any event the converter emits that
    /// CommonMark does not reproduce would refuse the document.
    fn converted(adf: &Value) -> String {
        let markdown = adf_to_markdown(adf).unwrap();
        if adf["type"] == "doc" {
            let mut beside = adf.clone();
            beside["content"].as_array_mut().unwrap().push(
                json!({"type": "paragraph", "content": [
                {"type": "text", "text": "취소.", "marks": [{"type": "strike"}]},
                {"type": "text", "text": "다음"}]}),
            );
            let beside = adf_to_markdown(&beside).unwrap_or_else(|error| panic!("{adf}: {error}"));
            assert!(beside.ends_with("<del>취소.</del>다음"), "{adf}\n{beside}");
        }
        markdown
    }

    #[test]
    fn adf_paragraph_with_marks_and_link() {
        let adf = json!({
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "see "},
                    {"type": "text", "text": "the docs", "marks": [
                        {"type": "strong"},
                        {"type": "link", "attrs": {"href": "https://x.io"}}
                    ]},
                    {"type": "text", "text": " now"}
                ]
            }]
        });
        assert_eq!(converted(&adf), "see [**the docs**](https://x.io) now");
    }

    #[test]
    fn adf_heading_and_bullets() {
        let adf = json!({
            "type": "doc",
            "content": [
                {"type": "heading", "attrs": {"level": 2},
                 "content": [{"type": "text", "text": "Plan"}]},
                {"type": "bulletList", "content": [
                    {"type": "listItem", "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "first"}]}]},
                    {"type": "listItem", "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "second"}]}]}
                ]}
            ]
        });
        assert_eq!(converted(&adf), "## Plan\n\n- first\n- second");
    }

    #[test]
    fn adf_ordered_list_honors_start_number() {
        // `attrs.order` is the list's first number (a split/continued list); honor it.
        let adf = json!({
            "type": "doc",
            "content": [{"type": "orderedList", "attrs": {"order": 3}, "content": [
                {"type": "listItem", "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "a"}]}]},
                {"type": "listItem", "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "b"}]}]}
            ]}]
        });
        assert_eq!(converted(&adf), "3. a\n4. b");

        // No `order` attr → default first number 1.
        let adf = json!({
            "type": "doc",
            "content": [{"type": "orderedList", "content": [
                {"type": "listItem", "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]}
            ]}]
        });
        assert_eq!(converted(&adf), "1. x");
    }

    #[test]
    fn adf_code_block_keeps_content() {
        let adf = json!({
            "type": "doc",
            "content": [{
                "type": "codeBlock", "attrs": {"language": "rust"},
                "content": [{"type": "text", "text": "let x = 1;"}]
            }]
        });
        assert_eq!(converted(&adf), "```rust\nlet x = 1;\n```");
    }

    #[test]
    fn adf_whitespace_at_style_edges_and_line_ends_is_not_content() {
        let paragraph = |content: Vec<Value>| json!({"type": "doc", "content": [{"type": "paragraph", "content": content}]});
        let hard_break = json!({"type": "hardBreak"});
        for (adf, expected) in [
            (
                paragraph(vec![
                    text("a ", &[]),
                    text("b", &["strong"]),
                    text(" ", &[]),
                ]),
                "a **b**",
            ),
            (paragraph(vec![text("bold ", &["strong"])]), "**bold**"),
            (
                paragraph(vec![text("bold ", &["strong"]), text("x", &[])]),
                "**bold** x",
            ),
            (
                paragraph(vec![text("x", &[]), text(" bold", &["em"])]),
                "x *bold*",
            ),
            (
                paragraph(vec![text("x ", &["strong", "em"]), text("y", &[])]),
                "***x*** y",
            ),
            (
                paragraph(vec![text("x", &[]), text("   ", &["strike"])]),
                "x",
            ),
            (
                paragraph(vec![
                    text("b", &["strong"]),
                    text(" ", &[]),
                    hard_break,
                    text("c", &[]),
                ]),
                "**b**  \nc",
            ),
            (
                json!({"type": "doc", "content": [{"type": "heading", "attrs": {"level": 2},
                    "content": [text("b", &["strong"]), text(" ", &[])]}]}),
                "## **b**",
            ),
            (
                json!({"type": "doc", "content": [{"type": "codeBlock",
                    "content": [{"type": "text", "text": "a  \n"}]}]}),
                "```\na  \n```",
            ),
            (
                json!({"type": "doc", "content": [
                    {"type": "paragraph", "content": [text("a", &[])]},
                    {"type": "paragraph"},
                    {"type": "paragraph", "content": [text("  ", &[])]},
                    {"type": "paragraph", "content": [text("b", &[])]}]}),
                "a\n\nb",
            ),
            (
                json!({"type": "doc", "content": [
                    {"type": "paragraph", "content": []},
                    {"type": "paragraph", "content": [text("취소.", &["strike"]), text("다음", &[])]}]}),
                "<del>취소.</del>다음",
            ),
            (
                json!({"type": "doc", "content": [
                    {"type": "bulletList", "content": [{"type": "listItem", "content": [
                        {"type": "paragraph", "content": [text("항목", &[])]},
                        {"type": "paragraph", "content": [text(" ", &[])]}]}]},
                    {"type": "paragraph", "content": [text("취소.", &["strike"]), text("다음", &[])]}]}),
                "- 항목\n\n<del>취소.</del>다음",
            ),
        ] {
            assert_eq!(converted(&adf), expected, "{adf}");
        }
        // An item holding more than one block makes its whole list loose, so every item keeps the
        // paragraph a loose item has, one holding a single paragraph or a blank one beside it
        // included, as the writer checks a block holding delimiters.
        let item = |blocks: Vec<Value>| json!({"type": "listItem", "content": blocks});
        let nested = json!({"type": "bulletList", "content": [item(vec![paragraph_node(vec![text("셋", &[])])])]});
        for first in [
            item(vec![paragraph_node(vec![text("하나", &[])])]),
            item(vec![paragraph_node(vec![text("하나", &["strong"])])]),
            item(vec![
                paragraph_node(vec![text("하나", &[])]),
                paragraph_node(vec![]),
            ]),
        ] {
            for sibling in [
                item(vec![
                    paragraph_node(vec![text("둘", &[])]),
                    paragraph_node(vec![text("셋", &[])]),
                ]),
                item(vec![paragraph_node(vec![text("둘", &[])]), nested.clone()]),
            ] {
                for kind in ["bulletList", "orderedList"] {
                    let markdown = converted(&json!({"type": "doc", "content": [
                        {"type": kind, "content": [first.clone(), sibling.clone()]}]}));
                    assert!(!markdown.contains('<'), "{markdown}");
                }
            }
        }
    }

    /// Line breaks take the shape CommonMark reads from the writer's two-space breaks: one
    /// opening or ending a paragraph or a task's text is nothing, two in a row end the
    /// paragraph, and one in a heading is a space, so a Jira paragraph with an empty line
    /// converts beside its formatting. A table cell rendered as HTML keeps its breaks.
    #[test]
    fn adf_line_breaks_take_the_shape_commonmark_reads() {
        let hard_break = || json!({"type": "hardBreak"});
        let bold = || text("x", &["strong"]);
        let y = || text("y", &[]);
        for (content, expected) in [
            (vec![bold(), hard_break(), y()], "**x**  \ny"),
            (vec![bold(), hard_break(), hard_break(), y()], "**x**\n\ny"),
            (
                vec![bold(), hard_break(), hard_break(), hard_break(), y()],
                "**x**\n\ny",
            ),
            (vec![hard_break(), bold()], "**x**"),
            (vec![bold(), hard_break(), text(" ", &[])], "**x**"),
        ] {
            assert_eq!(
                converted(&json!({"type": "doc", "content": [paragraph_node(content)]})),
                expected
            );
        }
        for (block, expected) in [
            (
                json!({"type": "bulletList", "content": [{"type": "listItem", "content": [
                    paragraph_node(vec![bold(), hard_break(), hard_break(), y()])]}]}),
                "- **x**\n  \n  y",
            ),
            (
                json!({"type": "taskList", "content": [{"type": "taskItem", "attrs": {"state": "DONE"},
                    "content": [hard_break(), bold()]}]}),
                "- [x] **x**",
            ),
            (
                json!({"type": "heading", "attrs": {"level": 3},
                    "content": [bold(), hard_break(), hard_break(), y()]}),
                "### **x** y",
            ),
        ] {
            assert_eq!(
                converted(&json!({"type": "doc", "content": [block]})),
                expected
            );
        }
        let spanned = converted(
            &json!({"type": "doc", "content": [{"type": "table", "content": [
            {"type": "tableRow", "content": [{"type": "tableCell", "attrs": {"colspan": 2},
                "content": [paragraph_node(vec![bold(), hard_break(), hard_break(), y()])]}]}]}]}),
        );
        assert_eq!(spanned.matches("<br").count(), 2, "{spanned}");
    }

    /// A block without formatting converts beside a strikethrough only inline HTML can express
    /// as it does alone, though the writer reads it back differently from its events.
    #[test]
    fn adf_blocks_without_formatting_convert_beside_inline_html_formatting() {
        let item = |blocks: Vec<Value>| json!({"type": "listItem", "content": blocks});
        let list = |items: Vec<Value>| json!({"type": "bulletList", "content": items});
        let a = || paragraph_node(vec![text("a", &[])]);
        let panel = json!({"type": "panel", "attrs": {"panelType": "info"},
            "content": [paragraph_node(vec![text("b", &[])])]});
        let spanning = json!({"type": "table", "content": [{"type": "tableRow", "content": [
            {"type": "tableCell", "attrs": {"colspan": 2}, "content": [paragraph_node(vec![text("b", &[])])]}]}]});
        for block in [
            list(vec![
                item(vec![a()]),
                item(vec![paragraph_node(vec![]), panel]),
            ]),
            list(vec![item(vec![a(), spanning])]),
            json!({"type": "taskList", "attrs": {"localId": "l"}, "content": [
                {"type": "taskItem", "attrs": {"localId": "i", "state": "DONE"}, "content": [text("  a", &[])]}]}),
            json!({"type": "orderedList", "attrs": {"order": 1_000_000_000}, "content": [item(vec![a()])]}),
        ] {
            converted(&json!({"type": "doc", "content": [block]}));
        }
    }

    /// An item's shape follows from the blocks its children render: a panel renders its
    /// paragraphs and an attachment nothing, so neither makes its list loose, and formatting
    /// beside them keeps its delimiters. Deeply nested lists convert.
    #[test]
    fn adf_items_take_the_shape_their_children_render() {
        let item = |blocks: Vec<Value>| json!({"type": "listItem", "content": blocks});
        let media = json!({"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
            {"type": "media", "attrs": {"type": "file", "id": "00000000-0000-0000-0000-000000000001", "collection": "jira"}}]});
        let panel = json!({"type": "panel", "attrs": {"panelType": "info"},
            "content": [paragraph_node(vec![text("b", &[])])]});
        assert_eq!(
            converted(
                &json!({"type": "doc", "content": [{"type": "bulletList", "content": [
                item(vec![paragraph_node(vec![text("a", &["strong"])]), media]),
                item(vec![paragraph_node(vec![]), panel])]}]})
            ),
            "- **a**\n- b"
        );
        let blank_in_panel = json!({"type": "panel", "attrs": {"panelType": "info"},
            "content": [paragraph_node(vec![]), paragraph_node(vec![text("x", &[])])]});
        assert_eq!(
            converted(
                &json!({"type": "doc", "content": [{"type": "bulletList", "content": [
                item(vec![blank_in_panel])]}]})
            ),
            "- x"
        );
        let mut nested = json!({"type": "bulletList", "content": [item(vec![paragraph_node(vec![text("a", &[])])])]});
        for _ in 0..64 {
            nested = json!({"type": "bulletList", "content": [
                item(vec![paragraph_node(vec![text("a", &[])]), nested])]});
        }
        converted(&json!({"type": "doc", "content": [nested]}));
    }

    /// A block that renders nothing, such as an attachment, is no content: it leaves its item
    /// tight.
    #[test]
    fn adf_an_attachment_leaves_its_item_tight() {
        let media = json!({"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
            {"type": "media", "attrs": {"type": "file", "id": "00000000-0000-0000-0000-000000000001", "collection": "jira"}}]});
        let item =
            json!({"type": "listItem", "content": [paragraph_node(vec![text("a", &[])]), media]});
        assert_eq!(
            converted(
                &json!({"type": "doc", "content": [{"type": "bulletList", "content": [item]}]})
            ),
            "- a"
        );
    }

    /// Two blocks of one item make its list loose, whatever they are, so formatting in another
    /// item keeps its delimiters even where the writer separates the two by a blank line.
    #[test]
    fn adf_an_item_holding_two_blocks_makes_its_list_loose() {
        let item = |blocks: Vec<Value>| json!({"type": "listItem", "content": blocks});
        let quote = |word: &str| json!({"type": "blockquote", "content": [paragraph_node(vec![text(word, &[])])]});
        let table = |colspan: u64| {
            json!({"type": "table", "content": [{"type": "tableRow", "content": [
            {"type": "tableCell", "attrs": {"colspan": colspan}, "content": [paragraph_node(vec![text("c", &[])])]}]}]})
        };
        for blocks in [
            vec![quote("a"), quote("b")],
            vec![table(1), table(1)],
            vec![table(2), paragraph_node(vec![text("after", &[])])],
            vec![table(2)],
        ] {
            let markdown = converted(
                &json!({"type": "doc", "content": [{"type": "bulletList", "content": [
                item(blocks), item(vec![paragraph_node(vec![text("y", &["strong"])])])]}]}),
            );
            assert!(markdown.ends_with("- **y**"), "{markdown}");
        }
    }

    /// Inline content standing where a block belongs is a paragraph, as CommonMark reads it: a
    /// card's link, each card its own, a caption, a decision item's text, a task item's text
    /// after its marker, whose opening spaces CommonMark reads as the marker's separator. A task
    /// marker alone opens none. A task list nested in a task list belongs to the item before it.
    #[test]
    fn adf_inline_content_where_a_block_belongs_is_a_paragraph() {
        let card = json!({"type": "blockCard", "attrs": {"url": "https://example.com/a"}});
        let task = |state: &str, content: Vec<Value>| json!({"type": "taskItem", "attrs": {"state": state}, "content": content});
        for (content, expected) in [
            (
                vec![paragraph_node(vec![text("a", &["strong"])]), card.clone()],
                "**a**\n\nhttps://example.com/a",
            ),
            (
                vec![
                    card.clone(),
                    json!({"type": "embedCard", "attrs": {"url": "https://example.com/b"}}),
                ],
                "https://example.com/a\n\nhttps://example.com/b",
            ),
            (
                vec![json!({"type": "mediaSingle", "content": [
                    {"type": "media", "attrs": {"type": "file", "id": "1", "collection": "jira"}},
                    {"type": "caption", "content": [text("a ", &[]), text("b", &["strong"])]}]})],
                "a **b**",
            ),
            (
                vec![json!({"type": "taskList", "content": [
                    {"type": "blockTaskItem", "attrs": {"state": "DONE"}, "content": [
                        paragraph_node(vec![text("ship", &["strong"])])]},
                    {"type": "blockTaskItem", "attrs": {"state": "TODO"}, "content": [
                        paragraph_node(vec![text("a", &[])]), paragraph_node(vec![text("b", &[])])]}]})],
                "- [x] **ship**\n\n- [ ] a\n  \n  b",
            ),
            (
                vec![json!({"type": "taskList", "content": [
                    task("DONE", vec![]),
                    {"type": "taskList", "content": [task("TODO", vec![text("ok", &["strong"])])]}]})],
                "- [x] \n  - [ ] **ok**",
            ),
            (
                vec![json!({"type": "bulletList", "content": [
                    {"type": "listItem", "content": [paragraph_node(vec![text("a", &[])]), card]},
                    {"type": "listItem", "content": [paragraph_node(vec![text("y", &["strong"])])]}]})],
                "- a\n  \n  https://example.com/a\n\n- **y**",
            ),
            (
                vec![json!({"type": "decisionList", "content": [
                    {"type": "decisionItem", "attrs": {"state": "DECIDED"}, "content": [text("d", &["strong"])]},
                    {"type": "decisionItem", "attrs": {"state": "DECIDED"}, "content": [text("e", &[])]}]})],
                "- **d**\n- e",
            ),
            (
                vec![json!({"type": "taskList", "content": [
                    task("TODO", vec![text("  b", &[])]),
                    task("TODO", vec![text("  c", &["strong"])])]})],
                "- [ ] b\n- [ ] **c**",
            ),
            (
                vec![json!({"type": "taskList", "content": [
                    task("TODO", vec![text("a", &["strong"])]),
                    {"type": "taskList", "content": [task("DONE", vec![text("b", &[])])]}]})],
                "- [ ] **a**\n  \n  - [x] b",
            ),
        ] {
            assert_eq!(
                converted(&json!({"type": "doc", "content": content})),
                expected
            );
        }
    }

    #[test]
    fn adf_code_block_preserves_literal_blank_lines() {
        let code = "value = \"\"\"first\n\n\nsecond\"\"\"\n";
        let adf = json!({
            "type": "doc",
            "content": [{
                "type": "codeBlock", "attrs": {"language": "python"},
                "content": [{"type": "text", "text": code}]
            }, {
                "type": "paragraph",
                "content": [{"type": "text", "text": "Following prose."}]
            }]
        });
        let output = converted(&adf);
        let mut in_code = false;
        let mut literal = String::new();
        for event in pulldown_cmark::Parser::new(&output) {
            match event {
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::CodeBlock(_)) => in_code = true,
                pulldown_cmark::Event::End(pulldown_cmark::TagEnd::CodeBlock) => in_code = false,
                pulldown_cmark::Event::Text(text) if in_code => literal.push_str(&text),
                _ => {}
            }
        }
        assert_eq!(literal, code);
        assert!(output.ends_with("Following prose."));
    }

    #[test]
    fn adf_literal_nodes_do_not_create_markdown_structure() {
        use pulldown_cmark::{Event, Tag};
        for text in [
            "[literal](../../wiki/concepts/target.md)",
            "<a href='../../wiki/concepts/target.md'>literal</a>",
            "# literal heading",
            "- literal list",
            "1. literal list",
            "*literal* `code` &lt;tag&gt;",
        ] {
            for node in [
                json!({"type":"text", "text":text}),
                json!({"type":"mention", "attrs":{"text":text}}),
                json!({"type":"emoji", "attrs":{"shortName":text}}),
                json!({"type":"unknown", "attrs":{"title":text}}),
            ] {
                let adf = json!({"type":"paragraph", "content":[node]});
                let output = converted(&adf);
                let input = lk_core::markdown::MarkdownInput::from_text(&output);
                let mut visible = String::new();
                for event in input.events(lk_core::markdown::OPTIONS) {
                    match event {
                        Event::Text(text) => visible.push_str(&text),
                        Event::Start(Tag::Paragraph)
                        | Event::End(pulldown_cmark::TagEnd::Paragraph) => {}
                        other => panic!("literal node acquired structure: {other:?}; {output}"),
                    }
                }
                assert_eq!(visible, text, "{output}");
            }
        }
    }

    #[test]
    fn html_link_attributes_cannot_introduce_markdown_structure() {
        use pulldown_cmark::{Event, Tag};
        let title = "first\\\"\n\n[extra](../../wiki/concepts/extra.md) & last";
        let encoded = title.replace('&', "&amp;").replace('"', "&quot;");
        let html = format!(
            "<p><a href=\"https://example.com/a(b)\" title=\"{encoded}\">Proof</a> suffix</p>"
        );
        let output = html_to_markdown(&html);
        let input = lk_core::markdown::MarkdownInput::from_text(&output);
        let links = input
            .events(lk_core::markdown::OPTIONS)
            .filter_map(|event| match event {
                Event::Start(Tag::Link {
                    dest_url, title, ..
                }) => Some((dest_url.to_string(), title.to_string())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            links,
            [("https://example.com/a(b)".into(), title.into())],
            "{output}"
        );
        assert!(lk_core::link::extract_dests(&output).is_empty());
    }

    /// Code keeps its characters and takes the line endings CommonMark reads back: a block's
    /// CR and CRLF as LF, a span's line ending as a space. A block ending in a bare CR therefore
    /// still closes its fence, and one inside a list reads back beside formatting.
    #[test]
    fn adf_code_takes_the_line_endings_commonmark_reads() {
        let code =
            |text: &str| json!({"type": "codeBlock", "content": [{"type": "text", "text": text}]});
        let bold = || paragraph_node(vec![text("b", &["strong"])]);
        let item = |blocks: Vec<Value>| json!({"type": "listItem", "content": blocks});
        for (content, expected) in [
            (vec![code("line\r"), bold()], "```\nline\n```\n\n**b**"),
            (
                vec![json!({"type": "codeBlock", "content": [
                    {"type": "text", "text": "one\r"}, {"type": "text", "text": "\ntwo"}]})],
                "```\none\ntwo\n```",
            ),
            (
                vec![json!({"type": "bulletList", "content": [
                    item(vec![paragraph_node(vec![text("a", &[])]), code("one\r\ntwo")]),
                    item(vec![bold()])]})],
                "- a\n  \n  ```\n  one\n  two\n  ```\n\n- **b**",
            ),
            (
                vec![paragraph_node(vec![
                    text("a\r\nb\nc", &["code"]),
                    text("d", &["strong"]),
                ])],
                "`a b c`**d**",
            ),
        ] {
            assert_eq!(
                converted(&json!({"type": "doc", "content": content})),
                expected
            );
        }
    }

    #[test]
    fn adf_code_fences_contain_backticks_and_language_labels() {
        use pulldown_cmark::{Event, Tag, TagEnd};
        let code = "before\n````\n[escaped](../../wiki/concepts/target.md)\n~~~\n\nafter\n";
        for language in [
            "rust",
            "odd`language",
            "rust`\n~~~\n[bad](target.md)\n~~~",
            "rust\r\n```",
        ] {
            let adf = json!({"type":"doc","content":[
                {"type":"codeBlock","attrs":{"language":language},"content":[
                    {"type":"text","text":"before\n``"},
                    {"type":"text","text":&code["before\n``".len()..]},
                ]},
                {"type":"paragraph","content":[{"type":"text","text":"Following prose."}]}
            ]});
            let output = converted(&adf);
            let input = lk_core::markdown::MarkdownInput::from_text(&output);
            let mut literal = String::new();
            let mut in_code = false;
            for event in input.events(lk_core::markdown::OPTIONS) {
                match event {
                    Event::Start(Tag::CodeBlock(_)) => in_code = true,
                    Event::End(TagEnd::CodeBlock) => in_code = false,
                    Event::Text(text) if in_code => literal.push_str(&text),
                    Event::Start(Tag::Link { .. }) | Event::Html(_) | Event::InlineHtml(_) => {
                        panic!("code escaped its container: {output}");
                    }
                    _ => {}
                }
            }
            assert_eq!(literal, code, "{output}");
            assert!(output.ends_with("Following prose."));
        }
    }

    #[test]
    fn adf_link_labels_and_inline_code_keep_literal_text() {
        use pulldown_cmark::{Event, Tag};
        let label = "[literal](../../wiki/concepts/target.md) `tick`";
        let destination = "https://example.com/a(b)?x=1&y=2";
        let adf = json!({"type":"paragraph","content":[
            {"type":"text","text":label,"marks":[{"type":"link","attrs":{"href":destination,"title":"first\n\n[extra](extra.md)"}}]},
            {"type":"text","text":" "},
            {"type":"text","text":label,"marks":[{"type":"code"}]}
        ]});
        let output = converted(&adf);
        let input = lk_core::markdown::MarkdownInput::from_text(&output);
        let links = input
            .events(lk_core::markdown::OPTIONS)
            .filter_map(|event| match event {
                Event::Start(Tag::Link { dest_url, .. }) => Some(dest_url.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(links, [destination]);
        assert!(input.events(lk_core::markdown::OPTIONS).any(|event| matches!(event,
            Event::Start(Tag::Link { title, .. }) if title.as_ref() == "first\n\n[extra](extra.md)"
        )));
        assert!(
            input
                .events(lk_core::markdown::OPTIONS)
                .any(|event| matches!(event, Event::Code(text) if text.as_ref() == label))
        );
        assert!(lk_core::link::extract_dests(&output).is_empty());
    }

    #[test]
    fn adf_unknown_node_rescues_url_attr() {
        let adf = json!({
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "see "},
                    {"type": "inlineCard", "attrs": {"url": "https://example.com/page"}},
                ]
            }]
        });
        assert_eq!(converted(&adf), "see https://example.com/page");
    }

    #[test]
    fn adf_unknown_node_without_attrs_is_silent() {
        let adf = json!({
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "ok"},
                    {"type": "unknownThing"},
                ]
            }]
        });
        assert_eq!(converted(&adf), "ok");
    }

    #[test]
    fn adf_table_renders_as_pipe_table() {
        let adf = json!({
            "type": "table",
            "content": [
                {"type": "tableRow", "content": [
                    {"type": "tableHeader", "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "Name"}]}
                    ]},
                    {"type": "tableHeader", "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "Role"}]}
                    ]}
                ]},
                {"type": "tableRow", "content": [
                    {"type": "tableCell", "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "Ada"}]}
                    ]},
                    {"type": "tableCell", "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "Eng"}]}
                    ]}
                ]}
            ]
        });
        assert_eq!(converted(&adf), "|Name|Role|\n|----|----|\n|Ada|Eng|");
    }

    fn no_users() -> HashMap<String, String> {
        HashMap::new()
    }

    #[test]
    fn slack_tokens_rewritten() {
        let u = no_users();
        assert_eq!(slack_to_markdown("hi <@U123>", &u).unwrap(), "hi @U123");
        assert_eq!(
            slack_to_markdown("<@U1|june> shipped", &u).unwrap(),
            "@june shipped"
        );
        assert_eq!(
            slack_to_markdown("see <#C1|general>", &u).unwrap(),
            "see #general"
        );
        assert_eq!(
            slack_to_markdown("docs <https://x.io|here>", &u).unwrap(),
            "docs [here](https://x.io)"
        );
        assert_eq!(
            slack_to_markdown("raw <https://x.io>", &u).unwrap(),
            "raw <https://x.io>"
        );
        assert_eq!(slack_to_markdown("<!here> ping", &u).unwrap(), "@here ping");
    }

    #[test]
    fn slack_resolves_user_id_to_display_name() {
        let mut users = HashMap::new();
        users.insert("U123".to_string(), "Alice".to_string());
        assert_eq!(
            slack_to_markdown("hi <@U123>", &users).unwrap(),
            "hi @Alice"
        );
        // Pipe-label still takes priority over the resolved name.
        assert_eq!(
            slack_to_markdown("<@U123|bob> said", &users).unwrap(),
            "@bob said"
        );
    }

    #[test]
    fn slack_date_token_with_fallback() {
        let u = no_users();
        assert_eq!(
            slack_to_markdown("due <!date^1234567890^{date}|May 24, 2026>", &u).unwrap(),
            "due May 24, 2026"
        );
    }

    #[test]
    fn adf_table_preserves_literal_cells_code_and_spans() {
        use pulldown_cmark::{Event, Tag};
        for code in ["a|b", "a\\|b"] {
            let adf = json!({"type":"table","content":[{"type":"tableRow","content":[
                {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"[literal](target.md)"}]}]},
                {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":code,"marks":[{"type":"code"}]}]}]}
            ]}]});
            let output = converted(&adf);
            let input = lk_core::markdown::MarkdownInput::from_text(&output);
            assert!(
                input
                    .events(lk_core::markdown::OPTIONS)
                    .any(|event| matches!(event, Event::Code(text) if text.as_ref()==code)),
                "{output}"
            );
            assert!(
                !input
                    .events(lk_core::markdown::OPTIONS)
                    .any(|event| matches!(event, Event::Start(Tag::Link { .. }))),
                "{output}"
            );
        }
        let adf = json!({"type":"table","content":[{"type":"tableRow","content":[
            {"type":"tableCell","attrs":{"colspan":2},"content":[{"type":"codeBlock","content":[{"type":"text","text":"```\n[literal](target.md)\n"}]}]}
        ]}]});
        for title in ["A|B", "A|B\nC"] {
            let adf = json!({"type": "doc", "content": [
                {"type": "table", "content": [
                    {"type": "tableRow", "content": [{"type": "tableHeader", "content": [paragraph_node(vec![text("h", &[])])]}]},
                    {"type": "tableRow", "content": [{"type": "tableCell", "content": [paragraph_node(vec![
                        json!({"type": "text", "text": "x", "marks": [{"type": "link", "attrs": {"href": "https://example.com/a", "title": title}}]})])]}]}]},
                paragraph_node(vec![text("ok", &["strong"])])]});
            let output = converted(&adf);
            let links = lk_core::markdown::MarkdownInput::from_text(&output)
                .events(lk_core::markdown::OPTIONS)
                .filter_map(|event| match event {
                    Event::Start(Tag::Link {
                        dest_url, title, ..
                    }) => Some((dest_url.into_string(), title.into_string())),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                links,
                [("https://example.com/a".to_owned(), title.to_owned())],
                "{output}"
            );
        }
        let output = converted(&adf);
        assert!(output.contains("colspan=\"2\""), "{output}");
        assert!(output.contains("<pre>"), "{output}");
        assert!(lk_core::link::extract_dests(&output).is_empty());
    }

    #[test]
    fn slack_date_token_without_fallback() {
        let u = no_users();
        assert_eq!(
            slack_to_markdown("at <!date^1234567890^{date}>", &u).unwrap(),
            "at 1234567890"
        );
    }

    #[test]
    fn slack_bold_converted() {
        let u = no_users();
        assert_eq!(
            slack_to_markdown("this is *bold* text", &u).unwrap(),
            "this is **bold** text"
        );
    }

    #[test]
    fn slack_code_converts_beside_a_strikethrough_only_inline_html_expresses() {
        let u = no_users();
        assert_eq!(
            slack_to_markdown("- item\r\n```\r\ncode\r\n```\r\n~취소.~다음", &u).unwrap(),
            "- item\n\n```\ncode\n```\n\n<del>취소.</del>다음"
        );
    }

    /// A URI an autolink cannot spell, here one holding a decoded `>` or a one-letter scheme, is
    /// an inline link labelled with it, so it reads back with its whole destination beside other
    /// formatting.
    #[test]
    fn slack_a_uri_no_autolink_spells_is_an_inline_link() {
        let u = no_users();
        for (text, destination) in [
            (
                "<https://example.test/?q=a&gt;b>",
                "https://example.test/?q=a>b",
            ),
            (
                "~취소.~다음\n\n<https://example.test/?q=a&gt;b>",
                "https://example.test/?q=a>b",
            ),
            ("*<x:abc>*", "x:abc"),
        ] {
            let markdown = slack_to_markdown(text, &u).unwrap();
            let links = lk_core::markdown::MarkdownInput::from_text(&markdown)
                .events(lk_core::markdown::OPTIONS)
                .filter_map(|event| match event {
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::Link {
                        dest_url, ..
                    }) => Some(dest_url.into_string()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(links, [destination], "{markdown}");
        }
    }

    /// Slack quotes one level, so a further `>` is quoted text, and the written quote grows with
    /// its line rather than with the square of its `>` run.
    #[test]
    fn slack_quotes_one_level() {
        let u = no_users();
        use pulldown_cmark::{Event, Tag, TagEnd};
        let markdown = slack_to_markdown(">> a\n> b\nc", &u).unwrap();
        assert_eq!(
            lk_core::markdown::MarkdownInput::from_text(&markdown)
                .events(lk_core::markdown::OPTIONS)
                .collect::<Vec<_>>(),
            [
                Event::Start(Tag::BlockQuote(None)),
                Event::Start(Tag::Paragraph),
                Event::Text("> a".into()),
                Event::HardBreak,
                Event::Text("b".into()),
                Event::End(TagEnd::Paragraph),
                Event::End(TagEnd::BlockQuote(None)),
                Event::Start(Tag::Paragraph),
                Event::Text("c".into()),
                Event::End(TagEnd::Paragraph),
            ],
            "{markdown}"
        );
        let run = ">".repeat(10_000) + "a";
        assert!(slack_to_markdown(&run, &u).unwrap().len() < 2 * run.len());
    }

    #[test]
    fn slack_list_items_are_tight_beside_other_blocks() {
        let u = no_users();
        for (text, expected) in [
            ("- 하나\n- 둘", "- 하나\n- 둘"),
            ("문단\n- 하나", "문단\n\n- 하나"),
            ("- 하나\n> 인용", "- 하나\n\n > \n > 인용"),
            (
                "문단\n- 하나\n~취소.~다음",
                "문단\n\n- 하나\n\n<del>취소.</del>다음",
            ),
        ] {
            assert_eq!(slack_to_markdown(text, &u).unwrap(), expected, "{text}");
        }
    }

    #[test]
    fn slack_strike_converted() {
        let u = no_users();
        assert_eq!(
            slack_to_markdown("this is ~struck~ out", &u).unwrap(),
            "this is ~~struck~~ out"
        );
    }

    #[test]
    fn slack_bold_not_converted_mid_word() {
        let u = no_users();
        let output = slack_to_markdown("file*name*here", &u).unwrap();
        let events = pulldown_cmark::Parser::new(&output).collect::<Vec<_>>();
        assert!(events.iter().all(|event| !matches!(
            event,
            pulldown_cmark::Event::Start(
                pulldown_cmark::Tag::Strong | pulldown_cmark::Tag::Emphasis
            )
        )));
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    pulldown_cmark::Event::Text(text) => Some(text.as_ref()),
                    _ => None,
                })
                .collect::<String>(),
            "file*name*here"
        );
    }

    #[test]
    fn slack_bold_in_code_not_converted() {
        let u = no_users();
        assert_eq!(slack_to_markdown("`*bold*`", &u).unwrap(), "`*bold*`");
    }

    #[test]
    fn slack_bold_with_cjk_boundary() {
        let u = no_users();
        // CJK characters act as word boundaries — Slack renders *bold* adjacent to Korean text.
        assert_eq!(
            slack_to_markdown("한글*bold*텍스트", &u).unwrap(),
            "한글**bold**텍스트"
        );
        assert_eq!(
            slack_to_markdown("결과~삭제~했습니다", &u).unwrap(),
            "결과~~삭제~~했습니다"
        );
    }

    #[test]
    fn slack_decodes_entities() {
        let output = slack_to_markdown("a &lt;b&gt; &amp; c", &no_users()).unwrap();
        let events = pulldown_cmark::Parser::new(&output).collect::<Vec<_>>();
        assert!(events.iter().all(|event| !matches!(
            event,
            pulldown_cmark::Event::Html(_) | pulldown_cmark::Event::InlineHtml(_)
        )));
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    pulldown_cmark::Event::Text(text) => Some(text.as_ref()),
                    _ => None,
                })
                .collect::<String>(),
            "a <b> & c"
        );
    }

    #[test]
    fn slack_emoji_shortcodes_render_to_glyphs() {
        let u = no_users();
        // Recognized Unicode emoji shortcodes render as their glyph — faithful to what the
        // author saw, never dropped (a `:100:`/`:rocket:` can carry real meaning).
        assert_eq!(slack_to_markdown(":+1: great", &u).unwrap(), "👍 great");
        assert_eq!(slack_to_markdown(":pray::fire:", &u).unwrap(), "🙏🔥");
        // A workspace-custom emoji is NOT in the standard set, so it survives as literal
        // text rather than risk mangling a real word that looks like a shortcode.
        assert_eq!(
            slack_to_markdown(":custom_parrot:", &u).unwrap(),
            ":custom_parrot:"
        );
    }

    #[test]
    fn slack_emoji_render_preserves_prose_and_colon_delimited_words() {
        let u = no_users();
        // A colon embedded mid-word is not an emoji shortcode — `key:value:pair`
        // technical text must keep its middle token, not be touched.
        assert_eq!(
            slack_to_markdown("config:value:here", &u).unwrap(),
            "config:value:here"
        );
        assert_eq!(
            slack_to_markdown("app:icon:large", &u).unwrap(),
            "app:icon:large"
        );
        // A delimited word that merely LOOKS like a shortcode but isn't a real emoji
        // (a Ruby symbol, colon-emphasis) must be preserved, not converted.
        assert_eq!(
            slack_to_markdown("the :default: value", &u).unwrap(),
            "the :default: value"
        );
        assert_eq!(
            slack_to_markdown("mark :important:", &u).unwrap(),
            "mark :important:"
        );
        // Delimited shortcodes render to glyphs, even adjacent to punctuation.
        assert_eq!(slack_to_markdown("nice (:tada:)", &u).unwrap(), "nice (🎉)");
        assert_eq!(slack_to_markdown("done :+1:", &u).unwrap(), "done 👍");
    }

    #[test]
    fn slack_emoji_render_preserves_shortcodes_in_code_spans() {
        let u = no_users();
        // A shortcode written as a code literal is content, not decoration — a `code`
        // span must survive verbatim even when it holds a real emoji shortcode, while a
        // bare prose shortcode on the same line still renders to its glyph.
        assert_eq!(
            slack_to_markdown("use `:tada:` here :tada:", &u).unwrap(),
            "use `:tada:` here 🎉"
        );
        assert_eq!(
            slack_to_markdown("the `:x:` marker", &u).unwrap(),
            "the `:x:` marker"
        );
        // A fenced block whose body itself contains backticks: the shortcode inside must
        // survive (the opening ``` matches the closing ```; the inner single backticks
        // don't close it). A naive backtick-parity split mis-counts here and converts it.
        assert_eq!(
            slack_to_markdown("```\nlet s = `:tada:`;\n```", &u).unwrap(),
            "```\nlet s = `:tada:`;\n```"
        );
        // A double-backtick inline span is a code span too (run length 2).
        let output = slack_to_markdown("``:tada:``", &u).unwrap();
        assert!(
            pulldown_cmark::Parser::new(&output).any(|event| matches!(event,
                pulldown_cmark::Event::Code(text) if text.as_ref() == ":tada:"
            ))
        );
    }

    #[test]
    fn html_to_markdown_converts_list_and_link() {
        let md = html_to_markdown("<ul><li>one</li><li>two</li></ul>");
        assert!(md.contains("one") && md.contains("two") && md.contains("-"));
        let link = html_to_markdown(r#"<a href="https://x.io">x</a>"#);
        assert!(link.contains("[x](https://x.io)"));
    }

    /// Struck text keeps its GFM spelling rather than losing the strike, whitespace at its edges
    /// outside the markers; a Jira table renders through this conversion.
    #[test]
    fn html_strikethrough_keeps_its_markers() {
        for tag in ["del", "s", "strike"] {
            assert_eq!(
                html_to_markdown(&format!("<p>a<{tag}> b </{tag}>c</p>")),
                "a ~~b~~ c"
            );
        }
        let table = json!({"type": "doc", "content": [{"type": "table", "content": [
            {"type": "tableRow", "content": [{"type": "tableHeader", "content": [paragraph_node(vec![text("h", &[])])]}]},
            {"type": "tableRow", "content": [{"type": "tableCell", "content": [
                paragraph_node(vec![text("obsolete", &["strike"])])]}]}]}]});
        assert_eq!(converted(&table), "|h|\n|-|\n|~~obsolete~~|");
    }

    #[test]
    fn html_link_edge_whitespace_keeps_the_words_it_separates_apart() {
        use pulldown_cmark::{Event, Parser, Tag};
        for (html, words) in [
            (
                r#"<p>Before<a href="https://x.io/a"> after</a> next</p>"#,
                "Before after next",
            ),
            (
                r#"<p>Read <a href="https://x.io/b">this </a>now</p>"#,
                "Read this now",
            ),
            (
                r#"<p>A<a href="https://x.io/c"> both </a>B</p>"#,
                "A both B",
            ),
            (
                r#"<p>Use<a href="https://x.io/d"> <strong>bold</strong></a> here</p>"#,
                "Use bold here",
            ),
            (
                r#"<p>Gap<a href="https://x.io/e"> </a>kept</p>"#,
                "Gap kept",
            ),
        ] {
            let markdown = html_to_markdown(html);
            let (mut visible, mut links) = (String::new(), 0);
            for event in Parser::new(&markdown) {
                match event {
                    Event::Text(text) => visible.push_str(&text),
                    Event::SoftBreak | Event::HardBreak => visible.push(' '),
                    Event::Start(Tag::Link { .. }) => links += 1,
                    _ => {}
                }
            }
            let visible = visible.split_whitespace().collect::<Vec<_>>().join(" ");
            assert_eq!((visible.as_str(), links), (words, 1), "{markdown}");
        }
    }

    #[test]
    fn html_tables_preserve_mixed_header_and_data_cell_positions() {
        let fixtures = [
            (
                "<table><thead><tr><td></td><th>Pele</th><th>Mermaid.js</th></tr></thead><tbody><tr><td>Bundle size</td><td>230 kB</td><td>1.6 MB</td></tr></tbody></table>",
                vec![
                    vec!["", "Pele", "Mermaid.js"],
                    vec!["Bundle size", "230 kB", "1.6 MB"],
                ],
            ),
            (
                "<table><thead><tr><th>Metric</th><th>Value</th></tr></thead><tbody><tr><th scope=\"row\">Bundle size</th><td>230 kB</td></tr></tbody></table>",
                vec![vec!["Metric", "Value"], vec!["Bundle size", "230 kB"]],
            ),
            (
                "<table><tr><td>first</td><td></td></tr><tr><td>second</td><td>끝</td></tr></table>",
                vec![vec!["", ""], vec!["first", ""], vec!["second", "끝"]],
            ),
            (
                "<table><tr><th>Key</th><th>Value</th></tr><tr><td><code>a|b</code></td><td><a href=\"https://example.com\">link</a></td></tr></table>",
                vec![vec!["Key", "Value"], vec!["a|b", "link"]],
            ),
            (
                "<table><tr><th scope=\"row\">one</th><td>1</td></tr><tr><th scope=\"row\">two</th><td>2</td></tr></table>",
                vec![vec!["", ""], vec!["one", "1"], vec!["two", "2"]],
            ),
            (
                "<table><tr><th scope=\"ROW\">one</th><td>1</td></tr></table>",
                vec![vec!["", ""], vec!["one", "1"]],
            ),
            (
                "<table><tr><th scope=\"ROW\">one</th><th scope=\"ROW\">two</th></tr></table>",
                vec![vec!["", ""], vec!["one", "two"]],
            ),
        ];
        for (html, expected) in fixtures {
            let markdown = html_to_markdown(html);
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut cell: Option<String> = None;
            for event in
                pulldown_cmark::Parser::new_ext(&markdown, pulldown_cmark::Options::ENABLE_TABLES)
            {
                match event {
                    pulldown_cmark::Event::Start(
                        pulldown_cmark::Tag::TableHead | pulldown_cmark::Tag::TableRow,
                    ) => rows.push(Vec::new()),
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::TableCell) => {
                        cell = Some(String::new())
                    }
                    pulldown_cmark::Event::Text(text) | pulldown_cmark::Event::Code(text) => {
                        if let Some(cell) = &mut cell {
                            cell.push_str(&text);
                        }
                    }
                    pulldown_cmark::Event::End(pulldown_cmark::TagEnd::TableCell) => {
                        rows.last_mut().unwrap().push(cell.take().unwrap())
                    }
                    _ => {}
                }
            }
            assert_eq!(rows, expected, "{markdown}");
        }
    }

    #[test]
    fn html_tables_keep_captions_and_inline_formatting() {
        let md = html_to_markdown(
            "<table><caption>Measured sizes</caption><tr><th>Name</th><th>Size</th></tr><tr><td><strong>Pele</strong></td><td>230 kB</td></tr></table>",
        );
        assert!(md.starts_with("Measured sizes\n\n| Name | Size |"), "{md}");
        assert!(md.contains("| **Pele** | 230 kB |"), "{md}");
    }

    #[test]
    fn html_tables_preserve_structures_outside_the_gfm_model() {
        let fixtures = [
            "<table><tbody><tr><td rowspan=\"2\">A</td><td>B</td></tr><tr><td>C</td></tr></tbody></table>",
            "<table><thead><tr><th colspan=\"2\">Group</th></tr><tr><th>A</th><th>B</th></tr></thead><tbody><tr><td>1</td><td>2</td></tr></tbody></table>",
            "<table><tbody><tr><td>Outer<table><tbody><tr><td>Inner</td></tr></tbody></table></td></tr></tbody></table>",
            "<table><tbody><tr><td><p>First</p><p>Second</p></td></tr></tbody></table>",
            "<table><tbody><tr><th>Ambiguous</th><td>Data</td></tr></tbody></table>",
            "<table><thead><tr><th scope=\"COLGROUP\">Group</th></tr></thead><tbody><tr><td>A</td></tr></tbody></table>",
            "<table><thead><tr><th scope=\"ROW\">Row only</th></tr></thead><tbody><tr><td>A</td></tr></tbody></table>",
        ];
        for html in fixtures {
            let md = html_to_markdown(html);
            assert_eq!(md, html);
            assert!(
                pulldown_cmark::Parser::new_ext(&md, pulldown_cmark::Options::ENABLE_TABLES).all(
                    |event| !matches!(
                        event,
                        pulldown_cmark::Event::Start(pulldown_cmark::Tag::Table(_))
                    )
                )
            );
        }
    }

    #[test]
    fn html_table_html_preservation_still_filters_machine_text_and_data_images() {
        let md = html_to_markdown(
            "<table><tr><td colspan=\"2\"><style>.secret{}</style><script>secret()</script><ac:parameter>encoded-state</ac:parameter><img src=\" DATA:image/png;base64,secret\" alt=\"Logo &amp; text\">Visible &amp; text</td></tr></table>",
        );
        assert_eq!(
            md,
            "<table><tbody><tr><td colspan=\"2\">Logo &amp; textVisible &amp; text</td></tr></tbody></table>"
        );
    }

    #[test]
    fn html_img_data_uri_degrades_to_alt_text() {
        // Exercised on `html_to_markdown` directly — the single seam every HTML-consuming
        // adapter (Gmail, RSS, Calendar, Manual) shares — so the policy holds for all of
        // them, not just the Gmail path where the bloat was first observed.
        // An inlined base64 image (an HTML email's embedded logo/table art) would
        // otherwise become a multi-kilobyte single markdown line. It carries no
        // retrievable knowledge — only its alt text survives.
        let md = html_to_markdown(
            r#"<p>before</p><img src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUg" alt="회사 로고"><p>after</p>"#,
        );
        assert!(!md.contains("data:"), "data: URI must be dropped:\n{md}");
        assert!(md.contains("회사 로고"), "alt text must survive:\n{md}");
        assert!(md.contains("before") && md.contains("after"));

        // Without alt text the image vanishes entirely.
        let bare = html_to_markdown(r#"<img src="data:image/gif;base64,R0lGOD">"#);
        assert_eq!(bare, "");
    }

    #[test]
    fn html_attribute_scalars_cannot_introduce_markdown_structure() {
        use pulldown_cmark::{Event, Tag, TagEnd};

        let literal = "[Caption](../../wiki/concepts/target.md) | [표]";
        let fixtures = [
            format!(r#"<img src="data:image/png;base64,AAAA" alt="{literal}">"#),
            format!(r#"<ri:page ri:content-title="{literal}"/>"#),
            format!(r#"<ri:attachment ri:filename="{literal}"/>"#),
            format!(r#"<ri:url ri:value="{literal}"/>"#),
            format!(r#"<ac:emoticon ac:emoji-fallback="{literal}"/>"#),
            format!(r#"<time datetime="{literal}"></time>"#),
        ];
        for html in fixtures {
            for input in [
                html.clone(),
                format!("<table><tr><th>Value</th></tr><tr><td>{html}</td></tr></table>"),
            ] {
                let markdown = html_to_markdown(&input);
                let mut text = String::new();
                for event in pulldown_cmark::Parser::new_ext(&markdown, lk_core::markdown::OPTIONS)
                {
                    match event {
                        Event::Text(value) => text.push_str(&value),
                        Event::Start(
                            Tag::Paragraph
                            | Tag::Table(_)
                            | Tag::TableHead
                            | Tag::TableRow
                            | Tag::TableCell,
                        )
                        | Event::End(
                            TagEnd::Paragraph
                            | TagEnd::Table
                            | TagEnd::TableHead
                            | TagEnd::TableRow
                            | TagEnd::TableCell,
                        ) => {}
                        other => panic!("attribute introduced {other:?}: {markdown}"),
                    }
                }
                assert!(text.ends_with(literal), "{markdown}");
            }
        }
        let formatted =
            html_to_markdown("<time datetime=\"2026-10-22\"><strong>Thursday</strong></time>");
        assert_eq!(formatted, "**Thursday**");
    }

    #[test]
    fn html_image_attributes_round_trip_as_values() {
        use pulldown_cmark::{Event, Tag};

        let fixtures = [
            (
                r#"<img src="https://remote.example/image.png" alt="first&#10;&#10;[Caption]" title="first&#10;&#10;last">"#,
                "https://remote.example/image.png",
                "first\n\n[Caption]",
                "first\n\nlast",
            ),
            (
                r#"<img src="https://remote.example/a&#9;b.png" alt="Caption" title="first&#10;&#10;last">"#,
                "https://remote.example/a\tb.png",
                "Caption",
                "first\n\nlast",
            ),
            (
                r#"<img src="https://remote.example/image.png" alt="x](https://remote.example/x.png) [Caption](../../wiki/concepts/target.md) ![x">"#,
                "https://remote.example/image.png",
                "x](https://remote.example/x.png) [Caption](../../wiki/concepts/target.md) ![x",
                "",
            ),
            (
                r#"<img src="https://remote.example/image.png" alt="Caption" title="first&#10;&#10;[Caption](../../wiki/concepts/target.md)&#10;&#10;last">"#,
                "https://remote.example/image.png",
                "Caption",
                "first\n\n[Caption](../../wiki/concepts/target.md)\n\nlast",
            ),
            (
                r#"<img src='https://remote.example/a (1).png?x=1&amp;y=2' alt='[한글] &amp; &lt;text&gt;' title='he said "hi"\there'>"#,
                "https://remote.example/a (1).png?x=1&y=2",
                "[한글] & <text>",
                "he said \"hi\"\\there",
            ),
        ];
        for (html, destination, alt, title) in fixtures {
            let markdown = html_to_markdown(html);
            let mut images = Vec::new();
            let mut text = String::new();
            for event in pulldown_cmark::Parser::new_ext(&markdown, lk_core::markdown::OPTIONS) {
                match event {
                    Event::Start(Tag::Image {
                        dest_url, title, ..
                    }) => {
                        images.push((dest_url.into_string(), title.into_string()));
                    }
                    Event::Text(value) => text.push_str(&value),
                    Event::Start(Tag::Link { .. }) | Event::Html(_) | Event::InlineHtml(_) => {
                        panic!("image attribute introduced {event:?}: {markdown}");
                    }
                    _ => {}
                }
            }
            assert_eq!(
                images,
                [(destination.to_string(), title.to_string())],
                "{markdown}"
            );
            assert_eq!(text, alt, "{markdown}");
        }
    }

    #[test]
    fn html_attribute_line_breaks_do_not_introduce_blocks() {
        use pulldown_cmark::{Event, Tag, TagEnd};

        let markdown = html_to_markdown(
            r#"<img src="data:image/png;base64,AAAA" alt="1. first&#10;&#10;# title&#10;- last">"#,
        );
        let mut text = String::new();
        for event in pulldown_cmark::Parser::new_ext(&markdown, lk_core::markdown::OPTIONS) {
            match event {
                Event::Text(value) => text.push_str(&value),
                Event::Start(Tag::Paragraph) | Event::End(TagEnd::Paragraph) | Event::SoftBreak => {
                }
                other => panic!("attribute introduced {other:?}: {markdown}"),
            }
        }
        assert!(text.contains("1. first") && text.contains("# title") && text.contains("- last"));
    }

    #[test]
    fn html_img_http_src_keeps_standard_markdown() {
        let md = html_to_markdown(r#"<img src="https://x.io/a.png" alt="chart" title="Q2">"#);
        assert_eq!(md, "![chart](https://x.io/a.png \"Q2\")");
        let parens = html_to_markdown(r#"<img src="https://x.io/a(1).png">"#);
        let images = pulldown_cmark::Parser::new(&parens)
            .filter_map(|event| match event {
                pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image { dest_url, .. }) => {
                    Some(dest_url.into_string())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(images, ["https://x.io/a(1).png"]);
    }

    #[test]
    fn html_img_title_quote_is_escaped_so_markdown_stays_valid() {
        // A quote inside the title would otherwise close the `"`-delimited title
        // early and emit broken markdown — it must be escaped. (Single-quoted HTML
        // attribute so the inner double quotes are real, not attribute delimiters.)
        let md = html_to_markdown(r#"<img src='https://x.io/a.png' title='he said "hi"'>"#);
        assert_eq!(md, r#"![](https://x.io/a.png "he said \"hi\"")"#);
    }

    #[test]
    fn html_img_data_uri_with_leading_space_and_caps_is_dropped() {
        // The scheme test tolerates leading whitespace and case, so a `  DATA:`
        // payload can't slip through as a giant inline blob.
        let md = html_to_markdown(r#"<img src="  DATA:image/png;base64,AAAA" alt="x">"#);
        assert_eq!(md, "x");
    }

    #[test]
    fn html_img_data_uri_quotes_remain_text() {
        let md = html_to_markdown(r#"<img src='data:image/png;base64,AAAA' alt='he said "hi"'>"#);
        assert_eq!(md, r#"he said "hi""#);
    }

    #[test]
    fn empty_inputs_are_empty() {
        assert_eq!(html_to_markdown("   "), "");
        assert_eq!(slack_to_markdown("", &no_users()).unwrap(), "");
    }

    fn remote_article(
        html: &str,
        base: &url::Url,
    ) -> Result<crate::fetch::ReadableArticle, crate::SourceError> {
        readable_article(html, Some(base), |core| {
            crate::remote_text::html(core, Some(base))
        })
    }

    #[test]
    fn readable_refuses_a_page_without_an_article_core() {
        // No extractable article body — the helper signals failure rather than
        // falling back to boilerplate, so the caller keeps its known-clean content.
        let base = url::Url::parse("https://example.com/").unwrap();
        assert!(matches!(
            remote_article("<html><body></body></html>", &base),
            Err(crate::SourceError::NoArticle(_))
        ));
    }

    #[test]
    fn readable_returns_some_for_an_article() {
        let base = url::Url::parse("https://example.com/post").unwrap();
        let html = format!(
            "<html><body><article><h1>Title</h1>{}</article></body></html>",
            "<p>This is a substantial paragraph of article prose worth extracting.</p>".repeat(6)
        );
        let extracted = remote_article(&html, &base)
            .expect("article extracted")
            .markdown;
        assert!(extracted.contains("substantial paragraph"));
    }

    #[test]
    fn readable_absolutizes_relative_urls_against_base() {
        // dom_smoothie resolves relative URLs against base_url during extraction. RSS
        // full-text feeds rely on this (links/images must be clickable once detached from
        // the feed). Locked here because the other readable_* tests don't assert on URLs, so
        // a future dom_smoothie upgrade that changes URL resolution would otherwise pass CI.
        let base = url::Url::parse("https://example.com/post").unwrap();
        let para = "<p>This is a substantial paragraph of article prose with a \
                    <a href=\"/rel/page\">relative link</a> worth extracting as content.</p>";
        let html = format!(
            "<html><body><article><h1>Title</h1>{}</article></body></html>",
            para.repeat(6)
        );
        let extracted = remote_article(&html, &base)
            .expect("article extracted")
            .markdown;
        assert!(
            extracted.contains("https://example.com/rel/page"),
            "relative link must be absolutized against base_url:\n{extracted}"
        );
    }

    // Adversarial property tests: throw randomized hostile HTML at the converter and
    // assert the vault-text cleanliness contract holds for ANY input — closing the
    // whole "raw source bytes leak into a page" class instead of one example at a
    // time. The invariant is `lk_core::markdown::scan_defects` (the SAME predicate
    // `lore doctor` checks at rest), so code-side and data-side can't drift.
    mod properties {
        use super::*;
        use proptest::prelude::*;

        /// A fragment of attacker-controlled base64-ish payload.
        fn base64_blob() -> impl Strategy<Value = String> {
            "[A-Za-z0-9+/]{0,300}"
        }

        /// Arbitrary alt/surrounding text. Excludes only `<`, `>`, and `]` — the
        /// characters that START a defect signature (`<data:`, `](data:`) — so the
        /// adversarial text can never itself spell a data: URI and produce a FALSE
        /// positive. Everything else (quotes, parens, colons, `data:` as a word) is
        /// fair game, because the property under test is "the CONVERTER never
        /// introduces a data: URI", not "no input ever mentions one".
        fn loose_text() -> impl Strategy<Value = String> {
            r#"[\PC]{0,40}"#.prop_map(|s| s.replace(['<', '>', ']'], ""))
        }

        proptest! {
            #[test]
            fn html_to_markdown_never_emits_a_data_uri(
                blob in base64_blob(),
                alt in loose_text(),
                lead in loose_text(),
            ) {
                // An inlined base64 image embedded anywhere in a fragment must never
                // survive into the output, regardless of alt text or surrounding prose.
                let html = format!(
                    "<p>{lead}</p><img src=\"data:image/png;base64,{blob}\" alt=\"{alt}\">"
                );
                let md = html_to_markdown(&html);
                prop_assert!(
                    lk_core::markdown::scan_defects(&md).is_empty(),
                    "data: URI survived conversion:\n{md}"
                );
            }

            #[test]
            fn html_to_markdown_keeps_fetchable_image_links(
                blob in base64_blob(),
            ) {
                // A real http(s) image is knowledge-bearing and must be preserved as a
                // standard link — proving the filter targets data: URIs specifically,
                // not all images (which would be an over-broad, lossy constraint).
                let html = format!("<img src=\"https://x.io/{blob}.png\" alt=\"chart\">");
                let md = html_to_markdown(&html);
                if !blob.is_empty() {
                    prop_assert!(md.contains("https://x.io/"), "http image dropped:\n{md}");
                }
                prop_assert!(lk_core::markdown::scan_defects(&md).is_empty());
            }

            /// `rewrite_tags` walks bytes itself rather than parsing, so it owns every
            /// slice boundary it takes — and a `&str` sliced off a char boundary is a panic,
            /// not a wrong answer. Adapters feed it whatever a server returned, so arbitrary
            /// text with multibyte characters pressed against tag syntax is the real input
            /// rather than a hypothetical one.
            ///
            /// The other half of the property is that it leaves alone what it has no business
            /// touching: nothing can need expanding where nothing spells an empty element, and
            /// borrowing rather than rewriting is what keeps every non-Confluence source —
            /// Gmail, RSS, Calendar — converting exactly as it did before.
            #[test]
            fn expanding_empty_elements_survives_arbitrary_bytes(
                text in r#"[\PC]{0,60}"#,
                tail in r#"[\PC]{0,20}"#,
            ) {
                for shape in [
                    format!("<p>{text}</p>"),
                    format!("<{text}/>{tail}"),
                    format!("<p a=\"{text}\"/>{tail}"),
                    format!("<p a={text}/>{tail}"),
                    format!("<!--{text}--><x/>{tail}"),
                    format!("<x a='{text}'{tail}"),
                    format!("{text}<"),
                    format!("<![CDATA[{text}]]><y/>{tail}"),
                ] {
                    match rewrite_tags(&shape) {
                        std::borrow::Cow::Borrowed(same) => prop_assert_eq!(same, &shape),
                        std::borrow::Cow::Owned(_) => prop_assert!(
                            shape.contains("/>")
                                || REWRITTEN_ELEMENTS.iter().any(|(t, _, _)| shape.contains(t)),
                            "rewrote an input naming nothing it rewrites:\n{}", shape
                        ),
                    }
                    let _ = html_to_markdown(&shape);
                }
            }
        }
    }
}
