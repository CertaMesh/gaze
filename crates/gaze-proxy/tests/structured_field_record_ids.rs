//! Labelled record IDs across real provider routes; loopback fixtures only, no provider calls.
//!
//! The bundled `field_labelled` rules protect labelled string leaves of structured carriers
//! and refuse labelled JSON numbers, typed, before anything is forwarded. A string whose whole
//! text strictly parses as one JSON object or array (OpenAI `arguments`, a JSON tool result)
//! carries its own fields and binds the same way. In prose, stock core recognizes generic
//! cues, while the calibrated adopter rule also accepts field-key spellings. Each route
//! runs with stock `core` alone and with the adopter rule.

#[path = "support/structured_record_ids.rs"]
mod record_ids;
mod support;

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use gaze::{CleanDocument, Scope, Session};
use gaze_assembly::CorePipelineConfig;
use gaze_proxy::adapters::{AnthropicAdapter, GeminiAdapter, OpenAiAdapter};
use gaze_proxy::{ProviderAdapter, ProxyConfig};
use reqwest::Client;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use url::Url;

#[derive(Clone, Copy, Debug)]
enum Provider {
    Anthropic,
    OpenAi,
    Gemini,
}

impl Provider {
    fn post(self, client: &Client, bind: std::net::SocketAddr) -> reqwest::RequestBuilder {
        let request = client.post(format!("http://{bind}{}", self.path()));
        if matches!(self, Self::Anthropic) {
            request
                .header("anthropic-version", "2023-06-01")
                .header("x-api-key", "synthetic-key")
        } else {
            request
        }
    }
    fn adapter(self, upstream: Url) -> Arc<dyn ProviderAdapter> {
        match self {
            Self::Anthropic => Arc::new(AnthropicAdapter::new(upstream)),
            Self::OpenAi => Arc::new(OpenAiAdapter::new(upstream)),
            Self::Gemini => Arc::new(GeminiAdapter::new(upstream)),
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Anthropic => "/v1/messages",
            Self::OpenAi => "/v1/chat/completions",
            Self::Gemini => "/v1beta/models/gemini-test:generateContent",
        }
    }

