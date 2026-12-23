use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
#[cfg(feature = "safety-net-openai")]
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::Serialize;

#[cfg(feature = "safety-net-openai")]
use gaze::LocaleTag;
use gaze::{
    DictionarySource, DocumentKind, EmittedTokenSpan, LeakKind, LeakReport, LeakReportTelemetry,
    PiiClass, RawDocument, RedactionEntry, RedactionLogError, RedactionLogger,
    Result as GazeResult, SensitiveSnapshot, Session, SessionScope, SessionSnapshotEntry,
    TypedContext,
};
use gaze_audit::SqliteLogger;

use crate::clean_overrides::CleanOverrides;
use crate::commands::{
    OpenAiFilterDevice, OpenAiFilterOperatingPoint, SafetyNetBackend, SafetyNetFallback,
    SafetyNetKind, SafetyNetMode, DEFAULT_SAFETY_NET_INPUT_LIMIT_BYTES,
    DEFAULT_SAFETY_NET_TIMEOUT_MS,
};
use crate::error::CliError;
use crate::io::{read_stdin_text, require_json_format, write_stdout_exact};
use crate::pipeline::build::{
    map_policy_error, policy_warnings, resolve_pipeline, validate_ner_threshold,
    warn_uncovered_collision_families,
};
use crate::session_file::SessionOut;

pub(crate) const CORE_EXTENDED_DEPRECATION: &str = "`--rulepack-bundled core-extended` is deprecated since v0.8.0; use `--rulepack-bundled core --locale=<lang>` for explicit activation";

pub(crate) struct CleanOptions<'a> {
    pub(crate) policy: Option<&'a Path>,
    pub(crate) format: &'a str,
    pub(crate) session_ttl: Option<u64>,
    pub(crate) session_scope: Option<&'a str>,
    pub(crate) locale: &'a [String],
    pub(crate) ner_threshold: Option<f32>,
    pub(crate) ner_model_dir: Option<PathBuf>,
    pub(crate) ner_locale: Option<&'a str>,
    pub(crate) rulepack_bundled: &'a [String],
    pub(crate) rulepack_paths: Vec<PathBuf>,
    pub(crate) max_bytes: u64,
    pub(crate) context_json: Option<&'a Path>,
    pub(crate) audit_db: Option<&'a Path>,
    pub(crate) safety_net: &'a [SafetyNetKind],
    pub(crate) safety_net_backend: Option<SafetyNetBackend>,
    pub(crate) safety_net_registry: bool,
    pub(crate) safety_net_add: &'a [SafetyNetBackend],
    pub(crate) openai_filter_command: Option<&'a Path>,
    pub(crate) openai_filter_checkpoint: Option<&'a Path>,
    pub(crate) openai_filter_operating_point: Option<OpenAiFilterOperatingPoint>,
    pub(crate) openai_filter_device: OpenAiFilterDevice,
    pub(crate) opf_locales: &'a [String],
    pub(crate) opf_command: Option<&'a Path>,
    pub(crate) opf_checkpoint: Option<&'a Path>,
    pub(crate) nym_model_dir: Option<&'a Path>,
    pub(crate) nym_intra_threads: Option<std::num::NonZeroUsize>,
    pub(crate) safety_net_timeout_ms: u64,
    pub(crate) safety_net_input_limit_bytes: usize,
    pub(crate) safety_net_mode: SafetyNetMode,
    pub(crate) safety_net_fallback: SafetyNetFallback,
    /// `gaze clean --session-out`: write the session to this owner-only file
    /// and print only the clean text (`format == "text"`).
    pub(crate) session_out: Option<SessionOut<'a>>,
}

pub(crate) fn selected_safety_nets(
    options: &CleanOptions<'_>,
    policy: &gaze::Policy,
) -> Result<Vec<SafetyNetBackend>, CliError> {
    let selected = options.safety_net;
    if selected.contains(&SafetyNetKind::None) {
        if selected.len() != 1 || options.safety_net_backend.is_some() {
            return Err(CliError::SafetyNetUsageDetail(
                "--safety-net none cannot be combined with another safety-net selection".into(),
            ));
        }
        return Ok(Vec::new());
    }
    if options.safety_net_backend.is_some() && selected.len() != 1 {
        return Err(CliError::SafetyNetUsageDetail(
            "--safety-net-backend requires exactly one --safety-net value".into(),
        ));
    }
    let mut backends = if selected.is_empty() {
        match policy.safety_net.backend {
            gaze::SafetyNetPolicyBackend::None => Vec::new(),
            gaze::SafetyNetPolicyBackend::Nym => vec![SafetyNetBackend::Nym],
            // A backend this build cannot run is still a configured safety net: refuse rather
            // than run without one.
            _ => {
                return Err(CliError::SafetyNetPolicyConfigDetail(
                    "policy selects a safety-net backend this gaze build cannot run".into(),
                ));
            }
        }
    } else if let Some(backend) = options.safety_net_backend {
        vec![backend]
    } else {
        selected
            .iter()
            .map(|kind| match kind {
                SafetyNetKind::Nym => SafetyNetBackend::Nym,
                SafetyNetKind::OpenaiFilter => SafetyNetBackend::OpenaiFilter,
                SafetyNetKind::None => unreachable!(),
            })
            .collect()
    };
    let mut unique = Vec::new();
    for backend in backends.drain(..) {
        if !unique.contains(&backend) {
            unique.push(backend);
        }
    }
    Ok(unique)
}

