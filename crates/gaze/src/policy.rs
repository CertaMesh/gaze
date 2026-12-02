use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::Deserialize;
use thiserror::Error;

use crate::{
    Action, CollisionMembership, LocaleTag, PiiClass, RulepackDict, SafetyTier,
    RESERVED_BUNDLED_FAMILIES,
};

pub const DEFAULT_NER_THRESHOLD: f32 = 0.3;

/// `major.minor` prefix of the policy schema versions this build accepts.
///
/// A policy.toml `schema_version` (or the [`DEFAULT_POLICY_SCHEMA_VERSION`]
/// soft default applied when the field is omitted) must start with this string.
/// Anything else fails closed at load with
/// [`PolicyError::PolicySchemaUnsupported`], so operators upgrading the binary
/// learn about a contract break instead of silently mis-loading the policy.
///
/// Mirrors the rulepack-side `SUPPORTED_SCHEMA_MAJOR_MINOR` in
/// [`crate::rulepack`].
pub const SUPPORTED_POLICY_SCHEMA_MAJOR_MINOR: &str = "0.1.";

/// Schema version stamped on policy.toml documents that omit the field.
///
/// Existing 0.6.x / 0.7.x policies were written before `schema_version` was
/// introduced; soft-defaulting them to `"0.1.0"` keeps the loader backward
/// compatible. New policies should declare `schema_version = "0.1.0"`
/// explicitly so future migrations can be detected.
pub const DEFAULT_POLICY_SCHEMA_VERSION: &str = "0.1.0";

/// Loaded redaction policy from a TOML configuration file.
///
/// Defines which rulepacks activate, which recognizers are enabled, and the locale chain.
/// Load with [`Policy::load`] for library use or [`Policy::load_for_cli`] for CLI hosts.
/// Both signatures take `&std::path::Path`.
///
/// Production deployments **must** use a policy -- the no-policy builder path is for
/// development smoke-testing only and has an unauditable detection posture.
///
/// See `docs/reference/policy.md` in the repository for the full TOML schema reference.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Policy {
    /// Explicit beta header values allowed by the Anthropic proxy.
    pub proxy: ProxyPolicy,
    pub session: SessionPolicy,
    pub detectors: Vec<DetectorSpec>,
    pub dictionaries: Vec<RulepackDict>,
    pub rules: Vec<RuleSpec>,
    pub ner: Option<NerPolicy>,
    /// Optional local date-of-birth judge. Absent means disabled.
    pub dob_judge: Option<DobJudgePolicy>,
    /// `[address_blocks] enabled = true`: grow protection from an address
    /// winner over the unit, box, state and post-office words beside it.
    /// Absent means disabled; `gaze setup` enables it.
    pub address_blocks: bool,
    pub rulepacks: RulepackPolicy,
    pub locale: Option<Vec<LocaleTag>>,
    /// Safety-net selection and settings from `[safety_net]`.
    pub safety_net: SafetyNetBackendsPolicy,
    /// Typed protection-outcome dispositions from `[outcomes]`.
    pub outcomes: OutcomesPolicy,
    /// Declared policy schema version (e.g. `"0.1.0"`).
    ///
    /// Populated from policy.toml's top-level `schema_version` field. Loader
    /// requires the `major.minor` prefix to match
    /// [`SUPPORTED_POLICY_SCHEMA_MAJOR_MINOR`]; documents that omit the field
    /// soft-default to [`DEFAULT_POLICY_SCHEMA_VERSION`] for backward
    /// compatibility with policies written before v0.7.2.
    pub schema_version: String,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            proxy: ProxyPolicy::default(),
            session: SessionPolicy::default(),
            detectors: Vec::new(),
            dictionaries: Vec::new(),
            rules: Vec::new(),
            ner: None,
            dob_judge: None,
            address_blocks: false,
            rulepacks: RulepackPolicy::default(),
            locale: None,
            safety_net: SafetyNetBackendsPolicy::default(),
            outcomes: OutcomesPolicy::default(),
            schema_version: DEFAULT_POLICY_SCHEMA_VERSION.to_string(),
        }
    }
}

/// Provider protocol options; these never bypass request inspection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyPolicy {
    #[serde(default)]
    pub anthropic_betas: Vec<String>,
    /// Tools whose call arguments the proxy restores. Every other tool's arguments keep
    /// their tokens.
    #[serde(default)]
    pub restore_tools: Vec<String>,
}

/// `[outcomes]`: what happens to typed protection outcomes.
///
/// Confirmed-untransformable outcomes are deliberately absent: every enforcing boundary
/// refuses them, so the table rejects a `confirmed_untransformable` key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct OutcomesPolicy {
    /// Disposition for a possibly sensitive value. No recognizer produces one yet.
    #[serde(default)]
    pub possibly_sensitive: PossiblySensitiveDisposition,
}

/// `[outcomes] possibly_sensitive`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PossiblySensitiveDisposition {
    /// Substitute the value reversibly, like a confirmed match.
    #[default]
    Protect,
    /// Fail closed with an untransformable-style refusal.
    Refuse,
    /// Leave the value in place and record the outcome in the audit log.
    PassAudited,
}

