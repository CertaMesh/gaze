use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};
use tempfile::tempdir;

struct Daemon {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Daemon {
    fn start(policy: &std::path::Path) -> Self {
        Self::start_with_args(policy, &[])
    }

    fn start_with_args(policy: &std::path::Path, extra: &[&str]) -> Self {
        let mut child = Command::new(assert_cmd::cargo::cargo_bin("gaze"))
            .args(["daemon", "--policy", policy.to_str().unwrap()])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn request(&mut self, value: Value) -> Value {
        self.request_raw(&value.to_string())
    }

    fn request_raw(&mut self, value: &str) -> Value {
        writeln!(self.stdin, "{value}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        assert!(self.stdout.read_line(&mut line).unwrap() > 0);
        serde_json::from_str(&line).unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn policy() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("policy.toml");
    fs::write(
        &path,
        r#"
schema_version = "0.1.0"
[session]
scope = "conversation"
[policy.rulepacks]
bundled = ["core"]
[[policy.custom_recognizers]]
kind = "regex"
name = "synthetic_email"
pattern = '[A-Za-z0-9._%+-]+@example[.]invalid'
class = "email"
safety_tier = "safe_default"
[[rule]]
kind = "class"
class = "email"
action = "tokenize"
[[rule]]
kind = "class"
class = "name"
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
fn failed_audit_does_not_change_the_daemon_manifest() {
    let (dir, policy) = policy();
    let path = dir.path().join("audit.db");
    let mut daemon = Daemon::start_with_args(&policy, &["--audit-db", path.to_str().unwrap()]);
    let clean = |text: &str| json!({"version":1,"op":"clean","session_id":"run","text":text});
    daemon.request(json!({"version":1,"op":"open","session_id":"run"}));
    let first = daemon.request(clean("first@example.invalid"));
    assert_eq!(first["tokens"].as_array().unwrap().len(), 1);
    let db = rusqlite::Connection::open(path).unwrap();
    // Fail after one additional winner has been processed, ignoring conflict losers.
    db.execute_batch(
        "CREATE TRIGGER fail BEFORE INSERT ON redaction_log
         WHEN NEW.conflict_loser = 0 AND (SELECT count(*) FROM redaction_log WHERE conflict_loser = 0) = 2
         BEGIN SELECT RAISE(ABORT, 'test'); END;",
    ).unwrap();
    let failed = daemon.request(clean("second@example.invalid and third@example.invalid"));
    assert_eq!(failed["error"], "Pipeline");
    db.execute_batch("DROP TRIGGER fail").unwrap();
    let next = daemon.request(clean("plain text"));
    assert_eq!(next["tokens"], first["tokens"]);
}

#[test]
fn private_parts_refuse_atomically_then_restore_each_declared_extent() {
    use sha2::{Digest, Sha256};

    let (dir, policy) = policy();
    let audit_path = dir.path().join("audit.db");
    let mut daemon =
        Daemon::start_with_args(&policy, &["--audit-db", audit_path.to_str().unwrap()]);
    let profile = "private-parts-v1";
    let opened = daemon.request(json!({"version":2,"op":"open","session_id":"parts",
        "request_id":"open", "framing_profile":profile,"projection_id":"test-v1","cache":"blocks"}));
    assert_eq!(opened["framing_profile"], profile, "profile admission");
    let operation = |state: &Value, op: &str, request: &str| {
        json!({"version":2,"op":op,"session_id":"parts","request_id":request,
            "request_seq":state["next_request_seq"],"daemon_epoch":opened["daemon_epoch"],
            "session_epoch":opened["session_epoch"],"pipeline_id":opened["pipeline_id"],
            "projection_id":"test-v1","framing_profile":profile})
    };
    let block = |id: &str, text: &str| json!({"id":id,"sha256":format!("{:x}", Sha256::digest(text.as_bytes())),"text":text});
    let mut request = operation(&opened, "clean_blocks", "invalid");
    request["expected_conversation_revision"] = json!(0);
    request["expected_manifest_generation"] = json!(0);
    request["blocks"] = json!([
        block("suffix", "42!"),
        block("prefix", "clé=Qézor"),
        block("public", "batch 42")
    ]);
    request["private_parts"] = json!([{"class":"name","join":"concat","pieces":[
        {"block_id":"prefix","start":5,"end":11},{"block_id":"suffix","start":0,"end":2}
    ]}]);

    // Split the two-byte é in the second referenced block. A corrected request
    // below must still work at the original sequence and generation.
    let mut invalid = request.clone();
    invalid["private_parts"][0]["pieces"]
        .as_array_mut()
        .unwrap()
        .reverse();
    invalid["private_parts"][0]["pieces"][1]["start"] = json!(7);
    let mut missing = request.clone();
    missing["private_parts"][0]["pieces"][1]["block_id"] = json!("absent");
    let mut overlap = request.clone();
    overlap["private_parts"][0]["pieces"][1] = json!({"block_id":"prefix","start":6,"end":8});
    let mut unknown = request.clone();
    unknown["private_parts"][0]["class"] = json!("unregistered");
    let mut wrong_session = request.clone();
    wrong_session["session_epoch"] = json!("other");
    // The first block is valid. The second declaration crosses into a detected email.
    let mut late_overlap = request.clone();
    late_overlap["blocks"][1] = block("prefix", "for quvi@example.invalid");
    late_overlap["private_parts"][0]["pieces"][0] = json!({"block_id":"prefix","start":0,"end":6});
    let duplicate = request
        .to_string()
        .replace("\"join\":", "\"join\":\"space\",\"join\":");
    for (frame, error) in [
        (invalid.to_string(), "ProtocolInvalid"),
        (missing.to_string(), "ProtocolInvalid"),
        (overlap.to_string(), "ProtocolInvalid"),
        (unknown.to_string(), "ProtocolInvalid"),
        (duplicate, "ProtocolInvalid"),
        (wrong_session.to_string(), "CacheConflict"),
        (late_overlap.to_string(), "ProtocolInvalid"),
    ] {
        let refusal = daemon.request_raw(&frame);
        assert_eq!(refusal["error"], error);
        assert!(refusal.get("blocks").is_none());
        assert!(!refusal.to_string().contains("Qézor"));
        assert!(!refusal.to_string().contains("batch 42"));
    }

    let db = rusqlite::Connection::open(audit_path).unwrap();
    let decisions = || {
        db.query_row(
            "SELECT count(*) FROM redaction_log WHERE source='daemon.private_parts'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(decisions(), 0, "refusals must discard staged decisions");
    request["request_id"] = json!("valid");
    let cleaned = daemon.request(request);
    assert_eq!(cleaned["op"], "clean_blocks");
    assert!(!cleaned.to_string().contains("Qézor"));
    let blocks = cleaned["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[2]["clean_text"], "batch 42");
    let mut state = cleaned.clone();
    for (index, id, prefix, suffix, expected) in [
        (0, "suffix", "", "!", "42!"),
        (1, "prefix", "clé=", "", "clé=Qézor"),
    ] {
        let leaf = &blocks[index];
        assert_eq!(leaf["id"], id);
        let token = leaf["tokens"][0]["token"].as_str().unwrap();
        assert_eq!(leaf["clean_text"], format!("{prefix}{token}{suffix}"));
        assert_ne!(leaf["clean_text"], expected);
        let mut restore = operation(&state, "restore", id);
        restore["minimum_manifest_generation"] = cleaned["manifest_generation"].clone();
        restore["text"] = leaf["clean_text"].clone();
        state = daemon.request(restore);
        assert_eq!(state["text"], expected);
    }
    assert_eq!(decisions(), 2, "one decision per fresh substitution");
    let token = blocks[0]["tokens"][0]["token"].as_str().unwrap();
    let mut owned = operation(&state, "clean_blocks", "owned");
    owned["expected_conversation_revision"] = cleaned["conversation_revision"].clone();
    owned["expected_manifest_generation"] = cleaned["manifest_generation"].clone();
    owned["blocks"] = json!([block("issued", token)]);
    owned["private_parts"] = json!([{"class":"email","join":"concat","pieces":[{"block_id":"issued","start":0,"end":token.len()}]}]);
    let reply = daemon.request(owned);
    let issued = &reply["blocks"][0];
    assert_eq!(issued["clean_text"], token, "{reply}");
    assert_eq!(issued["tokens"][0]["class"], "Name");
    assert_eq!(issued["manifest"][0]["class"], "Name");
    assert_eq!(
        decisions(),
        2,
        "retaining an issued token is not a substitution"
    );
}

#[test]
fn caller_value_too_short_refuses_without_value_or_session_mutation() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    for versioned in [false, true] {
        if versioned {
            daemon.request(json!({"version":1,"op":"open","session_id":"short-record"}));
        }
        let mut request = json!({"session_id":"short-record","text":"alice@example.invalid","context":{"record":{"name":"Qx"}}});
        if versioned {
            request["version"] = json!(1);
            request["op"] = json!("clean");
        }
        let response = daemon.request(request);
        assert_eq!(response["error"], "Untransformable");
        assert_eq!(response["reason"], "caller_value_too_short");
        assert!(response.get("clean_text").is_none());
        assert!(!response.to_string().contains("Qx"));
        assert!(!response.to_string().contains("alice@example.invalid"));
        if versioned {
            let clean = daemon.request(
                json!({"version":1,"op":"clean","session_id":"short-record","text":"plain text"}),
            );
            assert_eq!(clean["clean_text"], "plain text");
        } else {
            assert_eq!(
                daemon.request(json!({"version":1,"op":"open","session_id":"short-record"}))["op"],
                "open"
            );
            daemon.request(json!({"version":1,"op":"close","session_id":"short-record"}));
        }
    }
}

#[test]
fn versioned_session_round_trips_two_calls_compaction_and_tool_json() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    assert_eq!(
        daemon.request(
            json!({"version":1,"op":"clean","session_id":"run-a","text":"alice@example.invalid"})
        )["error"],
        "SessionMissing"
    );
    assert_eq!(
        daemon.request(json!({"version":1,"op":"open","session_id":"run-a"}))["op"],
        "open"
    );
    assert_eq!(
        daemon.request(json!({"version":1,"op":"open","session_id":"run-a"}))["error"],
        "SessionExists"
    );
    assert_eq!(
        daemon.request(json!({"version":3,"op":"restore","session_id":"run-a","text":"x"}))
            ["error"],
        "ProtocolVersion"
    );

    let request = json!({"messages":[{"role":"user","content":[{"text":"Email alice@example.invalid"}]}],"tools":[{"arguments":{"recipient":"alice@example.invalid"}}]});
    let first = daemon
        .request(json!({"version":1,"op":"clean","session_id":"run-a","text":request.to_string()}));
    let cleaned: Value = serde_json::from_str(first["clean_text"].as_str().unwrap()).unwrap();
    let token = cleaned["tools"][0]["arguments"]["recipient"]
        .as_str()
        .unwrap();
    assert_ne!(token, "alice@example.invalid");
    assert!(!first["clean_text"]
        .as_str()
        .unwrap()
        .contains("alice@example.invalid"));

    let model = json!({"content":format!("Done for {token}"),"tool_call":{"arguments":{"recipient":token}}});
    let restored = daemon
        .request(json!({"version":1,"op":"restore","session_id":"run-a","text":model.to_string()}));
    let restored_json: Value = serde_json::from_str(restored["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        restored_json["tool_call"]["arguments"]["recipient"],
        "alice@example.invalid"
    );

    let second = daemon
        .request(json!({"version":1,"op":"clean","session_id":"run-a","text":request.to_string()}));
    let second_json: Value = serde_json::from_str(second["clean_text"].as_str().unwrap()).unwrap();
    assert_eq!(second_json["tools"][0]["arguments"]["recipient"], token);

    let compact = daemon.request(json!({"version":1,"op":"clean","session_id":"run-a","text":"Summarize alice@example.invalid"}));
    assert!(compact["clean_text"].as_str().unwrap().contains(token));
    let summary = daemon.request(
        json!({"version":1,"op":"restore","session_id":"run-a","text":format!("Summary: {token}")}),
    );
    assert_eq!(summary["text"], "Summary: alice@example.invalid");

    assert_eq!(
        daemon.request(
            json!({"version":1,"op":"restore","session_id":"run-a","text":"<deadbeef:Email_999>"})
        )["error"],
        "UnknownToken"
    );
    assert_eq!(
        daemon.request(json!({"version":1,"op":"close","session_id":"run-a"}))["op"],
        "close"
    );
    assert_eq!(
        daemon.request(json!({"version":1,"op":"restore","session_id":"run-a","text":token}))
            ["error"],
        "SessionMissing"
    );
}

#[test]
fn failed_legacy_clean_keeps_the_live_session_at_capacity() {
    let (dir, policy) = policy();
    let path = dir.path().join("audit.db");
    let mut daemon = Daemon::start_with_args(
        &policy,
        &["--session-cap", "1", "--audit-db", path.to_str().unwrap()],
    );
    daemon.request(json!({"version":1,"op":"open","session_id":"run"}));
    let first = daemon.request(
        json!({"version":1,"op":"clean","session_id":"run","text":"first@example.invalid"}),
    );
    assert_ne!(first["clean_text"], "first@example.invalid");
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail BEFORE INSERT ON redaction_log
        WHEN NEW.source != 'daemon.session_eviction' BEGIN SELECT RAISE(ABORT, 'test'); END;",
    )
    .unwrap();
    let request = json!({"session_id":"new","text":"second@example.invalid"});
    assert_eq!(daemon.request(request.clone())["error"], "Pipeline");
    db.execute_batch("DROP TRIGGER fail").unwrap();
    let restore = json!({"version":1,"op":"restore","session_id":"run","text":first["clean_text"]});
    assert_eq!(
        daemon.request(restore.clone())["text"],
        "first@example.invalid"
    );
    assert!(daemon.request(request)["clean_text"].is_string());
    assert_eq!(daemon.request(restore)["error"], "SessionMissing");
}

#[test]
fn interrupted_session_cannot_restore_after_restart() {
    let (_dir, policy) = policy();
    let token = {
        let mut daemon = Daemon::start(&policy);
        daemon.request(json!({"version":1,"op":"open","session_id":"run-a"}));
        let clean = daemon.request(
            json!({"version":1,"op":"clean","session_id":"run-a","text":"alice@example.invalid"}),
        );
        clean["clean_text"].as_str().unwrap().to_owned()
    };
    let mut restarted = Daemon::start(&policy);
    assert_eq!(
        restarted.request(json!({"version":1,"op":"restore","session_id":"run-a","text":token}))
            ["error"],
        "SessionMissing"
    );
}

#[test]
fn v1_restore_refuses_malformed_token_spellings() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    daemon.request(json!({"version":1,"op":"open","session_id":"run-a"}));
    let token = daemon.request(
        json!({"version":1,"op":"clean","session_id":"run-a","text":"alice@example.invalid"}),
    )["clean_text"]
        .as_str()
        .unwrap()
        .to_owned();
    for bad in [
        "<deadbeef:Email_>",
        "<Name_>",
        "<Custom:family:tenant-document_>",
    ] {
        let rejected = daemon.request(
            json!({"version":1,"op":"restore","session_id":"run-a","text":format!("{token} {bad}")}),
        );
        assert_eq!(rejected["error"], "UnknownToken", "{bad}: {rejected}");
        assert!(rejected.get("text").is_none(), "{bad}: {rejected}");
    }
}

#[test]
fn restore_rejects_tokens_from_another_live_session_without_partial_output() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    for session_id in ["run-a", "run-b"] {
        assert_eq!(
            daemon.request(json!({"version":1,"op":"open","session_id":session_id}))["op"],
            "open"
        );
    }
    let a = "alice@example.invalid";
    let b = "bob@example.invalid";
    let a_token = daemon.request(json!({"version":1,"op":"clean","session_id":"run-a","text":a}))
        ["clean_text"]
        .as_str()
        .unwrap()
        .to_owned();
    let b_token = daemon.request(json!({"version":1,"op":"clean","session_id":"run-b","text":b}))
        ["clean_text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(a_token, a);
    assert_ne!(b_token, b);
    assert_ne!(a_token, b_token);

    for (session_id, own_token, foreign_token, original) in [
        ("run-a", &a_token, &b_token, a),
        ("run-b", &b_token, &a_token, b),
    ] {
        let own = daemon
            .request(json!({"version":1,"op":"restore","session_id":session_id,"text":own_token}));
        assert_eq!(own["text"], original);
        for text in [
            foreign_token.to_string(),
            format!("{own_token} {foreign_token}"),
        ] {
            let rejected = daemon
                .request(json!({"version":1,"op":"restore","session_id":session_id,"text":text}));
            assert_eq!(rejected["version"], 1);
            assert_eq!(rejected["error"], "UnknownToken");
            assert!(
                rejected.get("text").is_none(),
                "restore returned output: {rejected}"
            );
        }
    }
}

#[test]
fn invalid_v1_request_shapes_return_versioned_protocol_errors() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    for request in [
        json!({"version":1,"op":"restore","session_id":"","text":"x"}),
        json!({"version":1,"op":"restore","session_id":"run-a"}),
        json!({"version":1,"op":"restore","session_id":"run-a","text":null}),
        json!({"version":1,"op":"restore","session_id":"run-a","text":42}),
        json!({"version":1,"op":42,"session_id":"run-a","text":"x"}),
    ] {
        let response = daemon.request(request);
        assert_eq!(response["version"], 1);
        assert!(response["session_id"].is_null());
        assert_eq!(response["error"], "ProtocolInvalid");
        assert!(response.get("text").is_none());
    }
}

#[test]
fn rejected_requests_never_echo_fictional_pii_session_ids() {
    let (dir, policy) = policy();
    let audit_db = dir.path().join("audit.db");
    let mut child = Command::new(assert_cmd::cargo::cargo_bin("gaze"))
        .args([
            "daemon",
            "--policy",
            policy.to_str().unwrap(),
            "--audit-db",
            audit_db.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let legacy_id = "alice@example.invalid";
    let v1_id = "bob@example.invalid";
    let cases = [
        (
            json!({"session_id":legacy_id,"text":42}),
            None,
            "JsonMalformed",
        ),
        (json!({"session_id":legacy_id}), None, "JsonMalformed"),
        (
            json!({"session_id":legacy_id,"text":null}),
            None,
            "JsonMalformed",
        ),
        (
            json!({"version":1,"op":"restore","session_id":v1_id,"text":42}),
            Some(1),
            "ProtocolInvalid",
        ),
        (
            json!({"version":1,"op":42,"session_id":v1_id,"text":"x"}),
            Some(1),
            "ProtocolInvalid",
        ),
        (
            json!({"version":1,"op":"unknown","session_id":v1_id}),
            Some(1),
            "ProtocolInvalid",
        ),
        (
            json!({"version":1,"op":"clean","session_id":v1_id,"text":"x"}),
            Some(1),
            "SessionMissing",
        ),
        (
            json!({"version":1,"op":"restore","session_id":v1_id,"text":"x"}),
            Some(1),
            "SessionMissing",
        ),
        (
            json!({"version":1,"op":"close","session_id":v1_id}),
            Some(1),
            "SessionMissing",
        ),
        (
            json!({"version":3,"op":"restore","session_id":v1_id,"text":"x"}),
            Some(3),
            "ProtocolVersion",
        ),
    ];
    {
        let mut stdin = child.stdin.take().unwrap();
        for (request, _, _) in &cases {
            writeln!(stdin, "{request}").unwrap();
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let frames = stdout.lines().collect::<Vec<_>>();
    assert_eq!(frames.len(), cases.len());
    for (frame, (_, version, error)) in frames.iter().zip(cases) {
        let response: Value = serde_json::from_str(frame).unwrap();
        assert_eq!(response["error"], error);
        assert!(response["session_id"].is_null());
        match version {
            Some(version) => assert_eq!(response["version"], version),
            None => {
                assert_eq!(
                    *frame,
                    "{\"session_id\":null,\"error\":\"JsonMalformed\",\"detail\":\"malformed JSON line\"}"
                );
            }
        }
        assert!(!frame.contains(legacy_id) && !frame.contains(v1_id));
        assert!(response.get("text").is_none());
        assert!(response.get("clean_text").is_none());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(legacy_id) && !stderr.contains(v1_id));
    let audit = rusqlite::Connection::open(&audit_db).unwrap();
    let rows: i64 = audit
        .query_row("SELECT count(*) FROM redaction_log", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0, "rejected requests must not create audit rows");
    let audit_bytes = fs::read(&audit_db).unwrap();
    for id in [legacy_id, v1_id] {
        assert!(!audit_bytes
            .windows(id.len())
            .any(|window| window == id.as_bytes()));
    }
}

#[test]
fn context_protects_this_turn_and_matched_values_propagate_without_retaining_unused_values() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    daemon.request(json!({"version":1,"op":"open","session_id":"context-run"}));
    let name = "Zelmora Quentrix";
    let unused = "Velmora Xantrix";
    let text = format!("Handle {name} now.");
    let before =
        daemon.request(json!({"version":1,"op":"clean","session_id":"context-run","text":text}));
    assert_eq!(
        before["clean_text"], text,
        "fixture must evade ordinary rules"
    );
    let protected = daemon.request(json!({"version":1,"op":"clean","session_id":"context-run","text":text,
        "context":{"record":{"full_name":name,"last_name":unused},"fields":{"private_marker":"context-only-marker"}}}));
    let clean = protected["clean_text"].as_str().unwrap();
    assert!(!clean.contains(name), "context value leaked");
    assert_eq!(protected["manifest"].as_array().unwrap().len(), 1);
    assert!(protected.get("context").is_none());
    assert!(protected.get("session_blob").is_none());
    for raw in [name, unused, "private_marker", "context-only-marker"] {
        assert!(!protected.to_string().contains(raw));
    }
    assert_eq!(
        daemon.request(json!({"version":1,"op":"restore","session_id":"context-run","text":clean}))
            ["text"],
        text
    );
    let later =
        daemon.request(json!({"version":1,"op":"clean","session_id":"context-run","text":text}));
    assert_eq!(
        later["clean_text"], clean,
        "caller-asserted rule evidence must propagate"
    );
    let unobserved =
        daemon.request(json!({"version":1,"op":"clean","session_id":"context-run","text":unused}));
    assert_eq!(
        unobserved["clean_text"], unused,
        "unused context must not persist"
    );
    let other = daemon.request(json!({"session_id":"other-run","text":text}));
    assert_eq!(other["clean_text"], text, "context must not cross sessions");
    let legacy = daemon.request(
        json!({"session_id":"legacy-context","text":name,"context":{"record":{"full_name":name}}}),
    );
    assert!(!legacy["clean_text"].as_str().unwrap().contains(name));
}

#[test]
fn invalid_context_fails_closed_without_creating_or_changing_sessions() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    let name = "Zelmora Quentrix";
    for context in [
        json!(null),
        json!(42),
        json!([]),
        json!("private-context-value"),
        json!({"record":{"private_field_name":name}}),
        json!({"record":{"full_name":"X".repeat(257)}}),
        json!({"fields":{"private_field_name":"X".repeat(4 * 1024 * 1024)}}),
    ] {
        let response = daemon.request(json!({"session_id":"invalid-context","text":"alice@example.invalid","context":context}));
        assert_eq!(response["error"], "PolicyConfig");
        assert!(response["session_id"].is_null());
        assert!(response.get("clean_text").is_none());
        assert!(response.get("tokens").is_none());
        for private in [name, "private_field_name", "private-context-value"] {
            assert!(!response.to_string().contains(private));
        }
        assert_eq!(
            daemon.request(json!({"version":1,"op":"open","session_id":"invalid-context"}))["op"],
            "open"
        );
        let unchanged = daemon
            .request(json!({"version":1,"op":"clean","session_id":"invalid-context","text":name}));
        assert_eq!(unchanged["clean_text"], name);
        assert_eq!(unchanged["tokens"], json!([]));
        daemon.request(json!({"version":1,"op":"close","session_id":"invalid-context"}));
    }
    daemon.request(json!({"version":1,"op":"open","session_id":"existing"}));
    let original = daemon.request(
        json!({"version":1,"op":"clean","session_id":"existing","text":"alice@example.invalid"}),
    );
    let rejected = daemon.request(json!({"version":1,"op":"clean","session_id":"existing","text":"bob@example.invalid","context":{"record":{"full_name":42}}}));
    assert_eq!(rejected["error"], "PolicyConfig");
    let after = daemon
        .request(json!({"version":1,"op":"clean","session_id":"existing","text":"ordinary text"}));
    assert_eq!(after["tokens"], original["tokens"]);
}

#[test]
fn context_envelope_never_reaches_protocol_diagnostics_or_audit() {
    let (dir, policy) = policy();
    let audit_db = dir.path().join("context-audit.db");
    let name = "Zelmora Quentrix";
    let marker = "private-envelope-marker";
    let requests = [
        json!({"session_id":"safe-run","text":name,"context":{"record":{"full_name":name},"fields":{"private_field_name":marker}}}),
        json!({"session_id":"safe-run","text":"ignored text","context":{"record":{"private_field_name":marker}}}),
    ];
    let mut child = Command::new(assert_cmd::cargo::cargo_bin("gaze"))
        .args([
            "daemon",
            "--policy",
            policy.to_str().unwrap(),
            "--audit-db",
            audit_db.to_str().unwrap(),
        ])
        .env("RUST_LOG", "trace")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for request in requests {
            writeln!(stdin, "{request}").unwrap();
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let responses: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(responses.len(), 2);
    assert_ne!(responses[0]["clean_text"], name);
    assert_eq!(responses[1]["error"], "PolicyConfig");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let audit = fs::read(&audit_db).unwrap();
    for private in [name, marker, "private_field_name", "full_name"] {
        assert!(!stdout.contains(private));
        assert!(!stderr.contains(private));
        assert!(!audit
            .windows(private.len())
            .any(|bytes| bytes == private.as_bytes()));
    }
    let audit = rusqlite::Connection::open(audit_db).unwrap();
    let rows: i64 = audit
        .query_row("SELECT count(*) FROM redaction_log", [], |row| row.get(0))
        .unwrap();
    assert!(
        rows > 0,
        "successful context protection must retain normal audit metadata"
    );
}

#[test]
fn context_preserves_raw_duplicate_and_encoded_size_checks() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    for raw_context in [
        r#"{"record":{"full_name":"Zelmora Quentrix","full_name":"Velmora Xantrix"}}"#.to_string(),
        format!(
            "{{{}\"record\":{{\"full_name\":\"Zelmora Quentrix\"}}}}",
            " ".repeat(4 * 1024 * 1024)
        ),
    ] {
        let response = daemon.request_raw(&format!(
            r#"{{"session_id":"raw-context","text":"Zelmora Quentrix","context":{raw_context}}}"#
        ));
        assert_eq!(response["error"], "PolicyConfig");
        assert!(response.get("clean_text").is_none());
    }
}

fn clean_with_context(policy: &std::path::Path, raw_context: &str) -> std::process::Output {
    let dir = tempdir().unwrap();
    let context = dir.path().join("context.json");
    fs::write(&context, raw_context).unwrap();
    let mut child = Command::new(assert_cmd::cargo::cargo_bin("gaze"))
        .arg("clean")
        .arg("--policy")
        .arg(policy)
        .arg("--context-json")
        .arg(context)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Zelmora Quentrix")
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn context_positional_arrays_report_object_migration_without_echoing_values() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    for count in 0..=6 {
        let mut fields = vec!["{}"; count];
        if count >= 4 {
            fields[3] = r#"{"full_name":"Zelmora Quentrix"}"#;
        }
        let context = format!("[{}]", fields.join(","));
        let output = clean_with_context(&policy, &context);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"], "PolicyConfig");
        let detail = error["detail"].as_str().unwrap();
        assert!(detail.contains("use a JSON object"), "{error}");
        assert!(detail.contains(r#"{"record":{"full_name":"..."}}"#));
        assert!(!detail.contains("Zelmora Quentrix"));
        let response = daemon.request_raw(&format!(
            r#"{{"session_id":"array-context","text":"Zelmora Quentrix","context":{context}}}"#
        ));
        assert_eq!(response["error"], error["error"]);
        assert_eq!(response["detail"], error["detail"]);
        assert!(response.get("clean_text").is_none());
    }
    let output = clean_with_context(&policy, r#"{"record":{"full_name":"Zelmora Quentrix"}}"#);
    assert!(output.status.success(), "{:?}", output.stderr);
    let cleaned: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!cleaned["clean_text"]
        .as_str()
        .unwrap()
        .contains("Zelmora Quentrix"));
}

fn nested_fields_context(depth: usize) -> String {
    format!(
        r#"{{"fields":{{"private":{}0{}}}}}"#,
        "[".repeat(depth),
        "]".repeat(depth)
    )
}

#[test]
fn context_depth_accepted_by_clean_is_accepted_by_daemon() {
    let (_dir, policy) = policy();
    let context = nested_fields_context(125);
    let output = clean_with_context(&policy, &context);
    assert!(output.status.success(), "{:?}", output.stderr);
    let mut daemon = Daemon::start(&policy);
    daemon.request(json!({"version":1,"op":"open","session_id":"depth"}));
    for versioned in [true, false] {
        let prefix = if versioned {
            r#""version":1,"op":"clean","#
        } else {
            ""
        };
        let response = daemon.request_raw(&format!(
            r#"{{{prefix}"session_id":"depth","text":"Zelmora Quentrix","context":{context}}}"#
        ));
        assert_eq!(response["clean_text"], "Zelmora Quentrix", "{response}");
        if versioned {
            assert_eq!(response["version"], 1);
        }
    }
}

#[test]
fn context_depth_rejected_by_clean_has_same_versioned_policy_error_in_daemon() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    daemon.request(json!({"version":1,"op":"open","session_id":"depth"}));
    for depth in [126, 127, 256] {
        let context = nested_fields_context(depth);
        let output = clean_with_context(&policy, &context);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"], "PolicyConfig");
        let response = daemon.request_raw(&format!(
            r#"{{"version":1,"op":"clean","session_id":"depth","text":"Zelmora Quentrix","context":{context}}}"#
        ));
        assert_eq!(response["version"], 1, "{response}");
        assert_eq!(response["error"], error["error"]);
        assert_eq!(response["detail"], error["detail"]);
        assert!(response.get("clean_text").is_none());
    }
    let malformed = daemon
        .request_raw(r#"{"version":1,"op":"clean","session_id":"depth","context":{"fields":[}}"#);
    assert_eq!(malformed["error"], "JsonMalformed");
    let response =
        daemon.request(json!({"version":1,"op":"clean","session_id":"depth","text":"ordinary"}));
    assert_eq!(response["clean_text"], "ordinary");
}

#[test]
fn context_is_rejected_on_non_clean_operations() {
    let (_dir, policy) = policy();
    let mut daemon = Daemon::start(&policy);
    daemon.request(json!({"version":1,"op":"open","session_id":"context-ops"}));
    for op in ["open", "restore", "close"] {
        let mut frame = json!({"version":1,"op":op,"session_id":"context-ops","context":{}});
        if op == "restore" {
            frame["text"] = json!("ordinary text");
        }
        assert_eq!(daemon.request(frame)["error"], "ProtocolInvalid");
    }
    assert_eq!(
        daemon.request(json!({"version":1,"op":"close","session_id":"context-ops"}))["op"],
        "close"
    );
}

#[test]
fn context_reuses_clean_dictionary_schema_and_refuses_nonreversible_record_policies() {
    let (dir, policy) = policy();
    let name = "Zelmora Quentrix";
    let mut daemon = Daemon::start(&policy);
    let response = daemon.request(json!({"session_id":"dictionary-context","text":name,
        "context":{"dictionaries":{"owner_names":{"terms":[name],"case_sensitive":true}},
        "class_map":{"owner_names":"name"}}}));
    assert!(!response["clean_text"].as_str().unwrap().contains(name));
    assert_eq!(response["tokens"][0]["class"], "Name");
    let preserve = dir.path().join("preserve.toml");
    fs::write(
        &preserve,
        fs::read_to_string(&policy).unwrap().replace(
            "class = \"name\"\naction = \"tokenize\"",
            "class = \"name\"\naction = \"preserve\"",
        ),
    )
    .unwrap();
    let mut daemon = Daemon::start(&preserve);
    let response = daemon.request(json!({"session_id":"refused-record","text":name,
        "context":{"record":{"full_name":name}}}));
    assert_eq!(response["error"], "PolicyConfig");
    assert!(response.get("clean_text").is_none());
    assert_eq!(
        daemon.request(json!({"version":1,"op":"open","session_id":"refused-record"}))["op"],
        "open"
    );
}

#[test]
fn context_requests_keep_resident_ner_and_its_learned_evidence_tier() {
    let (_dir, policy) = policy();
    fs::write(
        &policy,
        format!(
            "{}\n[ner]\nmodel_dir = \"__gaze_test_fixed_ner\"\n",
            fs::read_to_string(&policy).unwrap()
        ),
    )
    .unwrap();
    let mut daemon = Daemon::start(&policy);
    let first = daemon.request(json!({"session_id":"ner-context","text":"Alice Example"}));
    assert!(!first["clean_text"]
        .as_str()
        .unwrap()
        .contains("Alice Example"));
    let contextual = daemon.request(
        json!({"session_id":"ner-context","text":"Alice Example and Zelmora Quentrix",
        "context":{"record":{"full_name":"Zelmora Quentrix"}}}),
    );
    let cleaned = contextual["clean_text"].as_str().unwrap();
    assert!(!cleaned.contains("Alice Example"));
    assert!(!cleaned.contains("Zelmora Quentrix"));
    let later = daemon
        .request(json!({"session_id":"ner-context","text":"ALICE EXAMPLE and ZELMORA QUENTRIX"}));
    let cleaned = later["clean_text"].as_str().unwrap();
    assert!(
        cleaned.contains("ALICE EXAMPLE"),
        "learned evidence must not propagate"
    );
    assert!(
        !cleaned.contains("ZELMORA QUENTRIX"),
        "caller-known rule evidence must propagate"
    );
}

#[test]
fn normalized_context_terms_round_trip_and_propagate_in_daemon() {
    let (dir, path) = policy();
    let mut configured = fs::read_to_string(&path).unwrap();
    configured = configured.replace("action = \"preserve\"", "action = \"tokenize\"");
    fs::write(&path, configured).unwrap();
    let mut daemon = Daemon::start(&path);
    for (index, value) in ["Ｑx7Lm2Rt", "Qx\u{200b}7Lm2Rt"].into_iter().enumerate() {
        let id = format!("normalized-{index}");
        daemon.request(json!({"version":1,"op":"open","session_id":id}));
        let raw = format!("found {value} here");
        let protected = daemon.request(json!({"version":1,"op":"clean","session_id":id,"text":raw,"context":{"record":{"tag":value},"field_map":{"/tag":"custom:tag"},"record_match_kinds":{"custom:tag":["exact"]}}}));
        let clean = protected["clean_text"].as_str().expect("successful clean");
        assert!(
            clean.starts_with("found <"),
            "declared source bytes leaked: {clean:?}"
        );
        assert!(clean.ends_with("> here"));
        assert_eq!(
            daemon.request(json!({"version":1,"op":"restore","session_id":id,"text":clean}))
                ["text"],
            raw
        );
        let later = daemon.request(json!({"version":1,"op":"clean","session_id":id,"text":raw}));
        assert_eq!(later["clean_text"], clean);
    }
    drop(dir);
}
