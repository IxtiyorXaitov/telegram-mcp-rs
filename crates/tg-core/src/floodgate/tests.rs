use std::sync::Arc;

use super::*;

fn floodgate(enabled: bool) -> (Floodgate, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(1000.0));
    (
        Floodgate::with_sources(enabled, clock.clone(), Box::new(NoJitter)),
        clock,
    )
}

#[test]
fn golden_rate_limited_messages() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/floodgate_messages.json"
    );
    let text = std::fs::read_to_string(path).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let cases = v["cases"].as_array().unwrap();
    assert!(cases.len() > 200);
    for case in cases {
        let tool = case["tool"].as_str().unwrap();
        let seconds = case["seconds"].as_f64().unwrap();
        assert_eq!(
            rate_limited_message(tool, seconds),
            case["message"].as_str().unwrap(),
            "{tool} {seconds}"
        );
    }
}

#[test]
fn message_shape() {
    let m = rate_limited_message("fake_tool", 25.0);
    assert!(m.contains("Rate limit exceeded (FloodGate)"));
    assert!(m.contains("Do NOT retry immediately"));
    assert!(m.contains("FLOODGATE-ERR-"));
    assert!(m.contains("25 seconds"));
    assert!(rate_limited_message("fake_tool", 300.0).contains("5.0 minutes"));
}

#[test]
fn env_toggle() {
    for off in ["0", "false", " NO ", "off", "Off"] {
        assert!(!floodgate_enabled_from_env(Some(off)), "{off}");
    }
    for on in ["", "1", "true", "yes", "on", " ON ", "maybe"] {
        assert!(floodgate_enabled_from_env(Some(on)), "{on}");
    }
    assert!(floodgate_enabled_from_env(None));
}

#[test]
fn category_mapping_covers_the_hot_tools() {
    assert_eq!(category_for_tool("send_message"), "send");
    assert_eq!(category_for_tool("get_history"), "history");
    assert_eq!(category_for_tool("ban_user"), "admin_action");
    assert_eq!(category_for_tool("leave_chat"), "channel_lifecycle");
    assert_eq!(category_for_tool("get_chats"), "default");
    assert_eq!(category_for_tool("resolve_username"), "resolve_guard");
    assert_eq!(category_for_tool("post_story"), "send");
    assert_eq!(category_for_tool("get_stories"), "history");
    assert_eq!(category_for_tool("send_location"), "send");
    assert_eq!(category_for_tool("get_unread_mentions"), "history");
    assert_eq!(category_for_tool("join_folder_invite"), "channel_lifecycle");
    assert_eq!(category_for_tool("terminate_session"), "admin_action");
    assert_eq!(category_for_tool("not_a_tool"), "default");
    let table = tool_categories();
    assert_eq!(table.len(), 109);
    assert!(
        table.windows(2).all(|w| w[0].0 < w[1].0),
        "table must stay sorted"
    );
    for (tool, category) in table {
        assert_eq!(category_for_tool(tool), *category);
    }
}

#[test]
fn disabled_floodgate_lets_everything_through() {
    let (mut fg, _) = floodgate(false);
    assert!(!fg.enabled());
    for _ in 0..100 {
        assert_eq!(fg.defer("get_history", "main"), None);
    }
    fg.report_flood("send_message", Some("main"), 9999.0, true);
    assert_eq!(fg.defer("send_message", "main"), None);
    assert_eq!(fg.check_resolve_guard(Some("main")), Ok(()));
    assert_eq!(fg.budget_admission(Some("main"), "history"), None);
}

#[test]
fn shipped_history_bucket_defers_call_25() {
    let (mut fg, _) = floodgate(true);
    for _ in 0..24 {
        assert_eq!(fg.admit("get_history", "main"), None);
        fg.settle("get_history", Some("main"), false);
    }
    let reply = fg.admit("get_history", "main").unwrap();
    assert!(reply.contains("Rate limit exceeded (FloodGate)"));
    assert!(reply.contains("30 seconds"));
}

#[test]
fn unknown_tool_takes_the_default_category() {
    let (mut fg, _) = floodgate(true);
    assert_eq!(fg.defer("not_a_tool", "main"), None);
    let snap = fg.gate_mut().unwrap().snapshot("main");
    let default = snap
        .categories
        .iter()
        .find(|(n, _)| n == "default")
        .unwrap();
    assert_eq!(default.1.used, 1);
}

