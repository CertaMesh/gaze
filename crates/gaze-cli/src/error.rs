use clap::ValueEnum;
use serde::Serialize;

/// The CLI reports only the fields selected by `diagnostic`, never the raw error.
#[derive(Debug)]
pub(crate) enum CliError {
    StdinParse,
    EmptyInput,
    InputTooLarge,
    InvalidEncoding,
    EvalSchema,
    EvalSchemaLine {
        line: usize,
    },
    EvalSchemaLocation {
        line: usize,
        column: usize,
    },
    PolicyConfig,
    PolicyConfigDetail(String),
    PolicySchemaUnsupported {
        found: String,
        supported: &'static str,
    },
    SafetyNetConfigDetail(String),
    /// Nym policy or bundle configuration errors are setup failures (exit 2).
    SafetyNetPolicyConfigDetail(String),
    SafetyNetUsageDetail(String),
    SafetyNetFailure {
        variant: &'static str,
    },
    // Only `gaze setup` builds this; keep the closed variant set stable without it.
    #[cfg_attr(not(feature = "setup"), allow(dead_code))]
    SetupDetail(String),
    /// Pinned-artifact contract violation: a safety-net backend was requested
    /// but its required artifact (e.g. `SHA256SUMS`) is missing on disk. Exit
    /// code 2 (config-level error). Axis-1 fail-closed: never silent-disable.
    #[allow(dead_code)]
    SafetyNetArtifactMissing {
        backend: &'static str,
        path: String,
    },
    AuditPurgeIso8601 {
        input: String,
    },
    UnknownToken {
        token: String,
    },
    InvalidSignature,
    InvalidBlobVersion,
    BlobExpired,
    Pipeline,
    Io,
    PolicyOpen,
    /// The policy exists but this account may not read it; the detail names the file and the
    /// chmod/chown fix. Same `PolicyOpen` variant name and exit code as a missing policy.
    PolicyOpenDetail(String),
    /// A `clean --session-out` or `restore --session-file` path is missing,
    /// already exists, cannot be read or written securely, or is not a session file.
    /// Includes unsupported owner-only creation and ACL verification failures.
    /// Signature, version and expiry failures keep their own variants.
    SessionFile(String),
    /// `gaze index ingest` has no pinned NER bundle to detect prose names and organizations.
    #[cfg(feature = "index")]
    IndexNerModelMissing(String),
    #[cfg(feature = "document")]
    DocumentDetail(String),
    #[cfg(feature = "mcp")]
    McpDetail(String),
    #[cfg(feature = "proxy")]
    ProxyDetail(String),
    /// A confirmed sensitive value has no safe reversible rendering, so nothing was written.
    /// Exit code 8 is the public contract. Only the closed reason reaches stderr.
    Untransformable {
        reason: gaze_types::UntransformableReason,
    },
    /// The safety-net fallback refused a residual it could not tokenize (the default `refuse`,
    /// or `strict`), so nothing was written. Exit code 3; only the closed code reaches stderr.
    SafetyNetFallback {
        reason: gaze_types::FallbackReason,
    },
}

/// The closed `safety_net_fallback_*` code for a fallback refusal, the same spelling the
/// benchmark records.
pub(crate) fn safety_net_fallback_code(reason: gaze_types::FallbackReason) -> &'static str {
    match reason {
        gaze_types::FallbackReason::OverlapConflict => "safety_net_fallback_overlap_conflict",
        gaze_types::FallbackReason::ValidatorVeto => "safety_net_fallback_validator_veto",
        gaze_types::FallbackReason::AnchorMissing => "safety_net_fallback_anchor_missing",
        gaze_types::FallbackReason::ResidualSuspect => "safety_net_fallback_residual_suspect",
        _ => "safety_net_fallback",
    }
}

// Only this projection is serializable. Adding an error requires an explicit
// choice of exit status and which fields may leave the process.
#[derive(Serialize)]
struct Diagnostic<'a> {
    error: &'static str,
    exit: u8,
    #[serde(flatten)]
    fields: Fields<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Fields<'a> {
    Bare {},
    Line {
        line: usize,
    },
    Location {
        line: usize,
        column: usize,
    },
    Schema {
        found: &'a str,
        supported: &'static str,
    },
    Detail {
        detail: &'a str,
    },
    Input {
        input: &'a str,
    },
    Token {
        token: &'a str,
    },
    Reason {
        reason: &'static str,
    },
    Variant {
        variant: &'static str,
    },
    Artifact {
        backend: &'static str,
        path: &'a str,
    },
}

