use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, OnceLock, RwLock, RwLockWriteGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hmac::{Hmac, Mac};
use rand::RngCore;
use regex::Regex;
use secrecy::{ExposeSecret, SecretBox};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};

use crate::detector::PiiClass;
use crate::policy::{Policy, SessionScope};
use crate::spelling::{decode_json_string_content, is_json_escaped_spelling, SourceSpelling};
use crate::sweep::{ManifestEvidence, SweepMatcher, SweepSource};
use crate::{Error, Result};
use gaze_types::{
    DocumentExtension, RestoreDecision, RestorePolicy, RestoreTelemetry,
    RESTORE_PHASE_MANIFEST_BYPASS_SCAN, RESTORE_PHASE_MANIFEST_LOOKUP,
    RESTORE_PHASE_UNKNOWN_TOKEN_SCAN,
};

const DEFAULT_PERSISTENT_TTL_SECS: u64 = 86_400;
const DEFAULT_COUNTER_FAMILY: &str = "counter";
const SNAPSHOT_VERSION_V2: u8 = 2;
const SNAPSHOT_VERSION_V3: u8 = 3;
const SNAPSHOT_VERSION_V4: u8 = 4;
const SNAPSHOT_VERSION_V5: u8 = 5;
/// v6 adds the per-entry evidence tier the repeat-value sweep reads. Older
/// readers reject it as an unknown version instead of silently dropping the
/// field and sweeping nothing.
const SNAPSHOT_VERSION_V6: u8 = 6;
/// v7 adds the per-entry source spelling that restore into decoded JSON reads.
/// Only a manifest holding a JSON-escaped value is written as v7, so a v6
/// reader refuses exactly the blobs it would restore to the wrong value and
/// keeps reading every other blob.
const SNAPSHOT_VERSION_V7: u8 = 7;
/// v8 preserves the private-identifier key. Older readers must reject these
/// blobs instead of losing the namespace needed by later host-context turns.
const SNAPSHOT_VERSION_V8: u8 = 8;

pub type RestoreError = Error;

/// Class-only failures for bounded restoration of untrusted request text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BoundedRestoreError {
    /// A recognized token is malformed or absent from the frozen session.
    #[error("request token rejected")]
    UnknownToken,
    /// A manifest-owned run admits more than one valid token split.
    #[error("request token run ambiguous")]
    AmbiguousTokenRun,
    /// The manifest matcher could not be constructed.
    #[error("request token matcher build failed")]
    RestoreMatcherBuild,
    /// Restored UTF-8 bytes would exceed the caller's budget.
    #[error("request restoration limit exceeded")]
    CapExceeded,
    /// Recognized token syntax is malformed.
    #[error("request token malformed")]
    MalformedToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RestoreEventKind {
    ManifestBypass,
    FreshPiiDetected,
}

impl RestoreEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ManifestBypass => "manifest_bypass",
            Self::FreshPiiDetected => "fresh_pii_detected",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RestoreEvent {
    pub kind: RestoreEventKind,
    pub class: PiiClass,
    pub raw_sha256: String,
    pub location: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedRestoreToken {
    pub class: PiiClass,
    pub ordinal: u32,
    pub raw: String,
}

/// Persistence scope of a [`Session`]'s token manifest.
///
/// `Scope` chooses *persistence*, not *isolation*. A [`Session`] instance is the
/// pseudonym namespace boundary; two Sessions never share counters or value-keyed
/// lookups, regardless of which `Scope` variant they use.
///
/// | Variant | Use case | `export()` allowed |
/// |---------|----------|--------------------|
/// | `Ephemeral` | Process-bound one-off redaction; namespace lives until the Session is dropped | No |
/// | `Conversation(id)` | Keyed multi-turn LLM sessions that can be re-opened across process restarts, storage backend-dependent | Yes |
/// | `Persistent { ttl: Duration }` | Long-lived sessions across restarts | Yes |
///
/// Do not share one `Scope::Ephemeral` Session across logical conversations if
/// each conversation should start with independent `Email_1` / `Person_1`
/// counters. Use one [`Session`] per logical isolation boundary.
///
/// `Persistent`'s `ttl` is a [`std::time::Duration`]. `SensitiveSnapshot`s exported from a
/// persistent session carry the TTL; [`Session::import`] returns `Error::BlobExpired { .. }` once
/// the deadline has elapsed.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Scope {
    Ephemeral,
    Conversation(String),
    Persistent { ttl: Duration },
}

/// Serializable snapshot of a [`Session`]'s token manifest.
///
/// Produced by [`Session::export`] and consumed by [`Session::import`]. Carries the full
/// token-to-PII mapping plus any private-identifier key. Treat it as sensitive as the original
/// document.
///
/// **Storage:** the snapshot is delivered as raw bytes via [`Self::into_bytes`] and reconstructed
/// via `SensitiveSnapshot::from(Vec<u8>)`. There is no `Serialize`/`Deserialize` impl - bytes are
/// the wire format. Encrypt at rest, bind to a conversation/user, enforce a TTL.
///
/// **Must not:** send to the LLM, analytics, browser clients, logs, or support tickets.
///
/// The audit log (`gaze-audit`) is **not** a restore source; only this snapshot can reconstruct
/// original PII values.
#[derive(Debug, Clone)]
pub struct SensitiveSnapshot(Vec<u8>);

impl SensitiveSnapshot {
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl From<Vec<u8>> for SensitiveSnapshot {
    fn from(value: Vec<u8>) -> Self {
        Self(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(test), derive(Hash))]
struct TokenKey {
    family: String,
    class: PiiClass,
    raw: String,
}

#[cfg(test)]
thread_local! {
    static MANIFEST_FULL_RECOMPUTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TOKEN_KEY_HASHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl std::hash::Hash for TokenKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        TOKEN_KEY_HASHES.with(|count| count.set(count.get() + 1));
        self.family.hash(state);
        self.class.hash(state);
        self.raw.hash(state);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SnapshotEntry {
    class: PiiClass,
    raw: String,
    token: String,
    #[serde(default = "default_counter_family")]
    family: String,
    /// Evidence the value was found with (v6+). Entries from older blobs
    /// carry none and are never swept: their tier is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence: Option<ManifestEvidence>,
    /// Spelling the value was minted with (v7+). Absent means plain.
    #[serde(default, skip_serializing_if = "SourceSpelling::is_plain")]
    spelling: SourceSpelling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshotEntry {
    pub class: PiiClass,
    pub raw: String,
    pub token: String,
    pub family: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum SnapshotScope {
    Ephemeral,
    Conversation(String),
    Persistent { ttl_secs: u64 },
}

#[derive(Clone, Serialize, Deserialize)]
struct SnapshotOpaqueKey([u8; 32]);

impl fmt::Debug for SnapshotOpaqueKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl Drop for SnapshotOpaqueKey {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SnapshotPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opaque_identifier_key: Option<SnapshotOpaqueKey>,
    scope: SnapshotScope,
    #[serde(deserialize_with = "deserialize_session_hex")]
    session_hex: String,
    entries: Vec<SnapshotEntry>,
    #[serde(default)]
    issued_at: u64,
    #[serde(default)]
    next_by_class: Vec<(PiiClass, usize)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    document: Option<DocumentExtension>,
}

/// Shared by every reader of the same token map, including staged validation
/// and committed proxy snapshots. A new mapping replaces the entire cache.
#[derive(Default)]
struct RestoreMatcherCache {
    matcher: OnceLock<std::result::Result<Option<RestoreMatcher>, ()>>,
}

struct RestoreMatcher {
    matcher: aho_corasick::AhoCorasick,
    allocation_bytes: usize,
}

impl RestoreMatcher {
    fn compute_allocation_bytes(&self) -> usize {
        #[cfg(test)]
        RESTORE_ALLOCATION_RECOMPUTES.with(|count| count.set(count.get() + 1));
        self.matcher.memory_usage()
    }

    fn allocation_bytes(&self) -> usize {
        self.allocation_bytes
    }
}

#[derive(Clone)]
struct SessionState {
    generation: u64,
    semantic_revision: u64,
    deterministic_sweep: bool,
    next_by_class: HashMap<PiiClass, usize>,
    token_by_value: HashMap<TokenKey, String>,
    value_by_token: HashMap<String, String>,
    evidence_by_value: HashMap<TokenKey, ManifestEvidence>,
    /// Tokens minted for a [`SourceSpelling::JsonEscaped`] value. Every other
    /// token is plain. Written once, when the token is minted.
    json_spelled: HashSet<String>,
    restore_matcher_cache: Arc<RestoreMatcherCache>,
    /// Matcher over the sweepable values. Cleared whenever a value's evidence
    /// changes, like the restore matcher cache when a token is minted.
    sweep_matcher_cache: Option<Arc<SweepMatcher>>,
}

impl SessionState {
    fn empty() -> Self {
        Self {
            generation: 0,
            semantic_revision: 0,
            deterministic_sweep: false,
            next_by_class: HashMap::new(),
            token_by_value: HashMap::new(),
            value_by_token: HashMap::new(),
            evidence_by_value: HashMap::new(),
            json_spelled: HashSet::new(),
            restore_matcher_cache: Arc::default(),
            sweep_matcher_cache: None,
        }
    }

    fn advance_generation(&mut self) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("session generation exhausted");
    }
}

struct SessionIdentity {
    scope: Scope,
    session_hex: [u8; 4],
    audit_session_id: String,
    signing_key: SessionKey,
    opaque_identifier_key: RwLock<Option<SessionKey>>,
}

/// A strict restoration result with manifest-authorized output coordinates.
///
/// Each range is a UTF-8 byte range in `text` produced by one or more adjacent
/// known manifest replacements. Ranges never authorize provider-origin bytes.
/// The type intentionally has no `Debug`, `Display`, or serialization surface
/// because `text` may contain restored owner PII.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RestoredTextWithProvenance {
    pub text: String,
    pub authorized_output_ranges: Vec<Range<usize>>,
}

/// Owner-side restoration and the classification of its remaining token shapes.
/// No debug or serialization surface: restored values and unknown shapes may be sensitive.
#[non_exhaustive]
pub struct RestoreAssessment {
    pub(crate) restored: RestoredTextWithProvenance,
    pub(crate) unknown_tokens: Vec<String>,
    pub(crate) manifest_bypass_count: u64,
    pub(crate) trap_shape_count: u64,
}

impl RestoreAssessment {
    /// Unresolved canonical placeholders or incomplete wrappers in output order.
    /// Never suitable for audit logging.
    pub fn unknown_tokens(&self) -> &[String] {
        &self.unknown_tokens
    }

    /// Consume the assessment and return owner-side text with substitution provenance.
    pub fn into_restored(self) -> RestoredTextWithProvenance {
        self.restored
    }

    /// Derive metadata-only counters and the existing strict/lenient decision vocabulary.
    pub fn telemetry(&self, policy: RestorePolicy) -> RestoreTelemetry {
        let mut telemetry = RestoreTelemetry::new(policy);
        telemetry.phase_execution_mask = RESTORE_PHASE_MANIFEST_LOOKUP
            | RESTORE_PHASE_UNKNOWN_TOKEN_SCAN
            | RESTORE_PHASE_MANIFEST_BYPASS_SCAN;
        telemetry.unknown_token_count = self.unknown_tokens.len() as u64;
        telemetry.manifest_bypass_count = self.manifest_bypass_count;
        telemetry.trap_shape_count = self.trap_shape_count;
        telemetry.restore_decision = match (policy, telemetry.unknown_token_count) {
            (_, 0) => RestoreDecision::Success,
            (RestorePolicy::Strict, _) => RestoreDecision::Failed,
            (RestorePolicy::Lenient, _) => RestoreDecision::Partial,
            (_, _) => RestoreDecision::Failed,
        };
        telemetry
    }
}

/// Closed failures produced while committing a staged session transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionTransactionError {
    GenerationConflict,
    CapacityExceeded,
}

impl fmt::Display for SessionTransactionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::GenerationConflict => "session_generation_conflict",
            Self::CapacityExceeded => "session_capacity_exceeded",
        })
    }
}

impl std::error::Error for SessionTransactionError {}

/// Mutable, isolated staging state captured from one [`Session`] generation.
///
/// Fields are private so callers cannot substitute an unrelated session state
/// or protected identity. Dropping without [`Self::commit`] publishes nothing.
pub struct SessionTransaction<'session> {
    session: &'session Session,
    identity: Arc<SessionIdentity>,
    captured_generation: u64,
    /// The committed state this transaction started from.
    base: Arc<SessionState>,
    /// Changes staged since `base`, computed once per semantic revision.
    reuse_delta: Option<(u64, Arc<ReuseDelta>)>,
    staged: SessionState,
    manifest_limit: Option<usize>,
    manifest_charge: Option<(usize, [usize; 5])>,
    capacity_exceeded: bool,
}

/// Additions staged since a transaction began, for [`SessionTransaction::reuse_unaffected`].
struct ReuseDelta {
    tokens: Vec<String>,
    undelimited_token: bool,
    sweep: Option<SweepMatcher>,
}

/// A validated commit holding the session's exclusive publication lock.
///
/// Dropping this value publishes nothing. Keep its lifetime short and do not
/// access the same session while it is held. External durable writes can finish
/// before [`Self::commit`] publishes the already allocated snapshot infallibly.
pub struct PreparedSessionCommit<'session> {
    boundary: RwLockWriteGuard<'session, Arc<SessionState>>,
    snapshot: CommittedSessionSnapshot,
}

impl PreparedSessionCommit<'_> {
    /// Publish the prepared snapshot without another validation or allocation.
    pub fn commit(mut self) -> CommittedSessionSnapshot {
        *self.boundary = Arc::clone(&self.snapshot.state);
        self.snapshot
    }
}

/// Immutable restore-only state returned by a successful transaction commit.
///
/// The snapshot has no tokenization, cache, manifest, export, or commit API.
/// Later mutation of the live [`Session`] cannot change this snapshot.
///
/// ```compile_fail
/// use gaze::{PiiClass, Scope, Session};
///
/// let session = Session::new(Scope::Ephemeral)?;
/// let mut transaction = session.begin_transaction();
/// transaction.tokenize(&PiiClass::Name, "Dr. Schmidt")?; // fixture-cited(crates/gaze/src/session.rs:session::tests::committed_snapshot_is_stable_after_later_live_mutation)
/// let snapshot = transaction.commit()?;
/// snapshot.tokenize(&PiiClass::Name, "Another Synthetic Name")?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct CommittedSessionSnapshot {
    identity: Arc<SessionIdentity>,
    state: Arc<SessionState>,
}

/// Owns the token manifest for one pseudonym namespace.
///
/// A `Session` holds the bidirectional map between PII values and their pseudonymous tokens.
/// Create one per conversation and thread it through every [`Pipeline::redact`] call.
///
/// A `Session` is the boundary of a pseudonym namespace. Each new `Session`
/// starts with fresh per-class counters (`Person_1`, `Email_1`, etc.) and a
/// fresh `session_hex` prefix. Two Sessions never share `next_by_class`,
/// `token_by_value`, or `value_by_token`, regardless of `Scope` variant.
///
/// The [`Scope`] variant chooses *persistence*, not *isolation*:
///
/// - `Scope::Ephemeral` is process-bound. Its namespace lives until the
///   Session is dropped. Use it for ad-hoc one-off redaction. Do not share one
///   `Ephemeral` Session across logical conversations if those conversations
///   should have independent counters and value-to-token mappings.
/// - `Scope::Conversation(String)` is a keyed namespace that can be re-opened
///   across process restarts when the adopter stores and imports the session
///   snapshot. Use it for per-conversation chat or per-thread agents.
/// - `Scope::Persistent { .. }` is a long-lived namespace with a TTL encoded in
///   exported snapshots.
///
/// Picking the wrong variant does not break single-call redaction correctness,
/// but it can produce cross-call linkability: identical raw values fed into one
/// Session always map to the same pseudonym, so downstream consumers can link
/// mentions across contexts that the adopter intended to keep independent.
///
/// # Restore workflow
///
/// 1. Call [`Pipeline::redact`] - returns a [`gaze_types::CleanDocument`] and updates the session
///    map.
/// 2. Call [`Session::export`] to produce a [`SensitiveSnapshot`].
/// 3. Persist the raw bytes (`snapshot.into_bytes()`) **encrypted at rest** - they contain
///    original PII.
/// 4. Send only the cleaned text to the LLM.
/// 5. After the LLM responds, call [`Session::import`] with `SensitiveSnapshot::from(bytes)`.
/// 6. Call [`Session::restore_strict_text`] on the complete LLM response. Keep its
///    restored output on the owner side.
///
/// Document workflows use the same restore root. Call [`Session::export_with_extension`] only when
/// writing a `gaze-document` bundle that needs signed integrity hashes and codec provenance; plain
/// text adopters should keep using [`Session::export`].
///
/// # Round-trip example
///
/// ```rust
/// use gaze::{
///     Action, ClassRule, CleanDocument, DefaultRule, Detection, Detector, PiiClass,
///     Pipeline, RawDocument, Scope, SensitiveSnapshot, Session,
/// };
///
/// struct ExampleEmailDetector;
///
/// impl Detector for ExampleEmailDetector {
///     fn detect(&self, input: &str) -> Vec<Detection> {
///         let email = "alice@example.invalid"; // fixture-cited(crates/gaze/src/session.rs:session::tests::snapshot_round_trip_two_families_same_class_raw_preserved_under_shared_counter)
///         input
///             .find(email)
///             .map(|start| Detection::new(start..start + email.len(), PiiClass::Email, "docs"))
///             .into_iter()
///             .collect()
///     }
/// }
///
/// let pipeline = Pipeline::builder()
///     .detector(ExampleEmailDetector)
///     .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
///     .rule(DefaultRule::new(Action::Preserve))
///     .build()?;
/// let session = Session::new(Scope::Conversation("conv-1".into()))?;
///
/// let CleanDocument::Text(clean) = pipeline.redact(
///     &session,
///     RawDocument::Text("alice@example.invalid".into()), // fixture-cited(crates/gaze/src/session.rs:session::tests::snapshot_round_trip_two_families_same_class_raw_preserved_under_shared_counter)
/// )? else {
///     panic!("text variant expected");
/// };
///
/// // Export before sending clean text to the LLM. Persist `blob` encrypted at rest.
/// let snapshot = session.export()?;
/// let blob: Vec<u8> = snapshot.into_bytes();
///
/// // Restore on the owner side after the LLM responds.
/// let restored_session = Session::import(SensitiveSnapshot::from(blob))?;
/// let restored = restored_session.restore_strict_text(&format!("Kunde_7 {clean}"))?;
/// assert_eq!(restored, "Kunde_7 alice@example.invalid"); // fixture-cited(crates/gaze/src/session.rs:session::tests::snapshot_round_trip_two_families_same_class_raw_preserved_under_shared_counter)
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// See: `docs/explanation/core/session-contract.md` for the full architecture contract.
///
/// [`Pipeline::redact`]: crate::Pipeline::redact
// intentionally not Debug: contains session signing key and token manifest
pub struct Session {
    identity: Arc<SessionIdentity>,
    state: RwLock<Arc<SessionState>>,
}