#[test]
fn labels_are_canonical() {
    let (mut fg, _) = floodgate(true);
    assert_eq!(fg.defer("leave_chat", " My-Acct "), None);
    let snap = fg.gate_mut().unwrap().snapshot("my_acct");
    let lifecycle = snap
        .categories
        .iter()
        .find(|(n, _)| n == "channel_lifecycle")
        .unwrap();
    assert_eq!(lifecycle.1.used, 1);
}

#[test]
fn breaker_is_checked_before_the_gate() {
    let (mut fg, clock) = floodgate(true);
    for _ in 0..3 {
        fg.report_flood("send_message", Some("main"), 30.0, false);
    }
    let d = fg.defer("send_message", "main").unwrap();
    assert!(d.suspended);
    assert_eq!(d.seconds, 300.0);
    // A suspension burns no gate slot.
    let used = |fg: &mut Floodgate| {
        let snap = fg.gate_mut().unwrap().snapshot("main");
        snap.categories
            .iter()
            .find(|(n, _)| n == "send")
            .unwrap()
            .1
            .used
    };
    assert_eq!(used(&mut fg), 0);
    // Still suspended after the first refusal.
    assert!(
        fg.admit("send_message", "main")
            .unwrap()
            .contains("5.0 minutes")
    );
    assert!(fg.admit("send_message", "main").is_some());
    clock.advance(301.0);
    // The trial is granted and settled as a success, which closes the breaker.
    assert_eq!(fg.defer("send_message", "main"), None);
    fg.settle("send_message", Some("main"), false);
    assert_eq!(fg.defer("send_message", "main"), None);
    assert_eq!(used(&mut fg), 2);
}

#[test]
fn floodwait_completion_keeps_the_recorded_flood() {
    let (mut fg, clock) = floodgate(true);
    for _ in 0..3 {
        fg.report_flood("flooded_tool", Some("main"), 10.0, false);
    }
    clock.advance(301.0);
    assert_eq!(fg.defer("flooded_tool", "main"), None);
    // The trial flooded again: settle(flooded=true) must not close the breaker.
    fg.report_flood("flooded_tool", Some("main"), 10.0, false);
    fg.settle("flooded_tool", Some("main"), true);
    assert!(fg.defer("flooded_tool", "main").unwrap().suspended);
}

#[test]
fn gate_deferral_releases_a_granted_trial() {
    let (mut fg, clock) = floodgate(true);
    // Fill the admin_action bucket, then trip the breaker for the same tool.
    for _ in 0..10 {
        assert_eq!(fg.admit("ban_user", "main"), None);
        fg.settle("ban_user", Some("main"), false);
    }
    for _ in 0..3 {
        fg.report_flood("ban_user", Some("main"), 5.0, false);
    }
    clock.advance(30.0);
    assert!(fg.defer("ban_user", "main").unwrap().suspended);
    clock.advance(271.0);
    // The cooldown is over, so the next call is granted the trial. Fill the bucket first so
    // that trial meets a gate deferral instead of running.
    for _ in 0..10 {
        fg.gate_mut()
            .unwrap()
            .try_acquire("main", "admin_action", 1, None)
            .unwrap();
    }
    let reply = fg.admit("ban_user", "main").unwrap();
    assert!(reply.contains("FloodGate"));
    // The granted trial was released, so the breaker is closed again.
    assert_eq!(
        fg.breaker_mut().state("ban_user", "main"),
        BreakerState::Closed
    );
}

#[test]
fn report_without_account_is_ignored() {
    let (mut fg, _) = floodgate(true);
    fg.report_flood("send_message", None, 9999.0, true);
    fg.report_flood("send_message", Some(""), 9999.0, true);
    fg.settle("send_message", None, false);
    assert_eq!(fg.defer("send_message", "main"), None);
}

#[test]
fn resolve_username_flood_opens_both_breakers() {
    let (mut fg, _) = floodgate(true);
    fg.report_flood("list_messages", Some("main"), 26631.0, true);
    let b = fg.breaker_mut();
    let tool = b.check("list_messages", Some("main")).unwrap_err();
    let resolve = b.check("resolve_username", Some("main")).unwrap_err();
    assert!(tool.retry_after_sec > 26600.0);
    assert!(resolve.retry_after_sec > 26600.0);
    // The long wait also escalated the gate backoff.
    assert_eq!(
        fg.gate_mut().unwrap().snapshot("main").flood_multiplier,
        2.0
    );
}

