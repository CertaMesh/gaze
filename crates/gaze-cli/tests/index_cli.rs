// `gaze index search` always needs an output safety net; these tests use a mock OPF with a
// stand-in checkpoint, which only the test-only `gaze-opf-fixture` executable accepts.
#![cfg(all(feature = "index", feature = "opf-test-fixture"))]

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use assert_cmd::Command;
use gaze::Rulepack;
use serial_test::file_serial;

#[path = "support/token_assertions.rs"]
mod token_assertions;
use token_assertions::without_tokens;

#[path = "support/opf_checkpoint.rs"]
mod opf_checkpoint;
use opf_checkpoint::{
    opf_checkpoint_digest, opf_fixture_bin, write_opf_checkpoint_artifacts,
    OPF_CHECKPOINT_DIGEST_ENV,
};

const DOMAIN: &str = "local_owner/support_notes/v1";
const TEST_INDEX_KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const WRONG_INDEX_KEY: &str = "202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f";

fn test_subprocess_timeout_ms() -> String {
    let seconds = std::env::var("GAZE_TEST_SUBPROCESS_TIMEOUT_SECS")
        .map(|value| {
            value
                .parse::<u64>()
                .expect("test subprocess timeout must be an integer")
        })
        .unwrap_or(60);
    assert!(seconds > 0, "test subprocess timeout must be positive");
    seconds.saturating_mul(1_000).to_string()
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_then_search_returns_tokenized_hits_without_raw_values() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(
        corpus.join("alpha.md"),
        "\
Name: Dr. Schmidt
Email: alice@example.invalid
Organization: Globex GmbH
Case ID: CASE-001
Support note references a local-only index fixture.
",
    )
    .expect("write alpha");
    fs::write(
        corpus.join("beta.md"),
        "\
Name: Prof. Weber
Email: weber@example.invalid
Organization: Initech AG
Case ID: CASE-002
Second support note for search isolation.
",
    )
    .expect("write beta");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(
        ingest.status.success(),
        "ingest failed: stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    let search = gaze_index_command(&index_env)
        .args(["search", "alice@example.invalid"])
        .args(["--class", "email", "--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search");
    assert!(
        search.status.success(),
        "search failed: stderr={}",
        String::from_utf8_lossy(&search.stderr)
    );

    let stdout = String::from_utf8(search.stdout).expect("utf8 stdout");
    assert!(stdout.contains("doc: doc:"));
    assert!(stdout.contains(":Email_"));
    assert!(stdout.contains("raw PII never shown (owner-side only)"));

    for raw in [
        "Dr. Schmidt",
        "alice@example.invalid",
        "Globex GmbH",
        "CASE-001",
        "Prof. Weber",
        "weber@example.invalid",
        "Initech AG",
        "CASE-002",
    ] {
        assert!(
            !stdout.contains(raw),
            "search stdout leaked raw fixture value {raw}: {stdout}"
        );
    }
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_preserves_a_zero_width_label_boundary_but_does_not_split_compact_labels() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let env = index_ner(&temp);
    fs::create_dir(&corpus).unwrap();
    fs::write(
        corpus.join("fields.md"),
        "Notes: café\ncustomer\u{200b}id： QR8X7VT\ncustomerid: compact fixture\n",
    )
    .unwrap();

    let ingest = gaze_index_command(&env)
        .arg("ingest")
        .arg(&corpus)
        .arg("--index-path")
        .arg(&index)
        .output()
        .unwrap();
    assert!(ingest.status.success(), "{ingest:?}");
    assert!(String::from_utf8_lossy(&ingest.stdout)
        .lines()
        .any(|line| line == "entities: 1"));

    for class in [&[][..], &["--class", "custom:customer_id"]] {
        let search = gaze_index_command(&env)
            .args(["search", "QR8X7VT"])
            .args(class)
            .arg("--index-path")
            .arg(&index)
            .output()
            .unwrap();
        assert!(search.status.success(), "{search:?}");
        let stdout = String::from_utf8(search.stdout).unwrap();
        assert!(stdout.contains(":Custom:customer_id_"));
        assert!(!stdout.contains("QR8X7VT"));
        assert!(stdout.contains("customerid: compact fixture"));
    }
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_tokenizes_ner_only_prose_without_raw_persistence() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(
        corpus.join("safety-net-only.md"),
        "\
Support summary mentions Dr. Schmidt after triage.
",
    )
    .expect("write safety-net-only");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(
        ingest.status.success(),
        "ingest failed: stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    let search = gaze_index_command(&index_env)
        .args(["search", "Dr. Schmidt"])
        .args(["--class", "name", "--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search");
    assert!(
        search.status.success(),
        "search failed: stderr={}",
        String::from_utf8_lossy(&search.stderr)
    );

    let stdout = String::from_utf8(search.stdout).expect("utf8 stdout");
    assert!(stdout.contains("doc: doc:"));
    assert!(stdout.contains(":Name_"));
    assert!(
        !stdout.contains("Dr. Schmidt"),
        "search stdout leaked raw fixture value: {stdout}"
    );

    let sealed = fs::read(index.join("index.json")).expect("read sealed index");
    assert!(sealed.starts_with(b"GAZEIDX1"));
    assert!(
        !bytes_contain(&sealed, b"Dr. Schmidt"),
        "sealed index bytes contain raw fixture value"
    );
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_accepts_resolvable_residual_suspects_by_default_without_raw_persistence() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner_with_residual_opf(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(
        corpus.join("residual.md"),
        "\
Email: alice@example.invalid
Support summary mentions Dr. Schmidt marker after triage.
",
    )
    .expect("write residual");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(
        ingest.status.success(),
        "default residual ingest failed: stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    let search = gaze_index_command(&index_env)
        .args(["search", "alice@example.invalid"])
        .args(["--class", "email", "--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search");
    assert!(
        search.status.success(),
        "search failed: stderr={}",
        String::from_utf8_lossy(&search.stderr)
    );

    let stdout = String::from_utf8(search.stdout).expect("utf8 stdout");
    assert!(stdout.contains(":Email_"));
    for raw in ["alice@example.invalid", "Dr. Schmidt"] {
        assert!(
            !stdout.contains(raw),
            "search stdout leaked raw fixture value {raw}: {stdout}"
        );
    }

    let sealed = fs::read(index.join("index.json")).expect("read sealed index");
    assert!(sealed.starts_with(b"GAZEIDX1"));
    for raw in [
        b"alice@example.invalid".as_slice(),
        b"Dr. Schmidt".as_slice(),
    ] {
        assert!(
            !bytes_contain(&sealed, raw),
            "sealed index bytes contain raw fixture value"
        );
    }
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_strict_residual_mode_fails_closed_with_reason() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner_with_residual_opf(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(
        corpus.join("strict.md"),
        "\
Support summary mentions Dr. Schmidt marker after triage.
",
    )
    .expect("write strict");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args([
            "--on-residual",
            "strict",
            "--domain",
            DOMAIN,
            "--index-path",
        ])
        .arg(&index)
        .output()
        .expect("run index ingest");

    assert!(
        !ingest.status.success(),
        "strict residual ingest unexpectedly succeeded"
    );
    assert_eq!(ingest.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&ingest.stderr);
    assert!(
        stderr.contains(
            r#"{"error":"SafetyNetFallback","exit":3,"reason":"safety_net_fallback_residual_suspect"}"#
        ),
        "stderr={stderr}"
    );
    assert!(
        !stderr.contains("index operation failed closed"),
        "stderr swallowed the real reason: {stderr}"
    );
    assert!(
        !stderr.contains("Dr. Schmidt"),
        "stderr leaked raw fixture value: {stderr}"
    );
}

/// A failing safety net is reported as the same typed `SafetyNet` error `gaze clean` prints,
/// not as free-text detail.
#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_reports_a_safety_net_failure_as_a_typed_variant() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index_env = index_env(&temp, "print(\"not json\")\n");
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(corpus.join("note.md"), "Name: Dr. Schmidt\n").expect("write");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(temp.path().join("index"))
        .output()
        .expect("run index ingest");

    assert_eq!(ingest.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&ingest.stderr);
    assert!(
        stderr.contains(r#"{"error":"SafetyNet","exit":3,"variant":"InvalidOutput"}"#),
        "stderr={stderr}"
    );
    assert!(!stderr.contains("detail"), "stderr={stderr}");
}

/// A labelled JSON number has no reversible rendering. Ingest refuses it with the same typed
/// `Untransformable` error and exit 8 as `gaze clean`, not a `PolicyConfig` detail string.
#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_refuses_an_untransformable_value_with_the_typed_reason() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(corpus.join("record.md"), "{\"customer_id\":731284}\n").expect("write");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");

    assert_eq!(ingest.status.code(), Some(8));
    let stderr = String::from_utf8_lossy(&ingest.stderr);
    assert_eq!(
        stderr,
        "{\"error\":\"Untransformable\",\"exit\":8,\"reason\":\"json_number_no_text_only_path\"}\n"
    );
    assert!(!index.exists(), "a refused ingest must not write an index");
}

/// A name-class sub-word is never tokenized. Default ingest refuses it; an explicit
/// `--on-residual redact` keeps the old behavior and ingests.
#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_refuses_an_untokenizable_residual_by_default_and_redact_ingests() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index_env = index_env(
        &temp,
        r#"spans = []
start = text.find("ummary")
if start >= 0:
    spans.append({"label": "private_person", "start": start, "end": start + 3, "score": 0.99})
print(json.dumps({"text": text, "detected_spans": spans}))
"#,
    );
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(corpus.join("subword.md"), "Support summary after triage.\n").expect("write");

    let ingest = |extra: &[&str], index: &std::path::Path| {
        gaze_index_command(&index_env)
            .arg("ingest")
            .arg(&corpus)
            .args(extra)
            .args(["--domain", DOMAIN, "--index-path"])
            .arg(index)
            .output()
            .expect("run index ingest")
    };
    let refused = ingest(&[], &temp.path().join("default-index"));
    assert_eq!(refused.status.code(), Some(3), "default ingest must refuse");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains(
            r#"{"error":"SafetyNetFallback","exit":3,"reason":"safety_net_fallback_residual_suspect"}"#
        ),
        "stderr={stderr}"
    );

    let redacted = ingest(
        &["--on-residual", "redact"],
        &temp.path().join("redact-index"),
    );
    assert!(
        redacted.status.success(),
        "redact ingest failed: stderr={}",
        String::from_utf8_lossy(&redacted.stderr)
    );
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_search_wrong_key_surfaces_decrypt_reason() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(corpus.join("alpha.md"), "Email: alice@example.invalid\n").expect("write alpha");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(
        ingest.status.success(),
        "ingest failed: stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    let search = gaze_index_command_with_key(&index_env, WRONG_INDEX_KEY)
        .args(["search", "alice@example.invalid"])
        .args(["--class", "email", "--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search");

    assert!(
        !search.status.success(),
        "wrong-key search unexpectedly succeeded"
    );
    let stderr = String::from_utf8_lossy(&search.stderr);
    assert!(stderr.contains("decrypt"), "stderr={stderr}");
    assert!(stderr.contains("aead"), "stderr={stderr}");
    assert!(
        !stderr.contains("index operation failed closed"),
        "stderr swallowed the real reason: {stderr}"
    );
    assert!(
        !stderr.contains("alice@example.invalid"),
        "stderr leaked raw fixture value: {stderr}"
    );
}

#[test]
#[file_serial(gaze_subprocess)]
fn realistic_prose_name_org_email_regression_never_returns_raw_values() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(
        corpus.join("prose.md"),
        "\
Support summary: Alice Mueller from Globex GmbH wrote from alice@example.invalid about onboarding. Follow up next week.
",
    )
    .expect("write prose");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(
        ingest.status.success(),
        "ingest failed: stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );
    let ingest_stdout = String::from_utf8(ingest.stdout).expect("utf8 ingest stdout");
    assert!(
        ingest_stdout.contains("entities: 3"),
        "expected name + org + email entities, got: {ingest_stdout}"
    );

    let search = gaze_index_command(&index_env)
        .args(["search", "alice@example.invalid"])
        .args(["--class", "email", "--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search");
    assert!(
        search.status.success(),
        "search failed: stderr={}",
        String::from_utf8_lossy(&search.stderr)
    );

    let stdout = String::from_utf8(search.stdout).expect("utf8 stdout");
    assert!(stdout.contains("doc: doc:"));
    assert!(stdout.contains(":Email_"));
    assert!(stdout.contains(":Name_"));
    for raw in ["Alice Mueller", "Globex GmbH", "alice@example.invalid"] {
        assert!(
            !stdout.contains(raw),
            "realistic prose search stdout leaked raw fixture value {raw}: {stdout}"
        );
    }
}

/// Every emitted class in the policy-less `core` rulepack has a synthetic fixture here.
/// IPv4 and IPv6 get separate rows because they use separate recognizers. The field-only
/// case ID keeps each document searchable when the core floor is removed for mutation testing.
/// The fake output net reports nothing, so only the deterministic floor can protect values.
#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_tokenizes_core_identifiers_so_search_never_shows_them_raw() {
    struct CoreCase {
        class: &'static str,
        line: &'static str,
        raw: &'static str,
        token: &'static str,
    }

    // Classes and active shapes: embedded/core.toml and docs/reference/redaction-classes.md.
    // Validator-passing values come from the recognizer tests; all records are synthetic.
    let cases = [
        CoreCase {
            class: "email",
            line: "Contact alice@example.invalid",
            raw: "alice@example.invalid",
            token: ":Email_",
        },
        CoreCase {
            class: "name",
            line: "From: \"Ada Example\" <ada@example.invalid>",
            raw: "Ada Example",
            token: ":Name_",
        },
        CoreCase {
            class: "phone",
            line: "Phone +1-555-0100",
            raw: "+1-555-0100",
            token: ":Custom:phone_",
        },
        CoreCase {
            class: "iban",
            line: "IBAN AT61 1904 3002 3457 3201",
            raw: "AT61 1904 3002 3457 3201",
            token: ":Custom:iban_",
        },
        CoreCase {
            class: "credit_card",
            line: "Card 4111 1111 1111 1111",
            raw: "4111 1111 1111 1111",
            token: ":Custom:credit_card_",
        },
        CoreCase {
            class: "ip_address/v4",
            line: "Router IP 10.1.2.3",
            raw: "10.1.2.3",
            token: ":Custom:ip_address_",
        },
        CoreCase {
            class: "ip_address/v6",
            line: "Router IPv6 2001:db9::1",
            raw: "2001:db9::1",
            token: ":Custom:ip_address_",
        },
        CoreCase {
            class: "eth_address",
            line: "Wallet 0x52908400098527886E0F7030069857D2E4169EE7",
            raw: "0x52908400098527886E0F7030069857D2E4169EE7",
            token: ":Custom:eth_address_",
        },
        CoreCase {
            class: "aadhaar",
            line: "Aadhaar 2345 6789 0124",
            raw: "2345 6789 0124",
            token: ":Custom:aadhaar_",
        },
        CoreCase {
            class: "nir",
            line: "NIR 190010100100058",
            raw: "190010100100058",
            token: ":Custom:nir_",
        },
        CoreCase {
            class: "steuer_id",
            line: "Steuer-ID 48 954 371 207",
            raw: "48 954 371 207",
            token: ":Custom:steuer_id_",
        },
        CoreCase {
            class: "vat_id",
            line: "USt-IdNr DE294581776",
            raw: "DE294581776",
            token: ":Custom:vat_id_",
        },
        CoreCase {
            class: "bsn",
            line: "BSN 111222333",
            raw: "111222333",
            token: ":Custom:bsn_",
        },
        CoreCase {
            class: "cpf",
            line: "CPF 529.982.247-25",
            raw: "529.982.247-25",
            token: ":Custom:cpf_",
        },
        CoreCase {
            class: "cnpj",
            line: "CNPJ 04.252.011/0001-10",
            raw: "04.252.011/0001-10",
            token: ":Custom:cnpj_",
        },
        CoreCase {
            class: "nhs_number",
            line: "NHS number 943 476 5919",
            raw: "943 476 5919",
            token: ":Custom:nhs_number_",
        },
        CoreCase {
            class: "ssn",
            line: "SSN 123-45-6789",
            raw: "123-45-6789",
            token: ":Custom:ssn_",
        },
        CoreCase {
            class: "nino",
            line: "National Insurance Number AB123456C",
            raw: "AB123456C",
            token: ":Custom:nino_",
        },
        CoreCase {
            class: "pan",
            line: "PAN card ABCPA1234F",
            raw: "ABCPA1234F",
            token: ":Custom:pan_",
        },
        CoreCase {
            class: "postal_code",
            line: "Mailing code Z1Z 9Z9",
            raw: "Z1Z 9Z9",
            token: ":Custom:postal_code_",
        },
        CoreCase {
            class: "url",
            line: "Site https://example.invalid/orders",
            raw: "https://example.invalid/orders",
            token: ":Custom:url_",
        },
        CoreCase {
            class: "tax_number",
            line: "Tax number 123-456-789",
            raw: "123-456-789",
            token: ":Custom:tax_number_",
        },
        CoreCase {
            class: "driver_license",
            line: "Driver's license D1234567",
            raw: "D1234567",
            token: ":Custom:driver_license_",
        },
        CoreCase {
            class: "national_id",
            line: "National ID number AB123456",
            raw: "AB123456",
            token: ":Custom:national_id_",
        },
        CoreCase {
            class: "passport",
            line: "Passport ID A1234567",
            raw: "A1234567",
            token: ":Custom:passport_",
        },
        CoreCase {
            class: "birth_date",
            line: "DOB: 1990-02-03",
            raw: "1990-02-03",
            token: ":Custom:birth_date_",
        },
        CoreCase {
            class: "age",
            line: "Applicant age: 72",
            raw: "72",
            token: ":Custom:age_",
        },
        // Field-labelled rules bind only structured fields, so these lines are JSON
        // members and their case document is one JSON object. `*_no` labels are ones the
        // index's own `label: value` line detector ignores, so only the core rule protects them.
        CoreCase {
            class: "customer_id",
            line: r#""customer_no": "C-731284""#,
            raw: "731284",
            token: ":Custom:customer_id_",
        },
        CoreCase {
            class: "employee_id",
            line: r#""employee_no": "E-552018""#,
            raw: "552018",
            token: ":Custom:employee_id_",
        },
        CoreCase {
            class: "record_id",
            line: r#""member_no": "M-904417""#,
            raw: "904417",
            token: ":Custom:record_id_",
        },
    ];

    let core = Rulepack::parse_bundled(gaze_recognizers::embedded("core").expect("core bundle"))
        .expect("parse core bundle");
    let declared_classes = core
        .recognizers
        .iter()
        .filter(|recognizer| recognizer.enabled)
        .map(|recognizer| recognizer.class.to_canonical_str())
        .collect::<BTreeSet<_>>();
    let covered_classes = cases
        .iter()
        .map(|case| {
            let class = case.class.split('/').next().expect("class label");
            match class {
                "email" | "name" => class.to_string(),
                custom => format!("custom:{custom}"),
            }
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        covered_classes, declared_classes,
        "core index fixtures must cover every enabled core class"
    );

    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    for (number, case) in cases.iter().enumerate() {
        fs::write(
            corpus.join(format!("case-{number:02}.md")),
            if case.line.starts_with('"') {
                format!(
                    "{{\n\"case_id\": \"CASE-{number:02}\",\n{}\n}}\n",
                    case.line
                )
            } else {
                format!("Case ID: CASE-{number:02}\n{}\n", case.line)
            },
        )
        .expect("write core case");
    }

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(ingest.status.success(), "core-case index ingest failed");

    let mut failures = Vec::new();
    for (number, case) in cases.iter().enumerate() {
        let search = gaze_index_command(&index_env)
            .args(["search", &case_entity(case.line, number)])
            .args([
                "--class",
                "custom:case_id",
                "--domain",
                DOMAIN,
                "--index-path",
            ])
            .arg(&index)
            .output()
            .expect("run core-case index search");
        if !search.status.success() {
            failures.push(format!("{}: search failed", case.class));
            continue;
        }
        let stdout = String::from_utf8(search.stdout).expect("utf8 stdout");
        if !stdout.contains("doc: doc:") {
            failures.push(format!("{}: no hit", case.class));
        }
        if !stdout.contains(case.token) {
            failures.push(format!("{}: missing class token", case.class));
        }
        if without_tokens(&stdout).contains(case.raw) {
            failures.push(format!("{}: raw value in search stdout", case.class));
        }
    }
    assert!(
        failures.is_empty(),
        "core index coverage failed: {}",
        failures.join(", ")
    );

    // Core classes are protected in the snippet, not searchable: an agent cannot probe the
    // index for a card number.
    let probe = gaze_index_command(&index_env)
        .args(["search", "4111 1111 1111 1111"])
        .args([
            "--class",
            "custom:credit_card",
            "--domain",
            DOMAIN,
            "--index-path",
        ])
        .arg(&index)
        .output()
        .expect("run index search by core class");
    assert!(
        !probe.status.success(),
        "a core class must not be searchable: stdout={}",
        String::from_utf8_lossy(&probe.stdout)
    );
    let probe_stderr = String::from_utf8_lossy(&probe.stderr);
    assert!(
        probe_stderr.contains("ClassNotAllowed"),
        "expected a ClassNotAllowed denial, got: {probe_stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&probe.stdout).contains("4111"),
        "denied search printed the raw card"
    );
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_fails_closed_without_ner_model() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(corpus.join("alpha.md"), "Email: alice@example.invalid\n").expect("write alpha");

    let ingest = Command::cargo_bin("gaze")
        .expect("gaze bin")
        .env_remove("GAZE_NER_MODEL_DIR")
        .env("GAZE_INDEX_KEY", TEST_INDEX_KEY)
        .args(["index", "ingest"])
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");

    assert_eq!(
        ingest.status.code(),
        Some(2),
        "ingest must fail closed without an NER model: stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );
    let stderr = String::from_utf8_lossy(&ingest.stderr);
    assert!(stderr.contains("IndexNerModelMissing"), "stderr={stderr}");
    assert!(stderr.contains("GAZE_NER_MODEL_DIR"), "stderr={stderr}");
    assert!(!index.exists(), "a refused ingest must not create an index");
}

/// A bundle that is internally consistent but is not the pinned Davlan bundle is refused before
/// any model file loads.
#[test]
#[file_serial(gaze_subprocess)]
fn index_ingest_refuses_an_unpinned_ner_bundle() {
    use sha2::{Digest, Sha256};

    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(corpus.join("alpha.md"), "Email: alice@example.invalid\n").expect("write alpha");
    let ner_dir = temp.path().join("davlan-mbert-ner-hrl");
    fs::create_dir_all(&ner_dir).expect("ner dir");
    fs::set_permissions(&ner_dir, fs::Permissions::from_mode(0o700)).expect("chmod ner dir");
    let mut sums = String::new();
    for name in [
        "model.onnx",
        "tokenizer.json",
        "tokenizer_config.json",
        "config.json",
        "special_tokens_map.json",
        "vocab.txt",
        "labels.json",
    ] {
        let body = format!("not the pinned {name}");
        fs::write(ner_dir.join(name), &body).expect("write artifact");
        fs::set_permissions(ner_dir.join(name), fs::Permissions::from_mode(0o600))
            .expect("chmod artifact");
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(body.as_bytes())));
    }
    fs::write(ner_dir.join("SHA256SUMS"), sums).expect("write sums");
    fs::set_permissions(
        ner_dir.join("SHA256SUMS"),
        fs::Permissions::from_mode(0o600),
    )
    .expect("chmod sums");

    let ingest = Command::cargo_bin("gaze")
        .expect("gaze bin")
        .env_remove("GAZE_NER_MODEL_DIR")
        .env("GAZE_INDEX_KEY", TEST_INDEX_KEY)
        .args(["index", "ingest"])
        .arg(&corpus)
        .arg("--ner-model-dir")
        .arg(&ner_dir)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");

    assert_eq!(
        ingest.status.code(),
        Some(2),
        "stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );
    let stderr = String::from_utf8_lossy(&ingest.stderr);
    assert!(stderr.contains("IndexNerModelMissing"), "stderr={stderr}");
    assert!(
        stderr.contains("pinned NER bundle verification failed"),
        "stderr={stderr}"
    );
    assert!(!index.exists(), "a refused ingest must not create an index");
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_search_without_class_finds_organization_and_custom_class_entities() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(
        corpus.join("data.md"),
        "Organization: Globex GmbH\nCustomer ID: 90210\n",
    )
    .expect("write data");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(
        ingest.status.success(),
        "ingest failed: stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );
    let ingest_stdout = String::from_utf8_lossy(&ingest.stdout).to_string();
    assert!(
        ingest_stdout.contains("entities: 2"),
        "expected organization + custom entities, got: {ingest_stdout}"
    );

    // Armed `--class` searches confirm both entities are actually indexed.
    let org_armed = gaze_index_command(&index_env)
        .args(["search", "Globex GmbH"])
        .args(["--class", "org", "--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search --class org");
    assert!(org_armed.status.success(), "org armed search failed");
    let org_armed_stdout = String::from_utf8_lossy(&org_armed.stdout).to_string();
    assert!(
        org_armed_stdout.contains("doc: doc:"),
        "--class org must find indexed org: {org_armed_stdout}"
    );
    assert!(org_armed_stdout.contains(":Organization_"));

    let custom_armed = gaze_index_command(&index_env)
        .args(["search", "90210"])
        .args([
            "--class",
            "custom:customer_id",
            "--domain",
            DOMAIN,
            "--index-path",
        ])
        .arg(&index)
        .output()
        .expect("run index search --class custom:customer_id");
    assert!(custom_armed.status.success(), "custom armed search failed");
    let custom_armed_stdout = String::from_utf8_lossy(&custom_armed.stdout).to_string();
    assert!(
        custom_armed_stdout.contains("doc: doc:"),
        "--class custom must find indexed custom: {custom_armed_stdout}"
    );
    assert!(custom_armed_stdout.contains(":Custom:customer_id_"));

    // The bug: no `--class` must also reach both indexed classes.
    let org_default = gaze_index_command(&index_env)
        .args(["search", "Globex GmbH"])
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search no --class (org)");
    assert!(org_default.status.success(), "org default search failed");
    let org_default_stdout = String::from_utf8_lossy(&org_default.stdout).to_string();
    assert!(
        org_default_stdout.contains("doc: doc:"),
        "BUG[org]: no --class search missed indexed org: {org_default_stdout}"
    );
    assert!(org_default_stdout.contains(":Organization_"));
    assert!(
        !org_default_stdout.contains("no hits"),
        "no --class search for indexed org must not say no hits: {org_default_stdout}"
    );

    let custom_default = gaze_index_command(&index_env)
        .args(["search", "90210"])
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search no --class (custom)");
    assert!(
        custom_default.status.success(),
        "custom default search failed"
    );
    let custom_default_stdout = String::from_utf8_lossy(&custom_default.stdout).to_string();
    assert!(
        custom_default_stdout.contains("doc: doc:"),
        "BUG[custom]: no --class search missed indexed custom: {custom_default_stdout}"
    );
    assert!(custom_default_stdout.contains(":Custom:customer_id_"));
    assert!(
        !custom_default_stdout.contains("no hits"),
        "no --class search for indexed custom must not say no hits: {custom_default_stdout}"
    );

    // Raw PII never leaks on the default path; the owner-side footer still prints.
    for stdout in [&org_default_stdout, &custom_default_stdout] {
        for raw in ["Globex GmbH", "90210"] {
            assert!(
                !without_tokens(stdout).contains(raw),
                "default search leaked raw fixture value"
            );
        }
        assert!(
            stdout.contains("raw PII never shown (owner-side only)"),
            "default search must show owner-side footer: {stdout}"
        );
    }
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_search_without_class_still_finds_name_email_and_reports_no_hits_when_absent() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(
        corpus.join("people.md"),
        "\
Name: Dr. Schmidt
Email: alice@example.invalid
Organization: Globex GmbH
",
    )
    .expect("write people");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(
        ingest.status.success(),
        "ingest failed: stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    // Name entity reachable without --class (regression guard for the old Name default).
    let name_default = gaze_index_command(&index_env)
        .args(["search", "Dr. Schmidt"])
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search no --class (name)");
    assert!(name_default.status.success(), "name default search failed");
    let name_default_stdout = String::from_utf8_lossy(&name_default.stdout).to_string();
    assert!(
        name_default_stdout.contains("doc: doc:"),
        "no --class search for indexed name must hit: {name_default_stdout}"
    );
    assert!(name_default_stdout.contains(":Name_"));
    assert!(
        !name_default_stdout.contains("no hits"),
        "no --class search for indexed name must not say no hits: {name_default_stdout}"
    );

    // Email entity reachable without --class (regression guard for the old Email heuristic).
    let email_default = gaze_index_command(&index_env)
        .args(["search", "alice@example.invalid"])
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search no --class (email)");
    assert!(
        email_default.status.success(),
        "email default search failed"
    );
    let email_default_stdout = String::from_utf8_lossy(&email_default.stdout).to_string();
    assert!(
        email_default_stdout.contains("doc: doc:"),
        "no --class search for indexed email must hit: {email_default_stdout}"
    );
    assert!(email_default_stdout.contains(":Email_"));
    assert!(
        !email_default_stdout.contains("no hits"),
        "no --class search for indexed email must not say no hits: {email_default_stdout}"
    );

    // A value absent from the index under every class still reports `no hits`.
    let miss_default = gaze_index_command(&index_env)
        .args(["search", "nobody-nowhere-cafebabe"])
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search no --class (absent)");
    assert!(
        miss_default.status.success(),
        "absent default search failed"
    );
    let miss_default_stdout = String::from_utf8_lossy(&miss_default.stdout).to_string();
    assert!(
        miss_default_stdout.contains("no hits"),
        "absent value must still report no hits: {miss_default_stdout}"
    );

    // No raw PII leaks; owner-side footer present on every default search.
    for stdout in [
        &name_default_stdout,
        &email_default_stdout,
        &miss_default_stdout,
    ] {
        for raw in ["Dr. Schmidt", "alice@example.invalid", "Globex GmbH"] {
            assert!(
                !stdout.contains(raw),
                "default search leaked raw fixture value {raw}: {stdout}"
            );
        }
        assert!(
            stdout.contains("raw PII never shown (owner-side only)"),
            "default search must show owner-side footer: {stdout}"
        );
    }
}

/// What `gaze index` runs against in a test: the test-support NER double (in place of the pinned
/// Davlan bundle) and a fake OPF net (search always needs an output net).
struct IndexEnv {
    ner_dir: PathBuf,
    opf: PathBuf,
    checkpoint: PathBuf,
}

/// The index's line detector keeps a JSON string's quotes in the case entity it records.
fn case_entity(line: &str, number: usize) -> String {
    if line.starts_with('"') {
        format!("\"CASE-{number:02}\"")
    } else {
        format!("CASE-{number:02}")
    }
}

fn gaze_index_command(env: &IndexEnv) -> Command {
    gaze_index_command_with_key(env, TEST_INDEX_KEY)
}

fn gaze_index_command_with_key(env: &IndexEnv, index_key: &str) -> Command {
    let mut command = Command::new(opf_fixture_bin());
    command
        .args(["index", "--safety-net", "openai-filter", "--opf-command"])
        .arg(&env.opf)
        .arg("--opf-checkpoint")
        .arg(&env.checkpoint)
        .arg(format!(
            "--safety-net-timeout-ms={}",
            test_subprocess_timeout_ms()
        ))
        .env("GAZE_NER_MODEL_DIR", &env.ner_dir)
        .env_remove("GAZE_NYM_MODEL_DIR")
        .env_remove("GAZE_OPENAI_FILTER_OPF")
        .env_remove("OPF_CHECKPOINT")
        .env(OPF_CHECKPOINT_DIGEST_ENV, opf_checkpoint_digest())
        .env("GAZE_INDEX_KEY", index_key);
    command
}

/// NER double plus a fake OPF net that reports nothing. The double recognizes this directory
/// name and detects Dr. Schmidt, Prof. Weber, Alice Mueller, Globex GmbH and Initech AG.
fn index_ner(temp: &tempfile::TempDir) -> IndexEnv {
    index_env(
        temp,
        "print(json.dumps({\"text\": text, \"detected_spans\": []}))\n",
    )
}

/// NER double plus a two-pass fake OPF net. First pass: it flags the raw word `summary`, which
/// the resolver tokenizes. Next pass: it flags a surviving token plus ` marker`, a residual the
/// resolver may not act on again, so `--on-residual` decides.
fn index_ner_with_residual_opf(temp: &tempfile::TempDir) -> IndexEnv {
    index_env(
        temp,
        r#"spans = []
first = text.find("summary")
if first >= 0:
    spans.append({"label": "private_person", "start": first, "end": first + len("summary"), "score": 0.99})
else:
    name_index = text.find(":Name_")
    token_index = text.rfind("<", 0, name_index)
    marker_index = text.find(" marker", name_index)
    if name_index >= 0 and token_index >= 0 and marker_index >= 0:
        # OPF reports character offsets.
        spans.append({"label": "private_person", "start": token_index, "end": marker_index + len(" marker"), "score": 0.99})
print(json.dumps({"text": text, "detected_spans": spans}))
"#,
    )
}

fn index_env(temp: &tempfile::TempDir, body: &str) -> IndexEnv {
    let ner_dir = temp.path().join("__gaze_test_index_ner");
    fs::create_dir_all(&ner_dir).expect("ner dir");
    let opf = temp.path().join("fake-opf.py");
    fs::write(
        &opf,
        format!(
            "#!/usr/bin/env python3\nimport json\nimport sys\n\ntext = sys.stdin.read()\n{body}"
        ),
    )
    .expect("write fake opf");
    fs::set_permissions(&opf, fs::Permissions::from_mode(0o755)).expect("chmod fake opf");
    let checkpoint = temp.path().join("opf-checkpoint");
    fs::create_dir_all(&checkpoint).expect("checkpoint dir");
    fs::set_permissions(&checkpoint, fs::Permissions::from_mode(0o700)).expect("chmod checkpoint");
    write_opf_checkpoint_artifacts(&checkpoint);
    IndexEnv {
        ner_dir,
        opf,
        checkpoint,
    }
}

/// `gaze index` compares the OPF checkpoint with the pinned upstream bundle, so a search
/// against any other checkpoint is refused instead of running that model.
#[test]
#[file_serial(gaze_subprocess)]
fn index_search_with_an_unpinned_opf_checkpoint_fails_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(corpus.join("alpha.md"), "Email: alice@example.invalid\n").expect("write alpha");
    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(
        ingest.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    let search = |pinned: bool| {
        let mut command = gaze_index_command(&index_env);
        if !pinned {
            command.env_remove(OPF_CHECKPOINT_DIGEST_ENV);
        }
        command
            .args(["search", "alice@example.invalid"])
            .args(["--class", "email", "--domain", DOMAIN, "--index-path"])
            .arg(&index)
            .output()
            .expect("run index search")
    };

    // Control: the same search succeeds while the checkpoint matches the expected digest.
    let accepted = search(true);
    assert!(
        accepted.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&accepted.stderr)
    );

    fs::write(index_env.checkpoint.join("config.json"), b"{ }").unwrap();
    let failed_ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .unwrap();
    assert_eq!(failed_ingest.status.code(), Some(3), "{failed_ingest:?}");
    assert!(failed_ingest.stdout.is_empty());
    assert!(String::from_utf8_lossy(&failed_ingest.stderr).contains("ModelIntegrityMismatch"));
    let refused = search(true);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(2), "stderr={stderr}");
    assert!(
        refused.stdout.is_empty(),
        "a refused search must not print hits"
    );
    assert!(
        stderr.contains("index search failed closed") && stderr.contains("OPF checkpoint"),
        "stderr={stderr}"
    );
    write_opf_checkpoint_artifacts(&index_env.checkpoint);
    assert_eq!(search(false).status.code(), Some(2));
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_search_without_a_safety_net_fails_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    fs::write(corpus.join("alpha.md"), "Email: alice@example.invalid\n").expect("write alpha");
    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(
        ingest.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    let search = Command::cargo_bin("gaze")
        .expect("gaze bin")
        .env("GAZE_INDEX_KEY", TEST_INDEX_KEY)
        .args(["index", "search", "alice@example.invalid"])
        .args(["--class", "email", "--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index search");
    assert_eq!(
        search.status.code(),
        Some(3),
        "stderr={}",
        String::from_utf8_lossy(&search.stderr)
    );
    assert!(
        search.stdout.is_empty(),
        "a refused search must not print hits"
    );
    let stderr = String::from_utf8_lossy(&search.stderr);
    assert!(stderr.contains("SafetyNetConfig"), "stderr={stderr}");
    assert!(stderr.contains("--safety-net"), "stderr={stderr}");
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_search_explicit_disallowed_class_returns_policy_denial_not_no_hits() {
    // Regression: the new `allows_class` guard must NOT apply when `--class` is
    // explicitly supplied.  Previously the bridge returned DenyReason::ClassNotAllowed
    // (non-zero exit, PolicyConfig in stderr).  The guard silently turned that into a
    // successful "no hits", hiding the authorization failure.
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    let index_env = index_ner(&temp);
    fs::create_dir_all(&corpus).expect("corpus dir");
    // Built-in classes are always allowed; this corpus introduces no custom class.
    fs::write(
        corpus.join("email-only.md"),
        "Email: alice@example.invalid\n",
    )
    .expect("write email-only");

    let ingest = gaze_index_command(&index_env)
        .arg("ingest")
        .arg(&corpus)
        .args(["--domain", DOMAIN, "--index-path"])
        .arg(&index)
        .output()
        .expect("run index ingest");
    assert!(
        ingest.status.success(),
        "ingest failed: stderr={}",
        String::from_utf8_lossy(&ingest.stderr)
    );

    // An unconfigured custom class must reach bridge authorization and be denied.
    let search = gaze_index_command(&index_env)
        .args(["search", "alice@example.invalid"])
        .args([
            "--class",
            "custom:unconfigured",
            "--domain",
            DOMAIN,
            "--index-path",
        ])
        .arg(&index)
        .output()
        .expect("run index search");

    // Must fail with a non-zero exit (policy denial), not succeed with "no hits".
    assert!(
        !search.status.success(),
        "explicit disallowed class must return non-zero exit, got success with stdout={}",
        String::from_utf8_lossy(&search.stdout)
    );
    let stderr = String::from_utf8_lossy(&search.stderr);
    assert!(
        stderr.contains("PolicyConfig") || stderr.contains("ClassNotAllowed"),
        "stderr must contain policy denial reason, got: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&search.stdout);
    assert!(
        !stdout.contains("no hits"),
        "explicit disallowed class must not produce 'no hits' success: {stdout}"
    );
}

fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[test]
#[file_serial(gaze_subprocess)]
fn index_without_explicit_key_fails_closed_before_os_keystore() {
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_some()
            || std::env::var_os("GAZE_DISABLE_OS_KEYSTORE").is_some()
    );
    let temp = tempfile::tempdir().expect("tempdir");
    let corpus = temp.path().join("corpus");
    let index = temp.path().join("owner-index");
    fs::create_dir(&corpus).unwrap();
    fs::write(corpus.join("note.md"), "Email: alice@example.invalid").unwrap();
    let env = index_ner(&temp);
    let output = gaze_index_command(&env)
        .current_dir(temp.path())
        .env_remove("GAZE_INDEX_KEY")
        .arg("ingest")
        .arg(&corpus)
        .arg("--index-path")
        .arg(&index)
        .output()
        .expect("run index without key");
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("failed closed"), "{error}");
    assert!(!index.join("index.json").exists());
}