pub(crate) fn policy_nym_was_overridden(options: &CleanOptions<'_>, policy: &gaze::Policy) -> bool {
    policy.safety_net.backend == gaze::SafetyNetPolicyBackend::Nym
        && !options.safety_net.is_empty()
        && !selected_safety_nets(options, policy)
            .expect("selection was validated during assembly")
            .contains(&SafetyNetBackend::Nym)
}

pub(crate) fn run_clean(options: CleanOptions<'_>) -> std::result::Result<(), CliError> {
    match &options.session_out {
        Some(session_out) if options.format == "text" => session_out.preflight()?,
        Some(_) => {
            return Err(CliError::PolicyConfigDetail(
                "--session-out requires --format text".into(),
            ))
        }
        None => require_json_format(options.format)?,
    }
    let raw = read_stdin_text(options.max_bytes)?;

    let counter = Arc::new(CountingLogger::new(options.audit_db).map_err(|_| CliError::Pipeline)?);
    let (resolved, policy) = prepare_clean_pipeline(
        &options,
        Some(Arc::clone(&counter) as Arc<dyn RedactionLogger>),
        ContextEnforcement::Enforce,
    )?;
    if resolved.policy.session.scope == SessionScope::Ephemeral {
        return Err(CliError::PolicyConfigDetail(
            "gaze clean cannot use session scope ephemeral: ephemeral sessions forbid session_blob export; use scope conversation or persistent with ttl_secs > 0".into(),
        ));
    }
    let dictionary_stats = resolved.dictionaries.stats();
    let effective_policy = resolved.policy;
    let loaded_rulepacks = resolved.rulepacks;
    let locale_chain = resolved.locale_chain;
    let dictionaries = resolved.dictionaries;
    let pipeline = resolved.pipeline;

    let session = Session::from_policy_with_ttl_override(&effective_policy, options.session_ttl)
        .map_err(|_| CliError::Pipeline)?;

    #[cfg(feature = "perf-timers")]
    let _perf = crate::perf::Document::from_env();
    let (clean_doc, manifest, leak_report) = pipeline
        .clean_with_safety_net_policy_detect_context(
            &session,
            RawDocument::Text(raw),
            locale_chain.as_slice(),
            &dictionaries,
            policy,
        )
        .map_err(|err| map_clean_error(&pipeline, err))?;
    counter
        .log_safety_net_report(&leak_report, &session, DocumentKind::Text)
        .map_err(|_| CliError::Pipeline)?;
    enforce_safety_net_mode(&leak_report, policy)?;

    let clean_text = match clean_doc {
        gaze::CleanDocument::Text(text) => text,
        gaze::CleanDocument::Structured(_) => {
            unreachable!(
                "clean submits only RawDocument::Text; library cannot produce Structured output from Text input"
            )
        }
        _ => unreachable!(
            "clean submits only RawDocument::Text; library cannot produce unknown output from Text input"
        ),
    };

    let entries = wire_ordered_entries(session.snapshot_entries(), &clean_text, &manifest)
        .into_iter()
        .map(EntryJson::from)
        .collect();
    let snapshot: SensitiveSnapshot = session.export().map_err(|_| CliError::Pipeline)?;
    let session_blob = BASE64.encode(snapshot.into_bytes());

    let response = CleanResponse {
        clean_text,
        session_blob,
        entries,
        stats: Stats {
            detections: counter.detections.load(Ordering::Relaxed),
            locale_chain: locale_chain.to_strings(),
            dictionaries_loaded: dictionary_stats
                .into_iter()
                .map(LoadedDictionaryStats::from)
                .collect(),
            context_source: options.context_json.map(|_| "cli".to_string()),
        },
        leak_report: LeakReportResponse::from(&leak_report),
    };
    // Text mode: the session goes to the owner-only file and stdout carries the
    // clean text alone, never the session or the raw `entries` values.
    let stdout = match &options.session_out {
        Some(session_out) => {
            session_out.write(&response.session_blob)?;
            response.clean_text.into_bytes()
        }
        None => {
            let mut json = serde_json::to_vec(&response).map_err(|_| CliError::Pipeline)?;
            json.push(b'\n');
            json
        }
    };
    // Surface family-class notices only once the clean succeeded: on an error
    // path there is no output, and the notice must not corrupt the single-line
    // JSON error envelope on stderr (issue #360).
    warn_uncovered_collision_families(&effective_policy, &loaded_rulepacks, &locale_chain);
    if options
        .rulepack_bundled
        .iter()
        .any(|bundle| bundle == "core-extended")
    {
        eprintln!("warning: {CORE_EXTENDED_DEPRECATION}");
    }
    for warning in policy_warnings(&effective_policy, &pipeline) {
        eprintln!("{warning}");
    }
    if policy_nym_was_overridden(&options, &effective_policy) {
        eprintln!("notice: command line disabled policy safety net nym");
    }
    write_stdout_exact(&stdout)
}

pub(crate) enum ContextEnforcement {
    Enforce,
    Observe,
}

pub(crate) fn enforce_context_transformable(context: &TypedContext) -> Result<(), CliError> {
    match context.untransformable_reason() {
        Some(reason) => Err(CliError::Untransformable { reason }),
        None => Ok(()),
    }
}

/// Assemble the same policy, context, overrides, and safety nets for both verbs.
pub(crate) fn prepare_clean_pipeline(
    options: &CleanOptions<'_>,
    logger: Option<Arc<dyn RedactionLogger>>,
    context_enforcement: ContextEnforcement,
) -> Result<
    (
        crate::pipeline::build::ResolvedPipeline,
        gaze::SafetyNetPolicy,
    ),
    CliError,
