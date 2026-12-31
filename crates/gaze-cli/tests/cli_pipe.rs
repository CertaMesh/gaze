//! End-to-end integration tests for the `gaze` pipe-mode CLI.
//!
//! Drives the compiled bin via `assert_cmd` and asserts the wire contract
//! covered by the consolidated roadmap's shipped CLI history.

use std::fs;
use std::thread::sleep;
use std::time::Duration;

use assert_cmd::Command;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use regex::Regex;
use rusqlite::{params, params_from_iter, Connection};
use serde_json::{json, Value};
#[cfg(feature = "safety-net-openai")]
use serial_test::file_serial;
use tempfile::tempdir;

#[test]
fn caller_value_too_short_refuses_without_output_or_value() {
    let dir = tempdir().unwrap();
    let context = dir.path().join("context.json");
    for value in ["Qx", "123", "A7", "  Q\u{a0}x  "] {
        fs::write(&context, json!({"record":{"name":value}}).to_string()).unwrap();
        let output = Command::cargo_bin("gaze")
            .unwrap()
            .args(["clean", "--context-json", context.to_str().unwrap()])
            .write_stdin("plain text")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(8));
        assert!(output.stdout.is_empty());
        assert_eq!(
            output.stderr,
            b"{\"error\":\"Untransformable\",\"exit\":8,\"reason\":\"caller_value_too_short\"}\n"
        );
    }
}

#[cfg(feature = "perf-timers")]
#[path = "support/perf_invocation_snapshot.rs"]
mod perf_invocation_snapshot;

use gaze::{PiiClass, Scope, Session};
use gaze_audit::{
    build_audit_query_sql, AuditFilter, PresentColumns, SqliteLogger, AUDIT_RESTRICTED_COLUMNS,
};

#[path = "support/token_assertions.rs"]
mod token_assertions;
use token_assertions::without_tokens;

#[path = "support/opf_checkpoint.rs"]
mod opf_checkpoint;

#[cfg(target_os = "macos")]
#[path = "support/session_acl.rs"]
mod session_acl;

fn all_audit_columns() -> PresentColumns {
    PresentColumns::new(
        AUDIT_RESTRICTED_COLUMNS
            .iter()
            .map(|column| (*column).to_string())
            .collect(),
    )
}

#[cfg(feature = "safety-net-openai")]
fn test_subprocess_timeout_ms() -> u64 {
    let seconds = std::env::var("GAZE_TEST_SUBPROCESS_TIMEOUT_SECS")
        .map(|value| {
            value
                .parse::<u64>()
                .expect("test subprocess timeout must be an integer")
        })
        .unwrap_or(60);
    assert!(seconds > 0, "test subprocess timeout must be positive");
    seconds.saturating_mul(1_000)
}

/// Run `gaze clean` on the given stdin and parse the JSON response.
fn clean_ok(input: &str) -> (String, String, u64) {
    clean_ok_with_args(&[], input)
}

fn clean_ok_with_args(args: &[&str], input: &str) -> (String, String, u64) {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .args(args)
        .write_stdin(input.as_bytes().to_vec())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "clean failed: status={:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty() || out.stderr == b"notice: core rulepack floor is off\n",
        "unexpected stderr on success"
    );
    let v: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    let clean_text = v["clean_text"].as_str().unwrap().to_string();
    let blob = v["session_blob"].as_str().unwrap().to_string();
    let detections = v["stats"]["detections"].as_u64().unwrap();
    (clean_text, blob, detections)
}

fn clean_json_with_args(args: &[&str], input: &str) -> Value {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .args(args)
        .write_stdin(input.as_bytes().to_vec())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "clean failed: status={:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("stdout is JSON")
}

fn clean_raw_with_args(args: &[&str], input: &str) -> std::process::Output {
    Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .args(args)
        .write_stdin(input.as_bytes().to_vec())
        .output()
        .unwrap()
}

/// Run `gaze restore` with the given request body. Returns (status_code, stdout, stderr).
fn restore_raw(body: &[u8]) -> (Option<i32>, Vec<u8>, Vec<u8>) {
    restore_raw_with_args(&[], body)
}

fn restore_raw_with_args(args: &[&str], body: &[u8]) -> (Option<i32>, Vec<u8>, Vec<u8>) {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .arg("restore")
        .args(args)
        .write_stdin(body.to_vec())
        .output()
        .unwrap();
    (out.status.code(), out.stdout, out.stderr)
}

fn restore_json(session_blob: &str, text: &str) -> (Option<i32>, Vec<u8>, Vec<u8>) {
    let body = json!({ "session_blob": session_blob, "text": text }).to_string();
    restore_raw(body.as_bytes())
}

fn restore_json_with_args(
    args: &[&str],
    session_blob: &str,
    text: &str,
) -> (Option<i32>, Vec<u8>, Vec<u8>) {
    let body = json!({ "session_blob": session_blob, "text": text }).to_string();
    restore_raw_with_args(args, body.as_bytes())
}

fn parse_stderr_variant(stderr: &[u8]) -> Value {
    serde_json::from_slice(stderr).expect("stderr is one-line JSON")
}

/// Assert a `PolicyConfig`/exit=2 stderr envelope and require `detail` to be a
/// non-empty string. The exact detail wording is intentionally not pinned here
/// so the helper can be reused across the many sites that route through the
/// same envelope; tests that care about specific wording should call
/// `assert_policy_config_detail_contains` instead.
fn assert_policy_config_envelope(stderr: &[u8]) {
    let value = parse_stderr_variant(stderr);
    assert_eq!(value["error"], "PolicyConfig", "stderr={value}");
    assert_eq!(value["exit"], 2, "stderr={value}");
    let detail = value
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        !detail.is_empty(),
        "expected non-empty detail on PolicyConfig envelope: {value}"
    );
}

fn assert_policy_config_detail_contains(stderr: &[u8], needle: &str) {
    let value = parse_stderr_variant(stderr);
    assert_eq!(value["error"], "PolicyConfig", "stderr={value}");
    assert_eq!(value["exit"], 2, "stderr={value}");
    let detail = value
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        detail.contains(needle),
        "detail '{detail}' must contain '{needle}'"
    );
}

fn assert_session_scoped_custom_token(token: &str) {
    let re = Regex::new(r"^<[0-9a-f]{8}:Custom:[a-z0-9_]+_\d+>$").unwrap();
    assert!(re.is_match(token), "unexpected custom token shape: {token}");
}

fn restore_success_text(blob: &str, text: &str) -> String {
    let (code, stdout, stderr) = restore_json(blob, text);
    assert_eq!(code, Some(0), "stderr={}", String::from_utf8_lossy(&stderr));
    assert!(stderr.is_empty(), "expected empty stderr");
    let resp: Value = serde_json::from_slice(&stdout).unwrap();
    resp["text"].as_str().unwrap().to_string()
}

fn write_minimal_policy() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = 'alice@example[.]com'
class = "email"

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();
    (dir, path)
}

fn write_policy_with_session_scope(scope: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        format!(
            r#"
[session]
scope = "{scope}"
ttl_secs = 86400

[[policy.custom_recognizers]]
kind = "regex"
name = "class_alpha"
pattern = 'class-alpha-[0-9]+'
class = "custom:class_alpha"

[[rule]]
kind = "class"
class = "custom:class_alpha"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#
        ),
    )
    .unwrap();
    (dir, path)
}

fn write_policy_with_bundled_id(rulepack_id: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = ["{rulepack_id}"]

[[rule]]
kind = "class"
class = "custom:class_alpha"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#
        ),
    )
    .unwrap();
    (dir, path)
}

fn write_policy_with_ner_locale(locale: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[ner]
locale = "{locale}"

[[policy.custom_recognizers]]
kind = "regex"
name = "class_alpha"
pattern = 'class-alpha-[0-9]+'
class = "custom:class_alpha"

[[rule]]
kind = "class"
class = "custom:class_alpha"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#
        ),
    )
    .unwrap();
    (dir, path)
}

fn write_policy_with_ner_model_dir(
    policy_model_dir: &std::path::Path,
    locale_active: &str,
    ner_locale: &str,
    threshold: f32,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[locale]
active = ["{locale_active}"]

[ner]
model_dir = "{}"
locale = "{ner_locale}"
threshold = {threshold}

[policy.rulepacks]
bundled = ["core"]

[[rule]]
kind = "class"
class = "name"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
            policy_model_dir.display()
        ),
    )
    .unwrap();
    (dir, path)
}

fn class_alpha_rulepack() -> String {
    r#"
schema_version = "0.1.0"
rulepack_id = "class-alpha"
rulepack_version = "0.4.2"
default_locales = ["global"]

[[recognizers]]
id = "class-alpha.regex"
class = "custom:class_alpha"
enabled = true
locales = ["global"]

[recognizers.match]
kind = "regex"
pattern = 'class-alpha-[0-9]+'

[recognizers.scoring]
base = 0.42
priority = 77

[recognizers.token]
"#
    .to_string()
}

fn write_policy_for_class_alpha_rulepack() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = ["core"]

[[rule]]
kind = "class"
class = "custom:class_alpha"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();
    (dir, path)
}

fn assert_symmetric_policy_config(cli_out: std::process::Output, toml_out: std::process::Output) {
    assert_eq!(cli_out.status.code(), Some(2));
    assert_eq!(toml_out.status.code(), Some(2));
    assert!(cli_out.stdout.is_empty(), "CLI stdout must stay empty");
    assert!(toml_out.stdout.is_empty(), "TOML stdout must stay empty");
    assert_eq!(
        cli_out.stderr, toml_out.stderr,
        "CLI and TOML policy errors must be byte-identical"
    );
    assert_policy_config_envelope(&cli_out.stderr);
}

fn normalize_session_hex(text: &str) -> String {
    Regex::new(r"<[0-9a-f]{8}:")
        .unwrap()
        .replace_all(text, "<SESSION:")
        .to_string()
}

fn write_policy_with_rulepack(
    rulepack: &str,
    locale_active: Option<&str>,
) -> (tempfile::TempDir, std::path::PathBuf) {
    write_policy_with_rulepack_and_class(rulepack, locale_active, "email")
}

fn write_policy_with_rulepack_and_class(
    rulepack: &str,
    locale_active: Option<&str>,
    class: &str,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let rulepack_path = dir.path().join("rulepack.toml");
    fs::write(&rulepack_path, rulepack).unwrap();
    let path = dir.path().join("policy.toml");
    let locale = locale_active
        .map(|active| format!("\n[locale]\nactive = [{active}]\n"))
        .unwrap_or_default();
    fs::write(
        &path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400
{locale}
[policy.rulepacks]
bundled = []
paths = ["{}"]

[[rule]]
kind = "class"
class = "{class}"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
            rulepack_path.display()
        ),
    )
    .unwrap();
    (dir, path)
}

fn de_email_rulepack(locales: &str) -> String {
    format!(
        r#"
schema_version = "0.1.0"
rulepack_id = "test-de"
rulepack_version = "0.4.0"
default_locales = ["de-DE"]

[[recognizers]]
id = "email.de"
class = "Email"
enabled = true
locales = [{locales}]

[recognizers.match]
kind = "regex"
pattern = 'kundennummer-[0-9]+'

[recognizers.scoring]
base = 0.42
priority = 77

[recognizers.token]
"#
    )
}

fn write_policy_with_bundled_rulepacks(
    bundled_rulepacks: &[&str],
    locale_active: &str,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    let bundled = bundled_rulepacks
        .iter()
        .map(|rulepack| format!("\"{rulepack}\""))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        &path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[locale]
active = ["{locale_active}"]

[policy.rulepacks]
bundled = [{bundled}]

[[rule]]
kind = "class"
class = "name"
action = "tokenize"

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#
        ),
    )
    .unwrap();
    (dir, path)
}

fn write_policy_with_core_extended_rulepacks(
    bundled_rulepacks: &[&str],
    locale_active: &str,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    let bundled = bundled_rulepacks
        .iter()
        .map(|rulepack| format!("\"{rulepack}\""))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        &path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[locale]
active = ["{locale_active}"]

[policy.rulepacks]
bundled = [{bundled}]

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:phone"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:ip_address"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:postal_code"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:iban"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:family:payment-card-or-iban"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:credit_card"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#
        ),
    )
    .unwrap();
    (dir, path)
}

fn write_policy_with_test_ner(
    bundled_rulepacks: &[&str],
    locale_active: &str,
    ner_locale: &str,
    threshold: f32,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let model_dir = dir.path().join("__gaze_test_fixed_ner");
    fs::create_dir(&model_dir).unwrap();
    let path = dir.path().join("policy.toml");
    let bundled = bundled_rulepacks
        .iter()
        .map(|rulepack| format!("\"{rulepack}\""))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        &path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[locale]
active = ["{locale_active}"]

[ner]
model_dir = "{}"
locale = "{ner_locale}"
threshold = {threshold}

[policy.rulepacks]
bundled = [{bundled}]

[[rule]]
kind = "class"
class = "name"
action = "tokenize"

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
            model_dir.display()
        ),
    )
    .unwrap();
    (dir, path)
}

fn session_blob_ttl_secs(blob: &str) -> u64 {
    let raw = BASE64.decode(blob.as_bytes()).unwrap();
    let payload: Value = serde_json::from_slice(&raw[97..]).unwrap();
    payload["scope"]["Persistent"]["ttl_secs"].as_u64().unwrap()
}

fn session_blob_scope(blob: &str) -> Value {
    let raw = BASE64.decode(blob.as_bytes()).unwrap();
    let payload: Value = serde_json::from_slice(&raw[97..]).unwrap();
    payload["scope"].clone()
}

/// Build a session blob by hand via the library. Used where the stub CLI
/// pipeline cannot emit the token shape under test (`<Name_1>`, lowercase
/// FormatPreserve, etc.) until solo #3 ships the real policy loader.
fn build_blob_with<F>(configure: F) -> String
where
    F: FnOnce(&Session),
{
    let session = Session::new(Scope::Persistent {
        ttl: Duration::from_secs(3600),
    })
    .unwrap();
    configure(&session);
    let snap = session.export().unwrap();
    BASE64.encode(snap.into_bytes())
}

fn build_blob_and_tokens<F>(configure: F) -> (String, Vec<String>)
where
    F: FnOnce(&Session) -> Vec<String>,
{
    let session = Session::new(Scope::Persistent {
        ttl: Duration::from_secs(3600),
    })
    .unwrap();
    let tokens = configure(&session);
    let snap = session.export().unwrap();
    (BASE64.encode(snap.into_bytes()), tokens)
}

#[test]
fn restore_prefixed_bare_adjacency_roundtrips_without_phantom_warnings() {
    let (blob, tokens) = build_blob_and_tokens(|session| {
        [
            PiiClass::Name,
            PiiClass::Location,
            PiiClass::Organization,
            PiiClass::custom("class_alpha").expect("valid custom class"),
        ]
        .iter()
        .map(|class| {
            session
                .format_preserving_fake(class, "Synthetic Value")
                .unwrap()
        })
        .collect()
    });
    let text = format!(
        "rec_{} é{} 中{} _{}.",
        tokens[0], tokens[1], tokens[2], tokens[3]
    );
    for mode in ["--restore-mode=strict", "--restore-mode=tolerant"] {
        let (code, stdout, stderr) = restore_json_with_args(&[mode, "--telemetry"], &blob, &text);
        assert_eq!(code, Some(0), "{}", String::from_utf8_lossy(&stderr));
        assert!(stderr.is_empty());
        let response: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(
            response["text"],
            "rec_Synthetic Value éSynthetic Value 中Synthetic Value _Synthetic Value."
        );
        assert!(response.get("restore_warning").is_none());
        assert_eq!(response["restore_telemetry"]["unknown_token_count"], 0);
        assert_eq!(response["restore_telemetry"]["restore_decision"], "success");
    }
}

#[test]
fn restore_prefixed_bare_adjacency_keeps_unknowns_and_raw_token_text_separate() {
    let (blob, tokens) = build_blob_and_tokens(|session| {
        let inner = session
            .format_preserving_fake(&PiiClass::Name, "Synthetic Inner")
            .unwrap();
        let outer = session
            .format_preserving_fake(&PiiClass::Location, &inner)
            .unwrap();
        let family = session
            .format_preserving_fake(
                &PiiClass::Custom("family:tenant".into()),
                "Synthetic Family",
            )
            .unwrap();
        vec![inner, outer, family]
    });
    // The raw value itself names another known token, but must not be expanded again.
    assert_eq!(
        restore_success_text(&blob, &format!("rec_{}.", tokens[1])),
        format!("rec_{}.", tokens[0])
    );
    let unknown = format!("{}0", tokens[0]);
    let unknown_family = format!("{}-other_999", tokens[2]);
    let text = format!("rec_{}. rec_{unknown}. rec_{unknown_family}.", tokens[1]);
    let (code, stdout, stderr) = restore_json(&blob, &text);
    assert_eq!(code, Some(3));
    assert!(stdout.is_empty());
    assert_eq!(parse_stderr_variant(&stderr)["error"], "UnknownToken");
    let (code, stdout, stderr) = restore_json_with_args(&["--restore-mode=tolerant"], &blob, &text);
    assert_eq!(code, Some(0));
    assert!(stderr.is_empty());
    let response: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(
        response["text"],
        format!("rec_{}. rec_{unknown}. rec_{unknown_family}.", tokens[0])
    );
    assert_eq!(response["restore_warning"].as_array().unwrap().len(), 2);
    assert_eq!(response["restore_warning"][0]["variant"], "UnknownToken");
}

// -----------------------------------------------------------------------
// 1. Roundtrip
// -----------------------------------------------------------------------

#[cfg(target_os = "linux")]
#[test]
fn restore_json_reports_output_failure_as_io() {
    let (text, session_blob, _) = clean_ok("sample@example.invalid");
    let dir = tempdir().unwrap();
    let input = dir.path().join("request.json");
    fs::write(
        &input,
        json!({"text":text,"session_blob":session_blob}).to_string(),
    )
    .unwrap();
    let output = std::process::Command::new(assert_cmd::cargo::cargo_bin("gaze"))
        .arg("restore")
        .stdin(fs::File::open(input).unwrap())
        .stdout(fs::File::options().write(true).open("/dev/full").unwrap())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(output.stderr, b"{\"error\":\"Io\",\"exit\":4}\n");
}

#[test]
fn t01_roundtrip_email_tokenized_then_restored() {
    let input = "Contact Alice at alice@example.invalid for details.";
    let (clean_text, blob, detections) = clean_ok(input);

    assert_eq!(detections, 1, "stub pipeline tokenizes one email");
    assert!(
        !clean_text.contains("alice@example.invalid"),
        "raw email leaked"
    );
    assert!(
        clean_text.contains(":Email_1>"),
        "expected session-scoped Email_1 token: {clean_text}"
    );

    // LLM reply reuses the tokens.
    let llm_reply = clean_text.replace("Contact", "Reply to");
    let (code, stdout, stderr) = restore_json(&blob, &llm_reply);
    assert_eq!(
        code,
        Some(0),
        "restore should succeed, stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(stderr.is_empty(), "expected empty stderr");
    let resp: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(
        resp["text"].as_str().unwrap(),
        "Reply to Alice at alice@example.invalid for details."
    );
}

#[test]
fn support_names_preserve_generic_roles_and_restore_titled_names() {
    let pack = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/how-to/policy/support-names.toml"
    );
    let generic = "Der Anwalt hat Recht. Der Anwalt Ihres Vertrauens. The Teacher Training Program. Dr. Beispiel. Anwalt Dr.\nNext line.";
    assert_eq!(
        clean_json_with_args(&["--rulepack-path", pack], generic)["clean_text"],
        generic
    );

    let input = "Zum Anwalt Dr. Erika Beispiel. Der Anwalt hilft. An attorney Prof. Dr. Alex O’Example replied. Ask the attorney.";
    assert_eq!(clean_json_with_args(&[], input)["clean_text"], input);
    let result = clean_json_with_args(&["--rulepack-path", pack], input);
    let clean = result["clean_text"].as_str().unwrap();
    let tokens = Regex::new(r"<[0-9a-f]+:").unwrap();
    assert_eq!(
        tokens.replace_all(clean, "<"),
        "Zum <Custom:profession_1> <Name_1>. Der Anwalt hilft. An <Custom:profession_2> <Name_2> replied. Ask the attorney."
    );
    let (code, stdout, _) = restore_json(result["session_blob"].as_str().unwrap(), clean);
    assert_eq!(code, Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&stdout).unwrap()["text"],
        input
    );
}

#[test]
fn clean_json_emits_top_level_entries_for_detections() {
    let v = clean_json_with_args(
        &[],
        "Contact alice@example.invalid and bob@example.invalid for details.",
    );
    let entries = v["entries"].as_array().expect("entries array");

    assert_eq!(entries.len(), 2);
    let mut raws = entries
        .iter()
        .map(|entry| entry["raw"].as_str().unwrap())
        .collect::<Vec<_>>();
    raws.sort_unstable();
    assert_eq!(raws, vec!["alice@example.invalid", "bob@example.invalid"]);
    for entry in entries {
        assert_eq!(entry["class"], "Email");
        assert_eq!(entry["family"], "counter");
        let token = entry["token"].as_str().unwrap();
        assert!(token.contains(":Email_"), "{token}");
        assert!(
            v["clean_text"].as_str().unwrap().contains(token),
            "clean_text must contain the emitted entry token"
        );
    }
}

#[test]
fn clean_json_emits_empty_top_level_entries_without_detections() {
    let v = clean_json_with_args(&[], "Nothing detectable in this text.");

    assert_eq!(v["stats"]["detections"], 0);
    assert!(v["entries"].as_array().expect("entries array").is_empty());
}

// -----------------------------------------------------------------------
// 2. Canary
// -----------------------------------------------------------------------

#[test]
fn t02_canary_absent_in_clean_reappears_in_restore() {
    // A routable-shape domain: core's email.global deliberately excludes the
    // `test.local` fixture domain, and the policy-less default is core (#3706).
    let canary = "CANARY_DO_NOT_LEAK@example.com";
    let input = format!("Ping {canary} before noon.");

    let (clean_text, blob, _) = clean_ok(&input);
    assert!(
        !clean_text.contains(canary),
        "canary leaked into clean_text: {clean_text}"
    );

    let (code, stdout, _) = restore_json(&blob, &clean_text);
    assert_eq!(code, Some(0));
    let resp: Value = serde_json::from_slice(&stdout).unwrap();
    assert!(
        resp["text"].as_str().unwrap().contains(canary),
        "canary did not round-trip"
    );
}

// -----------------------------------------------------------------------
// 3. UnknownToken — hallucinated class shape
// -----------------------------------------------------------------------

#[test]
fn t03_unknown_token_pascalcase_shape() {
    let (_, blob, _) = clean_ok("Email is alice@example.invalid please.");
    // Session has <Email_1>. LLM invents <deadbeef:Email_999>.
    let (code, stdout, stderr) = restore_json(&blob, "Your <deadbeef:Email_999> is queued.");
    assert_eq!(
        code,
        Some(3),
        "expected exit 3, stdout={} stderr={}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(
        parse_stderr_variant(&stderr),
        json!({ "error": "UnknownToken", "exit": 3, "token": "<deadbeef:Email_999>" })
    );
}

