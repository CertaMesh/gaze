mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use gaze::{
    Action, ClassRule, DefaultRule, DictionaryBundle, LocaleChain, LocaleTag, PiiClass, Pipeline,
    RedactionEntry, RedactionLogError, RedactionLogger, RulepackDict,
};
use gaze_inspection::{
    ActivatedInspectionConsumerV1, InspectionEventV1, InspectionQueueLimitsV1, InspectionSink,
    InspectionSinkErrorV1, PendingInspectionConsumerV1,
};
use gaze_proxy::adapters::anthropic::DEFAULT_ANTHROPIC_UPSTREAM;
use gaze_proxy::adapters::AnthropicAdapter;
use gaze_proxy::inspection::install_proxy_inspection_v1;
use gaze_proxy::{
    AuthenticatedPrincipal, CodecLimits, PrincipalContext, PrincipalResolveError,
    PrincipalResolver, ProtocolContract, ProviderAdapter, ProxyConfig, ProxyErrorCode,
    ProxyErrorPhase, ProxyInspectionProducerV1, SessionPolicy, SessionRegistryConfig,
    ANTHROPIC_PROXY_ERROR_FRAME, ANTHROPIC_PROXY_PING_FRAME,
};
use gaze_recognizers::{DictionaryRecognizer, RegexDetector};
use gaze_types::inspection::{CaptureDomainsV1, DashboardCaptureDescriptorV1};
use reqwest::Client;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use url::Url;

const EMAIL: &str = "alice@example.invalid";
const DICTIONARY_TERM: &str = "Sonnenlied";
const LOCALE_TERM: &str = "kennung kundennummer-123";

struct RecordingResolver {
    called: Arc<AtomicBool>,
}

impl PrincipalResolver for RecordingResolver {
    fn resolve(
        &self,
        _context: PrincipalContext<'_>,
    ) -> Result<AuthenticatedPrincipal, PrincipalResolveError> {
        self.called.store(true, Ordering::SeqCst);
        AuthenticatedPrincipal::try_from_canonical_bytes(b"synthetic-principal".to_vec())
    }
}

#[derive(Clone, Default)]
struct CountingRedactionLogger {
    entries: Arc<AtomicUsize>,
}

impl CountingRedactionLogger {
    fn len(&self) -> usize {
        self.entries.load(Ordering::SeqCst)
    }
}

impl RedactionLogger for CountingRedactionLogger {
    fn log(&self, _entry: &RedactionEntry) -> Result<(), RedactionLogError> {
        self.entries.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Default)]
struct CountingInspectionSink {
    events: AtomicUsize,
}

impl CountingInspectionSink {
    fn len(&self) -> usize {
        self.events.load(Ordering::SeqCst)
    }
}

impl InspectionSink for CountingInspectionSink {
    fn try_emit(&self, _event: InspectionEventV1) -> Result<(), InspectionSinkErrorV1> {
        self.events.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Clone)]
struct UpstreamState {
    captures: Arc<Mutex<Vec<CapturedRequest>>>,
    rate_limited: bool,
    invalid_stream: bool,
    delayed_stream: bool,
    split_carrier: bool,
    provider_text: Option<String>,
}

struct CapturedRequest {
    path_and_query: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

struct RunningServer {
    base_url: String,
    handle: tokio::task::JoinHandle<()>,
    _inspection_consumer: Option<ActivatedInspectionConsumerV1>,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct MockUpstream {
    origin: Url,
    captures: Arc<Mutex<Vec<CapturedRequest>>>,
    connections: Arc<AtomicUsize>,
    backend_handle: tokio::task::JoinHandle<()>,
    forwarding_handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        self.backend_handle.abort();
        self.forwarding_handle.abort();
    }
}

fn email_pipeline() -> Pipeline {
    Pipeline::builder()
        .detector(RegexDetector::emails().unwrap())
        .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
        .rule(DefaultRule::new(Action::Preserve))
        .build()
        .unwrap()
}

fn dictionary_pipeline() -> (Pipeline, DictionaryBundle) {
    let class = PiiClass::custom("catalog_title").expect("valid custom class");
    let pipeline = Pipeline::builder()
        .recognizer(DictionaryRecognizer::new(
            "dictionary.synthetic_catalog",
            class.clone(),
            "synthetic_catalog",
            true,
            "catalog",
        ))
        .rule(ClassRule::new(class, Action::Tokenize))
        .rule(DefaultRule::new(Action::Preserve))
        .build()
        .unwrap();
    let dictionaries = DictionaryBundle::from_rulepack_terms(&[RulepackDict::new(
        "synthetic_catalog",
        vec![DICTIONARY_TERM.to_string()],
        true,
    )]);
    (pipeline, dictionaries)
}

fn document_locale_pipeline() -> Pipeline {
    let class = PiiClass::custom("locale_identifier").expect("valid custom class");
    Pipeline::builder()
        .recognizer(
            RegexDetector::with_rulepack_fields(
                r"\bkundennummer-\d+\b",
                class.clone(),
                "locale.synthetic_identifier",
                vec![LocaleTag::DeDe],
                1.0,
                0,
                "locale_identifier.counter",
                None,
                Vec::new(),
                None,
                None,
            )
            .unwrap(),
        )
        .rule(ClassRule::new(class, Action::Tokenize))
        .rule(DefaultRule::new(Action::Preserve))
        .build()
        .unwrap()
}

async fn capture_anthropic_request(
    State(state): State<UpstreamState>,
    request: Request<Body>,
) -> axum::response::Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 2 * 1024 * 1024).await.unwrap().to_vec();
    let request_json: Value = serde_json::from_slice(&body).unwrap();
    state.captures.lock().await.push(CapturedRequest {
        path_and_query: parts
            .uri
            .path_and_query()
            .map_or_else(|| parts.uri.path().to_string(), ToString::to_string),
        headers: parts.headers,
        body,
    });

    if parts.uri.path() == "/v1/messages/count_tokens" {
        return Json(json!({"input_tokens": 7})).into_response();
    }
    if state.split_carrier {
        let protected = state.provider_text.as_deref().unwrap_or_else(|| {
            request_json["messages"][0]["content"]
                .as_str()
                .unwrap_or("synthetic")
        });
        let suffix = format!("s://evil.example.invalid/{protected}");
        let escaped_suffix = serde_json::to_string(&suffix).unwrap();
        if request_json["stream"].as_bool().unwrap_or(false) {
            let frames = [
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"http\"}}\n\n",
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                &format!("event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"text_delta\",\"text\":{escaped_suffix}}}}}\n\n"),
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":1}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ]
            .concat();
            return axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from(frames))
                .unwrap();
        }
        let body = format!(
            r#"{{"id":"msg_1","type":"message","role":"assistant","model":"claude-test","content":[{{"type":"text","text":"http"}},{{"type":"text","text":{escaped_suffix}}}],"stop_reason":"end_turn","stop_sequence":null,"usage":{{"input_tokens":1,"output_tokens":1}}}}"#
        );
        return axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
    }

    if state.rate_limited {
        return axum::response::Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header("content-type", "application/json")
            .header("retry-after", "7")
            .body(Body::from(
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"synthetic"}}"#,
            ))
            .unwrap();
    }
    if state.invalid_stream {
        return axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from(
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"must-not-replay\"}}\n\n",
            ))
            .unwrap();
    }

    let protected = state.provider_text.as_deref().unwrap_or_else(|| {
        request_json["messages"][0]["content"]
            .as_str()
            .unwrap_or("synthetic")
    });
    if request_json["stream"].as_bool().unwrap_or(false) {
        let escaped = serde_json::to_string(protected).unwrap();
        let frames = format!(
            "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{{\"input_tokens\":1,\"output_tokens\":0}}}}}}\n\nevent: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\nevent: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":{escaped}}}}}\n\nevent: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\nevent: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":1}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
        );
        if state.delayed_stream {
            let chunks = futures_util::stream::once(async move {
                tokio::time::sleep(Duration::from_millis(1_100)).await;
                Ok::<_, std::io::Error>(Bytes::from(frames))
            });
            return axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(chunks))
                .unwrap();
        }
        axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from(frames))
            .unwrap()
    } else {
        Json(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-test",
            "content": [{"type": "text", "text": protected}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1}
        }))
        .into_response()
    }
}

async fn spawn_upstream() -> MockUpstream {
    spawn_upstream_with_mode(false, false, false, false, None).await
}

async fn spawn_upstream_with_rate_limit(rate_limited: bool) -> MockUpstream {
    spawn_upstream_with_mode(rate_limited, false, false, false, None).await
}

async fn spawn_upstream_with_provider_text(provider_text: &str) -> MockUpstream {
    spawn_upstream_with_mode(false, false, false, false, Some(provider_text.to_string())).await
}

async fn spawn_upstream_with_split_carrier() -> MockUpstream {
    spawn_upstream_with_mode(false, false, false, true, None).await
}

async fn spawn_upstream_with_mode(
    rate_limited: bool,
    invalid_stream: bool,
    delayed_stream: bool,
    split_carrier: bool,
    provider_text: Option<String>,
) -> MockUpstream {
    let captures = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/messages", post(capture_anthropic_request))
        .route("/v1/messages/count_tokens", post(capture_anthropic_request))
        .with_state(UpstreamState {
            captures: Arc::clone(&captures),
            rate_limited,
            invalid_stream,
            delayed_stream,
            split_carrier,
            provider_text,
        });
    let (backend_addr, backend_handle) = support::spawn_upstream(app).await;
    let forwarding_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let forwarding_addr = forwarding_listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let connection_counter = Arc::clone(&connections);
    let forwarding_handle = tokio::spawn(async move {
        loop {
            let (mut inbound, _) = forwarding_listener.accept().await.unwrap();
            connection_counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut outbound = tokio::net::TcpStream::connect(backend_addr).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
            });
        }
    });
    MockUpstream {
        origin: Url::parse(&format!("http://{forwarding_addr}")).unwrap(),
        captures,
        connections,
        backend_handle,
        forwarding_handle,
    }
}