impl Session {
    pub fn new(scope: Scope) -> Result<Self> {
        Ok(Self {
            identity: Arc::new(SessionIdentity {
                scope,
                session_hex: random_session_hex(),
                audit_session_id: new_audit_session_id(),
                signing_key: SessionKey::generate()?,
                opaque_identifier_key: RwLock::new(None),
            }),
            state: RwLock::new(Arc::new(SessionState::empty())),
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    /// Constructs a benchmark/test-only Session with a fixed token prefix.
    ///
    /// This constructor is forbidden in production; production callers must use
    /// [`Session::new`] so session unlinkability continues to use fresh randomness.
    pub fn new_with_session_hex_for_tests(scope: Scope, session_hex: [u8; 4]) -> Result<Self> {
        Ok(Self {
            identity: Arc::new(SessionIdentity {
                scope,
                session_hex,
                audit_session_id: new_audit_session_id(),
                signing_key: SessionKey::generate()?,
                opaque_identifier_key: RwLock::new(None),
            }),
            state: RwLock::new(Arc::new(SessionState::empty())),
        })
    }

    pub fn from_policy(policy: &Policy) -> Result<Self> {
        Self::from_policy_with_ttl_override(policy, None)
    }

    pub fn from_policy_with_ttl_override(
        policy: &Policy,
        ttl_secs_override: Option<u64>,
    ) -> Result<Self> {
        let scope = match policy.session.scope {
            SessionScope::Ephemeral => Scope::Ephemeral,
            SessionScope::Conversation => Scope::Conversation("cli".to_string()),
            SessionScope::Persistent => {
                let ttl_secs = ttl_secs_override
                    .or(policy.session.ttl_secs)
                    .unwrap_or(DEFAULT_PERSISTENT_TTL_SECS);
                Scope::Persistent {
                    ttl: Duration::from_secs(ttl_secs),
                }
            }
        };

        Self::new(scope)
    }

    /// Conservative allocation charge of the current manifest.
    pub fn manifest_allocation_bytes(&self) -> usize {
        manifest_allocation_bytes(&self.state_snapshot())
    }

    /// Capture the current complete immutable state for isolated mutation.
    pub fn begin_transaction(&self) -> SessionTransaction<'_> {
        let state = self.state_snapshot();
        SessionTransaction {
            session: self,
            identity: Arc::clone(&self.identity),
            captured_generation: state.generation,
            staged: (*state).clone(),
            base: state,
            reuse_delta: None,
            manifest_limit: None,
            manifest_charge: None,
            capacity_exceeded: false,
        }
    }

    fn state_snapshot(&self) -> Arc<SessionState> {
        Arc::clone(
            &self
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    fn mutate_state<R>(&self, update: impl FnOnce(&mut SessionState) -> (R, bool)) -> R {
        let mut boundary = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Copying the whole state on every call made minting N values
        // O(N^2). Update in place unless a reader still holds a
        // snapshot. `update` must leave the state untouched when it reports
        // no change, and must not panic after its first write.
        if let Some(state) = Arc::get_mut(&mut boundary) {
            let (output, changed) = update(state);
            if changed {
                state.advance_generation();
            }
            return output;
        }
        let mut next = (**boundary).clone();
        let (output, changed) = update(&mut next);
        if changed {
            next.advance_generation();
            *boundary = Arc::new(next);
        }
        output
    }

    pub fn tokenize(&self, class: &PiiClass, raw: &str) -> Result<String> {
        self.tokenize_with_family(DEFAULT_COUNTER_FAMILY, class, raw)
    }

    pub fn tokenize_with_family(
        &self,
        family: &str,
        class: &PiiClass,
        raw: &str,
    ) -> Result<String> {
        self.tokenize_spelled(family, class, raw, SourceSpelling::Plain)
    }

    /// [`Self::tokenize_with_family`] for a value captured in `spelling`. The
    /// spelling is recorded only when this call mints the token.
    pub(crate) fn tokenize_spelled(
        &self,
        family: &str,
        class: &PiiClass,
        raw: &str,
        spelling: SourceSpelling,
    ) -> Result<String> {
        self.intern_mapping(Some(family), class, raw, spelling, |index| {
            format!("<{}:{}_{}>", self.session_hex(), class.class_name(), index)
        })
    }

    pub fn format_preserving_fake(&self, class: &PiiClass, raw: &str) -> Result<String> {
        self.format_preserving_fake_spelled(class, raw, SourceSpelling::Plain)
    }

    pub(crate) fn format_preserving_fake_spelled(
        &self,
        class: &PiiClass,
        raw: &str,
        spelling: SourceSpelling,
    ) -> Result<String> {
        self.intern_mapping(None, class, raw, spelling, |index| match class {
            PiiClass::Email => format!("email{index}.{}@gaze-fake.invalid", self.session_hex()),
            PiiClass::Name | PiiClass::Location | PiiClass::Organization => format!(
                "{}:{}_{}",
                self.session_hex(),
                class.class_name().to_ascii_lowercase(),
                index
            ),
            // Lowercasing preserves the dedicated `custom:` sentinel namespace
            // for format-preserving fakes, so restore can detect them too.
            other => format!(
                "{}:custom:{}_{index}",
                self.session_hex(),
                other.legacy_custom_name().unwrap_or_default()
            ),
        })
    }

    /// Records the evidence a minted value was found with, keeping the
    /// strongest tier seen. `family` is `None` for format-preserving fakes.
    pub(crate) fn record_evidence(
        &self,
        family: Option<&str>,
        class: &PiiClass,
        raw: &str,
        evidence: ManifestEvidence,
    ) {
        self.mutate_state(|state| {
            (
                (),
                record_evidence_in_state(state, family, class, raw, evidence),
            )
        })
    }

    /// Matcher over this session's sweepable values, or `None` when it holds
    /// none. Built once per state change and cached.
    pub(crate) fn sweep_matcher(&self) -> Result<Option<Arc<SweepMatcher>>> {
        let captured = self.state_snapshot();
        if let Some(matcher) = &captured.sweep_matcher_cache {
            return Ok(Some(Arc::clone(matcher)));
        }
        let Some(matcher) = build_sweep_matcher(&captured)? else {
            return Ok(None);
        };
        let generation = captured.generation;
        // Release the snapshot so installing the cache can skip the copy.
        drop(captured);
        let mut boundary = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if boundary.generation == generation {
            if let Some(state) = Arc::get_mut(&mut boundary) {
                state.sweep_matcher_cache = Some(Arc::clone(&matcher));
            } else {
                let mut next = (**boundary).clone();
                next.sweep_matcher_cache = Some(Arc::clone(&matcher));
                *boundary = Arc::new(next);
            }
        }
        Ok(Some(matcher))
    }

    fn intern_mapping<F>(
        &self,
        family: Option<&str>,
        class: &PiiClass,
        raw: &str,
        spelling: SourceSpelling,
        build: F,
    ) -> Result<String>
    where
        F: FnOnce(usize) -> String,
    {
        class.validate_custom_name()?;
        let family_key = family.unwrap_or(DEFAULT_COUNTER_FAMILY);
        Ok(self.mutate_state(|state| {
            intern_mapping_in_state(state, family_key, class, raw, spelling, build)
        }))
    }

    /// Enumerate every live token string emitted by this session.
    ///
    /// Intended for restore-side callers that need to build an exact-literal
    /// alternation regex over the session map (Pass 1 of the two-pass restore
    /// strategy): replacing token-shaped strings via
    /// a class-shape regex alone is unsafe because it either (a) straddles
    /// word boundaries into adjacent text, or (b) misses lowercase
    /// FormatPreserve shapes like `location_1`. Feeding these exact strings
    /// into `regex::escape` and sorting longest-first avoids both pitfalls.
    ///
    /// Returned order is unspecified — callers that rely on longest-first
    /// matching must sort the returned vector themselves.
    pub fn tokens(&self) -> Vec<String> {
        self.state_snapshot()
            .value_by_token
            .keys()
            .cloned()
            .collect()
    }

    /// Compatibility probe: prefix storage is disabled, so this always returns zero.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn prefix_cache_entry_count(&self) -> usize {
        0
    }

    pub fn contains_token(&self, token: &str) -> bool {
        self.state_snapshot().value_by_token.contains_key(token)
    }

    pub fn session_hex(&self) -> String {
        hex::encode(self.identity.session_hex)
    }

    /// Unique manifest classes, without copying the original values.
    pub fn classes(&self) -> BTreeSet<PiiClass> {
        let state = self.state_snapshot();
        state
            .token_by_value
            .keys()
            .map(|key| key.class.clone())
            .chain(state.next_by_class.keys().cloned())
            .collect()
    }

    /// Whether a trusted private-identifier namespace is available.
    /// Old snapshots have no key until their first new private identifier is created.
    pub fn has_opaque_identifier_key(&self) -> bool {
        self.identity
            .opaque_identifier_key
            .read()
            .expect("session identifier key lock poisoned")
            .is_some()
    }

    /// Create a session-scoped label without retaining `value`.
    /// A dedicated random HMAC key is shared across turns and persisted only in
    /// the trusted SensitiveSnapshot. Different namespaces cannot share labels.
    pub fn opaque_identifier(&self, namespace: &str, value: &str) -> Result<String> {
        let mut slot = self
            .identity
            .opaque_identifier_key
            .write()
            .expect("session identifier key lock poisoned");
        if slot.is_none() {
            *slot = Some(SessionKey::generate()?);
        }
        let key = slot.as_ref().expect("identifier key initialized");
        let id = key
            .opaque_mac(namespace, 0, value.as_bytes())
            .finalize()
            .into_bytes();
        let tag = key
            .opaque_mac(namespace, 1, &id[..16])
            .finalize()
            .into_bytes();
        let mut identifier = [0; 32];
        identifier[..16].copy_from_slice(&id[..16]);
        identifier[16..].copy_from_slice(&tag[..16]);
        Ok(hex::encode(identifier))
    }

    /// Authenticate a private label without knowing or retaining its original name.
    /// Does not create a key. A keyless or unrelated namespace fails closed.
    pub fn owns_opaque_identifier(&self, namespace: &str, identifier: &str) -> bool {
        let mut bytes = [0; 32];
        if identifier.len() != 64 || hex::decode_to_slice(identifier, &mut bytes).is_err() {
            return false;
        }
        let slot = self
            .identity
            .opaque_identifier_key
            .read()
            .expect("session identifier key lock poisoned");
        slot.as_ref().is_some_and(|key| {
            key.opaque_mac(namespace, 1, &bytes[..16])
                .verify_truncated_left(&bytes[16..])
                .is_ok()
        })
    }

    pub fn audit_session_id(&self) -> &str {
        &self.identity.audit_session_id
    }

    /// Every mapping in the session, sorted by token, then family, class and raw value.
    ///
    /// The order is total and independent of hash seeds, so hosts that put this list on a
    /// wire or in JSON emit the same bytes for the same session state.
    pub fn snapshot_entries(&self) -> Vec<SessionSnapshotEntry> {
        snapshot_entries_from_state(&self.state_snapshot())
    }

    // Original byte spans are preserved by recognizer normalizers per
    // research-855 §Rulepack > Normalization (axis-2 invariant).
    pub fn restore_strict(&self, token: &str) -> Result<String> {
        restore_strict_from_state(&self.state_snapshot(), token)
    }

    pub fn restore_strict_text(&self, text: &str) -> std::result::Result<String, RestoreError> {
        restore_classified_strict_text_from_state(self.state_snapshot().as_ref(), text)
            .map(|restored| restored.text)
    }

    pub fn restore_strict_text_with_provenance(
        &self,
        text: &str,
    ) -> std::result::Result<RestoredTextWithProvenance, RestoreError> {
        restore_classified_strict_text_from_state(self.state_snapshot().as_ref(), text)
    }

    pub fn restore_strict_text_with_events(
        &self,
        text: &str,
    ) -> std::result::Result<(String, Vec<RestoreEvent>), RestoreError> {
        let state = self.state_snapshot();
        let events =
            restore_boundary_events(text, &authorized_structural_values_from_state(&state));
        let restored = restore_classified_strict_text_from_state(&state, text)?.text;
        Ok((restored, events))
    }

    /// Restore known manifest tokens and classify remaining shapes using one immutable view.
    ///
    /// Unknown canonical placeholders are reported in the assessment rather than returned as an
    /// error. Use `restore_strict_text` when malformed input and unresolved tokens must
    /// return a typed error. Only broad bare identifiers are audit-only in both APIs.
    pub fn assess_restore_text(&self, text: &str) -> Result<RestoreAssessment> {
        assess_restore_text_from_state(self.state_snapshot().as_ref(), text)
    }

    pub fn restore_boundary_events(&self, text: &str) -> Vec<RestoreEvent> {
        restore_boundary_events(
            text,
            &authorized_structural_values_from_state(&self.state_snapshot()),
        )
    }

    pub fn restore(&self, token: &str) -> Option<String> {
        self.state_snapshot().value_by_token.get(token).cloned()
    }

    /// The spelling `token`'s value was minted with, or `None` for an unknown token.
    pub fn source_spelling(&self, token: &str) -> Option<SourceSpelling> {
        source_spelling_from_state(&self.state_snapshot(), token)
    }

    /// [`Self::restore_strict_text_with_provenance`] for a decoded JSON destination, such as a
    /// string value of a parsed tool-call input.
    ///
    /// A token minted from a [`SourceSpelling::JsonEscaped`] value restores to the value its
    /// escapes spell (`Robert "Bob" Smith`, not `Robert \"Bob\" Smith`). Every other token
    /// restores its manifest bytes. Fails closed exactly as the source-spelling restore does.
    pub fn restore_strict_decoded_text_with_provenance(
        &self,
        text: &str,
    ) -> std::result::Result<RestoredTextWithProvenance, RestoreError> {
        restore_strict_decoded_text_with_provenance_from_state(self.state_snapshot().as_ref(), text)
    }

    pub fn export(&self) -> Result<SensitiveSnapshot> {
        self.export_payload(None)
    }

    /// Export a document-extended snapshot for `gaze-document` bundle manifests.
    ///
    /// Use this instead of [`Session::export`] when writing a document bundle with
    /// `<base>-agent/` files (`clean.md`, `layout.json`, `report.json`, optional
    /// `preview-redacted.png`) plus owner-only `<base>-owner/manifest.bin`. The supplied
    /// [`DocumentExtension`] is serialized inside the signed snapshot payload, so its hashes and
    /// codec audit rows become the integrity root for the agent-facing files. Text-only adopters
    /// should use [`Session::export`]. Current snapshots emit v6, v7 when the manifest holds a
    /// JSON-escaped value, or v8 when the session holds a private-identifier key, so older
    /// readers fail closed before restore while the signature binds the emitted envelope bytes.
    ///
    /// ```rust
    /// use gaze::{
    ///     CodecAuditRow, CodecCapabilitySet, DocumentExtension, ExtractionDensityPolicy, Scope,
    ///     Session, TextOrigin,
    /// };
    ///
    /// let session = Session::new(Scope::Conversation("doc-1".to_string()))?;
    /// let mut codec = CodecAuditRow::new(
    ///     "gaze.codec.pdf",
    ///     "0.7.0",
    ///     "application/pdf",
    ///     TextOrigin::Hybrid,
    /// );
    /// codec.advertised = CodecCapabilitySet::new(true, true, true, false);
    /// codec.delivered = CodecCapabilitySet::new(true, true, false, false);
    /// codec.extraction_density_policy = ExtractionDensityPolicy::Required(1.0);
    /// let extension = DocumentExtension::builder(1)
    ///     .clean_md_sha256([1; 32])
    ///     .layout_json_sha256([2; 32])
    ///     .report_json_sha256([3; 32])
    ///     .page_count(4)
    ///     .audit_session_id(session.audit_session_id())
    ///     .codec_audit(vec![codec])
    ///     .build()?;
    ///
    /// let manifest_bin = session.export_with_extension(extension)?.into_bytes();
    /// # assert_eq!(manifest_bin[0], 6);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// Failure modes match [`Session::export`]: ephemeral sessions return
    /// [`Error::ExportForbidden`], JSON encoding failures return [`Error::SnapshotDecode`], and
    /// empty integrity-binding hashes or audit session ids return
    /// [`Error::EmptyDocumentIntegrity`]. `page_count == 0` is allowed because text-only or
    /// degenerate bundles may have no pages while still binding file hashes. Callers must treat the
    /// returned [`SensitiveSnapshot`] as owner-only because it carries the full token-to-PII restore
    /// map. Bundle layout details live in `docs/explanation/document/document-extension.md`.
    pub fn export_with_extension(&self, extension: DocumentExtension) -> Result<SensitiveSnapshot> {
        if extension.clean_md_sha256 == [0; 32]
            || extension.layout_json_sha256 == [0; 32]
            || extension.report_json_sha256 == [0; 32]
            || extension.audit_session_id.is_empty()
        {
            return Err(Error::EmptyDocumentIntegrity);
        }
        self.export_payload(Some(extension))
    }

    fn snapshot_payload(&self, document: Option<DocumentExtension>) -> SnapshotPayload {
        let state = self.state_snapshot();

        // If the host clock is before the Unix epoch, preserve compatibility by
        // exporting `issued_at = 0` rather than failing snapshot export.
        let issued_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);

        // Both lists come from `HashMap`s; sort them so the payload does not depend on
        // a per-instance hash seed (same rule as `snapshot_entries`).
        let mut entries = state
            .token_by_value
            .iter()
            .map(|(key, token)| SnapshotEntry {
                family: key.family.clone(),
                class: key.class.clone(),
                raw: key.raw.clone(),
                token: token.clone(),
                evidence: state.evidence_by_value.get(key).copied(),
                spelling: source_spelling_from_state(&state, token)
                    .unwrap_or(SourceSpelling::Plain),
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            (&left.token, &left.family, &left.class, &left.raw).cmp(&(
                &right.token,
                &right.family,
                &right.class,
                &right.raw,
            ))
        });
        let mut next_by_class = state
            .next_by_class
            .iter()
            .map(|(class, index)| (class.clone(), *index))
            .collect::<Vec<_>>();
        next_by_class.sort();

        let opaque_identifier_key = self
            .identity
            .opaque_identifier_key
            .read()
            .expect("session identifier key lock poisoned")
            .as_ref()
            .map(|key| SnapshotOpaqueKey(*key.secret.expose_secret()));
        SnapshotPayload {
            opaque_identifier_key,
            scope: snapshot_scope(&self.identity.scope),
            session_hex: self.session_hex(),
            entries,
            next_by_class,
            issued_at,
            document,
        }
    }

    fn export_payload(&self, document: Option<DocumentExtension>) -> Result<SensitiveSnapshot> {
        if matches!(&self.identity.scope, Scope::Ephemeral) {
            return Err(Error::ExportForbidden);
        }
        let payload = self.snapshot_payload(document);
        let payload_bytes = serde_json::to_vec(&payload).map_err(Error::SnapshotDecode)?;
        let version = if payload.opaque_identifier_key.is_some() {
            SNAPSHOT_VERSION_V8
        } else if payload
            .entries
            .iter()
            .all(|entry| entry.spelling.is_plain())
        {
            SNAPSHOT_VERSION_V6
        } else {
            SNAPSHOT_VERSION_V7
        };
        let signing_key = self.identity.signing_key.signing_key();
        let verifying_key = signing_key.verifying_key();
        let verifying_key_bytes = verifying_key.to_bytes();
        let signing_preimage =
            snapshot_signing_preimage(version, &verifying_key_bytes, &payload_bytes);
        let signature = signing_key.sign(&signing_preimage);

        let mut snapshot = Vec::with_capacity(1 + 32 + 64 + payload_bytes.len());
        snapshot.push(version);
        snapshot.extend_from_slice(&verifying_key_bytes);
        snapshot.extend_from_slice(&signature.to_bytes());
        snapshot.extend_from_slice(&payload_bytes);
        Ok(SensitiveSnapshot(snapshot))
    }

    pub fn import(snapshot: SensitiveSnapshot) -> Result<Self> {
        let bytes = snapshot.0;
        if bytes.len() < 97 {
            return Err(Error::InvalidSnapshotSignature);
        }
        let version = bytes[0];
        if version != SNAPSHOT_VERSION_V2
            && version != SNAPSHOT_VERSION_V3
            && version != SNAPSHOT_VERSION_V4
            && version != SNAPSHOT_VERSION_V5
            && version != SNAPSHOT_VERSION_V6
            && version != SNAPSHOT_VERSION_V7
            && version != SNAPSHOT_VERSION_V8
        {
            return Err(Error::InvalidSnapshotVersion(version));
        }

        let verifying_key = VerifyingKey::from_bytes(
            bytes[1..33]
                .try_into()
                .map_err(|_| Error::InvalidSnapshotSignature)?,
        )
        .map_err(|_| Error::InvalidSnapshotSignature)?;
        let signature = Signature::from_bytes(
            bytes[33..97]
                .try_into()
                .map_err(|_| Error::InvalidSnapshotSignature)?,
        );
        let payload_bytes = &bytes[97..];
        let verify_preimage;
        let signed_bytes = if version >= SNAPSHOT_VERSION_V5 {
            let verifying_key_bytes: [u8; 32] = bytes[1..33]
                .try_into()
                .map_err(|_| Error::InvalidSnapshotSignature)?;
            verify_preimage =
                snapshot_signing_preimage(version, &verifying_key_bytes, payload_bytes);
            verify_preimage.as_slice()
        } else {
            payload_bytes
        };
        verifying_key
            .verify(signed_bytes, &signature)
            .map_err(|_| Error::InvalidSnapshotSignature)?;

        let payload = decode_snapshot_payload(payload_bytes)?;
        if (version == SNAPSHOT_VERSION_V8) != payload.opaque_identifier_key.is_some() {
            return Err(Error::InvalidSnapshotPayload);
        }
        let opaque_identifier_key = payload
            .opaque_identifier_key
            .as_ref()
            .map(|key| SessionKey::from_bytes(&key.0));
        validate_entry_prefixes(&payload)?;
        validate_entry_spellings(version, &payload)?;
        let session_hex = session_hex_bytes(&payload.session_hex)?;
        let scope = scope_from_snapshot(payload.scope);
        let issued_at = payload.issued_at;
        if let Scope::Persistent { ttl } = &scope {
            let ttl_secs = ttl.as_secs();
            if issued_at > 0 {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|duration| duration.as_secs())
                    .unwrap_or(0);
                if issued_at > now.saturating_add(60) {
                    return Err(Error::InvalidSnapshotSignature);
                }
                if now.saturating_sub(issued_at) > ttl_secs {
                    return Err(Error::BlobExpired {
                        issued_at,
                        ttl_secs,
                    });
                }
            }
        }

        let mut state = SessionState::empty();
        for entry in payload.entries {
            let key = TokenKey {
                family: entry.family,
                class: entry.class.clone(),
                raw: entry.raw.clone(),
            };
            if let Some(evidence) = entry.evidence {
                state.evidence_by_value.insert(key.clone(), evidence);
            }
            if !entry.spelling.is_plain() {
                state.json_spelled.insert(entry.token.clone());
            }
            state.token_by_value.insert(key, entry.token.clone());
            state.value_by_token.insert(entry.token.clone(), entry.raw);
            if let Some(index) = parse_token_index(&entry.token) {
                let next = state.next_by_class.entry(entry.class).or_insert(0);
                if *next < index {
                    *next = index;
                }
            }
        }
        // Authoritative counter state from the exporter. Overrides any
        // index we reconstructed from parseable token suffixes above so
        // that format-preserving tokens (e.g. `email1.<session>@gaze-fake.invalid`)
        // also round-trip safely.
        for (class, index) in payload.next_by_class {
            let next = state.next_by_class.entry(class).or_insert(0);
            if *next < index {
                *next = index;
            }
        }
        Ok(Self {
            identity: Arc::new(SessionIdentity {
                scope,
                session_hex,
                audit_session_id: new_audit_session_id(),
                signing_key: SessionKey::generate()?,
                opaque_identifier_key: RwLock::new(opaque_identifier_key),
            }),
            state: RwLock::new(Arc::new(state)),
        })
    }
}

impl<'session> SessionTransaction<'session> {
    /// Monotonic change stamp covering mappings, counters, spelling and evidence.
    /// Unlike the commit generation this does not advance on a semantic no-op.
    pub fn semantic_revision(&self) -> u64 {
        self.staged.semantic_revision
    }

    /// Use canonical source ordering for request-complete, staged protection.
    /// Legacy sessions retain their original sweep ordering.
    pub fn enable_deterministic_sweep(&mut self) {
        if !self.staged.deterministic_sweep {
            self.staged.deterministic_sweep = true;
            self.staged.sweep_matcher_cache = None;
        }
    }

    /// Whether cleaning the Text `raw` at the staged state would repeat, byte for
    /// byte, an earlier clean of it that returned `clean` and changed nothing.
    ///
    /// The caller must have obtained `clean` by cleaning `raw` with the same
    /// pipeline, locale chain, dictionaries and safety-net policy against the
    /// exact committed state this transaction started from, and that clean must
    /// have left the session unchanged (a stable final pass).
    ///
    /// Mappings are never removed and evidence only rises, so the staged state
    /// differs from the start only by additions. A Text clean reads them through
    /// the repeat-value sweep, token ownership of literals in the raw or cleaned
    /// text, and token lookup by key. The answer is `true` only when no newly
    /// propagating value matches anywhere in `raw` under the production sweep
    /// semantics and no newly minted token occurs in `raw` or `clean`. A new
    /// token without `<...>` delimiters could straddle a token and raw text in
    /// an intermediate view, so any such token answers `false`.
    ///
    /// Errors exactly where a fresh clean would fail on the session matcher.
    #[doc(hidden)]
    pub fn reuse_unaffected(&mut self, raw: &str, clean: &str) -> Result<bool> {
        if !self.staged.deterministic_sweep {
            return Ok(false);
        }
        // A fresh clean builds the full session matcher first; fail the same way.
        self.sweep_matcher()?;
        let delta = self.reuse_delta()?;
        if delta.undelimited_token {
            return Ok(false);
        }
        if delta
            .tokens
            .iter()
            .any(|token| raw.contains(token.as_str()) || clean.contains(token.as_str()))
        {
            return Ok(false);
        }
        Ok(match &delta.sweep {
            Some(matcher) => matcher
                .find(&crate::normalize::normalize(raw).text)
                .is_empty(),
            None => true,
        })
    }

    fn reuse_delta(&mut self) -> Result<Arc<ReuseDelta>> {
        let revision = self.staged.semantic_revision;
        if let Some((cached, delta)) = &self.reuse_delta {
            if *cached == revision {
                return Ok(Arc::clone(delta));
            }
        }
        let base = &self.base;
        let tokens: Vec<String> = self
            .staged
            .value_by_token
            .keys()
            .filter(|token| !base.value_by_token.contains_key(*token))
            .cloned()
            .collect();
        let undelimited_token = tokens
            .iter()
            .any(|token| !(token.starts_with('<') && token.ends_with('>')));
        let mut sources = self
            .staged
            .evidence_by_value
            .iter()
            .filter(|(key, evidence)| {
                evidence.propagates()
                    && !base
                        .evidence_by_value
                        .get(*key)
                        .is_some_and(|before| before.propagates())
            })
            .map(|(key, _)| SweepSource {
                family: key.family.clone(),
                class: key.class.clone(),
                raw: key.raw.clone(),
            })
            .collect::<Vec<_>>();
        sources.sort_by(|a, b| (&a.family, &a.class, &a.raw).cmp(&(&b.family, &b.class, &b.raw)));
        let delta = Arc::new(ReuseDelta {
            tokens,
            undelimited_token,
            sweep: SweepMatcher::build(sources)?,
        });
        self.reuse_delta = Some((revision, Arc::clone(&delta)));
        Ok(delta)
    }

    /// Conservative manifest allocation charge, excluding shared identity and
    /// pipeline work buffers. Hosts separately reserve staging and matcher space.
    pub fn manifest_allocation_bytes(&self) -> usize {
        self.manifest_charge.map_or_else(
            || manifest_allocation_bytes(&self.staged),
            |(bytes, _)| bytes.saturating_add(manifest_matcher_bytes(&self.staged)),
        )
    }

    /// Bound staged manifest growth before allocating new mapping payloads.
    /// The host must also budget the original state and pipeline work buffers.
    pub fn set_manifest_byte_limit(&mut self, limit: usize) -> Result<()> {
        self.manifest_limit = Some(limit);
        self.recompute_manifest_charge();
        self.ensure_manifest_room(0)
    }

    fn recompute_manifest_charge(&mut self) {
        self.manifest_charge = Some((
            manifest_storage_bytes(&self.staged),
            manifest_capacities(&self.staged),
        ));
    }

    fn charge_manifest_growth(&mut self, payload: usize) {
        if let Some((bytes, capacities)) = self.manifest_charge {
            if capacities == manifest_capacities(&self.staged) {
                self.manifest_charge = Some((bytes.saturating_add(payload), capacities));
            } else {
                self.recompute_manifest_charge();
            }
        }
    }

    fn charge_mapping(
        &mut self,
        family: &str,
        class: &PiiClass,
        raw: &str,
        token: &str,
        added: bool,
    ) {
        if added && self.manifest_charge.is_some() {
            self.charge_manifest_growth(
                raw.len()
                    .saturating_mul(2)
                    .saturating_add(family.len())
                    .saturating_add(class.class_name().len())
                    .saturating_add(token.len().saturating_mul(2))
                    .saturating_add(if self.staged.json_spelled.contains(token) {
                        token.len()
                    } else {
                        0
                    }),
            );
        }
    }

    fn ensure_manifest_room(&mut self, addition: usize) -> Result<()> {
        if let Some(limit) = self.manifest_limit {
            let current = self.manifest_allocation_bytes();
            // A hash-table growth can coexist with its old allocation. Reserve
            // twice the current charge plus all new payload copies and buckets.
            let projected = if addition == 0 {
                current
            } else {
                current.saturating_mul(2).saturating_add(addition)
            };
            if projected > limit {
                self.capacity_exceeded = true;
                return Err(Error::SessionCapacity);
            }
        }
        Ok(())
    }

    fn reserve_mapping(&mut self, family: &str, class: &PiiClass, raw: &str) -> Result<()> {
        if self.manifest_limit.is_none() {
            return Ok(());
        }
        let key = TokenKey {
            family: family.to_owned(),
            class: class.clone(),
            raw: raw.to_owned(),
        };
        if self.staged.token_by_value.contains_key(&key) {
            return Ok(());
        }
        self.ensure_manifest_room(
            raw.len()
                .saturating_mul(6)
                .saturating_add(family.len().saturating_mul(4))
                .saturating_add(class.class_name().len().saturating_mul(8))
                .saturating_add(8192),
        )
    }

    pub(crate) fn fork_for_probe(&self) -> Self {
        Self {
            session: self.session,
            identity: Arc::clone(&self.identity),
            captured_generation: self.captured_generation,
            base: Arc::clone(&self.base),
            reuse_delta: self.reuse_delta.clone(),
            staged: self.staged.clone(),
            manifest_limit: self.manifest_limit,
            manifest_charge: self.manifest_charge,
            capacity_exceeded: self.capacity_exceeded,
        }
    }

    pub(crate) fn restore_token_ranges(&self, text: &str) -> Result<Vec<Range<usize>>> {
        Ok(build_restore_regex(&self.staged)?
            .map(|regex| {
                known_restore_matches(&regex, text)
                    .map(|matched| matched.range())
                    .collect()
            })
            .unwrap_or_default())
    }

    pub fn tokenize(&mut self, class: &PiiClass, raw: &str) -> Result<String> {
        self.tokenize_with_family(DEFAULT_COUNTER_FAMILY, class, raw)
    }

    pub fn tokenize_with_family(
        &mut self,
        family: &str,
        class: &PiiClass,
        raw: &str,
    ) -> Result<String> {
        self.tokenize_spelled(family, class, raw, SourceSpelling::Plain)
    }

    /// [`Self::tokenize_with_family`] for a value captured in `spelling`. The
    /// spelling is recorded only when this call mints the token.
    pub(crate) fn tokenize_spelled(
        &mut self,
        family: &str,
        class: &PiiClass,
        raw: &str,
        spelling: SourceSpelling,
    ) -> Result<String> {
        class.validate_custom_name()?;
        self.reserve_mapping(family, class, raw)?;
        let prefix = hex::encode(self.identity.session_hex);
        let (token, added) =
            intern_mapping_in_state(&mut self.staged, family, class, raw, spelling, |index| {
                format!("<{prefix}:{}_{}>", class.class_name(), index)
            });
        self.charge_mapping(family, class, raw, &token, added);
        Ok(token)
    }