#[test]
fn t03b_strict_restore_refuses_malformed_spellings_like_the_library() {
    let (clean_text, blob, _) = clean_ok("Email is alice@example.invalid please.");
    let mut malformed = Vec::new();
    for class in gaze::BUILTIN_CLASS_NAMES {
        malformed.push(format!("<deadbeef:{class}_>"));
        malformed.push(format!("<{class}_>"));
        malformed.push(format!("<{}>", class.to_ascii_lowercase()));
    }
    malformed.push("<deadbeef:Custom:order_id_>".to_string());
    malformed.push("<Custom:family:tenant-document_>".to_string());
    for bad in malformed {
        let text = format!("{clean_text} then {bad} here");
        let (code, stdout, stderr) = restore_json(&blob, &text);
        assert_eq!(
            code,
            Some(3),
            "{bad}: stdout={}",
            String::from_utf8_lossy(&stdout)
        );
        assert!(
            stdout.is_empty(),
            "{bad}: strict refusal must not emit text"
        );
        assert_eq!(
            parse_stderr_variant(&stderr),
            json!({ "error": "UnknownToken", "exit": 3, "token": bad })
        );
    }

    // Tolerant mode keeps passing the spelling through unchanged.
    let bad = "<deadbeef:Email_>";
    let text = format!("{clean_text} then {bad} here");
    let (code, stdout, stderr) = restore_json_with_args(&["--restore-mode=tolerant"], &blob, &text);
    assert_eq!(code, Some(0), "stderr={}", String::from_utf8_lossy(&stderr));
    let resp: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(
        resp["text"].as_str().unwrap(),
        format!("Email is alice@example.invalid please. then {bad} here")
    );

    // The audit row of a strict refusal records a failed restore, not a success.
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("restore.sqlite");
    let audit_arg = format!("--audit-db={}", audit_path.display());
    let (code, _, _) = restore_json_with_args(&["--restore-mode=strict", &audit_arg], &blob, &text);
    assert_eq!(code, Some(3));
    let rows = SqliteLogger::query(&audit_path, &{
        let mut filter = AuditFilter::default();
        filter.restore_events_only = true;
        filter
    })
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].restore_decision.as_deref(), Some("failed"));
    assert_eq!(rows[0].restore_unknown_token_count, Some(1));
}

// -----------------------------------------------------------------------
// 4. UnknownToken — lowercase FormatPreserve shape
// -----------------------------------------------------------------------

#[test]
fn t04_unknown_token_lowercase_formatpreserve_shape() {
    // Stub pipeline has only an email Tokenize rule — it cannot emit
    // lowercase FormatPreserve shapes like `deadbeef:location_7`. Session therefore
    // has no matching token; Pass 1 is a no-op and Pass 2's lowercase-shape
    // arm catches the LLM hallucination.
    let (_, blob, _) = clean_ok("No PII here.");
    let (code, stdout, stderr) =
        restore_json(&blob, "Your deadbeef:location_7 order arrives soon.");
    assert_eq!(
        code,
        Some(3),
        "expected exit 3, stdout={} stderr={}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(
        parse_stderr_variant(&stderr),
        json!({ "error": "UnknownToken", "exit": 3, "token": "deadbeef:location_7" })
    );
}

#[test]
fn t04b_tolerant_restore_reports_warning_and_preserves_text() {
    let (_, blob, _) = clean_ok("No PII here.");
    let text = "Your deadbeef:location_7 order arrives soon.";
    let (code, stdout, stderr) = restore_json_with_args(&["--restore-mode=tolerant"], &blob, text);

    assert_eq!(code, Some(0), "stderr={}", String::from_utf8_lossy(&stderr));
    assert!(stderr.is_empty(), "expected empty stderr");
    let resp: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(resp["text"].as_str().unwrap(), text);
    assert_eq!(
        resp["restore_warning"],
        json!([{ "variant": "UnknownToken", "token": "deadbeef:location_7" }])
    );
}

#[test]
fn t04d_restore_telemetry_json_and_audit_query_are_metadata_only() {
    let (clean, blob, _) = clean_ok("Email is alice@example.invalid please.");
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("restore.sqlite");
    let audit_arg = format!("--audit-db={}", audit_path.display());
    let (code, stdout, stderr) = restore_json_with_args(
        &["--policy=strict", "--telemetry", &audit_arg],
        &blob,
        &clean,
    );

    assert_eq!(code, Some(0), "stderr={}", String::from_utf8_lossy(&stderr));
    let resp: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(resp["text"], "Email is alice@example.invalid please.");
    assert_eq!(resp["restore_telemetry"]["unknown_token_count"], 0);
    assert_eq!(resp["restore_telemetry"]["manifest_bypass_count"], 0);
    assert_eq!(resp["restore_telemetry"]["fresh_pii_detected_count"], 0);
    assert_eq!(resp["restore_telemetry"]["restore_policy"], "strict");
    assert_eq!(resp["restore_telemetry"]["restore_decision"], "success");

    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "query",
            "--restore-events",
            "--audit-db",
            audit_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "query failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("restore_policy"));
    assert!(stdout.contains("\tcustom:restore.telemetry\t"));
    assert!(stdout.contains("\tstrict\tsuccess\t0\t0\t0\t"));
    assert!(!stdout.contains("alice@example.invalid"));
    assert!(!stdout.contains("<Email_1>"));

    let export = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "export",
            "--restore-events",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--format",
            "jsonl",
        ])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "jsonl export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    let export_stdout = String::from_utf8(export.stdout).unwrap();
    let row: Value = serde_json::from_str(
        export_stdout
            .lines()
            .next()
            .expect("jsonl export must emit at least one restore-event row"),
    )
    .unwrap();
    assert_eq!(row["restore_policy"], "strict");
    assert_eq!(row["restore_decision"], "success");
    assert_eq!(row["restore_unknown_token_count"], 0);
    assert_eq!(row["restore_manifest_bypass_count"], 0);
    assert_eq!(row["restore_fresh_pii_count"], 0);
    assert!(
        row["restore_phase_mask"].is_i64(),
        "restore_phase_mask must be a present integer: {row}"
    );
    assert!(
        !export_stdout.contains("alice@example.invalid") && !export_stdout.contains("<Email_1>"),
        "jsonl export must not contain raw PII"
    );
}

#[test]
fn t04c_tolerant_restore_omits_empty_warning_array() {
    let (_, blob, _) = clean_ok("No PII here.");
    let (code, stdout, stderr) =
        restore_json_with_args(&["--restore-mode=tolerant"], &blob, "Plain reply.");

    assert_eq!(code, Some(0), "stderr={}", String::from_utf8_lossy(&stderr));
    let resp: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(resp["text"].as_str().unwrap(), "Plain reply.");
    assert!(
        resp.get("restore_warning").is_none(),
        "empty restore_warning must be omitted: {resp}"
    );
}

#[test]
fn cascade_restored_class_alpha_not_trapped() {
    let (blob, tokens) = build_blob_and_tokens(|s| {
        vec![s
            .tokenize(
                &PiiClass::custom("order_ref").expect("valid custom class"),
                "tenant_class_a",
            )
            .unwrap()]
    });
    assert_session_scoped_custom_token(&tokens[0]);

    let restored = restore_success_text(&blob, &format!("Reference {} is ready.", tokens[0]));

    assert_eq!(restored, "Reference tenant_class_a is ready.");
}

#[test]
fn cascade_restored_song_user_artist_tenant() {
    let cases = [
        ("song_ref", "tenant_class_b"),
        ("user_ref", "tenant_class_c"),
        ("artist_ref", "Artist_1"),
        ("tenant_ref", "Tenant_5"),
    ];
    let (blob, tokens) = build_blob_and_tokens(|s| {
        cases
            .iter()
            .map(|(class, raw)| {
                s.tokenize(&PiiClass::custom(class).expect("valid custom class"), raw)
                    .unwrap()
            })
            .collect()
    });
    for token in &tokens {
        assert_session_scoped_custom_token(token);
    }

    let reply = format!(
        "{} / {} / {} / {}",
        tokens[0], tokens[1], tokens[2], tokens[3]
    );
    let restored = restore_success_text(&blob, &reply);

    assert_eq!(
        restored,
        "tenant_class_b / tenant_class_c / Artist_1 / Tenant_5"
    );
}

#[test]
fn cascade_restored_snake_case() {
    let cases = [
        ("order_raw", "class_alpha_7"),
        ("tenant_raw", "tenant_5"),
        ("class_raw", "class_1"),
        ("song_title_raw", "song_title_3"),
    ];
    let (blob, tokens) = build_blob_and_tokens(|s| {
        cases
            .iter()
            .map(|(class, raw)| {
                s.tokenize(&PiiClass::custom(class).expect("valid custom class"), raw)
                    .unwrap()
            })
            .collect()
    });
    for token in &tokens {
        assert_session_scoped_custom_token(token);
    }

    let reply = format!("{} {} {} {}", tokens[0], tokens[1], tokens[2], tokens[3]);
    let restored = restore_success_text(&blob, &reply);

    assert_eq!(restored, "class_alpha_7 tenant_5 class_1 song_title_3");
}

#[test]
fn cascade_llm_hallucination_still_trapped() {
    let (blob, tokens) = build_blob_and_tokens(|s| {
        vec![s
            .tokenize(
                &PiiClass::custom("order_ref").expect("valid custom class"),
                "tenant_class_a",
            )
            .unwrap()]
    });
    assert_session_scoped_custom_token(&tokens[0]);

    let text = format!("Known {} and unknown <deadbeef:Email_99>.", tokens[0]);
    let (code, stdout, stderr) = restore_json(&blob, &text);

    assert_eq!(
        code,
        Some(3),
        "expected exit 3, stdout={} stderr={}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(
        parse_stderr_variant(&stderr),
        json!({ "error": "UnknownToken", "exit": 3, "token": "<deadbeef:Email_99>" })
    );
}

#[test]
fn cascade_trap_boundary_crossing_not_exempted() {
    let (blob, tokens) = build_blob_and_tokens(|s| {
        vec![s
            .tokenize(
                &PiiClass::custom("name_ref").expect("valid custom class"),
                "deadbeef:email",
            )
            .unwrap()]
    });
    assert_session_scoped_custom_token(&tokens[0]);

    let text = format!("{}_7", tokens[0]);
    let (code, stdout, stderr) = restore_json(&blob, &text);

    assert_eq!(
        code,
        Some(3),
        "expected exit 3, stdout={} stderr={}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(
        parse_stderr_variant(&stderr),
        json!({ "error": "UnknownToken", "exit": 3, "token": "deadbeef:email_7" })
    );
}

#[test]
fn clean_echoes_locale_chain_from_cli() {
    let v = clean_json_with_args(
        &["--locale", "fr-FR,de-DE"],
        "Reach alice@example.invalid today.",
    );

    assert_eq!(
        v["stats"]["locale_chain"],
        json!(["fr-FR", "de-DE", "global"])
    );
}

#[test]
fn rulepack_recognizer_is_gated_by_policy_locale() {
    let (_dir, path) =
        write_policy_with_rulepack(&de_email_rulepack("\"de-DE\""), Some("\"en-US\""));
    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "kennung kundennummer-123",
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty(), "policy config must not emit stdout");
    assert_policy_config_envelope(&out.stderr);

    let (_dir, path) =
        write_policy_with_rulepack(&de_email_rulepack("\"de-DE\""), Some("\"de-DE\""));
    let v = clean_json_with_args(
        &[&format!("--policy={}", path.display())],
        "kennung kundennummer-123",
    );
    let clean = v["clean_text"].as_str().unwrap();

    assert!(clean.starts_with("kennung <"));
    assert!(clean.ends_with(":Email_1>"));
    assert_eq!(v["stats"]["detections"], 1);
}

#[test]
fn rulepack_recognizer_fr_fr_not_gated_by_en_us() {
    let rulepack = de_email_rulepack("\"fr-FR\"").replace("kundennummer", "ticket");
    let (_dir, path) = write_policy_with_rulepack(&rulepack, Some("\"en-US\""));
    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "kennung ticket-123",
    );

    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty(), "policy config must not emit stdout");
    assert_policy_config_envelope(&out.stderr);
}

#[test]
fn rulepack_dictionary_matcher_detects_when_locale_matches() {
    let rulepack = r#"
schema_version = "0.1.0"
rulepack_id = "test-dict"
rulepack_version = "0.4.0"
default_locales = ["de-DE"]

[[recognizers]]
id = "email.de"
class = "Email"
enabled = true
locales = ["de-DE"]

[recognizers.match]
kind = "dictionary"
terms = ["Sonnenlied"]

[recognizers.token]
"#;
    let (_dir, path) = write_policy_with_rulepack(rulepack, Some("\"en-US\""));
    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "track Sonnenlied",
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty(), "policy config must not emit stdout");
    assert_policy_config_envelope(&out.stderr);

    let (_dir, path) = write_policy_with_rulepack(rulepack, Some("\"de-DE\""));
    let v = clean_json_with_args(
        &[&format!("--policy={}", path.display())],
        "track Sonnenlied",
    );
    let clean = v["clean_text"].as_str().unwrap();
    assert!(clean.starts_with("track <"));
    assert!(clean.ends_with(":Email_1>"));
    assert_eq!(v["stats"]["detections"], 1);
    assert_eq!(v["stats"]["locale_chain"], json!(["de-DE", "global"]));
}

#[test]
fn t21a_email_header_does_not_fire_on_inline_titlecase() {
    let (_dir, path) = write_policy_with_bundled_rulepacks(&["core"], "en-US");
    let input = "I love using Microsoft Word and React Components in New York";
    let v = clean_json_with_args(&[&format!("--policy={}", path.display())], input);

    assert_eq!(v["clean_text"], input);
    assert_eq!(v["stats"]["detections"], 0);
}

#[test]
fn t21c_email_header_rejects_body_from_without_bracket() {
    let (_dir, path) = write_policy_with_bundled_rulepacks(&["core"], "en-US");
    let input = "From: React Component for context.\n";
    let v = clean_json_with_args(&[&format!("--policy={}", path.display())], input);

    assert_eq!(v["clean_text"], input);
    assert_eq!(v["stats"]["detections"], 0);
}

#[test]
fn t21e_email_header_de_locale() {
    let (_dir, path) =
        write_policy_with_bundled_rulepacks(&["core", "locale-de", "locale-en"], "de-DE");
    let input = "Von: Alice Example <alice@example.invalid>";
    let v = clean_json_with_args(&[&format!("--policy={}", path.display())], input);
    let clean = v["clean_text"].as_str().unwrap();

    assert!(
        Regex::new(r"^Von: <[0-9a-f]{8}:Name_\d+> <<[0-9a-f]{8}:Email_\d+>>$")
            .unwrap()
            .is_match(clean)
    );
    assert_eq!(v["stats"]["detections"], 2);
    assert_eq!(v["stats"]["locale_chain"], json!(["de-DE", "global"]));

    let restored = restore_success_text(v["session_blob"].as_str().unwrap(), clean);
    assert_eq!(restored, input);
}

#[test]
fn t21f_prompt_preamble_threshold_03_pipeline_end_to_end() {
    let (_dir, path) =
        write_policy_with_test_ner(&["core", "locale-de", "locale-en"], "de-DE", "de", 0.3);
    let input = "Du antwortest als Artistfy-Support an Alice Example.";
    let v = clean_json_with_args(&[&format!("--policy={}", path.display())], input);
    let clean = v["clean_text"].as_str().unwrap();

    assert!(
        Regex::new(r"^Du antwortest als Artistfy-Support an <[0-9a-f]{8}:Name_\d+>\.$")
            .unwrap()
            .is_match(clean),
        "unexpected clean text: {clean}"
    );
    assert_eq!(v["stats"]["detections"], 1);
    assert_eq!(v["stats"]["locale_chain"], json!(["de-DE", "global"]));

    let restored = restore_success_text(v["session_blob"].as_str().unwrap(), clean);
    assert_eq!(restored, input);
}

#[test]
fn t22_audit_log_per_term_traceability() {
    let dir = tempdir().unwrap();
    let rulepack_path = dir.path().join("rulepack.toml");
    fs::write(
        &rulepack_path,
        r#"
schema_version = "0.1.0"
rulepack_id = "audit-dict"
rulepack_version = "0.4.1"
default_locales = ["global"]

[[recognizers]]
id = "audit_terms"
class = "custom:term"
enabled = true
locales = ["global"]

[recognizers.match]
kind = "dictionary"
terms = ["foo", "bar", "baz"]
case_sensitive = true

[recognizers.token]
"#,
    )
    .unwrap();
    let policy_path = dir.path().join("policy.toml");
    fs::write(
        &policy_path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = []
paths = ["{}"]

[[rule]]
kind = "class"
class = "custom:term"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
            rulepack_path.display()
        ),
    )
    .unwrap();
    let audit_path = dir.path().join("audit.sqlite");

    let v = clean_json_with_args(
        &[
            &format!("--policy={}", policy_path.display()),
            &format!("--audit-db={}", audit_path.display()),
        ],
        "foo bar baz",
    );

    assert_eq!(v["stats"]["detections"], 3);
    let logger = SqliteLogger::new(&audit_path).expect("audit log opens");
    let entries = logger.entries().expect("audit entries");
    assert_eq!(entries.len(), 3);
    for (index, entry) in entries.iter().enumerate() {
        let source_shape = Regex::new(&format!(r"^dictionary:[a-z_]+\[#{}\]$", index)).unwrap();
        assert!(
            source_shape.is_match(&entry.source),
            "unexpected audit source: {}",
            entry.source
        );
    }
}

#[test]
fn audit_export_refuses_to_overwrite_its_database() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("audit.sqlite");
    clean_ok_with_args(
        &["--audit-db", db.to_str().unwrap()],
        "sample@example.invalid",
    );
    let before = fs::read(&db).unwrap();
    let alias = dir.path().join("report.jsonl");
    fs::hard_link(&db, &alias).unwrap();
    for output in [&db, &alias] {
        let result = Command::cargo_bin("gaze")
            .unwrap()
            .args(["audit", "export", "--audit-db"])
            .arg(&db)
            .arg("--output")
            .arg(output)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(4));
        assert!(result.stdout.is_empty());
        assert_eq!(fs::read(&db).unwrap(), before);
    }
}

#[test]
fn s4_audit_query_and_export_return_filtered_metadata_rows() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");

    let clean = clean_raw_with_args(
        &[&format!("--audit-db={}", audit_path.display())],
        "Email alice@example.invalid",
    );
    assert!(
        clean.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );

    let query = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "query",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--class",
            "email",
            "--action",
            "tokenize",
            "--document-kind",
            "text",
        ])
        .output()
        .unwrap();
    assert!(
        query.status.success(),
        "audit query failed: {}",
        String::from_utf8_lossy(&query.stderr)
    );
    let stdout = String::from_utf8(query.stdout).unwrap();
    assert!(stdout.starts_with(
        "source\trecognizer_id\trecognizer_version_id\tclass\taction\tfield_name\tdocument_kind\tconflict_loser\tdecided_by\tcreated_at\tsession_id\tsnapshot_scheme\tsnapshot_alg\tsnapshot_key_version\tvalidator_fail_reason\tambiguity_record\tcollision_family\tcollision_variant\tfallback_triggered\tprovenance_stage\tprovenance_model_id\tprovenance_model_version\tprovenance_artifact_sha256\tprovenance_tokenizer_sha256\tprovenance_locale_resolved\tprovenance_locale_match_kind\tprovenance_canonical_class\tprovenance_native_class\tprovenance_confidence\tprovenance_merged_from\trestore_policy\trestore_decision\trestore_unknown_token_count\trestore_manifest_bypass_count\trestore_fresh_pii_count\trestore_phase_mask\trestore_trap_shape_count\tlabelled_value_scan_reason\toutcome\toutcome_reason\tfield_path_depth\tfield_evidence\n"
    ));
    assert!(
        stdout.lines().any(|line| line
            .starts_with("email.global\temail.global\t\temail\ttokenize\t\ttext\tfalse\t")),
        "unexpected query stdout: {stdout}"
    );

    let export_path = dir.path().join("audit.jsonl");
    let export = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "export",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--format",
            "jsonl",
            "--output",
            export_path.to_str().unwrap(),
            "--source",
            "email.global",
        ])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "audit export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert!(export.stdout.is_empty());
    let rows = fs::read_to_string(export_path).unwrap();
    let row: Value = serde_json::from_str(rows.lines().next().unwrap()).unwrap();
    assert_eq!(row["class"], "email");
    assert_eq!(row["source"], "email.global");
    assert_eq!(row["recognizer_id"], "email.global");
    assert_eq!(row["recognizer_version_id"], Value::Null);
    assert_eq!(row["action"], "tokenize");
    assert_eq!(row["field_name"], Value::Null);
    assert_eq!(row["document_kind"], "text");
    assert_eq!(row["conflict_loser"], false);
    assert!(row.get("decided_by").is_some());
    assert!(row.get("session_id").is_some());
    assert!(row.get("snapshot_scheme").is_some());
    assert!(row.get("snapshot_alg").is_some());
    assert!(row.get("snapshot_key_version").is_some());
}

#[test]
fn s4_audit_query_filters_ambiguity_and_collision_metadata() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");
    let conn = Connection::open(&audit_path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE redaction_log (
            source TEXT NOT NULL,
            class TEXT NOT NULL,
            action TEXT NOT NULL,
            field_name TEXT NULL,
            document_kind TEXT NOT NULL,
            conflict_loser INTEGER NOT NULL,
            decided_by TEXT NOT NULL DEFAULT 'none',
            created_at INTEGER NULL,
            session_id TEXT NULL,
            snapshot_scheme TEXT NOT NULL DEFAULT 'gaze.snapshot.v1.sha256-salted',
            snapshot_alg TEXT NOT NULL DEFAULT 'SHA-256',
            snapshot_key_version INTEGER NULL,
            validator_fail_reason TEXT NULL,
            ambiguity_record TEXT NULL,
            collision_family TEXT NULL,
            collision_variant TEXT NULL
        );
        INSERT INTO redaction_log
            (source, class, action, field_name, document_kind, conflict_loser, decided_by,
             created_at, session_id, snapshot_scheme, snapshot_alg, snapshot_key_version,
             validator_fail_reason, ambiguity_record, collision_family, collision_variant)
        VALUES
            ('regex', 'email', 'tokenize', NULL, 'text', 0, 'none',
             100, NULL, 'gaze.snapshot.v1.sha256-salted', 'SHA-256', NULL,
             NULL, NULL, NULL, NULL),
            ('hybrid', 'custom:postal_or_phone_de', 'tokenize', NULL, 'text', 0, 'validator',
             200, NULL, 'gaze.snapshot.v1.sha256-salted', 'SHA-256', NULL,
             '"luhn_failed"',
             '{"ambiguity_class":"custom:postal_or_phone_de","losing_candidates":[{"class":"custom:postal_de","recognizer_id":"postal-de"}],"reason":"no_anchor"}',
             'de-postal-phone', 'postal-de');
        "#,
    )
    .unwrap();

    let query = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "query",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--has-ambiguity",
            "--ambiguity-reason",
            "no-anchor",
            "--collision-family",
            "de-postal-phone",
            "--collision-variant",
            "postal-de",
        ])
        .output()
        .unwrap();
    assert!(
        query.status.success(),
        "audit query failed: {}",
        String::from_utf8_lossy(&query.stderr)
    );
    let stdout = String::from_utf8(query.stdout).unwrap();
    assert!(stdout.lines().next().unwrap().ends_with("\tambiguity"));
    assert!(stdout.contains("hybrid\t\t\tcustom:postal_or_phone_de"));
    assert!(!stdout.contains("regex\t\t\temail"));
    assert!(stdout.contains(
        "class=custom:postal_or_phone_de reason=no_anchor losing=[custom:postal_de:postal-de]"
    ));

    let export = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "export",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--format",
            "jsonl",
            "--has-ambiguity",
            "--ambiguity-reason",
            "no-anchor",
        ])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "audit export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    let row: Value = serde_json::from_slice(&export.stdout).unwrap();
    assert_eq!(row["validator_fail_reason"], "luhn_failed");
    assert_eq!(row["ambiguity_record"]["reason"], "no_anchor");
    assert_eq!(row["collision_family"], "de-postal-phone");
    assert_eq!(row["collision_variant"], "postal-de");
}

