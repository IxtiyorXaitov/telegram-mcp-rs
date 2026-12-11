//! Golden tests against the fixtures in `tests/fixtures/text/`, plus property
//! tests.

use std::fmt::Write as _;
use std::path::PathBuf;

use proptest::prelude::*;
use serde_json::Value;
use tl_api::enums::{InputUser, MessageEntity};
use tl_api::types;

use super::{
    HtmlError, MentionTarget, ParseMode, PendingMention, TextEntity, TextError, html, markdown,
    parse_message_text, sanitize_parse_mode,
};

fn load(name: &str) -> Vec<Value> {
    let path: PathBuf = [
        env!("CARGO_MANIFEST_DIR"),
        "tests",
        "fixtures",
        "text",
        name,
    ]
    .iter()
    .collect();
    let raw = std::fs::read_to_string(&path).unwrap();
    let doc: Value = serde_json::from_str(&raw).unwrap();
    doc["cases"].as_array().unwrap().clone()
}

fn int(v: &Value, key: &str) -> i64 {
    v[key]
        .as_i64()
        .unwrap_or_else(|| panic!("missing integer {key} in {v}"))
}

fn int32(v: &Value, key: &str) -> i32 {
    i32::try_from(int(v, key)).unwrap()
}

fn string(v: &Value, key: &str) -> String {
    v[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing string {key} in {v}"))
        .to_owned()
}

/// Builds a TL entity from its `to_dict()` form in the fixtures.
fn entity(v: &Value) -> MessageEntity {
    let offset = int32(v, "offset");
    let length = int32(v, "length");
    match v["_"].as_str().unwrap() {
        "MessageEntityBold" => {
            MessageEntity::Bold(Box::new(types::MessageEntityBold { offset, length }))
        }
        "MessageEntityItalic" => {
            MessageEntity::Italic(Box::new(types::MessageEntityItalic { offset, length }))
        }
        "MessageEntityCode" => {
            MessageEntity::Code(Box::new(types::MessageEntityCode { offset, length }))
        }
        "MessageEntityPre" => MessageEntity::Pre(Box::new(types::MessageEntityPre {
            offset,
            length,
            language: string(v, "language"),
        })),
        "MessageEntityTextUrl" => MessageEntity::TextUrl(Box::new(types::MessageEntityTextUrl {
            offset,
            length,
            url: string(v, "url"),
        })),
        "MessageEntityMentionName" => {
            MessageEntity::MentionName(Box::new(types::MessageEntityMentionName {
                offset,
                length,
                user_id: int(v, "user_id"),
            }))
        }
        "InputMessageEntityMentionName" => {
            let user = &v["user_id"];
            MessageEntity::InputMessageEntityMentionName(Box::new(
                types::InputMessageEntityMentionName {
                    offset,
                    length,
                    user_id: InputUser::InputUser(Box::new(types::InputUser {
                        user_id: int(user, "user_id"),
                        access_hash: int(user, "access_hash"),
                    })),
                },
            ))
        }
        "MessageEntityUnderline" => {
            MessageEntity::Underline(Box::new(types::MessageEntityUnderline { offset, length }))
        }
        "MessageEntityStrike" => {
            MessageEntity::Strike(Box::new(types::MessageEntityStrike { offset, length }))
        }
        "MessageEntityBlockquote" => {
            MessageEntity::Blockquote(Box::new(types::MessageEntityBlockquote {
                collapsed: v["collapsed"].as_bool().unwrap_or(false),
                offset,
                length,
            }))
        }
        "MessageEntityCustomEmoji" => {
            MessageEntity::CustomEmoji(Box::new(types::MessageEntityCustomEmoji {
                offset,
                length,
                document_id: int(v, "document_id"),
            }))
        }
        "MessageEntityUrl" => {
            MessageEntity::Url(Box::new(types::MessageEntityUrl { offset, length }))
        }
        "MessageEntityEmail" => {
            MessageEntity::Email(Box::new(types::MessageEntityEmail { offset, length }))
        }
        "MessageEntitySpoiler" => {
            MessageEntity::Spoiler(Box::new(types::MessageEntitySpoiler { offset, length }))
        }
        "MessageEntityHashtag" => {
            MessageEntity::Hashtag(Box::new(types::MessageEntityHashtag { offset, length }))
        }
        "MessageEntityMention" => {
            MessageEntity::Mention(Box::new(types::MessageEntityMention { offset, length }))
        }
        "MessageEntityBotCommand" => {
            MessageEntity::BotCommand(Box::new(types::MessageEntityBotCommand { offset, length }))
        }
        "MessageEntityCashtag" => {
            MessageEntity::Cashtag(Box::new(types::MessageEntityCashtag { offset, length }))
        }
        "MessageEntityPhone" => {
            MessageEntity::Phone(Box::new(types::MessageEntityPhone { offset, length }))
        }
        "MessageEntityBankCard" => {
            MessageEntity::BankCard(Box::new(types::MessageEntityBankCard { offset, length }))
        }
        other => panic!("unknown entity type {other}"),
    }
}

fn entities(v: &Value) -> Vec<MessageEntity> {
    v.as_array().unwrap().iter().map(entity).collect()
}

/// Error label the fixtures use for each HTML error.
fn raises(e: HtmlError) -> &'static str {
    match e {
        HtmlError::HrefWithoutValue => "AttributeError",
        HtmlError::CodeClassWithoutValue | HtmlError::EmojiIdWithoutValue => "TypeError",
        HtmlError::NumericReferenceTooLong => "ValueError",
        HtmlError::EmojiIdOutOfRange => "OutOfRange",
    }
}