> {
    let cli_ner_threshold = options
        .ner_threshold
        .map(validate_ner_threshold)
        .transpose()
        .map_err(map_policy_error)?;
    let clean_overrides = clean_overrides_from_options(options)?;
    let mut context = options
        .context_json
        .map(TypedContext::load)
        .transpose()
        .map_err(map_context_error)?;
    if let Some(context) = &mut context {
        match context_enforcement {
            ContextEnforcement::Enforce => enforce_context_transformable(context)?,
            ContextEnforcement::Observe => {
                if let Some(reason) = context.untransformable_reason() {
                    eprintln!("warning: {reason}");
                }
                context.record_value_rejections.clear();
            }
        }
    }
    let mut resolved = resolve_pipeline(
        options.policy,
        &clean_overrides,
        options.locale,
        cli_ner_threshold,
        context,
        logger,
    )?;
    resolved.pipeline = maybe_register_safety_net(resolved.pipeline, options, &resolved.policy)?;
    validate_safety_net_tolerant_gate(options.safety_net_mode, options.safety_net_fallback)?;
    Ok((
        resolved,
        safety_net_policy(options.safety_net_mode, options.safety_net_fallback),
    ))
}

pub(crate) fn map_context_error(err: gaze::ContextError) -> CliError {
    match err {
        gaze::ContextError::Io(_) => CliError::PolicyOpen,
        gaze::ContextError::ExpectedObject => CliError::PolicyConfigDetail(err.to_string()),
        gaze::ContextError::Json(err) => CliError::PolicyConfigDetail(format!(
            "context JSON parse error at line {}, column {}",
            err.line(),
            err.column()
        )),
        _ => CliError::PolicyConfigDetail("invalid context JSON configuration".into()),
    }
}

pub(crate) fn maybe_register_safety_net(
    pipeline: gaze::Pipeline,
    options: &CleanOptions<'_>,
    policy: &gaze::Policy,
) -> std::result::Result<gaze::Pipeline, CliError> {
    if options.safety_net_registry {
        if options.safety_net_backend.is_some() || !options.safety_net.is_empty() {
            return Err(CliError::SafetyNetUsageDetail(
                "--safety-net-registry cannot be combined with --safety-net or --safety-net-backend".to_string(),
            ));
        }
        if options.safety_net_add.is_empty() {
            return Err(CliError::SafetyNetConfigDetail(
                "--safety-net-registry requires at least one --safety-net-add".to_string(),
            ));
        }
        // Checked before the feature-gated registry path so every build names the real
        // reason: registry dispatch reports a model span's class, not the label and
        // threshold that fired, so a Nym suspect there would lose its audit trail.
        if options.safety_net_add.contains(&SafetyNetBackend::Nym) {
            return Err(nym_registry_refusal());
        }
        if policy.safety_net.backend == gaze::SafetyNetPolicyBackend::Nym {
            return Err(CliError::SafetyNetConfigDetail(
                "--safety-net-registry cannot replace policy safety net nym".into(),
            ));
        }
        return attach_selected_safety_net(
            pipeline,
            |pipeline| register_safety_net_registry(pipeline, options),
            "selected safety net registry was not attached".into(),
        );
    }
    let backends = selected_safety_nets(options, policy)?;
    if backends.is_empty() {
        if options.safety_net != [SafetyNetKind::None] {
            validate_no_backend_options(options)?;
        }
        return Ok(pipeline);
    }
    let mut pipeline = pipeline;
    for backend in backends {
        pipeline = attach_selected_safety_net(
            pipeline,
            |pipeline| match backend {
                SafetyNetBackend::OpenaiFilter => register_openai_filter(pipeline, options),
                SafetyNetBackend::Nym => register_nym(pipeline, options, policy),
            },
            format!("selected safety net {backend:?} was not attached"),
        )?;
    }
    Ok(pipeline)
}

fn attach_selected_safety_net(
    pipeline: gaze::Pipeline,
    attach: impl FnOnce(gaze::Pipeline) -> Result<gaze::Pipeline, CliError>,
    missing_message: String,
) -> Result<gaze::Pipeline, CliError> {
    gaze_assembly::attach_safety_net_checked(
        pipeline,
        attach,
        CliError::SafetyNetConfigDetail(missing_message),
    )
}

fn nym_registry_refusal() -> CliError {
    CliError::SafetyNetConfigDetail(
        "nym is not available through --safety-net-registry; use --safety-net nym".to_string(),
    )
}

fn register_nym(
    pipeline: gaze::Pipeline,
    options: &CleanOptions<'_>,
    policy: &gaze::Policy,
) -> std::result::Result<gaze::Pipeline, CliError> {
    let model_dir = options
        .nym_model_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("GAZE_NYM_MODEL_DIR").map(PathBuf::from));
    gaze_assembly::attach_nym_safety_net(
        pipeline,
        policy,
        model_dir.as_deref(),
        Some(options.safety_net_input_limit_bytes),
        options.nym_intra_threads,
    )
    .map_err(|error| match error {
        gaze_assembly::BuildError::NymBundle(gaze::SafetyNetError::WeightsMissing { path }) => {
            CliError::SafetyNetArtifactMissing {
                backend: "nym",
                path: format!("{path} (install via gaze setup --safety-net nym)"),
            }
        }
        other => CliError::SafetyNetPolicyConfigDetail(other.to_string()),
    })
}

