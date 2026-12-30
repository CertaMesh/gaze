#![cfg(feature = "document")]

use assert_cmd::Command;
use serde_json::Value;
use tempfile::tempdir;

fn fixture_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace crates dir")
        .join("gaze-document")
        .join("testdata")
        .join("synthetic_image.png")
}

fn backend_missing(stderr: &str) -> bool {
    let pdfium_missing = stderr.contains("pdfium dynamic library not found");
    assert!(
        !pdfium_missing || std::env::var_os("GAZE_PDFIUM_REQUIRED").is_none(),
        "GAZE_PDFIUM_REQUIRED is set, but: {stderr}"
    );
    pdfium_missing || stderr.contains("tesseract binary not found")
}

fn run_document_clean(args: &[String]) -> Option<Value> {
    let output = Command::cargo_bin("gaze")
        .expect("gaze binary")
        .arg("document")
        .arg("clean")
        .args(args)
        .output()
        .expect("run gaze document clean");

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if backend_missing(&stderr) {
            eprintln!("SKIP: document backend missing: {stderr}");
            return None;
        }
        panic!(
            "gaze document clean failed: status={:?} stderr={stderr}",
            output.status
        );
    }

    Some(serde_json::from_slice(&output.stdout).expect("stdout is JSON"))
}

