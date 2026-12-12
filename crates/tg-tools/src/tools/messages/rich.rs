//! Reading rich (block-format) messages: their plain text, link targets, media blocks and
//! custom emojis.
//!
//! Every node type is matched explicitly and its children are visited in TL field order.

use tg_core::strconv;
use tl_api::{enums, types};

/// A node of the page-block tree that can hold text, links or media.
#[derive(Clone, Copy)]
enum Node<'a> {
    Block(&'a enums::PageBlock),
    Text(&'a enums::RichText),
    Caption(&'a enums::PageCaption),
    Item(&'a enums::PageListItem),
    Ordered(&'a enums::PageListOrderedItem),
    Row(&'a enums::PageTableRow),
    Cell(&'a enums::PageTableCell),
    Article(&'a enums::PageRelatedArticle),
    Button(&'a enums::PageButton),
}

/// The blocks of a message's rich payload, if it has one.
fn rich_of(msg: &types::Message) -> Option<&types::RichMessage> {
    match msg.rich_message.as_ref()? {
        enums::RichMessage::RichMessage(r) => Some(r),
        _ => None,
    }
}

/// The `text` child of the rich-text nodes that wrap another one.
fn wrapped_text(t: &enums::RichText) -> Option<&enums::RichText> {
    use enums::RichText as R;
    Some(match t {
        R::TextBold(x) => &x.text,
        R::TextItalic(x) => &x.text,
        R::TextUnderline(x) => &x.text,
        R::TextStrike(x) => &x.text,
        R::TextFixed(x) => &x.text,
        R::TextUrl(x) => &x.text,
        R::TextEmail(x) => &x.text,
        R::TextSubscript(x) => &x.text,
        R::TextSuperscript(x) => &x.text,
        R::TextMarked(x) => &x.text,
        R::TextPhone(x) => &x.text,
        R::TextAnchor(x) => &x.text,
        R::TextSpoiler(x) => &x.text,
        R::TextMention(x) => &x.text,
        R::TextHashtag(x) => &x.text,
        R::TextBotCommand(x) => &x.text,
        R::TextCashtag(x) => &x.text,
        R::TextAutoUrl(x) => &x.text,
        R::TextAutoEmail(x) => &x.text,
        R::TextAutoPhone(x) => &x.text,
        R::TextBankCard(x) => &x.text,
        R::TextMentionName(x) => &x.text,
        R::TextDate(x) => &x.text,
        R::TextDiff(x) => &x.text,
        R::TextButton(x) => &x.text,
        R::TextTonAddress(x) => &x.text,
        _ => return None,
    })
}

/// The `text` child of the blocks that are one line of rich text.
fn block_text(b: &enums::PageBlock) -> Option<&enums::RichText> {
    use enums::PageBlock as B;
    Some(match b {
        B::Title(x) => &x.text,
        B::Subtitle(x) => &x.text,
        B::Header(x) => &x.text,
        B::Subheader(x) => &x.text,
        B::Paragraph(x) => &x.text,
        B::Preformatted(x) => &x.text,
        B::Footer(x) => &x.text,
        B::Kicker(x) => &x.text,
        B::Heading1(x) => &x.text,
        B::Heading2(x) => &x.text,
        B::Heading3(x) => &x.text,
        B::Heading4(x) => &x.text,
        B::Heading5(x) => &x.text,
        B::Heading6(x) => &x.text,
        B::Thinking(x) => &x.text,
        _ => return None,
    })
}

/// The `caption` (a `PageCaption`) of the media-like blocks.
fn block_caption(b: &enums::PageBlock) -> Option<&enums::PageCaption> {
    use enums::PageBlock as B;
    Some(match b {
        B::Photo(x) => &x.caption,
        B::Video(x) => &x.caption,
        B::Audio(x) => &x.caption,
        B::Document(x) => &x.caption,
        B::Map(x) => &x.caption,
        B::InputPageBlockMap(x) => &x.caption,
        B::Embed(x) => &x.caption,
        B::EmbedPost(x) => &x.caption,
        B::Collage(x) => &x.caption,
        B::Slideshow(x) => &x.caption,
        _ => return None,
    })
}

fn blocks(v: &[enums::PageBlock]) -> impl Iterator<Item = Node<'_>> {
    v.iter().map(Node::Block)
}

/// Every child node, in TL field order.
///
/// A `pageBlockChannel`'s chat is not entered: its avatar is not part of the post and must not
/// be read as a rich photo.
fn children(node: Node<'_>) -> Vec<Node<'_>> {
    use enums::PageBlock as B;
    use enums::RichText as R;
    match node {
        Node::Text(t) => match t {
            R::TextConcat(x) => x.texts.iter().map(Node::Text).collect(),
            R::TextDiff(x) => vec![Node::Text(&x.text), Node::Text(&x.old_text)],
            other => wrapped_text(other).map(Node::Text).into_iter().collect(),
        },
        Node::Block(b) => {
            if let Some(t) = block_text(b) {
                return vec![Node::Text(t)];
            }
            match b {
                B::AuthorDate(x) => vec![Node::Text(&x.author)],
                B::List(x) => x.items.iter().map(Node::Item).collect(),
                B::Blockquote(x) => vec![Node::Text(&x.text), Node::Text(&x.caption)],
                B::Pullquote(x) => vec![Node::Text(&x.text), Node::Text(&x.caption)],
                B::Cover(x) => vec![Node::Block(&x.cover)],
                B::EmbedPost(x) => blocks(&x.blocks)
                    .chain([Node::Caption(&x.caption)])
                    .collect(),
                B::Collage(x) => blocks(&x.items)
                    .chain([Node::Caption(&x.caption)])
                    .collect(),
                B::Slideshow(x) => blocks(&x.items)
                    .chain([Node::Caption(&x.caption)])
                    .collect(),
                B::Table(x) => std::iter::once(Node::Text(&x.title))
                    .chain(x.rows.iter().map(Node::Row))
                    .collect(),
                B::OrderedList(x) => x.items.iter().map(Node::Ordered).collect(),
                B::Details(x) => blocks(&x.blocks).chain([Node::Text(&x.title)]).collect(),
                B::RelatedArticles(x) => std::iter::once(Node::Text(&x.title))
                    .chain(x.articles.iter().map(Node::Article))
                    .collect(),
                B::BlockquoteBlocks(x) => {
                    blocks(&x.blocks).chain([Node::Text(&x.caption)]).collect()
                }
                B::ButtonRow(x) => x.buttons.iter().map(Node::Button).collect(),
                B::Group(x) => blocks(&x.blocks).collect(),
                other => block_caption(other)
                    .map(Node::Caption)
                    .into_iter()
                    .collect(),
            }
        }
        Node::Caption(enums::PageCaption::PageCaption(c)) => {
            vec![Node::Text(&c.text), Node::Text(&c.credit)]
        }
        Node::Item(i) => match i {
            enums::PageListItem::Text(x) => vec![Node::Text(&x.text)],
            enums::PageListItem::Blocks(x) => blocks(&x.blocks).collect(),
            _ => Vec::new(),
        },
        Node::Ordered(i) => match i {
            enums::PageListOrderedItem::Text(x) => vec![Node::Text(&x.text)],
            enums::PageListOrderedItem::Blocks(x) => blocks(&x.blocks).collect(),
            _ => Vec::new(),
        },
        Node::Row(enums::PageTableRow::PageTableRow(r)) => r.cells.iter().map(Node::Cell).collect(),
        Node::Cell(enums::PageTableCell::PageTableCell(c)) => {
            c.text.iter().map(Node::Text).collect()
        }
        Node::Button(enums::PageButton::PageButton(b)) => vec![Node::Text(&b.text)],
        _ => Vec::new(),
    }
}

/// Pre-order walk over every node under the message's blocks.
fn walk<'a>(msg: &'a types::Message, visit: &mut impl FnMut(Node<'a>)) {
    fn go<'a>(node: Node<'a>, visit: &mut impl FnMut(Node<'a>)) {
        visit(node);
        for child in children(node) {
            go(child, visit);
        }
    }
    if let Some(rich) = rich_of(msg) {
        for b in &rich.blocks {
            go(Node::Block(b), visit);
        }
    }
}

/// One rich-text node as plain text (the first of `texts`, `text`, `alt`, `source` it has;
/// custom emojis give their alt character).
fn rich_text_to_str(t: &enums::RichText, out: &mut String) {
    use enums::RichText as R;
    match t {
        R::TextPlain(x) => out.push_str(&x.text),
        R::TextConcat(x) => {
            for item in &x.texts {
                rich_text_to_str(item, out);
            }
        }
        R::TextCustomEmoji(x) => out.push_str(&x.alt),
        R::TextMath(x) => out.push_str(&x.source),
        other => {
            if let Some(inner) = wrapped_text(other) {
                rich_text_to_str(inner, out);
            }
        }
    }
}

/// A rich-text node as one stripped line.
fn text_line(t: &enums::RichText, out: &mut Vec<String>) {
    let mut s = String::new();
    rich_text_to_str(t, &mut s);
    let line = strconv::strip(&s);
    if !line.is_empty() {
        out.push(line.to_owned());
    }
}

/// The lines a node carries, read from the fields named `title`, `subtitle`, `author`, `text`,
/// `caption`, `credit`, `items`, `blocks`, `rows`, `articles` (in that order; string fields
/// give nothing), a table row being one line.
fn page_lines(node: Node<'_>, out: &mut Vec<String>) {
    use enums::PageBlock as B;
    let block_list = |v: &[enums::PageBlock], out: &mut Vec<String>| {
        for b in v {
            page_lines(Node::Block(b), out);
        }
    };
    match node {
        Node::Text(t) => text_line(t, out),
        Node::Block(b) => {
            if let Some(t) = block_text(b) {
                return text_line(t, out);
            }
            match b {
                B::AuthorDate(x) => text_line(&x.author, out),
                B::List(x) => {
                    for i in &x.items {
                        page_lines(Node::Item(i), out);
                    }
                }
                B::Blockquote(x) => {
                    text_line(&x.text, out);
                    text_line(&x.caption, out);
                }
                B::Pullquote(x) => {
                    text_line(&x.text, out);
                    text_line(&x.caption, out);
                }
                B::EmbedPost(x) => {
                    page_lines(Node::Caption(&x.caption), out);
                    block_list(&x.blocks, out);
                }
                B::Collage(x) => {
                    page_lines(Node::Caption(&x.caption), out);
                    block_list(&x.items, out);
                }
                B::Slideshow(x) => {
                    page_lines(Node::Caption(&x.caption), out);
                    block_list(&x.items, out);
                }
                B::Table(x) => {
                    text_line(&x.title, out);
                    for r in &x.rows {
                        page_lines(Node::Row(r), out);
                    }
                }
                B::OrderedList(x) => {
                    for i in &x.items {
                        page_lines(Node::Ordered(i), out);
                    }
                }
                B::Details(x) => {
                    text_line(&x.title, out);
                    block_list(&x.blocks, out);
                }
                B::RelatedArticles(x) => text_line(&x.title, out),
                B::BlockquoteBlocks(x) => {
                    text_line(&x.caption, out);
                    block_list(&x.blocks, out);
                }
                B::Group(x) => block_list(&x.blocks, out),
                other => {
                    if let Some(c) = block_caption(other) {
                        page_lines(Node::Caption(c), out);
                    }
                }
            }
        }
        Node::Caption(enums::PageCaption::PageCaption(c)) => {
            text_line(&c.text, out);
            text_line(&c.credit, out);
        }
        Node::Item(i) => match i {
            enums::PageListItem::Text(x) => text_line(&x.text, out),
            enums::PageListItem::Blocks(x) => block_list(&x.blocks, out),
            _ => {}
        },
        Node::Ordered(i) => match i {
            enums::PageListOrderedItem::Text(x) => text_line(&x.text, out),
            enums::PageListOrderedItem::Blocks(x) => block_list(&x.blocks, out),
            _ => {}
        },
        Node::Row(enums::PageTableRow::PageTableRow(r)) => {
            let mut cells = Vec::new();
            for c in &r.cells {
                page_lines(Node::Cell(c), &mut cells);
            }
            let row = cells.join(" | ");
            if !row.is_empty() {
                out.push(row);
            }
        }
        Node::Cell(enums::PageTableCell::PageTableCell(c)) => {
            if let Some(t) = &c.text {
                text_line(t, out);
            }
        }
        _ => {}
    }
}

/// The plain text of a block-format message, one paragraph per block (lines of a block joined
/// by `\n`, paragraphs by a blank line); `""` when none.
pub(crate) fn rich_message_text(msg: &types::Message) -> String {
    let Some(rich) = rich_of(msg) else {
        return String::new();
    };
    let mut paragraphs = Vec::new();
    for b in &rich.blocks {
        let mut lines = Vec::new();
        page_lines(Node::Block(b), &mut lines);
        let p = lines.join("\n");
        if !p.is_empty() {
            paragraphs.push(p);
        }
    }
    paragraphs.join("\n\n")
}

/// The targets of rich-text links, e-mails and phones and of embed blocks, raw (not
/// sanitized), deduplicated in first-seen order.
pub(crate) fn rich_message_link_urls(msg: &types::Message) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    walk(msg, &mut |node| {
        let target = match node {
            Node::Text(enums::RichText::TextUrl(x)) => Some(x.url.as_str()),
            Node::Text(enums::RichText::TextEmail(x)) => Some(x.email.as_str()),
            Node::Text(enums::RichText::TextPhone(x)) => Some(x.phone.as_str()),
            Node::Block(enums::PageBlock::Embed(x)) => x.url.as_deref(),
            _ => None,
        };
        if let Some(t) = target.filter(|t| !t.is_empty())
            && !out.iter().any(|o| o == t)
        {
            out.push(t.to_owned());
        }
    });
    out
}

/// One media block of a rich message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RichMedia {
    /// `photo`, `video`, `audio` or `document`.
    pub kind: &'static str,
    /// Photo or document id.
    pub id: i64,
    /// Whether the id has an object in the message's `photos` / `documents`.
    pub found: bool,
}

/// The media blocks in walk order (nested ones included).
pub(crate) fn rich_message_media(msg: &types::Message) -> Vec<RichMedia> {
    let Some(rich) = rich_of(msg) else {
        return Vec::new();
    };
    let photos: Vec<i64> = rich
        .photos
        .iter()
        .filter_map(|p| match p {
            enums::Photo::Photo(p) => Some(p.id),
            enums::Photo::Empty(p) => Some(p.id),
            _ => None,
        })
        .collect();
    let documents: Vec<i64> = rich
        .documents
        .iter()
        .filter_map(|d| match d {
            enums::Document::Document(d) => Some(d.id),
            enums::Document::Empty(d) => Some(d.id),
            _ => None,
        })
        .collect();
    let mut out = Vec::new();
    walk(msg, &mut |node| {
        let (kind, id, pool) = match node {
            Node::Block(enums::PageBlock::Document(x)) => ("document", x.document_id, &documents),
            Node::Block(enums::PageBlock::Photo(x)) => ("photo", x.photo_id, &photos),
            Node::Article(enums::PageRelatedArticle::PageRelatedArticle(a)) => match a.photo_id {
                Some(id) => ("photo", id, &photos),
                None => return,
            },
            Node::Block(enums::PageBlock::Video(x)) => ("video", x.video_id, &documents),
            Node::Block(enums::PageBlock::Audio(x)) => ("audio", x.audio_id, &documents),
            _ => return,
        };
        out.push(RichMedia {
            kind,
            id,
            found: pool.contains(&id),
        });
    });
    out
}

/// The custom emojis of a rich message as `(document_id, alt)`, in walk order.
pub(crate) fn rich_custom_emojis(msg: &types::Message) -> Vec<(i64, String)> {
    let mut out = Vec::new();
    walk(msg, &mut |node| {
        if let Node::Text(enums::RichText::TextCustomEmoji(x)) = node {
            out.push((x.document_id, x.alt.clone()));
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use enums::PageBlock as B;
    use enums::RichText as R;

    fn plain(s: &str) -> R {
        R::TextPlain(Box::new(types::TextPlain { text: s.into() }))
    }

    fn bold(t: R) -> R {
        R::TextBold(Box::new(types::TextBold { text: t }))
    }

    fn concat(v: Vec<R>) -> R {
        R::TextConcat(Box::new(types::TextConcat { texts: v }))
    }

    fn url(t: R, u: &str) -> R {
        R::TextUrl(Box::new(types::TextUrl {
            text: t,
            url: u.into(),
            webpage_id: 0,
        }))
    }

    fn emoji(id: i64, alt: &str) -> R {
        R::TextCustomEmoji(Box::new(types::TextCustomEmoji {
            document_id: id,
            alt: alt.into(),
        }))
    }

    fn para(t: R) -> B {
        B::Paragraph(Box::new(types::PageBlockParagraph { text: t }))
    }

    fn caption(t: R, credit: R) -> enums::PageCaption {
        enums::PageCaption::PageCaption(Box::new(types::PageCaption { text: t, credit }))
    }

    fn photo(id: i64, cap: &str) -> B {
        B::Photo(Box::new(types::PageBlockPhoto {
            spoiler: false,
            photo_id: id,
            caption: caption(plain(cap), R::TextEmpty),
            url: None,
            webpage_id: None,
        }))
    }

    fn cell(t: Option<R>) -> enums::PageTableCell {
        enums::PageTableCell::PageTableCell(Box::new(types::PageTableCell {
            header: false,
            align_center: false,
            align_right: false,
            valign_middle: false,
            valign_bottom: false,
            text: t,
            colspan: None,
            rowspan: None,
        }))
    }

    fn message(blocks: Vec<B>, photos: Vec<i64>) -> types::Message {
        let mut m: types::Message = serde_default_message();
        m.rich_message = Some(enums::RichMessage::RichMessage(Box::new(
            types::RichMessage {
                rtl: false,
                part: false,
                blocks,
                photos: photos
                    .into_iter()
                    .map(|id| enums::Photo::Empty(Box::new(types::PhotoEmpty { id })))
                    .collect(),
                documents: Vec::new(),
            },
        )));
        m
    }

    fn serde_default_message() -> types::Message {
        types::Message {
            out: false,
            mentioned: false,
            media_unread: false,
            silent: false,
            post: false,
            from_scheduled: false,
            legacy: false,
            edit_hide: false,
            pinned: false,
            noforwards: false,
            invert_media: false,
            offline: false,
            video_processing_pending: false,
            paid_suggested_post_stars: false,
            paid_suggested_post_ton: false,
            id: 1,
            from_id: None,
            from_boosts_applied: None,
            from_rank: None,
            peer_id: enums::Peer::User(Box::new(types::PeerUser { user_id: 1 })),
            saved_peer_id: None,
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            guestchat_via_from: None,
            reply_to: None,
            date: 0,
            message: String::new(),
            media: None,
            reply_markup: None,
            entities: None,
            views: None,
            forwards: None,
            replies: None,
            edit_date: None,
            post_author: None,
            grouped_id: None,
            reactions: None,
            restriction_reason: None,
            ttl_period: None,
            quick_reply_shortcut_id: None,
            effect: None,
            factcheck: None,
            report_delivery_until_date: None,
            paid_message_stars: None,
            suggested_post: None,
            schedule_repeat_period: None,
            summary_from_language: None,
            rich_message: None,
        }
    }

    #[test]
    fn text_flattening() {
        let table = B::Table(Box::new(types::PageBlockTable {
            bordered: false,
            striped: false,
            compact: false,
            title: plain(" Prices "),
            rows: vec![enums::PageTableRow::PageTableRow(Box::new(
                types::PageTableRow {
                    cells: vec![cell(Some(plain("a"))), cell(None), cell(Some(plain(" b ")))],
                },
            ))],
        }));
        let list = B::List(Box::new(types::PageBlockList {
            items: vec![
                enums::PageListItem::Text(Box::new(types::PageListItemText {
                    checkbox: false,
                    checked: false,
                    text: concat(vec![emoji(5, "🔥"), plain(" one")]),
                })),
                enums::PageListItem::Blocks(Box::new(types::PageListItemBlocks {
                    checkbox: false,
                    checked: false,
                    blocks: vec![para(bold(plain("two")))],
                })),
            ],
        }));
        let collage = B::Collage(Box::new(types::PageBlockCollage {
            items: vec![photo(7, "inner")],
            caption: caption(plain("outer"), plain("credit")),
        }));
        let m = message(
            vec![
                para(concat(vec![
                    plain("Hello "),
                    url(plain("world"), "https://x"),
                ])),
                B::Divider,
                para(plain("   ")),
                table,
                list,
                collage,
                B::Math(Box::new(types::PageBlockMath {
                    source: "x^2".into(),
                })),
            ],
            vec![],
        );
        assert_eq!(
            rich_message_text(&m),
            "Hello world\n\nPrices\na | b\n\n🔥 one\ntwo\n\nouter\ncredit\ninner"
        );
        assert_eq!(rich_message_text(&serde_default_message()), "");
    }

    #[test]
    fn walks() {
        let details = B::Details(Box::new(types::PageBlockDetails {
            open: false,
            blocks: vec![photo(9, ""), para(url(emoji(3, "😀"), "https://a"))],
            title: concat(vec![
                url(plain("t"), "https://a"),
                R::TextEmail(Box::new(types::TextEmail {
                    text: plain("e"),
                    email: "a@b.c".into(),
                })),
                emoji(4, "👍"),
            ]),
        }));
        let embed = B::Embed(Box::new(types::PageBlockEmbed {
            full_width: false,
            allow_scrolling: false,
            url: Some("https://embed".into()),
            html: None,
            poster_photo_id: Some(11),
            w: None,
            h: None,
            caption: caption(R::TextEmpty, R::TextEmpty),
        }));
        let m = message(
            vec![
                photo(1, ""),
                details,
                embed,
                B::Document(Box::new(types::PageBlockDocument {
                    document_id: 2,
                    caption: caption(R::TextEmpty, R::TextEmpty),
                })),
            ],
            vec![1],
        );
        assert_eq!(
            rich_message_link_urls(&m),
            vec!["https://a", "a@b.c", "https://embed"]
        );
        assert_eq!(
            rich_message_media(&m),
            vec![
                RichMedia {
                    kind: "photo",
                    id: 1,
                    found: true
                },
                RichMedia {
                    kind: "photo",
                    id: 9,
                    found: false
                },
                RichMedia {
                    kind: "document",
                    id: 2,
                    found: false
                },
            ]
        );
        assert_eq!(
            rich_custom_emojis(&m),
            vec![(3, "😀".to_owned()), (4, "👍".to_owned())]
        );
    }
}