#[cfg(feature = "safety-net-openai")]
fn parse_backend_locales(
    raw: &[String],
    flag: &str,
) -> std::result::Result<Vec<LocaleTag>, CliError> {
    raw.iter()
        .map(|locale| {
            LocaleTag::parse(locale).map_err(|err| {
                CliError::SafetyNetConfigDetail(format!("invalid {flag} '{locale}': {err}"))
            })
        })
        .collect()
}

#[cfg(feature = "safety-net-openai")]
fn openai_filter_command_option<'a>(options: &'a CleanOptions<'_>) -> Option<&'a Path> {
    options.opf_command.or(options.openai_filter_command)
}

#[cfg(feature = "safety-net-openai")]
fn openai_filter_checkpoint_option<'a>(options: &'a CleanOptions<'_>) -> Option<&'a Path> {
    options.opf_checkpoint.or(options.openai_filter_checkpoint)
}

#[cfg(feature = "safety-net-openai")]
fn register_safety_net_registry(
    pipeline: gaze::Pipeline,
    options: &CleanOptions<'_>,
) -> std::result::Result<gaze::Pipeline, CliError> {
    let mut registry = gaze_recognizers::LocaleAwareModelRegistry::new();
    for backend in options.safety_net_add {
        match backend {
            SafetyNetBackend::OpenaiFilter => register_openai_filter_model(&mut registry, options)?,
            SafetyNetBackend::Nym => return Err(nym_registry_refusal()),
        }
    }
    Ok(pipeline.with_safety_net_registry(registry))
}

#[cfg(not(feature = "safety-net-openai"))]
fn register_safety_net_registry(
    _pipeline: gaze::Pipeline,
    _options: &CleanOptions<'_>,
) -> std::result::Result<gaze::Pipeline, CliError> {
    Err(CliError::SafetyNetConfigDetail(
        "safety-net registry requested but gaze-cli was not compiled with a safety-net backend feature"
            .to_string(),
    ))
}

#[cfg(feature = "safety-net-openai")]
fn register_openai_filter_model(
    registry: &mut gaze_recognizers::LocaleAwareModelRegistry,
    options: &CleanOptions<'_>,
) -> std::result::Result<(), CliError> {
    use gaze_recognizers::safety_net::openai_filter::OpenAiFilterSafetyNet;
    let config = openai_filter_config(options, "--safety-net-add openai-filter")?;
    let locales = parse_backend_locales(options.opf_locales, "--opf-locales")?;
    let net = if locales.is_empty() {
        OpenAiFilterSafetyNet::new(config)
    } else {
        OpenAiFilterSafetyNet::new(config).with_locales(locales)
    };
    registry.register(net);
    Ok(())
}

#[cfg(feature = "safety-net-openai")]
fn register_openai_filter(
    pipeline: gaze::Pipeline,
    options: &CleanOptions<'_>,
) -> std::result::Result<gaze::Pipeline, CliError> {
    use gaze_recognizers::safety_net::openai_filter::OpenAiFilterSafetyNet;

    Ok(
        pipeline.with_safety_net(OpenAiFilterSafetyNet::new(openai_filter_config(
            options,
            "--safety-net-backend=openai-filter",
        )?)),
    )
}

/// Only this integration-test executable may read a digest from the environment.
#[cfg(feature = "opf-test-fixture")]
const OPF_FIXTURE_BIN: &str = "gaze-opf-fixture";

/// Verifies the OPF checkpoint against `OPF_CHECKPOINT_BUNDLE_SHA256` before `opf` starts.
/// The `gaze` binary always uses the pin, whatever features it was built with. Only the
/// `gaze-opf-fixture` test executable reads a stand-in digest, and it still hashes and
/// compares the checkpoint files.
#[cfg(feature = "safety-net-openai")]
pub(crate) fn pin_opf_checkpoint(
    config: gaze_recognizers::safety_net::openai_filter::SubprocessOpenAiFilterConfig,
) -> gaze_recognizers::safety_net::openai_filter::SubprocessOpenAiFilterConfig {
    #[cfg(feature = "opf-test-fixture")]
    if option_env!("CARGO_BIN_NAME") == Some(OPF_FIXTURE_BIN) {
        if let Ok(digest) = std::env::var("GAZE_TEST_OPF_CHECKPOINT_BUNDLE_SHA256") {
            return config.with_expected_checkpoint_bundle_sha256(digest);
        }
    }
    // In-process daemon unit tests have no fixture executable or environment override.
    #[cfg(test)]
    let config = config
        .with_expected_checkpoint_bundle_sha256(crate::opf_checkpoint::opf_checkpoint_digest());
    config.with_checkpoint_bundle_sha256_verification(true)
}

#[cfg(feature = "safety-net-openai")]
fn openai_filter_config(
    options: &CleanOptions<'_>,
    activation: &str,
) -> std::result::Result<
    gaze_recognizers::safety_net::openai_filter::SubprocessOpenAiFilterConfig,
    CliError,
