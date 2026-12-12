//! HTML message formatting.
//!
//! Supported tags when parsing: `<b>`/`<strong>`, `<i>`/`<em>`, `<u>`,
//! `<s>`/`<del>`, `<code>`, `<pre>` (with `<code class="language-x">` inside for
//! the language), `<blockquote [expandable]>`, `<a href>` (`mailto:` links
//! become email entities) and `<tg-emoji emoji-id>`. Every other tag is dropped
//! and only its text is kept, which includes `<tg-spoiler>`, `<ins>` and
//! `<strike>`.

use tl_api::enums::MessageEntity;

use super::HtmlError;
use super::helpers::{
    Ent, Kind, WideInt, add_surrogate, char_slice, del_surrogate, eq_ascii, parse_int_text,
    push_chars, strip_text, to_i64, within_surrogate,
};
use super::html_parser::{self, Attr, Handler};
use super::unescape::{escape_into, escape_str};

/// Tokenizer callbacks that build the text and its entities.
#[derive(Default)]
struct Builder {
    text: Vec<u32>,
    entities: Vec<Ent>,
    /// Open entities keyed by tag, in insertion order.
    building: Vec<(Vec<u32>, Ent)>,
    /// Open tags with their link text override; the top of the stack is the last item.
    open_tags: Vec<(Vec<u32>, Option<Vec<u32>>)>,
}

/// Value of a named attribute.
enum AttrValue<'a> {
    /// No such attribute.
    Missing,
    /// Present without a value, like `<a href>`.
    NoValue,
    Value(&'a [u32]),
}

/// Looks up an attribute: the last attribute with that name wins.
fn attr<'a>(attrs: &'a [Attr], name: &str) -> AttrValue<'a> {
    match attrs.iter().rev().find(|a| eq_ascii(&a.name, name)) {
        None => AttrValue::Missing,
        Some(Attr { value: None, .. }) => AttrValue::NoValue,
        Some(Attr { value: Some(v), .. }) => AttrValue::Value(v),
    }
}

const LANGUAGE_PREFIX_LEN: usize = "language-".len();

impl Handler for Builder {
    fn start_tag(
        &mut self,
        tag: &[u32],
        attrs: &[Attr],
        starttag_text: &[u32],
    ) -> Result<(), HtmlError> {
        self.open_tags.push((tag.to_vec(), None));

        let kind = if eq_ascii(tag, "strong") || eq_ascii(tag, "b") {
            Some(Kind::Bold)
        } else if eq_ascii(tag, "em") || eq_ascii(tag, "i") {
            Some(Kind::Italic)
        } else if eq_ascii(tag, "u") {
            Some(Kind::Underline)
        } else if eq_ascii(tag, "del") || eq_ascii(tag, "s") {
            Some(Kind::Strike)
        } else if eq_ascii(tag, "blockquote") {
            Some(Kind::Blockquote(!matches!(
                attr(attrs, "expandable"),
                AttrValue::Missing
            )))
        } else if eq_ascii(tag, "code") {
            let pre = self.building.iter_mut().find(|(t, _)| eq_ascii(t, "pre"));
            if let Some((_, pre)) = pre {
                // Inside <pre> a <code class="language-x"> only sets the language.
                match attr(attrs, "class") {
                    AttrValue::Value(class) => {
                        let lang = class.get(LANGUAGE_PREFIX_LEN..).unwrap_or_default();
                        pre.kind = Kind::Pre(del_surrogate(lang));
                    }
                    AttrValue::NoValue => return Err(HtmlError::CodeClassWithoutValue),
                    AttrValue::Missing => {}
                }
                None
            } else {
                Some(Kind::Code)
            }
        } else if eq_ascii(tag, "pre") {
            Some(Kind::Pre(String::new()))
        } else if eq_ascii(tag, "a") {
            let url = match attr(attrs, "href") {
                AttrValue::Missing => return Ok(()),
                AttrValue::NoValue => return Err(HtmlError::HrefWithoutValue),
                AttrValue::Value(url) => url,
            };
            let (kind, meta) = if let Some(address) = strip_ascii_prefix(url, "mailto:") {
                (Kind::Email, Some(address.to_vec()))
            } else if starttag_text == url {
                (Kind::Url, Some(url.to_vec()))
            } else {
                (Kind::TextUrl(del_surrogate(url)), None)
            };
            if let Some(top) = self.open_tags.last_mut() {
                top.1 = meta;
            }
            Some(kind)
        } else if eq_ascii(tag, "tg-emoji") {
            match attr(attrs, "emoji-id") {
                AttrValue::Missing => return Ok(()),
                AttrValue::NoValue => return Err(HtmlError::EmojiIdWithoutValue),
                AttrValue::Value(id) => match parse_int_text(id) {
                    WideInt::Value(id) => Some(Kind::CustomEmoji(Some(id))),
                    WideInt::OutOfRange => Some(Kind::CustomEmoji(None)),
                    WideInt::Invalid => return Ok(()),
                },
            }
        } else {
            None
        };

        if let Some(kind) = kind
            && !self.building.iter().any(|(t, _)| t == tag)
        {
            let ent = Ent::new(kind, to_i64(self.text.len()), 0);
            self.building.push((tag.to_vec(), ent));
        }
        Ok(())
    }

