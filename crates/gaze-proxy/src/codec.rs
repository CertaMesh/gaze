use std::collections::BTreeSet;
use std::fmt;
use std::ops::Range;

use gaze::{
    CommittedSessionSnapshot, PrefixCacheWriteMode, RestoreError, RestoredTextWithProvenance,
};
use gaze_types::inspection::{
    JsonShapeSummaryV1, ProjectionAvailabilityV1, ProjectionOmissionReasonV1, SseTimelineMetaV1,
};

/// A shape check, never a PII exemption: deterministic recognizers still probe the value.
pub(crate) fn is_model_identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'/' | b'@' | b'-')
        })
}

/// Transport-independent body representation selected by a reviewed adapter contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireFormat {
    Empty,
    Json,
    Ndjson,
    Utf8Text,
    Sse,
}

/// Closed phase reported by a codec failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodecPhase {
    RequestParse,
    RequestProtection,
    RequestProof,
    ResponseParse,
    ResponseRestore,
    ResponseProof,
    SseDecode,
    SseLifecycle,
    SseReplay,
}

/// Closed, sanitized codec failure code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodecErrorCode {
    InvalidUtf8,
    InvalidJson,
    InvalidWireFormat,
    DuplicateObjectKey,
    DepthLimitExceeded,
    NodeLimitExceeded,
    StringLimitExceeded,
    NumberLimitExceeded,
    BodyLimitExceeded,
    GrowthLimitExceeded,
    InternalCoverageFailure,
    UnsupportedRequestSurface,
    UnsupportedResponseSurface,
    ControlWouldMutate,
    OpaqueMediaUninspected,
    SignedMutationRequired,
    SignedSurfaceMalformed,
    ProtectionFailedClosed,
    RestoreFailedClosed,
    ProviderOriginNumeric,
    ProviderOriginPii,
    TransformedKeyCollision,
    InvalidSseField,
    InvalidSseFrame,
    InvalidSseEventPair,
    SseLineLimitExceeded,
    SseFrameLimitExceeded,
    SseEventLimitExceeded,
    SseIndexLimitExceeded,
    SseAccumulatorLimitExceeded,
    InvalidSseLifecycle,
    InvalidContentBlockIndex,
    InvalidContentBlockDelta,
    IncompleteSseStream,
    UnsafeFutureEvent,
    ProviderErrorEvent,
}

/// Closed carrier schemes that may safely identify an opaque request carrier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum OpaqueCarrierScheme {
    Data,
    File,
    Http,
    Https,
}

impl OpaqueCarrierScheme {
    /// Returns the normalized scheme identifier without any carrier payload.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Data => "data:",
            Self::File => "file:",
            Self::Http => "http:",
            Self::Https => "https:",
        }
    }
}

/// Structural location of an opaque carrier, never its bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct OpaqueCarrierLocation {
    scheme: OpaqueCarrierScheme,
    byte_offset: usize,
    byte_length: usize,
    content_block_index: Option<usize>,
}

impl OpaqueCarrierLocation {
    pub(crate) const fn new(
        scheme: OpaqueCarrierScheme,
        byte_offset: usize,
        byte_length: usize,
        content_block_index: Option<usize>,
    ) -> Self {
        Self {
            scheme,
            byte_offset,
            byte_length,
            content_block_index,
        }
    }

    #[must_use]
    pub const fn scheme(self) -> OpaqueCarrierScheme {
        self.scheme
    }

    #[must_use]
    pub const fn byte_offset(self) -> usize {
        self.byte_offset
    }

    #[must_use]
    pub const fn byte_length(self) -> usize {
        self.byte_length
    }

    #[must_use]
    pub const fn content_block_index(self) -> Option<usize> {
        self.content_block_index
    }
}

/// Sanitized codec failure. It never retains parser, body, key, value, or provider error text.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct CodecError {
    code: CodecErrorCode,
    phase: CodecPhase,
    opaque_carrier: Option<OpaqueCarrierLocation>,
}

impl CodecError {
    pub(crate) const fn new(code: CodecErrorCode, phase: CodecPhase) -> Self {
        Self {
            code,
            phase,
            opaque_carrier: None,
        }
    }