    pub(crate) fn record_evidence(
        &mut self,
        family: Option<&str>,
        class: &PiiClass,
        raw: &str,
        evidence: ManifestEvidence,
    ) {
        let family_name = family.unwrap_or(DEFAULT_COUNTER_FAMILY);
        let payload = if self.manifest_limit.is_some() {
            let key = TokenKey {
                family: family_name.to_owned(),
                class: class.clone(),
                raw: raw.to_owned(),
            };
            if !self.staged.token_by_value.contains_key(&key) {
                return;
            }
            if self.staged.evidence_by_value.contains_key(&key) {
                0
            } else {
                let payload = raw
                    .len()
                    .saturating_add(family_name.len())
                    .saturating_add(class.class_name().len());
                if self
                    .ensure_manifest_room(payload.saturating_mul(2).saturating_add(8192))
                    .is_err()
                {
                    return;
                }
                payload
            }
        } else {
            0
        };
        record_evidence_in_state(&mut self.staged, family, class, raw, evidence);
        self.charge_manifest_growth(payload);
    }

    pub(crate) fn sweep_matcher_view(&self) -> Result<Option<Arc<SweepMatcher>>> {
        match &self.staged.sweep_matcher_cache {
            Some(matcher) => Ok(Some(Arc::clone(matcher))),
            None => build_sweep_matcher(&self.staged),
        }
    }

    pub(crate) fn sweep_matcher(&mut self) -> Result<Option<Arc<SweepMatcher>>> {
        if let Some(matcher) = &self.staged.sweep_matcher_cache {
            return Ok(Some(Arc::clone(matcher)));
        }
        let matcher = build_sweep_matcher(&self.staged)?;
        self.staged.sweep_matcher_cache = matcher.clone();
        Ok(matcher)
    }

    pub fn format_preserving_fake(&mut self, class: &PiiClass, raw: &str) -> Result<String> {
        self.format_preserving_fake_spelled(class, raw, SourceSpelling::Plain)
    }

    pub(crate) fn format_preserving_fake_spelled(
        &mut self,
        class: &PiiClass,
        raw: &str,
        spelling: SourceSpelling,
    ) -> Result<String> {
        class.validate_custom_name()?;
        self.reserve_mapping(DEFAULT_COUNTER_FAMILY, class, raw)?;
        let prefix = hex::encode(self.identity.session_hex);
        let (token, added) = intern_mapping_in_state(
            &mut self.staged,
            DEFAULT_COUNTER_FAMILY,
            class,
            raw,
            spelling,
            |index| match class {
                PiiClass::Email => format!("email{index}.{prefix}@gaze-fake.invalid"),
                PiiClass::Name | PiiClass::Location | PiiClass::Organization => {
                    format!(
                        "{prefix}:{}_{}",
                        class.class_name().to_ascii_lowercase(),
                        index
                    )
                }
                other => format!(
                    "{prefix}:custom:{}_{index}",
                    other.legacy_custom_name().unwrap_or_default()
                ),
            },
        );
        self.charge_mapping(DEFAULT_COUNTER_FAMILY, class, raw, &token, added);
        Ok(token)
    }

    pub fn tokens(&self) -> Vec<String> {
        self.staged.value_by_token.keys().cloned().collect()
    }

    /// Compatibility probe: prefix storage is disabled, so this always returns zero.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn prefix_cache_entry_count(&self) -> usize {
        0
    }

    pub fn contains_token(&self, token: &str) -> bool {
        self.staged.value_by_token.contains_key(token)
    }

    pub fn session_hex(&self) -> String {
        hex::encode(self.identity.session_hex)
    }

    pub fn audit_session_id(&self) -> &str {
        &self.identity.audit_session_id
    }

    /// Validates every Gaze token-shaped substring against staged manifest state.
    ///
    /// This performs shape and membership validation only. It does not build a
    /// restored string or otherwise materialize mapped owner PII.
    pub fn validate_token_shapes(&self, text: &str) -> std::result::Result<(), RestoreError> {
        validate_token_shapes_from_state(&self.staged, text)
    }

    /// Staged mappings in the same total order as [`Session::snapshot_entries`].
    pub fn snapshot_entries(&self) -> Vec<SessionSnapshotEntry> {
        snapshot_entries_from_state(&self.staged)
    }

    /// Semantic export payload for fixture equality, excluding issue time.
    /// Contains owner values. Available only to test-support consumers.
    /// The opaque-identifier secret is reduced to a presence flag so this hatch
    /// never exports key material.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn manifest_payload_for_tests(&self) -> Result<serde_json::Value> {
        let frozen = Session {
            identity: Arc::clone(&self.identity),
            state: RwLock::new(Arc::new(self.staged.clone())),
        };
        let mut payload = frozen.snapshot_payload(None);
        payload.issued_at = 0;
        let has_key = payload.opaque_identifier_key.take().is_some();
        let mut value = serde_json::to_value(payload).map_err(Error::SnapshotDecode)?;
        value["has_opaque_identifier_key"] = serde_json::Value::Bool(has_key);
        Ok(value)
    }

    pub fn restore_strict(&self, token: &str) -> Result<String> {
        restore_strict_from_state(&self.staged, token)
    }

    pub fn restore_strict_text(&self, text: &str) -> std::result::Result<String, RestoreError> {
        restore_strict_text_with_provenance_from_state(&self.staged, text)
            .map(|restored| restored.text)
    }

    /// Restore tokens once, checking exact expansion before allocating output.
    ///
    /// Uses the shared manifest locator without detectors, mapping creation, or
    /// commit. The budget counts output UTF-8 bytes; hosts also bound input and
    /// aggregate escaped serialization. Errors never carry request text.
    pub fn restore_strict_text_bounded(
        &self,
        text: &str,
        max_bytes: usize,
    ) -> std::result::Result<String, BoundedRestoreError> {
        self.restore_bounded(text, max_bytes, false)
            .map(|(text, _)| text)
    }

    /// Bounded owner-side restoration with the same classification as
    /// [`Session::assess_restore_text`], without constructing the output twice.
    pub fn assess_restore_text_bounded(
        &self,
        text: &str,
        max_bytes: usize,
    ) -> std::result::Result<RestoreAssessment, BoundedRestoreError> {
        let (text, authorized_output_ranges) = self.restore_bounded(text, max_bytes, true)?;
        Ok(classify_restore_output(
            &self.staged,
            RestoredTextWithProvenance {
                text,
                authorized_output_ranges,
            },
        ))
    }

    fn restore_bounded(
        &self,
        text: &str,
        max_bytes: usize,
        provenance: bool,
    ) -> std::result::Result<(String, Vec<Range<usize>>), BoundedRestoreError> {
        // Preserve the bounded API's distinct malformed-syntax error before
        // membership and ambiguity validation through the shared locator.
        strict_restore_tokens(text).map_err(|_| BoundedRestoreError::MalformedToken)?;
        let tokens = validated_restore_tokens(&self.staged, text).map_err(|error| match error {
            Error::UnknownToken { .. } => BoundedRestoreError::UnknownToken,
            Error::AmbiguousTokenRun => BoundedRestoreError::AmbiguousTokenRun,
            Error::RestoreMatcherBuild => BoundedRestoreError::RestoreMatcherBuild,
            _ => BoundedRestoreError::MalformedToken,
        })?;
        let mut sum_raw = 0usize;
        let mut sum_spans = 0usize;
        for token in &tokens {
            let raw = self
                .staged
                .value_by_token
                .get(&token.parsed.raw)
                .ok_or(BoundedRestoreError::UnknownToken)?;
            sum_raw = sum_raw
                .checked_add(raw.len())
                .ok_or(BoundedRestoreError::CapExceeded)?;
            sum_spans = sum_spans
                .checked_add(token.end - token.start)
                .ok_or(BoundedRestoreError::CapExceeded)?;
        }
        let size = text
            .len()
            .checked_sub(sum_spans)
            .and_then(|unchanged| sum_raw.checked_add(unchanged))
            .filter(|size| *size <= max_bytes)
            .ok_or(BoundedRestoreError::CapExceeded)?;
        let mut output = String::new();
        output
            .try_reserve_exact(size)
            .map_err(|_| BoundedRestoreError::CapExceeded)?;
        let mut authorized = Vec::<Range<usize>>::new();
        if provenance {
            authorized
                .try_reserve_exact(tokens.len())
                .map_err(|_| BoundedRestoreError::CapExceeded)?;
        }
        let mut cursor = 0;
        for token in tokens {
            let raw = self
                .staged
                .value_by_token
                .get(&token.parsed.raw)
                .ok_or(BoundedRestoreError::UnknownToken)?;
            output.push_str(&text[cursor..token.start]);
            let start = output.len();
            output.push_str(raw);
            if provenance && start < output.len() {
                if let Some(previous) = authorized
                    .last_mut()
                    .filter(|previous| previous.end >= start)
                {
                    previous.end = output.len();
                } else {
                    authorized.push(start..output.len());
                }
            }
            cursor = token.end;
        }
        output.push_str(&text[cursor..]);
        Ok((output, authorized))
    }

    pub fn restore_strict_text_with_provenance(
        &self,
        text: &str,
    ) -> std::result::Result<RestoredTextWithProvenance, RestoreError> {
        restore_strict_text_with_provenance_from_state(&self.staged, text)
    }

    pub fn restore_boundary_events(&self, text: &str) -> Vec<RestoreEvent> {
        restore_boundary_events(text, &authorized_structural_values_from_state(&self.staged))
    }

    pub fn restore(&self, token: &str) -> Option<String> {
        self.staged.value_by_token.get(token).cloned()
    }

    /// See [`Session::source_spelling`].
    pub fn source_spelling(&self, token: &str) -> Option<SourceSpelling> {
        source_spelling_from_state(&self.staged, token)
    }

    /// Atomically publish the entire staged state if the captured generation is current.
    pub fn commit(self) -> std::result::Result<CommittedSessionSnapshot, SessionTransactionError> {
        Ok(self.prepare_commit()?.commit())
    }

    /// Validate and reserve publication before a caller's fallible durable work.
    ///
    /// Capacity and generation failures occur here, before anything is published.
    /// The returned guard excludes concurrent mutation until committed or dropped.
    pub fn prepare_commit(
        mut self,
    ) -> std::result::Result<PreparedSessionCommit<'session>, SessionTransactionError> {
        if self.manifest_limit.is_some() {
            self.recompute_manifest_charge();
        }
        if self.capacity_exceeded
            || self
                .manifest_limit
                .is_some_and(|limit| self.manifest_allocation_bytes() > limit)
        {
            return Err(SessionTransactionError::CapacityExceeded);
        }
        let boundary = self
            .session
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if boundary.generation != self.captured_generation {
            return Err(SessionTransactionError::GenerationConflict);
        }

        self.staged.generation = self
            .captured_generation
            .checked_add(1)
            .expect("session generation exhausted");
        let committed = Arc::new(self.staged);
        Ok(PreparedSessionCommit {
            boundary,
            snapshot: CommittedSessionSnapshot {
                identity: self.identity,
                state: committed,
            },
        })
    }
}

impl CommittedSessionSnapshot {
    pub(crate) fn session_for_probe(&self) -> Session {
        Session {
            identity: Arc::clone(&self.identity),
            state: RwLock::new(Arc::clone(&self.state)),
        }
    }

    pub fn tokens(&self) -> Vec<String> {
        self.state.value_by_token.keys().cloned().collect()
    }

    /// Compatibility probe: prefix storage is disabled, so this always returns zero.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn prefix_cache_entry_count(&self) -> usize {
        0
    }

    pub fn contains_token(&self, token: &str) -> bool {
        self.state.value_by_token.contains_key(token)
    }

    pub fn session_hex(&self) -> String {
        hex::encode(self.identity.session_hex)
    }

    pub fn audit_session_id(&self) -> &str {
        &self.identity.audit_session_id
    }

    pub fn restore_strict(&self, token: &str) -> Result<String> {
        restore_strict_from_state(&self.state, token)
    }

    pub fn restore_strict_text(&self, text: &str) -> std::result::Result<String, RestoreError> {
        restore_strict_text_with_provenance_from_state(&self.state, text)
            .map(|restored| restored.text)
    }

    pub fn restore_strict_text_with_provenance(
        &self,
        text: &str,
    ) -> std::result::Result<RestoredTextWithProvenance, RestoreError> {
        restore_strict_text_with_provenance_from_state(&self.state, text)
    }

    pub fn restore_boundary_events(&self, text: &str) -> Vec<RestoreEvent> {
        restore_boundary_events(text, &authorized_structural_values_from_state(&self.state))
    }

    pub fn restore(&self, token: &str) -> Option<String> {
        self.state.value_by_token.get(token).cloned()
    }

    /// See [`Session::source_spelling`].
    pub fn source_spelling(&self, token: &str) -> Option<SourceSpelling> {
        source_spelling_from_state(&self.state, token)
    }

    /// See [`Session::restore_strict_decoded_text_with_provenance`].
    pub fn restore_strict_decoded_text_with_provenance(
        &self,
        text: &str,
    ) -> std::result::Result<RestoredTextWithProvenance, RestoreError> {
        restore_strict_decoded_text_with_provenance_from_state(&self.state, text)
    }
}

fn intern_mapping_in_state<F>(
    state: &mut SessionState,
    family: &str,
    class: &PiiClass,
    raw: &str,
    spelling: SourceSpelling,
    build: F,
) -> (String, bool)
where
    F: FnOnce(usize) -> String,
{
    let key = TokenKey {
        family: family.to_string(),
        class: class.clone(),
        raw: raw.to_string(),
    };
    if let Some(existing) = state.token_by_value.get(&key) {
        return (existing.clone(), false);
    }

    // Overflow is checked before the first write because `Session` may
    // update its state in place.
    let next = state
        .next_by_class
        .get(class)
        .copied()
        .unwrap_or(0)
        .checked_add(1)
        .expect("session token counter exhausted");
    let token = build(next);
    state.semantic_revision = state
        .semantic_revision
        .checked_add(1)
        .expect("semantic revision exhausted");
    state.next_by_class.insert(class.clone(), next);
    state.token_by_value.insert(key, token.clone());
    state.value_by_token.insert(token.clone(), raw.to_string());
    if spelling == SourceSpelling::JsonEscaped && is_json_escaped_spelling(raw) {
        state.json_spelled.insert(token.clone());
    }
    state.restore_matcher_cache = Arc::default();
    (token, true)
}

fn source_spelling_from_state(state: &SessionState, token: &str) -> Option<SourceSpelling> {
    if !state.value_by_token.contains_key(token) {
        return None;
    }
    Some(if state.json_spelled.contains(token) {
        SourceSpelling::JsonEscaped
    } else {
        SourceSpelling::Plain
    })
}

fn build_restore_regex(state: &SessionState) -> Result<Option<Arc<Regex>>> {
    let mut tokens = state.value_by_token.keys().cloned().collect::<Vec<_>>();
    if tokens.is_empty() {
        return Ok(None);
    }
    tokens.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let pattern = tokens
        .iter()
        .map(|token| {
            let escaped = regex::escape(token);
            if token.starts_with('<') && token.ends_with('>') {
                escaped
            } else if token
                .split_once(':')
                .is_some_and(|(prefix, _)| is_session_hex(prefix))
            {
                // Exact manifest-owned hex prefixes survive leading word adjacency.
                // Keep the end boundary: ordinal 1 must never consume part of 10.
                format!(r"(?:{escaped})\b")
            } else {
                format!(r"\b(?:{escaped})\b")
            }
        })
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&pattern)
        .map(Arc::new)
        .map(Some)
        .map_err(Error::InvalidRegex)
}

fn known_restore_matches<'a>(
    regex: &'a Regex,
    text: &'a str,
) -> impl Iterator<Item = regex::Match<'a>> + 'a {
    regex.find_iter(text).filter(|matched| {
        // Hyphens extend family labels even though regex word boundaries allow them.
        // Never restore a known short key inside an unknown longer family token.
        !(matched
            .as_str()
            .split_once(':')
            .is_some_and(|(_, body)| body.starts_with("custom:family:"))
            && text.as_bytes().get(matched.end()) == Some(&b'-'))
    })
}

#[cfg(test)]
thread_local! {
    static RESTORE_ALLOCATION_RECOMPUTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RESTORE_MATCHER_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn build_restore_matcher(state: &SessionState) -> Result<Option<RestoreMatcher>> {
    if state.value_by_token.is_empty() {
        return Ok(None);
    }
    #[cfg(test)]
    RESTORE_MATCHER_BUILDS.with(|builds| builds.set(builds.get() + 1));
    let mut tokens = state.value_by_token.keys().collect::<Vec<_>>();
    tokens.sort_unstable();
    let mut matcher = RestoreMatcher {
        matcher: aho_corasick::AhoCorasick::new(tokens).map_err(|_| Error::RestoreMatcherBuild)?,
        allocation_bytes: 0,
    };
    matcher.allocation_bytes = matcher.compute_allocation_bytes();
    Ok(Some(matcher))
}

/// Locate complete manifest-owned runs. A join may replace a word boundary only when
/// another exact manifest token covers the next bytes. Count all possible splits before
/// substituting anything; overlapping valid spellings must never choose an original value.
fn locate_restore_tokens(state: &SessionState, text: &str) -> Result<Vec<StrictRestoreToken>> {
    let matcher = state
        .restore_matcher_cache
        .matcher
        .get_or_init(|| build_restore_matcher(state).map_err(|_| ()))
        .as_ref()
        .map_err(|_| Error::RestoreMatcherBuild)?;
    let Some(matcher) = matcher else {
        return Ok(Vec::new());
    };
    let mut spans = matcher
        .matcher
        .find_overlapping_iter(text)
        .map(|matched| matched.start()..matched.end())
        .collect::<Vec<_>>();
    spans.sort_unstable_by_key(|span| (span.start, span.end));

    static WORD_BOUNDARY: OnceLock<Regex> = OnceLock::new();
    let boundary = WORD_BOUNDARY.get_or_init(|| Regex::new(r"\b").expect("word boundary"));
    let is_boundary = |offset| {
        boundary
            .find_at(text, offset)
            .is_some_and(|matched| matched.start() == offset)
    };
    let wrapped = |span: &Range<usize>| {
        text[span.clone()].starts_with('<') && text[span.clone()].ends_with('>')
    };
    // At each byte offset retain the number of complete parses, capped at two,
    // and the first edge of its unique parse. Walking backwards avoids recursion.
    let mut paths = HashMap::<usize, (u8, usize)>::new();
    for (index, span) in spans.iter().enumerate().rev() {
        let continuation = paths.get(&span.end).map_or(0, |(count, _)| *count);
        let family_extension = text[span.clone()]
            .split_once(':')
            .is_some_and(|(_, body)| body.starts_with("custom:family:"))
            && text.as_bytes().get(span.end) == Some(&b'-');
        let count = if continuation > 0 {
            continuation
        } else {
            u8::from(wrapped(span) || (is_boundary(span.end) && !family_extension))
        };
        if count > 0 {
            let entry = paths.entry(span.start).or_insert((0, index));
            entry.0 = entry.0.saturating_add(count).min(2);
        }
    }

    let mut tokens = Vec::new();
    let mut cursor = 0;
    for span in &spans {
        if span.start < cursor {
            continue;
        }
        let prefixed = text[span.clone()]
            .split_once(':')
            .is_some_and(|(prefix, _)| is_session_hex(prefix));
        if !wrapped(span) && !prefixed && !is_boundary(span.start) {
            continue;
        }
        let mut start = span.start;
        while let Some(&(count, index)) = paths.get(&start) {
            if count > 1 {
                return Err(Error::AmbiguousTokenRun);
            }
            let matched = &spans[index];
            tokens.push(StrictRestoreToken {
                start,
                end: matched.end,
                parsed: parsed_restore_token(&text[matched.clone()]),
            });
            start = matched.end;
            cursor = start;
        }
    }
    Ok(tokens)
}

/// Returns whether the stored evidence changed. Only a value the session
/// already maps can carry evidence.
fn record_evidence_in_state(
    state: &mut SessionState,
    family: Option<&str>,
    class: &PiiClass,
    raw: &str,
    evidence: ManifestEvidence,
) -> bool {
    let key = TokenKey {
        family: family.unwrap_or(DEFAULT_COUNTER_FAMILY).to_string(),
        class: class.clone(),
        raw: raw.to_string(),
    };
    if !state.token_by_value.contains_key(&key) {
        return false;
    }
    let previous = state.evidence_by_value.get(&key).copied();
    let next = previous.map_or(evidence, |previous| previous.max(evidence));
    if previous == Some(next) {
        return false;
    }
    if previous.is_some_and(ManifestEvidence::propagates) != next.propagates() {
        state.sweep_matcher_cache = None;
    }
    state.semantic_revision = state
        .semantic_revision
        .checked_add(1)
        .expect("semantic revision exhausted");
    state.evidence_by_value.insert(key, next);
    true
}

fn build_sweep_matcher(state: &SessionState) -> Result<Option<Arc<SweepMatcher>>> {
    let mut sources = state
        .evidence_by_value
        .iter()
        .filter(|(_, evidence)| evidence.propagates())
        .map(|(key, _)| SweepSource {
            family: key.family.clone(),
            class: key.class.clone(),
            raw: key.raw.clone(),
        })
        .collect::<Vec<_>>();
    if state.deterministic_sweep {
        sources.sort_by(|a, b| (&a.family, &a.class, &a.raw).cmp(&(&b.family, &b.class, &b.raw)));
    }
    Ok(SweepMatcher::build(sources)?.map(Arc::new))
}

fn manifest_capacities(state: &SessionState) -> [usize; 5] {
    [
        state.token_by_value.capacity(),
        state.value_by_token.capacity(),
        state.evidence_by_value.capacity(),
        state.next_by_class.capacity(),
        state.json_spelled.capacity(),
    ]
}

fn manifest_allocation_bytes(state: &SessionState) -> usize {
    manifest_storage_bytes(state).saturating_add(manifest_matcher_bytes(state))
}

fn manifest_storage_bytes(state: &SessionState) -> usize {
    #[cfg(test)]
    MANIFEST_FULL_RECOMPUTES.with(|count| count.set(count.get() + 1));
    // Charge hash buckets above their payload size, plus allocator alignment.
    let tables = state
        .token_by_value
        .capacity()
        .saturating_mul(256)
        .saturating_add(state.value_by_token.capacity().saturating_mul(128))
        .saturating_add(state.evidence_by_value.capacity().saturating_mul(256))
        .saturating_add(state.next_by_class.capacity().saturating_mul(128))
        .saturating_add(state.json_spelled.capacity().saturating_mul(64));
    let keys = state
        .token_by_value
        .iter()
        .map(|(key, token)| {
            key.raw
                .capacity()
                .saturating_add(key.family.capacity())
                .saturating_add(key.class.class_name().len())
                .saturating_add(token.capacity())
        })
        .chain(state.evidence_by_value.keys().map(|key| {
            key.raw
                .capacity()
                .saturating_add(key.family.capacity())
                .saturating_add(key.class.class_name().len())
        }))
        .chain(
            state
                .value_by_token
                .iter()
                .map(|(token, raw)| token.capacity().saturating_add(raw.capacity())),
        )
        .chain(state.json_spelled.iter().map(String::capacity))
        .fold(0usize, usize::saturating_add);
    std::mem::size_of::<SessionState>()
        .saturating_add(tables)
        .saturating_add(keys)
}

fn manifest_matcher_bytes(state: &SessionState) -> usize {
    let restore = state
        .restore_matcher_cache
        .matcher
        .get()
        .and_then(|matcher| matcher.as_ref().ok())
        .and_then(Option::as_ref)
        .map_or(0, RestoreMatcher::allocation_bytes);
    let sweep = state
        .sweep_matcher_cache
        .as_ref()
        .map_or(0, |matcher| matcher.allocation_bytes());
    restore.saturating_add(sweep)
}

fn snapshot_entries_from_state(state: &SessionState) -> Vec<SessionSnapshotEntry> {
    let mut entries = state
        .token_by_value
        .iter()
        .map(|(key, token)| SessionSnapshotEntry {
            family: key.family.clone(),
            class: key.class.clone(),
            raw: key.raw.clone(),
            token: token.clone(),
        })
        .collect::<Vec<_>>();
    // `token_by_value` is a `HashMap`; never let its per-instance seed choose the order.
    entries.sort_by(|left, right| {
        (&left.token, &left.family, &left.class, &left.raw).cmp(&(
            &right.token,
            &right.family,
            &right.class,
            &right.raw,
        ))
    });
    entries
}

fn restore_strict_from_state(state: &SessionState, token: &str) -> Result<String> {
    state
        .value_by_token
        .get(token)
        .cloned()
        .ok_or_else(|| unknown_token_error(token))
}

fn restore_strict_text_with_provenance_from_state(
    state: &SessionState,
    text: &str,
) -> std::result::Result<RestoredTextWithProvenance, RestoreError> {
    let tokens = validated_restore_tokens(state, text)?;
    restore_tokens_with_provenance(state, text, tokens, false)
}

fn restore_strict_decoded_text_with_provenance_from_state(
    state: &SessionState,
    text: &str,
) -> std::result::Result<RestoredTextWithProvenance, RestoreError> {
    let tokens = validated_restore_tokens(state, text)?;
    restore_tokens_with_provenance(state, text, tokens, true)
}

/// With `decoded`, a JSON-spelled value is written as the value its escapes spell.
fn restore_tokens_with_provenance(
    state: &SessionState,
    text: &str,
    tokens: Vec<StrictRestoreToken>,
    decoded: bool,
) -> std::result::Result<RestoredTextWithProvenance, RestoreError> {
    let mut restored = String::with_capacity(text.len());
    let mut authorized_output_ranges = Vec::<Range<usize>>::with_capacity(tokens.len());
    let mut cursor = 0usize;
    for token in tokens {
        restored.push_str(&text[cursor..token.start]);
        let raw = state
            .value_by_token
            .get(token.parsed.raw.as_str())
            .expect("validated immutable manifest token must remain present");
        let start = restored.len();
        if decoded && state.json_spelled.contains(token.parsed.raw.as_str()) {
            // Minting and import both admit only values that decode. Anything else is a
            // corrupted manifest, and a strict restore refuses it rather than guess.
            let value = decode_json_string_content(raw).ok_or(Error::InvalidSnapshotPayload)?;
            restored.push_str(&value);
        } else {
            restored.push_str(raw);
        }
        let end = restored.len();
        if start < end {
            if let Some(previous) = authorized_output_ranges.last_mut() {
                if start <= previous.end {
                    previous.end = previous.end.max(end);
                } else {
                    authorized_output_ranges.push(start..end);
                }
            } else {
                authorized_output_ranges.push(start..end);
            }
        }
        cursor = token.end;
    }
    restored.push_str(&text[cursor..]);
    Ok(RestoredTextWithProvenance {
        text: restored,
        authorized_output_ranges,
    })
}

fn assess_restore_text_from_state(state: &SessionState, text: &str) -> Result<RestoreAssessment> {
    // Substitution and classification share one immutable manifest generation.
    let tokens = locate_restore_tokens(state, text)?;
    let restored = restore_tokens_with_provenance(state, text, tokens, false)?;
    Ok(classify_restore_output(state, restored))
}

fn classify_restore_output(
    state: &SessionState,
    restored: RestoredTextWithProvenance,
) -> RestoreAssessment {
    let mut unknown_tokens = Vec::new();
    let mut manifest_bypass_count = 0;
    let mut trap_shape_count = 0;
    let mut cursor = 0;
    let mut matches = crate::token_shape::pattern()
        .find_iter(&restored.text)
        .map(|matched| {
            trap_shape_count += u64::from(crate::token_shape::is_trap(matched.as_str()));
            matched.range()
        })
        .chain(incomplete_prefixed_wrappers(&restored.text))
        .collect::<Vec<_>>();
    // A wrapper and its inner lexical match represent one unresolved placeholder.
    matches.sort_unstable_by_key(|range| (range.start, std::cmp::Reverse(range.end)));
    let mut previous_end = 0;
    for matched in matches {
        if matched.start < previous_end {
            continue;
        }
        previous_end = matched.end;
        let matched_text = &restored.text[matched.clone()];
        while restored
            .authorized_output_ranges
            .get(cursor)
            .is_some_and(|range| range.end <= matched.start)
        {
            cursor += 1;
        }
        if restored
            .authorized_output_ranges
            .get(cursor)
            .is_some_and(|range| range.start <= matched.start && matched.end <= range.end)
        {
            continue;
        }
        if crate::token_shape::is_bare_identifier(matched_text) {
            manifest_bypass_count += 1;
        } else if !state.value_by_token.contains_key(matched_text) {
            unknown_tokens.push(matched_text.to_owned());
        }
    }
    RestoreAssessment {
        restored,
        unknown_tokens,
        manifest_bypass_count,
        trap_shape_count,
    }
}

fn incomplete_prefixed_wrappers(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    text.match_indices('<').filter_map(|(start, _)| {
        let candidate = &text[start..];
        if !crate::token_shape::starts_with_session_prefix(candidate) {
            return None;
        }
        let end = candidate[1..]
            .find(|ch: char| ch == '<' || ch == '>' || ch.is_whitespace())
            .map_or(candidate.len(), |offset| offset + 1);
        (candidate.as_bytes().get(end) != Some(&b'>')).then_some(start..start + end)
    })
}

fn restore_classified_strict_text_from_state(
    state: &SessionState,
    text: &str,
) -> Result<RestoredTextWithProvenance> {
    // Keep malformed input rejection before any owner-side substitution.
    strict_restore_tokens(text)?;
    let assessment = assess_restore_text_from_state(state, text)?;
    if let Some(unknown) = assessment.unknown_tokens.first() {
        return Err(unknown_token_error(unknown));
    }
    Ok(assessment.restored)
}

fn validate_token_shapes_from_state(
    state: &SessionState,
    text: &str,
) -> std::result::Result<(), RestoreError> {
    validated_restore_tokens(state, text).map(|_| ())
}

fn validated_restore_tokens(
    state: &SessionState,
    text: &str,
) -> std::result::Result<Vec<StrictRestoreToken>, RestoreError> {
    strict_restore_tokens(text)?;
    let tokens = locate_restore_tokens(state, text)?;
    let mut cursor = 0;
    for (start, end) in tokens
        .iter()
        .map(|token| (token.start, token.end))
        .chain(std::iter::once((text.len(), text.len())))
    {
        if let Some(token) = strict_restore_tokens(&text[cursor..start])?.first() {
            return Err(unknown_token_error(token.parsed.raw.as_str()));
        }
        cursor = end;
    }
    Ok(tokens)
}

fn default_counter_family() -> String {
    DEFAULT_COUNTER_FAMILY.to_string()
}

fn new_audit_session_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(0xffff_ffff_ffff) as u64)
        .unwrap_or(0);
    let mut bytes = [0_u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes[6..]);
    bytes[0] = (millis >> 40) as u8;
    bytes[1] = (millis >> 32) as u8;
    bytes[2] = (millis >> 24) as u8;
    bytes[3] = (millis >> 16) as u8;
    bytes[4] = (millis >> 8) as u8;
    bytes[5] = millis as u8;
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