async fn spawn_proxy(adapter: AnthropicAdapter) -> RunningServer {
    spawn_proxy_with_observability(
        adapter,
        email_pipeline(),
        DictionaryBundle::default(),
        None,
        None,
    )
    .await
}

fn counting_inspection() -> (
    ProxyInspectionProducerV1,
    ActivatedInspectionConsumerV1,
    Arc<CountingInspectionSink>,
) {
    let descriptor = DashboardCaptureDescriptorV1::new(CaptureDomainsV1::All);
    let sink = Arc::new(CountingInspectionSink::default());
    let limits = InspectionQueueLimitsV1::new(64, 4 * 1024 * 1024).unwrap();
    let consumer = PendingInspectionConsumerV1::new(descriptor, sink.clone(), limits);
    let (producer, consumer) = install_proxy_inspection_v1(descriptor, consumer).unwrap();
    (producer, consumer, sink)
}

async fn spawn_proxy_with_observability(
    adapter: AnthropicAdapter,
    pipeline: Pipeline,
    dictionaries: DictionaryBundle,
    locale_chain: Option<LocaleChain>,
    inspection: Option<(ProxyInspectionProducerV1, ActivatedInspectionConsumerV1)>,
) -> RunningServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bind = listener.local_addr().unwrap();
    let mut config = ProxyConfig::anthropic_direct(bind, adapter).with_dictionaries(dictionaries);
    if let Some(locale_chain) = locale_chain {
        config = config.with_locale_chain(locale_chain);
    }
    let (config, inspection_consumer) = match inspection {
        Some((producer, consumer)) => (config.with_inspection(producer), Some(consumer)),
        None => (config, None),
    };
    let handle = support::spawn_proxy(
        config,
        move || Arc::new(pipeline),
        listener,
        support::Readiness::Poll {
            interval: Duration::from_millis(20),
        },
    )
    .await;
    RunningServer {
        base_url: format!("http://{bind}"),
        handle,
        _inspection_consumer: inspection_consumer,
    }
}

fn sdk_request(stream: bool) -> Value {
    json!({
        "model": "claude-test",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": EMAIL}],
        "stream": stream
    })
}

fn sdk_client_request(
    client: &Client,
    proxy: &RunningServer,
    stream: bool,
) -> reqwest::RequestBuilder {
    client
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "sdk-synthetic-key")
        .header("anthropic-version", "2023-06-01")
        .header("user-agent", "Anthropic/Python synthetic")
        .header("x-stainless-lang", "python")
        .header("x-stainless-package-version", "0.0.0-test")
        .header("x-stainless-os", "MacOS")
        .header("x-stainless-arch", "arm64")
        .header("x-stainless-runtime", "CPython")
        .header("x-stainless-runtime-version", "3.13.0")
        .header("authorization", "Bearer synthetic-local-only")
        .header("cookie", "synthetic=discard")
        .json(&sdk_request(stream))
}

#[tokio::test]
async fn same_origin_adapter_replacement_fails_readiness_before_serving() {
    let upstream = spawn_upstream().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let resolver_called = Arc::new(AtomicBool::new(false));
    let original = AnthropicAdapter::builder(upstream.origin.clone())
        .allow_beta("tools-2025-01-01")
        .unwrap()
        .principal_resolver(Arc::new(RecordingResolver {
            called: Arc::clone(&resolver_called),
        }))
        .build()
        .unwrap();
    let mut config = ProxyConfig::anthropic_direct(listener.local_addr().unwrap(), original);
    // A default-deny replacement must never inherit the retained adapter's permissions.
    config.adapters[0] = Arc::new(AnthropicAdapter::new(upstream.origin.clone()));
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        gaze_proxy::serve_with_listener(config, Arc::new(email_pipeline()), listener),
    )
    .await
    .expect("replacement must fail readiness before accepting any request body");
    assert!(matches!(
        result,
        Err(gaze_proxy::ProxyError::DirectAdapterMismatch)
    ));
    assert!(!resolver_called.load(Ordering::SeqCst));
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
    assert!(upstream.captures.lock().await.is_empty());
}

#[tokio::test]
async fn removed_changed_origin_and_duplicate_direct_adapters_fail_readiness() {
    for mutation in ["removed", "changed_origin", "duplicate"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = ProxyConfig::anthropic_direct(
            listener.local_addr().unwrap(),
            AnthropicAdapter::new(Url::parse("http://127.0.0.1:1").unwrap()),
        );
        match mutation {
            "removed" => config.adapters.clear(),
            "changed_origin" => {
                config.adapters[0] = Arc::new(AnthropicAdapter::new(
                    Url::parse("http://127.0.0.1:2").unwrap(),
                ));
            }
            "duplicate" => config.adapters.push(Arc::clone(&config.adapters[0])),
            _ => unreachable!(),
        }
        let error = tokio::time::timeout(
            Duration::from_secs(1),
            gaze_proxy::serve_with_listener(config, Arc::new(email_pipeline()), listener),
        )
        .await
        .expect("invalid adapter configuration must fail readiness")
        .unwrap_err();
        if mutation == "duplicate" {
            assert!(
                matches!(error, gaze_proxy::ProxyError::DaemonConfig { detail }
                if detail == "direct_adapter_count_invalid")
            );
        } else {
            assert!(matches!(
                error,
                gaze_proxy::ProxyError::DirectAdapterMismatch
            ));
        }
    }
}

#[tokio::test]
async fn compatibility_constructor_keeps_default_deny_and_serves_ordinary_requests() {
    let upstream = spawn_upstream().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bind = listener.local_addr().unwrap();
    let resolver_called = Arc::new(AtomicBool::new(false));
    let adapter = AnthropicAdapter::builder(upstream.origin.clone())
        .allow_beta("tools-2025-01-01")
        .unwrap()
        .principal_resolver(Arc::new(RecordingResolver {
            called: Arc::clone(&resolver_called),
        }))
        .build()
        .unwrap();
    let config = ProxyConfig::new(bind, vec![Arc::new(adapter)]);
    let handle = tokio::spawn(async move {
        gaze_proxy::serve_with_listener(config, Arc::new(email_pipeline()), listener)
            .await
            .unwrap();
    });
    let proxy = RunningServer {
        base_url: format!("http://{bind}"),
        handle,
        _inspection_consumer: None,
    };
    support::wait_for_proxy(
        bind,
        support::Readiness::Poll {
            interval: Duration::from_millis(20),
        },
    )
    .await;
    let denied = sdk_client_request(&Client::new(), &proxy, false)
        .header("anthropic-beta", "tools-2025-01-01")
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
    let allowed = sdk_client_request(&Client::new(), &proxy, false)
        .header("x-gaze-session-id", "123e4567-e89b-42d3-a456-426614174000")
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
    assert_eq!(upstream.captures.lock().await.len(), 1);
    assert!(!resolver_called.load(Ordering::SeqCst));
}

#[test]
fn direct_constructor_and_continuity_builder_defaults_are_pinned() {
    assert_eq!(DEFAULT_ANTHROPIC_UPSTREAM, "https://api.anthropic.com");
    let upstream = Url::parse("https://api.anthropic.com").unwrap();
    let ephemeral = AnthropicAdapter::new(upstream.clone());
    let ephemeral_contract = ephemeral.contract();
    assert!(matches!(
        ephemeral_contract.protocol(),
        ProtocolContract::Codec(_)
    ));
    assert!(matches!(
        ephemeral_contract.session_policy(),
        Some(SessionPolicy::EphemeralSingleRequest)
    ));
    assert_eq!(ephemeral.allowed_versions(), &["2023-06-01"]);
    assert!(ephemeral.allowed_betas().is_empty());

    let registry = SessionRegistryConfig::default()
        .try_with_max_active_sessions(8)
        .unwrap();
    let continuity = AnthropicAdapter::builder(upstream)
        .session_registry_config(registry)
        .connect_timeout(Duration::from_secs(2))
        .unwrap()
        .request_timeout(Duration::from_secs(30))
        .unwrap()
        .total_timeout(Duration::from_secs(60))
        .unwrap()
        .build()
        .unwrap();
    assert!(matches!(
        continuity.contract().session_policy(),
        Some(SessionPolicy::OpaqueHeaderContinuity(config)) if config == registry
    ));
    assert_eq!(continuity.allowed_versions(), &["2023-06-01"]);
    assert!(continuity.allowed_betas().is_empty());
}

#[test]
fn builder_rejects_an_untrusted_upstream_origin() {
    for invalid in [
        "http://example.invalid",
        "http://localhost",
        "https://synthetic:credential@127.0.0.1",
        "https://example.invalid/v1",
        "https://example.invalid?synthetic=1",
        "https://example.invalid#synthetic",
    ] {
        let error = AnthropicAdapter::builder(Url::parse(invalid).unwrap())
            .build()
            .unwrap_err();
        assert_eq!(error.code(), ProxyErrorCode::InvalidUpstreamUrl);
    }
    AnthropicAdapter::builder(Url::parse("http://127.0.0.1:8787").unwrap())
        .build()
        .unwrap();

    for invalid in [Duration::ZERO, Duration::from_secs(31)] {
        assert!(
            AnthropicAdapter::builder(Url::parse("https://api.anthropic.com").unwrap())
                .ping_interval(invalid)
                .is_err()
        );
    }
    AnthropicAdapter::builder(Url::parse("https://api.anthropic.com").unwrap())
        .ping_interval(Duration::from_secs(1))
        .unwrap()
        .max_headers(32)
        .unwrap()
        .max_header_name_bytes(64)
        .unwrap()
        .max_header_value_bytes(4 * 1024)
        .unwrap()
        .max_header_bytes(32 * 1024)
        .unwrap()
        .build()
        .unwrap();
}

