//! JSON-text carriers on the request path: labelled fields inside OpenAI `arguments` bind with
//! the stock `core` activation, including when a session-owned token splits a labelled leaf.
//! All values are synthetic.
use super::*;

fn stock() -> (Pipeline, Vec<LocaleTag>) {
    let core = gaze_assembly::CorePipelineConfig::new().build().unwrap();
    let locales = core.locale_chain().as_slice().to_vec();
    (core.into_pipeline(), locales)
}

fn arguments_body(arguments: &str) -> Value {
    serde_json::json!({
        "model":"gpt-test",
        "messages":[
            {"role":"user","content":"look up the record"},
            {"role":"assistant","content":null,"tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"lookup","arguments":arguments}}
            ]}
        ]
    })
}

fn forwarded_arguments(body: &Value) -> String {
    body.pointer("/messages/1/tool_calls/0/function/arguments")
        .and_then(Value::as_str)
        .unwrap()
        .to_owned()
}

// fixture-cited(crates/gaze-proxy/src/server/json_carrier_tests.rs:server::json_carrier_tests::owned_token_in_a_labelled_argument_never_exposes_the_rest)
const SYNTHETIC_EMAIL: &str = "synthetic@example.invalid";

#[test]
fn owned_token_in_a_labelled_argument_never_exposes_the_rest() {
    let (pipeline, locales) = stock();
    let session = Session::new(Scope::Conversation("synthetic-json-carrier".into())).unwrap();
    let owned = session
        .tokenize(&gaze::PiiClass::Email, SYNTHETIC_EMAIL)
        .unwrap();
    // Expanded, this value's quote breaks the arguments' JSON, so discovery cannot read their
    // fields and the fragment alone protects the rest.
    let quoted_raw = "ab\"c1234xyz";
    let quoted = session
        .tokenize(&gaze::PiiClass::custom("password").unwrap(), quoted_raw)
        .unwrap();
    let adapter = crate::adapters::OpenAiAdapter::new(Url::parse("http://127.0.0.1:1").unwrap());
    // The ID after the token may start with a JSON escape (`\n`, `\u0043` for `C`); the
    // protected fragment must never split the escape and break the arguments' JSON. The repeat
    // sweep skips values as short as `E-7`, so only their own label protects them.
    for (owned, raw, rest, employee) in [
        (&owned, SYNTHETIC_EMAIL, " C-731284", "E-7"),
        (&owned, SYNTHETIC_EMAIL, r" \nC-731286", "E-731287"),
        (&owned, SYNTHETIC_EMAIL, r"\u0043-731288", "E-731289"),
        (&quoted, quoted_raw, " C-731290", "E-731291"),
        (&quoted, quoted_raw, r" \nC-731292", "E-731293"),
    ] {
        let customer = format!("{owned}{rest}");
        let arguments = format!(r#"{{"customer_id":"{customer}","employee_id":"{employee}"}}"#);
        let mut body = arguments_body(&arguments);
        let staged = redact_surfaces(
            DEFAULT_MAX_REQUEST_BYTES,
            &pipeline,
            &session,
            adapter.request_pii_surfaces(&mut body),
            &locales,
            &DictionaryBundle::default(),
        )
        .unwrap();
        let clean = forwarded_arguments(&body);
        assert!(
            !clean.contains("7312") && !clean.contains(employee),
            "{clean}"
        );
        assert!(
            clean.contains(owned),
            "owned token keeps its authority: {clean}"
        );
        let inner: Value = serde_json::from_str(&clean)
            .unwrap_or_else(|error| panic!("arguments stay JSON ({error}): {clean}"));
        assert!(inner["customer_id"].is_string() && inner["employee_id"].is_string());
        staged.transaction.commit().unwrap();
        // Restore expands every token, the owned one included, back to the raw arguments.
        assert_eq!(
            session.restore_strict_text(&clean).unwrap(),
            arguments.replace(owned, raw)
        );
    }
}

#[test]
fn labelled_numbers_in_arguments_refuse_typed_and_unlabelled_stay() {
    let (pipeline, locales) = stock();
    let session = Session::new(Scope::Ephemeral).unwrap();
    let adapter = crate::adapters::OpenAiAdapter::new(Url::parse("http://127.0.0.1:1").unwrap());
    let mut body = arguments_body(r#"{"customer_id":731284,"limit":20}"#);
    let refused = redact_surfaces(
        DEFAULT_MAX_REQUEST_BYTES,
        &pipeline,
        &session,
        adapter.request_pii_surfaces(&mut body),
        &locales,
        &DictionaryBundle::default(),
    );
    match refused {
        Err(ProxyError::Refused { refusal }) => assert!(matches!(
            refusal.error,
            gaze::ProtectionError::Untransformable {
                reason: gaze_types::UntransformableReason::JsonNumberNoTextOnlyPath,
                ..
            }
        )),
        Err(other) => panic!("typed refusal expected, got {other:?}"),
        Ok(_) => panic!("typed refusal expected, got success"),
    }

    let unlabelled = r#"{"count":731284,"batch_id":"O-731284"}"#;
    let mut body = arguments_body(unlabelled);
    let staged = redact_surfaces(
        DEFAULT_MAX_REQUEST_BYTES,
        &pipeline,
        &session,
        adapter.request_pii_surfaces(&mut body),
        &locales,
        &DictionaryBundle::default(),
    )
    .unwrap();
    drop(staged);
    assert_eq!(forwarded_arguments(&body), unlabelled);
}

#[test]
fn numeric_admission_controls_belong_to_one_route_and_position() {
    let openai = LegacyRoute::from_endpoint("openai", "/v1/chat/completions");
    let gemini = LegacyRoute::from_endpoint("gemini", "/v1beta/models/test:generateContent");
    for (segments, openai_control, gemini_control) in [
        (vec!["seed"], true, false),
        (vec!["generation_config", "seed"], false, true),
        (vec!["properties", "seed"], false, false),
    ] {
        let path = gaze_types::FieldPath::new(segments.into_iter().map(str::to_owned));
        assert_eq!(openai.numeric_control(&path), openai_control);
        assert_eq!(gemini.numeric_control(&path), gemini_control);
        assert!(!LegacyRoute::Other.numeric_control(&path));
    }
}

#[test]
fn plain_integer_reads_only_integers_of_identifier_length() {
    for (spelling, plain) in [
        ("-12025550142", Some("12025550142")),
        ("12025550142.0", Some("12025550142")),
        ("1.2025550142e10", Some("12025550142")),
        ("0.0012025550142E+13", Some("12025550142")),
        ("120255501420e-1", Some("12025550142")),
        ("12e2", Some("1200")),
        ("12025550142", None),
        ("12025550142.5", None),
        ("1.5", None),
        ("1e-3", None),
        ("0", None),
        ("-0.0", None),
        ("1e40", None),
        ("1e99999999999999999999", None),
        ("1e-9223372036854775808", None),
        ("1e9223372036854775807", None),
    ] {
        assert_eq!(plain_integer(spelling).as_deref(), plain, "{spelling}");
    }
}