impl CliError {
    fn diagnostic(&self) -> Diagnostic<'_> {
        use Fields::*;
        let (error, exit, fields) = match self {
            Self::StdinParse => ("StdinParse", 1, Bare {}),
            Self::EmptyInput => ("EmptyInput", 1, Bare {}),
            Self::InputTooLarge => ("InputTooLarge", 1, Bare {}),
            Self::InvalidEncoding => ("InvalidEncoding", 1, Bare {}),
            Self::EvalSchema => ("EvalSchema", 1, Bare {}),
            Self::EvalSchemaLine { line } => ("EvalSchema", 1, Line { line: *line }),
            Self::EvalSchemaLocation { line, column } => (
                "EvalSchema",
                1,
                Location {
                    line: *line,
                    column: *column,
                },
            ),
            Self::PolicyConfig => ("PolicyConfig", 2, Bare {}),
            Self::PolicyConfigDetail(detail) => ("PolicyConfig", 2, Detail { detail }),
            Self::PolicySchemaUnsupported { found, supported } => {
                ("PolicySchemaUnsupported", 2, Schema { found, supported })
            }
            Self::SafetyNetConfigDetail(detail) => ("SafetyNetConfig", 3, Detail { detail }),
            Self::SafetyNetPolicyConfigDetail(detail) => ("SafetyNetConfig", 2, Detail { detail }),
            Self::SafetyNetUsageDetail(detail) => ("SafetyNetUsage", 2, Detail { detail }),
            Self::SafetyNetFailure { variant } => ("SafetyNet", 3, Variant { variant }),
            Self::SetupDetail(detail) => ("Setup", 2, Detail { detail }),
            Self::SafetyNetArtifactMissing { backend, path } => {
                ("SafetyNetArtifactMissing", 2, Artifact { backend, path })
            }
            Self::AuditPurgeIso8601 { input } => ("AuditPurgeIso8601", 2, Input { input }),
            Self::UnknownToken { token } => ("UnknownToken", 3, Token { token }),
            Self::InvalidSignature => ("InvalidSignature", 3, Bare {}),
            Self::InvalidBlobVersion => ("InvalidBlobVersion", 3, Bare {}),
            Self::BlobExpired => ("BlobExpired", 3, Bare {}),
            Self::Pipeline => ("Pipeline", 3, Bare {}),
            Self::Io => ("Io", 4, Bare {}),
            Self::PolicyOpen => ("PolicyOpen", 4, Bare {}),
            Self::PolicyOpenDetail(detail) => ("PolicyOpen", 4, Detail { detail }),
            Self::SessionFile(detail) => ("SessionFile", 4, Detail { detail }),
            #[cfg(feature = "index")]
            Self::IndexNerModelMissing(detail) => ("IndexNerModelMissing", 2, Detail { detail }),
            #[cfg(feature = "document")]
            Self::DocumentDetail(detail) => ("Document", 5, Detail { detail }),
            #[cfg(feature = "mcp")]
            Self::McpDetail(detail) => ("Mcp", 6, Detail { detail }),
            #[cfg(feature = "proxy")]
            Self::ProxyDetail(detail) => ("Proxy", 7, Detail { detail }),
            Self::Untransformable { reason } => (
                "Untransformable",
                8,
                Reason {
                    reason: reason.as_str(),
                },
            ),
            Self::SafetyNetFallback { reason } => (
                "SafetyNetFallback",
                3,
                Reason {
                    reason: safety_net_fallback_code(*reason),
                },
            ),
        };
        Diagnostic {
            error,
            exit,
            fields,
        }
    }

    pub(crate) fn exit_code(&self) -> u8 {
        self.diagnostic().exit
    }

    pub(crate) fn emit_stderr(&self) {
        eprintln!("{}", self.stderr_line());
    }

    fn stderr_line(&self) -> String {
        serde_json::to_string(&self.diagnostic())
            .expect("diagnostics contain only strings and integers")
    }
}

