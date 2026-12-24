mod lineage;
mod occurrence;
mod outcomes;
mod protection;
use occurrence::{Batch, Ledger, Occurrence, Origin, Relation};
mod record_policy;
mod recovery;
mod residual;
pub use lineage::{
    CandidateEvent, CandidateOutcome, ContributionRole, Defeat, DefeatKind, TraceContribution,
    TraceSettlement,
};
pub use protection::{BoundaryRefusal, ProtectionContext, ProtectionError};

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

#[cfg(feature = "bundled-recognizers")]
use gaze_recognizers::{
    LocaleAwareModelRegistry, ModelError, ModelHints, ModelInput, ModelSpan, ModelStage,
};
use gaze_types::redaction_marker::redaction_marker;
use gaze_types::{
    AmbiguityRecord, CollisionMembership, EmittedTokenSpan, FallbackReason,
    LabelledValueScanReason, LeakKind, LeakReport, LeakReportTelemetry, LeakSuspect, Manifest,
    RedactionLogError, RedactionLogger, RestorePolicy, RestoreTelemetry, RestoredText, SafetyNet,
    SafetyNetContext, SafetyNetError, ValidatorFailReason,
};
use thiserror::Error;

use crate::detector::{Detection, Detector, PiiClass};
use crate::field_context::{document_field_spans, project_to_normalized, CallerFields};
use crate::normalize::normalize;
use crate::policy::PolicyError;
use crate::redaction_log::{ConflictTier, DocumentKind, RedactionEntry};
use crate::registry::{Candidate, DetectContext, Recognizer, RecognizerRegistry};
use crate::rule::{Action, Rule, RuleContext};
use crate::rulepack::RulepackError;
use crate::safety_net_scan::SafetyNetScanText;
use crate::session::{CommittedSessionSnapshot, RestoreEvent, Session, SessionTransaction};
use crate::spelling::{JsonStringLiterals, SourceSpelling};
use crate::sweep::{ManifestEvidence, SweepLink, SweepMatcher, SweepSource};
use crate::types::{CleanDocument, RawDocument, Value};
use crate::DictionaryBundle;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    #[error("invalid custom class: {0}")]
    EmptyCustomClassName(#[from] gaze_types::EmptyCustomClassName),
    #[error("strict protection failed: {0}")]
    Protection(#[from] ProtectionError),
    #[error("invalid regex: {0}")]
    InvalidRegex(#[source] regex::Error),
    #[error("restore manifest matcher build failed")]
    RestoreMatcherBuild,
    /// Staged manifest allocation would exceed the host's reserved budget.
    #[error("session manifest capacity exceeded")]
    SessionCapacity,
    /// An exact manifest-owned run has multiple valid token splits.
    /// Carries no token spelling or mapped owner value.
    #[error("ambiguous token run: [REDACTED]")]
    AmbiguousTokenRun,
    #[error("unknown token: [REDACTED]")]
    UnknownToken {
        class: PiiClass,
        ordinal: u32,
        raw: String,
    },
    #[error("ephemeral sessions cannot be exported")]
    ExportForbidden,
    #[error("document extension integrity fields cannot be empty")]
    EmptyDocumentIntegrity,
    #[error("invalid snapshot version: {0}")]
    InvalidSnapshotVersion(u8),
    #[error("snapshot signature verification failed")]
    InvalidSnapshotSignature,
    #[error("snapshot expired: issued_at={issued_at}, ttl_secs={ttl_secs}")]
    BlobExpired { issued_at: u64, ttl_secs: u64 },
    #[error("snapshot decode failed: {0}")]
    SnapshotDecode(#[source] serde_json::Error),
    #[error("invalid snapshot payload")]
    InvalidSnapshotPayload,
    #[error("sqlite error: {0}")]
    Sqlite(String),
    #[error("policy error: {0}")]
    Policy(#[from] PolicyError),
    #[error("rulepack error: {0}")]
    Rulepack(#[from] RulepackError),
    #[error("safety net error: {0}")]
    SafetyNet(#[from] SafetyNetError),
    #[error("invalid recognizer registration: {0}")]
    RegistryBuild(#[from] crate::RegistryBuildError),
    #[error("recognizer detection failed: {0}")]
    RecognizerDetect(#[from] gaze_types::DetectError),
    #[error("redaction log error: {0}")]
    RedactionLog(#[from] RedactionLogError),
    #[error("safety net fallback failed closed: {0:?}")]
    SafetyNetFallback(FallbackReason),
    #[error("safety net span invalid: start={start}, end={end}, text_len={text_len}")]
    SafetyNetSpanInvalid {
        start: usize,
        end: usize,
        text_len: usize,
    },
    #[error("capitals heuristic gate is unsupported for locale {locale}")]
    UnsupportedCapitalHeuristicLocale { locale: String },
    #[error("unsupported raw document variant")]
    UnsupportedRawDocumentVariant,
    #[error("unsupported structured value variant")]
    UnsupportedValueVariant,
    #[error(
        "safety-net mode {mode:?} is unsupported for structured documents; \
         pass SafetyNetMode::Strict or SafetyNetMode::Tolerant, or use scan_safety_nets_structured"
    )]
    UnsupportedSafetyNetModeForStructured { mode: SafetyNetMode },
    #[error("unsupported policy action variant")]
    UnsupportedActionVariant,
    #[error("cannot establish record identifier policy inheritance across an opaque rule")]
    OpaqueRecordPolicy,
    #[error("manifest sweep failed closed: {0}")]
    ManifestSweep(#[from] crate::sweep::ManifestSweepError),
}

/// Primary safety-net action. See [`SafetyNetPolicy`] for how it composes with
/// [`SafetyNetFallback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SafetyNetMode {
    /// Observe only. Suspects are reported, never acted on; the boundary is expected to reject
    /// the document when suspects are reported.
    Strict,
    /// Observe only. Suspects are reported, never acted on; the boundary is expected to ship the
    /// document with a warning. Dev-only.
    Tolerant,
    /// Delete every suspect span (one-way). Overlapping manifest tokens are swallowed by the
    /// deletion; a proven-inconsistent manifest fails closed.
    Redact,
    /// Tokenize every suspect reversibly, re-run the nets, and hand any residual to the
    /// [`SafetyNetFallback`].
    Resolve,
}

/// Residual policy for [`SafetyNetMode::Resolve`]: what happens when the resolve pass cannot
/// honor a suspect or the re-run still reports one. Not consulted by any other mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SafetyNetFallback {
    /// Reject the whole document with [`Error::SafetyNetFallback`].
    Strict,
    /// Ship the residual bytes untouched. Dev-only.
    Tolerant,
    /// Tokenize the residuals a post-resolution re-scan found when every one of them can be
    /// tokenized reversibly; otherwise replace the residual spans with a one-way marker. A
    /// first-pass refusal is always redacted. Then scan once more with the live manifest.
    /// Reject with [`Error::SafetyNetFallback`] if an actionable suspect remains; net errors
    /// propagate. This checks configured nets only, not detection completeness.
    Redact,
    /// The reversible default. Runs every reversible step [`Self::Redact`] runs (a second
    /// resolve round and residual tokenization), then rejects the document with
    /// [`Error::SafetyNetFallback`] wherever `Redact` would write a one-way marker. Output is
    /// therefore either fully restorable or refused; nothing is deleted.
    Refuse,
}

/// Post-detection safety-net policy: a primary [`SafetyNetMode`] plus the residual
/// [`SafetyNetFallback`] consulted only under `Resolve`.
///
/// The two public fields can spell twelve pairs, but the pipeline has six behaviours. The
/// mapping is total and lives in [`SafetyNetPolicy::decision`]; every pipeline arm reads the
/// [`SafetyNetDecision`], never the raw pair, so a pair whose `fallback` is not consulted is
/// documented here rather than silently ignored:
///
/// | `mode`     | `fallback` | [`SafetyNetDecision`]                     |
/// |------------|------------|-------------------------------------------|
/// | `Strict`   | any        | `Observe { strict: true }`                |
/// | `Tolerant` | any        | `Observe { strict: false }`               |
/// | `Redact`   | any        | `Redact`                                  |
/// | `Resolve`  | `f`        | `Resolve { on_residual: f }`              |
///
/// [`Default`] is `Resolve` + `Refuse`: every suspect is tokenized reversibly or the document is
/// refused. It is the policy every policy-less convenience entry point
/// (`clean_with_safety_net*`) uses. `Resolve` + `Redact` was the default from v0.8.1 until 1.0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SafetyNetPolicy {
    pub mode: SafetyNetMode,
    pub fallback: SafetyNetFallback,
}

/// The total lowering of a [`SafetyNetPolicy`]: what the pipeline actually does after the nets
/// report. Obtain it through [`SafetyNetPolicy::decision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SafetyNetDecision {
    /// Run the nets and return the report; mutate nothing. `strict` records whether the caller
    /// asked for the strict boundary (`SafetyNetMode::Strict`: reject when suspects are reported)
    /// or the tolerant one (`SafetyNetMode::Tolerant`: ship with a warning). The pipeline itself
    /// never rejects under `Observe`; the boundary that owns the exit code does.
    Observe { strict: bool },
    /// Delete every suspect span. No residual step exists, so no fallback is consulted.
    Redact,
    /// Tokenize suspects, re-run the nets, and apply `on_residual` to whatever remains.
    Resolve { on_residual: SafetyNetFallback },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PipelineOptimizationConfig {
    pub skip_class_gating: bool,
    pub capitals_heuristic_gate: bool,
    /// Compatibility flag only. Protection always rescans the complete input.
    pub prefix_cache: bool,
    pub length_bucketing: bool,
}

impl PipelineOptimizationConfig {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_skip_class_gating(mut self, enabled: bool) -> Self {
        self.skip_class_gating = enabled;
        self
    }
    pub fn with_capitals_heuristic_gate(mut self, enabled: bool) -> Self {
        self.capitals_heuristic_gate = enabled;
        self
    }
    /// Retains the requested flag for compatibility; prefix reuse is disabled.
    pub fn with_prefix_cache(mut self, enabled: bool) -> Self {
        self.prefix_cache = enabled;
        self
    }
    pub fn with_length_bucketing(mut self, enabled: bool) -> Self {
        self.length_bucketing = enabled;
        self
    }
}

/// Compatibility control for callers that distinguish emitted output from mutation probes.
///
/// Both modes rescan the complete input without reading or storing prefix decisions. Reuse
/// cannot certify current detector/rule behavior or entities crossing an appended boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrefixCacheWriteMode {
    Allow,
    Suppress,
}

/// The shipped default: resolve reversibly, refuse what cannot be resolved
/// ([`SafetyNetFallback::Refuse`]). One-way redaction needs an explicit
/// [`SafetyNetFallback::Redact`] or [`SafetyNetMode::Redact`].
impl Default for SafetyNetPolicy {
    fn default() -> Self {
        Self {
            mode: SafetyNetMode::Resolve,
            fallback: SafetyNetFallback::Refuse,
        }
    }
}

impl SafetyNetPolicy {
    pub fn new(mode: SafetyNetMode, fallback: SafetyNetFallback) -> Self {
        Self { mode, fallback }
    }

    /// Lowers the `(mode, fallback)` pair to the one [`SafetyNetDecision`] the pipeline acts on.
    ///
    /// Total over the closed sets and pure: it is a function of the two public fields, so it can
    /// never disagree with them, which a cached field could once an adopter mutates `mode` after
    /// construction. Every pipeline arm reads this, never the raw pair.
    pub fn decision(&self) -> SafetyNetDecision {
        match self.mode {
            SafetyNetMode::Strict => SafetyNetDecision::Observe { strict: true },
            SafetyNetMode::Tolerant => SafetyNetDecision::Observe { strict: false },
            SafetyNetMode::Redact => SafetyNetDecision::Redact,
            SafetyNetMode::Resolve => SafetyNetDecision::Resolve {
                on_residual: self.fallback,
            },
        }
    }
}

/// The stateless PII pseudonymization engine.
///
/// `Pipeline` owns the recognizer registry, rule set, locale resolver, and optional audit logger.
/// Construct once per process and share across requests; create one [`Session`] per conversation
/// or request.
///
/// # Fail-closed
///
/// Construction fails if a recognizer fails to initialize, a validator name is unknown, or a policy
/// cannot be parsed. There is no silent degradation to a weaker detection posture.
///
/// # Thread safety
///
/// `Pipeline` is `Send + Sync`. Share across threads; create one [`Session`] per request.
///
/// # Quick example
///
/// ```rust,no_run
/// use gaze::{CleanDocument, Pipeline, RawDocument, Scope, Session};
///
/// let pipeline = Pipeline::builder().build()?;
/// let session = Session::new(Scope::Ephemeral)?;
/// let CleanDocument::Text(clean) = pipeline.redact(
///     &session,
///     RawDocument::Text("test".into()),
/// )? else {
///     panic!("expected text variant");
/// };
/// # let _ = clean;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct Pipeline {
    registry: Arc<RecognizerRegistry>,
    redaction_loggers: Vec<Arc<dyn RedactionLogger>>,
    safety_nets: Vec<Arc<dyn SafetyNet>>,
    #[cfg(feature = "bundled-recognizers")]
    safety_net_registry: Option<Arc<LocaleAwareModelRegistry>>,
    optimization_config: PipelineOptimizationConfig,
    restore_boundary_dlp_audit: bool,
    rules: Vec<crate::rule::RuleEntry>,
    residual_coverage: bool,
    caller_fields: CallerFields,
    outcomes: crate::policy::OutcomesPolicy,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SafetyNetExecution {
    // Preserve legacy observer optimizations and registry selection.
    Legacy,
    // All applicable nets, without making custom-net locale skips an error.
    Admission,
    // Also require every installed custom net to cover the active locales.
    Strict,
}

enum ProtectionTarget<'target, 'session> {
    Live(&'target Session),
    Staged(&'target mut SessionTransaction<'session>),
}

impl ProtectionTarget<'_, '_> {
    /// `spelling` is how `raw` is spelled where it was captured; it is recorded only when this
    /// call mints the token, so a value keeps the reading it was first seen with.
    fn tokenize_with_family(
        &mut self,
        family: &str,
        class: &PiiClass,
        raw: &str,
        spelling: SourceSpelling,
    ) -> Result<String> {
        match self {
            Self::Live(session) => session.tokenize_spelled(family, class, raw, spelling),
            Self::Staged(transaction) => transaction.tokenize_spelled(family, class, raw, spelling),
        }
    }

    fn format_preserving_fake(
        &mut self,
        class: &PiiClass,
        raw: &str,
        spelling: SourceSpelling,
    ) -> Result<String> {
        match self {
            Self::Live(session) => session.format_preserving_fake_spelled(class, raw, spelling),
            Self::Staged(transaction) => {
                transaction.format_preserving_fake_spelled(class, raw, spelling)
            }
        }
    }

    fn record_evidence(
        &mut self,
        family: Option<&str>,
        class: &PiiClass,
        raw: &str,
        evidence: ManifestEvidence,
    ) {
        match self {
            Self::Live(session) => session.record_evidence(family, class, raw, evidence),
            Self::Staged(transaction) => transaction.record_evidence(family, class, raw, evidence),
        }
    }

    fn sweep_matcher(&mut self) -> Result<Option<Arc<SweepMatcher>>> {
        match self {
            Self::Live(session) => session.sweep_matcher(),
            Self::Staged(transaction) => transaction.sweep_matcher(),
        }
    }

    fn audit_session_id(&self) -> &str {
        match self {
            Self::Live(session) => session.audit_session_id(),
            Self::Staged(transaction) => transaction.audit_session_id(),
        }
    }

    /// Restores a single token against the state this run is writing into.
    ///
    /// Integrity checks must ask the target, not the session: in `Staged` mode the tokens this
    /// run just emitted live in an uncommitted transaction and are invisible to the session.
    fn restore(&self, token: &str) -> Option<String> {
        match self {
            Self::Live(session) => session.restore(token),
            Self::Staged(transaction) => transaction.restore(token),
        }
    }

    fn contains_token(&self, token: &str) -> bool {
        match self {
            Self::Live(session) => session.contains_token(token),
            Self::Staged(transaction) => transaction.contains_token(token),
        }
    }

    fn restore_strict_text(&self, text: &str) -> std::result::Result<String, crate::RestoreError> {
        match self {
            Self::Live(session) => session.restore_strict_text(text),
            Self::Staged(transaction) => transaction.restore_strict_text(text),
        }
    }
}

/// Safety-net scan result.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct SafetyNetResult {
    /// Observer scans report the number of registered nets, including skipped nets.
    /// [`Pipeline::scan_required_safety_nets`] instead counts successful checks,
    /// including each executed model-registry backend.
    pub nets_run: usize,
    /// Metadata-only leak report aggregated across scanned leaves.
    pub report: LeakReport,
}

#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GazeLocalProtectionTraceItem {
    protection_outcome: gaze_types::ProtectionOutcome,
    raw_span: Range<usize>,
    class: PiiClass,
    kind: GazeLocalProtectionTraceKind,
    source_ids: Vec<String>,
    settlement: TraceSettlement,
    contributions: Vec<TraceContribution>,
}

impl GazeLocalProtectionTraceItem {
    /// Typed sensitivity evidence, independent of the emitted class name.
    pub fn protection_outcome(&self) -> gaze_types::ProtectionOutcome {
        self.protection_outcome
    }

    pub fn raw_start(&self) -> usize {
        self.raw_span.start
    }

    pub fn raw_end(&self) -> usize {
        self.raw_span.end
    }

    pub fn class(&self) -> &PiiClass {
        &self.class
    }

    pub fn stage(&self) -> &'static str {
        match self.kind {
            GazeLocalProtectionTraceKind::PrimaryPolicyTokenize
            | GazeLocalProtectionTraceKind::ResidualPolicyTokenize { .. } => "primary_pipeline",
            GazeLocalProtectionTraceKind::SafetyNetResolveTokenize
            | GazeLocalProtectionTraceKind::SafetyNetRedact
            | GazeLocalProtectionTraceKind::SafetyNetFallbackRedact => "safety_net",
        }
    }

    pub fn decision(&self) -> &'static str {
        match self.kind {
            GazeLocalProtectionTraceKind::PrimaryPolicyTokenize
            | GazeLocalProtectionTraceKind::ResidualPolicyTokenize { .. } => "policy",
            GazeLocalProtectionTraceKind::SafetyNetResolveTokenize => "resolve",
            GazeLocalProtectionTraceKind::SafetyNetRedact => "redact",
            GazeLocalProtectionTraceKind::SafetyNetFallbackRedact => "fallback_redact",
        }
    }

    pub fn action(&self) -> &'static str {
        match self.kind {
            GazeLocalProtectionTraceKind::PrimaryPolicyTokenize
            | GazeLocalProtectionTraceKind::ResidualPolicyTokenize { .. }
            | GazeLocalProtectionTraceKind::SafetyNetResolveTokenize => "tokenize",
            GazeLocalProtectionTraceKind::SafetyNetRedact
            | GazeLocalProtectionTraceKind::SafetyNetFallbackRedact => "redact",
        }
    }

    pub fn source_ids(&self) -> &[String] {
        &self.source_ids
    }

    /// Which pipeline step produced this item.
    pub fn settlement(&self) -> TraceSettlement {
        self.settlement
    }

    /// Every recognizer behind this item with its typed role. Unlike
    /// [`Self::source_ids`], which is lineage, only `winner`,
    /// `same_span_merge` and `co_member` entries detected bytes themselves.
    pub fn contributions(&self) -> &[TraceContribution] {
        &self.contributions
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GazeLocalProtectionTraceKind {
    PrimaryPolicyTokenize,
    ResidualPolicyTokenize { segment: usize, residual: usize },
    SafetyNetResolveTokenize,
    SafetyNetRedact,
    SafetyNetFallbackRedact,
}

impl std::fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipeline").finish_non_exhaustive()
    }
}

impl Pipeline {
    /// Tests an immutable routing control using only recognizers that declare rule evidence.
    ///
    /// Rules, dictionaries, validators, locale eligibility and policy actions are preserved.
    /// Learned recognizers and safety nets do not run. The caller must restrict this probe to
    /// bounded machine identifiers; free text needs the full protection boundary. The probe
    /// retains rule-backed manifest evidence in an isolated copy of the staged transaction.
    /// It never publishes caller session state or reuses prefix-cache state.
    /// Configured loggers still receive metadata-only audit attempts.
    pub fn deterministic_control_would_mutate(
        &self,
        transaction: &SessionTransaction<'_>,
        input: &str,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<bool> {
        let mut pipeline = self.clone();
        pipeline.registry = Arc::new(self.registry.deterministic_only());
        pipeline.safety_nets.clear();
        #[cfg(feature = "bundled-recognizers")]
        {
            pipeline.safety_net_registry = None;
        }
        pipeline.control_would_mutate(transaction, input, locale_chain, dictionaries)
    }

    /// Probes an immutable control with the full pipeline and captured request evidence.
    /// Mutations stay in a discarded transaction copy; audit attempts remain enabled.
    pub fn control_would_mutate(
        &self,
        transaction: &SessionTransaction<'_>,
        input: &str,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<bool> {
        let mut probe = transaction.fork_for_probe();
        let (clean, spans, report) = self.clean_transaction_with_safety_net_policy_detect_context(
            &mut probe,
            RawDocument::Text(input.to_owned()),
            locale_chain,
            dictionaries,
            // The probe's output is discarded, so a residual only has to show as a mutation:
            // `Redact` marks it, where the default `Refuse` would turn it into an error.
            SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact),
        )?;
        Ok(!matches!(clean, CleanDocument::Text(text) if text == input)
            || !spans.is_empty()
            || !report.suspects.is_empty())
    }

    /// The deterministic routing-control probe against immutable committed request evidence.
    /// The snapshot remains restore-only; all probe mutations are discarded privately.
    pub fn deterministic_snapshot_control_would_mutate(
        &self,
        snapshot: &CommittedSessionSnapshot,
        input: &str,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<bool> {
        let session = snapshot.session_for_probe();
        self.deterministic_control_would_mutate(
            &session.begin_transaction(),
            input,
            locale_chain,
            dictionaries,
        )
    }

    /// The full control probe against immutable committed request evidence.
    /// The snapshot remains restore-only; all probe mutations are discarded privately.
    pub fn snapshot_control_would_mutate(
        &self,
        snapshot: &CommittedSessionSnapshot,
        input: &str,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<bool> {
        let session = snapshot.session_for_probe();
        self.control_would_mutate(
            &session.begin_transaction(),
            input,
            locale_chain,
            dictionaries,
        )
    }

    /// The recognizer registry this pipeline detects with: every registered
    /// recognizer by id, the collision-family table, and the member classes a
    /// family token derives its action from.
    pub fn registry(&self) -> &RecognizerRegistry {
        &self.registry
    }

    /// Replace detection inputs while retaining policy rules, loggers and resident safety nets.
    /// Callers must assemble the registry against the same policy as this pipeline.
    pub fn with_recognizer_registry(mut self, registry: RecognizerRegistry) -> Self {
        self.registry = Arc::new(registry);
        self
    }

    /// Give private class aliases the same explicit built-in class actions.
    /// Aliases are host policy metadata; no private record values are retained.
    pub fn with_class_aliases(
        mut self,
        aliases: &std::collections::HashMap<PiiClass, PiiClass>,
    ) -> Self {
        self.rules = self
            .rules
            .iter()
            .flat_map(|rule| std::iter::once(rule.clone()).chain(rule.class_alias(aliases)))
            .collect();
        self
    }

    /// Replace rule and recognizer inputs with an explicitly assembled request policy.
    /// Resident models, safety nets and loggers retain their existing handles. Callers
    /// must preserve policy semantics when translating private class identifiers.
    pub fn with_detection_policy_from(mut self, policy: &Pipeline) -> Self {
        self.registry = policy.registry.clone();
        self.rules = policy.rules.clone();
        self.caller_fields = policy.caller_fields.clone();
        self.outcomes = policy.outcomes;
        self
    }

    /// Replace the `[outcomes]` dispositions applied before resolution.
    pub fn with_outcomes(mut self, outcomes: crate::policy::OutcomesPolicy) -> Self {
        self.outcomes = outcomes;
        self
    }

    /// The `[outcomes]` dispositions applied before resolution.
    pub fn outcomes(&self) -> crate::policy::OutcomesPolicy {
        self.outcomes
    }

    /// Replace the caller-declared fields located in each cleaned text document.
    pub fn with_caller_fields(mut self, fields: CallerFields) -> Self {
        self.caller_fields = fields;
        self
    }

    /// The caller-declared fields located in each cleaned text document.
    pub fn caller_fields(&self) -> &CallerFields {
        &self.caller_fields
    }

    pub fn builder() -> PipelineBuilder {
        PipelineBuilder::default()
    }

    pub fn with_redaction_logger<L>(mut self, logger: L) -> Pipeline
    where
        L: RedactionLogger + 'static,
    {
        self.redaction_loggers.push(Arc::new(logger));
        self
    }

    pub fn with_safety_net<N>(mut self, safety_net: N) -> Pipeline
    where
        N: SafetyNet + 'static,
    {
        self.safety_nets.push(Arc::new(safety_net));
        self
    }

    /// Number of installed safety nets, including a nonempty model registry.
    pub fn safety_net_count(&self) -> usize {
        self.safety_nets_len()
    }

    pub fn restore_with_telemetry(
        &self,
        session: &Session,
        text: &str,
    ) -> Result<(RestoredText, RestoreTelemetry)> {
        self.restore_with_policy_telemetry(session, text, RestorePolicy::Strict)
    }

    pub fn restore_with_policy_telemetry(
        &self,
        session: &Session,
        text: &str,
        policy: RestorePolicy,
    ) -> Result<(RestoredText, RestoreTelemetry)> {
        let assessment = session.assess_restore_text(text)?;
        let telemetry = assessment.telemetry(policy);
        Ok((
            RestoredText::new(assessment.into_restored().text),
            telemetry,
        ))
    }

    pub fn with_pipeline_optimizations(mut self, config: PipelineOptimizationConfig) -> Pipeline {
        self.optimization_config = config;
        self
    }

    #[cfg(feature = "bundled-recognizers")]
    pub fn with_safety_net_registry(mut self, registry: LocaleAwareModelRegistry) -> Pipeline {
        self.safety_net_registry = Some(Arc::new(registry));
        self
    }

    /// Pseudonymizes using the default `[Global]` locale chain.
    ///
    /// Prefer `pseudonymize_with_context` when policy, CLI, or rulepack locale
    /// defaults should constrain which recognizers run.
    pub fn redact(&self, session: &Session, raw: RawDocument) -> Result<CleanDocument> {
        let locale_chain = [crate::LocaleTag::Global];
        self.pseudonymize_with_context(session, raw, &locale_chain)
    }

    pub fn pseudonymize_with_context(
        &self,
        session: &Session,
        raw: RawDocument,
        locale_chain: &[crate::LocaleTag],
    ) -> Result<CleanDocument> {
        let dictionaries = DictionaryBundle::default();
        self.pseudonymize_with_detect_context(session, raw, locale_chain, &dictionaries)
    }

    pub fn pseudonymize_with_detect_context(
        &self,
        session: &Session,
        raw: RawDocument,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<CleanDocument> {
        let mut target = ProtectionTarget::Live(session);
        self.pseudonymize_target_with_detect_context(&mut target, raw, locale_chain, dictionaries)
    }

    /// Runs the detector/rule pipeline against isolated transaction state.
    ///
    /// Mapping publication occurs only when the caller commits
    /// the transaction. Configured [`RedactionLogger`] sinks still receive
    /// trusted-side attempt rows synchronously; discarding the transaction does
    /// not retract those metadata-only audit attempts.
    pub fn pseudonymize_transaction_with_detect_context(
        &self,
        transaction: &mut SessionTransaction<'_>,
        raw: RawDocument,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<CleanDocument> {
        self.pseudonymize_transaction_with_detect_context_and_prefix_cache_write_mode(
            transaction,
            raw,
            locale_chain,
            dictionaries,
            PrefixCacheWriteMode::Allow,
        )
    }

    /// Runs transactional protection with an explicit prefix-cache mode.
    ///
    /// Both modes rescan the complete input without caching. Detection, tokenization, and
    /// manifest staging still run. The caller decides whether staged mappings are committed.
    pub fn pseudonymize_transaction_with_detect_context_and_prefix_cache_write_mode(
        &self,
        transaction: &mut SessionTransaction<'_>,
        raw: RawDocument,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
        _prefix_cache_write_mode: PrefixCacheWriteMode,
    ) -> Result<CleanDocument> {
        let mut target = ProtectionTarget::Staged(transaction);
        self.pseudonymize_target_with_detect_context(&mut target, raw, locale_chain, dictionaries)
    }

    fn pseudonymize_target_with_detect_context(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        raw: RawDocument,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<CleanDocument> {
        match raw {
            RawDocument::Structured(structured_fields) => {
                let mut report = LeakReport::default();
                walk_structured(
                    self,
                    target,
                    &structured_fields,
                    locale_chain,
                    dictionaries,
                    &mut report,
                    LeafOp::Pseudonymize,
                )
                .map(CleanDocument::Structured)
            }
            RawDocument::Text(text) => {
                // The same field context every text clean passes: a whole-JSON document's
                // labelled fields bind here too.
                let fields = document_field_spans(&text, &self.caller_fields)?;
                Ok(CleanDocument::Text(
                    self.redact_text_with_manifest_uncached(
                        target,
                        &text,
                        None,
                        DocumentKind::Text,
                        locale_chain,
                        dictionaries,
                        None,
                        (!fields.is_empty()).then_some(gaze_types::FieldContext::Spans(&fields)),
                    )?
                    .text,
                ))
            }
            _ => Err(Error::UnsupportedRawDocumentVariant),
        }
    }

    /// Cleans `raw` under [`SafetyNetPolicy::default()`] (`Resolve` + `Refuse`).
    ///
    /// Observer-only behaviour (report suspects, mutate nothing) is an explicit policy: pass
    /// `SafetyNetPolicy::new(SafetyNetMode::Strict, ..)` to
    /// [`Self::clean_with_safety_net_policy_detect_context`], or use [`Self::scan_safety_nets`]
    /// on already-clean text.
    pub fn clean_with_safety_net(
        &self,
        session: &Session,
        raw: RawDocument,
        locale_chain: &[crate::LocaleTag],
    ) -> Result<(CleanDocument, Vec<EmittedTokenSpan>, LeakReport)> {
        let dictionaries = DictionaryBundle::default();
        self.clean_with_safety_net_detect_context(session, raw, locale_chain, &dictionaries)
    }

    /// [`Self::clean_with_safety_net`] with an explicit dictionary bundle; same default policy.
    pub fn clean_with_safety_net_detect_context(
        &self,
        session: &Session,
        raw: RawDocument,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<(CleanDocument, Vec<EmittedTokenSpan>, LeakReport)> {
        self.clean_with_safety_net_policy_detect_context(
            session,
            raw,
            locale_chain,
            dictionaries,
            SafetyNetPolicy::default(),
        )
    }

    pub fn clean_with_safety_net_policy_detect_context(
        &self,
        session: &Session,
        raw: RawDocument,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
        policy: SafetyNetPolicy,
    ) -> Result<(CleanDocument, Vec<EmittedTokenSpan>, LeakReport)> {
        let mut target = ProtectionTarget::Live(session);
        self.clean_target_with_safety_net_policy_detect_context(
            &mut target,
            raw,
            locale_chain,
            dictionaries,
            policy,
        )
    }

    /// Runs detector and safety-net protection against isolated transaction state.
    ///
    /// Mapping/cache publication and trusted-side audit-attempt behavior match
    /// [`Self::pseudonymize_transaction_with_detect_context`].
    pub fn clean_transaction_with_safety_net_policy_detect_context(
        &self,
        transaction: &mut SessionTransaction<'_>,
        raw: RawDocument,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
        policy: SafetyNetPolicy,
    ) -> Result<(CleanDocument, Vec<EmittedTokenSpan>, LeakReport)> {
        let mut target = ProtectionTarget::Staged(transaction);
        self.clean_target_with_safety_net_policy_detect_context(
            &mut target,
            raw,
            locale_chain,
            dictionaries,
            policy,
        )
    }

    fn clean_target_with_safety_net_policy_detect_context(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        raw: RawDocument,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
        policy: SafetyNetPolicy,
    ) -> Result<(CleanDocument, Vec<EmittedTokenSpan>, LeakReport)> {
        // Lowered once; every arm below reads the decision, never the raw pair.
        let decision = policy.decision();
        match raw {
            RawDocument::Structured(structured_fields) => {
                // Fail closed before any detection or tokenization runs. The structured path has
                // no enforcement stage: it cleans each leaf, runs the nets over the result, and
                // reports. Accepting an enforcing policy here and quietly performing observation
                // is the axis-1 hole this rejects — the caller asked for the suspect bytes to be
                // removed and would have been told, with `Ok`, that they were.
                if !matches!(decision, SafetyNetDecision::Observe { .. }) {
                    return Err(Error::UnsupportedSafetyNetModeForStructured { mode: policy.mode });
                }
                let mut report = LeakReport::default();
                let clean = walk_structured(
                    self,
                    target,
                    &structured_fields,
                    locale_chain,
                    dictionaries,
                    &mut report,
                    LeafOp::CleanAndScan(decision),
                )?;
                Ok((CleanDocument::Structured(clean), Vec::new(), report))
            }
            RawDocument::Text(text) => {
                let mut report = LeakReport::default();
                let fields = document_field_spans(&text, &self.caller_fields)?;
                let clean = self.clean_text_target(
                    target,
                    &text,
                    locale_chain,
                    dictionaries,
                    decision,
                    &mut report,
                    (!fields.is_empty()).then_some(gaze_types::FieldContext::Spans(&fields)),
                )?;
                Ok((
                    CleanDocument::Text(clean.text),
                    clean.manifest.into_spans()?,
                    report,
                ))
            }
            _ => Err(Error::UnsupportedRawDocumentVariant),
        }
    }

    /// The text clean path: primary pipeline, configured nets, then the safety-net decision.
    ///
    /// `report` is written before the decision runs, so it still names the suspects when the
    /// decision refuses. [`Self::resolve_boundary_text_target`] reads it for that reason.
    #[allow(clippy::too_many_arguments)]
    fn clean_text_target(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        text: &str,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
        decision: SafetyNetDecision,
        report: &mut LeakReport,
        field: Option<gaze_types::FieldContext<'_>>,
    ) -> Result<CleanText> {
        #[cfg(feature = "bundled-recognizers")]
        let _inference_request = gaze_recognizers::inference_request();
        let mut clean = self.redact_text_with_manifest_uncached(
            target,
            text,
            None,
            DocumentKind::Text,
            locale_chain,
            dictionaries,
            None,
            field,
        )?;
        *report = self.run_safety_nets(
            target,
            &clean.text,
            clean.manifest.projection(),
            DocumentKind::Text,
            locale_chain,
            None,
            decision,
        )?;
        self.apply_safety_net_policy(
            target,
            &mut clean,
            report,
            DocumentKind::Text,
            locale_chain,
            None,
            decision,
            None,
        )?;
        Ok(clean)
    }

    #[doc(hidden)]
    #[allow(clippy::type_complexity)]
    pub fn clean_text_with_safety_net_policy_detect_context_and_protection_trace(
        &self,
        session: &Session,
        text: &str,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
        policy: SafetyNetPolicy,
    ) -> Result<(
        CleanDocument,
        Vec<EmittedTokenSpan>,
        LeakReport,
        Vec<GazeLocalProtectionTraceItem>,
    )> {
        let (clean, manifest, report, trace, _) = self
            .clean_text_with_safety_net_policy_detect_context_and_protection_evidence(
                session,
                text,
                locale_chain,
                dictionaries,
                policy,
            )?;
        Ok((clean, manifest, report, trace))
    }

    /// [`Self::clean_text_with_safety_net_policy_detect_context_and_protection_trace`]
    /// plus one metadata-only [`CandidateEvent`] per primary-pool or vetoed
    /// candidate: which selection it joined or lost inside, and how.
    #[doc(hidden)]
    #[allow(clippy::type_complexity)]
    pub fn clean_text_with_safety_net_policy_detect_context_and_protection_evidence(
        &self,
        session: &Session,
        text: &str,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
        policy: SafetyNetPolicy,
    ) -> Result<(
        CleanDocument,
        Vec<EmittedTokenSpan>,
        LeakReport,
        Vec<GazeLocalProtectionTraceItem>,
        Vec<CandidateEvent>,
    )> {
        #[cfg(feature = "bundled-recognizers")]
        let _inference_request = gaze_recognizers::inference_request();
        let decision = policy.decision();
        let mut target = ProtectionTarget::Live(session);
        let mut protection_trace = ProtectionTraceCollector::new(text);
        let fields = document_field_spans(text, &self.caller_fields)?;
        let mut clean = self.redact_text_with_manifest_uncached(
            &mut target,
            text,
            None,
            DocumentKind::Text,
            locale_chain,
            dictionaries,
            Some(&mut protection_trace),
            (!fields.is_empty()).then_some(gaze_types::FieldContext::Spans(&fields)),
        )?;
        let mut report = self.run_safety_nets(
            &mut target,
            &clean.text,
            clean.manifest.projection(),
            DocumentKind::Text,
            locale_chain,
            None,
            decision,
        )?;
        self.apply_safety_net_policy(
            &mut target,
            &mut clean,
            &mut report,
            DocumentKind::Text,
            locale_chain,
            None,
            decision,
            Some(&mut protection_trace),
        )?;
        let events = std::mem::take(&mut protection_trace.events);
        let trace = protection_trace.finish(&clean.manifest.projection().spans)?;
        Ok((
            CleanDocument::Text(clean.text),
            clean.manifest.into_spans()?,
            report,
            trace,
            events,
        ))
    }

    /// Scan a complete output string without observer skip optimizations.
    ///
    /// Every installed custom net must cover the active locale chain; registry
    /// coverage and scanner errors fail closed. `nets_run` counts completed checks,
    /// not installed nets. Callers must reject zero checks and reported suspects.
    /// This scan neither cleans text nor proves primary-policy or restore coverage.
    pub fn scan_required_safety_nets(
        &self,
        session: &Session,
        clean_text: &str,
        locale_chain: &[crate::LocaleTag],
    ) -> Result<SafetyNetResult> {
        self.run_safety_nets_in_context(
            &mut ProtectionTarget::Live(session),
            clean_text,
            &Manifest::default(),
            DocumentKind::Text,
            locale_chain,
            None,
            SafetyNetDecision::Observe { strict: true },
            &DictionaryBundle::default(),
            SafetyNetExecution::Strict,
        )
    }

    pub fn scan_safety_nets(
        &self,
        session: &Session,
        clean_text: &str,
        locale_chain: &[crate::LocaleTag],
    ) -> Result<SafetyNetResult> {
        self.scan_safety_nets_with_dictionaries(
            session,
            clean_text,
            locale_chain,
            &DictionaryBundle::default(),
        )
    }

    /// Observer scan consuming caller-supplied locale and dictionaries.
    pub fn scan_safety_nets_with_dictionaries(
        &self,
        session: &Session,
        clean_text: &str,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<SafetyNetResult> {
        let nets_run = self.safety_nets_len();
        if nets_run == 0 {
            return Ok(SafetyNetResult {
                nets_run,
                report: LeakReport::default(),
            });
        }

        let mut target = ProtectionTarget::Live(session);
        let report = self
            .run_safety_nets_in_context(
                &mut target,
                clean_text,
                &Manifest::default(),
                DocumentKind::Text,
                locale_chain,
                None,
                SafetyNetDecision::Observe { strict: true },
                dictionaries,
                SafetyNetExecution::Legacy,
            )?
            .report;
        Ok(SafetyNetResult { nets_run, report })
    }

    pub fn scan_safety_nets_structured(
        &self,
        session: &Session,
        document: &BTreeMap<String, Value>,
        locale_chain: &[crate::LocaleTag],
    ) -> Result<SafetyNetResult> {
        self.scan_safety_nets_structured_with_dictionaries(
            session,
            document,
            locale_chain,
            &DictionaryBundle::default(),
        )
    }

    /// Observer scan consuming caller-supplied locale and dictionaries.
    pub fn scan_safety_nets_structured_with_dictionaries(
        &self,
        session: &Session,
        document: &BTreeMap<String, Value>,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<SafetyNetResult> {
        let nets_run = self.safety_nets_len();
        if nets_run == 0 {
            return Ok(SafetyNetResult {
                nets_run,
                report: LeakReport::default(),
            });
        }

        let mut report = LeakReport::default();
        let mut target = ProtectionTarget::Live(session);
        walk_structured(
            self,
            &mut target,
            document,
            locale_chain,
            dictionaries,
            &mut report,
            LeafOp::ScanOnly,
        )?;
        Ok(SafetyNetResult { nets_run, report })
    }

    pub fn restore_strict_text(&self, session: &Session, text: &str) -> Result<String> {
        match session.restore_strict_text_with_events(text) {
            Ok((restored, events)) => {
                if self.restore_boundary_dlp_audit {
                    self.log_restore_events(session, &events)?;
                }
                Ok(restored)
            }
            Err(Error::UnknownToken {
                class,
                ordinal,
                raw,
            }) => {
                self.log_restore_strict_rejection(session, class.clone(), ordinal)?;
                Err(Error::UnknownToken {
                    class,
                    ordinal,
                    raw,
                })
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pseudonymize_text(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        text: &str,
        field_name: Option<&str>,
        document_kind: DocumentKind,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<String> {
        Ok(self
            .redact_text_with_manifest(
                target,
                text,
                field_name,
                document_kind,
                locale_chain,
                dictionaries,
            )?
            .text)
    }

    #[allow(clippy::too_many_arguments)]
    fn redact_text_with_manifest(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        text: &str,
        field_name: Option<&str>,
        document_kind: DocumentKind,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
    ) -> Result<CleanText> {
        // Full rescans are required even for identical configuration: custom recognizers and
        // rules can change state, and a suffix can complete an entity across any cached split.
        self.redact_text_with_manifest_uncached(
            target,
            text,
            field_name,
            document_kind,
            locale_chain,
            dictionaries,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn redact_text_with_manifest_uncached(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        text: &str,
        field_name: Option<&str>,
        document_kind: DocumentKind,
        locale_chain: &[crate::LocaleTag],
        dictionaries: &DictionaryBundle,
        protection_trace: Option<&mut ProtectionTraceCollector<'_>>,
        field: Option<gaze_types::FieldContext<'_>>,
    ) -> Result<CleanText> {
        let context = DetectContext::new(locale_chain, dictionaries);
        self.redact_text_in_window(
            target,
            text,
            field_name,
            document_kind,
            context,
            protection_trace,
            field,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn redact_text_in_window(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        text: &str,
        field_name: Option<&str>,
        document_kind: DocumentKind,
        context: DetectContext<'_>,
        mut protection_trace: Option<&mut ProtectionTraceCollector<'_>>,
        field: Option<gaze_types::FieldContext<'_>>,
    ) -> Result<CleanText> {
        let locale_chain = context.locale_chain;
        gaze_types::perf_count!("input_bytes", text.len());
        let normalized = normalize(text);
        // Where each captured value sits decides the spelling its token records.
        let json_literals = JsonStringLiterals::scan(text);
        let spans = &normalized.spans;
        let mut ctx = context.with_source_spans(spans);
        ctx.structured_carrier |=
            document_kind == DocumentKind::Structured || json_literals.is_document();
        // Field spans arrive in source coordinates; recognizers read the normalized view.
        let projected;
        let field = match field {
            Some(gaze_types::FieldContext::Spans(fields)) => {
                projected = project_to_normalized(fields, spans, &normalized.text);
                (!projected.is_empty()).then_some(gaze_types::FieldContext::Spans(&projected))
            }
            other => other,
        };
        if let Some(field) = field {
            ctx = ctx.with_fields(field);
        }
        // A whole-input JSON number leaf: no repeat may become a token inside it.
        let whole_number = match field {
            Some(gaze_types::FieldContext::WholeInput(provenance))
                if provenance.json_type == gaze_types::JsonScalarType::Number =>
            {
                Some(provenance)
            }
            _ => None,
        };
        let (pool, vetoed) = self
            .registry
            .detect_candidate_pool(&normalized.text, &ctx)?;
        // Refusals wait for the repeat sweep, so the one error names every refused field.
        let (pool, mut refusals) =
            self.enforce_outcomes(target, pool, field_name, document_kind)?;
        let pool =
            self.prepare_chat_aliases(pool, &normalized, &json_literals, field_name, locale_chain)?;
        let mut whole = {
            let _perf = gaze_types::perf_span!("resolve1_ns");
            recovery::plan(pool, &self.registry, &normalized, text, locale_chain)?
        };
        let sweep_links = self.sweep_repeat_values(
            target,
            &mut whole,
            &normalized,
            text,
            &json_literals,
            field_name,
            locale_chain,
            whole_number,
            &mut refusals,
        )?;
        self.raise_refusals(target, refusals, field_name, document_kind)?;
        // House numbers are licensed by the final street spans, so they can only be
        // found once resolution (and the repeat-value sweep) has settled; the pool is
        // then resolved once more with them added. Every other candidate is unchanged,
        // a number overlapping an existing selection is never added, and a house number
        // is learned-tier evidence, so the sweep never propagates it.
        let house_numbers = street_corroborated_house_numbers(
            &whole.evidence,
            &normalized.text,
            &self.registry,
            locale_chain,
        );
        if !house_numbers.is_empty() {
            let mut originals = whole.evidence.originals;
            originals.extend(house_numbers);
            let _perf = gaze_types::perf_span!("resolve2_ns");
            whole = recovery::plan(
                crate::resolver::CandidatePool::new(originals),
                &self.registry,
                &normalized,
                text,
                locale_chain,
            )?;
        }
        // Address blocks grow from the settled address winners, house numbers
        // included, so they are found last and the pool is resolved once more.
        // A grown piece never overlaps a selection and is learned-tier evidence,
        // so the sweep never propagates it.
        let address_pieces = address_block_pieces(
            &whole.evidence,
            &normalized.text,
            &self.registry,
            locale_chain,
        );
        if !address_pieces.is_empty() {
            let mut originals = whole.evidence.originals;
            originals.extend(address_pieces);
            let _perf = gaze_types::perf_span!("resolve2_ns");
            whole = recovery::plan(
                crate::resolver::CandidatePool::new(originals),
                &self.registry,
                &normalized,
                text,
                locale_chain,
            )?;
        }
        let recovery::WholePlan {
            evidence,
            order,
            primary: resolved,
            recovered,
            family_emissions,
            ..
        } = whole;
        let context = build_context(field_name);
        let record_policy = record_policy::RecordPolicy::plan(
            self,
            &evidence,
            &normalized,
            &context,
            locale_chain,
        )?;
        let residual_plan = if self.residual_coverage {
            Some(residual::plan(
                self,
                &evidence,
                &order,
                &normalized.text,
                text,
                &context,
                locale_chain,
                &record_policy,
            )?)
        } else {
            None
        };
        let selection_ids = evidence
            .selections
            .iter()
            .enumerate()
            .map(|(id, selected)| {
                (
                    (selected.raw.start, selected.raw.end, selected.recovered),
                    id,
                )
            })
            .collect::<BTreeMap<_, _>>();
        let family_emissions = family_emissions
            .into_iter()
            .map(|(span, emission)| {
                (
                    span,
                    crate::conflict::hybrid_fallback::emit(&emission, &evidence.originals),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut ledger = Ledger::new(evidence);
        // Typed lineage is metadata for the protection trace only; building it
        // reads the decision graph and never changes a decision.
        let vetoed = vetoed
            .into_iter()
            .filter_map(|vetoed| translate_vetoed_candidate(vetoed, spans))
            .collect::<Vec<_>>();
        let lineages = match protection_trace.as_deref_mut() {
            Some(trace) => {
                let graph = lineage::DecisionGraph::new(ledger.segment());
                let (lineages, events): (Vec<_>, Vec<_>) = ledger
                    .segment()
                    .selections
                    .iter()
                    .map(|selection| {
                        graph
                            .selection(selection)
                            .map(|found| (found.lineage, found.events))
                            .map_err(protection_trace_error)
                    })
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .unzip();
                trace.events.extend(
                    graph
                        .candidate_events(events)
                        .map_err(protection_trace_error)?,
                );
                trace
                    .events
                    .extend(vetoed.iter().map(lineage::vetoed_event));
                lineages
            }
            None => Vec::new(),
        };
        let losers = merged_losers(&resolved, &self.registry);
        let mut detections = resolved
            .into_iter()
            .map(|candidate| {
                indexed_detection_from_candidate(candidate, &self.registry, &family_emissions)
            })
            .collect::<Vec<_>>();
        for loser in &losers {
            self.log_entry(
                target,
                loser,
                field_name,
                document_kind,
                self.action_for(&loser.detection, &build_context(field_name)),
                true,
            )?;
        }
        for vetoed in &vetoed {
            self.log_vetoed_entry(target, vetoed, field_name, document_kind)?;
        }

        detections.sort_by_key(|d| d.detection.span.start);
        // Primary effects stay interleaved in legacy order. Recovery runs only
        // after every primary action, logger and allocation has succeeded.
        let mut prepared = Vec::with_capacity(detections.len() + recovered.len());
        let recovered = recovered.into_iter().map(|candidate| {
            indexed_detection_from_candidate(candidate, &self.registry, &family_emissions)
        });
        let primary_count = detections.len();
        for (index, mut detection) in detections.into_iter().chain(recovered).enumerate() {
            let raw = text[detection.detection.span.clone()].to_string();
            if detection.recognizer_id.as_deref() == Some(crate::sweep::SWEEP_ID) {
                let span = &detection.detection.span;
                detection.sweep_link = sweep_links.get(&(span.start, span.end)).copied();
            }
            let resolved = self.resolve_action(&detection.detection.class, &context);
            let action = record_policy.effective(&detection.detection.span, resolved.action);
            if let (Some(derived), Some(record)) =
                (resolved.derived, detection.ambiguity_record.as_mut())
            {
                *record = record.clone().with_derived_action(derived);
            }
            if protection_trace.is_some() && !matches!(action, Action::Tokenize | Action::Preserve)
            {
                return Err(Error::UnsupportedActionVariant);
            }
            self.log_entry(target, &detection, field_name, document_kind, action, false)?;

            let replacement = match action {
                Action::Tokenize => {
                    let token = target.tokenize_with_family(
                        &detection.family,
                        &detection.detection.class,
                        &raw,
                        json_literals.spelling(&detection.detection.span, &raw),
                    )?;
                    target.record_evidence(
                        Some(&detection.family),
                        &detection.detection.class,
                        &raw,
                        detection.evidence,
                    );
                    Some(token)
                }
                Action::Redact => Some("[REDACTED]".to_string()),
                Action::FormatPreserve => {
                    let fake = target.format_preserving_fake(
                        &detection.detection.class,
                        &raw,
                        json_literals.spelling(&detection.detection.span, &raw),
                    )?;
                    target.record_evidence(
                        None,
                        &detection.detection.class,
                        &raw,
                        detection.evidence,
                    );
                    Some(fake)
                }
                Action::Generalize => Some(generalize_token(&detection.detection.class)),
                Action::Preserve => None,
                _ => return Err(Error::UnsupportedActionVariant),
            };

            let span = detection.detection.span;
            let selection = selection_ids[&(span.start, span.end, index >= primary_count)];
            if action == Action::Tokenize {
                if let Some(trace) = protection_trace.as_deref_mut() {
                    trace.record(
                        span.clone(),
                        detection.detection.class.clone(),
                        GazeLocalProtectionTraceKind::PrimaryPolicyTokenize,
                        detection.trace_source_ids.clone(),
                        lineages[selection].clone(),
                        trace_outcome(
                            ledger.segment().selections[selection]
                                .members
                                .iter()
                                .filter_map(|&id| ledger.segment().originals[id].outcome),
                        ),
                    )?;
                }
            }
            ledger.set_selection_action(selection, action);
            let owned = matches!(action, Action::Tokenize | Action::FormatPreserve)
                && replacement
                    .as_ref()
                    .is_some_and(|value| target.contains_token(value));
            prepared.push((
                span,
                detection.detection.class,
                replacement,
                action,
                owned,
                selection,
            ));
        }

        if let Some(plan) = &residual_plan {
            plan.check_actual(ledger.segment())?;
        }
        prepared.sort_by_key(|(span, ..)| span.start);
        let mut primary = prepared.into_iter().peekable();
        let mut residuals = residual_plan
            .as_ref()
            .map(|p| p.cells.as_slice())
            .unwrap_or_default()
            .iter()
            .enumerate()
            .peekable();
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0usize;
        while primary.peek().is_some() || residuals.peek().is_some() {
            let is_residual = residuals.peek().is_some_and(|(_, cell)| {
                primary
                    .peek()
                    .is_none_or(|(span, ..)| cell.raw.start < span.start)
            });
            let (span, class, replacement, action, owned, origin, trace_sources) = if is_residual {
                let (id, cell) = residuals.next().expect("peeked residual");
                // The same resolver the planner previewed with: a residual cell
                // of a family class derives its action from the members too.
                // The cell was planned on a previewed action; the runtime
                // verdict must be that action, and it must protect.
                let actual = residual::fragment_action(record_policy.effective(
                    &ledger.segment().original_raw[cell.representative],
                    self.resolve_action(&cell.class, &context).action,
                ));
                if actual != cell.action || !actual.is_protective() {
                    return Err(clean_to_raw_mapping_error(
                        "residual policy preview mismatch",
                    ));
                }
                if protection_trace.is_some() && actual != Action::Tokenize {
                    return Err(Error::UnsupportedActionVariant);
                }
                let replacement = match actual {
                    Action::Tokenize => target.tokenize_with_family(
                        &cell.family,
                        &cell.class,
                        &text[cell.raw.clone()],
                        json_literals.spelling(&cell.raw, &text[cell.raw.clone()]),
                    )?,
                    Action::Redact => crate::redaction_marker(&cell.class),
                    Action::Generalize => generalize_token(&cell.class),
                    _ => return Err(Error::UnsupportedActionVariant),
                };
                let representative = &ledger.segment().originals[cell.representative];
                self.log_residual_entry(
                    target,
                    representative,
                    &cell.class,
                    field_name,
                    document_kind,
                    actual,
                    cell.overrides_preserve,
                )?;
                let sources = cell
                    .parents
                    .iter()
                    .flat_map(|&id| {
                        let parent = &ledger.segment().originals[id];
                        std::iter::once(parent.recognizer_id.clone())
                            .chain(parent.merged_sources.iter().cloned())
                    })
                    .collect::<Vec<_>>();
                (
                    cell.raw.clone(),
                    cell.class.clone(),
                    Some(replacement),
                    actual,
                    actual == Action::Tokenize,
                    Origin::Residual {
                        segment: 0,
                        residual: id,
                    },
                    (actual == Action::Tokenize).then_some(sources),
                )
            } else {
                let (span, class, replacement, action, owned, selection) =
                    primary.next().expect("peeked primary");
                (
                    span,
                    class,
                    replacement,
                    action,
                    owned,
                    Origin::Selection {
                        segment: 0,
                        selection,
                    },
                    None,
                )
            };
            // A `preserve` selection leaves its bytes to the cursor copy below,
            // so a residual cell placed inside it (a protected class claimed
            // those bytes too) can still emit there.
            if replacement.is_none() {
                continue;
            }
            // Checked append avoids copying the whole output for each residual cell.
            if span.start < cursor
                || span.end > text.len()
                || span.is_empty()
                || !text.is_char_boundary(span.start)
                || !text.is_char_boundary(span.end)
            {
                return Err(clean_to_raw_mapping_error(
                    "invalid prepared replacement geometry",
                ));
            }
            out.push_str(&text[cursor..span.start]);
            match replacement {
                Some(replacement) => {
                    let clean_start = out.len();
                    out.push_str(&replacement);
                    // Consumers that turn replacements into entities need to tell
                    // a whole selection from a residual fragment. Derive the public
                    // discriminator from the internal origin at the one shared
                    // insertion point; `Ledger::validate` rejects any disagreement.
                    let emitted = match origin {
                        Origin::Residual { .. } => EmittedTokenSpan::residual_fragment(
                            clean_start..out.len(),
                            span.clone(),
                            class.clone(),
                        ),
                        _ => EmittedTokenSpan::new(
                            clean_start..out.len(),
                            span.clone(),
                            class.clone(),
                        ),
                    };
                    ledger.insert(Occurrence::new(emitted, action, owned, origin.clone()));
                }
                None => out.push_str(&text[span.clone()]),
            }
            if let Some(sources) = trace_sources {
                if let Some(trace) = protection_trace.as_deref_mut() {
                    let Origin::Residual { segment, residual } = origin else {
                        unreachable!()
                    };
                    let cell = &residual_plan
                        .as_ref()
                        .expect("a residual origin has a residual plan")
                        .cells[residual];
                    let lineage =
                        lineage::residual(ledger.segment(), &cell.parents, cell.representative);
                    trace.record(
                        span.clone(),
                        class,
                        GazeLocalProtectionTraceKind::ResidualPolicyTokenize { segment, residual },
                        sources,
                        lineage,
                        trace_outcome(
                            cell.parents
                                .iter()
                                .filter_map(|&id| ledger.segment().originals[id].outcome),
                        ),
                    )?;
                }
            }
            cursor = span.end;
        }
        out.push_str(&text[cursor..]);
        if let Some(plan) = residual_plan {
            ledger.set_residuals(plan.cells, order, plan.admitted);
        }
        ledger.validate()?;
        Ok(CleanText {
            text: out,
            manifest: ledger,
        })
    }

    /// A display name can itself contain a rule-found value. Leave that
    /// winner intact so it seeds both this document's sweep and the session
    /// manifest. The username still covers every byte on either side.
    fn prepare_chat_aliases(
        &self,
        mut pool: crate::resolver::CandidatePool,
        normalized: &crate::normalize::NormalizedText,
        literals: &JsonStringLiterals<'_>,
        field_name: Option<&str>,
        locales: &[crate::LocaleTag],
    ) -> Result<crate::resolver::CandidatePool> {
        let is_alias = |c: &Candidate| {
            c.source == "username.chat_mention"
                && normalized
                    .text
                    .get(c.span.clone())
                    .is_some_and(|s| s.contains('|'))
        };
        if !pool.originals().iter().any(is_alias) {
            return Ok(pool);
        }
        // Anchor resolution may slice the normalized text. As in recovery::plan,
        // reject invalid candidate geometry before asking it for winners.
        if pool
            .originals()
            .iter()
            .any(|c| c.span.is_empty() || normalized.text.get(c.span.clone()).is_none())
        {
            return Err(clean_to_raw_mapping_error(
                "invalid normalized candidate geometry",
            ));
        }
        let baseline = pool
            .order
            .iter()
            .copied()
            .filter(|&id| !is_alias(&pool.originals()[id]))
            .collect::<Vec<_>>();
        let context = build_context(field_name);
        let inner = self
            .registry
            .resolve_pool(&mut pool, &baseline, &normalized.text, locales)
            .into_iter()
            .map(|node| node.candidate)
            .filter(|c| {
                ManifestEvidence::of(c).propagates()
                    && self
                        .resolve_action(&c.class, &context)
                        .action
                        .is_protective()
            })
            .map(|c| c.span)
            .collect::<Vec<_>>();
        let mut prepared = Vec::new();
        for mut candidate in pool.take_originals() {
            if !is_alias(&candidate) {
                prepared.push(candidate);
                continue;
            }
            let raw = crate::normalize::raw_range(candidate.span.clone(), &normalized.spans)
                .ok_or_else(|| clean_to_raw_mapping_error("unmappable chat mention"))?;
            if literals.chat_edges()?.crosses_literal(&raw) {
                continue;
            }
            let first = inner.partition_point(|span| span.start < candidate.span.start);
            for span in &inner[first..] {
                if span.end > candidate.span.end {
                    break;
                }
                // The rule identifies the entire mention, not its remaining
                // fragments. Keep those reversible but never sweep them as
                // standalone usernames in this document or future turns.
                candidate.evidence = crate::EvidenceKind::Learned;
                if candidate.span.start < span.start {
                    let mut prefix = candidate.clone();
                    prefix.span.end = span.start;
                    prepared.push(prefix);
                }
                candidate.span.start = span.end;
            }
            if !candidate.span.is_empty() {
                prepared.push(candidate);
            }
        }
        Ok(crate::resolver::CandidatePool::new(prepared))
    }

    /// Repeat-value sweep. Copies of this document's rule-found
    /// winners and of the session's rule-found values that no winner covers
    /// join the pool as candidates, and the pool is resolved again, so the
    /// resolver's own rungs settle overlaps (a copy that encloses an NER
    /// fragment wins the same-class ladder and covers the union). Runs after
    /// resolve and before the safety net; a document with no uncovered copy
    /// keeps its first plan. Returns each swept copy's link by raw span.
    #[allow(clippy::too_many_arguments)]
    fn sweep_repeat_values(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        whole: &mut recovery::WholePlan,
        normalized: &crate::normalize::NormalizedText,
        text: &str,
        json_literals: &JsonStringLiterals<'_>,
        field_name: Option<&str>,
        locale_chain: &[crate::LocaleTag],
        whole_number: Option<&gaze_types::FieldProvenance>,
        refusals: &mut outcomes::Refusals,
    ) -> Result<BTreeMap<(usize, usize), SweepLink>> {
        let _perf = gaze_types::perf_span!("sweep_ns");
        let winners = whole.primary.iter().chain(&whole.recovered);
        let own_values = winners
            .clone()
            .filter(|winner| ManifestEvidence::of(winner).propagates())
            .map(|winner| SweepSource {
                family: winner.token_family.clone(),
                class: winner.class.clone(),
                raw: text[winner.span.clone()].to_string(),
            });
        let mut hits = Vec::new();
        if let Some(matcher) = SweepMatcher::build(own_values)? {
            hits.extend(matcher.find(&normalized.text));
        }
        if let Some(matcher) = target.sweep_matcher()? {
            hits.extend(matcher.find(&normalized.text));
        }
        let covered = crate::sweep::Coverage::new(winners.map(|winner| winner.span.clone()));
        let mut uncovered = Vec::new();
        for hit in hits {
            let raw = crate::normalize::raw_range(hit.span.clone(), &normalized.spans)
                .ok_or_else(|| clean_to_raw_mapping_error("unmappable sweep geometry"))?;
            if !covered.contains(&raw) {
                uncovered.push(hit);
            }
        }
        // Only a class the policy protects propagates: a swept copy of a
        // preserved value would only compete with real detections. Asked
        // once per class, and only when an uncovered copy exists.
        let context = build_context(field_name);
        let mut protective = BTreeMap::new();
        uncovered.retain(|hit| {
            *protective.entry(hit.class.clone()).or_insert_with(|| {
                self.resolve_action(&hit.class, &context)
                    .action
                    .is_protective()
            })
        });
        let uncovered = self.guard_field_bound_repeats(
            uncovered,
            normalized,
            text,
            json_literals,
            whole_number,
            refusals,
        )?;
        let mut links = BTreeMap::new();
        let mut added = Vec::new();
        for hit in crate::sweep::select(uncovered) {
            let raw = crate::normalize::raw_range(hit.span.clone(), &normalized.spans)
                .ok_or_else(|| clean_to_raw_mapping_error("unmappable sweep geometry"))?;
            links.insert((raw.start, raw.end), hit.link);
            added.push(hit.candidate());
        }
        gaze_types::perf_count!("sweep_candidates", added.len());
        if added.is_empty() {
            return Ok(links);
        }
        let mut originals = std::mem::take(&mut whole.evidence.originals);
        originals.extend(added);
        let _perf = gaze_types::perf_span!("resolve2_ns");
        *whole = recovery::plan(
            crate::resolver::CandidatePool::new(originals),
            &self.registry,
            normalized,
            text,
            locale_chain,
        )?;
        Ok(links)
    }

    /// A residual row names the representative claimant, the cell's own
    /// action, and `decided_by: ProtectionOverride` when the cell replaced
    /// bytes inside a `preserve` selection.
    #[allow(clippy::too_many_arguments)]
    fn log_residual_entry(
        &self,
        target: &ProtectionTarget<'_, '_>,
        representative: &Candidate,
        class: &PiiClass,
        field_name: Option<&str>,
        document_kind: DocumentKind,
        action: Action,
        overrides_preserve: bool,
    ) -> Result<()> {
        let mut entry = RedactionEntry::new(
            representative.source.clone(),
            class.clone(),
            action,
            field_name.map(str::to_owned),
            document_kind,
            false,
            if overrides_preserve {
                ConflictTier::ProtectionOverride
            } else {
                ConflictTier::None
            },
            crate::redaction_log::current_epoch_ms(),
            Some(target.audit_session_id().to_owned()),
        )
        .with_recognizer_metadata(
            Some(representative.recognizer_id.clone()),
            representative.recognizer_version_id.clone(),
        );
        entry.provenance_stage = Some("primary_pipeline.residual".into());
        for logger in &self.redaction_loggers {
            {
                let _perf = gaze_types::perf_span!("audit_ns");
                logger.log(&entry)?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_safety_nets(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean_text: &str,
        manifest: &Manifest,
        document_kind: DocumentKind,
        locale_chain: &[crate::LocaleTag],
        field_path: Option<&str>,
        decision: SafetyNetDecision,
    ) -> Result<LeakReport> {
        self.run_safety_nets_in_context(
            target,
            clean_text,
            manifest,
            document_kind,
            locale_chain,
            field_path,
            decision,
            &DictionaryBundle::default(),
            SafetyNetExecution::Legacy,
        )
        .map(|scan| scan.report)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_safety_nets_in_context(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean_text: &str,
        manifest: &Manifest,
        document_kind: DocumentKind,
        locale_chain: &[crate::LocaleTag],
        field_path: Option<&str>,
        decision: SafetyNetDecision,
        dictionaries: &DictionaryBundle,
        execution: SafetyNetExecution,
    ) -> Result<SafetyNetResult> {
        let mandatory = execution != SafetyNetExecution::Legacy;
        if self.safety_nets_len() == 0 {
            return Ok(SafetyNetResult::default());
        }
        if !mandatory
            && self.should_skip_safety_nets(clean_text, manifest, locale_chain, decision)?
        {
            // Observer shortcuts must not hide missing locale coverage from callers.
            let active = gaze_types::LocaleChain::from(locale_chain);
            let telemetry = self
                .safety_nets
                .iter()
                .filter(|net| !active.intersects(net.supported_locales()))
                .map(|net| LeakReportTelemetry::LocaleSkipped {
                    safety_net_id: net.id().to_string(),
                    document_kind,
                    field_path: field_path.map(str::to_string),
                })
                .collect();
            return Ok(SafetyNetResult {
                nets_run: 0,
                report: LeakReport::from_parts(Vec::new(), telemetry),
            });
        }

        let scan =
            SafetyNetScanText::new(clean_text, manifest, |token| target.contains_token(token))?;
        let mut nets_run = 0;
        let mut suspects = Vec::<LeakSuspect>::new();
        let mut telemetry = Vec::new();
        let active = gaze_types::LocaleChain::from(locale_chain);
        for net in &self.safety_nets {
            if !active.intersects(net.supported_locales()) {
                if execution == SafetyNetExecution::Strict {
                    return Err(ProtectionError::UnsupportedCoverage.into());
                }
                telemetry.push(LeakReportTelemetry::LocaleSkipped {
                    safety_net_id: net.id().to_string(),
                    document_kind,
                    field_path: field_path.map(str::to_string),
                });
                continue;
            }

            let context = SafetyNetContext::new(
                manifest,
                locale_chain,
                document_kind,
                Some(target.audit_session_id()),
                field_path,
            )
            .with_dictionaries(dictionaries);
            let (mut reported, mut net_telemetry) = {
                let _perf = gaze_types::perf_span!("safety_model_ns");
                net.check_with_neutral_and_telemetry(scan.text(), scan.neutral_text(), context)?
            };
            nets_run += 1;
            for event in &mut net_telemetry {
                if let LeakReportTelemetry::ModelSpanRefused {
                    span,
                    field_path: event_path,
                    ..
                } = event
                {
                    *span = scan.to_clean_range(span.clone());
                    if event_path.is_none() {
                        *event_path = field_path.map(str::to_string);
                    }
                }
            }
            telemetry.extend(net_telemetry);
            for suspect in &mut reported {
                suspect.span = scan.to_clean_range(suspect.span.clone());
                if let LeakKind::PartialBleed { uncovered } = &mut suspect.kind {
                    *uncovered = scan.to_clean_range(uncovered.clone());
                }
            }
            if let Some(path) = field_path {
                for suspect in &mut reported {
                    if suspect.field_path.is_none() {
                        suspect.field_path = Some(path.to_string());
                    }
                }
            }
            suspects.extend(reported);
        }
        #[cfg(feature = "bundled-recognizers")]
        if let Some(registry) = &self.safety_net_registry {
            if !registry.is_empty() {
                let selected = resolve_safety_net_models(registry, locale_chain, mandatory)?;
                if !mandatory && selected.len() > 1 {
                    let selected_backend = selected[0].0.name();
                    let dropped = selected
                        .iter()
                        .skip(1)
                        .map(|(backend, _)| backend.name().to_string())
                        .collect::<Vec<_>>();
                    tracing::debug!(
                        selected_backend,
                        backend_silently_dropped = ?dropped,
                        "locale-aware safety-net registry resolved multiple backends; using first"
                    );
                    self.log_backend_silently_dropped(
                        target,
                        document_kind,
                        field_path,
                        selected_backend,
                        dropped,
                    )?;
                }
                for (model, locale) in
                    selected
                        .iter()
                        .take(if mandatory { selected.len() } else { 1 })
                {
                    let model_perf = gaze_types::perf_span!("safety_model_ns");
                    let spans = model
                        .infer(
                            ModelInput {
                                text: scan.text().to_string(),
                                locale: locale.clone(),
                            },
                            ModelHints {
                                stage: ModelStage::Pass3SafetyNet,
                                max_spans: None,
                            },
                        )
                        .map_err(|error| {
                            if mandatory
                                && matches!(
                                    error,
                                    ModelError::NoLocaleModelCoverage { .. }
                                        | ModelError::LocaleNotSupported(_)
                                )
                            {
                                Error::Protection(ProtectionError::UnsupportedCoverage)
                            } else {
                                Error::SafetyNet(model_error_to_safety_net_error(error))
                            }
                        })?;
                    drop(model_perf);
                    nets_run += 1;
                    for span in spans {
                        if span.byte_range.start >= span.byte_range.end
                            || clean_text.get(span.byte_range.clone()).is_none()
                        {
                            if mandatory {
                                return Err(ProtectionError::Residual.into());
                            }
                            // Manifest correlation discards empty/reversed spans and can hide
                            // invalid token-contained spans. They cannot prove admission safe.
                            if matches!(
                                decision,
                                SafetyNetDecision::Resolve {
                                    on_residual: SafetyNetFallback::Redact
                                        | SafetyNetFallback::Refuse
                                }
                            ) {
                                return Err(Error::SafetyNetFallback(
                                    FallbackReason::ResidualSuspect,
                                ));
                            }
                        }
                        let mut span = span;
                        span.byte_range = scan.to_clean_range(span.byte_range);
                        if let Some(suspect) =
                            model_span_to_suspect(span, model.name(), manifest, field_path)
                        {
                            suspects.push(suspect);
                        }
                    }
                }
            }
        }

        // The nets saw a scan view of real placeholders. Their findings may include the
        // placeholder itself, but only bytes outside an owned placeholder can be acted on.
        suspects =
            clip_suspects_to_placeholders(suspects, clean_text, manifest, |token, raw_len| {
                target
                    .restore(token)
                    .is_some_and(|raw| raw_len.is_none_or(|expected| raw.len() == expected))
            });

        // Observe acts on nothing, so only acting decisions say why a suspect will not be acted on.
        if !matches!(decision, SafetyNetDecision::Observe { .. }) {
            telemetry.extend(
                suspects
                    .iter()
                    .filter(|suspect| suspect_is_unactionable_subword(clean_text, suspect))
                    .map(|suspect| LeakReportTelemetry::UnactionableSubword {
                        safety_net_id: suspect.safety_net_id.clone(),
                        class: suspect.class.clone(),
                        span: suspect_action_span(suspect),
                        document_kind,
                        field_path: suspect.field_path.clone(),
                    }),
            );
        }
        Ok(SafetyNetResult {
            nets_run,
            report: LeakReport::from_parts(suspects, telemetry),
        })
    }

    fn should_skip_safety_nets(
        &self,
        clean_text: &str,
        manifest: &Manifest,
        locale_chain: &[crate::LocaleTag],
        decision: SafetyNetDecision,
    ) -> Result<bool> {
        // Skip-gating is an observer-only optimization: an enforcing decision must always see
        // the report it acts on.
        if !matches!(decision, SafetyNetDecision::Observe { .. }) {
            return Ok(false);
        }
        if self.optimization_config.capitals_heuristic_gate {
            validate_capitals_gate_locales(locale_chain)?;
            if is_numeric_heavy(clean_text) || !has_non_sentence_start_capital(clean_text) {
                return Ok(true);
            }
        }
        if self.optimization_config.skip_class_gating
            && !manifest.spans.is_empty()
            && !has_residual_gold_shape(clean_text)
        {
            return Ok(true);
        }
        Ok(false)
    }

    fn safety_nets_len(&self) -> usize {
        let single = self.safety_nets.len();
        #[cfg(feature = "bundled-recognizers")]
        {
            single
                + self
                    .safety_net_registry
                    .as_ref()
                    .map_or(0, |registry| usize::from(!registry.is_empty()))
        }
        #[cfg(not(feature = "bundled-recognizers"))]
        {
            single
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_safety_net_policy(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean: &mut CleanText,
        report: &mut LeakReport,
        document_kind: DocumentKind,
        locale_chain: &[crate::LocaleTag],
        field_path: Option<&str>,
        decision: SafetyNetDecision,
        mut protection_trace: Option<&mut ProtectionTraceCollector<'_>>,
    ) -> Result<()> {
        match decision {
            SafetyNetDecision::Observe { .. } => Ok(()),
            // The scan boundary has removed owned-placeholder bytes from every finding, so
            // Redact may only act on exposed bytes. The redactor can still widen against an
            // emitted token if a later caller supplies an unfiltered report directly.
            SafetyNetDecision::Redact => {
                let actionable = without_unactionable_subwords(&clean.text, report);
                self.redact_safety_net_suspects(
                    target,
                    clean,
                    &redaction_suspects(&actionable),
                    document_kind,
                    field_path,
                    None,
                    true,
                    protection_trace,
                )
            }
            SafetyNetDecision::Resolve { on_residual } => {
                // The fallback acts on the report that produced the reason. When the resolve
                // pass refuses up front, that is the original report against the unmutated text.
                // When it converged and the re-run still flags something, the residual lives in
                // the re-run report at post-resolve coordinates; acting on the original report
                // there would redact stale spans (deleting the tokens just minted) and leave the
                // residual bytes in place.
                let (reason, residual_report) = match self.resolve_safety_net_suspects(
                    target,
                    clean,
                    report,
                    document_kind,
                    field_path,
                    protection_trace.as_deref_mut(),
                )? {
                    Some(reason) => (Some(reason), None),
                    None => {
                        let mut follow_up = self.run_safety_nets(
                            target,
                            &clean.text,
                            clean.manifest.projection(),
                            document_kind,
                            locale_chain,
                            field_path,
                            decision,
                        )?;
                        merge_safety_net_telemetry(report, &follow_up);
                        let mut reason = self.post_resolution_fallback_reason(
                            target,
                            clean,
                            &follow_up,
                            document_kind,
                            field_path,
                        )?;
                        // Only a successful first resolve (including a no-op) reaches here.
                        // Freeze a complete second batch before effects, then replace the residual
                        // source with a fresh report. Historical observations never drive deletion.
                        if reason.is_some()
                            && matches!(
                                on_residual,
                                SafetyNetFallback::Redact | SafetyNetFallback::Refuse
                            )
                        {
                            // Judged here, in the text the re-run reported on. The planner is
                            // shared with the terminal round, whose targets were judged at scan
                            // time and may since sit next to a seam its own deletion made.
                            let plannable = without_unactionable_subwords(&clean.text, &follow_up);
                            if let FollowupResolution::Ready(plan) = plan_followup_resolutions(
                                target,
                                clean,
                                &plannable,
                                protection_trace.as_deref().map(|trace| trace.raw_text),
                            )? {
                                let acted_on = plan.parents.iter().map(|s| (*s).clone()).collect();
                                self.apply_followup_resolutions(
                                    target,
                                    clean,
                                    plan,
                                    document_kind,
                                    field_path,
                                    Batch::Second,
                                    None,
                                    protection_trace.as_deref_mut(),
                                )?;
                                report.extend(LeakReport::from_parts(acted_on, Vec::new()));
                                follow_up = self.run_safety_nets(
                                    target,
                                    &clean.text,
                                    clean.manifest.projection(),
                                    document_kind,
                                    locale_chain,
                                    field_path,
                                    decision,
                                )?;
                                merge_safety_net_telemetry(report, &follow_up);
                                reason = self.post_resolution_fallback_reason(
                                    target,
                                    clean,
                                    &follow_up,
                                    document_kind,
                                    field_path,
                                )?;
                            }
                        }
                        // `Strict` and `Refuse` promise to reject a document that still has a
                        // residual suspect. A sub-word is never cut, but it is still a residual:
                        // refuse rather than ship it raw under a fail-closed fallback.
                        if reason.is_none()
                            && matches!(
                                on_residual,
                                SafetyNetFallback::Strict | SafetyNetFallback::Refuse
                            )
                        {
                            reason = follow_up
                                .suspects
                                .iter()
                                .find(|suspect| {
                                    !suspect_is_already_protected(target, clean, suspect)
                                        && suspect_is_unactionable_subword(&clean.text, suspect)
                                })
                                .map(fallback_reason_for);
                        }
                        (reason, Some(follow_up))
                    }
                };
                if let Some(reason) = reason {
                    let (acted_on, terminal_provenance, fallback) = {
                        // Neither producer of `reason` audits its protected suspects: both return
                        // the moment they find an actionable one. Classify once here, so the
                        // protected ones get their `Preserve` row and the fallback is handed only
                        // the suspects it may act on.
                        let source = residual_report.as_ref().unwrap_or(&*report);
                        let actionable = self.classify_fallback_suspects(
                            target,
                            clean,
                            source,
                            document_kind,
                            field_path,
                        )?;
                        let acted_on = actionable
                            .iter()
                            .map(|suspect| (*suspect).clone())
                            .collect::<Vec<_>>();
                        // A sub-word the re-run still reports is never tokenized or cut, so
                        // `Refuse` cannot ship the document even when the rest tokenizes.
                        let refused_subword = matches!(on_residual, SafetyNetFallback::Refuse)
                            && residual_report.as_ref().is_some_and(|residual| {
                                residual.suspects.iter().any(|suspect| {
                                    !suspect_is_already_protected(target, clean, suspect)
                                        && suspect_is_unactionable_subword(&clean.text, suspect)
                                })
                            });
                        // A residual set the planner can resolve completely is tokenized rather
                        // than deleted: the bytes are protected either way, and only the token
                        // keeps the document restorable. A cascade of plannable suspects (each
                        // re-scan flagging the value next to the last token) outran the one
                        // follow-up round and ended here deleting a value that was never at
                        // risk. Anything the planner refuses is deleted as before.
                        // Only a residual the post-resolution re-run found: a first-pass refusal
                        // is the resolver declining those suspects, and the fallback does not
                        // overrule it.
                        let tokenized = matches!(
                            on_residual,
                            SafetyNetFallback::Redact | SafetyNetFallback::Refuse
                        ) && residual_report.is_some()
                            && !refused_subword
                            && !actionable.is_empty()
                            && self.tokenize_fallback_residuals(
                                target,
                                clean,
                                &acted_on,
                                document_kind,
                                field_path,
                                reason,
                                protection_trace.as_deref_mut(),
                            )?;
                        // Freeze pipeline-produced replacements, and what the fallback's audit
                        // rows are about to claim, before deletion shifts clean spans and the
                        // affine mapper stops being exact. A tokenizing fallback promised to
                        // delete nothing.
                        // `Refuse` only ships output it tokenized; otherwise it rejects below.
                        let terminal_provenance =
                            if matches!(on_residual, SafetyNetFallback::Redact)
                                || (tokenized && matches!(on_residual, SafetyNetFallback::Refuse))
                            {
                                let promised: &[&LeakSuspect] =
                                    if tokenized { &[] } else { &actionable };
                                Some((
                                    TerminalManifestProvenance::capture(target, clean)?,
                                    FallbackPromise::capture(clean, promised)?,
                                ))
                            } else {
                                None
                            };
                        let fallback = if tokenized {
                            Ok(())
                        } else {
                            self.apply_safety_net_fallback(
                                target,
                                clean,
                                &actionable,
                                document_kind,
                                field_path,
                                on_residual,
                                reason,
                                protection_trace.as_deref_mut(),
                            )
                        };
                        (acted_on, terminal_provenance, fallback)
                    };
                    // A residual found by the post-resolution re-run is absent from the primary
                    // report the caller receives. Surfacing it matters beyond tidiness: a boundary
                    // that decides on the report — the CLI's tolerant-mode warning, an adopter's
                    // "did anything leak?" check — would otherwise be told nothing was found while
                    // a residual shipped under `tolerant` or was one-way redacted under `redact`.
                    // Only the re-run's suspects are merged; first-pass ones are already there.
                    if residual_report.is_some() {
                        report.extend(LeakReport::from_parts(acted_on, Vec::new()));
                    }
                    // Propagated only now, so a `Strict` refusal still leaves the report naming
                    // what it refused: a boundary reports the refused classes from it.
                    fallback?;
                    if let Some((provenance, promise)) = terminal_provenance {
                        self.admit_terminal_output(
                            target,
                            clean,
                            report,
                            document_kind,
                            locale_chain,
                            field_path,
                            decision,
                            on_residual,
                            provenance,
                            promise,
                            protection_trace,
                        )?;
                    }
                }
                Ok(())
            }
        }
    }

    /// The `Redact` fallback's reversible branch: tokenize `residuals` when the follow-up planner
    /// can resolve every one of them, and report whether it did. Nothing is touched when the plan
    /// is incomplete; the caller then deletes as the fallback always has. The rows carry the
    /// fallback reason, like the terminal round's.
    #[allow(clippy::too_many_arguments)]
    fn tokenize_fallback_residuals(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean: &mut CleanText,
        residuals: &[LeakSuspect],
        document_kind: DocumentKind,
        field_path: Option<&str>,
        reason: FallbackReason,
        protection_trace: Option<&mut ProtectionTraceCollector<'_>>,
    ) -> Result<bool> {
        let round = LeakReport::from_parts(residuals.to_vec(), Vec::new());
        let original = protection_trace.as_deref().map(|trace| trace.raw_text);
        let FollowupResolution::Ready(plan) =
            plan_followup_resolutions(target, clean, &round, original)?
        else {
            return Ok(false);
        };
        // Every residual must be one of the plan's parents: a partial plan would leave the rest
        // for no one, since the deletion branch is skipped once this returns true.
        if plan.parents.len() + plan.protected.len() < residuals.len() {
            return Ok(false);
        }
        self.apply_followup_resolutions(
            target,
            clean,
            plan,
            document_kind,
            field_path,
            Batch::Fallback,
            Some(reason),
            protection_trace,
        )?;
        Ok(true)
    }

    /// Decide a document the `Redact` fallback has just deleted from.
    ///
    /// The deletion changes the whole input string, so the terminal scan is the first pass to see
    /// this text, and it routinely reports a sub-word span the three earlier passes read and
    /// accepted. Denying on all of them held fallback documents to a standard no completing
    /// document has to meet, over findings no stage was permitted to act on.
    ///
    /// So the terminal report gets one reversible round (tokenize, never delete) and one bounded
    /// deletion of a shape the fallback itself manufactured, and then what is left is admitted
    /// with an honest report — unless it names a concrete fallback failure, which still denies.
    ///
    /// Both bounds are spent in straight-line code: there is no loop to bound, and the counters
    /// are the `Option` and the emptied `Vec`, not a convention.
    #[allow(clippy::too_many_arguments)]
    fn admit_terminal_output(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean: &mut CleanText,
        report: &mut LeakReport,
        document_kind: DocumentKind,
        locale_chain: &[crate::LocaleTag],
        field_path: Option<&str>,
        decision: SafetyNetDecision,
        on_residual: SafetyNetFallback,
        provenance: TerminalManifestProvenance,
        mut promise: FallbackPromise,
        mut protection_trace: Option<&mut ProtectionTraceCollector<'_>>,
    ) -> Result<()> {
        let scanned = self.run_safety_nets(
            target,
            &clean.text,
            clean.manifest.projection(),
            document_kind,
            locale_chain,
            field_path,
            decision,
        )?;
        merge_safety_net_telemetry(report, &scanned);
        if !scanned.suspects.is_empty() {
            validate_terminal_manifest(target, clean, &provenance)?;
        }
        if unprotected_suspect_reason(target, clean, &scanned).is_none() {
            return Ok(());
        }

        // Every judgement below is made against the ACTUAL current text. `CleanLayout::of` also
        // reconciles the manifest against the deletion ledger, so a document whose own record of
        // itself is wrong fails closed before anything acts on it.
        // `Refuse` keeps the reversible round but nothing else: a finding this pass may not
        // tokenize, a seam deletion, or a settled finding rejects the document instead of
        // shipping in the report.
        let refuse = matches!(on_residual, SafetyNetFallback::Refuse);
        let layout = CleanLayout::of(clean)?;
        let survivors = promise.survivors(clean, &layout);
        let mut manufactured = None;
        let mut resolvable = Vec::new();
        for suspect in &scanned.suspects {
            if suspect_is_already_protected(target, clean, suspect) {
                continue;
            }
            let admission = layout.classify(clean, suspect, &survivors);
            admission.observe("terminal_scan");
            match admission {
                TerminalAdmission::FallbackIncomplete { .. }
                | TerminalAdmission::Unjudgeable { .. } => {
                    return Err(Error::SafetyNetFallback(fallback_reason_for(suspect)));
                }
                // A sub-word is neither tokenized nor deleted, seam or not; it ships in the
                // report. Bytes the fallback promised to remove still deny above.
                TerminalAdmission::SeamManufactured { .. } | TerminalAdmission::Admit
                    if suspect_is_unactionable_subword(&clean.text, suspect) =>
                {
                    if refuse {
                        return Err(Error::SafetyNetFallback(fallback_reason_for(suspect)));
                    }
                }
                // Bound: one deletion. A second manufactured shape in one report means the
                // deletion is producing them at least as fast as it removes them, and unbounded
                // byte deletion is worse than a denial.
                TerminalAdmission::SeamManufactured { .. } => {
                    if refuse || manufactured.replace(suspect.clone()).is_some() {
                        return Err(Error::SafetyNetFallback(fallback_reason_for(suspect)));
                    }
                }
                TerminalAdmission::Admit => resolvable.push(suspect.clone()),
            }
        }

        let seam_deletion_spent = manufactured.is_some();
        if let Some(suspect) = manufactured {
            // The deletion moves every clean offset after it, so the reversible round's targets
            // are frozen in raw coordinates first — the only ones a mutation cannot move — and
            // rebased afterwards.
            let frozen = resolvable
                .iter()
                .map(|suspect| layout.map_span(&suspect.span))
                .collect::<Result<Vec<_>>>()?;
            let reason = fallback_reason_for(&suspect);
            let claimed = layout.map_span(&expand_span_to_overlapping_manifest_entries(
                clean,
                round_span_outward_to_char_boundaries(&clean.text, suspect_action_span(&suspect))?,
            ))?;
            self.log_safety_net_entry(
                target,
                &suspect,
                document_kind,
                field_path,
                Action::Redact,
                true,
                ConflictTier::Fallback,
                Some(reason),
            )?;
            self.redact_safety_net_suspects(
                target,
                clean,
                &[&suspect],
                document_kind,
                field_path,
                Some(reason),
                false,
                protection_trace.as_deref_mut(),
            )?;
            report.extend(LeakReport::from_parts(vec![suspect], Vec::new()));
            promise.claim(claimed);
            // Byte check, not another model pass: whether the recorded bytes are still in the
            // output is a fact about the output, and asking the model again would only produce
            // another opinion to adjudicate.
            let layout = CleanLayout::of(clean)?;
            if !promise.survivors(clean, &layout).is_empty() {
                return Err(Error::SafetyNetFallback(reason));
            }
            for (suspect, raw) in resolvable.iter_mut().zip(frozen) {
                suspect.span = layout
                    .plain_clean_span_of_raw(&raw)
                    .ok_or(Error::SafetyNetFallback(reason))?;
            }
        }

        // Round one of one: tokenize, never delete. The `Redact` fallback is not re-entered here
        // — a terminal deletion is only ever of a shape the fallback itself manufactured.
        let round = LeakReport::from_parts(resolvable, Vec::new());
        if !round.suspects.is_empty() {
            let deny = unprotected_suspect_reason(target, clean, &round)
                .unwrap_or(FallbackReason::ResidualSuspect);
            let original = protection_trace.as_deref().map(|trace| trace.raw_text);
            let FollowupResolution::Ready(plan) =
                plan_followup_resolutions(target, clean, &round, original)?
            else {
                return Err(Error::SafetyNetFallback(deny));
            };
            let resolved = plan
                .parents
                .iter()
                .map(|suspect| (*suspect).clone())
                .collect::<Vec<_>>();
            self.apply_followup_resolutions(
                target,
                clean,
                plan,
                document_kind,
                field_path,
                Batch::Terminal,
                Some(deny),
                protection_trace,
            )?;
            report.extend(LeakReport::from_parts(resolved, Vec::new()));
        }

        // One more pass over what the rounds produced, with both bounds spent: a suspect that
        // still names a fallback failure denies, and anything else is a finding nothing is
        // permitted to act on, so it ships in the report the caller receives.
        let settled = self.run_safety_nets(
            target,
            &clean.text,
            clean.manifest.projection(),
            document_kind,
            locale_chain,
            field_path,
            decision,
        )?;
        merge_safety_net_telemetry(report, &settled);
        let layout = CleanLayout::of(clean)?;
        let survivors = promise.survivors(clean, &layout);
        for suspect in &settled.suspects {
            if suspect_is_already_protected(target, clean, suspect) {
                continue;
            }
            let admission = layout.classify(clean, suspect, &survivors);
            admission.observe("terminal_settled");
            // A seam inside a sub-word is admitted only while the one seam deletion is unspent:
            // after it, a new seam shape is the deletion outpacing itself, which still denies.
            let admitted = match admission {
                TerminalAdmission::Admit => true,
                TerminalAdmission::SeamManufactured { .. } => {
                    !seam_deletion_spent && suspect_is_unactionable_subword(&clean.text, suspect)
                }
                _ => false,
            };
            if refuse || !admitted {
                return Err(Error::SafetyNetFallback(fallback_reason_for(suspect)));
            }
        }
        report.extend(LeakReport::from_parts(settled.suspects, Vec::new()));
        Ok(())
    }

    fn resolve_safety_net_suspects(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean: &mut CleanText,
        report: &LeakReport,
        document_kind: DocumentKind,
        field_path: Option<&str>,
        mut protection_trace: Option<&mut ProtectionTraceCollector<'_>>,
    ) -> Result<Option<FallbackReason>> {
        if report.suspects.is_empty() {
            return Ok(None);
        }
        // Precondition for every manifest-derived decision below. Unreachable from the public
        // surface (the primary pass is gap-preserving by construction) but driven directly by
        // `resolve_safety_net_suspects_refuses_a_proven_inconsistent_manifest`.
        validate_clean_manifest(clean)?;
        // The multi-gap planner plans every suspect it is given, so it only sees the ones a
        // stage may act on.
        let plannable = without_unactionable_subwords(&clean.text, report);

        // Phase 1: classify. A suspect that lies wholly inside a live token is already
        // protected — acting on it would re-tokenize a token and destroy restore.
        let mut protected = Vec::new();
        let mut actionable = Vec::new();
        for suspect in &report.suspects {
            // A sub-word suspect is left alone like a protected one: its bytes stay, it gets the
            // same `Preserve` row, and the report's telemetry says why.
            if suspect_is_already_protected(target, clean, suspect)
                || suspect_is_unactionable_subword(&clean.text, suspect)
            {
                protected.push(suspect);
            } else if matches!(suspect.kind, LeakKind::ClassMismatch { .. }) {
                return Ok(Some(FallbackReason::OverlapConflict));
            } else {
                actionable.push(suspect);
            }
        }
        sort_safety_net_suspects(&mut protected);
        sort_safety_net_suspects(&mut actionable);

        // Phase 2: plan every resolution against the UNMUTATED clean text, so each plan's
        // coordinates are established before any of them is applied.
        let mut plans = Vec::with_capacity(actionable.len());
        for suspect in actionable {
            let span = suspect_action_span(suspect);
            if !is_char_boundary_range(&clean.text, &span) {
                return Ok(Some(FallbackReason::ResidualSuspect));
            }
            if !suspect_action_span_matches_manifest(clean, suspect) {
                // Only expand the truthful multi-gap case. A refused complete batch retains
                // this exact legacy report/reason, before any token or protected audit row.
                if let Some(complete) = plan_multiple_gap_resolutions(
                    target,
                    clean,
                    &plannable,
                    protection_trace.as_deref().map(|trace| trace.raw_text),
                )? {
                    plans = complete;
                    break;
                }
                return Ok(Some(FallbackReason::OverlapConflict));
            }
            // Establish the ORIGINAL-request interval before tokenization mutates the
            // session or any clean-text / manifest state.
            let raw_span = map_clean_span_to_raw(clean, &span)?;
            if !resolution_gap_is_contiguous(&span, &raw_span) {
                return Err(clean_to_raw_mapping_error(
                    "resolution gap crosses removed bytes",
                ));
            }
            let raw = clean.text[span.clone()].to_string();
            plans.push(PlannedSafetyNetResolution {
                suspect,
                clean_span: span,
                raw_span,
                raw,
            });
        }
        // `plans` is sorted by clean-span start, so pairwise adjacency is sufficient.
        if plans
            .windows(2)
            .any(|pair| ranges_overlap(&pair[0].clean_span, &pair[1].clean_span))
        {
            return Ok(Some(FallbackReason::OverlapConflict));
        }

        for suspect in protected {
            self.log_safety_net_entry(
                target,
                suspect,
                document_kind,
                field_path,
                Action::Preserve,
                true,
                ConflictTier::Resolve,
                None,
            )?;
        }
        if plans.is_empty() {
            return Ok(None);
        }

        // Baseline for the restore-integrity check. `None` means the clean text was already
        // un-restorable before this pass (e.g. the source document quotes a foreign token);
        // exact-restore preservation is undefined there, so it is not this pass's invariant.
        let restore_baseline = target.restore_strict_text(&clean.text).ok();

        let origins = resolution_origins(clean, &plans, Batch::First);
        // Phase 3: apply right-to-left, so an applied plan never shifts an unapplied one.
        for (plan, origin) in plans.into_iter().zip(origins).rev() {
            self.apply_safety_net_resolution(
                target,
                clean,
                plan,
                origin,
                document_kind,
                field_path,
                None,
                protection_trace.as_deref_mut(),
            )?;
        }
        // UNREACHABLE DEFENSE IN DEPTH — the phase-2 checks above already prove these
        // postconditions. Keep main's #403 verification after trace-aware application.
        validate_clean_manifest(clean)?;
        if let Some(baseline) = restore_baseline {
            let restored = target
                .restore_strict_text(&clean.text)
                .map_err(|_| manifest_integrity_error("resolution left unrestorable clean text"))?;
            assert_resolution_preserved_restore(&baseline, &restored)?;
        }
        Ok(None)
    }

    /// Both reversible batches use identical publication, audit and trace ordering.
    #[allow(clippy::too_many_arguments)]
    fn apply_safety_net_resolution(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean: &mut CleanText,
        plan: PlannedSafetyNetResolution<'_>,
        origin: Origin,
        document_kind: DocumentKind,
        field_path: Option<&str>,
        // Set only for the terminal round, which resolves *because* the fallback fired. The row
        // stays `decided_by: Resolve` with `action: Tokenize` — what happened to the bytes is
        // unchanged — and the reason is what tells an auditor which round minted this token.
        fallback_reason: Option<FallbackReason>,
        protection_trace: Option<&mut ProtectionTraceCollector<'_>>,
    ) -> Result<()> {
        let suspect = plan.suspect;
        // The clean text keeps the document's JSON shape: tokens hold no quote or backslash.
        let spelling = JsonStringLiterals::scan(&clean.text).spelling(&plan.clean_span, &plan.raw);
        let replacement =
            target.tokenize_with_family("safety_net", &suspect.class, &plan.raw, spelling)?;
        self.log_safety_net_entry(
            target,
            suspect,
            document_kind,
            field_path,
            Action::Tokenize,
            false,
            ConflictTier::Resolve,
            fallback_reason,
        )?;
        replace_clean_span_checked(
            clean,
            plan.clean_span.clone(),
            &replacement,
            Some(Occurrence::new(
                EmittedTokenSpan::new(
                    plan.clean_span.start..plan.clean_span.start + replacement.len(),
                    plan.raw_span.clone(),
                    suspect.class.clone(),
                ),
                Action::Tokenize,
                true,
                origin,
            )),
        )?;
        if let Some(trace) = protection_trace {
            let ids = vec![suspect.safety_net_id.clone()];
            let lineage =
                lineage::safety_net(&[(suspect.safety_net_id.clone(), plan.raw_span.clone())]);
            trace.record(
                plan.raw_span,
                suspect.class.clone(),
                GazeLocalProtectionTraceKind::SafetyNetResolveTokenize,
                ids,
                lineage,
                gaze_types::ProtectionOutcome::Protected,
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_followup_resolutions(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean: &mut CleanText,
        plan: CompleteFollowupPlan<'_>,
        document_kind: DocumentKind,
        field_path: Option<&str>,
        batch: Batch,
        fallback_reason: Option<FallbackReason>,
        mut protection_trace: Option<&mut ProtectionTraceCollector<'_>>,
    ) -> Result<()> {
        // Captured before audits as well as mappings; neither target rolls back audit attempts.
        let restore_baseline = target.restore_strict_text(&clean.text).ok();
        for suspect in plan.protected {
            self.log_safety_net_entry(
                target,
                suspect,
                document_kind,
                field_path,
                Action::Preserve,
                true,
                ConflictTier::Resolve,
                None,
            )?;
        }
        let origins = resolution_origins(clean, &plan.gaps, batch);
        for (gap, origin) in plan.gaps.into_iter().zip(origins).rev() {
            self.apply_safety_net_resolution(
                target,
                clean,
                gap,
                origin,
                document_kind,
                field_path,
                fallback_reason,
                protection_trace.as_deref_mut(),
            )?;
        }
        validate_clean_manifest(clean)?;
        if let Some(baseline) = restore_baseline {
            let restored = target
                .restore_strict_text(&clean.text)
                .map_err(|_| manifest_integrity_error("resolution left unrestorable clean text"))?;
            assert_resolution_preserved_restore(&baseline, &restored)?;
        }
        Ok(())
    }

    /// Post-resolution verdict: replaces the bare `uncovered + partial_bleed > 0` count.
    ///
    /// Any residual suspect that is not already protected by a live token means the resolve pass
    /// did not converge, so the document takes the configured fallback. Residual suspects that
    /// *are* inside a live token are audited as no-ops rather than counted as residue — the net
    /// is re-flagging text the pipeline already tokenized.
    fn post_resolution_fallback_reason(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean: &CleanText,
        report: &LeakReport,
        document_kind: DocumentKind,
        field_path: Option<&str>,
    ) -> Result<Option<FallbackReason>> {
        if !report.suspects.is_empty() {
            validate_clean_manifest(clean)?;
        }
        if let Some(reason) = actionable_suspect_reason(target, clean, report) {
            return Ok(Some(reason));
        }
        let mut protected = report.suspects.iter().collect::<Vec<_>>();
        sort_safety_net_suspects(&mut protected);
        for suspect in protected {
            self.log_safety_net_entry(
                target,
                suspect,
                document_kind,
                field_path,
                Action::Preserve,
                true,
                ConflictTier::Resolve,
                None,
            )?;
        }
        Ok(None)
    }

    /// Splits the report that produced a fallback reason into the suspects the fallback may act
    /// on, and audits the rest.
    ///
    /// A suspect lying wholly inside a live token is **already protected**: the primary pass, or
    /// the resolve pass, tokenized those bytes. Redacting it would delete the token, drop its
    /// manifest entry, and destroy the restore path for a value that was never at risk — an axis-2
    /// break committed in the name of a leak that does not exist. It is audited as a `Preserve`
    /// no-op and withheld from the redactor.
    ///
    /// This runs *because* neither producer of a fallback reason audits its own protected set:
    /// both [`Self::resolve_safety_net_suspects`] and [`Self::post_resolution_fallback_reason`]
    /// return as soon as they find an actionable suspect, before their `Preserve` logging loop.
    /// Without this, a protected suspect is both redacted and invisible in the audit.
    fn classify_fallback_suspects<'report>(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean: &CleanText,
        report: &'report LeakReport,
        document_kind: DocumentKind,
        field_path: Option<&str>,
    ) -> Result<Vec<&'report LeakSuspect>> {
        // Precondition for the live-token classification: a manifest that misdescribes the
        // document would misclassify, and a misclassification here is the axis-2 break above.
        validate_clean_manifest(clean)?;
        let mut protected = Vec::new();
        let mut actionable = Vec::new();
        for suspect in &report.suspects {
            if suspect_is_already_protected(target, clean, suspect)
                || suspect_is_unactionable_subword(&clean.text, suspect)
            {
                protected.push(suspect);
            } else {
                actionable.push(suspect);
            }
        }
        sort_safety_net_suspects(&mut protected);
        sort_safety_net_suspects(&mut actionable);
        for suspect in protected {
            self.log_safety_net_entry(
                target,
                suspect,
                document_kind,
                field_path,
                Action::Preserve,
                true,
                ConflictTier::Resolve,
                None,
            )?;
        }
        Ok(actionable)
    }

    /// Applies the `Resolve` residual policy to `actionable` — the suspects from the report that
    /// produced `reason` which the fallback is allowed to touch (see
    /// [`Self::classify_fallback_suspects`]).
    ///
    /// One `decided_by: Fallback` audit row per actionable suspect, labelled with what the
    /// fallback does to that suspect's bytes ([`fallback_row_action`]), then the action itself:
    /// `Strict` and `Refuse` reject the document, `Tolerant` ships it, `Redact` deletes the spans (audit rows
    /// already written here, so the redactor is told not to log again).
    #[allow(clippy::too_many_arguments)]
    fn apply_safety_net_fallback(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean: &mut CleanText,
        actionable: &[&LeakSuspect],
        document_kind: DocumentKind,
        field_path: Option<&str>,
        on_residual: SafetyNetFallback,
        reason: FallbackReason,
        protection_trace: Option<&mut ProtectionTraceCollector<'_>>,
    ) -> Result<()> {
        for suspect in actionable {
            self.log_safety_net_entry(
                target,
                suspect,
                document_kind,
                field_path,
                fallback_row_action(on_residual),
                true,
                ConflictTier::Fallback,
                Some(reason),
            )?;
        }
        match on_residual {
            SafetyNetFallback::Strict | SafetyNetFallback::Refuse => {
                Err(Error::SafetyNetFallback(reason))
            }
            SafetyNetFallback::Tolerant => Ok(()),
            SafetyNetFallback::Redact => self.redact_safety_net_suspects(
                target,
                clean,
                actionable,
                document_kind,
                field_path,
                Some(reason),
                false,
                protection_trace,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn redact_safety_net_suspects(
        &self,
        target: &mut ProtectionTarget<'_, '_>,
        clean: &mut CleanText,
        suspects: &[&LeakSuspect],
        document_kind: DocumentKind,
        field_path: Option<&str>,
        fallback_reason: Option<FallbackReason>,
        log_entries: bool,
        mut protection_trace: Option<&mut ProtectionTraceCollector<'_>>,
    ) -> Result<()> {
        // Redaction spans are derived from manifest coordinates via
        // `expand_span_to_overlapping_manifest_entries`. A manifest that misdescribes the
        // document would make the redactor delete the wrong bytes and can leave the flagged
        // PII in place, so a proven-inconsistent manifest must fail closed here rather than
        // produce a "degraded but safe" document. Unreachable from the public surface; driven
        // directly by `redact_safety_net_suspects_refuses_a_proven_inconsistent_manifest`.
        validate_clean_manifest(clean)?;
        // Phase 1: plan every deletion against the UNMUTATED clean text. `map_clean_span_to_raw`
        // needs original coordinates, so the raw span of every plan has to be established before
        // any of them is applied.
        let mut plans = Vec::new();
        for suspect in suspects.iter().copied() {
            let span =
                round_span_outward_to_char_boundaries(&clean.text, suspect_action_span(suspect))?;
            let span = expand_span_to_overlapping_manifest_entries(clean, span);
            let raw_span = map_clean_span_to_raw(clean, &span)?;
            plans.push(PlannedSafetyNetRedaction {
                suspects: vec![suspect],
                suspect_raw_spans: vec![raw_span.clone()],
                clean_span: span,
                raw_span,
            });
        }
        // Phase 2: normalize the plan set into ascending, disjoint regions. Frozen spans may only
        // be applied right-to-left once that holds; see `merge_overlapping_redaction_plans`.
        let plans = merge_overlapping_redaction_plans(plans);
        let phase = clean.manifest.phase(clean.text.len(), Batch::Deletion);
        let mut observations = std::collections::HashMap::new();
        for suspect in suspects {
            observations
                .entry(*suspect as *const LeakSuspect)
                .or_insert_with(|| clean.manifest.observe(phase, suspect));
        }
        // Phase 3: apply right-to-left, so an applied region never shifts an unapplied one.
        for plan in plans.into_iter().rev() {
            for existing in clean
                .manifest
                .iter()
                .filter(|existing| ranges_overlap(&existing.clean_span, &plan.clean_span))
            {
                tracing::warn!(
                    class = ?existing.class,
                    clean_span_start = existing.clean_span.start,
                    clean_span_end = existing.clean_span.end,
                    "safety net redaction dropping overlapping manifest entry"
                );
            }
            if log_entries {
                // One audit row per suspect. Merging deletions must not merge away the record of
                // which suspects drove them.
                for suspect in &plan.suspects {
                    self.log_safety_net_entry(
                        target,
                        suspect,
                        document_kind,
                        field_path,
                        Action::Redact,
                        fallback_reason.is_some(),
                        if fallback_reason.is_some() {
                            ConflictTier::Fallback
                        } else {
                            ConflictTier::Redact
                        },
                        fallback_reason,
                    )?;
                }
            }
            // A merged region is one marker, carrying the class of its lowest-offset suspect. The
            // bytes do not come back: this is a one-way replacement, not a token. What changes
            // is that a reader of the clean document can now tell a redaction from a gap, which
            // deleting could never say.
            let region_class = plan.suspects[0].class.clone();
            let marker = redaction_marker(&region_class);
            let observed = plan
                .suspects
                .iter()
                .map(|s| observations[&(*s as *const LeakSuspect)])
                .collect::<Vec<_>>();
            // The marker is an ordinary one-way manifest entry, the same shape the primary pass
            // already emits for `Action::Redact`. That is what keeps the clean/raw alignment
            // affine: a deletion removes clean bytes and no raw bytes, which breaks
            // `map_clean_boundary_to_raw` from the first hole onwards and forces every later
            // mapping through `CleanLayout`; a replacement does not.
            let emitted = Occurrence::new(
                EmittedTokenSpan::new(
                    plan.clean_span.start..plan.clean_span.start + marker.len(),
                    plan.raw_span.clone(),
                    region_class.clone(),
                ),
                Action::Redact,
                false,
                Origin::SafetyNetRedaction {
                    observations: observed,
                    clean: plan.clean_span.clone(),
                },
            );
            replace_clean_span_checked(clean, plan.clean_span, &marker, Some(emitted))?;
            if let Some(trace) = protection_trace.as_deref_mut() {
                // A merged region is one redaction, so it is one trace item: it carries the class
                // of its lowest-offset suspect and the ids of every suspect that drove it.
                // Recording per suspect instead would be self-defeating — `record` evicts items
                // whose raw spans overlap, so all but the last would silently disappear.
                let source_ids = plan
                    .suspects
                    .iter()
                    .map(|suspect| suspect.safety_net_id.clone())
                    .collect::<Vec<_>>();
                let lineage = lineage::safety_net(
                    &plan
                        .suspects
                        .iter()
                        .zip(&plan.suspect_raw_spans)
                        .map(|(suspect, span)| (suspect.safety_net_id.clone(), span.clone()))
                        .collect::<Vec<_>>(),
                );
                trace.record(
                    plan.raw_span,
                    region_class,
                    if fallback_reason.is_some() {
                        GazeLocalProtectionTraceKind::SafetyNetFallbackRedact
                    } else {
                        GazeLocalProtectionTraceKind::SafetyNetRedact
                    },
                    source_ids,
                    lineage,
                    gaze_types::ProtectionOutcome::Protected,
                )?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn log_safety_net_entry(
        &self,
        target: &ProtectionTarget<'_, '_>,
        suspect: &LeakSuspect,
        document_kind: DocumentKind,
        field_path: Option<&str>,
        action: Action,
        conflict_loser: bool,
        decided_by: ConflictTier,
        fallback_reason: Option<FallbackReason>,
    ) -> Result<()> {
        let source = format!("safety_net.{}", suspect.safety_net_id);
        let mut entry = RedactionEntry::new(
            source.clone(),
            suspect.class.clone(),
            action,
            field_path
                .map(str::to_string)
                .or_else(|| suspect.field_path.clone()),
            document_kind,
            conflict_loser,
            decided_by,
            crate::redaction_log::current_epoch_ms(),
            Some(target.audit_session_id().to_string()),
        )
        .with_recognizer_metadata(Some(source), None);
        if let Some(reason) = fallback_reason {
            entry = entry.with_fallback_triggered(reason);
        }
        for logger in &self.redaction_loggers {
            {
                let _perf = gaze_types::perf_span!("audit_ns");
                logger.log(&entry)?;
            }
        }
        Ok(())
    }

    #[cfg(feature = "bundled-recognizers")]
    fn log_backend_silently_dropped(
        &self,
        target: &ProtectionTarget<'_, '_>,
        document_kind: DocumentKind,
        field_path: Option<&str>,
        selected_backend: &str,
        dropped: Vec<String>,
    ) -> Result<()> {
        let entry = RedactionEntry::new(
            format!("safety_net.{selected_backend}"),
            PiiClass::Custom("safety_net.backend".to_string()),
            Action::Preserve,
            field_path.map(str::to_string),
            document_kind,
            true,
            ConflictTier::None,
            crate::redaction_log::current_epoch_ms(),
            Some(target.audit_session_id().to_string()),
        )
        .with_backend_silently_dropped(dropped);
        for logger in &self.redaction_loggers {
            {
                let _perf = gaze_types::perf_span!("audit_ns");
                logger.log(&entry)?;
            }
        }
        Ok(())
    }

    /// The one policy lookup for every span this pipeline acts on or logs;
    /// see `rule::resolve` for the family-token derivation.
    fn resolve_action(
        &self,
        class: &PiiClass,
        context: &RuleContext,
    ) -> crate::rule::ResolvedAction {
        crate::rule::resolve(&self.rules, class, context, |family| {
            self.registry.family_member_classes(family)
        })
    }

    fn action_for(&self, detection: &Detection, context: &RuleContext) -> Action {
        self.resolve_action(&detection.class, context).action
    }

    fn log_entry(
        &self,
        target: &ProtectionTarget<'_, '_>,
        detection: &IndexedDetection,
        field_name: Option<&str>,
        document_kind: DocumentKind,
        action: Action,
        conflict_loser: bool,
    ) -> Result<()> {
        let mut entry = RedactionEntry::new(
            detection.detection.source.clone(),
            detection.detection.class.clone(),
            action,
            field_name.map(str::to_string),
            document_kind,
            conflict_loser,
            detection.decided_by,
            crate::redaction_log::current_epoch_ms(),
            Some(target.audit_session_id().to_string()),
        )
        .with_recognizer_metadata(
            detection.recognizer_id.clone(),
            detection.recognizer_version_id.clone(),
        );
        if let Some(record) = detection.ambiguity_record.clone() {
            entry = entry.with_ambiguity_record(record);
        }
        if let Some(reason) = detection.validator_fail_reason {
            entry = entry.with_validator_fail_reason(reason);
        }
        entry.labelled_value_scan_reason = detection.labelled_value_scan_reason;
        if let Some(outcome) = detection.outcome {
            entry = entry.with_protection_outcome(outcome);
        }
        if let Some(field) = &detection.field {
            entry = entry.with_field_provenance(field);
        }
        if detection.collision_family.is_some() || detection.collision_variant.is_some() {
            entry = entry.with_collision_metadata(
                detection.collision_family.clone(),
                detection.collision_variant.clone(),
            );
        }
        if detection.recognizer_id.as_deref() == Some(crate::sweep::SWEEP_ID) {
            entry.provenance_stage = Some(crate::sweep::SWEEP_ID.into());
            entry.provenance_merged_from = detection.sweep_link.map(|link| link.as_str().into());
        }

        for logger in &self.redaction_loggers {
            {
                let _perf = gaze_types::perf_span!("audit_ns");
                logger.log(&entry)?;
            }
        }

        Ok(())
    }

    fn log_restore_strict_rejection(
        &self,
        session: &Session,
        class: PiiClass,
        ordinal: u32,
    ) -> Result<()> {
        let entry = RedactionEntry::new(
            "restore_strict",
            class.clone(),
            Action::Preserve,
            None,
            DocumentKind::Text,
            true,
            ConflictTier::None,
            crate::redaction_log::current_epoch_ms(),
            Some(session.audit_session_id().to_string()),
        )
        .with_recognizer_metadata(Some("restore_strict".to_string()), None)
        .with_provenance_metadata(
            Some("restore_strict".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(class.to_canonical_str()),
            Some(class.to_canonical_str()),
            None,
            Some(format!("ordinal:{ordinal}")),
        );
        for logger in &self.redaction_loggers {
            {
                let _perf = gaze_types::perf_span!("audit_ns");
                logger.log(&entry)?;
            }
        }
        Ok(())
    }

    fn log_restore_events(&self, session: &Session, events: &[RestoreEvent]) -> Result<()> {
        for event in events {
            let entry = RedactionEntry::new(
                event.kind.as_str(),
                event.class.clone(),
                Action::Preserve,
                None,
                DocumentKind::Text,
                false,
                ConflictTier::None,
                crate::redaction_log::current_epoch_ms(),
                Some(session.audit_session_id().to_string()),
            )
            .with_recognizer_metadata(Some("restore_boundary_dlp".to_string()), None)
            .with_provenance_metadata(
                Some("restore_boundary_dlp".to_string()),
                None,
                None,
                None,
                None,
                None,
                Some(event.kind.as_str().to_string()),
                Some(event.class.to_canonical_str()),
                Some(event.class.to_canonical_str()),
                None,
                Some(format!(
                    "sha256:{};span:{}..{}",
                    event.raw_sha256, event.location.start, event.location.end
                )),
            );
            for logger in &self.redaction_loggers {
                {
                    let _perf = gaze_types::perf_span!("audit_ns");
                    logger.log(&entry)?;
                }
            }
        }
        Ok(())
    }

    fn log_vetoed_entry(
        &self,
        target: &ProtectionTarget<'_, '_>,
        vetoed: &crate::validator_veto::VetoedCandidate,
        field_name: Option<&str>,
        document_kind: DocumentKind,
    ) -> Result<()> {
        let entry = RedactionEntry::new(
            vetoed.candidate.source.clone(),
            vetoed.candidate.class.clone(),
            self.action_for(
                &Detection::new(
                    vetoed.candidate.span.clone(),
                    vetoed.candidate.class.clone(),
                    vetoed.candidate.source.clone(),
                ),
                &build_context(field_name),
            ),
            field_name.map(str::to_string),
            document_kind,
            true,
            ConflictTier::ValidatorVeto,
            crate::redaction_log::current_epoch_ms(),
            Some(target.audit_session_id().to_string()),
        )
        .with_recognizer_metadata(
            Some(vetoed.candidate.recognizer_id.clone()),
            vetoed.candidate.recognizer_version_id.clone(),
        )
        .with_validator_fail_reason(vetoed.reason);

        for logger in &self.redaction_loggers {
            {
                let _perf = gaze_types::perf_span!("audit_ns");
                logger.log(&entry)?;
            }
        }

        Ok(())
    }
}

#[derive(Clone)]
struct IndexedDetection {
    detection: Detection,
    recognizer_id: Option<String>,
    recognizer_version_id: Option<String>,
    trace_source_ids: Vec<String>,
    decided_by: ConflictTier,
    family: String,
    ambiguity_record: Option<AmbiguityRecord>,
    collision_family: Option<String>,
    collision_variant: Option<String>,
    /// Evidence tier the session records for the value when it is minted.
    evidence: ManifestEvidence,
    /// Set on a swept copy: how it relates to its source value.
    sweep_link: Option<SweepLink>,
    /// Set when the value was kept although its checksum failed (`ValidatorOnFail::Record`).
    validator_fail_reason: Option<ValidatorFailReason>,
    labelled_value_scan_reason: Option<LabelledValueScanReason>,
    /// Typed decision of a field-bound winner; `None` is the legacy protected contract.
    outcome: Option<gaze_types::ProtectionOutcome>,
    /// The structured field a field-bound winner covers, audited without its path segments.
    field: Option<gaze_types::FieldProvenance>,
}

struct CleanText {
    text: String,
    manifest: Ledger,
}

/// One contiguous region the safety net will delete, and every suspect that asked for it.
///
/// A region can carry more than one suspect: manifest expansion can widen two nearby suspects
/// onto the same emitted token, and overlapping deletions are applied as their union. `suspects`
/// is non-empty and ordered by clean-span start, so `suspects[0]` is the lowest-offset suspect in
/// the region.
struct PlannedSafetyNetRedaction<'a> {
    suspects: Vec<&'a LeakSuspect>,
    /// Per suspect, in `suspects` order: the raw bytes its own action covered
    /// before regions merged, so trace lineage keeps each backend's bytes.
    suspect_raw_spans: Vec<Range<usize>>,
    clean_span: Range<usize>,
    raw_span: Range<usize>,
}

fn trace_outcome(
    mut outcomes: impl Iterator<Item = gaze_types::ProtectionOutcome>,
) -> gaze_types::ProtectionOutcome {
    // Keep uncertainty when any contributing recognizer could not confirm the binding.
    outcomes
        .find(|outcome| matches!(outcome, gaze_types::ProtectionOutcome::PossiblySensitive(_)))
        .unwrap_or(gaze_types::ProtectionOutcome::Protected)
}

struct ProtectionTraceCollector<'a> {
    raw_text: &'a str,
    items: Vec<GazeLocalProtectionTraceItem>,
    /// One event per primary-pool or vetoed candidate (component ledger S1).
    events: Vec<CandidateEvent>,
}

impl<'a> ProtectionTraceCollector<'a> {
    fn new(raw_text: &'a str) -> Self {
        Self {
            raw_text,
            items: Vec::new(),
            events: Vec::new(),
        }
    }

    fn record(
        &mut self,
        raw_span: Range<usize>,
        class: PiiClass,
        kind: GazeLocalProtectionTraceKind,
        mut source_ids: Vec<String>,
        lineage: lineage::Lineage,
        protection_outcome: gaze_types::ProtectionOutcome,
    ) -> Result<()> {
        if raw_span.start >= raw_span.end
            || raw_span.end > self.raw_text.len()
            || !self.raw_text.is_char_boundary(raw_span.start)
            || !self.raw_text.is_char_boundary(raw_span.end)
        {
            return Err(protection_trace_error("invalid original-text span"));
        }
        if source_ids
            .iter()
            .any(|source_id| source_id.trim().is_empty())
        {
            return Err(protection_trace_error("empty protection source id"));
        }
        source_ids.sort();
        source_ids.dedup();
        if source_ids.is_empty() {
            return Err(protection_trace_error("missing protection source id"));
        }
        if lineage.contributions.is_empty() {
            return Err(protection_trace_error("missing protection lineage"));
        }

        self.items
            .retain(|existing| !ranges_overlap(&existing.raw_span, &raw_span));
        self.items.push(GazeLocalProtectionTraceItem {
            protection_outcome,
            raw_span,
            class,
            kind,
            source_ids,
            settlement: lineage.settlement,
            contributions: lineage.contributions,
        });
        Ok(())
    }

    fn finish(
        mut self,
        manifest: &[EmittedTokenSpan],
    ) -> Result<Vec<GazeLocalProtectionTraceItem>> {
        self.items.sort_by(|left, right| {
            (
                left.raw_span.start,
                left.raw_span.end,
                left.stage(),
                left.decision(),
            )
                .cmp(&(
                    right.raw_span.start,
                    right.raw_span.end,
                    right.stage(),
                    right.decision(),
                ))
        });
        if self
            .items
            .windows(2)
            .any(|pair| pair[0].raw_span.end > pair[1].raw_span.start)
        {
            return Err(protection_trace_error("overlapping protection trace"));
        }

        // Trace and manifest have to agree one-for-one in BOTH directions, for redactions as well
        // as for tokens. A redaction used to be proven by ABSENCE — no manifest entry overlapped
        // it, because the redactor deleted the bytes and recorded nothing. Now it writes a
        // `[REDACTED:<class>]` marker and records it like any other one-way replacement, so the
        // weaker absence rule would pass a trace that claimed a redaction gaze never made.
        for item in &self.items {
            let matching_manifest = manifest
                .iter()
                .filter(|span| span.raw_span == item.raw_span && span.class == item.class)
                .count();
            match item.action() {
                "tokenize" | "redact" if matching_manifest == 1 => {}
                _ => return Err(protection_trace_error("trace-manifest mismatch")),
            }
        }
        for span in manifest {
            let matching_trace = self
                .items
                .iter()
                .filter(|item| {
                    matches!(item.action(), "tokenize" | "redact")
                        && item.raw_span == span.raw_span
                        && item.class == span.class
                })
                .count();
            if matching_trace != 1 {
                return Err(protection_trace_error("manifest-trace mismatch"));
            }
        }

        Ok(self.items)
    }
}

fn protection_trace_error(message: &'static str) -> Error {
    Error::SafetyNet(SafetyNetError::InvalidOutput {
        message: message.to_string(),
    })
}

fn redaction_suspects(report: &LeakReport) -> Vec<&LeakSuspect> {
    let mut suspects = report.suspects.iter().collect::<Vec<_>>();
    suspects.sort_by_key(|suspect| suspect_action_span(suspect).start);
    suspects
}

/// A reversible token stands for exactly the bytes it replaced, so a resolution gap's raw span
/// must be as long as its clean span.
///
/// Before the fallback deletes, a gap is a token-free run of the document and this is always
/// true. After it, this is the rejection that matters: a clean span containing a deletion seam
/// maps onto a raw range with the removed bytes inside it, so its bytes are adjacent only in the
/// output. Tokenizing it would mint a token whose restore re-inserts bytes the fallback removed.
fn resolution_gap_is_contiguous(clean_span: &Range<usize>, raw_span: &Range<usize>) -> bool {
    raw_span.end - raw_span.start == clean_span.end - clean_span.start
}

/// True when acting on a word-like suspect would cut a word.
///
/// Names, locations and organizations are words: a span that starts or ends between two letters
/// or digits is a model firing on part of a word (`Pass` in `Passwort`, `F` at the end of a
/// credential string). Tokenizing or deleting it protects nothing whole and mangles the text, so
/// no stage acts on it. A standalone single letter is still a word (an initial such as `J.`), so
/// length alone never makes a suspect unactionable. Boundaries are read in the text the
/// suspect was reported on, where a token's `<`/`>` is already a non-word character; a span that
/// touches a token shape is never classed as a sub-word. Identifier classes are exempt: their
/// values legitimately sit inside longer strings (`ID12345`).
///
/// The span judged is the action span (a partial bleed's uncovered gap). Malformed spans return
/// false and keep their existing fail-closed handling.
fn suspect_is_unactionable_subword(text: &str, suspect: &LeakSuspect) -> bool {
    if !matches!(
        suspect.class,
        PiiClass::Name | PiiClass::Location | PiiClass::Organization
    ) || !matches!(
        suspect.kind,
        LeakKind::Uncovered | LeakKind::PartialBleed { .. }
    ) {
        return false;
    }
    let span = suspect_action_span(suspect);
    if text.get(span.clone()).is_none_or(str::is_empty) {
        return false;
    }
    let starts_inside = gaze_types::is_inside_word(text, span.start);
    let ends_inside = gaze_types::is_inside_word(text, span.end);
    // Inside a token shape the "word" is a token this pipeline may not own; that is not a
    // sub-word finding, and its existing handling (fallback, denial) must still see it.
    (starts_inside || ends_inside)
        && !crate::token_shape::pattern()
            .find_iter(text)
            .any(|token| token.start() < span.end && span.start < token.end())
}

/// The report minus the suspects no stage may act on, judged in `clean_text`.
fn without_unactionable_subwords(clean_text: &str, report: &LeakReport) -> LeakReport {
    LeakReport::from_parts(
        report
            .suspects
            .iter()
            .filter(|suspect| !suspect_is_unactionable_subword(clean_text, suspect))
            .cloned()
            .collect(),
        Vec::new(),
    )
}

/// Carries action skips and model refusals through re-runs without duplicating the same finding.
fn merge_safety_net_telemetry(report: &mut LeakReport, rerun: &LeakReport) {
    let fresh = rerun
        .telemetry
        .iter()
        .filter(|event| {
            matches!(
                event,
                LeakReportTelemetry::UnactionableSubword { .. }
                    | LeakReportTelemetry::ModelSpanRefused { .. }
            )
        })
        .filter(|event| !report.telemetry.contains(event))
        .cloned()
        .collect::<Vec<_>>();
    if !fresh.is_empty() {
        report.extend(LeakReport::from_parts(Vec::new(), fresh));
    }
}

fn suspect_action_span(suspect: &LeakSuspect) -> Range<usize> {
    match &suspect.kind {
        LeakKind::PartialBleed { uncovered } => uncovered.clone(),
        _ => suspect.span.clone(),
    }
}

/// Audit-row action for a `decided_by: Fallback` row: what the residual policy does to the
/// suspect's bytes. `Preserve` means the fallback leaves them untouched — under `Strict` the
/// document is then rejected (`Error::SafetyNetFallback`), under `Tolerant` it ships; `Redact`
/// means the span is deleted. Pinned against the actual mutation by
/// `fallback_audit_rows_name_the_residual_and_state_the_action_taken`.
fn fallback_row_action(on_residual: SafetyNetFallback) -> Action {
    match on_residual {
        SafetyNetFallback::Strict | SafetyNetFallback::Tolerant | SafetyNetFallback::Refuse => {
            Action::Preserve
        }
        SafetyNetFallback::Redact => Action::Redact,
    }
}

struct PlannedSafetyNetResolution<'a> {
    suspect: &'a LeakSuspect,
    clean_span: Range<usize>,
    raw_span: Range<usize>,
    raw: String,
}

fn resolution_origins(
    clean: &mut CleanText,
    plans: &[PlannedSafetyNetResolution<'_>],
    batch: Batch,
) -> Vec<Origin> {
    let phase = clean.manifest.phase(clean.text.len(), batch);
    let mut observations = std::collections::HashMap::new();
    plans
        .iter()
        .map(|plan| {
            let observation = *observations
                .entry(plan.suspect as *const LeakSuspect)
                .or_insert_with(|| clean.manifest.observe(phase, plan.suspect));
            let relation = if matches!(plan.suspect.kind, LeakKind::PartialBleed { .. })
                || plan.clean_span != plan.suspect.span
            {
                Relation::Gap
            } else {
                Relation::WholeSuspect
            };
            Origin::SafetyNet {
                observation,
                relation,
                clean: plan.clean_span.clone(),
            }
        })
        .collect()
}

enum FollowupResolution<'a> {
    NotApplicable,
    Ready(CompleteFollowupPlan<'a>),
}

struct CompleteFollowupPlan<'a> {
    gaps: Vec<PlannedSafetyNetResolution<'a>>,
    parents: Vec<&'a LeakSuspect>,
    protected: Vec<&'a LeakSuspect>,
}

/// New-path preflight is deliberately separate from the first resolver's legacy refusals.
/// A valid unsupported item cannot hide a later malformed item in any report ordering.
fn plan_followup_resolutions<'a>(
    target: &ProtectionTarget<'_, '_>,
    clean: &CleanText,
    report: &'a LeakReport,
    original: Option<&str>,
) -> Result<FollowupResolution<'a>> {
    validate_clean_manifest(clean)?;
    let mut declined = false;
    let mut gaps = Vec::new();
    let mut parents = Vec::new();
    let mut protected = Vec::new();
    for suspect in &report.suspects {
        validate_followup_span(&clean.text, &suspect.span)?;
        suspect
            .class
            .validate_custom_name()
            .map_err(|_| protection_trace_error("invalid follow-up class"))?;
        if original.is_some() && suspect.safety_net_id.trim().is_empty() {
            return Err(protection_trace_error("empty protection source id"));
        }
        if let LeakKind::ClassMismatch {
            pipeline_class,
            safety_net_class,
        } = &suspect.kind
        {
            for class in [pipeline_class, safety_net_class] {
                class
                    .validate_custom_name()
                    .map_err(|_| protection_trace_error("invalid follow-up class"))?;
            }
        }
        if let LeakKind::PartialBleed { uncovered } = &suspect.kind {
            validate_followup_span(&clean.text, uncovered)?;
            if uncovered.start < suspect.span.start || uncovered.end > suspect.span.end {
                return Err(protection_trace_error("false follow-up gap"));
            }
        }
        let mut cursor = suspect.span.start;
        let mut raw_gaps = Vec::new();
        let mut intersects = false;
        let mut intersects_owned = false;
        let mut unowned = false;
        for emitted in clean
            .manifest
            .iter()
            .filter(|entry| ranges_overlap(&entry.clean_span, &suspect.span))
        {
            intersects = true;
            let token = &clean.text[emitted.clean_span.clone()];
            if target.contains_token(token) {
                intersects_owned = true;
                let restored = target.restore(token).ok_or_else(|| {
                    manifest_integrity_error("owned follow-up token cannot restore")
                })?;
                if emitted.raw_span.start >= emitted.raw_span.end
                    || restored.len() != emitted.raw_span.end - emitted.raw_span.start
                {
                    return Err(manifest_integrity_error("invalid owned follow-up raw span"));
                }
                if original.is_some_and(|source| {
                    source.get(emitted.raw_span.clone()) != Some(restored.as_str())
                }) {
                    return Err(protection_trace_error("follow-up token source mismatch"));
                }
            } else {
                unowned = true;
            }
            let start = emitted.clean_span.start.max(suspect.span.start);
            if cursor < start {
                raw_gaps.push(cursor..start);
            }
            cursor = cursor.max(emitted.clean_span.end.min(suspect.span.end));
        }
        if cursor < suspect.span.end {
            raw_gaps.push(cursor..suspect.span.end);
        }
        if let LeakKind::PartialBleed { uncovered } = &suspect.kind {
            if !intersects || raw_gaps.first() != Some(uncovered) {
                return Err(protection_trace_error("false follow-up gap"));
            }
        }
        if suspect_is_already_protected(target, clean, suspect) {
            protected.push(suspect);
            continue;
        }
        let supported = matches!(
            suspect.kind,
            LeakKind::Uncovered | LeakKind::PartialBleed { .. }
        );
        if matches!(suspect.kind, LeakKind::Uncovered) && intersects_owned {
            return Err(protection_trace_error("false follow-up uncovered claim"));
        }
        // Validate even unsupported parents' actual raw gaps before declining the whole report.
        for span in raw_gaps {
            validate_followup_span(&clean.text, &span)?;
            let raw_span = map_clean_span_to_raw(clean, &span)?;
            if !resolution_gap_is_contiguous(&span, &raw_span) {
                return Err(clean_to_raw_mapping_error(
                    "resolution gap crosses removed bytes",
                ));
            }
            let raw = clean.text[span.clone()].to_owned();
            if original.is_some_and(|source| source.get(raw_span.clone()) != Some(raw.as_str())) {
                return Err(protection_trace_error("follow-up raw source mismatch"));
            }
            gaps.push(PlannedSafetyNetResolution {
                suspect,
                clean_span: span,
                raw_span,
                raw,
            });
        }
        declined |= !supported || unowned;
        parents.push(suspect);
    }
    gaps.sort_by(|a, b| {
        (
            a.clean_span.start,
            a.clean_span.end,
            a.suspect.class.to_canonical_str(),
            a.suspect.safety_net_id.as_str(),
            a.suspect.span.start,
            a.suspect.span.end,
        )
            .cmp(&(
                b.clean_span.start,
                b.clean_span.end,
                b.suspect.class.to_canonical_str(),
                b.suspect.safety_net_id.as_str(),
                b.suspect.span.start,
                b.suspect.span.end,
            ))
    });
    if declined
        || gaps.is_empty()
        || gaps.windows(2).any(|pair| {
            pair[0].clean_span.end > pair[1].clean_span.start
                || pair[0].raw_span.end > pair[1].raw_span.start
        })
    {
        return Ok(FollowupResolution::NotApplicable);
    }
    sort_safety_net_suspects(&mut protected);
    sort_safety_net_suspects(&mut parents);
    Ok(FollowupResolution::Ready(CompleteFollowupPlan {
        gaps,
        parents,
        protected,
    }))
}

fn validate_followup_span(text: &str, span: &Range<usize>) -> Result<()> {
    if span.start >= span.end || !is_char_boundary_range(text, span) {
        return Err(Error::SafetyNetSpanInvalid {
            start: span.start,
            end: span.end,
            text_len: text.len(),
        });
    }
    Ok(())
}

/// Expand only reports containing a truthful multi-gap PartialBleed. `None` means resume
/// the original resolver, including its refusal reason and configured fallback. Parent
/// references retain the backend's class/source assertion; gaps are not new detections.
fn plan_multiple_gap_resolutions<'a>(
    target: &ProtectionTarget<'_, '_>,
    clean: &CleanText,
    report: &'a LeakReport,
    original: Option<&str>,
) -> Result<Option<Vec<PlannedSafetyNetResolution<'a>>>> {
    validate_clean_manifest(clean)?;
    let mut plans = Vec::new();
    let mut has_multiple_gaps = false;
    for suspect in &report.suspects {
        if suspect.class.validate_custom_name().is_err()
            || suspect.span.start >= suspect.span.end
            || !is_char_boundary_range(&clean.text, &suspect.span)
        {
            return Ok(None);
        }
        // The existing exemption is containment in ONE owned token, never a token union.
        match &suspect.kind {
            LeakKind::Uncovered | LeakKind::ClassMismatch { .. }
                if suspect_is_already_protected(target, clean, suspect) =>
            {
                continue;
            }
            LeakKind::Uncovered | LeakKind::PartialBleed { .. } => {}
            _ => return Ok(None),
        }
        let spans = if suspect_action_span_matches_manifest(clean, suspect) {
            vec![suspect_action_span(suspect)]
        } else {
            let LeakKind::PartialBleed { uncovered } = &suspect.kind else {
                return Ok(None);
            };
            let mut cursor = suspect.span.start;
            let mut gaps = Vec::new();
            let mut intersects_owned = false;
            for emitted in clean
                .manifest
                .iter()
                .filter(|emitted| ranges_overlap(&emitted.clean_span, &suspect.span))
            {
                let Some(token) = clean.text.get(emitted.clean_span.clone()) else {
                    return Ok(None);
                };
                let Some(restored) = target.restore(token) else {
                    return Ok(None);
                };
                if !target.contains_token(token)
                    || emitted.raw_span.start >= emitted.raw_span.end
                    || restored.len() != emitted.raw_span.end - emitted.raw_span.start
                    || original.is_some_and(|raw| {
                        raw.get(emitted.raw_span.clone()) != Some(restored.as_str())
                    })
                {
                    return Ok(None);
                }
                intersects_owned = true;
                let start = emitted.clean_span.start.max(suspect.span.start);
                let end = emitted.clean_span.end.min(suspect.span.end);
                if cursor < start {
                    gaps.push(cursor..start);
                }
                cursor = cursor.max(end);
            }
            if cursor < suspect.span.end {
                gaps.push(cursor..suspect.span.end);
            }
            if !intersects_owned || gaps.len() < 2 || gaps.first() != Some(uncovered) {
                return Ok(None);
            }
            has_multiple_gaps = true;
            gaps
        };
        for span in spans {
            if span.start >= span.end || !is_char_boundary_range(&clean.text, &span) {
                return Ok(None);
            }
            let raw_span = map_clean_span_to_raw(clean, &span)?;
            if !resolution_gap_is_contiguous(&span, &raw_span) {
                return Ok(None);
            }
            let raw = clean.text[span.clone()].to_string();
            if original.is_some_and(|text| text.get(raw_span.clone()) != Some(raw.as_str())) {
                return Ok(None);
            }
            plans.push(PlannedSafetyNetResolution {
                suspect,
                clean_span: span,
                raw_span,
                raw,
            });
        }
    }
    if !has_multiple_gaps {
        return Ok(None);
    }
    // Parent order is not gap order: parents may overlap only on protected bytes. Freeze
    // and check the flattened set, including ordinary single-gap plans, before mutation.
    plans.sort_by(|left, right| {
        (
            left.clean_span.start,
            left.clean_span.end,
            left.suspect.class.to_canonical_str(),
            left.suspect.safety_net_id.as_str(),
            left.suspect.span.start,
            left.suspect.span.end,
        )
            .cmp(&(
                right.clean_span.start,
                right.clean_span.end,
                right.suspect.class.to_canonical_str(),
                right.suspect.safety_net_id.as_str(),
                right.suspect.span.start,
                right.suspect.span.end,
            ))
    });
    if plans.windows(2).any(|pair| {
        pair[0].clean_span.end > pair[1].clean_span.start
            || pair[0].raw_span.end > pair[1].raw_span.start
    }) {
        return Ok(None);
    }
    Ok(Some(plans))
}

/// Provable manifest corruption. Reached only when the manifest contradicts the document it
/// describes, which no pipeline-produced manifest can do; see `validate_clean_manifest`.
///
/// This is deliberately the same closed error variant the rest of the safety-net surface uses:
/// the `manifest-integrity:` message prefix names the class without widening `Error`.
fn manifest_integrity_error(message: &'static str) -> Error {
    Error::SafetyNet(SafetyNetError::InvalidOutput {
        message: format!("manifest-integrity: {message}"),
    })
}

/// Before safety-net mutation, each manifest entry must sit in a monotonic, gap-preserving
/// clean/raw alignment. Planned deletion later retains raw coordinates but shortens clean gaps;
/// that terminal phase uses `validate_terminal_manifest` instead.
///
/// Defense in depth. `redact_text_with_manifest` emits an entry for every replacing action, so a
/// pipeline-produced manifest satisfies this by construction and the check cannot fire from the
/// public surface. It guards the manifest-derived decisions that follow — span/manifest agreement,
/// live-token classification, redaction-span expansion — against a path that breaks the invariant,
/// instead of letting those decisions silently read a manifest that lies. The corruption shape it
/// rejects is an entry whose clean span was rewritten while its `raw_span` kept its old length.
fn validate_clean_manifest(clean: &CleanText) -> Result<()> {
    if clean.manifest.deleted_raw().len() > 0 {
        // Building the layout *is* the check here: it reconciles every entry's clean span
        // against the deletion ledger in raw order and fails closed on any disagreement. The
        // affine per-entry check below cannot be used, because a deletion is exactly the thing
        // that breaks the equal-run assumption it rests on.
        CleanLayout::of(clean)?;
    } else {
        for emitted in &clean.manifest {
            map_clean_span_to_raw(clean, &emitted.clean_span).map_err(|_| {
                manifest_integrity_error("manifest entry has no unambiguous original span")
            })?;
        }
    }
    clean.manifest.validate()
}

/// A safety-net resolution replaces raw bytes with a token that restores to exactly those bytes,
/// so the restored document must be byte-identical before and after.
fn assert_resolution_preserved_restore(baseline: &str, restored: &str) -> Result<()> {
    if restored != baseline {
        return Err(manifest_integrity_error(
            "safety-net resolution broke exact restore",
        ));
    }
    Ok(())
}

/// Private provenance from the pipeline's validated output, before fallback can delete entries.
/// A retained replacement is not necessarily a token: primary Redact and Generalize emit text.
/// This snapshot proves continuity only; live ownership still decides suspect exemptions.
struct TerminalManifestProvenance {
    original_raw_len: usize,
    entries: Vec<TerminalReplacement>,
}

struct TerminalReplacement {
    occurrence_id: Option<usize>,
    emitted: EmittedTokenSpan,
    replacement: String,
    owned: bool,
}

impl TerminalManifestProvenance {
    fn capture(target: &ProtectionTarget<'_, '_>, clean: &CleanText) -> Result<Self> {
        validate_clean_manifest(clean)?;
        let original_raw_len = map_clean_boundary_to_raw(&clean.manifest, clean.text.len())
            .ok_or_else(|| manifest_integrity_error("invalid original length"))?;
        let mut entries = Vec::with_capacity(clean.manifest.len());
        for record in clean.manifest.records() {
            let emitted = &record.emitted;
            let replacement = clean.text.get(emitted.clean_span.clone()).ok_or_else(|| {
                manifest_integrity_error("invalid pre-fallback replacement bounds")
            })?;
            let owned = target.contains_token(replacement);
            if replacement.is_empty()
                || emitted.raw_span.start >= emitted.raw_span.end
                || emitted.raw_span.end > original_raw_len
                || (owned && !emitted_is_live_token(target, clean, emitted))
            {
                return Err(manifest_integrity_error("invalid pre-fallback provenance"));
            }
            entries.push(TerminalReplacement {
                occurrence_id: (!matches!(record.origin, Origin::Unknown)).then_some(record.id),
                emitted: emitted.clone(),
                replacement: replacement.to_owned(),
                owned,
            });
        }
        Ok(Self {
            original_raw_len,
            entries,
        })
    }
}

/// Terminal-only validation after planned deletion. Original gaps may shrink in clean text,
/// but cannot grow; raw provenance stays ordered and bounded by the pre-deletion document.
/// This cannot replace the affine mapper used to plan mutations.
fn validate_terminal_manifest(
    target: &ProtectionTarget<'_, '_>,
    clean: &CleanText,
    provenance: &TerminalManifestProvenance,
) -> Result<()> {
    let original_raw_len = provenance.original_raw_len;
    let mut originals = provenance.entries.iter();
    let mut clean_cursor = 0;
    let mut raw_cursor = 0;
    for record in clean.manifest.records() {
        let emitted = &record.emitted;
        if emitted.clean_span.start < clean_cursor
            || emitted.clean_span.start >= emitted.clean_span.end
            || !is_char_boundary_range(&clean.text, &emitted.clean_span)
            || emitted.raw_span.start < raw_cursor
            || emitted.raw_span.start >= emitted.raw_span.end
            || emitted.raw_span.end > original_raw_len
            || emitted.clean_span.start - clean_cursor > emitted.raw_span.start - raw_cursor
        {
            return Err(manifest_integrity_error(
                "invalid terminal token provenance",
            ));
        }
        // The fallback's own markers are the one thing it MAY add. They are not survivors of the
        // pre-fallback manifest, so there is nothing to match them against; what holds them
        // honest instead is that the bytes in the document have to BE the marker for the class
        // the record claims. Anything else the fallback invented still falls through to the
        // survivor match below and is rejected there.
        if matches!(record.origin, Origin::SafetyNetRedaction { .. }) {
            // Ownership is not re-checked here: `clean.manifest.validate()` below already
            // rejects an owned one-way replacement for every origin.
            if record.action != Some(Action::Redact)
                || clean.text.get(emitted.clean_span.clone())
                    != Some(redaction_marker(&emitted.class).as_str())
            {
                return Err(manifest_integrity_error(
                    "invalid terminal redaction marker",
                ));
            }
            clean_cursor = emitted.clean_span.end;
            raw_cursor = emitted.raw_span.end;
            continue;
        }
        // Fallback may remove whole entries, but cannot invent, reorder or rewrite survivors.
        let Some(original) =
            originals.find(|original| original.emitted.raw_span.start >= emitted.raw_span.start)
        else {
            return Err(manifest_integrity_error("unknown terminal replacement"));
        };
        if original.occurrence_id.is_some_and(|id| id != record.id)
            || original.emitted.raw_span != emitted.raw_span
            || original.emitted.class != emitted.class
            || clean.text.get(emitted.clean_span.clone()) != Some(original.replacement.as_str())
            || (original.owned && !emitted_is_live_token(target, clean, emitted))
        {
            return Err(manifest_integrity_error(
                "changed terminal replacement provenance",
            ));
        }
        clean_cursor = emitted.clean_span.end;
        raw_cursor = emitted.raw_span.end;
    }
    if clean.text.len() - clean_cursor > original_raw_len - raw_cursor {
        return Err(manifest_integrity_error("invalid terminal trailing gap"));
    }
    clean.manifest.validate()
}

/// What the `Redact` fallback recorded that it removed, frozen in original-request coordinates
/// before it ran.
///
/// The audit rows name whole suspects, so that is what the fallback is held to, not the narrower
/// sub-span the redactor acts on for a `PartialBleed`. Raw coordinates because they are the only
/// ones a later edit cannot move.
struct FallbackPromise {
    claimed: Vec<Range<usize>>,
}

impl FallbackPromise {
    /// Capture while the affine mapper is still exact — i.e. before the first deletion.
    fn capture(clean: &CleanText, actionable: &[&LeakSuspect]) -> Result<Self> {
        let mut claimed = Vec::with_capacity(actionable.len());
        for suspect in actionable {
            let span = round_span_outward_to_char_boundaries(&clean.text, suspect.span.clone())?;
            claimed.push(map_clean_span_to_raw(clean, &span)?);
        }
        claimed.sort_by_key(|range| (range.start, range.end));
        Ok(Self { claimed })
    }

    fn claim(&mut self, raw: Range<usize>) {
        self.claimed.push(raw);
        self.claimed.sort_by_key(|range| (range.start, range.end));
    }

    /// Clean spans of bytes the fallback said it removed and that are still in the document.
    ///
    /// Empty is the fallback keeping its word. Anything else is a promise it recorded and did not
    /// honour, which is not a state any admission rule may reason past.
    fn survivors(&self, clean_text: &CleanText, layout: &CleanLayout) -> Vec<Range<usize>> {
        // The fallback's own markers stand exactly on the raw ranges it promised to remove. They
        // are that promise KEPT: the bytes are gone and a marker says so. Counting a marker as a
        // survivor would read every redaction as a broken promise and deny the document for doing
        // what it recorded.
        let markers = recorded_redaction_markers(clean_text).collect::<Vec<_>>();
        let mut survivors = Vec::new();
        for run in &layout.runs {
            let Some((clean, raw)) = run.spans() else {
                continue;
            };
            if matches!(run, Run::Replacement { .. }) && markers.contains(clean) {
                continue;
            }
            for promised in &self.claimed {
                if !ranges_overlap(raw, promised) {
                    continue;
                }
                survivors.push(match run {
                    // Byte for byte, so the overlap maps straight across.
                    Run::Plain { .. } => {
                        clean.start + promised.start.saturating_sub(raw.start)
                            ..clean.end - raw.end.saturating_sub(promised.end)
                    }
                    // A replacement is indivisible: any surviving overlap means all of it is
                    // still there.
                    _ => clean.clone(),
                });
            }
        }
        survivors
    }
}

/// What a suspect in the terminal report is, once the fallback's own effects are accounted for.
///
/// Until this existed, *any* unprotected suspect anywhere in the terminal report denied the
/// document. That held a fallback document to a standard no completing document has to meet —
/// four model passes, all clean — and it conflated three different facts into one verdict.
enum TerminalAdmission {
    /// A finding about the document that no stage is permitted to act on any more. It is merged
    /// into the returned report and the document completes carrying it, exactly as a completing
    /// document already ships its own final report.
    Admit,
    /// The suspect covers bytes the fallback's audit rows say it removed. The fallback did not do
    /// what it recorded, so nothing downstream can be trusted about this document.
    FallbackIncomplete { span: Range<usize> },
    /// The suspect strictly contains a deletion seam, so part of its shape is gaze's own
    /// artefact: those bytes are adjacent only because the fallback removed what sat between
    /// them. Abutting a seam is not this — no byte of an abutting suspect was manufactured.
    SeamManufactured { seam: usize, span: Range<usize> },
    /// The suspect cannot be judged against this document at all: it names no real range
    /// (empty, reversed, out of bounds, splitting a character), its own coverage claim
    /// contradicts the manifest, or the bytes it covers carry a token shape this pipeline does
    /// not own. None of those can be admitted, resolved or deleted, and the blanket rule denied
    /// every one of them too.
    Unjudgeable { span: Range<usize> },
}

impl CleanLayout {
    fn classify(
        &self,
        clean: &CleanText,
        suspect: &LeakSuspect,
        survivors: &[Range<usize>],
    ) -> TerminalAdmission {
        let span = suspect.span.clone();
        if span.start >= span.end
            || !is_char_boundary_range(&clean.text, &span)
            || !suspect_action_span_matches_manifest(clean, suspect)
            // An `Uncovered` suspect touches no entry of ours, so a token shape inside it belongs
            // to someone else. Resolving it would mint a token that restores to another
            // session's token, and admitting it would ship that token as if gaze had made it.
            || crate::token_shape::find_token(&clean.text[span.clone()]).is_some()
        {
            return TerminalAdmission::Unjudgeable { span };
        }
        // A broken promise outranks a manufactured shape: it says the fallback's own record of
        // the document is wrong, which makes every other judgement about it unsafe.
        if let Some(surviving) = survivors.iter().find(|s| ranges_overlap(s, &span)) {
            return TerminalAdmission::FallbackIncomplete {
                span: surviving.clone(),
            };
        }
        if let Some(seam) = self
            .seams()
            .find(|seam| span.start < *seam && *seam < span.end)
        {
            return TerminalAdmission::SeamManufactured { seam, span };
        }
        TerminalAdmission::Admit
    }
}

impl TerminalAdmission {
    /// One line per terminal finding the admission would not simply pass. Offsets only — the
    /// suspect's bytes never reach a log. Axis 4: a terminal outcome that cannot say which
    /// concrete case it is would be the blanket rule this replaced.
    fn observe(&self, stage: &'static str) {
        match self {
            Self::Admit => {}
            Self::FallbackIncomplete { span } => tracing::warn!(
                stage,
                clean_span_start = span.start,
                clean_span_end = span.end,
                "safety net fallback left bytes its own audit rows claim it removed"
            ),
            Self::SeamManufactured { seam, span } => tracing::warn!(
                stage,
                seam = seam,
                clean_span_start = span.start,
                clean_span_end = span.end,
                "terminal suspect contains a safety net deletion seam"
            ),
            Self::Unjudgeable { span } => tracing::warn!(
                stage,
                clean_span_start = span.start,
                clean_span_end = span.end,
                "terminal suspect cannot be judged against this document"
            ),
        }
    }
}

/// Which typed fallback reason a suspect denies under, matching `unprotected_suspect_reason`.
fn fallback_reason_for(suspect: &LeakSuspect) -> FallbackReason {
    if matches!(suspect.kind, LeakKind::ClassMismatch { .. }) {
        FallbackReason::OverlapConflict
    } else {
        FallbackReason::ResidualSuspect
    }
}

/// Classify without audit or mutation. Callers validate the manifest for their coordinate phase.
fn unprotected_suspect_reason(
    target: &ProtectionTarget<'_, '_>,
    clean: &CleanText,
    report: &LeakReport,
) -> Option<FallbackReason> {
    report
        .suspects
        .iter()
        .find(|suspect| !suspect_is_already_protected(target, clean, suspect))
        .map(|suspect| {
            if matches!(suspect.kind, LeakKind::ClassMismatch { .. }) {
                FallbackReason::OverlapConflict
            } else {
                FallbackReason::ResidualSuspect
            }
        })
}

/// Like [`unprotected_suspect_reason`], but a sub-word suspect is not a reason to fall back: no
/// stage may act on it. The terminal admission keeps the unfiltered form, so a sub-word overlapping
/// bytes the fallback promised to delete still denies.
fn actionable_suspect_reason(
    target: &ProtectionTarget<'_, '_>,
    clean: &CleanText,
    report: &LeakReport,
) -> Option<FallbackReason> {
    report
        .suspects
        .iter()
        .find(|suspect| {
            !suspect_is_already_protected(target, clean, suspect)
                && !suspect_is_unactionable_subword(&clean.text, suspect)
        })
        .map(fallback_reason_for)
}

/// True when no stage may act on the suspect because gaze already protected those bytes.
///
/// Two ways that happens. The suspect may lie inside a live token, which the primary pass or an
/// earlier resolve minted; acting on it would tokenize a token and break restore. Or it may
/// lie inside a one-way `[REDACTED:<class>]` marker, which is gaze's own output standing where
/// flagged bytes used to be. A net re-flagging a marker is re-flagging the redaction, not the
/// document: `REDACTED` reads as an organization to a NER model, and `name` reads as a name.
fn suspect_is_already_protected(
    target: &ProtectionTarget<'_, '_>,
    clean: &CleanText,
    suspect: &LeakSuspect,
) -> bool {
    suspect_is_inside_live_token(target, clean, suspect)
        || suspect_is_inside_redaction_marker(clean, suspect)
}

/// True when the suspect lies wholly inside one redaction marker this pipeline wrote.
///
/// Containment, not overlap, and the difference is a fail-closed one. An overlap test would
/// excuse a suspect that is merely MALFORMED -- out of bounds, reversed, splitting a character --
/// whenever it happened to touch a marker, and those must stay unjudgeable and deny the document.
/// It would also excuse a suspect straddling a marker and real text, which is a leak: a net that
/// reports `[REDACTED:name] Schmidt` has flagged a surname, and dropping the whole finding because
/// half of it is a marker would ship `Schmidt` raw. A straddling suspect falls through to the
/// ordinary rules instead, exactly as it does for the live-token sibling below.
fn suspect_is_inside_redaction_marker(clean: &CleanText, suspect: &LeakSuspect) -> bool {
    let span = &suspect.span;
    if span.start >= span.end || !is_char_boundary_range(&clean.text, span) {
        return false;
    }
    recorded_redaction_markers(clean)
        .any(|marker| marker.start <= span.start && span.end <= marker.end)
}

/// Clean spans of every `[REDACTED:<class>]` marker this pipeline recorded, ascending.
///
/// Authority comes from the manifest, not from the text: a document whose own content happens to
/// contain the literal `[REDACTED:name]` must not gain protection from having typed it. Each entry
/// is checked against the bytes actually standing there, so only a marker gaze itself wrote and
/// recorded counts. The one place that decides "is this a marker"; every caller asks it.
fn recorded_redaction_markers(clean: &CleanText) -> impl Iterator<Item = Range<usize>> + '_ {
    clean
        .manifest
        .records()
        .iter()
        .filter(|record| {
            (matches!(record.origin, Origin::SafetyNetRedaction { .. })
                || (matches!(record.origin, Origin::Residual { .. })
                    && record.action == Some(Action::Redact)))
                && clean.text.get(record.emitted.clean_span.clone())
                    == Some(redaction_marker(&record.emitted.class).as_str())
        })
        .map(|record| record.emitted.clean_span.clone())
}

/// True when the suspect span lies wholly inside exactly one live token.
///
/// Such a suspect is the net re-flagging text the pipeline already protected. Acting on it would
/// tokenize a token and permanently break restore, so it is audited as a no-op instead.
fn suspect_is_inside_live_token(
    target: &ProtectionTarget<'_, '_>,
    clean: &CleanText,
    suspect: &LeakSuspect,
) -> bool {
    let span = &suspect.span;
    if span.start >= span.end || !is_char_boundary_range(&clean.text, span) {
        return false;
    }
    let mut containing = clean.manifest.iter().filter(|emitted| {
        emitted.clean_span.start <= span.start && span.end <= emitted.clean_span.end
    });
    let Some(emitted) = containing.next() else {
        return false;
    };
    if containing.next().is_some() {
        return false;
    }
    emitted_is_live_token(target, clean, emitted)
}

fn emitted_is_live_token(
    target: &ProtectionTarget<'_, '_>,
    clean: &CleanText,
    emitted: &EmittedTokenSpan,
) -> bool {
    let Some(token) = clean.text.get(emitted.clean_span.clone()) else {
        return false;
    };
    if !target.contains_token(token) {
        return false;
    }
    let Some(restored) = target.restore(token) else {
        return false;
    };
    emitted.raw_span.start < emitted.raw_span.end
        && restored.len() == emitted.raw_span.end - emitted.raw_span.start
}

/// True when the suspect's own coverage claim matches what the manifest actually covers.
///
/// `Uncovered` must touch no emitted token, and `PartialBleed { uncovered }` must name the single
/// gap the manifest leaves inside the suspect span. A suspect that disagrees with the manifest is
/// stale or wrong; resolving it would tokenize across live tokens.
fn suspect_action_span_matches_manifest(clean: &CleanText, suspect: &LeakSuspect) -> bool {
    if suspect.span.start >= suspect.span.end || !is_char_boundary_range(&clean.text, &suspect.span)
    {
        return false;
    }
    match &suspect.kind {
        LeakKind::Uncovered => !clean
            .manifest
            .iter()
            .any(|emitted| ranges_overlap(&emitted.clean_span, &suspect.span)),
        LeakKind::PartialBleed { uncovered } => {
            if uncovered.start >= uncovered.end
                || !is_char_boundary_range(&clean.text, uncovered)
                || uncovered.start < suspect.span.start
                || uncovered.end > suspect.span.end
            {
                return false;
            }
            let mut cursor = suspect.span.start;
            let mut gaps = Vec::new();
            for emitted in clean
                .manifest
                .iter()
                .filter(|emitted| ranges_overlap(&emitted.clean_span, &suspect.span))
            {
                let covered_start = emitted.clean_span.start.max(suspect.span.start);
                let covered_end = emitted.clean_span.end.min(suspect.span.end);
                if cursor < covered_start {
                    gaps.push(cursor..covered_start);
                }
                cursor = cursor.max(covered_end);
            }
            if cursor < suspect.span.end {
                gaps.push(cursor..suspect.span.end);
            }
            gaps.as_slice() == [uncovered.clone()]
        }
        LeakKind::ClassMismatch { .. } => false,
        _ => false,
    }
}

/// Total order over suspects. The pairwise overlap check below is only correct on a sorted list,
/// and the tie-breakers keep audit-row order independent of safety-net iteration order.
fn sort_safety_net_suspects(suspects: &mut [&LeakSuspect]) {
    suspects.sort_by(|left, right| {
        (
            left.span.start,
            left.span.end,
            left.class.to_canonical_str(),
            left.safety_net_id.as_str(),
        )
            .cmp(&(
                right.span.start,
                right.span.end,
                right.class.to_canonical_str(),
                right.safety_net_id.as_str(),
            ))
    });
}

fn clean_to_raw_mapping_error(message: &'static str) -> Error {
    Error::SafetyNet(SafetyNetError::InvalidOutput {
        message: message.to_string(),
    })
}

/// Translate a CLEAN-text span into the ORIGINAL-request byte interval it covers.
///
/// `EmittedTokenSpan::raw_span` is an original-document coordinate by contract: downstream
/// consumers slice the original request bytes with it (`gaze-token-bridge` ingest) and compare
/// it against authorized original-coordinate ranges (`gaze-proxy` residual validation). The
/// safety-net RESOLVE path only ever sees clean coordinates, so it must map them back through
/// the manifest emitted by the primary pass before recording a manifest entry.
///
/// Fails closed when the mapping is ambiguous — a clean boundary that lands strictly inside an
/// already-emitted token has no single original counterpart, and a manifest that is not a
/// monotonic, gap-preserving clean/raw alignment cannot be walked at all.
fn map_clean_span_to_raw(clean: &CleanText, span: &Range<usize>) -> Result<Range<usize>> {
    if span.start >= span.end || !is_char_boundary_range(&clean.text, span) {
        return Err(Error::SafetyNetSpanInvalid {
            start: span.start,
            end: span.end,
            text_len: clean.text.len(),
        });
    }
    if clean.manifest.deleted_raw().len() > 0 {
        return CleanLayout::of(clean)?.map_span(span);
    }
    let start = map_clean_boundary_to_raw(&clean.manifest, span.start)
        .ok_or_else(|| clean_to_raw_mapping_error("clean-to-raw start mapping failed"))?;
    let end = map_clean_boundary_to_raw(&clean.manifest, span.end)
        .ok_or_else(|| clean_to_raw_mapping_error("clean-to-raw end mapping failed"))?;
    if start >= end {
        return Err(clean_to_raw_mapping_error("empty clean-to-raw mapping"));
    }
    Ok(start..end)
}

/// One contiguous stretch of the clean document and the original bytes behind it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Run {
    /// Untokenized text, byte for byte: `clean.len() == raw.len()`.
    Plain {
        clean: Range<usize>,
        raw: Range<usize>,
    },
    /// A manifest entry standing for `raw` — a live token, or a one-way replacement the primary
    /// pass emitted. Indivisible: it is present or it is not.
    Replacement {
        clean: Range<usize>,
        raw: Range<usize>,
    },
    /// Original bytes the fallback deleted. No clean bytes at all, so its clean position is a
    /// single offset — the seam.
    Removed { clean: usize, raw: Range<usize> },
}

impl Run {
    fn spans(&self) -> Option<(&Range<usize>, &Range<usize>)> {
        match self {
            Self::Plain { clean, raw } | Self::Replacement { clean, raw } => Some((clean, raw)),
            Self::Removed { .. } => None,
        }
    }
}

/// Where the clean document sits in original-request coordinates once the fallback has deleted.
///
/// [`map_clean_boundary_to_raw`] infers raw offsets from the manifest alone: it assumes every
/// untokenized clean run stands for an equal-length raw run. A fallback deletion removes clean
/// bytes and no raw bytes, so from the first removed region onwards that assumption is false and
/// the affine mapper fails closed. That arithmetic — not policy — is why the terminal phase could
/// never plan another mutation, and it is the only thing that stood between a terminal report and
/// a reversible answer to it.
///
/// The deletions are recorded in raw coordinates, which nothing a later edit to the clean text
/// can shift, so the layout is rebuilt in raw order and then reconciled against the manifest's own
/// clean spans. A manifest and a deletion ledger that disagree fail closed here rather than
/// mapping a mutation onto the wrong bytes.
#[derive(Debug)]
struct CleanLayout {
    /// Ascending and contiguous in both coordinate systems, covering the whole clean document.
    runs: Vec<Run>,
}

/// Which end of a span a clean boundary is.
///
/// A boundary landing exactly on a seam has two truthful raw images — the byte before the removed
/// range and the byte after it — so the span's own direction picks: a span starts at the first
/// surviving byte after the hole and ends at the last surviving byte before it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Start,
    End,
}

impl CleanLayout {
    fn of(clean: &CleanText) -> Result<Self> {
        let mut holes = Vec::with_capacity(clean.manifest.deleted_raw().len());
        for raw in clean.manifest.deleted_raw() {
            holes.push(
                raw.ok_or_else(|| manifest_integrity_error("undescribed deletion"))?
                    .clone(),
            );
        }
        Self::from_parts(clean.manifest.iter(), holes, clean.text.len())
    }

    /// Lay out a phase snapshot: its projected entries, the ranges already removed when it was
    /// taken, and the clean length it described. The ledger's own integrity checks re-derive raw
    /// spans this way, and they have to see the deletions for the same reason the planners do.
    fn from_parts<'a>(
        entries: impl Iterator<Item = &'a EmittedTokenSpan>,
        mut holes: Vec<Range<usize>>,
        text_len: usize,
    ) -> Result<Self> {
        if holes.iter().any(|hole| hole.start >= hole.end) {
            return Err(manifest_integrity_error("invalid deletion raw span"));
        }
        holes.sort_by_key(|hole| (hole.start, hole.end));
        // A later deletion can re-cover raw bytes an earlier one already removed: a clean span
        // that abuts or contains an existing seam maps onto them. The removed set is the union,
        // so the document has one seam there and not two.
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(holes.len());
        for hole in holes {
            match merged.last_mut() {
                Some(last) if hole.start <= last.end => last.end = last.end.max(hole.end),
                _ => merged.push(hole),
            }
        }

        let mut runs = Vec::new();
        let mut entries = entries.peekable();
        let mut holes = merged.into_iter().peekable();
        let mut clean_cursor = 0usize;
        let mut raw_cursor = 0usize;
        loop {
            let next_entry = entries.peek().map(|entry| entry.raw_span.start);
            let next_hole = holes.peek().map(|hole| hole.start);
            let Some(next) = next_entry.into_iter().chain(next_hole).min() else {
                break;
            };
            // Entries and removed ranges partition the raw document: the redactor swallows every
            // entry its span overlaps, so a survivor can never share a raw byte with a hole.
            if next < raw_cursor || next_entry == next_hole {
                return Err(manifest_integrity_error("overlapping terminal provenance"));
            }
            if next > raw_cursor {
                let len = next - raw_cursor;
                if clean_cursor + len > text_len {
                    return Err(manifest_integrity_error(
                        "deletion ledger overruns clean text",
                    ));
                }
                runs.push(Run::Plain {
                    clean: clean_cursor..clean_cursor + len,
                    raw: raw_cursor..next,
                });
                clean_cursor += len;
                // `raw_cursor` is not advanced here: both arms below set it from their own end.
            }
            if next_entry == Some(next) {
                let entry = entries.next().expect("peeked");
                // The reconciliation: the layout rebuilt from raw order has to land the entry
                // exactly where the manifest says it is.
                if entry.clean_span.start != clean_cursor
                    || entry.clean_span.start >= entry.clean_span.end
                    || entry.raw_span.start >= entry.raw_span.end
                    || entry.clean_span.end > text_len
                {
                    return Err(manifest_integrity_error(
                        "manifest entry contradicts the deletion ledger",
                    ));
                }
                runs.push(Run::Replacement {
                    clean: entry.clean_span.clone(),
                    raw: entry.raw_span.clone(),
                });
                clean_cursor = entry.clean_span.end;
                raw_cursor = entry.raw_span.end;
            } else {
                let hole = holes.next().expect("peeked");
                raw_cursor = hole.end;
                runs.push(Run::Removed {
                    clean: clean_cursor,
                    raw: hole,
                });
            }
        }
        if clean_cursor > text_len {
            return Err(manifest_integrity_error(
                "deletion ledger overruns clean text",
            ));
        }
        if clean_cursor < text_len {
            let len = text_len - clean_cursor;
            runs.push(Run::Plain {
                clean: clean_cursor..text_len,
                raw: raw_cursor..raw_cursor + len,
            });
        }
        Ok(Self { runs })
    }

    /// Clean offsets where the fallback removed bytes, ascending.
    fn seams(&self) -> impl Iterator<Item = usize> + '_ {
        self.runs.iter().filter_map(|run| match run {
            Run::Removed { clean, .. } => Some(*clean),
            _ => None,
        })
    }

    fn boundary(&self, offset: usize, side: Side) -> Option<usize> {
        // A run that ENDS at the offset never answers on its own: a seam may sit at that same
        // clean offset, and the seam is what makes the answer ambiguous. Carrying the running
        // raw end and letting the loop reach the next run is what keeps the two apart.
        let mut ended_at = Some(0usize);
        for run in &self.runs {
            match run {
                // Zero clean bytes, so a boundary here has two truthful answers and the side
                // decides which one this span means.
                Run::Removed { clean, raw } => {
                    if *clean == offset {
                        return Some(match side {
                            Side::Start => raw.end,
                            Side::End => raw.start,
                        });
                    }
                    ended_at = Some(raw.end);
                }
                Run::Plain { clean, raw } => {
                    if offset < clean.start {
                        return None;
                    }
                    if offset < clean.end {
                        return Some(raw.start + (offset - clean.start));
                    }
                    ended_at = Some(raw.end);
                }
                Run::Replacement { clean, raw } => {
                    if offset == clean.start {
                        return Some(raw.start);
                    }
                    // Strictly inside a replacement there is no answer: the token's bytes are
                    // not the document's bytes.
                    if offset < clean.end {
                        return None;
                    }
                    ended_at = Some(raw.end);
                }
            }
        }
        ended_at
    }

    /// Clean span standing for `raw`, when one contiguous run of plain surviving text covers it.
    ///
    /// `None` means those original bytes are no longer a contiguous, untokenized, undeleted run
    /// of the output — they were deleted, tokenized, or split by a seam. Callers fail closed on
    /// it rather than guessing which of those happened.
    fn plain_clean_span_of_raw(&self, raw: &Range<usize>) -> Option<Range<usize>> {
        self.runs.iter().find_map(|run| match run {
            Run::Plain {
                clean,
                raw: covered,
            } if covered.start <= raw.start && raw.end <= covered.end => Some(
                clean.start + (raw.start - covered.start)..clean.start + (raw.end - covered.start),
            ),
            _ => None,
        })
    }

    fn map_span(&self, span: &Range<usize>) -> Result<Range<usize>> {
        let start = self
            .boundary(span.start, Side::Start)
            .ok_or_else(|| clean_to_raw_mapping_error("clean-to-raw start mapping failed"))?;
        let end = self
            .boundary(span.end, Side::End)
            .ok_or_else(|| clean_to_raw_mapping_error("clean-to-raw end mapping failed"))?;
        if start >= end {
            return Err(clean_to_raw_mapping_error("empty clean-to-raw mapping"));
        }
        Ok(start..end)
    }
}

/// Map a single clean-text byte boundary to its original-request byte boundary.
///
/// Walks the manifest in clean order, carrying a clean cursor and a raw cursor: untokenized
/// runs advance both by the same amount, and each emitted token jumps them to its own
/// clean/raw ends. Returns `None` (caller fails closed) when the offset falls strictly inside
/// an emitted token, or when the manifest is not monotonic / not gap-preserving.
fn map_clean_boundary_to_raw<'a>(
    manifest: impl IntoIterator<Item = &'a EmittedTokenSpan>,
    offset: usize,
) -> Option<usize> {
    let mut clean_cursor = 0usize;
    let mut raw_cursor = 0usize;
    for emitted in manifest {
        if emitted.clean_span.start < clean_cursor
            || emitted.raw_span.start < raw_cursor
            || emitted.clean_span.start - clean_cursor != emitted.raw_span.start - raw_cursor
        {
            return None;
        }
        if offset < emitted.clean_span.start {
            return raw_cursor.checked_add(offset.checked_sub(clean_cursor)?);
        }
        if offset == emitted.clean_span.start {
            return Some(emitted.raw_span.start);
        }
        if offset < emitted.clean_span.end {
            return None;
        }
        if offset == emitted.clean_span.end {
            return Some(emitted.raw_span.end);
        }
        clean_cursor = emitted.clean_span.end;
        raw_cursor = emitted.raw_span.end;
    }
    raw_cursor.checked_add(offset.checked_sub(clean_cursor)?)
}

fn is_char_boundary_range(text: &str, span: &Range<usize>) -> bool {
    span.start <= span.end
        && span.end <= text.len()
        && text.is_char_boundary(span.start)
        && text.is_char_boundary(span.end)
}

fn round_span_outward_to_char_boundaries(text: &str, span: Range<usize>) -> Result<Range<usize>> {
    if span.start > span.end || span.end > text.len() {
        return Err(Error::SafetyNetSpanInvalid {
            start: span.start,
            end: span.end,
            text_len: text.len(),
        });
    }

    let mut start = span.start;
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }

    let mut end = span.end;
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }

    if !is_char_boundary_range(text, &(start..end)) {
        return Err(Error::SafetyNetSpanInvalid {
            start: span.start,
            end: span.end,
            text_len: text.len(),
        });
    }

    Ok(start..end)
}

fn expand_span_to_overlapping_manifest_entries(
    clean: &CleanText,
    span: Range<usize>,
) -> Range<usize> {
    let mut expanded = span;
    loop {
        let mut changed = false;
        for existing in &clean.manifest {
            if ranges_overlap(&existing.clean_span, &expanded) {
                let start = expanded.start.min(existing.clean_span.start);
                let end = expanded.end.max(existing.clean_span.end);
                changed |= start != expanded.start || end != expanded.end;
                expanded = start..end;
            }
        }
        if !changed {
            return expanded;
        }
    }
}

/// Normalize planned deletions into ascending, disjoint regions.
///
/// Reverse-applying spans frozen against an unmutated document is sound only while they are
/// ascending AND disjoint. Neither is guaranteed on the way in: `redaction_suspects` sorts by the
/// PRE-expansion start, and `expand_span_to_overlapping_manifest_entries` only ever moves a start
/// left, so two suspects widened onto the same emitted token can arrive overlapping — and out of
/// order. Applying that plan set right-to-left indexes a frozen span into a document a previous
/// deletion already shrank, which is the shape that panicked `String::replace_range` in
/// production.
///
/// Merging is not a policy choice about which suspect wins. Redaction only ever removes bytes, so
/// the result of applying overlapping deletions IS their union: the merged region deletes exactly
/// what a correct sequential application would have deleted, never less. Each region keeps every
/// contributing suspect so audit rows and protection-trace source ids stay complete.
///
/// The merged raw span is the union of the contributing raw spans, which is exactly the mapping of
/// the merged clean span: `map_clean_boundary_to_raw` is monotonic, so the lowest contributing raw
/// start belongs to the lowest clean start and likewise for the ends. Raw coordinates therefore
/// still describe the UNMUTATED original request, preserving the protection-trace contract.
fn merge_overlapping_redaction_plans(
    mut plans: Vec<PlannedSafetyNetRedaction<'_>>,
) -> Vec<PlannedSafetyNetRedaction<'_>> {
    plans.sort_by(|left, right| {
        (left.clean_span.start, left.clean_span.end)
            .cmp(&(right.clean_span.start, right.clean_span.end))
    });
    let mut merged: Vec<PlannedSafetyNetRedaction<'_>> = Vec::with_capacity(plans.len());
    for plan in plans {
        match merged.last_mut() {
            // Sorted by start, so a start before the running region's end is exactly an overlap.
            // Comparing against the running end rather than the previous plan's end is what makes
            // a chain of pairwise overlaps collapse into one region in a single pass.
            Some(region) if plan.clean_span.start < region.clean_span.end => {
                region.clean_span.end = region.clean_span.end.max(plan.clean_span.end);
                region.raw_span.start = region.raw_span.start.min(plan.raw_span.start);
                region.raw_span.end = region.raw_span.end.max(plan.raw_span.end);
                region.suspects.extend(plan.suspects);
                region.suspect_raw_spans.extend(plan.suspect_raw_spans);
            }
            _ => merged.push(plan),
        }
    }
    merged
}

fn ranges_overlap(left: &Range<usize>, right: &Range<usize>) -> bool {
    left.start < right.end && right.start < left.end
}

fn validate_capitals_gate_locales(locale_chain: &[crate::LocaleTag]) -> Result<()> {
    for locale in locale_chain {
        if !capital_case_locale_supported(locale) {
            return Err(Error::UnsupportedCapitalHeuristicLocale {
                locale: locale.as_str().to_string(),
            });
        }
    }
    Ok(())
}

fn capital_case_locale_supported(locale: &crate::LocaleTag) -> bool {
    matches!(
        locale,
        crate::LocaleTag::Global
            | crate::LocaleTag::DeDe
            | crate::LocaleTag::DeAt
            | crate::LocaleTag::DeCh
            | crate::LocaleTag::EnUs
            | crate::LocaleTag::EnGb
            | crate::LocaleTag::EnIe
            | crate::LocaleTag::EnAu
            | crate::LocaleTag::EnCa
    )
}

fn is_numeric_heavy(text: &str) -> bool {
    let digits = text.chars().filter(|ch| ch.is_ascii_digit()).count();
    let letters = text.chars().filter(|ch| ch.is_alphabetic()).count();
    digits >= 6 && digits > letters.saturating_mul(2)
}

// This heuristic is only recall-preserving for locales with capital-case name
// conventions (currently English and German). Arabic, CJK, and other scripts
// must fail closed through `validate_capitals_gate_locales`.
fn has_non_sentence_start_capital(text: &str) -> bool {
    let mut sentence_start = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if ch.is_uppercase() && !sentence_start {
            return true;
        }
        sentence_start = matches!(ch, '.' | '!' | '?');
    }
    false
}

fn has_residual_gold_shape(text: &str) -> bool {
    text.contains('@') || is_numeric_heavy(text)
}

fn replace_clean_span(
    clean: &mut CleanText,
    span: Range<usize>,
    replacement: &str,
    emitted: Option<Occurrence>,
) {
    clean.text.replace_range(span.clone(), replacement);
    clean.manifest.replace(&span, replacement.len(), emitted);
}

/// Prove a planned span still fits the LIVE document before applying it.
///
/// `replace_clean_span` delegates to `String::replace_range`, which PANICS on a span past the end
/// of the text or off a char boundary. Both safety-net passes plan their spans against a document
/// snapshot and apply them afterwards, so a planning mistake reaches this call as a stale span. A
/// panic is never an acceptable outcome there: a document the runtime cannot redact must surface
/// the closed `Error::SafetyNetSpanInvalid` its callers already handle, exactly as
/// `round_span_outward_to_char_boundaries` does at plan time.
///
/// Unreachable as the passes stand — resolve proves its plans pairwise-disjoint before applying,
/// and redact merges overlapping plans into ascending disjoint regions — which is why
/// `replace_clean_span_checked_refuses_a_span_past_the_live_text` drives it directly rather than
/// leaving it unfalsifiable. It is the floor that keeps a future planning change from degrading
/// back into a panic instead of a typed error.
fn replace_clean_span_checked(
    clean: &mut CleanText,
    span: Range<usize>,
    replacement: &str,
    emitted: Option<Occurrence>,
) -> Result<()> {
    if !is_char_boundary_range(&clean.text, &span) {
        return Err(Error::SafetyNetSpanInvalid {
            start: span.start,
            end: span.end,
            text_len: clean.text.len(),
        });
    }
    replace_clean_span(clean, span, replacement, emitted);
    Ok(())
}

/// Builder for [`Pipeline`].
///
/// Obtain via [`Pipeline::builder()`]. Chain `.recognizer()`, `.rule()`, optionally
/// `.redaction_logger()` / `.register_safety_net()`, then call `.build()`.
///
/// For bundled defaults (core rulepack + locale-aware recognizers without manual wiring), use
/// `gaze_assembly::CorePipelineConfig` instead.
#[derive(Default)]
pub struct PipelineBuilder {
    registry: crate::RecognizerRegistryBuilder,
    legacy_detector_count: usize,
    redaction_loggers: Vec<Arc<dyn RedactionLogger>>,
    safety_nets: Vec<Arc<dyn SafetyNet>>,
    #[cfg(feature = "bundled-recognizers")]
    safety_net_registry: Option<Arc<LocaleAwareModelRegistry>>,
    optimization_config: PipelineOptimizationConfig,
    restore_boundary_dlp_audit: bool,
    rules: Vec<crate::rule::RuleEntry>,
    caller_fields: CallerFields,
    outcomes: crate::policy::OutcomesPolicy,
}

impl PipelineBuilder {
    /// Apply these `[outcomes]` dispositions to typed candidate outcomes.
    pub fn outcomes(mut self, outcomes: crate::policy::OutcomesPolicy) -> Self {
        self.outcomes = outcomes;
        self
    }

    /// Locate these caller-declared fields in every cleaned text document.
    pub fn caller_fields(mut self, fields: CallerFields) -> Self {
        self.caller_fields = fields;
        self
    }

    pub fn detector<D>(mut self, detector: D) -> Self
    where
        D: Detector + 'static,
    {
        let id = if self.legacy_detector_count == 0 {
            "legacy-detector".to_string()
        } else {
            format!("legacy-detector/{}", self.legacy_detector_count)
        };
        self.legacy_detector_count += 1;
        self.registry = self
            .registry
            .register(DetectorRecognizer::new(detector, id));
        self
    }

    pub fn recognizer<R>(mut self, recognizer: R) -> Self
    where
        R: Recognizer + 'static,
    {
        self.registry = self.registry.register(recognizer);
        self
    }

    /// Register an already-loaded recognizer without reloading its model or weights.
    pub fn recognizer_arc(mut self, recognizer: Arc<dyn Recognizer>) -> Self {
        self.registry = self.registry.register_arc(recognizer);
        self
    }

    /// Registers a recognizer and its optional collision declaration together.
    pub fn recognizer_with_membership<R>(
        mut self,
        recognizer: R,
        membership: Option<CollisionMembership>,
    ) -> Self
    where
        R: Recognizer + 'static,
    {
        self.registry = self
            .registry
            .register_with_membership(recognizer, membership);
        self
    }

    pub fn register_collision(
        mut self,
        recognizer_id: impl Into<String>,
        membership: CollisionMembership,
    ) -> Self {
        self.registry = self.registry.register_collision(recognizer_id, membership);
        self
    }

    pub fn register_anchor_cue_bundle(
        mut self,
        locale: crate::LocaleTag,
        anchor_key: impl Into<String>,
        names: Vec<String>,
        window_chars: Option<u16>,
    ) -> Self {
        self.registry =
            self.registry
                .register_anchor_cue_bundle(locale, anchor_key, names, window_chars);
        self
    }

    /// Registers the street words of `locale` that let a NER location span
    /// license the house number beside it. Without a lexicon no house number
    /// is ever tokenized by this path.
    pub fn register_street_lexicon(
        mut self,
        locale: crate::LocaleTag,
        order: crate::StreetNumberOrder,
        names: Vec<String>,
    ) -> Self {
        self.registry = self.registry.register_street_lexicon(locale, order, names);
        self
    }

    /// Registers the address words of `locale` (unit designators, state codes,
    /// military post offices) that let an address winner grow over the pieces
    /// written beside it. Without them no address block grows.
    pub fn register_address_vocabulary(
        mut self,
        locale: crate::LocaleTag,
        vocabulary: crate::AddressVocabulary,
        names: Vec<String>,
    ) -> Self {
        self.registry = self
            .registry
            .register_address_vocabulary(locale, vocabulary, names);
        self
    }

    pub fn rule<R>(mut self, rule: R) -> Self
    where
        R: Rule + 'static,
    {
        self.rules.push(crate::rule::RuleEntry::new(rule));
        self
    }

    pub fn redaction_logger<L>(mut self, logger: L) -> Self
    where
        L: RedactionLogger + 'static,
    {
        self.redaction_loggers.push(Arc::new(logger));
        self
    }

    pub fn register_safety_net<N>(mut self, safety_net: N) -> Self
    where
        N: SafetyNet + 'static,
    {
        self.safety_nets.push(Arc::new(safety_net));
        self
    }

    pub fn pipeline_optimizations(mut self, config: PipelineOptimizationConfig) -> Self {
        self.optimization_config = config;
        self
    }

    pub fn enable_restore_boundary_dlp_audit(mut self) -> Self {
        self.restore_boundary_dlp_audit = true;
        self
    }

    pub fn enable_skip_class_gating(mut self) -> Self {
        self.optimization_config.skip_class_gating = true;
        self
    }

    pub fn enable_capitals_heuristic_gate(mut self) -> Self {
        self.optimization_config.capitals_heuristic_gate = true;
        self
    }

    /// Compatibility option. Complete inputs are always rescanned; no prefixes are retained.
    pub fn enable_prefix_cache(mut self) -> Self {
        self.optimization_config.prefix_cache = true;
        self
    }

    pub fn enable_length_bucketing(mut self) -> Self {
        self.optimization_config.length_bucketing = true;
        self
    }

    #[cfg(feature = "bundled-recognizers")]
    pub fn register_safety_net_registry(mut self, registry: LocaleAwareModelRegistry) -> Self {
        self.safety_net_registry = Some(Arc::new(registry));
        self
    }

    pub fn build(self) -> Result<Pipeline> {
        Ok(Pipeline {
            registry: Arc::new(self.registry.try_build()?),
            redaction_loggers: self.redaction_loggers,
            safety_nets: self.safety_nets,
            #[cfg(feature = "bundled-recognizers")]
            safety_net_registry: self.safety_net_registry,
            optimization_config: self.optimization_config,
            restore_boundary_dlp_audit: self.restore_boundary_dlp_audit,
            rules: self.rules,
            residual_coverage: true,
            caller_fields: self.caller_fields,
            outcomes: self.outcomes,
        })
    }
}

/// Remove bytes already protected by this session before policy or fallback sees a finding.
/// A straddling finding becomes one finding for each exposed gap, preserving its provenance.
fn clip_suspects_to_placeholders(
    suspects: Vec<LeakSuspect>,
    clean_text: &str,
    manifest: &Manifest,
    is_owned: impl Fn(&str, Option<usize>) -> bool,
) -> Vec<LeakSuspect> {
    let mut placeholders = manifest
        .spans
        .iter()
        .filter(|emitted| {
            clean_text
                .get(emitted.clean_span.clone())
                .is_some_and(|token| {
                    emitted
                        .raw_span
                        .end
                        .checked_sub(emitted.raw_span.start)
                        .filter(|length| *length > 0)
                        .is_some_and(|length| is_owned(token, Some(length)))
                })
        })
        .map(|emitted| emitted.clean_span.clone())
        .collect::<Vec<_>>();
    placeholders.extend(
        crate::token_shape::pattern()
            .find_iter(clean_text)
            .filter(|matched| is_owned(matched.as_str(), None))
            .map(|matched| matched.range()),
    );
    placeholders.sort_by_key(|span| (span.start, span.end));

    let mut clipped = Vec::new();
    for suspect in suspects {
        if suspect.span.start >= suspect.span.end || clean_text.get(suspect.span.clone()).is_none()
        {
            // Invalid output must retain the established fail-closed path.
            clipped.push(suspect);
            continue;
        }
        let overlaps = placeholders
            .iter()
            .any(|token| token.start < suspect.span.end && suspect.span.start < token.end);
        if !overlaps {
            clipped.push(suspect);
            continue;
        }
        let mut cursor = suspect.span.start;
        for token in &placeholders {
            if token.end <= cursor {
                continue;
            }
            if token.start >= suspect.span.end {
                break;
            }
            if cursor < token.start {
                let gap = cursor..token.start.min(suspect.span.end);
                if let Some(kind) = manifest.diff_against(&gap, &suspect.class) {
                    let mut fragment = suspect.clone();
                    fragment.span = gap;
                    fragment.kind = kind;
                    clipped.push(fragment);
                }
            }
            cursor = cursor.max(token.end);
            if cursor >= suspect.span.end {
                break;
            }
        }
        if cursor < suspect.span.end {
            let gap = cursor..suspect.span.end;
            if let Some(kind) = manifest.diff_against(&gap, &suspect.class) {
                let mut fragment = suspect;
                fragment.span = gap;
                fragment.kind = kind;
                clipped.push(fragment);
            }
        }
    }
    clipped
}

#[cfg(test)]
mod placeholder_clip_tests {
    use super::*;

    #[test]
    fn drops_contained_and_splits_straddling_suspects_without_touching_literals() {
        let token = "<deadbeef:Email_1>";
        let text = format!("Dr. {token} Schmidt <cafefeed:Name_9>");
        let start = text.find(token).unwrap();
        let end = start + token.len();
        let manifest = Manifest::from_spans(vec![EmittedTokenSpan::new(
            start..end,
            0..21,
            PiiClass::Email,
        )]);
        let suspect = |span: Range<usize>| {
            LeakSuspect::new(
                span,
                PiiClass::Name,
                "fixture",
                Some(0.87),
                LeakKind::Uncovered,
                "NAME",
                None,
            )
        };
        let rows = clip_suspects_to_placeholders(
            vec![
                suspect(start + 1..end - 1),
                suspect(0..end + " Schmidt".len()),
                suspect(text.find("<cafefeed").unwrap()..text.len()),
            ],
            &text,
            &manifest,
            |candidate, _| candidate == token,
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].span, 0..start);
        assert_eq!(rows[1].span, end..end + " Schmidt".len());
        assert_eq!(rows[2].span, text.find("<cafefeed").unwrap()..text.len());
        assert!(rows.iter().all(|row| row.score == Some(0.87)));
    }
}

#[cfg(feature = "bundled-recognizers")]
fn model_span_to_suspect(
    span: ModelSpan,
    backend_name: &str,
    manifest: &Manifest,
    field_path: Option<&str>,
) -> Option<LeakSuspect> {
    let kind = manifest.diff_against(&span.byte_range, &span.class)?;
    Some(LeakSuspect::new(
        span.byte_range,
        span.class.clone(),
        backend_name,
        span.confidence,
        kind,
        // Stored in audit rows and matched by `gaze audit --raw-label`: keep the
        // historical spelling, `Custom("phone")`, not the variant's Debug form.
        span.class.legacy_debug_label(),
        field_path.map(str::to_string),
    ))
}

#[cfg(feature = "bundled-recognizers")]
fn resolve_safety_net_models<'a>(
    registry: &'a LocaleAwareModelRegistry,
    locale_chain: &[crate::LocaleTag],
    mandatory: bool,
) -> Result<Vec<(&'a dyn gaze_recognizers::LocaleAwareModel, crate::LocaleTag)>> {
    let locales = if locale_chain.is_empty() {
        &[crate::LocaleTag::Global]
    } else if mandatory {
        locale_chain
    } else {
        &locale_chain[..1]
    };
    let mut selected: Vec<(&dyn gaze_recognizers::LocaleAwareModel, crate::LocaleTag)> = Vec::new();
    for locale in locales {
        let models = registry
            .resolve(locale, ModelStage::Pass3SafetyNet)
            .map_err(|error| {
                if mandatory
                    && matches!(
                        error,
                        ModelError::NoLocaleModelCoverage { .. }
                            | ModelError::LocaleNotSupported(_)
                    )
                {
                    Error::Protection(ProtectionError::UnsupportedCoverage)
                } else {
                    Error::SafetyNet(model_error_to_safety_net_error(error))
                }
            })?;
        if mandatory && models.is_empty() {
            return Err(ProtectionError::UnsupportedCoverage.into());
        }
        for model in models {
            // Names need not be unique. Keep each backend once, with its first matching locale.
            if !selected
                .iter()
                .any(|(existing, _)| std::ptr::eq(*existing, model))
            {
                selected.push((model, locale.clone()));
            }
        }
    }
    Ok(selected)
}

#[cfg(feature = "bundled-recognizers")]
fn model_error_to_safety_net_error(error: ModelError) -> SafetyNetError {
    match error {
        ModelError::NoLocaleModelCoverage { .. } | ModelError::LocaleNotSupported(_) => {
            SafetyNetError::Unavailable {
                reason: error.to_string(),
            }
        }
        ModelError::IntegrityMismatch => SafetyNetError::ModelIntegrityMismatch {
            expected: "locale-aware registry".to_string(),
            actual: "backend integrity mismatch".to_string(),
        },
        ModelError::InitFailed(reason) => SafetyNetError::ModelUnavailable { reason },
        ModelError::InferenceFailed(message) | ModelError::Internal(message) => {
            SafetyNetError::Runtime { message }
        }
    }
}

/// What a [`walk_structured_value`] traversal does at each leaf.
///
/// The three ops are deliberately asymmetric, and each asymmetry is contractual rather than
/// accidental:
///
/// - **Empty strings.** Both safety-net ops skip them: an empty leaf cannot carry a suspect, and
///   handing `""` to a subprocess backend is pure cost. `Pseudonymize` does not skip — every
///   string leaf goes through the primary pipeline.
/// - **Scalars** (`null`, `true`, `7`). `Pseudonymize` passes them through untouched; there is
///   nothing in a scalar for the deterministic detectors to tokenize. Both safety-net ops
///   stringify and scan them, because a net can flag a numeric leaf that never reaches the text
///   detectors. `null` stringifies to nothing and is skipped by all three
///   ([`Value::scalar_to_safety_net_string`]).
/// - **Rebuilding.** [`Self::ScanOnly`] reads the document and produces no replacement; the other
///   two rebuild it. See [`Self::rebuilds`].
///
/// There is no enforcing op. The structured entry point rejects an enforcing
/// [`SafetyNetDecision`] with [`Error::UnsupportedSafetyNetModeForStructured`] before any
/// traversal starts, so a leaf never has to decide whether to act on a suspect.
#[derive(Debug, Clone, Copy)]
enum LeafOp {
    /// Tokenize each string leaf through the primary pipeline. No safety net runs.
    Pseudonymize,
    /// Tokenize each string leaf, then run the safety nets over the tokenized text and accumulate
    /// the per-field reports. The decision is carried only so `run_safety_nets` can apply its
    /// observer-only skip gating; it is always an `Observe` decision here.
    CleanAndScan(SafetyNetDecision),
    /// Run the safety nets over each leaf as-is, with no manifest and no mutation.
    ScanOnly,
}

impl LeafOp {
    /// Whether the traversal produces a replacement document. `ScanOnly` reads without rebuilding,
    /// so its walk returns `None` at every level and allocates no copy of the caller's document.
    fn rebuilds(self) -> bool {
        !matches!(self, LeafOp::ScanOnly)
    }

    /// The root field path reported for a top-level key.
    ///
    /// `ScanOnly` reports a bare key (`profile.email`) where the two cleaning ops report a
    /// JSONPath-style root (`$.profile.email`). That is a pre-existing divergence between
    /// `Pipeline::scan_safety_nets_structured` and `Pipeline::clean_with_safety_net*`, surfaced
    /// by folding the three walkers into one. It is preserved rather than silently unified
    /// because `field_path` is adopter-visible telemetry that lands in the audit log; changing it
    /// is a separate, announced change.
    fn root_path(self, key: &str) -> String {
        match self {
            LeafOp::ScanOnly => key.to_string(),
            LeafOp::Pseudonymize | LeafOp::CleanAndScan(_) => format!("$.{key}"),
        }
    }

    /// The decision handed to `run_safety_nets` for this op.
    fn decision(self) -> SafetyNetDecision {
        match self {
            LeafOp::CleanAndScan(decision) => decision,
            LeafOp::Pseudonymize | LeafOp::ScanOnly => SafetyNetDecision::Observe { strict: true },
        }
    }
}

/// Walks every field of a structured document under one [`LeafOp`].
///
/// Returns the rebuilt document, or an empty map when the op does not rebuild.
#[allow(clippy::too_many_arguments)]
fn walk_structured(
    pipeline: &Pipeline,
    target: &mut ProtectionTarget<'_, '_>,
    fields: &BTreeMap<String, Value>,
    locale_chain: &[crate::LocaleTag],
    dictionaries: &DictionaryBundle,
    report: &mut LeakReport,
    op: LeafOp,
) -> Result<BTreeMap<String, Value>> {
    let mut clean = BTreeMap::new();
    for (key, value) in fields {
        let path = op.root_path(key);
        // A field error aborts the whole document rather than yielding a partially protected
        // one: the caller asked for a protected document, not a best-effort one.
        if let Some(value) = walk_structured_value(
            pipeline,
            target,
            value,
            key,
            &path,
            locale_chain,
            dictionaries,
            report,
            op,
        )? {
            clean.insert(key.clone(), value);
        }
    }
    Ok(clean)
}

/// Walks one structured value under `op`.
///
/// `report` is only written by the safety-net ops; [`LeafOp::Pseudonymize`] ignores it. Keeping it
/// a separate parameter rather than a field on the op keeps `LeafOp` `Copy` through the recursion.
#[allow(clippy::too_many_arguments)]
fn walk_structured_value(
    pipeline: &Pipeline,
    target: &mut ProtectionTarget<'_, '_>,
    value: &Value,
    field_name: &str,
    field_path: &str,
    locale_chain: &[crate::LocaleTag],
    dictionaries: &DictionaryBundle,
    report: &mut LeakReport,
    op: LeafOp,
) -> Result<Option<Value>> {
    match value {
        Value::String(text) => match op {
            LeafOp::Pseudonymize => Ok(Some(Value::String(pipeline.pseudonymize_text(
                target,
                text,
                Some(field_name),
                DocumentKind::Structured,
                locale_chain,
                dictionaries,
            )?))),
            LeafOp::CleanAndScan(decision) => {
                if text.is_empty() {
                    return Ok(Some(Value::String(String::new())));
                }
                let clean = pipeline.redact_text_with_manifest(
                    target,
                    text,
                    Some(field_name),
                    DocumentKind::Structured,
                    locale_chain,
                    dictionaries,
                )?;
                // For RawDocument::Structured, locale gating uses the session-level
                // locale chain across all fields; fields have no locale annotations.
                let field_report = pipeline.run_safety_nets_in_context(
                    target,
                    &clean.text,
                    clean.manifest.projection(),
                    DocumentKind::Structured,
                    locale_chain,
                    Some(field_path),
                    decision,
                    dictionaries,
                    SafetyNetExecution::Legacy,
                )?;
                report.extend(field_report.report);
                Ok(Some(Value::String(clean.text)))
            }
            LeafOp::ScanOnly => {
                if !text.is_empty() {
                    let field_report = pipeline.run_safety_nets_in_context(
                        target,
                        text,
                        &Manifest::default(),
                        DocumentKind::Structured,
                        locale_chain,
                        Some(field_path),
                        op.decision(),
                        dictionaries,
                        SafetyNetExecution::Legacy,
                    )?;
                    report.extend(field_report.report);
                }
                Ok(None)
            }
        },
        Value::Array(values) => {
            let mut clean = Vec::new();
            for (idx, child) in values.iter().enumerate() {
                // An index is not a field name, so array elements keep the parent's.
                if let Some(child) = walk_structured_value(
                    pipeline,
                    target,
                    child,
                    field_name,
                    &format!("{field_path}[{idx}]"),
                    locale_chain,
                    dictionaries,
                    report,
                    op,
                )? {
                    clean.push(child);
                }
            }
            Ok(op.rebuilds().then_some(Value::Array(clean)))
        }
        Value::Object(fields) => {
            let mut clean = BTreeMap::new();
            for (key, child) in fields {
                if let Some(child) = walk_structured_value(
                    pipeline,
                    target,
                    child,
                    key,
                    &format!("{field_path}.{key}"),
                    locale_chain,
                    dictionaries,
                    report,
                    op,
                )? {
                    clean.insert(key.clone(), child);
                }
            }
            Ok(op.rebuilds().then_some(Value::Object(clean)))
        }
        Value::Null | Value::Bool(_) | Value::I64(_) => {
            if !matches!(op, LeafOp::Pseudonymize) {
                if let Some(scalar) = value.scalar_to_safety_net_string() {
                    let field_report = pipeline.run_safety_nets_in_context(
                        target,
                        &scalar,
                        &Manifest::default(),
                        DocumentKind::Structured,
                        locale_chain,
                        Some(field_path),
                        op.decision(),
                        dictionaries,
                        SafetyNetExecution::Legacy,
                    )?;
                    report.extend(field_report.report);
                }
            }
            Ok(op.rebuilds().then(|| value.clone()))
        }
        // Fail closed on a value variant this build does not model. Widening this arm would let
        // an unmodelled leaf pass through unprotected.
        _ => Err(Error::UnsupportedValueVariant),
    }
}

fn translate_candidate(candidate: Candidate, spans: &[(usize, usize)]) -> Option<Candidate> {
    crate::normalize::raw_range(candidate.span.clone(), spans).map(|span| candidate.with_span(span))
}

fn translate_vetoed_candidate(
    vetoed: crate::validator_veto::VetoedCandidate,
    spans: &[(usize, usize)],
) -> Option<crate::validator_veto::VetoedCandidate> {
    translate_candidate(vetoed.candidate, spans).map(|candidate| {
        crate::validator_veto::VetoedCandidate {
            candidate,
            reason: vetoed.reason,
        }
    })
}

/// House-number candidates licensed by winning NER street spans.
///
/// Reads the settled selections in normalized coordinates. A selection licenses
/// a number only when a NER `Location` or `Organization` candidate is one of its
/// members and the locale lexicon confirms the whole span is a street. Organization
/// spans additionally require an unambiguous ending, so English `-ing` words do
/// not qualify as German `Ring` streets. Members are
/// the winner's own evidence, never the losers it beat, so a street that lost to
/// or sits inside another class licenses nothing. The number becomes its own
/// candidate with its own recognizer id, tracing `ner` as its evidence.
fn street_corroborated_house_numbers(
    evidence: &occurrence::Segment,
    text: &str,
    registry: &RecognizerRegistry,
    locale_chain: &[crate::LocaleTag],
) -> Vec<Candidate> {
    let lexicon = registry.street_lexicon();
    if lexicon.is_empty() {
        return Vec::new();
    }
    let selection_span = |selection: &occurrence::Selection| {
        let spans = selection
            .members
            .iter()
            .map(|&id| &evidence.originals[id].span);
        let start = spans.clone().map(|span| span.start).min()?;
        let end = spans.map(|span| span.end).max()?;
        Some(start..end)
    };
    let claimed = evidence
        .selections
        .iter()
        .filter_map(selection_span)
        .collect::<Vec<_>>();
    let mut found: Vec<Candidate> = Vec::new();
    for selection in &evidence.selections {
        let Some(ner) = selection
            .members
            .iter()
            .map(|&id| &evidence.originals[id])
            .find(|c| {
                c.recognizer_id == crate::NER_RECOGNIZER_ID
                    && matches!(
                        c.class,
                        crate::PiiClass::Location | crate::PiiClass::Organization
                    )
            })
        else {
            continue;
        };
        let Some(street) = selection_span(selection) else {
            continue;
        };
        if ner.class == crate::PiiClass::Organization
            && lexicon
                .unambiguous_street_order(&text[street.clone()], locale_chain)
                .is_none()
        {
            continue;
        }
        for number in lexicon.house_numbers(text, street, locale_chain) {
            let overlaps = |span: &Range<usize>| span.start < number.end && number.start < span.end;
            if claimed.iter().any(overlaps) || found.iter().any(|c| overlaps(&c.span)) {
                continue;
            }
            let mut candidate = Candidate::new(
                number,
                crate::PiiClass::Location,
                crate::HOUSE_NUMBER_RECOGNIZER_ID,
                ner.score,
                ner.priority,
                None,
                ner.token_family.clone(),
                crate::HOUSE_NUMBER_RECOGNIZER_ID,
                ConflictTier::None,
                Vec::new(),
            );
            candidate
                .source_recognizer_ids
                .push(crate::NER_RECOGNIZER_ID.to_string());
            // Licensed by a NER street span, so it carries no more certainty than NER: a house
            // number must never be swept to every other copy of `17`.
            found.push(candidate.with_evidence(crate::EvidenceKind::Learned));
        }
    }
    found
}

/// Whether a settled selection is an address winner that may grow a block.
fn is_address_anchor(class: &crate::PiiClass) -> bool {
    matches!(class, crate::PiiClass::Location)
        || matches!(
            class.legacy_custom_name().as_deref(),
            Some("postal_code" | "building_number")
        )
}

/// What an address winner is for growth. Equality, not a variant pattern, so a
/// hand-built `Custom("postal_code")` is a postcode too.
fn address_anchor_kind(
    class: &crate::PiiClass,
    value: &str,
    registry: &RecognizerRegistry,
    locale_chain: &[crate::LocaleTag],
) -> crate::address_block::AnchorKind {
    if *class == crate::PiiClass::PostalCode {
        crate::address_block::AnchorKind::Postcode
    } else if let Some(order) = registry
        .street_lexicon()
        .unambiguous_street_order(value, locale_chain)
    {
        crate::address_block::AnchorKind::Street(order)
    } else {
        crate::address_block::AnchorKind::Place
    }
}

/// Address pieces grown from the settled address winners.
///
/// Reads the selections in normalized coordinates. Only a selection whose
/// settled class is an address class starts growth; every selection is
/// claimed, so a piece never overlaps one. Each piece is its own `Location`
/// candidate whose recognizer id names why it joined, tracing the anchor's
/// recognizer as the evidence it rests on.
fn address_block_pieces(
    evidence: &occurrence::Segment,
    text: &str,
    registry: &RecognizerRegistry,
    locale_chain: &[crate::LocaleTag],
) -> Vec<Candidate> {
    let grammar = registry.address_grammar();
    if grammar.is_empty() {
        return Vec::new();
    }
    let selection_span = |selection: &occurrence::Selection| {
        let spans = selection
            .members
            .iter()
            .map(|&id| &evidence.originals[id].span);
        let start = spans.clone().map(|span| span.start).min()?;
        let end = spans.map(|span| span.end).max()?;
        Some(start..end)
    };
    let claimed = evidence
        .selections
        .iter()
        .filter_map(selection_span)
        .collect::<Vec<_>>();
    let mut anchors = evidence
        .selections
        .iter()
        .filter(|selection| is_address_anchor(&selection.class))
        .filter_map(|selection| {
            let member = &evidence.originals[*selection.members.first()?];
            Some((selection_span(selection)?, member, &selection.class))
        })
        .collect::<Vec<_>>();
    anchors.sort_by_key(|(span, _, _)| span.start);
    let spans = anchors
        .iter()
        .map(|(span, _, class)| crate::address_block::Anchor {
            span: span.clone(),
            kind: address_anchor_kind(class, &text[span.clone()], registry, locale_chain),
        })
        .collect::<Vec<_>>();
    grammar
        .grow(text, &spans, &claimed, locale_chain)
        .into_iter()
        .map(|piece| {
            let anchor = anchors[piece.anchor].1;
            let id = piece.growth.recognizer_id();
            let mut candidate = Candidate::new(
                piece.span,
                crate::PiiClass::Location,
                id,
                anchor.score,
                anchor.priority,
                None,
                // The counter token family of a NER location or house number.
                "counter",
                id,
                ConflictTier::None,
                Vec::new(),
            );
            candidate
                .source_recognizer_ids
                .push(anchor.recognizer_id.clone());
            candidate.with_evidence(crate::EvidenceKind::Learned)
        })
        .collect()
}

fn merged_losers(resolved: &[Candidate], registry: &RecognizerRegistry) -> Vec<IndexedDetection> {
    resolved
        .iter()
        .flat_map(|winner| {
            winner.merged_sources.iter().map(|source| {
                let class = registry
                    .recognizer(source)
                    .map(|recognizer| recognizer.supported_class().clone())
                    .unwrap_or_else(|| winner.class.clone());
                let membership = registry.family_policy().membership(source);
                IndexedDetection {
                    detection: Detection::new(winner.span.clone(), class, source.clone()),
                    recognizer_id: Some(source.clone()),
                    recognizer_version_id: None,
                    trace_source_ids: vec![source.clone()],
                    decided_by: if winner.decided_by == ConflictTier::Merged {
                        ConflictTier::Merged
                    } else {
                        winner.decided_by
                    },
                    family: winner.token_family.clone(),
                    ambiguity_record: None,
                    collision_family: membership.map(|membership| membership.family.clone()),
                    collision_variant: membership.map(|membership| membership.variant.clone()),
                    // Losers are logged, never minted.
                    evidence: ManifestEvidence::Learned,
                    sweep_link: None,
                    validator_fail_reason: None,
                    labelled_value_scan_reason: None,
                    outcome: None,
                    field: None,
                }
            })
        })
        .collect()
}

fn indexed_detection_from_candidate(
    candidate: Candidate,
    registry: &RecognizerRegistry,
    family_emissions: &BTreeMap<
        (usize, usize),
        crate::conflict::hybrid_fallback::HybridFallbackRecord,
    >,
) -> IndexedDetection {
    let trace_source_ids = candidate.source_recognizer_ids.clone();
    let evidence = ManifestEvidence::of(&candidate);
    let membership = registry
        .family_policy()
        .membership(&candidate.recognizer_id);
    let mut collision_family = membership.map(|membership| membership.family.clone());
    let collision_variant = membership.map(|membership| membership.variant.clone());
    let mut ambiguity_record = None;

    if let Some(emission) = family_emissions.get(&(candidate.span.start, candidate.span.end)) {
        ambiguity_record = Some(emission.ambiguity_record.clone());
        collision_family = Some(emission.collision_family.clone());
    }

    let decided_by = if candidate.recognizer_id == crate::sweep::SWEEP_ID {
        ConflictTier::ManifestSweep
    } else {
        candidate.decided_by
    };
    IndexedDetection {
        detection: Detection::new(candidate.span, candidate.class, candidate.source),
        recognizer_id: Some(candidate.recognizer_id),
        recognizer_version_id: candidate.recognizer_version_id,
        trace_source_ids,
        decided_by,
        family: candidate.token_family,
        ambiguity_record,
        collision_family,
        collision_variant,
        evidence,
        sweep_link: None,
        validator_fail_reason: candidate.validator_fail_reason,
        labelled_value_scan_reason: candidate.labelled_value_scan_reason,
        outcome: candidate.outcome,
        field: candidate.field,
    }
}

struct DetectorRecognizer<D> {
    detector: D,
    id: String,
    class: crate::PiiClass,
}

impl<D> DetectorRecognizer<D> {
    fn new(detector: D, id: String) -> Self {
        Self {
            detector,
            id,
            class: crate::PiiClass::Custom("__legacy_detector__".to_string()),
        }
    }
}

impl<D> Recognizer for DetectorRecognizer<D>
where
    D: Detector + Send + Sync + 'static,
{
    fn id(&self) -> &str {
        &self.id
    }

    fn evidence(&self) -> crate::EvidenceKind {
        self.detector.evidence()
    }

    fn supported_class(&self) -> &crate::PiiClass {
        &self.class
    }

    fn detect(
        &self,
        input: &str,
        ctx: &DetectContext<'_>,
    ) -> std::result::Result<Vec<Candidate>, gaze_types::DetectError> {
        Ok(self
            .detector
            .try_detect_with_context(input, ctx)
            .map_err(|err| gaze_types::DetectError::backend(err.recognizer_id, err.message))?
            .into_iter()
            .map(|detection| {
                let source = detection.source;
                Candidate::new(
                    detection.span,
                    detection.class,
                    source.clone(),
                    1.0,
                    0,
                    None,
                    "counter",
                    source,
                    ConflictTier::None,
                    Vec::new(),
                )
            })
            .collect())
    }

    fn token_family(&self) -> &str {
        "counter"
    }
}

fn generalize_token(class: &PiiClass) -> String {
    match class {
        PiiClass::Email => "[EMAIL]".to_string(),
        PiiClass::Name => "[NAME]".to_string(),
        PiiClass::Location => "[LOCATION]".to_string(),
        PiiClass::Organization => "[ORGANIZATION]".to_string(),
        other => format!(
            "[{}]",
            other
                .legacy_custom_name()
                .unwrap_or_default()
                .to_ascii_uppercase()
        ),
    }
}

fn build_context(field_name: Option<&str>) -> RuleContext {
    RuleContext {
        field_name: field_name.map(str::to_string),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detector::{Detection, PiiClass};
    use crate::rule::{ClassRule, DefaultRule};
    use crate::session::{Scope, Session};
    use gaze_types::{
        RestoreDecision, RESTORE_PHASE_MANIFEST_BYPASS_SCAN, RESTORE_PHASE_MANIFEST_LOOKUP,
        RESTORE_PHASE_UNKNOWN_TOKEN_SCAN,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// Shared-handle test double: callers keep an `Arc<Mutex<Vec<_>>>` and
    /// clone it into the logger, letting the builder take ownership while
    /// the test retains read access.
    struct CapturingLogger {
        entries: Arc<Mutex<Vec<RedactionEntry>>>,
    }

    struct FixedDetector {
        detections: Vec<Detection>,
    }

    impl Detector for FixedDetector {
        fn detect(&self, _input: &str) -> Vec<Detection> {
            self.detections.clone()
        }
    }

    struct FailingRecognizer;

    impl Recognizer for FailingRecognizer {
        fn id(&self) -> &str {
            "ner"
        }

        fn supported_class(&self) -> &PiiClass {
            &PiiClass::Name
        }

        fn detect(
            &self,
            _input: &str,
            _ctx: &DetectContext<'_>,
        ) -> std::result::Result<Vec<Candidate>, gaze_types::DetectError> {
            Err(gaze_types::DetectError::backend(
                self.id(),
                "synthetic backend failure",
            ))
        }

        fn token_family(&self) -> &str {
            "counter"
        }
    }

    struct NeedleDetector {
        needle: &'static str,
        class: PiiClass,
        source: &'static str,
    }

    impl Detector for NeedleDetector {
        fn detect(&self, input: &str) -> Vec<Detection> {
            input
                .match_indices(self.needle)
                .map(|(start, matched)| {
                    Detection::new(
                        start..start + matched.len(),
                        self.class.clone(),
                        self.source,
                    )
                })
                .collect()
        }
    }

    struct DictionaryRecognizer {
        class: PiiClass,
    }

    impl Recognizer for DictionaryRecognizer {
        fn id(&self) -> &str {
            "dictionary.synthetic_ids"
        }

        fn supported_class(&self) -> &PiiClass {
            &self.class
        }

        fn detect(
            &self,
            input: &str,
            ctx: &DetectContext<'_>,
        ) -> std::result::Result<Vec<Candidate>, gaze_types::DetectError> {
            let Some(dictionary) = ctx.dictionaries.get("synthetic_ids") else {
                return Ok(Vec::new());
            };
            Ok(dictionary
                .terms()
                .iter()
                .flat_map(|term| input.match_indices(term))
                .map(|(start, matched)| {
                    Candidate::new(
                        start..start + matched.len(),
                        self.class.clone(),
                        self.id(),
                        1.0,
                        0,
                        None,
                        self.token_family(),
                        self.id(),
                        ConflictTier::None,
                        Vec::new(),
                    )
                })
                .collect())
        }

        fn token_family(&self) -> &str {
            "dictionary"
        }
    }

    #[cfg(feature = "bundled-recognizers")]
    struct DeterministicNerDetector;

    #[cfg(feature = "bundled-recognizers")]
    impl Detector for DeterministicNerDetector {
        fn detect(&self, input: &str) -> Vec<Detection> {
            let Some(start) = input.find("Dr. Schmidt") else {
                return Vec::new();
            };
            let labels =
                gaze_recognizers::LabelMap(BTreeMap::from([("PER".to_string(), PiiClass::Name)]));
            gaze_recognizers::NerDetector::merge_bio_spans(
                &labels,
                &[
                    (start, start + "Dr.".len()),
                    (start + "Dr. ".len(), start + "Dr. Schmidt".len()),
                ],
                &["B-PER", "I-PER"],
                input,
                "ner/deterministic",
            )
        }
    }

    struct ResolveSafetyNet;

    impl SafetyNet for ResolveSafetyNet {
        fn id(&self) -> &str {
            "resolve-fixture"
        }

        fn supported_locales(&self) -> &[crate::LocaleTag] {
            &[crate::LocaleTag::Global]
        }

        fn check(
            &self,
            clean_text: &str,
            _context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            Ok(clean_text
                .find("Dr. Schmidt")
                .map(|start| {
                    LeakSuspect::new(
                        start..start + "Dr. Schmidt".len(),
                        PiiClass::Name,
                        self.id(),
                        Some(1.0),
                        LeakKind::Uncovered,
                        "PER",
                        None,
                    )
                })
                .into_iter()
                .collect())
        }
    }

    fn normalized_log_entries(entries: &[RedactionEntry]) -> Vec<RedactionEntry> {
        entries
            .iter()
            .cloned()
            .map(|mut entry| {
                entry.created_at = 0;
                entry
            })
            .collect()
    }

    fn detector_with_detections(source: &str, detections: Vec<Detection>) -> FixedDetector {
        FixedDetector {
            detections: detections
                .into_iter()
                .map(|mut detection| {
                    detection.source = source.to_string();
                    detection
                })
                .collect(),
        }
    }

    #[test]
    fn recognizer_backend_failure_fails_closed_before_output() {
        let pipeline = Pipeline::builder()
            .recognizer(FailingRecognizer)
            .build()
            .expect("pipeline");
        let session =
            Session::new(Scope::Conversation("detect-failclosed".to_string())).expect("session");

        let err = pipeline
            .redact(&session, RawDocument::Text("Hello Dr. Schmidt".to_string()))
            .expect_err("recognizer backend failure must abort redaction");

        assert!(matches!(
            err,
            Error::RecognizerDetect(gaze_types::DetectError::Backend {
                recognizer_id,
                ..
            }) if recognizer_id == "ner"
        ));
    }

    impl RedactionLogger for CapturingLogger {
        fn log(&self, entry: &RedactionEntry) -> std::result::Result<(), RedactionLogError> {
            self.entries.lock().unwrap().push(entry.clone());
            Ok(())
        }
    }

    #[test]
    fn restore_with_telemetry_counts_unknown_tokens_deterministically() {
        let pipeline = Pipeline::builder().build().expect("pipeline");
        let session =
            Session::new(Scope::Conversation("restore-telemetry".to_string())).expect("session");
        let clean = pipeline
            .redact(
                &session,
                RawDocument::Text("Reach alice@example.invalid".to_string()),
            )
            .expect("redact");
        let CleanDocument::Text(clean) = clean else {
            panic!("expected text");
        };
        let input = format!("{clean} <deadbeef:Email_999> <deadbeef:Name_100> FOO_12 run_1");

        let (restored, telemetry) = pipeline
            .restore_with_policy_telemetry(&session, &input, RestorePolicy::Lenient)
            .expect("restore telemetry");
        let (_, telemetry_again) = pipeline
            .restore_with_policy_telemetry(&session, &input, RestorePolicy::Lenient)
            .expect("restore telemetry");

        assert!(restored.text.contains("alice@example.invalid"));
        assert_eq!(telemetry.unknown_token_count, 2);
        assert_eq!(telemetry.manifest_bypass_count, 2);
        assert_eq!(telemetry.fresh_pii_detected_count, 0);
        assert_eq!(telemetry.restore_policy, RestorePolicy::Lenient);
        assert_eq!(telemetry.restore_decision, RestoreDecision::Partial);
        assert_eq!(
            telemetry.phase_execution_mask,
            RESTORE_PHASE_MANIFEST_LOOKUP
                | RESTORE_PHASE_UNKNOWN_TOKEN_SCAN
                | RESTORE_PHASE_MANIFEST_BYPASS_SCAN
        );
        assert_eq!(telemetry_again, telemetry);
    }

    struct CountingSafetyNet {
        calls: Arc<AtomicUsize>,
    }

    struct MarkerSafetyNet {
        id: &'static str,
        marker: &'static str,
        class: PiiClass,
    }

    struct HexSensitiveSafetyNet;

    struct CaptureScanSafetyNet(Arc<Mutex<Vec<String>>>);

    impl SafetyNet for CaptureScanSafetyNet {
        fn id(&self) -> &str {
            "capture-scan.fixture"
        }

        fn supported_locales(&self) -> &[crate::LocaleTag] {
            &[crate::LocaleTag::Global]
        }

        fn check(
            &self,
            clean_text: &str,
            _context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            self.0.lock().unwrap().push(clean_text.to_string());
            Ok(Vec::new())
        }
    }

    impl SafetyNet for HexSensitiveSafetyNet {
        fn id(&self) -> &str {
            "hex-sensitive.fixture"
        }

        fn supported_locales(&self) -> &[crate::LocaleTag] {
            &[crate::LocaleTag::Global]
        }

        fn check(
            &self,
            clean_text: &str,
            context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            if clean_text.contains("cafefeed") {
                return Ok(Vec::new());
            }
            let marker = "Dr. Schmidt";
            let start = clean_text.find(marker).expect("synthetic marker");
            let span = start..start + marker.len();
            let kind = context
                .manifest
                .diff_against(&span, &PiiClass::Name)
                .expect("uncovered marker");
            Ok(vec![LeakSuspect::new(
                span,
                PiiClass::Name,
                self.id(),
                Some(1.0),
                kind,
                "Name",
                None,
            )])
        }
    }

    #[test]
    fn safety_net_suspects_are_independent_of_session_hex() {
        let pipeline = traced_email_pipeline(HexSensitiveSafetyNet);
        let text = "alice@example.invalid met Dr. Schmidt";
        let scan = |hex| {
            let session = Session::new_with_session_hex_for_tests(Scope::Ephemeral, hex).unwrap();
            let (clean, manifest, report) = pipeline
                .clean_with_safety_net_policy_detect_context(
                    &session,
                    RawDocument::Text(text.to_string()),
                    &[crate::LocaleTag::Global],
                    &DictionaryBundle::default(),
                    SafetyNetPolicy::new(SafetyNetMode::Tolerant, SafetyNetFallback::Redact),
                )
                .unwrap();
            (clean, manifest, report.suspects)
        };
        let (first_clean, first_manifest, first) = scan([0xde, 0xad, 0xbe, 0xef]);
        let (second_clean, second_manifest, second) = scan([0xca, 0xfe, 0xfe, 0xed]);
        let (CleanDocument::Text(first_text), CleanDocument::Text(second_text)) =
            (first_clean, second_clean)
        else {
            panic!("text input must produce text");
        };
        assert_ne!(first_text, second_text);
        assert_eq!(first_manifest, second_manifest);
        assert_eq!(first, second);
        assert_eq!(first.len(), 1);
        let name_start = first_text.find("Dr. Schmidt").unwrap();
        assert_eq!(first[0].span, name_start..name_start + "Dr. Schmidt".len());
        assert_eq!(first[0].kind, LeakKind::Uncovered);
    }

    #[test]
    fn scan_only_normalizes_owned_tokens_but_keeps_unknown_literals() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let pipeline = Pipeline::builder()
            .register_safety_net(CaptureScanSafetyNet(seen.clone()))
            .build()
            .unwrap();
        let scan = |hex| {
            let session = Session::new_with_session_hex_for_tests(Scope::Ephemeral, hex).unwrap();
            let token = session
                .tokenize(&PiiClass::Email, "alice@example.invalid")
                .unwrap();
            let text = format!("{token} <cafefeed:Name_9> Dr. Schmidt");
            pipeline
                .scan_safety_nets(&session, &text, &[crate::LocaleTag::Global])
                .unwrap();
        };
        scan([0xde, 0xad, 0xbe, 0xef]);
        scan([0xca, 0xfe, 0xfe, 0xed]);
        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0], captured[1]);
        assert!(captured[0].contains(":Email_1> <cafefeed:Name_9> Dr. Schmidt"));
        assert_ne!(&captured[0][1..9], "deadbeef");
        assert!(captured[0][1..9]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit()));
    }

    /// One suspect per marker found in the clean text.
    struct MarkersSafetyNet {
        id: &'static str,
        markers: &'static [&'static str],
    }

    impl SafetyNet for MarkersSafetyNet {
        fn id(&self) -> &str {
            self.id
        }

        fn supported_locales(&self) -> &[crate::LocaleTag] {
            &[crate::LocaleTag::Global]
        }

        fn check(
            &self,
            clean_text: &str,
            context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            Ok(self
                .markers
                .iter()
                .filter_map(|marker| {
                    let start = clean_text.find(marker)?;
                    let span = start..start + marker.len();
                    let kind = context.manifest.diff_against(&span, &PiiClass::Name)?;
                    Some(LeakSuspect::new(
                        span,
                        PiiClass::Name,
                        self.id,
                        Some(1.0),
                        kind,
                        "person",
                        None,
                    ))
                })
                .collect())
        }
    }

    impl SafetyNet for MarkerSafetyNet {
        fn id(&self) -> &str {
            self.id
        }

        fn supported_locales(&self) -> &[crate::LocaleTag] {
            &[crate::LocaleTag::Global]
        }

        fn check(
            &self,
            clean_text: &str,
            context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            let Some(start) = clean_text.find(self.marker) else {
                return Ok(Vec::new());
            };
            let span = start..start + self.marker.len();
            let Some(kind) = context.manifest.diff_against(&span, &self.class) else {
                return Ok(Vec::new());
            };
            Ok(vec![LeakSuspect::new(
                span,
                self.class.clone(),
                self.id,
                Some(1.0),
                kind,
                self.class.to_canonical_str(),
                None,
            )])
        }
    }

    /// Flags a literal on the first pass, then flags `REDACTED` on every later pass.
    ///
    /// The second behaviour is not contrived: `REDACTED` is a capitalised word in an otherwise
    /// ordinary sentence, which is precisely the shape a NER model reads as an organization.
    struct MarkerThenRedactedNet {
        first: &'static str,
    }

    impl SafetyNet for MarkerThenRedactedNet {
        fn id(&self) -> &str {
            "marker-then-redacted.fixture"
        }

        fn supported_locales(&self) -> &[crate::LocaleTag] {
            &[crate::LocaleTag::Global]
        }

        fn check(
            &self,
            clean_text: &str,
            context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            // First pass: flag the literal as a class mismatch on plain text, which `Resolve`
            // refuses, so the `Redact` fallback writes a marker over it. Every later pass (the
            // terminal scan) re-flags `REDACTED` inside that marker.
            let (needle, class, kind) = if clean_text.contains(self.first) {
                (
                    self.first,
                    PiiClass::Name,
                    Some(LeakKind::ClassMismatch {
                        pipeline_class: PiiClass::Email,
                        safety_net_class: PiiClass::Name,
                    }),
                )
            } else {
                ("REDACTED", PiiClass::Organization, None)
            };
            let Some(start) = clean_text.find(needle) else {
                return Ok(Vec::new());
            };
            let span = start..start + needle.len();
            let Some(kind) = kind.or_else(|| context.manifest.diff_against(&span, &class)) else {
                return Ok(Vec::new());
            };
            Ok(vec![LeakSuspect::new(
                span,
                class.clone(),
                self.id(),
                Some(1.0),
                kind,
                class.to_canonical_str(),
                None,
            )])
        }
    }

    /// A marker is gaze's own output, so a net that re-flags it is re-flagging the redaction, not
    /// the document. Acting on that would nest markers, move spans this change promises to leave
    /// alone, and grow the output on every pass.
    ///
    /// Runs the SHIPPED default policy, `Resolve` + `Redact`, because only a policy with a pass
    /// after the fallback can re-flag a marker at all. An earlier version of this test ran
    /// `Redact` mode, which never scans again, so it passed with the guard removed -- a mutation
    /// probe caught it proving nothing.
    ///
    /// The mutation this must catch: drop the marker arm from `suspect_is_already_protected`.
    #[test]
    fn a_redaction_marker_is_never_redacted_again() {
        let text = "alice@example.invalid met Dr. Schmidt";
        let pipeline = traced_email_pipeline(MarkerThenRedactedNet {
            first: "Dr. Schmidt",
        });
        let session = Session::new(Scope::Ephemeral).expect("session");
        let (output, manifest, _, _) = pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_trace(
                &session,
                text,
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact),
            )
            .expect("re-flagging the marker must be a no-op, not a failure");

        let CleanDocument::Text(output) = output else {
            panic!("a text document cleans to text");
        };
        let marker = gaze_types::redaction_marker::redaction_marker(&PiiClass::Name);
        assert_eq!(output.matches(&marker).count(), 1);
        assert!(
            !output.contains(&gaze_types::redaction_marker::redaction_marker(
                &PiiClass::Organization
            )),
            "the marker was redacted a second time: {output}"
        );
        assert_eq!(
            manifest
                .iter()
                .filter(|span| span.class == PiiClass::Organization)
                .count(),
            0,
            "re-flagging a marker must not mint a manifest entry"
        );
    }

    struct ManifestMismatchSafetyNet;

    struct TokenStraddleSafetyNet;

    impl SafetyNet for TokenStraddleSafetyNet {
        fn id(&self) -> &str {
            "token-straddle.fixture"
        }

        fn supported_locales(&self) -> &[crate::LocaleTag] {
            &[crate::LocaleTag::Global]
        }

        fn check(
            &self,
            clean_text: &str,
            context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            let Some(start) = clean_text.find('<') else {
                return Ok(Vec::new());
            };
            let end = clean_text.find(" Schmidt").map_or_else(
                || clean_text[start..].find('>').map(|end| start + end + 1),
                |_| Some(clean_text.len()),
            );
            let Some(end) = end else {
                return Ok(Vec::new());
            };
            let span = start..end;
            let Some(kind) = context.manifest.diff_against(&span, &PiiClass::Name) else {
                return Ok(Vec::new());
            };
            Ok(vec![LeakSuspect::new(
                span,
                PiiClass::Name,
                self.id(),
                Some(0.9),
                kind,
                "NAME",
                None,
            )])
        }
    }

    #[test]
    fn a_straddling_net_finding_resolves_exposed_bytes_and_preserves_the_placeholder() {
        let raw = "alice@example.invalid Schmidt";
        let session = Session::new(Scope::Ephemeral).unwrap();
        let pipeline = traced_email_pipeline(TokenStraddleSafetyNet);
        let (document, manifest, report) = pipeline
            .clean_with_safety_net_policy_detect_context(
                &session,
                RawDocument::Text(raw.to_string()),
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact),
            )
            .unwrap();
        let CleanDocument::Text(clean) = document else {
            panic!("text input must produce text");
        };
        assert_eq!(manifest.len(), 2);
        assert!(!clean.contains("[REDACTED:"));
        assert!(report
            .suspects
            .iter()
            .all(|suspect| { suspect.span.start >= manifest[0].clean_span.end }));
        assert_eq!(pipeline.restore_strict_text(&session, &clean).unwrap(), raw);
    }

    #[test]
    fn fallback_redacts_only_the_exposed_part_of_a_straddling_finding() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let pipeline = Pipeline::builder()
            .detector(detector_with_detections(
                "email.fixture",
                vec![Detection::new(0..21, PiiClass::Email, "email.fixture")],
            ))
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .register_safety_net(TokenStraddleSafetyNet)
            .register_safety_net(MarkerSafetyNet {
                id: "overlap.fixture",
                marker: " Schmidt",
                class: PiiClass::Organization,
            })
            .build()
            .unwrap();
        let (document, manifest, _) = pipeline
            .clean_with_safety_net_policy_detect_context(
                &session,
                RawDocument::Text("alice@example.invalid Schmidt".to_string()),
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact),
            )
            .unwrap();
        let CleanDocument::Text(clean) = document else {
            panic!("text input must produce text");
        };
        let email = &clean[manifest[0].clean_span.clone()];
        assert_eq!(
            session.restore(email).as_deref(),
            Some("alice@example.invalid")
        );
        assert!(clean[manifest[0].clean_span.end..].contains("[REDACTED:"));
        assert!(!clean[..manifest[0].clean_span.end].contains("[REDACTED:"));
    }

    impl SafetyNet for ManifestMismatchSafetyNet {
        fn id(&self) -> &str {
            "manifest-mismatch.fixture"
        }

        fn supported_locales(&self) -> &[crate::LocaleTag] {
            &[crate::LocaleTag::Global]
        }

        fn check(
            &self,
            _clean_text: &str,
            context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            let Some(emitted) = context.manifest.spans.first() else {
                return Ok(Vec::new());
            };
            let class = PiiClass::Name;
            let span = emitted.clean_span.clone();
            let Some(kind) = context.manifest.diff_against(&span, &class) else {
                return Ok(Vec::new());
            };
            Ok(vec![LeakSuspect::new(
                span,
                class.clone(),
                self.id(),
                Some(1.0),
                kind,
                class.to_canonical_str(),
                None,
            )])
        }
    }

    impl SafetyNet for CountingSafetyNet {
        fn id(&self) -> &str {
            "counting"
        }
        fn supported_locales(&self) -> &[crate::LocaleTag] {
            &[crate::LocaleTag::Global]
        }
        fn check(
            &self,
            _clean_text: &str,
            _context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
    }

    fn traced_email_pipeline(safety_net: impl SafetyNet + 'static) -> Pipeline {
        Pipeline::builder()
            .detector(detector_with_detections(
                "email.fixture",
                vec![Detection::new(0..21, PiiClass::Email, "email.fixture")],
            ))
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .register_safety_net(safety_net)
            .build()
            .expect("pipeline")
    }

    struct NeutralOnlySafetyNet {
        calls: Arc<AtomicUsize>,
        neutral_calls: Arc<AtomicUsize>,
    }

    impl SafetyNet for NeutralOnlySafetyNet {
        fn id(&self) -> &str {
            "neutral-only.fixture"
        }

        fn supported_locales(&self) -> &[crate::LocaleTag] {
            &[crate::LocaleTag::Global]
        }

        fn check(
            &self,
            _clean_text: &str,
            _context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            Ok(Vec::new())
        }

        fn check_with_neutral(
            &self,
            stable_text: &str,
            neutral_text: Option<&str>,
            context: SafetyNetContext<'_>,
        ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let neutral = neutral_text.expect("the email token has a neutral view");
            self.neutral_calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(stable_text.len(), neutral.len());
            assert!(neutral.contains("[PII]"));
            let Some(start) = stable_text.find("Dr. Schmidt") else {
                return Ok(Vec::new());
            };
            let span = start..start + "Dr. Schmidt".len();
            let kind = context
                .manifest
                .diff_against(&span, &PiiClass::Name)
                .expect("name is outside the email token");
            Ok(vec![LeakSuspect::new(
                span,
                PiiClass::Name,
                self.id(),
                Some(1.0),
                kind,
                "NAME>=1;view=neutral",
                None,
            )])
        }

        fn check_with_neutral_and_telemetry(
            &self,
            stable_text: &str,
            neutral_text: Option<&str>,
            context: SafetyNetContext<'_>,
        ) -> std::result::Result<(Vec<LeakSuspect>, Vec<LeakReportTelemetry>), SafetyNetError>
        {
            self.check_with_neutral(stable_text, neutral_text, context)
                .map(|suspects| (suspects, Vec::new()))
        }
    }

    #[test]
    fn neutral_view_runs_on_initial_and_follow_up_safety_scans() {
        let calls = Arc::new(AtomicUsize::new(0));
        let neutral_calls = Arc::new(AtomicUsize::new(0));
        let pipeline = traced_email_pipeline(NeutralOnlySafetyNet {
            calls: Arc::clone(&calls),
            neutral_calls: Arc::clone(&neutral_calls),
        });
        let session = Session::new(Scope::Ephemeral).expect("session");
        let raw = "alice@example.invalid met Dr. Schmidt";
        let (clean, manifest, _, trace) = pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_trace(
                &session,
                raw,
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::default(),
            )
            .expect("neutral finding resolves");
        let CleanDocument::Text(clean) = clean else {
            panic!("text document expected");
        };
        assert_eq!(manifest.len(), 2);
        assert_eq!(trace.len(), 2);
        assert_eq!(trace[1].stage(), "safety_net");
        assert_eq!(session.restore_strict_text(&clean).unwrap(), raw);
        assert!(calls.load(Ordering::Relaxed) >= 2);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            neutral_calls.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn protection_trace_captures_primary_and_safety_resolve_at_application() {
        let text = "alice@example.invalid met Dr. Schmidt";
        let name_start = text.find("Dr. Schmidt").expect("synthetic name");
        let pipeline = traced_email_pipeline(MarkerSafetyNet {
            id: "name-safety.fixture",
            marker: "Dr. Schmidt",
            class: PiiClass::Name,
        });
        let session = Session::new(Scope::Ephemeral).expect("session");

        let (_, manifest, _, trace) = pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_trace(
                &session,
                text,
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact),
            )
            .expect("traced clean");

        assert_eq!(trace.len(), 2);
        assert_eq!(trace[0].raw_start(), 0);
        assert_eq!(trace[0].raw_end(), 21);
        assert_eq!(trace[0].class(), &PiiClass::Email);
        assert_eq!(trace[0].stage(), "primary_pipeline");
        assert_eq!(trace[0].decision(), "policy");
        assert_eq!(trace[0].action(), "tokenize");
        assert_eq!(trace[0].source_ids(), &["email.fixture".to_string()]);
        assert_eq!(trace[0].settlement(), TraceSettlement::Resolve);
        assert_eq!(
            trace_roles(&trace[0]),
            vec![("email.fixture", ContributionRole::Winner, Some(0..21), None)]
        );
        assert_eq!(trace[1].settlement(), TraceSettlement::SafetyNet);
        assert_eq!(
            trace_roles(&trace[1]),
            vec![(
                "name-safety.fixture",
                ContributionRole::Winner,
                Some(name_start..text.len()),
                None
            )]
        );
        assert_eq!(trace[1].raw_start(), name_start);
        assert_eq!(trace[1].raw_end(), text.len());
        assert_eq!(trace[1].class(), &PiiClass::Name);
        assert_eq!(trace[1].stage(), "safety_net");
        assert_eq!(trace[1].decision(), "resolve");
        assert_eq!(trace[1].action(), "tokenize");
        assert_eq!(trace[1].source_ids(), &["name-safety.fixture".to_string()]);
        assert!(manifest.iter().any(|span| {
            span.raw_span == (name_start..text.len()) && span.class == PiiClass::Name
        }));
    }

    #[test]
    fn protection_trace_keeps_literal_plus_in_source_id() {
        let mut trace = ProtectionTraceCollector::new("Dr. Schmidt");
        trace
            .record(
                0..11,
                PiiClass::Name,
                GazeLocalProtectionTraceKind::PrimaryPolicyTokenize,
                vec!["synthetic+support".to_string()],
                lineage::Lineage {
                    settlement: TraceSettlement::Resolve,
                    contributions: vec![TraceContribution::new(
                        "synthetic+support",
                        ContributionRole::Winner,
                        Some(0..11),
                        None,
                    )],
                },
                gaze_types::ProtectionOutcome::Protected,
            )
            .expect("valid literal-plus source ID");
        assert_eq!(
            trace.items[0].source_ids(),
            &["synthetic+support".to_string()]
        );
    }

    #[test]
    fn protection_trace_uses_original_ids_after_same_span_merge() {
        let text = "alice@example.invalid";
        let pipeline = Pipeline::builder()
            .detector(FixedDetector {
                detections: vec![
                    Detection::new(0..text.len(), PiiClass::Email, "synthetic+support"),
                    Detection::new(0..text.len(), PiiClass::Email, "email.fixture"),
                ],
            })
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let (_, _, _, trace) = pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_trace(
                &session,
                text,
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::default(),
            )
            .expect("traced clean");
        assert_eq!(trace.len(), 1);
        assert_eq!(
            trace[0].source_ids(),
            &["email.fixture".to_string(), "synthetic+support".to_string()]
        );
        let roles = trace_roles(&trace[0]);
        assert_eq!(roles.len(), 2);
        assert!(roles
            .iter()
            .all(|(_, _, span, tier)| { *span == Some(0..text.len()) && tier.is_none() }));
        let mut kinds = roles.iter().map(|(_, role, ..)| *role).collect::<Vec<_>>();
        kinds.sort();
        assert_eq!(
            kinds,
            vec![ContributionRole::Winner, ContributionRole::SameSpanMerge]
        );
    }

    type TraceRole<'a> = (
        &'a str,
        ContributionRole,
        Option<Range<usize>>,
        Option<ConflictTier>,
    );

    fn trace_roles(item: &GazeLocalProtectionTraceItem) -> Vec<TraceRole<'_>> {
        item.contributions()
            .iter()
            .map(|c| {
                (
                    c.recognizer_id(),
                    c.role(),
                    c.raw_span(),
                    c.defeat().map(|d| d.tier),
                )
            })
            .collect()
    }

    #[test]
    fn protection_trace_types_a_defeated_candidate_that_source_ids_only_lists() {
        // `source_ids` carries the loser as lineage; the typed roles say it
        // lost and on which rung, so a ledger cannot credit it with the bytes.
        let text = "alice@example.invalid";
        let pipeline = Pipeline::builder()
            .detector(FixedDetector {
                detections: vec![
                    Detection::new(0..text.len(), PiiClass::Email, "email.fixture"),
                    Detection::new(0..5, PiiClass::Name, "name.fixture"),
                ],
            })
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(ClassRule::new(PiiClass::Name, Action::Tokenize))
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let (_, _, _, trace) = pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_trace(
                &session,
                text,
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::default(),
            )
            .expect("traced clean");
        assert_eq!(trace.len(), 1);
        assert_eq!(
            trace[0].source_ids(),
            &["email.fixture".to_string(), "name.fixture".to_string()]
        );
        let roles = trace_roles(&trace[0]);
        assert_eq!(roles.len(), 2);
        assert_eq!(
            roles[0],
            (
                "email.fixture",
                ContributionRole::Winner,
                Some(0..text.len()),
                None
            )
        );
        assert_eq!(roles[1].0, "name.fixture");
        assert_eq!(roles[1].1, ContributionRole::Defeated);
        assert_eq!(roles[1].2, Some(0..5));
        assert!(roles[1].3.is_some(), "a defeat names its rung");
    }

    #[test]
    fn production_safety_resolve_manifest_uses_original_coordinates_after_primary_shift() {
        let text = "alice@example.invalid met Dr. Schmidt";
        let name_start = text.find("Dr. Schmidt").expect("synthetic name");
        let expected_name_span = name_start..text.len();
        let pipeline = traced_email_pipeline(MarkerSafetyNet {
            id: "name-safety.fixture",
            marker: "Dr. Schmidt",
            class: PiiClass::Name,
        });
        let policy = SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact);

        let production_session = Session::new(Scope::Ephemeral).expect("session");
        let (production_doc, production_manifest, _) = pipeline
            .clean_with_safety_net_policy_detect_context(
                &production_session,
                RawDocument::Text(text.to_string()),
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                policy,
            )
            .expect("production clean");
        let CleanDocument::Text(production_text) = production_doc else {
            panic!("expected text output");
        };

        let primary = production_manifest
            .iter()
            .find(|span| span.class == PiiClass::Email)
            .expect("primary email token");
        assert_ne!(
            primary.clean_span.end - primary.clean_span.start,
            primary.raw_span.end - primary.raw_span.start,
            "the fixture must exercise a byte-length-changing primary replacement"
        );
        let resolved = production_manifest
            .iter()
            .find(|span| span.class == PiiClass::Name)
            .expect("safety-net resolved token");
        assert_eq!(resolved.raw_span, expected_name_span);

        for emitted in &production_manifest {
            assert!(emitted.raw_span.start < emitted.raw_span.end);
            assert!(emitted.raw_span.end <= text.len());
            assert!(text.is_char_boundary(emitted.raw_span.start));
            assert!(text.is_char_boundary(emitted.raw_span.end));
            assert!(emitted.clean_span.start < emitted.clean_span.end);
            assert!(emitted.clean_span.end <= production_text.len());
            assert!(production_text.is_char_boundary(emitted.clean_span.start));
            assert!(production_text.is_char_boundary(emitted.clean_span.end));
            let token = &production_text[emitted.clean_span.clone()];
            let restored = production_session
                .restore(token)
                .expect("manifest token should restore");
            assert_eq!(restored, text[emitted.raw_span.clone()]);
        }
        assert_eq!(
            pipeline
                .restore_strict_text(&production_session, &production_text)
                .expect("production output should restore exactly"),
            text
        );

        let traced_session = Session::new(Scope::Ephemeral).expect("session");
        let (_, traced_manifest, _, trace) = pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_trace(
                &traced_session,
                text,
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                policy,
            )
            .expect("traced clean");
        let production_coordinates = production_manifest
            .iter()
            .map(|span| (span.raw_span.clone(), span.class.clone()))
            .collect::<Vec<_>>();
        let traced_coordinates = traced_manifest
            .iter()
            .map(|span| (span.raw_span.clone(), span.class.clone()))
            .collect::<Vec<_>>();
        let trace_coordinates = trace
            .iter()
            .map(|item| (item.raw_start()..item.raw_end(), item.class().clone()))
            .collect::<Vec<_>>();
        assert_eq!(traced_coordinates, production_coordinates);
        assert_eq!(trace_coordinates, production_coordinates);
    }

    fn fallback_redact_parity_fixture() -> (Session, CleanText, LeakReport, String) {
        let email_raw = "alice@example.invalid";
        let phone_raw = "+1-555-0101";
        let raw_text = format!("{email_raw} A B {phone_raw}");
        let session =
            Session::new_with_session_hex_for_tests(Scope::Ephemeral, [0x01, 0x23, 0x45, 0x67])
                .expect("session");
        let email_token = session
            .tokenize_with_family("counter", &PiiClass::Email, email_raw)
            .expect("email token");
        let phone_class = PiiClass::custom("phone").expect("valid custom class");
        let phone_token = session
            .tokenize_with_family("counter", &phone_class, phone_raw)
            .expect("phone token");
        let clean_text = format!("{email_token} A B {phone_token}");
        let phone_clean_start = clean_text.find(&phone_token).expect("phone token offset");
        let phone_raw_start = raw_text.find(phone_raw).expect("phone raw offset");
        let a_start = clean_text.find("A B").expect("synthetic gap");
        let b_start = a_start + "A ".len();
        let clean = CleanText {
            text: clean_text,
            manifest: vec![
                EmittedTokenSpan::new(0..email_token.len(), 0..email_raw.len(), PiiClass::Email),
                EmittedTokenSpan::new(
                    phone_clean_start..phone_clean_start + phone_token.len(),
                    phone_raw_start..phone_raw_start + phone_raw.len(),
                    phone_class,
                ),
            ]
            .into(),
        };
        let report = LeakReport::from_parts(
            vec![
                LeakSuspect::new(
                    1..2,
                    PiiClass::Name,
                    "parity.fixture",
                    Some(1.0),
                    LeakKind::ClassMismatch {
                        pipeline_class: PiiClass::Email,
                        safety_net_class: PiiClass::Name,
                    },
                    PiiClass::Name.to_canonical_str(),
                    None,
                ),
                LeakSuspect::new(
                    a_start..a_start + 1,
                    PiiClass::Name,
                    "parity.fixture",
                    Some(1.0),
                    LeakKind::Uncovered,
                    PiiClass::Name.to_canonical_str(),
                    None,
                ),
                LeakSuspect::new(
                    b_start..b_start + 1,
                    PiiClass::Name,
                    "parity.fixture",
                    Some(1.0),
                    LeakKind::Uncovered,
                    PiiClass::Name.to_canonical_str(),
                    None,
                ),
            ],
            Vec::new(),
        );
        (session, clean, report, raw_text)
    }

    #[test]
    fn fallback_redact_manifest_desync_has_traced_untraced_parity() {
        let pipeline = Pipeline::builder().build().expect("pipeline");
        let policy = SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact);

        let (traced_session, mut traced_clean, mut traced_report, raw_text) =
            fallback_redact_parity_fixture();
        let mut traced_target = ProtectionTarget::Live(&traced_session);
        let mut trace = ProtectionTraceCollector::new(&raw_text);
        let traced_result = pipeline.apply_safety_net_policy(
            &mut traced_target,
            &mut traced_clean,
            &mut traced_report,
            DocumentKind::Text,
            &[crate::LocaleTag::Global],
            None,
            policy.decision(),
            Some(&mut trace),
        );

        let (untraced_session, mut untraced_clean, mut untraced_report, _) =
            fallback_redact_parity_fixture();
        let mut untraced_target = ProtectionTarget::Live(&untraced_session);
        let untraced_result = pipeline.apply_safety_net_policy(
            &mut untraced_target,
            &mut untraced_clean,
            &mut untraced_report,
            DocumentKind::Text,
            &[crate::LocaleTag::Global],
            None,
            policy.decision(),
            None,
        );

        assert!(traced_result.is_ok());
        assert!(untraced_result.is_ok());
        assert_eq!(traced_clean.text, untraced_clean.text);
        assert_eq!(traced_clean.manifest, untraced_clean.manifest);
        assert_eq!(
            traced_session
                .restore_strict_text(&traced_clean.text)
                .expect("traced output restores"),
            raw_text
        );
        assert_eq!(
            untraced_session
                .restore_strict_text(&untraced_clean.text)
                .expect("untraced output restores"),
            raw_text
        );
    }

    #[test]
    fn genuine_residual_fails_closed_with_traced_untraced_parity() {
        fn fixture() -> (Session, CleanText, LeakReport) {
            let raw = "Dr. Schmidt tail";
            let session =
                Session::new_with_session_hex_for_tests(Scope::Ephemeral, [0x01, 0x23, 0x45, 0x67])
                    .expect("session");
            let clean = CleanText {
                text: raw.to_string(),
                manifest: Vec::new().into(),
            };
            let report = LeakReport::from_parts(
                vec![LeakSuspect::new(
                    0.."Dr. Schmidt".len(),
                    PiiClass::Name,
                    "initial.fixture",
                    Some(1.0),
                    LeakKind::Uncovered,
                    PiiClass::Name.to_canonical_str(),
                    None,
                )],
                Vec::new(),
            );
            (session, clean, report)
        }

        let pipeline = Pipeline::builder()
            .register_safety_net(MarkerSafetyNet {
                id: "residual.fixture",
                marker: "tail",
                class: PiiClass::Name,
            })
            .build()
            .expect("pipeline");
        let policy = SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Strict);
        let raw = "Dr. Schmidt tail";

        let (traced_session, mut traced_clean, mut traced_report) = fixture();
        let mut traced_target = ProtectionTarget::Live(&traced_session);
        let mut trace = ProtectionTraceCollector::new(raw);
        let traced_error = pipeline
            .apply_safety_net_policy(
                &mut traced_target,
                &mut traced_clean,
                &mut traced_report,
                DocumentKind::Text,
                &[crate::LocaleTag::Global],
                None,
                policy.decision(),
                Some(&mut trace),
            )
            .expect_err("genuine traced residual must fail closed");

        let (untraced_session, mut untraced_clean, mut untraced_report) = fixture();
        let mut untraced_target = ProtectionTarget::Live(&untraced_session);
        let untraced_error = pipeline
            .apply_safety_net_policy(
                &mut untraced_target,
                &mut untraced_clean,
                &mut untraced_report,
                DocumentKind::Text,
                &[crate::LocaleTag::Global],
                None,
                policy.decision(),
                None,
            )
            .expect_err("genuine untraced residual must fail closed");

        assert!(matches!(
            traced_error,
            Error::SafetyNetFallback(FallbackReason::ResidualSuspect)
        ));
        assert!(matches!(
            untraced_error,
            Error::SafetyNetFallback(FallbackReason::ResidualSuspect)
        ));
        assert_eq!(traced_clean.text, untraced_clean.text);
        assert_eq!(traced_clean.manifest, untraced_clean.manifest);
        assert_eq!(
            traced_session
                .restore_strict_text(&traced_clean.text)
                .expect("traced failed output remains reversible"),
            raw
        );
        assert_eq!(
            untraced_session
                .restore_strict_text(&untraced_clean.text)
                .expect("untraced failed output remains reversible"),
            raw
        );
    }

    /// The fixture removes a clean byte without recording which original bytes went with it.
    /// That is the one shape a deletion ledger cannot describe, so the layout refuses to guess
    /// and the document fails closed with nothing mutated and no trace item written. A *described*
    /// deletion is a different thing: the layout can place it, and the terminal round plans
    /// through it.
    #[test]
    fn non_affine_manifest_fails_before_mutation_with_traced_untraced_parity() {
        fn fixture() -> (Session, CleanText, LeakReport, String) {
            let (session, mut clean, _, raw) = fallback_redact_parity_fixture();
            let b_start = clean.text.find('B').expect("synthetic gap byte");
            replace_clean_span(&mut clean, b_start..b_start + 1, "", None);
            let a_start = clean.text.find('A').expect("remaining synthetic gap byte");
            let report = LeakReport::from_parts(
                vec![LeakSuspect::new(
                    a_start..a_start + 1,
                    PiiClass::Name,
                    "non-affine.fixture",
                    Some(1.0),
                    LeakKind::Uncovered,
                    PiiClass::Name.to_canonical_str(),
                    None,
                )],
                Vec::new(),
            );
            (session, clean, report, raw)
        }

        let pipeline = Pipeline::builder().build().expect("pipeline");
        let policy = SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact);
        let (traced_session, mut traced_clean, mut traced_report, raw) = fixture();
        let traced_before = (traced_clean.text.clone(), traced_clean.manifest.clone());
        let mut traced_target = ProtectionTarget::Live(&traced_session);
        let mut trace = ProtectionTraceCollector::new(&raw);
        let traced_error = pipeline
            .apply_safety_net_policy(
                &mut traced_target,
                &mut traced_clean,
                &mut traced_report,
                DocumentKind::Text,
                &[crate::LocaleTag::Global],
                None,
                policy.decision(),
                Some(&mut trace),
            )
            .expect_err("traced non-affine manifest must fail closed");

        let (untraced_session, mut untraced_clean, mut untraced_report, _) = fixture();
        let untraced_before = (untraced_clean.text.clone(), untraced_clean.manifest.clone());
        let mut untraced_target = ProtectionTarget::Live(&untraced_session);
        let untraced_error = pipeline
            .apply_safety_net_policy(
                &mut untraced_target,
                &mut untraced_clean,
                &mut untraced_report,
                DocumentKind::Text,
                &[crate::LocaleTag::Global],
                None,
                policy.decision(),
                None,
            )
            .expect_err("untraced non-affine manifest must fail closed");

        for error in [traced_error, untraced_error] {
            assert!(matches!(
                error,
                Error::SafetyNet(SafetyNetError::InvalidOutput { message })
                    if message == "manifest-integrity: undescribed deletion"
            ));
        }
        assert_eq!((traced_clean.text, traced_clean.manifest), traced_before);
        assert_eq!(
            (untraced_clean.text, untraced_clean.manifest),
            untraced_before
        );
        assert!(trace.items.is_empty());
    }

    #[test]
    fn resolve_straddles_both_live_tokens_without_retokenizing_them() {
        let (session, mut clean, _, raw) = fallback_redact_parity_fixture();
        let email_end = clean.manifest[0].clean_span.end;
        let phone_start = clean.manifest[1].clean_span.start;
        let report = LeakReport::from_parts(
            vec![
                LeakSuspect::new(
                    email_end - 1..email_end + 2,
                    PiiClass::Name,
                    "left-straddle.fixture",
                    Some(1.0),
                    LeakKind::PartialBleed {
                        uncovered: email_end..email_end + 2,
                    },
                    PiiClass::Name.to_canonical_str(),
                    None,
                ),
                LeakSuspect::new(
                    phone_start - 2..phone_start + 1,
                    PiiClass::Name,
                    "right-straddle.fixture",
                    Some(1.0),
                    LeakKind::PartialBleed {
                        uncovered: phone_start - 2..phone_start,
                    },
                    PiiClass::Name.to_canonical_str(),
                    None,
                ),
            ],
            Vec::new(),
        );
        let pipeline = Pipeline::builder().build().expect("pipeline");
        let mut target = ProtectionTarget::Live(&session);
        let mut trace = ProtectionTraceCollector::new(&raw);

        let reason = pipeline
            .resolve_safety_net_suspects(
                &mut target,
                &mut clean,
                &report,
                DocumentKind::Text,
                None,
                Some(&mut trace),
            )
            .expect("straddles resolve");

        assert_eq!(reason, None);
        validate_clean_manifest(&clean).expect("manifest remains affine");
        assert_eq!(clean.manifest.len(), 4);
        assert_eq!(trace.items.len(), 2);
        assert_eq!(
            session
                .restore_strict_text(&clean.text)
                .expect("straddles restore"),
            raw
        );
    }

    #[test]
    fn resolve_token_gap_token_protects_only_the_single_uncovered_gap() {
        let (session, mut clean, _, raw) = fallback_redact_parity_fixture();
        let email_end = clean.manifest[0].clean_span.end;
        let phone_start = clean.manifest[1].clean_span.start;
        let report = LeakReport::from_parts(
            vec![LeakSuspect::new(
                email_end - 1..phone_start + 1,
                PiiClass::Name,
                "token-gap-token.fixture",
                Some(1.0),
                LeakKind::PartialBleed {
                    uncovered: email_end..phone_start,
                },
                PiiClass::Name.to_canonical_str(),
                None,
            )],
            Vec::new(),
        );
        let pipeline = Pipeline::builder().build().expect("pipeline");
        let mut target = ProtectionTarget::Live(&session);

        let reason = pipeline
            .resolve_safety_net_suspects(
                &mut target,
                &mut clean,
                &report,
                DocumentKind::Text,
                None,
                None,
            )
            .expect("single gap resolves");

        assert_eq!(reason, None);
        validate_clean_manifest(&clean).expect("manifest remains affine");
        assert_eq!(clean.manifest.len(), 3);
        assert_eq!(
            session
                .restore_strict_text(&clean.text)
                .expect("token-gap-token restores"),
            raw
        );
    }

    #[test]
    fn overlapping_and_nested_resolve_suspects_fail_before_emission() {
        let raw = "Dr. Schmidt tail";
        for spans in [[0..11, 3..11], [3..11, 0..11]] {
            let session =
                Session::new_with_session_hex_for_tests(Scope::Ephemeral, [0x01, 0x23, 0x45, 0x67])
                    .expect("session");
            let mut clean = CleanText {
                text: raw.to_string(),
                manifest: Vec::new().into(),
            };
            let report = LeakReport::from_parts(
                spans
                    .into_iter()
                    .map(|span| {
                        LeakSuspect::new(
                            span,
                            PiiClass::Name,
                            "overlap.fixture",
                            Some(1.0),
                            LeakKind::Uncovered,
                            PiiClass::Name.to_canonical_str(),
                            None,
                        )
                    })
                    .collect(),
                Vec::new(),
            );
            let pipeline = Pipeline::builder().build().expect("pipeline");
            let mut target = ProtectionTarget::Live(&session);
            let mut trace = ProtectionTraceCollector::new(raw);

            let reason = pipeline
                .resolve_safety_net_suspects(
                    &mut target,
                    &mut clean,
                    &report,
                    DocumentKind::Text,
                    None,
                    Some(&mut trace),
                )
                .expect("overlap classification succeeds");

            assert_eq!(reason, Some(FallbackReason::OverlapConflict));
            assert_eq!(clean.text, raw);
            assert!(clean.manifest.is_empty());
            assert!(trace.items.is_empty());
            assert!(session.snapshot_entries().is_empty());
        }
    }

    #[test]
    fn unknown_token_shaped_safety_suspect_falls_back_before_any_emission() {
        let raw_text = "alice@example.invalid tail";
        let existing_token = "<Email_1>";
        let mut clean = CleanText {
            text: format!("{existing_token} tail"),
            manifest: vec![EmittedTokenSpan::new(
                0..existing_token.len(),
                0.."alice@example.invalid".len(),
                PiiClass::Email,
            )]
            .into(),
        };
        let report = LeakReport::from_parts(
            vec![LeakSuspect::new(
                1..2,
                PiiClass::Name,
                "ambiguous.fixture",
                Some(1.0),
                LeakKind::Uncovered,
                PiiClass::Name.to_canonical_str(),
                None,
            )],
            Vec::new(),
        );
        let before_text = clean.text.clone();
        let before_manifest = clean.manifest.clone();
        let pipeline = Pipeline::builder().build().expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut target = ProtectionTarget::Live(&session);
        let mut trace = ProtectionTraceCollector::new(raw_text);

        let reason = pipeline
            .resolve_safety_net_suspects(
                &mut target,
                &mut clean,
                &report,
                DocumentKind::Text,
                None,
                Some(&mut trace),
            )
            .expect("classification succeeds");

        assert_eq!(reason, Some(FallbackReason::OverlapConflict));
        assert_eq!(clean.text, before_text);
        assert_eq!(clean.manifest, before_manifest);
        assert!(trace.items.is_empty());
        assert!(session.snapshot_entries().is_empty());
    }

    #[test]
    fn protection_trace_captures_safety_redact_and_fallback_supersede() {
        let text = "alice@example.invalid met Dr. Schmidt";
        let name_start = text.find("Dr. Schmidt").expect("synthetic name");
        let redact_pipeline = traced_email_pipeline(MarkerSafetyNet {
            id: "name-safety.fixture",
            marker: "Dr. Schmidt",
            class: PiiClass::Name,
        });
        let redact_session = Session::new(Scope::Ephemeral).expect("session");
        let (_, redact_manifest, _, redact_trace) = redact_pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_trace(
                &redact_session,
                text,
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::new(SafetyNetMode::Redact, SafetyNetFallback::Redact),
            )
            .expect("redact trace");
        assert_eq!(redact_trace.len(), 2);
        assert_eq!(redact_trace[1].raw_start(), name_start);
        assert_eq!(redact_trace[1].raw_end(), text.len());
        assert_eq!(redact_trace[1].stage(), "safety_net");
        assert_eq!(redact_trace[1].decision(), "redact");
        assert_eq!(redact_trace[1].action(), "redact");
        // The redaction is the last manifest entry now, standing for exactly the bytes it covered.
        // It used to leave no entry at all, which is what made the trace the only record that the
        // redaction had happened.
        assert_eq!(redact_manifest.len(), 2);
        assert!(redact_manifest[..1]
            .iter()
            .all(|span| span.raw_span.end <= name_start));
        assert_eq!(redact_manifest[1].raw_span, name_start..text.len());
        assert_eq!(redact_manifest[1].class, PiiClass::Name);

        let fallback_pipeline = traced_email_pipeline(ManifestMismatchSafetyNet);
        let fallback_session = Session::new(Scope::Ephemeral).expect("session");
        let (_, fallback_manifest, _, fallback_trace) = fallback_pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_trace(
                &fallback_session,
                "alice@example.invalid",
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact),
            )
            .expect("fallback trace");
        assert_eq!(fallback_manifest.len(), 1);
        assert_eq!(fallback_trace.len(), 1);
        assert_eq!(fallback_trace[0].raw_start(), 0);
        assert_eq!(fallback_trace[0].raw_end(), 21);
        assert_eq!(fallback_trace[0].class(), &PiiClass::Email);
        assert_eq!(fallback_trace[0].stage(), "primary_pipeline");
        assert_eq!(fallback_trace[0].decision(), "policy");
        assert_eq!(fallback_trace[0].action(), "tokenize");
        assert_eq!(
            fallback_trace[0].source_ids(),
            &["email.fixture".to_string()]
        );
    }

    #[test]
    fn merged_safety_net_redaction_keeps_each_suspects_own_bytes() {
        // One net flags two overlapping spans; redact mode merges them into one
        // region. Each suspect must keep the raw bytes its own action covered,
        // and two suspects of one backend stay two entries.
        let text = "alice@example.invalid met Dr. Schmidt";
        let met = text.find("met Dr.").expect("synthetic cue");
        let dr = text.find("Dr. Schmidt").expect("synthetic name");
        let pipeline = Pipeline::builder()
            .detector(detector_with_detections(
                "email.fixture",
                vec![Detection::new(0..21, PiiClass::Email, "email.fixture")],
            ))
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .register_safety_net(MarkersSafetyNet {
                id: "name-pair.fixture",
                markers: &["met Dr.", "Dr. Schmidt"],
            })
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let (_, _, _, trace) = pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_trace(
                &session,
                text,
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::new(SafetyNetMode::Redact, SafetyNetFallback::Redact),
            )
            .expect("redact trace");
        assert_eq!(trace.len(), 2);
        assert_eq!(trace[1].raw_start(), met);
        assert_eq!(trace[1].raw_end(), text.len());
        assert_eq!(trace[1].settlement(), TraceSettlement::SafetyNet);
        assert_eq!(
            trace_roles(&trace[1]),
            vec![
                (
                    "name-pair.fixture",
                    ContributionRole::CoMember,
                    Some(met..met + "met Dr.".len()),
                    None
                ),
                (
                    "name-pair.fixture",
                    ContributionRole::CoMember,
                    Some(dr..text.len()),
                    None
                ),
            ]
        );
    }

    #[test]
    fn protection_evidence_reports_every_candidate_with_its_outcome() {
        let text = "alice@example.invalid";
        let pipeline = Pipeline::builder()
            .detector(FixedDetector {
                detections: vec![
                    Detection::new(0..text.len(), PiiClass::Email, "email.fixture"),
                    Detection::new(0..5, PiiClass::Name, "name.fixture"),
                ],
            })
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(ClassRule::new(PiiClass::Name, Action::Tokenize))
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let (_, _, _, trace, events) = pipeline
            .clean_text_with_safety_net_policy_detect_context_and_protection_evidence(
                &session,
                text,
                &[crate::LocaleTag::Global],
                &DictionaryBundle::default(),
                SafetyNetPolicy::default(),
            )
            .expect("traced clean");
        assert_eq!(trace.len(), 1);
        assert_eq!(events.len(), 2);
        let by_id = |id: &str| {
            events
                .iter()
                .find(|event| event.recognizer_id == id)
                .expect("event")
        };
        assert!(matches!(
            &by_id("email.fixture").outcome,
            CandidateOutcome::Selected { role: ContributionRole::Winner, selection, .. }
                if *selection == (0..text.len())
        ));
        let name = by_id("name.fixture");
        assert_eq!(name.raw_span, 0..5);
        match &name.outcome {
            CandidateOutcome::Defeated {
                defeat, selection, ..
            } => {
                assert_eq!(*selection, 0..text.len());
                assert_eq!(defeat.kind, DefeatKind::Pair);
                assert_eq!(defeat.winner_recognizer, "email.fixture");
            }
            other => panic!("expected a defeat, got {other:?}"),
        }
        // Every trace contribution names the pool candidate whose event places it here.
        for contribution in trace[0].contributions() {
            let original = contribution.original().expect("pool candidate");
            assert!(events.iter().any(|event| {
                event.original == Some(original)
                    && event.recognizer_id == contribution.recognizer_id()
                    && Some(event.raw_span.clone()) == contribution.raw_span()
            }));
        }
    }

    /// `validate_clean_manifest` is defense in depth: `redact_text_with_manifest` emits an entry
    /// for every replacing action, so a pipeline-produced manifest is gap-preserving and this
    /// cannot fire from the public surface. Probe it directly so the check is not unfalsifiable.
    #[test]
    fn validate_clean_manifest_rejects_a_manifest_that_contradicts_its_own_alignment() {
        // "<tok> tail" where the entry claims to stand for 21 raw bytes.
        let sound = CleanText {
            text: "<aabbccdd:Email_1> tail".to_string(),
            manifest: vec![EmittedTokenSpan::new(0..18, 0..21, PiiClass::Email)].into(),
        };
        validate_clean_manifest(&sound).expect("a gap-preserving manifest must validate");

        // Same document, but the second entry's raw_span cannot follow the first: one clean byte
        // separates the entries while four raw bytes do, so the manifest describes a document
        // that cannot exist. This is the shape a rewritten clean span leaves behind.
        let corrupt = CleanText {
            text: "<aabbccdd:Email_1> tail".to_string(),
            manifest: vec![
                EmittedTokenSpan::new(0..18, 0..21, PiiClass::Email),
                EmittedTokenSpan::new(19..23, 25..29, PiiClass::Email),
            ]
            .into(),
        };
        let error = validate_clean_manifest(&corrupt)
            .expect_err("a manifest that contradicts its own alignment must fail closed");
        assert!(
            format!("{error}").contains("manifest-integrity"),
            "manifest corruption must surface as the manifest-integrity class, got {error}"
        );
    }

    /// Ranges the fallback removed, spelled as pairs so a one-element list is still a list.
    fn holes(list: &[(usize, usize)]) -> Vec<Range<usize>> {
        list.iter().map(|(start, end)| *start..*end).collect()
    }

    /// `"abcdefghij"` with `[2,5)` tokenized to a five-byte replacement and `[6,8)` deleted, so
    /// the clean document is `ab<TOK>fij` — 10 bytes that stand for 10 raw bytes through a seam.
    fn deleted_layout() -> CleanLayout {
        CleanLayout::from_parts(
            [EmittedTokenSpan::new(2..7, 2..5, PiiClass::Email)].iter(),
            holes(&[(6, 8)]),
            10,
        )
        .expect("a manifest that agrees with its deletion ledger must lay out")
    }

    #[test]
    fn clean_layout_answers_both_sides_of_a_deletion_seam() {
        let layout = deleted_layout();
        assert_eq!(layout.seams().collect::<Vec<_>>(), [8]);
        // A span starting at the seam begins after the removed range; one ending there ends
        // before it. Same offset, two truthful answers, and the direction picks.
        assert_eq!(layout.boundary(8, Side::Start), Some(8));
        assert_eq!(layout.boundary(8, Side::End), Some(6));
        assert_eq!(layout.boundary(0, Side::Start), Some(0));
        assert_eq!(layout.boundary(2, Side::Start), Some(2));
        assert_eq!(layout.boundary(7, Side::End), Some(5));
        assert_eq!(layout.boundary(10, Side::End), Some(10));
        // Strictly inside the replacement there is no original byte to name.
        assert_eq!(layout.boundary(4, Side::Start), None);
    }

    #[test]
    fn a_span_across_a_seam_maps_to_more_raw_bytes_than_it_has() {
        let layout = deleted_layout();
        // `fi` in the clean document: one byte either side of the seam, four raw bytes apart.
        let across = 7..9;
        let raw = layout
            .map_span(&across)
            .expect("a covering range still exists");
        assert_eq!(raw, 5..9);
        assert!(
            !resolution_gap_is_contiguous(&across, &raw),
            "a resolution across a seam must fail the contiguity invariant, not be tokenized"
        );
        // The same two bytes, entirely after the seam, are contiguous and resolvable.
        let after = 8..10;
        let raw = layout.map_span(&after).expect("surviving bytes map");
        assert_eq!(raw, 8..10);
        assert!(resolution_gap_is_contiguous(&after, &raw));
    }

    #[test]
    fn raw_ranges_rebase_only_while_they_stay_one_plain_run() {
        let layout = deleted_layout();
        assert_eq!(layout.plain_clean_span_of_raw(&(8..10)), Some(8..10));
        assert_eq!(layout.plain_clean_span_of_raw(&(5..6)), Some(7..8));
        // Split by the seam, and inside the replacement: neither is a run of plain output.
        assert_eq!(layout.plain_clean_span_of_raw(&(5..9)), None);
        assert_eq!(layout.plain_clean_span_of_raw(&(3..4)), None);
    }

    #[test]
    fn clean_layout_rejects_a_manifest_that_contradicts_its_deletion_ledger() {
        // The same entry, but the ledger says the removed range sits where the entry does.
        let error = CleanLayout::from_parts(
            [EmittedTokenSpan::new(2..7, 2..5, PiiClass::Email)].iter(),
            holes(&[(3, 4)]),
            10,
        )
        .expect_err("an entry sharing raw bytes with a removed range cannot both be true");
        assert!(format!("{error}").contains("manifest-integrity"), "{error}");

        // Entry clean start that the raw-order reconstruction cannot reach.
        let error = CleanLayout::from_parts(
            [EmittedTokenSpan::new(4..9, 2..5, PiiClass::Email)].iter(),
            holes(&[(6, 8)]),
            10,
        )
        .expect_err("an entry the layout cannot place must fail closed");
        assert!(format!("{error}").contains("manifest-integrity"), "{error}");
    }

    #[test]
    fn overlapping_removed_ranges_are_one_seam() {
        // A terminal deletion of a span that abuts an existing seam re-covers its raw bytes.
        let layout =
            CleanLayout::from_parts([].iter(), holes(&[(2, 5), (4, 7)]), 6).expect("union");
        assert_eq!(layout.seams().collect::<Vec<_>>(), [2]);
        assert_eq!(layout.boundary(2, Side::Start), Some(7));
        assert_eq!(layout.boundary(2, Side::End), Some(2));
    }

    /// A `CleanText` whose entries cannot both be true: one clean byte separates them while four
    /// raw bytes do. No document has this shape, which is exactly why only a direct call can
    /// present it to the checks.
    fn inconsistent_clean_text() -> CleanText {
        CleanText {
            text: "<aabbccdd:Email_1> tail".to_string(),
            manifest: vec![
                EmittedTokenSpan::new(0..18, 0..21, PiiClass::Email),
                EmittedTokenSpan::new(19..23, 25..29, PiiClass::Email),
            ]
            .into(),
        }
    }

    fn probe_report() -> LeakReport {
        LeakReport::from_parts(
            vec![LeakSuspect::new(
                19..23,
                PiiClass::Email,
                "probe",
                Some(0.99),
                LeakKind::Uncovered,
                "private_email",
                None,
            )],
            Vec::new(),
        )
    }

    fn assert_manifest_integrity(error: Error) {
        assert!(
            format!("{error}").contains("manifest-integrity"),
            "expected the manifest-integrity class, got {error}"
        );
    }

    #[test]
    fn terminal_manifest_rejects_forged_ownership_lengths_bounds_and_ordering() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let token = session.tokenize(&PiiClass::Name, "seed").unwrap();
        let target = ProtectionTarget::Live(&session);
        let sound = || CleanText {
            text: format!("{token} gap {token}"),
            manifest: vec![
                EmittedTokenSpan::new(0..token.len(), 8..12, PiiClass::Name),
                EmittedTokenSpan::new(token.len() + 5..2 * token.len() + 5, 20..24, PiiClass::Name),
            ]
            .into(),
        };
        let before = CleanText {
            text: format!("barrier {token} gapgap {token}"),
            manifest: vec![
                EmittedTokenSpan::new(8..8 + token.len(), 8..12, PiiClass::Name),
                EmittedTokenSpan::new(
                    16 + token.len()..16 + 2 * token.len(),
                    20..24,
                    PiiClass::Name,
                ),
            ]
            .into(),
        };
        let provenance = TerminalManifestProvenance::capture(&target, &before).unwrap();
        validate_terminal_manifest(&target, &sound(), &provenance).unwrap();
        assert_manifest_integrity(validate_clean_manifest(&sound()).unwrap_err());
        for corruption in 0..14 {
            let mut clean = sound();
            match corruption {
                0 => clean.text.replace_range(0..1, "!"), // Unknown spelling, same bounds.
                1 => clean.manifest[0].raw_span.end -= 1, // Wrong restore length.
                2 => clean.manifest[0].raw_span = 8..8,
                3 => clean.manifest[0].raw_span.start = 13,
                4 => clean.manifest[1].raw_span = 10..14, // Raw overlap.
                5 => clean.manifest[1].raw_span = 21..25, // Beyond original bound.
                6 => clean.manifest[1].raw_span = 12..16, // Clean gap grew.
                7 => clean.manifest.swap(0, 1),
                8 => clean.manifest[1].clean_span.start = 0, // Clean overlap.
                9 => clean.manifest[1].clean_span.end += 1,
                10 => clean.text.push('x'), // Trailing gap grew.
                11 => clean.manifest[1].clean_span.start = clean.manifest[1].clean_span.end,
                12 => clean.manifest[1].clean_span.start = clean.manifest[1].clean_span.end + 1,
                13 => {
                    // Boundary splits a UTF-8 character.
                    clean.text.push('é');
                    clean.manifest[1].clean_span.end += 1;
                }
                _ => unreachable!(),
            }
            assert_manifest_integrity(
                validate_terminal_manifest(&target, &clean, &provenance).unwrap_err(),
            );
        }
        let foreign_session = Session::new(Scope::Ephemeral).unwrap();
        let foreign_target = ProtectionTarget::Live(&foreign_session);
        assert_manifest_integrity(
            validate_terminal_manifest(&foreign_target, &sound(), &provenance).unwrap_err(),
        );
        assert_eq!(session.tokens().len(), 1);
    }

    #[test]
    fn terminal_manifest_requires_exact_retained_primary_provenance() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let token = session.tokenize(&PiiClass::Name, "seed").unwrap();
        let other_token = session.tokenize(&PiiClass::Name, "reed").unwrap();
        let target = ProtectionTarget::Live(&session);
        for replacement in ["[REDACTED]", "[EMAIL]"] {
            let n = replacement.len();
            let before = CleanText {
                text: format!("seed {replacement} barrier {token} tail"),
                manifest: vec![
                    EmittedTokenSpan::new(5..5 + n, 5..12, PiiClass::Email),
                    EmittedTokenSpan::new(14 + n..14 + n + token.len(), 21..25, PiiClass::Name),
                ]
                .into(),
            };
            let provenance = TerminalManifestProvenance::capture(&target, &before).unwrap();
            let sound = || CleanText {
                text: format!("{replacement}{token} tail"),
                manifest: vec![
                    EmittedTokenSpan::new(0..n, 5..12, PiiClass::Email),
                    EmittedTokenSpan::new(n..n + token.len(), 21..25, PiiClass::Name),
                ]
                .into(),
            };
            validate_terminal_manifest(&target, &sound(), &provenance).unwrap();
            for corruption in 0..8 {
                let mut clean = sound();
                match corruption {
                    0 => clean.text.replace_range(0..1, "!"),
                    1 => clean.manifest[0].class = PiiClass::Name,
                    2 => clean.manifest[0].raw_span = 4..11,
                    3 => clean.manifest[0].clean_span.end -= 1,
                    4 => clean.manifest.push(EmittedTokenSpan::new(
                        n + token.len() + 1..clean.text.len(),
                        26..30,
                        PiiClass::Name,
                    )), // Previously unmanifested raw text is not a retained replacement.
                    5 => clean.text.replace_range(n..n + token.len(), &other_token),
                    6 => clean.manifest[0].raw_span.end += 1,
                    7 => clean.manifest.swap(0, 1),
                    _ => unreachable!(),
                }
                assert_manifest_integrity(
                    validate_terminal_manifest(&target, &clean, &provenance).unwrap_err(),
                );
            }
            // Deleting a whole primary replacement is allowed; the surviving token keeps its raw span.
            let survivor = CleanText {
                text: format!("{token} tail"),
                manifest: vec![EmittedTokenSpan::new(
                    0..token.len(),
                    21..25,
                    PiiClass::Name,
                )]
                .into(),
            };
            validate_terminal_manifest(&target, &survivor, &provenance).unwrap();
        }
    }

    /// Call-site coverage for the resolve-entry precondition.
    ///
    /// Everything after it — live-token classification, suspect/manifest agreement, clean-to-raw
    /// mapping — reads the manifest as ground truth, so the entry check is what makes those
    /// decisions trustworthy. Driven directly because no reachable input can corrupt the manifest.
    #[test]
    fn resolve_safety_net_suspects_refuses_a_proven_inconsistent_manifest() {
        let pipeline = Pipeline::builder()
            .rule(DefaultRule::new(Action::Preserve))
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut target = ProtectionTarget::Live(&session);
        let mut clean = inconsistent_clean_text();

        let error = pipeline
            .resolve_safety_net_suspects(
                &mut target,
                &mut clean,
                &probe_report(),
                DocumentKind::Text,
                None,
                None,
            )
            .expect_err("resolution on a proven-inconsistent manifest must fail closed");
        assert_manifest_integrity(error);
    }

    /// Call-site coverage for the follow-up-verdict precondition.
    ///
    /// This one classifies residual suspects as protected-or-not by asking the manifest which
    /// spans are live tokens, so a manifest that lies would silently downgrade real residue to a
    /// no-op.
    #[test]
    fn post_resolution_fallback_reason_refuses_a_proven_inconsistent_manifest() {
        let pipeline = Pipeline::builder()
            .rule(DefaultRule::new(Action::Preserve))
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut target = ProtectionTarget::Live(&session);
        let clean = inconsistent_clean_text();

        let error = pipeline
            .post_resolution_fallback_reason(
                &mut target,
                &clean,
                &probe_report(),
                DocumentKind::Text,
                None,
            )
            .expect_err("a follow-up verdict on a proven-inconsistent manifest must fail closed");
        assert_manifest_integrity(error);
    }

    /// The redact path derives its deletion spans from manifest coordinates
    /// (`expand_span_to_overlapping_manifest_entries`), so it must refuse a manifest that is
    /// already proven inconsistent: expanding against a manifest that misdescribes the document
    /// can delete the wrong bytes and leave the flagged PII in place.
    ///
    /// No public-API fixture can present a corrupt manifest to this path — the primary pass is
    /// gap-preserving by construction — so the precondition is probed here, at the call site, to
    /// keep it falsifiable rather than unverifiable.
    #[test]
    fn redact_safety_net_suspects_refuses_a_proven_inconsistent_manifest() {
        let pipeline = Pipeline::builder()
            .rule(DefaultRule::new(Action::Preserve))
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut target = ProtectionTarget::Live(&session);
        let mut clean = inconsistent_clean_text();

        let error = pipeline
            .redact_safety_net_suspects(
                &mut target,
                &mut clean,
                &redaction_suspects(&probe_report()),
                DocumentKind::Text,
                None,
                None,
                false,
                None,
            )
            .expect_err("redaction on a proven-inconsistent manifest must fail closed");
        assert_manifest_integrity(error);
    }

    /// A 32-byte document holding one emitted token at clean `10..28`. The manifest entry is
    /// gap-preserving by construction, so every precondition ahead of the apply loop passes and
    /// the test isolates the apply loop itself.
    fn overlapping_expansion_clean_text() -> CleanText {
        CleanText {
            text: "Dr Schmidt<aabbccdd:Email_1> end".to_string(),
            manifest: vec![EmittedTokenSpan::new(10..28, 10..24, PiiClass::Email)].into(),
        }
    }

    /// The original-request document `overlapping_expansion_clean_text` describes: raw `10..24`
    /// is the 14 bytes the emitted token stands for.
    const OVERLAPPING_EXPANSION_RAW: &str = "Dr Schmidtalice@exam.inv end";

    /// Two suspects that each touch the emitted token at clean `10..28`, so
    /// `expand_span_to_overlapping_manifest_entries` widens them to `0..28` and `5..28` — spans
    /// that overlap while their pre-expansion starts (0, 5) are ascending.
    fn overlapping_expansion_report() -> LeakReport {
        LeakReport::from_parts(
            vec![
                LeakSuspect::new(
                    0..12,
                    PiiClass::Name,
                    "probe.a",
                    Some(0.99),
                    LeakKind::Uncovered,
                    "person",
                    None,
                ),
                LeakSuspect::new(
                    5..15,
                    PiiClass::Email,
                    "probe.b",
                    Some(0.99),
                    LeakKind::Uncovered,
                    "private_email",
                    None,
                ),
            ],
            Vec::new(),
        )
    }

    /// Canonical reproducer for the plan-then-apply span-staleness defect.
    ///
    /// The pass plans every span against the UNMUTATED document (it must — `map_clean_span_to_raw`
    /// needs original coordinates) and then applies right-to-left. That is sound only while the
    /// plans are ascending AND disjoint, and manifest expansion can widen two nearby suspects onto
    /// the same emitted token, breaking both properties. Applying the later plan first shrinks the
    /// document, and the earlier plan's frozen `end` then indexes past it: the production panic
    /// `range end index 260 out of range for slice of length 235`.
    ///
    /// Redaction only ever removes bytes, so applying two overlapping deletions means removing
    /// their union — the merged region is not an approximation, it is the same result a correct
    /// sequential application would reach. PII-free and deterministic: no corpus, no model, no
    /// feature gate.
    #[test]
    fn redact_safety_net_suspects_merges_overlapping_expanded_spans() {
        let pipeline = Pipeline::builder()
            .rule(DefaultRule::new(Action::Preserve))
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut target = ProtectionTarget::Live(&session);
        let mut clean = overlapping_expansion_clean_text();

        pipeline
            .redact_safety_net_suspects(
                &mut target,
                &mut clean,
                &redaction_suspects(&overlapping_expansion_report()),
                DocumentKind::Text,
                None,
                None,
                false,
                None,
            )
            .expect("overlapping redaction spans must merge rather than fail, and never panic");

        // Union of 0..28 and 5..28: everything up to the end of the emitted token is replaced and
        // only the untouched tail survives. Both suspects' bytes are gone — merging never redacts
        // less than applying the plans separately would have — and one merged region is one
        // marker, not two.
        assert_eq!(clean.text, "[REDACTED:name] end");
        let records = clean.manifest.records();
        assert_eq!(
            records.len(),
            1,
            "the emitted token was inside the redacted region, so only the marker may stand there"
        );
        assert_eq!(records[0].emitted.class, PiiClass::Name);
        assert_eq!(records[0].emitted.raw_span, 0..24);
    }

    /// A merged region must stay auditable: one protection-trace item covering the union, carrying
    /// EVERY contributing suspect id, and one audit row per suspect.
    ///
    /// This is a strict improvement on the pre-fix behaviour. `ProtectionTraceCollector::record`
    /// evicts items whose raw spans overlap, so two overlapping plans silently dropped the first
    /// suspect's trace item — a suspect that drove a redaction vanished from the trace.
    #[test]
    fn redact_safety_net_suspects_traces_a_merged_region_under_every_source_id() {
        let entries = Arc::new(Mutex::new(Vec::new()));
        let pipeline = Pipeline::builder()
            .rule(DefaultRule::new(Action::Preserve))
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut target = ProtectionTarget::Live(&session);
        let mut clean = overlapping_expansion_clean_text();
        let mut trace = ProtectionTraceCollector::new(OVERLAPPING_EXPANSION_RAW);

        pipeline
            .redact_safety_net_suspects(
                &mut target,
                &mut clean,
                &redaction_suspects(&overlapping_expansion_report()),
                DocumentKind::Text,
                None,
                None,
                true,
                Some(&mut trace),
            )
            .expect("overlapping redaction spans must merge rather than fail, and never panic");

        let items = trace
            .finish(&clean.manifest.projection().spans)
            .expect("protection trace");
        assert_eq!(items.len(), 1, "a merged region is one redaction, one item");
        // Clean 0..28 maps back through the unmutated manifest to original bytes 0..24, so #402's
        // original-coordinate contract still holds for a merged plan.
        assert_eq!(items[0].raw_start(), 0);
        assert_eq!(items[0].raw_end(), 24);
        assert_eq!(items[0].action(), "redact");
        assert_eq!(
            items[0].source_ids(),
            &["probe.a".to_string(), "probe.b".to_string()],
            "every suspect that drove the merged deletion must be attributable"
        );
        assert_eq!(
            items[0].class(),
            &PiiClass::Name,
            "a merged region carries the class of its lowest-offset contributing suspect"
        );
        assert_eq!(
            entries.lock().unwrap().len(),
            2,
            "merging deletions must not merge away audit rows: one per suspect"
        );
    }

    /// A chain of pairwise overlaps must collapse into ONE region, not into pairs that still
    /// overlap each other. Each plan is compared against the running region's end, so `0..10`,
    /// `8..20`, `18..30` become a single `0..30`.
    ///
    /// Merging must also reorder: `expand_span_to_overlapping_manifest_entries` only ever moves a
    /// start left, so plans can arrive out of ascending order even when they end up disjoint. The
    /// trailing `40..45` proves a disjoint region survives untouched and lands after the merged
    /// one, which is what makes the reverse-apply order sound.
    #[test]
    fn merge_overlapping_redaction_plans_collapses_chains_and_orders_regions() {
        let report = LeakReport::from_parts(
            vec![
                LeakSuspect::new(
                    0..1,
                    PiiClass::Name,
                    "probe.a",
                    None,
                    LeakKind::Uncovered,
                    "person",
                    None,
                ),
                LeakSuspect::new(
                    0..1,
                    PiiClass::Email,
                    "probe.b",
                    None,
                    LeakKind::Uncovered,
                    "private_email",
                    None,
                ),
                LeakSuspect::new(
                    0..1,
                    PiiClass::Email,
                    "probe.c",
                    None,
                    LeakKind::Uncovered,
                    "private_email",
                    None,
                ),
                LeakSuspect::new(
                    0..1,
                    PiiClass::Email,
                    "probe.d",
                    None,
                    LeakKind::Uncovered,
                    "private_email",
                    None,
                ),
            ],
            Vec::new(),
        );
        let suspects = redaction_suspects(&report);
        // Deliberately not ascending on the way in.
        let plans = vec![
            planned_redaction(suspects[2], 18..30, 18..30),
            planned_redaction(suspects[0], 0..10, 0..10),
            planned_redaction(suspects[3], 40..45, 40..45),
            planned_redaction(suspects[1], 8..20, 8..20),
        ];

        let merged = merge_overlapping_redaction_plans(plans);

        assert_eq!(merged.len(), 2, "the overlap chain is one region");
        assert_eq!(merged[0].clean_span, 0..30);
        assert_eq!(merged[0].raw_span, 0..30);
        assert_eq!(
            merged[0]
                .suspects
                .iter()
                .map(|suspect| suspect.safety_net_id.as_str())
                .collect::<Vec<_>>(),
            vec!["probe.a", "probe.b", "probe.c"],
            "contributing suspects stay ordered by clean-span start"
        );
        assert_eq!(merged[1].clean_span, 40..45);
        assert_eq!(merged[1].suspects.len(), 1);
        // The postcondition the reverse-apply loop depends on.
        assert!(
            merged
                .windows(2)
                .all(|pair| pair[0].clean_span.end <= pair[1].clean_span.start),
            "regions must come out ascending and disjoint"
        );
    }

    fn planned_redaction<'a>(
        suspect: &'a LeakSuspect,
        clean_span: Range<usize>,
        raw_span: Range<usize>,
    ) -> PlannedSafetyNetRedaction<'a> {
        PlannedSafetyNetRedaction {
            suspects: vec![suspect],
            suspect_raw_spans: vec![raw_span.clone()],
            clean_span,
            raw_span,
        }
    }

    /// The fallback promises to remove a raw range, then writes its marker exactly on it. That
    /// marker is the promise KEPT. `FallbackPromise::survivors` must not report it, or every
    /// fallback redaction would read as a broken promise the moment anything looked.
    ///
    /// Driven directly because no integration test can tell the difference by outcome: every
    /// terminal suspect that reaches the marker is either dropped as protected or denied as
    /// unjudgeable before the survivor clause matters. The one place it would decide alone -- the
    /// byte check after a terminal redaction -- is unreachable now that markers leave no seam.
    /// Unfalsifiable-by-outcome is exactly when a guard needs a direct test.
    ///
    /// Mutation: drop the marker skip in `survivors` and this fails with the marker span reported.
    #[test]
    fn fallback_promise_does_not_count_its_own_marker_as_a_survivor() {
        let pipeline = Pipeline::builder()
            .rule(DefaultRule::new(Action::Preserve))
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut target = ProtectionTarget::Live(&session);
        let mut clean = CleanText {
            text: "keep flagged keep".to_string(),
            manifest: Ledger::default(),
        };
        let suspect = LeakSuspect::new(
            5..12,
            PiiClass::Name,
            "probe.promise",
            Some(1.0),
            LeakKind::Uncovered,
            "person",
            None,
        );
        let promise = FallbackPromise::capture(&clean, &[&suspect]).expect("capture");
        pipeline
            .redact_safety_net_suspects(
                &mut target,
                &mut clean,
                &[&suspect],
                DocumentKind::Text,
                None,
                Some(FallbackReason::ResidualSuspect),
                false,
                None,
            )
            .expect("redact");
        assert_eq!(clean.text, "keep [REDACTED:name] keep");

        let layout = CleanLayout::of(&clean).expect("layout");
        assert_eq!(
            promise.survivors(&clean, &layout),
            Vec::<Range<usize>>::new(),
            "the marker standing on the promised range is the promise kept, not a survivor"
        );

        // The control: a genuine survivor is still reported. Put the flagged bytes back where
        // the marker is and the same promise must see them.
        let broken = CleanText {
            text: "keep flagged keep".to_string(),
            manifest: Ledger::default(),
        };
        let layout = CleanLayout::of(&broken).expect("layout");
        assert_eq!(
            promise.survivors(&broken, &layout),
            vec![5..12],
            "flagged bytes still standing on the promised range are a broken promise"
        );
    }

    /// A document that merely TYPES `[REDACTED:name]` gains no protection from having typed it.
    ///
    /// `recorded_redaction_markers` takes its authority from the manifest, not from the text, and
    /// that distinction is the whole guard. If it scanned the clean text instead, any document
    /// could wrap real PII in a well-formed marker body -- `[REDACTED:john-smith]` is inside the
    /// grammar -- and every net finding inside it would be dropped as "already protected", which
    /// ships those bytes raw. Text and manifest are indistinguishable by looking at the text.
    ///
    /// The control is the same bytes once gaze has actually written and recorded a marker there:
    /// then, and only then, the suspect is protected.
    ///
    /// Mutation: make `recorded_redaction_markers` scan the text (e.g. through
    /// `redaction_marker_spans`) instead of the manifest, and the first assertion goes RED.
    #[test]
    fn a_marker_typed_by_the_document_protects_nothing() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let target = ProtectionTarget::Live(&session);
        let marker = gaze_types::redaction_marker::redaction_marker(&PiiClass::Name);

        let typed = CleanText {
            text: format!("note {marker} end"),
            manifest: Ledger::default(),
        };
        let inside = LeakSuspect::new(
            5 + "[REDACTED:".len()..5 + "[REDACTED:".len() + "name".len(),
            PiiClass::Name,
            "probe.typed",
            Some(1.0),
            LeakKind::Uncovered,
            "person",
            None,
        );
        assert_eq!(&typed.text[inside.span.clone()], "name");
        assert!(
            !suspect_is_already_protected(&target, &typed, &inside),
            "a marker the document typed is text, not gaze's own output"
        );

        // Control: gaze writes and records the marker itself, and the same span is protected.
        let pipeline = Pipeline::builder()
            .rule(DefaultRule::new(Action::Preserve))
            .build()
            .expect("pipeline");
        let mut recorded = CleanText {
            text: "note flagged end".to_string(),
            manifest: Ledger::default(),
        };
        let flagged = LeakSuspect::new(
            5..12,
            PiiClass::Name,
            "probe.recorded",
            Some(1.0),
            LeakKind::Uncovered,
            "person",
            None,
        );
        pipeline
            .redact_safety_net_suspects(
                &mut ProtectionTarget::Live(&session),
                &mut recorded,
                &[&flagged],
                DocumentKind::Text,
                None,
                Some(FallbackReason::ResidualSuspect),
                false,
                None,
            )
            .expect("redact");
        assert_eq!(recorded.text, format!("note {marker} end"));
        assert!(
            suspect_is_already_protected(&target, &recorded, &inside),
            "a marker gaze recorded does protect the bytes inside it"
        );
    }

    /// `replace_clean_span_checked` is the floor under both safety-net apply loops: a span that no
    /// longer fits the live document must surface the closed `SafetyNetSpanInvalid` variant, never
    /// panic out of `String::replace_range`.
    ///
    /// Unreachable from either pass today — resolve proves its plans disjoint and redact merges
    /// overlapping ones — so it is driven directly, the same way `validate_clean_manifest`'s
    /// call-site preconditions are, to keep the guard falsifiable rather than unverifiable.
    #[test]
    fn replace_clean_span_checked_refuses_a_span_past_the_live_text() {
        let mut clean = CleanText {
            text: "Dr Schmidt".to_string(),
            manifest: Vec::new().into(),
        };

        let error = replace_clean_span_checked(&mut clean, 0..28, "", None)
            .expect_err("a span past the live text must fail closed, not panic");
        assert!(
            matches!(
                error,
                Error::SafetyNetSpanInvalid {
                    start: 0,
                    end: 28,
                    text_len: 10
                }
            ),
            "expected the closed span-invalid variant, got {error}"
        );
        assert_eq!(clean.text, "Dr Schmidt", "a refused span must not mutate");

        // A span off a char boundary is the other way `replace_range` panics.
        let mut multibyte = CleanText {
            text: "Grüße".to_string(),
            manifest: Vec::new().into(),
        };
        assert!(
            matches!(
                replace_clean_span_checked(&mut multibyte, 0..3, "", None),
                Err(Error::SafetyNetSpanInvalid { .. })
            ),
            "a span splitting a multi-byte char must fail closed"
        );

        // An in-bounds span still applies.
        replace_clean_span_checked(&mut clean, 0..3, "", None).expect("an in-bounds span applies");
        assert_eq!(clean.text, "Schmidt");
    }

    /// A resolution replaces raw bytes with a token restoring to exactly those bytes, so the
    /// restored document is byte-identical before and after. Probed directly for the same reason.
    #[test]
    fn assert_resolution_preserved_restore_rejects_a_changed_restore() {
        assert_resolution_preserved_restore(
            "alice@example.invalid tail",
            "alice@example.invalid tail",
        )
        .expect("an unchanged restore must pass");
        let error = assert_resolution_preserved_restore(
            "alice@example.invalid tail",
            "alice@example.invalid",
        )
        .expect_err("a resolution that changed the restored document must fail closed");
        assert!(
            format!("{error}").contains("manifest-integrity"),
            "broken restore must surface as the manifest-integrity class, got {error}"
        );
    }

    /// The safety-net `raw_label` is stored in audit rows and matched by
    /// `gaze audit --raw-label`, so it keeps the historical class spelling.
    #[cfg(feature = "bundled-recognizers")]
    #[test]
    fn model_span_raw_label_keeps_the_historical_class_spelling() {
        // OPF maps `private_phone` to the safety-net phone class.
        let class = gaze_types::SafetyNetPiiClass::Phone.to_pii_class();
        let span = ModelSpan {
            text: "+1-212-555-0104".into(),
            byte_range: 6..21,
            class,
            confidence: Some(0.9),
            model_name: "opf".into(),
        };
        let suspect = model_span_to_suspect(span, "opf", &Manifest::from_spans(Vec::new()), None)
            .expect("an uncovered span is a suspect");
        assert_eq!(suspect.raw_label, "Custom(\"phone\")");
    }

    #[test]
    fn address_anchor_kind_treats_every_postal_code_spelling_as_a_postcode() {
        use crate::address_block::AnchorKind;

        let pipeline = Pipeline::builder().build().unwrap();
        let registry = pipeline.registry();
        let locales = [crate::LocaleTag::EnUs];
        for class in [PiiClass::PostalCode, PiiClass::Custom("postal_code".into())] {
            assert_eq!(
                address_anchor_kind(&class, "00096", registry, &locales),
                AnchorKind::Postcode,
                "{class:?}"
            );
        }
        assert_eq!(
            address_anchor_kind(&PiiClass::Location, "Brinmoor", registry, &locales),
            AnchorKind::Place
        );
    }

    #[test]
    fn generalize_token_custom_class_preserves_identity() {
        // Regression guard: custom classes must not collapse to an indistinct [PII].
        assert_eq!(generalize_token(&PiiClass::Custom("foo".into())), "[FOO]");
        assert_eq!(
            generalize_token(&PiiClass::custom("phone").unwrap()),
            "[PHONE]"
        );
        assert_eq!(
            generalize_token(&PiiClass::custom("postal_code").unwrap()),
            "[POSTAL_CODE]"
        );
        assert_eq!(
            generalize_token(&PiiClass::family("payment-card-or-iban")),
            "[FAMILY:PAYMENT-CARD-OR-IBAN]"
        );
    }

    #[test]
    fn skip_class_gating_skips_only_observer_mode() {
        let calls = Arc::new(AtomicUsize::new(0));
        let pipeline = Pipeline::builder()
            .detector(detector_with_detections(
                "email.global",
                vec![Detection::new(6..27, PiiClass::Email, "email.global")],
            ))
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .register_safety_net(CountingSafetyNet {
                calls: Arc::clone(&calls),
            })
            .enable_skip_class_gating()
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let dictionaries = DictionaryBundle::default();
        pipeline
            .clean_with_safety_net_policy_detect_context(
                &session,
                RawDocument::Text("Reach alice@example.invalid".to_string()),
                &[crate::LocaleTag::Global],
                &dictionaries,
                SafetyNetPolicy::new(SafetyNetMode::Strict, SafetyNetFallback::Redact),
            )
            .expect("observer safety net");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        pipeline
            .clean_with_safety_net_policy_detect_context(
                &session,
                RawDocument::Text("Reach alice@example.invalid".to_string()),
                &[crate::LocaleTag::Global],
                &dictionaries,
                SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact),
            )
            .expect("resolve safety net");
        assert!(calls.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn observer_gate_preserves_clean_output_and_locale_coverage_report() {
        struct LocaleNet {
            calls: Arc<AtomicUsize>,
            locales: Vec<crate::LocaleTag>,
        }
        impl SafetyNet for LocaleNet {
            fn id(&self) -> &str {
                "locale-counting"
            }
            fn supported_locales(&self) -> &[crate::LocaleTag] {
                &self.locales
            }
            fn check(
                &self,
                _text: &str,
                _context: SafetyNetContext<'_>,
            ) -> std::result::Result<Vec<LeakSuspect>, SafetyNetError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }
        }

        let prefix = "7".repeat(512);
        let input = format!("{prefix} Reach alice@example.invalid");
        for locale in [crate::LocaleTag::Global, crate::LocaleTag::DeDe] {
            for mode in [
                SafetyNetMode::Strict,
                SafetyNetMode::Tolerant,
                SafetyNetMode::Redact,
                SafetyNetMode::Resolve,
            ] {
                let session = Session::new(Scope::Ephemeral).expect("session");
                let mut baseline = None;
                for enabled in [false, true] {
                    let calls = Arc::new(AtomicUsize::new(0));
                    let pipeline = Pipeline::builder()
                        .detector(detector_with_detections(
                            "email.global",
                            vec![Detection::new(519..540, PiiClass::Email, "email.global")],
                        ))
                        .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
                        .rule(DefaultRule::new(Action::Preserve))
                        .register_safety_net(LocaleNet {
                            calls: Arc::clone(&calls),
                            locales: vec![locale.clone()],
                        })
                        .build()
                        .expect("pipeline")
                        .with_pipeline_optimizations(
                            PipelineOptimizationConfig::new().with_capitals_heuristic_gate(enabled),
                        );
                    let (clean, spans, report) = pipeline
                        .clean_with_safety_net_policy_detect_context(
                            &session,
                            RawDocument::Text(input.clone()),
                            &[crate::LocaleTag::Global],
                            &DictionaryBundle::default(),
                            SafetyNetPolicy::new(mode, SafetyNetFallback::Strict),
                        )
                        .expect("clean");
                    let CleanDocument::Text(text) = clean else {
                        panic!("expected text");
                    };
                    assert!(!text.contains("alice@example.invalid"));
                    assert_eq!(spans.len(), 1);
                    assert_eq!(
                        report.stats.locale_skipped_count,
                        usize::from(locale == crate::LocaleTag::DeDe)
                    );
                    let skipped = locale == crate::LocaleTag::DeDe
                        || (enabled
                            && matches!(mode, SafetyNetMode::Strict | SafetyNetMode::Tolerant));
                    assert_eq!(calls.load(Ordering::SeqCst) == 0, skipped);
                    let actual = (text, spans, report);
                    if let Some(expected) = &baseline {
                        assert_eq!(
                            &actual, expected,
                            "gate changed output for {locale:?}/{mode:?}"
                        );
                    } else {
                        baseline = Some(actual);
                    }
                }
            }
        }
    }

    #[test]
    fn capitals_gate_fails_closed_for_unsupported_locale() {
        let calls = Arc::new(AtomicUsize::new(0));
        let pipeline = Pipeline::builder()
            .register_safety_net(CountingSafetyNet {
                calls: Arc::clone(&calls),
            })
            .enable_capitals_heuristic_gate()
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let dictionaries = DictionaryBundle::default();
        let err = pipeline
            .clean_with_safety_net_policy_detect_context(
                &session,
                RawDocument::Text("مرحبا".to_string()),
                &[crate::LocaleTag::Other("ar-SA".to_string())],
                &dictionaries,
                SafetyNetPolicy::new(SafetyNetMode::Strict, SafetyNetFallback::Redact),
            )
            .expect_err("unsupported capitals locale must fail closed");
        assert!(matches!(
            err,
            Error::UnsupportedCapitalHeuristicLocale { locale } if locale == "ar-SA"
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn prefix_cache_option_rescans_with_recognizer_audit_provenance() {
        struct NameRecognizer;
        impl Recognizer for NameRecognizer {
            fn id(&self) -> &str {
                "name.fixture"
            }
            fn supported_class(&self) -> &PiiClass {
                &PiiClass::Name
            }
            fn detect(
                &self,
                input: &str,
                _ctx: &DetectContext<'_>,
            ) -> std::result::Result<Vec<Candidate>, gaze_types::DetectError> {
                Ok(input
                    .find("Dr. Schmidt")
                    .map(|start| {
                        Candidate::new(
                            start..start + "Dr. Schmidt".len(),
                            PiiClass::Name,
                            self.id(),
                            1.0,
                            0,
                            None,
                            self.token_family(),
                            self.id(),
                            ConflictTier::None,
                            Vec::new(),
                        )
                    })
                    .into_iter()
                    .collect())
            }
            fn token_family(&self) -> &str {
                "counter"
            }
        }
        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let pipeline = Pipeline::builder()
            .recognizer(NameRecognizer)
            .rule(ClassRule::new(PiiClass::Name, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .enable_prefix_cache()
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        pipeline
            .redact(&session, RawDocument::Text("Dr. Schmidt".to_string()))
            .expect("first scan");
        pipeline
            .redact(
                &session,
                RawDocument::Text("Dr. Schmidt reports".to_string()),
            )
            .expect("full rescan");
        let entries = entries.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| {
            entry.source == "name.fixture"
                && entry.action == Action::Tokenize
                && entry.provenance_stage.as_deref() != Some("prefix_cache")
        }));
    }

    #[test]
    fn restore_strict_rejection_emits_audit_provenance() {
        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let pipeline = Pipeline::builder()
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");

        let err = pipeline
            .restore_strict_text(&session, "Reply to <deadbeef:Email_1>.")
            .expect_err("unknown token must fail closed");

        assert!(matches!(
            err,
            Error::UnknownToken {
                class: PiiClass::Email,
                ordinal: 1,
                raw,
            } if raw == "<deadbeef:Email_1>"
        ));
        let entries = entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, "restore_strict");
        assert_eq!(entries[0].class, PiiClass::Email);
        assert_eq!(entries[0].action, Action::Preserve);
        assert_eq!(
            entries[0].provenance_stage.as_deref(),
            Some("restore_strict")
        );
    }

    #[test]
    fn restore_boundary_dlp_emits_metadata_only_audit_rows() {
        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let pipeline = Pipeline::builder()
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .enable_restore_boundary_dlp_audit()
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let token = session
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("token");

        let restored = pipeline
            .restore_strict_text(
                &session,
                &format!(
                    "{token} raw alice@example.invalid fresh bob@example.invalid \
                     IBAN DE89 3704 0044 0532 0130 01 card number 4532 7812 3456 7890"
                ),
            )
            .expect("restore remains audit-only");

        assert!(restored.contains("alice@example.invalid"));
        let entries = entries.lock().unwrap();
        let dlp_entries = entries
            .iter()
            .filter(|entry| entry.provenance_stage.as_deref() == Some("restore_boundary_dlp"))
            .collect::<Vec<_>>();
        assert_eq!(dlp_entries.len(), 4);
        assert!(dlp_entries
            .iter()
            .any(|entry| entry.source == "manifest_bypass"));
        assert!(dlp_entries
            .iter()
            .any(|entry| entry.source == "fresh_pii_detected"));
        for class in ["iban", "credit_card"] {
            assert!(dlp_entries.iter().any(|entry| {
                entry.source == "fresh_pii_detected"
                    && entry.class == PiiClass::custom(class).unwrap()
            }));
        }
        let serialized = serde_json::to_string(&dlp_entries).expect("audit json");
        assert!(!serialized.contains("alice@example.invalid"));
        assert!(!serialized.contains("bob@example.invalid"));
        assert!(!serialized.contains("DE89 3704 0044 0532 0130 01"));
        assert!(!serialized.contains("4532 7812 3456 7890"));
        assert!(serialized.contains("sha256:"));
    }

    #[test]
    fn restore_boundary_dlp_audit_is_default_off() {
        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let pipeline = Pipeline::builder()
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");

        pipeline
            .restore_strict_text(&session, "fresh bob@example.invalid")
            .expect("restore remains audit-only");

        assert!(entries.lock().unwrap().is_empty());
    }

    #[test]
    fn stacked_ner_detectors_resolve_via_span_conflict() {
        // Input: "Alice Smith works here" — byte spans: Alice=0..5, full name=0..11.
        let text = "Alice Smith works here";
        let short_detection = Detection::new(0..5, PiiClass::Name, "ner/bert");
        let long_detection = Detection::new(0..11, PiiClass::Name, "ner/gliner");

        let bert = detector_with_detections("ner/bert", vec![short_detection]);
        let gliner = detector_with_detections("ner/gliner", vec![long_detection]);

        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));

        let pipeline = Pipeline::builder()
            .detector(bert)
            .detector(gliner)
            .rule(ClassRule::new(PiiClass::Name, Action::Redact))
            .rule(DefaultRule::new(Action::Preserve))
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");

        let session = Session::new(Scope::Ephemeral).expect("session");
        let clean = pipeline
            .redact(&session, RawDocument::Text(text.to_string()))
            .expect("redact");

        let out = match clean {
            CleanDocument::Text(t) => t,
            _ => panic!("expected text"),
        };

        // Longer span wins: full name replaced, trailing " works here" preserved.
        assert_eq!(out, "[REDACTED] works here");

        let entries = entries.lock().unwrap();
        assert_eq!(
            entries.len(),
            2,
            "expected one winner + one loser: {entries:?}"
        );
        let winner = entries.iter().find(|e| !e.conflict_loser).expect("winner");
        let loser = entries.iter().find(|e| e.conflict_loser).expect("loser");
        assert_eq!(winner.source, "ner/gliner", "longer span should win");
        assert_eq!(loser.source, "ner/bert", "shorter span should lose");
        assert_eq!(loser.decided_by, ConflictTier::SameClassContainment);
    }

    #[test]
    fn same_class_container_protects_superset_and_audits_enclosed_loser() {
        let text = "NSW 2000";
        let class = PiiClass::custom("postal_code").expect("class");
        let short = detector_with_detections(
            "postal.at_ch",
            vec![Detection::new(4..8, class.clone(), "postal.at_ch")],
        );
        let long = detector_with_detections(
            "postal.au",
            vec![Detection::new(0..8, class.clone(), "postal.au")],
        );
        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let pipeline = Pipeline::builder()
            .detector(short)
            .detector(long)
            .rule(ClassRule::new(class, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let CleanDocument::Text(cleaned) = pipeline
            .redact(&session, RawDocument::Text(text.to_string()))
            .expect("redact")
        else {
            panic!("expected text");
        };
        assert!(!cleaned.contains("NSW") && !cleaned.contains("2000"));
        assert_eq!(
            pipeline
                .restore_strict_text(&session, &cleaned)
                .expect("restore"),
            text
        );
        let entries = entries.lock().unwrap();
        let winner = entries
            .iter()
            .find(|entry| !entry.conflict_loser)
            .expect("winner");
        let loser = entries
            .iter()
            .find(|entry| entry.conflict_loser)
            .expect("loser");
        assert_eq!(winner.source, "postal.au");
        assert_eq!(loser.source, "postal.at_ch");
        assert_eq!(loser.decided_by, ConflictTier::SameClassContainment);
    }

    /// Deterministic probe for the container-eviction defect:
    /// an NER organisation sub-token inside a rule-recognised credential must not
    /// split the credential. Before the containment rungs the
    /// builtin sub-span won on class priority, `remove_overlaps` dropped the whole
    /// credential span, and the clean text carried a mid-word organisation token
    /// with the rest of the secret raw on both sides.
    #[test]
    fn ner_sub_token_does_not_split_a_structured_credential() {
        let text = "aws key AKIAIOSFODNN7EXAMPLE end";
        let credential = 8..28;
        assert_eq!(&text[credential.clone()], "AKIAIOSFODNN7EXAMPLE");
        let sub_token = 8..16;
        assert_eq!(&text[sub_token.clone()], "AKIAIOSF");

        let structured = detector_with_detections(
            "security_token.anchored",
            vec![Detection::new(
                credential,
                PiiClass::custom("security_token").expect("valid custom class"),
                "security_token.anchored",
            )],
        );
        let ner = detector_with_detections(
            "ner/bert",
            vec![Detection::new(
                sub_token,
                PiiClass::Organization,
                "ner/bert",
            )],
        );
        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let pipeline = Pipeline::builder()
            .detector(structured)
            .detector(ner)
            .rule(ClassRule::new(
                PiiClass::custom("security_token").expect("valid custom class"),
                Action::Tokenize,
            ))
            .rule(ClassRule::new(PiiClass::Organization, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");

        let session = Session::new(Scope::Ephemeral).expect("session");
        let clean = pipeline
            .redact(&session, RawDocument::Text(text.to_string()))
            .expect("redact");
        let out = match clean {
            CleanDocument::Text(t) => t,
            _ => panic!("expected text"),
        };

        assert!(
            !out.contains("AKIA") && !out.contains("ODNN7EXAMPLE"),
            "credential fragment leaked around a sub-token: {out}"
        );
        assert!(
            out.starts_with("aws key <") && out.ends_with("> end"),
            "expected exactly one token in place of the credential: {out}"
        );
        assert!(
            out.contains(":security_token_"),
            "the container class must own the token: {out}"
        );

        let entries = entries.lock().unwrap();
        let winner = entries.iter().find(|e| !e.conflict_loser).expect("winner");
        let loser = entries.iter().find(|e| e.conflict_loser).expect("loser");
        assert_eq!(winner.source, "security_token.anchored");
        assert_eq!(loser.source, "ner/bert");
        // A rule-recognised container over a learned sub-token is decided by
        // containment precedence (pattern tier over NER tier); the
        // structured-containment rung remains for containers the guard refuses.
        assert_eq!(loser.decided_by, ConflictTier::ContainmentPrecedence);
    }

    #[test]
    fn stacked_detectors_both_win_when_spans_disjoint() {
        let text = "Alice visited Berlin";
        let alice = Detection::new(0..5, PiiClass::Name, "ner/bert");
        let berlin = Detection::new(14..20, PiiClass::Location, "ner/gliner");

        let bert = detector_with_detections("ner/bert", vec![alice]);
        let gliner = detector_with_detections("ner/gliner", vec![berlin]);

        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));

        let pipeline = Pipeline::builder()
            .detector(bert)
            .detector(gliner)
            .rule(ClassRule::new(PiiClass::Name, Action::Redact))
            .rule(ClassRule::new(PiiClass::Location, Action::Redact))
            .rule(DefaultRule::new(Action::Preserve))
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");

        let session = Session::new(Scope::Ephemeral).expect("session");
        let clean = pipeline
            .redact(&session, RawDocument::Text(text.to_string()))
            .expect("redact");

        let out = match clean {
            CleanDocument::Text(t) => t,
            _ => panic!("expected text"),
        };

        assert_eq!(out, "[REDACTED] visited [REDACTED]");
        let entries = entries.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| !e.conflict_loser));
    }

    #[test]
    fn audit_entry_threads_recognizer_lineage_from_candidate() {
        struct VersionedRecognizer;

        impl Recognizer for VersionedRecognizer {
            fn id(&self) -> &str {
                "name.semantic"
            }

            fn supported_class(&self) -> &PiiClass {
                &PiiClass::Name
            }

            fn detect(
                &self,
                input: &str,
                _ctx: &DetectContext<'_>,
            ) -> std::result::Result<Vec<Candidate>, gaze_types::DetectError> {
                let Some(start) = input.find("Dr. Schmidt") else {
                    return Ok(Vec::new());
                };
                let end = start + "Dr. Schmidt".len();
                Ok(vec![Candidate::new(
                    start..end,
                    PiiClass::Name,
                    self.id(),
                    1.0,
                    0,
                    None,
                    self.token_family(),
                    "ner/ort",
                    ConflictTier::None,
                    Vec::new(),
                )
                .with_recognizer_version_id("name.semantic.v2")])
            }

            fn token_family(&self) -> &str {
                "counter"
            }
        }

        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let pipeline = Pipeline::builder()
            .recognizer(VersionedRecognizer)
            .rule(ClassRule::new(PiiClass::Name, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");

        pipeline
            .redact(
                &session,
                RawDocument::Text("Contact Dr. Schmidt today.".to_string()),
            )
            .expect("redact");

        let entries = entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, "ner/ort");
        assert_eq!(entries[0].recognizer_id.as_deref(), Some("name.semantic"));
        assert_eq!(
            entries[0].recognizer_version_id.as_deref(),
            Some("name.semantic.v2")
        );
    }

    #[cfg(feature = "bundled-recognizers")]
    #[test]
    fn locale_safety_net_registry_logs_dropped_backends() {
        struct EmptyLocaleModel {
            name: &'static str,
            locales: Vec<crate::LocaleTag>,
        }

        impl gaze_recognizers::LocaleAwareModel for EmptyLocaleModel {
            fn name(&self) -> &str {
                self.name
            }

            fn native_locales(&self) -> &[crate::LocaleTag] {
                &self.locales
            }

            fn infer(
                &self,
                _input: ModelInput,
                _hints: ModelHints,
            ) -> std::result::Result<Vec<ModelSpan>, ModelError> {
                Ok(Vec::new())
            }
        }

        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let registry = LocaleAwareModelRegistry::from_backends(vec![
            Box::new(EmptyLocaleModel {
                name: "opf-primary",
                locales: vec![crate::LocaleTag::EnUs],
            }),
            Box::new(EmptyLocaleModel {
                name: "opf-shadow",
                locales: vec![crate::LocaleTag::EnUs],
            }),
        ]);
        let pipeline = Pipeline::builder()
            .rule(DefaultRule::new(Action::Preserve))
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .register_safety_net_registry(registry)
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");

        pipeline
            .scan_safety_nets(&session, "plain text", &[crate::LocaleTag::EnUs])
            .expect("safety net scan");

        let entries = entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].backend_silently_dropped.as_deref(),
            Some(&["opf-shadow".to_string()][..])
        );
        assert_eq!(entries[0].source, "safety_net.opf-primary");
    }

    #[test]
    fn pipeline_builder_detects_email() {
        struct EmailDetector(regex::Regex);

        impl Detector for EmailDetector {
            fn detect(&self, input: &str) -> Vec<Detection> {
                self.0
                    .find_iter(input)
                    .map(|m| Detection::new(m.range(), PiiClass::Email, "regex"))
                    .collect()
            }
        }

        let pipeline = Pipeline::builder()
            .detector(EmailDetector(
                regex::Regex::new(r"(?i)\b[a-z0-9._%+\-]+@[a-z0-9.\-]+\.[a-z]{2,}\b").unwrap(),
            ))
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .build()
            .unwrap();
        let session = Session::new(Scope::Ephemeral).unwrap();

        let clean = pipeline
            .redact(
                &session,
                RawDocument::Text("Reach alice@example.invalid today".to_string()),
            )
            .unwrap();

        match clean {
            CleanDocument::Text(text) => {
                assert!(text.starts_with("Reach <"));
                assert!(text.ends_with(":Email_1> today"));
            }
            other => panic!("expected text output, got {other:?}"),
        }
    }

    #[test]
    fn policy_family_rule_matches_a_precedence_tie_candidate() {
        struct TieRecognizer {
            id: &'static str,
            class: PiiClass,
        }

        impl Recognizer for TieRecognizer {
            fn id(&self) -> &str {
                self.id
            }

            fn supported_class(&self) -> &PiiClass {
                &self.class
            }

            fn detect(
                &self,
                input: &str,
                _ctx: &DetectContext<'_>,
            ) -> std::result::Result<Vec<Candidate>, gaze_types::DetectError> {
                Ok(vec![Candidate::new(
                    0..input.len(),
                    self.class.clone(),
                    self.id(),
                    1.0,
                    0,
                    None,
                    self.token_family(),
                    self.id(),
                    ConflictTier::None,
                    Vec::new(),
                )])
            }

            fn token_family(&self) -> &str {
                "document"
            }
        }

        let family_class = PiiClass::from_policy_name("custom:family:tenant-document")
            .expect("family policy class");
        let pipeline = Pipeline::builder()
            .recognizer(TieRecognizer {
                id: "doc.alpha",
                class: PiiClass::custom("alpha").expect("valid custom class"),
            })
            .recognizer(TieRecognizer {
                id: "doc.beta",
                class: PiiClass::custom("beta").expect("valid custom class"),
            })
            .register_collision(
                "doc.alpha",
                CollisionMembership::new("tenant-document", "alpha", 10, None),
            )
            .register_collision(
                "doc.beta",
                CollisionMembership::new("tenant-document", "beta", 10, None),
            )
            .rule(ClassRule::new(family_class, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");

        let clean = pipeline
            .redact(&session, RawDocument::Text("CASE-0001".to_string()))
            .expect("redact");

        let CleanDocument::Text(text) = clean else {
            panic!("expected text");
        };
        assert_ne!(text, "CASE-0001");
    }

    #[test]
    fn t21d_token_family_threads_from_recognizer_to_session() {
        struct FamilyRecognizer;

        impl Recognizer for FamilyRecognizer {
            fn id(&self) -> &str {
                "name.alpha"
            }

            fn supported_class(&self) -> &PiiClass {
                &PiiClass::Name
            }

            fn detect(
                &self,
                input: &str,
                _ctx: &DetectContext<'_>,
            ) -> std::result::Result<Vec<Candidate>, gaze_types::DetectError> {
                let Some(start) = input.find("Dr. Schmidt") else {
                    return Ok(Vec::new());
                };
                let end = start + "Dr. Schmidt".len();
                Ok(vec![Candidate::new(
                    start..end,
                    PiiClass::Name,
                    self.id(),
                    1.0,
                    0,
                    None,
                    self.token_family(),
                    self.id(),
                    ConflictTier::None,
                    Vec::new(),
                )])
            }

            fn token_family(&self) -> &str {
                "alpha"
            }
        }

        let pipeline = Pipeline::builder()
            .recognizer(FamilyRecognizer)
            .rule(ClassRule::new(PiiClass::Name, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");

        let clean = pipeline
            .redact(
                &session,
                RawDocument::Text("Assigned to Dr. Schmidt".to_string()),
            )
            .expect("redact");
        let CleanDocument::Text(text) = clean else {
            panic!("expected text");
        };
        let token = text
            .strip_prefix("Assigned to ")
            .expect("token prefix")
            .to_string();
        assert!(regex::Regex::new(r"^<[0-9a-f]{8}:Name_[0-9]+>$")
            .unwrap()
            .is_match(&token));

        let beta = session
            .tokenize_with_family("beta", &PiiClass::Name, "Dr. Schmidt")
            .expect("beta token");
        assert_ne!(token, beta);
        assert_eq!(
            session
                .tokenize_with_family("alpha", &PiiClass::Name, "Dr. Schmidt")
                .expect("alpha token"),
            token
        );
        assert_eq!(session.restore(&token).as_deref(), Some("Dr. Schmidt"));
        assert_eq!(session.restore(&beta).as_deref(), Some("Dr. Schmidt"));
    }

    #[test]
    fn transaction_pipeline_detector_rule_dictionary_parity_without_publish() {
        let custom_class = PiiClass::Custom("synthetic_id".to_string());
        let dictionaries = DictionaryBundle::from_entries([(
            "synthetic_ids".to_string(),
            gaze_types::DictionaryEntry::new(
                "synthetic_ids",
                vec!["SYN-0001".to_string()],
                true,
                gaze_types::DictionarySource::Cli,
            )
            .expect("synthetic dictionary"),
        )]);
        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let pipeline = Pipeline::builder()
            .detector(NeedleDetector {
                needle: "alice@example.invalid",
                class: PiiClass::Email,
                source: "email.fixture",
            })
            .recognizer(DictionaryRecognizer {
                class: custom_class.clone(),
            })
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(ClassRule::new(custom_class, Action::FormatPreserve))
            .rule(DefaultRule::new(Action::Preserve))
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let raw = RawDocument::Structured(BTreeMap::from([
            (
                "contact".to_string(),
                Value::String("alice@example.invalid".to_string()),
            ),
            (
                "reference".to_string(),
                Value::String("SYN-0001".to_string()),
            ),
        ]));

        let mut transaction = session.begin_transaction();
        let staged = pipeline
            .pseudonymize_transaction_with_detect_context(
                &mut transaction,
                raw.clone(),
                &[crate::LocaleTag::Global],
                &dictionaries,
            )
            .expect("staged protection");
        assert_eq!(session.tokens(), Vec::<String>::new());
        assert_eq!(transaction.tokens().len(), 2);
        let staged_logs = {
            let captured = entries.lock().unwrap();
            assert_eq!(captured.len(), 2);
            normalized_log_entries(&captured)
        };
        drop(transaction);
        assert_eq!(session.tokens(), Vec::<String>::new());
        assert_eq!(
            entries.lock().unwrap().len(),
            2,
            "trusted attempt rows survive discard"
        );
        entries.lock().unwrap().clear();

        let live = pipeline
            .pseudonymize_with_detect_context(
                &session,
                raw,
                &[crate::LocaleTag::Global],
                &dictionaries,
            )
            .expect("live protection");
        let live_logs = normalized_log_entries(&entries.lock().unwrap());
        let (CleanDocument::Structured(staged), CleanDocument::Structured(live)) = (staged, live)
        else {
            panic!("expected structured outputs");
        };
        assert_eq!(staged, live);
        assert_eq!(staged_logs, live_logs);
    }

    #[cfg(feature = "bundled-recognizers")]
    #[test]
    fn transaction_pipeline_bundled_deterministic_ner_parity_without_publish() {
        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let pipeline = Pipeline::builder()
            .detector(DeterministicNerDetector)
            .rule(ClassRule::new(PiiClass::Name, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let dictionaries = DictionaryBundle::default();
        let raw = RawDocument::Text("Assigned to Dr. Schmidt".to_string());

        let mut transaction = session.begin_transaction();
        let staged = pipeline
            .pseudonymize_transaction_with_detect_context(
                &mut transaction,
                raw.clone(),
                &[crate::LocaleTag::Global],
                &dictionaries,
            )
            .expect("staged NER protection");
        assert_eq!(session.tokens(), Vec::<String>::new());
        let staged_logs = normalized_log_entries(&entries.lock().unwrap());
        drop(transaction);
        entries.lock().unwrap().clear();

        let live = pipeline
            .pseudonymize_with_detect_context(
                &session,
                raw,
                &[crate::LocaleTag::Global],
                &dictionaries,
            )
            .expect("live NER protection");
        let (CleanDocument::Text(staged), CleanDocument::Text(live)) = (staged, live) else {
            panic!("expected text outputs");
        };
        assert_eq!(staged, live);
        assert_eq!(
            staged_logs,
            normalized_log_entries(&entries.lock().unwrap())
        );
    }

    #[test]
    fn transaction_pipeline_safety_net_resolve_parity_without_publish() {
        let entries = Arc::new(Mutex::new(Vec::<RedactionEntry>::new()));
        let pipeline = Pipeline::builder()
            .rule(DefaultRule::new(Action::Preserve))
            .register_safety_net(ResolveSafetyNet)
            .redaction_logger(CapturingLogger {
                entries: Arc::clone(&entries),
            })
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let dictionaries = DictionaryBundle::default();
        let raw = RawDocument::Text("Assigned to Dr. Schmidt".to_string());
        let policy = SafetyNetPolicy::new(SafetyNetMode::Resolve, SafetyNetFallback::Redact);

        let mut transaction = session.begin_transaction();
        let staged = pipeline
            .clean_transaction_with_safety_net_policy_detect_context(
                &mut transaction,
                raw.clone(),
                &[crate::LocaleTag::Global],
                &dictionaries,
                policy,
            )
            .expect("staged safety-net protection");
        assert_eq!(session.tokens(), Vec::<String>::new());
        assert_eq!(transaction.tokens().len(), 1);
        let staged_logs = normalized_log_entries(&entries.lock().unwrap());
        drop(transaction);
        assert_eq!(session.tokens(), Vec::<String>::new());
        entries.lock().unwrap().clear();

        let live = pipeline
            .clean_with_safety_net_policy_detect_context(
                &session,
                raw,
                &[crate::LocaleTag::Global],
                &dictionaries,
                policy,
            )
            .expect("live safety-net protection");
        let (staged_document, staged_spans, staged_report) = staged;
        let (live_document, live_spans, live_report) = live;
        let (CleanDocument::Text(staged_text), CleanDocument::Text(live_text)) =
            (staged_document, live_document)
        else {
            panic!("expected text outputs");
        };
        assert_eq!(staged_text, live_text);
        assert_eq!(staged_spans, live_spans);
        assert_eq!(staged_report, live_report);
        assert_eq!(
            staged_logs,
            normalized_log_entries(&entries.lock().unwrap())
        );
    }

    #[test]
    fn transaction_pipeline_prefix_cache_option_keeps_mappings_staged_and_drop_discards() {
        let pipeline = Pipeline::builder()
            .detector(NeedleDetector {
                needle: "Dr. Schmidt",
                class: PiiClass::Name,
                source: "name.fixture",
            })
            .rule(ClassRule::new(PiiClass::Name, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .enable_prefix_cache()
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let dictionaries = DictionaryBundle::default();

        let mut transaction = session.begin_transaction();
        let first = pipeline
            .pseudonymize_transaction_with_detect_context(
                &mut transaction,
                RawDocument::Text("Dr. Schmidt".to_string()),
                &[crate::LocaleTag::Global],
                &dictionaries,
            )
            .expect("first staged scan");
        let extended = pipeline
            .pseudonymize_transaction_with_detect_context(
                &mut transaction,
                RawDocument::Text("Dr. Schmidt reports".to_string()),
                &[crate::LocaleTag::Global],
                &dictionaries,
            )
            .expect("rescan staged input");
        let (CleanDocument::Text(first), CleanDocument::Text(extended)) = (first, extended) else {
            panic!("expected text outputs");
        };
        assert_eq!(extended, format!("{first} reports"));
        assert_eq!(transaction.tokens().len(), 1);
        assert!(session.tokens().is_empty());
        #[cfg(feature = "test-support")]
        assert_eq!(session.prefix_cache_entry_count(), 0);
        drop(transaction);
        assert!(session.tokens().is_empty());
        #[cfg(feature = "test-support")]
        assert_eq!(session.prefix_cache_entry_count(), 0);

        let mut transaction = session.begin_transaction();
        pipeline
            .pseudonymize_transaction_with_detect_context(
                &mut transaction,
                RawDocument::Text("Dr. Schmidt".to_string()),
                &[crate::LocaleTag::Global],
                &dictionaries,
            )
            .expect("stage first scan");
        pipeline
            .pseudonymize_transaction_with_detect_context(
                &mut transaction,
                RawDocument::Text("Dr. Schmidt reports".to_string()),
                &[crate::LocaleTag::Global],
                &dictionaries,
            )
            .expect("stage full rescan");
        let staged_tokens = transaction.tokens();
        let snapshot = transaction.commit().expect("atomic commit");
        assert_eq!(snapshot.tokens(), staged_tokens);
        assert_eq!(session.tokens(), staged_tokens);
        #[cfg(feature = "test-support")]
        assert_eq!(session.prefix_cache_entry_count(), 0);
    }

    #[test]
    fn transaction_pipeline_suppression_bypasses_prefix_cache_lookup_and_store() {
        let pipeline = Pipeline::builder()
            .detector(NeedleDetector {
                needle: "alice@example.invalid",
                class: PiiClass::Email,
                source: "email.fixture",
            })
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .enable_prefix_cache()
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let dictionaries = DictionaryBundle::default();
        let mut transaction = session.begin_transaction();

        let cached_prefix = pipeline
            .pseudonymize_transaction_with_detect_context(
                &mut transaction,
                RawDocument::Text("alice@".to_string()),
                &[crate::LocaleTag::Global],
                &dictionaries,
            )
            .expect("scan incomplete email");
        let CleanDocument::Text(cached_prefix) = cached_prefix else {
            panic!("expected text output");
        };
        assert_eq!(cached_prefix, "alice@");
        #[cfg(feature = "test-support")]
        assert_eq!(transaction.prefix_cache_entry_count(), 0);
        #[cfg(feature = "test-support")]
        let staged_cache_entries = transaction.prefix_cache_entry_count();
        #[cfg(feature = "test-support")]
        let live_cache_entries = session.prefix_cache_entry_count();

        let protected = pipeline
            .pseudonymize_transaction_with_detect_context_and_prefix_cache_write_mode(
                &mut transaction,
                RawDocument::Text("alice@example.invalid".to_string()),
                &[crate::LocaleTag::Global],
                &dictionaries,
                PrefixCacheWriteMode::Suppress,
            )
            .expect("suppression probe");
        let CleanDocument::Text(protected) = protected else {
            panic!("expected text output");
        };
        assert_ne!(protected, "alice@example.invalid");
        assert_eq!(transaction.tokens().len(), 1);
        #[cfg(feature = "test-support")]
        {
            assert_eq!(transaction.prefix_cache_entry_count(), staged_cache_entries);
            assert_eq!(session.prefix_cache_entry_count(), live_cache_entries);
        }

        drop(transaction);
        assert!(session.tokens().is_empty());
        #[cfg(feature = "test-support")]
        assert_eq!(session.prefix_cache_entry_count(), 0);
    }

    #[test]
    fn transaction_pipeline_generation_conflict_publishes_no_staged_mapping() {
        let pipeline = Pipeline::builder()
            .detector(NeedleDetector {
                needle: "Dr. Schmidt",
                class: PiiClass::Name,
                source: "name.fixture",
            })
            .rule(ClassRule::new(PiiClass::Name, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .enable_prefix_cache()
            .build()
            .expect("pipeline");
        let session = Session::new(Scope::Ephemeral).expect("session");
        let dictionaries = DictionaryBundle::default();
        let mut transaction = session.begin_transaction();
        pipeline
            .pseudonymize_transaction_with_detect_context(
                &mut transaction,
                RawDocument::Text("Dr. Schmidt".to_string()),
                &[crate::LocaleTag::Global],
                &dictionaries,
            )
            .expect("stage mapping");
        let staged_token = transaction.tokens().pop().expect("staged token");
        let winner = session
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("winning live mutation");

        assert!(matches!(
            transaction.commit(),
            Err(crate::session::SessionTransactionError::GenerationConflict)
        ));
        assert!(session.contains_token(&winner));
        assert!(!session.contains_token(&staged_token));
        #[cfg(feature = "test-support")]
        assert_eq!(session.prefix_cache_entry_count(), 0);
    }
}

#[cfg(test)]
#[path = "pipeline_multiple_gaps_tests.rs"]
mod multiple_gaps_tests;

#[cfg(test)]
#[path = "pipeline_second_batch_tests.rs"]
mod second_batch_tests;

#[cfg(test)]
#[path = "pipeline/occurrence_tests.rs"]
mod occurrence_tests;

#[cfg(test)]
mod residual_tests;
