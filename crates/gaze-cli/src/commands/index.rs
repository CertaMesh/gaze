//! `gaze index` subcommand — owner-side local text/Markdown ingest + search.
//!
//! Available only when the binary is built with `--features index`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::ValueEnum;
use gaze::{
    Detection, Detector, DictionaryBundle, LocaleTag, PiiClass, Pipeline, PipelineBuilder,
    SafetyNetFallback,
};
use gaze_recognizers::safety_net::nym::{verify_nym_bundle, NymConfig, NymSafetyNet};
use gaze_recognizers::safety_net::openai_filter::{
    OpenAiFilterSafetyNet, SubprocessOpenAiFilterConfig,
};
use gaze_recognizers::{NerOptions, NerRecognizer};
use gaze_token_bridge::adapter::CorpusIndexStore;
use gaze_token_bridge::bridge::TokenBridge;
use gaze_token_bridge::ingest::CorpusIngestor;
use gaze_token_bridge::model::{BridgeRequest, BridgeSearchOutcome, Principal, RequestedScope};
use gaze_token_bridge::persistent::{
    FileCorpusIndexStore, DEFAULT_DOMAIN_ID, DEFAULT_INDEX_DIR, LOCAL_ACTION, LOCAL_PRINCIPAL_ID,
    LOCAL_PURPOSE, LOCAL_ROLE, LOCAL_TOOL_NAME, LOCAL_WORKSPACE_ID,
};
use gaze_token_bridge::projection::HmacDomainProjector;
use gaze_token_bridge::registry::IndexDomainRegistry;
use gaze_token_bridge::util::sha256_hex;
use gaze_token_bridge::{BridgeError, DenyReason, RedactionSession};

use crate::clean_overrides::CleanOverrides;
use crate::error::CliError;
use crate::pipeline::build::{map_pipeline_error, resolve_pipeline_builder};

const NER_MODEL_DIR_ENV: &str = "GAZE_NER_MODEL_DIR";
const NYM_MODEL_DIR_ENV: &str = "GAZE_NYM_MODEL_DIR";
const OPF_COMMAND_ENV: &str = "GAZE_OPENAI_FILTER_OPF";
const OPF_CHECKPOINT_ENV: &str = "OPF_CHECKPOINT";

/// Optional safety net for `gaze index`. The ingest detector is the pinned NER bundle; a net
/// adds a residual check on ingest output and on search snippets.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum IndexSafetyNet {
    OpenaiFilter,
    Nym,
}

pub(crate) struct IndexSafetyNetArgs {
    pub(crate) safety_net: Option<IndexSafetyNet>,
    pub(crate) opf_command: Option<PathBuf>,
    pub(crate) opf_checkpoint: Option<PathBuf>,
    pub(crate) nym_model_dir: Option<PathBuf>,
    pub(crate) safety_net_timeout_ms: u64,
}

pub(crate) struct IngestArgs {
    pub(crate) dir: PathBuf,
    pub(crate) domain: String,
    pub(crate) index_path: Option<PathBuf>,
    pub(crate) on_residual: OnResidual,
    pub(crate) ner_model_dir: Option<PathBuf>,
    pub(crate) net: IndexSafetyNetArgs,
}