#[test]
fn s2_audit_cli_smoke_filters_created_at_range() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");

    let clean = clean_raw_with_args(
        &[&format!("--audit-db={}", audit_path.display())],
        "Email alice@example.invalid",
    );
    assert!(
        clean.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );

    let query = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "query",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--from",
            "1970-01-01T00:00:00Z",
            "--to",
            "2999-12-31T23:59:59Z",
        ])
        .output()
        .unwrap();
    assert!(
        query.status.success(),
        "audit query failed: {}",
        String::from_utf8_lossy(&query.stderr)
    );
    assert_no_raw_audit_pii(&query.stdout);

    let stdout = String::from_utf8(query.stdout).unwrap();
    let row = stdout
        .lines()
        .find(|line| {
            line.starts_with("email.global\temail.global\t\temail\ttokenize\t\ttext\tfalse\t")
        })
        .expect("expected email audit row in bounded time range");
    let created_at = row
        .split('\t')
        .nth(9)
        .expect("created_at column")
        .parse::<i64>()
        .expect("created_at is epoch milliseconds");
    assert!(created_at > 0, "expected positive created_at: {row}");

    let future = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "query",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--from",
            "2999-12-31T23:59:59Z",
        ])
        .output()
        .unwrap();
    assert!(
        future.status.success(),
        "future audit query failed: {}",
        String::from_utf8_lossy(&future.stderr)
    );
    let future_stdout = String::from_utf8(future.stdout).unwrap();
    assert_eq!(
        future_stdout.lines().count(),
        1,
        "future lower bound should return only the header: {future_stdout}"
    );
}

#[test]
fn s1_audit_cli_smoke_filters_session_without_leaking_raw_or_other_session() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");
    let raw_a = "Email alice@example.invalid";
    let raw_b = "Email bob@example.invalid";

    for raw in [raw_a, raw_b] {
        let clean = clean_raw_with_args(&[&format!("--audit-db={}", audit_path.display())], raw);
        assert!(
            clean.status.success(),
            "clean failed: {}",
            String::from_utf8_lossy(&clean.stderr)
        );
    }

    let export = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "export",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--format",
            "jsonl",
        ])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "audit export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert_no_raw_audit_pii(&export.stdout);
    assert!(!export
        .stdout
        .windows(b"bob@example.invalid".len())
        .any(|window| window == b"bob@example.invalid"));
    let rows: Vec<Value> = String::from_utf8(export.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let session_a = rows[0]["session_id"].as_str().unwrap().to_string();
    let session_b = rows[1]["session_id"].as_str().unwrap().to_string();
    assert_ne!(session_a, session_b);

    let query = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "query",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--session",
            &session_a,
        ])
        .output()
        .unwrap();
    assert!(
        query.status.success(),
        "audit query failed: {}",
        String::from_utf8_lossy(&query.stderr)
    );
    assert_no_raw_audit_pii(&query.stdout);
    assert!(
        !query
            .stdout
            .windows(session_b.len())
            .any(|window| window == session_b.as_bytes()),
        "non-matching session id leaked in filtered output"
    );
    let stdout = String::from_utf8(query.stdout).unwrap();
    assert!(stdout.contains(&session_a), "filtered output: {stdout}");
    assert_eq!(stdout.lines().count(), 2, "filtered output: {stdout}");
}

#[test]
fn t_audit_session_id_is_opaque_not_session_hex() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");

    let clean = clean_json_with_args(
        &[&format!("--audit-db={}", audit_path.display())],
        "Email alice@example.invalid",
    );
    let clean_text = clean["clean_text"].as_str().unwrap();
    let token = clean_text
        .split_whitespace()
        .find(|part| part.starts_with('<'))
        .expect("tokenized email");
    let token_session_hex = token
        .trim_start_matches('<')
        .split(':')
        .next()
        .expect("token prefix");

    let export = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "export",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--format",
            "jsonl",
        ])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "audit export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    let row: Value = serde_json::from_slice(&export.stdout).unwrap();
    let audit_session_id = row["session_id"].as_str().unwrap();
    assert_ne!(audit_session_id, token_session_hex);
    assert_eq!(audit_session_id.len(), 36);
    assert_eq!(&audit_session_id[14..15], "7");
}

#[test]
fn s2_audit_invalid_iso8601_is_policy_config_for_query_and_export() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");

    for subcommand in ["query", "export"] {
        let mut command = Command::cargo_bin("gaze").unwrap();
        command.args([
            "audit",
            subcommand,
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--from",
            "invalid-date",
        ]);
        if subcommand == "export" {
            command.args(["--format", "jsonl"]);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let stderr: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(stderr["error"], "PolicyConfig");
        assert_eq!(stderr["exit"], 2);
        assert_eq!(
            stderr["detail"],
            format!("invalid audit ISO 8601 timestamp: {:?}", "invalid-date")
        );
    }
}

fn clean_with_outcomes_table(table: &str) -> std::process::Output {
    let (dir, base) = write_minimal_policy();
    let path = dir.path().join("outcomes.toml");
    fs::write(
        &path,
        format!("{table}\n{}", fs::read_to_string(base).unwrap()),
    )
    .unwrap();
    clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "Email alice@example.com about order 4711",
    )
}

#[test]
fn outcomes_policy_parses_without_changing_clean_output() {
    let baseline = clean_with_outcomes_table("");
    assert_eq!(baseline.status.code(), Some(0));
    let token = Regex::new(r"<[^>]+>").unwrap();
    for value in ["protect", "refuse", "pass_audited"] {
        let out =
            clean_with_outcomes_table(&format!("[outcomes]\npossibly_sensitive = \"{value}\"\n"));
        assert_eq!(out.status.code(), Some(0), "{value}");
        let stdout: Value = serde_json::from_slice(&out.stdout).unwrap();
        let expected: Value = serde_json::from_slice(&baseline.stdout).unwrap();
        // Session tokens are random per run; the clean text shape must match.
        let shape = |v: &Value| {
            token
                .replace_all(v["clean_text"].as_str().unwrap(), "<T>")
                .into_owned()
        };
        assert_eq!(shape(&stdout), shape(&expected), "{value}");
        assert!(!shape(&stdout).contains("alice@example.com"));
    }
}

#[test]
fn outcomes_policy_rejects_unknown_values_and_untransformable_knob() {
    for table in [
        "[outcomes]\npossibly_sensitive = \"pass\"\n",
        "[outcomes]\nconfirmed_untransformable = \"pass_audited\"\n",
    ] {
        let out = clean_with_outcomes_table(table);
        assert_eq!(out.status.code(), Some(2), "{table}");
        assert!(out.stdout.is_empty());
        assert_policy_config_envelope(&out.stderr);
    }
}

#[test]
fn s1_policy_audit_defaults_are_not_supported() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.audit]
session = "0196758d-5f00-7a8a-9a4c-6b1347a1f0d2"

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = 'alice@example[.]com'
class = "email"

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();

    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "Email alice@example.invalid",
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let stderr: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(stderr["error"], "PolicyConfig");
}

#[test]
fn s4_audit_export_does_not_return_raw_pii() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");
    // Source: synthetic-non-reachable; no DE equivalent of NANPA 555-01XX exists;
    // literals chosen for parser-valid + non-routable.
    let raw_input =
        "Hello Dr. Schmidt, your phone is +4915100000000 and email alice@example.invalid";

    let clean = clean_raw_with_args(
        &[&format!("--audit-db={}", audit_path.display())],
        raw_input,
    );
    assert!(
        clean.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );

    let query = Command::cargo_bin("gaze")
        .unwrap()
        .args(["audit", "query", "--audit-db", audit_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        query.status.success(),
        "audit query failed: {}",
        String::from_utf8_lossy(&query.stderr)
    );
    assert_no_raw_audit_pii(&query.stdout);

    let export = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "export",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--format",
            "jsonl",
        ])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "audit export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert_no_raw_audit_pii(&export.stdout);
}

#[test]
fn s4_audit_extra_column_not_leaked() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");

    let clean = clean_raw_with_args(
        &[&format!("--audit-db={}", audit_path.display())],
        "Some content here for alice@example.invalid",
    );
    assert!(
        clean.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );

    {
        let conn = Connection::open(&audit_path).unwrap();
        conn.execute("ALTER TABLE redaction_log ADD COLUMN raw_value TEXT", [])
            .unwrap();
        conn.execute(
            "UPDATE redaction_log SET raw_value = ?",
            ["Dr. Schmidt's secret SSN: 999-99-9999"],
        )
        .unwrap();
    }

    let query = Command::cargo_bin("gaze")
        .unwrap()
        .args(["audit", "query", "--audit-db", audit_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        query.status.success(),
        "audit query failed: {}",
        String::from_utf8_lossy(&query.stderr)
    );

    let export = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "export",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--format",
            "jsonl",
        ])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "audit export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );

    let needle = b"Dr. Schmidt's secret SSN";
    assert!(
        !query
            .stdout
            .windows(needle.len())
            .any(|window| window == needle),
        "FAIL: extra column raw_value leaked in audit query output"
    );
    assert!(
        !export
            .stdout
            .windows(needle.len())
            .any(|window| window == needle),
        "FAIL: extra column raw_value leaked in audit export output"
    );
}

#[test]
fn s4_audit_query_columns_are_restricted() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");

    let clean = clean_raw_with_args(
        &[&format!("--audit-db={}", audit_path.display())],
        "Some content here for alice@example.invalid",
    );
    assert!(
        clean.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );

    let conn = Connection::open(&audit_path).unwrap();
    conn.execute("ALTER TABLE redaction_log ADD COLUMN raw_value TEXT", [])
        .unwrap();
    let present_columns = all_audit_columns();
    let (sql, values) = build_audit_query_sql(&AuditFilter::default(), &present_columns);
    assert!(
        values.is_empty(),
        "default audit filter should not bind query values"
    );
    let stmt = conn.prepare(&sql).unwrap();
    let column_names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let expected: Vec<String> = AUDIT_RESTRICTED_COLUMNS
        .iter()
        .map(|column| column.to_string())
        .collect();

    assert_eq!(
        column_names, expected,
        "audit query SQL must return exactly AUDIT_RESTRICTED_COLUMNS"
    );
}

#[test]
fn s4_audit_export_jsonl_keys_match_restricted_columns() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");

    let clean = clean_raw_with_args(
        &[&format!("--audit-db={}", audit_path.display())],
        "Email alice@example.invalid",
    );
    assert!(
        clean.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );

    let query = Command::cargo_bin("gaze")
        .unwrap()
        .args(["audit", "query", "--audit-db", audit_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        query.status.success(),
        "audit query failed: {}",
        String::from_utf8_lossy(&query.stderr)
    );
    let tsv = String::from_utf8(query.stdout).unwrap();
    let mut tsv_lines = tsv.lines();
    let header = tsv_lines.next().expect("TSV header");
    let values = tsv_lines.next().expect("TSV row");
    assert_eq!(
        header.split('\t').collect::<Vec<_>>(),
        AUDIT_RESTRICTED_COLUMNS,
        "TSV header must match the restricted column order"
    );
    assert_eq!(
        values.split('\t').count(),
        AUDIT_RESTRICTED_COLUMNS.len(),
        "TSV row must have one value per restricted column"
    );

    let export = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "audit",
            "export",
            "--audit-db",
            audit_path.to_str().unwrap(),
            "--format",
            "jsonl",
        ])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "audit export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );

    let stdout = String::from_utf8(export.stdout).unwrap();
    let line = stdout
        .lines()
        .next()
        .expect("jsonl export must emit at least one row");
    let row: Value = serde_json::from_str(line).expect("jsonl line must be valid JSON");
    let mut keys: Vec<String> = row
        .as_object()
        .expect("jsonl row must be a JSON object")
        .keys()
        .map(|key| key.to_string())
        .collect();
    keys.sort();
    let mut expected: Vec<String> = AUDIT_RESTRICTED_COLUMNS
        .iter()
        .map(|column| (*column).to_string())
        .collect();
    expected.sort();
    assert_eq!(
        keys.len(),
        AUDIT_RESTRICTED_COLUMNS.len(),
        "jsonl row must have one key per restricted column"
    );
    assert_eq!(
        keys, expected,
        "audit export jsonl keys must match AUDIT_RESTRICTED_COLUMNS"
    );
    for column in [
        "labelled_value_scan_reason",
        "restore_policy",
        "restore_decision",
        "restore_unknown_token_count",
        "restore_manifest_bypass_count",
        "restore_fresh_pii_count",
        "restore_phase_mask",
    ] {
        assert!(
            row.as_object().unwrap().contains_key(column),
            "jsonl row must include {column}"
        );
    }
}

#[test]
fn p5_audit_query_reads_structural_agent_recipient_source() {
    let (_dir, policy_path) =
        write_policy_with_bundled_rulepacks(&["core", "locale-de", "locale-en"], "de-DE");
    let audit_dir = tempdir().unwrap();
    let audit_path = audit_dir.path().join("audit.sqlite");

    let clean = clean_raw_with_args(
        &[
            &format!("--policy={}", policy_path.display()),
            &format!("--audit-db={}", audit_path.display()),
        ],
        "Du antwortest als Artistfy-Support an Alice Example.",
    );
    assert!(
        clean.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let body: Value = serde_json::from_slice(&clean.stdout).expect("stdout is JSON");
    assert!(
        Regex::new(r"^Du antwortest als Artistfy-Support an <[0-9a-f]{8}:Name_\d+>\.$")
            .unwrap()
            .is_match(body["clean_text"].as_str().expect("clean_text")),
        "unexpected clean_text: {}",
        body["clean_text"]
    );

    // Phase 5: `AUDIT_RESTRICTED_COLUMNS` is the safe display allow-list, and
    // `source` is intentionally present so audit reads can explain the
    // structural family without a schema change.
    assert!(AUDIT_RESTRICTED_COLUMNS.contains(&"source"));
    let present_columns = all_audit_columns();
    let (sql, values) = build_audit_query_sql(&AuditFilter::default(), &present_columns);
    let conn = Connection::open(&audit_path).unwrap();
    let mut stmt = conn.prepare(&sql).unwrap();
    let rows = stmt
        .query_map(params_from_iter(values.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(8)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    assert_eq!(
        rows,
        vec![(
            "structural.agent_recipient".to_string(),
            "name".to_string(),
            "tokenize".to_string(),
            "none".to_string()
        )]
    );
}

fn assert_no_raw_audit_pii(bytes: &[u8]) {
    for raw in [
        b"Dr. Schmidt".as_slice(),
        b"+4915100000000".as_slice(),
        b"alice@example.invalid".as_slice(),
    ] {
        assert!(
            !bytes.windows(raw.len()).any(|window| window == raw),
            "FAIL: raw PII '{}' found in audit output",
            String::from_utf8_lossy(raw)
        );
    }
}

#[test]
fn audit_purge_counts_the_rows_it_actually_matches_under_contention() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("audit.sqlite");
    clean_ok_with_args(
        &["--audit-db", path.to_str().unwrap()],
        "sample@example.invalid",
    );
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE; UPDATE redaction_log SET created_at = 1;")
        .unwrap();
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin("gaze"))
        .args(["audit", "purge", "--audit-db"])
        .arg(&path)
        .arg("--before=2000-01-01T00:00:00Z")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Readers can still see the old timestamp while the purge waits for our write lock.
    sleep(Duration::from_millis(250));
    conn.execute_batch("COMMIT").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["deleted"], 1);
    assert_eq!(report["matched"], report["deleted"]);
}

#[test]
fn t23_audit_purge_counts_deletes_and_restore_still_round_trips() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");

    let v = clean_json_with_args(
        &[&format!("--audit-db={}", audit_path.display())],
        "Email alice@example.invalid and bob@example.invalid.",
    );
    assert_eq!(v["stats"]["detections"], 2);
    let clean = v["clean_text"].as_str().unwrap();
    let blob = v["session_blob"].as_str().unwrap();
    assert_audit_db_has_no_raw_fixture_values(&audit_path);

    let conn = Connection::open(&audit_path).unwrap();
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM redaction_log", [], |row| row.get(0))
        .unwrap();
    assert_eq!(total, 2);
    conn.execute(
        "UPDATE redaction_log SET created_at = ?1 WHERE rowid = (SELECT rowid FROM redaction_log ORDER BY rowid LIMIT 1)",
        params![1_767_225_600_000_i64],
    )
    .unwrap();
    conn.execute(
        "UPDATE redaction_log SET created_at = ?1 WHERE rowid = (SELECT rowid FROM redaction_log ORDER BY rowid LIMIT 1 OFFSET 1)",
        params![1_772_323_200_000_i64],
    )
    .unwrap();
    drop(conn);

    let dry_run = Command::cargo_bin("gaze")
        .unwrap()
        .arg("audit")
        .arg("purge")
        .arg(format!("--audit-db={}", audit_path.display()))
        .arg("--before=2026-02-01T00:00:00Z")
        .arg("--dry-run")
        .output()
        .unwrap();
    assert!(
        dry_run.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    assert!(dry_run.stderr.is_empty());
    let dry_run_json: Value = serde_json::from_slice(&dry_run.stdout).unwrap();
    assert_eq!(
        dry_run_json,
        json!({ "dry_run": true, "matched": 1, "deleted": 0 })
    );

    let conn = Connection::open(&audit_path).unwrap();
    let total_after_dry_run: i64 = conn
        .query_row("SELECT COUNT(*) FROM redaction_log", [], |row| row.get(0))
        .unwrap();
    assert_eq!(total_after_dry_run, 2);
    drop(conn);

    let count = Command::cargo_bin("gaze")
        .unwrap()
        .arg("audit")
        .arg("purge")
        .arg(format!("--audit-db={}", audit_path.display()))
        .arg("--before=2026-02-01T00:00:00Z")
        .arg("--count")
        .output()
        .unwrap();
    assert!(
        count.status.success(),
        "--count failed: {}",
        String::from_utf8_lossy(&count.stderr)
    );
    assert!(count.stderr.is_empty());
    let count_json: Value = serde_json::from_slice(&count.stdout).unwrap();
    assert_eq!(count_json, dry_run_json);

    let conn = Connection::open(&audit_path).unwrap();
    let total_after_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM redaction_log", [], |row| row.get(0))
        .unwrap();
    assert_eq!(total_after_count, 2);
    drop(conn);

    let purge = Command::cargo_bin("gaze")
        .unwrap()
        .arg("audit")
        .arg("purge")
        .arg(format!("--audit-db={}", audit_path.display()))
        .arg("--before=2026-02-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(
        purge.status.success(),
        "purge failed: {}",
        String::from_utf8_lossy(&purge.stderr)
    );
    assert!(purge.stderr.is_empty());
    let purge_json: Value = serde_json::from_slice(&purge.stdout).unwrap();
    assert_eq!(
        purge_json,
        json!({ "dry_run": false, "matched": 1, "deleted": 1 })
    );

    let conn = Connection::open(&audit_path).unwrap();
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM redaction_log", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 1);
    let remaining_created_at: i64 = conn
        .query_row(
            "SELECT created_at FROM redaction_log ORDER BY rowid",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining_created_at, 1_772_323_200_000_i64);
    drop(conn);
    assert_audit_db_has_no_raw_fixture_values(&audit_path);

    let restored = restore_success_text(blob, clean);
    assert_eq!(
        restored,
        "Email alice@example.invalid and bob@example.invalid."
    );
}

fn assert_audit_db_has_no_raw_fixture_values(path: &std::path::Path) {
    let bytes = fs::read(path).unwrap();
    for raw in [
        b"alice@example.invalid".as_slice(),
        b"bob@example.invalid".as_slice(),
    ] {
        assert!(
            !bytes.windows(raw.len()).any(|window| window == raw),
            "FAIL: raw fixture value '{}' found in audit DB bytes",
            String::from_utf8_lossy(raw)
        );
    }
}

#[test]
fn t23_audit_purge_rejects_non_iso8601_before_with_quoted_input() {
    let dir = tempdir().unwrap();
    let audit_path = dir.path().join("audit.sqlite");
    for invalid in [
        "not-iso8601",
        "2026-02-31T00:00:00Z",
        "2025-04-31T00:00:00Z",
        "2026-13-01T00:00:00Z",
        "2026-02-01t00:00:00Z",
        "2026-02-01T00:00:00+01:00",
        "",
    ] {
        let out = Command::cargo_bin("gaze")
            .unwrap()
            .arg("audit")
            .arg("purge")
            .arg(format!("--audit-db={}", audit_path.display()))
            .arg(format!("--before={invalid}"))
            .output()
            .unwrap();

        assert_eq!(out.status.code(), Some(2), "invalid input: {invalid}");
        assert!(out.stdout.is_empty());
        let stderr = parse_stderr_variant(&out.stderr);
        assert_eq!(
            stderr,
            json!({ "error": "AuditPurgeIso8601", "exit": 2, "input": invalid }),
            "invalid input: {invalid}"
        );
    }
}

#[test]
fn t21g_pattern_template_uses_active_locale_de_when_en_loaded_after_de() {
    let (_dir, path) =
        write_policy_with_bundled_rulepacks(&["core", "locale-de", "locale-en"], "de-DE");
    let v = clean_json_with_args(
        &[&format!("--policy={}", path.display())],
        "Von: Alice Example <alice@example.invalid>",
    );
    let clean = v["clean_text"].as_str().unwrap();

    assert!(
        Regex::new(r"^Von: <[0-9a-f]{8}:Name_\d+> <<[0-9a-f]{8}:Email_\d+>>$")
            .unwrap()
            .is_match(clean)
    );
    assert_eq!(v["stats"]["detections"], 2);
    assert_eq!(v["stats"]["locale_chain"], json!(["de-DE", "global"]));
}

#[test]
fn t21h_pattern_template_falls_back_to_global_when_locale_not_loaded() {
    let (_dir, path) = write_policy_with_bundled_rulepacks(&["core"], "fr-FR");
    let v = clean_json_with_args(
        &[&format!("--policy={}", path.display())],
        "From: Alice Example <alice@example.invalid>",
    );
    let clean = v["clean_text"].as_str().unwrap();

    assert!(
        Regex::new(r"^From: <[0-9a-f]{8}:Name_\d+> <<[0-9a-f]{8}:Email_\d+>>$")
            .unwrap()
            .is_match(clean)
    );
    assert_eq!(v["stats"]["detections"], 2);
    assert_eq!(v["stats"]["locale_chain"], json!(["fr-FR", "global"]));
}

#[test]
fn t_cli_ner_threshold_out_of_range_fails_closed() {
    let out = clean_raw_with_args(&["--ner-threshold", "1.5"], "Reach support.");

    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert_policy_config_detail_contains(&out.stderr, "ner.threshold");
}

#[test]
fn s1_invalid_session_scope_is_symmetric_between_cli_and_toml() {
    let (_valid_dir, valid_policy) = write_policy_with_session_scope("persistent");
    let (_invalid_dir, invalid_policy) = write_policy_with_session_scope("forever");

    let cli_out = clean_raw_with_args(
        &[
            &format!("--policy={}", valid_policy.display()),
            "--session-scope=forever",
        ],
        "class-alpha-123",
    );
    let toml_out = clean_raw_with_args(
        &[&format!("--policy={}", invalid_policy.display())],
        "class-alpha-123",
    );

    assert_symmetric_policy_config(cli_out, toml_out);
}

#[test]
fn s1_invalid_bundled_rulepack_is_symmetric_between_cli_and_toml() {
    let (_valid_dir, valid_policy) = write_policy_with_bundled_id("core");
    let (_invalid_dir, invalid_policy) = write_policy_with_bundled_id("garbage");

    let cli_out = clean_raw_with_args(
        &[
            &format!("--policy={}", valid_policy.display()),
            "--rulepack-bundled=garbage",
        ],
        "class-alpha-123",
    );
    let toml_out = clean_raw_with_args(
        &[&format!("--policy={}", invalid_policy.display())],
        "class-alpha-123",
    );

    assert_symmetric_policy_config(cli_out, toml_out);
}

