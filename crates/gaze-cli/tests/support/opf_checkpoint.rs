// A stand-in OPF checkpoint for tests that drive the CLI with a mock `opf` command.
//
// The CLI verifies the checkpoint bundle digest before it starts `opf`. The `gaze` binary only
// accepts the pinned upstream checkpoint, whatever features it was built with. Tests that need a
// stand-in run `gaze-opf-fixture`, a test-only executable built from the same source with the
// `opf-test-fixture` feature, which reads the stand-in's digest from
// `OPF_CHECKPOINT_DIGEST_ENV`; the files are still read, hashed and compared.

#![allow(dead_code)]

use std::path::Path;

use sha2::{Digest, Sha256};

pub const OPF_CHECKPOINT_DIGEST_ENV: &str = "GAZE_TEST_OPF_CHECKPOINT_BUNDLE_SHA256";

/// Path of the test-only CLI executable that accepts the stand-in digest.
pub fn opf_fixture_bin() -> std::path::PathBuf {
    assert_cmd::cargo::cargo_bin("gaze-opf-fixture")
}

/// The artifacts `REQUIRED_OPF_ARTIFACTS` names, in its order.
const ARTIFACTS: &[(&str, &[u8])] = &[
    ("config.json", b"{}"),
    ("dtypes.json", b"{}"),
    ("model.safetensors", b"stand-in weights"),
    ("viterbi_calibration.json", b"{}"),
];

/// Writes the stand-in artifacts into `dir`, which already exists with mode 0700.
pub fn write_opf_checkpoint_artifacts(dir: &Path) {
    for (name, bytes) in ARTIFACTS {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

/// Bundle digest of the stand-in: SHA-256 over one `<sha256>  <file>` line per artifact.
pub fn opf_checkpoint_digest() -> String {
    let manifest: String = ARTIFACTS
        .iter()
        .map(|(name, bytes)| format!("{}  {name}\n", hex(&Sha256::digest(bytes))))
        .collect();
    hex(&Sha256::digest(manifest.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
