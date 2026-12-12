//! Checks the text and number rules against a fixed table of expected answers in
//! `tests/golden/core_golden.json`.

use crate::peer_text::{ParsedUsername, parse_phone, parse_username};
use crate::sanitize::{sanitize_name_with, sanitize_user_content};
use crate::strconv::{self, WideInt};
use crate::time::parse_isoformat;
use crate::unicode;
use serde_json::Value;

fn golden() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/core_golden.json");
    let text = std::fs::read_to_string(path).expect("golden file");
    serde_json::from_str(&text).expect("golden JSON")
}

fn cases<'a>(data: &'a Value, key: &str) -> &'a [Value] {
    let list = data[key].as_array().expect("golden section");
    assert!(list.len() > 100, "golden section {key} is too small");
    list
}

fn s(v: &Value) -> &str {
    v.as_str().expect("string")
}

fn check_all(failures: &[String], what: &str) {
    assert!(
        failures.is_empty(),
        "{} {what} mismatches, first: {:#?}",
        failures.len(),
        &failures[..failures.len().min(10)]
    );
}

#[test]
fn fromisoformat() {
    let data = golden();
    let mut failures = Vec::new();
    for case in cases(&data, "fromisoformat") {
        let input = s(&case[0]);
        let want = case[1].as_str();
        let got = parse_isoformat(input).map(|(dt, aware)| {
            let iso = dt.isoformat();
            if aware {
                iso
            } else {
                iso.trim_end_matches("+00:00").to_owned()
            }
        });
        if got.as_deref() != want {
            failures.push(format!("{input:?}: want {want:?}, got {got:?}"));
        }
    }
    check_all(&failures, "fromisoformat");
}

#[test]
fn int_and_float_parsing() {
    let data = golden();
    let mut failures = Vec::new();
    for case in cases(&data, "int") {
        let input = s(&case[0]);
        let got = strconv::parse_int(input).map(|v: WideInt| v.to_string());
        if got.as_deref() != case[1].as_str() {
            failures.push(format!("int({input:?}): want {:?}, got {got:?}", case[1]));
        }
    }
    for case in cases(&data, "float") {
        let input = s(&case[0]);
        let got = strconv::parse_float(input).map(strconv::float_repr);
        if got.as_deref() != case[1].as_str() {
            failures.push(format!("float({input:?}): want {:?}, got {got:?}", case[1]));
        }
    }
    check_all(&failures, "number parsing");
}

#[test]
fn float_formatting() {
    let data = golden();
    let mut failures = Vec::new();
    for case in cases(&data, "float_format") {
        let bits = u64::from_str_radix(s(&case[0]), 16).expect("hex bits");
        let x = f64::from_bits(bits);
        let got = [
            strconv::float_repr(x),
            strconv::format_g(x),
            strconv::format_fixed(x, 0),
            strconv::format_fixed(x, 1),
            strconv::format_general(x, 3),
        ];
        for (i, value) in got.iter().enumerate() {
            let want = s(&case[i + 1]);
            if value != want {
                failures.push(format!("{x:e} format #{i}: want {want:?}, got {value:?}"));
            }
        }
    }
    check_all(&failures, "float formatting");
}

#[test]
fn sanitize_rules() {
    let data = golden();
    let mut failures = Vec::new();
    for case in cases(&data, "sanitize") {
        let input = s(&case[0]);
        let max = usize::try_from(case[1].as_u64().expect("max")).expect("usize");
        let got = [
            sanitize_user_content(Some(input), max, false),
            sanitize_user_content(Some(input), max, true),
            sanitize_name_with(Some(input), max),
        ];
        for (i, value) in got.iter().enumerate() {
            let want = s(&case[i + 2]);
            if value != want {
                failures.push(format!(
                    "{input:?}/{max} #{i}: want {want:?}, got {value:?}"
                ));
            }
        }
    }
    check_all(&failures, "sanitize");
}

#[test]
fn case_mapping_and_nfc() {
    let data = golden();
    let mut failures = Vec::new();
    for case in cases(&data, "case") {
        let input = s(&case[0]);
        let got = [
            strconv::lower(input),
            strconv::upper(input),
            strconv::casefold(input),
            unicode::nfc(input),
        ];
        for (i, value) in got.iter().enumerate() {
            let want = s(&case[i + 1]);
            if value != want {
                failures.push(format!("{input:?} #{i}: want {want:?}, got {value:?}"));
            }
        }
    }
    check_all(&failures, "case mapping");
}

#[test]
fn peer_parsers() {
    let data = golden();
    let mut failures = Vec::new();
    for case in cases(&data, "parse_username") {
        let input = s(&case[0]);
        let want = match (case[1].as_str(), case[2].as_bool()) {
            (Some(hash), Some(true)) => ParsedUsername::Invite(hash.to_owned()),
            (Some(name), _) => ParsedUsername::Username(name.to_owned()),
            (None, _) => ParsedUsername::Invalid,
        };
        let got = parse_username(input);
        if got != want {
            failures.push(format!("{input:?}: want {want:?}, got {got:?}"));
        }
    }
    for case in cases(&data, "parse_phone") {
        let input = s(&case[0]);
        let got = parse_phone(input);
        if got.as_deref() != case[1].as_str() {
            failures.push(format!("phone {input:?}: want {:?}, got {got:?}", case[1]));
        }
    }
    check_all(&failures, "peer parser");
}