#[test]
fn s1_rulepack_bundled_garbage_no_policy_rejects() {
    let (_invalid_dir, invalid_policy) = write_policy_with_bundled_id("garbage");

    let cli_out = clean_raw_with_args(&["--rulepack-bundled=garbage"], "alice@example.invalid");
    let toml_out = clean_raw_with_args(
        &[&format!("--policy={}", invalid_policy.display())],
        "alice@example.invalid",
    );

    assert_symmetric_policy_config(cli_out, toml_out);
}

#[test]
fn s1_rulepack_path_missing_no_policy_rejects() {
    let dir = tempdir().unwrap();
    let missing_rulepack = dir.path().join("missing-rulepack.toml");
    let policy = dir.path().join("policy.toml");
    fs::write(
        &policy,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = []
paths = ["{}"]

[[rule]]
kind = "default"
action = "preserve"
"#,
            missing_rulepack.display()
        ),
    )
    .unwrap();

    let cli_out = clean_raw_with_args(
        &[&format!("--rulepack-path={}", missing_rulepack.display())],
        "alice@example.invalid",
    );
    let toml_out = clean_raw_with_args(
        &[&format!("--policy={}", policy.display())],
        "alice@example.invalid",
    );

    assert_symmetric_policy_config(cli_out, toml_out);
}

// Path-only overrides must tokenize detected classes and preserve restore/audit behavior.
#[test]
fn s1_rulepack_path_only_no_policy_tokenizes_custom_class() {
    let dir = tempdir().unwrap();
    let rulepack_path = dir.path().join("class-alpha.toml");
    fs::write(&rulepack_path, class_alpha_rulepack()).unwrap();
    let audit_path = dir.path().join("audit.sqlite");
    let input = "ticket class-alpha-123";

    let v = clean_json_with_args(
        &[
            &format!("--rulepack-path={}", rulepack_path.display()),
            &format!("--audit-db={}", audit_path.display()),
        ],
        input,
    );

    let clean = v["clean_text"].as_str().unwrap();
    assert!(
        clean.starts_with("ticket <"),
        "path-only no-policy run must redact the detected span; got: {clean}"
    );
    assert!(
        clean.ends_with(":Custom:class_alpha_1>"),
        "expected a custom:class_alpha token; got: {clean}"
    );
    assert_ne!(
        clean, input,
        "PII span must be tokenized, not preserved verbatim (silent leak)"
    );
    assert_eq!(v["stats"]["detections"], 1);

    assert_eq!(
        restore_success_text(v["session_blob"].as_str().unwrap(), clean),
        input
    );

    let logger = SqliteLogger::new(&audit_path).expect("audit log opens");
    let entries = logger.entries().expect("audit entries");
    assert_eq!(entries.len(), 1, "the recognizer must fire exactly once");
    assert_eq!(
        entries[0].action,
        gaze::Action::Tokenize,
        "path-only no-policy redaction must tokenize, not preserve"
    );
    assert!(
        matches!(entries[0].class, PiiClass::Custom(ref name) if name == "class_alpha"),
        "unexpected detection class: {:?}",
        entries[0].class
    );
    assert_eq!(
        entries[0].recognizer_id.as_deref(),
        Some("class-alpha.regex"),
        "unexpected recognizer_id: {:?}",
        entries[0].recognizer_id
    );
}

#[test]
fn prose_cues_keep_the_independent_id_winner_and_the_strictest_policy() {
    let dir = tempdir().unwrap();
    let pack = dir.path().join("ids.toml");
    let mut rules = String::from("schema_version = '0.1.0'\nrulepack_id = 'ids'\nrulepack_version = '0.1.0'\ndefault_locales = ['global']\n");
    for (id, priority) in [("record_id", 70), ("case_id", 10)] {
        rules.push_str(&format!("\n[[recognizers]]\nid = 'explicit.{id}'\nclass = 'custom:{id}'\nenabled = true\nlocales = ['global']\n[recognizers.match]\nkind = 'regex'\npattern = 'ZZ-[0-9]{{2}}'\n[recognizers.scoring]\nbase = 0.90\npriority = {priority}\n"));
    }
    fs::write(&pack, rules).unwrap();
    let pack_arg = format!("--rulepack-path={}", pack.display());
    for text in ["Observed ZZ-42", "Case ID: ZZ-42", "Employee ID: ZZ-42"] {
        let response = clean_json_with_args(&[&pack_arg], text);
        let clean = response["clean_text"].as_str().unwrap();
        assert!(clean.ends_with(":Custom:record_id_1>"), "{text}: {clean}");
        assert_eq!(
            restore_success_text(response["session_blob"].as_str().unwrap(), clean),
            text
        );
    }
    let policy = dir.path().join("policy.toml");
    for losing in ["case_id", "employee_id"] {
        fs::write(&policy, format!("[session]\nscope = 'persistent'\nttl_secs = 86400\n[[rule]]\nkind = 'class'\nclass = 'custom:{losing}'\naction = 'redact'\n[[rule]]\nkind = 'default'\naction = 'tokenize'\n")).unwrap();
        let response = clean_json_with_args(
            &[&pack_arg, &format!("--policy={}", policy.display())],
            "Employee ID: ZZ-42",
        );
        let clean = response["clean_text"].as_str().unwrap();
        assert_eq!(clean, "Employee ID: [REDACTED]");
        assert_eq!(
            restore_success_text(response["session_blob"].as_str().unwrap(), clean),
            clean
        );
    }
}

// Combining sources must protect classes from both bundled and path rulepacks.
#[test]
fn s1_rulepack_bundled_and_path_no_policy_tokenize_both_sources() {
    let dir = tempdir().unwrap();
    let rulepack_path = dir.path().join("class-alpha.toml");
    fs::write(&rulepack_path, class_alpha_rulepack()).unwrap();
    let audit_path = dir.path().join("audit.sqlite");
    let input = "Phone +1 555 0100 ticket class-alpha-123";

    let v = clean_json_with_args(
        &[
            "--rulepack-bundled",
            "core",
            &format!("--rulepack-path={}", rulepack_path.display()),
            &format!("--audit-db={}", audit_path.display()),
        ],
        input,
    );

    let clean = v["clean_text"].as_str().unwrap();
    assert!(
        !clean.contains("class-alpha-123"),
        "path rulepack PII must be tokenized, not preserved (leak): {clean}"
    );
    assert!(
        !clean.contains("+1 555 0100"),
        "bundled core phone must still be tokenized when a path rulepack is also present: {clean}"
    );
    assert_eq!(
        v["stats"]["detections"], 2,
        "both the bundled phone and the path custom class must be detected"
    );
    assert_eq!(
        restore_success_text(v["session_blob"].as_str().unwrap(), clean),
        input
    );

    let logger = SqliteLogger::new(&audit_path).expect("audit log opens");
    let entries = logger.entries().expect("audit entries");
    let winners = entries
        .iter()
        .filter(|entry| !entry.conflict_loser)
        .collect::<Vec<_>>();
    assert_eq!(winners.len(), 2, "both detections must be audited");
    assert!(
        winners
            .iter()
            .all(|entry| entry.action == gaze::Action::Tokenize),
        "every winning detection must be tokenized, none preserved: {entries:?}"
    );
    let path_entry = winners
        .iter()
        .find(|entry| matches!(entry.class, PiiClass::Custom(ref name) if name == "class_alpha"))
        .expect("the path rulepack's custom:class_alpha detection must be audited");
    assert_eq!(
        path_entry.recognizer_id.as_deref(),
        Some("class-alpha.regex"),
        "unexpected path recognizer_id: {:?}",
        path_entry.recognizer_id
    );
}

#[test]
fn s1_invalid_ner_locale_is_symmetric_between_cli_and_toml() {
    let (_valid_dir, valid_policy) = write_policy_with_ner_locale("en-US");
    let (_invalid_dir, invalid_policy) = write_policy_with_ner_locale("bad_locale_!");

    let cli_out = clean_raw_with_args(
        &[
            &format!("--policy={}", valid_policy.display()),
            "--ner-locale=bad_locale_!",
        ],
        "class-alpha-123",
    );
    let toml_out = clean_raw_with_args(
        &[&format!("--policy={}", invalid_policy.display())],
        "class-alpha-123",
    );

    assert_symmetric_policy_config(cli_out, toml_out);
}

#[test]
fn s1_session_scope_override_changes_observed_session_semantics() {
    let (_dir, policy) = write_policy_with_session_scope("persistent");
    let persistent = clean_json_with_args(
        &[&format!("--policy={}", policy.display())],
        "class-alpha-123",
    );
    assert_eq!(
        session_blob_scope(persistent["session_blob"].as_str().unwrap()),
        json!({ "Persistent": { "ttl_secs": 86400 } })
    );

    let conversation = clean_json_with_args(
        &[
            &format!("--policy={}", policy.display()),
            "--session-scope=conversation",
        ],
        "class-alpha-123",
    );
    assert_eq!(
        session_blob_scope(conversation["session_blob"].as_str().unwrap()),
        json!({ "Conversation": "cli" })
    );

    let ephemeral = clean_raw_with_args(
        &[
            &format!("--policy={}", policy.display()),
            "--session-scope=ephemeral",
        ],
        "class-alpha-123",
    );
    assert_eq!(
        ephemeral.status.code(),
        Some(2),
        "ephemeral sessions must retain export-forbidden semantics"
    );
    assert_eq!(
        parse_stderr_variant(&ephemeral.stderr),
        ephemeral_scope_error()
    );
    assert!(ephemeral.stdout.is_empty());
}

fn ephemeral_scope_error() -> Value {
    json!({
        "error": "PolicyConfig",
        "exit": 2,
        "detail": "gaze clean cannot use session scope ephemeral: ephemeral sessions forbid session_blob export; use scope conversation or persistent with ttl_secs > 0"
    })
}

#[test]
fn ephemeral_clean_policy_and_cli_return_exact_safe_configuration_error() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
schema_version = "0.1.0"
[session]
scope = "ephemeral"
[policy.rulepacks]
bundled = ["core"]
[[rule]]
kind = "default"
action = "tokenize"
"#,
    )
    .unwrap();
    let policy_arg = format!("--policy={}", path.display());
    for args in [vec![policy_arg.as_str()], vec!["--session-scope=ephemeral"]] {
        let out = clean_raw_with_args(&args, "mail alice@example.invalid");
        assert_eq!(out.status.code(), Some(2));
        assert!(
            out.stdout.is_empty(),
            "configuration errors must fail closed"
        );
        assert_eq!(
            parse_stderr_variant(&out.stderr),
            ephemeral_scope_error(),
            "only the exact safe error envelope may reach stderr"
        );
    }

    let out = clean_json_with_args(
        &[&policy_arg, "--session-scope=conversation"],
        "mail alice@example.invalid",
    );
    assert!(!out["clean_text"]
        .as_str()
        .unwrap()
        .contains("alice@example.invalid"));
    assert_eq!(
        session_blob_scope(out["session_blob"].as_str().unwrap()),
        json!({ "Conversation": "cli" })
    );
}

#[test]
fn s1_rulepack_bundled_override_changes_bundled_recognizer_availability() {
    let (_dir, policy) = write_policy_with_bundled_rulepacks(&["core"], "de-DE");
    let input = "Von: Alice Example <alice@example.invalid>";

    let without_locale_pack =
        clean_json_with_args(&[&format!("--policy={}", policy.display())], input);
    let baseline_clean = without_locale_pack["clean_text"].as_str().unwrap();
    assert!(baseline_clean.starts_with("Von: Alice Example <<"));
    assert!(baseline_clean.ends_with(":Email_1>>"));
    assert_eq!(without_locale_pack["stats"]["detections"], 1);

    let with_locale_pack = clean_json_with_args(
        &[
            &format!("--policy={}", policy.display()),
            "--rulepack-bundled=core,locale-de,locale-en",
        ],
        input,
    );
    let clean = with_locale_pack["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^Von: <[0-9a-f]{8}:Name_\d+> <<[0-9a-f]{8}:Email_\d+>>$")
            .unwrap()
            .is_match(clean),
        "unexpected clean text: {clean}"
    );
    assert_eq!(with_locale_pack["stats"]["detections"], 2);
}

#[test]
fn unified_core_toml_tokenizes_safe_and_locale_gated_recognizers() {
    // Source: synthetic-non-reachable; no DE equivalent of NANPA 555-01XX exists;
    // literals chosen for parser-valid + non-routable.
    let input = "Email alice@example.invalid phone +4915100000000 host 192.168.1.1 zip 94103-1234 IBAN GB82WEST12345698765432 card 4111111111111111";
    let (_core_dir, core_policy) = write_policy_with_core_extended_rulepacks(&["core"], "en-US");
    let unified = clean_json_with_args(&[&format!("--policy={}", core_policy.display())], input);
    let extended_clean = unified["clean_text"].as_str().unwrap();
    assert!(extended_clean.contains(":Email_1>"), "{extended_clean}");
    assert!(
        extended_clean.contains(":Custom:phone_1>"),
        "{extended_clean}"
    );
    assert!(
        extended_clean.contains(":Custom:ip_address_1>"),
        "{extended_clean}"
    );
    assert!(
        extended_clean.contains(":Custom:postal_code_1>"),
        "{extended_clean}"
    );
    assert!(
        extended_clean.contains(":Custom:family:payment-card-or-iban_1>"),
        "{extended_clean}"
    );
    assert!(
        extended_clean.contains(":Custom:credit_card_1>"),
        "{extended_clean}"
    );
    assert_eq!(unified["stats"]["detections"], 6);
    assert_eq!(
        restore_success_text(unified["session_blob"].as_str().unwrap(), extended_clean),
        input
    );
}

#[test]
fn s2_core_extended_cli_opt_in_mirrors_toml_and_rejects_garbage_symmetrically() {
    // Source: synthetic-non-reachable; no DE equivalent of NANPA 555-01XX exists;
    // literals chosen for parser-valid + non-routable.
    let input = "phone +4915100000000 host 192.168.1.1 zip 94103 IBAN GB82WEST12345698765432 card 4111111111111111";
    let (_toml_dir, toml_policy) =
        write_policy_with_core_extended_rulepacks(&["core", "core-extended"], "en-US");
    let toml = clean_json_with_args(&[&format!("--policy={}", toml_policy.display())], input);

    let (_cli_dir, cli_policy) = write_policy_with_core_extended_rulepacks(&["core"], "en-US");
    let cli = clean_json_with_args(
        &[
            &format!("--policy={}", cli_policy.display()),
            "--rulepack-bundled=core,core-extended",
        ],
        input,
    );

    assert_eq!(
        normalize_session_hex(toml["clean_text"].as_str().unwrap()),
        normalize_session_hex(cli["clean_text"].as_str().unwrap())
    );
    assert_eq!(toml["stats"]["detections"], cli["stats"]["detections"]);

    let (_valid_dir, valid_policy) = write_policy_with_core_extended_rulepacks(&["core"], "en-US");
    let (_invalid_dir, invalid_policy) =
        write_policy_with_core_extended_rulepacks(&["garbage"], "en-US");
    let cli_out = clean_raw_with_args(
        &[
            &format!("--policy={}", valid_policy.display()),
            "--rulepack-bundled=garbage",
        ],
        input,
    );
    let toml_out = clean_raw_with_args(&[&format!("--policy={}", invalid_policy.display())], input);
    assert_symmetric_policy_config(cli_out, toml_out);
}

/// The policy-less default is plain `core` (#3706), not the `core-extended`
/// compatibility alias: the locale-gated rows stay off and the chain stays
/// `global`, so a bare US ZIP is not tokenized without a locale.
#[test]
fn s2_core_extended_default_surface_does_not_load_phase2_recognizers() {
    let input = "ZIP 90210";
    let default = clean_json_with_args(&[], input);

    assert_eq!(default["clean_text"], input);
    assert_eq!(default["stats"]["detections"], 0);
    assert_eq!(default["stats"]["locale_chain"], json!(["global"]));

    let extended = clean_json_with_args(&["--rulepack-bundled=core-extended"], input);
    assert_ne!(extended["clean_text"], input, "{extended}");
}

#[test]
fn s2_cli_bundled_smoke_emits_formatted_phase2_tokens() {
    let value = clean_json_with_args(
        &["--rulepack-bundled", "core,core-extended"],
        "IBAN DE89 3704 0044 0532 0130 00 card 4111 1111 1111 1111",
    );
    let clean = value["clean_text"].as_str().unwrap();

    assert!(
        clean.contains("Custom:family:payment-card-or-iban"),
        "{clean}"
    );
    assert!(clean.contains("Custom:credit_card"), "{clean}");
    assert!(!clean.contains("3704 0044"), "{clean}");
    assert!(!clean.contains("4111 1111"), "{clean}");
    assert_eq!(value["stats"]["detections"], 2);
}

#[test]
fn s2_cli_bundled_smoke_luhn_failing_formatted_cc_tokenizes_only_after_a_card_cue() {
    // A Luhn-failing card after a card cue is still a card.
    let value = clean_json_with_args(
        &["--rulepack-bundled", "core,core-extended"],
        "Card 4111 1111 1111 1112",
    );
    let clean = value["clean_text"].as_str().unwrap();
    assert!(clean.starts_with("Card <"), "{clean}");
    assert!(clean.contains("Custom:credit_card"), "{clean}");
    assert!(!clean.contains("1112"), "{clean}");

    // Without a cue the Luhn veto stands: an order number is not a card.
    let value = clean_json_with_args(
        &["--rulepack-bundled", "core,core-extended"],
        "Order 4111 1111 1111 1112",
    );
    assert_eq!(value["clean_text"], "Order 4111 1111 1111 1112");
    assert_eq!(value["stats"]["detections"], 0);
}

#[test]
fn s3a_cli_bundled_core_extended_rejects_unassigned_e164_phone() {
    let value = clean_json_with_args(
        &["--rulepack-bundled", "core-extended"],
        "+99999999 is fake",
    );

    assert_eq!(value["clean_text"], "+99999999 is fake");
    assert_eq!(value["stats"]["detections"], 0);
}

#[test]
fn s3a_cli_bundled_core_extended_tokenizes_valid_e164_phone() {
    let value = clean_json_with_args(
        &["--rulepack-bundled", "core-extended"],
        // Source: synthetic-non-reachable; no DE equivalent of NANPA 555-01XX exists;
        // literals chosen for parser-valid + non-routable.
        "+4915100000000 is valid-format",
    );
    let clean = value["clean_text"].as_str().unwrap();

    assert!(
        Regex::new(r"^<[0-9a-f]{8}:Custom:phone_1> is valid-format$")
            .unwrap()
            .is_match(clean),
        "unexpected clean text: {clean}"
    );
    assert_eq!(value["stats"]["detections"], 1);
}

#[test]
fn s2_cli_bundled_core_extended_no_policy_tokenizes_national_de_and_us_phones() {
    let core_input = "Phone +1 555 0100 ZIP 94103";
    let core = clean_json_with_args(
        &["--rulepack-bundled", "core"],
        // Source: NANPA 555-LINE Number Reservation.
        // https://nationalnanpa.com/number_resource_info/555_numbers.html
        core_input,
    );
    let core_clean = core["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^Phone <[0-9a-f]{8}:Custom:phone_1> ZIP 94103$")
            .unwrap()
            .is_match(core_clean),
        "unexpected core clean text: {core_clean}"
    );
    assert_eq!(core["stats"]["detections"], 1);
    assert_eq!(
        restore_success_text(core["session_blob"].as_str().unwrap(), core_clean),
        core_input
    );

    let alias_out = clean_raw_with_args(
        &["--rulepack-bundled", "core-extended"],
        // Source: NANPA 555-LINE Number Reservation.
        // https://nationalnanpa.com/number_resource_info/555_numbers.html
        "Phone +1 555 0100",
    );
    assert!(alias_out.status.success());
    assert!(
        String::from_utf8_lossy(&alias_out.stderr).contains("deprecated since v0.8.0"),
        "stderr={}",
        String::from_utf8_lossy(&alias_out.stderr)
    );
    let alias_json: Value = serde_json::from_slice(&alias_out.stdout).expect("stdout is JSON");
    assert!(
        Regex::new(r"^Phone <[0-9a-f]{8}:Custom:phone_1>$")
            .unwrap()
            .is_match(alias_json["clean_text"].as_str().unwrap()),
        "unexpected alias clean text: {}",
        alias_json["clean_text"]
    );

    let de = clean_json_with_args(
        &["--rulepack-bundled", "core-extended"],
        // Source: BNetzA media-production numbers, mobile +49 171 39200xx.
        // https://www.bundesnetzagentur.de/DE/Fachthemen/Telekommunikation/Nummerierung/Rufnummern/Filmproduktion/start.html
        "Phone +49 171 3920000",
    );
    let de_clean = de["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^Phone <[0-9a-f]{8}:Custom:phone_1>$")
            .unwrap()
            .is_match(de_clean),
        "unexpected DE clean text: {de_clean}"
    );
    assert_eq!(de["stats"]["detections"], 1);

    let us = clean_json_with_args(
        &["--rulepack-bundled", "core-extended"],
        // Source: NANPA 555-LINE Number Reservation.
        // https://nationalnanpa.com/number_resource_info/555_numbers.html
        "Phone +1 555 0100",
    );
    let us_clean = us["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^Phone <[0-9a-f]{8}:Custom:phone_1>$")
            .unwrap()
            .is_match(us_clean),
        "unexpected US clean text: {us_clean}"
    );
    assert_eq!(us["stats"]["detections"], 1);
}

// S10-F2  drift gate for the `gaze clean` path: the auto-activate
// locale set must be DERIVED from the loaded rulepacks. An adopter path pack
// with a document-basis `locale_gated` es-ES recognizer under `global` defaults
// activates under `core-extended` (auto-activate) with no CLI/policy locale.
// A literal `[en-US, de-DE, de-AT, de-CH]` list in the CLI fails this test.
fn write_policy_with_es_locale_gated_path_rulepack() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let rulepack_path = dir.path().join("es-locale-gated.toml");
    fs::write(
        &rulepack_path,
        r#"
schema_version = "0.1.0"
rulepack_id = "es-locale-gated"
rulepack_version = "0.1.0"
default_locales = ["global"]

[[recognizers]]
id = "es.test_id"
class = "custom:es_test_id"
enabled = true
safety_tier = "locale_gated"
locales = ["es-ES"]

[recognizers.match]
kind = "regex"
pattern = '''ES-TEST-[0-9]{6}'''
"#,
    )
    .unwrap();
    let policy_path = dir.path().join("policy.toml");
    fs::write(
        &policy_path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = ["core-extended"]
paths = ["{}"]

[[rule]]
kind = "class"
class = "custom:es_test_id"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
            rulepack_path.display()
        ),
    )
    .unwrap();
    (dir, policy_path)
}

#[test]
fn s10f2_auto_activate_derives_locale_gated_locales_from_loaded_rulepacks() {
    let (_dir, policy) = write_policy_with_es_locale_gated_path_rulepack();
    let input = "id ES-TEST-123456";
    let value = clean_json_with_args(&[&format!("--policy={}", policy.display())], input);
    let clean = value["clean_text"].as_str().unwrap();

    assert!(
        Regex::new(r"^id <[0-9a-f]{8}:Custom:es_test_id_1>$")
            .unwrap()
            .is_match(clean),
        "es-ES locale-gated recognizer must auto-activate: {clean}"
    );
    assert_eq!(value["stats"]["detections"], 1);
    let chain = value["stats"]["locale_chain"]
        .as_array()
        .expect("locale_chain array");
    assert!(
        chain.iter().any(|locale| locale == "es-ES"),
        "auto-activate chain must carry es-ES: {chain:?}"
    );
    assert_eq!(
        restore_success_text(value["session_blob"].as_str().unwrap(), clean),
        input
    );
}