pub(crate) struct SearchArgs {
    pub(crate) entity: String,
    pub(crate) domain: String,
    pub(crate) class: Option<PiiClass>,
    pub(crate) index_path: Option<PathBuf>,
    pub(crate) net: IndexSafetyNetArgs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum OnResidual {
    Redact,
    Strict,
    Refuse,
}

impl OnResidual {
    fn fallback(self) -> SafetyNetFallback {
        match self {
            Self::Redact => SafetyNetFallback::Redact,
            Self::Strict => SafetyNetFallback::Strict,
            Self::Refuse => SafetyNetFallback::Refuse,
        }
    }
}

pub(crate) fn parse_index_class(value: &str) -> Result<PiiClass, String> {
    match value {
        "org" => Ok(PiiClass::Organization),
        other => PiiClass::from_canonical_str(other)
            .or_else(|| PiiClass::from_policy_name(other))
            .ok_or_else(|| {
                "class must be one of name, email, location, org, organization, or custom:<name> (for example custom:phone)".to_string()
            }),
    }
}

pub(crate) fn default_domain() -> String {
    DEFAULT_DOMAIN_ID.to_string()
}

pub(crate) fn ingest(args: IngestArgs) -> Result<(), CliError> {
    let index_path = resolve_index_path(args.index_path);
    let docs = collect_docs(&args.dir)?;
    let classes = classes_for_docs(&docs);
    let ingest = build_index_pipeline(args.ner_model_dir, &args.net)?;

    let mut store = FileCorpusIndexStore::load_or_create(&index_path, &args.domain, &classes)
        .map_err(map_bridge_error)?;
    let policy_json = store.policy_json().map_err(map_bridge_error)?;
    let registry = IndexDomainRegistry::from_json(&policy_json).map_err(map_bridge_error)?;
    let domain = registry
        .domain(&args.domain)
        .cloned()
        .ok_or_else(index_failed)?;
    let projector = HmacDomainProjector::new(&registry);
    let ingestor =
        CorpusIngestor::with_locale_chain(&ingest.pipeline, &domain, &projector, ingest.locales)
            .with_dictionaries(ingest.dictionaries)
            .with_safety_net_resolution_fallback(args.on_residual.fallback());

    store.clear_domain(&args.domain);
    let mut ingested_files = 0_usize;
    for doc in &docs {
        let hit = ingestor
            .ingest_text(doc.doc_id(), &doc.text)
            .map_err(map_bridge_error)?;
        store.insert_hit(args.domain.clone(), hit);
        ingested_files += 1;
    }
    store.save().map_err(map_bridge_error)?;

    println!("files: {ingested_files}");
    println!("entities: {}", store.entity_count_for_domain(&args.domain));
    println!("domain: {}", args.domain);
    println!("index: {}", store.index_file_path().display());
    println!("owner-side index is sensitive; raw values live only in this encrypted local store");

    Ok(())
}

pub(crate) fn search(args: SearchArgs) -> Result<(), CliError> {
    let index_path = resolve_index_path(args.index_path);
    let store = FileCorpusIndexStore::load(&index_path).map_err(map_bridge_error)?;
    let domain = store
        .domain(&args.domain)
        .cloned()
        .ok_or_else(index_failed)?;
    let policy_json = store.policy_json().map_err(map_bridge_error)?;
    // TokenBridge denies every search that has no output safety net, so refuse up front with the
    // flag the caller is missing instead of a generic denial.
    if args.net.safety_net.is_none() {
        return Err(CliError::SafetyNetConfigDetail(
            "gaze index search requires --safety-net openai-filter|nym: results pass an output safety net before they are shown".to_string(),
        ));
    }
    let output_safety_net = build_index_output_safety_net_pipeline(&args.net)?;
    let mut bridge = TokenBridge::from_policy_json_and_store(&policy_json, store)
        .map_err(map_bridge_error)?
        .with_output_safety_net(output_safety_net, vec![LocaleTag::Global]);

    let principal = local_principal(&domain);
    let session = RedactionSession::ephemeral_for(&principal.id).map_err(map_bridge_error)?;

    // When `--class` is omitted, do not guess a single class: the PII class is a
    // hard discriminator through tokenize/canonicalize/project, so a wrong guess
    // (e.g. `Name` for an `Organization` entity) deterministically misses. Probe
    // every class the target domain is configured to hold, and aggregate hits.
    let candidate_classes: Vec<PiiClass> = match args.class {
        Some(class) => vec![class],
        None => domain.allowed_entity_classes.clone(),
    };

    let mut seen_doc_ids = BTreeSet::new();
    for class in candidate_classes {
        let source_token = session
            .tokenize(&class, &args.entity)
            .map_err(map_bridge_error)?;
        let request = BridgeRequest {
            principal: principal.clone(),
            tenant_id: principal.tenant_id.clone(),
            workspace_id: principal.workspace_id.clone(),
            agent_run_id: "gaze-index-cli".to_string(),
            conversation_session_id: session.session_id().to_string(),
            tool_name: LOCAL_TOOL_NAME.to_string(),
            action: LOCAL_ACTION.to_string(),
            purpose: LOCAL_PURPOSE.to_string(),
            source_token,
            target_domain: args.domain.clone(),
            requested_scope: RequestedScope::SameDomain,
        };
        match bridge.search(&session, &request) {
            BridgeSearchOutcome::Allowed(response) if !response.results.is_empty() => {
                for hit in response.results {
                    if seen_doc_ids.insert(hit.doc_id.clone()) {
                        println!("doc: {}", hit.doc_id);
                        println!("snippet: {}", hit.snippet);
                    }
                }
            }
            BridgeSearchOutcome::Allowed(_) => {}
            BridgeSearchOutcome::Denied(reason) => return Err(index_denied(reason, &args.net)),
        }
    }

    if seen_doc_ids.is_empty() {
        println!("no hits");
    }
    println!("raw PII never shown (owner-side only)");

    Ok(())
}

fn resolve_index_path(index_path: Option<PathBuf>) -> PathBuf {
    index_path
        .or_else(|| std::env::var_os("GAZE_INDEX_PATH").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_INDEX_DIR))
}

