//! A tolerant HTML tokenizer. The whole input is tokenized in one pass and
//! character references in text are decoded before it reaches the handler.
//!
//! Anything the tokenizer cannot finish (an unterminated tag or comment, a
//! trailing `<`, trailing text with an unterminated `&name` near its end) is
//! silently dropped.
//! Inside `<script>`, `<style>` and similar elements the text is raw until the
//! matching end tag; `<textarea>` and `<title>` still decode references;
//! `<plaintext>` swallows the rest of the input.
//!
//! The comment next to each matcher gives the pattern it implements.

use super::HtmlError;
use super::helpers::{eq_ascii, find_seq, find_unit, lower_str, starts_with_ascii, strip_chars};
use super::unescape::unescape;

/// Callbacks the tokenizer drives.
pub(super) trait Handler {
    /// A start tag; `starttag_text` is the raw text of the whole tag.
    fn start_tag(
        &mut self,
        tag: &[u32],
        attrs: &[Attr],
        starttag_text: &[u32],
    ) -> Result<(), HtmlError>;
    /// An end tag.
    fn end_tag(&mut self, tag: &[u32]);
    /// Text between tags, with character references decoded.
    fn data(&mut self, data: &[u32]);
}

/// One `(name, value)` attribute pair; the value is `None` for `<a href>`.
/// Names are lowercased, values unquoted and unescaped.
pub(super) struct Attr {
    pub(super) name: Vec<u32>,
    pub(super) value: Option<Vec<u32>>,
}

const LT: u32 = b'<' as u32;
const GT: u32 = b'>' as u32;
const SLASH: u32 = b'/' as u32;
const EQ: u32 = b'=' as u32;
const SQUOTE: u32 = b'\'' as u32;
const DQUOTE: u32 = b'"' as u32;

/// `[\t\n\r\f ]`
fn is_ws(u: u32) -> bool {
    matches!(u, 0x09 | 0x0A | 0x0D | 0x0C | 0x20)
}

fn is_alpha(u: u32) -> bool {
    char::from_u32(u).is_some_and(|c| c.is_ascii_alphabetic())
}

const CDATA_CONTENT_ELEMENTS: [&str; 6] =
    ["script", "style", "xmp", "iframe", "noembed", "noframes"];
const RCDATA_CONTENT_ELEMENTS: [&str; 2] = ["textarea", "title"];

/// Raw-text mode entered after `<script>`, `<textarea>`, `<plaintext>` and friends.
struct CData {
    elem: Vec<u32>,
    escapable: bool,
    plaintext: bool,
}

/// Tokenizes `raw`, driving `handler`.
pub(super) fn feed<H: Handler>(raw: &[u32], handler: &mut H) -> Result<(), HtmlError> {
    let len = raw.len();
    let mut i = 0usize;
    let mut cdata: Option<CData> = None;
    while i < len {
        let stop = match &cdata {
            None => {
                if let Some(p) = find_unit(raw, LT, i) {
                    p
                } else {
                    // Trailing text with an unterminated `&...` in its last 34
                    // units is dropped entirely.
                    let start = i.max(len.saturating_sub(34));
                    let amp = raw
                        .get(start..)
                        .and_then(|tail| tail.iter().rposition(|&u| u == u32::from(b'&')))
                        .map(|p| p + start);
                    if let Some(amp) = amp {
                        let terminated = raw.get(amp..).is_some_and(|tail| {
                            tail.iter()
                                .any(|&u| matches!(u, 0x09 | 0x0A | 0x0D | 0x0C | 0x20 | 0x3B))
                        });
                        if !terminated {
                            break;
                        }
                    }
                    len
                }
            }
            Some(mode) => match search_cdata_end(raw, i, mode) {
                Some(p) => p,
                None => break,
            },
        };
        if i < stop {
            let chunk = raw.get(i..stop).unwrap_or_default();
            if cdata.as_ref().is_none_or(|mode| mode.escapable) {
                handler.data(&unescape(chunk)?);
            } else {
                handler.data(chunk);
            }
        }
        i = stop;
        if i == len {
            break;
        }
        let next = if starttagopen(raw, i) {
            parse_starttag(raw, i, handler, &mut cdata)?
        } else if starts_with_ascii(raw, i, "</") {
            parse_endtag(raw, i, handler, &mut cdata)
        } else if starts_with_ascii(raw, i, "<!--") {
            parse_comment(raw, i)
        } else if starts_with_ascii(raw, i, "<?") {
            parse_pi(raw, i)
        } else if starts_with_ascii(raw, i, "<!") {
            parse_html_declaration(raw, i)
        } else if i + 1 < len {
            handler.data(&[LT]);
            Some(i + 1)
        } else {
            break;
        };
        match next {
            Some(next) => i = next,
            None => break,
        }
    }
    Ok(())
}