    pub(crate) const fn with_opaque_carrier(
        mut self,
        opaque_carrier: Option<OpaqueCarrierLocation>,
    ) -> Self {
        self.opaque_carrier = opaque_carrier;
        self
    }

    #[must_use]
    pub const fn code(self) -> CodecErrorCode {
        self.code
    }

    #[must_use]
    pub const fn phase(self) -> CodecPhase {
        self.phase
    }

    /// Returns only the carrier's structural location, never its bytes.
    #[must_use]
    pub const fn opaque_carrier(self) -> Option<OpaqueCarrierLocation> {
        self.opaque_carrier
    }
}

impl fmt::Debug for CodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("CodecError");
        debug.field("code", &self.code).field("phase", &self.phase);
        if let Some(opaque_carrier) = self.opaque_carrier {
            debug.field("opaque_carrier", &opaque_carrier);
        }
        debug.finish()
    }
}

impl fmt::Display for CodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "codec_{:?}_{:?}", self.phase, self.code)
    }
}

impl std::error::Error for CodecError {}

/// Reviewed finite codec limits. Builders may only lower these defaults in I3.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CodecLimits {
    max_body_bytes: usize,
    max_json_depth: usize,
    max_json_nodes: usize,
    max_string_bytes: usize,
    max_number_bytes: usize,
    max_growth_numerator: usize,
    max_growth_denominator: usize,
    max_sse_line_bytes: usize,
    max_sse_frame_bytes: usize,
    max_sse_events: usize,
    max_sse_indices: usize,
    max_sse_accumulator_bytes: usize,
}

impl Default for CodecLimits {
    fn default() -> Self {
        Self {
            max_body_bytes: 32 * 1024 * 1024,
            max_json_depth: 128,
            max_json_nodes: 100_000,
            max_string_bytes: 4 * 1024 * 1024,
            max_number_bytes: 128,
            max_growth_numerator: 2,
            max_growth_denominator: 1,
            max_sse_line_bytes: 256 * 1024,
            max_sse_frame_bytes: 1024 * 1024,
            max_sse_events: 10_000,
            max_sse_indices: 256,
            max_sse_accumulator_bytes: 8 * 1024 * 1024,
        }
    }
}

impl CodecLimits {
    #[must_use]
    pub const fn with_max_body_bytes(mut self, value: usize) -> Self {
        self.max_body_bytes = value;
        self
    }

    #[must_use]
    pub const fn with_max_json_depth(mut self, value: usize) -> Self {
        self.max_json_depth = value;
        self
    }

    #[must_use]
    pub const fn with_max_json_nodes(mut self, value: usize) -> Self {
        self.max_json_nodes = value;
        self
    }

    #[must_use]
    pub const fn with_max_string_bytes(mut self, value: usize) -> Self {
        self.max_string_bytes = value;
        self
    }

    #[must_use]
    pub const fn with_max_number_bytes(mut self, value: usize) -> Self {
        self.max_number_bytes = value;
        self
    }

    #[must_use]
    pub const fn with_max_sse_line_bytes(mut self, value: usize) -> Self {
        self.max_sse_line_bytes = value;
        self
    }

    #[must_use]
    pub const fn with_max_sse_frame_bytes(mut self, value: usize) -> Self {
        self.max_sse_frame_bytes = value;
        self
    }

    #[must_use]
    pub const fn with_max_sse_events(mut self, value: usize) -> Self {
        self.max_sse_events = value;
        self
    }

    #[must_use]
    pub const fn with_max_sse_indices(mut self, value: usize) -> Self {
        self.max_sse_indices = value;
        self
    }

    #[must_use]
    pub const fn with_max_sse_accumulator_bytes(mut self, value: usize) -> Self {
        self.max_sse_accumulator_bytes = value;
        self
    }

    #[must_use]
    pub const fn max_body_bytes(self) -> usize {
        self.max_body_bytes
    }

    #[must_use]
    pub const fn max_json_depth(self) -> usize {
        self.max_json_depth
    }

