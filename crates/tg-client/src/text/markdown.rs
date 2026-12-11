//! Markdown message formatting.
//!
//! | syntax         | entity                          |
//! |----------------|---------------------------------|
//! | `**text**`     | `messageEntityBold`             |
//! | `__text__`     | `messageEntityItalic`           |
//! | `~~text~~`     | `messageEntityStrike`           |
//! | `` `text` ``   | `messageEntityCode`             |
//! | ```` ```text``` ```` | `messageEntityPre` (empty language) |
//! | `[text](url)`  | `messageEntityTextUrl`          |
//!
//! There is no escaping and no real nesting. Delimiters are matched left to
//! right, longest first; the closing delimiter is searched from one unit after
//! the opening one, so `****` stays literal. Nothing inside `` ` `` or ```` ``` ````
//! is parsed further. A link text ends at the first `]` and its URL at the
//! first `)`. Leading and trailing whitespace is stripped.

use tl_api::enums::MessageEntity;

use super::helpers::{
    Ent, Kind, add_surrogate, char_index, del_surrogate, find_seq, find_unit, push_chars,
    starts_with_ascii, strip_text, to_i64, within_surrogate,
};

#[derive(Clone, Copy)]
enum Delim {
    Pre,
    Bold,
    Italic,
    Strike,
    Code,
}

impl Delim {
    /// Longest first, so ```` ``` ```` wins over `` ` ``.
    const ALL: [Self; 5] = [
        Self::Pre,
        Self::Bold,
        Self::Italic,
        Self::Strike,
        Self::Code,
    ];

    const fn text(self) -> &'static str {
        match self {
            Self::Pre => "```",
            Self::Bold => "**",
            Self::Italic => "__",
            Self::Strike => "~~",
            Self::Code => "`",
        }
    }

    fn units(self) -> Vec<u32> {
        self.text().bytes().map(u32::from).collect()
    }

    fn kind(self) -> Kind {
        match self {
            Self::Pre => Kind::Pre(String::new()),
            Self::Bold => Kind::Bold,
            Self::Italic => Kind::Italic,
            Self::Strike => Kind::Strike,
            Self::Code => Kind::Code,
        }
    }
}

fn match_delim(msg: &[u32], i: usize) -> Option<(Delim, Vec<u32>)> {
    Delim::ALL
        .into_iter()
        .find(|d| starts_with_ascii(msg, i, d.text()))
        .map(|d| (d, d.units()))
}

/// Link syntax (`\[([^]]*?)\]\(([\s\S]*?)\)`) matched at `i`: returns the
/// end of the text group, the URL range and the end of the match.
fn match_url(msg: &[u32], i: usize) -> Option<(usize, (usize, usize), usize)> {
    if msg.get(i) != Some(&u32::from(b'[')) {
        return None;
    }
    let close = find_unit(msg, u32::from(b']'), i + 1)?;
    if msg.get(close + 1) != Some(&u32::from(b'(')) {
        return None;
    }
    let paren = find_unit(msg, u32::from(b')'), close + 2)?;
    Some((close, (close + 2, paren), paren + 1))
}

