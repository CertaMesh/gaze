use serde_json::json;

use super::*;

fn rows<'a>(
    text: &'a str,
    spans: &[(Range<usize>, FieldProvenance)],
) -> Vec<(&'a str, Vec<String>, JsonScalarType, FieldEvidence)> {
    spans
        .iter()
        .map(|(range, field)| {
            (
                &text[range.clone()],
                field
                    .path
                    .segments()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                field.json_type,
                field.evidence,
            )
        })
        .collect()
}

fn path(segments: &[&str]) -> Vec<String> {
    segments
        .iter()
        .map(|segment| (*segment).to_owned())
        .collect()
}

fn caller(value: serde_json::Value) -> CallerFields {
    CallerFields::from_map(value.as_object().unwrap())
}

/// Located fields when `customer_id` is the only structured label.
fn spans_of(
    text: &str,
    caller: &CallerFields,
) -> Result<Vec<(Range<usize>, FieldProvenance)>, crate::ProtectionError> {
    document_field_spans(text, caller, &|path| path.last() == Some(&"customer_id"))
}

#[test]
fn strict_json_documents_yield_every_scalar_leaf_in_source_spelling() {
    let text = "\n {\"customer_id\":\"C-731284\",\"n\":[731284,true,null,\"\"],\"q\":\"a\\\"b\",\"straße\":\"Müller\"}";
    let spans = spans_of(text, &CallerFields::default()).unwrap();
    use FieldEvidence::ValidatedParse as V;
    assert_eq!(
        rows(text, &spans),
        [
            (
                "C-731284",
                path(&["customer_id"]),
                JsonScalarType::String,
                V
            ),
            ("731284", path(&["n", "0"]), JsonScalarType::Number, V),
            ("true", path(&["n", "1"]), JsonScalarType::Bool, V),
            ("null", path(&["n", "2"]), JsonScalarType::Null, V),
            ("a\\\"b", path(&["q"]), JsonScalarType::String, V),
            ("Müller", path(&["straße"]), JsonScalarType::String, V),
        ]
    );
}

#[test]
fn tool_argument_fields_retain_source_ranges() {
    let text = r#"{"tool_calls":[{"function":{"arguments":"{\"city\":\"\ud83d\ude00Oslo\",\"days\":7}"}}]}"#;
    let spans = spans_of(text, &CallerFields::default()).unwrap();
    let inner: Vec<_> = rows(text, &spans)
        .into_iter()
        .filter(|(_, p, _, _)| p.len() == 5)
        .collect();
    assert_eq!(inner.len(), 2);
    assert_eq!(inner[0].0, r"\ud83d\ude00Oslo");
    assert_eq!(inner[0].1.last().unwrap(), "city");
    assert_eq!(inner[1].0, "7");
    assert_eq!(inner[1].2, JsonScalarType::Number);
}

#[test]
fn documents_that_do_not_parse_strictly_get_no_parse_context() {
    for text in [
        "",
        "customer_id: C-731284",
        "\"C-731284\"",
        "731284",
        "{\"customer_id\":\"C-731284\"",
        "{\"customer_id\":\"A\",\"customer_id\":\"B\"}",
        "{\"customer_id\":\"C-731284\"} trailing prose",
        "{'customer_id': 'C-731284'}",
        "prefix {\"customer_id\":\"C-731284\"}",
    ] {
        assert!(
            spans_of(text, &CallerFields::default()).unwrap().is_empty(),
            "{text:?} must fall back to legacy detection"
        );
    }
}

#[test]
fn caller_fields_locate_declared_values_without_cutting_words() {
    let fields = caller(json!({
        "customer": {"id": "C-731284", "tags": ["vip", 731284]},
        "flag": true,
        "empty": "",
        "nothing": null
    }));
    assert_eq!(
        fields.len(),
        3,
        "booleans, nulls and empty strings are not locatable"
    );
    let text = "Ticket C-731284 for vip; vipers and XC-731284 and 7312840 stay; total 731284.";
    let spans = spans_of(text, &fields).unwrap();
    use FieldEvidence::CallerDeclared as C;
    let id = || path(&["customer", "id"]);
    let tag = || path(&["customer", "tags", "0"]);
    let number = || path(&["customer", "tags", "1"]);
    // A hyphen is a word boundary, so the declared number inside `XC-731284` is located too;
    // `XC-731284`, `vipers` and `7312840` would cut a word and are not.
    assert_eq!(
        rows(text, &spans),
        [
            ("C-731284", id(), JsonScalarType::String, C),
            ("731284", number(), JsonScalarType::Number, C),
            ("vip", tag(), JsonScalarType::String, C),
            ("731284", number(), JsonScalarType::Number, C),
            ("731284", number(), JsonScalarType::Number, C),
        ]
    );
    let starts: Vec<_> = spans.iter().map(|(range, _)| range.start).collect();
    assert_eq!(
        starts,
        [
            7,
            9,
            text.find("vip").unwrap(),
            text.find("XC-").unwrap() + 3,
            text.rfind("731284").unwrap(),
        ]
    );
}

#[test]
fn parsed_and_caller_spans_merge_in_document_order() {
    let text = r#"{"note":"call C-1","id":"C-1"}"#;
    let spans = spans_of(text, &caller(json!({"ref": "C-1"}))).unwrap();
    let starts: Vec<_> = spans
        .iter()
        .map(|(range, field)| (range.start, field.evidence))
        .collect();
    let note = text.find("call").unwrap();
    let first = text.find("C-1").unwrap();
    let second = text.rfind("C-1").unwrap();
    assert_eq!(
        starts,
        [
            (note, FieldEvidence::ValidatedParse),
            (first, FieldEvidence::CallerDeclared),
            (second, FieldEvidence::ValidatedParse),
            (second, FieldEvidence::CallerDeclared),
        ]
    );
}

