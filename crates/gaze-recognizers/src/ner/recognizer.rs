use std::path::Path;

use gaze_types::{Candidate, ConflictTier, DetectContext, DetectError, PiiClass, Recognizer};

#[cfg(feature = "test-support")]
use super::backend::test_support::load_test_support_recognizer;
use super::detector::NerDetector;
use super::error::NerLoadError;
use super::types::NerOptions;

pub struct NerRecognizer {
    pub(crate) detector: NerDetector,
    /// Minimum backend score for a span to become a candidate.
    pub(crate) threshold: f32,
}

impl NerRecognizer {
    pub fn load_with_options(model_dir: &Path, options: NerOptions) -> Result<Self, NerLoadError> {
        #[cfg(feature = "test-support")]
        if let Some(recognizer) = load_test_support_recognizer(model_dir, &options) {
            return Ok(recognizer);
        }

        let detector = NerDetector::load(model_dir)?;
        tracing::info!(
            recognizer_version_id = %detector.recognizer_version_id(),
            locale = options.locale.as_deref().unwrap_or(""),
            threshold = options.threshold,
            "ner: recognizer options"
        );
        Ok(Self {
            detector,
            threshold: options.threshold,
        })
    }

    /// Loads the pinned Davlan mBERT bundle. The directory must verify against the pinned
    /// digests (not just its own `SHA256SUMS`) before any model file is read.
    pub fn load_pinned_davlan(model_dir: &Path, options: NerOptions) -> Result<Self, NerLoadError> {
        #[cfg(feature = "test-support")]
        if let Some(recognizer) = load_test_support_recognizer(model_dir, &options) {
            return Ok(recognizer);
        }

        super::pinned::verify_davlan_ner_bundle(model_dir)
            .map_err(|err| NerLoadError::PinnedBundle(err.to_string()))?;
        Self::load_with_options(model_dir, options)
    }
}

impl Recognizer for NerRecognizer {
    /// A model span: recorded, never swept.
    fn evidence(&self) -> gaze_types::EvidenceKind {
        gaze_types::EvidenceKind::Learned
    }

    fn id(&self) -> &str {
        gaze_types::NER_RECOGNIZER_ID
    }

    fn supported_class(&self) -> &PiiClass {
        &PiiClass::Name
    }

    fn possible_classes(&self) -> Vec<PiiClass> {
        self.detector.backend.possible_classes()
    }

    fn detect(&self, input: &str, _ctx: &DetectContext<'_>) -> Result<Vec<Candidate>, DetectError> {
        self.detector
            .detect_span_results(input)
            .map_err(|err| {
                tracing::error!(backend = self.detector.backend_kind.as_str(), error = %err, "ner: backend detect failed closed");
                DetectError::backend(self.id(), err.to_string())
            })
            .map(|spans| {
                spans
                    .into_iter()
                    .filter(|span| span.score >= self.threshold)
                    .map(|span| {
                        Candidate::new(
                            span.span,
                            span.class,
                            self.id(),
                            span.score,
                            0,
                            None,
                            self.token_family(),
                            format!("ner/{}", self.detector.backend_kind.as_str()),
                            ConflictTier::None,
                            Vec::new(),
                        )
                        .with_recognizer_version_id(self.detector.recognizer_version_id())
                    })
                    .collect()
            })
    }

    fn token_family(&self) -> &str {
        "counter"
    }

    // Inference reads only the input, so the registry may reuse it across locale-chain steps.
    fn detect_is_locale_invariant(&self) -> bool {
        true
    }
}
