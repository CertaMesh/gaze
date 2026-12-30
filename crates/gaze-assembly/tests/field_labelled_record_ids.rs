//! Bundled `field_labelled` record-ID rules on whole-JSON documents through the full `core`
//! pipeline: labelled strings protect and restore byte-exactly with the JSON shape intact,
//! labelled numbers refuse with every refused field named, and unlabelled values, keys and
//! repeats in other carriers stay usable. All values are synthetic.
use gaze::{
    CleanDocument, Context, DictionaryBundle, Error, FieldPath, LocaleChain, Pipeline, Policy,
    ProtectionError, RawDocument, Rulepack, RulepackSource, SafetyNetPolicy, Scope, Session,
    UntransformableReason,
};
use gaze_assembly::build_pipeline;
use serde_json::Value;

const LOCALES: &str = r#"["de-DE", "en-US", "en-GB", "global"]"#;

fn pipeline(outcomes: &str, context: &str) -> (Pipeline, LocaleChain) {
    pipeline_with(&["core", "locale-de", "locale-en"], outcomes, context)
}

fn pipeline_with(packs: &[&str], outcomes: &str, context: &str) -> (Pipeline, LocaleChain) {
    let text = format!(
        "schema_version = \"0.1.0\"\n\n[session]\nscope = \"persistent\"\nttl_secs = 86400\n\n\
         [policy.rulepacks]\nbundled = {packs:?}\n\n\
         [locale]\nactive = {LOCALES}\n\n{outcomes}\n[[rule]]\nkind = \"default\"\naction = \"tokenize\"\n"
    );
    let path = std::env::temp_dir().join(format!(
        "gaze-field-labelled-{}-{:?}.toml",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::write(&path, text).expect("write policy");
    let policy = Policy::load(&path).expect("policy");
    let _ = std::fs::remove_file(&path);
    let packs: Vec<_> = packs
        .iter()
        .map(|name| {
            Rulepack::load(RulepackSource::Embedded(
                gaze_recognizers::embedded(name).expect("embedded rulepack"),
            ))
            .expect("rulepack")
        })
        .collect();
    let context = Context::from_json_str(context).expect("context");
    let active = LocaleChain::merge_policy_and_cli(policy.locale.as_deref(), None);
    let pipeline = build_pipeline(&policy, &context, &packs, &active, None).expect("pipeline");
    (pipeline, active)
}

fn stock() -> (Pipeline, LocaleChain) {
    pipeline("", r#"{"dictionaries":{},"class_map":{},"fields":{}}"#)
}

fn clean(
    pipeline: &Pipeline,
    active: &LocaleChain,
    session: &Session,
    input: &str,
) -> gaze::Result<String> {
    let (clean, _, _) = pipeline.clean_with_safety_net_policy_detect_context(
        session,
        RawDocument::Text(input.to_string()),
        active.as_slice(),
        &DictionaryBundle::default(),
        SafetyNetPolicy::default(),
    )?;
    let CleanDocument::Text(text) = clean else {
        panic!("expected text");
    };
    Ok(text)
}

/// Same keys, same tree shape, same scalar types; only string leaves may change.
fn same_shape(before: &Value, after: &Value) -> bool {
    match (before, after) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| same_shape(value, other)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_shape(a, b))
        }
        (Value::String(_), Value::String(_)) => true,
        (a, b) => a == b,
    }
}

/// Clean, check the JSON shape and strict restore, and return the cleaned text.
fn protected(pipeline: &Pipeline, active: &LocaleChain, input: &str) -> String {
    let session = Session::new(Scope::Ephemeral).expect("session");
    let cleaned = clean(pipeline, active, &session, input).expect("clean");
    let before: Value = serde_json::from_str(input).expect("fixture is JSON");
    let after: Value = serde_json::from_str(&cleaned)
        .unwrap_or_else(|error| panic!("output must stay JSON ({error}): {cleaned}"));
    assert!(
        same_shape(&before, &after),
        "shape changed: {input} -> {cleaned}"
    );
    let restored = pipeline
        .restore_strict_text(&session, &cleaned)
        .expect("restore");
    assert_eq!(restored, input, "restore must be byte-exact");
    cleaned
}

fn refusal(pipeline: &Pipeline, active: &LocaleChain, input: &str) -> ProtectionError {
    let session = Session::new(Scope::Ephemeral).expect("session");
    match clean(pipeline, active, &session, input) {
        Err(Error::Protection(error)) => error,
        other => panic!("{input} must refuse, got {other:?}"),
    }
}

fn path(segments: &[&str]) -> FieldPath {
    FieldPath::new(segments.iter().map(|segment| segment.to_string()))
}

#[test]
fn prose_ids_protect_one_whole_token_and_restore_its_source_bytes() {
    let (pipeline, active) = stock();
    for (before, id, after) in [
        ("Please look up ", "LLY-40718", "."),
        ("See ", "KC-96-11842", " again."),
        ("Lookup ", "ACCT_IN_40871", "; thanks."),
        ("Lookup ", "RX_40871", "."),
        ("Employee ID: ", "Ticket_40871", "."),
        ("Employee ID: ", "ORD-40871", "."),
        ("Employee ID: `", "ORDER_40871", "`."),
        ("I logged in as ", "ORDER_40871", "."),
        ("I logged in as ", "ticket_40871", "."),
        ("My login is `", "Ticket_40871", "`."),
        ("I used ", "ticket_40871", " to sign in yesterday."),
        ("Ich melde mich mit ", "ticket_40871", " an."),
        ("Mein Benutzername: ", "ticket_40871", "."),
        ("Check ", "ACCT/IN/40871", " today."),
        ("Meine Fall-Nr.", "64312071", ", bitte prüfen."),
        ("Meine Fall-Nr. ist ", "Q73", "."),
        ("FN: ", "6412\u{200b}5072", "."),
        ("The customer ID is ", "nx_6418/z2", "."),
        ("Employee ID: ", "qr-701829", " was entered."),
        ("Field\tcol2_40718=17\r\n\tMember ID: ", "GX81432", ".\n"),
        ("[handoff] My case ", "Q73", " is open."),
        ("My case number ", "Q73", "."),
        ("My claim ID: ", "X42", "."),
        ("My customer ID: ", "AB3–Q7", "."),
        ("Customer ID: ", "AB3--Q7", "."),
        ("Lookup ", "A-B-C-D-38451", "."),
        ("Lookup ", "AX-4111111111111111", "."),
    ] {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let raw = format!("{before}{id}{after}");
        let cleaned = clean(&pipeline, &active, &session, &raw).unwrap();
        let replacement = cleaned
            .strip_prefix(before)
            .and_then(|s| s.strip_suffix(after));
        assert!(
            replacement.is_some_and(|s| s.starts_with('<')
                && s.ends_with('>')
                && s.matches('<').count() == 1
                && !s.to_lowercase().contains("postal")),
            "{raw} -> {cleaned}"
        );
        assert_eq!(
            pipeline.restore_strict_text(&session, &cleaned).unwrap(),
            raw
        );
    }
}

