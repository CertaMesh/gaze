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

/// A position on one provider route that carries a caller's JSON object as structured data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    ChatMetadata,
    ResponsesMetadata,
    AnthropicInput,
    GeminiArgs,
    GeminiResponse,
}

impl Slot {
    const ALL: [Self; 5] = [
        Self::ChatMetadata,
        Self::ResponsesMetadata,
        Self::AnthropicInput,
        Self::GeminiArgs,
        Self::GeminiResponse,
    ];

    fn path(self, stream: bool) -> &'static str {
        match self {
            Self::ChatMetadata => "/v1/chat/completions",
            Self::ResponsesMetadata => "/v1/responses",
            Self::AnthropicInput => "/v1/messages",
            Self::GeminiArgs | Self::GeminiResponse if stream => {
                "/v1beta/models/gemini-test:streamGenerateContent?alt=sse"
            }
            Self::GeminiArgs | Self::GeminiResponse => "/v1beta/models/gemini-test:generateContent",
        }
    }

    fn pointer(self) -> &'static str {
        match self {
            Self::ChatMetadata | Self::ResponsesMetadata => "/metadata",
            Self::AnthropicInput => "/messages/1/content/0/input",
            Self::GeminiArgs => "/contents/1/parts/0/functionCall/args",
            Self::GeminiResponse => "/contents/1/parts/0/functionResponse/response",
        }
    }

    /// `payload` stays source text, so a number keeps the spelling under test.
    fn body(self, payload: &str, stream: bool) -> String {
        let flag = if stream { r#","stream":true"# } else { "" };
        match self {
            Self::ChatMetadata => format!(
                r#"{{"model":"gpt-test"{flag},"messages":[{{"role":"user","content":"hello"}}],"metadata":{payload}}}"#
            ),
            Self::ResponsesMetadata => {
                format!(r#"{{"model":"gpt-test"{flag},"input":"hello","metadata":{payload}}}"#)
            }
            // The space matters: this route refuses a prompt of 64 or more bytes whose joined text
            // looks like one encoded blob.
            Self::AnthropicInput => format!(
                r#"{{"model":"claude-test","max_tokens":16{flag},"messages":[{{"role":"user","content":"hello there"}},{{"role":"assistant","content":[{{"type":"tool_use","id":"toolu_synthetic","name":"lookup","input":{payload}}}]}}]}}"#
            ),
            Self::GeminiArgs => format!(
                r#"{{"contents":[{{"role":"user","parts":[{{"text":"hello"}}]}},{{"role":"model","parts":[{{"functionCall":{{"name":"lookup","args":{payload}}}}}]}}]}}"#
            ),
            Self::GeminiResponse => format!(
                r#"{{"contents":[{{"role":"user","parts":[{{"text":"hello"}}]}},{{"role":"user","parts":[{{"functionResponse":{{"name":"lookup","response":{payload}}}}}]}}]}}"#
            ),
        }
    }

    /// The assistant text of a non-streaming provider response.
    fn answer(self, response: &Value) -> &str {
        let pointer = match self {
            Self::ChatMetadata => "/choices/0/message/content",
            Self::ResponsesMetadata => "/output/0/content/0/text",
            Self::AnthropicInput => "/content/0/text",
            Self::GeminiArgs | Self::GeminiResponse => "/candidates/0/content/parts/0/text",
        };
        response.pointer(pointer).and_then(Value::as_str).unwrap()
    }
}

/// Answer each route with the payload it received, so the client's view proves the restore.
fn echo(request: Value) -> Value {
    let slot = if request.pointer(Slot::GeminiArgs.pointer()).is_some() {
        Slot::GeminiArgs
    } else if request.get("contents").is_some() {
        Slot::GeminiResponse
    } else if request.get("max_tokens").is_some() {
        Slot::AnthropicInput
    } else if request.get("messages").is_some() {
        Slot::ChatMetadata
    } else {
        Slot::ResponsesMetadata
    };
    let text = request
        .pointer(slot.pointer())
        .map_or_else(|| "ok".to_owned(), Value::to_string);
    match slot {
        Slot::ChatMetadata => json!({"choices":[{"message":{"role":"assistant","content":text}}]}),
        Slot::ResponsesMetadata => {
            json!({"output":[{"type":"message","content":[{"type":"output_text","text":text}]}]})
        }
        Slot::AnthropicInput => {
            json!({"id":"msg_test","type":"message","role":"assistant","model":"claude-test","content":[{"type":"text","text":text}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}})
        }
        Slot::GeminiArgs | Slot::GeminiResponse => {
            json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]}}]})
        }
    }
}