fn assert_codec_limits_rejected(limits: CodecLimits) {
    let error = AnthropicAdapter::builder(Url::parse("https://api.anthropic.com").unwrap())
        .codec_limits(limits)
        .build()
        .unwrap_err();

    assert_eq!(error.code(), ProxyErrorCode::ProxyConfiguration);
    assert_eq!(error.phase(), ProxyErrorPhase::UpstreamConfiguration);
    assert_eq!(
        error.to_string(),
        "proxy_UpstreamConfiguration_ProxyConfiguration"
    );
    assert_eq!(
        format!("{error:?}"),
        "DirectProxyError { code: ProxyConfiguration, phase: UpstreamConfiguration }"
    );
}

#[test]
fn builder_accepts_default_and_valid_lowered_codec_limits() {
    let upstream = Url::parse("https://api.anthropic.com").unwrap();
    AnthropicAdapter::builder(upstream.clone())
        .codec_limits(CodecLimits::default())
        .build()
        .unwrap();

    let lowered = CodecLimits::default()
        .with_max_body_bytes(16 * 1024 * 1024)
        .with_max_json_depth(64)
        .with_max_json_nodes(50_000)
        .with_max_string_bytes(2 * 1024 * 1024)
        .with_max_number_bytes(64)
        .with_max_sse_line_bytes(128 * 1024)
        .with_max_sse_frame_bytes(512 * 1024)
        .with_max_sse_events(5_000)
        .with_max_sse_indices(128)
        .with_max_sse_accumulator_bytes(4 * 1024 * 1024);
    AnthropicAdapter::builder(upstream)
        .codec_limits(lowered)
        .build()
        .unwrap();
}

#[test]
fn builder_rejects_zero_and_above_ceiling_codec_limits() {
    let defaults = CodecLimits::default();
    let zero_limits = [
        defaults.with_max_body_bytes(0),
        defaults.with_max_json_depth(0),
        defaults.with_max_json_nodes(0),
        defaults.with_max_string_bytes(0),
        defaults.with_max_number_bytes(0),
        defaults.with_max_sse_line_bytes(0),
        defaults.with_max_sse_frame_bytes(0),
        defaults.with_max_sse_events(0),
        defaults.with_max_sse_indices(0),
        defaults.with_max_sse_accumulator_bytes(0),
    ];
    for limits in zero_limits {
        assert_codec_limits_rejected(limits);
    }

    let above_ceiling_limits = [
        defaults.with_max_body_bytes(defaults.max_body_bytes() + 1),
        defaults.with_max_json_depth(defaults.max_json_depth() + 1),
        defaults.with_max_json_nodes(defaults.max_json_nodes() + 1),
        defaults.with_max_string_bytes(defaults.max_string_bytes() + 1),
        defaults.with_max_number_bytes(defaults.max_number_bytes() + 1),
        defaults.with_max_sse_line_bytes(defaults.max_sse_line_bytes() + 1),
        defaults.with_max_sse_frame_bytes(defaults.max_sse_frame_bytes() + 1),
        defaults.with_max_sse_events(defaults.max_sse_events() + 1),
        defaults.with_max_sse_indices(defaults.max_sse_indices() + 1),
        defaults.with_max_sse_accumulator_bytes(defaults.max_sse_accumulator_bytes() + 1),
    ];
    for limits in above_ceiling_limits {
        assert_codec_limits_rejected(limits);
    }
}

#[test]
fn builder_rejects_invalid_codec_limit_orderings() {
    let defaults = CodecLimits::default();
    for limits in [
        defaults
            .with_max_sse_line_bytes(513)
            .with_max_sse_frame_bytes(512),
        defaults
            .with_max_body_bytes(1024)
            .with_max_string_bytes(512)
            .with_max_number_bytes(128)
            .with_max_sse_line_bytes(1025)
            .with_max_sse_frame_bytes(2048)
            .with_max_sse_accumulator_bytes(512),
        defaults
            .with_max_body_bytes(1024)
            .with_max_string_bytes(512)
            .with_max_number_bytes(128)
            .with_max_sse_line_bytes(512)
            .with_max_sse_frame_bytes(1025)
            .with_max_sse_accumulator_bytes(512),
        defaults
            .with_max_body_bytes(1024)
            .with_max_string_bytes(1025)
            .with_max_number_bytes(128)
            .with_max_sse_line_bytes(512)
            .with_max_sse_frame_bytes(1024)
            .with_max_sse_accumulator_bytes(512),
        defaults
            .with_max_body_bytes(64)
            .with_max_string_bytes(64)
            .with_max_number_bytes(65)
            .with_max_sse_line_bytes(64)
            .with_max_sse_frame_bytes(64)
            .with_max_sse_accumulator_bytes(64),
        defaults
            .with_max_body_bytes(1024)
            .with_max_string_bytes(512)
            .with_max_number_bytes(128)
            .with_max_sse_line_bytes(512)
            .with_max_sse_frame_bytes(1024)
            .with_max_sse_accumulator_bytes(1025),
    ] {
        assert_codec_limits_rejected(limits);
    }
}

#[tokio::test]
async fn official_sdk_shaped_non_stream_flow_uses_exact_route_headers_and_proved_body() {
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let response = sdk_client_request(&Client::new(), &proxy, false)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response_json: Value = response.json().await.unwrap();
    assert_eq!(response_json["content"][0]["text"], EMAIL);

    let captures = upstream.captures.lock().await;
    assert_eq!(captures.len(), 1);
    let captured = &captures[0];
    assert_eq!(captured.path_and_query, "/v1/messages");
    assert_eq!(
        captured.headers.get("x-api-key").unwrap(),
        "sdk-synthetic-key"
    );
    assert_eq!(
        captured.headers.get("anthropic-version").unwrap(),
        "2023-06-01"
    );
    assert_eq!(
        captured.headers.get("content-type").unwrap(),
        "application/json"
    );
    for dropped in [
        "authorization",
        "cookie",
        "x-gaze-session-id",
        "x-stainless-lang",
        "x-stainless-package-version",
        "x-stainless-os",
        "x-stainless-arch",
        "x-stainless-runtime",
        "x-stainless-runtime-version",
    ] {
        assert!(captured.headers.get(dropped).is_none());
    }
    assert!(!captured
        .body
        .windows(EMAIL.len())
        .any(|window| window == EMAIL.as_bytes()));
    assert!(std::str::from_utf8(&captured.body)
        .unwrap()
        .contains("Email_1"));
}

#[tokio::test]
async fn direct_request_uses_the_configured_dictionary_bundle() {
    let upstream = spawn_upstream().await;
    let (pipeline, dictionaries) = dictionary_pipeline();
    let proxy = spawn_proxy_with_observability(
        AnthropicAdapter::new(upstream.origin.clone()),
        pipeline,
        dictionaries,
        None,
        None,
    )
    .await;
    let request = json!({
        "model": "claude-test",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": DICTIONARY_TERM}],
        "stream": false
    });
    let response = Client::new()
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "sdk-synthetic-key")
        .header("anthropic-version", "2023-06-01")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["content"][0]["text"],
        DICTIONARY_TERM
    );

    let captures = upstream.captures.lock().await;
    assert_eq!(captures.len(), 1);
    let body = std::str::from_utf8(&captures[0].body).unwrap();
    assert!(!body.contains(DICTIONARY_TERM));
    assert!(body.contains("catalog_title"));
}

#[tokio::test]
async fn direct_response_residual_rejects_a_dictionary_only_provider_term() {
    let upstream = spawn_upstream_with_provider_text(DICTIONARY_TERM).await;
    let (pipeline, dictionaries) = dictionary_pipeline();
    let proxy = spawn_proxy_with_observability(
        AnthropicAdapter::new(upstream.origin.clone()),
        pipeline,
        dictionaries,
        None,
        None,
    )
    .await;
    let request = json!({
        "model": "claude-test",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": "synthetic-safe"}],
        "stream": false
    });
    let response = Client::new()
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "sdk-synthetic-key")
        .header("anthropic-version", "2023-06-01")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert!(!response.status().is_success());
    let body = response.text().await.unwrap();
    assert!(!body.contains(DICTIONARY_TERM));
    assert_eq!(upstream.captures.lock().await.len(), 1);
}

#[tokio::test]
async fn direct_response_residual_uses_the_configured_document_locale_chain() {
    let upstream = spawn_upstream_with_provider_text(LOCALE_TERM).await;
    let proxy = spawn_proxy_with_observability(
        AnthropicAdapter::new(upstream.origin.clone()),
        document_locale_pipeline(),
        DictionaryBundle::default(),
        Some(LocaleChain::from_tags(vec![LocaleTag::DeDe])),
        None,
    )
    .await;
    let request = json!({
        "model": "claude-test",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": "synthetic-safe"}],
        "stream": false
    });
    let response = Client::new()
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "sdk-synthetic-key")
        .header("anthropic-version", "2023-06-01")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert!(!response.status().is_success());
    let body = response.text().await.unwrap();
    assert!(!body.contains(LOCALE_TERM));
    assert_eq!(upstream.captures.lock().await.len(), 1);
}