> {
    use gaze_recognizers::safety_net::openai_filter::SubprocessOpenAiFilterConfig;

    let command = openai_filter_command_option(options).ok_or_else(|| {
        CliError::SafetyNetConfigDetail(format!(
            "--openai-filter-command or --opf-command is required for {activation}"
        ))
    })?;
    let checkpoint = openai_filter_checkpoint_option(options).ok_or_else(|| {
        CliError::SafetyNetConfigDetail(format!(
            "--openai-filter-checkpoint or --opf-checkpoint is required for {activation}"
        ))
    })?;
    let mut config = pin_opf_checkpoint(SubprocessOpenAiFilterConfig::new(command))
        .with_checkpoint_path(checkpoint)
        .with_timeout(Duration::from_millis(options.safety_net_timeout_ms))
        .with_max_input_bytes(options.safety_net_input_limit_bytes);
    let mut opf_args = vec!["--format", "json", "--output-mode", "typed"];
    if let Some(operating_point) = options.openai_filter_operating_point {
        let value = operating_point.as_opf_value();
        opf_args.extend(["--operating-point", value]);
        config = config.with_decoding_param("operating_point", value);
    }
    if let Some(device) = options.openai_filter_device.as_opf_value() {
        opf_args.extend(["--device", device]);
        config = config.with_decoding_param("device", device);
    }
    Ok(config.with_args(opf_args))
}

#[cfg(not(feature = "safety-net-openai"))]
fn register_openai_filter(
    _pipeline: gaze::Pipeline,
    _options: &CleanOptions<'_>,
) -> std::result::Result<gaze::Pipeline, CliError> {
    Err(CliError::SafetyNetConfigDetail(
        "safety net requested but gaze-cli was not compiled with feature safety-net-openai"
            .to_string(),
    ))
}

fn validate_no_backend_options(options: &CleanOptions<'_>) -> std::result::Result<(), CliError> {
    if options.openai_filter_command.is_some()
        || options.openai_filter_checkpoint.is_some()
        || options.openai_filter_operating_point.is_some()
        || options.openai_filter_device != OpenAiFilterDevice::Auto
        || options.opf_command.is_some()
        || options.opf_checkpoint.is_some()
        || !options.opf_locales.is_empty()
        || options.nym_model_dir.is_some()
        || options.nym_intra_threads.is_some()
        || !options.safety_net_add.is_empty()
        || options.safety_net_timeout_ms != DEFAULT_SAFETY_NET_TIMEOUT_MS
        || options.safety_net_input_limit_bytes != DEFAULT_SAFETY_NET_INPUT_LIMIT_BYTES
    {
        return Err(CliError::SafetyNetConfigDetail(
            "safety-net backend options require --safety-net=<kind> activation".to_string(),
        ));
    }
    Ok(())
}

/// Clean-path failures: the exit-8 refusal and a safety-net fallback refusal always surface,
/// other safety-net variants only with an installed net, and every other failure stays the
/// value-free `Pipeline` error.
pub(crate) fn map_clean_error(pipeline: &gaze::Pipeline, err: gaze::Error) -> CliError {
    // A fallback refusal carries only a closed reason, so it is typed on every route.
    if let gaze::Error::SafetyNetFallback(reason) = err {
        return CliError::SafetyNetFallback { reason };
    }
    if pipeline.safety_net_count() > 0 {
        map_safety_net_pipeline_error(err)
    } else {
        crate::pipeline::build::untransformable_error(&err).unwrap_or(CliError::Pipeline)
    }
}

pub(crate) fn map_safety_net_pipeline_error(err: gaze::Error) -> CliError {
    if let Some(refusal) = crate::pipeline::build::untransformable_error(&err) {
        return refusal;
    }
    match err {
        gaze::Error::SafetyNet(err) => map_safety_net_error(err),
        gaze::Error::SafetyNetFallback(reason) => CliError::SafetyNetFallback { reason },
        _ => CliError::Pipeline,
    }
}

pub(crate) fn map_safety_net_error(err: gaze::SafetyNetError) -> CliError {
    match err {
        gaze::SafetyNetError::Unavailable { .. } => CliError::SafetyNetFailure {
            variant: "Unavailable",
        },
        gaze::SafetyNetError::WeightsMissing { .. } => CliError::SafetyNetFailure {
            variant: "WeightsMissing",
        },
        gaze::SafetyNetError::ModelUnavailable { .. } => CliError::SafetyNetFailure {
            variant: "ModelUnavailable",
        },
        gaze::SafetyNetError::ModelIntegrityMismatch { .. } => CliError::SafetyNetFailure {
            variant: "ModelIntegrityMismatch",
        },
        gaze::SafetyNetError::InputTooLarge { .. } => CliError::SafetyNetFailure {
            variant: "InputTooLarge",
        },
        gaze::SafetyNetError::Runtime { message } if message.contains("timed out") => {
            CliError::SafetyNetFailure { variant: "Timeout" }
        }
        gaze::SafetyNetError::Runtime { .. } => CliError::SafetyNetFailure { variant: "Runtime" },
        gaze::SafetyNetError::InvalidOutput { .. } => CliError::SafetyNetFailure {
            variant: "InvalidOutput",
        },
        _ => CliError::SafetyNetFailure { variant: "Unknown" },
    }
}

pub(crate) fn clean_overrides_from_options(
    options: &CleanOptions<'_>,
) -> std::result::Result<CleanOverrides, CliError> {
    let session_scope = options
        .session_scope
        .map(SessionScope::parse)
        .transpose()
        .map_err(map_policy_error)?;
    let ner_locale = options
        .ner_locale
        .map(|locale| {
            gaze::validate_ner_locale(locale)
                .map(|_| locale.to_string())
                .map_err(map_policy_error)
        })
        .transpose()?;
    let (rulepack_bundled, auto_activate_locale_gated) =
        normalize_rulepack_bundles(options.rulepack_bundled);
    let rulepack_bundled = if options.rulepack_bundled == ["none"] {
        Some(Vec::new())
    } else if rulepack_bundled.is_empty() {
        None
    } else {
        Some(rulepack_bundled)
    };

    Ok(CleanOverrides {
        session_scope,
        ner_model_dir: options.ner_model_dir.clone(),
        ner_locale,
        rulepack_bundled,
        rulepack_paths: options.rulepack_paths.clone(),
        auto_activate_locale_gated,
    })
}