    #[must_use]
    pub const fn max_json_nodes(self) -> usize {
        self.max_json_nodes
    }

    #[must_use]
    pub const fn max_string_bytes(self) -> usize {
        self.max_string_bytes
    }

    #[must_use]
    pub const fn max_number_bytes(self) -> usize {
        self.max_number_bytes
    }

    #[must_use]
    pub const fn max_sse_line_bytes(self) -> usize {
        self.max_sse_line_bytes
    }

    #[must_use]
    pub const fn max_sse_frame_bytes(self) -> usize {
        self.max_sse_frame_bytes
    }

    #[must_use]
    pub const fn max_sse_events(self) -> usize {
        self.max_sse_events
    }

    #[must_use]
    pub const fn max_sse_indices(self) -> usize {
        self.max_sse_indices
    }

    #[must_use]
    pub const fn max_sse_accumulator_bytes(self) -> usize {
        self.max_sse_accumulator_bytes
    }

    pub(crate) fn output_within_growth_limit(self, input: usize, output: usize) -> bool {
        let proportional = input
            .checked_mul(self.max_growth_numerator)
            .map(|value| value / self.max_growth_denominator)
            .unwrap_or(usize::MAX);
        output <= self.max_body_bytes && output <= proportional.max(input)
    }
}

/// Staged request protection boundary supplied by I4.
pub trait RequestPseudonymizer {
    /// Protects one complete decoded logical value against the staged transaction.
    fn protect(&mut self, input: &str) -> Result<String, CodecErrorCode>;

    /// Protects a decoded scalar with its validated structural location.
    fn protect_field(
        &mut self,
        input: &str,
        _field: &gaze_types::FieldProvenance,
    ) -> Result<String, CodecErrorCode> {
        self.protect(input)
    }

    /// Collects deterministic request sources without publishing protected output.
    /// Implementations without a dedicated pass retain full protection and may refuse early.
    fn discover_rule_sources(&mut self, input: &str) -> Result<(), CodecErrorCode> {
        self.protect(input).map(|_| ())
    }

    /// Collects request sources from a decoded scalar with its validated structural location.
    fn discover_field_rule_sources(
        &mut self,
        input: &str,
        _field: &gaze_types::FieldProvenance,
    ) -> Result<(), CodecErrorCode> {
        self.discover_rule_sources(input)
    }

    /// Probes a bounded routing identifier without learned detectors or shared cache state.
    /// Implementations without a separate deterministic pipeline retain the full isolated
    /// probe, which may refuse more identifiers but never weakens protection.
    fn deterministic_control_would_mutate(&mut self, input: &str) -> Result<bool, CodecErrorCode> {
        self.protect_with_prefix_cache_write_mode(input, PrefixCacheWriteMode::Suppress)
            .map(|output| output != input)
    }

    /// Protects one decoded value with an explicit prefix-cache mode.
    ///
    /// [`PrefixCacheWriteMode::Allow`] preserves the source-compatible delegation to
    /// [`Self::protect`]. [`PrefixCacheWriteMode::Suppress`] fails closed unless an
    /// implementation explicitly overrides this method with a stateless or isolated
    /// no-read/no-write guarantee.
    fn protect_with_prefix_cache_write_mode(
        &mut self,
        input: &str,
        mode: PrefixCacheWriteMode,
    ) -> Result<String, CodecErrorCode> {
        match mode {
            PrefixCacheWriteMode::Allow => self.protect(input),
            PrefixCacheWriteMode::Suppress => Err(CodecErrorCode::ProtectionFailedClosed),
        }
    }

    /// Verifies every request-known Rule occurrence in the expanded protected leaf.
    /// The default refuses: custom protectors must explicitly supply their proof.
    /// Implementations without Rule sources can prove their own fixed protection contract.
    fn verify_rule_coverage(&mut self, _protected: &str) -> Result<(), CodecErrorCode> {
        Err(CodecErrorCode::ProtectionFailedClosed)
    }

    /// Proves that every Gaze-shaped token belongs to the staged transaction.
    fn validate_token_shapes(&mut self, input: &str) -> Result<(), CodecErrorCode>;
}