    fn data(&mut self, data: &[u32]) {
        let replacement = match self.open_tags.last() {
            Some((tag, Some(url))) if eq_ascii(tag, "a") && !url.is_empty() => Some(url.clone()),
            _ => None,
        };
        let data = replacement.as_deref().unwrap_or(data);
        let added = to_i64(data.len());
        for (_, ent) in &mut self.building {
            ent.length += added;
        }
        self.text.extend_from_slice(data);
    }

    fn end_tag(&mut self, tag: &[u32]) {
        self.open_tags.pop();
        if let Some(pos) = self.building.iter().position(|(t, _)| t == tag) {
            let (_, ent) = self.building.remove(pos);
            self.entities.push(ent);
        }
    }
}

fn strip_ascii_prefix<'a>(s: &'a [u32], prefix: &str) -> Option<&'a [u32]> {
    let head = s.get(..prefix.len())?;
    eq_ascii(head, prefix).then(|| s.get(prefix.len()..).unwrap_or_default())
}

/// Parses Telegram-flavoured HTML into plain text plus entities. Offsets and
/// lengths are UTF-16 code units.
///
/// Malformed markup never fails: unknown tags are dropped, unclosed tags
/// produce no entity, and an unterminated construct ends the text there.
/// Leading and trailing whitespace is stripped.
///
/// # Errors
///
/// `<a href>` or `<tg-emoji emoji-id>` with no value, `<code class>` with no
/// value inside `<pre>`, a decimal character reference
/// with more than 4300 digits) and a custom emoji id that does not fit in an
/// `i64`. See [`HtmlError`].
pub fn parse(html: &str) -> Result<(String, Vec<MessageEntity>), HtmlError> {
    if html.is_empty() {
        return Ok((String::new(), Vec::new()));
    }
    let mut builder = Builder::default();
    html_parser::feed(&add_surrogate(html), &mut builder)?;
    let Builder {
        mut text,
        mut entities,
        ..
    } = builder;
    strip_text(&mut text, &mut entities);
    entities.reverse();
    entities.sort_by_key(|e| e.offset);
    let entities = entities
        .into_iter()
        .map(Ent::into_tl)
        .collect::<Option<Vec<_>>>()
        .ok_or(HtmlError::EmojiIdOutOfRange)?;
    Ok((del_surrogate(&text), entities))
}

/// Opening and closing markup for one entity.
fn formatter(entity: &MessageEntity, text: &[u32]) -> Option<(Vec<u32>, Vec<u32>)> {
    let simple = |open: &str, close: &str| {
        let mut o = Vec::new();
        push_chars(&mut o, open);
        let mut c = Vec::new();
        push_chars(&mut c, close);
        Some((o, c))
    };
    let span = |s: i32, len: i32| {
        let start = i64::from(s);
        char_slice(text, start, start + i64::from(len)).to_vec()
    };
    match entity {
        MessageEntity::Bold(_) => simple("<strong>", "</strong>"),
        MessageEntity::Italic(_) => simple("<em>", "</em>"),
        MessageEntity::Code(_) => simple("<code>", "</code>"),
        MessageEntity::Underline(_) => simple("<u>", "</u>"),
        MessageEntity::Strike(_) => simple("<del>", "</del>"),
        MessageEntity::Blockquote(e) => simple(
            if e.collapsed {
                "<blockquote expandable>"
            } else {
                "<blockquote>"
            },
            "</blockquote>",
        ),
        // The closing half really does contain a literal "{}"; the fixtures
        // pin this output.
        MessageEntity::Pre(e) => simple(
            &format!(
                "<pre>\n    <code class='language-{}'>\n        ",
                e.language
            ),
            "{}\n    </code>\n</pre>",
        ),
        MessageEntity::Email(e) => {
            let mut o = Vec::new();
            push_chars(&mut o, "<a href=\"mailto:");
            o.extend(span(e.offset, e.length));
            push_chars(&mut o, "\">");
            let mut c = Vec::new();
            push_chars(&mut c, "</a>");
            Some((o, c))
        }
        MessageEntity::Url(e) => {
            let mut o = Vec::new();
            push_chars(&mut o, "<a href=\"");
            o.extend(span(e.offset, e.length));
            push_chars(&mut o, "\">");
            let mut c = Vec::new();
            push_chars(&mut c, "</a>");
            Some((o, c))
        }
        MessageEntity::TextUrl(e) => {
            simple(&format!("<a href=\"{}\">", escape_str(&e.url)), "</a>")
        }
        MessageEntity::MentionName(e) => {
            simple(&format!("<a href=\"tg://user?id={}\">", e.user_id), "</a>")
        }
        MessageEntity::CustomEmoji(e) => simple(
            &format!("<tg-emoji emoji-id=\"{}\">", e.document_id),
            "</tg-emoji>",
        ),
        _ => None,
    }
}