fn normalize_rulepack_bundles(raw: &[String]) -> (Vec<String>, bool) {
    let mut auto_activate_locale_gated = false;
    let mut bundled = Vec::with_capacity(raw.len());
    for bundle in raw {
        if bundle == "core-extended" {
            auto_activate_locale_gated = true;
            if !bundled.iter().any(|existing| existing == "core") {
                bundled.push("core".to_string());
            }
        } else if !bundled.iter().any(|existing| existing == bundle) {
            bundled.push(bundle.clone());
        }
    }
    (bundled, auto_activate_locale_gated)
}

struct CountingLogger {
    detections: AtomicU64,
    audit: Option<SqliteLogger>,
}

impl CountingLogger {
    fn new(audit_db: Option<&Path>) -> GazeResult<Self> {
        Ok(Self {
            detections: AtomicU64::new(0),
            audit: audit_db
                .map(SqliteLogger::new)
                .transpose()
                .map_err(|err| gaze::Error::Sqlite(err.to_string()))?,
        })
    }

    fn log_safety_net_report(
        &self,
        report: &LeakReport,
        session: &Session,
        document_kind: DocumentKind,
    ) -> gaze_audit::Result<()> {
        let Some(audit) = &self.audit else {
            return Ok(());
        };
        let created_at = chrono::Utc::now().timestamp_millis();
        audit.log_safety_net_report(
            report,
            document_kind,
            created_at,
            Some(session.audit_session_id().to_string()),
        )
    }
}