/// `[safety_net.*]` tables.
#[derive(Debug, Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct SafetyNetBackendsPolicy {
    /// Active safety net. An absent table and `backend = "none"` are equivalent.
    pub backend: SafetyNetPolicyBackend,
    /// `[safety_net.nym]`: the Nym-small allowlist and per-label thresholds, validated at load.
    /// `None` when the table is absent (the backend then uses its op-B default).
    pub nym: Option<gaze_types::nym::NymOperatingPoint>,
    /// Optional bundle location used when Nym is active.
    pub nym_model_dir: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SafetyNetPolicyBackend {
    #[default]
    None,
    Nym,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SessionPolicy {
    pub scope: SessionScope,
    pub ttl_secs: Option<u64>,
}

impl Default for SessionPolicy {
    fn default() -> Self {
        Self {
            scope: SessionScope::Ephemeral,
            ttl_secs: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionScope {
    Ephemeral,
    Conversation,
    Persistent,
}

impl SessionScope {
    pub fn parse(value: &str) -> Result<Self, PolicyError> {
        match value {
            "ephemeral" => Ok(SessionScope::Ephemeral),
            "conversation" => Ok(SessionScope::Conversation),
            "persistent" => Ok(SessionScope::Persistent),
            other => Err(PolicyError::SessionScopeUnknown {
                value: other.to_string(),
            }),
        }
    }
}

impl FromStr for SessionScope {
    type Err = PolicyError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DetectorSpec {
    pub kind: DetectorKind,
    pub name: String,
    pub pattern: Option<String>,
    pub class: PiiClass,
    pub dictionary_name: Option<String>,
    pub case_sensitive: bool,
    pub token_family: String,
    pub collision: Option<CollisionMembership>,
    pub safety_tier: SafetyTier,
}

impl Default for DetectorSpec {
    fn default() -> Self {
        Self {
            kind: DetectorKind::Regex,
            name: String::new(),
            pattern: None,
            class: PiiClass::Email,
            dictionary_name: None,
            case_sensitive: false,
            token_family: "counter".to_string(),
            collision: None,
            safety_tier: SafetyTier::OptIn,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DetectorKind {
    Regex,
    Dictionary,
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct NerPolicy {
    pub model_dir: Option<PathBuf>,
    pub locale: Option<String>,
    pub threshold: f32,
}

/// `[dob_judge]`: local GLiNER scoring of rule-found, unclaimed dates.
#[derive(Debug, Clone, PartialEq)]
pub struct DobJudgePolicy {
    pub model_dir: PathBuf,
    pub threshold: f32,
}

impl Default for NerPolicy {
    fn default() -> Self {
        Self {
            model_dir: None,
            locale: None,
            threshold: DEFAULT_NER_THRESHOLD,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct RulepackPolicy {
    pub bundled: Vec<String>,
    pub paths: Vec<PathBuf>,
    pub auto_activate_locale_gated: bool,
}

impl RulepackPolicy {
    /// Default bundle selection when a policy or CLI run does not specify one.
    pub fn default_bundled() -> Vec<String> {
        vec!["core".to_string()]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RuleSpec {
    Class { class: PiiClass, action: Action },
    Column { column: String, action: Action },
    Default { action: Action },
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PolicyError {
    #[error("failed to parse policy.toml: {0}")]
    TomlParse(#[source] toml::de::Error),
    #[error("failed to read policy file: {0}")]
    Io(#[source] std::io::Error),
    /// A policy input (the policy itself or a `terms_file`) exists but this account may not read
    /// it. `gaze setup` writes the policy owner-only (0600), so a service account other than the
    /// one that ran setup hits this.
    #[error("{}", permission_denied_message(.path))]
    ReadPermissionDenied {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("unknown pii class: {0}")]
    UnknownClass(String),
    #[error("invalid regex for detector '{name}': {source}")]
    BadRegex {
        name: String,
        #[source]
        source: regex::Error,
    },
    #[error(
        "regex detector '{name}' shadows Gaze token shape sample '{shadowed_shape}' with pattern '{pattern}'"
    )]
    TokenShapeShadow {
        name: String,
        pattern: String,
        shadowed_shape: String,
    },
    #[error("invalid dictionary detector '{name}': {reason}")]
    BadDictionary { name: String, reason: String },
    #[error("session.ttl_secs is required when session.scope = \"persistent\"")]
    MissingTtl,
    #[error("invalid session.ttl_secs: {0}")]
    BadTtl(String),
    #[error("policy must define at least one rule")]
    NoRules,
    #[error("policy must define at least one detector")]
    NoDetectors,
    #[error(
        "legacy [[detector]] is unsupported in v0.4; migrate to [[policy.custom_recognizers]]: {0}"
    )]
    LegacyDetectorUnsupported(&'static str),
    #[error("ner load error: {0}")]
    NerLoad(String),
    #[error("ner.threshold must be between 0.0 and 1.0 inclusive, got {value}")]
    NerThresholdOutOfRange { value: f32 },
    #[error("[dob_judge].enabled requires model_dir")]
    DobJudgeModelDirMissing,
    #[error("[dob_judge].threshold must be greater than 0.0 and less than 1.0, got {value}")]
    DobJudgeThresholdOutOfRange { value: f32 },
    #[error("disabled [dob_judge] must not specify model_dir or threshold")]
    DobJudgeDisabledSettings,
    #[error("session.scope must be one of ephemeral, conversation, persistent, got {value}")]
    SessionScopeUnknown { value: String },
    #[error("ner.locale must be a BCP47 locale tag, got {value}")]
    NerLocaleUnsupported { value: String },
    #[error("unknown bundled rulepack: {value}")]
    BundledRulepackUnknown { value: String },
    #[error("unknown locale bucket: {name}")]
    UnknownLocaleBucket { name: String },
    #[error("reserved collision family '{family}' cannot be used by policy custom recognizers")]
    ReservedCollisionFamily { family: String },
    #[error("invalid collision metadata for custom recognizer '{name}': {reason}")]
    InvalidCollisionMetadata { name: String, reason: String },
    #[error("{0}")]
    UnsupportedRuleKind(String),
    #[error("invalid [safety_net.nym]: {0}")]
    SafetyNetNym(#[source] gaze_types::nym::NymConfigError),
    #[error("unsupported [safety_net].backend '{value}'; openai-filter is command-line only in this release")]
    SafetyNetBackendUnknown { value: String },
    #[error("[safety_net.nym].threshold requires labels")]
    SafetyNetNymThresholdWithoutLabels,
    #[error("unsupported policy schema_version {found}; supported {supported}")]
    PolicySchemaUnsupported {
        found: String,
        supported: &'static str,
    },
}

impl Policy {
    pub fn load(path: &Path) -> Result<Policy, PolicyError> {
        let raw = read_policy_input(path).map_err(|err| err.into_policy_error(path))?;
        let raw: RawPolicy = toml::from_str(&raw).map_err(PolicyError::TomlParse)?;
        raw.try_into()
    }

    pub fn load_for_cli(path: &Path) -> Result<Policy, PolicyError> {
        let policy = Self::load(path)?;
        if policy
            .rules
            .iter()
            .any(|rule| matches!(rule, RuleSpec::Column { .. }))
        {
            return Err(PolicyError::UnsupportedRuleKind(
                "column rules not supported in CLI mode".to_string(),
            ));
        }
        Ok(policy)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    #[serde(default)]
    proxy: ProxyPolicy,
    #[serde(default = "default_raw_schema_version")]
    schema_version: String,
    session: RawSessionPolicy,
    #[serde(rename = "detector", default)]
    detectors: Vec<RawDetectorSpec>,
    #[serde(rename = "rule", default)]
    rules: Vec<RawRuleSpec>,
    #[serde(default)]
    ner: Option<RawNerPolicy>,
    #[serde(default)]
    dob_judge: Option<RawDobJudgePolicy>,
    #[serde(default)]
    address_blocks: Option<RawAddressBlocksPolicy>,
    #[serde(default)]
    locale: Option<RawLocalePolicy>,
    #[serde(default)]
    policy: Option<RawPolicyTables>,
    #[serde(default)]
    safety_net: Option<RawSafetyNetTables>,
    #[serde(default)]
    outcomes: OutcomesPolicy,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSafetyNetTables {
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    nym: Option<RawNymPolicy>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNymPolicy {
    #[serde(default)]
    labels: Option<Vec<String>>,
    #[serde(default)]
    threshold: std::collections::BTreeMap<String, f32>,
    #[serde(default)]
    model_dir: Option<std::path::PathBuf>,
}

fn default_raw_schema_version() -> String {
    DEFAULT_POLICY_SCHEMA_VERSION.to_string()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSessionPolicy {
    scope: String,
    ttl_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDetectorSpec {
    kind: String,
    name: String,
    pattern: Option<String>,
    class: String,
    dictionary: Option<String>,
    #[serde(default)]
    terms: Vec<String>,
    terms_file: Option<String>,
    terms_from_context: Option<String>,
    #[serde(default)]
    case_sensitive: bool,
    token_family: Option<String>,
    #[serde(default)]
    collision: Option<crate::rulepack::RawCollisionSpec>,
    #[serde(default)]
    safety_tier: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNerPolicy {
    model_dir: Option<String>,
    locale: Option<String>,
    #[serde(default)]
    threshold: Option<f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAddressBlocksPolicy {
    enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDobJudgePolicy {
    #[serde(default)]
    enabled: bool,
    model_dir: Option<String>,
    threshold: Option<f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLocalePolicy {
    #[serde(default)]
    active: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicyTables {
    #[serde(default)]
    rulepacks: Option<RawRulepackPolicy>,
    #[serde(default)]
    custom_recognizers: Vec<RawDetectorSpec>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRulepackPolicy {
    #[serde(default = "RulepackPolicy::default_bundled")]
    bundled: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRuleSpec {
    kind: String,
    class: Option<String>,
    column: Option<String>,
    action: String,
}

impl TryFrom<RawPolicy> for Policy {
    type Error = PolicyError;

    fn try_from(raw: RawPolicy) -> Result<Self, Self::Error> {
        if !raw
            .schema_version
            .starts_with(SUPPORTED_POLICY_SCHEMA_MAJOR_MINOR)
        {
            return Err(PolicyError::PolicySchemaUnsupported {
                found: raw.schema_version,
                supported: SUPPORTED_POLICY_SCHEMA_MAJOR_MINOR,
            });
        }
        let schema_version = raw.schema_version;
        let session = parse_session(raw.session)?;

        if !raw.detectors.is_empty() {
            return Err(PolicyError::LegacyDetectorUnsupported(
                "https://github.com/CertaMesh/gaze/blob/main/docs/reference/policy.md#migrating-detector",
            ));
        }

        let policy_tables = raw.policy.unwrap_or_default();
        let RawPolicyTables {
            rulepacks: raw_rulepacks,
            custom_recognizers,
        } = policy_tables;

        let ner = raw.ner.map(parse_ner).transpose()?;
        let dob_judge = raw.dob_judge.map(parse_dob_judge).transpose()?.flatten();
        let address_blocks = raw.address_blocks.is_some_and(|section| section.enabled);
        let mut detectors = Vec::with_capacity(custom_recognizers.len());
        let mut dictionaries = Vec::new();
        for detector in custom_recognizers {
            let (detector, dictionary) = parse_detector(detector)?;
            if let Some(dictionary) = dictionary {
                dictionaries.push(dictionary);
            }
            detectors.push(detector);
        }
        let rulepacks = raw_rulepacks
            .map(parse_rulepack_policy)
            .transpose()?
            .unwrap_or_else(|| RulepackPolicy {
                bundled: RulepackPolicy::default_bundled(),
                paths: Vec::new(),
                auto_activate_locale_gated: false,
            });

        if detectors.is_empty() && rulepacks.bundled.is_empty() && rulepacks.paths.is_empty() {
            return Err(PolicyError::NoDetectors);
        }

        let mut rules = Vec::with_capacity(raw.rules.len());
        for rule in raw.rules {
            rules.push(parse_rule(rule)?);
        }
        if rules.is_empty() {
            return Err(PolicyError::NoRules);
        }

        let locale = raw.locale.map(parse_locale_policy).transpose()?.flatten();
        let safety_net = match raw.safety_net {
            None => SafetyNetBackendsPolicy::default(),
            Some(tables) => {
                let backend = match tables.backend.as_deref().unwrap_or("none") {
                    "none" => SafetyNetPolicyBackend::None,
                    "nym" => SafetyNetPolicyBackend::Nym,
                    value => {
                        return Err(PolicyError::SafetyNetBackendUnknown {
                            value: value.into(),
                        })
                    }
                };
                let nym_model_dir = tables.nym.as_ref().and_then(|nym| nym.model_dir.clone());
                let nym = tables
                    .nym
                    .map(|nym| match nym.labels {
                        Some(labels) => {
                            gaze_types::nym::NymOperatingPoint::from_labels_and_thresholds(
                                &labels,
                                &nym.threshold,
                            )
                            .map_err(PolicyError::SafetyNetNym)
                        }
                        None if nym.threshold.is_empty() => {
                            Ok(gaze_types::nym::NymOperatingPoint::default())
                        }
                        None => Err(PolicyError::SafetyNetNymThresholdWithoutLabels),
                    })
                    .transpose()?;
                SafetyNetBackendsPolicy {
                    backend,
                    nym,
                    nym_model_dir,
                }
            }
        };

        Ok(Self {
            proxy: raw.proxy,
            session,
            detectors,
            dictionaries,
            rules,
            ner,
            dob_judge,
            address_blocks,
            rulepacks,
            locale,
            safety_net,
            outcomes: raw.outcomes,
            schema_version,
        })
    }
}

fn parse_session(raw: RawSessionPolicy) -> Result<SessionPolicy, PolicyError> {
    let scope = SessionScope::parse(&raw.scope)?;

    match scope {
        SessionScope::Persistent => match raw.ttl_secs {
            Some(0) => Err(PolicyError::BadTtl(
                "session.ttl_secs must be greater than zero".to_string(),
            )),
            Some(ttl_secs) => Ok(SessionPolicy {
                scope,
                ttl_secs: Some(ttl_secs),
            }),
            None => Err(PolicyError::MissingTtl),
        },
        _ => {
            if raw.ttl_secs == Some(0) {
                return Err(PolicyError::BadTtl(
                    "session.ttl_secs must be greater than zero".to_string(),
                ));
            }
            Ok(SessionPolicy {
                scope,
                ttl_secs: raw.ttl_secs,
            })
        }
    }
}

fn parse_detector(
    raw: RawDetectorSpec,
) -> Result<(DetectorSpec, Option<RulepackDict>), PolicyError> {
    let class = parse_class(&raw.class)?;
    let collision = parse_detector_collision(&raw)?;
    let safety_tier = parse_custom_safety_tier(raw.safety_tier.as_deref())?;
    match raw.kind.as_str() {
        "regex" => parse_regex_detector(raw, class, collision, safety_tier),
        "dictionary" => parse_dictionary_detector(raw, class, collision, safety_tier),
        other => Ok((
            DetectorSpec {
                kind: DetectorKind::Unknown(other.to_string()),
                name: raw.name,
                pattern: raw.pattern,
                class,
                dictionary_name: None,
                case_sensitive: raw.case_sensitive,
                token_family: raw.token_family.unwrap_or_else(|| "counter".to_string()),
                collision,
                safety_tier,
            },
            None,
        )),
    }
}

fn parse_detector_collision(
    raw: &RawDetectorSpec,
) -> Result<Option<CollisionMembership>, PolicyError> {
    let Some(collision) = raw.collision.clone() else {
        return Ok(None);
    };
    if RESERVED_BUNDLED_FAMILIES
        .iter()
        .any(|family| *family == collision.family)
    {
        return Err(PolicyError::ReservedCollisionFamily {
            family: collision.family,
        });
    }
    crate::rulepack::parse_collision_membership(&raw.name, collision)
        .map(Some)
        .map_err(|err| PolicyError::InvalidCollisionMetadata {
            name: raw.name.clone(),
            reason: err.to_string(),
        })
}

fn parse_regex_detector(
    raw: RawDetectorSpec,
    class: PiiClass,
    collision: Option<CollisionMembership>,
    safety_tier: SafetyTier,
) -> Result<(DetectorSpec, Option<RulepackDict>), PolicyError> {
    let pattern = raw.pattern.ok_or_else(|| PolicyError::BadDictionary {
        name: raw.name.clone(),
        reason: "regex recognizers require pattern".to_string(),
    })?;
    let compiled = regex::Regex::new(&pattern).map_err(|source| PolicyError::BadRegex {
        name: raw.name.clone(),
        source,
    })?;
    crate::token_shape::reject_if_shadows_token_shape(&compiled, &raw.name).map_err(|shadow| {
        PolicyError::TokenShapeShadow {
            name: shadow.recognizer_id,
            pattern: shadow.offending_pattern,
            shadowed_shape: shadow.shadowed_shape,
        }
    })?;

    Ok((
        DetectorSpec {
            kind: DetectorKind::Regex,
            name: raw.name,
            pattern: Some(pattern),
            class,
            dictionary_name: None,
            case_sensitive: false,
            token_family: raw.token_family.unwrap_or_else(|| "counter".to_string()),
            collision,
            safety_tier,
        },
        None,
    ))
}

fn parse_dictionary_detector(
    raw: RawDetectorSpec,
    class: PiiClass,
    collision: Option<CollisionMembership>,
    safety_tier: SafetyTier,
) -> Result<(DetectorSpec, Option<RulepackDict>), PolicyError> {
    if raw.pattern.is_some() {
        return Err(PolicyError::BadDictionary {
            name: raw.name,
            reason: "dictionary recognizers must not set pattern".to_string(),
        });
    }

    let dictionary_name = raw
        .terms_from_context
        .clone()
        .or(raw.dictionary.clone())
        .unwrap_or_else(|| raw.name.clone());
    let mut terms = raw.terms;
    if let Some(path) = raw.terms_file {
        let path = expand_home(path)?;
        let file = read_policy_input(&path).map_err(|err| err.into_policy_error(&path))?;
        terms.extend(
            file.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(str::to_string),
        );
    }

    let dictionary = if raw.terms_from_context.is_some() {
        if !terms.is_empty() {
            return Err(PolicyError::BadDictionary {
                name: raw.name.clone(),
                reason: "terms_from_context cannot be combined with terms or terms_file"
                    .to_string(),
            });
        }
        None
    } else {
        if terms.is_empty() {
            return Err(PolicyError::BadDictionary {
                name: raw.name.clone(),
                reason: "dictionary recognizers require terms, terms_file, or terms_from_context"
                    .to_string(),
            });
        }
        if !raw.case_sensitive && terms.iter().any(|term| !term.is_ascii()) {
            return Err(PolicyError::BadDictionary {
                name: raw.name.clone(),
                reason:
                    "unicode dictionary insensitive matching unsupported in v0.4.0, use case_sensitive = true"
                        .to_string(),
            });
        }
        Some(RulepackDict::new(
            dictionary_name.clone(),
            terms,
            raw.case_sensitive,
        ))
    };

    Ok((
        DetectorSpec {
            kind: DetectorKind::Dictionary,
            name: raw.name,
            pattern: None,
            class,
            dictionary_name: Some(dictionary_name),
            case_sensitive: raw.case_sensitive,
            token_family: raw.token_family.unwrap_or_else(|| "counter".to_string()),
            collision,
            safety_tier,
        },
        dictionary,
    ))
}

fn parse_custom_safety_tier(raw: Option<&str>) -> Result<SafetyTier, PolicyError> {
    raw.map(SafetyTier::parse)
        .transpose()
        .map_err(|err| PolicyError::BadTtl(err.to_string()))
        .map(|tier| tier.unwrap_or(SafetyTier::OptIn))
}

fn parse_rule(raw: RawRuleSpec) -> Result<RuleSpec, PolicyError> {
    let action = parse_action(&raw.action)?;
    match raw.kind.as_str() {
        "class" => {
            let class = raw
                .class
                .ok_or_else(|| PolicyError::UnknownClass("missing rule.class".to_string()))?;
            Ok(RuleSpec::Class {
                class: parse_class(&class)?,
                action,
            })
        }
        "column" => Ok(RuleSpec::Column {
            column: raw
                .column
                .ok_or_else(|| PolicyError::BadTtl("missing rule.column".to_string()))?,
            action,
        }),
        "default" => Ok(RuleSpec::Default { action }),
        other => Err(PolicyError::BadTtl(format!("unknown rule.kind '{other}'"))),
    }
}

fn parse_ner(raw: RawNerPolicy) -> Result<NerPolicy, PolicyError> {
    let threshold = raw.threshold.unwrap_or(DEFAULT_NER_THRESHOLD);
    if !(0.0..=1.0).contains(&threshold) {
        return Err(PolicyError::NerThresholdOutOfRange { value: threshold });
    }
    if let Some(locale) = &raw.locale {
        validate_ner_locale(locale)?;
    }
    Ok(NerPolicy {
        model_dir: raw.model_dir.map(expand_home).transpose()?,
        locale: raw.locale,
        threshold,
    })
}

fn parse_dob_judge(raw: RawDobJudgePolicy) -> Result<Option<DobJudgePolicy>, PolicyError> {
    if !raw.enabled {
        if raw.model_dir.is_some() || raw.threshold.is_some() {
            return Err(PolicyError::DobJudgeDisabledSettings);
        }
        return Ok(None);
    }
    let model_dir = raw.model_dir.ok_or(PolicyError::DobJudgeModelDirMissing)?;
    let threshold = raw.threshold.unwrap_or(0.5);
    if !threshold.is_finite() || threshold <= 0.0 || threshold >= 1.0 {
        return Err(PolicyError::DobJudgeThresholdOutOfRange { value: threshold });
    }
    Ok(Some(DobJudgePolicy {
        model_dir: expand_home(model_dir)?,
        threshold,
    }))
}

pub fn validate_ner_locale(locale: &str) -> Result<(), PolicyError> {
    LocaleTag::parse(locale)
        .map(|_| ())
        .map_err(|_| PolicyError::NerLocaleUnsupported {
            value: locale.to_string(),
        })
}

fn parse_locale_policy(raw: RawLocalePolicy) -> Result<Option<Vec<LocaleTag>>, PolicyError> {
    if raw.active.is_empty() {
        return Ok(None);
    }
    raw.active
        .into_iter()
        .map(|locale| {
            LocaleTag::parse(&locale)
                .map_err(|_| PolicyError::BadTtl(format!("unsupported locale tag '{locale}'")))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

fn parse_rulepack_policy(raw: RawRulepackPolicy) -> Result<RulepackPolicy, PolicyError> {
    let (bundled, auto_activate_locale_gated) = normalize_bundled_rulepacks(raw.bundled);
    Ok(RulepackPolicy {
        bundled,
        paths: raw
            .paths
            .into_iter()
            .map(expand_home)
            .collect::<Result<_, _>>()?,
        auto_activate_locale_gated,
    })
}

fn normalize_bundled_rulepacks(raw: Vec<String>) -> (Vec<String>, bool) {
    let mut bundled = Vec::with_capacity(raw.len());
    let mut auto_activate_locale_gated = false;
    for bundle in raw {
        if bundle == "core-extended" {
            auto_activate_locale_gated = true;
            tracing::warn!(
                "`core-extended` bundled rulepack is deprecated since v0.8.0; use `core` with an explicit locale"
            );
            if !bundled.iter().any(|existing| existing == "core") {
                bundled.push("core".to_string());
            }
        } else if !bundled.iter().any(|existing| existing == &bundle) {
            bundled.push(bundle);
        }
    }
    (bundled, auto_activate_locale_gated)
}

fn expand_home(path: String) -> Result<PathBuf, PolicyError> {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = env::var("HOME")
            .map_err(|_| PolicyError::BadTtl("HOME is not set for ~/ expansion".to_string()))?;
        Ok(PathBuf::from(home).join(rest))
    } else {
        Ok(PathBuf::from(path))
    }
}

/// Why a policy-side input file (policy, `terms_file`, rulepack path) could not be read.
/// Permission denial is split off so each caller can name the file and the fix.
pub(crate) enum PolicyInputError {
    PermissionDenied(std::io::Error),
    Io(std::io::Error),
}

impl PolicyInputError {
    fn into_policy_error(self, path: &Path) -> PolicyError {
        match self {
            Self::PermissionDenied(source) => PolicyError::ReadPermissionDenied {
                path: path.to_path_buf(),
                source,
            },
            Self::Io(source) => PolicyError::Io(source),
        }
    }
}

pub(crate) fn read_policy_input(path: &Path) -> Result<String, PolicyInputError> {
    fs::read_to_string(path).map_err(|source| {
        if source.kind() == std::io::ErrorKind::PermissionDenied {
            PolicyInputError::PermissionDenied(source)
        } else {
            PolicyInputError::Io(source)
        }
    })
}

/// The shared permission-denied text for policy inputs and rulepack paths.
pub(crate) fn permission_denied_message(path: &Path) -> String {
    let quoted = shell_quote(&path.display().to_string());
    format!(
        "cannot read `{}`: permission denied. `gaze setup` writes the policy owner-only (mode 0600). Grant the account that runs gaze read access, for example `chown <service-user> {quoted}` or `chgrp <service-group> {quoted} && chmod 0640 {quoted}`",
        path.display()
    )
}

/// POSIX single-quote quoting, so a suggested command survives spaces and quotes in the path.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn parse_class(input: &str) -> Result<PiiClass, PolicyError> {
    PiiClass::from_policy_name(input).ok_or_else(|| PolicyError::UnknownClass(input.to_string()))
}

fn parse_action(input: &str) -> Result<Action, PolicyError> {
    match input {
        "tokenize" => Ok(Action::Tokenize),
        "redact" => Ok(Action::Redact),
        "format_preserve" => Ok(Action::FormatPreserve),
        "generalize" => Ok(Action::Generalize),
        "preserve" => Ok(Action::Preserve),
        other => Err(PolicyError::BadTtl(format!(
            "unknown rule.action '{other}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn proxy_beta_policy_is_explicit_and_rejects_unknown_options() {
        let raw: super::RawPolicy = toml::from_str(
            r#"
[session]
scope = "ephemeral"
[proxy]
anthropic_betas = ["claude-code-20250219", "effort-2025-11-24"]
restore_tools = ["save_contact"]
[[rule]]
kind = "default"
action = "tokenize"
"#,
        )
        .unwrap();
        let policy = super::Policy::try_from(raw).unwrap();
        assert_eq!(
            policy.proxy.anthropic_betas,
            ["claude-code-20250219", "effort-2025-11-24"]
        );
        assert_eq!(policy.proxy.restore_tools, ["save_contact"]);
        assert!(toml::from_str::<super::RawPolicy>(
            r#"
[session]
scope = "ephemeral"
[proxy]
allow_all_betas = true
"#
        )
        .is_err());
    }

    /// Root reads a mode-000 file, so a permission-denied test proves nothing there.
    #[cfg(unix)]
    fn running_as_root() -> bool {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    #[cfg(unix)]
    fn write_unreadable(path: &Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt;

        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    }

    #[cfg(unix)]
    fn assert_names_file_and_fix(message: &str, path: &Path) {
        let quoted = format!("'{}'", path.display());
        assert!(
            message.contains(&format!("`{}`", path.display())),
            "{message}"
        );
        assert!(message.contains("owner-only (mode 0600)"), "{message}");
        assert!(
            message.contains(&format!("chown <service-user> {quoted}")),
            "{message}"
        );
        assert!(
            message.contains(&format!("chmod 0640 {quoted}")),
            "{message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_policy_names_the_file_and_the_permission_fix() {
        if running_as_root() {
            return;
        }
        let dir = tempdir().unwrap();
        let path = dir.path().join("gaze.toml");
        write_unreadable(
            &path,
            "[[rule]]\nkind = \"default\"\naction = \"tokenize\"\n",
        );

        let err = Policy::load(&path).expect_err("an unreadable policy must fail closed");

        assert!(
            matches!(&err, PolicyError::ReadPermissionDenied { path: reported, .. } if reported == &path),
            "{err:?}"
        );
        assert_names_file_and_fix(&err.to_string(), &path);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_terms_file_names_the_file_and_the_permission_fix() {
        if running_as_root() {
            return;
        }
        let dir = tempdir().unwrap();
        let terms = dir.path().join("terms.txt");
        write_unreadable(&terms, "Song A\n");
        let path = dir.path().join("gaze.toml");
        fs::write(
            &path,
            format!(
                "[session]\nscope = \"ephemeral\"\n\n[[policy.custom_recognizers]]\nkind = \"dictionary\"\nname = \"songs\"\nclass = \"custom:song\"\nterms_file = \"{}\"\n\n[[rule]]\nkind = \"default\"\naction = \"tokenize\"\n",
                terms.display()
            ),
        )
        .unwrap();

        let err = Policy::load(&path).expect_err("an unreadable terms_file must fail closed");

        assert!(
            matches!(&err, PolicyError::ReadPermissionDenied { path: reported, .. } if reported == &terms),
            "{err:?}"
        );
        assert_names_file_and_fix(&err.to_string(), &terms);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_rulepack_path_names_the_file_and_the_permission_fix() {
        if running_as_root() {
            return;
        }
        let dir = tempdir().unwrap();
        let path = dir.path().join("tenant-rulepack.toml");
        write_unreadable(&path, "schema_version = \"1\"\n");

        let err = crate::Rulepack::load(crate::RulepackSource::Path(path.clone()))
            .expect_err("an unreadable rulepack must fail closed");

        assert!(
            matches!(&err, crate::RulepackError::ReadPermissionDenied { path: reported, .. } if reported == &path),
            "{err:?}"
        );
        assert_names_file_and_fix(&err.to_string(), &path);
    }

    #[test]
    fn suggested_commands_quote_the_path() {
        let message = permission_denied_message(Path::new("/srv/it's here/gaze.toml"));
        assert!(
            message.contains("chown <service-user> '/srv/it'\\''s here/gaze.toml'"),
            "{message}"
        );
    }

    #[test]
    fn missing_policy_stays_a_plain_io_error() {
        let dir = tempdir().unwrap();
        let err = Policy::load(&dir.path().join("absent.toml")).unwrap_err();
        assert!(matches!(err, PolicyError::Io(_)), "{err:?}");
    }

    #[test]
    fn omitted_bundled_key_keeps_core_but_explicit_empty_disables_it() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("policy.toml");
        for (table, expected) in [
            ("", vec!["core"]),
            (
                "[policy.rulepacks]\npaths = [\"custom.toml\"]",
                vec!["core"],
            ),
            (
                "[policy.rulepacks]\nbundled = []\npaths = [\"custom.toml\"]",
                vec![],
            ),
        ] {
            fs::write(
                &path,
                format!(
                    "[session]\nscope = \"persistent\"\nttl_secs = 86400\n\n{table}\n\n[[rule]]\nkind = \"default\"\naction = \"tokenize\"\n"
                ),
            )
            .unwrap();
            assert_eq!(Policy::load(&path).unwrap().rulepacks.bundled, expected);
        }
    }

    #[test]
    fn bundled_family_policy_classes_preserve_the_family_namespace() {
        for family in RESERVED_BUNDLED_FAMILIES {
            let policy_name = format!("custom:family:{family}");
            assert_eq!(
                parse_class(&policy_name)
                    .expect("family policy class")
                    .to_canonical_str(),
                policy_name
            );
        }
    }

    const NYM_POLICY_BASE: &str = r#"
[session]
scope = "ephemeral"

[[rule]]
kind = "default"
action = "tokenize"
"#;

    fn nym_policy(table: &str) -> Result<Policy, PolicyError> {
        let raw: RawPolicy = toml::from_str(&format!("{NYM_POLICY_BASE}\n{table}"))
            .map_err(PolicyError::TomlParse)?;
        Policy::try_from(raw)
    }

    #[test]
    fn outcomes_default_to_protect_and_reject_unknown_keys() {
        let protect = PossiblySensitiveDisposition::Protect;
        assert_eq!(nym_policy("").unwrap().outcomes.possibly_sensitive, protect);
        assert_eq!(
            nym_policy("[outcomes]\n")
                .unwrap()
                .outcomes
                .possibly_sensitive,
            protect
        );
        for (value, expected) in [
            ("protect", protect),
            ("refuse", PossiblySensitiveDisposition::Refuse),
            ("pass_audited", PossiblySensitiveDisposition::PassAudited),
        ] {
            let policy = nym_policy(&format!("[outcomes]\npossibly_sensitive = \"{value}\"\n"));
            assert_eq!(policy.unwrap().outcomes.possibly_sensitive, expected);
        }
        for table in [
            "[outcomes]\npossibly_sensitive = \"pass\"\n",
            "[outcomes]\npossibly_sensitive = \"Protect\"\n",
            "[outcomes]\npossibly_sensitive = true\n",
            "[outcomes]\nconfirmed_untransformable = \"pass_audited\"\n",
        ] {
            assert!(
                matches!(nym_policy(table), Err(PolicyError::TomlParse(_))),
                "{table}"
            );
        }
    }

    #[test]
    fn address_blocks_are_opt_in_and_closed() {
        assert!(!nym_policy("").unwrap().address_blocks);
        assert!(
            !nym_policy("[address_blocks]\nenabled = false\n")
                .unwrap()
                .address_blocks
        );
        assert!(
            nym_policy("[address_blocks]\nenabled = true\n")
                .unwrap()
                .address_blocks
        );
        assert!(nym_policy("[address_blocks]\n").is_err());
        assert!(nym_policy("[address_blocks]\nenabled = true\nwords = []\n").is_err());
    }

    #[test]
    fn dob_judge_is_opt_in_and_requires_a_bundle_path() {
        assert!(nym_policy("").unwrap().dob_judge.is_none());
        assert!(nym_policy("[dob_judge]\nenabled = false\n")
            .unwrap()
            .dob_judge
            .is_none());
        let enabled = nym_policy(
            "[dob_judge]\nenabled = true\nmodel_dir = \"/tmp/synthetic-gliner\"\nthreshold = 0.5\n",
        )
        .unwrap()
        .dob_judge
        .unwrap();
        assert_eq!(enabled.model_dir, PathBuf::from("/tmp/synthetic-gliner"));
        assert_eq!(enabled.threshold, 0.5);
        assert!(matches!(
            nym_policy("[dob_judge]\nenabled = true\n"),
            Err(PolicyError::DobJudgeModelDirMissing)
        ));
        assert!(matches!(
            nym_policy("[dob_judge]\nenabled = true\nmodel_dir = \"/tmp/x\"\nthreshold = 1.1\n"),
            Err(PolicyError::DobJudgeThresholdOutOfRange { .. })
        ));
        for threshold in ["0.0", "1.0"] {
            let policy = format!(
                "[dob_judge]\nenabled = true\nmodel_dir = \"/tmp/x\"\nthreshold = {threshold}\n"
            );
            assert!(matches!(
                nym_policy(&policy),
                Err(PolicyError::DobJudgeThresholdOutOfRange { .. })
            ));
        }
        assert!(matches!(
            nym_policy("[dob_judge]\nmodel_dir = \"/tmp/x\"\n"),
            Err(PolicyError::DobJudgeDisabledSettings)
        ));
    }

    #[test]
    fn safety_net_nym_table_is_optional_and_validated_at_load() {
        assert_eq!(nym_policy("").unwrap().safety_net.nym, None);

        let policy = nym_policy(
            "[safety_net.nym]\nlabels = [\"LICENSE_PLATE\", \"ZIP_CODE\"]\nthreshold = { LICENSE_PLATE = 0.5, ZIP_CODE = 0.8 }\n",
        )
        .unwrap();
        let op = policy.safety_net.nym.expect("nym table");
        assert_eq!(
            op.iter().collect::<Vec<_>>(),
            vec![
                (gaze_types::nym::NymLabel::LicensePlate, 0.5),
                (gaze_types::nym::NymLabel::ZipCode, 0.8)
            ]
        );

        for (table, expected) in [
            (
                "[safety_net.nym]\nlabels = [\"PLATE\"]\nthreshold = { PLATE = 0.5 }\n",
                "unknown nym label `PLATE`",
            ),
            (
                "[safety_net.nym]\nlabels = [\"CITY\"]\nthreshold = { CITY = 0.5 }\n",
                "nym label `CITY` has no gaze class",
            ),
            (
                "[safety_net.nym]\nlabels = [\"USERNAME\"]\n",
                "nym label `USERNAME` is enabled without a threshold",
            ),
            (
                "[safety_net.nym]\nlabels = [\"USERNAME\"]\nthreshold = { USERNAME = 1.5 }\n",
                "must be in (0, 1]",
            ),
        ] {
            let error = nym_policy(table).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
        assert!(matches!(
            nym_policy("[safety_net.nym]\nlabels = []\nmodel = \"x\"\n"),
            Err(PolicyError::TomlParse(_))
        ));
    }

    #[test]
    fn nym_person_name_thresholds_can_be_overridden_without_activation() {
        let policy = nym_policy(
            "[safety_net.nym]\nlabels = [\"GIVEN_NAME\", \"SURNAME\"]\nthreshold = { GIVEN_NAME = 0.7, SURNAME = 0.99 }\n",
        )
        .unwrap();
        assert_eq!(policy.safety_net.backend, SafetyNetPolicyBackend::None);
        let op = policy.safety_net.nym.unwrap();
        assert_eq!(
            op.iter().collect::<Vec<_>>(),
            vec![
                (gaze_types::nym::NymLabel::GivenName, 0.7),
                (gaze_types::nym::NymLabel::Surname, 0.99),
            ]
        );
    }

    #[test]
    fn safety_net_backend_selects_nym_and_none_at_load() {
        let active = nym_policy(
            "[safety_net]\nbackend = \"nym\"\n[safety_net.nym]\nmodel_dir = \"/tmp/nym-bundle\"\n",
        )
        .unwrap();
        assert_eq!(active.safety_net.backend, SafetyNetPolicyBackend::Nym);
        assert_eq!(
            active.safety_net.nym_model_dir.as_deref(),
            Some(std::path::Path::new("/tmp/nym-bundle"))
        );
        assert_eq!(
            active.safety_net.nym,
            Some(gaze_types::nym::NymOperatingPoint::default())
        );
        assert_eq!(
            nym_policy("[safety_net]\nbackend = \"none\"\n")
                .unwrap()
                .safety_net
                .backend,
            SafetyNetPolicyBackend::None
        );
        assert_eq!(
            nym_policy("").unwrap().safety_net.backend,
            SafetyNetPolicyBackend::None
        );
    }

    #[test]
    fn policy_rejects_openai_filter_backend_at_load() {
        let err = nym_policy("[safety_net]\nbackend = \"openai-filter\"\n").unwrap_err();
        assert!(matches!(err, PolicyError::SafetyNetBackendUnknown { .. }));
        assert!(err.to_string().contains("command-line only"));
    }

    /// The Kiji DistilBERT net was removed: a policy that still configures it is refused at load
    /// with a typed error naming the table, never silently ignored.
    #[test]
    fn removed_kiji_safety_net_table_is_rejected_at_load() {
        let error = nym_policy("[safety_net.kiji]\nlocales = [\"de-DE\"]\n").unwrap_err();
        assert!(matches!(error, PolicyError::TomlParse(_)), "{error:?}");
        assert!(error.to_string().contains("kiji"), "{error}");
    }

    #[test]
    fn loads_policy_and_expands_home() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("policy.toml");
        fs::write(
            &path,
            r#"
[session]
scope = "persistent"
ttl_secs = 86400

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = 'alice@example\.invalid'
class = "email"

[ner]
model_dir = "~/.cache/gaze/model"
locale = "de"
threshold = 0.4

[[rule]]
kind = "class"
class = "email"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
        )
        .unwrap();

        let old_home = env::var_os("HOME");
        env::set_var("HOME", "/tmp/gaze-home");
        let policy = Policy::load(&path).unwrap();
        match old_home {
            Some(value) => env::set_var("HOME", value),
            None => env::remove_var("HOME"),
        }

        assert_eq!(policy.session.scope, SessionScope::Persistent);
        assert_eq!(policy.session.ttl_secs, Some(86400));
        assert_eq!(policy.detectors.len(), 1);
        assert_eq!(policy.rules.len(), 2);
        let ner = policy.ner.unwrap();
        assert_eq!(
            ner.model_dir,
            Some(PathBuf::from("/tmp/gaze-home/.cache/gaze/model"))
        );
        assert_eq!(ner.threshold, 0.4);
    }

    #[test]
    fn rejects_ner_threshold_out_of_range() {
        let raw = r#"
[session]
scope = "ephemeral"

[ner]
threshold = 1.1

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = ".+"
class = "email"

[[rule]]
kind = "default"
action = "preserve"
"#;
        let raw: RawPolicy = toml::from_str(raw).expect("raw policy");

        assert!(matches!(
            Policy::try_from(raw),
            Err(PolicyError::NerThresholdOutOfRange { value }) if value == 1.1
        ));
    }

    #[test]
    fn accepts_bcp47_ner_locale_hints() {
        for locale in ["de", "en-US", "pt-BR", "zh-Hant"] {
            assert!(
                validate_ner_locale(locale).is_ok(),
                "NER locale hints should accept BCP47-shaped tag {locale}"
            );
        }

        assert!(matches!(
            validate_ner_locale("bad locale!"),
            Err(PolicyError::NerLocaleUnsupported { value }) if value == "bad locale!"
        ));
    }

    #[test]
    fn rejects_unknown_session_scope_with_typed_error() {
        let raw = r#"
[session]
scope = "forever"

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = ".+"
class = "email"

[[rule]]
kind = "default"
action = "preserve"
"#;

        let raw = toml::from_str::<RawPolicy>(raw).unwrap();
        let err = Policy::try_from(raw).unwrap_err();

        assert!(matches!(
            err,
            PolicyError::SessionScopeUnknown { value } if value == "forever"
        ));
    }

    #[test]
    fn custom_email_recognizer_loads_under_preservation() {
        let raw = r#"
[session]
scope = "ephemeral"

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = 'alice@example\.invalid'
class = "email"

[[rule]]
kind = "default"
action = "preserve"
"#;

        let raw = toml::from_str::<RawPolicy>(raw).unwrap();
        let policy = Policy::try_from(raw).unwrap();

        assert_eq!(policy.detectors.len(), 1);
        assert_eq!(policy.detectors[0].name, "emails");
    }

    #[test]
    fn policy_with_custom_collision_family_parses() {
        let raw = r#"
[session]
scope = "ephemeral"

[[policy.custom_recognizers]]
kind = "regex"
name = "tenant.order"
pattern = 'ORD-[0-9]+'
class = "custom:tenant_ref"

[policy.custom_recognizers.collision]
family = "tenant-orders"
variant = "order-id"
precedence = 50

[[rule]]
kind = "default"
action = "preserve"
"#;

        let raw = toml::from_str::<RawPolicy>(raw).unwrap();
        let policy = Policy::try_from(raw).unwrap();

        let collision = policy.detectors[0].collision.as_ref().expect("collision");
        assert_eq!(collision.family, "tenant-orders");
        assert_eq!(collision.variant, "order-id");
        assert_eq!(collision.precedence, 50);
    }

    #[test]
    fn policy_with_reserved_family_rejected() {
        let raw = r#"
[session]
scope = "ephemeral"

[[policy.custom_recognizers]]
kind = "regex"
name = "tenant.card"
pattern = '[0-9]+'
class = "custom:tenant_card"

[policy.custom_recognizers.collision]
family = "payment-card-or-iban"
variant = "tenant-card"
precedence = 50

[[rule]]
kind = "default"
action = "preserve"
"#;

        let raw = toml::from_str::<RawPolicy>(raw).unwrap();
        let err = Policy::try_from(raw).unwrap_err();

        assert!(matches!(
            err,
            PolicyError::ReservedCollisionFamily { family }
                if family == "payment-card-or-iban"
        ));
    }

    #[test]
    fn rejects_unknown_keys() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("policy.toml");
        fs::write(
            &path,
            r#"
[session]
scope = "ephemeral"
bogus = true

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = ".+"
class = "email"

[[rule]]
kind = "default"
action = "preserve"
"#,
        )
        .unwrap();

        assert!(matches!(
            Policy::load(&path),
            Err(PolicyError::TomlParse(_))
        ));
    }

    #[test]
    fn loads_dictionary_custom_recognizer_terms() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("policy.toml");
        fs::write(
            &path,
            r#"
[session]
scope = "ephemeral"

[[policy.custom_recognizers]]
kind = "dictionary"
name = "songs"
class = "custom:song"
terms = ["Song A"]
case_sensitive = true

[[rule]]
kind = "class"
class = "custom:song"
action = "tokenize"

[[rule]]
kind = "default"
action = "preserve"
"#,
        )
        .unwrap();

        let policy = Policy::load(&path).unwrap();
        assert_eq!(policy.detectors[0].kind, DetectorKind::Dictionary);
        assert_eq!(
            policy.detectors[0].dictionary_name.as_deref(),
            Some("songs")
        );
        assert_eq!(policy.dictionaries[0].terms, vec!["Song A"]);
    }

    fn minimal_policy_body(schema_line: &str) -> String {
        format!(
            r#"{schema_line}
[session]
scope = "persistent"
ttl_secs = 86400

[[policy.custom_recognizers]]
kind = "regex"
name = "emails"
pattern = 'a@b'
class = "email"

[[rule]]
kind = "default"
action = "preserve"
"#
        )
    }

    fn write_policy(dir: &tempfile::TempDir, body: &str) -> PathBuf {
        let path = dir.path().join("policy.toml");
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn schema_version_omitted_soft_defaults_to_supported() {
        let dir = tempdir().unwrap();
        let path = write_policy(&dir, &minimal_policy_body(""));
        let policy = Policy::load(&path).expect("missing schema_version should soft-default");
        assert_eq!(policy.schema_version, DEFAULT_POLICY_SCHEMA_VERSION);
    }

    #[test]
    fn schema_version_explicit_matching_major_minor_is_accepted() {
        let dir = tempdir().unwrap();
        let path = write_policy(&dir, &minimal_policy_body(r#"schema_version = "0.1.7""#));
        let policy = Policy::load(&path).expect("0.1.x must be accepted");
        assert_eq!(policy.schema_version, "0.1.7");
    }

    #[test]
    fn schema_version_unsupported_major_fails_closed() {
        let dir = tempdir().unwrap();
        let path = write_policy(&dir, &minimal_policy_body(r#"schema_version = "0.2.0""#));
        let err = Policy::load(&path).expect_err("0.2.x must be rejected");
        match err {
            PolicyError::PolicySchemaUnsupported { found, supported } => {
                assert_eq!(found, "0.2.0");
                assert_eq!(supported, SUPPORTED_POLICY_SCHEMA_MAJOR_MINOR);
            }
            other => panic!("expected PolicySchemaUnsupported, got {other:?}"),
        }
    }

    #[test]
    fn schema_version_unsupported_fails_before_other_validation() {
        // Body has zero rules — would normally trip NoRules — but the schema
        // gate must fire first so adopters see the version mismatch, not a
        // downstream validation surprise.
        let dir = tempdir().unwrap();
        let path = write_policy(
            &dir,
            r#"
schema_version = "9.9.9"
[session]
scope = "persistent"
ttl_secs = 86400
"#,
        );
        let err = Policy::load(&path).expect_err("must reject schema first");
        assert!(
            matches!(err, PolicyError::PolicySchemaUnsupported { .. }),
            "expected PolicySchemaUnsupported, got {err:?}"
        );
    }
}