#[derive(ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RestoreMode {
    Strict,
    Tolerant,
}

#[derive(Serialize)]
pub(crate) struct RestoreWarning {
    pub(crate) variant: String,
    pub(crate) token: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaze_types::UntransformableReason;

    #[test]
    fn untransformable_is_exit_eight_with_only_the_closed_reason() {
        for reason in [
            UntransformableReason::JsonNumberNoTextOnlyPath,
            UntransformableReason::EncodedCarrier,
            UntransformableReason::NoSafeRendering,
            UntransformableReason::CallerValueTooShort,
        ] {
            let error = CliError::Untransformable { reason };
            assert_eq!(error.exit_code(), 8);
            let line = error.stderr_line();
            assert_eq!(
                line,
                format!(
                    r#"{{"error":"Untransformable","exit":8,"reason":"{}"}}"#,
                    reason.as_str()
                )
            );
            serde_json::from_str::<serde_json::Value>(&line).expect("stderr line is JSON");
        }
    }

    #[test]
    fn every_fallback_reason_has_its_own_closed_code() {
        for reason in [
            gaze_types::FallbackReason::OverlapConflict,
            gaze_types::FallbackReason::ValidatorVeto,
            gaze_types::FallbackReason::AnchorMissing,
            gaze_types::FallbackReason::ResidualSuspect,
        ] {
            assert_eq!(
                safety_net_fallback_code(reason),
                format!("safety_net_fallback_{}", reason.as_str())
            );
        }
    }

    #[test]
    fn stderr_line_keeps_existing_error_bytes() {
        let cases = [
            (CliError::Pipeline, r#"{"error":"Pipeline","exit":3}"#),
            (
                CliError::SafetyNetFallback {
                    reason: gaze_types::FallbackReason::OverlapConflict,
                },
                r#"{"error":"SafetyNetFallback","exit":3,"reason":"safety_net_fallback_overlap_conflict"}"#,
            ),
            (
                CliError::PolicyConfig,
                r#"{"error":"PolicyConfig","exit":2}"#,
            ),
            (
                CliError::PolicyConfigDetail("bad \"key\"".to_string()),
                r#"{"error":"PolicyConfig","exit":2,"detail":"bad \"key\""}"#,
            ),
            (
                CliError::EvalSchemaLocation { line: 3, column: 7 },
                r#"{"error":"EvalSchema","exit":1,"line":3,"column":7}"#,
            ),
            (
                CliError::UnknownToken {
                    token: "<Email_1>".to_string(),
                },
                r#"{"error":"UnknownToken","exit":3,"token":"<Email_1>"}"#,
            ),
            (
                CliError::SafetyNetFailure { variant: "Timeout" },
                r#"{"error":"SafetyNet","exit":3,"variant":"Timeout"}"#,
            ),
            (
                CliError::SafetyNetPolicyConfigDetail("bad policy".into()),
                r#"{"error":"SafetyNetConfig","exit":2,"detail":"bad policy"}"#,
            ),
            (
                CliError::SafetyNetConfigDetail("bad runtime".into()),
                r#"{"error":"SafetyNetConfig","exit":3,"detail":"bad runtime"}"#,
            ),
            (
                CliError::EvalSchemaLine { line: 2 },
                r#"{"error":"EvalSchema","exit":1,"line":2}"#,
            ),
            (
                CliError::PolicySchemaUnsupported {
                    found: "v3".into(),
                    supported: "v2",
                },
                r#"{"error":"PolicySchemaUnsupported","exit":2,"found":"v3","supported":"v2"}"#,
            ),
            (
                CliError::SafetyNetArtifactMissing {
                    backend: "nym",
                    path: "a\nb".into(),
                },
                r#"{"error":"SafetyNetArtifactMissing","exit":2,"backend":"nym","path":"a\nb"}"#,
            ),
            (
                CliError::AuditPurgeIso8601 {
                    input: "bad".into(),
                },
                r#"{"error":"AuditPurgeIso8601","exit":2,"input":"bad"}"#,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.stderr_line(), expected);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(expected).unwrap()["exit"],
                error.exit_code()
            );
        }
    }
}