/// End of raw text: `</elem(?=[\t\n\r\f />])` (ASCII, ignore case), or the end
/// of input for `<plaintext>`.
fn search_cdata_end(raw: &[u32], from: usize, c: &CData) -> Option<usize> {
    if c.plaintext {
        return Some(raw.len());
    }
    let len = c.elem.len();
    (from..raw.len()).find(|&p| {
        starts_with_ascii(raw, p, "</")
            && raw
                .get(p + 2..p + 2 + len)
                .is_some_and(|name| name.iter().zip(&c.elem).all(|(&a, &b)| ascii_lower(a) == b))
            && raw
                .get(p + 2 + len)
                .is_some_and(|&u| is_ws(u) || u == SLASH || u == GT)
    })
}

fn ascii_lower(u: u32) -> u32 {
    if (0x41..=0x5A).contains(&u) {
        u + 0x20
    } else {
        u
    }
}

/// Start of a start tag: `<[a-zA-Z]`
fn starttagopen(raw: &[u32], i: usize) -> bool {
    raw.get(i) == Some(&LT) && raw.get(i + 1).copied().is_some_and(is_alpha)
}

/// Tag name: `([a-zA-Z][^\t\n\r\f />]*)(?:[\t\n\r\f ]|/(?!>))*`.
/// Returns the name range end and the match end; the caller guarantees a
/// letter at `p`.
fn tagfind(raw: &[u32], p: usize) -> (usize, usize) {
    let mut k = p + 1;
    while raw
        .get(k)
        .is_some_and(|&u| !(is_ws(u) || u == SLASH || u == GT))
    {
        k += 1;
    }
    let name_end = k;
    loop {
        match raw.get(k) {
            Some(&u) if is_ws(u) => k += 1,
            Some(&SLASH) if raw.get(k + 1) != Some(&GT) => k += 1,
            _ => break,
        }
    }
    (name_end, k)
}

/// Attribute value part shared by [`attrfind`] and [`locatetagend`]:
/// `[\t\n\r\f ]*=[\t\n\r\f ]*('[^']*'|"[^"]*"|(?!['"])[^>\t\n\r\f ]*)`.
/// Returns the value range (quotes included) on success.
fn match_value(raw: &[u32], from: usize) -> Option<(usize, usize)> {
    let mut a = from;
    while raw.get(a).copied().is_some_and(is_ws) {
        a += 1;
    }
    if raw.get(a) != Some(&EQ) {
        return None;
    }
    let eq = a;
    let mut b = eq + 1;
    while raw.get(b).copied().is_some_and(is_ws) {
        b += 1;
    }
    match raw.get(b) {
        Some(&q) if q == SQUOTE || q == DQUOTE => {
            if let Some(close) = find_unit(raw, q, b + 1) {
                Some((b, close + 1))
            } else if b > eq + 1 {
                // Backtrack one whitespace character: an empty bare value.
                Some((b - 1, b - 1))
            } else {
                None
            }
        }
        _ => {
            let mut e = b;
            while raw.get(e).is_some_and(|&u| !(u == GT || is_ws(u))) {
                e += 1;
            }
            Some((b, e))
        }
    }
}

