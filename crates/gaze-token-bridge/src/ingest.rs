//! Redact-before-index ingest pipeline: run corpus text through the gaze Pipeline,
//! canonicalize and project entities, then build owner-side index hits.
//! Raw PII must not enter the searchable index.

use std::ops::Range;

use gaze::{
    CleanDocument, DictionaryBundle, EmittedTokenSpan, LocaleTag, Pipeline, RawDocument,
    SafetyNetFallback, SafetyNetMode, SafetyNetPolicy, Scope, Session,
};

use crate::adapter::CorpusIndexStore;
use crate::error::BridgeError;
use crate::model::{CanonicalEntity, IndexDomain, IndexEntity, IndexSearchHit};
use crate::traits::DomainProjector;
use crate::util::{domain_alias, fragment_placeholder};

/// Redact-before-index corpus ingestor.
///
/// The caller supplies the configured gaze pipeline and domain projector. Ingest
/// creates an ephemeral gaze session, tokenizes raw text, derives owner-side raw
/// values only from emitted raw spans, and rewrites the clean snippet from
/// current-session gaze tokens to stable domain aliases.
pub struct CorpusIngestor<'a> {
    pipeline: &'a Pipeline,
    domain: &'a IndexDomain,
    projector: &'a dyn DomainProjector,
    locale_chain: Vec<LocaleTag>,
    dictionaries: DictionaryBundle,
    safety_net_policy: SafetyNetPolicy,
    reject_safety_net_suspects: bool,
}

impl<'a> CorpusIngestor<'a> {
    pub fn new(
        pipeline: &'a Pipeline,
        domain: &'a IndexDomain,
        projector: &'a dyn DomainProjector,
    ) -> Self {
        Self::with_locale_chain(pipeline, domain, projector, vec![LocaleTag::Global])
    }

    pub fn with_locale_chain(
        pipeline: &'a Pipeline,
        domain: &'a IndexDomain,
        projector: &'a dyn DomainProjector,
        locale_chain: Vec<LocaleTag>,
    ) -> Self {
        Self {
            pipeline,
            domain,
            projector,
            locale_chain,
            dictionaries: DictionaryBundle::default(),
            safety_net_policy: SafetyNetPolicy::new(
                SafetyNetMode::Strict,
                SafetyNetFallback::Redact,
            ),
            reject_safety_net_suspects: true,
        }
    }

    /// Dictionaries the pipeline's dictionary recognizers match against, resolved from the
    /// same policy that built the pipeline. Default: none.
    pub fn with_dictionaries(mut self, dictionaries: DictionaryBundle) -> Self {
        self.dictionaries = dictionaries;
        self
    }

    pub fn with_safety_net_resolution(self) -> Self {
        self.with_safety_net_resolution_fallback(SafetyNetFallback::Refuse)
    }

    pub fn with_safety_net_resolution_fallback(mut self, fallback: SafetyNetFallback) -> Self {
        self.safety_net_policy = SafetyNetPolicy::new(SafetyNetMode::Resolve, fallback);
        self.reject_safety_net_suspects = false;
        self
    }

    pub fn ingest_text(
        &self,
        doc_id: impl Into<String>,
        raw_text: &str,
    ) -> Result<IndexSearchHit, BridgeError> {
        let session = Session::new(Scope::Ephemeral).map_err(|err| {
            BridgeError::Session(format!("failed to create ingest session: {err}"))
        })?;
        let fallback_locale_chain = [LocaleTag::Global];
        let locale_chain = if self.locale_chain.is_empty() {
            fallback_locale_chain.as_slice()
        } else {
            self.locale_chain.as_slice()
        };
        let (clean_doc, spans, leak_report) = self
            .pipeline
            .clean_with_safety_net_policy_detect_context(
                &session,
                RawDocument::Text(raw_text.to_string()),
                locale_chain,
                &self.dictionaries,
                self.safety_net_policy,
            )
            .map_err(|err| match err {
                gaze::Error::SafetyNetFallback(reason) => BridgeError::SafetyNetFallback(reason),
                gaze::Error::Protection(gaze::ProtectionError::Untransformable {
                    reason, ..
                }) => BridgeError::Untransformable(reason),
                gaze::Error::SafetyNet(err) => BridgeError::SafetyNet(err),
                err => BridgeError::Session(format!("failed to clean corpus text: {err}")),
            })?;

        if self.reject_safety_net_suspects && leak_report.stats.suspect_count > 0 {
            return Err(BridgeError::SafetyNetSuspects {
                count: leak_report.stats.suspect_count,
            });
        }

        let CleanDocument::Text(clean_text) = clean_doc else {
            return Err(BridgeError::Session(
                "text ingest produced non-text clean document".to_string(),
            ));
        };

        build_index_hit(
            doc_id.into(),
            raw_text,
            clean_text,
            &spans,
            self.domain,
            self.projector,
        )
    }