#[test]
fn s4_cli_bundled_core_extended_round_trips_broadened_de_area_code_phone() {
    let input = "Phone +49 40 0000 0000";
    let value = clean_json_with_args(&["--rulepack-bundled", "core-extended"], input);
    let clean = value["clean_text"].as_str().unwrap();

    assert!(
        Regex::new(r"^Phone <[0-9a-f]{8}:Custom:phone_1>$")
            .unwrap()
            .is_match(clean),
        "unexpected DE clean text: {clean}"
    );
    assert_eq!(value["stats"]["detections"], 1);
    assert_eq!(
        restore_success_text(value["session_blob"].as_str().unwrap(), clean),
        input
    );
}

#[test]
fn s2_core_extended_cli_locale_gating_and_plain_en_negative() {
    let (_dir, policy) =
        write_policy_with_core_extended_rulepacks(&["core", "core-extended"], "en-US");

    let us = clean_json_with_args(
        &[&format!("--policy={}", policy.display()), "--locale=en-US"],
        "ZIP 94103-1234",
    );
    let us_clean = us["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^ZIP <[0-9a-f]{8}:Custom:postal_code_1>$")
            .unwrap()
            .is_match(us_clean),
        "unexpected en-US clean text: {us_clean}"
    );

    let de = clean_json_with_args(
        &[&format!("--policy={}", policy.display()), "--locale=de-DE"],
        "Berlin 10115",
    );
    let de_clean = de["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^Berlin <[0-9a-f]{8}:Custom:postal_code_1>$")
            .unwrap()
            .is_match(de_clean),
        "unexpected de-DE clean text: {de_clean}"
    );

    let plain_en = clean_json_with_args(
        &[&format!("--policy={}", policy.display()), "--locale=en"],
        "ZIP 94103",
    );
    assert_eq!(plain_en["clean_text"], "ZIP 94103");
    assert_eq!(plain_en["stats"]["detections"], 0);

    let de_zip4 = clean_json_with_args(
        &[&format!("--policy={}", policy.display()), "--locale=de-DE"],
        "ZIP 94103-1234",
    );
    let de_zip4_clean = de_zip4["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^ZIP <[0-9a-f]{8}:Custom:postal_code_1>-1234$")
            .unwrap()
            .is_match(de_zip4_clean),
        "de-DE must not apply postal.us full ZIP+4 shape: {de_zip4_clean}"
    );
}

#[test]
fn s2_core_extended_national_phone_shipping_smoke() {
    let (_dir, policy) =
        write_policy_with_core_extended_rulepacks(&["core", "core-extended"], "en-US");

    let no_policy_us = clean_json_with_args(
        &["--rulepack-bundled=core-extended"],
        // Source: NANPA 555-LINE Number Reservation.
        // https://nationalnanpa.com/number_resource_info/555_numbers.html
        "Phone +1 555 0100",
    );
    let no_policy_us_clean = no_policy_us["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^Phone <[0-9a-f]{8}:Custom:phone_1>$")
            .unwrap()
            .is_match(no_policy_us_clean),
        "unexpected no-policy US national phone clean text: {no_policy_us_clean}"
    );
    let no_policy_order = clean_json_with_args(&["--rulepack-bundled=core-extended"], "Order_0815");
    assert_eq!(no_policy_order["clean_text"], "Order_0815");
    assert_eq!(no_policy_order["stats"]["detections"], 0);

    let us = clean_json_with_args(
        &[&format!("--policy={}", policy.display()), "--locale=en-US"],
        // Source: NANPA 555-LINE Number Reservation.
        // https://nationalnanpa.com/number_resource_info/555_numbers.html
        "Phone +1 555 0100",
    );
    let us_clean = us["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^Phone <[0-9a-f]{8}:Custom:phone_1>$")
            .unwrap()
            .is_match(us_clean),
        "unexpected US national phone clean text: {us_clean}"
    );
    assert_eq!(us["stats"]["detections"], 1);
    assert_eq!(
        restore_success_text(us["session_blob"].as_str().unwrap(), us_clean),
        "Phone +1 555 0100"
    );

    let de = clean_json_with_args(
        &[&format!("--policy={}", policy.display()), "--locale=de-DE"],
        // Source: BNetzA media-production numbers, mobile +49 171 39200xx.
        // https://www.bundesnetzagentur.de/DE/Fachthemen/Telekommunikation/Nummerierung/Rufnummern/Filmproduktion/start.html
        "Phone +49 171 3920000",
    );
    let de_clean = de["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^Phone <[0-9a-f]{8}:Custom:phone_1>$")
            .unwrap()
            .is_match(de_clean),
        "unexpected DE national phone clean text: {de_clean}"
    );
    assert_eq!(de["stats"]["detections"], 1);
    assert_eq!(
        restore_success_text(de["session_blob"].as_str().unwrap(), de_clean),
        "Phone +49 171 3920000"
    );

    let de_under_en = clean_json_with_args(
        &[&format!("--policy={}", policy.display()), "--locale=en-US"],
        // Source: BNetzA media-production numbers, mobile +49 171 39200xx.
        // https://www.bundesnetzagentur.de/DE/Fachthemen/Telekommunikation/Nummerierung/Rufnummern/Filmproduktion/start.html
        "Phone +49 171 3920000",
    );
    let de_under_en_clean = de_under_en["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^Phone <[0-9a-f]{8}:Custom:phone_1>$")
            .unwrap()
            .is_match(de_under_en_clean),
        "unexpected cued DE phone under English locale: {de_under_en_clean}"
    );
    assert_eq!(de_under_en["stats"]["detections"], 1);
    assert_eq!(
        restore_success_text(
            de_under_en["session_blob"].as_str().unwrap(),
            de_under_en_clean,
        ),
        "Phone +49 171 3920000"
    );
}

#[test]
fn s2_core_extended_tenant_like_numeric_ids_are_not_phone_tokens() {
    let (_dir, policy) =
        write_policy_with_core_extended_rulepacks(&["core", "core-extended"], "en-US");
    let input =
        "Subscriber_0001234567 Order_0815 0123-456789 0815 12345 SO-12345-67890 ORDR-9876543210";
    let value = clean_json_with_args(&[&format!("--policy={}", policy.display())], input);
    let clean = value["clean_text"].as_str().unwrap();

    assert!(!clean.contains("Custom:phone"), "{clean}");
    assert!(!clean.contains("Custom:iban"), "{clean}");
    assert!(!clean.contains("Custom:credit_card"), "{clean}");
    assert!(clean.contains("Subscriber_0001234567"), "{clean}");
    assert!(clean.contains("Order_0815"), "{clean}");
    assert!(clean.contains("0123-456789"), "{clean}");
}

#[test]
fn s2_core_extended_cli_validator_backed_iban_and_cards_emit_by_shape_and_cue() {
    let (_dir, policy) =
        write_policy_with_core_extended_rulepacks(&["core", "core-extended"], "en-US");

    for (input, class) in [
        ("Card 4111111111111111", "credit_card"),
        ("Card 5555555555554444", "credit_card"),
        ("Card 378282246310005", "credit_card"),
        ("IBAN GB82WEST12345698765432", "family:payment-card-or-iban"),
        ("IBAN DE89370400440532013000", "family:payment-card-or-iban"),
        (
            "IBAN FR1420041010050500013M02606",
            "family:payment-card-or-iban",
        ),
        ("IBAN BE68539007547034", "family:payment-card-or-iban"),
        ("IBAN NL91ABNA0417164300", "family:payment-card-or-iban"),
    ] {
        let value = clean_json_with_args(&[&format!("--policy={}", policy.display())], input);
        let clean = value["clean_text"].as_str().unwrap();
        assert!(
            Regex::new(&format!(r"^.+<[0-9a-f]{{8}}:Custom:{class}_1>$"))
                .unwrap()
                .is_match(clean),
            "unexpected clean text for {input}: {clean}"
        );
        assert_eq!(value["stats"]["detections"], 1, "{input}");
        assert_eq!(
            restore_success_text(value["session_blob"].as_str().unwrap(), clean),
            input
        );
    }

    // Checksum-failing values after a card or IBAN cue are still tokenized;
    // the same card digits without a cue keep the Luhn veto.
    for (label, number) in [
        ("Card ", "4111111111111112"),
        ("Card ", "5555555555554445"),
        ("Card ", "378282246310006"),
        ("IBAN ", "GB99WEST12345698765432"),
        ("IBAN ", "DE99370400440532013000"),
    ] {
        let input = format!("{label}{number}");
        let value = clean_json_with_args(&[&format!("--policy={}", policy.display())], &input);
        let clean = value["clean_text"].as_str().unwrap();
        assert!(
            clean.starts_with(label) && !clean.contains(number),
            "{input}: {clean}"
        );
        assert_eq!(value["stats"]["detections"], 1, "{input}");
        assert_eq!(
            restore_success_text(value["session_blob"].as_str().unwrap(), clean),
            input
        );
    }
    for input in [
        "Ref 4111111111111112",
        "Ref 5555555555554445",
        "Ref 378282246310006",
    ] {
        let value = clean_json_with_args(&[&format!("--policy={}", policy.display())], input);
        assert_eq!(value["clean_text"], input, "{input}");
        assert_eq!(value["stats"]["detections"], 0, "{input}");
    }

    for input in [
        "Subscriber_0001234567",
        "Order_0815",
        "0815 12345",
        "Customer_42",
    ] {
        let value = clean_json_with_args(&[&format!("--policy={}", policy.display())], input);
        let clean = value["clean_text"].as_str().unwrap();
        assert!(!clean.contains("Custom:iban"), "{input}: {clean}");
        assert!(!clean.contains("Custom:credit_card"), "{input}: {clean}");
    }
}

#[test]
fn s2_cli_core_format_entities_ignore_document_locale_and_round_trip() {
    for (locale, wrong_locale, input, class) in [
        ("fr-FR", "en-US", "NIR 190010100100058", "nir"),
        ("nl-NL", "en-US", "BSN 111222333", "bsn"),
        ("pt-BR", "en-US", "CPF 529.982.247-25", "cpf"),
        ("pt-BR", "en-US", "CNPJ 04.252.011/0001-10", "cnpj"),
        ("en-IN", "en-US", "Aadhaar 6741 8529 6303", "aadhaar"),
        ("en-GB", "fr-FR", "NHS number 943 476 5919", "nhs_number"),
        ("de-DE", "en-US", "Steuer-ID 48 954 371 207", "steuer_id"),
        ("en-US", "en-GB", "SSN 123-45-6789", "ssn"),
        ("en-GB", "en-US", "NINO AB123456C", "nino"),
        ("en-IN", "en-US", "PAN ABCPA1234F", "pan"),
    ] {
        let value = clean_json_with_args(
            &["--rulepack-bundled=core", &format!("--locale={locale}")],
            input,
        );
        let clean = value["clean_text"].as_str().unwrap();
        assert!(
            clean.ends_with(&format!(":Custom:{class}_1>")),
            "{locale} {input}: {clean}"
        );
        assert_eq!(value["stats"]["detections"], 1, "{input}");
        assert_eq!(
            restore_success_text(value["session_blob"].as_str().unwrap(), clean),
            input
        );

        let wrong_locale_value = clean_json_with_args(
            &[
                "--rulepack-bundled=core",
                &format!("--locale={wrong_locale}"),
            ],
            input,
        );
        let wrong_locale_clean = wrong_locale_value["clean_text"].as_str().unwrap();
        assert!(
            wrong_locale_clean.ends_with(&format!(":Custom:{class}_1>")),
            "{wrong_locale} {input}: {wrong_locale_clean}"
        );
        assert_eq!(wrong_locale_value["stats"]["detections"], 1, "{input}");
        assert_eq!(
            restore_success_text(
                wrong_locale_value["session_blob"].as_str().unwrap(),
                wrong_locale_clean
            ),
            input
        );
    }
}

#[test]
fn s2_cli_core_government_id_cluster_fires_under_every_locale_and_round_trips() {
    // The government-ID cluster under the #414 mixed model: `ssn.de_cue` is format-basis (like
    // `ssn.us`) and the three bilingual cue-anchored recognizers are document-basis `global`, so
    // every one of them must fire under `--locale=global`, both English regions and the German
    // region alike. Locale is not a suppression mechanism for any of them.
    for (input, class) in [
        ("Sozialversicherungsnummer 123-45-6789", "ssn"),
        ("Steuernummer 123 456 789", "tax_number"),
        ("Driver's license: D1234567", "driver_license"),
        ("National ID number: AB123456", "national_id"),
    ] {
        for locale in ["global", "en-US", "en-GB", "de-DE"] {
            let value = clean_json_with_args(
                &["--rulepack-bundled=core", &format!("--locale={locale}")],
                input,
            );
            let clean = value["clean_text"].as_str().unwrap();
            assert!(
                clean.ends_with(&format!(":Custom:{class}_1>")),
                "{locale} {input}: {clean}"
            );
            assert_eq!(value["stats"]["detections"], 1, "{locale} {input}");
            assert_eq!(
                restore_success_text(value["session_blob"].as_str().unwrap(), clean),
                input,
                "{locale} {input}"
            );
        }
    }
}

#[test]
fn s1_rulepack_path_override_loads_fixture_rulepack_and_round_trips() {
    let dir = tempdir().unwrap();
    let rulepack_path = dir.path().join("class-alpha.toml");
    fs::write(&rulepack_path, class_alpha_rulepack()).unwrap();
    let (_policy_dir, policy) = write_policy_for_class_alpha_rulepack();
    let input = "ticket class-alpha-123";

    let without_path = clean_json_with_args(&[&format!("--policy={}", policy.display())], input);
    assert_eq!(without_path["clean_text"], input);
    assert_eq!(without_path["stats"]["detections"], 0);

    let with_path = clean_json_with_args(
        &[
            &format!("--policy={}", policy.display()),
            &format!("--rulepack-path={}", rulepack_path.display()),
        ],
        input,
    );
    let clean = with_path["clean_text"].as_str().unwrap();
    assert!(clean.starts_with("ticket <"));
    assert!(clean.ends_with(":Custom:class_alpha_1>"));
    assert_eq!(with_path["stats"]["detections"], 1);
    assert_eq!(
        restore_success_text(with_path["session_blob"].as_str().unwrap(), clean),
        input
    );
}

#[test]
fn s1_ner_model_dir_and_locale_override_toml_and_detect_with_test_backend() {
    let model_dir_holder = tempdir().unwrap();
    let good_model_dir = model_dir_holder.path().join("__gaze_test_fixed_ner");
    fs::create_dir(&good_model_dir).unwrap();
    let missing_model_dir = model_dir_holder.path().join("missing-model");
    let (_policy_dir, policy) =
        write_policy_with_ner_model_dir(&missing_model_dir, "de-DE", "en-US", 0.3);
    let input = "Du antwortest als Support an Alice Example.";

    let out = clean_raw_with_args(&[&format!("--policy={}", policy.display())], input);
    assert_eq!(out.status.code(), Some(2));
    assert_policy_config_envelope(&out.stderr);

    let value = clean_json_with_args(
        &[
            &format!("--policy={}", policy.display()),
            &format!("--ner-model-dir={}", good_model_dir.display()),
            "--ner-locale=de",
        ],
        input,
    );
    let clean = value["clean_text"].as_str().unwrap();
    assert!(
        Regex::new(r"^Du antwortest als Support an <[0-9a-f]{8}:Name_\d+>\.$")
            .unwrap()
            .is_match(clean),
        "unexpected clean text: {clean}"
    );
    assert_eq!(value["stats"]["detections"], 1);
    assert_eq!(
        restore_success_text(value["session_blob"].as_str().unwrap(), clean),
        input
    );
}

#[test]
fn s1_three_surfaces_flags_are_exposed_and_bundled_ids_unchanged() {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args(["clean", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let help = String::from_utf8(out.stdout).unwrap();
    for flag in [
        "--session-scope",
        "--ner-model-dir",
        "--ner-locale",
        "--rulepack-bundled",
        "--rulepack-path",
        "--session-ttl",
        "--ner-threshold",
        "--locale",
    ] {
        assert!(help.contains(flag), "missing CLI flag in help: {flag}");
    }

    assert!(gaze_recognizers::embedded("core").is_some());
    assert!(gaze_recognizers::embedded("locale-de").is_some());
    assert!(gaze_recognizers::embedded("locale-en").is_some());
    assert!(gaze_recognizers::embedded("locale-br").is_some());
    assert!(gaze_recognizers::embedded("locale-fr").is_some());
    assert!(gaze_recognizers::embedded("locale-in").is_some());
    assert!(gaze_recognizers::embedded("locale-nl").is_some());
    assert!(gaze_recognizers::embedded("locale-uk").is_some());
    assert!(gaze_recognizers::embedded("class_alpha").is_none());
}

#[test]
fn context_json_standalone_dictionary_detects_without_policy_entry() {
    let dir = tempdir().unwrap();
    let context_path = dir.path().join("context.json");
    fs::write(
        &context_path,
        r#"{
          "dictionaries": {
            "songs": { "terms": ["context-song-123"], "case_sensitive": true }
          },
          "class_map": { "songs": "custom:song" },
          "fields": { "tenant": "demo" }
        }"#,
    )
    .unwrap();

    let v = clean_json_with_args(
        &[&format!("--context-json={}", context_path.display())],
        "track context-song-123",
    );
    let clean = v["clean_text"].as_str().unwrap();
    assert!(clean.starts_with("track <"));
    assert!(clean.ends_with(":Custom:song_1>"));
    assert_eq!(v["stats"]["detections"], 1);
    assert_eq!(v["stats"]["context_source"], "cli");
    assert_eq!(
        v["stats"]["dictionaries_loaded"],
        json!([{ "name": "songs", "term_count": 1, "source": "cli" }])
    );
}

#[test]
fn valid_iban_with_only_two_letters_still_cleans() {
    let dir = tempdir().unwrap();
    let context_path = dir.path().join("context.json");
    let iban = "DE36000000000000000000";
    fs::write(
        &context_path,
        format!(r#"{{"record":{{"iban":"{iban}"}}}}"#),
    )
    .unwrap();
    let output = Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .arg(format!("--context-json={}", context_path.display()))
        .write_stdin(format!("IBAN {iban}"))
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("caller_value_too_short"));
    assert!(!stderr.contains(iban));
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!response["clean_text"].as_str().unwrap().contains(iban));
}

#[test]
fn record_context_errors_and_unmatched_values_do_not_echo_context() {
    let dir = tempdir().unwrap();
    let context_path = dir.path().join("context.json");
    let marker = "private-marker-7391";
    fs::write(
        &context_path,
        format!(r#"{{"record":{{"name":"{marker}"}},"field_map":{{"/wrong":"Name"}}}}"#),
    )
    .unwrap();
    let output = Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .arg(format!("--context-json={}", context_path.display()))
        .write_stdin("unrelated text")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains(marker));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(marker));

    fs::write(
        &context_path,
        format!(r#"{{"record":{{"name":"{marker}"}},"field_map":{{"/name":"Name"}}}}"#),
    )
    .unwrap();
    let response = clean_json_with_args(
        &[&format!("--context-json={}", context_path.display())],
        "unrelated text",
    );
    assert!(!response.to_string().contains(marker));
}

#[test]
fn record_context_cli_round_trips_name_case_and_email_exact() {
    let dir = tempdir().unwrap();
    let context_path = dir.path().join("context.json");
    fs::write(
        &context_path,
        r#"{"record":{"name":"Alice Smith","email":"alice@example.invalid"},"field_map":{"/name":"Name","/email":"Email"},"record_match_kinds":{"name_multi":["case_folded"],"email":["exact"]}}"#,
    )
    .unwrap();
    let input = "ALICE SMITH sent alice@example.invalid";
    let response = clean_json_with_args(
        &[&format!("--context-json={}", context_path.display())],
        input,
    );
    let clean = response["clean_text"].as_str().unwrap();
    assert!(!clean.contains("ALICE SMITH"));
    assert!(!clean.contains("alice@example.invalid"));
    assert_eq!(
        restore_success_text(response["session_blob"].as_str().unwrap(), clean),
        input
    );
}

// Synthetic values only: a Luhn-valid test card, the mod-97-valid example IBAN,
// a private IPv4 and a reserved-domain email.
const POLICY_LESS_CORE_INPUT: &str = "Card 4111 1111 1111 1111 ok, IBAN AT61 1904 3002 3457 3201 \
     bitte, ip 10.1.2.3, mail jane.roe@example.com";
const POLICY_LESS_CORE_RAW: [&str; 4] = [
    "4111 1111 1111 1111",
    "AT61 1904 3002 3457 3201",
    "10.1.2.3",
    "jane.roe@example.com",
];
const POLICY_LESS_CORE_TOKENS: [&str; 4] = [
    ":Custom:credit_card_1>",
    ":Custom:iban_1>",
    ":Custom:ip_address_1>",
    ":Email_1>",
];

#[test]
fn custom_rulepack_path_keeps_core_for_cli_and_policy() {
    let dir = tempdir().unwrap();
    let rulepack_path = dir.path().join("class-alpha.toml");
    fs::write(&rulepack_path, class_alpha_rulepack()).unwrap();
    let policy_path = dir.path().join("policy.toml");
    fs::write(
        &policy_path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
paths = ["{}"]

[[rule]]
kind = "default"
action = "tokenize"
"#,
            rulepack_path.display()
        ),
    )
    .unwrap();

    let input = format!("{POLICY_LESS_CORE_INPUT}, ticket class-alpha-123");
    let runs = [
        clean_json_with_args(
            &[&format!("--rulepack-path={}", rulepack_path.display())],
            &input,
        ),
        clean_json_with_args(&[&format!("--policy={}", policy_path.display())], &input),
    ];
    for run in runs {
        let clean = run["clean_text"].as_str().unwrap();
        for raw in POLICY_LESS_CORE_RAW {
            assert!(!clean.contains(raw), "core span leaked");
        }
        assert!(!clean.contains("class-alpha-123"), "custom span leaked");
        for token in POLICY_LESS_CORE_TOKENS {
            assert!(clean.contains(token), "core token missing");
        }
        assert!(clean.contains(":Custom:class_alpha_1>"));
        assert_eq!(run["stats"]["detections"], 5);
    }
}

#[test]
fn explicit_custom_only_rulepack_selection_is_symmetric() {
    let dir = tempdir().unwrap();
    let rulepack_path = dir.path().join("class-alpha.toml");
    fs::write(&rulepack_path, class_alpha_rulepack()).unwrap();
    let policy_path = dir.path().join("policy.toml");
    fs::write(
        &policy_path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = []
paths = ["{}"]

[[rule]]
kind = "default"
action = "tokenize"
"#,
            rulepack_path.display()
        ),
    )
    .unwrap();

    let input = format!("{POLICY_LESS_CORE_INPUT}, ticket class-alpha-123");
    let runs = [
        clean_raw_with_args(
            &[
                "--rulepack-bundled=none",
                &format!("--rulepack-path={}", rulepack_path.display()),
            ],
            &input,
        ),
        clean_raw_with_args(&[&format!("--policy={}", policy_path.display())], &input),
    ];
    for run in runs {
        assert!(run.status.success(), "custom-only run failed");
        let clean: Value = serde_json::from_slice(&run.stdout).unwrap();
        let clean_text = clean["clean_text"].as_str().unwrap();
        for raw in POLICY_LESS_CORE_RAW {
            assert!(clean_text.contains(raw), "core unexpectedly loaded");
        }
        assert!(
            !clean_text.contains("class-alpha-123"),
            "custom span leaked"
        );
        assert_eq!(clean["stats"]["detections"], 1);
        assert!(String::from_utf8_lossy(&run.stderr).contains("core rulepack floor is off"));
    }
}