struct SessionKey {
    secret: SecretBox<[u8; 32]>,
    protection: MemoryProtection,
}

impl SessionKey {
    fn opaque_mac(&self, namespace: &str, purpose: u8, value: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.secret.expose_secret())
            .expect("HMAC accepts a 32-byte key");
        mac.update(b"gaze/opaque-identifier/v1\0");
        mac.update(&(namespace.len() as u64).to_be_bytes());
        mac.update(namespace.as_bytes());
        mac.update(&[purpose]);
        mac.update(value);
        mac
    }
    fn from_bytes(bytes: &[u8; 32]) -> Self {
        let secret =
            SecretBox::init_with_mut(|target: &mut [u8; 32]| target.copy_from_slice(bytes));
        let protection = MemoryProtection::best_effort(secret.expose_secret().as_ptr(), 32);
        Self { secret, protection }
    }
    fn generate() -> Result<Self> {
        let secret = SecretBox::init_with_mut(|bytes: &mut [u8; 32]| {
            rand::thread_rng().fill_bytes(bytes);
        });
        let protection = MemoryProtection::best_effort(secret.expose_secret().as_ptr(), 32);
        Ok(Self { secret, protection })
    }

    fn signing_key(&self) -> SigningKey {
        SigningKey::from_bytes(self.secret.expose_secret())
    }
}

impl Drop for SessionKey {
    fn drop(&mut self) {
        self.protection.unlock();
    }
}

struct MemoryProtection {
    addr: usize,
    len: usize,
    locked: bool,
}

impl MemoryProtection {
    fn best_effort(ptr: *const u8, len: usize) -> Self {
        let locked = lock_memory(ptr, len);
        advise_dontdump(ptr, len);
        Self {
            addr: ptr as usize,
            len,
            locked,
        }
    }

    fn unlock(&mut self) {
        if self.locked {
            unlock_memory(self.addr as *const u8, self.len);
            self.locked = false;
        }
    }
}

fn lock_memory(ptr: *const u8, len: usize) -> bool {
    #[cfg(unix)]
    unsafe {
        if libc::mlock(ptr.cast(), len) == 0 {
            return true;
        }
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "session key mlock failed; continuing with unlocked key material"
        );
    }

    false
}

fn unlock_memory(ptr: *const u8, len: usize) {
    #[cfg(unix)]
    unsafe {
        let _ = libc::munlock(ptr.cast(), len);
    }
}

fn advise_dontdump(_ptr: *const u8, _len: usize) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        let ptr = _ptr;
        let len = _len;
        let page_size = libc::sysconf(libc::_SC_PAGESIZE);
        if page_size <= 0 {
            return;
        }
        let page_size = page_size as usize;
        let start = (ptr as usize) & !(page_size - 1);
        let end = (ptr as usize + len).div_ceil(page_size) * page_size;
        let aligned_len = end.saturating_sub(start);
        if aligned_len == 0 {
            return;
        }
        let _ = libc::madvise(start as *mut libc::c_void, aligned_len, libc::MADV_DONTDUMP);
    }
}

fn snapshot_scope(scope: &Scope) -> SnapshotScope {
    match scope {
        Scope::Ephemeral => SnapshotScope::Ephemeral,
        Scope::Conversation(id) => SnapshotScope::Conversation(id.clone()),
        Scope::Persistent { ttl } => SnapshotScope::Persistent {
            ttl_secs: ttl.as_secs(),
        },
    }
}

fn scope_from_snapshot(scope: SnapshotScope) -> Scope {
    match scope {
        SnapshotScope::Ephemeral => Scope::Ephemeral,
        SnapshotScope::Conversation(id) => Scope::Conversation(id),
        SnapshotScope::Persistent { ttl_secs } => Scope::Persistent {
            ttl: Duration::from_secs(ttl_secs),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StructuralFinding {
    class: PiiClass,
    raw: String,
    canonical: String,
    location: Range<usize>,
}

fn authorized_structural_values_from_state(state: &SessionState) -> BTreeSet<(PiiClass, String)> {
    let mut authorized = BTreeSet::new();
    for entry in snapshot_entries_from_state(state) {
        // A cued checksum failure is only recognizable in its sentence. The manifest stores
        // the value alone, so authorize its canonical form directly from the typed entry.
        let canonical = match entry.class.legacy_custom_name().as_deref() {
            Some("iban") => Some(gaze_types::iban_canonicalize(
                &crate::normalize::normalize(&entry.raw).text,
            )),
            Some("credit_card") => {
                Some(ascii_digits(&crate::normalize::normalize(&entry.raw).text))
            }
            _ => None,
        };
        if let Some(canonical) = canonical {
            authorized.insert((entry.class.clone(), canonical));
        }
        for finding in structural_findings(&entry.raw) {
            authorized.insert((finding.class, finding.canonical));
        }
    }
    authorized
}

fn restore_boundary_events(
    text: &str,
    authorized: &BTreeSet<(PiiClass, String)>,
) -> Vec<RestoreEvent> {
    structural_findings(text)
        .into_iter()
        .map(|finding| RestoreEvent {
            kind: if authorized.contains(&(finding.class.clone(), finding.canonical)) {
                RestoreEventKind::ManifestBypass
            } else {
                RestoreEventKind::FreshPiiDetected
            },
            class: finding.class,
            raw_sha256: raw_sha256(&finding.raw),
            location: finding.location,
        })
        .collect()
}

/// Outbound DLP scan of model output at the restore boundary, before tokens are restored:
/// reports financial identifiers using the same structural and cued shapes as the forward
/// recognizers, including checksum failures. The patterns run on the same
/// normalized detection view as the pipeline (`crate::normalize`), so a Zs-grouped (NBSP,
/// NARROW NBSP, THIN SPACE, ...) or fullwidth IBAN or card is found exactly as its ASCII form
/// is. `location` and `raw` are mapped back to the caller's original bytes;
/// `canonical` comes from the normalized view, so it equals the canonical form of the same
/// value in the manifest whatever separator either side used.
fn structural_findings(text: &str) -> Vec<StructuralFinding> {
    let view = crate::normalize::normalize(text);
    let boundary = crate::normalize::boundary_view(&view.text, &view.spans);
    let mut findings = Vec::new();
    for view in std::iter::once(&view).chain(boundary.as_ref().map(|view| &view.normalized)) {
        let mut in_view = Vec::new();
        collect_email_findings(&view.text, &mut in_view);
        collect_phone_findings(&view.text, &mut in_view);
        collect_iban_findings(&view.text, &mut in_view);
        collect_credit_card_findings(view, &mut in_view);
        collect_api_key_findings(&view.text, &mut in_view);
        for finding in &mut in_view {
            let location = crate::normalize::raw_range(finding.location.clone(), &view.spans)
                .unwrap_or(0..text.len());
            finding.raw = text[location.clone()].to_string();
            finding.location = location;
        }
        findings.extend(in_view);
    }
    findings.sort_by(|left, right| {
        left.location
            .start
            .cmp(&right.location.start)
            .then_with(|| {
                (right.location.end - right.location.start)
                    .cmp(&(left.location.end - left.location.start))
            })
    });
    let mut accepted = Vec::new();
    for finding in findings {
        if accepted.iter().any(|existing: &StructuralFinding| {
            finding.location.start < existing.location.end
                && existing.location.start < finding.location.end
        }) {
            continue;
        }
        accepted.push(finding);
    }
    accepted
}

fn collect_email_findings(text: &str, findings: &mut Vec<StructuralFinding>) {
    for matched in email_pattern().find_iter(text) {
        if !restore_email_boundary_accepts(text, &matched.range()) {
            continue;
        }
        let raw = matched.as_str();
        if !is_basic_restore_email(raw) {
            continue;
        }
        findings.push(StructuralFinding {
            class: PiiClass::Email,
            raw: raw.to_string(),
            canonical: raw.to_ascii_lowercase(),
            location: matched.range(),
        });
    }
}

fn collect_phone_findings(text: &str, findings: &mut Vec<StructuralFinding>) {
    for matched in phone_pattern().find_iter(text) {
        if gaze_types::has_zero_country_phone_prefix(text, matched.start()) {
            continue;
        }
        let raw = matched.as_str();
        findings.push(StructuralFinding {
            class: PiiClass::custom("phone").expect("valid custom class"),
            raw: raw.to_string(),
            canonical: ascii_digits(raw),
            location: matched.range(),
        });
    }
}

fn collect_iban_findings(text: &str, findings: &mut Vec<StructuralFinding>) {
    for matched in iban_structural_pattern().find_iter(text) {
        collect_iban_match(text, matched.range(), findings);
    }
    for captures in iban_cued_pattern().captures_iter(text) {
        let matched = captures.get(1).expect("IBAN cue value capture");
        collect_iban_match(text, matched.range(), findings);
    }
}

fn collect_iban_match(text: &str, location: Range<usize>, findings: &mut Vec<StructuralFinding>) {
    if gaze_types::word_run_extends_identifier(text, location.end) {
        return;
    }
    let raw = &text[location.clone()];
    findings.push(StructuralFinding {
        class: PiiClass::custom("iban").expect("valid custom class"),
        raw: raw.to_string(),
        canonical: gaze_types::iban_canonicalize(raw),
        location,
    });
}

fn collect_credit_card_findings(
    view: &crate::normalize::NormalizedText,
    findings: &mut Vec<StructuralFinding>,
) {
    // The cued rule records a Luhn failure for a whole card layout. Scan it first, then
    // include the structural scanner's Luhn-valid windows; overlap resolution keeps the
    // longer cued value, including a trailing three-digit group.
    let mut cursor = 0;
    while let Some(captures) = card_cued_pattern().captures_at(&view.text, cursor) {
        let matched = captures
            .get(1)
            .or_else(|| captures.get(2))
            .expect("card cue value capture");
        // The suffix may inspect the first letter of the next card cue.
        cursor = matched.end();
        let raw = matched.as_str();
        findings.push(StructuralFinding {
            class: PiiClass::custom("credit_card").expect("valid custom class"),
            raw: raw.to_string(),
            canonical: ascii_digits(raw),
            location: matched.range(),
        });
    }
    // The forward `card.structural` recognizer segments runs with the same code
    // (`gaze_types::payment_card`), so both directions agree on what a card is.
    for run in card_run_pattern().find_iter(&view.text) {
        let scan =
            gaze_types::payment_card::scan_card_run(&view.text, run.range(), Some(&view.spans));
        for location in scan.cards {
            let raw = &view.text[location.clone()];
            findings.push(StructuralFinding {
                class: PiiClass::custom("credit_card").expect("valid custom class"),
                raw: raw.to_string(),
                canonical: ascii_digits(raw),
                location,
            });
        }
    }
}

fn collect_api_key_findings(text: &str, findings: &mut Vec<StructuralFinding>) {
    for matched in api_key_pattern().find_iter(text) {
        let raw = matched.as_str();
        findings.push(StructuralFinding {
            class: PiiClass::custom("api_key").expect("valid custom class"),
            raw: raw.to_string(),
            canonical: raw.to_string(),
            location: matched.range(),
        });
    }
}

fn email_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?i)[a-z0-9_][a-z0-9._%+\-]*@[a-z0-9.\-]+\.[a-z]{2,}")
            .expect("email restore DLP regex compiles")
    })
}

fn phone_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r"(?x)(?:
                \+?1[\s.-]+555[\s.-]*01\d{2}
                |\+44[\s.-]*7700[\s.-]*900\d{3}
                |\+49[\s.-]*1555[\s.-]*0112233
            )\b",
        )
        .expect("phone restore DLP regex compiles")
    })
}

// These patterns are byte-for-byte copies of the bundled forward recognizers. The
// rulepack parity test below makes a change to either direction update both.
const IBAN_STRUCTURAL_PATTERN: &str = r###"(?x)\b(?:
  (?:NO)\d{2}(?:[\x20-]?[A-Z0-9]{4}){2}[\x20-]?[A-Z0-9]{3}
| (?:BE)\d{2}(?:[\x20-]?[A-Z0-9]{4}){3}
| (?:DK|FI|FK|FO|GL|NL|SD)\d{2}(?:[\x20-]?[A-Z0-9]{4}){3}[\x20-]?[A-Z0-9]{2}
| (?:MK|SI)\d{2}(?:[\x20-]?[A-Z0-9]{4}){3}[\x20-]?[A-Z0-9]{3}
| (?:AT|BA|EE|KZ|LT|LU|MN|XK)\d{2}(?:[\x20-]?[A-Z0-9]{4}){4}
| (?:CH|HR|LI|LV)\d{2}(?:[\x20-]?[A-Z0-9]{4}){4}[\x20-]?[A-Z0-9]{1}
| (?:BG|BH|CR|DE|GB|GE|IE|ME|RS|VA)\d{2}(?:[\x20-]?[A-Z0-9]{4}){4}[\x20-]?[A-Z0-9]{2}
| (?:AE|GI|IL|IQ|OM|SO|TL)\d{2}(?:[\x20-]?[A-Z0-9]{4}){4}[\x20-]?[A-Z0-9]{3}
| (?:AD|CZ|ES|MD|PK|RO|SA|SE|SK|TN|VG)\d{2}(?:[\x20-]?[A-Z0-9]{4}){5}
| (?:LY|PT|ST)\d{2}(?:[\x20-]?[A-Z0-9]{4}){5}[\x20-]?[A-Z0-9]{1}
| (?:IS|TR)\d{2}(?:[\x20-]?[A-Z0-9]{4}){5}[\x20-]?[A-Z0-9]{2}
| (?:BI|DJ|FR|GR|IT|MC|MR|SM)\d{2}(?:[\x20-]?[A-Z0-9]{4}){5}[\x20-]?[A-Z0-9]{3}
| (?:AL|AZ|BY|CY|DO|GT|HN|HU|LB|NI|PL|SV)\d{2}(?:[\x20-]?[A-Z0-9]{4}){6}
| (?:BR|EG|PS|QA|UA)\d{2}(?:[\x20-]?[A-Z0-9]{4}){6}[\x20-]?[A-Z0-9]{1}
| (?:JO|KW|MU|YE)\d{2}(?:[\x20-]?[A-Z0-9]{4}){6}[\x20-]?[A-Z0-9]{2}
| (?:MT|SC)\d{2}(?:[\x20-]?[A-Z0-9]{4}){6}[\x20-]?[A-Z0-9]{3}
| (?:LC)\d{2}(?:[\x20-]?[A-Z0-9]{4}){7}
| (?:RU)\d{2}(?:[\x20-]?[A-Z0-9]{4}){7}[\x20-]?[A-Z0-9]{1}
)
"###;

const IBAN_CUED_PATTERN: &str = r###"(?x)
(?i:\biban(?:[\x20_-]?(?:number|no|nr|nummer|code))?)\b\.?
# cue-window:start
(?:
  ["'\x20]*:\x20*\{\x20*"(?:number|num|pan|value|iban)"\x20*:\x20*"
| ["'\x20]*,?\x20*(?:\b(?:is|ist|lautet|are|bitte|please)\b|\([^)\d\n]{0,24}\))\x20*:\x20*
| ["'\x20]*[:,=]?[^\d\n.;!?:,=]{0,32}?
)
# cue-window:end
\b(
  (?:A[FGIMOQ-SUWX]|B[BDFJL-OQSTVWZ]|C[ACDFGIK-OU-X]|D[MZ]|E[CHRT]|F[JM]|G[ADF-HMNPQSUWY]|H[KMT]|I[DM-OR]|J[EMP]|K[EG-IMNPRY]|L[AKRS]|M[AF-HLMO-QSV-Z]|N[ACE-GPRUZ]|P[AE-HMNRWY]|R[EW]|S[BGHJLNRSX-Z]|T[CDF-HJKMOTVWZ]|U[GKMSYZ]|V[CEINU]|W[FS]|YT|Z[AMW])\d{2}
  (?:
    [A-Z]{0,4}\d{6,26}
  | (?:[\x20\x{00A0}\x{202F}-][A-Z]{1,4})?
    (?:[\x20\x{00A0}\x{202F}-][A-Z]*\d[A-Z0-9]*){3,8}
  )
)
"###;

const CARD_CUED_PATTERN: &str = r###"(?x)
(?i:
  \b(?:(?:credit|debit|payment|bank|prepaid|gift)[\x20_-]?)?cards?(?:[\x20_-]?(?:number|num|no|nr|holder))?\b\.?
| \b(?:kredit|debit|bank|ec|giro|geld|prepaid)[\x20-]?karten?(?:nummer|nummern|daten|nr)?\b\.?
| \bkarten?(?:nummer|nummern|nr)\b\.?
| \bkarten?\b[^\d\n.;!?:=]{0,24}?\b(?:nummer|nr)\b\.?
| \b(?:visa|mastercard|master\x20card|amex|american\x20express|maestro|diners(?:\x20club)?|jcb|unionpay|girocard)\b
)
# cue-window:start
(?:
  ["'\x20]*:\x20*\{\x20*"(?:number|num|pan|value|iban)"\x20*:\x20*"
| ["'\x20]*,?\x20*(?:\b(?:is|ist|lautet|are|bitte|please)\b|\([^)\d\n]{0,24}\))\x20*:\x20*
| ["'\x20]*[:,=]?[^\d\n.;!?:,=]{0,32}?
)
# cue-window:end
\b(
  \d{4}[\x20\x{00A0}\x{202F}-]\d{4}[\x20\x{00A0}\x{202F}-]\d{4}[\x20\x{00A0}\x{202F}-]\d{4}[\x20\x{00A0}\x{202F}-]\d{3}
| \d{4}[\x20\x{00A0}\x{202F}-]\d{4}[\x20\x{00A0}\x{202F}-]\d{4}[\x20\x{00A0}\x{202F}-]\d{4}
| \d{4}[\x20\x{00A0}\x{202F}-]\d{6}[\x20\x{00A0}\x{202F}-]\d{4,5}
| [2-6]\d{15,18}
| 3\d{13,14}
)
(?:[\x20\x{00A0}\x{202F}-]\d{3})?
(?:[^\d\x20\x{00A0}\x{202F}-]|[\x20\x{00A0}\x{202F}-][^\d]|[\x20\x{00A0}\x{202F}-]?\z)
| (?ix:\b(?:
    (?:(?:credit|debit|payment|bank|prepaid|gift)[\x20_-]?)?card(?:[\x20_-]?(?:number|num|no|nr))?
  | (?:kredit|debit|bank|ec|giro|geld|prepaid)[\x20-]?karte(?:nnummer|nnr)?
  | karten?(?:[\p{Zs}\t]+(?:nummer|nr)|n(?:nummer|nr))|visa|master[\x20]?card|amex|american\x20express|diners(?:\x20club)?|maestro|jcb|unionpay|girocard
  )\b\.?[\p{Zs}\t]*(?:(?:is|ist|lautet)\b[\p{Zs}\t]*)?[:=]?[\p{Zs}\t]*
  ([2-6][0-9]{15,18}|3[0-9]{13,14}
  |[2-6][0-9]{3}(?:[\p{Zs}-][0-9]{4}){3}(?:[\p{Zs}-][0-9]{3})?
  |[2-6][0-9]{3}[\p{Zs}-][0-9]{6}[\p{Zs}-][0-9]{4,5}
  |(?:5[06-9]|6[0-9])(?:[0-9]{10,13}|[0-9]{2}(?:[\p{Zs}-][0-9]{4}){2}))
  [\p{Zs}\t]+[0-9]{3,4}\b[\p{Zs}\t]*(?:\z|[^\d\p{Zs}\t-]))
"###;

fn iban_structural_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(IBAN_STRUCTURAL_PATTERN).expect("IBAN structural DLP regex"))
}

fn iban_cued_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(IBAN_CUED_PATTERN).expect("IBAN cued DLP regex"))
}

fn card_cued_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(CARD_CUED_PATTERN).expect("card cued DLP regex"))
}

fn card_run_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(gaze_types::payment_card::CARD_RUN_PATTERN)
            .expect("credit-card restore DLP regex compiles")
    })
}

fn api_key_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"\b(?:sk-test-[A-Za-z0-9]{20,}|gaze_test_[A-Za-z0-9]{16,})\b")
            .expect("API-key restore DLP regex compiles")
    })
}