#[test]
fn resolve_username_tool_charges_its_breaker_once() {
    let (mut fg, _) = floodgate(true);
    fg.report_flood("resolve_username", Some("main"), 30.0, true);
    fg.report_flood("resolve_username", Some("main"), 30.0, true);
    // Two transient floods stay below the threshold of three.
    assert!(
        fg.breaker_mut()
            .check("resolve_username", Some("main"))
            .is_ok()
    );
}

#[test]
fn resolve_guard_limits_uncached_lookups() {
    let (mut fg, clock) = floodgate(true);
    for _ in 0..20 {
        assert_eq!(fg.check_resolve_guard(Some("main")), Ok(()));
    }
    let err = fg.check_resolve_guard(Some("main")).unwrap_err();
    assert_eq!(err.category, "resolve_guard");
    assert_eq!(err.key, "main");
    assert_eq!(err.retry_after_sec, 60.0);
    assert_eq!(fg.check_resolve_guard(None), Ok(()));
    clock.advance(60.0);
    assert_eq!(fg.check_resolve_guard(Some("main")), Ok(()));
    // An open resolve_username breaker refuses before the bucket is consulted.
    fg.report_flood("resolve_username", Some("main"), 600.0, false);
    assert!(
        fg.check_resolve_guard(Some("main"))
            .unwrap_err()
            .is_suspension()
    );
}

#[test]
fn budget_admission_reserves_without_the_breaker() {
    let (mut fg, _) = floodgate(true);
    for _ in 0..3 {
        fg.report_flood("get_history", Some("main"), 5.0, false);
    }
    for _ in 0..24 {
        assert_eq!(fg.budget_admission(Some("Main"), "history"), Some(0.0));
    }
    assert_eq!(fg.budget_admission(Some("main"), "history"), Some(30.0));
    assert_eq!(fg.budget_admission(None, "history"), None);
}

#[test]
fn system_floodgate_builds() {
    let mut fg = Floodgate::new(true);
    assert!(fg.enabled());
    assert_eq!(fg.defer("send_message", "main"), None);
    assert!(format!("{fg:?}").contains("Floodgate"));
}

#[test]
fn fan_out_all_text() {
    let out = combine_fan_out::<()>(vec![
        AccountOutcome {
            label: "aaa".into(),
            output: ToolOutput::Text(rate_limited_message("t", 25.0)),
            failed: false,
        },
        AccountOutcome {
            label: "bbb".into(),
            output: ToolOutput::Text("ok".into()),
            failed: false,
        },
    ]);
    let FanOut::Text(text) = out else {
        panic!("expected text");
    };
    assert!(text.starts_with("[aaa]\nRate limit exceeded (FloodGate)"));
    assert!(text.ends_with("\n\n[bbb]\nok"));
}

#[test]
fn fan_out_all_failed_and_partial_failure() {
    let failed = |label: &str| AccountOutcome::<()> {
        label: label.into(),
        output: ToolOutput::Text(format!("{label} broke")),
        failed: true,
    };
    assert_eq!(
        combine_fan_out(vec![failed("a"), failed("b")]),
        FanOut::AllFailed("[a]\na broke\n\n[b]\nb broke".into())
    );
    let ok = AccountOutcome::<()> {
        label: "c".into(),
        output: ToolOutput::Text("fine".into()),
        failed: false,
    };
    assert_eq!(
        combine_fan_out(vec![failed("a"), ok]),
        FanOut::Text("[a]\na broke\n\n[c]\nfine".into())
    );
}

#[test]
fn fan_out_mixed_content() {
    let out = combine_fan_out(vec![
        AccountOutcome {
            label: "a".into(),
            output: ToolOutput::Items(vec![1, 2]),
            failed: false,
        },
        AccountOutcome {
            label: "b".into(),
            output: ToolOutput::Text("t".into()),
            failed: false,
        },
        AccountOutcome {
            label: "c".into(),
            output: ToolOutput::Item(3),
            failed: false,
        },
    ]);
    assert_eq!(
        out,
        FanOut::Items(vec![
            FanOutItem::Text("[a]".into()),
            FanOutItem::Item(1),
            FanOutItem::Item(2),
            FanOutItem::Text("[b]".into()),
            FanOutItem::Text("t".into()),
            FanOutItem::Text("[c]".into()),
            FanOutItem::Item(3),
        ])
    );
}