/// Residual response proof boundary supplied by I4.
pub trait ResponseResidualValidator {
    /// Validates one complete restored logical value. Every finding must fit wholly in an
    /// authorized manifest-backed output range.
    fn validate(
        &mut self,
        value: &str,
        authorized_output_ranges: &[Range<usize>],
    ) -> Result<(), CodecErrorCode>;

    /// Validates a model outside the identifier grammar using full request evidence.
    fn validate_full_model(
        &mut self,
        value: &str,
        _snapshot: &CommittedSessionSnapshot,
    ) -> Result<(), CodecErrorCode> {
        self.validate(value, &[])
    }

    /// Validates an immutable model identifier with deterministic recognizers only.
    /// The default preserves full validation for implementations without this capability.
    fn validate_deterministic_model(
        &mut self,
        value: &str,
        _snapshot: &CommittedSessionSnapshot,
    ) -> Result<(), CodecErrorCode> {
        self.validate(value, &[])
    }
}

/// Private-field request transformation context.
pub struct RequestTransformContext<'a> {
    pseudonymizer: &'a mut dyn RequestPseudonymizer,
    format: WireFormat,
    limits: CodecLimits,
    inspection_projection_requested: bool,
    content_block_index: Option<usize>,
    opaque_carrier: Option<OpaqueCarrierLocation>,
    discovering_rules: bool,
    verifying_rules: bool,
}

impl<'a> RequestTransformContext<'a> {
    #[must_use]
    pub(crate) fn new(
        pseudonymizer: &'a mut dyn RequestPseudonymizer,
        format: WireFormat,
        limits: CodecLimits,
    ) -> Self {
        Self {
            pseudonymizer,
            format,
            limits,
            inspection_projection_requested: false,
            content_block_index: None,
            opaque_carrier: None,
            discovering_rules: false,
            verifying_rules: false,
        }
    }

    #[must_use]
    pub const fn format(&self) -> WireFormat {
        self.format
    }

    #[must_use]
    pub const fn limits(&self) -> CodecLimits {
        self.limits
    }

    pub(crate) fn request_inspection_projection(&mut self) {
        self.inspection_projection_requested = true;
    }

    pub(crate) const fn inspection_projection_requested(&self) -> bool {
        self.inspection_projection_requested
    }

    pub(crate) fn replace_content_block_index(
        &mut self,
        content_block_index: Option<usize>,
    ) -> Option<usize> {
        std::mem::replace(&mut self.content_block_index, content_block_index)
    }

    pub(crate) fn record_opaque_carrier(
        &mut self,
        scheme: OpaqueCarrierScheme,
        byte_offset: usize,
        byte_length: usize,
    ) {
        self.opaque_carrier.get_or_insert_with(|| {
            OpaqueCarrierLocation::new(scheme, byte_offset, byte_length, self.content_block_index)
        });
    }

    pub(crate) fn clear_opaque_carrier(&mut self) {
        self.opaque_carrier = None;
    }

    pub(crate) const fn opaque_carrier(&self) -> Option<OpaqueCarrierLocation> {
        self.opaque_carrier
    }

    pub(crate) fn discover_rules<T>(
        &mut self,
        visit: impl FnOnce(&mut Self) -> Result<T, CodecErrorCode>,
    ) -> Result<T, CodecErrorCode> {
        self.discovering_rules = true;
        let result = visit(self);
        self.discovering_rules = false;
        result
    }

    pub(crate) fn verify_rules<T>(
        &mut self,
        visit: impl FnOnce(&mut Self) -> Result<T, CodecErrorCode>,
    ) -> Result<T, CodecErrorCode> {
        self.verifying_rules = true;
        let result = visit(self);
        self.verifying_rules = false;
        result
    }

    pub(crate) fn protect(&mut self, input: &str) -> Result<String, CodecErrorCode> {
        if self.verifying_rules {
            self.pseudonymizer.verify_rule_coverage(input)?;
            return Ok(input.to_owned());
        }
        if self.discovering_rules {
            self.pseudonymizer.discover_rule_sources(input)?;
            return Ok(input.to_owned());
        }
        self.pseudonymizer
            .protect_with_prefix_cache_write_mode(input, PrefixCacheWriteMode::Allow)
    }