fn collect_docs(root: &Path) -> Result<Vec<SourceDoc>, CliError> {
    let mut docs = Vec::new();
    collect_docs_inner(root, root, &mut docs)?;
    docs.sort_by(|left, right| left.relative.cmp(&right.relative));
    Ok(docs)
}

fn collect_docs_inner(root: &Path, path: &Path, docs: &mut Vec<SourceDoc>) -> Result<(), CliError> {
    let entries = fs::read_dir(path).map_err(|_| CliError::Io)?;
    for entry in entries {
        let entry = entry.map_err(|_| CliError::Io)?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|_| CliError::Io)?;
        if file_type.is_dir() {
            collect_docs_inner(root, &path, docs)?;
            continue;
        }
        if !file_type.is_file() || !is_text_markdown(&path) {
            continue;
        }

        let text = fs::read_to_string(&path).map_err(|_| CliError::InvalidEncoding)?;
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        docs.push(SourceDoc { relative, text });
    }
    Ok(())
}

fn is_text_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            let extension = extension.to_ascii_lowercase();
            extension == "txt" || extension == "md"
        })
        .unwrap_or(false)
}

fn classes_for_docs(docs: &[SourceDoc]) -> Vec<PiiClass> {
    let mut classes = BTreeSet::from([PiiClass::Email, PiiClass::Name, PiiClass::Organization]);
    for doc in docs {
        classes.extend(field_classes(&doc.text));
    }
    classes.into_iter().collect()
}

/// The ingest pipeline and the detection inputs it was resolved with.
struct IndexIngestPipeline {
    pipeline: Pipeline,
    locales: Vec<LocaleTag>,
    dictionaries: DictionaryBundle,
}

/// The policy-less `gaze clean` resolution (bundled `core`, default rule tokenize) plus the
/// index's pinned NER bundle, field-label detector and optional net. Sharing the resolver keeps
/// one owner for the deterministic floor: an identifier `gaze clean` tokenizes never reaches the
/// snippet that `gaze index search` prints raw.
fn build_index_pipeline(
    ner_model_dir: Option<PathBuf>,
    net: &IndexSafetyNetArgs,
) -> Result<IndexIngestPipeline, CliError> {
    let ner = index_ner_recognizer(ner_model_dir)?;
    let resolved = resolve_pipeline_builder(None, &CleanOverrides::default(), &[], None, None)?;
    let builder = resolved
        .builder
        .detector(FieldEntityDetector)
        .recognizer(ner);
    let pipeline = register_index_safety_net(builder, net)?
        .build()
        .map_err(map_pipeline_error)?;
    Ok(IndexIngestPipeline {
        pipeline,
        locales: resolved.locale_chain.as_slice().to_vec(),
        dictionaries: resolved.dictionaries,
    })
}

fn build_index_output_safety_net_pipeline(net: &IndexSafetyNetArgs) -> Result<Pipeline, CliError> {
    register_index_safety_net(Pipeline::builder(), net)?
        .build()
        .map_err(|err| {
            CliError::PolicyConfigDetail(format!("index output safety-net build failed: {err}"))
        })
}