#[test]
fn caller_field_debug_never_shows_keys_or_values() {
    let fields = caller(json!({"private_key_name": "private-value"}));
    let debug = format!("{fields:?}");
    assert!(!debug.contains("private"), "{debug}");
    assert!(debug.contains("count: 1"));
}

#[test]
fn spans_project_onto_the_normalized_view() {
    // NBSP folds to a space (2 bytes -> 1), a joiner disappears, fullwidth digits fold to ASCII.
    let text = "{\"a\":\"x\u{00A0}y\",\"b\":\"j\u{200D}k\",\"c\":\"\u{FF11}\u{FF12}\"}";
    let normalized = crate::normalize::normalize(text);
    let spans = spans_of(text, &CallerFields::default()).unwrap();
    let projected = project_to_normalized(&spans, &normalized.spans, &normalized.text);
    let values: Vec<_> = projected
        .iter()
        .map(|(range, _)| &normalized.text[range.clone()])
        .collect();
    assert_eq!(values, ["x y", "jk", "12"]);
}

#[test]
fn projection_drops_ranges_that_would_split_a_normalized_character() {
    let text = "ab\u{00A0}cd";
    let normalized = crate::normalize::normalize(text);
    let field = FieldProvenance::new(
        FieldPath::new(["k".to_owned()]),
        JsonScalarType::String,
        FieldEvidence::CallerDeclared,
    );
    // Starts inside the two-byte NBSP: no normalized byte lies wholly inside, so the
    // range shrinks to "cd" rather than claiming the folded space.
    let inside = vec![(3..6, field.clone()), (2..3, field)];
    let projected = project_to_normalized(&inside, &normalized.spans, &normalized.text);
    let values: Vec<_> = projected
        .iter()
        .map(|(range, _)| &normalized.text[range.clone()])
        .collect();
    assert_eq!(values, ["cd"]);
}

/// Wrap `document` as the string value of a one-key object, `levels` times over. Backslash
/// escaping doubles the text with every level, so only this spelling reaches the level limit.
fn carried(document: &str, levels: usize) -> String {
    (0..levels).fold(document.to_owned(), |inner, _| {
        let inner = inner.replace('\\', r"\u005c").replace('"', r"\u0022");
        format!(r#"{{"body":"{inner}"}}"#)
    })
}

/// The same document as a serializer writes it. Keep `levels` small: the text doubles.
fn serialized(document: &str, levels: usize) -> String {
    (0..levels).fold(document.to_owned(), |inner, _| {
        json!({ "body": inner }).to_string()
    })
}

#[test]
fn carried_documents_keep_exact_source_ranges_at_every_level() {
    let inner = r#"{"name":"a\"\n\u00fc\ud83d\ude00z","n":-7.5,"list":["\\",true]}"#;
    let texts = (0..=MAX_CARRIED_LEVELS)
        .map(|levels| (levels, carried(inner, levels)))
        .chain((1..=12).map(|levels| (levels, serialized(inner, levels))));
    for (levels, text) in texts {
        let spans = spans_of(&text, &CallerFields::default()).unwrap();
        let leaves: Vec<_> = spans
            .iter()
            .map(|(range, field)| {
                let mut value = text[range.clone()].to_owned();
                if field.json_type == JsonScalarType::String {
                    // One decode per level that escaped this literal.
                    for _ in 0..=levels {
                        value = crate::spelling::decode_json_string_content(&value).unwrap();
                    }
                }
                let segments = field.path.segments();
                assert!(segments[..levels].iter().all(|key| *key == "body"));
                (segments[levels..].join("/"), value)
            })
            .collect();
        let expected = [
            ("name", "a\"\nü😀z"),
            ("n", "-7.5"),
            ("list/0", "\\"),
            ("list/1", "true"),
        ]
        .map(|(path, value)| (path.to_owned(), value.to_owned()));
        assert_eq!(leaves, expected, "level {levels}");
    }
}

#[test]
fn carried_documents_past_a_limit_refuse() {
    let refused = |text: &str| {
        assert!(matches!(
            spans_of(text, &CallerFields::default()),
            Err(crate::ProtectionError::Provenance)
        ));
    };
    refused(&carried(r#"{"n":1}"#, MAX_CARRIED_LEVELS + 1));
    let ones = |count: usize| format!("[{}]", vec!["1"; count].join(","));
    // Two documents that fit on their own share one occurrence budget.
    let half = ones(MAX_CARRIED_OCCURRENCES / 2 + 1);
    assert!(spans_of(&json!({ "a": half }).to_string(), &CallerFields::default()).is_ok());
    refused(&json!({ "a": half, "b": half }).to_string());
    refused(&json!({ "a": format!("{}{}", "[".repeat(200), "]".repeat(200)) }).to_string());
}

#[test]
fn strings_that_only_resemble_documents_stay_one_leaf() {
    for value in [
        "{",
        "[draft] reply",
        "{name}",
        "[1] see note",
        r#""quoted""#,
        "12",
        r#"{"a":1,"a":2}"#,
    ] {
        let text = json!({ "note": value }).to_string();
        let spans = spans_of(&text, &CallerFields::default()).unwrap();
        assert_eq!(spans.len(), 1, "{value}");
        assert_eq!(spans[0].1.path.segments(), ["note"], "{value}");
    }
    // A document under a label is one labelled value.
    let text = json!({"customer_id": r#"{"n":1}"#}).to_string();
    let spans = spans_of(&text, &CallerFields::default()).unwrap();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].1.json_type, JsonScalarType::String);
}