fn is_basic_restore_email(input: &str) -> bool {
    let Some((local, domain)) = input.split_once('@') else {
        return false;
    };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

fn restore_email_boundary_accepts(input: &str, span: &std::ops::Range<usize>) -> bool {
    let previous_ok = input[..span.start]
        .chars()
        .next_back()
        .is_none_or(|ch| !is_ascii_email_continuation(ch));
    let next_ok = input[span.end..]
        .chars()
        .next()
        .is_none_or(|ch| !is_ascii_email_continuation(ch));

    previous_ok && next_ok
}

fn is_ascii_email_continuation(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn ascii_digits(input: &str) -> String {
    input.chars().filter(char::is_ascii_digit).collect()
}

fn raw_sha256(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(digest)
}

#[derive(Debug, Clone)]
pub(crate) struct StrictRestoreToken {
    pub start: usize,
    pub end: usize,
    pub parsed: ParsedRestoreToken,
}

pub(crate) fn strict_restore_tokens(text: &str) -> Result<Vec<StrictRestoreToken>> {
    let mut tokens = Vec::new();
    // Tokens are matched by their exact grammar, so a literal `<` or `>` beside one is
    // ordinary text (an email address in angle brackets cleans to `<{token}>`). Rejecting such
    // neighbours as "nested" broke round-trip for HTML, generics and mail headers.
    for matched in crate::token_shape::pattern().find_iter(text) {
        tokens.push(StrictRestoreToken {
            start: matched.start(),
            end: matched.end(),
            parsed: parsed_restore_token(matched.as_str()),
        });
    }

    for matched in malformed_restore_token_pattern().find_iter(text) {
        if tokens
            .iter()
            .any(|token| matched.start() < token.end && token.start < matched.end())
        {
            continue;
        }
        return Err(unknown_token_error(matched.as_str()));
    }

    tokens.sort_by_key(|token| token.start);
    Ok(tokens)
}

pub(crate) fn unknown_token_error(raw: &str) -> Error {
    let parsed = parsed_restore_token(raw);
    Error::UnknownToken {
        class: parsed.class,
        ordinal: parsed.ordinal,
        raw: parsed.raw,
    }
}

pub(crate) fn parsed_restore_token(raw: &str) -> ParsedRestoreToken {
    let (class, ordinal) = parse_restore_token_parts(raw)
        .unwrap_or_else(|| (PiiClass::Custom("unknown".to_string()), 0));
    ParsedRestoreToken {
        class,
        ordinal,
        raw: raw.to_string(),
    }
}

/// Maps a token's `custom:` name onto its first-class, family or adopter class.
fn legacy_custom_class(name: &str) -> PiiClass {
    PiiClass::from_canonical_str(&format!("custom:{name}"))
        .unwrap_or_else(|| PiiClass::Custom(name.to_string()))
}

fn parse_restore_token_parts(raw: &str) -> Option<(PiiClass, u32)> {
    if let Some(rest) = raw.strip_prefix("email") {
        let (ordinal, tail) = rest.split_once('.')?;
        if tail.ends_with("@gaze-fake.invalid") || tail.ends_with("@example.test") {
            return Some((PiiClass::Email, parse_ascii_ordinal(ordinal)?));
        }
    }

    let mut body = raw.strip_prefix('<').unwrap_or(raw);
    body = body.strip_suffix('>').unwrap_or(body);
    if body.len() > 9 && body.as_bytes().get(8) == Some(&b':') && is_session_hex(&body[..8]) {
        body = &body[9..];
    }

    if let Some(rest) = body.strip_prefix("Custom:") {
        let (name, ordinal) = rest.rsplit_once('_')?;
        return Some((legacy_custom_class(name), parse_ascii_ordinal(ordinal)?));
    }
    if let Some(rest) = body.strip_prefix("custom:") {
        let (name, ordinal) = rest.rsplit_once('_')?;
        return Some((legacy_custom_class(name), parse_ascii_ordinal(ordinal)?));
    }

    let (class, ordinal) = body.rsplit_once('_')?;
    let ordinal = parse_ascii_ordinal(ordinal)?;
    let class = PiiClass::from_canonical_str(class).or_else(|| PiiClass::custom(class).ok())?;
    Some((class, ordinal))
}

fn parse_ascii_ordinal(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn malformed_restore_token_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        let builtin = crate::detector::BUILTIN_CLASS_NAMES.join("|");
        let builtin_lower = crate::detector::BUILTIN_CLASS_NAMES
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("|");
        Regex::new(&format!(
            r"<(?:[0-9a-f]{{8}}:)?(?:{builtin}|{builtin_lower}|Custom:family:[a-z0-9_-]+|Custom:[a-z0-9_]*|custom:family:[a-z0-9_-]+|custom:[a-z0-9_]*)_?>"
        ))
        .expect("malformed restore token regex must compile")
    })
}

fn random_session_hex() -> [u8; 4] {
    let mut bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes
}

fn deserialize_session_hex<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if is_session_hex(&value) {
        Ok(value)
    } else {
        Err(serde::de::Error::custom(
            "session_hex must be 8 lowercase hex chars",
        ))
    }
}