#[test]
fn owned_tokens_keep_prose_detection_inside_eligible_rows() {
    let (pipeline, active) = stock();
    let dictionaries = DictionaryBundle::default();
    let context = gaze::ProtectionContext::strict(active.as_slice(), &dictionaries);
    let session = Session::new(Scope::Ephemeral).unwrap();
    let mut tx = session.begin_transaction();
    let token = pipeline
        .protect_text_transaction(&mut tx, "synthetic@example.invalid", context)
        .unwrap();
    let row = format!("Field\t{token} col2_40718=17");
    let input = format!("{row}\nMember ID: GX81432.");
    let out = pipeline
        .protect_text_transaction(&mut tx, &input, context)
        .unwrap();
    assert!(
        out.starts_with(&format!("{row}\nMember ID: <")) && !out.contains("GX81432"),
        "{out}"
    );
    let json = format!(r#"{{"comment":"{token}","name":"ACCT_57293"}}"#);
    assert_eq!(
        pipeline
            .protect_text_transaction(&mut tx, &json, context)
            .unwrap(),
        json
    );
}

#[test]
fn carrier_and_artifact_names_are_not_prose_record_ids() {
    let (pipeline, active) = stock();
    for text in [
        "The logs contain Ticket_40871 and batch_40872.",
        "My login failed. The logs contain Ticket_40871.",
        "Order ORDER_57294 shipped.",
        "Release ACCT_57293 fixes a compiler warning.",
        "Release `ACCT_57293` fixes a compiler warning.",
        "Release (ACCT_57293) is documented.",
        "Build tag: ACCT_57293",
        "Build tag = ACCT_57293.",
        "Build tag=ACCT_57293.",
        "The build number is `ACCT_57293`.",
        "Draft AX-4111111111111112.",
        "Member ID: GX81432\tcol2_40718=17",
        r#"{"comment":"＂","name":"ACCT_57293"}"#,
    ] {
        let session = Session::new(Scope::Ephemeral).unwrap();
        assert_eq!(clean(&pipeline, &active, &session, text).unwrap(), text);
    }
    for text in ["ORD-57293", "partitions/eval-00008-of-00017.csv"] {
        // A configured postcode rule can still protect the five-digit groups.
        let session = Session::new(Scope::Ephemeral).unwrap();
        let cleaned = clean(&pipeline, &active, &session, text).unwrap();
        assert!(!cleaned.contains("Custom:record_id"), "{text} -> {cleaned}");
        assert_eq!(
            pipeline.restore_strict_text(&session, &cleaned).unwrap(),
            text
        );
    }
    let session = Session::new(Scope::Ephemeral).unwrap();
    let fields = std::collections::BTreeMap::from([(
        "name".to_owned(),
        gaze::Value::String("ACCT_57293".to_owned()),
    )]);
    let out = pipeline
        .pseudonymize_transaction_with_detect_context(
            &mut session.begin_transaction(),
            RawDocument::Structured(fields.clone()),
            active.as_slice(),
            &DictionaryBundle::default(),
        )
        .unwrap();
    assert!(matches!(out, CleanDocument::Structured(actual) if actual == fields));
}

#[test]
fn completed_record_cannot_restore_an_irreversibly_redacted_postal_suffix() {
    let (pipeline, active) = pipeline(
        "[[rule]]\nkind = \"class\"\nclass = \"custom:postal_code\"\naction = \"redact\"\n",
        r#"{"dictionaries":{},"class_map":{},"fields":{}}"#,
    );
    let rows = Rows::default();
    let pipeline = pipeline.with_redaction_logger(rows.clone());
    let session = Session::new(Scope::Ephemeral).unwrap();
    let cleaned = clean(&pipeline, &active, &session, "LLY-40718").unwrap();
    assert_eq!(cleaned, "[REDACTED]");
    let entries = std::mem::take(&mut *rows.0.lock().unwrap());
    let winner = entries.iter().find(|row| !row.conflict_loser).unwrap();
    assert_eq!(winner.action, gaze::Action::Redact);
    assert_eq!(winner.source, "prose_record_id");
    assert_eq!(winner.class, gaze::PiiClass::custom("record_id").unwrap());
    assert_eq!(
        pipeline.restore_strict_text(&session, &cleaned).unwrap(),
        cleaned
    );
    assert!(!session
        .snapshot_entries()
        .iter()
        .any(|e| e.raw.contains("40718")));
}

#[test]
fn prose_completion_preserves_the_policy_of_an_enclosed_card() {
    let (pipeline, active) = pipeline(
        "[[rule]]\nkind = \"class\"\nclass = \"custom:credit_card\"\naction = \"redact\"\n",
        r#"{"dictionaries":{},"class_map":{},"fields":{}}"#,
    );
    let session = Session::new(Scope::Ephemeral).unwrap();
    let raw = "Reference: AX-4111111111111111.";
    let output = clean(&pipeline, &active, &session, raw).unwrap();
    assert!(
        !output.contains("AX-") && !output.contains("4111111111111111"),
        "{output}"
    );
    assert!(output.ends_with("[REDACTED]."), "{output}");
    assert!(!session
        .snapshot_entries()
        .iter()
        .any(|e| e.raw.contains("4111111111111111")));
}

#[test]
fn outer_record_policy_covers_nested_and_independent_detections_in_either_order() {
    let (record_pipeline, locales) = pipeline_for_probe(
        "[[rule]]\nkind = \"class\"\nclass = \"custom:record_id\"\naction = \"redact\"\n",
    );
    for (raw, expected) in [
        ("Employee ID: ORDER_40871", "Employee ID: [REDACTED]"),
        ("Customer ID: `ORD-40871`", "Customer ID: `[REDACTED]`"),
        ("Employee ID: x.ORDER_40871.v2", "Employee ID: [REDACTED]"),
    ] {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let cleaned = clean(&record_pipeline, &locales, &session, raw).unwrap();
        assert_eq!(cleaned, expected);
        assert!(session.snapshot_entries().is_empty());
    }
    let (pipeline, active) = pipeline_for_probe(
        "[[rule]]\nkind = \"class\"\nclass = \"custom:employee_id\"\naction = \"redact\"\n",
    );
    for raw in [
        "Employee ID: AX-4111111111111111.",
        "Employee ID: ACCT_57293. Later ACCT_57293.",
        "See ACCT_57293. Employee ID: ACCT_57293.",
        "See ＡＣＣＴ_５７２９３. Employee ID: ACCT_57293.",
        "See AX-4111111111111111. Employee ID: AX-4111111111111111.",
        "Employee ID: AX-4111111111111111. Card: 4111111111111111.",
    ] {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let cleaned = clean(&pipeline, &active, &session, raw).unwrap();
        assert!(cleaned.contains("[REDACTED"), "{cleaned}");
        assert!(
            !cleaned.chars().any(char::is_numeric)
                && !cleaned.contains("AX-")
                && !cleaned.contains("ACCT_"),
            "{cleaned}"
        );
        assert_eq!(
            pipeline.restore_strict_text(&session, &cleaned).unwrap(),
            cleaned
        );
        assert!(
            session.snapshot_entries().is_empty(),
            "no restorable fragments: {raw}"
        );
    }
    let session = Session::new(Scope::Ephemeral).unwrap();
    let cleaned = clean(
        &pipeline,
        &active,
        &session,
        "Employee ID: ACCT_57293. Later ACCT_64817.",
    )
    .unwrap();
    assert_eq!(
        pipeline.restore_strict_text(&session, &cleaned).unwrap(),
        "Employee ID: [REDACTED]. Later ACCT_64817."
    );
}

#[test]
fn labelled_strings_protect_with_shape_and_restore() {
    let (pipeline, active) = stock();
    for (input, raw) in [
        (r#"{"customer_id":"C-731284"}"#, "C-731284"),
        (r#"{"customerId":"C-731284","limit":731284}"#, "C-731284"),
        (r#"{"Kundennummer":"K-731284"}"#, "K-731284"),
        (
            r#"{"record":{"record":{"employee_id":"E-731284"}}}"#,
            "E-731284",
        ),
        (r#"{"items":[{"staffNumber":"S-731284"}]}"#, "S-731284"),
        (
            r#"{"customer":{"id":"C-731284","name":"Acme"}}"#,
            "C-731284",
        ),
        (r#"{"member_id":["M-731284","M-731285"]}"#, "M-731284"),
        (
            r#"{"contact_record_id":"3f2a9c1e-77b4-4d1a-9e2f-0a1b2c3d4e5f"}"#,
            "3f2a9c1e",
        ),
        (r#"{"customer_id":"SYN\/61234–567"}"#, "61234"),
        (r#"{"customer_id":"C\"731284"}"#, "731284"),
        (r#"{"personnel_number":"731284"}"#, "731284"),
    ] {
        let cleaned = protected(&pipeline, &active, input);
        assert!(!cleaned.contains(raw), "{raw} leaked: {cleaned}");

        let envelope =
            serde_json::json!({"tool_calls": [{"function": {"arguments": input}}]}).to_string();
        let session = Session::new(Scope::Ephemeral).unwrap();
        let (CleanDocument::Text(text), manifest, ..) = pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_evidence(
                &session,
                &envelope,
                active.as_slice(),
                &DictionaryBundle::default(),
                SafetyNetPolicy::default(),
            )
            .unwrap()
        else {
            panic!("expected text")
        };
        assert!(!manifest.is_empty());
        assert_eq!(
            pipeline.restore_strict_text(&session, &text).unwrap(),
            envelope
        );
        let clean_envelope: Value = serde_json::from_str(&text).unwrap();
        let arguments = clean_envelope["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        let inner: Value = serde_json::from_str(arguments).unwrap();
        assert!(same_shape(&serde_json::from_str(input).unwrap(), &inner));
        assert!(!inner.to_string().contains(raw));
    }
}

#[test]
fn tool_argument_refusals_preserve_inner_types() {
    let (pipeline, active) = stock();
    for (arguments, refused_field) in [
        (r#"{"customer_id":731284,"limit":7}"#, "customer_id"),
        (r#"{"employee_id":"731284","limit":731284}"#, "limit"),
        (r#"{"member_id":"731284","731284":true}"#, "731284"),
    ] {
        let envelope = serde_json::json!({"function_call": {"arguments": arguments}});
        assert!(matches!(refusal(&pipeline, &active, &envelope.to_string()),
            ProtectionError::Untransformable { field_path, .. }
            if field_path == path(&["function_call", "arguments", refused_field])));
    }
    let malformed = serde_json::json!({"function_call": {"arguments": "{"}});
    assert!(matches!(
        refusal(&pipeline, &active, &malformed.to_string()),
        ProtectionError::Provenance
    ));
    let public = r#"{"function":{"arguments":"description"}}"#;
    assert_eq!(protected(&pipeline, &active, public), public);
}

#[test]
fn documents_carried_in_any_string_bind_their_own_fields() {
    let (pipeline, active) = stock();
    let body = r#"{"body":"{\"customer_id\":\"C-731284\"}"}"#;
    for input in [
        r#"{"input":[{"type":"function_call","name":"f","arguments":"{\"customer_id\":\"C-731284\"}"}]}"#.to_owned(),
        r#"{"messages":[{"role":"tool","content":"{\"customer_id\":\"C-731284\"}"}]}"#.to_owned(),
        body.to_owned(),
        serde_json::json!({"tool_calls": [{"function": {"arguments": body}}]}).to_string(),
        serde_json::json!([{"payload": body}]).to_string(),
        // Escaped source spelling around the value keeps its bytes.
        r#"{"body":"{\"note\":\"\\u00fc \\ud83d\\ude00\",\"customer_id\":\"C-731284\"}"}"#.to_owned(),
    ] {
        let cleaned = protected(&pipeline, &active, &input);
        let (before, after) = input.split_once("C-731284").unwrap();
        let token = cleaned
            .strip_prefix(before)
            .and_then(|rest| rest.strip_suffix(after))
            .unwrap_or_else(|| panic!("only the value may change: {cleaned}"));
        assert!(token.starts_with('<') && token.ends_with('>'), "{token}");
        assert!(!token.contains(['"', '\\']), "{token}");
    }
}

/// `input` with every occurrence of `raw` gone and the rest of the document unchanged.
fn protects_each(pipeline: &Pipeline, active: &LocaleChain, input: &str, raw: &str) {
    let cleaned = protected(pipeline, active, input);
    assert!(!cleaned.contains(raw), "{input}: {cleaned}");
    let mut rest = cleaned.as_str();
    for (at, part) in input.split(raw).enumerate() {
        if at > 0 {
            let end = rest.find('>').expect("a token replaces the value") + 1;
            assert!(rest.starts_with('<'), "{input}: {cleaned}");
            rest = &rest[end..];
        }
        rest = rest
            .strip_prefix(part)
            .unwrap_or_else(|| panic!("only the value may change: {input}: {cleaned}"));
    }
    assert!(rest.is_empty(), "{input}: {cleaned}");
}

#[test]
fn a_string_value_is_read_decoded_and_with_its_field_name() {
    let (pipeline, active) = pipeline_with(
        &["core", "locale-de", "locale-en", "secrets"],
        "",
        r#"{"dictionaries":{},"class_map":{},"fields":{}}"#,
    );
    for (document, raw) in [
        // Escaped spellings of values that need no label.
        (
            r#"{"x":"alice\u0040example.invalid"}"#,
            r"alice\u0040example.invalid",
        ),
        (
            r#"{"x":"4111\u002d1111\u002d1111\u002d1111"}"#,
            r"4111\u002d1111\u002d1111\u002d1111",
        ),
        (
            r#"{"x":"mail alice\u0040example.invalid\nnow"}"#,
            r"alice\u0040example.invalid",
        ),
        // Escaped spellings of values that only their label identifies.
        (
            r#"{"phone":"\u0031\u0032025550142"}"#,
            r"\u0031\u0032025550142",
        ),
        (r#"{"dob":"01\/02\/1980"}"#, r"01\/02\/1980"),
        (r#"{"phone":"12025550142"}"#, "12025550142"),
        (r#"{"phone":["12025550142"]}"#, "12025550142"),
        (r#"{"phone":{"home":"12025550142"}}"#, "12025550142"),
        (
            r#"{"contact":{"mobile":{"work":["12025550142"]}}}"#,
            "12025550142",
        ),
        (
            r#"{"password":"correct-horse-battery"}"#,
            "correct-horse-battery",
        ),
        (r#"{"password":"ab\"c1234"}"#, r#"ab\"c1234"#),
        // An escaped invisible character inside a value, as Python's json.dumps writes it.
        (
            r#"{"x":"mail alice@exam\u200bple.invalid now"}"#,
            r"alice@exam\u200bple.invalid",
        ),
        (
            r#"{"x":"card 4111\u200b111111111111 ok"}"#,
            r"4111\u200b111111111111",
        ),
        // A fullwidth backslash escapes nothing.
        (
            r#"{"x":"\uff3c(^o^)\uff0f alice\u0040example.invalid"}"#,
            r"alice\u0040example.invalid",
        ),
        (
            r#"{"x":"＼(^o^)／ alice\u0040example.invalid"}"#,
            r"alice\u0040example.invalid",
        ),
        // The letter of the escape before a value is not part of it.
        (
            r#"{"note":"Kontakt:\nalice@example.invalid"}"#,
            "alice@example.invalid",
        ),
        // A backslash of the value itself starts no escape, whatever letters follow it.
        (
            r#"{"x":"CORP\\u123456@example.invalid"}"#,
            "u123456@example.invalid",
        ),
        (
            r#"{"x":"CORP\\bob@example.invalid"}"#,
            "bob@example.invalid",
        ),
        (
            r#"{"x":"C:\\tmp\\rosa@example.invalid"}"#,
            "rosa@example.invalid",
        ),
        // Rules that read escapes themselves, also behind more than one level of them.
        (
            r#"{"x":"see https://example.invalid/cb?n=1\u0026token=abcdef123456 now"}"#,
            r"https://example.invalid/cb?n=1\u0026token=abcdef123456",
        ),
        (
            r#"{"x":"https:\/\/example.invalid\/reset\/alice1980"}"#,
            r"https:\/\/example.invalid\/reset\/alice1980",
        ),
        (
            r#"{"x":"$argon2id$v=19$m=8192,t=1,p=1$aaaa$bb\/b"}"#,
            r"$argon2id$v=19$m=8192,t=1,p=1$aaaa$bb\/b",
        ),
        (
            r#"{"x":"$argon2id$v=19$m=8192,t=1,p=1$aa\u002Baa$bbbb\u002Bbb\u002Fbb ok"}"#,
            r"$argon2id$v=19$m=8192,t=1,p=1$aa\u002Baa$bbbb\u002Bbb\u002Fbb",
        ),
        (
            r#"{"x":"$argon2id$v=19$m=8192,t=1,p=1$aaaa$bbbb\u002Bbbbb"}"#,
            r"$argon2id$v=19$m=8192,t=1,p=1$aaaa$bbbb\u002Bbbbb",
        ),
        (
            r#"{"note":"key AKIAIOSF\u200bODNN7EXAMPLE ok"}"#,
            r"AKIAIOSF\u200bODNN7EXAMPLE",
        ),
        (r#"{"customer_id":{"primary":"C-731284"}}"#, "C-731284"),
        (r#"{"member_id":{"current":["C-731284"]}}"#, "C-731284"),
    ] {
        protects_each(&pipeline, &active, document, raw);
        // Each carrying document escapes the one inside it once more.
        let (mut carried, mut inner) = (document.to_owned(), raw.to_owned());
        for _ in 0..3 {
            carried = serde_json::json!({ "body": carried }).to_string();
            let quoted = Value::from(inner).to_string();
            inner = quoted[1..quoted.len() - 1].to_owned();
            protects_each(&pipeline, &active, &carried, &inner);
        }
    }
}

#[test]
fn a_short_labelled_value_is_protected_in_every_document_that_names_it() {
    let (pipeline, active) = stock();
    let input = serde_json::json!({
        "age": "30",
        "body": serde_json::json!({"age": "30", "seats": "30"}).to_string(),
    })
    .to_string();
    let cleaned: Value =
        serde_json::from_str(&protected(&pipeline, &active, &input)).expect("valid JSON");
    let body: Value = serde_json::from_str(cleaned["body"].as_str().unwrap()).unwrap();
    assert_ne!(cleaned["age"], "30");
    assert_eq!(body["age"], cleaned["age"]);
    // A short number means nothing without its label.
    assert_eq!(body["seats"], "30");
}

#[test]
fn ordinary_escaped_and_labelled_text_stays_byte_identical() {
    let (pipeline, active) = stock();
    for document in [
        r#"{"path":"C:\\new\\temp","regex":"\\d{4}-\\d{2}","text":"a\tb\nc \"d\" \u00fc \ud83d\ude00"}"#,
        r#"{"home":"start page","work":{"status":"open"},"default":"12","primary":"blue"}"#,
        r#"{"age":{"type":"integer","default":30},"customer_id":{"default":1001}}"#,
        r#"{"password":{"type":"string","default":"changeme"}}"#,
        r#"{"message":"Catalog reference = ZZ89\u200b0000\u200b0000\u200b8980\u200b2767\u200b97"}"#,
        r#"{"art":"＼(^o^)／","seats":30,"price":12025550142}"#,
        r#"{"phone":{"max_length":"15","required":"yes"},"password":""}"#,
        r#"{"file":"src\/server\/main.rs","date":"2026\/12\/28"}"#,
    ] {
        let mut carried = document.to_owned();
        for _ in 0..3 {
            assert_eq!(protected(&pipeline, &active, &carried), carried);
            carried = serde_json::json!({ "body": carried }).to_string();
        }
    }
}

#[test]
fn carried_documents_without_a_labelled_value_stay_byte_identical() {
    let (pipeline, active) = stock();
    let mut deep = r#"{"status":"active"}"#.to_owned();
    for _ in 0..8 {
        deep = serde_json::json!({ "body": deep }).to_string();
    }
    for input in [
        r#"{"body":"{ \"status\" : \"active\", \"count\": 3, \"empty\": {} }"}"#,
        r#"{"body":"[]","other":"{}","list":"[1, 2, 3]"}"#,
        r#"{"note":"[draft] reply {name}","open":"{","quoted":"\"x\""}"#,
        r#"{"messages":[{"role":"tool","content":"{\"batch_id\":\"O-731284\"}"}]}"#,
        deep.as_str(),
    ] {
        assert_eq!(protected(&pipeline, &active, input), input);
    }
}

#[test]
fn carried_numbers_keys_and_depth_overruns_refuse() {
    let (pipeline, active) = stock();
    for (carried, at, expected) in [
        (
            r#"{"customer_id":731284}"#,
            "customer_id",
            UntransformableReason::JsonNumberNoTextOnlyPath,
        ),
        (
            r#"{"member_id":"731284","total":731284}"#,
            "total",
            UntransformableReason::JsonNumberNoTextOnlyPath,
        ),
        (
            r#"{"member_id":"731284","731284":true}"#,
            "731284",
            UntransformableReason::NoSafeRendering,
        ),
    ] {
        let input = serde_json::json!({ "body": carried }).to_string();
        let error = refusal(&pipeline, &active, &input);
        assert!(
            matches!(
                &error,
                ProtectionError::Untransformable { reason, field_path, .. }
                    if *reason == expected && *field_path == path(&["body", at])
            ),
            "{input}: {error:?}"
        );
    }
    // Numbers that only their label identifies, in the document itself and in a carried one.
    for (document, at) in [
        (r#"{"phone":{"home":12025550142}}"#, &["phone", "home"][..]),
        (r#"{"age":{"value":30}}"#, &["age", "value"]),
        (
            r#"{"customer_id":{"primary":731284}}"#,
            &["customer_id", "primary"],
        ),
        (r#"{"body":"{\"phone\":12025550142}"}"#, &["body", "phone"]),
        (r#"{"body":"{\"age\":30}"}"#, &["body", "age"]),
    ] {
        let error = refusal(&pipeline, &active, document);
        assert!(
            matches!(
                &error,
                ProtectionError::Untransformable {
                    reason: UntransformableReason::JsonNumberNoTextOnlyPath,
                    field_path,
                    ..
                } if *field_path == path(at)
            ),
            "{document}: {error:?}"
        );
    }
}

#[test]
fn documents_nested_as_deep_as_a_serializer_writes_are_read_and_deeper_ones_refuse() {
    let (pipeline, active) = stock();
    let serialized = |text: &str| {
        let quoted = Value::from(text).to_string();
        quoted[1..quoted.len() - 1].to_owned()
    };
    // This spelling grows by a constant per level, so a small input can nest without end.
    let spelled = |text: &str| text.replace('\\', r"\u005c").replace('"', r"\u0022");
    let wrap = |inner: &str| format!(r#"{{"body":"{inner}"}}"#);
    for (key, value) in [
        ("customer_id", "C-731284"),
        ("x", r"alice\u0040example.invalid"),
    ] {
        let escapes: [(&dyn Fn(&str) -> String, usize); 2] = [(&serialized, 12), (&spelled, 32)];
        for (escape, levels) in escapes {
            let mut document = format!(r#"{{"{key}":"{value}"}}"#);
            let mut raw = value.to_owned();
            for _ in 0..levels {
                document = wrap(&escape(&document));
                raw = escape(&raw);
            }
            protects_each(&pipeline, &active, &document, &raw);
            if levels == 32 {
                assert!(matches!(
                    refusal(&pipeline, &active, &wrap(&escape(&document))),
                    ProtectionError::Provenance
                ));
            }
        }
    }
}

#[test]
fn a_document_past_a_parse_limit_refuses_and_a_large_one_is_read() {
    let (pipeline, active) = stock();
    let document = |extra: &str| format!(r#"{{"x":"alice\u0040example.invalid","d":{extra}}}"#);
    let nested = format!("{}{}", "[".repeat(140), "]".repeat(140));
    assert!(matches!(
        refusal(&pipeline, &active, &document(&nested)),
        ProtectionError::Provenance
    ));
    for extra in [
        format!("0.{}", "3".repeat(200)),
        format!("[{}]", vec!["true"; 100_001].join(",")),
    ] {
        let input = document(&extra);
        protects_each(&pipeline, &active, &input, r"alice\u0040example.invalid");
    }
    // Many short values under a long name are ordinary data.
    let codes = vec![r#""DE""#; 20_000].join(",");
    let input = format!(r#"{{"{}":[{codes}]}}"#, "allowed_country_code_".repeat(3));
    assert_eq!(protected(&pipeline, &active, &input), input);
}

#[test]
fn a_value_whose_decoded_readings_outgrow_the_input_refuses() {
    let (pipeline, active) = stock();
    let input = format!(
        r#"{{"x":"{}"}}"#,
        "\\".repeat(1 << 19) + &"a".repeat(1 << 20)
    );
    assert!(matches!(
        refusal(&pipeline, &active, &input),
        ProtectionError::Provenance
    ));
}

#[test]
fn tool_call_array_elements_and_numeric_object_keys_have_distinct_contracts() {
    let (pipeline, active) = stock();
    let call = serde_json::json!({"function": {"arguments": "description"}});
    // A separate bound value and its copy exercise the repeat-carrier walk as well.
    let document = |calls: Value| {
        serde_json::json!({
            "tool_calls": calls, "employee_id": "731284", "note": "copy 731284"
        })
        .to_string()
    };
    let object = document(serde_json::json!({"0": call}));
    let cleaned = protected(&pipeline, &active, &object);
    assert!(!cleaned.contains("731284"));
    let body: Value = serde_json::from_str(&cleaned).unwrap();
    assert_eq!(body["tool_calls"]["0"], call);

    let array = document(serde_json::json!([call]));
    assert!(matches!(
        refusal(&pipeline, &active, &array),
        ProtectionError::Provenance
    ));
}

#[test]
fn empty_arguments_remain_empty_with_or_without_a_bound_repeat() {
    let (pipeline, active) = stock();
    let bare = r#"{"function_call":{"arguments":""}}"#;
    assert_eq!(protected(&pipeline, &active, bare), bare);

    let repeated =
        r#"{"function_call":{"arguments":""},"employee_id":"731284","note":"copy 731284"}"#;
    let cleaned = protected(&pipeline, &active, repeated);
    assert!(!cleaned.contains("731284"));
    let body: Value = serde_json::from_str(&cleaned).unwrap();
    assert_eq!(body["function_call"]["arguments"].as_str(), Some(""));
}

#[test]
fn labelled_numbers_refuse_and_name_every_refused_field() {
    let (pipeline, active) = stock();
    let error = refusal(
        &pipeline,
        &active,
        r#"{"customer_id":731284,"limit":20,"items":[{"employeeId":44190}]}"#,
    );
    let ProtectionError::Untransformable {
        reason,
        field_path,
        others,
    } = error
    else {
        panic!("typed refusal expected, got {error:?}");
    };
    assert_eq!(reason, UntransformableReason::JsonNumberNoTextOnlyPath);
    assert_eq!(field_path, path(&["customer_id"]));
    assert_eq!(
        others,
        vec![(
            UntransformableReason::JsonNumberNoTextOnlyPath,
            path(&["items", "0", "employeeId"])
        )]
    );
}

#[test]
fn unlabelled_values_keys_and_literals_stay_unchanged() {
    let (pipeline, active) = stock();
    for input in [
        r#"{"limit":731284,"offset":20,"order_id":"O-731284"}"#,
        r#"{"invoiceNo":"INV-731284","requestId":"req-731284"}"#,
        r#"{"customer_id_label":"x","customer_id":null,"customerNumber":true}"#,
        r#"{"id":"C-731284","value":"731284"}"#,
    ] {
        assert_eq!(protected(&pipeline, &active, input), input);
    }
}

#[test]
fn repeats_of_a_bound_value_keep_keys_numbers_and_syntax_valid() {
    let (pipeline, active) = stock();
    for input in [
        r#"{"customer_id":"731284","note":"call about 731284 today"}"#,
        r#"{"customer_id":"C-731284","other":{"customer_id":"C-731284"}}"#,
        r#"{"customer_id":"12","limit":12,"page":1}"#,
        r#"{"customer_id":"C-2026","year":2026,"qty":3}"#,
    ] {
        let cleaned = protected(&pipeline, &active, input);
        assert!(!cleaned.contains("731284"), "repeat leaked: {cleaned}");
    }
}

/// D6: a repeat of a bound ID never becomes a token inside a JSON number or object key. An
/// exact whole-literal repeat refuses, typed, before any output; overlap with a different
/// literal is left alone; short values never trigger it.
#[test]
fn repeats_into_numbers_and_keys_refuse_typed() {
    let (pipeline, active) = stock();
    let number = refusal(
        &pipeline,
        &active,
        r#"{"customer_id":"731284","limit":731284}"#,
    );
    assert!(
        matches!(
            &number,
            ProtectionError::Untransformable {
                reason: UntransformableReason::JsonNumberNoTextOnlyPath,
                field_path,
                others,
            } if *field_path == path(&["limit"]) && others.is_empty()
        ),
        "{number:?}"
    );
    let key = refusal(
        &pipeline,
        &active,
        r#"{"customer_id":"731284","731284":"x"}"#,
    );
    assert!(
        matches!(
            &key,
            ProtectionError::Untransformable {
                reason: UntransformableReason::NoSafeRendering,
                field_path,
                ..
            } if *field_path == path(&["731284"])
        ),
        "{key:?}"
    );
    // A literal that only contains the bound ID still carries its bytes: it refuses too,
    // rather than shipping them raw or splitting the literal.
    for (input, reason, at) in [
        (
            r#"{"customer_id":"731284","ratio":731284.5}"#,
            UntransformableReason::JsonNumberNoTextOnlyPath,
            path(&["ratio"]),
        ),
        (
            r#"{"customer_id":"731284","delta":-731284}"#,
            UntransformableReason::JsonNumberNoTextOnlyPath,
            path(&["delta"]),
        ),
        (
            r#"{"customer_id":"C-731284","balances":{"C-731284:EUR":12}}"#,
            UntransformableReason::NoSafeRendering,
            path(&["balances", "C-731284:EUR"]),
        ),
    ] {
        let error = refusal(&pipeline, &active, input);
        assert!(
            matches!(
                &error,
                ProtectionError::Untransformable { reason: r, field_path, .. }
                    if *r == reason && *field_path == at
            ),
            "{input}: {error:?}"
        );
    }
    // Second turn: the session's bound value repeats as a number in a later document.
    let session = Session::new(Scope::Ephemeral).expect("session");
    clean(&pipeline, &active, &session, r#"{"customer_id":"731284"}"#).expect("first turn");
    match clean(&pipeline, &active, &session, r#"{"page":2,"limit":731284}"#) {
        Err(Error::Protection(ProtectionError::Untransformable { reason, .. })) => {
            assert_eq!(reason, UntransformableReason::JsonNumberNoTextOnlyPath)
        }
        other => panic!("second-turn repeat must refuse, got {other:?}"),
    }
}

#[test]
fn possibly_sensitive_values_follow_the_outcomes_disposition() {
    let input = r#"{"customer_id":"pending review","limit":3}"#;
    let (default, active) = stock();
    let cleaned = protected(&default, &active, input);
    assert!(
        !cleaned.contains("pending review"),
        "D1 protects: {cleaned}"
    );

    let (refuse, active) = pipeline(
        "[outcomes]\npossibly_sensitive = \"refuse\"\n",
        r#"{"dictionaries":{},"class_map":{},"fields":{}}"#,
    );
    match refusal(&refuse, &active, input) {
        ProtectionError::Untransformable {
            reason, field_path, ..
        } => {
            assert_eq!(reason, UntransformableReason::NoSafeRendering);
            assert_eq!(field_path, path(&["customer_id"]));
        }
        other => panic!("typed refusal expected, got {other:?}"),
    }

    let (pass, active) = pipeline(
        "[outcomes]\npossibly_sensitive = \"pass_audited\"\n",
        r#"{"dictionaries":{},"class_map":{},"fields":{}}"#,
    );
    assert_eq!(protected(&pass, &active, input), input);
}

/// Structured leaf protection (MCP tool arguments) passes one decoded string with its field
/// context through `protect_text_transaction`. A refusal there must keep its reason and field
/// rather than collapse into an opaque primary failure, so callers can report it typed.
#[test]
fn leaf_protection_keeps_typed_refusals_at_the_boundary() {
    let (refuse, active) = pipeline(
        "[outcomes]\npossibly_sensitive = \"refuse\"\n",
        r#"{"dictionaries":{},"class_map":{},"fields":{}}"#,
    );
    let field = gaze_types::FieldProvenance::new(
        path(&["customer_id"]),
        gaze_types::JsonScalarType::String,
        gaze_types::FieldEvidence::ValidatedParse,
    );
    let session = Session::new(Scope::Ephemeral).expect("session");
    let mut transaction = session.begin_transaction();
    let dictionaries = DictionaryBundle::default();
    let context = gaze::ProtectionContext::strict(active.as_slice(), &dictionaries);
    match refuse.protect_text_transaction(
        &mut transaction,
        "pending review",
        context.with_field(&field),
    ) {
        Err(ProtectionError::Untransformable {
            reason, field_path, ..
        }) => {
            assert_eq!(reason, UntransformableReason::NoSafeRendering);
            assert_eq!(field_path, path(&["customer_id"]));
        }
        other => panic!("typed leaf refusal expected, got {other:?}"),
    }
    // An identifier-shaped leaf under the same label still protects.
    let protected = refuse
        .protect_text_transaction(&mut transaction, "C-731284", context.with_field(&field))
        .expect("identifier leaf protects");
    assert!(!protected.contains("731284"), "{protected}");
}

#[test]
fn caller_declared_fields_bind_in_prose_and_refuse_in_numbers() {
    let (pipeline, active) = pipeline(
        "",
        r#"{"dictionaries":{},"class_map":{},"fields":{"customer_id":"C-731284","employee_id":44190}}"#,
    );
    let session = Session::new(Scope::Ephemeral).expect("session");
    let cleaned = clean(
        &pipeline,
        &active,
        &session,
        "Please look up C-731284 today.",
    )
    .expect("prose protects");
    assert!(!cleaned.contains("731284"), "{cleaned}");
    assert!(matches!(
        refusal(&pipeline, &active, r#"{"count":44190}"#),
        ProtectionError::Untransformable {
            reason: UntransformableReason::JsonNumberNoTextOnlyPath,
            ..
        }
    ));
}

#[derive(Clone, Default)]
struct Rows(std::sync::Arc<std::sync::Mutex<Vec<gaze::RedactionEntry>>>);

impl gaze::RedactionLogger for Rows {
    fn log(&self, entry: &gaze::RedactionEntry) -> Result<(), gaze::RedactionLogError> {
        self.0.lock().unwrap().push(entry.clone());
        Ok(())
    }
}

/// Field-bound winners, refusals and passes each write a value-free audit row with the
/// outcome, its reason, and the field's depth and evidence.
#[test]
fn audit_rows_carry_outcomes_and_field_evidence() {
    use gaze_types::{FieldEvidence, PossiblySensitiveReason, ProtectionOutcome};
    let custom = |name: &str| gaze::PiiClass::custom(name).unwrap();
    let rows = Rows::default();
    let (pipeline, active) = stock();
    let pipeline = pipeline.with_redaction_logger(rows.clone());
    protected(
        &pipeline,
        &active,
        r#"{"record":{"customer_id":"C-731284"}}"#,
    );
    refusal(&pipeline, &active, r#"{"employee_id":44190}"#);
    let entries = std::mem::take(&mut *rows.0.lock().unwrap());
    let winner = entries
        .iter()
        .find(|row| row.class == custom("customer_id") && !row.conflict_loser)
        .expect("winner row");
    assert_eq!(
        winner.protection_outcome().unwrap(),
        Some(ProtectionOutcome::Protected)
    );
    assert_eq!(winner.field_path_depth, Some(2));
    assert_eq!(winner.field_evidence, Some(FieldEvidence::ValidatedParse));
    let refused = entries
        .iter()
        .find(|row| row.class == custom("employee_id"))
        .expect("refusal row");
    assert_eq!(
        refused.protection_outcome().unwrap(),
        Some(ProtectionOutcome::ConfirmedUntransformable(
            UntransformableReason::JsonNumberNoTextOnlyPath
        ))
    );
    assert_eq!(refused.field_path_depth, Some(1));
    let serialized = serde_json::to_string(&entries).unwrap();
    assert!(!serialized.contains("731284") && !serialized.contains("44190"));

    let rows = Rows::default();
    let (pass, active) = pipeline_for_probe("[outcomes]\npossibly_sensitive = \"pass_audited\"\n");
    let pass = pass.with_redaction_logger(rows.clone());
    protected(&pass, &active, r#"{"customer_id":"pending review"}"#);
    let entries = rows.0.lock().unwrap();
    let passed = entries
        .iter()
        .find(|row| row.class == custom("customer_id"))
        .expect("pass row");
    assert_eq!(passed.action, gaze::Action::Preserve);
    assert_eq!(
        passed.protection_outcome().unwrap(),
        Some(ProtectionOutcome::PossiblySensitive(
            PossiblySensitiveReason::LabelValueShapeUnclear
        ))
    );
}

fn pipeline_for_probe(outcomes: &str) -> (Pipeline, LocaleChain) {
    pipeline(
        outcomes,
        r#"{"dictionaries":{},"class_map":{},"fields":{}}"#,
    )
}

/// D6 cost: a bound all-digit ID that coincides with an unlabelled quantity, page, year or
/// six-digit number in the same document. The sweep's digit-run floor (six digits) keeps
/// short shapes from ever refusing; six-digit coincidences refuse, typed. Counts are printed
/// by document and by affected value for the PR evidence and pinned here.
#[test]
fn coincident_unlabelled_numbers_refuse_only_at_the_sweep_floor() {
    let (pipeline, active) = stock();
    let shapes: [(&str, Vec<u64>); 4] = [
        ("quantity", (1..=60).collect()),
        ("page", (1..=60).map(|page| page * 7).collect()),
        ("year", (1990..=2049).collect()),
        (
            "six_digit",
            (0..60).map(|step| 100_000 + step * 14_983).collect(),
        ),
    ];
    for (shape, values) in shapes {
        let (mut documents, mut refused_documents, mut refused_values) = (0, 0, 0);
        for value in &values {
            let input = format!(
                r#"{{"customer_id":"{value}","{shape}":{value},"page_size":{value},"note":"ok"}}"#
            );
            documents += 1;
            let session = Session::new(Scope::Ephemeral).expect("session");
            match clean(&pipeline, &active, &session, &input) {
                Err(Error::Protection(ProtectionError::Untransformable { others, .. })) => {
                    refused_documents += 1;
                    refused_values += 1 + others.len();
                }
                Ok(cleaned) => {
                    serde_json::from_str::<Value>(&cleaned).expect("stays JSON");
                }
                Err(other) => panic!("{shape} {value}: {other:?}"),
            }
        }
        println!(
            "D6_COST shape={shape} documents={documents} refused_documents={refused_documents} \
             benign_values={} refused_values={refused_values}",
            documents * 2
        );
        let expected = if shape == "six_digit" { documents } else { 0 };
        assert_eq!(refused_documents, expected, "{shape}");
        assert_eq!(
            refused_values,
            expected * 2,
            "{shape}: both coincident values refuse"
        );
    }
}

/// Field keys compare through the shared detection normalization: fullwidth and
/// default-ignorable spellings bind like the ASCII key, the original key stays in the output,
/// and benign keys in the same spellings stay benign.
#[test]
fn normalized_key_spellings_bind_and_benign_ones_do_not() {
    let (pipeline, active) = stock();
    for input in [
        "{\"\u{ff43}\u{ff55}\u{ff53}\u{ff54}\u{ff4f}\u{ff4d}\u{ff45}\u{ff52}\u{ff3f}\u{ff49}\u{ff44}\":\"C-731284\"}",
        "{\"customer\u{200b}_id\":\"C-731284\"}",
        "{\"customer_id\":{\"\u{ff56}\u{ff41}\u{ff4c}\u{ff55}\u{ff45}\":\"C-731284\"}}",
        "{\"customer\\u200b_id\":\"C-731284\"}",
        "{\"customer\u{2010}id\":\"C-731284\"}",
        "{\"customer\u{2212}id\":\"C-731284\"}",
    ] {
        let cleaned = protected(&pipeline, &active, input);
        assert!(!cleaned.contains("731284"), "{input} leaked: {cleaned}");
    }
    for input in [
        "{\"\u{ff4f}\u{ff52}\u{ff44}\u{ff45}\u{ff52}\u{ff3f}\u{ff49}\u{ff44}\":\"O-731284\"}",
        "{\"customer\u{200b}s\":{\"id\":\"O-731284\"}}",
        "{\"customer_id\u{200b}_hash\":\"O-731284\"}",
    ] {
        assert_eq!(protected(&pipeline, &active, input), input);
    }
}

/// An array between a bound parent and its value key keeps the binding; it never reaches
/// through an unrelated object below the array.
#[test]
fn arrays_between_a_label_and_its_value_keep_the_binding() {
    let (pipeline, active) = stock();
    for input in [
        r#"{"customer_id":[{"value":"C-731284"}]}"#,
        r#"{"customer_id":[["C-731284"]]}"#,
        r#"{"customer":[{"id":"C-731284","name":"Acme"}]}"#,
        r#"{"employee_number":[{"nr":"E-731284"},{"nr":"E-731285"}]}"#,
    ] {
        let cleaned = protected(&pipeline, &active, input);
        assert!(!cleaned.contains("73128"), "{input} leaked: {cleaned}");
    }
    for input in [
        r#"{"customer_id":[{"meta":{"value":"O-731284"}}]}"#,
        r#"{"customer":[{"value":"O-731284"}]}"#,
    ] {
        assert_eq!(protected(&pipeline, &active, input), input);
    }
}

/// A session-owned token inside a labelled leaf splits it; the rest of the identifier is
/// still protected (possibly sensitive under `[outcomes]`), and the owned token keeps its
/// authority and restores to its own raw value.
#[test]
fn owned_tokens_in_a_labelled_leaf_never_expose_the_rest() {
    let field = gaze_types::FieldProvenance::new(
        path(&["customer_id"]),
        gaze_types::JsonScalarType::String,
        gaze_types::FieldEvidence::ValidatedParse,
    );
    let dictionaries = DictionaryBundle::default();
    let (pipeline, active) = stock();
    let session = Session::new(Scope::Ephemeral).expect("session");
    let context = gaze::ProtectionContext::strict(active.as_slice(), &dictionaries);
    let mut transaction = session.begin_transaction();
    let email = pipeline
        .protect_text_transaction(&mut transaction, "synthetic@example.invalid", context)
        .expect("email protects");
    assert!(!email.contains("example.invalid"), "{email}");
    for leaf in [format!("{email} C-731284"), format!("C-731284/{email}")] {
        let clean = pipeline
            .protect_text_transaction(&mut transaction, &leaf, context.with_field(&field))
            .expect("labelled leaf protects");
        assert!(!clean.contains("731284"), "{leaf} leaked: {clean}");
        assert!(
            clean.contains(&email),
            "owned token keeps its authority: {clean}"
        );
    }
    // The owned token alone, or with only separators, adds nothing.
    let clean = pipeline
        .protect_text_transaction(
            &mut transaction,
            &format!(" {email} "),
            context.with_field(&field),
        )
        .expect("owned token leaf");
    assert_eq!(clean, format!(" {email} "));
    transaction.commit().expect("commit");

    // Under `possibly_sensitive = "refuse"` the split leaf refuses, typed, at the field.
    let (refuse, active) = pipeline_for_probe("[outcomes]\npossibly_sensitive = \"refuse\"\n");
    let session = Session::new(Scope::Ephemeral).expect("session");
    let context = gaze::ProtectionContext::strict(active.as_slice(), &dictionaries);
    let mut transaction = session.begin_transaction();
    let email = refuse
        .protect_text_transaction(&mut transaction, "synthetic@example.invalid", context)
        .expect("email protects");
    match refuse.protect_text_transaction(
        &mut transaction,
        &format!("{email} C-731284"),
        context.with_field(&field),
    ) {
        Err(ProtectionError::Untransformable {
            reason, field_path, ..
        }) => {
            assert_eq!(reason, UntransformableReason::NoSafeRendering);
            assert_eq!(field_path, path(&["customer_id"]));
        }
        other => panic!("typed refusal expected, got {other:?}"),
    }
}

/// A direct labelled-number refusal and a repeat (D6) refusal of the same document are named
/// together: the first refusal stage never hides a later one.
#[test]
fn direct_and_repeat_refusals_are_named_together() {
    let (pipeline, active) = stock();
    let error = refusal(
        &pipeline,
        &active,
        r#"{"customer_id":731284,"employee_id":"654321","qty":654321}"#,
    );
    let ProtectionError::Untransformable {
        reason,
        field_path,
        others,
    } = error
    else {
        panic!("typed refusal expected, got {error:?}");
    };
    assert_eq!(reason, UntransformableReason::JsonNumberNoTextOnlyPath);
    assert_eq!(field_path, path(&["customer_id"]));
    assert_eq!(
        others,
        vec![(
            UntransformableReason::JsonNumberNoTextOnlyPath,
            path(&["qty"])
        )]
    );
    // A repeat into a key joins a direct refusal too, in document order.
    let error = refusal(
        &pipeline,
        &active,
        r#"{"employee_id":"654321","654321":1,"customer_id":731284}"#,
    );
    let ProtectionError::Untransformable {
        field_path, others, ..
    } = error
    else {
        panic!("typed refusal expected, got {error:?}");
    };
    assert_eq!(field_path, path(&["654321"]));
    assert_eq!(
        others,
        vec![(
            UntransformableReason::JsonNumberNoTextOnlyPath,
            path(&["customer_id"])
        )]
    );
}

/// A possibly sensitive value refused by `possibly_sensitive = "refuse"` keeps its outcome
/// and reason in the audit row; the refusal disposition is the row's provenance stage.
#[test]
fn refused_possible_values_keep_their_outcome_in_the_audit() {
    use gaze_types::{PossiblySensitiveReason, ProtectionOutcome};
    let custom = |name: &str| gaze::PiiClass::custom(name).unwrap();
    let rows = Rows::default();
    let (refuse, active) = pipeline_for_probe("[outcomes]\npossibly_sensitive = \"refuse\"\n");
    let refuse = refuse.with_redaction_logger(rows.clone());
    refusal(&refuse, &active, r#"{"customer_id":"pending review"}"#);
    refusal(&refuse, &active, r#"{"employee_id":44190}"#);
    let entries = rows.0.lock().unwrap();
    let possible = entries
        .iter()
        .find(|row| row.class == custom("customer_id"))
        .expect("refused possible row");
    assert_eq!(
        possible.protection_outcome().unwrap(),
        Some(ProtectionOutcome::PossiblySensitive(
            PossiblySensitiveReason::LabelValueShapeUnclear
        ))
    );
    assert_eq!(
        possible.provenance_stage.as_deref(),
        Some("primary_pipeline.outcome_refusal")
    );
    let confirmed = entries
        .iter()
        .find(|row| row.class == custom("employee_id"))
        .expect("refused confirmed row");
    assert_eq!(
        confirmed.protection_outcome().unwrap(),
        Some(ProtectionOutcome::ConfirmedUntransformable(
            UntransformableReason::JsonNumberNoTextOnlyPath
        ))
    );
    assert_eq!(
        confirmed.provenance_stage.as_deref(),
        Some("primary_pipeline.outcome_refusal")
    );
}

/// Finding-3 dispositions for the bytes beside an owned token in a labelled leaf. The default
/// (`protect`) covers every remaining identifier byte and restores exactly; `pass_audited`
/// forwards them raw but must write the possibly-sensitive audit row for that leaf. Even a
/// remainder that is itself a complete identifier shape stays possibly sensitive: the owned
/// token's raw value may be part of the identifier, so a fragment never proves the whole.
#[test]
fn owned_token_remainder_dispositions_are_explicit() {
    use gaze_types::{PossiblySensitiveReason, ProtectionOutcome};
    let field = gaze_types::FieldProvenance::new(
        path(&["customer_id"]),
        gaze_types::JsonScalarType::String,
        gaze_types::FieldEvidence::ValidatedParse,
    );
    let dictionaries = DictionaryBundle::default();

    // Default: the remainder becomes one token, separators stay, restore is byte-exact.
    let (pipeline, active) = stock();
    let session = Session::new(Scope::Ephemeral).expect("session");
    let context = gaze::ProtectionContext::strict(active.as_slice(), &dictionaries);
    let mut transaction = session.begin_transaction();
    let email = pipeline
        .protect_text_transaction(&mut transaction, "synthetic@example.invalid", context)
        .expect("email protects");
    let clean = pipeline
        .protect_text_transaction(
            &mut transaction,
            &format!("{email} C-731284"),
            context.with_field(&field),
        )
        .expect("labelled leaf protects");
    let rest = clean
        .strip_prefix(&format!("{email} "))
        .unwrap_or_else(|| panic!("owned token and separator kept: {clean}"));
    assert!(
        rest.starts_with('<') && rest.ends_with('>') && !rest.contains(' '),
        "every remaining identifier byte is one token: {clean}"
    );
    transaction.commit().expect("commit");
    assert_eq!(
        session.restore_strict_text(&clean).expect("restore"),
        "synthetic@example.invalid C-731284"
    );

    // `pass_audited`: the remainder passes raw, with a possibly sensitive audit row.
    let rows = Rows::default();
    let (pass, active) = pipeline_for_probe("[outcomes]\npossibly_sensitive = \"pass_audited\"\n");
    let pass = pass.with_redaction_logger(rows.clone());
    let session = Session::new(Scope::Ephemeral).expect("session");
    let context = gaze::ProtectionContext::strict(active.as_slice(), &dictionaries);
    let mut transaction = session.begin_transaction();
    let email = pass
        .protect_text_transaction(&mut transaction, "synthetic@example.invalid", context)
        .expect("email protects");
    rows.0.lock().unwrap().clear();
    let clean = pass
        .protect_text_transaction(
            &mut transaction,
            &format!("{email} C-731284"),
            context.with_field(&field),
        )
        .expect("labelled leaf passes");
    assert_eq!(
        clean,
        format!("{email} C-731284"),
        "known limit: passes raw"
    );
    let entries = rows.0.lock().unwrap();
    let passed = entries
        .iter()
        .find(|row| row.class == gaze::PiiClass::custom("customer_id").unwrap())
        .expect("pass_audited row for the labelled leaf");
    assert_eq!(passed.action, gaze::Action::Preserve);
    assert_eq!(
        passed.protection_outcome().unwrap(),
        Some(ProtectionOutcome::PossiblySensitive(
            PossiblySensitiveReason::LabelValueShapeUnclear
        ))
    );
    assert_eq!(passed.field_path_depth, Some(1));
}