/// One proxy with every provider adapter in front of a recording loopback upstream.
struct Rig {
    bind: std::net::SocketAddr,
    client: Client,
    forwarded: Arc<tokio::sync::Mutex<Vec<Value>>>,
    tasks: [tokio::task::JoinHandle<()>; 2],
    /// Joins requests on the legacy routes into one conversation. Unset, each is its own.
    session: Option<&'static str>,
}

impl Rig {
    async fn new(core: gaze_assembly::CorePipeline) -> Self {
        let (upstream, forwarded, upstream_task) = support::spawn_json_upstream(echo).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = listener.local_addr().unwrap();
        let adapters = [Provider::Anthropic, Provider::OpenAi, Provider::Gemini]
            .map(|provider| provider.adapter(upstream.clone()))
            .to_vec();
        let config =
            ProxyConfig::new(bind, adapters).with_locale_chain(core.locale_chain().clone());
        let proxy_task = support::spawn_proxy(
            config,
            || Arc::new(core.into_pipeline()),
            listener,
            support::Readiness::Poll {
                interval: Duration::from_millis(10),
            },
        )
        .await;
        Self {
            bind,
            client: Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap(),
            forwarded,
            tasks: [proxy_task, upstream_task],
            session: None,
        }
    }

    async fn send(
        &self,
        slot: Slot,
        payload: &str,
        stream: bool,
    ) -> (reqwest::StatusCode, String, Option<Value>) {
        self.post(slot, slot.body(payload, stream), stream).await
    }