#[tokio::test]
async fn official_sdk_shaped_stream_flow_restores_only_after_complete_sse_proof() {
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let response = sdk_client_request(&Client::new(), &proxy, true)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let body = response.text().await.unwrap();
    assert!(body.contains(EMAIL));
    assert!(body.contains("event: message_stop"));
}

#[tokio::test]
async fn ephemeral_rejects_session_header_and_direct_route_is_exact() {
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let client = Client::new();

    let unexpected_session = sdk_client_request(&client, &proxy, false)
        .header("x-gaze-session-id", "123e4567-e89b-42d3-a456-426614174000")
        .send()
        .await
        .unwrap();
    assert_eq!(unexpected_session.status(), StatusCode::BAD_REQUEST);

    for path in ["/v1/messages/", "/v1/messages?synthetic=1"] {
        let response = client
            .post(format!("{}{}", proxy.base_url, path))
            .header("x-api-key", "sdk-synthetic-key")
            .header("anthropic-version", "2023-06-01")
            .json(&sdk_request(false))
            .send()
            .await
            .unwrap();
        assert!(!response.status().is_success());
    }
    let wrong_method = client
        .get(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "sdk-synthetic-key")
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap();
    assert!(!wrong_method.status().is_success());
    assert!(upstream.captures.lock().await.is_empty());
}

#[tokio::test]
async fn continuity_requires_canonical_uuid_v4_and_reuses_the_committed_mapping() {
    const SESSION_ID: &str = "123e4567-e89b-42d3-a456-426614174000";

    let upstream = spawn_upstream().await;
    let adapter = AnthropicAdapter::builder(upstream.origin.clone())
        .session_registry_config(SessionRegistryConfig::default())
        .build()
        .unwrap();
    let proxy = spawn_proxy(adapter).await;
    let client = Client::new();

    let missing = sdk_client_request(&client, &proxy, false)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let missing_error: Value = missing.json().await.unwrap();
    assert_eq!(
        missing_error["error"]["code"],
        Value::String("SessionIdentityRequired".to_string())
    );

    for invalid in [
        "synthetic-session",
        "123e4567-e89b-12d3-a456-426614174000",
        "123e4567-e89b-42d3-7456-426614174000",
        "123E4567-E89B-42D3-A456-426614174000",
    ] {
        let response = sdk_client_request(&client, &proxy, false)
            .header("x-gaze-session-id", invalid)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert!(upstream.captures.lock().await.is_empty());

    for _ in 0..2 {
        let response = sdk_client_request(&client, &proxy, false)
            .header("x-gaze-session-id", SESSION_ID)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response_json: Value = response.json().await.unwrap();
        assert_eq!(response_json["content"][0]["text"], EMAIL);
    }

    let captures = upstream.captures.lock().await;
    assert_eq!(captures.len(), 2);
    let first: Value = serde_json::from_slice(&captures[0].body).unwrap();
    let second: Value = serde_json::from_slice(&captures[1].body).unwrap();
    assert_eq!(
        first["messages"][0]["content"],
        second["messages"][0]["content"]
    );
    assert_ne!(first["messages"][0]["content"], EMAIL);
    assert!(captures
        .iter()
        .all(|capture| capture.headers.get("x-gaze-session-id").is_none()));
}

#[tokio::test]
async fn trusted_principal_resolution_precedes_request_body_materialization() {
    let upstream = spawn_upstream().await;
    let called = Arc::new(AtomicBool::new(false));
    let adapter = AnthropicAdapter::builder(upstream.origin.clone())
        .principal_resolver(Arc::new(RecordingResolver {
            called: Arc::clone(&called),
        }))
        .build()
        .unwrap();
    let proxy = spawn_proxy(adapter).await;
    let (body_sender, body_receiver) = tokio::sync::mpsc::channel(1);
    let request = Client::new()
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("content-type", "application/json")
        .header("x-api-key", "sdk-synthetic-key")
        .header("anthropic-version", "2023-06-01")
        .header("x-gaze-session-id", "123e4567-e89b-42d3-a456-426614174000")
        .body(reqwest::Body::wrap_stream(
            tokio_stream::wrappers::ReceiverStream::new(body_receiver),
        ));
    let request_task = tokio::spawn(async move { request.send().await.unwrap() });

    tokio::time::timeout(Duration::from_secs(60), async {
        while !called.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("resolver must run while the body stream is still withheld");
    body_sender
        .send(Ok::<_, std::io::Error>(Bytes::from(
            serde_json::to_vec(&sdk_request(false)).unwrap(),
        )))
        .await
        .unwrap();
    drop(body_sender);

    assert_eq!(request_task.await.unwrap().status(), StatusCode::OK);
    assert_eq!(upstream.captures.lock().await.len(), 1);
}

#[tokio::test]
async fn newly_exposed_token_gap_in_mutable_text_round_trips() {
    let upstream = spawn_upstream().await;
    // Model the context-sensitive finding without requiring a downloaded NER model:
    // the cue matches at the end of a token gap, not inside the original sentence.
    let pipeline = Pipeline::builder()
        .detector(RegexDetector::new("Schmidt", PiiClass::Name).unwrap())
        .detector(RegexDetector::new("doc-account", PiiClass::Custom("account".into())).unwrap())
        .detector(RegexDetector::new("IBAN $", PiiClass::Organization).unwrap())
        .rule(DefaultRule::new(Action::Tokenize))
        .build()
        .unwrap();
    let proxy = spawn_proxy_with_observability(
        AnthropicAdapter::new(upstream.origin.clone()),
        pipeline,
        DictionaryBundle::default(),
        None,
        None,
    )
    .await;
    let original = "Dr. Schmidt wrote. Pay to IBAN doc-account.";
    let mut body = sdk_request(false);
    body["messages"][0]["content"] = json!(original);
    let response = sdk_client_request(&Client::new(), &proxy, false)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap()["content"][0]["text"],
        original
    );
    let captures = upstream.captures.lock().await;
    assert_eq!(captures.len(), 1);
    let wire = std::str::from_utf8(&captures[0].body).unwrap();
    assert!(!wire.contains("Schmidt") && !wire.contains("doc-account"));
    assert!(
        !wire.contains("IBAN"),
        "the proof's remaining finding must be protected"
    );
}

#[tokio::test]
async fn split_logical_domain_rejects_before_upstream_io() {
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    // A changed field makes the request eligible for repair, but the remaining
    // cross-block match cannot be repaired by protecting each field independently.
    let body = br#"{"model":"claude-test","max_tokens":32,"messages":[{"role":"user","content":[{"type":"text","text":"alice@example.invalid and alice@"},{"type":"text","text":"example.invalid"}]}]}"#;

    let response = sdk_client_request(&Client::new(), &proxy, false)
        .body(body.as_slice())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let error: Value = response.json().await.unwrap();
    assert_eq!(
        error["error"]["code"],
        Value::String("ControlWouldMutate".to_string())
    );
    assert!(upstream.captures.lock().await.is_empty());
}

#[tokio::test]
async fn opaque_carrier_error_names_only_structural_location_and_phase() {
    const CARRIER: &str = "data:text/plain,SYNTHETIC-CARRIER-SECRET";
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let request = json!({
        "model": "claude-test",
        "max_tokens": 32,
        "system": [
            {"type": "text", "text": "synthetic preface"},
            {"type": "text", "text": format!("ordinary prefix {CARRIER}")},
        ],
        "messages": [{"role": "user", "content": "synthetic"}],
    });

    let response = sdk_client_request(&Client::new(), &proxy, false)
        .body(serde_json::to_vec(&request).unwrap())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = response.bytes().await.unwrap();
    let error: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error["error"]["code"], "OpaqueMediaUninspected");
    assert_eq!(error["error"]["phase"], "RequestTransform");
    assert_eq!(error["error"]["carrier"]["scheme"], "data:");
    assert_eq!(
        error["error"]["carrier"]["span"]["byte_offset"],
        "ordinary prefix ".len()
    );
    assert_eq!(error["error"]["carrier"]["span"]["byte_length"], 5);
    assert_eq!(error["error"]["carrier"]["content_block_index"], 1);
    let rendered = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(!rendered.contains(CARRIER));
    assert!(!rendered.contains("SYNTHETIC-CARRIER-SECRET"));
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
    assert!(upstream.captures.lock().await.is_empty());
}

#[tokio::test]
async fn split_opaque_carriers_reject_across_complete_request_views_without_side_effects() {
    let upstream = spawn_upstream().await;
    let logger = CountingRedactionLogger::default();
    let (inspection, consumer, sink) = counting_inspection();
    let proxy = spawn_proxy_with_observability(
        AnthropicAdapter::new(upstream.origin.clone()),
        email_pipeline().with_redaction_logger(logger.clone()),
        DictionaryBundle::default(),
        None,
        Some((inspection, consumer)),
    )
    .await;
    let encoded_left = "A".repeat(32);
    let encoded_right = "B".repeat(32);
    let requests = [
        json!({
            "model": "claude-test",
            "max_tokens": 32,
            "system": "da",
            "messages": [{"role": "user", "content": "ta:text/plain,synthetic"}]
        }),
        json!({
            "model": "claude-test",
            "max_tokens": 32,
            "tools": [{
                "name": "data",
                "description": ":text/plain",
                "input_schema": {"type": "object"}
            }],
            "messages": [{"role": "user", "content": "synthetic"}]
        }),
        json!({
            "model": "claude-test",
            "max_tokens": 32,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "fi"},
                    {"type": "text", "text": "le:synthetic"}
                ]
            }]
        }),
        json!({
            "model": "claude-test",
            "max_tokens": 32,
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_synthetic",
                    "name": "synthetic_tool",
                    "input": {"fragments": ["%", "2f"]}
                }]
            }]
        }),
        json!({
            "model": "claude-test",
            "max_tokens": 32,
            "messages": [{
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "da"},
                    {"type": "redacted_thinking", "data": "opaque-synthetic-data"},
                    {"type": "text", "text": "ta:text/plain,synthetic"}
                ]
            }]
        }),
        json!({
            "model": "claude-test",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "synthetic"}],
            "metadata": {"fragments": [encoded_left, encoded_right]}
        }),
    ];

    for request in requests {
        let response = sdk_client_request(&Client::new(), &proxy, false)
            .body(serde_json::to_vec(&request).unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let error: Value = response.json().await.unwrap();
        assert_eq!(
            error["error"]["code"],
            Value::String("OpaqueMediaUninspected".to_string())
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(logger.len(), 0);
        assert_eq!(sink.len(), 0);
        assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
        assert!(upstream.captures.lock().await.is_empty());
    }
}

#[tokio::test]
async fn production_pipeline_rejects_split_url_carrier_json() {
    // End-to-end: the client request carries `alice@example.invalid`; the proxy
    // pseudonymizes it; the mock upstream returns two `text` blocks assembling
    // `http` + `s://evil.example.invalid/<token>`. After restoration the concatenation
    // is `https://evil.example.invalid/alice@example.invalid`, which the cross-block
    // guard rejects. The response must not reach the client and no PII may leak.
    let upstream = spawn_upstream_with_split_carrier().await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let request = json!({
        "model": "claude-test",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": EMAIL}],
        "stream": false
    });
    let response = Client::new()
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "sdk-synthetic-key")
        .header("anthropic-version", "2023-06-01")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert!(!response.status().is_success());
    let body = response.text().await.unwrap();
    assert!(!body.contains(EMAIL));
    assert!(!body.contains("s://evil.example.invalid"));
    assert_eq!(upstream.captures.lock().await.len(), 1);
}