fn is_session_hex(value: &str) -> bool {
    value.len() == 8
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn session_hex_bytes(value: &str) -> Result<[u8; 4]> {
    if !is_session_hex(value) {
        return Err(Error::InvalidSnapshotPayload);
    }
    let decoded = hex::decode(value).map_err(|_| Error::InvalidSnapshotPayload)?;
    decoded
        .try_into()
        .map_err(|_| Error::InvalidSnapshotPayload)
}

fn decode_snapshot_payload(payload_bytes: &[u8]) -> Result<SnapshotPayload> {
    let value: JsonValue = serde_json::from_slice(payload_bytes).map_err(Error::SnapshotDecode)?;
    let Some(session_hex) = value.get("session_hex").and_then(JsonValue::as_str) else {
        return Err(Error::InvalidSnapshotPayload);
    };
    if !is_session_hex(session_hex) {
        return Err(Error::InvalidSnapshotPayload);
    }
    serde_json::from_value(value).map_err(Error::SnapshotDecode)
}

/// A blob older than v7 cannot carry a spelling, and a JSON-escaped entry must decode to a
/// different value, exactly as minting requires.
fn validate_entry_spellings(version: u8, payload: &SnapshotPayload) -> Result<()> {
    for entry in &payload.entries {
        match entry.spelling {
            SourceSpelling::Plain => {}
            SourceSpelling::JsonEscaped if version < SNAPSHOT_VERSION_V7 => {
                return Err(Error::InvalidSnapshotVersion(version));
            }
            SourceSpelling::JsonEscaped if !is_json_escaped_spelling(&entry.raw) => {
                return Err(Error::InvalidSnapshotPayload);
            }
            SourceSpelling::JsonEscaped => {}
        }
    }
    Ok(())
}

fn validate_entry_prefixes(payload: &SnapshotPayload) -> Result<()> {
    let mut tokens_by_value = HashMap::<TokenKey, String>::new();
    let mut values_by_token = HashMap::<String, TokenKey>::new();
    for entry in &payload.entries {
        if !entry_token_matches_session(&entry.token, &payload.session_hex)
            || !crate::token_shape::starts_with_session_prefix(&entry.token)
        {
            return Err(Error::InvalidSnapshotPayload);
        }
        let key = TokenKey {
            family: entry.family.clone(),
            class: entry.class.clone(),
            raw: entry.raw.clone(),
        };
        if tokens_by_value
            .insert(key.clone(), entry.token.clone())
            .is_some()
            || values_by_token.insert(entry.token.clone(), key).is_some()
        {
            return Err(Error::InvalidSnapshotPayload);
        }
    }
    Ok(())
}

fn entry_token_matches_session(token: &str, session_hex: &str) -> bool {
    token.starts_with(&format!("<{session_hex}:"))
        || token.starts_with(&format!("{session_hex}:"))
        || (token.starts_with("email")
            && token
                .split_once('.')
                .and_then(|(_, rest)| rest.strip_suffix("@gaze-fake.invalid"))
                == Some(session_hex))
}

fn parse_token_index(token: &str) -> Option<usize> {
    if let Some(local) = token
        .strip_prefix("email")
        .and_then(|rest| rest.split_once('.').map(|(index, _)| index))
    {
        return parse_ascii_index(local);
    }
    let suffix = token
        .rsplit_once('_')?
        .1
        .strip_suffix('>')
        .unwrap_or(token.rsplit_once('_')?.1);
    parse_ascii_index(suffix)
}

fn parse_ascii_index(raw: &str) -> Option<usize> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn snapshot_signing_preimage(
    version: u8,
    verifying_key_bytes: &[u8; 32],
    payload_bytes: &[u8],
) -> Vec<u8> {
    let mut preimage = Vec::with_capacity(1 + verifying_key_bytes.len() + payload_bytes.len());
    preimage.push(version);
    preimage.extend_from_slice(verifying_key_bytes);
    preimage.extend_from_slice(payload_bytes);
    preimage
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes the checked-in v6, v7 and v8 snapshot fixtures that
    /// `tests/session_snapshot_compat.rs` pins. Minting a JSON-escaped spelling
    /// and recording evidence are crate-private, so the writer lives here.
    /// Regenerate only when a fixture's intended content changes; never to make
    /// a failing compatibility test pass:
    /// `cargo test -p gaze-pii --lib -- --ignored write_snapshot_compat_fixtures`.
    #[test]
    #[ignore = "writes tests/fixtures/session_snapshot_v{6,7,8}.bin"]
    fn write_snapshot_compat_fixtures() {
        let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
        let base = |scope: &str| {
            let session = Session::new(Scope::Conversation(scope.to_string())).unwrap();
            session.tokenize(&PiiClass::Name, "Dr. Schmidt").unwrap();
            session.record_evidence(
                None,
                &PiiClass::Name,
                "Dr. Schmidt",
                ManifestEvidence::Pattern,
            );
            session
                .tokenize(&PiiClass::Email, "alice@example.invalid")
                .unwrap();
            session
                .tokenize(&PiiClass::custom("postal_code").unwrap(), "12345")
                .unwrap();
            session
        };

        let v6 = base("compat-v6").export().unwrap();
        assert_eq!(v6.0[0], SNAPSHOT_VERSION_V6);

        let session = base("compat-v7");
        session
            .tokenize_spelled(
                DEFAULT_COUNTER_FAMILY,
                &PiiClass::Name,
                ESCAPED_NAME,
                SourceSpelling::JsonEscaped,
            )
            .unwrap();
        let v7 = session.export().unwrap();
        assert_eq!(v7.0[0], SNAPSHOT_VERSION_V7);

        let session = base("compat-v8");
        session
            .opaque_identifier("class", "synthetic_record_name")
            .unwrap();
        let v8 = session.export().unwrap();
        assert_eq!(v8.0[0], SNAPSHOT_VERSION_V8);

        for (version, snapshot) in [(6, v6), (7, v7), (8, v8)] {
            std::fs::write(
                format!("{fixtures}/session_snapshot_v{version}.bin"),
                snapshot.0,
            )
            .unwrap();
        }
    }

    #[test]
    fn opaque_identifiers_are_private_scoped_and_persist_in_trusted_snapshots() {
        let session = Session::new(Scope::Conversation("synthetic-opaque".into())).unwrap();
        assert!(!session.has_opaque_identifier_key());
        let first = session
            .opaque_identifier("class", "private_canary_name")
            .unwrap();
        assert!(session.owns_opaque_identifier("class", &first));
        assert!(!session.owns_opaque_identifier("dictionary", &first));
        let mut altered = first.clone().into_bytes();
        altered[63] = if altered[63] == b'0' { b'1' } else { b'0' };
        assert!(!session.owns_opaque_identifier("class", std::str::from_utf8(&altered).unwrap()));
        assert_eq!(
            first,
            session
                .opaque_identifier("class", "private_canary_name")
                .unwrap()
        );
        assert_ne!(
            first,
            session
                .opaque_identifier("dictionary", "private_canary_name")
                .unwrap()
        );
        let independent = Session::new(Scope::Ephemeral).unwrap();
        assert!(!independent.owns_opaque_identifier("class", &first));
        assert_ne!(
            first,
            independent
                .opaque_identifier("class", "private_canary_name")
                .unwrap()
        );
        assert!(session.snapshot_entries().is_empty());
        let snapshot = session.export().unwrap();
        assert_eq!(snapshot.0[0], SNAPSHOT_VERSION_V8);
        let imported = Session::import(snapshot).unwrap();
        assert!(imported.owns_opaque_identifier("class", &first));
        assert_eq!(
            first,
            imported
                .opaque_identifier("class", "private_canary_name")
                .unwrap()
        );
    }

    #[cfg(feature = "bundled-recognizers")]
    #[test]
    fn restore_financial_patterns_match_forward_rulepack() {
        let text = "IBAN DE89 3704 0044 0532 0130 01";
        assert_eq!(
            iban_structural_pattern()
                .find(text)
                .map(|matched| matched.as_str()),
            Some("DE89 3704 0044 0532 0130 01")
        );
        let core: toml::Value = gaze_recognizers::embedded("core")
            .expect("core rulepack")
            .parse()
            .expect("core TOML");
        let rules = core["recognizers"].as_array().expect("recognizers");
        for (id, pattern, on_fail) in [
            ("iban.structural", IBAN_STRUCTURAL_PATTERN, "record"),
            ("iban.cued", IBAN_CUED_PATTERN, "record"),
            ("card.cued", CARD_CUED_PATTERN, "record"),
            (
                "card.structural",
                gaze_types::payment_card::CARD_RUN_PATTERN,
                "veto",
            ),
        ] {
            let rule = rules
                .iter()
                .find(|rule| rule["id"].as_str() == Some(id))
                .unwrap_or_else(|| panic!("missing {id}"));
            assert_eq!(rule["match"]["pattern"].as_str(), Some(pattern), "{id}");
            let actual_on_fail = rule
                .get("validator")
                .and_then(|validator| validator.get("on_fail"))
                .and_then(toml::Value::as_str)
                .unwrap_or("veto");
            assert_eq!(actual_on_fail, on_fail, "{id}");
            if id.ends_with(".cued") {
                assert_eq!(
                    rule["match"]["capture_groups"][0].as_integer(),
                    Some(1),
                    "{id}"
                );
            }
        }
    }

    #[test]
    fn restore_strict_text_rejects_malformed_family() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        for malformed in [
            "directory/<Custom:family:tenant-document_>/input.png",
            "<deadbeef:Custom:family:tenant-document_>",
            "<custom:family:tenant-document_>",
        ] {
            assert!(
                session.restore_strict_text(malformed).is_err(),
                "{malformed}"
            );
        }
    }

    #[test]
    fn test_only_constructor_pins_session_hex_without_changing_token_contract() {
        let session =
            Session::new_with_session_hex_for_tests(Scope::Ephemeral, [0x01, 0x23, 0x45, 0x67])
                .expect("fixed-prefix session");

        assert_eq!(session.session_hex(), "01234567");
        assert_eq!(
            session
                .tokenize(&PiiClass::Email, "alice@example.invalid")
                .expect("synthetic email token"),
            "<01234567:Email_1>"
        );
    }

    fn signed_snapshot_v03(payload: SnapshotPayload) -> SensitiveSnapshot {
        let payload_bytes = serde_json::to_vec(&payload).expect("serialize payload");
        signed_snapshot_bytes(1, &payload_bytes)
    }

    fn signed_snapshot_bytes(version: u8, payload_bytes: &[u8]) -> SensitiveSnapshot {
        let key = SessionKey::generate().expect("session key");
        let signing_key = key.signing_key();
        let signature = signing_key.sign(payload_bytes);
        let verifying_key = signing_key.verifying_key();

        let mut snapshot = Vec::with_capacity(1 + 32 + 64 + payload_bytes.len());
        snapshot.push(version);
        snapshot.extend_from_slice(&verifying_key.to_bytes());
        snapshot.extend_from_slice(&signature.to_bytes());
        snapshot.extend_from_slice(payload_bytes);
        SensitiveSnapshot::from(snapshot)
    }

    fn signed_snapshot_v2(payload: SnapshotPayload) -> SensitiveSnapshot {
        let mut snapshot = signed_snapshot_v03(payload).into_bytes();
        snapshot[0] = SNAPSHOT_VERSION_V2;
        SensitiveSnapshot::from(snapshot)
    }

    fn signed_snapshot(payload: SnapshotPayload) -> SensitiveSnapshot {
        let mut snapshot = signed_snapshot_v03(payload).into_bytes();
        snapshot[0] = SNAPSHOT_VERSION_V3;
        SensitiveSnapshot::from(snapshot)
    }

    fn snapshot_payload_json(snapshot: &SensitiveSnapshot) -> JsonValue {
        serde_json::from_slice(&snapshot.0[97..]).expect("snapshot payload json")
    }

    /// Fresh sessions each get a fresh `HashMap` seed. Holding the same mappings, they must
    /// still list them, and export them, in one identical order.
    #[test]
    fn snapshot_entries_and_export_order_do_not_depend_on_hash_seed() {
        let classes = [
            PiiClass::Name,
            PiiClass::Email,
            PiiClass::Custom("case_ref".to_string()),
        ];
        let build = || {
            let session = Session::new_with_session_hex_for_tests(
                Scope::Conversation("order".to_string()),
                [0xa7, 0xf3, 0xb8, 0xe2],
            )
            .expect("session");
            for idx in 0..12 {
                for class in &classes {
                    session
                        .tokenize(class, &format!("synthetic value {idx}"))
                        .expect("token");
                }
            }
            session
        };
        let reference = build();
        let reference_entries = reference.snapshot_entries();
        let mut sorted = reference_entries.clone();
        sorted.sort_by(|a, b| {
            (&a.token, &a.family, &a.class, &a.raw).cmp(&(&b.token, &b.family, &b.class, &b.raw))
        });
        assert_eq!(reference_entries, sorted, "entries must be sorted by token");
        let reference_payload = snapshot_payload_json(&reference.export().expect("export"));
        for _ in 0..8 {
            let session = build();
            assert_eq!(session.snapshot_entries(), reference_entries);
            let mut transaction = session.begin_transaction();
            assert_eq!(transaction.snapshot_entries(), reference_entries);
            transaction
                .tokenize(&PiiClass::Name, "synthetic value 99")
                .expect("staged token");
            let staged = transaction.snapshot_entries();
            let mut staged_sorted = staged.clone();
            staged_sorted.sort_by(|a, b| a.token.cmp(&b.token));
            assert_eq!(
                staged, staged_sorted,
                "staged entries must be sorted by token"
            );
            drop(transaction);
            let payload = snapshot_payload_json(&session.export().expect("export"));
            assert_eq!(payload["entries"], reference_payload["entries"]);
            assert_eq!(payload["next_by_class"], reference_payload["next_by_class"]);
        }
    }

    fn document_extension(session: &Session) -> DocumentExtension {
        DocumentExtension::builder(1)
            .clean_md_sha256([1; 32])
            .layout_json_sha256([2; 32])
            .report_json_sha256([3; 32])
            .page_count(1)
            .audit_session_id(session.audit_session_id())
            .build()
            .expect("document extension")
    }

    fn legacy_v0_4_0_accepts_only_v2(snapshot: &SensitiveSnapshot) -> Result<()> {
        let bytes = &snapshot.0;
        if bytes.len() < 97 {
            return Err(Error::InvalidSnapshotSignature);
        }
        let version = bytes[0];
        if version != SNAPSHOT_VERSION_V2 {
            return Err(Error::InvalidSnapshotVersion(version));
        }
        Ok(())
    }

    #[test]
    fn session_key_produces_valid_signatures() {
        let key = SessionKey::generate().expect("session key");
        let signing_key = key.signing_key();
        let message = b"gaze";
        let signature = signing_key.sign(message);

        assert!(signing_key
            .verifying_key()
            .verify(message, &signature)
            .is_ok());
    }

    #[test]
    fn import_accepts_persistent_snapshot_within_ttl() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let snapshot = signed_snapshot(SnapshotPayload {
            opaque_identifier_key: None,
            scope: SnapshotScope::Persistent { ttl_secs: 300 },
            session_hex: "a7f3b8e2".to_string(),
            entries: Vec::new(),
            issued_at: now,
            next_by_class: Vec::new(),
            document: None,
        });

        assert!(Session::import(snapshot).is_ok());
    }

    #[test]
    fn import_rejects_v03_envelope_byte() {
        let snapshot = signed_snapshot_v03(SnapshotPayload {
            opaque_identifier_key: None,
            scope: SnapshotScope::Persistent { ttl_secs: 300 },
            session_hex: "a7f3b8e2".to_string(),
            entries: Vec::new(),
            issued_at: 0,
            next_by_class: Vec::new(),
            document: None,
        });

        assert!(matches!(
            Session::import(snapshot),
            Err(Error::InvalidSnapshotVersion(1))
        ));
    }

    #[test]
    fn import_rejects_invalid_session_hex() {
        let snapshot = signed_snapshot(SnapshotPayload {
            opaque_identifier_key: None,
            scope: SnapshotScope::Persistent { ttl_secs: 300 },
            session_hex: "A7F3B8E2".to_string(),
            entries: Vec::new(),
            issued_at: 0,
            next_by_class: Vec::new(),
            document: None,
        });

        assert!(matches!(
            Session::import(snapshot),
            Err(Error::InvalidSnapshotPayload)
        ));
    }

    #[test]
    fn import_rejects_manifest_entry_prefix_mismatch() {
        let snapshot = signed_snapshot(SnapshotPayload {
            opaque_identifier_key: None,
            scope: SnapshotScope::Persistent { ttl_secs: 300 },
            session_hex: "a7f3b8e2".to_string(),
            entries: vec![SnapshotEntry {
                family: DEFAULT_COUNTER_FAMILY.to_string(),
                class: PiiClass::Name,
                raw: "Dr. Schmidt".to_string(),
                token: "deadbeef:name_1".to_string(),
                evidence: None,
                spelling: SourceSpelling::Plain,
            }],
            issued_at: 0,
            next_by_class: Vec::new(),
            document: None,
        });

        assert!(matches!(
            Session::import(snapshot),
            Err(Error::InvalidSnapshotPayload)
        ));
    }

    #[test]
    fn import_rejects_non_bijective_manifest_directions() {
        let first = SnapshotEntry {
            family: DEFAULT_COUNTER_FAMILY.to_string(),
            class: PiiClass::Name,
            raw: "Dr. Schmidt".to_string(),
            token: "<a7f3b8e2:Name_1>".to_string(),
            evidence: None,
            spelling: SourceSpelling::Plain,
        };
        let duplicate_token = SnapshotEntry {
            family: "tool".to_string(),
            class: PiiClass::Name,
            raw: "Synthetic Colleague".to_string(),
            token: first.token.clone(),
            evidence: None,
            spelling: SourceSpelling::Plain,
        };
        let duplicate_value = SnapshotEntry {
            token: "<a7f3b8e2:Name_2>".to_string(),
            ..first.clone()
        };

        for entries in [
            vec![first.clone(), duplicate_token],
            vec![first.clone(), duplicate_value],
        ] {
            let snapshot = signed_snapshot(SnapshotPayload {
                opaque_identifier_key: None,
                scope: SnapshotScope::Persistent { ttl_secs: 300 },
                session_hex: "a7f3b8e2".to_string(),
                entries,
                issued_at: 0,
                next_by_class: Vec::new(),
                document: None,
            });
            assert!(matches!(
                Session::import(snapshot),
                Err(Error::InvalidSnapshotPayload)
            ));
        }
    }

    #[test]
    fn import_rejects_expired_persistent_snapshot() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let snapshot = signed_snapshot(SnapshotPayload {
            opaque_identifier_key: None,
            scope: SnapshotScope::Persistent { ttl_secs: 10 },
            session_hex: "a7f3b8e2".to_string(),
            entries: Vec::new(),
            issued_at: now.saturating_sub(11),
            next_by_class: Vec::new(),
            document: None,
        });

        assert!(matches!(
            Session::import(snapshot),
            Err(Error::BlobExpired {
                issued_at,
                ttl_secs: 10,
            }) if issued_at == now.saturating_sub(11)
        ));
    }

    #[test]
    fn import_accepts_legacy_persistent_snapshot_without_issued_at() {
        let snapshot = signed_snapshot_v2(SnapshotPayload {
            opaque_identifier_key: None,
            scope: SnapshotScope::Persistent { ttl_secs: 1 },
            session_hex: "a7f3b8e2".to_string(),
            entries: Vec::new(),
            issued_at: 0,
            next_by_class: Vec::new(),
            document: None,
        });

        assert!(Session::import(snapshot).is_ok());
    }

    #[test]
    fn import_v0_4_0_snapshot_version_2_succeeds_with_default_family() {
        let payload = serde_json::json!({
            "scope": { "Persistent": { "ttl_secs": 300 } },
            "session_hex": "a7f3b8e2",
            "entries": [{
                "class": "Name",
                "raw": "Dr. Schmidt",
                "token": "<a7f3b8e2:Name_1>"
            }],
            "issued_at": 0,
            "next_by_class": [["Name", 1]]
        });
        let payload_bytes = serde_json::to_vec(&payload).expect("payload");
        let snapshot = signed_snapshot_bytes(SNAPSHOT_VERSION_V2, &payload_bytes);

        let session = Session::import(snapshot).expect("import v2 snapshot");
        assert_eq!(
            session.restore("<a7f3b8e2:Name_1>").as_deref(),
            Some("Dr. Schmidt")
        );
        let next = session
            .tokenize_with_family("alpha", &PiiClass::Name, "Prof. Weber")
            .expect("next token");
        assert_eq!(next, "<a7f3b8e2:Name_2>");
    }

    #[test]
    fn v0_4_0_rejects_v0_4_1_snapshot_version_3_cleanly() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let _ = session
            .tokenize_with_family("alpha", &PiiClass::Name, "Dr. Schmidt")
            .expect("token");
        let snapshot = session.export().expect("snapshot");

        assert!(matches!(
            legacy_v0_4_0_accepts_only_v2(&snapshot),
            Err(Error::InvalidSnapshotVersion(SNAPSHOT_VERSION_V6))
        ));
    }

    #[test]
    fn legacy_blob_without_evidence_imports_but_sweeps_nothing() {
        // A pre-v6 blob cannot say how its values were found, so none of them
        // seed the repeat-value sweep; restore is unchanged.
        let snapshot = signed_snapshot(SnapshotPayload {
            opaque_identifier_key: None,
            scope: SnapshotScope::Conversation("legacy".to_string()),
            session_hex: "a7f3b8e2".to_string(),
            entries: vec![SnapshotEntry {
                family: DEFAULT_COUNTER_FAMILY.to_string(),
                class: PiiClass::Name,
                raw: "Maria Schneider".to_string(),
                token: "<a7f3b8e2:Name_1>".to_string(),
                evidence: None,
                spelling: SourceSpelling::Plain,
            }],
            issued_at: 0,
            next_by_class: Vec::new(),
            document: None,
        });
        let session = Session::import(snapshot).expect("legacy import");
        assert_eq!(
            session.restore("<a7f3b8e2:Name_1>").as_deref(),
            Some("Maria Schneider")
        );
        assert!(session.sweep_matcher().expect("matcher").is_none());
    }

    #[test]
    fn v6_blob_carries_evidence_and_a_v5_reader_refuses_it() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        session
            .tokenize(&PiiClass::Name, "Maria Schneider")
            .expect("token");
        session.record_evidence(
            None,
            &PiiClass::Name,
            "Maria Schneider",
            ManifestEvidence::Pattern,
        );
        let snapshot = session.export().expect("snapshot");
        assert_eq!(snapshot.0[0], SNAPSHOT_VERSION_V6);
        assert_eq!(
            snapshot_payload_json(&snapshot)["entries"][0]["evidence"],
            "pattern"
        );
        // The v0.15 reader's version gate, verbatim in effect: 2..=5.
        let v5_reader = |snapshot: &SensitiveSnapshot| match snapshot.0[0] {
            SNAPSHOT_VERSION_V2..=SNAPSHOT_VERSION_V5 => Ok(()),
            version => Err(Error::InvalidSnapshotVersion(version)),
        };
        assert!(matches!(
            v5_reader(&snapshot),
            Err(Error::InvalidSnapshotVersion(SNAPSHOT_VERSION_V6))
        ));
        let imported = Session::import(snapshot).expect("import");
        assert!(imported.sweep_matcher().expect("matcher").is_some());
    }

    const ESCAPED_NAME: &str = r#"Robert \"Bob\" Smith"#;
    const DECODED_NAME: &str = "Robert \"Bob\" Smith";

    /// Signs `payload` the way a current exporter does, under `version`.
    fn signed_snapshot_as(version: u8, payload: &SnapshotPayload) -> SensitiveSnapshot {
        let payload_bytes = serde_json::to_vec(payload).expect("serialize payload");
        let key = SessionKey::generate().expect("session key");
        let signing_key = key.signing_key();
        let verifying_key_bytes = signing_key.verifying_key().to_bytes();
        let signature = signing_key.sign(&snapshot_signing_preimage(
            version,
            &verifying_key_bytes,
            &payload_bytes,
        ));
        let mut snapshot = vec![version];
        snapshot.extend_from_slice(&verifying_key_bytes);
        snapshot.extend_from_slice(&signature.to_bytes());
        snapshot.extend_from_slice(&payload_bytes);
        SensitiveSnapshot::from(snapshot)
    }

    fn json_spelled_payload(raw: &str) -> SnapshotPayload {
        SnapshotPayload {
            opaque_identifier_key: None,
            scope: SnapshotScope::Conversation("spelling".to_string()),
            session_hex: "a7f3b8e2".to_string(),
            entries: vec![SnapshotEntry {
                family: DEFAULT_COUNTER_FAMILY.to_string(),
                class: PiiClass::Name,
                raw: raw.to_string(),
                token: "<a7f3b8e2:Name_1>".to_string(),
                evidence: None,
                spelling: SourceSpelling::JsonEscaped,
            }],
            issued_at: 0,
            next_by_class: Vec::new(),
            document: None,
        }
    }

    #[test]
    fn the_spelling_a_token_is_first_minted_with_never_changes() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let plain = session
            .tokenize_spelled(
                "counter",
                &PiiClass::Name,
                ESCAPED_NAME,
                SourceSpelling::Plain,
            )
            .expect("plain mint");
        let again = session
            .tokenize_spelled(
                "counter",
                &PiiClass::Name,
                ESCAPED_NAME,
                SourceSpelling::JsonEscaped,
            )
            .expect("reuse");
        assert_eq!(plain, again);
        assert_eq!(session.source_spelling(&plain), Some(SourceSpelling::Plain));

        let mut transaction = session.begin_transaction();
        let escaped = transaction
            .tokenize_spelled(
                "counter",
                &PiiClass::Name,
                r"Robert M\u00fcller Smith",
                SourceSpelling::JsonEscaped,
            )
            .expect("escaped mint");
        transaction
            .tokenize_spelled(
                "counter",
                &PiiClass::Name,
                r"Robert M\u00fcller Smith",
                SourceSpelling::Plain,
            )
            .expect("reuse");
        assert_eq!(
            transaction.source_spelling(&escaped),
            Some(SourceSpelling::JsonEscaped)
        );
        let snapshot = transaction.commit().expect("commit");
        assert_eq!(
            snapshot.source_spelling(&escaped),
            Some(SourceSpelling::JsonEscaped)
        );
        assert_eq!(snapshot.source_spelling("<a7f3b8e2:Name_9>"), None);
    }

    #[test]
    fn a_value_whose_escapes_change_nothing_is_recorded_plain() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        for raw in ["Robert Smith", r"half\", r"lone\q"] {
            let token = session
                .tokenize_spelled("counter", &PiiClass::Name, raw, SourceSpelling::JsonEscaped)
                .expect("mint");
            assert_eq!(
                session.source_spelling(&token),
                Some(SourceSpelling::Plain),
                "{raw}"
            );
        }
    }

    #[test]
    fn decoded_restore_reads_json_spelled_values_and_source_restore_keeps_the_bytes() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let escaped = session
            .tokenize_spelled(
                "counter",
                &PiiClass::Name,
                ESCAPED_NAME,
                SourceSpelling::JsonEscaped,
            )
            .expect("escaped");
        let plain = session
            .tokenize_spelled(
                "counter",
                &PiiClass::Location,
                r"\\srv\new",
                SourceSpelling::Plain,
            )
            .expect("plain");
        let text = format!("{escaped}|{plain}");

        let decoded = session
            .restore_strict_decoded_text_with_provenance(&text)
            .expect("decoded restore");
        assert_eq!(decoded.text, format!(r"{DECODED_NAME}|\\srv\new"));
        // Provenance covers the decoded bytes actually written.
        let bar = DECODED_NAME.len();
        assert_eq!(
            decoded.authorized_output_ranges,
            vec![0..bar, bar + 1..decoded.text.len()]
        );
        assert_eq!(
            session.restore_strict_text(&text).expect("source restore"),
            format!(r"{ESCAPED_NAME}|\\srv\new")
        );

        let mut transaction = session.begin_transaction();
        transaction
            .tokenize(&PiiClass::Email, "x@example.invalid")
            .expect("token");
        let snapshot = transaction.commit().expect("commit");
        assert_eq!(
            snapshot
                .restore_strict_decoded_text_with_provenance(&escaped)
                .expect("snapshot decoded")
                .text,
            DECODED_NAME
        );
        // Strict restore stays fail-closed on an unknown token in either reading.
        assert!(snapshot
            .restore_strict_decoded_text_with_provenance("<a7f3b8e2:Name_9>")
            .is_err());
    }

    #[test]
    fn a_json_spelled_manifest_exports_v7_and_round_trips_its_spelling() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let plain = session
            .tokenize(&PiiClass::Email, "x@example.invalid")
            .expect("plain");
        assert_eq!(
            session.export().expect("plain export").0[0],
            SNAPSHOT_VERSION_V6
        );

        let escaped = session
            .tokenize_spelled(
                "counter",
                &PiiClass::Name,
                ESCAPED_NAME,
                SourceSpelling::JsonEscaped,
            )
            .expect("escaped");
        let snapshot = session.export().expect("export");
        assert_eq!(snapshot.0[0], SNAPSHOT_VERSION_V7);
        // The v0.16 reader's version gate: 2..=6.
        let v6_reader = |snapshot: &SensitiveSnapshot| match snapshot.0[0] {
            SNAPSHOT_VERSION_V2..=SNAPSHOT_VERSION_V6 => Ok(()),
            version => Err(Error::InvalidSnapshotVersion(version)),
        };
        assert!(matches!(
            v6_reader(&snapshot),
            Err(Error::InvalidSnapshotVersion(SNAPSHOT_VERSION_V7))
        ));

        let imported = Session::import(snapshot).expect("import");
        assert_eq!(
            imported.source_spelling(&escaped),
            Some(SourceSpelling::JsonEscaped)
        );
        assert_eq!(
            imported.source_spelling(&plain),
            Some(SourceSpelling::Plain)
        );
        assert_eq!(
            imported
                .restore_strict_decoded_text_with_provenance(&escaped)
                .expect("decoded")
                .text,
            DECODED_NAME
        );
    }

    #[test]
    fn import_refuses_a_spelling_an_older_envelope_or_a_non_decoding_value_cannot_carry() {
        assert!(matches!(
            Session::import(signed_snapshot_as(
                SNAPSHOT_VERSION_V6,
                &json_spelled_payload(ESCAPED_NAME)
            )),
            Err(Error::InvalidSnapshotVersion(SNAPSHOT_VERSION_V6))
        ));
        for raw in ["Robert Smith", r"half\"] {
            assert!(
                matches!(
                    Session::import(signed_snapshot_as(
                        SNAPSHOT_VERSION_V7,
                        &json_spelled_payload(raw)
                    )),
                    Err(Error::InvalidSnapshotPayload)
                ),
                "{raw}"
            );
        }
        let imported = Session::import(signed_snapshot_as(
            SNAPSHOT_VERSION_V7,
            &json_spelled_payload(ESCAPED_NAME),
        ))
        .expect("valid v7");
        assert_eq!(
            imported.source_spelling("<a7f3b8e2:Name_1>"),
            Some(SourceSpelling::JsonEscaped)
        );
    }

    #[test]
    fn learned_evidence_is_recorded_but_never_swept() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        session
            .tokenize(&PiiClass::Name, "Anna Weber")
            .expect("token");
        session.record_evidence(
            None,
            &PiiClass::Name,
            "Anna Weber",
            ManifestEvidence::Learned,
        );
        assert!(session.sweep_matcher().expect("matcher").is_none());
        // A later rule hit on the same value raises the tier and invalidates
        // the cached (empty) answer.
        session.record_evidence(
            None,
            &PiiClass::Name,
            "Anna Weber",
            ManifestEvidence::Anchored,
        );
        assert!(session.sweep_matcher().expect("matcher").is_some());
    }

    /// Installing the sweep-matcher cache must not copy the session state
    /// when no reader holds a snapshot.
    #[test]
    fn sweep_matcher_cache_installs_in_place() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        session
            .tokenize(&PiiClass::Name, "Anna Weber")
            .expect("token");
        session.record_evidence(
            None,
            &PiiClass::Name,
            "Anna Weber",
            ManifestEvidence::Anchored,
        );
        let before = Arc::as_ptr(&session.state_snapshot());
        let built = session.sweep_matcher().expect("matcher").expect("some");
        let state = session.state_snapshot();
        assert_eq!(Arc::as_ptr(&state), before);
        let cached = state.sweep_matcher_cache.as_ref().expect("cached");
        assert!(Arc::ptr_eq(cached, &built));
        drop(state);
        let again = session.sweep_matcher().expect("matcher").expect("some");
        assert!(Arc::ptr_eq(&again, &built));
    }

    #[test]
    fn snapshot_signature_binds_emitted_envelope_version() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        session
            .tokenize(&PiiClass::Name, "Dr. Schmidt")
            .expect("token");

        let mut bytes = session.export().expect("snapshot").into_bytes();
        assert_eq!(bytes[0], SNAPSHOT_VERSION_V6);
        bytes[0] = SNAPSHOT_VERSION_V3;

        assert!(matches!(
            Session::import(SensitiveSnapshot::from(bytes)),
            Err(Error::InvalidSnapshotSignature)
        ));
    }

    #[test]
    fn snapshot_signature_uses_final_envelope_preimage() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        session
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("token");

        let bytes = session.export().expect("snapshot").into_bytes();
        let version = bytes[0];
        let verifying_key_bytes: [u8; 32] = bytes[1..33].try_into().expect("verifying key bytes");
        let verifying_key = VerifyingKey::from_bytes(&verifying_key_bytes).expect("verifying key");
        let signature = Signature::from_bytes(&bytes[33..97].try_into().expect("signature bytes"));
        let payload_bytes = &bytes[97..];
        let preimage = snapshot_signing_preimage(version, &verifying_key_bytes, payload_bytes);

        assert!(verifying_key.verify(&preimage, &signature).is_ok());
        assert!(verifying_key.verify(payload_bytes, &signature).is_err());
    }

    #[test]
    fn snapshot_import_rejects_signature_slot_mutation() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        session
            .tokenize(&PiiClass::Name, "Dr. Schmidt")
            .expect("token");

        let mut bytes = session.export().expect("snapshot").into_bytes();
        bytes[33] ^= 0x01;

        assert!(matches!(
            Session::import(SensitiveSnapshot::from(bytes)),
            Err(Error::InvalidSnapshotSignature)
        ));
    }

    #[test]
    fn export_with_extension_round_trips_clean() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let token = session
            .tokenize(&PiiClass::Name, "Dr. Schmidt")
            .expect("token");
        let extension = document_extension(&session);

        let snapshot = session
            .export_with_extension(extension.clone())
            .expect("export with extension");
        let payload = snapshot_payload_json(&snapshot);

        let document: DocumentExtension =
            serde_json::from_value(payload["document"].clone()).expect("document extension");
        assert_eq!(document, extension);

        let imported = Session::import(snapshot).expect("import extended snapshot");
        assert_eq!(imported.restore(&token).as_deref(), Some("Dr. Schmidt"));
    }

    #[test]
    fn export_with_extension_no_pii_leak() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let _ = session
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("token");

        let snapshot = session
            .export_with_extension(document_extension(&session))
            .expect("export with extension");
        let payload = snapshot_payload_json(&snapshot);
        let document_json = serde_json::to_string(&payload["document"]).expect("document json");

        assert!(!document_json.contains("alice@example.invalid"));
        assert!(!document_json.contains("\"raw\""));
    }

    #[test]
    fn document_extension_zero_clean_md_sha256_rejected() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let mut extension = document_extension(&session);
        extension.clean_md_sha256 = [0; 32];

        assert!(matches!(
            session.export_with_extension(extension),
            Err(Error::EmptyDocumentIntegrity)
        ));
    }

    #[test]
    fn document_extension_zero_layout_json_sha256_rejected() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let mut extension = document_extension(&session);
        extension.layout_json_sha256 = [0; 32];

        assert!(matches!(
            session.export_with_extension(extension),
            Err(Error::EmptyDocumentIntegrity)
        ));
    }

    #[test]
    fn document_extension_zero_report_json_sha256_rejected() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let mut extension = document_extension(&session);
        extension.report_json_sha256 = [0; 32];

        assert!(matches!(
            session.export_with_extension(extension),
            Err(Error::EmptyDocumentIntegrity)
        ));
    }

    #[test]
    fn document_extension_empty_audit_session_id_rejected() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let mut extension = document_extension(&session);
        extension.audit_session_id.clear();

        assert!(matches!(
            session.export_with_extension(extension),
            Err(Error::EmptyDocumentIntegrity)
        ));
    }

    #[test]
    fn document_extension_with_full_integrity_signs_successfully() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let snapshot = session
            .export_with_extension(document_extension(&session))
            .expect("export with full integrity");
        let payload = snapshot_payload_json(&snapshot);

        assert_eq!(payload["document"]["schema_version"], 1);
        assert!(Session::import(snapshot).is_ok());
    }

    #[test]
    fn import_rejects_forward_dated_persistent_snapshot() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let snapshot = signed_snapshot(SnapshotPayload {
            opaque_identifier_key: None,
            scope: SnapshotScope::Persistent { ttl_secs: 300 },
            session_hex: "a7f3b8e2".to_string(),
            entries: Vec::new(),
            issued_at: now.saturating_add(3_600),
            next_by_class: Vec::new(),
            document: None,
        });

        assert!(matches!(
            Session::import(snapshot),
            Err(Error::InvalidSnapshotSignature)
        ));
    }

    #[test]
    fn tokenize_distinguishes_builtin_and_custom_class_names() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        for (builtin, name) in [
            (PiiClass::Email, "email"),
            (PiiClass::Name, "name"),
            (PiiClass::Location, "location"),
            (PiiClass::Organization, "organization"),
        ] {
            let builtin_value = format!("{name}-builtin");
            let custom_value = format!("{name}-custom");

            let builtin_token = session
                .tokenize(&builtin, &builtin_value)
                .expect("builtin token");
            let custom_class = PiiClass::custom(name).expect("valid custom class");
            let custom_token = session
                .tokenize(&custom_class, &custom_value)
                .expect("custom token");

            assert!(builtin_token.ends_with(&format!(":{}_1>", builtin.class_name())));
            assert!(custom_token.ends_with(&format!(":Custom:{name}_1>")));
            assert_ne!(builtin_token, custom_token);
            assert_eq!(
                session.restore(&builtin_token).as_deref(),
                Some(builtin_value.as_str())
            );
            assert_eq!(
                session.restore(&custom_token).as_deref(),
                Some(custom_value.as_str())
            );
        }
    }

    #[test]
    fn tokenize_distinguishes_custom_classes_with_matching_pascal_case() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let first_class = PiiClass::custom("email").expect("valid custom class");
        let second_class = PiiClass::custom("custom_email").expect("valid custom class");

        let first_token = session
            .tokenize(&first_class, "alice@corp.com")
            .expect("first custom token");
        let second_token = session
            .tokenize(&second_class, "hello")
            .expect("second custom token");

        assert!(first_token.ends_with(":Custom:email_1>"));
        assert!(second_token.ends_with(":Custom:custom_email_1>"));
        assert_ne!(first_token, second_token);
        assert_eq!(
            session.restore(&first_token).as_deref(),
            Some("alice@corp.com")
        );
        assert_eq!(session.restore(&second_token).as_deref(), Some("hello"));
    }

    #[test]
    fn snapshot_round_trip_two_families_same_class_raw_preserved_under_shared_counter() {
        let session = Session::new(Scope::Conversation("test".to_string())).expect("session");
        let alpha = session
            .tokenize_with_family("alpha", &PiiClass::Name, "Dr. Schmidt")
            .expect("alpha token");
        let beta = session
            .tokenize_with_family("beta", &PiiClass::Name, "Dr. Schmidt")
            .expect("beta token");

        assert_ne!(alpha, beta);
        assert!(alpha.ends_with(":Name_1>"));
        assert!(beta.ends_with(":Name_2>"));

        let snapshot = session.export().expect("snapshot");
        assert_eq!(snapshot.0[0], SNAPSHOT_VERSION_V6);
        let imported = Session::import(snapshot).expect("import");

        assert_eq!(imported.restore(&alpha).as_deref(), Some("Dr. Schmidt"));
        assert_eq!(imported.restore(&beta).as_deref(), Some("Dr. Schmidt"));
        assert_eq!(
            imported
                .tokenize_with_family("alpha", &PiiClass::Name, "Dr. Schmidt")
                .expect("alpha stable"),
            alpha
        );
        assert_eq!(
            imported
                .tokenize_with_family("beta", &PiiClass::Name, "Dr. Schmidt")
                .expect("beta stable"),
            beta
        );
    }

    #[test]
    fn restore_strict_text_rejects_unknown_token() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let err = session
            .restore_strict_text("Reply to <deadbeef:Email_999>.")
            .expect_err("unknown token must fail closed");

        assert!(matches!(
            err,
            Error::UnknownToken {
                class: PiiClass::Email,
                ordinal: 999,
                raw,
            } if raw == "<deadbeef:Email_999>"
        ));
    }

    #[test]
    fn restore_strict_text_rejects_malformed_token() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let err = session
            .restore_strict_text("Reply to <Email_>.")
            .expect_err("malformed token must fail closed");

        assert!(matches!(
            err,
            Error::UnknownToken {
                class: PiiClass::Custom(name),
                ordinal: 0,
                raw,
            } if name == "unknown" && raw == "<Email_>"
        ));
    }

    #[test]
    fn restore_strict_text_rejects_cross_session_token_as_unknown() {
        let source = Session::new(Scope::Ephemeral).expect("source session");
        let token = source
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("token");
        let target = Session::new(Scope::Ephemeral).expect("target session");

        let err = target
            .restore_strict_text(&format!("Reply to {token}."))
            .expect_err("wrong-session token must fail closed");

        assert!(matches!(
            err,
            Error::UnknownToken {
                class: PiiClass::Email,
                ordinal: 1,
                raw,
            } if raw == token
        ));
    }

    #[test]
    fn restore_strict_text_is_atomic_on_failure() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let token = session
            .tokenize(&PiiClass::Name, "Dr. Schmidt")
            .expect("token");

        let err = session
            .restore_strict_text(&format!("{token} then <deadbeef:Email_9>"))
            .expect_err("unknown token must prevent partial restore output");

        assert!(matches!(
            err,
            Error::UnknownToken {
                class: PiiClass::Email,
                ordinal: 9,
                raw,
            } if raw == "<deadbeef:Email_9>"
        ));
    }

    #[test]
    fn restore_strict_text_preserves_path_adjacency_byte_exact() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let workspace = session
            .tokenize(&PiiClass::Organization, "Workspace")
            .expect("workspace token");
        let artist = session
            .tokenize(&PiiClass::Organization, "Artist")
            .expect("artist token");
        let email = session
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("email token");
        let cases = [
            (
                format!("list all folders in ~/{workspace}"),
                "list all folders in ~/Workspace".to_string(),
            ),
            (format!("{workspace}*"), "Workspace*".to_string()),
            (
                format!("~/{workspace}/{artist}"),
                "~/Workspace/Artist".to_string(),
            ),
            (
                format!("owner={email};path=~/{workspace}"),
                "owner=alice@example.invalid;path=~/Workspace".to_string(),
            ),
        ];

        for (clean, expected) in cases {
            let restored = session
                .restore_strict_text(&clean)
                .expect("restore must succeed");

            assert_eq!(restored, expected);
            assert!(!restored.contains("~/ Workspace"));
        }
    }

    #[test]
    fn restore_boundary_events_distinguish_manifest_bypass_from_fresh_pii() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let token = session
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("token");

        let (restored, events) = session
            .restore_strict_text_with_events(&format!(
                "{token} raw alice@example.invalid fresh bob@example.invalid"
            ))
            .expect("restore continues in audit-only mode");

        assert!(restored.contains("alice@example.invalid"));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, RestoreEventKind::ManifestBypass);
        assert_eq!(events[0].class, PiiClass::Email);
        assert_eq!(events[0].raw_sha256.len(), 64);
        assert_ne!(events[0].raw_sha256, "alice@example.invalid");
        assert_eq!(events[1].kind, RestoreEventKind::FreshPiiDetected);
        assert_eq!(events[1].class, PiiClass::Email);
    }

    #[test]
    fn restore_dlp_email_boundary_accepts_non_ascii_and_punctuation_delimiters() {
        for (input, location) in [
            ("a@example.invalidø", 0..17),
            ("a@example.invalid. Thanks", 0..17),
            ("a@example.invalid-", 0..17),
            ("a@example.invalid+", 0..17),
            ("a@example.invalid%", 0..17),
            (".a@example.invalid", 1..18),
        ] {
            let findings = structural_findings(input);
            let finding = findings
                .iter()
                .find(|finding| finding.class == PiiClass::Email)
                .unwrap_or_else(|| panic!("missing email finding for {input}"));

            assert_eq!(finding.raw, "a@example.invalid", "{input}");
            assert_eq!(finding.location, location, "{input}");
        }

        let adjacent = structural_findings("a@example.invalid,b@example.invalid")
            .into_iter()
            .filter(|finding| finding.class == PiiClass::Email)
            .map(|finding| (finding.raw, finding.location))
            .collect::<Vec<_>>();
        assert_eq!(
            adjacent,
            vec![
                ("a@example.invalid".to_string(), 0..17),
                ("b@example.invalid".to_string(), 18..35)
            ]
        );

        for input in ["a@example.invalid1", "a@example.invalid_"] {
            assert!(
                structural_findings(input)
                    .iter()
                    .all(|finding| finding.class != PiiClass::Email),
                "{input}"
            );
        }
    }

    #[test]
    fn restore_boundary_events_cover_structural_identifier_scope() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        session
            .tokenize(
                &PiiClass::custom("phone").expect("valid custom class"),
                "+1-555-0101",
            )
            .expect("phone token");
        session
            .tokenize(
                &PiiClass::custom("iban").expect("valid custom class"),
                "DE89 3704 0044 0532 0130 00",
            )
            .expect("iban token");
        session
            .tokenize(
                &PiiClass::custom("credit_card").expect("valid custom class"),
                "4111 1111 1111 1111",
            )
            .expect("card token");
        session
            .tokenize(
                &PiiClass::custom("api_key").expect("valid custom class"),
                "sk-test-00000000000000000000",
            )
            .expect("api key token");

        let events = session.restore_boundary_events(
            "known +1-555-0101 UK +44 7700 900123 DE +49 1555 0112233 \
             known DE89370400440532013000 fresh GB82 WEST 1234 5698 7654 32 \
             known 4111111111111111 fresh 4012-8888-8888-1881 \
             known sk-test-00000000000000000000 fresh gaze_test_0000000000000000",
        );

        assert!(events.iter().any(|event| {
            event.kind == RestoreEventKind::ManifestBypass
                && event.class == PiiClass::custom("phone").expect("valid custom class")
        }));
        assert!(events.iter().any(|event| {
            event.kind == RestoreEventKind::FreshPiiDetected
                && event.class == PiiClass::custom("phone").expect("valid custom class")
        }));
        assert!(events.iter().any(|event| {
            event.kind == RestoreEventKind::ManifestBypass
                && event.class == PiiClass::custom("iban").expect("valid custom class")
        }));
        assert!(events.iter().any(|event| {
            event.kind == RestoreEventKind::FreshPiiDetected
                && event.class == PiiClass::custom("iban").expect("valid custom class")
        }));
        assert!(events.iter().any(|event| {
            event.kind == RestoreEventKind::ManifestBypass
                && event.class == PiiClass::custom("credit_card").expect("valid custom class")
        }));
        assert!(events.iter().any(|event| {
            event.kind == RestoreEventKind::FreshPiiDetected
                && event.class == PiiClass::custom("credit_card").expect("valid custom class")
        }));
        assert!(events.iter().any(|event| {
            event.kind == RestoreEventKind::ManifestBypass
                && event.class == PiiClass::custom("api_key").expect("valid custom class")
        }));
        assert!(events.iter().any(|event| {
            event.kind == RestoreEventKind::FreshPiiDetected
                && event.class == PiiClass::custom("api_key").expect("valid custom class")
        }));
    }

    /// Every Unicode space separator (general category Zs) that `normalize` folds to an
    /// ASCII space. The restore-boundary DLP scan must see these exactly as it sees `' '`.
    const RESTORE_DLP_ZS_SEPARATORS: [char; 17] = [
        ' ', '\u{00A0}', '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}',
        '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{202F}',
        '\u{205F}', '\u{3000}',
    ];

    fn restore_dlp_grouped_identifiers(
    ) -> [(&'static str, &'static [&'static str], &'static str); 3] {
        [
            (
                "iban",
                &["GB82", "WEST", "1234", "5698", "7654", "32"],
                "GB82WEST12345698765432",
            ),
            (
                "credit_card",
                &["4012", "8888", "8888", "1881"],
                "4012888888881881",
            ),
            ("phone", &["+44", "7700", "900123"], "447700900123"),
        ]
    }

    #[test]
    fn restore_dlp_flags_zs_grouped_identifiers_at_exact_raw_offsets() {
        for separator in RESTORE_DLP_ZS_SEPARATORS {
            for (class, groups, canonical) in restore_dlp_grouped_identifiers() {
                let value = groups.join(&separator.to_string());
                let prefix = "Überweisung → ";
                let text = format!("{prefix}{value} — danke");
                let expected = prefix.len()..prefix.len() + value.len();

                let findings = structural_findings(&text);
                let label = format!("{class} with U+{:04X}", u32::from(separator));
                assert_eq!(findings.len(), 1, "{label}: {findings:?}");
                let finding = &findings[0];
                assert_eq!(
                    finding.class,
                    PiiClass::custom(class).expect("valid custom class"),
                    "{label}"
                );
                assert_eq!(finding.location, expected, "{label}");
                assert_eq!(finding.raw, value, "{label}");
                assert_eq!(&text[finding.location.clone()], value, "{label}");
                assert_eq!(finding.canonical, canonical, "{label}");
            }
        }
    }

    #[test]
    fn restore_dlp_flags_fullwidth_digit_identifiers_at_exact_raw_offsets() {
        for (class, value, canonical) in [
            (
                "iban",
                "GB82 WEST １２３４ ５６９８ ７６５４ ３２",
                "GB82WEST12345698765432",
            ),
            (
                "credit_card",
                "４０１２ ８８８８ ８８８８ １８８１",
                "4012888888881881",
            ),
        ] {
            let text = format!("x {value}.");
            let findings = structural_findings(&text);
            assert_eq!(findings.len(), 1, "{class}: {findings:?}");
            assert_eq!(
                findings[0].class,
                PiiClass::custom(class).expect("valid custom class")
            );
            assert_eq!(findings[0].location, 2..2 + value.len(), "{class}");
            assert_eq!(findings[0].raw, value, "{class}");
            assert_eq!(findings[0].canonical, canonical, "{class}");
        }
    }

    #[test]
    fn restore_dlp_flags_a_card_that_touching_digits_push_past_luhn() {
        // The greedy digit run fails Luhn because a CVV, an expiry, a leading number or digits
        // joined on by normalization (fullwidth, a dropped ZWJ, a fullwidth hyphen) extend it.
        // The group-aligned retry still finds the card, at its exact raw offsets.
        for (text, card) in [
            ("Karte 4111 1111 1111 1111 123 (CVV)", "4111 1111 1111 1111"),
            ("Karte 4111 1111 1111 1111 12 28", "4111 1111 1111 1111"),
            ("Karte 4111 1111 1111 1111 １２３", "4111 1111 1111 1111"),
            (
                "Karte ４１１１ １１１１ １１１１ １１１１ １２３",
                "４１１１ １１１１ １１１１ １１１１",
            ),
            (
                "Karte 4111 1111 1111 1111\u{200D}123",
                "4111 1111 1111 1111",
            ),
            ("Karte 4111 1111 1111 1111１２３", "4111 1111 1111 1111"),
            ("Karte 4111 1111 1111 1111－123", "4111 1111 1111 1111"),
            (
                "Karte 4111\u{00A0}1111\u{00A0}1111\u{00A0}1111\u{00A0}123",
                "4111\u{00A0}1111\u{00A0}1111\u{00A0}1111",
            ),
            ("Nr 7 4111 1111 1111 1111", "4111 1111 1111 1111"),
        ] {
            let start = text.find(card).expect("fixture contains the card");
            let findings = structural_findings(text);
            assert_eq!(findings.len(), 1, "{text:?}: {findings:?}");
            assert_eq!(
                findings[0].class,
                PiiClass::custom("credit_card").expect("valid custom class"),
                "{text:?}"
            );
            assert_eq!(findings[0].location, start..start + card.len(), "{text:?}");
            assert_eq!(findings[0].raw, card, "{text:?}");
            assert_eq!(findings[0].canonical, "4111111111111111", "{text:?}");
        }

        // Precision: the retry never splits inside a group (plain ASCII digits run onto the card
        // give no group boundary), and it only accepts a sub-run in a card layout. Each amount
        // and timestamp below fails Luhn as a whole but holds a Luhn-valid 13- or 14-digit
        // group-aligned sub-run (`5 573 835 698 185`, `2018 10 21 06 23 06`).
        for benign in [
            "Karte 4111 1111 1111 1111123",
            "Montant : 5 573 835 698 185 105 €",
            "log 2018 10 21 06 23 06 560 ok",
        ] {
            let findings = structural_findings(benign);
            assert!(findings.is_empty(), "{benign:?}: {findings:?}");
        }
    }

    #[test]
    fn restore_dlp_flags_a_card_anywhere_in_a_longer_digit_run() {
        // REVIEW 652 round 2 F-A: the card sits past the first 19 digits of the
        // run, so the scan must look at the whole run, not only its first pattern-sized window.
        // F-B: every card layout, and the 19-digit card whose 16-digit prefix also passes Luhn
        // (the longest card wins).
        let mut failures = Vec::new();
        for (text, card, canonical) in [
            (
                "2024 4111 1111 1111 1111",
                "4111 1111 1111 1111",
                "4111111111111111",
            ),
            (
                "Order 5678 4111 1111 1111 1111 paid",
                "4111 1111 1111 1111",
                "4111111111111111",
            ),
            (
                "Nr 12345 4111 1111 1111 1111",
                "4111 1111 1111 1111",
                "4111111111111111",
            ),
            (
                "Ref 12 4111 1111 1111 1111 003 45 ok",
                "4111 1111 1111 1111 003",
                "4111111111111111003",
            ),
            (
                "Karte 4111 1111 1111 1111\u{200D}1234 ok",
                "4111 1111 1111 1111",
                "4111111111111111",
            ),
            (
                "Karte 4111 1111 1111 1111１２３４ ok",
                "4111 1111 1111 1111",
                "4111111111111111",
            ),
            (
                "Karte 4111111111111111 123",
                "4111111111111111",
                "4111111111111111",
            ),
            (
                "Amex 3782 822463 10005 1234",
                "3782 822463 10005",
                "378282246310005",
            ),
            (
                "Diners 3056 930902 5904 123",
                "3056 930902 5904",
                "30569309025904",
            ),
        ] {
            let start = text.find(card).expect("fixture contains the card");
            let findings = structural_findings(text);
            let whole_card = findings.len() == 1
                && findings[0].class == PiiClass::custom("credit_card").expect("valid class")
                && findings[0].location == (start..start + card.len())
                && findings[0].canonical == canonical;
            if !whole_card {
                failures.push(format!("{text:?}: {findings:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn restore_dlp_leaves_no_card_digit_unflagged_after_any_prefix() {
        // Every 1- to 4-digit number before a card, separated, glued by
        // a ZERO WIDTH JOINER, or glued in fullwidth. A prefix whose window passes Luhn by
        // chance must not leave any card digit outside the flagged span.
        let fullwidth = |text: &str| -> String {
            text.chars()
                .map(|ch| match ch {
                    '0'..='9' => char::from_u32(ch as u32 + 0xFEE0).expect("fullwidth"),
                    _ => ch,
                })
                .collect()
        };
        let card_class = PiiClass::custom("credit_card").expect("valid custom class");
        let mut cases = 0usize;
        let mut unflagged = Vec::new();
        let mut by_shape = std::collections::BTreeMap::<String, usize>::new();
        for width in 1..=4usize {
            for number in 0..10usize.pow(width as u32) {
                let digits = format!("{number:0width$}");
                for prefix in [
                    format!("{digits} "),
                    format!("{digits}\u{200D}"),
                    fullwidth(&digits),
                ] {
                    for card in [
                        "4111 1111 1111 1111",
                        "3782 822463 10005",
                        "3056 930902 5904",
                        "4111 1111 1111 1111 003",
                    ] {
                        cases += 1;
                        let text = format!("Karte {prefix}{card} ok");
                        let start = "Karte ".len() + prefix.len();
                        let findings = structural_findings(&text);
                        let raw_digit = card
                            .char_indices()
                            .filter(|(_, ch)| ch.is_ascii_digit())
                            .any(|(at, _)| {
                                !findings.iter().any(|finding| {
                                    finding.class == card_class
                                        && finding.location.contains(&(start + at))
                                })
                            });
                        if raw_digit {
                            let join = if prefix.ends_with(' ') {
                                "space"
                            } else if prefix.ends_with('\u{200D}') {
                                "zwj"
                            } else {
                                "fullwidth"
                            };
                            *by_shape.entry(format!("{card}/{join}")).or_default() += 1;
                            unflagged.push(text);
                        }
                    }
                }
            }
        }
        assert!(
            unflagged.is_empty(),
            "{} of {cases} prefixed cards left a digit unflagged ({by_shape:?}), e.g. {:?}",
            unflagged.len(),
            &unflagged[..unflagged.len().min(12)]
        );
    }

    #[test]
    fn restore_dlp_flags_a_luhn_valid_run_through_its_tail() {
        // REVIEW 658 F2: every 1- to 3-digit tail after a 4-4-4-4 card. Where the whole run
        // passes Luhn too, the 17- to 19-digit window and the card start on the same byte, and
        // the flagged span must reach the end of the tail.
        let luhn = |digits: &str| {
            let sum: u32 = digits
                .bytes()
                .rev()
                .enumerate()
                .map(|(index, byte)| {
                    let value = u32::from(byte - b'0') * if index % 2 == 1 { 2 } else { 1 };
                    if value > 9 {
                        value - 9
                    } else {
                        value
                    }
                })
                .sum();
            sum.is_multiple_of(10)
        };
        let card_class = PiiClass::custom("credit_card").expect("valid custom class");
        let card = "4111 1111 1111 1111";
        let mut whole_run_cards = 0usize;
        let mut unflagged = Vec::new();
        for width in 1..=3usize {
            for number in 0..10usize.pow(width as u32) {
                let tail = format!("{number:0width$}");
                let text = format!("Karte {card} {tail} ok");
                let start = "Karte ".len();
                let whole_run = luhn(&format!("4111111111111111{tail}"));
                whole_run_cards += usize::from(whole_run);
                let must_flag = if whole_run {
                    card.len() + 1 + tail.len()
                } else {
                    card.len()
                };
                let findings = structural_findings(&text);
                let raw_digit = text[start..start + must_flag]
                    .char_indices()
                    .filter(|(_, ch)| ch.is_ascii_digit())
                    .any(|(at, _)| {
                        !findings.iter().any(|finding| {
                            finding.class == card_class && finding.location.contains(&(start + at))
                        })
                    });
                if raw_digit {
                    unflagged.push(text);
                }
            }
        }
        assert!(whole_run_cards > 100, "{whole_run_cards}");
        assert!(
            unflagged.is_empty(),
            "{} runs left a digit unflagged, e.g. {:?}",
            unflagged.len(),
            &unflagged[..unflagged.len().min(12)]
        );
    }

    #[test]
    fn restore_dlp_hyphen_groups_keep_raw_offsets_and_aliases() {
        for separator in ['-', '\u{2011}'] {
            for (label, groups, compact) in [
                (
                    "iban",
                    &["GB82", "WEST", "1234", "5698", "7654", "32"][..],
                    "GB82WEST12345698765432",
                ),
                (
                    "iban",
                    &["GB83", "WEST", "1234", "5698", "7654", "32"][..],
                    "GB83WEST12345698765432",
                ),
                (
                    "iban",
                    &["NL82", "ABNA", "8266", "3896", "21"][..],
                    "NL82ABNA8266389621",
                ),
                (
                    "credit_card",
                    &["4012", "8888", "8888", "1881"][..],
                    "4012888888881881",
                ),
                ("phone", &["+44", "7700", "900123"][..], "+447700900123"),
            ] {
                let class = PiiClass::custom(label).unwrap();
                let value = groups.join(&separator.to_string());
                let prefix = "Überweisung: ";
                let input = format!("{prefix}{value}; end.");
                let fresh = Session::new(Scope::Ephemeral).unwrap();
                let events: Vec<_> = fresh
                    .restore_boundary_events(&input)
                    .into_iter()
                    .filter(|event| event.class == class)
                    .collect();
                assert_eq!(events.len(), 1, "{input:?}: {events:?}");
                assert_eq!(events[0].kind, RestoreEventKind::FreshPiiDetected);
                assert_eq!(events[0].location, prefix.len()..prefix.len() + value.len());
                assert_eq!(events[0].raw_sha256, raw_sha256(&value));

                let known = Session::new(Scope::Ephemeral).unwrap();
                known.tokenize(&class, compact).unwrap();
                let events: Vec<_> = known
                    .restore_boundary_events(&input)
                    .into_iter()
                    .filter(|event| event.class == class)
                    .collect();
                assert_eq!(events.len(), 1, "{input:?}: {events:?}");
                assert_eq!(
                    events[0].kind,
                    RestoreEventKind::ManifestBypass,
                    "{input:?}"
                );

                let original = Session::new(Scope::Ephemeral).unwrap();
                let token = original.tokenize(&class, &value).unwrap();
                assert_eq!(original.restore_strict_text(&token).unwrap(), value);
            }
        }
    }

    #[test]
    fn restore_dlp_hyphen_zero_country_keeps_explicit_international_values() {
        let phone = PiiClass::custom("phone").unwrap();
        for separator in ['-', '\u{2011}'] {
            let benign = ["+0", "1", "555", "0101"].join(&separator.to_string());
            let session = Session::new(Scope::Ephemeral).unwrap();
            assert!(
                session
                    .restore_boundary_events(&benign)
                    .iter()
                    .all(|event| event.class != phone),
                "{benign:?}"
            );

            let prefix = format!("Ref +0{separator}");
            let value = ["+44", "7700", "900123"].join(&separator.to_string());
            let events: Vec<_> = session
                .restore_boundary_events(&format!("{prefix}{value}"))
                .into_iter()
                .filter(|event| event.class == phone)
                .collect();
            assert_eq!(events.len(), 1, "{prefix}{value}: {events:?}");
            assert_eq!(events[0].kind, RestoreEventKind::FreshPiiDetected);
            assert_eq!(events[0].location, prefix.len()..prefix.len() + value.len());
        }
    }

    #[test]
    fn restore_dlp_zs_grouped_manifest_value_is_a_bypass_not_fresh_pii() {
        let iban = PiiClass::custom("iban").expect("valid custom class");
        let card = PiiClass::custom("credit_card").expect("valid custom class");
        let session = Session::new(Scope::Ephemeral).expect("session");
        session
            .tokenize(
                &iban,
                "GB82\u{00A0}WEST\u{00A0}1234\u{00A0}5698\u{00A0}7654\u{00A0}32",
            )
            .expect("iban token");
        session
            .tokenize(&card, "4012 8888 8888 1881")
            .expect("card token");

        let events = session.restore_boundary_events(
            "echo GB82 WEST 1234 5698 7654 32 and 4012\u{202F}8888\u{202F}8888\u{202F}1881",
        );

        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events
            .iter()
            .all(|event| event.kind == RestoreEventKind::ManifestBypass));
        assert_eq!(events[0].class, iban);
        assert_eq!(events[1].class, card);
    }

    #[test]
    fn restore_dlp_reports_cued_zero_pan_but_ignores_noncard_zero_runs() {
        for text in [
            "Card 0000000000000",
            "Card 00000000000000000000000000000000000000",
        ] {
            assert!(structural_findings(text).is_empty(), "{text}");
        }
        for text in ["Card 0000 0000 0000 0000", "Card 4111 1111 1111 1111"] {
            let findings = structural_findings(text);
            assert_eq!(findings.len(), 1, "{text}");
            assert_eq!(findings[0].class, PiiClass::custom("credit_card").unwrap());
        }
    }

    #[test]
    fn restore_dlp_keeps_invisible_boundaries_and_source_bytes() {
        for sep in [
            '\u{200b}',
            '\u{034f}',
            '\u{200f}',
            '\u{2067}',
            '\u{fe0f}',
            '\u{e0067}',
        ] {
            for value in [
                "4111111111111111",
                "GB82WEST12345698765432",
                "cedar@example.invalid",
                "+44 7700 900100",
            ] {
                for input in [format!("word{sep}{value};"), format!("{value}{sep}word;")] {
                    let findings = structural_findings(&input);
                    assert!(
                        findings.iter().any(|finding| finding.raw.contains(value)),
                        "{input:?}"
                    );
                    for finding in findings {
                        assert_eq!(finding.raw, input[finding.location.clone()]);
                    }
                }
            }
        }
    }

    #[test]
    fn restore_dlp_zs_separators_scan_exactly_like_an_ascii_space() {
        // Benign Zs-heavy text stays clean; accepted identifiers stay flagged. Each line is scanned
        // with ASCII spaces and with every Zs separator, and the findings must agree.
        let benign = [
            "Prix : 1 234 567,89 € TTC",
            "Budget 1 000 000,00 EUR pour 2026",
            "Ref 4012 8888 8888 1882 (checksum invalid)",
            "le 25 09 2026 à 12 h 30, version 1 2 3",
            "+44 7700 900",
        ];
        let flagged = [
            "pay GB82 WEST 1234 5698 7654 32 now",
            "GB82 WEST 1234 5698 7654 33 (mod-97 invalid)",
            "card 4012 8888 8888 1881 ok",
        ];
        for separator in RESTORE_DLP_ZS_SEPARATORS {
            for line in benign {
                let text = line.replace(' ', &separator.to_string());
                let findings = structural_findings(&text);
                assert!(
                    findings.is_empty(),
                    "U+{:04X} {line}: {findings:?}",
                    u32::from(separator)
                );
            }
            for line in flagged {
                let text = line.replace(' ', &separator.to_string());
                let ascii = structural_findings(line);
                let folded = structural_findings(&text);
                assert_eq!(ascii.len(), 1, "{line}");
                assert_eq!(
                    folded
                        .iter()
                        .map(|finding| (&finding.class, &finding.canonical))
                        .collect::<Vec<_>>(),
                    ascii
                        .iter()
                        .map(|finding| (&finding.class, &finding.canonical))
                        .collect::<Vec<_>>(),
                    "U+{:04X} {line}",
                    u32::from(separator)
                );
            }
        }
    }

    #[test]
    fn restore_matcher_generation_is_shared_by_live_snapshot_and_transaction() {
        RESTORE_MATCHER_BUILDS.with(|builds| builds.set(0));
        let builds = || RESTORE_MATCHER_BUILDS.with(std::cell::Cell::get);
        let session = Session::new(Scope::Ephemeral).unwrap();
        let mut transaction = session.begin_transaction();
        for index in 0..1000 {
            transaction
                .format_preserving_fake(&PiiClass::Name, &format!("Synthetic {index}"))
                .unwrap();
        }
        let token = transaction.tokens().into_iter().next().unwrap();
        let expected = transaction.restore_strict(&token).unwrap();
        let snapshot = transaction.commit().unwrap();
        for _ in 0..20 {
            assert_eq!(session.restore_strict_text(&token).unwrap(), expected);
        }
        let live_builds = builds();
        assert_eq!(live_builds, 1, "live generation builds once");
        // The proxy codec uses these exact committed-snapshot entry points.
        for _ in 0..20 {
            assert_eq!(
                snapshot
                    .restore_strict_decoded_text_with_provenance(&token)
                    .unwrap()
                    .text,
                expected
            );
        }
        let snapshot_builds = builds();
        let live_next = session
            .format_preserving_fake(&PiiClass::Name, "Synthetic live next")
            .unwrap();
        for _ in 0..20 {
            assert_eq!(
                session.restore_strict_text(&live_next).unwrap(),
                "Synthetic live next"
            );
        }
        let minted_builds = builds();
        eprintln!(
            "live/snapshot/mint build deltas: {:?}",
            [
                live_builds,
                snapshot_builds - live_builds,
                minted_builds - snapshot_builds
            ]
        );
        assert_eq!(
            [live_builds, snapshot_builds, minted_builds],
            [1, 1, 2],
            "snapshot shares the live generation's matcher; mint rebuilds once"
        );
        let mut transaction = session.begin_transaction();
        for _ in 0..20 {
            transaction.validate_token_shapes(&token).unwrap();
            assert_eq!(transaction.restore_strict_text(&token).unwrap(), expected);
        }
        assert_eq!(builds(), 2, "unchanged transaction shares the matcher");
        let next = transaction
            .format_preserving_fake(&PiiClass::Name, "Synthetic next")
            .unwrap();
        for _ in 0..20 {
            transaction.validate_token_shapes(&next).unwrap();
            assert_eq!(
                transaction.restore_strict_text(&next).unwrap(),
                "Synthetic next"
            );
        }
        assert_eq!(builds(), 3, "minting invalidates exactly once");
        let next_snapshot = transaction.commit().unwrap();
        for _ in 0..20 {
            assert_eq!(
                session.restore_strict_text(&next).unwrap(),
                "Synthetic next"
            );
            assert_eq!(
                next_snapshot.restore_strict_text(&next).unwrap(),
                "Synthetic next"
            );
            assert_eq!(snapshot.restore_strict_text(&token).unwrap(), expected);
            assert!(snapshot.restore_strict_text(&next).is_err());
        }
        assert_eq!(
            builds(),
            3,
            "commit retains validation's matcher; old snapshot stays cached"
        );
        let last = session
            .format_preserving_fake(&PiiClass::Name, "Synthetic last")
            .unwrap();
        for _ in 0..20 {
            assert_eq!(
                session.restore_strict_text(&last).unwrap(),
                "Synthetic last"
            );
        }
        assert_eq!(builds(), 4, "live mint causes one rebuild");
    }

    #[test]
    fn transaction_discard_then_commit_swaps_complete_state_and_shares_identity() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let initial_entries = session.snapshot_entries();
        let initial_state = session.state_snapshot();

        {
            let mut discarded = session.begin_transaction();
            discarded
                .tokenize(&PiiClass::Email, "alice@example.invalid")
                .expect("staged token");
        }
        assert_eq!(session.snapshot_entries(), initial_entries);
        assert!(Arc::ptr_eq(&initial_state, &session.state_snapshot()));

        let mut transaction = session.begin_transaction();
        assert!(Arc::ptr_eq(&session.identity, &transaction.identity));
        let token = transaction
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("staged token");
        assert_eq!(
            transaction.restore_strict(&token).expect("staged restore"),
            "alice@example.invalid"
        );
        let snapshot = transaction.commit().expect("commit");

        assert_eq!(
            session.restore_strict(&token).expect("live restore"),
            "alice@example.invalid"
        );
        assert_eq!(
            snapshot.restore_strict(&token).expect("snapshot restore"),
            "alice@example.invalid"
        );
        let snapshot_restored = snapshot
            .restore_strict_text_with_provenance(&format!("owner={token}"))
            .expect("snapshot provenance");
        assert_eq!(snapshot_restored.text, "owner=alice@example.invalid");
        assert_eq!(snapshot_restored.authorized_output_ranges.len(), 1);
        assert_eq!(
            snapshot_restored.authorized_output_ranges[0],
            "owner=".len().."owner=alice@example.invalid".len()
        );
        assert!(Arc::ptr_eq(&session.identity, &snapshot.identity));

        let restore_state = session.state_snapshot();
        let matcher = restore_state
            .restore_matcher_cache
            .matcher
            .get()
            .expect("initialized matcher")
            .as_ref()
            .expect("valid matcher")
            .as_ref()
            .expect("non-empty matcher");
        assert!(matcher.matcher.is_match(&token));
        let state = session.state_snapshot();
        assert_eq!(state.token_by_value.len(), state.value_by_token.len());
        for (key, mapped_token) in &state.token_by_value {
            assert_eq!(
                state.value_by_token.get(mapped_token),
                Some(&key.raw),
                "manifest directions must remain reciprocal"
            );
        }
        assert_eq!(state.next_by_class.get(&PiiClass::Email), Some(&1));
        assert!(Arc::ptr_eq(
            &state.restore_matcher_cache,
            &snapshot.state.restore_matcher_cache
        ));
        assert!(state.generation > 0);
    }

    /// Minting a value must not copy the session state (a copy
    /// per value made N values cost O(N^2)). Pointer identity proves the
    /// update happened in place while no reader held a snapshot.
    #[test]
    fn tokenize_updates_unshared_state_in_place() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let class = PiiClass::custom("postal_code").expect("class");
        let before = Arc::as_ptr(&session.state_snapshot());
        for code in 10_000..10_100 {
            session.tokenize(&class, &code.to_string()).expect("token");
        }
        let state = session.state_snapshot();
        assert_eq!(Arc::as_ptr(&state), before);
        assert_eq!(state.token_by_value.len(), 100);
        assert_eq!(state.generation, 100);
    }

    #[test]
    fn prepared_commit_drop_preserves_state_and_retry_publishes_once() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let mut transaction = session.begin_transaction();
        let token = transaction
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .unwrap();
        let before = session.snapshot_entries();
        let stale = session.begin_transaction();
        drop(transaction.prepare_commit().unwrap());
        assert_eq!(session.snapshot_entries(), before);
        let mut retry = session.begin_transaction();
        assert_eq!(
            retry
                .tokenize(&PiiClass::Email, "alice@example.invalid")
                .unwrap(),
            token
        );
        let snapshot = retry.prepare_commit().unwrap().commit();
        assert!(snapshot.contains_token(&token));
        assert_eq!(session.snapshot_entries().len(), before.len() + 1);
        assert!(matches!(
            stale.prepare_commit(),
            Err(SessionTransactionError::GenerationConflict)
        ));
    }

    #[test]
    fn tokenize_never_changes_a_snapshot_a_reader_holds() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let class = PiiClass::custom("postal_code").expect("class");
        let first = session.tokenize(&class, "10000").expect("token");
        let held = session.state_snapshot();
        let second = session.tokenize(&class, "10001").expect("token");
        session.record_evidence(None, &class, "10000", ManifestEvidence::Validated);

        assert!(held.value_by_token.contains_key(&first));
        assert!(!held.value_by_token.contains_key(&second));
        assert!(held.evidence_by_value.is_empty());
        assert_eq!(held.generation, 1);
        let live = session.state_snapshot();
        assert!(!Arc::ptr_eq(&held, &live));
        assert!(live.value_by_token.contains_key(&second));
        assert_eq!(live.evidence_by_value.len(), 1);
        assert_eq!(live.generation, 3);
    }

    #[test]
    fn generation_conflicts_never_publish_partial_transaction_state() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut transaction = session.begin_transaction();
        let staged = transaction
            .tokenize(&PiiClass::Name, "Dr. Schmidt")
            .expect("staged token");

        let live = session
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("live token");
        let before_conflict = session.snapshot_entries();
        let error = match transaction.commit() {
            Err(error) => error,
            Ok(_) => panic!("generation conflict must fail closed"),
        };

        assert_eq!(error, SessionTransactionError::GenerationConflict);
        assert_eq!(session.snapshot_entries(), before_conflict);
        assert!(session.contains_token(&live));
        assert!(!session.contains_token(&staged));
    }

    #[test]
    fn every_existing_session_mutation_route_conflicts_after_capture() {
        let session = Session::new(Scope::Ephemeral).expect("session");

        let transaction = session.begin_transaction();
        session
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("tokenize");
        assert!(matches!(
            transaction.commit(),
            Err(SessionTransactionError::GenerationConflict)
        ));

        let transaction = session.begin_transaction();
        session
            .tokenize_with_family("tool", &PiiClass::Name, "Dr. Schmidt")
            .expect("family tokenize");
        assert!(matches!(
            transaction.commit(),
            Err(SessionTransactionError::GenerationConflict)
        ));

        let transaction = session.begin_transaction();
        session
            .format_preserving_fake(&PiiClass::Location, "München")
            .expect("format preserving fake");
        assert!(matches!(
            transaction.commit(),
            Err(SessionTransactionError::GenerationConflict)
        ));
    }

    #[test]
    fn concurrent_existing_mutation_routes_serialize_or_conflict_without_partial_state() {
        #[derive(Clone, Copy)]
        enum MutationRoute {
            Tokenize,
            TokenizeWithFamily,
            FormatPreserving,
        }

        for route in [
            MutationRoute::Tokenize,
            MutationRoute::TokenizeWithFamily,
            MutationRoute::FormatPreserving,
        ] {
            let session = Session::new(Scope::Ephemeral).expect("session");
            let mut transaction = session.begin_transaction();
            let staged = transaction
                .tokenize(&PiiClass::Organization, "Synthetic Workshop")
                .expect("staged token");
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let mutator_barrier = Arc::clone(&barrier);

            let (commit_result, mutation) = std::thread::scope(|scope| {
                let mutator = scope.spawn(|| {
                    mutator_barrier.wait();
                    match route {
                        MutationRoute::Tokenize => session
                            .tokenize(&PiiClass::Email, "alice@example.invalid")
                            .expect("tokenize"),
                        MutationRoute::TokenizeWithFamily => session
                            .tokenize_with_family("tool", &PiiClass::Name, "Dr. Schmidt")
                            .expect("family tokenize"),
                        MutationRoute::FormatPreserving => session
                            .format_preserving_fake(&PiiClass::Location, "München")
                            .expect("format preserving fake"),
                    }
                });
                barrier.wait();
                let commit_result = transaction.commit();
                let mutation = mutator.join().expect("mutator join");
                (commit_result, mutation)
            });

            match commit_result {
                Ok(snapshot) => {
                    assert!(snapshot.contains_token(&staged));
                    assert!(session.contains_token(&staged));
                }
                Err(SessionTransactionError::GenerationConflict) => {
                    assert!(!session.contains_token(&staged));
                }
                Err(SessionTransactionError::CapacityExceeded) => {
                    panic!("unbounded transaction refused capacity")
                }
            }
            assert!(session.contains_token(&mutation));
        }
    }

    #[test]
    fn two_same_generation_commits_have_exactly_one_winner() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut left = session.begin_transaction();
        let mut right = session.begin_transaction();
        let left_token = left
            .tokenize(&PiiClass::Name, "Dr. Schmidt")
            .expect("left token");
        let right_token = right
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("right token");

        let (left_result, right_result) = std::thread::scope(|scope| {
            let left = scope.spawn(move || left.commit());
            let right = scope.spawn(move || right.commit());
            (
                left.join().expect("left join"),
                right.join().expect("right join"),
            )
        });

        assert_ne!(left_result.is_ok(), right_result.is_ok());
        assert_ne!(
            session.contains_token(&left_token),
            session.contains_token(&right_token)
        );
    }

    #[test]
    fn committed_snapshot_is_stable_after_later_live_mutation() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut transaction = session.begin_transaction();
        let first = transaction
            .tokenize(&PiiClass::Name, "Dr. Schmidt")
            .expect("first token");
        let snapshot = transaction.commit().expect("commit");

        let later = session
            .tokenize(&PiiClass::Email, "alice@example.invalid")
            .expect("later token");

        assert_eq!(
            snapshot.restore_strict(&first).expect("old restore"),
            "Dr. Schmidt"
        );
        assert!(snapshot.restore_strict(&later).is_err());
        assert_eq!(
            session.restore_strict(&later).expect("live restore"),
            "alice@example.invalid"
        );
    }

    #[test]
    fn restoration_provenance_uses_utf8_output_coordinates_and_coalesces_adjacency() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let name = session
            .tokenize(&PiiClass::Name, "Dr. Schmidt")
            .expect("name token");
        let location = session
            .tokenize(&PiiClass::Location, "München")
            .expect("location token");
        let input = format!("π/{name}{location};{name}");

        let restored = session
            .restore_strict_text_with_provenance(&input)
            .expect("restore with provenance");
        let first_start = "π/".len();
        let first_end = first_start + "Dr. SchmidtMünchen".len();
        let second_start = first_end + ";".len();

        assert_eq!(restored.text, "π/Dr. SchmidtMünchen;Dr. Schmidt");
        assert_eq!(
            restored.authorized_output_ranges,
            vec![
                first_start..first_end,
                second_start..second_start + "Dr. Schmidt".len()
            ]
        );

        assert!(session
            .restore_strict_text_with_provenance("prefix <deadbeef:Email_999> suffix")
            .is_err());
        assert!(session
            .restore_strict_text_with_provenance("prefix <Email_> suffix")
            .is_err());
        assert!(session
            .restore_strict_text_with_provenance("prefix <deadbeef:Email_1 suffix")
            .is_err());
        // Literal angle brackets beside a token are text outside its range.
        let bracketed = session
            .restore_strict_text_with_provenance(&format!("prefix <{name}> suffix"))
            .expect("angle neighbours restore");
        assert_eq!(bracketed.text, "prefix <Dr. Schmidt> suffix");
        let name_start = "prefix <".len();
        assert_eq!(
            bracketed.authorized_output_ranges,
            vec![name_start..name_start + "Dr. Schmidt".len()]
        );

        let other = Session::new(Scope::Ephemeral).expect("other session");
        let cross_session = other
            .tokenize(&PiiClass::Email, "bob@example.invalid")
            .expect("cross-session token");
        assert!(session
            .restore_strict_text_with_provenance(&cross_session)
            .is_err());
    }

    #[test]
    fn transaction_token_shape_validation_rejects_unknown_malformed_and_cross_session() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let mut transaction = session.begin_transaction();
        let ordinary = transaction
            .tokenize(&PiiClass::Name, "Dr. Schmidt")
            .expect("ordinary token");
        let format_preserving = transaction
            .format_preserving_fake(&PiiClass::Email, "alice@example.invalid")
            .expect("format-preserving token");

        transaction
            .validate_token_shapes(&format!("known {ordinary} and {format_preserving}"))
            .expect("known staged tokens");
        assert!(transaction.validate_token_shapes("trap <Email_1>").is_err());
        assert!(transaction
            .validate_token_shapes("trap email1@gaze-fake.invalid")
            .is_err());
        assert!(transaction
            .validate_token_shapes(&format!(
                "unknown <{}:Email_999>",
                transaction.session_hex()
            ))
            .is_err());
        assert!(transaction
            .validate_token_shapes(&format!(
                "unknown email999.{}@gaze-fake.invalid",
                transaction.session_hex()
            ))
            .is_err());
        // Literal angle brackets beside a known token are ordinary text.
        transaction
            .validate_token_shapes(&format!("<{ordinary}> <<{format_preserving}>>"))
            .expect("angle neighbours of known tokens");
        assert!(transaction
            .validate_token_shapes(&format!("<<{}:Email_999>>", transaction.session_hex()))
            .is_err());
        assert!(transaction
            .validate_token_shapes("malformed <deadbeef:Email_>")
            .is_err());

        let other = Session::new(Scope::Ephemeral).expect("other session");
        let cross_ordinary = other
            .tokenize(&PiiClass::Location, "München")
            .expect("cross ordinary");
        let cross_format = other
            .format_preserving_fake(&PiiClass::Name, "Synthetic Colleague")
            .expect("cross format-preserving");
        assert!(transaction.validate_token_shapes(&cross_ordinary).is_err());
        assert!(transaction.validate_token_shapes(&cross_format).is_err());
    }

    #[test]
    fn transaction_token_shape_validation_rejects_degenerate_shadow_shape_before_mapping() {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let transaction = session.begin_transaction();
        let would_be_fake = format!("{}:name_1", transaction.session_hex());

        assert!(transaction.validate_token_shapes(&would_be_fake).is_err());
        assert!(transaction.tokens().is_empty());
        assert!(session.tokens().is_empty());
    }
}