#[test]
fn non_core_bundled_selection_emits_core_floor_notice() {
    let dir = tempdir().unwrap();
    let policy_path = dir.path().join("policy.toml");
    fs::write(
        &policy_path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = ["secrets"]

[[rule]]
kind = "default"
action = "tokenize"
"#,
    )
    .unwrap();

    let runs = [
        clean_raw_with_args(&["--rulepack-bundled=secrets"], POLICY_LESS_CORE_INPUT),
        clean_raw_with_args(
            &[&format!("--policy={}", policy_path.display())],
            POLICY_LESS_CORE_INPUT,
        ),
    ];
    for run in runs {
        assert!(run.status.success(), "non-core run failed");
        assert_eq!(run.stderr, b"notice: core rulepack floor is off\n");
        let clean: Value = serde_json::from_slice(&run.stdout).unwrap();
        let clean_text = clean["clean_text"].as_str().unwrap();
        for raw in POLICY_LESS_CORE_RAW {
            assert!(clean_text.contains(raw), "core unexpectedly loaded");
        }
    }
}

#[test]
fn core_and_core_extended_suppress_core_floor_notice() {
    for args in [
        Vec::<&str>::new(),
        vec!["--rulepack-bundled=core"],
        vec!["--rulepack-bundled=core-extended"],
        vec!["--rulepack-bundled=core,secrets"],
    ] {
        let run = clean_raw_with_args(&args, POLICY_LESS_CORE_INPUT);
        assert!(run.status.success(), "core run failed");
        assert!(!String::from_utf8_lossy(&run.stderr).contains("core rulepack floor is off"));
    }
}

#[test]
fn policy_without_rulepack_table_keeps_core() {
    let dir = tempdir().unwrap();
    let policy_path = dir.path().join("policy.toml");
    fs::write(
        &policy_path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[[rule]]
kind = "default"
action = "tokenize"
"#,
    )
    .unwrap();

    let run = clean_json_with_args(
        &[&format!("--policy={}", policy_path.display())],
        POLICY_LESS_CORE_INPUT,
    );
    let clean = run["clean_text"].as_str().unwrap();
    for raw in POLICY_LESS_CORE_RAW {
        assert!(!clean.contains(raw), "core span leaked");
    }
    assert_eq!(run["stats"]["detections"], 4);
}

/// `gaze clean` with neither `--policy` nor `--rulepack-bundled`
/// used to run an email-only stub, so cards, IBANs and IPs shipped raw while
/// the run looked healthy. The policy-less default is the bundled `core` pack.
#[test]
fn policy_less_clean_loads_the_core_rulepack() {
    let v = clean_json_with_args(&[], POLICY_LESS_CORE_INPUT);
    let clean = v["clean_text"].as_str().unwrap();

    for raw in POLICY_LESS_CORE_RAW {
        assert!(!clean.contains(raw), "raw {raw:?} leaked: {clean}");
    }
    for token in POLICY_LESS_CORE_TOKENS {
        assert!(clean.contains(token), "missing {token}: {clean}");
    }
    assert_eq!(v["stats"]["detections"], 4);
    assert_eq!(v["stats"]["locale_chain"], json!(["global"]));
}

/// The policy-less default and an explicit `--rulepack-bundled core` are one
/// detection surface: same classes, same count, same locale chain.
#[test]
fn policy_less_clean_matches_explicit_core_bundle() {
    let token_classes = |clean: &str| -> Vec<String> {
        let re = Regex::new(r"<[0-9a-f]+:([^>]+)>").unwrap();
        re.captures_iter(clean).map(|c| c[1].to_string()).collect()
    };
    let default = clean_json_with_args(&[], POLICY_LESS_CORE_INPUT);
    let explicit = clean_json_with_args(&["--rulepack-bundled=core"], POLICY_LESS_CORE_INPUT);

    assert_eq!(
        token_classes(default["clean_text"].as_str().unwrap()),
        token_classes(explicit["clean_text"].as_str().unwrap())
    );
    assert_eq!(default["stats"], explicit["stats"]);
}

/// A policy-less run with `--context-json` keeps the core floor and still
/// tokenizes context dictionary terms, mapped or not.
#[test]
fn policy_less_context_json_keeps_core_and_tokenizes_context_terms() {
    let dir = tempdir().unwrap();
    let context_path = dir.path().join("context.json");
    fs::write(
        &context_path,
        r#"{
          "dictionaries": {
            "songs": { "terms": ["context-song-123"], "case_sensitive": true },
            "venues": { "terms": ["context-venue-456"], "case_sensitive": true }
          },
          "class_map": { "songs": "custom:song" },
          "fields": {}
        }"#,
    )
    .unwrap();

    let v = clean_json_with_args(
        &[&format!("--context-json={}", context_path.display())],
        "track context-song-123 at context-venue-456, IBAN AT61 1904 3002 3457 3201",
    );
    let clean = v["clean_text"].as_str().unwrap();

    for raw in [
        "context-song-123",
        "context-venue-456",
        "AT61 1904 3002 3457 3201",
    ] {
        assert!(!clean.contains(raw), "raw {raw:?} leaked: {clean}");
    }
    assert!(clean.contains(":Custom:song_1>"), "{clean}");
    assert!(clean.contains(":Custom:venues_1>"), "{clean}");
    assert!(clean.contains(":Custom:iban_1>"), "{clean}");
    assert_eq!(v["stats"]["detections"], 3);
}

#[test]
fn rulepack_rejects_unknown_validator_kind() {
    let rulepack = de_email_rulepack("\"global\"").replace(
        "[recognizers.token]",
        "[recognizers.validator]\nkind = \"iban_modxx\"\n\n[recognizers.token]",
    );
    let (_dir, path) = write_policy_with_rulepack(&rulepack, None);
    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "kennung kundennummer-123",
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        parse_stderr_variant(&out.stderr),
        json!({
            "error": "PolicyConfig",
            "exit": 2,
            "detail": "invalid recognizer configuration"
        })
    );
}

#[test]
fn rulepack_rejects_unknown_normalizer_kind() {
    let rulepack = de_email_rulepack("\"global\"").replace(
        "[recognizers.token]",
        "[recognizers.validator]\nkind = \"email_rfc\"\n\n[recognizers.normalizer]\nkind = \"iban_canonicalx\"\n\n[recognizers.token]",
    );
    let (_dir, path) = write_policy_with_rulepack(&rulepack, None);
    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "kennung kundennummer-123",
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        parse_stderr_variant(&out.stderr),
        json!({
            "error": "PolicyConfig",
            "exit": 2,
            "detail": "invalid recognizer configuration"
        })
    );
}

#[test]
fn rulepack_rejects_typo_validator_kind() {
    let rulepack = de_email_rulepack("\"global\"").replace(
        "[recognizers.token]",
        "[recognizers.validator]\nkind = \"email_rfx\"\n\n[recognizers.token]",
    );
    let (_dir, path) = write_policy_with_rulepack(&rulepack, None);
    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "kennung kundennummer-123",
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        parse_stderr_variant(&out.stderr),
        json!({
            "error": "PolicyConfig",
            "exit": 2,
            "detail": "invalid recognizer configuration"
        })
    );
}

#[test]
fn rulepack_accepts_email_rfc_validator_kind() {
    let rulepack = de_email_rulepack("\"global\"").replace(
        "pattern = 'kundennummer-[0-9]+'",
        "pattern = '(?i)\\b[a-z0-9._%+\\-]+@example\\.invalid\\b'\n\n[recognizers.validator]\nkind = \"email_rfc\"\n\n[recognizers.normalizer]\nkind = \"email_canonical\"",
    );
    let (_dir, path) = write_policy_with_rulepack(&rulepack, None);
    let v = clean_json_with_args(
        &[&format!("--policy={}", path.display())],
        "Email Alice@Example.invalid",
    );
    let clean = v["clean_text"].as_str().unwrap();

    assert!(clean.starts_with("Email <"));
    assert!(clean.ends_with(":Email_1>"));
    assert_eq!(v["stats"]["detections"], 1);
}

#[test]
fn rulepack_accepts_luhn_validator_kind() {
    let rulepack = r#"
schema_version = "0.1.0"
rulepack_id = "test-luhn"
rulepack_version = "0.4.0"
default_locales = ["global"]

[[recognizers]]
id = "card.test"
class = "custom:credit_card_or_iban"
enabled = true
locales = ["global"]

[recognizers.match]
kind = "regex"
pattern = '\b\d{16}\b'

[recognizers.validator]
kind = "luhn"

[recognizers.scoring]
base = 0.90
priority = 77

[recognizers.token]
"#;
    let (_dir, path) =
        write_policy_with_rulepack_and_class(rulepack, None, "custom:credit_card_or_iban");
    let v = clean_json_with_args(
        &[&format!("--policy={}", path.display())],
        "Card 4111111111111111",
    );
    let clean = v["clean_text"].as_str().unwrap();

    assert!(clean.starts_with("Card <"));
    assert!(clean.ends_with(":Custom:credit_card_or_iban_1>"));
    assert_eq!(v["stats"]["detections"], 1);
}

#[test]
fn rulepack_accepts_iban_mod97_validator_and_iban_canonical_normalizer() {
    let rulepack = r#"
schema_version = "0.1.0"
rulepack_id = "test-iban"
rulepack_version = "0.4.0"
default_locales = ["global"]

[[recognizers]]
id = "iban.test"
class = "custom:credit_card_or_iban"
enabled = true
locales = ["global"]

[recognizers.match]
kind = "regex"
pattern = '\b[A-Z]{2}\d{2}[A-Z0-9]{11,30}\b'

[recognizers.validator]
kind = "iban_mod97"

[recognizers.normalizer]
kind = "iban_canonical"

[recognizers.scoring]
base = 0.90
priority = 77

[recognizers.token]
"#;
    let (_dir, path) =
        write_policy_with_rulepack_and_class(rulepack, None, "custom:credit_card_or_iban");
    let v = clean_json_with_args(
        &[&format!("--policy={}", path.display())],
        "IBAN GB82WEST12345698765432",
    );
    let clean = v["clean_text"].as_str().unwrap();

    assert!(clean.starts_with("IBAN <"));
    assert!(clean.ends_with(":Custom:credit_card_or_iban_1>"));
    assert_eq!(v["stats"]["detections"], 1);
}

#[test]
fn rulepack_context_exclusions_are_applied_at_detection_time() {
    let rulepack = r#"
schema_version = "0.1.0"
rulepack_id = "test-exclusions"
rulepack_version = "0.4.0"
default_locales = ["global"]

[[recognizers]]
id = "email.exclusions"
class = "Email"
enabled = true
locales = ["global"]

[recognizers.match]
kind = "regex"
pattern = '(?i)\b[a-z0-9._%+\-]+@example\.invalid\b'

[recognizers.context]
exclusions = ["example.invalid"]

[recognizers.scoring]
base = 0.88
priority = 10

[recognizers.token]
"#;
    let (_dir, path) = write_policy_with_rulepack(rulepack, None);
    let v = clean_json_with_args(
        &[&format!("--policy={}", path.display())],
        "Email alice@example.invalid",
    );

    assert_eq!(v["clean_text"], "Email alice@example.invalid");
    assert_eq!(v["stats"]["detections"], 0);
}

#[test]
fn rulepack_only_policy_round_trips_without_custom_recognizers() {
    let (_dir, path) = write_policy_with_rulepack(&de_email_rulepack("\"global\""), None);
    let v = clean_json_with_args(
        &[&format!("--policy={}", path.display())],
        "kennung kundennummer-123",
    );
    let clean = v["clean_text"].as_str().unwrap();
    let blob = v["session_blob"].as_str().unwrap();

    assert!(clean.starts_with("kennung <"));
    assert!(clean.ends_with(":Email_1>"));

    let (code, stdout, stderr) = restore_json(blob, clean);
    assert_eq!(code, Some(0), "stderr={}", String::from_utf8_lossy(&stderr));
    let restored: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(restored["text"], "kennung kundennummer-123");
}

#[test]
fn duplicate_rulepack_recognizer_ids_fail_closed() {
    let dir = tempdir().unwrap();
    let first = dir.path().join("first.toml");
    let second = dir.path().join("second.toml");
    fs::write(&first, de_email_rulepack("\"global\"")).unwrap();
    fs::write(
        &second,
        de_email_rulepack("\"global\"")
            .replace("rulepack_id = \"test-de\"", "rulepack_id = \"test-de-2\""),
    )
    .unwrap();
    let policy = dir.path().join("policy.toml");
    fs::write(
        &policy,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = []
paths = ["{}", "{}"]

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
            first.display(),
            second.display()
        ),
    )
    .unwrap();

    let out = clean_raw_with_args(
        &[&format!("--policy={}", policy.display())],
        "kennung kundennummer-123",
    );

    assert_eq!(out.status.code(), Some(2));
    assert_policy_config_envelope(&out.stderr);
}

#[test]
fn legacy_detector_policy_surface_fails_loudly() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[[detector]]
kind = "regex"
name = "emails"
pattern = ".+"
class = "email"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();

    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "Email alice@example.invalid",
    );

    assert_eq!(out.status.code(), Some(2));
    assert_policy_config_envelope(&out.stderr);
}

// -----------------------------------------------------------------------
// 5. Adjacency corruption regression
// -----------------------------------------------------------------------

#[test]
fn t05_adjacency_corruption_name_inside_larger_word() {
    // Stub pipeline lacks a Name detector; build the session via the
    // library so we can prove Pass 1 only restores exact wrapped tokens and
    // leaves `Name_1` inside `hostName_1s-record` alone.
    let blob = build_blob_with(|s| {
        s.tokenize(&PiiClass::Name, "Alice Smith").unwrap();
    });

    let reply = "User-Name_1s-record is internal.";
    let (code, stdout, stderr) = restore_json(&blob, reply);
    assert_eq!(
        code,
        Some(0),
        "expected success, stderr={}",
        String::from_utf8_lossy(&stderr)
    );
    let resp: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(
        resp["text"].as_str().unwrap(),
        reply,
        "Pass 1 must not eat Name_1 substring"
    );
}

// -----------------------------------------------------------------------
// 6. Tamper
// -----------------------------------------------------------------------

#[test]
fn t06_tamper_flipped_byte_in_payload_rejected() {
    let (_, blob, _) = clean_ok("Email: alice@example.invalid");
    let mut raw = BASE64.decode(blob.as_bytes()).unwrap();
    // Flip a byte inside the JSON payload region (skip header: 1+32+64=97).
    let flip_idx = raw.len() - 5;
    raw[flip_idx] ^= 0x01;
    let tampered = BASE64.encode(&raw);

    let (code, _, stderr) = restore_json(&tampered, "Hello <Email_1>.");
    assert_eq!(code, Some(3));
    assert_eq!(
        parse_stderr_variant(&stderr),
        json!({ "error": "InvalidSignature", "exit": 3 })
    );
}

// -----------------------------------------------------------------------
// 7. Version-byte rejection
// -----------------------------------------------------------------------

#[test]
fn t07_version_byte_rejection() {
    let (_, blob, _) = clean_ok("Email: alice@example.invalid");
    let mut raw = BASE64.decode(blob.as_bytes()).unwrap();
    raw[0] = 99;
    let bad_version = BASE64.encode(&raw);

    let (code, _, stderr) = restore_json(&bad_version, "anything");
    assert_eq!(code, Some(3));
    assert_eq!(
        parse_stderr_variant(&stderr),
        json!({ "error": "InvalidBlobVersion", "exit": 3 })
    );
}

// -----------------------------------------------------------------------
// 7b. BlobExpired after persistent TTL elapses
// -----------------------------------------------------------------------

#[test]
fn t07b_restore_rejects_expired_blob() {
    let (_, blob, _) = clean_ok_with_args(&["--session-ttl=1"], "Email: alice@example.invalid");
    sleep(Duration::from_secs(2));

    let (code, _, stderr) = restore_json(&blob, "Hello <Email_1>.");
    assert_eq!(code, Some(3));
    assert_eq!(
        parse_stderr_variant(&stderr),
        json!({ "error": "BlobExpired", "exit": 3 })
    );
}

// -----------------------------------------------------------------------
// 8. Format rejection
// -----------------------------------------------------------------------

#[test]
fn t08_format_xml_rejected() {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args(["clean", "--format=xml"])
        .write_stdin(b"anything".to_vec())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_policy_config_detail_contains(&out.stderr, "--format");
}

// -----------------------------------------------------------------------
// 9. Argv error sanitization
// -----------------------------------------------------------------------

#[test]
fn t09_bad_flag_emits_sanitized_json_not_clap_usage() {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .arg("--bad-flag")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let value = parse_stderr_variant(&out.stderr);
    assert_eq!(value["error"], "PolicyConfig");
    assert_eq!(value["exit"], 2);
    assert!(
        value.get("detail").is_none(),
        "clap parse fallback must stay bare (no detail leak): {value}"
    );
    // No clap usage banner, no "Usage:" string.
    let stderr_str = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr_str.contains("Usage"),
        "clap usage leaked: {stderr_str}"
    );
    assert!(
        !stderr_str.contains("--help"),
        "clap help leaked: {stderr_str}"
    );
}

// Adopter-pain coverage (dogfooding F#5): the operator must see *why* a
// `PolicyConfig` was returned. These tests pin the specific detail wording
// for the highest-traffic misconfiguration paths so a downstream agent or
// support engineer can act without spelunking the loader.

#[test]
fn t09a_bundled_rulepack_unknown_name_surfaces_detail() {
    let out = clean_raw_with_args(&["--rulepack-bundled=does-not-exist"], "anything");
    assert_eq!(out.status.code(), Some(2));
    assert_policy_config_detail_contains(&out.stderr, "unknown bundled rulepack");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("does-not-exist"));
}

#[test]
fn t09b_cli_locale_invalid_surfaces_detail() {
    // BCP47-parseable tags (e.g. "ZZ-bogus") fall through to LocaleTag::Other;
    // use a value that fails the BCP47 grammar so LocaleTag::parse errors.
    let out = clean_raw_with_args(&["--locale=not a locale"], "anything");
    assert_eq!(out.status.code(), Some(2));
    assert_policy_config_detail_contains(&out.stderr, "invalid --locale");
    assert_policy_config_detail_contains(&out.stderr, "not a locale");
}

// -----------------------------------------------------------------------
// 10. Panic sanitization
// -----------------------------------------------------------------------

#[test]
fn t10_panic_hook_sanitizes_stderr_even_with_backtrace() {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .env("GAZE_TEST_PANIC", "1")
        .env("RUST_BACKTRACE", "1")
        .write_stdin(b"unused".to_vec())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "panicking bin should exit 3");
    // Exactly one line, no backtrace.
    let stderr_str = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr_str.trim(),
        r#"{"error":"Pipeline","exit":3}"#,
        "panic hook did not sanitize: {stderr_str}"
    );
    assert!(!stderr_str.contains("stack backtrace"), "backtrace leaked");
    assert!(!stderr_str.contains("panicked at"), "panic message leaked");
}

// -----------------------------------------------------------------------
// 11. Empty-stdin on `clean`
// -----------------------------------------------------------------------

#[test]
fn t11_empty_stdin_on_clean_emits_empty_input() {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .write_stdin(Vec::<u8>::new())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        parse_stderr_variant(&out.stderr),
        json!({ "error": "EmptyInput", "exit": 1 })
    );
}

// -----------------------------------------------------------------------
// 12. Non-UTF-8 stdin on `clean`
// -----------------------------------------------------------------------

#[test]
fn t12_non_utf8_stdin_on_clean_emits_invalid_encoding() {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .write_stdin(vec![0xFF, 0xFE, 0xFD, 0xFC])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        parse_stderr_variant(&out.stderr),
        json!({ "error": "InvalidEncoding", "exit": 1 })
    );
}

// -----------------------------------------------------------------------
// 13. Oversized stdin
// -----------------------------------------------------------------------

#[test]
fn t13_oversized_stdin_emits_input_too_large() {
    let payload = vec![b'A'; 2048];
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args(["clean", "--max-bytes=1024"])
        .write_stdin(payload)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        parse_stderr_variant(&out.stderr),
        json!({ "error": "InputTooLarge", "exit": 1 })
    );
}

// -----------------------------------------------------------------------
// 14. Silence on success
// -----------------------------------------------------------------------

#[test]
fn t14_silence_on_success_across_subcommands() {
    // `clean` success.
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .write_stdin(b"no PII at all".to_vec())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "clean stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Re-use the emitted blob for `restore`.
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let blob = v["session_blob"].as_str().unwrap().to_string();

    let (code, _, stderr) = restore_json(&blob, "plain text reply");
    assert_eq!(code, Some(0));
    assert!(
        stderr.is_empty(),
        "restore stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
}

// -----------------------------------------------------------------------
// 15. Stats semantics — Preserve is NOT counted
// -----------------------------------------------------------------------

#[test]
fn t15_stats_detections_excludes_preserve() {
    // A tokenized email increments the counter; empty input below rules out a constant.
    let (_, _, detections) = clean_ok("Reach Alice via alice@example.invalid tomorrow.");
    assert_eq!(
        detections, 1,
        "one tokenized email must yield stats.detections == 1"
    );

    // No-detection input yields zero (proves counter is not a fixed value).
    let (_, _, zero) = clean_ok("Nothing detectable in this text.");
    assert_eq!(zero, 0);
}

/// Tokenized email counts; an explicitly preserved Organization does not.
#[test]
fn t15b_stats_detections_excludes_preserve_verbatim_spec() {
    let dir = tempdir().unwrap();
    let policy = dir.path().join("policy.toml");
    fs::write(
        &policy,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = []

[[policy.custom_recognizers]]
kind = "regex"
name = "email"
pattern = 'alice@example[.]invalid'
class = "email"

[[policy.custom_recognizers]]
kind = "regex"
name = "organization"
pattern = 'Acme Corp[.]'
class = "organization"

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "class"
class = "organization"
action = "preserve"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();
    let input = "Alice at alice@example.invalid works at Acme Corp.";
    let (clean, _, detections) = clean_ok_with_args(&["--policy", policy.to_str().unwrap()], input);
    assert!(!clean.contains("alice@example.invalid"));
    assert!(clean.contains("Acme Corp."));

    assert_eq!(
        detections, 1,
        "tokenized email counts; preserved Organization does not"
    );
}

#[test]
fn t16_clean_with_policy_tokenizes_email() {
    let (_dir, policy_path) = write_minimal_policy();
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args(["clean", &format!("--policy={}", policy_path.display())])
        .write_stdin(b"Email alice@example.invalid now".to_vec())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    let clean_text = value["clean_text"].as_str().unwrap();
    assert!(clean_text.starts_with("Email <"));
    assert!(clean_text.ends_with(":Email_1> now"));
}

#[test]
fn policy_session_ttl_is_honored() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 3600

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = 'alice@example[.]com'
class = "email"

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();

    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args(["clean", &format!("--policy={}", path.display())])
        .write_stdin(b"Email alice@example.invalid now".to_vec())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    let blob = value["session_blob"].as_str().unwrap();
    assert_eq!(session_blob_ttl_secs(blob), 3600);
}

#[test]
fn cli_session_ttl_overrides_policy() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 3600

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = 'alice@example[.]com'
class = "email"

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();

    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args([
            "clean",
            &format!("--policy={}", path.display()),
            "--session-ttl=1800",
        ])
        .write_stdin(b"Email alice@example.invalid now".to_vec())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    let blob = value["session_blob"].as_str().unwrap();
    assert_eq!(session_blob_ttl_secs(blob), 1800);
}

#[test]
fn broken_ner_model_dir_exits_policy_config() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    let missing_model = dir.path().join("missing-model");
    fs::write(
        &path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 3600

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = 'alice@example[.]com'
class = "email"

[ner]
model_dir = "{}"

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
            missing_model.display()
        ),
    )
    .unwrap();

    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args(["clean", &format!("--policy={}", path.display())])
        .write_stdin(b"Email alice@example.invalid now".to_vec())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_policy_config_envelope(&out.stderr);
}