fn check_parse(
    file: &str,
    parse: impl Fn(&str) -> Result<(String, Vec<MessageEntity>), HtmlError>,
    unparse: impl Fn(&str, &[MessageEntity]) -> String,
) {
    let cases = load(file);
    assert!(cases.len() > 300, "{file}: only {} cases", cases.len());
    let mut failures = String::new();
    for case in &cases {
        let input = string(case, "input");
        let got = parse(&input);
        if let Some(err) = case["error"].as_str() {
            if got.as_ref().err().map(|e| raises(*e)) != Some(err) {
                writeln!(failures, "{input:?}: expected {err}, got {got:?}").unwrap();
            }
            continue;
        }
        let Ok((text, ents)) = got else {
            writeln!(failures, "{input:?}: unexpected {got:?}").unwrap();
            continue;
        };
        let want_text = string(case, "text");
        let want_ents = entities(&case["entities"]);
        if text != want_text || ents != want_ents {
            writeln!(
                failures,
                "{input:?}:\n  got  {text:?} {ents:?}\n  want {want_text:?} {want_ents:?}"
            )
            .unwrap();
            continue;
        }
        let round = unparse(&text, &ents);
        let want_round = string(case, "roundtrip_output");
        if round != want_round {
            writeln!(
                failures,
                "{input:?} round trip:\n  got  {round:?}\n  want {want_round:?}"
            )
            .unwrap();
        }
    }
    assert!(failures.is_empty(), "{file}:\n{failures}");
}

fn check_unparse(file: &str, unparse: impl Fn(&str, &[MessageEntity]) -> String) {
    let cases = load(file);
    assert!(cases.len() > 300, "{file}: only {} cases", cases.len());
    let mut failures = String::new();
    for case in &cases {
        let text = string(case, "text");
        let ents = entities(&case["entities"]);
        let got = unparse(&text, &ents);
        let want = string(case, "output");
        if got != want {
            writeln!(
                failures,
                "{text:?} {ents:?}:\n  got  {got:?}\n  want {want:?}"
            )
            .unwrap();
        }
    }
    assert!(failures.is_empty(), "{file}:\n{failures}");
}

#[test]
fn markdown_parse_matches_fixtures() {
    check_parse(
        "markdown_parse.json",
        |s| Ok(markdown::parse(s)),
        markdown::unparse,
    );
}

#[test]
fn markdown_unparse_matches_fixtures() {
    check_unparse("markdown_unparse.json", markdown::unparse);
}