/// Lookbehind `(?<=['"\t\n\r\f /])` followed by an attribute name
/// `[^\t\n\r\f />][^\t\n\r\f /=>]*`. Returns the name end.
fn match_attr_name(raw: &[u32], k: usize) -> Option<usize> {
    let prev = *raw.get(k.checked_sub(1)?)?;
    if !(prev == SQUOTE || prev == DQUOTE || is_ws(prev) || prev == SLASH) {
        return None;
    }
    let first = *raw.get(k)?;
    if is_ws(first) || first == SLASH || first == GT {
        return None;
    }
    let mut m = k + 1;
    while raw
        .get(m)
        .is_some_and(|&u| !(is_ws(u) || u == SLASH || u == EQ || u == GT))
    {
        m += 1;
    }
    Some(m)
}

/// Finds where a start tag ends: tag name, then attributes, then an optional
/// `>`. Matched at `p`; returns the match end.
fn locatetagend(raw: &[u32], p: usize) -> usize {
    if !raw.get(p).copied().is_some_and(is_alpha) {
        return p;
    }
    let mut k = p + 1;
    while raw
        .get(k)
        .is_some_and(|&u| !(is_ws(u) || u == SLASH || u == GT))
    {
        k += 1;
    }
    while raw.get(k).is_some_and(|&u| is_ws(u) || u == SLASH) {
        k += 1;
    }
    while let Some(name_end) = match_attr_name(raw, k) {
        let mut m = name_end;
        if let Some((_, end)) = match_value(raw, m) {
            m = end;
        }
        while raw.get(m).is_some_and(|&u| is_ws(u) || u == SLASH) {
            m += 1;
        }
        k = m;
    }
    if raw.get(k) == Some(&GT) {
        k += 1;
    }
    k
}

/// A match of [`attrfind`].
struct AttrMatch {
    name_end: usize,
    /// Value range, quotes included, when there is a `=value` part.
    value: Option<(usize, usize)>,
    end: usize,
}

/// One attribute (name, optional `=value`, trailing whitespace and `/` not
/// followed by `>`) matched at `k`.
fn attrfind(raw: &[u32], k: usize) -> Option<AttrMatch> {
    let name_end = match_attr_name(raw, k)?;
    let value = match_value(raw, name_end);
    let mut m = value.map_or(name_end, |(_, e)| e);
    loop {
        match raw.get(m) {
            Some(&u) if is_ws(u) => m += 1,
            Some(&SLASH) if raw.get(m + 1) != Some(&GT) => m += 1,
            _ => break,
        }
    }
    Some(AttrMatch {
        name_end,
        value,
        end: m,
    })
}

fn ends_with_gt(raw: &[u32], j: usize) -> bool {
    j.checked_sub(1).and_then(|p| raw.get(p)) == Some(&GT)
}

fn parse_starttag<H: Handler>(
    raw: &[u32],
    i: usize,
    handler: &mut H,
    cdata: &mut Option<CData>,
) -> Result<Option<usize>, HtmlError> {
    // The tag must be complete, ending in `>`.
    let endpos = locatetagend(raw, i + 1);
    if !ends_with_gt(raw, endpos) {
        return Ok(None);
    }
    let starttag_text = raw.get(i..endpos).unwrap_or_default();

    let (name_end, mut k) = tagfind(raw, i + 1);
    let tag = lower_str(raw.get(i + 1..name_end).unwrap_or_default());
    let mut attrs = Vec::new();
    while k < endpos {
        let Some(AttrMatch {
            name_end: attr_end,
            value,
            end,
        }) = attrfind(raw, k)
        else {
            break;
        };
        let value = value.map(|(vs, ve)| {
            let mut text = raw.get(vs..ve).unwrap_or_default();
            let quoted = matches!(
                (text.first(), text.last()),
                (Some(&first), Some(&last)) if first == last && (first == SQUOTE || first == DQUOTE)
            );
            if quoted {
                text = text
                    .get(1..text.len().saturating_sub(1))
                    .unwrap_or_default();
            }
            if text.is_empty() {
                Ok(Vec::new())
            } else {
                unescape(text)
            }
        });
        let value = value.transpose()?;
        attrs.push(Attr {
            name: lower_str(raw.get(k..attr_end).unwrap_or_default()),
            value,
        });
        k = end;
    }

    let rest = strip_chars(raw.get(k..endpos).unwrap_or_default());
    if !(eq_ascii(rest, ">") || eq_ascii(rest, "/>")) {
        handler.data(starttag_text);
        return Ok(Some(endpos));
    }
    if eq_ascii(rest, "/>") {
        handler.start_tag(&tag, &attrs, starttag_text)?;
        handler.end_tag(&tag);
    } else {
        handler.start_tag(&tag, &attrs, starttag_text)?;
        let plaintext = eq_ascii(&tag, "plaintext");
        if plaintext || CDATA_CONTENT_ELEMENTS.iter().any(|e| eq_ascii(&tag, e)) {
            *cdata = Some(CData {
                elem: tag,
                escapable: false,
                plaintext,
            });
        } else if RCDATA_CONTENT_ELEMENTS.iter().any(|e| eq_ascii(&tag, e)) {
            *cdata = Some(CData {
                elem: tag,
                escapable: true,
                plaintext: false,
            });
        }
    }
    Ok(Some(endpos))
}