#[test]
fn column_rule_policy_exits_policy_config_in_cli_mode() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 3600

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = 'alice@example[.]com'
class = "email"

[[rule]]
kind = "column"
column = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();

    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args(["clean", &format!("--policy={}", path.display())])
        .write_stdin(b"Email alice@example.invalid now".to_vec())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("column rules not supported in CLI mode"),
        "stderr did not mention column rejection: {stderr}"
    );
    let value = parse_stderr_variant(&out.stderr);
    assert_eq!(value["error"], "PolicyConfig");
    assert_eq!(value["exit"], 2);
}

#[test]
fn t19_restore_custom_token_round_trip_ok() {
    let (blob, tokens) = build_blob_and_tokens(|s| {
        vec![s
            .tokenize(
                &PiiClass::custom("class_alpha").expect("valid custom class"),
                "42",
            )
            .unwrap()]
    });
    let text = format!("Order {} is shipped.", tokens[0]);

    let (code, stdout, stderr) = restore_json(&blob, &text);
    assert_eq!(code, Some(0), "stderr={}", String::from_utf8_lossy(&stderr));
    let resp: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(resp["text"].as_str().unwrap(), "Order 42 is shipped.");
}

#[test]
fn t20_restore_custom_hallucination_exits_3() {
    let (blob, tokens) = build_blob_and_tokens(|s| {
        vec![s
            .tokenize(
                &PiiClass::custom("class_alpha").expect("valid custom class"),
                "42",
            )
            .unwrap()]
    });

    let text = format!(
        "Order {} and <deadbeef:Custom:fake_id_99> are shipped.",
        tokens[0]
    );
    let (code, stdout, stderr) = restore_json(&blob, &text);
    assert_eq!(
        code,
        Some(3),
        "expected exit 3, stdout={} stderr={}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(
        parse_stderr_variant(&stderr),
        json!({ "error": "UnknownToken", "exit": 3, "token": "<deadbeef:Custom:fake_id_99>" })
    );
}

#[test]
fn t21_restore_wrapped_token_in_prose() {
    let (blob, tokens) = build_blob_and_tokens(|s| {
        vec![
            s.tokenize(&PiiClass::Email, "alice@example.invalid")
                .unwrap(),
            s.tokenize(&PiiClass::Email, "bob@example.invalid").unwrap(),
        ]
    });
    let text = format!("See {}. Reply {}", tokens[0], tokens[1]);

    let (code, stdout, stderr) = restore_json(&blob, &text);
    assert_eq!(code, Some(0), "stderr={}", String::from_utf8_lossy(&stderr));
    let resp: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(
        resp["text"].as_str().unwrap(),
        "See alice@example.invalid. Reply bob@example.invalid"
    );
}

#[test]
fn t17_missing_policy_path_emits_policy_open() {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args(["clean", "--policy=/definitely/missing/policy.toml"])
        .write_stdin(b"Email alice@example.invalid now".to_vec())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    assert_eq!(
        parse_stderr_variant(&out.stderr),
        json!({ "error": "PolicyOpen", "exit": 4 })
    );
}

#[cfg(unix)]
#[test]
fn t17b_unreadable_policy_names_the_file_and_the_permission_fix() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let path = dir.path().join("gaze.toml");
    fs::write(
        &path,
        "[[rule]]\nkind = \"default\"\naction = \"tokenize\"\n",
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    // Root (euid 0) still reads a mode-000 file, so this case cannot be exercised there.
    if fs::read(&path).is_ok() {
        return;
    }

    let out = Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .arg(format!("--policy={}", path.display()))
        .write_stdin(b"Email alice@example.invalid now".to_vec())
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(4));
    assert!(
        out.stdout.is_empty(),
        "an unreadable policy must fail closed"
    );
    let value = parse_stderr_variant(&out.stderr);
    assert_eq!(value["error"], "PolicyOpen", "stderr={value}");
    assert_eq!(value["exit"], 4, "stderr={value}");
    let detail = value["detail"].as_str().expect("detail names the fix");
    assert!(detail.contains(&path.display().to_string()), "{detail}");
    assert!(detail.contains("owner-only (mode 0600)"), "{detail}");
    assert!(
        detail.contains(&format!("chmod 0640 '{}'", path.display())),
        "{detail}"
    );
    assert!(!detail.contains("alice@example.invalid"), "{detail}");
}

#[cfg(unix)]
#[test]
fn t17c_unreadable_rulepack_path_emits_policy_open_with_the_fix() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let rulepack = dir.path().join("tenant-rulepack.toml");
    fs::write(&rulepack, "schema_version = \"0.1.0\"\n").unwrap();
    fs::set_permissions(&rulepack, fs::Permissions::from_mode(0o000)).unwrap();
    // Root (euid 0) still reads a mode-000 file, so this case cannot be exercised there.
    if fs::read(&rulepack).is_ok() {
        return;
    }
    let path = dir.path().join("gaze.toml");
    fs::write(
        &path,
        format!(
            "[session]\nscope = \"ephemeral\"\n\n[policy.rulepacks]\nbundled = [\"core\"]\npaths = [\"{}\"]\n\n[[rule]]\nkind = \"default\"\naction = \"tokenize\"\n",
            rulepack.display()
        ),
    )
    .unwrap();

    let out = Command::cargo_bin("gaze")
        .unwrap()
        .arg("clean")
        .arg(format!("--policy={}", path.display()))
        .write_stdin(b"Email alice@example.invalid now".to_vec())
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(4));
    assert!(
        out.stdout.is_empty(),
        "an unreadable rulepack must fail closed"
    );
    let value = parse_stderr_variant(&out.stderr);
    assert_eq!(value["error"], "PolicyOpen", "stderr={value}");
    assert_eq!(value["exit"], 4, "stderr={value}");
    let detail = value["detail"].as_str().expect("detail names the fix");
    assert!(
        detail.contains(&format!("chmod 0640 '{}'", rulepack.display())),
        "{detail}"
    );
}

#[test]
fn t18_malformed_policy_emits_policy_config() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400
bogus = true

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = ".+"
class = "email"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();

    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args(["clean", &format!("--policy={}", path.display())])
        .write_stdin(b"Email alice@example.invalid now".to_vec())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_policy_config_detail_contains(&out.stderr, "policy TOML parse error at line");
}

// Dogfooding F#6: policy.toml schema_version mismatch must fail closed with a
// typed envelope so adopters upgrading the gaze binary across a contract break
// see the version mismatch directly rather than a generic PolicyConfig that
// shadows the real cause.
#[test]
fn t19_policy_schema_version_unsupported_emits_typed_envelope() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
schema_version = "9.9.0"
[session]
scope = "persistent"
ttl_secs = 86400

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = ".+"
class = "email"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();

    let out = Command::cargo_bin("gaze")
        .unwrap()
        .args(["clean", &format!("--policy={}", path.display())])
        .write_stdin(b"anything".to_vec())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let value = parse_stderr_variant(&out.stderr);
    assert_eq!(value["error"], "PolicySchemaUnsupported");
    assert_eq!(value["exit"], 2);
    assert_eq!(value["found"], "<redacted>");
    assert_eq!(value["supported"], "0.1.");
}

#[test]
fn t19a_policy_without_schema_version_loads_via_soft_default() {
    // Existing 0.6.x / 0.7.x policies omit `schema_version`. The loader must
    // keep accepting them by stamping DEFAULT_POLICY_SCHEMA_VERSION so the
    // 0.1.x deployments do not hard-break on the binary upgrade that
    // introduces the field.
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = 'a@b'
class = "email"

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();

    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "ping a@b please",
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "soft default must accept missing schema_version: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ------------------------------------------------------------------
// Removed Kiji DistilBERT surface stays removed
// ------------------------------------------------------------------

/// The Kiji DistilBERT net was deleted, not stubbed: every value and flag that
/// selected or configured it is a usage error, so no command line can reach a
/// dormant path.
#[test]
fn t_removed_kiji_distilbert_surface_is_rejected() {
    for args in [
        &["--safety-net=kiji-distilbert"][..],
        &[
            "--safety-net=openai-filter",
            "--safety-net-backend=kiji-distilbert",
        ][..],
        &["--safety-net-registry", "--safety-net-add=kiji-distilbert"][..],
        &["--kiji-backend=ort"][..],
        &["--kiji-distilbert-precision=int8"][..],
        &["--kiji-distilbert-command=/bin/true"][..],
        &["--kiji-distilbert-model-dir=/tmp"][..],
        &["--kiji-distilbert-locales=de-DE"][..],
    ] {
        let out = clean_raw_with_args(args, "hello");
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?} must be a usage error: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty(), "{args:?} must not produce output");
    }
}

/// With one registry-capable backend, dispatch is still locale-keyed: the entry
/// answers for the locales it covers and the registry refuses every other one.
#[cfg(feature = "opf-test-fixture")]
#[test]
#[file_serial(gaze_subprocess)]
fn t_safety_net_registry_selects_locale_backend() {
    let opf_clean = |args: &[&str]| {
        Command::new(opf_checkpoint::opf_fixture_bin())
            .arg("clean")
            .args(args)
            .env(
                opf_checkpoint::OPF_CHECKPOINT_DIGEST_ENV,
                opf_checkpoint::opf_checkpoint_digest(),
            )
            .write_stdin(b"hello".to_vec())
            .output()
            .unwrap()
    };
    let dir = tempdir().unwrap();
    let opf = dir.path().join("opf");
    fs::write(&opf, b"#!/bin/sh\nexec python3 -c 'import json,sys; print(json.dumps({\"text\": open(\"/dev/stdin\", encoding=\"utf-8\").read(), \"detected_spans\": json.loads(sys.argv[1])}))' '[]'\n").unwrap();
    let checkpoint = dir.path().join("opf-checkpoint");
    fs::create_dir(&checkpoint).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&opf, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&checkpoint, fs::Permissions::from_mode(0o700)).unwrap();
    }
    opf_checkpoint::write_opf_checkpoint_artifacts(&checkpoint);
    let registry_args = |locale: &str| {
        vec![
            format!("--locale={locale}"),
            "--safety-net-registry".to_string(),
            "--safety-net-add=openai-filter".to_string(),
            format!("--safety-net-timeout-ms={}", test_subprocess_timeout_ms()),
            format!("--opf-command={}", opf.display()),
            format!("--opf-checkpoint={}", checkpoint.display()),
            "--opf-locales=en-US,en-GB".to_string(),
        ]
    };

    let args = registry_args("en-US");
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let out = opf_clean(args.as_slice());
    assert_eq!(
        out.status.code(),
        Some(0),
        "registry should select OPF for en-US: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert_eq!(value["leak_report"]["stats"]["suspect_count"], 0);

    let args = registry_args("de-DE");
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let out = opf_clean(args.as_slice());
    assert_eq!(
        out.status.code(),
        Some(3),
        "registry must refuse a locale no entry covers: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "a refused clean must not answer");
    let stderr_line = String::from_utf8_lossy(&out.stderr)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let value: Value =
        serde_json::from_str(&stderr_line).expect("stderr is line-delimited JSON envelope");
    assert_eq!(value["variant"], "Unavailable");
}

#[test]
fn t_safety_net_registry_rejects_legacy_backend_selector() {
    let out = clean_raw_with_args(
        &[
            "--safety-net-registry",
            "--safety-net-backend=openai-filter",
            "--safety-net-add=openai-filter",
        ],
        "hello",
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr_line = String::from_utf8_lossy(&out.stderr)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let value: Value =
        serde_json::from_str(&stderr_line).expect("stderr is line-delimited JSON envelope");
    assert_eq!(value["error"], "SafetyNetUsage");
}

/// Reproduces issue #360: a `preserve`-default policy that tokenizes
/// `custom:iban` leaks IBANs emitted under the collision-family fallback class.
/// `gaze clean` must warn (naming the exact rule to add) rather than fail silently.
fn write_iban_preserve_default_policy() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[locale]
active = ["en-US", "global"]

[policy.rulepacks]
bundled = ["core"]
paths = []

[[rule]]
kind = "class"
class = "custom:iban"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();
    (dir, path)
}

#[test]
fn clean_notes_the_family_class_when_only_the_member_class_is_named() {
    let (_dir, policy) = write_iban_preserve_default_policy();
    // Synthetic mod-97-valid IBAN. `core` alone carries no anchor cue bundle,
    // so even with the `IBAN` cue the span is emitted as the family class.
    let out = clean_raw_with_args(
        &[&format!("--policy={}", policy.display())],
        "IBAN DE89370400440532013000",
    );

    assert!(out.status.success(), "clean should still succeed (exit 0)");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning:") && stderr.contains("custom:family:payment-card-or-iban"),
        "expected a notice naming the family class, got: {stderr}"
    );
    assert!(
        !stderr.to_ascii_lowercase().contains("leak"),
        "the notice is informational and must not claim a leak: {stderr}"
    );
    // The family token derives `tokenize` from the `custom:iban` rule.
    let stdout: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    let clean = stdout["clean_text"].as_str().unwrap();
    assert!(
        !clean.contains("DE89370400440532013000"),
        "the family token must take the member rule's action"
    );
    assert!(
        clean.contains(":Custom:family:payment-card-or-iban_"),
        "expected the family class on the token, got: {clean}"
    );
}

#[test]
fn clean_stays_silent_when_family_class_is_covered() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[locale]
active = ["en-US", "global"]

[policy.rulepacks]
bundled = ["core"]
paths = []

[[rule]]
kind = "class"
class = "custom:family:payment-card-or-iban"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();

    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "IBAN DE89370400440532013000",
    );

    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("custom:family:payment-card-or-iban"),
        "an explicit family rule must silence the warning, got: {stderr}"
    );
    let stdout: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert!(
        !stdout["clean_text"]
            .as_str()
            .unwrap()
            .contains("DE89370400440532013000"),
        "covered family class must tokenize the IBAN, not leak it"
    );
}

#[test]
fn clean_still_warns_when_family_rule_is_shadowed_by_default() {
    // The family rule pasted AFTER the default rule (the natural end-of-file
    // edit) is unreachable at runtime: rules are first-match-wins and a
    // default rule matches unconditionally. No member class is named either,
    // so the derived action is the preserve default and the IBAN stays raw;
    // the notice must keep firing so the adopter learns the rule is dead.
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[locale]
active = ["en-US", "global"]

[policy.rulepacks]
bundled = ["core"]
paths = []

[[rule]]
kind = "default"
action = "preserve"

[[rule]]
kind = "class"
class = "custom:family:payment-card-or-iban"
action = "tokenize"
"#,
    )
    .unwrap();

    let out = clean_raw_with_args(
        &[&format!("--policy={}", path.display())],
        "IBAN DE89370400440532013000",
    );

    assert!(out.status.success());
    let stdout: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert!(
        stdout["clean_text"]
            .as_str()
            .unwrap()
            .contains("DE89370400440532013000"),
        "shadowed family rule is dead code: the IBAN stays raw under the default"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning:") && stderr.contains("custom:family:payment-card-or-iban"),
        "notice must keep firing while the family rule is dead, got: {stderr}"
    );
}

#[test]
fn strict_literal_roundtrip_agrees_with_telemetry_and_audit() {
    let raw = "Grüße Kunde_7 ORDER_1234 FOO_12 alice@example.invalid";
    let (clean, blob, _) = clean_ok(raw);
    let dir = tempdir().unwrap();
    for telemetry in [false, true] {
        for audit in [false, true] {
            let audit_path = dir
                .path()
                .join(format!("restore-{telemetry}-{audit}.sqlite"));
            let audit_arg = format!("--audit-db={}", audit_path.display());
            let mut args = vec!["--restore-mode=strict"];
            if telemetry {
                args.push("--telemetry");
            }
            if audit {
                args.push(&audit_arg);
            }
            let (code, stdout, stderr) = restore_json_with_args(&args, &blob, &clean);
            assert_eq!(code, Some(0), "{}", String::from_utf8_lossy(&stderr));
            let response: Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(response["text"], raw);
            if telemetry {
                assert_eq!(response["restore_telemetry"]["restore_decision"], "success");
                assert_eq!(response["restore_telemetry"]["unknown_token_count"], 0);
                assert_eq!(response["restore_telemetry"]["manifest_bypass_count"], 3);
                assert_eq!(response["restore_telemetry"]["trap_shape_count"], 3);
            }
            if audit {
                let rows = SqliteLogger::query(&audit_path, &{
                    let mut filter = AuditFilter::default();
                    filter.restore_events_only = true;
                    filter
                })
                .unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].restore_decision.as_deref(), Some("success"));
                assert_eq!(rows[0].restore_unknown_token_count, Some(0));
                assert_eq!(rows[0].restore_manifest_bypass_count, Some(3));
            }
        }
    }
    for mode in ["--restore-mode=strict", "--restore-mode=tolerant"] {
        let input = format!("{clean} <deadbeef:Email_999>");
        let (code, stdout, _) = restore_json_with_args(&[mode, "--telemetry"], &blob, &input);
        if mode.ends_with("=strict") {
            assert_eq!(code, Some(3));
        } else {
            assert_eq!(code, Some(0));
            let response: Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(response["restore_telemetry"]["restore_decision"], "partial");
            assert_eq!(
                response["restore_warning"][0]["token"],
                "<deadbeef:Email_999>"
            );
        }
    }
}

#[test]
fn strict_legacy_placeholder_fails_and_tolerant_warns() {
    let (clean, blob, _) = clean_ok("alice@example.invalid");
    for shape in [
        "<Email_1>",
        "location_7",
        "email1@gaze-fake.invalid",
        "<Custom:class_alpha_1>",
    ] {
        let input = format!("{clean} {shape}");
        let (code, stdout, stderr) = restore_json_with_args(&["--telemetry"], &blob, &input);
        assert_eq!(code, Some(3));
        assert!(stdout.is_empty());
        assert_eq!(parse_stderr_variant(&stderr)["error"], "UnknownToken");
        let (code, stdout, _) =
            restore_json_with_args(&["--telemetry", "--restore-mode=tolerant"], &blob, &input);
        assert_eq!(code, Some(0));
        let response: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(response["restore_telemetry"]["unknown_token_count"], 1);
        assert_eq!(response["restore_telemetry"]["manifest_bypass_count"], 0);
        assert_eq!(response["restore_telemetry"]["restore_decision"], "partial");
        assert_eq!(response["restore_warning"][0]["token"], shape);
    }
}

#[test]
fn strict_incomplete_prefixed_wrapper_fails() {
    let (_, blob, _) = clean_ok("ordinary prose");
    let (code, stdout, stderr) = restore_json(&blob, "<deadbeef:Custom:class_alpha_1 suffix");
    assert_eq!(code, Some(3));
    assert!(stdout.is_empty());
    assert_eq!(parse_stderr_variant(&stderr)["error"], "UnknownToken");
}

/// IBAN beats the card variant by collision policy, then an
/// unrelated lower-priority recognizer overlaps the IBAN's last group plus the
/// next capitalised word (the shape postal.at_ch produces). The resolver used
/// to read the family as unsettled after that overlap, send the IBAN through
/// the missing-anchor fallback, and ship it raw under this tokenize-iban +
/// preserve-default policy. The verdict must match the run without the
/// unrelated recognizer.
#[test]
fn collision_settled_iban_is_not_reopened_by_an_unrelated_overlap() {
    let input = "Zahlung an AT61 1904 3002 3457 3201 Kontoinhaber Max\n";
    for foreign in [
        "",
        r#"
[[policy.custom_recognizers]]
kind = "regex"
name = "trailing_group_word"
pattern = '\b\d{4} [A-Z][a-z]+'
class = "custom:group_word"
"#,
    ] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("policy.toml");
        fs::write(
            &path,
            format!(
                r#"
schema_version = "0.1.0"

[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = ["core", "locale-de"]

[locale]
active = ["de-AT"]
{foreign}
[[rule]]
kind = "class"
class = "custom:iban"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:credit_card"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#
            ),
        )
        .unwrap();
        let out = clean_json_with_args(&[&format!("--policy={}", path.display())], input);
        let clean = out["clean_text"].as_str().unwrap();
        assert!(clean.contains(":Custom:iban_1>"), "{clean}");
        assert!(!clean.contains("AT61"), "IBAN leaked raw: {clean}");
        assert!(
            !without_tokens(clean).contains("3457"),
            "IBAN group leaked raw"
        );
    }
}

/// Through the real trigger: under de-AT, bundled `postal.at_ch`
/// matches the IBAN's last group plus the next capitalised word
/// (`3201 Kontoinhaber`). That overlap must not reopen the collision-settled
/// IBAN, neither under a tokenize-iban + preserve-default policy (where the
/// family fallback shipped it raw) nor under the core-only chain (where the
/// class shifted to the family token). The audit check keeps the pin honest:
/// if `postal.at_ch` stops firing here, this test stops testing the trigger.
#[test]
fn postal_at_ch_overlap_does_not_reopen_a_settled_iban() {
    let input = "Zahlung an AT61 1904 3002 3457 3201 Kontoinhaber Max\n";
    let dir = tempdir().unwrap();
    let policy_path = dir.path().join("policy.toml");
    fs::write(
        &policy_path,
        r#"
schema_version = "0.1.0"

[session]
scope = "persistent"
ttl_secs = 86400

[policy.rulepacks]
bundled = ["core", "locale-de"]

[locale]
active = ["de-AT"]

[[rule]]
kind = "class"
class = "custom:iban"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:credit_card"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();
    let audit_path = dir.path().join("audit.sqlite");
    let policy_arg = format!("--policy={}", policy_path.display());
    let audit_arg = format!("--audit-db={}", audit_path.display());
    let core_only = ["--rulepack-bundled", "core", "--locale", "de-AT"];

    for args in [
        &[policy_arg.as_str(), audit_arg.as_str()][..],
        &core_only[..],
    ] {
        let out = clean_json_with_args(args, input);
        let clean = out["clean_text"].as_str().unwrap();
        assert!(clean.contains(":Custom:iban_1>"), "{args:?}: {clean}");
        assert!(!clean.contains("family"), "{args:?}: {clean}");
        assert!(
            !clean.contains("AT61"),
            "{args:?}: IBAN leaked raw: {clean}"
        );
        assert!(
            !without_tokens(clean).contains("3457"),
            "{args:?}: IBAN group leaked raw"
        );
    }

    let conn = Connection::open(&audit_path).unwrap();
    let postal_losers: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM redaction_log \
             WHERE recognizer_id = 'postal.at_ch' AND conflict_loser = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(postal_losers, 1, "postal.at_ch no longer overlaps the IBAN");
}

// ---------------------------------------------------------------------------
// Family-level tokens derive their action from their member classes'
// rules through the real binary. A policy that names only `custom:iban` and
// `custom:credit_card` with a `preserve` default used to ship every no-cue
// IBAN raw because `custom:family:payment-card-or-iban` matched no rule.
// ---------------------------------------------------------------------------

fn write_member_only_payment_policy(
    rules: &str,
    default: &str,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        format!(
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[locale]
active = ["de-DE"]

[policy.rulepacks]
bundled = ["core", "locale-de"]
paths = []
{rules}
[[rule]]
kind = "default"
action = "{default}"
"#
        ),
    )
    .unwrap();
    (dir, path)
}

const MEMBER_ONLY_TOKENIZE_RULES: &str = r#"
[[rule]]
kind = "class"
class = "custom:iban"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:credit_card"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:phone"
action = "tokenize"
"#;

/// Every space-separated group of the IBAN between `prefix` and `suffix` must
/// be gone from `clean`. Failure messages carry only the group index, never
/// the bytes.
fn assert_no_group_survives(clean: &str, input: &str, prefix: &str, suffix: &str) {
    let value = input
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
        .expect("fixture prefix and suffix");
    let clean = without_tokens(clean);
    for (index, group) in value.split(' ').enumerate() {
        assert!(
            !clean.contains(group),
            "group {index} of the value survived in the clean text"
        );
    }
}