    pub(crate) fn protect_field(
        &mut self,
        input: &str,
        field: &gaze_types::FieldProvenance,
    ) -> Result<String, CodecErrorCode> {
        if self.verifying_rules {
            return self.protect(input);
        }
        if self.discovering_rules {
            self.pseudonymizer
                .discover_field_rule_sources(input, field)?;
            return Ok(input.to_owned());
        }
        self.pseudonymizer.protect_field(input, field)
    }

    /// Runs an isolated mutation probe that may neither reuse nor publish prefix-cache state.
    pub(crate) fn probe_without_prefix_cache_write(
        &mut self,
        input: &str,
    ) -> Result<String, CodecErrorCode> {
        if self.discovering_rules {
            // Immutable probes are checked after mutable Rule discovery is complete.
            return Ok(input.to_owned());
        }
        self.pseudonymizer
            .protect_with_prefix_cache_write_mode(input, PrefixCacheWriteMode::Suppress)
    }

    pub(crate) fn validate_token_shapes(&mut self, input: &str) -> Result<(), CodecErrorCode> {
        self.pseudonymizer.validate_token_shapes(input)
    }

    pub(crate) fn model_control_would_mutate(
        &mut self,
        input: &str,
    ) -> Result<bool, CodecErrorCode> {
        if is_model_identifier(input) {
            self.pseudonymizer.deterministic_control_would_mutate(input)
        } else {
            self.probe_without_prefix_cache_write(input)
                .map(|output| output != input)
        }
    }
}

/// Private-field response transformation context.
pub struct ResponseTransformContext<'a> {
    snapshot: &'a CommittedSessionSnapshot,
    residual: &'a mut dyn ResponseResidualValidator,
    format: WireFormat,
    limits: CodecLimits,
    inspection_projection_requested: bool,
    restore_tools: &'a BTreeSet<String>,
}

/// No declared tools: every tool's input keeps its tokens.
static NO_RESTORE_TOOLS: BTreeSet<String> = BTreeSet::new();

impl<'a> ResponseTransformContext<'a> {
    #[must_use]
    pub(crate) fn new(
        snapshot: &'a CommittedSessionSnapshot,
        residual: &'a mut dyn ResponseResidualValidator,
        format: WireFormat,
        limits: CodecLimits,
    ) -> Self {
        Self {
            snapshot,
            residual,
            format,
            limits,
            inspection_projection_requested: false,
            restore_tools: &NO_RESTORE_TOOLS,
        }
    }

    /// Declares the tools whose input restores; see [`crate::ProxyConfig::with_restore_tools`].
    pub(crate) fn set_restore_tools(&mut self, tools: &'a BTreeSet<String>) {
        self.restore_tools = tools;
    }

    /// Whether the input of a call to `tool` restores.
    pub(crate) fn restores_tool_input(&self, tool: Option<&str>) -> bool {
        tool.is_some_and(|tool| self.restore_tools.contains(tool))
    }

    #[must_use]
    pub const fn format(&self) -> WireFormat {
        self.format
    }

    #[must_use]
    pub const fn limits(&self) -> CodecLimits {
        self.limits
    }

    pub(crate) fn request_inspection_projection(&mut self) {
        self.inspection_projection_requested = true;
    }

    pub(crate) const fn inspection_projection_requested(&self) -> bool {
        self.inspection_projection_requested
    }

    pub(crate) fn restore(
        &mut self,
        input: &str,
    ) -> Result<RestoredTextWithProvenance, CodecErrorCode> {
        self.snapshot
            .restore_strict_text_with_provenance(input)
            .map_err(map_restore_error)
    }

    /// [`Self::restore`] for a decoded JSON destination: a token minted from a JSON-escaped
    /// capture restores to the value its escapes spell, not to its escaped source bytes.
    pub(crate) fn restore_decoded(
        &mut self,
        input: &str,
    ) -> Result<RestoredTextWithProvenance, CodecErrorCode> {
        self.snapshot
            .restore_strict_decoded_text_with_provenance(input)
            .map_err(map_restore_error)
    }