    pub fn ingest_text_into_store<S: CorpusIndexStore>(
        &self,
        store: &mut S,
        doc_id: impl Into<String>,
        raw_text: &str,
    ) -> Result<IndexSearchHit, BridgeError> {
        let hit = self.ingest_text(doc_id, raw_text)?;
        store.insert_hit(self.domain.domain_id.clone(), hit.clone());
        Ok(hit)
    }
}

fn build_index_hit(
    doc_id: String,
    raw_text: &str,
    clean_text: String,
    spans: &[EmittedTokenSpan],
    domain: &IndexDomain,
    projector: &dyn DomainProjector,
) -> Result<IndexSearchHit, BridgeError> {
    let mut snippet = clean_text;
    let mut entities = Vec::with_capacity(spans.len());
    let mut replacements = Vec::with_capacity(spans.len());

    for span in spans {
        let raw_value = slice(raw_text, span.raw_span.clone(), "raw")?;
        let replacement = slice(&snippet, span.clean_span.clone(), "clean")?;

        // A safety-net redaction is a manifest entry standing for original bytes, like a token,
        // but it is ONE-WAY. Canonicalizing it would store the redacted bytes as an entity raw
        // value, give them a fingerprint and a posting, and hand an agent a domain alias the
        // bridge translates back: a reversible, searchable token in all but name. It stays in the
        // snippet exactly as the pipeline wrote it and never becomes an entity.
        if gaze::is_redaction_marker(replacement) {
            continue;
        }

        if span.origin.is_residual_fragment() {
            // A residual fragment is a protected byte range, not an entity. It can
            // be a single space, quote or letter carved out of an entity's middle,
            // so canonicalizing it would both forge a whole entity and, because
            // `translate` fails closed when any entity raw value survives into
            // agent output, make that guard true for almost any prose. Protect it
            // by location instead: no canonical entity, no index entity, no
            // posting, and a class-derived placeholder in the stored snippet.
            //
            // Documented consequence: a fragment is protected but unsearchable.
            replacements.push((span.clean_span.clone(), fragment_placeholder(&span.class)));
            continue;
        }

        let canonical = CanonicalEntity::from_raw(span.class.clone(), raw_value);
        let index_ref = projector.project(domain, &canonical)?;
        let alias = domain_alias(&span.class, &index_ref.fingerprint_hex);

        entities.push(IndexEntity {
            class: span.class.clone(),
            raw_value: raw_value.to_string(),
            index_ref,
            domain_alias: alias.clone(),
        });
        replacements.push((span.clean_span.clone(), alias));
    }

    replacements.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    for (range, alias) in replacements {
        slice(&snippet, range.clone(), "clean")?;
        snippet.replace_range(range, &alias);
    }

    Ok(IndexSearchHit {
        doc_id,
        snippet,
        entities,
    })
}

