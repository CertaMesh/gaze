//! Slack and Discord user mentions. IDs and display names are invented.
use gaze::{DictionaryBundle, LocaleTag, SafetyNetPolicy, Scope, Session};
use gaze_assembly::CorePipelineConfig;

/// The username spans of `raw` under the default `core` bundle, after a strict restore round trip.
fn usernames(raw: &str) -> Vec<String> {
    clean_and_usernames(raw).1
}

fn clean_and_usernames(raw: &str) -> (String, Vec<String>) {
    clean_turn(&Session::new(Scope::Ephemeral).unwrap(), raw).unwrap()
}

fn clean_turn(session: &Session, raw: &str) -> gaze::Result<(String, Vec<String>)> {
    let core = CorePipelineConfig::new()
        .with_locale(&[LocaleTag::parse("en-US").unwrap()])
        .build()
        .unwrap();
    let (clean, spans, _, _) = core
        .pipeline()
        .clean_text_with_safety_net_policy_detect_context_and_protection_trace(
            session,
            raw,
            &[LocaleTag::Global, LocaleTag::parse("en-US").unwrap()],
            &DictionaryBundle::default(),
            SafetyNetPolicy::default(),
        )?;
    let gaze::CleanDocument::Text(clean) = clean else {
        panic!("text")
    };
    assert_eq!(
        core.pipeline()
            .restore_strict_text(session, &clean)
            .unwrap(),
        raw
    );
    let usernames = spans
        .iter()
        .filter(|span| matches!(&span.class, gaze::PiiClass::Username))
        .map(|span| raw[span.raw_span.clone()].to_string())
        .collect();
    Ok((clean, usernames))
}

#[test]
fn a_display_name_does_not_erase_passport_repeat_evidence() {
    for suffix in [" Again: AB1234567", ""] {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let raw = format!("<@U07RW7V7TU|passport AB1234567>{suffix}");
        let (clean, _) = clean_turn(&session, &raw).unwrap();
        assert!(!clean.contains("U07RW7V7TU"));
        assert!(!clean.contains("AB1234567"), "{clean}");
        let (later, _) = clean_turn(&session, "Again: AB1234567").unwrap();
        assert!(!later.contains("AB1234567"), "{later}");
    }
}

#[test]
fn split_display_name_fragments_do_not_seed_repeats() {
    for literal in ["null", "true", "false"] {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let raw = format!(
            r#"{{"text":"<@U07RW7V7TU|passport AB1234567 {literal}>","result":{literal}}}"#
        );
        let (clean, _) = clean_turn(&session, &raw).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&clean).unwrap();
        assert_eq!(parsed["result"].to_string(), literal);
        assert!(!parsed["text"].as_str().unwrap().contains(literal));
        assert!(!clean.contains("AB1234567"));
        assert!(!clean.contains("U07RW7V7TU"));
        let later = format!(r#"{{"result":{literal},"label":"{literal}"}}"#);
        assert_eq!(clean_turn(&session, &later).unwrap().0, later);
    }
}