#[cfg(test)]
mod bounded_request_restore_tests {
    use super::*;

    #[test]
    fn repeated_large_mapping_checks_exact_expansion_before_output() {
        let session = Session::new(Scope::Conversation("bounded-test".into())).unwrap();
        let raw = "x".repeat(64 * 1024);
        let token = session.tokenize(&PiiClass::Name, &raw).unwrap();
        let request = token.repeat(16);
        let before_export = session.export().unwrap().into_bytes();
        let before_generation = session.state.read().unwrap().generation;
        let before_tokens = session.tokens();
        let frozen = session.begin_transaction();
        assert_eq!(
            frozen.restore_strict_text_bounded(&request, 1024 * 1024 - 1),
            Err(BoundedRestoreError::CapExceeded)
        );
        assert_eq!(
            frozen
                .restore_strict_text_bounded(&request, 1024 * 1024)
                .unwrap(),
            raw.repeat(16)
        );
        assert_eq!(
            frozen.restore_strict_text_bounded(&token.repeat(10000), 1024),
            Err(BoundedRestoreError::CapExceeded)
        );
        drop(frozen);
        assert_eq!(session.tokens(), before_tokens);
        assert_eq!(session.state.read().unwrap().generation, before_generation);
        let after_export = session.export().unwrap().into_bytes();
        Session::import(SensitiveSnapshot(before_export.clone())).unwrap();
        Session::import(SensitiveSnapshot(after_export.clone())).unwrap();
        assert_eq!(&after_export[..33], &before_export[..33]);
        let mut before_payload: serde_json::Value =
            serde_json::from_slice(&before_export[97..]).unwrap();
        let mut after_payload: serde_json::Value =
            serde_json::from_slice(&after_export[97..]).unwrap();
        // Export timestamps and their signatures may change across a second boundary.
        for payload in [&mut before_payload, &mut after_payload] {
            assert!(payload["issued_at"].as_u64().is_some());
            payload.as_object_mut().unwrap().remove("issued_at");
        }
        assert_eq!(after_payload, before_payload);
    }

