//! Error and deny taxonomy.
//!
//! `DenyReason` is `#[non_exhaustive]`: callers should keep wildcard match arms.
//! Every deny is typed and audited;
//! the agent-facing surface must never reveal which variant fired (no oracle).

use serde::{Deserialize, Serialize};

/// Owner-side construction/configuration error (policy load, session, key material).
/// Distinct from [`DenyReason`], which is the per-request authorization outcome.
///
/// `#[non_exhaustive]`: treat an unknown variant as a refusal and ingest nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BridgeError {
    /// Policy/registry/key configuration problem.
    Policy(String),
    /// Underlying gaze session error.
    Session(String),
    /// The safety-net fallback refused a residual it could not tokenize, so nothing was
    /// ingested. Carries only the closed reason, never text.
    SafetyNetFallback(gaze::FallbackReason),
    /// A confirmed value could not be tokenized safely, so nothing was ingested. Carries only
    /// the closed reason, never text.
    Untransformable(gaze::UntransformableReason),
    /// The safety net failed, so nothing was ingested.
    SafetyNet(gaze::SafetyNetError),
    /// Strict ingest without resolution: the safety net still reported this many residual
    /// suspects, so nothing was ingested.
    SafetyNetSuspects {
        /// Number of residual suspects the safety net reported.
        count: usize,
    },
}

/// Why a bridge request or handle execution was denied. All paths fail closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum DenyReason {
    /// Source token is not a well-formed gaze token.
    MalformedToken,
    /// Token is well-formed but absent from the active session manifest.
    UnknownToken,
    /// Principal tenant/workspace does not match the request or target domain.
    TenantOrWorkspaceMismatch,
    /// Target domain is not registered.
    DomainNotFound,
    /// Principal lacks a role the domain allows.
    PrincipalNotAllowed,
    /// Entity class is not bridgeable into the target domain.
    ClassNotAllowed,
    /// No allow rule matched (default-deny).
    NoMatchingAllowRule,
    /// Cross-domain search attempted without elevated, mutually-allowing policy.
    CrossDomainDenied,
    /// SearchHandle is past its expiry tick.
    ExpiredHandle,
    /// SearchHandle nonce was already consumed (replay).
    ReplayedHandle,
    /// Handle's entity_ref domain does not match its target domain.
    HandleDomainMismatch,
    /// Requested entity_ref does not match the entity_ref the handle was minted for.
    EntityRefMismatch,
    /// Session is bound to a different principal than the requester.
    SessionPrincipalMismatch,
    /// Domain forbids returning snippets.
    SnippetsDisabled,
    /// Response translation could not map all index aliases to session tokens.
    TranslatorFailed,
}