    /// Send `body` on `slot`'s route. Returns the client's status and body, and the body
    /// upstream received.
    async fn post(
        &self,
        slot: Slot,
        body: String,
        stream: bool,
    ) -> (reqwest::StatusCode, String, Option<Value>) {
        let mut request = self
            .client
            .post(format!("http://{}{}", self.bind, slot.path(stream)))
            .header("content-type", "application/json")
            .body(body);
        if slot == Slot::AnthropicInput {
            request = request
                .header("anthropic-version", "2023-06-01")
                .header("x-api-key", "synthetic-key");
        } else if let Some(session) = self.session {
            request = request.header("x-gaze-session-id", session);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        let mut forwarded = self.forwarded.lock().await;
        assert!(forwarded.len() <= 1, "{slot:?}: at most one dispatch");
        (status, body, forwarded.pop())
    }

    /// The request must refuse before dispatch, typed, without naming the sensitive text.
    async fn refuses(&self, slot: Slot, payload: &str, reason: &str, raw: &str) {
        for stream in [false, true] {
            let context = format!("{slot:?} stream={stream} {payload}");
            let (status, body, sent) = self.send(slot, payload, stream).await;
            assert!(sent.is_none(), "{context}: dispatched");
            assert!(!status.is_success(), "{context}: {status}");
            assert!(body.contains(reason), "{context}: {body}");
            assert!(!body.contains(raw), "{context}: refusal names the value");
        }
    }

    /// The request must reach upstream unchanged.
    async fn passes(&self, slot: Slot, payload: &str) {
        let expected: Value = serde_json::from_str(payload).unwrap();
        for stream in [false, true] {
            let context = format!("{slot:?} stream={stream} {payload}");
            let (_, body, sent) = self.send(slot, payload, stream).await;
            let sent = sent.unwrap_or_else(|| panic!("{context}: refused {body}"));
            assert_eq!(sent.pointer(slot.pointer()), Some(&expected), "{context}");
        }
    }

    /// The payload upstream received, after proving that the client's view restores exactly.
    async fn protects(&self, slot: Slot, payload: &str, raw: &str) -> Value {
        let expected: Value = serde_json::from_str(payload).unwrap();
        let (_, body, sent) = self.send(slot, payload, true).await;
        let sent = sent.unwrap_or_else(|| panic!("{slot:?} stream {payload}: refused {body}"));
        assert!(!sent.to_string().contains(raw), "{slot:?} stream {payload}");

        let (status, body, sent) = self.send(slot, payload, false).await;
        assert!(status.is_success(), "{slot:?} {payload}: {status} {body}");
        let sent = sent.unwrap();
        assert!(!sent.to_string().contains(raw), "{slot:?} {payload}");
        let body: Value = serde_json::from_str(&body).unwrap();
        let restored: Value = serde_json::from_str(slot.answer(&body)).unwrap();
        assert_eq!(restored, expected, "{slot:?} {payload}: restore");
        sent.pointer(slot.pointer()).unwrap().clone()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[tokio::test]
async fn object_keys_that_a_rule_detects_never_reach_a_provider() {
    let rig = Rig::new(CorePipelineConfig::new().build().unwrap()).await;
    for (payload, raw) in [
        (
            r#"{"alice@example.invalid":{"status":"active"}}"#,
            "alice@example.invalid",
        ),
        (
            r#"{"rows":[{"alice@example.invalid":"vip"}]}"#,
            "alice@example.invalid",
        ),
        (r#"{"4111111111111111":"active"}"#, "4111111111111111"),
    ] {
        for slot in Slot::ALL {
            if slot == Slot::AnthropicInput {
                // This route rewrites keys, so the same key is tokenized and restored.
                rig.protects(slot, payload, raw).await;
            } else {
                rig.refuses(slot, payload, "no_safe_rendering", raw).await;
            }
        }
    }
}

#[tokio::test]
async fn ordinary_object_keys_and_empty_or_deep_structures_pass_unchanged() {
    let rig = Rig::new(CorePipelineConfig::new().build().unwrap()).await;
    let deep = format!("{}1{}", r#"{"level":["#.repeat(20), "]}".repeat(20));
    for payload in [
        r#"{}"#,
        r#"{"status":"active","phone":null,"email":"","name":[],"items":{}}"#,
        r#"{"0":{"1":"first"},"42":"second","2026-12-28":"open"}"#,
        r#"{"maxItems":3,"batch_id":"O-731284","is_customer":true}"#,
        deep.as_str(),
    ] {
        for slot in Slot::ALL {
            rig.passes(slot, payload).await;
        }
    }
}

#[tokio::test]
async fn a_key_holding_an_issued_token_is_not_refused_but_raw_text_beside_it_is() {
    let mut rig = Rig::new(CorePipelineConfig::new().build().unwrap()).await;
    rig.session = Some("synthetic-issued-token");
    for slot in [Slot::ChatMetadata, Slot::GeminiArgs] {
        let sent = rig
            .protects(slot, r#"{"owner":"alice@example.invalid"}"#, "alice@")
            .await;
        let token = sent["owner"].as_str().unwrap();
        rig.passes(slot, &format!(r#"{{"{token}":"vip"}}"#)).await;
        rig.refuses(
            slot,
            &format!(r#"{{"{token} bob@example.invalid":"vip"}}"#),
            "no_safe_rendering",
            "bob@",
        )
        .await;
    }
}

#[tokio::test]
async fn signed_exponent_and_nested_spellings_of_a_labelled_number_refuse() {
    let rig = Rig::new(CorePipelineConfig::new().build().unwrap()).await;
    for (payload, raw) in [
        (r#"{"phone":-12025550142}"#, "12025550142"),
        (r#"{"phone":12025550142.0}"#, "12025550142"),
        (r#"{"phone":1.2025550142e10}"#, "2025550142"),
        (r#"{"phone":0.12025550142E+11}"#, "2025550142"),
        (r#"{"phone":{"value":12025550142}}"#, "12025550142"),
        (r#"{"phone":[{"number":-12025550142}]}"#, "12025550142"),
        (r#"{"customer_id":{"const":731284}}"#, "731284"),
    ] {
        for slot in Slot::ALL {
            rig.refuses(slot, payload, "json_number_no_text_only_path", raw)
                .await;
        }
    }
}

#[tokio::test]
async fn unlabelled_numbers_pass_in_every_spelling_and_position() {
    let rig = Rig::new(CorePipelineConfig::new().build().unwrap()).await;
    for payload in [
        r#"{"offset":-731284,"price":1.5e3,"ratio":0.25,"zero":-0.0,"big":1e30,"tiny":1e-9}"#,
        r#"{"stats":{"value":42,"id":7,"number":-7.0}}"#,
        r#"{"quantity":-12025550142,"batch":{"value":12025550142}}"#,
        r#"{"phone":{"max_length":15,"count":2},"age":{"minimum":18,"maximum":99}}"#,
    ] {
        for slot in Slot::ALL {
            rig.passes(slot, payload).await;
        }
    }
}

/// One tool declaration per provider route, holding the same JSON Schema.
fn tool_requests(schema: &str) -> [(Slot, String); 4] {
    [
        (
            Slot::ChatMetadata,
            format!(
                r#"{{"model":"gpt-test","messages":[{{"role":"user","content":"hello"}}],"tools":[{{"type":"function","function":{{"name":"lookup","parameters":{schema}}}}}]}}"#
            ),
        ),
        (
            Slot::ResponsesMetadata,
            format!(
                r#"{{"model":"gpt-test","input":"hello","tools":[{{"type":"function","name":"lookup","parameters":{schema}}}]}}"#
            ),
        ),
        (
            Slot::AnthropicInput,
            format!(
                r#"{{"model":"claude-test","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"tools":[{{"name":"lookup","input_schema":{schema}}}]}}"#
            ),
        ),
        (
            Slot::GeminiArgs,
            format!(
                r#"{{"contents":[{{"role":"user","parts":[{{"text":"hello"}}]}}],"tools":[{{"functionDeclarations":[{{"name":"lookup","parameters":{schema}}}]}}]}}"#
            ),
        ),
    ]
}

#[tokio::test]
async fn numeric_schema_literals_are_read_with_their_property_name() {
    let rig = Rig::new(CorePipelineConfig::new().build().unwrap()).await;
    for literal in [
        r#""const":12025550142"#,
        r#""enum":[12025550142]"#,
        r#""const":-12025550142"#,
    ] {
        let schema = format!(
            r#"{{"type":"object","properties":{{"phone":{{"type":"integer",{literal}}}}}}}"#
        );
        for (slot, body) in tool_requests(&schema) {
            let (status, reply, sent) = rig.post(slot, body, false).await;
            assert!(sent.is_none(), "{slot:?} {literal}: dispatched");
            assert!(!status.is_success(), "{slot:?} {literal}: {status}");
            assert!(
                reply.contains("json_number_no_text_only_path"),
                "{slot:?} {literal}: {reply}"
            );
            assert!(!reply.contains("2025550142"), "{slot:?} {literal}");
        }
    }
    let ordinary = r#"{"type":"object","properties":{"age":{"type":"integer","minimum":18,"maximum":99},"limit":{"type":"integer","enum":[10,20]},"version":{"const":2}}}"#;
    for (slot, body) in tool_requests(ordinary) {
        let expected: Value = serde_json::from_str(&body).unwrap();
        let (status, reply, sent) = rig.post(slot, body, false).await;
        assert!(status.is_success(), "{slot:?}: {status} {reply}");
        assert_eq!(sent, Some(expected), "{slot:?}");
    }
}

#[tokio::test]
async fn documents_carried_in_strings_bind_their_own_fields_on_every_route() {
    let rig = Rig::new(CorePipelineConfig::new().build().unwrap()).await;
    let carried = r#"{"body":"{\"customer_id\":\"C-731284\",\"count\":3}"}"#;
    let nested = json!({ "outer": carried }).to_string();
    for slot in Slot::ALL {
        for payload in [carried, nested.as_str()] {
            rig.protects(slot, payload, "731284").await;
        }
        for payload in [
            r#"{"body":"{ \"status\" : \"active\", \"count\": 3 }"}"#,
            r#"{"body":"[]","other":"{}","note":"[draft] {name}","open":"{"}"#,
        ] {
            rig.passes(slot, payload).await;
        }
        rig.refuses(
            slot,
            r#"{"body":"{\"customer_id\":731284}"}"#,
            "json_number_no_text_only_path",
            "731284",
        )
        .await;
    }
}

#[tokio::test]
async fn a_string_its_field_name_identifies_is_protected_and_restored_on_every_route() {
    let rig = Rig::new(CorePipelineConfig::new().build().unwrap()).await;
    for slot in Slot::ALL {
        for (payload, pointer) in [
            (r#"{"phone":"12025550142"}"#, "/phone"),
            (r#"{"phone":{"value":"12025550142"}}"#, "/phone/value"),
            (
                r#"{"rows":[{"mobile":["12025550142"]}]}"#,
                "/rows/0/mobile/0",
            ),
        ] {
            let sent = rig.protects(slot, payload, "12025550142").await;
            // The whole value becomes one token and the document keeps its keys.
            let token = sent.pointer(pointer).and_then(Value::as_str).unwrap();
            assert!(token.starts_with('<') && token.ends_with('>'), "{token}");
            assert_eq!(token.matches('<').count(), 1, "{token}");
            let expected = payload.replace("12025550142", token);
            assert_eq!(sent, serde_json::from_str::<Value>(&expected).unwrap());
        }
        // Copies beside prose and under an unrelated key share the token, in either order.
        let payload =
            r#"{"a_note":"call 12025550142 today","phone":"12025550142","z_ref":"12025550142"}"#;
        let sent = rig.protects(slot, payload, "12025550142").await;
        assert_eq!(sent["phone"], sent["z_ref"]);
        assert_eq!(
            sent["a_note"],
            format!("call {} today", sent["phone"].as_str().unwrap())
        );
    }
}

/// Tool arguments and results as each OpenAI API carries them: JSON inside a string. The
/// Responses adapter surfaces neither, so there only the outbound scan reads their fields.
#[tokio::test]
async fn openai_tool_documents_never_forward_a_labelled_value() {
    let rig = Rig::new(
        CorePipelineConfig::new()
            .with_bundled_rulepack("secrets")
            .build()
            .unwrap(),
    )
    .await;
    let bodies = |document: &str| {
        let text = json!(document);
        [
            (
                Slot::ResponsesMetadata,
                json!({"model":"gpt-test","input":[{"type":"function_call","call_id":"call_1","name":"lookup","arguments":text}]}),
            ),
            (
                Slot::ResponsesMetadata,
                json!({"model":"gpt-test","input":[{"type":"function_call_output","call_id":"call_1","output":text}]}),
            ),
            (
                Slot::ChatMetadata,
                json!({"model":"gpt-test","messages":[{"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":text}}]}]}),
            ),
            (
                Slot::ChatMetadata,
                json!({"model":"gpt-test","messages":[{"role":"tool","tool_call_id":"call_1","content":text}]}),
            ),
        ]
    };
    for (document, raw) in [
        (r#"{"phone":12025550142}"#, "2025550142"),
        (r#"{"phone":-12025550142}"#, "2025550142"),
        (r#"{"phone":1.2025550142e10}"#, "2025550142"),
        (r#"{"phone":{"value":12025550142}}"#, "2025550142"),
        (r#"{"phone":"12025550142"}"#, "2025550142"),
        (r#"{"phone":{"value":"12025550142"}}"#, "2025550142"),
        (r#"{"customer_id":"C-731284"}"#, "731284"),
        (r#"{"customer_id":731284}"#, "731284"),
        (r#"{"body":"{\"customer_id\":\"C-731284\"}"}"#, "731284"),
        (r#"{"body":"{\"customer_id\":731284}"}"#, "731284"),
        (r#"{"phone":{"home":"12025550142"}}"#, "2025550142"),
        (r#"{"phone":"\u0031\u0032025550142"}"#, "025550142"),
        (
            r#"{"note":"alice\u0040example.invalid"}"#,
            "example.invalid",
        ),
        (
            r#"{"body":"{\"password\":\"correct-horse-battery\"}"}"#,
            "correct-horse",
        ),
    ] {
        for (slot, body) in bodies(document) {
            let (_, reply, sent) = rig.post(slot, body.to_string(), false).await;
            if let Some(sent) = sent {
                assert!(!sent.to_string().contains(raw), "{slot:?} {document}");
            }
            assert!(
                !reply.contains(raw) || slot == Slot::ChatMetadata,
                "{reply}"
            );
        }
    }
    // Fields past the nesting limit would go unread, so the request refuses with a reason. This
    // spelling stays small at any depth, where backslashes would double with every level.
    let deep = (0..34).fold(json!({"a": "b"}).to_string(), |inner, _| {
        let inner = inner.replace('\\', r"\u005c").replace('"', r"\u0022");
        format!(r#"{{"body":"{inner}"}}"#)
    });
    for (slot, body) in bodies(&deep) {
        let (_, reply, sent) = rig.post(slot, body.to_string(), false).await;
        assert!(sent.is_none() && reply.contains("Provenance"), "{reply}");
    }
    for document in [
        r#"{"quantity":12025550142,"count":-3,"batch_id":"O-731284"}"#,
        r#"{"phone":{"max_length":15},"age":{"minimum":18},"rows":[1,2.5,null,true]}"#,
    ] {
        for (slot, body) in bodies(document) {
            let (_, reply, sent) = rig.post(slot, body.to_string(), false).await;
            assert_eq!(sent, Some(body), "{slot:?} {document}: {reply}");
        }
    }
}

#[tokio::test]
async fn labelled_national_ids_in_strings_follow_the_active_locales() {
    let locales = [
        gaze::LocaleTag::parse("de-DE").unwrap(),
        gaze::LocaleTag::parse("nl-NL").unwrap(),
    ];
    let rig = Rig::new(
        CorePipelineConfig::new()
            .with_bundled_rulepack("core-extended")
            .with_locale(&locales)
            .build()
            .unwrap(),
    )
    .await;
    for slot in Slot::ALL {
        // Synthetic, checksum-valid test numbers.
        for (payload, raw) in [
            (r#"{"bsn":"111222333"}"#, "111222333"),
            (r#"{"steuer_id":"86095742719"}"#, "86095742719"),
        ] {
            rig.protects(slot, payload, raw).await;
        }
    }
}

#[tokio::test]
async fn strings_without_an_identifying_field_name_stay_byte_identical() {
    let rig = Rig::new(CorePipelineConfig::new().build().unwrap()).await;
    for payload in [
        r#"{"quantity":"12025550142","count":"12","batch_id":"O-731284"}"#,
        r#"{"phone":"unknown","phone_type":"home 2","mobile":"","tel":" "}"#,
        r#"{"phone":{"label":"line 1","verified":"2026-12-28"}}"#,
        r#"{"text":"Shipped 3 of 12 parcels.","version":"1.2.3","sha":"9f86d081"}"#,
    ] {
        for slot in Slot::ALL {
            rig.passes(slot, payload).await;
        }
    }
    // A key that is itself protected does not drag its value along.
    let sent = rig
        .protects(
            Slot::AnthropicInput,
            r#"{"alice@example.invalid":"level 42"}"#,
            "alice@",
        )
        .await;
    assert!(sent.as_object().unwrap().values().eq([&json!("level 42")]));
}

#[tokio::test]
async fn a_replayed_token_under_a_label_is_not_tokenized_again() {
    let mut rig = Rig::new(
        CorePipelineConfig::new()
            .with_bundled_rulepack("secrets")
            .build()
            .unwrap(),
    )
    .await;
    rig.session = Some("synthetic-labelled-replay");
    for slot in [Slot::ChatMetadata, Slot::GeminiResponse] {
        let sent = rig
            .protects(slot, r#"{"phone":"12025550142"}"#, "12025550142")
            .await;
        rig.passes(slot, &sent.to_string()).await;
    }
    // Responses surfaces no tool text, so only the outbound scan reads these.
    for (payload, raw) in [
        (r#"{"phone":"12025550142"}"#, "12025550142"),
        (r#"{"owner":"alice@example.invalid"}"#, "alice@"),
    ] {
        let sent = rig
            .protects(Slot::ChatMetadata, payload, raw)
            .await
            .to_string();
        let document = json!({ "body": sent }).to_string();
        let body = json!({"model":"gpt-test","input":[
            {"type":"function_call","call_id":"call_1","name":"lookup","arguments":document},
            {"type":"function_call_output","call_id":"call_1","output":document}]});
        let (_, reply, sent) = rig
            .post(Slot::ResponsesMetadata, body.to_string(), false)
            .await;
        assert_eq!(sent, Some(body), "{reply}");
    }
}

#[tokio::test]
async fn labelled_strings_a_route_cannot_rewrite_refuse() {
    let rig = Rig::new(CorePipelineConfig::new().build().unwrap()).await;
    // The Chat adapter surfaces no text in an unknown member.
    let body = |value: &str, stream: bool| {
        format!(
            r#"{{"model":"gpt-test","stream":{stream},"messages":[{{"role":"user","content":"hello"}}],"extra":{{"phone":"{value}"}}}}"#
        )
    };
    for stream in [false, true] {
        let (_, reply, sent) = rig
            .post(Slot::ChatMetadata, body("12025550142", stream), stream)
            .await;
        assert!(sent.is_none(), "dispatched");
        assert!(reply.contains("no_safe_rendering"), "{reply}");
        assert!(!reply.contains("12025550142"));
        let (_, reply, sent) = rig
            .post(Slot::ChatMetadata, body("line 2", stream), stream)
            .await;
        assert!(sent.is_some(), "{reply}");
    }
    // Schema literals are controls on the Anthropic route and text on the others.
    for literal in [r#""const":"12025550142""#, r#""enum":["12025550142"]"#] {
        let schema = format!(
            r#"{{"type":"object","properties":{{"phone":{{"type":"string",{literal}}}}}}}"#
        );
        for (slot, body) in tool_requests(&schema) {
            let (status, reply, sent) = rig.post(slot, body, false).await;
            if slot == Slot::AnthropicInput {
                assert!(sent.is_none(), "{literal}: dispatched");
                assert!(reply.contains("ControlWouldMutate"), "{reply}");
                assert!(!reply.contains("12025550142"));
            } else {
                assert!(status.is_success(), "{slot:?} {literal}: {reply}");
                assert!(!sent.unwrap().to_string().contains("12025550142"));
            }
        }
    }
}