#[tokio::test]
async fn production_pipeline_rejects_split_url_carrier_sse() {
    // Same split-URL carrier as the JSON case, delivered as two SSE text blocks. The
    // cross-block guard rejects the reassembled carrier at the end of the stream, so
    // the proxy replays only the constant safe error frame and the restored PII never
    // reaches the client.
    let upstream = spawn_upstream_with_split_carrier().await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let request = json!({
        "model": "claude-test",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": EMAIL}],
        "stream": true
    });
    let response = Client::new()
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "sdk-synthetic-key")
        .header("anthropic-version", "2023-06-01")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.bytes().await.unwrap();
    assert_eq!(body, ANTHROPIC_PROXY_ERROR_FRAME);
    assert!(!body
        .windows(EMAIL.len())
        .any(|window| window == EMAIL.as_bytes()));
    assert_eq!(upstream.captures.lock().await.len(), 1);
}

#[tokio::test]
async fn joined_opaque_guard_preserves_signed_bytes_without_a_joined_finding() {
    const SIGNED_BLOCK: &[u8] = br#"{"type":"redacted_thinking","data":"opaque-synthetic-data"}"#;
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let body = br#"{"model":"claude-test","max_tokens":32,"messages":[{"role":"assistant","content":[{"type":"text","text":"synthetic"},{"type":"redacted_thinking","data":"opaque-synthetic-data"},{"type":"text","text":"continuation"}]}]}"#;

    let response = sdk_client_request(&Client::new(), &proxy, false)
        .body(body.as_slice())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 1);
    let captures = upstream.captures.lock().await;
    assert_eq!(captures.len(), 1);
    assert!(captures[0]
        .body
        .windows(SIGNED_BLOCK.len())
        .any(|window| window == SIGNED_BLOCK));
}

#[tokio::test]
async fn beta_header_is_denied_by_default_and_forwarded_only_when_allowlisted() {
    const BETA: &str = "tools-2025-01-01";

    let upstream = spawn_upstream().await;
    let default_proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let denied = sdk_client_request(&Client::new(), &default_proxy, false)
        .header("anthropic-beta", BETA)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    assert!(upstream.captures.lock().await.is_empty());
    drop(default_proxy);

    let adapter = AnthropicAdapter::builder(upstream.origin.clone())
        .allow_beta(BETA)
        .unwrap()
        .build()
        .unwrap();
    let allowlisted_proxy = spawn_proxy(adapter).await;
    let allowed = sdk_client_request(&Client::new(), &allowlisted_proxy, false)
        .header("anthropic-beta", BETA)
        .header("x-gaze-session-id", "123e4567-e89b-42d3-a456-426614174000")
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
    let captures = upstream.captures.lock().await;
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].headers.get("anthropic-beta").unwrap(), BETA);
}

#[tokio::test]
async fn stream_rate_limit_is_an_ordinary_429_with_validated_retry_after() {
    let upstream = spawn_upstream_with_rate_limit(true).await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let response = sdk_client_request(&Client::new(), &proxy, true)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers().get("retry-after").unwrap(), "7");
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    let body = response.bytes().await.unwrap();
    assert!(!body
        .windows(b"event:".len())
        .any(|window| window == b"event:"));
    assert_eq!(upstream.captures.lock().await.len(), 1);
}

#[tokio::test]
async fn duplicate_and_folded_singleton_headers_fail_closed_before_upstream_io() {
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let client = Client::new();

    let duplicate_key = sdk_client_request(&client, &proxy, false)
        .header("x-api-key", "second-synthetic-key")
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate_key.status(), StatusCode::BAD_REQUEST);

    let duplicate_version = sdk_client_request(&client, &proxy, false)
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate_version.status(), StatusCode::BAD_REQUEST);

    let folded_key = client
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "first-synthetic-key, second-synthetic-key")
        .header("anthropic-version", "2023-06-01")
        .json(&sdk_request(false))
        .send()
        .await
        .unwrap();
    assert_eq!(folded_key.status(), StatusCode::BAD_REQUEST);

    let oversized_key = client
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "k".repeat(8 * 1024 + 1))
        .header("anthropic-version", "2023-06-01")
        .json(&sdk_request(false))
        .send()
        .await
        .unwrap();
    assert!(!oversized_key.status().is_success());

    let mut excessive_headers = client
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "sdk-synthetic-key")
        .header("anthropic-version", "2023-06-01");
    for index in 0..65 {
        excessive_headers = excessive_headers.header(format!("x-synthetic-{index}"), "bounded");
    }
    let excessive_headers = excessive_headers
        .json(&sdk_request(false))
        .send()
        .await
        .unwrap();
    assert!(!excessive_headers.status().is_success());
    assert!(upstream.captures.lock().await.is_empty());
    drop(proxy);

    let continuity = spawn_proxy(
        AnthropicAdapter::builder(upstream.origin.clone())
            .build()
            .unwrap(),
    )
    .await;
    let duplicate_session = sdk_client_request(&client, &continuity, false)
        .header("x-gaze-session-id", "123e4567-e89b-42d3-a456-426614174000")
        .header("x-gaze-session-id", "123e4567-e89b-42d3-a456-426614174000")
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate_session.status(), StatusCode::BAD_REQUEST);
    assert!(upstream.captures.lock().await.is_empty());
}

#[tokio::test]
async fn closed_errors_and_debug_omit_credentials_pii_and_upstream_text() {
    let raw_origin = "https://synthetic:credential@127.0.0.1?private=term";
    let error = AnthropicAdapter::builder(Url::parse(raw_origin).unwrap())
        .build()
        .unwrap_err();
    for rendered in [format!("{error}"), format!("{error:?}")] {
        assert!(!rendered.contains("credential"));
        assert!(!rendered.contains("example.invalid"));
        assert!(!rendered.contains("private"));
    }

    let upstream = spawn_upstream().await;
    let adapter = AnthropicAdapter::new(upstream.origin.clone());
    let rendered_adapter = format!("{adapter:?}");
    assert!(!rendered_adapter.contains(upstream.origin.as_str()));
    let proxy = spawn_proxy(adapter).await;
    let response = Client::new()
        .post(format!("{}/v1/messages", proxy.base_url))
        .header("x-api-key", "sdk-synthetic-key")
        .json(&sdk_request(false))
        .send()
        .await
        .unwrap();
    let body = response.text().await.unwrap();
    for forbidden in ["sdk-synthetic-key", EMAIL, upstream.origin.as_str()] {
        assert!(!body.contains(forbidden));
    }
    assert!(upstream.captures.lock().await.is_empty());
}

#[tokio::test]
async fn late_stream_proof_failure_emits_only_the_constant_safe_error_frame() {
    let upstream = spawn_upstream_with_mode(false, true, false, false, None).await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let response = sdk_client_request(&Client::new(), &proxy, true)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap(), ANTHROPIC_PROXY_ERROR_FRAME);
    assert_eq!(upstream.captures.lock().await.len(), 1);
}

#[tokio::test]
async fn delayed_stream_emits_only_the_compiled_ping_before_proved_replay() {
    let upstream = spawn_upstream_with_mode(false, false, true, false, None).await;
    let adapter = AnthropicAdapter::builder(upstream.origin.clone())
        .ping_interval(Duration::from_secs(1))
        .unwrap()
        .build()
        .unwrap();
    let proxy = spawn_proxy(adapter).await;
    let response = sdk_client_request(&Client::new(), &proxy, true)
        .header("x-gaze-session-id", "123e4567-e89b-42d3-a456-426614174000")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.bytes().await.unwrap();
    assert!(body.starts_with(ANTHROPIC_PROXY_PING_FRAME));
    assert!(body
        .windows(EMAIL.len())
        .any(|window| window == EMAIL.as_bytes()));
    assert_eq!(upstream.captures.lock().await.len(), 1);
}

