use serde_json::{Value, json};

use super::*;

fn golden(name: &str) -> Value {
    let path = format!("{}/tests/golden/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn aliases_from(v: &Value) -> Aliases {
    records_from_json(v.as_object().unwrap())
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

#[test]
fn golden_text_tables() {
    let g = golden("aliases_text.json");
    for case in g["ratio"].as_array().unwrap() {
        let got = sequence_ratio(s(&case[0]), s(&case[1]));
        assert_eq!(crate::strconv::float_repr(got), s(&case[2]), "{case}");
    }
    for case in g["same_word"].as_array().unwrap() {
        assert_eq!(
            same_word(s(&case[0]), s(&case[1])),
            case[2].as_bool().unwrap(),
            "{case}"
        );
    }
    for case in g["alias_key"].as_array().unwrap() {
        assert_eq!(alias_key(s(&case[0])), s(&case[1]), "{case}");
    }
    for case in g["is_handle_like"].as_array().unwrap() {
        assert_eq!(
            is_handle_like(s(&case[0])),
            case[1].as_bool().unwrap(),
            "{case}"
        );
    }
}

#[test]
fn golden_payloads_and_loads() {
    let g = golden("aliases_payloads.json");
    for case in g["payloads"].as_array().unwrap() {
        let aliases = aliases_from(&case["file"]);
        let fuzzy = case["fuzzy"].as_bool().unwrap();
        let reference = s(&case["reference"]);
        let matched: Vec<&str> = match_aliases(reference, &aliases, fuzzy)
            .into_iter()
            .map(|(a, _)| a)
            .collect();
        let want: Vec<&str> = case["matches"].as_array().unwrap().iter().map(s).collect();
        assert_eq!(matched, want, "{reference}");
        let kind = if case["kind"] == "stale" {
            AskKind::Stale
        } else {
            AskKind::Unknown
        };
        let got = alias_ask_payload(reference, kind, case["stored_id"].as_i64(), &aliases, fuzzy);
        assert_eq!(got, s(&case["payload"]), "{reference}");
    }
    for case in g["loads"].as_array().unwrap() {
        let aliases = aliases_from(&case["file"]);
        let records: serde_json::Map<String, Value> = aliases
            .iter()
            .map(|(k, v)| (k.clone(), Value::Object(v.fields().clone())))
            .collect();
        // Compare as text so key order inside each row is checked too.
        assert_eq!(
            Value::Object(records).to_string(),
            case["records"].to_string(),
            "{}",
            case["file"]
        );
        assert_eq!(
            crate::json::dumps_indent2(&Value::Object(records_to_json(&aliases))).unwrap(),
            s(&case["saved"])
        );
    }
}

fn saved(v: &Value) -> Aliases {
    aliases_from(v)
}

#[test]
fn apply_alias_exact_only() {
    let a = saved(&json!({"андрей": 12345}));
    for q in ["андрей", "Андрей", "@андрей", " андрей "] {
        assert_eq!(apply_alias(q, &a), Some(12345));
    }
    assert_eq!(apply_alias("bob", &a), None);

    let a = saved(&json!({"андрей бекендер": {"id": 111, "name": "Андрей"}}));
    for q in ["Андрею бекендеру", "бекендер андрей", "бекендеру"]
    {
        assert_eq!(apply_alias(q, &a), None);
        let m: Vec<&str> = match_aliases(q, &a, true)
            .into_iter()
            .map(|x| x.0)
            .collect();
        assert_eq!(m, ["андрей бекендер"]);
    }
    assert_eq!(apply_alias("андрей бекендер", &a), Some(111));

    assert_eq!(apply_alias("Лена", &saved(&json!({"леня": 222}))), None);
    assert_eq!(apply_alias("Иванов", &saved(&json!({"иван": 100}))), None);
    assert_eq!(apply_alias("макс", &saved(&json!({"максим": 777}))), None);
}

#[test]
fn matching_rules() {
    let a = saved(&json!({"андрей": {"id": 111, "name": "Андрей Петров"}}));
    assert_eq!(apply_alias("андрей андреев", &a), None);
    assert_eq!(match_aliases("андрей андреев", &a, true).len(), 0);

    let a = saved(&json!({"чикичев игорь": 719_969_066}));
    assert_eq!(apply_alias("игорь смирнов", &a), None);

    let a = saved(&json!({"андрей бекендер": 111, "андрей смирнов": 222}));
    assert_eq!(apply_alias("андрей", &a), None);
    assert_eq!(match_aliases("андрей", &a, true).len(), 2);
    assert_eq!(match_aliases("андрей", &a, false).len(), 0);
    assert_eq!(match_aliases("", &a, true).len(), 0);

    let a = saved(&json!({"артем js": 809_133_446, "me": 555, "artemis": 556}));
    for q in ["artemis", "@artemis", "me", "+79990000000"] {
        assert_eq!(apply_alias(q, &a), None);
    }
    assert_eq!(match_aliases("@artemis", &a, true).len(), 1); // exact key still listed
}

#[test]
fn payload_kinds() {
    let a = saved(&json!({"леня": {"id": 222, "name": "Леонид"}}));
    let p: Value =
        serde_json::from_str(&alias_ask_payload("Лена", AskKind::Unknown, None, &a, true)).unwrap();
    assert_eq!(p["error"], "confirm_contact");
    assert_eq!(
        p["candidates"],
        json!([{"alias": "леня", "id": 222, "name": "Леонид"}])
    );
    assert!(s(&p["instruction"]).contains("do NOT"));

    let a = saved(&json!({"андрей бекендер": {"id": 111}, "бекендер": {"id": 111}}));
    let p: Value = serde_json::from_str(&alias_ask_payload(
        "бекендеру",
        AskKind::Unknown,
        None,
        &a,
        true,
    ))
    .unwrap();
    assert_eq!(p["error"], "confirm_contact");

    let a = saved(&json!({"андрей бекендер": 111, "андрей смирнов": 222}));
    let p: Value = serde_json::from_str(&alias_ask_payload(
        "андрей",
        AskKind::Unknown,
        None,
        &a,
        true,
    ))
    .unwrap();
    assert_eq!(p["error"], "ambiguous_contact");
    assert!(s(&p["instruction"]).contains("which one"));

    let p: Value =
        serde_json::from_str(&alias_ask_payload("x", AskKind::Stale, None, &a, true)).unwrap();
    assert!(s(&p["instruction"]).contains("(id None)"));
}

#[test]
fn wording_and_failures() {
    let r = AliasRef {
        id: 111,
        wording: "андрею бекендеру".into(),
    };
    assert_eq!(
        alias_wording(Reference::Alias(&r)),
        Some("андрею бекендеру")
    );
    let empty = AliasRef {
        id: 1,
        wording: String::new(),
    };
    assert_eq!(alias_wording(Reference::Alias(&empty)), None);
    assert_eq!(
        alias_wording(Reference::Text("андрей бекендер")),
        Some("андрей бекендер")
    );
    assert_eq!(alias_wording(Reference::Text("@artemis")), None);
    assert_eq!(alias_wording(Reference::Id(12345)), None);

    let a = saved(&json!({"мертвый контакт": {"id": 999, "name": "Gone"}}));
    let dead = AliasRef {
        id: 999,
        wording: "мертвому контакту".into(),
    };
    let err = alias_failure(Reference::Alias(&dead), Reference::Alias(&dead), &a, true).unwrap();
    let p: Value = serde_json::from_str(&err.to_string()).unwrap();
    assert_eq!(p["error"], "stale_contact");
    assert_eq!(p["reference"], "мертвому контакту");
    assert!(s(&p["instruction"]).contains("(id 999)"));

    let err = alias_failure(
        Reference::Text("кто-то"),
        Reference::Text("кто-то"),
        &a,
        true,
    );
    let p: Value = serde_json::from_str(&err.unwrap().payload).unwrap();
    assert_eq!(p["error"], "unknown_contact");

    let err = alias_failure(Reference::Text("кто-то"), Reference::Id(5), &a, true).unwrap();
    assert!(err.payload.contains("stale_contact"));
    assert!(
        alias_failure(
            Reference::Text("@artemis"),
            Reference::Text("@artemis"),
            &a,
            true
        )
        .is_none()
    );
}

#[test]
fn fuzzy_switch() {
    assert!(fuzzy_aliases_enabled(None));
    for v in ["1", " TRUE ", "yes", "On"] {
        assert!(fuzzy_aliases_enabled(Some(v)), "{v}");
    }
    for v in ["0", "", "false", "nope"] {
        assert!(!fuzzy_aliases_enabled(Some(v)), "{v}");
    }
}