#[test]
fn swept_alias_cannot_start_or_end_mid_escape() {
    let session = Session::new(Scope::Ephemeral).unwrap();
    let seed = r#"<@U07RW7V7TU|abc\>"#;
    assert_eq!(
        clean_turn(&session, seed).unwrap().1,
        [r#"U07RW7V7TU|abc\"#]
    );
    assert_eq!(
        clean_turn(&session, "<@U1234ABC|ok>").unwrap().1,
        ["U1234ABC|ok"]
    );
    for raw in [
        r#"{"text":"U07RW7V7TU|abc\\!"}"#,
        r#"log {"text":"U07RW7V7TU|abc\u0021"}"#,
        r#"{"text":"\u1234ABC|ok"}"#,
        r#""U07RW7V7TU|abc\\!""#,
    ] {
        let error = clean_turn(&session, raw).unwrap_err();
        assert!(matches!(
            error,
            gaze::Error::Protection(gaze::ProtectionError::Untransformable {
                reason: gaze::UntransformableReason::NoSafeRendering,
                ..
            })
        ));
    }
}

#[test]
fn prefixed_json_islands_keep_source_leaf_boundaries() {
    let raw = r#"tool result: {"note":"＂","a":"<@U07RW7V7TU|abc","b":"def>"}"#;
    assert_eq!(clean_and_usernames(raw), (raw.to_owned(), vec![]));
    let session = Session::new(Scope::Ephemeral).unwrap();
    let seed = r#"<@U07RW7V7TU|abc","b":"def>"#;
    assert_eq!(clean_turn(&session, seed).unwrap().1.len(), 1);
    let raw = r#"[trace] {"ok":true} log {"a":"<@U07RW7V7TU|abc","b":"def>"} end"#;
    assert_eq!(clean_turn(&session, raw).unwrap(), (raw.to_owned(), vec![]));
}

#[test]
fn prefixed_json_numbers_refuse_discord_repeats_in_this_and_later_turns() {
    for (seed, raw) in [
        (
            None,
            r#"tool result: {"text":"<@11111111111111111>","author_id":11111111111111111}"#,
        ),
        (
            Some("<@11111111111111111>"),
            r#"[1] log {"author_id":11111111111111111} end"#,
        ),
    ] {
        let session = Session::new(Scope::Ephemeral).unwrap();
        if let Some(seed) = seed {
            assert_eq!(clean_turn(&session, seed).unwrap().1, ["11111111111111111"]);
        }
        let error = clean_turn(&session, raw).unwrap_err();
        assert!(matches!(
            error,
            gaze::Error::Protection(gaze::ProtectionError::Untransformable {
                reason: gaze::UntransformableReason::JsonNumberNoTextOnlyPath,
                ..
            })
        ));
    }
}

#[test]
fn a_username_repeat_in_an_unverifiable_document_fails_closed() {
    for extra in [
        r#""x":0,"x":1"#.to_owned(),
        format!("\"x\":{}", "9".repeat(129)),
    ] {
        let raw =
            format!(r#"{{{extra},"text":"<@11111111111111111>","author_id":11111111111111111}}"#);
        let session = Session::new(Scope::Ephemeral).unwrap();
        assert!(matches!(
            clean_turn(&session, &raw),
            Err(gaze::Error::Protection(
                gaze::ProtectionError::UnsupportedCoverage
            ))
        ));
    }
}

#[test]
fn encoded_repeats_require_a_string_value() {
    let session = Session::new(Scope::Ephemeral).unwrap();
    clean_turn(&session, "<@11111111111111111>").unwrap();
    for inner in [r#"[11111111111111111]"#, r#"{"11111111111111111":true}"#] {
        let raw = serde_json::json!({"payload":inner}).to_string();
        assert!(matches!(
            clean_turn(&session, &raw),
            Err(gaze::Error::Protection(
                gaze::ProtectionError::Untransformable {
                    reason: gaze::UntransformableReason::NoSafeRendering,
                    ..
                }
            ))
        ));
    }
    let raw = serde_json::json!({"payload":r#"["11111111111111111"]"#}).to_string();
    let (clean, _) = clean_turn(&session, &raw).unwrap();
    assert!(!clean.contains("11111111111111111"));
}

#[test]
fn an_alias_repeat_cannot_join_encoded_argument_elements() {
    let session = Session::new(Scope::Ephemeral).unwrap();
    let seed = r#"<@U07RW7V7TU|abc\",\"def>"#;
    assert_eq!(clean_turn(&session, seed).unwrap().1.len(), 1);
    let raw = r#"{"function_call":{"arguments":"{\"items\":[\"<@U07RW7V7TU|abc\",\"def>\"]}"}}"#;
    let (clean, _) = clean_turn(&session, raw).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&clean).unwrap();
    let args: serde_json::Value =
        serde_json::from_str(doc["function_call"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(
        args["items"],
        serde_json::json!(["<@U07RW7V7TU|abc", "def>"])
    );
}

#[test]
fn discord_repeats_refuse_numbers_and_keys_but_allow_strings() {
    use gaze::UntransformableReason::{JsonNumberNoTextOnlyPath, NoSafeRendering};
    for (raw, expected) in [
        (
            r#"{"text":"<@11111111111111111>","author_id":11111111111111111}"#,
            JsonNumberNoTextOnlyPath,
        ),
        (
            r#"{"text":"<@11111111111111111>","11111111111111111":true}"#,
            NoSafeRendering,
        ),
    ] {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let error = clean_turn(&session, raw).unwrap_err();
        let gaze::Error::Protection(gaze::ProtectionError::Untransformable { reason, .. }) = error
        else {
            panic!("expected a typed refusal, got {error:?}");
        };
        assert_eq!(reason, expected);
    }
    let raw = r#"{"text":"<@11111111111111111>","author_id":"11111111111111111"}"#;
    let (clean, _) = clean_and_usernames(raw);
    assert!(!clean.contains("11111111111111111"));
    serde_json::from_str::<serde_json::Value>(&clean).unwrap();
}

#[test]
fn neither_normalization_nor_a_plain_repeat_can_join_source_json_fields() {
    let raw = r#"{"note":"＂","a":"<@U07RW7V7TU|abc","b":"def>"}"#;
    assert_eq!(clean_and_usernames(raw), (raw.to_owned(), vec![]));
    let valid = r#"{"note":"＂","a":"<@U07RW7V7TU|abc\"def>"}"#;
    assert_eq!(usernames(valid), [r#"U07RW7V7TU|abc\"def"#]);

    let session = Session::new(Scope::Ephemeral).unwrap();
    let seed = r#"<@U07RW7V7TU|abc","b":"def>"#;
    assert_eq!(
        clean_turn(&session, seed).unwrap().1,
        [r#"U07RW7V7TU|abc","b":"def"#]
    );
    let raw = r#"{"a":"<@U07RW7V7TU|abc","b":"def>"}"#;
    assert_eq!(clean_turn(&session, raw).unwrap(), (raw.to_owned(), vec![]));
}

#[test]
fn a_user_mention_protects_the_whole_value_inside_its_markup() {
    for (raw, value) in [
        ("<@U07RW7V7TU> can you check the deploy?", "U07RW7V7TU"),
        ("Thanks <@W0AGGCEFX>, merged.", "W0AGGCEFX"),
        // A display name, or a name written into the ID, never stays visible beside a token.
        (
            "cc <@U02QX7LMNP|edda.lindqvist> for review",
            "U02QX7LMNP|edda.lindqvist",
        ),
        ("ping <@U02EDDA_LINDQVIST> again", "U02EDDA_LINDQVIST"),
        (
            "<@418829201733066752> joined the call",
            "418829201733066752",
        ),
        ("hey <@!418829201733066752>, ready?", "418829201733066752"),
        (
            r#"{"type":"message","text":"<@U07RW7V7TU> approved the plan"}"#,
            "U07RW7V7TU",
        ),
    ] {
        assert_eq!(usernames(raw), [value], "{raw:?}");
    }
}

#[test]
fn a_serialized_display_name_stays_inside_its_mention() {
    let value = format!("U02QX7LMNP|[42]{}", "x\"".repeat(38));
    let mut message = format!("[review] cc <@{value}>");
    assert_eq!(usernames(&message), [value]);
    for _ in 0..3 {
        let raw = serde_json::to_string(&message).unwrap();
        let (_, after_open) = raw.split_once("<@").unwrap();
        let (source_value, _) = after_open.split_once('>').unwrap();
        assert_eq!(usernames(&raw), [source_value]);
        message = raw;
    }
}

#[test]
fn an_unclosed_or_overlong_alias_does_not_consume_json_fields() {
    for input in [
        r#"cc <@U02QX7LMNP|incomplete {"public":"keep>"}"#,
        r#"log {"message":"<@U02QX7LMNP|incomplete"} keep>"#,
    ] {
        let (clean, spans) = clean_and_usernames(input);
        assert!(spans.is_empty());
        assert_eq!(clean, input);
    }
    let mut raw = serde_json::json!({
        "a": "<@U02QX7LMNP|incomplete",
        "b": "public>",
        "c": format!("<@W02QX7LMNP|{}>", "\\".repeat(81)),
    })
    .to_string();
    raw = format!("tool result: {raw}");
    for _ in 0..3 {
        let (clean, spans) = clean_and_usernames(&raw);
        assert!(spans.is_empty());
        assert_eq!(clean, raw);
        raw = serde_json::to_string(&raw).unwrap();
    }
}

#[test]
fn mention_markup_without_a_person_stays_raw() {
    for raw in [
        "Alerts go to <#C0WBJXRVX0|general> now.",
        "<!here> standup in five minutes",
        "Paging <!subteam^S0AV3W33XQ|@oncall>.",
        "<@&1476165865706792983> patch day is tomorrow.",
        "Continue in <#107548143513636632>.",
        "Ship it <:partyparrot:431573057380746530>",
        "Maintenance starts <t:1773103654:R>.",
        "Runbook: <https://example.invalid/runbook/4142|runbook>",
        "Workspace T0LXJVNA23 enabled SSO.",
        "Callable<@UIThread Void> task = () -> null;",
        "Map<@NonNull String, Long> counts;",
    ] {
        assert_eq!(usernames(raw), Vec::<String>::new(), "{raw:?}");
    }
}