    fn response(self) -> Value {
        match self {
            Self::Anthropic => {
                json!({"id":"msg_test","type":"message","role":"assistant","model":"claude-test","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}})
            }
            Self::OpenAi => json!({"choices":[{"message":{"role":"assistant","content":"ok"}}]}),
            Self::Gemini => {
                json!({"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]}}]})
            }
        }
    }

    fn request(self, payload: Value, carrier: &str) -> Value {
        let text = payload
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| payload.to_string());
        match (self, carrier) {
            (Self::Anthropic, "call") => {
                json!({"model":"claude-test","max_tokens":16,"messages":[{"role":"user","content":"look up the record"},{"role":"assistant","content":[{"type":"tool_use","id":"toolu_synthetic","name":"lookup","input":payload}]}]})
            }
            (Self::Anthropic, "result-string" | "result-blocks") => {
                let content = if carrier == "result-string" {
                    json!(text)
                } else {
                    json!([{"type":"text","text":text}])
                };
                json!({"model":"claude-test","max_tokens":16,"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"toolu_synthetic","name":"lookup","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_synthetic","content":content}]}]})
            }
            (Self::OpenAi, "call") => {
                json!({"model":"gpt-test","messages":[{"role":"user","content":"look up the record"},{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":text}}]}]})
            }
            (Self::OpenAi, "result-string" | "result-blocks") => {
                let content = if carrier == "result-string" {
                    json!(text)
                } else {
                    json!([{"type":"text","text":text}])
                };
                json!({"model":"gpt-test","messages":[{"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},{"role":"tool","tool_call_id":"call_1","content":content}]})
            }
            (Self::Gemini, "call") => {
                json!({"contents":[{"role":"user","parts":[{"text":"look up the record"}]},{"role":"model","parts":[{"functionCall":{"name":"lookup","args":payload}}]}]})
            }
            (Self::Gemini, "result-structured") => {
                json!({"contents":[{"role":"model","parts":[{"functionCall":{"name":"lookup","args":{}}}]},{"role":"user","parts":[{"functionResponse":{"name":"lookup","response":payload}}]}]})
            }
            (Self::Gemini, "result-string") => {
                self.request(json!({"result":text}), "result-structured")
            }
            (Self::Anthropic, "prose") => {
                json!({"model":"claude-test","max_tokens":16,"messages":[{"role":"user","content":text}]})
            }
            (Self::OpenAi, "prose") => {
                json!({"model":"gpt-test","messages":[{"role":"user","content":text}]})
            }
            (Self::Gemini, "prose") => {
                json!({"contents":[{"role":"user","parts":[{"text":text}]}]})
            }
            _ => panic!("unsupported fixture: {self:?} {carrier}"),
        }
    }
}

fn assembled() -> gaze_assembly::CorePipeline {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(record_ids::RULEPACK.as_bytes()).unwrap();
    CorePipelineConfig::new()
        .with_rulepack_path(file.path().into())
        .build()
        .unwrap()
}

/// Whether a typed labelled-number refusal is the expected outcome for this route: every
/// structured or JSON-text carrier refuses a labelled number; prose has no field to bind.
fn refuses(carrier: &str, case: &record_ids::Case) -> bool {
    case.numeric && carrier != "prose"
}

fn known_prose_leak(stock: bool, carrier: &str, case: &record_ids::Case) -> bool {
    stock && carrier == "prose" && !matches!(case.key, "customer-id" | "Kundennummer")
}

#[test]
fn whole_json_fields_bind_and_prose_respects_its_own_cues() {
    for (core, stock) in [
        (assembled(), false),
        (CorePipelineConfig::new().build().unwrap(), true),
    ] {
        for case in record_ids::cases() {
            for (kind, text) in [
                ("prose", case.prose()),
                ("whole-json", case.document().to_string()),
            ] {
                let session = Session::new(Scope::Ephemeral).unwrap();
                let surface = format!(
                    "{}/{kind}",
                    if stock { "stock-core" } else { "calibration" }
                );
                match core.pseudonymize_text(&session, text.clone()) {
                    Err(gaze::Error::Protection(gaze::ProtectionError::Untransformable {
                        reason,
                        ..
                    })) => {
                        assert!(kind == "whole-json" && case.numeric, "{surface} {case:?}");
                        assert_eq!(
                            reason,
                            gaze::UntransformableReason::JsonNumberNoTextOnlyPath
                        );
                        println!("RECORD_ID {surface} {case:?} REFUSED");
                    }
                    Ok(CleanDocument::Text(clean)) => {
                        assert!(
                            !(kind == "whole-json" && case.numeric),
                            "{surface} {case:?}"
                        );
                        record_ids::check(
                            &case,
                            &surface,
                            &clean,
                            known_prose_leak(stock, kind, &case),
                        );
                        if kind == "whole-json" {
                            let parsed: Value = serde_json::from_str(&clean).unwrap();
                            assert_eq!(
                                session.restore_strict_text(&clean).unwrap(),
                                text,
                                "{surface} {case:?} restore"
                            );
                            assert!(parsed.is_object());
                        }
                    }
                    other => panic!("{surface} {case:?}: unexpected {other:?}"),
                }
            }
        }
    }
}

async fn captures(provider: Provider, stock: bool) {
    let (upstream, forwarded, upstream_task) =
        support::spawn_json_upstream(move |_| provider.response()).await;
    // Stock: the shipped `core` activation alone, no adopter rule.
    let core = if stock {
        CorePipelineConfig::new().build().unwrap()
    } else {
        assembled()
    };
    let label = if stock { "stock-core" } else { "calibration" };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bind = listener.local_addr().unwrap();
    let config = ProxyConfig::new(bind, vec![provider.adapter(upstream)])
        .with_locale_chain(core.locale_chain().clone());
    let proxy_task = support::spawn_proxy(
        config,
        || Arc::new(core.into_pipeline()),
        listener,
        support::Readiness::Poll {
            interval: Duration::from_millis(10),
        },
    )
    .await;
    let client = Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap();
    let carriers = match provider {
        Provider::Gemini => ["call", "result-string", "result-structured"],
        _ => ["call", "result-string", "result-blocks"],
    };
    for case in record_ids::cases() {
        for carrier in carriers.into_iter().chain(["prose"]) {
            let payload = if carrier == "prose" {
                json!(case.prose())
            } else {
                case.document()
            };
            let response = provider
                .post(&client, bind)
                .json(&provider.request(payload, carrier))
                .send()
                .await
                .unwrap();
            if refuses(carrier, &case) {
                assert!(
                    !response.status().is_success(),
                    "{provider:?}/{carrier} {case:?}"
                );
                let body = response.text().await.unwrap();
                assert!(
                    body.contains("json_number_no_text_only_path"),
                    "{provider:?}/{carrier} {case:?}: typed reason expected, got {body}"
                );
                assert!(!body.contains("731284"), "refusal body is value-free");
                assert!(forwarded.lock().await.is_empty(), "nothing forwarded");
                println!("RECORD_ID {label} {provider:?}/{carrier} {case:?} REFUSED");
                continue;
            }
            assert!(
                response.status().is_success(),
                "{provider:?} {carrier} {case:?}: expected successful HTTP status"
            );
            let captured = forwarded
                .lock()
                .await
                .pop()
                .expect("request must reach capture upstream");
            record_ids::check(
                &case,
                &format!("{label} {provider:?}/{carrier}"),
                &captured.to_string(),
                known_prose_leak(stock, carrier, &case),
            );
            let encoded = match (provider, carrier) {
                (Provider::Anthropic, "result-string") => Some("/messages/1/content/0/content"),
                (Provider::Anthropic, "result-blocks") => {
                    Some("/messages/1/content/0/content/0/text")
                }
                (Provider::OpenAi, "call") => Some("/messages/1/tool_calls/0/function/arguments"),
                (Provider::OpenAi, "result-string") => Some("/messages/1/content"),
                (Provider::OpenAi, "result-blocks") => Some("/messages/1/content/0/text"),
                (Provider::Gemini, "result-string") => {
                    Some("/contents/1/parts/0/functionResponse/response/result")
                }
                _ => None,
            };
            if let Some(pointer) = encoded {
                // A JSON-text carrier keeps a valid inner document: labelled numbers refused
                // above, so only string leaves were tokenized, inside their quotes.
                let text = captured.pointer(pointer).and_then(Value::as_str).unwrap();
                let inner: Value = serde_json::from_str(text).unwrap_or_else(|error| {
                    panic!("{label} {provider:?}/{carrier} {case:?}: invalid inner JSON {error}")
                });
                assert!(inner.is_object(), "{pointer}");
            }
        }
    }
    for carrier in carriers.into_iter().chain(["prose"]) {
        let payload = if carrier == "prose" {
            json!("Unlabelled value 731284.")
        } else {
            json!({"count":731284,"description":"731284"})
        };
        let request = provider.request(payload, carrier);
        let response = provider
            .post(&client, bind)
            .json(&request)
            .send()
            .await
            .unwrap();
        // D3: unlabelled numbers pass unchanged on every route, Anthropic tool input included.
        let status = response.status();
        if !status.is_success() {
            panic!(
                "{provider:?}/{carrier} control: {}",
                response.text().await.unwrap()
            );
        }
        let captured = forwarded.lock().await.pop().unwrap();
        assert!(
            captured == request,
            "unlabelled numbers and strings must stay unchanged"
        );
    }
    proxy_task.abort();
    upstream_task.abort();
}

#[tokio::test]
async fn anthropic_structured_calls_protect_strings_and_refuse_labelled_numbers() {
    captures(Provider::Anthropic, true).await;
}
#[tokio::test]
async fn gemini_structured_calls_and_responses_protect_strings_and_refuse_labelled_numbers() {
    captures(Provider::Gemini, true).await;
}
#[tokio::test]
async fn openai_serialized_arguments_and_tool_results_are_protected() {
    captures(Provider::OpenAi, true).await;
}

// Legacy evidence: the same routes with the calibrated adopter rule loaded on top.
#[tokio::test]
async fn anthropic_routes_with_the_calibration_rule() {
    captures(Provider::Anthropic, false).await;
}
#[tokio::test]
async fn gemini_routes_with_the_calibration_rule() {
    captures(Provider::Gemini, false).await;
}
#[tokio::test]
async fn openai_routes_with_the_calibration_rule() {
    captures(Provider::OpenAi, false).await;
}

#[test]
fn numeric_admission_bundled_policy_distinguishes_contact_and_quantity() {
    let core = CorePipelineConfig::new().build().unwrap();
    let locales = core.locale_chain().clone();
    let pipeline = core.into_pipeline();
    let session = Session::new(Scope::Ephemeral).unwrap();
    let transaction = session.begin_transaction();
    // NANPA reserves 555-0100 through 555-0199 for fictional use.
    for (key, expected) in [("phone", true), ("quantity", false)] {
        let member = format!(r#""{key}":12025550142"#);
        assert_eq!(
            pipeline
                .control_would_mutate(
                    &transaction,
                    &member,
                    locales.as_slice(),
                    &Default::default()
                )
                .unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn numeric_admission_matches_the_configured_policy_across_providers() {
    use gaze::{Action, DefaultRule, PiiClass, Pipeline};
    use gaze_recognizers::RegexDetector;

    for provider in [Provider::Gemini, Provider::Anthropic, Provider::OpenAi] {
        let (upstream, forwarded, upstream_task) =
            support::spawn_json_upstream(move |_| provider.response()).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = listener.local_addr().unwrap();
        let mut config = ProxyConfig::new(bind, vec![provider.adapter(upstream)]);
        config.request_residual_expansion_limit_bytes = Some(256);
        let proxy_task = support::spawn_proxy(
            config,
            || {
                Arc::new(
                    Pipeline::builder()
                        .detector(
                            RegexDetector::new(r#"meter"\s*:\s*8\b"#, PiiClass::Name).unwrap(),
                        )
                        .rule(DefaultRule::new(Action::Tokenize))
                        .build()
                        .unwrap(),
                )
            },
            listener,
            support::Readiness::Poll {
                interval: Duration::from_millis(10),
            },
        )
        .await;
        let client = Client::new();
        for carrier in [
            "call",
            "result-string",
            "prose",
            if matches!(provider, Provider::Gemini) {
                "result-structured"
            } else {
                "result-blocks"
            },
        ] {
            let control = provider.request(json!({"count":8,"meter":9}), carrier);
            let response = provider
                .post(&client, bind)
                .json(&control)
                .send()
                .await
                .unwrap();
            assert!(response.status().is_success(), "{provider:?}/{carrier}");
            assert_eq!(forwarded.lock().await.pop(), Some(control));

            if !matches!(provider, Provider::Anthropic) {
                // Each number fits on its own; the repeated member views share the limit.
                let request = provider.request(json!({"quantity": [1,2,3,4,5,6,7,8]}), carrier);
                let response = provider
                    .post(&client, bind)
                    .json(&request)
                    .send()
                    .await
                    .unwrap();
                assert!(!response.status().is_success(), "{provider:?}/{carrier}");
                assert!(forwarded.lock().await.is_empty());
            }

            for stream in [false, true] {
                let mut request = provider.request(json!({"meter":8}), carrier);
                let post = match (provider, stream) {
                    (Provider::Gemini, true) => client.post(format!(
                        "http://{bind}/v1beta/models/gemini-test:streamGenerateContent?alt=sse"
                    )),
                    (_, true) => {
                        request["stream"] = json!(true);
                        provider.post(&client, bind)
                    }
                    (_, false) => provider.post(&client, bind),
                };
                let response = post.json(&request).send().await.unwrap();
                assert!(
                    !response.status().is_success(),
                    "{provider:?}/{carrier}/{stream}"
                );
                // Parsing the whole body as JSON also excludes partial SSE frames.
                let body: Value = response.json().await.unwrap();
                let refusal = body
                    .get("refusal")
                    .or_else(|| body.pointer("/error/refusal"))
                    .unwrap();
                assert_eq!(refusal["error"], "Untransformable");
                assert_eq!(refusal["reason"], "json_number_no_text_only_path");
                assert!(
                    forwarded.lock().await.is_empty(),
                    "{provider:?}/{carrier}/{stream}"
                );
            }
        }
        proxy_task.abort();
        upstream_task.abort();
    }
}