fn clean_text_with_policy(policy: &std::path::Path, input: &str) -> (String, String) {
    let out = clean_raw_with_args(&[&format!("--policy={}", policy.display())], input);
    assert!(
        out.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout: Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    (
        stdout["clean_text"].as_str().unwrap().to_string(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn clean_member_only_policy_tokenizes_a_no_cue_iban_family_token() {
    let (_dir, policy) = write_member_only_payment_policy(MEMBER_ONLY_TOKENIZE_RULES, "preserve");
    let input = "Überweisung DE89 3704 0044 0532 0130 00";

    let (clean, stderr) = clean_text_with_policy(&policy, input);

    assert!(
        clean.contains(":Custom:family:payment-card-or-iban_"),
        "expected a family-level token, got: {clean}"
    );
    assert_no_group_survives(&clean, input, "Überweisung ", "");
    // The load-time notice is informational now: it names the family class the
    // adopter will see instead of `custom:iban`, and no longer claims a leak.
    assert!(
        stderr.contains("custom:family:payment-card-or-iban"),
        "notice must name the family class: {stderr}"
    );
    assert!(
        !stderr.to_ascii_lowercase().contains("leak"),
        "notice must not claim the span leaks: {stderr}"
    );
}

#[test]
fn clean_member_only_policy_tokenizes_trailing_number_family_tokens() {
    let (_dir, policy) = write_member_only_payment_policy(MEMBER_ONLY_TOKENIZE_RULES, "preserve");
    for (index, input) in [
        "Bitte überweisen auf FO14 5878 0013 4155 73 1234",
        "Bitte überweisen auf GL07 3135 5673 6936 21 1234",
        // Its digit run holds no Luhn-valid card layout window. `SA77 … 7425` did
        // (`4281 2318 7317 7425`), which since the card-tail fix makes it the Luhn-valid BBAN
        // case: the settled narrow IBAN token.
        "Bitte überweisen auf SA50 3476 4281 2318 7317 7426 1234",
    ]
    .iter()
    .enumerate()
    {
        let (clean, _) = clean_text_with_policy(&policy, input);
        assert!(
            clean.contains(":Custom:family:payment-card-or-iban_"),
            "fixture {index}: expected a family-level token, got: {clean}"
        );
        assert_no_group_survives(&clean, input, "Bitte überweisen auf ", " 1234");
    }
}

#[test]
fn clean_all_members_preserve_under_preserve_default_keeps_family_token_raw() {
    let rules = MEMBER_ONLY_TOKENIZE_RULES.replace("tokenize", "preserve");
    let (_dir, policy) = write_member_only_payment_policy(&rules, "preserve");
    let input = "Überweisung DE89 3704 0044 0532 0130 00";

    let (clean, _) = clean_text_with_policy(&policy, input);

    assert_eq!(clean, input, "all members preserve: no over-protection");
}

#[test]
fn clean_explicit_family_preserve_rule_overrides_member_derivation() {
    let rules = format!(
        r#"
[[rule]]
kind = "class"
class = "custom:family:payment-card-or-iban"
action = "preserve"
{MEMBER_ONLY_TOKENIZE_RULES}"#
    );
    let (_dir, policy) = write_member_only_payment_policy(&rules, "preserve");
    let input = "Überweisung DE89 3704 0044 0532 0130 00";

    let (clean, stderr) = clean_text_with_policy(&policy, input);

    assert_eq!(clean, input, "an explicit family rule is honoured verbatim");
    assert!(
        !stderr.contains("custom:family:payment-card-or-iban"),
        "an explicit family rule silences the notice: {stderr}"
    );
}

/// Two regex custom recognizers in one collision family with equal precedence:
/// the `[[policy.custom_recognizers]]` shape from docs/reference/policy.md.
fn write_policy_with_regex_collision_family() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
[session]
scope = "persistent"
ttl_secs = 86400

[[policy.custom_recognizers]]
kind = "regex"
name = "tenant.alpha"
pattern = 'CASE-[0-9]{4}'
class = "custom:alpha_doc"

[policy.custom_recognizers.collision]
family = "tenant-document"
variant = "alpha"
precedence = 10

[[policy.custom_recognizers]]
kind = "regex"
name = "tenant.beta"
pattern = 'CASE-[0-9]{4}'
class = "custom:beta_doc"

[policy.custom_recognizers.collision]
family = "tenant-document"
variant = "beta"
precedence = 10

[[rule]]
kind = "class"
class = "custom:alpha_doc"
action = "tokenize"

[[rule]]
kind = "class"
class = "custom:beta_doc"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
    )
    .unwrap();
    (dir, path)
}

/// A precedence tie between two policy regex recognizers emits the
/// family token, and that token takes the members' `tokenize` rule instead of
/// the `preserve` default. Before the fix the registry could not find a policy
/// regex recognizer by id, the derivation saw no member, and `gaze clean`
/// shipped the span raw with zero detections and a success exit.
#[test]
fn policy_regex_collision_family_tie_is_protected_through_the_cli() {
    let (dir, policy_path) = write_policy_with_regex_collision_family();
    let audit_path = dir.path().join("audit.sqlite");

    let v = clean_json_with_args(
        &[
            &format!("--policy={}", policy_path.display()),
            &format!("--audit-db={}", audit_path.display()),
        ],
        "ticket CASE-0001 open",
    );

    let clean_text = v["clean_text"].as_str().unwrap();
    assert!(
        clean_text.contains(":Custom:family:tenant-document_"),
        "equal precedence must emit the family token: {clean_text}"
    );
    assert!(
        !clean_text.contains("CASE-0001"),
        "tie token leaked: {clean_text}"
    );
    assert_eq!(v["stats"]["detections"], 1);

    let entries = SqliteLogger::new(&audit_path)
        .expect("audit log opens")
        .entries()
        .expect("audit entries");
    let family_row = entries
        .iter()
        .find(|entry| !entry.conflict_loser)
        .expect("family token row");
    assert_eq!(
        family_row.class,
        PiiClass::family("tenant-document"),
        "the tie winner is the family token"
    );
    assert_eq!(family_row.action, gaze::Action::Tokenize);
    let record = family_row
        .ambiguity_record
        .as_ref()
        .expect("ambiguity record");
    let derived = record.derived_action.as_ref().expect("derived action");
    assert_eq!(derived.action, gaze::Action::Tokenize);
    assert_eq!(
        derived.member_class,
        Some(PiiClass::from_policy_name("custom:alpha_doc").unwrap())
    );
    assert_eq!(
        record
            .losing_candidates
            .iter()
            .map(|candidate| (candidate.class.clone(), candidate.recognizer_id.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (
                PiiClass::from_policy_name("custom:alpha_doc").unwrap(),
                "tenant.alpha"
            ),
            (
                PiiClass::from_policy_name("custom:beta_doc").unwrap(),
                "tenant.beta"
            ),
        ]
    );
    for (recognizer_id, class) in [
        ("tenant.alpha", "custom:alpha_doc"),
        ("tenant.beta", "custom:beta_doc"),
    ] {
        let loser = entries
            .iter()
            .find(|entry| {
                entry.conflict_loser && entry.recognizer_id.as_deref() == Some(recognizer_id)
            })
            .unwrap_or_else(|| panic!("loser row for {recognizer_id}"));
        assert_eq!(loser.class, PiiClass::from_policy_name(class).unwrap());
        assert_eq!(loser.collision_family.as_deref(), Some("tenant-document"));
    }
}

// -----------------------------------------------------------------------
// Plain-shell session file: `clean --session-out` / `restore --session-file`
// -----------------------------------------------------------------------

fn gaze_with_stdin(args: &[&str], stdin: &[u8]) -> std::process::Output {
    Command::cargo_bin("gaze")
        .unwrap()
        .args(args)
        .write_stdin(stdin.to_vec())
        .output()
        .unwrap()
}

fn assert_session_file_error(out: &std::process::Output, needle: &str) {
    assert_eq!(
        out.status.code(),
        Some(4),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "nothing may reach stdout on failure");
    let value = parse_stderr_variant(&out.stderr);
    assert_eq!(value["error"], "SessionFile", "stderr={value}");
    assert_eq!(value["exit"], 4, "stderr={value}");
    let detail = value["detail"]
        .as_str()
        .expect("SessionFile carries detail");
    assert!(
        detail.contains(needle),
        "detail={detail:?} needle={needle:?}"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn file_mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn session_out_refuses_unsupported_platform_but_existing_sessions_restore() {
    let dir = tempdir().unwrap();
    let session = dir.path().join("owner.json");
    for overwrite in [false, true] {
        let mut args = vec!["clean", "--session-out", session.to_str().unwrap()];
        if overwrite {
            fs::write(&session, b"keep me").unwrap();
            args.push("--overwrite-session-out");
        }
        let out = gaze_with_stdin(&args, b"alice@example.invalid");
        assert_session_file_error(&out, "supported only on macOS and Linux");
        if overwrite {
            assert_eq!(fs::read(&session).unwrap(), b"keep me");
        } else {
            assert!(!session.exists());
        }
    }
    let (clean_text, blob, _) = clean_ok("alice@example.invalid");
    fs::write(
        &session,
        serde_json::to_vec(&json!({"session_blob": blob})).unwrap(),
    )
    .unwrap();
    let restored = gaze_with_stdin(
        &["restore", "--session-file", session.to_str().unwrap()],
        clean_text.as_bytes(),
    );
    assert!(restored.status.success());
    assert_eq!(restored.stdout, b"alice@example.invalid");
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn session_file_clean_and_restore_round_trip_as_plain_text() {
    let dir = tempdir().unwrap();
    let session = dir.path().join("owner.json");
    let session_arg = session.to_str().unwrap();
    let input = "Contact alice@example.invalid today.\n";

    let clean = gaze_with_stdin(&["clean", "--session-out", session_arg], input.as_bytes());
    assert!(
        clean.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let clean_text = String::from_utf8(clean.stdout).unwrap();
    // stdout is the clean text only: no JSON envelope, no session, no raw value.
    assert!(
        !clean_text.contains("alice@example.invalid"),
        "raw email leaked"
    );
    assert!(
        !clean_text.contains("session_blob"),
        "session reached stdout"
    );
    assert!(
        clean_text.starts_with("Contact <"),
        "clean_text={clean_text:?}"
    );
    assert!(
        clean_text.contains(":Email_1>"),
        "clean_text={clean_text:?}"
    );
    assert!(
        clean_text.ends_with(" today.\n"),
        "bytes around the token are kept"
    );

    let stored: Value = serde_json::from_slice(&fs::read(&session).unwrap()).unwrap();
    let blob = stored["session_blob"]
        .as_str()
        .expect("session file holds session_blob");
    assert!(!clean_text.contains(blob));
    #[cfg(unix)]
    assert_eq!(
        file_mode(&session),
        0o600,
        "session file must be owner-only"
    );

    let restore = gaze_with_stdin(
        &["restore", "--session-file", session_arg],
        clean_text.as_bytes(),
    );
    assert!(
        restore.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&restore.stderr)
    );
    assert!(restore.stderr.is_empty());
    assert_eq!(
        restore.stdout,
        input.as_bytes(),
        "byte-exact plain-text restore"
    );

    let reply = clean_text.replace("Contact", "Thanks,");
    let restore_reply = gaze_with_stdin(
        &["restore", "--session-file", session_arg],
        reply.as_bytes(),
    );
    assert!(restore_reply.status.success());
    assert_eq!(
        String::from_utf8(restore_reply.stdout).unwrap(),
        "Thanks, alice@example.invalid today.\n"
    );

    // The JSON contract still accepts the same session for programs.
    let (code, stdout, _) = restore_json(blob, &clean_text);
    assert_eq!(code, Some(0));
    let response: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(response["text"], input);
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn session_out_refuses_to_overwrite_without_explicit_flag() {
    let dir = tempdir().unwrap();
    let session = dir.path().join("owner.json");
    let session_arg = session.to_str().unwrap();
    fs::write(&session, b"keep me").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&session, fs::Permissions::from_mode(0o644)).unwrap();
    }

    let refused = gaze_with_stdin(
        &["clean", "--session-out", session_arg],
        b"Mail alice@example.invalid",
    );
    assert_session_file_error(&refused, "already exists");
    assert_eq!(
        fs::read(&session).unwrap(),
        b"keep me",
        "existing file untouched"
    );

    let replaced = gaze_with_stdin(
        &[
            "clean",
            "--session-out",
            session_arg,
            "--overwrite-session-out",
        ],
        b"Mail alice@example.invalid",
    );
    assert!(
        replaced.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&replaced.stderr)
    );
    let stored: Value = serde_json::from_slice(&fs::read(&session).unwrap()).unwrap();
    assert!(stored["session_blob"].is_string());
    #[cfg(unix)]
    assert_eq!(file_mode(&session), 0o600, "replacement must be owner-only");

    let restore = gaze_with_stdin(
        &["restore", "--session-file", session_arg],
        &replaced.stdout,
    );
    assert_eq!(restore.stdout, b"Mail alice@example.invalid");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn session_out_does_not_follow_a_dangling_symlink() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("elsewhere.json");
    let link = dir.path().join("owner.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let out = gaze_with_stdin(
        &["clean", "--session-out", link.to_str().unwrap()],
        b"Mail alice@example.invalid",
    );
    assert_session_file_error(&out, "already exists");
    assert!(
        !target.exists(),
        "session must not be written through a symlink"
    );
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn session_file_restore_fails_closed_on_missing_corrupt_tampered_and_foreign() {
    let dir = tempdir().unwrap();
    let session = dir.path().join("owner.json");
    let session_arg = session.to_str().unwrap();
    let clean = gaze_with_stdin(
        &["clean", "--session-out", session_arg],
        b"Mail alice@example.invalid",
    );
    assert!(clean.status.success());
    let clean_text = clean.stdout;

    // Missing.
    let missing = dir.path().join("absent.json");
    let out = gaze_with_stdin(
        &["restore", "--session-file", missing.to_str().unwrap()],
        &clean_text,
    );
    assert_session_file_error(&out, "does not exist");

    // Wrong file (not a session file at all).
    let wrong = dir.path().join("wrong.json");
    fs::write(&wrong, b"{\"text\":\"not a session\"}").unwrap();
    let out = gaze_with_stdin(
        &["restore", "--session-file", wrong.to_str().unwrap()],
        &clean_text,
    );
    assert_session_file_error(&out, "not a gaze session file");

    // Corrupted base64.
    let corrupt = dir.path().join("corrupt.json");
    fs::write(&corrupt, b"{\"session_blob\":\"!!not-base64!!\"}").unwrap();
    let out = gaze_with_stdin(
        &["restore", "--session-file", corrupt.to_str().unwrap()],
        &clean_text,
    );
    assert_session_file_error(&out, "not a gaze session file");

    // Tampered signature: same typed error as the JSON stdin path.
    let stored: Value = serde_json::from_slice(&fs::read(&session).unwrap()).unwrap();
    let mut raw = BASE64
        .decode(stored["session_blob"].as_str().unwrap())
        .unwrap();
    let flip = raw.len() - 5;
    raw[flip] ^= 0x01;
    let tampered = dir.path().join("tampered.json");
    fs::write(
        &tampered,
        json!({ "session_blob": BASE64.encode(&raw) }).to_string(),
    )
    .unwrap();
    let out = gaze_with_stdin(
        &["restore", "--session-file", tampered.to_str().unwrap()],
        &clean_text,
    );
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    assert_eq!(
        parse_stderr_variant(&out.stderr),
        json!({ "error": "InvalidSignature", "exit": 3 })
    );

    // Foreign session: a valid session that never issued these tokens.
    let foreign = dir.path().join("foreign.json");
    let other = gaze_with_stdin(
        &["clean", "--session-out", foreign.to_str().unwrap()],
        b"Mail bob@example.invalid",
    );
    assert!(other.status.success());
    let out = gaze_with_stdin(
        &["restore", "--session-file", foreign.to_str().unwrap()],
        &clean_text,
    );
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty(), "no partial restore on stdout");
    assert_eq!(parse_stderr_variant(&out.stderr)["error"], "UnknownToken");
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn session_file_tolerant_restore_reports_unknown_tokens_on_stderr() {
    let dir = tempdir().unwrap();
    let session = dir.path().join("owner.json");
    let session_arg = session.to_str().unwrap();
    let clean = gaze_with_stdin(
        &["clean", "--session-out", session_arg],
        b"Mail alice@example.invalid",
    );
    assert!(clean.status.success());

    let reply = format!(
        "{} and <deadbeef:Email_999>",
        String::from_utf8(clean.stdout).unwrap()
    );
    let out = gaze_with_stdin(
        &[
            "restore",
            "--session-file",
            session_arg,
            "--restore-mode",
            "tolerant",
        ],
        reply.as_bytes(),
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "Mail alice@example.invalid and <deadbeef:Email_999>"
    );
    let warning: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(
        warning,
        json!({ "warning": "UnknownToken", "token": "<deadbeef:Email_999>" })
    );
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn session_file_flags_reject_ambiguous_format_combinations() {
    let dir = tempdir().unwrap();
    let session = dir.path().join("owner.json");
    let session_arg = session.to_str().unwrap();

    for args in [
        vec!["clean", "--format", "text"],
        vec!["clean", "--format", "json", "--session-out", session_arg],
    ] {
        let out = gaze_with_stdin(&args, b"Mail alice@example.invalid");
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
        assert_eq!(parse_stderr_variant(&out.stderr)["error"], "PolicyConfig");
        assert!(!session.exists(), "no session file on a refused run");
    }

    let clean = gaze_with_stdin(
        &["clean", "--session-out", session_arg],
        b"Mail alice@example.invalid",
    );
    assert!(clean.status.success());
    for args in [
        vec!["restore", "--format", "text"],
        vec!["restore", "--format", "json", "--session-file", session_arg],
        vec!["restore", "--telemetry", "--session-file", session_arg],
    ] {
        let out = gaze_with_stdin(&args, &clean.stdout);
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
        assert_eq!(parse_stderr_variant(&out.stderr)["error"], "PolicyConfig");
    }
}

#[cfg(feature = "perf-timers")]
#[test]
fn attribution_capture_preserves_pipe_fixture_bytes_and_restore() {
    use gaze::{LocaleTag, RawDocument, SensitiveSnapshot};
    use gaze_types::perf::Capture;

    let original = Session::new(Scope::Conversation("attribution-fixture".into())).unwrap();
    let snapshot = original.export().unwrap().into_bytes();
    for input in [
        "alice@example.invalid",
        "To: alice@example.invalid\nCc: alice@example.invalid",
        "Unicode: Grüße — alice@example.invalid\nNo further contact.",
        "{\"email\":\"alice@example.invalid\"}",
        "No contact details here.",
        "Phone +1 202 555 0100; alice@example.invalid",
        "Card 4111 1111 1111 1111; alice@example.invalid",
    ] {
        let run = |capture: bool| {
            let session = Session::import(SensitiveSnapshot::from(snapshot.clone())).unwrap();
            let capture = capture.then(Capture::new);
            let core = gaze_assembly::CorePipelineConfig::new()
                .with_locale(&[LocaleTag::DeDe, LocaleTag::EnUs, LocaleTag::Global])
                .build()
                .unwrap();
            let pipeline = core.pipeline();
            let (clean, manifest, report) = pipeline
                .clean_with_safety_net_detect_context(
                    &session,
                    RawDocument::Text(input.into()),
                    core.locale_chain().as_slice(),
                    core.dictionaries(),
                )
                .unwrap();
            let gaze::CleanDocument::Text(clean) = clean else {
                panic!("text")
            };
            assert_eq!(session.restore_strict_text(&clean).unwrap(), input);
            let entries = session
                .snapshot_entries()
                .into_iter()
                .map(|entry| (entry.class, entry.raw, entry.token, entry.family))
                .collect::<Vec<_>>();
            let bytes =
                serde_json::to_vec(&(&clean, &manifest, &entries, format!("{report:?}"))).unwrap();
            if let Some(capture) = capture {
                let record = capture.finish();
                assert_eq!(record.metrics["assembly_ns"].invocations, 1);
                assert_eq!(record.metrics["rule_construction_ns"].invocations, 1);
                assert_eq!(record.metrics["recognizer_construction_ns"].invocations, 1);
                assert_eq!(record.counters["input_bytes"], input.len() as u64);
                assert!(!record.recognizers.is_empty());
                assert!(record.metrics["registry_ns"].invocations > 0);
                let diagnostic = serde_json::to_string(&record).unwrap();
                assert!(!diagnostic.contains("alice"));
                assert!(!diagnostic.contains("example.invalid"));
            }
            bytes
        };
        assert_eq!(
            run(false),
            run(true),
            "fixture output must be byte-identical"
        );
    }
}

#[cfg(feature = "perf-timers")]
#[test]
fn attribution_cli_opt_in_emits_only_metadata() {
    let input = "alice@example.invalid";
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .env("GAZE_PERF", "1")
        .args(["clean", "--safety-net", "none"])
        .write_stdin(input)
        .output()
        .unwrap();
    assert!(out.status.success());
    let response: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!response["clean_text"].as_str().unwrap().contains(input));
    let stderr = String::from_utf8(out.stderr).unwrap();
    let rows: Vec<_> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("GAZE_PERF "))
        .collect();
    assert_eq!(rows.len(), 2);
    let startup: Value = serde_json::from_str(rows[0]).unwrap();
    assert_eq!(startup["schema"], 3);
    assert_eq!(startup["phase"], "startup");
    assert_eq!(startup["ordinal"], 0);
    for key in [
        "process_to_ready_ns",
        "process_to_policy_ns",
        "policy_load_ns",
        "pipeline_build_ns",
        "assembly_ns",
        "rule_construction_ns",
        "recognizer_construction_ns",
    ] {
        assert_eq!(startup["metrics"][key]["invocations"], 1, "{key}");
    }
    let trace: Value = serde_json::from_str(rows[1]).unwrap();
    assert_eq!(trace["schema"], 3);
    assert_eq!(trace["phase"], "request");
    assert_eq!(trace["ordinal"], 1);
    assert_eq!(trace["metrics"]["request_ns"]["invocations"], 1);
    assert_eq!(trace["counters"]["input_bytes"], input.len());
    assert!(!stderr.contains(input));
}

#[cfg(not(feature = "perf-timers"))]
#[test]
fn attribution_default_build_ignores_opt_in() {
    let out = Command::cargo_bin("gaze")
        .unwrap()
        .env("GAZE_PERF", "1")
        .args(["clean", "--safety-net", "none"])
        .write_stdin("alice@example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!String::from_utf8(out.stderr)
        .unwrap()
        .contains("GAZE_PERF "));
    let response: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!response["clean_text"]
        .as_str()
        .unwrap()
        .contains("alice@example.invalid"));
}

#[test]
fn normalized_context_dictionary_and_record_terms_clean_original_bytes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("context.json");
    for value in ["Ｑx7Lm2Rt", "Qx\u{200b}7Lm2Rt", "Ｑx\u{200b}7Lm2Rt"] {
        for context in [
            json!({"record":{"tag":value},"field_map":{"/tag":"custom:tag"},"record_match_kinds":{"custom:tag":["exact"]}}),
            json!({"dictionaries":{"tag":{"terms":[value],"case_sensitive":true}},"class_map":{"tag":"custom:tag"}}),
        ] {
            fs::write(&path, context.to_string()).unwrap();
            let response = clean_json_with_args(
                &[&format!("--context-json={}", path.display())],
                &format!("found {value} here"),
            );
            let clean = response["clean_text"].as_str().unwrap();
            assert!(
                clean.starts_with("found <"),
                "declared source bytes leaked: {clean:?}"
            );
            assert!(clean.ends_with("> here"));
        }
    }
}