#[test]
fn html_parse_matches_fixtures() {
    check_parse("html_parse.json", html::parse, html::unparse);
}

#[test]
fn html_unparse_matches_fixtures() {
    check_unparse("html_unparse.json", html::unparse);
}

fn expected_text_entity(v: &Value) -> TextEntity {
    if v["_"] != "InputMessageEntityMentionName" {
        return TextEntity::Entity(entity(v));
    }
    // The fixture records which user the mention should be resolved to.
    let pending = &v["user_id"];
    let target = match pending["pending"].as_str().unwrap() {
        "user_id" => MentionTarget::UserId(pending["value"].as_i64().unwrap()),
        _ => MentionTarget::Reference(string(pending, "value")),
    };
    TextEntity::Mention(PendingMention {
        offset: int32(v, "offset"),
        length: int32(v, "length"),
        target,
    })
}

#[test]
fn parse_message_text_matches_fixtures() {
    let cases = load("parse_message_text.json");
    let mut failures = String::new();
    for case in &cases {
        let mode = case["mode"].as_str();
        let input = string(case, "input");
        let sanitized = sanitize_parse_mode(mode);
        if case.get("sanitize_error").is_some() {
            if sanitized.is_ok() {
                writeln!(failures, "{mode:?}: expected an unknown parse mode").unwrap();
            }
            continue;
        }
        let Ok(sanitized) = sanitized else {
            writeln!(failures, "{mode:?}: unexpected {sanitized:?}").unwrap();
            continue;
        };
        let want_mode = match case["sanitized"].as_str() {
            Some("markdown") => Some(ParseMode::Markdown),
            Some("html") => Some(ParseMode::Html),
            _ => None,
        };
        if sanitized != want_mode {
            writeln!(failures, "{mode:?}: got {sanitized:?}, want {want_mode:?}").unwrap();
            continue;
        }
        let got = parse_message_text(&input, sanitized);
        if let Some(err) = case["error"].as_str() {
            let ok = match &got {
                Err(TextError::Empty) => {
                    err == "ValueError" && case["error_message"] == "Failed to parse message"
                }
                Err(TextError::MentionIdTooLong) => err == "ValueError",
                Err(TextError::Html(e)) => raises(*e) == err,
                Ok(_) => false,
            };
            if !ok {
                writeln!(failures, "{mode:?} {input:?}: expected {err}, got {got:?}").unwrap();
            }
            continue;
        }
        let Ok(got) = got else {
            writeln!(failures, "{mode:?} {input:?}: unexpected {got:?}").unwrap();
            continue;
        };
        let want_ents: Vec<TextEntity> = case["entities"]
            .as_array()
            .unwrap()
            .iter()
            .map(expected_text_entity)
            .collect();
        if got.text != string(case, "text") || got.entities != want_ents {
            writeln!(
                failures,
                "{mode:?} {input:?}:\n  got  {got:?}\n  want {case}"
            )
            .unwrap();
        }
    }
    assert!(failures.is_empty(), "parse_message_text.json:\n{failures}");
}

#[test]
fn utf16_offsets_for_astral_text() {
    let (text, ents) = markdown::parse("\u{1F600} **b**");
    assert_eq!(text, "\u{1F600} b");
    assert_eq!(
        ents,
        vec![MessageEntity::Bold(Box::new(types::MessageEntityBold {
            offset: 3,
            length: 1
        }))]
    );
}

#[test]
fn pending_mention_becomes_input_entity() {
    let parsed = parse_message_text("[Ali](tg://user?id=42)", Some(ParseMode::Markdown)).unwrap();
    let [TextEntity::Mention(m)] = parsed.entities.as_slice() else {
        panic!("expected one mention, got {parsed:?}");
    };
    assert_eq!(m.target, MentionTarget::UserId(42));
    let user = InputUser::InputUser(Box::new(types::InputUser {
        user_id: 42,
        access_hash: 7,
    }));
    let MessageEntity::InputMessageEntityMentionName(e) = m.clone().into_entity(user) else {
        panic!("wrong entity type");
    };
    assert_eq!((e.offset, e.length), (0, 3));
}