#[tokio::test]
#[ignore = "requires GAZE_OFFICIAL_SDK_PYTHON pointing to Python with the official anthropic package"]
async fn unmodified_official_python_sdk_runs_non_stream_and_stream_against_loopback() {
    let python = std::env::var_os("GAZE_OFFICIAL_SDK_PYTHON")
        .expect("GAZE_OFFICIAL_SDK_PYTHON must identify the prepared SDK interpreter");
    let upstream = spawn_upstream_with_mode(false, false, true, false, None).await;
    let proxy = spawn_proxy(
        AnthropicAdapter::builder(upstream.origin.clone())
            .ping_interval(Duration::from_secs(1))
            .unwrap()
            .build()
            .unwrap(),
    )
    .await;
    let script_path =
        std::env::temp_dir().join(format!("gaze-anthropic-sdk-{}.py", std::process::id()));
    std::fs::write(
        &script_path,
        r#"import os
import anthropic

client = anthropic.Anthropic(
    api_key="sdk-synthetic-key",
    base_url=os.environ["ANTHROPIC_BASE_URL"],
    default_headers={"x-gaze-session-id": "123e4567-e89b-42d3-a456-426614174000"},
)
request = {
    "model": "claude-test",
    "max_tokens": 32,
    "messages": [{"role": "user", "content": "alice@example.invalid"}],
}
message = client.messages.create(**request)
print(message.content[0].text)
with client.messages.stream(**request) as stream:
    print("".join(stream.text_stream))
"#,
    )
    .unwrap();
    let base_url = proxy.base_url.clone();
    let script_for_process = script_path.clone();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(python)
            .arg(script_for_process)
            .env("ANTHROPIC_BASE_URL", base_url)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    std::fs::remove_file(script_path).unwrap();

    assert!(
        output.status.success(),
        "official SDK failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .matches(EMAIL)
            .count(),
        2
    );
    let captures = upstream.captures.lock().await;
    assert_eq!(captures.len(), 2);
    for captured in captures.iter() {
        assert_eq!(captured.path_and_query, "/v1/messages");
        assert_eq!(
            captured.headers.get("x-api-key").unwrap(),
            "sdk-synthetic-key"
        );
        assert_eq!(
            captured.headers.get("anthropic-version").unwrap(),
            "2023-06-01"
        );
        for dropped in [
            "authorization",
            "cookie",
            "user-agent",
            "x-gaze-session-id",
            "x-stainless-lang",
            "x-stainless-package-version",
            "x-stainless-os",
            "x-stainless-arch",
            "x-stainless-runtime",
            "x-stainless-runtime-version",
        ] {
            assert!(captured.headers.get(dropped).is_none());
        }
        assert!(!captured
            .body
            .windows(EMAIL.len())
            .any(|window| window == EMAIL.as_bytes()));
    }
    let first: Value = serde_json::from_slice(&captures[0].body).unwrap();
    let second: Value = serde_json::from_slice(&captures[1].body).unwrap();
    assert_eq!(
        first["messages"][0]["content"],
        second["messages"][0]["content"]
    );
}

#[path = "support/route_net.rs"]
mod route_net;

fn route_net_pipeline(error: bool, hits: Arc<AtomicUsize>) -> Pipeline {
    Pipeline::builder()
        .detector(RegexDetector::new("alice@example\\.invalid", PiiClass::Email).unwrap())
        .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
        .rule(DefaultRule::new(Action::Preserve))
        .register_safety_net(route_net::RouteNet { error, hits })
        .build()
        .unwrap()
}

/// A surfaced marker the net flags is resolved into a token before admission, the same
/// Resolve step `gaze clean` runs. A net error still refuses before provider I/O.
#[tokio::test]
async fn configured_net_direct_request_resolves_or_rejects_before_provider_io() {
    let mut observations = Vec::new();
    for error in [false, true] {
        let upstream = spawn_upstream_with_provider_text("benign").await;
        let hits = Arc::new(AtomicUsize::new(0));
        let proxy = spawn_proxy_with_observability(
            AnthropicAdapter::new(upstream.origin.clone()),
            route_net_pipeline(error, hits.clone()),
            DictionaryBundle::default(),
            None,
            None,
        )
        .await;
        let mut request = sdk_request(false);
        request["messages"][0]["content"] = json!(route_net::RESIDUAL);
        let response = sdk_client_request(&Client::new(), &proxy, false)
            .json(&request)
            .send()
            .await
            .unwrap();
        let accepted = response.status().is_success();
        assert!(!response.text().await.unwrap().contains(route_net::RESIDUAL));
        let captures = upstream.captures.lock().await;
        let raw_on_wire = captures
            .iter()
            .any(|capture| String::from_utf8_lossy(&capture.body).contains(route_net::RESIDUAL));
        observations.push((
            error,
            accepted,
            upstream.connections.load(Ordering::SeqCst),
            captures.len(),
            raw_on_wire,
            hits.load(Ordering::SeqCst),
        ));
    }
    for row in &observations {
        let resolved = !row.0;
        assert_eq!(
            (row.1, row.3),
            if resolved { (true, 1) } else { (false, 0) },
            "(error, accepted, provider connections, provider calls, raw on wire, net marker hits): {observations:?}"
        );
        if !resolved {
            assert_eq!(row.2, 0, "{observations:?}");
        }
        assert!(!row.4, "raw marker on the wire: {observations:?}");
    }
}

#[tokio::test]
async fn configured_net_direct_response_rejects_after_one_provider_call() {
    for error in [false, true] {
        let upstream = spawn_upstream_with_provider_text(route_net::RESIDUAL).await;
        let hits = Arc::new(AtomicUsize::new(0));
        let proxy = spawn_proxy_with_observability(
            AnthropicAdapter::new(upstream.origin.clone()),
            route_net_pipeline(error, hits.clone()),
            DictionaryBundle::default(),
            None,
            None,
        )
        .await;
        let response = sdk_client_request(&Client::new(), &proxy, false)
            .send()
            .await
            .unwrap();
        assert!(!response.status().is_success());
        assert!(!response.text().await.unwrap().contains(route_net::RESIDUAL));
        assert_eq!(upstream.captures.lock().await.len(), 1);
        assert!(hits.load(Ordering::SeqCst) > 0);
    }
}

#[path = "support/admission_net.rs"]
mod admission_net;