    pub(crate) fn validate_model(&mut self, value: &str) -> Result<(), CodecErrorCode> {
        if is_model_identifier(value) {
            self.residual
                .validate_deterministic_model(value, self.snapshot)
        } else {
            self.residual.validate_full_model(value, self.snapshot)
        }
    }

    pub(crate) fn validate(
        &mut self,
        value: &str,
        authorized_output_ranges: &[Range<usize>],
    ) -> Result<(), CodecErrorCode> {
        self.residual.validate(value, authorized_output_ranges)
    }
}

fn map_restore_error(_error: RestoreError) -> CodecErrorCode {
    CodecErrorCode::RestoreFailedClosed
}

/// Output-coordinate proof retained beside the exact emitted buffer.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct OutputProvenance {
    authorized_output_ranges: Vec<Range<usize>>,
    signed_opaque_ranges: Vec<Range<usize>>,
    occurrence_count: usize,
    final_buffer_verified: bool,
}

impl OutputProvenance {
    #[must_use]
    pub fn authorized_output_ranges(&self) -> &[Range<usize>] {
        &self.authorized_output_ranges
    }

    #[must_use]
    pub fn signed_opaque_ranges(&self) -> &[Range<usize>] {
        &self.signed_opaque_ranges
    }

    #[must_use]
    pub const fn occurrence_count(&self) -> usize {
        self.occurrence_count
    }

    #[must_use]
    pub const fn final_buffer_verified(&self) -> bool {
        self.final_buffer_verified
    }

    pub(crate) fn record_authorized(&mut self, range: Range<usize>) {
        push_coalesced(&mut self.authorized_output_ranges, range);
    }

    pub(crate) fn record_signed(&mut self, range: Range<usize>) {
        push_coalesced(&mut self.signed_opaque_ranges, range);
    }

    pub(crate) fn set_occurrence_count(&mut self, count: usize) {
        self.occurrence_count = count;
    }

    pub(crate) fn mark_final_buffer_verified(&mut self) {
        self.final_buffer_verified = true;
    }
}

fn push_coalesced(ranges: &mut Vec<Range<usize>>, range: Range<usize>) {
    if range.start >= range.end {
        return;
    }
    if let Some(previous) = ranges.last_mut() {
        if range.start <= previous.end {
            previous.end = previous.end.max(range.end);
            return;
        }
    }
    ranges.push(range);
}

/// Crate-private structural projection created lazily from codec-owned proved structure.
pub(crate) struct InspectionStructuralProjectionV1 {
    pub(crate) json_shape: ProjectionAvailabilityV1<JsonShapeSummaryV1>,
    pub(crate) sse_timeline: ProjectionAvailabilityV1<SseTimelineMetaV1>,
}

impl InspectionStructuralProjectionV1 {
    pub(crate) const fn unsupported() -> Self {
        Self {
            json_shape: ProjectionAvailabilityV1::Omitted(
                ProjectionOmissionReasonV1::UnsupportedFormat,
            ),
            sse_timeline: ProjectionAvailabilityV1::Omitted(
                ProjectionOmissionReasonV1::UnsupportedFormat,
            ),
        }
    }

    pub(crate) const fn unavailable(format: WireFormat) -> Self {
        match format {
            WireFormat::Json => Self {
                json_shape: ProjectionAvailabilityV1::Omitted(
                    ProjectionOmissionReasonV1::ProjectionFailedClosed,
                ),
                sse_timeline: ProjectionAvailabilityV1::Omitted(
                    ProjectionOmissionReasonV1::UnsupportedFormat,
                ),
            },
            WireFormat::Sse => Self {
                json_shape: ProjectionAvailabilityV1::Omitted(
                    ProjectionOmissionReasonV1::UnsupportedFormat,
                ),
                sse_timeline: ProjectionAvailabilityV1::Omitted(
                    ProjectionOmissionReasonV1::ProjectionFailedClosed,
                ),
            },
            WireFormat::Ndjson | WireFormat::Utf8Text | WireFormat::Empty => Self {
                json_shape: ProjectionAvailabilityV1::Omitted(
                    ProjectionOmissionReasonV1::UnsupportedFormat,
                ),
                sse_timeline: ProjectionAvailabilityV1::Omitted(
                    ProjectionOmissionReasonV1::UnsupportedFormat,
                ),
            },
        }
    }
}