/// Loads the ingest NER detector: `--ner-model-dir`, else `GAZE_NER_MODEL_DIR`. Without it the
/// index has no prose name/organization detector, so ingest refuses to run.
fn index_ner_recognizer(ner_model_dir: Option<PathBuf>) -> Result<NerRecognizer, CliError> {
    let model_dir = ner_model_dir
        .or_else(|| std::env::var_os(NER_MODEL_DIR_ENV).map(PathBuf::from))
        .ok_or_else(|| {
            CliError::IndexNerModelMissing(format!(
                "gaze index ingest requires --ner-model-dir or {NER_MODEL_DIR_ENV}; install the pinned NER bundle with `gaze setup`"
            ))
        })?;
    NerRecognizer::load_pinned_davlan(&model_dir, NerOptions::default()).map_err(|err| {
        CliError::IndexNerModelMissing(format!("index NER bundle failed to load: {err}"))
    })
}

/// Adds the optional safety net. Absent `--safety-net`, no net runs; present, every setting it
/// needs must resolve or the command fails closed.
fn register_index_safety_net(
    builder: PipelineBuilder,
    net: &IndexSafetyNetArgs,
) -> Result<PipelineBuilder, CliError> {
    match net.safety_net {
        None => Ok(builder),
        Some(IndexSafetyNet::OpenaiFilter) => {
            let command = net
                .opf_command
                .clone()
                .or_else(|| std::env::var_os(OPF_COMMAND_ENV).map(PathBuf::from))
                .ok_or_else(|| {
                    CliError::SafetyNetConfigDetail(format!(
                        "--safety-net openai-filter requires --opf-command or {OPF_COMMAND_ENV}"
                    ))
                })?;
            let checkpoint = net
                .opf_checkpoint
                .clone()
                .or_else(|| std::env::var_os(OPF_CHECKPOINT_ENV).map(PathBuf::from))
                .ok_or_else(|| {
                    CliError::SafetyNetConfigDetail(format!(
                        "--safety-net openai-filter requires --opf-checkpoint or {OPF_CHECKPOINT_ENV}"
                    ))
                })?;
            let config = crate::pipeline::run::pin_opf_checkpoint(
                SubprocessOpenAiFilterConfig::new(command),
            )
            .with_checkpoint_path(checkpoint)
            .with_timeout(Duration::from_millis(net.safety_net_timeout_ms));
            Ok(builder.register_safety_net(OpenAiFilterSafetyNet::new(config)))
        }
        Some(IndexSafetyNet::Nym) => {
            let model_dir = net
                .nym_model_dir
                .clone()
                .or_else(|| std::env::var_os(NYM_MODEL_DIR_ENV).map(PathBuf::from))
                .ok_or_else(|| {
                    CliError::SafetyNetConfigDetail(format!(
                        "--safety-net nym requires --nym-model-dir or {NYM_MODEL_DIR_ENV}; install the bundle with `gaze setup --safety-net nym`"
                    ))
                })?;
            verify_nym_bundle(&model_dir).map_err(|err| {
                CliError::SafetyNetConfigDetail(format!("index nym bundle failed to verify: {err}"))
            })?;
            Ok(builder.register_safety_net(NymSafetyNet::new(NymConfig::new(model_dir))))
        }
    }
}

fn local_principal(domain: &gaze_token_bridge::model::IndexDomain) -> Principal {
    Principal {
        id: LOCAL_PRINCIPAL_ID.to_string(),
        roles: vec![LOCAL_ROLE.to_string()],
        tenant_id: domain.tenant_id.clone(),
        workspace_id: LOCAL_WORKSPACE_ID.to_string(),
    }
}

fn map_bridge_error(err: BridgeError) -> CliError {
    match err {
        BridgeError::Policy(message) => CliError::PolicyConfigDetail(message),
        BridgeError::SafetyNetFallback(reason) => CliError::SafetyNetFallback { reason },
        BridgeError::Untransformable(reason) => CliError::Untransformable { reason },
        BridgeError::SafetyNet(err) => crate::pipeline::run::map_safety_net_error(err),
        BridgeError::Session(message)
            if message.contains("safety net") || message.contains("SafetyNet") =>
        {
            CliError::SafetyNetConfigDetail(format!("index safety net failed closed: {message}"))
        }
        BridgeError::Session(message) => {
            CliError::PolicyConfigDetail(format!("index session failed closed: {message}"))
        }
        // The CLI always resolves suspects, so a suspect-count refusal and any future
        // variant fail closed without detail.
        _ => index_failed(),
    }
}