#[tokio::test]
async fn admission_reflags_and_resolvable_spills_restore_and_reuse_tokens_but_bad_reports_never_send(
) {
    use admission_net::{AdmissionNet, Mode};
    for mode in [Mode::Reflag, Mode::Malformed, Mode::Spill, Mode::Error] {
        let upstream = spawn_upstream().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let pipeline = Pipeline::builder()
            .detector(RegexDetector::emails().unwrap())
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .register_safety_net(AdmissionNet {
                mode,
                hits: hits.clone(),
            })
            .enable_prefix_cache()
            .build()
            .unwrap();
        let adapter = AnthropicAdapter::builder(upstream.origin.clone())
            .session_registry_config(SessionRegistryConfig::default())
            .build()
            .unwrap();
        let proxy = spawn_proxy_with_observability(
            adapter,
            pipeline,
            DictionaryBundle::default(),
            None,
            None,
        )
        .await;
        let mut request = sdk_request(false);
        let original = format!("{EMAIL} tail");
        request["messages"][0]["content"] = json!(original);
        let mut previous = None;
        for _ in 0..2 {
            let response = sdk_client_request(&Client::new(), &proxy, false)
                .header("x-gaze-session-id", "123e4567-e89b-42d3-a456-426614174000")
                .json(&request)
                .send()
                .await
                .unwrap();
            // A spill covers raw bytes after the token; Resolve tokenizes them.
            let accepted = matches!(mode, Mode::Reflag | Mode::Spill);
            assert_eq!(response.status().is_success(), accepted, "{mode:?}");
            if accepted {
                let body: Value = response.json().await.unwrap();
                assert_eq!(body["content"][0]["text"], original);
                let captures = upstream.captures.lock().await;
                let captured: Value =
                    serde_json::from_slice(&captures.last().unwrap().body).unwrap();
                let protected = captured["messages"][0]["content"].clone();
                assert!(!protected.to_string().contains(EMAIL));
                if matches!(mode, Mode::Spill) {
                    assert!(!protected.to_string().contains("tail"), "{protected}");
                }
                if let Some(previous) = previous {
                    assert_eq!(protected, previous);
                }
                previous = Some(protected.clone());
                // The second request supplies the owned token, exercising the reuse path.
                request["messages"][0]["content"] = protected;
            } else {
                assert!(!response.text().await.unwrap().contains(EMAIL));
            }
        }
        assert!(hits.load(Ordering::SeqCst) > 0);
        let captures = upstream.captures.lock().await;
        let accepted = matches!(mode, Mode::Reflag | Mode::Spill);
        assert_eq!(captures.len(), if accepted { 2 } else { 0 });
        if !accepted {
            assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test]
async fn no_net_remains_an_explicit_request_coverage_limit() {
    let upstream = spawn_upstream_with_provider_text("benign").await;
    let pipeline = Pipeline::builder()
        .detector(RegexDetector::new(r"alice@example\.invalid", PiiClass::Email).unwrap())
        .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
        .rule(DefaultRule::new(Action::Preserve))
        .build()
        .unwrap();
    let proxy = spawn_proxy_with_observability(
        AnthropicAdapter::new(upstream.origin.clone()),
        pipeline,
        DictionaryBundle::default(),
        None,
        None,
    )
    .await;
    let mut request = sdk_request(false);
    request["messages"][0]["content"] = json!(route_net::RESIDUAL);
    let response = sdk_client_request(&Client::new(), &proxy, false)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let captures = upstream.captures.lock().await;
    assert_eq!(captures.len(), 1);
    assert!(String::from_utf8_lossy(&captures[0].body).contains(route_net::RESIDUAL));
}

#[path = "support/fallback_redacting_net.rs"]
mod fallback_redacting_net;

/// A configured net that REDACTS rather than resolves must still stop provider-origin PII.
///
/// `configured_net_direct_response_rejects_after_one_provider_call` above covers the
/// resolve-SUCCESS half: the single suspect becomes a token whose `raw_span` points into the
/// candidate the validator was given, and `PipelineResponseResidualValidator::validate` rejects
/// it for lying outside every authorized output range.
///
/// This is the resolve-FAILURE half: the suspect is routed into the Redact fallback instead.
/// When that fallback deleted, it emitted no manifest entry, `validate`'s loop over the manifest
/// never ran, and only the `manifest_accounts_for_every_change` precondition stood between the
/// client and the raw bytes. The fallback now records its `[REDACTED:<class>]` marker as a
/// manifest entry, so `validate` tests that entry's `raw_span` against `authorized_output_ranges`
/// and rejects on the ordinary path. `safety_net_fallback_redaction_state.rs` pins that the entry
/// is really there.
///
/// Covered for both wire formats the direct path serves, because the validator sits behind
/// both: the buffered JSON body and each SSE `text_delta`.
#[tokio::test]
async fn regression_fallback_redaction_does_not_admit_provider_origin_pii() {
    use fallback_redacting_net::{FallbackRedactingNet, MARKER};

    for stream in [false, true] {
        let upstream = spawn_upstream_with_provider_text(MARKER).await;
        let hits = Arc::new(AtomicUsize::new(0));
        let pipeline = Pipeline::builder()
            .detector(RegexDetector::new("alice@example\\.invalid", PiiClass::Email).unwrap())
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .register_safety_net(FallbackRedactingNet { hits: hits.clone() })
            .build()
            .unwrap();
        let proxy = spawn_proxy_with_observability(
            AnthropicAdapter::new(upstream.origin.clone()),
            pipeline,
            DictionaryBundle::default(),
            None,
            None,
        )
        .await;

        let response = sdk_client_request(&Client::new(), &proxy, stream)
            .send()
            .await
            .unwrap();
        let status_ok = response.status().is_success();
        let returned = response.text().await.unwrap();

        // Control: a net that never fired would make every assertion below vacuous.
        assert!(
            hits.load(Ordering::SeqCst) > 0,
            "stream={stream}: the net must have seen the marker"
        );
        assert_eq!(
            upstream.captures.lock().await.len(),
            1,
            "stream={stream}: exactly one provider call"
        );
        assert!(
            !returned.contains(MARKER),
            "stream={stream}: provider-origin PII reached the client after a successful \
             fallback redaction: {returned}"
        );
        // The buffered path can still choose its status code; the streaming path has already
        // sent its head, so it fails closed in band with the frozen error frame instead.
        if stream {
            assert!(
                returned.contains("proxy_validation_failed"),
                "stream={stream}: the stream must carry the frozen error frame: {returned}"
            );
        } else {
            assert!(
                !status_ok,
                "stream={stream}: the proxy must fail closed on provider-origin PII"
            );
        }
    }
}

#[path = "support/date_net.rs"]
mod date_net;

/// On the codec path: a net-flagged date is tokenized before admission, forwarded
/// as a token, and restored in the response, instead of refusing the request.
#[tokio::test]
async fn regression_3847_direct_net_flagged_dates_are_tokenized_forwarded_and_restored() {
    for original in [
        format!("Invoice date {}.", date_net::ISO_DATE),
        format!("born on {}.", date_net::WRITTEN_DATE),
    ] {
        let upstream = spawn_upstream().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let pipeline = Pipeline::builder()
            .detector(RegexDetector::emails().unwrap())
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Tokenize))
            .register_safety_net(date_net::DateNet { hits: hits.clone() })
            .build()
            .unwrap();
        let proxy = spawn_proxy_with_observability(
            AnthropicAdapter::new(upstream.origin.clone()),
            pipeline,
            DictionaryBundle::default(),
            None,
            None,
        )
        .await;
        let mut request = sdk_request(false);
        request["messages"][0]["content"] = json!(original);
        let response = sdk_client_request(&Client::new(), &proxy, false)
            .json(&request)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "{original}: {status} {body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["content"][0]["text"], original);
        let captures = upstream.captures.lock().await;
        assert_eq!(captures.len(), 1);
        let forwarded = String::from_utf8_lossy(&captures[0].body);
        assert!(!forwarded.contains(date_net::ISO_DATE), "{forwarded}");
        assert!(!forwarded.contains(date_net::WRITTEN_DATE), "{forwarded}");
        assert!(forwarded.contains(":Custom:date_1>"), "{forwarded}");
        assert!(hits.load(Ordering::SeqCst) > 0);
    }
}

/// Parity on the codec path: the proxy forwards exactly what `gaze clean` /
/// `gaze daemon` produce for the same text and policy (session hex aside).
#[tokio::test]
async fn regression_3847_direct_proxy_forwards_what_clean_produces() {
    let pipeline = || {
        Pipeline::builder()
            .detector(RegexDetector::emails().unwrap())
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Tokenize))
            .register_safety_net(date_net::DateNet {
                hits: Arc::default(),
            })
            .build()
            .unwrap()
    };
    let reference = pipeline();
    for original in date_net::PARITY_INPUTS {
        let upstream = spawn_upstream().await;
        let proxy = spawn_proxy_with_observability(
            AnthropicAdapter::new(upstream.origin.clone()),
            pipeline(),
            DictionaryBundle::default(),
            None,
            None,
        )
        .await;
        let mut request = sdk_request(false);
        request["messages"][0]["content"] = json!(original);
        let response = sdk_client_request(&Client::new(), &proxy, false)
            .json(&request)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
        assert!(status.is_success(), "{original}: {body}");
        assert_eq!(body["content"][0]["text"], *original);
        let captures = upstream.captures.lock().await;
        let forwarded: Value = serde_json::from_slice(&captures[0].body).unwrap();
        assert_eq!(
            date_net::without_session_hex(forwarded["messages"][0]["content"].as_str().unwrap()),
            date_net::clean_reference(&reference, original),
            "{original}"
        );
    }
}

#[path = "support/second_opinion_net.rs"]
mod second_opinion_net;

fn second_opinion_pipeline() -> Pipeline {
    Pipeline::builder()
        .detector(RegexDetector::emails().unwrap())
        .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
        .rule(DefaultRule::new(Action::Preserve))
        .register_safety_net(second_opinion_net::SecondOpinionNet)
        .build()
        .unwrap()
}

/// Part (b) on the codec path: the refusal names the typed `ProtectionError` variant, the
/// fallback reason and the suspect classes, never the flagged bytes.
#[tokio::test]
async fn regression_3847_direct_refusal_body_is_typed_and_carries_no_pii() {
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy_with_observability(
        AnthropicAdapter::new(upstream.origin.clone()),
        second_opinion_pipeline(),
        DictionaryBundle::default(),
        None,
        None,
    )
    .await;
    let mut request = sdk_request(false);
    request["messages"][0]["content"] = json!(second_opinion_net::TEXT);
    let response = sdk_client_request(&Client::new(), &proxy, false)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response.text().await.unwrap();
    assert!(!body.contains("alpha"), "{body}");
    assert!(!body.contains("beta"), "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["error"]["code"], "ProtectionRefused", "{body}");
    assert_eq!(
        body["error"]["refusal"],
        json!({
            "error": "Residual",
            "fallback_reason": "residual_suspect",
            "suspect_classes": ["name", "location"],
        })
    );
    assert_eq!(upstream.captures.lock().await.len(), 0);
}

#[path = "support/stderr_child.rs"]
mod stderr_child;

/// Child of `regression_3847_direct_refusal_log_line_is_exactly_the_typed_refusal`: one refused
/// request, so its process stderr holds exactly what the proxy logs for a refusal.
#[tokio::test]
#[ignore = "child process of regression_3847_direct_refusal_log_line_is_exactly_the_typed_refusal"]
async fn direct_refusal_log_child() {
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy_with_observability(
        AnthropicAdapter::new(upstream.origin.clone()),
        second_opinion_pipeline(),
        DictionaryBundle::default(),
        None,
        None,
    )
    .await;
    let mut request = sdk_request(false);
    request["messages"][0]["content"] = json!(second_opinion_net::TEXT);
    let response = sdk_client_request(&Client::new(), &proxy, false)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(upstream.captures.lock().await.len(), 0);
}

/// Part (b) on the codec path: the proxy log carries the refusal's reason and never the
/// text. The whole stderr of a refused request is one line, byte for byte.
#[test]
fn regression_3847_direct_refusal_log_line_is_exactly_the_typed_refusal() {
    assert_eq!(
        stderr_child::stderr_of("direct_refusal_log_child"),
        "gaze-proxy: request refused: \
         {\"error\":\"Residual\",\"fallback_reason\":\"residual_suspect\",\
         \"suspect_classes\":[\"name\",\"location\"]}\n"
    );
}

#[path = "support/late_date_net.rs"]
mod late_date_net;

/// PR #660 review repro on the codec path: the proxy runs the Resolve step of
/// `gaze clean --safety-net-fallback strict`, so a finding only the net's re-run makes is
/// refused, where clean's default `redact` fallback tokenizes it. Pinned so that closing this
/// gap is a deliberate change.
#[tokio::test]
async fn regression_3847_direct_late_net_finding_is_refused() {
    let pipeline = Pipeline::builder()
        .detector(RegexDetector::emails().unwrap())
        .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
        .rule(DefaultRule::new(Action::Tokenize))
        .register_safety_net(late_date_net::LateDateNet)
        .build()
        .unwrap();
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy_with_observability(
        AnthropicAdapter::new(upstream.origin.clone()),
        pipeline,
        DictionaryBundle::default(),
        None,
        None,
    )
    .await;
    let mut request = sdk_request(false);
    request["messages"][0]["content"] = json!(late_date_net::TEXT);
    let response = sdk_client_request(&Client::new(), &proxy, false)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "ProtectionRefused", "{body}");
    assert_eq!(
        body["error"]["refusal"],
        json!({
            "error": "Residual",
            "fallback_reason": "residual_suspect",
            "suspect_classes": ["custom:date", "custom:username"],
        })
    );
    assert_eq!(upstream.captures.lock().await.len(), 0);
}