fn markup_string() -> impl Strategy<Value = String> {
    let fragment = prop_oneof![
        3 => any::<char>().prop_map(String::from),
        2 => prop::sample::select(vec![
            "**", "__", "~~", "`", "```", "[", "]", "(", ")", "](", "<", ">", "</", "/>", "<!--",
            "-->", "<!", "<?", "&", ";", "&amp;", "&#", "&#x", "=", "\"", "'", " ", "\n",
            "<b>", "</b>", "<a href=", "<a href=\"x\">", "</a>", "<pre>", "<code class=",
            "<tg-emoji emoji-id=", "</tg-emoji>", "<script>", "</script>", "<textarea>",
            "<plaintext>", "mailto:", "tg://user?id=", "\u{1F600}", "\u{a0}", "1",
        ])
        .prop_map(str::to_owned),
    ];
    prop::collection::vec(fragment, 0..48).prop_map(|parts| parts.concat())
}

fn arbitrary_entity() -> impl Strategy<Value = MessageEntity> {
    (
        0usize..14,
        -8i32..64,
        -8i32..64,
        any::<i64>(),
        any::<String>(),
    )
        .prop_map(|(kind, offset, length, id, s)| {
            let e = types::MessageEntityBold { offset, length };
            match kind {
                0 => MessageEntity::Bold(Box::new(e)),
                1 => MessageEntity::Italic(Box::new(types::MessageEntityItalic { offset, length })),
                2 => MessageEntity::Code(Box::new(types::MessageEntityCode { offset, length })),
                3 => MessageEntity::Pre(Box::new(types::MessageEntityPre {
                    offset,
                    length,
                    language: s,
                })),
                4 => MessageEntity::TextUrl(Box::new(types::MessageEntityTextUrl {
                    offset,
                    length,
                    url: s,
                })),
                5 => MessageEntity::MentionName(Box::new(types::MessageEntityMentionName {
                    offset,
                    length,
                    user_id: id,
                })),
                6 => MessageEntity::Underline(Box::new(types::MessageEntityUnderline {
                    offset,
                    length,
                })),
                7 => MessageEntity::Strike(Box::new(types::MessageEntityStrike { offset, length })),
                8 => MessageEntity::Blockquote(Box::new(types::MessageEntityBlockquote {
                    collapsed: id % 2 == 0,
                    offset,
                    length,
                })),
                9 => MessageEntity::CustomEmoji(Box::new(types::MessageEntityCustomEmoji {
                    offset,
                    length,
                    document_id: id,
                })),
                10 => MessageEntity::Url(Box::new(types::MessageEntityUrl { offset, length })),
                11 => MessageEntity::Email(Box::new(types::MessageEntityEmail { offset, length })),
                12 => {
                    MessageEntity::Spoiler(Box::new(types::MessageEntitySpoiler { offset, length }))
                }
                _ => MessageEntity::Bold(Box::new(types::MessageEntityBold {
                    offset: i32::MAX.saturating_sub(offset),
                    length: i32::MIN.saturating_add(length.saturating_abs()),
                })),
            }
        })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn parse_never_panics(s in markup_string()) {
        let (text, ents) = markdown::parse(&s);
        let _ = markdown::unparse(&text, &ents);
        if let Ok((text, ents)) = html::parse(&s) {
            let _ = html::unparse(&text, &ents);
        }
        let _ = parse_message_text(&s, Some(ParseMode::Markdown));
        let _ = parse_message_text(&s, Some(ParseMode::Html));
    }

    #[test]
    fn parse_never_panics_on_any_string(s in any::<String>()) {
        let _ = markdown::parse(&s);
        let _ = html::parse(&s);
    }

    #[test]
    fn unparse_never_panics(text in markup_string(), ents in prop::collection::vec(arbitrary_entity(), 0..8)) {
        let _ = markdown::unparse(&text, &ents);
        let _ = html::unparse(&text, &ents);
    }
}
