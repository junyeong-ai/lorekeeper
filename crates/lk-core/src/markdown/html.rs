//! Raw HTML element balance, read with the HTML tokenizer the vault's other HTML readers use.

use std::cell::{Cell, RefCell};

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};

/// HTML void elements: a start tag is the whole element, and none takes an end tag.
const VOID: &[&str] = &[
    "area", "base", "basefont", "bgsound", "br", "col", "embed", "frame", "hr", "img", "input",
    "keygen", "link", "meta", "param", "source", "track", "wbr",
];

/// A start tag fed after the fragment. On a page, the text after a fragment completes a tag the
/// fragment left unfinished, so this tag is seen as itself, without attributes, only when the
/// fragment ended in text. A tag of this name the fragment writes is an element like any other.
const END: &str = "lore-fragment-end";

/// MathML text integration points, inside which `mglyph` and `malignmark` stay MathML.
const MATHML_TEXT: &[&str] = &["mi", "mo", "mn", "ms", "mtext"];

/// SVG and MathML elements whose content is HTML again: the HTML integration points and the
/// MathML text integration points. `annotation-xml` counts whatever its encoding, so content
/// that may be HTML is judged as HTML.
const INTEGRATION: &[&str] = &[
    "foreignobject",
    "desc",
    "title",
    "mi",
    "mo",
    "mn",
    "ms",
    "mtext",
    "annotation-xml",
];

/// Start tags that leave SVG or MathML content for HTML, closing the elements around them
/// wherever their end tags stand. `font` counts whatever its attributes.
const BREAKOUT: &[&str] = &[
    "b",
    "big",
    "blockquote",
    "body",
    "br",
    "center",
    "code",
    "dd",
    "div",
    "dl",
    "dt",
    "em",
    "embed",
    "font",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "hr",
    "i",
    "img",
    "li",
    "listing",
    "menu",
    "meta",
    "nobr",
    "ol",
    "p",
    "pre",
    "ruby",
    "s",
    "small",
    "span",
    "strong",
    "strike",
    "sub",
    "sup",
    "table",
    "tt",
    "u",
    "ul",
    "var",
];

/// The open elements, innermost last, each with whether it is an SVG or MathML element.
#[derive(Default)]
struct Balance {
    open: RefCell<Vec<(String, bool)>>,
    broken: Cell<bool>,
    /// Whether the fragment has been fed, so a tag completed now ends at the [`END`] marker.
    marking: Cell<bool>,
    ended: Cell<bool>,
}

impl Balance {
    /// Whether content at this point is SVG or MathML rather than HTML.
    fn is_foreign_content(open: &[(String, bool)]) -> bool {
        open.last()
            .is_some_and(|(name, foreign)| *foreign && !INTEGRATION.contains(&name.as_str()))
    }
}

impl TokenSink for Balance {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let Token::TagToken(Tag {
            kind,
            name,
            self_closing,
            attrs,
            ..
        }) = token
        else {
            return TokenSinkResult::Continue;
        };
        let name: &str = &name;
        let mut open = self.open.borrow_mut();
        if self.marking.get() && name == END {
            self.ended.set(
                kind == TagKind::StartTag && attrs.is_empty() && !self_closing && open.is_empty(),
            );
            return TokenSinkResult::Continue;
        }
        let in_foreign = Self::is_foreign_content(&open);
        // The parser closes the SVG or MathML elements around such a tag, which their own end
        // tags no longer match.
        if in_foreign && kind == TagKind::StartTag && BREAKOUT.contains(&name) {
            self.broken.set(true);
            return TokenSinkResult::Continue;
        }
        if VOID.contains(&name) {
            self.broken
                .set(self.broken.get() || kind == TagKind::EndTag);
            return TokenSinkResult::Continue;
        }
        if kind == TagKind::EndTag {
            if open.pop().is_none_or(|(element, _)| element != name) {
                self.broken.set(true);
            }
            return TokenSinkResult::Continue;
        }
        let foreign = matches!(name, "svg" | "math")
            || in_foreign
            || matches!(name, "mglyph" | "malignmark")
                && open.last().is_some_and(|(element, foreign)| {
                    *foreign && MATHML_TEXT.contains(&element.as_str())
                });
        // A self-closing flag ends an SVG or MathML element; an HTML element's start tag opens
        // it whatever its slash.
        if self_closing && foreign {
            return TokenSinkResult::Continue;
        }
        open.push((name.to_owned(), foreign));
        if foreign {
            return TokenSinkResult::Continue;
        }
        match name {
            // Nothing ends it: every later byte of the page is its text.
            "plaintext" => {
                self.broken.set(true);
                TokenSinkResult::Plaintext
            }
            "script" => TokenSinkResult::RawData(RawKind::ScriptData),
            "style" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript" => {
                TokenSinkResult::RawData(RawKind::Rawtext)
            }
            "textarea" | "title" => TokenSinkResult::RawData(RawKind::Rcdata),
            _ => TokenSinkResult::Continue,
        }
    }

    /// CDATA sections are text inside an SVG or MathML element and bogus comments elsewhere.
    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.open
            .borrow()
            .last()
            .is_some_and(|(_, foreign)| *foreign)
    }
}

/// Whether every element `html` opens is closed in it, innermost first, by its own end tag, and
/// no end tag closes an element `html` did not open.
pub(super) fn is_balanced(html: &str) -> bool {
    let tokenizer = Tokenizer::new(Balance::default(), TokenizerOpts::default());
    let input = BufferQueue::default();
    input.push_back(StrTendril::from(html));
    let _ = tokenizer.feed(&input);
    tokenizer.sink.marking.set(true);
    input.push_back(StrTendril::from(format!("<{END}>").as_str()));
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    !tokenizer.sink.broken.get()
        && tokenizer.sink.ended.get()
        && tokenizer.sink.open.borrow().is_empty()
}
