//! Library-level proof that the `secrets` bundle is opt-in.
//!
//! `CorePipelineConfig::new()` is the default library adopter: it loads `core` and
//! tokenizes every class the loaded rulepacks declare. Re-adding `password.field` or
//! `security_token.anchored` to `embedded/core.toml` turns the default case RED.

use gaze::{CleanDocument, LocaleTag, RawDocument, Rulepack, RulepackSource, Scope, Session};
use gaze_assembly::CorePipelineConfig;
use gaze_recognizers::embedded;

const AWS_KEY: &str = "AKIAIOSFODNN7EXAMPLE";
const PASSWORD: &str = "synthetic-credential-value";

fn input() -> String {
    format!("rotate {AWS_KEY} today\npassword: {PASSWORD}\n")
}

fn clean(config: CorePipelineConfig) -> String {
    let core = config.build().expect("pipeline");
    let session = Session::new(Scope::Ephemeral).expect("session");
    let (clean, _, _) = core
        .pipeline()
        .clean_with_safety_net(&session, RawDocument::Text(input()), &[LocaleTag::Global])
        .expect("clean");
    let CleanDocument::Text(clean) = clean else {
        panic!("expected text")
    };
    clean
}

#[test]
fn default_core_pipeline_emits_no_credential_tokens() {
    assert_eq!(clean(CorePipelineConfig::new()), input());
}

#[test]
fn secrets_opt_in_tokenizes_both_credentials() {
    let cleaned = clean(CorePipelineConfig::new().with_bundled_rulepack("secrets"));
    assert!(!cleaned.contains(AWS_KEY), "{cleaned:?}");
    assert!(!cleaned.contains(PASSWORD), "{cleaned:?}");
    assert!(cleaned.contains(":security_token_"), "{cleaned:?}");
    assert!(cleaned.contains(":password_"), "{cleaned:?}");
}

#[test]
fn embedded_secrets_rulepack_carries_only_the_credential_recognizers() {
    let secrets = embedded("secrets").expect("secrets rulepack");
    let rulepack = Rulepack::parse_bundled(secrets).expect("valid secrets");

    let ids = rulepack
        .recognizers
        .iter()
        .map(|recognizer| recognizer.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        [
            "security_token.anchored",
            "password.field",
            "password.hash",
            "password.code",
            "security_token.code",
            "security_token.bare",
            "security_token.pem",
            "password.prose",
            "security_token.prose",
            "security_token.pem_base64",
        ]
    );
    let core = Rulepack::load(RulepackSource::Embedded(embedded("core").expect("core")))
        .expect("valid core");
    assert!(core.recognizers.iter().all(|recognizer| !matches!(
        recognizer.id.as_str(),
        "security_token.anchored"
            | "security_token.code"
            | "security_token.bare"
            | "security_token.pem"
            | "security_token.prose"
            | "security_token.pem_base64"
            | "password.prose"
            | "password.field"
            | "password.hash"
            | "password.code"
            | "username.field"
    )));
}