fn claude_code_request() -> Value {
    json!({
        "model": "claude-test",
        "max_tokens": 32,
        "messages": [{"role": "user", "content": EMAIL}],
        "system": [{"type": "text", "text": "Owner alice@example.invalid; see https://example.invalid/alice@example.invalid"}],
        "tools": [{
            "name": "lookup",
            "description": "Contact tool@example.invalid; docs http://example.invalid/tools",
            "input_schema": {"type": "object", "properties": {"email": {"type": "string"}}}
        }],
        "thinking": {"type": "adaptive", "display": "summarized"},
        "output_config": {"effort": "medium", "format": {
            "type": "json_schema",
            "schema": {"type": "object", "properties": {
                "schema@example.invalid": {"type": "string", "description": "format@example.invalid"}
            }, "required": ["schema@example.invalid"]}
        }},
        "context_management": {"edits": [
            {"type": "clear_thinking_20251015", "keep": {"type": "thinking_turns", "value": 2}},
            {"type": "clear_tool_uses_20250919", "trigger": {"type": "input_tokens", "value": 8000},
             "keep": {"type": "tool_uses", "value": 3}, "exclude_tools": ["lookup"], "clear_tool_inputs": true},
            {"type": "compact_20260112", "instructions": "Retain context@example.invalid", "pause_after_compaction": false,
             "trigger": {"type": "input_tokens", "value": 16000}}
        ]}
    })
}

#[tokio::test]
async fn claude_code_messages_and_count_tokens_inspect_all_new_text_and_restore() {
    let upstream = spawn_upstream().await;
    let adapter = AnthropicAdapter::builder(upstream.origin.clone())
        .ephemeral_sessions()
        .allow_beta("claude-code-20250219")
        .unwrap()
        .allow_beta("interleaved-thinking-2025-05-14")
        .unwrap()
        .build()
        .unwrap();
    let proxy = spawn_proxy(adapter).await;
    for count_tokens in [false, true] {
        let mut body = claude_code_request();
        let path = if count_tokens {
            body.as_object_mut().unwrap().remove("max_tokens");
            "/v1/messages/count_tokens?beta=true"
        } else {
            "/v1/messages?beta=true"
        };
        let response = Client::new()
            .post(format!("{}{path}", proxy.base_url))
            .header("x-api-key", "synthetic-key")
            .header("anthropic-version", "2023-06-01")
            .header(
                "anthropic-beta",
                "claude-code-20250219, interleaved-thinking-2025-05-14",
            )
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let restored: Value = response.json().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{restored}");
        if count_tokens {
            assert_eq!(restored, json!({"input_tokens": 7}));
        } else {
            assert_eq!(restored["content"][0]["text"], EMAIL);
        }
        let captures = upstream.captures.lock().await;
        let capture = captures.last().unwrap();
        assert_eq!(capture.path_and_query, path);
        assert_eq!(
            capture.headers["anthropic-beta"],
            "claude-code-20250219, interleaved-thinking-2025-05-14"
        );
        let wire = std::str::from_utf8(&capture.body).unwrap();
        for email in [
            EMAIL,
            "tool@example.invalid",
            "schema@example.invalid",
            "format@example.invalid",
            "context@example.invalid",
        ] {
            assert!(!wire.contains(email), "uninspected field reached upstream");
        }
        let protected: Value = serde_json::from_slice(&capture.body).unwrap();
        for text in [
            &protected["system"][0]["text"],
            &protected["tools"][0]["description"],
            &protected["messages"][0]["content"],
            &protected["context_management"]["edits"][2]["instructions"],
        ] {
            assert!(text.as_str().unwrap().contains("Email_"));
        }
        let schema = &protected["output_config"]["format"]["schema"];
        let (key, value) = schema["properties"]
            .as_object()
            .unwrap()
            .iter()
            .next()
            .unwrap();
        assert!(key.contains("Email_"));
        assert!(value["description"].as_str().unwrap().contains("Email_"));
        assert_eq!(schema["required"][0], key.as_str());
    }
    assert_eq!(upstream.captures.lock().await.len(), 2);
}

#[tokio::test]
async fn claude_code_unknown_beta_and_surfaces_fail_closed() {
    let upstream = spawn_upstream().await;
    let adapter = AnthropicAdapter::builder(upstream.origin.clone())
        .ephemeral_sessions()
        .allow_beta("claude-code-20250219")
        .unwrap()
        .build()
        .unwrap();
    let proxy = spawn_proxy(adapter).await;
    for beta in [
        "claude-code-20250219,unlisted",
        "unlisted,claude-code-20250219",
        "claude-code-20250219,",
        ",claude-code-20250219",
    ] {
        let response = sdk_client_request(&Client::new(), &proxy, false)
            .header("anthropic-beta", beta)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["type"], "error");
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["code"], "HeaderRejected");
    }
    for path in ["/v1/messages/unknown", "/v1/messages/unknown?beta=false"] {
        let response = Client::new()
            .post(format!("{}{path}", proxy.base_url))
            .header("x-api-key", "synthetic-key")
            .header("anthropic-version", "2023-06-01")
            .json(&sdk_request(false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["type"], "error");
        assert_eq!(error["error"]["code"], "RouteRejected");
    }
    let mut bodies = Vec::new();
    for (field, value) in [
        ("unknown", json!(EMAIL)),
        ("safeguards", json!({"text": EMAIL})),
        (
            "thinking",
            json!({"type": "adaptive", "instructions": EMAIL}),
        ),
        (
            "output_config",
            json!({"effort": "medium", "unknown": EMAIL}),
        ),
        (
            "context_management",
            json!({"edits": [{"type": "compact_20260112", "unknown": EMAIL}]}),
        ),
    ] {
        let mut body = sdk_request(false);
        body[field] = value;
        bodies.push(body);
    }
    let mut system_role = sdk_request(false);
    system_role["messages"][0]["role"] = json!("system");
    bodies.push(system_role);
    for body in bodies {
        let response = sdk_client_request(&Client::new(), &proxy, false)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["error"]["code"], "InvalidRequestFormat");
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert!(!error.to_string().contains(EMAIL));
    }
    assert!(upstream.captures.lock().await.is_empty());
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn claude_code_admitted_routes_reject_queries_before_upstream_connection() {
    let upstream = spawn_upstream().await;
    let proxy = spawn_proxy(AnthropicAdapter::new(upstream.origin.clone())).await;
    let client = Client::new();
    for route in ["/v1/messages", "/v1/messages/count_tokens"] {
        let mut body = sdk_request(false);
        if route.ends_with("count_tokens") {
            body.as_object_mut().unwrap().remove("max_tokens");
        }
        for query in [
            "beta=%74rue",
            "%62eta=true",
            "beta=true&beta=true",
            "unknown=true",
            "beta=true&alice@example.invalid=1",
            "beta=false",
            "beta=TRUE",
            "beta=",
            "beta",
            "",
        ] {
            let response = client
                .post(format!("{}{route}?{query}", proxy.base_url))
                .header("x-api-key", "synthetic-key")
                .header("anthropic-version", "2023-06-01")
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{route}?{query}"
            );
            let error: Value = response.json().await.unwrap();
            assert_eq!(
                error,
                json!({
                    "type": "error",
                    "error": {
                        "type": "invalid_request_error",
                        "message": "unsupported_or_invalid_request_surface; see the Anthropic proxy contract",
                        "code": "InvalidRequestFormat",
                        "phase": "Ingress",
                    },
                })
            );
            assert!(upstream.captures.lock().await.is_empty());
            assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test]
async fn claude_code_duplicate_beta_headers_fail_before_upstream_connection() {
    let upstream = spawn_upstream().await;
    let adapter = AnthropicAdapter::builder(upstream.origin.clone())
        .ephemeral_sessions()
        .allow_beta("claude-code-20250219")
        .unwrap()
        .build()
        .unwrap();
    let proxy = spawn_proxy(adapter).await;
    let client = Client::new();
    for route in ["/v1/messages", "/v1/messages/count_tokens"] {
        let mut body = sdk_request(false);
        if route.ends_with("count_tokens") {
            body.as_object_mut().unwrap().remove("max_tokens");
        }
        let response = client
            .post(format!("{}{route}", proxy.base_url))
            .header("x-api-key", "synthetic-key")
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "claude-code-20250219")
            .header("anthropic-beta", "claude-code-20250219")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{route}");
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["type"], "error");
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["code"], "HeaderRejected");
        assert!(upstream.captures.lock().await.is_empty());
        assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
    }
}