fn index_denied(reason: DenyReason, net: &IndexSafetyNetArgs) -> CliError {
    // The bridge maps several failures to TranslatorFailed, so suggest a check, not a diagnosis.
    let hint = if matches!(reason, DenyReason::TranslatorFailed)
        && net.safety_net == Some(IndexSafetyNet::OpenaiFilter)
    {
        "; check the OPF checkpoint against the pinned bundle (fine-tuned models are unsupported)"
    } else {
        ""
    };
    CliError::PolicyConfigDetail(format!("index search failed closed: {reason:?}{hint}"))
}

fn index_failed() -> CliError {
    CliError::PolicyConfigDetail("index operation failed closed".to_string())
}

struct SourceDoc {
    relative: String,
    text: String,
}

impl SourceDoc {
    fn doc_id(&self) -> String {
        let digest = sha256_hex(&self.relative);
        format!("doc:{}", &digest[..16])
    }
}

#[derive(Debug)]
struct FieldEntityDetector;

impl Detector for FieldEntityDetector {
    /// A value behind a known field label is rule evidence.
    fn evidence(&self) -> gaze::EvidenceKind {
        gaze::EvidenceKind::Rule
    }

    fn detect(&self, input: &str) -> Vec<Detection> {
        field_detections(input, None)
    }

    fn try_detect_with_context(
        &self,
        input: &str,
        ctx: &gaze::DetectContext<'_>,
    ) -> Result<Vec<Detection>, gaze_types::RecognizerRuntimeError> {
        Ok(field_detections(input, ctx.source_spans))
    }
}

fn field_classes(input: &str) -> Vec<PiiClass> {
    let normalized = gaze_types::normalize::normalize(input);
    field_detections(&normalized.text, Some(&normalized.spans))
        .into_iter()
        .map(|detection| detection.class)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn field_detections(input: &str, source_spans: Option<&[(usize, usize)]>) -> Vec<Detection> {
    let mut detections = Vec::new();
    let mut offset = 0_usize;

    for segment in input.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\r', '\n']);
        if let Some(detection) = field_detection_for_line(line, offset, source_spans) {
            detections.push(detection);
        }
        offset += segment.len();
    }

    detections
}

fn field_detection_for_line(
    line: &str,
    line_offset: usize,
    source_spans: Option<&[(usize, usize)]>,
) -> Option<Detection> {
    let colon = line.find(':')?;
    let label = &line[..colon];
    let class = class_for_label(&normalize_label(label, None)).or_else(|| {
        // The pipeline drops U+200B, but its source span map distinguishes a lost
        // word boundary from a genuinely compact label. Never rewrite the value.
        let spans = source_spans?.get(line_offset..line_offset + colon)?;
        if !spans.windows(2).any(|pair| pair[0].1 < pair[1].0) {
            return None;
        }
        class_for_label(&normalize_label(label, Some(spans)))
    })?;
    let value_part = &line[colon + 1..];
    let trimmed_start = value_part.trim_start();
    let leading = value_part.len() - trimmed_start.len();
    let trimmed = trimmed_start
        .trim_end_matches(|ch: char| ch.is_ascii_whitespace() || matches!(ch, ';' | ','));
    if trimmed.is_empty() {
        return None;
    }

    let start = line_offset + colon + 1 + leading;
    let end = start + trimmed.len();
    Some(Detection::new(start..end, class, "gaze.index.field"))
}

fn normalize_label(label: &str, source_spans: Option<&[(usize, usize)]>) -> String {
    let mut out = String::new();
    let mut pending_underscore = false;
    for (at, ch) in label.char_indices() {
        if ch.is_ascii_alphanumeric() {
            pending_underscore |= at > 0 && source_spans.is_some_and(|s| s[at - 1].1 < s[at].0);
            if pending_underscore && !out.is_empty() {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
            pending_underscore = false;
        } else {
            pending_underscore = true;
        }
    }
    out
}

fn class_for_label(label: &str) -> Option<PiiClass> {
    match label {
        "name" | "full_name" | "customer_name" | "contact_name" | "person_name" => {
            Some(PiiClass::Name)
        }
        "organization" | "organisation" | "org" | "company" | "employer" => {
            Some(PiiClass::Organization)
        }
        "email" | "email_address" => None,
        custom
            if custom.ends_with("_id")
                || custom.ends_with("_ref")
                || custom.ends_with("_number")
                || custom.ends_with("_code") =>
        {
            PiiClass::custom(custom).ok()
        }
        _ => None,
    }
}