fn parse_endtag<H: Handler>(
    raw: &[u32],
    i: usize,
    handler: &mut H,
    cdata: &mut Option<CData>,
) -> Option<usize> {
    find_unit(raw, GT, i + 2)?;
    if !raw.get(i + 2).copied().is_some_and(is_alpha) {
        if raw.get(i + 2) == Some(&GT) {
            return Some(i + 3);
        }
        return parse_bogus_comment(raw, i);
    }
    let j = locatetagend(raw, i + 2);
    if !ends_with_gt(raw, j) {
        return None;
    }
    let (name_end, _) = tagfind(raw, i + 2);
    let tag = lower_str(raw.get(i + 2..name_end).unwrap_or_default());
    handler.end_tag(&tag);
    *cdata = None;
    Some(j)
}

/// Comment end: `--!?>` searched from `i + 4`, else an abrupt close `-?>`
/// matched at `i + 4`.
fn parse_comment(raw: &[u32], i: usize) -> Option<usize> {
    let start = i + 4;
    let dash = u32::from(b'-');
    for p in start..raw.len() {
        if raw.get(p) == Some(&dash) && raw.get(p + 1) == Some(&dash) {
            match raw.get(p + 2) {
                Some(&GT) => return Some(p + 3),
                Some(&0x21) if raw.get(p + 3) == Some(&GT) => return Some(p + 4),
                _ => {}
            }
        }
    }
    match raw.get(start) {
        Some(&GT) => Some(start + 1),
        Some(&u) if u == dash && raw.get(start + 1) == Some(&GT) => Some(start + 2),
        _ => None,
    }
}

fn parse_bogus_comment(raw: &[u32], i: usize) -> Option<usize> {
    find_unit(raw, GT, i + 2).map(|p| p + 1)
}

fn parse_pi(raw: &[u32], i: usize) -> Option<usize> {
    find_unit(raw, GT, i + 2).map(|p| p + 1)
}

fn parse_html_declaration(raw: &[u32], i: usize) -> Option<usize> {
    if starts_with_ascii(raw, i, "<!--") {
        parse_comment(raw, i)
    } else if starts_with_ascii(raw, i, "<![CDATA[") {
        let close: Vec<u32> = "]]>".bytes().map(u32::from).collect();
        find_seq(raw, &close, i + 9).map(|j| j + 3)
    } else if raw.get(i..i + 9).is_some_and(|s| {
        s.iter()
            .zip("<!doctype".bytes())
            .all(|(&u, b)| ascii_lower(u) == u32::from(b))
    }) {
        find_unit(raw, GT, i + 9).map(|p| p + 1)
    } else if starts_with_ascii(raw, i, "<![") {
        find_unit(raw, GT, i + 3).map(|p| p + 1)
    } else {
        parse_bogus_comment(raw, i)
    }
}
