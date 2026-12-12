//! Byte and `str()` checks against recorded objects (`fixtures/tl/objects.json`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use serde_json::Value;

fn fixtures() -> Vec<Value> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/tl/objects.json"
    );
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    v["objects"].as_array().unwrap().clone()
}

#[test]
fn types_roundtrip_and_match_recorded_str() {
    let mut checked = 0;
    let mut failures = Vec::new();
    for o in fixtures() {
        if o["kind"] != "type" {
            continue;
        }
        let name = o["name"].as_str().unwrap();
        let bytes = hex::decode(o["bytes_hex"].as_str().unwrap()).unwrap();
        let Some(res) = tl_api::decode_any(&bytes).or_else(|| tl_api::mtproto::decode_any(&bytes))
        else {
            failures.push(format!("{name}: unknown constructor"));
            continue;
        };
        let (value, reser) = match res {
            Ok(x) => x,
            Err(e) => {
                failures.push(format!("{name}: decode error {e}"));
                continue;
            }
        };
        if reser != bytes {
            failures.push(format!("{name}: re-serialised bytes differ"));
        }
        // Built objects show `true` flags as None; parsed ones as False. Compare the parsed form
        // only when the recorded round trip kept to_dict equal.
        if o["roundtrip"]["to_dict_equal"] == true {
            let want = o["str_form"].as_str().unwrap();
            if value.pretty() != want {
                failures.push(format!(
                    "{name}: str differs\n  want {want}\n  got  {}",
                    value.pretty()
                ));
            }
            let want = o["stringify_form"].as_str().unwrap();
            if value.stringify() != want {
                failures.push(format!("{name}: stringify differs"));
            }
        }
        checked += 1;
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(checked > 50, "only {checked} fixtures checked");
}