/// Offset and length of the entity types the formatters handle.
fn bounds(entity: &MessageEntity) -> Option<(i32, i32)> {
    Some(match entity {
        MessageEntity::Bold(e) => (e.offset, e.length),
        MessageEntity::Italic(e) => (e.offset, e.length),
        MessageEntity::Code(e) => (e.offset, e.length),
        MessageEntity::Underline(e) => (e.offset, e.length),
        MessageEntity::Strike(e) => (e.offset, e.length),
        MessageEntity::Blockquote(e) => (e.offset, e.length),
        MessageEntity::Pre(e) => (e.offset, e.length),
        MessageEntity::Email(e) => (e.offset, e.length),
        MessageEntity::Url(e) => (e.offset, e.length),
        MessageEntity::TextUrl(e) => (e.offset, e.length),
        MessageEntity::MentionName(e) => (e.offset, e.length),
        MessageEntity::CustomEmoji(e) => (e.offset, e.length),
        _ => return None,
    })
}

/// Turns text plus entities back into HTML. Bold becomes `<strong>`, italic
/// `<em>`, strike `<del>`; text is escaped (`&`, `<`, `>`, `"` and `'`).
/// Entities are inserted from the end, so nested and overlapping entities
/// keep the order they were given in.
///
/// Entity types without an HTML form (spoilers, hashtags, mentions, ...) are
/// ignored. When an entity boundary splits a surrogate pair, the text comes
/// back with U+FFFD in place of the broken halves.
#[must_use]
pub fn unparse(text: &str, entities: &[MessageEntity]) -> String {
    if text.is_empty() {
        return String::new();
    }
    if entities.is_empty() {
        return escape_str(text);
    }
    let mut text = add_surrogate(text);
    let mut insert_at: Vec<(i64, i64, Vec<u32>)> = Vec::new();
    for (i, entity) in entities.iter().enumerate() {
        let Some((offset, length)) = bounds(entity) else {
            continue;
        };
        let Some((open, close)) = formatter(entity, &text) else {
            continue;
        };
        let s = i64::from(offset);
        let e = s + i64::from(length);
        let i = to_i64(i);
        insert_at.push((s, i, open));
        insert_at.push((e, -i, close));
    }
    insert_at.sort_by_key(|&(at, i, _)| (at, i));

    let mut next_escape_bound = to_i64(text.len());
    while let Some((mut at, _, what)) = insert_at.pop() {
        while within_surrogate(&text, at) {
            at += 1;
        }
        // text[:at] + what + escape(text[at:bound]) + text[bound:]
        let a = super::helpers::char_index(at, text.len());
        let b = super::helpers::char_index(next_escape_bound, text.len());
        let mut out = Vec::with_capacity(text.len() + what.len() + 16);
        out.extend_from_slice(text.get(..a).unwrap_or_default());
        out.extend_from_slice(&what);
        if a < b {
            escape_into(&mut out, text.get(a..b).unwrap_or_default());
        }
        out.extend_from_slice(text.get(b..).unwrap_or_default());
        text = out;
        next_escape_bound = at;
    }
    let b = super::helpers::char_index(next_escape_bound, text.len());
    let mut out = Vec::with_capacity(text.len() + 16);
    escape_into(&mut out, text.get(..b).unwrap_or_default());
    out.extend_from_slice(text.get(b..).unwrap_or_default());
    del_surrogate(&out)
}