/// Parses Markdown into plain text plus entities. Offsets and lengths are
/// UTF-16 code units.
///
/// Links to `tg://user?id=N` come back as `messageEntityTextUrl`; turning them
/// into mentions is done by [`super::parse_message_text`]. Leading and
/// trailing whitespace is stripped.
#[must_use]
pub fn parse(message: &str) -> (String, Vec<MessageEntity>) {
    if message.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut msg = add_surrogate(message);
    let mut result: Vec<Ent> = Vec::new();
    let mut i = 0usize;
    while i < msg.len() {
        if let Some((delim, units)) = match_delim(&msg, i) {
            let dl = units.len();
            // +1 so that "****" is not an empty entity.
            if let Some(end) = find_seq(&msg, &units, i + dl + 1) {
                msg.drain(end..end + dl);
                msg.drain(i..i + dl);

                let (start, stop, dl_i) = (to_i64(i), to_i64(end), to_i64(dl));
                for ent in &mut result {
                    if ent.offset + ent.length > start {
                        if ent.offset <= start && ent.offset + ent.length >= stop + dl_i {
                            ent.length -= dl_i * 2;
                        } else {
                            ent.length -= dl_i;
                        }
                    }
                }
                result.push(Ent::new(delim.kind(), start, stop - start - dl_i));

                // No nested entities inside code blocks.
                if matches!(delim, Delim::Code | Delim::Pre) {
                    i = end - dl;
                }
                continue;
            }
        } else if let Some((text_end, (url_start, url_end), m_end)) = match_url(&msg, i) {
            let label: Vec<u32> = msg.get(i + 1..text_end).unwrap_or_default().to_vec();
            let url = del_surrogate(msg.get(url_start..url_end).unwrap_or_default());
            let label_len = label.len();
            msg.splice(i..m_end, label);

            let start = to_i64(i);
            let delim_size = to_i64(m_end - i - label_len);
            for ent in &mut result {
                if ent.offset + ent.length > start {
                    ent.length -= delim_size;
                }
            }
            result.push(Ent::new(Kind::TextUrl(url), start, to_i64(label_len)));
            i += label_len;
            continue;
        }
        i += 1;
    }
    strip_text(&mut msg, &mut result);
    let entities = result.into_iter().filter_map(Ent::into_tl).collect();
    (del_surrogate(&msg), entities)
}

/// Turns text plus entities back into Markdown. Nothing is escaped.
///
/// Bold, italic, strike, code and pre use their delimiters; text URLs and
/// `messageEntityMentionName` become `[text](url)` links (the latter with a
/// `tg://user?id=N` URL). Other entity types are ignored. When an entity
/// boundary splits a surrogate pair, the text comes back with U+FFFD in place
/// of the broken halves.
#[must_use]
pub fn unparse(text: &str, entities: &[MessageEntity]) -> String {
    if text.is_empty() || entities.is_empty() {
        return text.to_owned();
    }
    let mut text = add_surrogate(text);
    let mut insert_at: Vec<(i64, i64, Vec<u32>)> = Vec::new();
    for (i, entity) in entities.iter().enumerate() {
        let i = to_i64(i);
        let delim = |s: &str| {
            let mut v = Vec::new();
            push_chars(&mut v, s);
            v
        };
        let (offset, length, open, close) = match entity {
            MessageEntity::Bold(e) => (e.offset, e.length, delim("**"), delim("**")),
            MessageEntity::Italic(e) => (e.offset, e.length, delim("__"), delim("__")),
            MessageEntity::Strike(e) => (e.offset, e.length, delim("~~"), delim("~~")),
            MessageEntity::Code(e) => (e.offset, e.length, delim("`"), delim("`")),
            MessageEntity::Pre(e) => (e.offset, e.length, delim("```"), delim("```")),
            MessageEntity::TextUrl(e) if !e.url.is_empty() => (
                e.offset,
                e.length,
                delim("["),
                delim(&format!("]({})", e.url)),
            ),
            MessageEntity::MentionName(e) => (
                e.offset,
                e.length,
                delim("["),
                delim(&format!("](tg://user?id={})", e.user_id)),
            ),
            _ => continue,
        };
        let s = i64::from(offset);
        insert_at.push((s, i, open));
        insert_at.push((s + i64::from(length), -i, close));
    }
    insert_at.sort_by_key(|&(at, i, _)| (at, i));
    while let Some((mut at, _, what)) = insert_at.pop() {
        // Never insert between the two halves of a surrogate pair.
        while within_surrogate(&text, at) {
            at += 1;
        }
        let idx = char_index(at, text.len());
        text.splice(idx..idx, what);
    }
    del_surrogate(&text)
}
