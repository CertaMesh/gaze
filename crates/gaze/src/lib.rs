#![cfg_attr(docsrs, feature(doc_cfg))]

mod address_block;
mod anchor_resolver;
mod conflict;
mod context;
mod detector;
mod dictionaries;
mod field_context;
mod house_number;
pub mod locale;
mod normalize;
mod pipeline;
mod policy;
pub mod recognizer;
mod redaction_log;
pub mod registry;
pub mod resolver;
mod rule;
pub mod rulepack;
mod safety_net_scan;
mod sandbox;
mod session;
mod spelling;
mod sweep;
pub mod token_shape;
mod types;
mod validator_veto;

pub use address_block::{
    AddressGrowth, AddressVocabulary, ADDRESS_INLINE_NUMBER_RECOGNIZER_ID,
    ADDRESS_MILITARY_BOX_RECOGNIZER_ID, ADDRESS_MILITARY_POST_OFFICE_RECOGNIZER_ID,
    ADDRESS_REGION_CODE_RECOGNIZER_ID, ADDRESS_UNIT_NUMBER_BEFORE_RECOGNIZER_ID,
    ADDRESS_UNIT_RECOGNIZER_ID,
};
pub use context::{
    record_dictionary_name, Context, Context as TypedContext, ContextDictionary, ContextError,
    ContextFieldsRef, RecordValueRejection, RecordValueRejectionReason, RECORD_DICTIONARY_PREFIX,
};
pub use detector::{Detection, Detector, PiiClass, BUILTIN_CLASS_NAMES};
pub use dictionaries::{
    dictionary_bundle_from_context, DictionaryBundle, DictionaryBundleExt, DictionaryEntry,
    DictionaryLoadError, DictionarySource, DictionaryStats, RulepackDict,
};
pub use field_context::{field_pieces, member_names, CallerFields, FieldPiece};
/// The one-way `[REDACTED:<class>]` marker the safety net writes in place of flagged bytes.
///
/// Re-exported so adopters recognise protected output through the SAME predicate the runtime
/// uses. A consumer that re-spells the shape locally is a second spelling to keep in step.
pub use gaze_types::redaction_marker::{
    is_redaction_marker, redaction_marker, redaction_marker_byte_len, redaction_marker_spans,
    REDACTION_MARKER_PREFIX, REDACTION_MARKER_SUFFIX,
};
pub use gaze_types::{
    AmbiguityReason, AmbiguityRecord, CodecAuditRow, CodecCapabilitySet, CollisionMembership,
    DerivedFamilyAction, DocumentExtension, DocumentExtensionBuilder, DocumentExtensionError,
    EmittedTokenSpan, EmptyCustomClassName, ExtractionDensityPolicy, FallbackReason, FieldPath,
    LeakKind, LeakReport, LeakReportStats, LeakReportTelemetry, LeakSuspect, LocaleBasis,
    LosingCandidate, Manifest, OpenAiPrivateLabel, RecordMatchKind, RedactionLogError,
    RedactionLogger, RestoreDecision, RestorePolicy, RestoreTelemetry, RestoredText, SafetyNet,
    SafetyNetContext, SafetyNetError, SafetyNetPiiClass, SafetyNetRefusalReason, SafetyTier,
    TextOrigin, UntransformableReason, NER_RECOGNIZER_ID, RESERVED_BUNDLED_FAMILIES,
    RESTORE_PHASE_FRESH_PII_SCAN, RESTORE_PHASE_MANIFEST_BYPASS_SCAN,
    RESTORE_PHASE_MANIFEST_LOOKUP, RESTORE_PHASE_UNKNOWN_TOKEN_SCAN,
};
pub use house_number::{StreetNumberOrder, HOUSE_NUMBER_RECOGNIZER_ID};
pub use locale::{LocaleChain, LocaleError, LocaleTag};
pub use pipeline::{
    BoundaryRefusal, CandidateEvent, CandidateOutcome, ContributionRole, Defeat, DefeatKind, Error,
    GazeLocalProtectionTraceItem, Pipeline, PipelineBuilder, PipelineOptimizationConfig,
    PrefixCacheWriteMode, ProtectionContext, ProtectionError, Result, SafetyNetDecision,
    SafetyNetFallback, SafetyNetMode, SafetyNetPolicy, TraceContribution, TraceSettlement,
};
pub use policy::{
    validate_ner_locale, DetectorKind, DetectorSpec, DobJudgePolicy, NerPolicy, OutcomesPolicy,
    Policy, PolicyError, PossiblySensitiveDisposition, ProxyPolicy, RuleSpec, RulepackPolicy,
    SafetyNetBackendsPolicy, SafetyNetPolicyBackend, SessionPolicy, SessionScope,
    DEFAULT_NER_THRESHOLD, DEFAULT_POLICY_SCHEMA_VERSION, SUPPORTED_POLICY_SCHEMA_MAJOR_MINOR,
};
pub use redaction_log::{ConflictTier, DocumentKind, RedactionEntry};
pub use registry::{
    Candidate, Canonicalizer, DetectContext, DetectError, EvidenceKind, FamilyPolicyTable,
    Recognizer, RecognizerRegistry, RecognizerRegistryBuilder, RegistryBuildError,
    ValidationResult, Validator,
};
pub use resolver::{resolve_candidates, resolve_candidates_with_policy};
pub use rule::{
    first_matching_action, Action, ClassRule, ColumnRule, DefaultRule, Rule, RuleContext,
};
pub use rulepack::{
    recognizer_composition_validator, AnchoredBoundary, ContextSpec, CuePosition, LocaleBucket,
    LocaleCueBundle, LocaleData, NameShape, NormalizerSpec, RawMatch, RecognizerSpec, Rulepack,
    RulepackError, RulepackSource, ScoringSpec, SourceSpec, TokenSpec, ValidatorSpec,
};
pub use sandbox::{
    ExecPolicy, Sandbox, SandboxError, SandboxPlan, UntrustedExecRequest, ValidatedExecRequest,
};
pub use session::{
    BoundedRestoreError, CommittedSessionSnapshot, PreparedSessionCommit, RestoreAssessment,
    RestoreError, RestoreEvent, RestoreEventKind, RestoredTextWithProvenance, Scope,
    SensitiveSnapshot, Session, SessionSnapshotEntry, SessionTransaction, SessionTransactionError,
};
pub use spelling::SourceSpelling;
pub use sweep::ManifestSweepError;
pub use types::{CleanDocument, RawDocument, Value};

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support;