/// Opaque crate-private parsed facts moved from the codec's existing proof pass.
///
/// These facts are retained only for an immutable startup-selected stage. Turning them into an
/// inspection source/timeline remains inside the `gaze-inspection` build closure, after its real
/// lifecycle pre-projection fence. Proved bytes are never reparsed by the proxy.
pub(crate) enum InspectionParsedFactsV1 {
    AnthropicJson(crate::anthropic::JsonInspectionParsedFactsV1),
    AnthropicSse(crate::anthropic::SseInspectionParsedFactsV1),
}

impl InspectionParsedFactsV1 {
    pub(crate) fn project(self) -> InspectionStructuralProjectionV1 {
        match self {
            Self::AnthropicJson(facts) => facts.project(),
            Self::AnthropicSse(facts) => facts.project(),
        }
    }
}

macro_rules! proved_body {
    ($name:ident) => {
        pub struct $name {
            bytes: Vec<u8>,
            format: WireFormat,
            provenance: OutputProvenance,
            inspection_parsed_facts: Option<InspectionParsedFactsV1>,
            signed_or_encrypted_surface: bool,
        }

        impl $name {
            pub(crate) fn new(
                bytes: Vec<u8>,
                format: WireFormat,
                provenance: OutputProvenance,
            ) -> Self {
                let signed_or_encrypted_surface = !provenance.signed_opaque_ranges().is_empty();
                Self {
                    bytes,
                    format,
                    provenance,
                    inspection_parsed_facts: None,
                    signed_or_encrypted_surface,
                }
            }

            pub(crate) fn new_with_inspection_parsed_facts(
                bytes: Vec<u8>,
                format: WireFormat,
                provenance: OutputProvenance,
                inspection_parsed_facts: InspectionParsedFactsV1,
            ) -> Self {
                let signed_or_encrypted_surface = !provenance.signed_opaque_ranges().is_empty();
                Self {
                    bytes,
                    format,
                    provenance,
                    inspection_parsed_facts: (!signed_or_encrypted_surface)
                        .then_some(inspection_parsed_facts),
                    signed_or_encrypted_surface,
                }
            }

            #[must_use]
            pub fn bytes(&self) -> &[u8] {
                &self.bytes
            }

            #[must_use]
            pub const fn format(&self) -> WireFormat {
                self.format
            }

            #[must_use]
            pub const fn provenance(&self) -> &OutputProvenance {
                &self.provenance
            }

            pub(crate) const fn signed_or_encrypted_surface(&self) -> bool {
                self.signed_or_encrypted_surface
            }

            pub(crate) fn into_inspection_parts(
                self,
            ) -> (Vec<u8>, Option<InspectionParsedFactsV1>, bool) {
                (
                    self.bytes,
                    self.inspection_parsed_facts,
                    self.signed_or_encrypted_surface,
                )
            }

            pub(crate) fn take_inspection_parsed_facts(
                &mut self,
            ) -> Option<InspectionParsedFactsV1> {
                self.inspection_parsed_facts.take()
            }

            #[must_use]
            pub fn into_bytes(self) -> Vec<u8> {
                self.bytes
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(stringify!($name))
            }
        }
    };
}

proved_body!(ProvedRequestBody);
proved_body!(ProvedResponseBody);

/// Object-safe, synchronous, transport-free body codec.
pub trait BodyCodec: Send + Sync + 'static {
    fn protect_request(
        &self,
        input: &[u8],
        ctx: &mut RequestTransformContext<'_>,
    ) -> Result<ProvedRequestBody, CodecError>;

    fn restore_response(
        &self,
        input: &[u8],
        ctx: &mut ResponseTransformContext<'_>,
    ) -> Result<ProvedResponseBody, CodecError>;
}