    #[test]
    fn frozen_bounded_restore_is_read_only_atomic_and_single_pass() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let token = session
            .tokenize(&PiiClass::Name, "a<00000000:Name_1>b")
            .unwrap();
        let before = session.snapshot_entries();
        let generation = session.state.read().unwrap().generation;
        let frozen = session.begin_transaction();
        assert_eq!(
            frozen.restore_strict_text_bounded(&token, 100).unwrap(),
            "a<00000000:Name_1>b"
        );
        assert_eq!(
            frozen.restore_strict_text_bounded("plain", 5).unwrap(),
            "plain"
        );
        assert_eq!(
            frozen.restore_strict_text_bounded("plain", 4),
            Err(BoundedRestoreError::CapExceeded)
        );
        drop(frozen);
        assert_eq!(session.snapshot_entries(), before);
        assert_eq!(session.state.read().unwrap().generation, generation);
        let frozen = session.begin_transaction();
        let later = session.tokenize(&PiiClass::Name, "later").unwrap();
        let error = frozen
            .restore_strict_text_bounded(&format!("{token}{later}"), 100)
            .unwrap_err();
        assert_eq!(error, BoundedRestoreError::UnknownToken);
        assert!(!format!("{error:?} {error}").contains(&later));
    }
}

#[cfg(test)]
mod repeat_query_purity_tests {
    use super::*;

    #[test]
    fn repeat_query_preserves_entries_evidence_and_matcher_cache() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        session
            .tokenize(&PiiClass::Name, "Maria Schneider")
            .unwrap();
        session.record_evidence(
            None,
            &PiiClass::Name,
            "Maria Schneider",
            ManifestEvidence::Anchored,
        );
        let mut tx = session.begin_transaction();
        let entries = tx.snapshot_entries();
        let evidence = tx.staged.evidence_by_value.clone();
        let pipeline = crate::Pipeline::builder()
            .rule(crate::DefaultRule::new(crate::Action::Tokenize))
            .build()
            .unwrap();
        assert!(tx.staged.sweep_matcher_cache.is_none());
        assert!(!pipeline
            .staged_rule_repeat_candidates(&tx, "maria schneider")
            .unwrap()
            .is_empty());
        assert!(pipeline
            .verify_staged_rule_coverage(&tx, "maria schneider", 1024)
            .is_err());
        assert!(
            tx.staged.sweep_matcher_cache.is_none(),
            "query installed a matcher cache"
        );
        let cache = tx.sweep_matcher().unwrap().unwrap();
        pipeline
            .staged_rule_repeat_candidates(&tx, "maria schneider")
            .unwrap();
        assert!(Arc::ptr_eq(
            tx.staged.sweep_matcher_cache.as_ref().unwrap(),
            &cache
        ));
        assert_eq!(tx.snapshot_entries(), entries);
        assert_eq!(tx.staged.evidence_by_value, evidence);
    }
    #[test]
    fn staged_manifest_budget_refuses_before_mapping_growth_and_commit() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let mut transaction = session.begin_transaction();
        transaction.set_manifest_byte_limit(1024).unwrap();
        assert!(matches!(
            transaction.tokenize(&PiiClass::Name, "Synthetic Exampleton"),
            Err(Error::SessionCapacity)
        ));
        assert!(transaction.snapshot_entries().is_empty());
        assert!(matches!(
            transaction.commit(),
            Err(SessionTransactionError::CapacityExceeded)
        ));
        assert!(session.snapshot_entries().is_empty());
    }

    #[test]
    fn cached_matcher_charges_do_not_revisit_allocations_on_queries_or_mints() {
        use crate::sweep::SWEEP_ALLOCATION_RECOMPUTES;

        let session = Session::new(Scope::Ephemeral).unwrap();
        let mut transaction = session.begin_transaction();
        transaction
            .set_manifest_byte_limit(32 * 1024 * 1024)
            .unwrap();
        let class = PiiClass::Custom("synthetic_identifier".into());
        for index in 0..1024 {
            let raw = format!("synthetic-record-{index}");
            transaction.tokenize(&class, &raw).unwrap();
            transaction.record_evidence(None, &class, &raw, ManifestEvidence::Pattern);
        }
        SWEEP_ALLOCATION_RECOMPUTES.with(|count| count.set(0));
        RESTORE_ALLOCATION_RECOMPUTES.with(|count| count.set(0));
        transaction.sweep_matcher().unwrap().unwrap();
        let entry = transaction.snapshot_entries().remove(0);
        locate_restore_tokens(&transaction.staged, &entry.token).unwrap();
        assert_eq!(SWEEP_ALLOCATION_RECOMPUTES.with(|count| count.get()), 1);
        assert_eq!(RESTORE_ALLOCATION_RECOMPUTES.with(|count| count.get()), 1);
        let charge = transaction.manifest_allocation_bytes();
        for _ in 0..128 {
            assert_eq!(transaction.manifest_allocation_bytes(), charge);
            locate_restore_tokens(&transaction.staged, &entry.token).unwrap();
        }
        for index in 1024..1152 {
            transaction
                .tokenize(&class, &format!("synthetic-record-{index}"))
                .unwrap();
        }
        assert_eq!(SWEEP_ALLOCATION_RECOMPUTES.with(|count| count.get()), 1);
        assert_eq!(RESTORE_ALLOCATION_RECOMPUTES.with(|count| count.get()), 1);
        assert_eq!(
            transaction.manifest_allocation_bytes(),
            manifest_allocation_bytes(&transaction.staged)
        );
    }

    #[test]
    fn bounded_manifest_charges_grow_incrementally_and_repeats_use_hash_lookups() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let mut transaction = session.begin_transaction();
        MANIFEST_FULL_RECOMPUTES.with(|count| count.set(0));
        transaction
            .set_manifest_byte_limit(32 * 1024 * 1024)
            .unwrap();
        let class = PiiClass::Custom("synthetic_identifier".into());
        for index in 0..1024 {
            let raw = format!(r"synthetic-record-\u0030-{index}");
            let spelling = if index % 4 < 2 {
                SourceSpelling::JsonEscaped
            } else {
                SourceSpelling::Plain
            };
            let token = if index % 2 == 0 {
                transaction
                    .tokenize_spelled("synthetic", &class, &raw, spelling)
                    .unwrap()
            } else {
                transaction
                    .format_preserving_fake_spelled(&class, &raw, spelling)
                    .unwrap()
            };
            assert_eq!(transaction.source_spelling(&token), Some(spelling));
            let recomputes = MANIFEST_FULL_RECOMPUTES.with(|count| count.get());
            assert_eq!(
                transaction.manifest_allocation_bytes(),
                manifest_allocation_bytes(&transaction.staged),
                "mapping {index}"
            );
            MANIFEST_FULL_RECOMPUTES.with(|count| count.set(recomputes));
            transaction.record_evidence(
                Some(if index % 2 == 0 {
                    "synthetic"
                } else {
                    DEFAULT_COUNTER_FAMILY
                }),
                &class,
                &raw,
                ManifestEvidence::Pattern,
            );
        }
        assert!(MANIFEST_FULL_RECOMPUTES.with(|count| count.get()) < 40);
        assert_eq!(
            transaction.manifest_allocation_bytes(),
            manifest_allocation_bytes(&transaction.staged)
        );
        transaction.sweep_matcher().unwrap();
        assert_eq!(
            transaction.manifest_allocation_bytes(),
            manifest_allocation_bytes(&transaction.staged)
        );
        let recomputes = MANIFEST_FULL_RECOMPUTES.with(|count| count.get());
        TOKEN_KEY_HASHES.with(|count| count.set(0));
        for index in 0..1024 {
            let family = if index % 2 == 0 {
                "synthetic"
            } else {
                DEFAULT_COUNTER_FAMILY
            };
            transaction
                .reserve_mapping(family, &class, &format!(r"synthetic-record-\u0030-{index}"))
                .unwrap();
        }
        assert_eq!(TOKEN_KEY_HASHES.with(|count| count.get()), 1024);
        TOKEN_KEY_HASHES.with(|count| count.set(0));
        for index in 0..1024 {
            let family = if index % 2 == 0 {
                "synthetic"
            } else {
                DEFAULT_COUNTER_FAMILY
            };
            transaction.record_evidence(
                Some(family),
                &class,
                &format!(r"synthetic-record-\u0030-{index}"),
                ManifestEvidence::Pattern,
            );
        }
        assert_eq!(TOKEN_KEY_HASHES.with(|count| count.get()), 4096);
        for index in 0..1024 {
            let family = if index % 2 == 0 {
                "synthetic"
            } else {
                DEFAULT_COUNTER_FAMILY
            };
            let raw = format!(r"synthetic-record-\u0030-{index}");
            transaction
                .tokenize_with_family(family, &class, &raw)
                .unwrap();
            transaction.record_evidence(Some(family), &class, &raw, ManifestEvidence::Pattern);
        }
        assert_eq!(
            MANIFEST_FULL_RECOMPUTES.with(|count| count.get()),
            recomputes
        );
        transaction.commit().unwrap();
        assert_eq!(
            MANIFEST_FULL_RECOMPUTES.with(|count| count.get()),
            recomputes + 1
        );
        assert_eq!(session.snapshot_entries().len(), 1024);
    }

    #[test]
    fn bounded_manifest_existing_mapping_needs_no_growth_reservation() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let token = session
            .tokenize(&PiiClass::Name, "Synthetic Exampleton")
            .unwrap();
        let mut transaction = session.begin_transaction();
        transaction
            .set_manifest_byte_limit(transaction.manifest_allocation_bytes())
            .unwrap();
        assert_eq!(
            transaction
                .tokenize(&PiiClass::Name, "Synthetic Exampleton")
                .unwrap(),
            token
        );
        transaction.commit().unwrap();
    }

    #[test]
    fn semantic_stamp_tracks_evidence_promotions_without_minting_and_ignores_noops() {
        let session = Session::new(Scope::Ephemeral).unwrap();
        let mut transaction = session.begin_transaction();
        let initial = transaction.semantic_revision();
        let token = transaction
            .tokenize(&PiiClass::Name, "Synthetic Exampleton")
            .unwrap();
        assert!(transaction.semantic_revision() > initial);
        transaction.record_evidence(
            None,
            &PiiClass::Name,
            "Synthetic Exampleton",
            ManifestEvidence::Learned,
        );
        let learned = transaction.semantic_revision();
        transaction.record_evidence(
            None,
            &PiiClass::Name,
            "Synthetic Exampleton",
            ManifestEvidence::Pattern,
        );
        assert!(transaction.semantic_revision() > learned);
        assert_eq!(
            transaction
                .tokenize(&PiiClass::Name, "Synthetic Exampleton")
                .unwrap(),
            token
        );
        let stable = transaction.semantic_revision();
        transaction.record_evidence(
            None,
            &PiiClass::Name,
            "Synthetic Exampleton",
            ManifestEvidence::Pattern,
        );
        transaction.record_evidence(
            None,
            &PiiClass::Name,
            "Synthetic Exampleton",
            ManifestEvidence::Learned,
        );
        assert_eq!(transaction.semantic_revision(), stable);
        transaction.commit().unwrap();
        assert_eq!(session.begin_transaction().semantic_revision(), stable);
    }
    #[test]
    fn deterministic_transaction_sweep_has_stable_equal_span_family_order() {
        for _ in 0..64 {
            let session = Session::new(Scope::Ephemeral).unwrap();
            let class = PiiClass::Custom("class_alpha".into());
            let mut transaction = session.begin_transaction();
            for family in ["omega", "alpha"] {
                transaction
                    .tokenize_with_family(family, &class, "ZXQ7-4832")
                    .unwrap();
                transaction.record_evidence(
                    Some(family),
                    &class,
                    "ZXQ7-4832",
                    ManifestEvidence::Pattern,
                );
            }
            transaction.enable_deterministic_sweep();
            let hits = crate::sweep::select(
                transaction
                    .sweep_matcher()
                    .unwrap()
                    .unwrap()
                    .find("ZXQ7-4832"),
            );
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].family, "alpha");
        }
    }
}