impl RedactionLogger for CountingLogger {
    fn log(&self, entry: &RedactionEntry) -> Result<(), RedactionLogError> {
        if let Some(audit) = &self.audit {
            audit
                .log(entry)
                .map_err(|err| RedactionLogError::Sqlite(err.to_string()))?;
        }
        if !entry.conflict_loser
            && entry.document_kind == DocumentKind::Text
            && entry.action != gaze::Action::Preserve
        {
            self.detections.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct CleanResponse {
    clean_text: String,
    session_blob: String,
    entries: Vec<EntryJson>,
    stats: Stats,
    leak_report: LeakReportResponse,
}

/// Orders a session's mappings for the wire: by where the token first starts in this
/// document's clean text, tokens absent from it last; then by token, family, class and
/// raw value. The key is total, so the emitted bytes never depend on the session's
/// `HashMap` seed. `gaze clean` and `gaze daemon` both use it.
pub(crate) fn wire_ordered_entries(
    mut entries: Vec<SessionSnapshotEntry>,
    clean_text: &str,
    manifest: &[EmittedTokenSpan],
) -> Vec<SessionSnapshotEntry> {
    let mut first_starts = BTreeMap::new();
    for span in manifest {
        if let Some(token) = clean_text.get(span.clean_span.clone()) {
            let start = first_starts.entry(token).or_insert(span.clean_span.start);
            *start = (*start).min(span.clean_span.start);
        }
    }
    let start_of = |entry: &SessionSnapshotEntry| {
        first_starts
            .get(entry.token.as_str())
            .copied()
            .unwrap_or(usize::MAX)
    };
    entries.sort_by(|left, right| {
        (
            start_of(left),
            &left.token,
            &left.family,
            &left.class,
            &left.raw,
        )
            .cmp(&(
                start_of(right),
                &right.token,
                &right.family,
                &right.class,
                &right.raw,
            ))
    });
    entries
}

#[derive(Debug, Clone, Serialize)]
struct EntryJson {
    class: String,
    raw: String,
    token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    family: Option<String>,
}

impl From<SessionSnapshotEntry> for EntryJson {
    fn from(entry: SessionSnapshotEntry) -> Self {
        Self {
            class: entry_class_to_string(&entry.class),
            raw: entry.raw,
            token: entry.token,
            family: Some(entry.family),
        }
    }
}

pub(crate) fn entry_class_to_string(class: &PiiClass) -> String {
    class.class_name()
}

#[derive(Serialize)]
struct Stats {
    detections: u64,
    locale_chain: Vec<String>,
    dictionaries_loaded: Vec<LoadedDictionaryStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_source: Option<String>,
}

#[derive(Serialize)]
struct LoadedDictionaryStats {
    name: String,
    term_count: usize,
    source: String,
}

impl From<gaze::DictionaryStats> for LoadedDictionaryStats {
    fn from(stats: gaze::DictionaryStats) -> Self {
        let source = match stats.source {
            DictionarySource::Cli => "cli",
            DictionarySource::Rulepack => "rulepack",
            _ => "unknown",
        };
        Self {
            name: stats.name,
            term_count: stats.term_count,
            source: source.to_string(),
        }
    }
}

#[derive(Serialize)]
struct LeakReportResponse {
    stats: LeakReportStatsResponse,
    suspects: Vec<LeakSuspectResponse>,
    telemetry: Vec<LeakTelemetryResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replay_hash: Option<String>,
}

impl From<&LeakReport> for LeakReportResponse {
    fn from(report: &LeakReport) -> Self {
        Self {
            stats: LeakReportStatsResponse {
                suspect_count: report.stats.suspect_count,
                uncovered_count: report.stats.uncovered_count,
                partial_bleed_count: report.stats.partial_bleed_count,
                class_mismatch_count: report.stats.class_mismatch_count,
                locale_skipped_count: report.stats.locale_skipped_count,
            },
            suspects: report
                .suspects
                .iter()
                .map(LeakSuspectResponse::from)
                .collect(),
            telemetry: report
                .telemetry
                .iter()
                .map(LeakTelemetryResponse::from)
                .collect(),
            replay_hash: report.replay_hash.clone(),
        }
    }
}

#[derive(Serialize)]
struct LeakReportStatsResponse {
    suspect_count: usize,
    uncovered_count: usize,
    partial_bleed_count: usize,
    class_mismatch_count: usize,
    locale_skipped_count: usize,
}

#[derive(Serialize)]
struct LeakSuspectResponse {
    safety_net_id: String,
    raw_label: String,
    mapped_class: String,
    leak_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pipeline_class: Option<String>,
    span_len: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    field_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    score: Option<f32>,
}

impl From<&gaze::LeakSuspect> for LeakSuspectResponse {
    fn from(suspect: &gaze::LeakSuspect) -> Self {
        let (leak_kind, pipeline_class) = match &suspect.kind {
            LeakKind::Uncovered => ("uncovered", None),
            LeakKind::PartialBleed { .. } => ("partial_bleed", None),
            LeakKind::ClassMismatch { pipeline_class, .. } => {
                ("class_mismatch", Some(pipeline_class.class_name()))
            }
            _ => ("unknown", None),
        };
        Self {
            safety_net_id: suspect.safety_net_id.clone(),
            raw_label: suspect.raw_label.clone(),
            mapped_class: suspect.class.class_name(),
            leak_kind: leak_kind.to_string(),
            pipeline_class,
            span_len: suspect.span.end.saturating_sub(suspect.span.start),
            field_path: suspect.field_path.clone(),
            score: suspect.score,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind")]
enum LeakTelemetryResponse {
    LocaleSkipped {
        safety_net_id: String,
        document_kind: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        field_path: Option<String>,
    },
    UnactionableSubword {
        safety_net_id: String,
        class: String,
        start: usize,
        end: usize,
        document_kind: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        field_path: Option<String>,
    },
    ModelSpanRefused {
        safety_net_id: String,
        reason: String,
        start: usize,
        end: usize,
        document_kind: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        field_path: Option<String>,
    },
}

impl From<&LeakReportTelemetry> for LeakTelemetryResponse {
    fn from(event: &LeakReportTelemetry) -> Self {
        match event {
            LeakReportTelemetry::LocaleSkipped {
                safety_net_id,
                document_kind,
                field_path,
            } => Self::LocaleSkipped {
                safety_net_id: safety_net_id.clone(),
                document_kind: document_kind_label(*document_kind).to_string(),
                field_path: field_path.clone(),
            },
            LeakReportTelemetry::UnactionableSubword {
                safety_net_id,
                class,
                span,
                document_kind,
                field_path,
            } => Self::UnactionableSubword {
                safety_net_id: safety_net_id.clone(),
                class: class.to_canonical_str(),
                start: span.start,
                end: span.end,
                document_kind: document_kind_label(*document_kind).to_string(),
                field_path: field_path.clone(),
            },
            LeakReportTelemetry::ModelSpanRefused {
                safety_net_id,
                reason,
                span,
                document_kind,
                field_path,
            } => Self::ModelSpanRefused {
                safety_net_id: safety_net_id.clone(),
                reason: reason.as_str().to_string(),
                start: span.start,
                end: span.end,
                document_kind: document_kind_label(*document_kind).to_string(),
                field_path: field_path.clone(),
            },
            _ => Self::LocaleSkipped {
                safety_net_id: "unknown".to_string(),
                document_kind: "unknown".to_string(),
                field_path: None,
            },
        }
    }
}

fn document_kind_label(kind: DocumentKind) -> &'static str {
    kind.as_str()
}

/// Applies the boundary half of the safety-net policy: the library mutates the document, the
/// CLI owns the exit code and the stderr warnings.
///
/// Branches on [`gaze::SafetyNetPolicy::decision`] so the CLI cannot drift from the library's
/// lowering. In particular the tolerant-deprecation warning fires only where a tolerant
/// disposition is actually reachable: `--safety-net-mode tolerant`, or a tolerant fallback under
/// `--safety-net-mode resolve`. Under `redact` the fallback is never consulted, so warning about
/// it would describe something that cannot happen.
pub(crate) fn enforce_safety_net_mode(
    report: &LeakReport,
    policy: gaze::SafetyNetPolicy,
) -> std::result::Result<(), CliError> {
    let suspected_leaks = report.stats.uncovered_count + report.stats.partial_bleed_count;
    if suspected_leaks > 0 {
        match policy.decision() {
            gaze::SafetyNetDecision::Observe { strict: true } => {
                return Err(CliError::SafetyNetFailure {
                    variant: "SuspectedLeak",
                });
            }
            gaze::SafetyNetDecision::Observe { strict: false } => {
                emit_tolerant_deprecation_warning()
            }
            gaze::SafetyNetDecision::Resolve {
                on_residual: gaze::SafetyNetFallback::Tolerant,
            } => emit_tolerant_deprecation_warning(),
            gaze::SafetyNetDecision::Redact | gaze::SafetyNetDecision::Resolve { .. } => {}
            _ => {}
        }
    }
    if report.stats.class_mismatch_count > 0 {
        emit_safety_net_warning("ClassMismatch", report.stats.class_mismatch_count);
    }
    Ok(())
}

pub(crate) fn validate_safety_net_tolerant_gate(
    mode: SafetyNetMode,
    fallback: SafetyNetFallback,
) -> std::result::Result<(), CliError> {
    if (mode == SafetyNetMode::Tolerant || fallback == SafetyNetFallback::Tolerant)
        && std::env::var_os("GAZE_ALLOW_TOLERANT").is_none()
    {
        return Err(CliError::SafetyNetFailure {
            variant: "TolerantModeDisabled",
        });
    }
    Ok(())
}

pub(crate) fn safety_net_policy(
    mode: SafetyNetMode,
    fallback: SafetyNetFallback,
) -> gaze::SafetyNetPolicy {
    gaze::SafetyNetPolicy::new(
        match mode {
            SafetyNetMode::Strict => gaze::SafetyNetMode::Strict,
            SafetyNetMode::Tolerant => gaze::SafetyNetMode::Tolerant,
            SafetyNetMode::Redact => gaze::SafetyNetMode::Redact,
            SafetyNetMode::Resolve => gaze::SafetyNetMode::Resolve,
        },
        match fallback {
            SafetyNetFallback::Strict => gaze::SafetyNetFallback::Strict,
            SafetyNetFallback::Tolerant => gaze::SafetyNetFallback::Tolerant,
            SafetyNetFallback::Redact => gaze::SafetyNetFallback::Redact,
            SafetyNetFallback::Refuse => gaze::SafetyNetFallback::Refuse,
        },
    )
}

fn emit_tolerant_deprecation_warning() {
    eprintln!(
        "warning: tolerant mode downgrades suspect leaks; deprecated v0.9, removal candidate v0.10."
    );
}

fn emit_safety_net_warning(variant: &'static str, count: usize) {
    eprintln!(r#"{{"warning":"SafetyNet","variant":"{variant}","count":{count}}}"#);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gaze::Policy;

    #[test]
    fn wire_order_breaks_all_ties_and_puts_absent_tokens_last() {
        let entry = |token: &str, family: &str, class, raw: &str| SessionSnapshotEntry {
            token: token.into(),
            family: family.into(),
            class,
            raw: raw.into(),
        };
        let expected = vec![
            entry("same", "a", PiiClass::Email, "a"),
            entry("same", "a", PiiClass::Email, "z"),
            entry("same", "a", PiiClass::Name, "a"),
            entry("same", "z", PiiClass::Name, "a"),
            entry("z", "a", PiiClass::Name, "a"),
            entry("absent-a", "a", PiiClass::Name, "a"),
            entry("absent-z", "a", PiiClass::Name, "a"),
        ];
        let text = "same z same";
        let manifest = vec![
            EmittedTokenSpan::new(0..4, 0..1, PiiClass::Name),
            EmittedTokenSpan::new(7..11, 0..1, PiiClass::Name),
            EmittedTokenSpan::new(5..6, 0..1, PiiClass::Name),
        ];
        // The manifest can arrive out of order; each token's earliest span wins.
        for offset in 0..expected.len() {
            let mut input = expected.clone();
            input.rotate_left(offset);
            input.reverse();
            assert_eq!(wire_ordered_entries(input.clone(), "", &[]), {
                let mut absent = expected.clone();
                absent.rotate_right(2);
                absent
            });
            assert_eq!(wire_ordered_entries(input, text, &manifest), expected);
        }
        assert!(wire_ordered_entries(vec![], "", &[]).is_empty());
    }

    fn resolved_ner_threshold(policy: &Policy, override_value: Option<f32>) -> f32 {
        gaze_assembly::resolve_policy_inputs(policy, None, None, override_value)
            .expect("resolve policy inputs")
            .ner_threshold
    }

    fn policy_with_ner_threshold(threshold: f32) -> Policy {
        let mut session = gaze::SessionPolicy::default();
        session.scope = gaze::SessionScope::Persistent;
        session.ttl_secs = Some(86_400);

        let mut ner = gaze::NerPolicy::default();
        ner.threshold = threshold;

        let mut rulepacks = gaze::RulepackPolicy::default();
        rulepacks.bundled = vec!["core".to_string()];

        let mut policy = Policy::default();
        policy.session = session;
        policy.rules = vec![gaze::RuleSpec::Default {
            action: gaze::Action::Preserve,
        }];
        policy.ner = Some(ner);
        policy.rulepacks = rulepacks;
        policy
    }

    #[test]
    fn t_cli_ner_threshold_overrides_policy_value() {
        let policy = policy_with_ner_threshold(0.5);

        let threshold = resolved_ner_threshold(&policy, Some(0.3));

        assert_eq!(threshold, 0.3);
    }

    #[test]
    fn cli_ner_threshold_uses_policy_then_default() {
        let policy = policy_with_ner_threshold(0.5);

        assert_eq!(resolved_ner_threshold(&policy, None), 0.5);
        assert_eq!(
            resolved_ner_threshold(&Policy::default(), None),
            gaze::DEFAULT_NER_THRESHOLD
        );
    }

    #[test]
    fn cli_selected_safety_net_rejects_missing_attachment() {
        let pipeline = gaze_assembly::CorePipelineConfig::new()
            .build()
            .unwrap()
            .pipeline()
            .clone();
        let result = attach_selected_safety_net(
            pipeline,
            Ok::<_, CliError>,
            "selected safety net nym was not attached".into(),
        );
        assert!(matches!(result, Err(CliError::SafetyNetConfigDetail(_))));
    }
}