fn slice<'a>(text: &'a str, range: Range<usize>, label: &str) -> Result<&'a str, BridgeError> {
    text.get(range.clone()).ok_or_else(|| {
        BridgeError::Session(format!(
            "invalid {label} span {}..{} emitted during ingest",
            range.start, range.end
        ))
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gaze::{Action, ClassRule, DefaultRule, Detection, Detector, PiiClass};

    use super::*;
    use crate::adapter::InMemorySearchAdapter;
    use crate::model::{IndexedEntityRef, SearchHandle, ValidatedSearchRequest};
    use crate::traits::SearchAdapter;

    const DOMAIN: &str = "tenant_demo/customer_docs/v1";
    const RAW_EMAIL: &str = "alice@example.invalid";

    #[derive(Debug)]
    struct FixtureEmailDetector;

    impl Detector for FixtureEmailDetector {
        fn detect(&self, input: &str) -> Vec<Detection> {
            email_spans(input)
                .into_iter()
                .map(|span| Detection::new(span, PiiClass::Email, "fixture.email"))
                .collect()
        }
    }

    #[derive(Debug, Default)]
    struct RecordingProjector {
        canonical_values: RefCell<Vec<String>>,
    }

    impl RecordingProjector {
        fn projected_ref(
            &self,
            domain: &IndexDomain,
            canonical: &CanonicalEntity,
        ) -> IndexedEntityRef {
            let fingerprint_hex = crate::util::sha256_hex(&canonical.canonical_value);
            IndexedEntityRef {
                domain_id: domain.domain_id.clone(),
                key_id: domain.projection_key_id.clone(),
                entity_class: canonical.class.clone(),
                fingerprint_hex,
            }
        }
    }

    impl DomainProjector for RecordingProjector {
        fn project(
            &self,
            domain: &IndexDomain,
            entity: &CanonicalEntity,
        ) -> Result<IndexedEntityRef, BridgeError> {
            self.canonical_values
                .borrow_mut()
                .push(entity.canonical_value.clone());
            Ok(self.projected_ref(domain, entity))
        }
    }

    fn pipeline() -> Pipeline {
        Pipeline::builder()
            .detector(FixtureEmailDetector)
            .rule(ClassRule::new(PiiClass::Email, Action::Tokenize))
            .rule(DefaultRule::new(Action::Preserve))
            .build()
            .unwrap()
    }

    fn domain() -> IndexDomain {
        IndexDomain {
            domain_id: DOMAIN.to_string(),
            tenant_id: "tenant_demo".to_string(),
            corpus_type: "customer_docs".to_string(),
            purpose: "support_lookup".to_string(),
            allowed_roles: vec!["support".to_string()],
            allowed_tools: vec!["search".to_string()],
            allowed_actions: vec!["search".to_string()],
            allowed_entity_classes: vec![PiiClass::Email],
            snippets_allowed: true,
            raw_restore_allowed: false,
            co_searchable_with: Vec::new(),
            projection_key_id: "projection-key-v1".to_string(),
        }
    }

    fn ingest_fixture() -> (IndexSearchHit, RecordingProjector, IndexDomain) {
        let pipeline = pipeline();
        let domain = domain();
        let projector = RecordingProjector::default();
        let ingestor = CorpusIngestor::new(&pipeline, &domain, &projector);
        let hit = ingestor
            .ingest_text("doc-1", "Email alice@example.invalid about the case.")
            .unwrap();

        (hit, projector, domain)
    }

    #[test]
    fn runs_gaze_pipeline_and_rewrites_snippet_to_domain_aliases() {
        let (hit, projector, _) = ingest_fixture();
        let alias = &hit.entities[0].domain_alias;

        assert_eq!(
            projector.canonical_values.borrow().as_slice(),
            ["email:alice@example.invalid"]
        );
        assert!(hit.snippet.contains(alias));
        assert!(!hit.snippet.contains(RAW_EMAIL));
        assert!(!hit.snippet.contains(":Email_1>"));
        assert!(hit.snippet.starts_with("Email <Email_"));
    }

    /// A residual fragment is a protected byte range, not an entity.
    ///
    /// Before residual coverage every emitted span was a whole selection, so
    /// `build_index_hit` could canonicalize all of them. A fragment breaks that
    /// assumption twice over: canonicalizing it forges a whole entity and makes
    /// it query-reachable by fingerprint, and because `translate` fails closed
    /// when any entity raw value survives into agent output, a fragment whose raw
    /// value is a single space would deny every subsequent translation.
    ///
    /// So a fragment is protected by location: placeholder in the stored snippet,
    /// no canonical entity, no index entity, no posting. The documented
    /// consequence is that a fragment is protected but not searchable.
    #[test]
    fn residual_fragments_are_protected_by_location_and_never_become_entities() {
        let raw = "Email alice@example.invalid about the case.";
        // Two overlapping known-Tokenize Email originals cover 6..33; conflict
        // resolution keeps 6..27, so 27..33 (" about") is the residual.
        let clean = "Email <tok> <frag> the case.";
        let spans = vec![
            EmittedTokenSpan::new(6..11, 6..27, PiiClass::Email),
            EmittedTokenSpan::residual_fragment(12..18, 27..33, PiiClass::Email),
        ];
        let projector = RecordingProjector::default();
        let domain = domain();

        let hit = build_index_hit(
            "doc-1".to_string(),
            raw,
            clean.to_string(),
            &spans,
            &domain,
            &projector,
        )
        .unwrap();

        // The fragment was never canonicalized, so it has no fingerprint and no
        // posting, and nothing can retrieve it.
        assert_eq!(
            projector.canonical_values.borrow().as_slice(),
            ["email:alice@example.invalid"],
            "a residual fragment must never be canonicalized as a whole entity"
        );
        assert_eq!(
            hit.entities.len(),
            1,
            "a fragment must not become an entity"
        );
        assert_eq!(hit.entities[0].raw_value, RAW_EMAIL);

        // It is still protected: its raw bytes do not reach the stored snippet.
        assert!(
            !hit.snippet.contains(" about"),
            "fragment raw bytes leaked into the persistent snippet: {:?}",
            hit.snippet
        );
        assert!(
            hit.snippet
                .contains(&fragment_placeholder(&PiiClass::Email)),
            "expected a location-only placeholder, got {:?}",
            hit.snippet
        );

        // The placeholder carries no value, no fingerprint and no session token,
        // and must not read as a domain alias to the translator leak guard.
        let placeholder = fragment_placeholder(&PiiClass::Email);
        assert!(!crate::util::contains_domain_alias(&placeholder));
        assert!(!placeholder.contains(RAW_EMAIL));
        assert!(!placeholder.contains("about"));
    }

    /// A safety-net redaction marker is a one-way replacement, and the index must keep it one-way.
    ///
    /// The fallback used to delete flagged bytes and emit no manifest entry, so a redaction never
    /// reached `build_index_hit` at all. It now writes `[REDACTED:<class>]` and records it as an
    /// entry standing for the original bytes. Canonicalizing that entry would store the redacted
    /// bytes as an entity's `raw_value`, give them a fingerprint and a posting, and hand an agent
    /// a domain alias the bridge can translate back -- turning a redaction into a reversible,
    /// searchable token. That is the exact thing "one-way" rules out.
    ///
    /// Asked through the shared `gaze::is_redaction_marker` rather than a local spelling.
    ///
    /// Mutation: drop the marker skip in `build_index_hit` and the redacted bytes become an entity.
    #[test]
    fn a_redaction_marker_is_never_indexed_as_an_entity() {
        let raw = "Email alice@example.invalid and Schmidt about the case.";
        let marker = gaze::redaction_marker(&PiiClass::Name);
        let clean = format!("Email <tok> and {marker} about the case.");
        let marker_at = clean.find(&marker).expect("fixture");
        let redacted = raw.find("Schmidt").expect("fixture");
        let spans = vec![
            EmittedTokenSpan::new(6..11, 6..27, PiiClass::Email),
            EmittedTokenSpan::new(
                marker_at..marker_at + marker.len(),
                redacted..redacted + "Schmidt".len(),
                PiiClass::Name,
            ),
        ];
        let projector = RecordingProjector::default();
        let domain = domain();

        let hit = build_index_hit(
            "doc-1".to_string(),
            raw,
            clean.clone(),
            &spans,
            &domain,
            &projector,
        )
        .unwrap();

        assert_eq!(
            projector.canonical_values.borrow().as_slice(),
            ["email:alice@example.invalid"],
            "the redacted bytes must never be canonicalized"
        );
        assert_eq!(hit.entities.len(), 1, "a marker must not become an entity");
        assert!(
            hit.entities
                .iter()
                .all(|entity| entity.raw_value != "Schmidt"),
            "the redacted bytes must not be stored as an entity raw value"
        );
        // The marker stays in the snippet exactly as the pipeline wrote it: no alias for the
        // translator to resolve, and no raw bytes.
        assert!(hit.snippet.contains(&marker), "{:?}", hit.snippet);
        assert!(!hit.snippet.contains("Schmidt"), "{:?}", hit.snippet);
        assert!(!crate::util::contains_domain_alias(&marker));
    }

    /// The same one-way guarantee for a class that never went through `PiiClass::custom`.
    ///
    /// `PiiClass::Custom` is a public variant -- an adopter's own `SafetyNet` can hand the
    /// pipeline one directly -- and `PiiClass::family` does not normalise its name. Before the
    /// emitter sanitised the class, such a class rendered a marker `gaze::is_redaction_marker`
    /// rejected, so this skip did not fire and the redacted bytes were canonicalised into an
    /// entity with a fingerprint, a posting and a translatable domain alias. The index is the one
    /// production consumer of that predicate, which is why the divergence had teeth here.
    ///
    /// Mutation: drop the sanitiser in `redaction_marker` and this goes RED with `Schmidt` stored
    /// as an entity raw value.
    #[test]
    fn a_redaction_marker_with_an_unnormalised_class_is_never_indexed() {
        let raw = "Email alice@example.invalid and Schmidt about the case.";
        for class in [
            PiiClass::Custom("Tenant Docs".to_string()),
            PiiClass::Custom("a]b".to_string()),
            PiiClass::family("Tenant Docs"),
        ] {
            let marker = gaze::redaction_marker(&class);
            assert!(
                gaze::is_redaction_marker(&marker),
                "emitter and predicate disagree on {marker}"
            );
            let clean = format!("Email <tok> and {marker} about the case.");
            let marker_at = clean.find(&marker).expect("fixture");
            let redacted = raw.find("Schmidt").expect("fixture");
            let spans = vec![
                EmittedTokenSpan::new(6..11, 6..27, PiiClass::Email),
                EmittedTokenSpan::new(
                    marker_at..marker_at + marker.len(),
                    redacted..redacted + "Schmidt".len(),
                    class.clone(),
                ),
            ];
            let projector = RecordingProjector::default();
            let hit = build_index_hit(
                "doc-1".to_string(),
                raw,
                clean.clone(),
                &spans,
                &domain(),
                &projector,
            )
            .unwrap();
            assert_eq!(
                projector.canonical_values.borrow().as_slice(),
                ["email:alice@example.invalid"],
                "{marker}: the redacted bytes must never be canonicalized"
            );
            assert!(
                hit.entities
                    .iter()
                    .all(|entity| entity.raw_value != "Schmidt"),
                "{marker}: the redacted bytes must not be stored as an entity raw value"
            );
            assert!(!hit.snippet.contains("Schmidt"), "{:?}", hit.snippet);
        }
    }

    #[test]
    fn projected_entities_keep_raw_value_only_in_owner_side_entity_field() {
        let (hit, _, _) = ingest_fixture();
        let entity = &hit.entities[0];

        assert_eq!(entity.class, PiiClass::Email);
        assert_eq!(entity.raw_value, RAW_EMAIL);
        assert_eq!(entity.index_ref.entity_class, PiiClass::Email);
        assert_eq!(
            entity.domain_alias,
            domain_alias(&PiiClass::Email, &entity.index_ref.fingerprint_hex)
        );
        assert!(!hit.snippet.contains(RAW_EMAIL));
    }

    #[test]
    fn can_insert_ingested_hit_into_store_without_raw_search_keys() {
        let pipeline = pipeline();
        let domain = domain();
        let projector = RecordingProjector::default();
        let ingestor = CorpusIngestor::new(&pipeline, &domain, &projector);
        let mut store = crate::adapter::InMemoryCorpusIndexStore::new();

        let hit = ingestor
            .ingest_text_into_store(
                &mut store,
                "doc-1",
                "Email alice@example.invalid about the case.",
            )
            .unwrap();
        let fingerprint = &hit.entities[0].index_ref.fingerprint_hex;
        let stored_hits = store.hits_for_entity(&domain.domain_id, fingerprint);

        assert_eq!(stored_hits.len(), 1);
        assert_eq!(stored_hits[0].doc_id, "doc-1");
        assert!(!stored_hits[0].snippet.contains(RAW_EMAIL));
        assert!(stored_hits[0]
            .snippet
            .contains(&hit.entities[0].domain_alias));
    }

    #[test]
    fn ingested_hits_search_by_projected_entity_ref() {
        let (hit, _, domain) = ingest_fixture();
        let entity_ref = hit.entities[0].index_ref.clone();
        let mut adapter = InMemorySearchAdapter::new();
        adapter.insert_hit(domain.domain_id.clone(), hit);

        let hits = adapter
            .search(
                &handle(entity_ref.clone()),
                ValidatedSearchRequest {
                    requested_entity_ref: entity_ref,
                    filters: Vec::new(),
                },
                10,
            )
            .unwrap();

        assert_eq!(hits.len(), 1);
        assert!(!hits[0].snippet.contains(RAW_EMAIL));
        assert!(!hits[0].snippet.contains(":Email_1>"));
        assert!(hits[0].snippet.contains("<Email_"));
    }

    #[test]
    fn no_entities_returns_clean_hit_with_empty_entities() {
        let pipeline = pipeline();
        let domain = domain();
        let projector = RecordingProjector::default();
        let ingestor = CorpusIngestor::new(&pipeline, &domain, &projector);

        let hit = ingestor
            .ingest_text("doc-plain", "No contact needed.")
            .unwrap();

        assert_eq!(hit.doc_id, "doc-plain");
        assert_eq!(hit.snippet, "No contact needed.");
        assert!(hit.entities.is_empty());
        assert!(projector.canonical_values.borrow().is_empty());
    }

    fn handle(entity_ref: IndexedEntityRef) -> SearchHandle {
        SearchHandle {
            principal_id: "principal_support_1".to_string(),
            tenant_id: "tenant_demo".to_string(),
            workspace_id: "workspace_support".to_string(),
            agent_run_id: "agent_run_1".to_string(),
            conversation_session_id: "conversation_1".to_string(),
            source_token_hash: "source-token-sha256".to_string(),
            target_domain: entity_ref.domain_id.clone(),
            action: "search".to_string(),
            purpose: "support_lookup".to_string(),
            entity_class: entity_ref.entity_class.clone(),
            entity_ref,
            allowed_filters: Vec::new(),
            max_results: 10,
            expires_at_tick: 10,
            nonce: "nonce-1".to_string(),
            audit_id: "audit-1".to_string(),
        }
    }

    fn email_spans(input: &str) -> Vec<Range<usize>> {
        input
            .split_whitespace()
            .filter_map(|word| {
                let trimmed = word.trim_matches(|ch: char| matches!(ch, '.' | ',' | ';' | ':'));
                if is_fixture_email(trimmed) {
                    let start = word.as_ptr() as usize - input.as_ptr() as usize;
                    Some(start..start + trimmed.len())
                } else {
                    None
                }
            })
            .collect()
    }

    fn is_fixture_email(value: &str) -> bool {
        let Some((local, domain)) = value.split_once('@') else {
            return false;
        };
        !local.is_empty()
            && domain.contains('.')
            && domain
                .rsplit_once('.')
                .is_some_and(|(_, suffix)| suffix.len() >= 2)
    }
}