#[test]
fn cli_document_clean_split_out_writes_files_to_correct_dirs() {
    let tmp = tempdir().expect("tempdir");
    let input = fixture_path();
    let agent = tmp.path().join("agent-bundle");
    let owner = tmp.path().join("owner-vault");
    let args = vec![
        input.display().to_string(),
        "--agent-out".to_string(),
        agent.display().to_string(),
        "--owner-out".to_string(),
        owner.display().to_string(),
    ];

    let Some(summary) = run_document_clean(&args) else {
        return;
    };

    assert_eq!(summary["ok"], true);
    assert!(agent.join("clean.md").exists());
    assert!(agent.join("report.json").exists());
    assert!(!agent.join("manifest.json").exists());
    assert!(owner.join("manifest.json").exists());
    assert_eq!(dir_entry_names(&owner), ["manifest.json", "session.json"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ordinary = tmp.path().join("ordinary");
        std::fs::write(&ordinary, "").unwrap();
        let mode = |path: &std::path::Path| path.metadata().unwrap().permissions().mode();
        for path in [agent.join("clean.md"), agent.join("report.json")] {
            assert_eq!(mode(&path), mode(&ordinary), "{}", path.display());
        }
    }
}

#[test]
fn cli_document_clean_out_shorthand_creates_subdirs() {
    let tmp = tempdir().expect("tempdir");
    let input = fixture_path();
    let out = tmp.path().join("safe-bundle");
    let args = vec![
        input.display().to_string(),
        "--out".to_string(),
        out.display().to_string(),
    ];

    let Some(summary) = run_document_clean(&args) else {
        return;
    };

    assert_eq!(summary["ok"], true);
    assert!(out.join("agent").join("clean.md").exists());
    assert!(out.join("agent").join("report.json").exists());
    assert!(!out.join("agent").join("manifest.json").exists());
    assert!(out.join("owner").join("manifest.json").exists());
    assert_eq!(
        dir_entry_names(&out.join("owner")),
        ["manifest.json", "session.json"]
    );
}

fn dir_entry_names(path: &std::path::Path) -> Vec<String> {
    let mut names = std::fs::read_dir(path)
        .expect("read dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[cfg(unix)]
#[test]
fn pdf_owner_can_restore_the_exact_body_after_clean_exits() {
    check_bundle("synthetic_doc.pdf", None);
}

#[cfg(unix)]
#[test]
fn image_owner_can_restore_the_exact_body_after_clean_exits() {
    check_bundle("synthetic_image.png", None);
}

#[cfg(unix)]
#[test]
fn pdf_replaces_markdown_link() {
    check_bundle("synthetic_doc.pdf", Some("agent/clean.md"));
}

#[cfg(unix)]
#[test]
fn pdf_replaces_report_link() {
    check_bundle("synthetic_doc.pdf", Some("agent/report.json"));
}

#[cfg(unix)]
#[test]
fn pdf_replaces_manifest_link() {
    check_bundle("synthetic_doc.pdf", Some("owner/manifest.json"));
}

#[cfg(unix)]
fn check_bundle(fixture: &str, link: Option<&str>) {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempdir().unwrap();
    let session = tmp.path().join("owner/session.json");
    if let Some(link) = link {
        let path = tmp.path().join(link);
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&session, path).unwrap();
    }
    let input = fixture_path().with_file_name(fixture);
    if run_document_clean(&[
        input.display().to_string(),
        "--out".into(),
        tmp.path().display().to_string(),
    ])
    .is_none()
    {
        return;
    }
    let agent = tmp.path().join("agent");
    assert_eq!(dir_entry_names(&agent), ["clean.md", "report.json"]);
    for name in ["agent/clean.md", "agent/report.json", "owner/manifest.json"] {
        let path = tmp.path().join(name);
        assert!(path.symlink_metadata().unwrap().is_file(), "{name}");
        let contents = std::fs::read_to_string(path).unwrap();
        for private in [
            "Bill to:",
            "Jane Doe",
            "jane.doe@example.invalid",
            "+1-555-0142",
            "session_blob",
        ] {
            assert!(
                !contents.contains(private),
                "unexpected owner data in {name}"
            );
        }
    }
    let md = std::fs::read_to_string(agent.join("clean.md")).unwrap();
    let (_, body) = md.split_once("---\n\n").unwrap();
    assert!(body.contains(":Name_") && body.contains(":Custom:document_text_"));
    assert_eq!(
        session.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    Command::cargo_bin("gaze")
        .unwrap()
        .args(["restore", "--session-file"])
        .arg(&session)
        .write_stdin(body.as_bytes())
        .assert()
        .success()
        .stdout("Bill to: Jane Doe\nEmail: jane.doe@example.invalid\nPhone: +1-555-0142");

    // A second run would strand the tokens an agent already holds.
    let saved = std::fs::read(&session).unwrap();
    Command::cargo_bin("gaze")
        .unwrap()
        .args(["document", "clean"])
        .arg(&input)
        .arg("--out")
        .arg(tmp.path())
        .assert()
        .code(5);
    assert_eq!(std::fs::read(&session).unwrap(), saved);
    assert_eq!(std::fs::read_to_string(agent.join("clean.md")).unwrap(), md);
}

#[cfg(unix)]
#[test]
fn pdf_agent_files_hide_values_that_no_recognizer_matches() {
    let tmp = tempdir().unwrap();
    // Same length, so the PDF offsets stay valid. Without the recipient cue
    // the name is ordinary text to every recognizer.
    let mut pdf = std::fs::read(fixture_path().with_file_name("synthetic_doc.pdf")).unwrap();
    let cue = pdf.windows(8).position(|w| w == b"Bill to:").unwrap();
    pdf[cue..cue + 8].copy_from_slice(b"Patient:");
    let input = tmp.path().join("input.pdf");
    std::fs::write(&input, pdf).unwrap();
    let out = tmp.path().join("bundle");
    if run_document_clean(&[
        input.display().to_string(),
        "--out".into(),
        out.display().to_string(),
    ])
    .is_none()
    {
        return;
    }
    let read = |name: &str| std::fs::read_to_string(out.join(name)).unwrap();
    assert!(
        !read("owner/manifest.json").contains("\"Name\""),
        "the name must be unrecognized for this test"
    );
    for name in ["agent/clean.md", "agent/report.json"] {
        let contents = read(name);
        for private in [
            "Patient",
            "Jane",
            "Doe",
            "jane.doe",
            "example.invalid",
            "555-0142",
        ] {
            assert!(!contents.contains(private), "{name} shows source text");
        }
    }
}

#[cfg(unix)]
#[test]
fn pdf_failed_output_does_not_publish_a_session_through_an_agent_link() {
    let tmp = tempdir().unwrap();
    let session = tmp.path().join("owner/session.json");
    let report = tmp.path().join("agent/report.json");
    std::fs::create_dir_all(tmp.path().join("agent/clean.md")).unwrap();
    std::os::unix::fs::symlink(&session, &report).unwrap();
    let result = Command::cargo_bin("gaze")
        .unwrap()
        .args(["document", "clean"])
        .arg(fixture_path().with_file_name("synthetic_doc.pdf"))
        .arg("--out")
        .arg(tmp.path())
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&result.stderr);
    if backend_missing(&error) {
        eprintln!("SKIP: document backend missing: {error}");
        return;
    }
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(!report.exists() && !session.exists());
    assert!(error.contains("clean.md"), "{error}");
}
