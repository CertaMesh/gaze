use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use aho_corasick::{AhoCorasick, AhoCorasickBuilder};
use gaze_types::{
    Candidate, ConflictTier, DetectContext, DictionaryEntry, LocaleBasis, LocaleTag, PiiClass,
    Recognizer, RecordMatchKind,
};
use unicode_casefold::UnicodeCaseFold;

const MAX_RECORD_MATCH_WHITESPACE_RUN: usize = 32;

/// Lookup-based [`Recognizer`] for tenant-specific PII.
///
/// Matches exact strings from a runtime-supplied dictionary: order IDs, song
/// titles, customer codes, or any domain-specific identifiers that regex cannot
/// reliably detect.
///
/// Supply dictionaries at runtime via [`DetectContext`] or the CLI's
/// `--context-json` wiring. Dictionary entries are session-scoped detection
/// inputs and are not stored in the audit log.
pub struct DictionaryRecognizer {
    id: String,
    class: PiiClass,
    dictionary_name: String,
    case_sensitive: bool,
    token_family: String,
    locales: Vec<LocaleTag>,
    locale_basis: LocaleBasis,
    score: f32,
    priority: i32,
    compiled_dictionaries: Mutex<HashMap<DictionaryCacheKey, Arc<AhoCorasick>>>,
    unicode_case_insensitive: bool,
    record_matching: bool,
    record_allowed_kinds: BTreeSet<RecordMatchKind>,
    cache_capacity: usize,
}

impl DictionaryRecognizer {
    pub fn new(
        id: impl Into<String>,
        class: PiiClass,
        dictionary_name: impl Into<String>,
        case_sensitive: bool,
        token_family: impl Into<String>,
    ) -> Self {
        Self::with_rulepack_fields(
            id,
            class,
            dictionary_name,
            case_sensitive,
            token_family,
            vec![LocaleTag::Global],
            1.0,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_rulepack_fields(
        id: impl Into<String>,
        class: PiiClass,
        dictionary_name: impl Into<String>,
        case_sensitive: bool,
        token_family: impl Into<String>,
        locales: Vec<LocaleTag>,
        score: f32,
        priority: i32,
    ) -> Self {
        Self {
            id: id.into(),
            class,
            dictionary_name: dictionary_name.into(),
            case_sensitive,
            token_family: token_family.into(),
            locales,
            locale_basis: LocaleBasis::Document,
            score,
            priority,
            compiled_dictionaries: Mutex::new(HashMap::new()),
            unicode_case_insensitive: false,
            record_matching: false,
            record_allowed_kinds: BTreeSet::new(),
            cache_capacity: usize::MAX,
        }
    }

    pub fn dictionary_name(&self) -> &str {
        &self.dictionary_name
    }

    pub fn case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    /// Limit retained automata when one registered slot receives changing values.
    pub fn with_cache_capacity(mut self, capacity: usize) -> Self {
        self.cache_capacity = capacity.max(1);
        self
    }

    /// Record names need Unicode case matching while preserving source byte offsets.
    pub fn with_unicode_case_insensitive(mut self) -> Self {
        self.unicode_case_insensitive = true;
        self
    }

    pub fn with_record_matching(mut self) -> Self {
        self.record_matching = true;
        self.record_allowed_kinds = [
            RecordMatchKind::Exact,
            RecordMatchKind::WhitespaceFlexible,
            RecordMatchKind::CaseFolded,
            RecordMatchKind::WhitespaceCaseFolded,
            RecordMatchKind::CorroboratedSingle,
        ]
        .into_iter()
        .collect();
        self
    }

    pub fn with_record_allowed_kinds(mut self, allowed: BTreeSet<RecordMatchKind>) -> Self {
        self.record_matching = true;
        self.record_allowed_kinds = allowed;
        self
    }

    /// Overrides how the recognizer's locale metadata affects eligibility.
    pub fn with_locale_basis(mut self, locale_basis: LocaleBasis) -> Self {
        self.locale_basis = locale_basis;
        self
    }

    fn compilation_mode(&self, entry: &DictionaryEntry) -> CompilationMode {
        if self.unicode_case_insensitive {
            CompilationMode::UnicodeCaseFolded
        } else if self.record_matching || entry.case_sensitive() {
            // Record matching without Unicode folding has always used literal terms.
            CompilationMode::Exact
        } else {
            CompilationMode::AsciiCaseInsensitive
        }
    }

    fn automaton_for(&self, entry: &DictionaryEntry) -> Arc<AhoCorasick> {
        let mode = self.compilation_mode(entry);
        let key = DictionaryCacheKey {
            mode,
            terms: entry.terms().to_vec(),
        };
        let mut compiled = self
            .compiled_dictionaries
            .lock()
            .expect("dictionary automaton cache poisoned");
        if let Some(existing) = compiled.get(&key) {
            return Arc::clone(existing);
        }
        if compiled.len() >= self.cache_capacity {
            compiled.clear();
        }
        let folded_terms = (mode == CompilationMode::UnicodeCaseFolded).then(|| {
            entry
                .terms()
                .iter()
                .map(|term| term.as_str().case_fold().collect::<String>())
                .collect::<Vec<_>>()
        });
        let automaton = Arc::new(
            AhoCorasickBuilder::new()
                .ascii_case_insensitive(mode == CompilationMode::AsciiCaseInsensitive)
                .build(folded_terms.as_deref().unwrap_or(entry.terms()))
                .expect("DictionaryEntry validates terms before automaton construction"),
        );
        compiled.insert(key, Arc::clone(&automaton));
        automaton
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CompilationMode {
    Exact,
    AsciiCaseInsensitive,
    UnicodeCaseFolded,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DictionaryCacheKey {
    mode: CompilationMode,
    // Equality checks the full ordered terms, even when their hashes collide.
    // Pattern indices refer back to this order when emitting provenance.
    terms: Vec<String>,
}

impl Recognizer for DictionaryRecognizer {
    /// A dictionary term is rule evidence.
    fn evidence(&self) -> gaze_types::EvidenceKind {
        gaze_types::EvidenceKind::Rule
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn supported_class(&self) -> &PiiClass {
        &self.class
    }

    fn detect(
        &self,
        input: &str,
        ctx: &DetectContext<'_>,
    ) -> std::result::Result<Vec<Candidate>, gaze_types::DetectError> {
        let Some(entry) = ctx.dictionaries.get(&self.dictionary_name) else {
            return Ok(Vec::new());
        };
        let corroborate_single_name = self.record_matching
            && self.class == PiiClass::Name
            && entry.terms().len() == 1
            && !entry.terms()[0].chars().any(char::is_whitespace)
            && record_name_is_common(&entry.terms()[0]);
        let mut normalized_text = None;
        let matches = if self.unicode_case_insensitive || self.record_matching {
            let (folded, starts, ends) = fold_with_original_offsets(
                input,
                self.unicode_case_insensitive,
                self.record_matching
                    .then_some(MAX_RECORD_MATCH_WHITESPACE_RUN),
            );
            let hits = self
                .automaton_for(entry)
                .find_overlapping_iter(&folded)
                .filter_map(|hit| {
                    Some((
                        *starts.get(&hit.start())?,
                        *ends.get(&hit.end())?,
                        hit.pattern().as_usize(),
                    ))
                })
                .collect::<Vec<_>>();
            normalized_text = Some(FoldedInput {
                text: folded,
                starts,
                ends,
                case_folded: self.unicode_case_insensitive,
            });
            hits
        } else {
            self.automaton_for(entry)
                .find_overlapping_iter(input)
                .map(|hit| (hit.start(), hit.end(), hit.pattern().as_usize()))
                .collect::<Vec<_>>()
        };

        let mut emitted_spans = HashSet::new();
        Ok(matches
            .into_iter()
            .filter(|(start, end, _)| {
                is_token_boundary_match(input, *start, *end, ctx.source_spans)
            })
            .filter(|(start, end, index)| {
                if !self.record_matching {
                    return true;
                }
                let matched = &input[*start..*end];
                let term = &entry.terms()[*index];
                let kind = if corroborate_single_name {
                    RecordMatchKind::CorroboratedSingle
                } else {
                    record_match_kind(matched, term)
                };
                record_kind_allowed(
                    kind,
                    entry
                        .record_allowed_kinds()
                        .unwrap_or(&self.record_allowed_kinds),
                ) && (!corroborate_single_name
                    || corroborated_record_name(
                        input,
                        normalized_text.as_ref(),
                        *start,
                        *end,
                        ctx,
                        &self.dictionary_name,
                    ))
            })
            .filter(|(start, end, _)| emitted_spans.insert((*start, *end)))
            .map(|(start, end, index)| {
                Candidate::new(
                    start..end,
                    self.class.clone(),
                    self.id.clone(),
                    self.score,
                    self.priority,
                    Some(input[start..end].to_string()),
                    self.token_family.clone(),
                    format!("dictionary:{}[#{}]", self.dictionary_name, index),
                    ConflictTier::None,
                    Vec::new(),
                )
            })
            .collect())
    }

    fn token_family(&self) -> &str {
        &self.token_family
    }

    fn locales(&self) -> &[LocaleTag] {
        &self.locales
    }

    fn locale_basis(&self) -> LocaleBasis {
        self.locale_basis
    }

    // `detect` reads only `ctx.dictionaries`, which is the same bundle at every chain step.
    fn detect_is_locale_invariant(&self) -> bool {
        true
    }

    fn requires_prior_candidates(&self) -> bool {
        self.record_matching && self.class == PiiClass::Name
    }
}

fn record_match_kind(matched: &str, term: &str) -> RecordMatchKind {
    record_match_kind_with_folded(matched, term, || {
        matched.case_fold().collect::<String>() == term.case_fold().collect::<String>()
    })
}

/// A spelling closer to the declared value satisfies every looser kind: an
/// exact occurrence passes `case_folded`, and an exact or case-only variant
/// passes `whitespace_case_folded`. For names, letter case alone never decides
/// whether a declared value is protected; identifiers cannot enable case kinds,
/// and common single names keep their own `corroborated_single` rule.
pub(crate) fn record_kind_allowed(
    kind: RecordMatchKind,
    allowed: &BTreeSet<RecordMatchKind>,
) -> bool {
    use RecordMatchKind::*;
    let satisfies: &[RecordMatchKind] = match kind {
        Exact => &[Exact, WhitespaceFlexible, CaseFolded, WhitespaceCaseFolded],
        WhitespaceFlexible => &[WhitespaceFlexible, WhitespaceCaseFolded],
        CaseFolded => &[CaseFolded, WhitespaceCaseFolded],
        WhitespaceCaseFolded => &[WhitespaceCaseFolded],
        CorroboratedSingle => &[CorroboratedSingle],
    };
    satisfies.iter().any(|looser| allowed.contains(looser))
}

pub(crate) fn record_match_kind_with_folded(
    matched: &str,
    term: &str,
    folded_equal: impl FnOnce() -> bool,
) -> RecordMatchKind {
    if matched == term {
        return RecordMatchKind::Exact;
    }
    let collapsed = matched.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed == term {
        return RecordMatchKind::WhitespaceFlexible;
    }
    if folded_equal() {
        RecordMatchKind::CaseFolded
    } else {
        RecordMatchKind::WhitespaceCaseFolded
    }
}

/// Versioned common-word dictionaries, compiled once through Aho–Corasick: the
/// curated multilingual list and the generated English name∩word list
/// (`scripts/fetch/build_record_common_name_words.py`). Full-span checks prevent
/// a substring such as `may` from gating `Mayer`.
fn record_name_is_common(name: &str) -> bool {
    record_name_is_common_folded(&name.case_fold().collect::<String>())
}

pub(crate) fn record_name_is_common_folded(folded: &str) -> bool {
    static COMMON: OnceLock<AhoCorasick> = OnceLock::new();
    let dictionary = COMMON.get_or_init(|| {
        let terms = [
            include_str!("../assets/record-common-names-v1.txt"),
            include_str!("../assets/record-common-name-words-en-v1.txt"),
        ]
        .into_iter()
        .flat_map(str::lines)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.case_fold().collect::<String>())
        .collect::<BTreeSet<_>>();
        AhoCorasickBuilder::new()
            .build(terms)
            .expect("static common-word dictionary")
    });
    dictionary
        .find_overlapping_iter(folded)
        .any(|hit| hit.start() == 0 && hit.end() == folded.len())
}

// Full Unicode folds can expand one character (for example, ß -> ss).
// Only complete original-character boundaries may become token spans.
pub(crate) fn fold_with_original_offsets(
    input: &str,
    case_fold: bool,
    whitespace_run_limit: Option<usize>,
) -> (String, HashMap<usize, usize>, HashMap<usize, usize>) {
    #[cfg(test)]
    crate::record_guess::WORK.with(|count| {
        let (normalize, fold) = count.get();
        count.set((normalize, fold + 1));
    });
    let mut folded = String::with_capacity(input.len());
    let mut starts = HashMap::new();
    let mut ends = HashMap::new();
    let mut whitespace_count = 0;
    for (start, ch) in input.char_indices() {
        if whitespace_run_limit.is_some() && ch.is_whitespace() {
            whitespace_count += 1;
            if whitespace_count == 1 || whitespace_run_limit == Some(whitespace_count - 1) {
                starts.insert(folded.len(), start);
                folded.push(' ');
            }
            ends.insert(folded.len(), start + ch.len_utf8());
            continue;
        }
        whitespace_count = 0;
        starts.insert(folded.len(), start);
        if case_fold {
            for mapped in ch.case_fold() {
                folded.push(mapped);
            }
        } else {
            folded.push(ch);
        }
        ends.insert(folded.len(), start + ch.len_utf8());
    }
    (folded, starts, ends)
}

struct FoldedInput {
    text: String,
    starts: HashMap<usize, usize>,
    ends: HashMap<usize, usize>,
    case_folded: bool,
}

fn corroborated_record_name(
    input: &str,
    folded: Option<&FoldedInput>,
    start: usize,
    end: usize,
    ctx: &DetectContext<'_>,
    own_name: &str,
) -> bool {
    let normalized_input = folded.map_or(input, |view| view.text.as_str());
    if ctx.prior_candidates.is_some_and(|prior| {
        prior.iter().any(|candidate| {
            candidate.class == PiiClass::Name
                && candidate.recognizer_id == gaze_types::NER_RECOGNIZER_ID
                && candidate.span.start <= start
                && candidate.span.end >= end
        })
    }) {
        return true;
    }
    let own_prefix = own_name
        .rsplit_once('-')
        .map(|(prefix, _)| prefix)
        .unwrap_or(own_name);
    ctx.dictionaries
        .iter()
        .filter(|(name, _)| *name != own_name && name.starts_with(own_prefix))
        .any(|(_, entry)| {
            entry.terms().iter().any(|term| {
                if term.split_whitespace().count() > 1 {
                    let folded_own = input[start..end].case_fold().collect::<String>();
                    let contains_own = term
                        .split_whitespace()
                        .any(|piece| piece.case_fold().collect::<String>() == folded_own);
                    let folded_term = term.case_fold().collect::<String>();
                    return contains_own
                        && normalized_input
                            .match_indices(&folded_term)
                            .any(|(span_start, _)| {
                                let span_end = span_start + folded_term.len();
                                // Preserve folded lexical rules; translate only the extra
                                // source-gap evidence through length-changing case folds.
                                let before_gap = folded
                                    .and_then(|view| view.starts.get(&span_start))
                                    .is_some_and(|&at| {
                                        crate::source_regex::is_gap(ctx.source_spans, at)
                                    });
                                let after_gap = folded
                                    .and_then(|view| view.ends.get(&span_end))
                                    .is_some_and(|&at| {
                                        crate::source_regex::is_gap(ctx.source_spans, at)
                                    });
                                token_boundaries_allow(
                                    normalized_input,
                                    span_start,
                                    span_end,
                                    before_gap,
                                    after_gap,
                                )
                            })
                        && name_position(input, start, end);
                }
                let folded_term;
                let needle = if folded.is_some_and(|view| view.case_folded) {
                    folded_term = term.case_fold().collect::<String>();
                    &folded_term
                } else {
                    term
                };
                normalized_input.match_indices(needle).any(|(at, hit)| {
                    let (peer_start, peer_end) = if let Some(view) = folded {
                        let (Some(&start), Some(&end)) =
                            (view.starts.get(&at), view.ends.get(&(at + hit.len())))
                        else {
                            return false;
                        };
                        (start, end)
                    } else {
                        (at, at + hit.len())
                    };
                    if !is_token_boundary_match(input, peer_start, peer_end, ctx.source_spans) {
                        return false;
                    }
                    let between = if peer_end <= start {
                        &input[peer_end..start]
                    } else if end <= peer_start {
                        &input[end..peer_start]
                    } else {
                        return false;
                    };
                    between.len() <= 16
                        && between
                            .chars()
                            .all(|ch| ch.is_whitespace() || matches!(ch, ',' | '-' | '’' | '\''))
                })
            })
        })
}

fn name_position(input: &str, start: usize, end: usize) -> bool {
    let prefix = input[..start].trim_end();
    let greeting = ["Hi", "Hello", "Dear", "Hallo", "Bonjour", "Olá"]
        .iter()
        .any(|word| prefix.rsplit(|ch: char| !ch.is_alphabetic()).next() == Some(*word));
    greeting
        && input[end..]
            .chars()
            .next()
            .is_some_and(|ch| matches!(ch, ',' | '!' | ':'))
}

fn is_token_boundary_match(
    input: &str,
    start: usize,
    end: usize,
    source_spans: Option<&[(usize, usize)]>,
) -> bool {
    token_boundaries_allow(
        input,
        start,
        end,
        crate::source_regex::is_gap(source_spans, start),
        crate::source_regex::is_gap(source_spans, end),
    )
}

fn token_boundaries_allow(
    input: &str,
    start: usize,
    end: usize,
    before_gap: bool,
    after_gap: bool,
) -> bool {
    (before_gap || !has_identifier_char_before(input, start))
        && (after_gap || !has_identifier_char_after(input, end))
}

fn has_identifier_char_before(input: &str, start: usize) -> bool {
    has_identifier_component(input[..start].chars().rev())
}

fn has_identifier_char_after(input: &str, end: usize) -> bool {
    has_identifier_component(input[end..].chars())
}

pub(crate) fn has_identifier_component(mut chars: impl Iterator<Item = char>) -> bool {
    match chars.next() {
        // A hyphen connects components only when a base identifier character follows.
        Some('-') => chars.next().is_some_and(is_base_identifier_char),
        Some(ch) => is_base_identifier_char(ch),
        None => false,
    }
}

fn is_base_identifier_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

#[cfg(test)]
mod tests {
    fn contains_record_guess(input: &str, term: &str) -> bool {
        use crate::{RecordGuessMatcher, RecordGuessMode, RecordGuessTerm, RecordGuessText};
        let term = crate::normalize::normalize(term)
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let mut matcher = RecordGuessMatcher::new(vec![RecordGuessTerm {
            value: &term,
            mode: RecordGuessMode::Record {
                class: gaze_types::PiiClass::Name,
                allowed_kinds: [
                    gaze_types::RecordMatchKind::Exact,
                    gaze_types::RecordMatchKind::WhitespaceFlexible,
                    gaze_types::RecordMatchKind::CaseFolded,
                    gaze_types::RecordMatchKind::WhitespaceCaseFolded,
                    gaze_types::RecordMatchKind::CorroboratedSingle,
                ]
                .into_iter()
                .collect(),
            },
        }])
        .unwrap();
        matcher.check(&RecordGuessText::new(input));
        matcher.matches()[0]
    }

    #[test]
    fn record_guess_covers_detection_normalization_alphabet() {
        for ascii in '!'..='~' {
            let wide = char::from_u32(ascii as u32 + 0xFEE0).unwrap();
            let term = format!("Q{ascii}9");
            let guess = format!("Ｑ{wide}９");
            assert!(
                contains_record_guess(&guess, &term),
                "U+{:04X}",
                wide as u32
            );
            assert!(contains_record_guess(&term, &guess));
        }
        for space in [
            '\u{00A0}', '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}',
            '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{202F}',
            '\u{205F}', '\u{3000}',
        ] {
            assert!(contains_record_guess(
                &format!("Synthetic{space}Qorvex"),
                "Synthetic Qorvex"
            ));
        }
        for joiner in ['\u{200C}', '\u{200D}'] {
            assert!(contains_record_guess(
                &format!("Synt{joiner}hetic Qorvex"),
                "Synthetic Qorvex"
            ));
        }
        assert!(contains_record_guess("Q\u{0344}9", "Q\u{0308}\u{0301}9"));
        assert!(contains_record_guess("STRASSE  QORVEX", "Straße Qorvex"));
        assert!(!contains_record_guess(
            "Synthetic Wrongname",
            "Synthetic Qorvex"
        ));
        assert!(!contains_record_guess("anything", ""));
    }
    #[test]
    fn record_guess_exclusion_uses_response_token_boundaries() {
        for (input, term, expected) in [
            ("Joanna Lim", "Anna Li", false),
            ("İAnna Li", "Anna Li", false),
            ("\u{0345}Anna Li", "Anna Li", false),
            ("Anna Li\u{0345}", "Anna Li", false),
            ("Anna Li-suffix", "Anna Li", false),
            ("prefix_Anna Li", "Anna Li", false),
            ("(ANNA   LI)", "Anna Li", true),
            ("ba a a", "a a", true),
            ("Anna Li--", "Anna Li", true),
        ] {
            assert_eq!(contains_record_guess(input, term), expected);
        }
    }
    use std::collections::HashMap;

    use gaze::{
        dictionary_bundle_from_context, ContextDictionary, RecognizerRegistry, TypedContext,
    };
    use serde_json::Map;

    use super::*;

    // Force every bucket hash to collide; equality must still compare ordered terms.
    #[derive(Default)]
    struct CollisionHasher;

    impl std::hash::Hasher for CollisionHasher {
        fn finish(&self) -> u64 {
            0
        }
        fn write(&mut self, _: &[u8]) {}
    }

    #[test]
    fn dictionary_source_gaps_are_token_boundaries() {
        let input = "wordSchmidtword";
        let spans = (0..input.len())
            .map(|at| {
                let raw = at + if at >= 4 { 3 } else { 0 } + if at >= 11 { 3 } else { 0 };
                (raw, raw + 1)
            })
            .collect::<Vec<_>>();
        assert!(!is_token_boundary_match(input, 4, 11, None));
        assert!(is_token_boundary_match(input, 4, 11, Some(&spans)));
    }

    #[test]
    fn colliding_cache_keys_keep_unequal_ordered_terms_independent() {
        let key = |terms: &[&str]| DictionaryCacheKey {
            mode: CompilationMode::Exact,
            terms: terms.iter().map(|term| (*term).to_owned()).collect(),
        };
        let first = key(&["alpha-one", "bravo-two"]);
        let reordered = key(&["bravo-two", "alpha-one"]);
        let different = key(&["charlie-three", "delta-four"]);
        assert_ne!(first, reordered);
        assert_ne!(first, different);
        let mut cache =
            HashMap::with_hasher(std::hash::BuildHasherDefault::<CollisionHasher>::default());
        for (key, terms) in [
            (first.clone(), ["alpha-one", "bravo-two"]),
            (reordered.clone(), ["bravo-two", "alpha-one"]),
            (different.clone(), ["charlie-three", "delta-four"]),
        ] {
            cache.insert(key, AhoCorasick::new(terms).unwrap());
        }
        assert_eq!(cache.len(), 3);
        assert_eq!(
            cache[&first]
                .find("alpha-one")
                .unwrap()
                .pattern()
                .as_usize(),
            0
        );
        assert_eq!(
            cache[&reordered]
                .find("alpha-one")
                .unwrap()
                .pattern()
                .as_usize(),
            1
        );
        assert!(cache[&different].find("alpha-one").is_none());
        assert_eq!(
            cache[&different]
                .find("delta-four")
                .unwrap()
                .pattern()
                .as_usize(),
            1
        );
    }

    #[test]
    fn full_fold_does_not_create_partial_original_character_spans() {
        let (folded, starts, ends) = fold_with_original_offsets("AßB", true, None);
        assert_eq!(folded, "assb");
        assert_eq!(starts.get(&1), Some(&1));
        assert!(!starts.contains_key(&2));
        assert!(!ends.contains_key(&2));
        assert_eq!(ends.get(&3), Some(&3));
    }

    #[test]
    fn record_guess_whitespace_keeps_response_matcher_run_limit() {
        let term = "Synthetic Qorvex";
        let context = TypedContext {
            dictionaries: HashMap::from([(
                "record-name".into(),
                ContextDictionary {
                    terms: vec![term.into()],
                    case_sensitive: true,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&context).unwrap();
        let ctx = DetectContext::new(&[LocaleTag::Global], &bundle);
        let recognizer = DictionaryRecognizer::new(
            "context/record-name",
            PiiClass::Name,
            "record-name",
            true,
            "counter",
        )
        .with_record_matching();
        for run in [1, 32, 33, 64] {
            let input = format!("Synthetic{}Qorvex", " ".repeat(run));
            assert_eq!(
                recognizer.detect(&input, &ctx).unwrap().len(),
                usize::from(run <= 32)
            );
            assert!(contains_record_guess(&input, term));
        }
    }

    #[test]
    fn record_name_full_fold_detects_original_bytes() {
        let ctx = TypedContext {
            dictionaries: HashMap::from([(
                "record-name".into(),
                ContextDictionary {
                    terms: vec!["JÖRG STRASSE".into()],
                    case_sensitive: true,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&ctx).unwrap();
        let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
        let recognizer = DictionaryRecognizer::new(
            "context/record-name",
            PiiClass::Name,
            "record-name",
            true,
            "counter",
        )
        .with_unicode_case_insensitive();
        let raw = "Jörg Straße";
        let hits = recognizer.detect(raw, &detect_context).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].span, 0..raw.len());
        assert_eq!(hits[0].canonical_form.as_deref(), Some(raw));
    }

    #[test]
    fn warmed_record_cache_matches_fresh_after_unicode_mode_switch() {
        let context = TypedContext {
            dictionaries: HashMap::from([(
                "record-name".into(),
                ContextDictionary {
                    terms: vec!["JÖRG STRASSE".into()],
                    case_sensitive: true,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&context).unwrap();
        let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
        let make_recognizer = || {
            DictionaryRecognizer::new(
                "context/record-name",
                PiiClass::Name,
                "record-name",
                true,
                "counter",
            )
            .with_record_matching()
            .with_cache_capacity(1)
        };
        let raw = "JÖRG STRASSE";
        let warmed = make_recognizer();
        assert_eq!(warmed.detect(raw, &detect_context).unwrap().len(), 1);
        let warmed = warmed.with_unicode_case_insensitive();
        let fresh = make_recognizer().with_unicode_case_insensitive();
        for text in [raw, "Jörg Straße", "Jörg\u{a0}Straße"] {
            let expected = fresh.detect(text, &detect_context).unwrap();
            assert_eq!(expected.len(), 1);
            assert_eq!(expected[0].span, 0..text.len());
            let actual = warmed.detect(text, &detect_context).unwrap();
            assert_eq!(actual.len(), expected.len(), "warmed cache missed {text}");
            assert_eq!(actual[0].span, expected[0].span);
            assert_eq!(actual[0].source, expected[0].source);
            assert_eq!(actual[0].canonical_form, expected[0].canonical_form);
        }
    }

    #[test]
    fn warmed_dictionary_preserves_provenance_after_ordered_terms_change() {
        let recognizer = DictionaryRecognizer::new(
            "dict/songs",
            PiiClass::Custom("song".into()),
            "songs",
            true,
            "counter",
        )
        .with_cache_capacity(1);
        for (terms, expected_sources) in [
            (
                ["alpha-one", "bravo-two"],
                ["dictionary:songs[#0]", "dictionary:songs[#1]"],
            ),
            (
                ["bravo-two", "alpha-one"],
                ["dictionary:songs[#1]", "dictionary:songs[#0]"],
            ),
        ] {
            let context = TypedContext {
                dictionaries: HashMap::from([(
                    "songs".into(),
                    ContextDictionary {
                        terms: terms.into_iter().map(str::to_owned).collect(),
                        case_sensitive: true,
                    },
                )]),
                class_map: HashMap::new(),
                fields: Map::new(),
                record_match_kinds: Default::default(),
                record_value_rejections: Default::default(),
            };
            let bundle = dictionary_bundle_from_context(&context).unwrap();
            let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
            let hits = recognizer
                .detect("alpha-one then bravo-two", &detect_context)
                .unwrap();
            assert_eq!(hits.len(), 2);
            assert_eq!(hits[0].source, expected_sources[0]);
            assert_eq!(hits[1].source, expected_sources[1]);
        }
    }

    #[test]
    fn record_match_kinds_are_enforced_on_original_spans() {
        let context = TypedContext {
            dictionaries: HashMap::from([(
                "record-name".into(),
                ContextDictionary {
                    terms: vec!["Maren Okafor".into()],
                    case_sensitive: true,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&context).unwrap();
        let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
        let recognizer = DictionaryRecognizer::new(
            "context/record-name",
            PiiClass::Name,
            "record-name",
            true,
            "counter",
        )
        .with_record_matching()
        .with_unicode_case_insensitive()
        .with_record_allowed_kinds([RecordMatchKind::Exact].into_iter().collect());
        assert_eq!(
            recognizer
                .detect("Maren Okafor", &detect_context)
                .unwrap()
                .len(),
            1
        );
        assert!(recognizer
            .detect("Maren  Okafor", &detect_context)
            .unwrap()
            .is_empty());
        assert!(recognizer
            .detect("MAREN OKAFOR", &detect_context)
            .unwrap()
            .is_empty());
        let recognizer = recognizer.with_record_allowed_kinds(
            [RecordMatchKind::WhitespaceCaseFolded]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            recognizer
                .detect("MAREN\u{a0}OKAFOR", &detect_context)
                .unwrap()
                .len(),
            1
        );
        // The exact spelling satisfies the looser kind, so case alone never leaves it raw.
        assert_eq!(
            recognizer
                .detect("Maren Okafor", &detect_context)
                .unwrap()
                .len(),
            1
        );
        let recognizer = recognizer
            .with_record_allowed_kinds([RecordMatchKind::CaseFolded].into_iter().collect());
        assert_eq!(
            recognizer
                .detect("Maren Okafor", &detect_context)
                .unwrap()
                .len(),
            1
        );
        assert!(recognizer
            .detect("Maren  Okafor", &detect_context)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn single_name_requires_person_evidence_or_neighbor() {
        let first = gaze::record_dictionary_name(&PiiClass::Name, 0);
        let last = gaze::record_dictionary_name(&PiiClass::Name, 1);
        let ctx = TypedContext {
            dictionaries: HashMap::from([
                (
                    first.clone(),
                    ContextDictionary {
                        terms: vec!["Will".into()],
                        case_sensitive: true,
                    },
                ),
                (
                    last,
                    ContextDictionary {
                        terms: vec!["Smith".into()],
                        case_sensitive: true,
                    },
                ),
            ]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&ctx).unwrap();
        let recognizer = DictionaryRecognizer::new(
            "context/record-first",
            PiiClass::Name,
            &first,
            true,
            "counter",
        )
        .with_record_matching()
        .with_unicode_case_insensitive();
        let no_prior = DetectContext::new(&[LocaleTag::Global], &bundle);
        assert!(recognizer
            .detect("Will you send it?", &no_prior)
            .unwrap()
            .is_empty());
        assert!(recognizer
            .detect("Will Smithson called", &no_prior)
            .unwrap()
            .is_empty());
        assert_eq!(
            recognizer.detect("Will Smith called", &no_prior).unwrap()[0].span,
            0..4
        );
        let person = Candidate::new(
            0..4,
            PiiClass::Name,
            gaze_types::NER_RECOGNIZER_ID,
            0.9,
            0,
            None,
            "counter",
            "ner",
            ConflictTier::None,
            Vec::new(),
        );
        let flagged = DetectContext::new(&[LocaleTag::Global], &bundle)
            .with_prior_candidates(std::slice::from_ref(&person));
        assert_eq!(recognizer.detect("Will called", &flagged).unwrap().len(), 1);
        assert_eq!(
            recognizer.detect("will called", &flagged).unwrap()[0].span,
            0..4
        );
    }

    #[test]
    fn folded_record_peer_keeps_source_boundaries_after_length_changing_case_fold() {
        let own = gaze::record_dictionary_name(&PiiClass::Name, 0);
        let peer = gaze::record_dictionary_name(&PiiClass::Name, 1);
        let context = TypedContext {
            dictionaries: HashMap::from([
                (
                    own.clone(),
                    ContextDictionary {
                        terms: vec!["May".into()],
                        case_sensitive: true,
                    },
                ),
                (
                    peer,
                    ContextDictionary {
                        terms: vec!["May Schmidt".into()],
                        case_sensitive: true,
                    },
                ),
            ]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let input = "İ Dear May,\nwordMay Schmidtword";
        let gaps = [
            "İ Dear May,\nword".len(),
            "İ Dear May,\nwordMay Schmidt".len(),
        ];
        let mut spans = Vec::new();
        for (at, ch) in input.char_indices() {
            let offset = 3 * gaps.iter().filter(|&&gap| gap <= at).count();
            spans.extend(std::iter::repeat_n(
                (at + offset, at + offset + ch.len_utf8()),
                ch.len_utf8(),
            ));
        }
        let bundle = dictionary_bundle_from_context(&context).unwrap();
        let ctx = DetectContext::new(&[LocaleTag::Global], &bundle).with_source_spans(&spans);
        let recognizer =
            DictionaryRecognizer::new("context/name", PiiClass::Name, &own, true, "counter")
                .with_record_matching();
        let literal_ctx = DetectContext::new(&[LocaleTag::Global], &bundle);
        let literal_hits = recognizer
            .detect("Dear May, may  schmidt.", &literal_ctx)
            .unwrap();
        assert_eq!(literal_hits[0].span, 5..8);
        let recognizer = recognizer.with_unicode_case_insensitive();
        let hits = recognizer.detect(input, &ctx).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(&input[hits[0].span.clone()], "May");
        assert_eq!(hits[0].span.start, "İ Dear ".len());
    }

    #[test]
    fn single_name_homonyms_stay_raw_without_corroboration() {
        for name in ["Grace", "Lee", "May"] {
            let key = gaze::record_dictionary_name(&PiiClass::Name, 0);
            let ctx = TypedContext {
                dictionaries: HashMap::from([(
                    key.clone(),
                    ContextDictionary {
                        terms: vec![name.into()],
                        case_sensitive: true,
                    },
                )]),
                class_map: HashMap::new(),
                fields: Map::new(),
                record_match_kinds: Default::default(),
                record_value_rejections: Default::default(),
            };
            let bundle = dictionary_bundle_from_context(&ctx).unwrap();
            let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
            let recognizer =
                DictionaryRecognizer::new("context/name", PiiClass::Name, &key, true, "counter")
                    .with_record_matching()
                    .with_unicode_case_insensitive();
            assert!(recognizer
                .detect(
                    &format!("The fictional product is {name}."),
                    &detect_context
                )
                .unwrap()
                .is_empty());
            if name == "May" {
                assert!(recognizer
                    .detect("May 2026", &detect_context)
                    .unwrap()
                    .is_empty());
            }
        }
    }

    #[test]
    fn uncommon_single_record_name_matches_without_corroboration() {
        assert!(record_name_is_common("Will"));
        assert!(record_name_is_common("GRACE"));
        // From the generated English name∩word list.
        assert!(record_name_is_common("Summer"));
        assert!(record_name_is_common("dawn"));
        assert!(!record_name_is_common("Summers"));
        assert!(!record_name_is_common("Maren"));
        assert!(!record_name_is_common("Okafor"));
        let key = gaze::record_dictionary_name(&PiiClass::Name, 0);
        let ctx = TypedContext {
            dictionaries: HashMap::from([(
                key.clone(),
                ContextDictionary {
                    terms: vec!["Maren".into()],
                    case_sensitive: true,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&ctx).unwrap();
        let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
        let recognizer =
            DictionaryRecognizer::new("context/name", PiiClass::Name, &key, true, "counter")
                .with_record_matching()
                .with_unicode_case_insensitive();
        assert_eq!(
            recognizer.detect("Maren called", &detect_context).unwrap()[0].span,
            0..5
        );
    }

    #[test]
    fn recognizer_detects_dictionary_hits_from_context_bundle() {
        let ctx = TypedContext {
            dictionaries: HashMap::from([(
                "dict_alpha".to_string(),
                ContextDictionary {
                    terms: vec!["AAA-12345".to_string()],
                    case_sensitive: true,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&ctx).unwrap();
        let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
        let recognizer = DictionaryRecognizer::new(
            "dict/dict_alpha",
            PiiClass::Custom("class_alpha".to_string()),
            "dict_alpha",
            true,
            "counter",
        );

        let hits = recognizer
            .detect("Customer bought AAA-12345", &detect_context)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].span, 16..25);
        assert_eq!(hits[0].class, PiiClass::Custom("class_alpha".to_string()));
    }

    #[test]
    fn changing_record_slot_keeps_only_the_current_automaton() {
        let recognizer = DictionaryRecognizer::new(
            "context/record-slot",
            PiiClass::Name,
            "record-slot",
            true,
            "counter",
        )
        .with_cache_capacity(1);
        for value in ["Alice Smith", "Bob Schmidt"] {
            let context = TypedContext {
                dictionaries: HashMap::from([(
                    "record-slot".to_string(),
                    ContextDictionary {
                        terms: vec![value.to_string()],
                        case_sensitive: true,
                    },
                )]),
                class_map: HashMap::new(),
                fields: Map::new(),
                record_match_kinds: Default::default(),
                record_value_rejections: Default::default(),
            };
            let bundle = dictionary_bundle_from_context(&context).unwrap();
            let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
            assert_eq!(recognizer.detect(value, &detect_context).unwrap().len(), 1);
            assert_eq!(recognizer.compiled_dictionaries.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn recognizer_locale_gates_dictionary_hits() {
        let ctx = TypedContext {
            dictionaries: HashMap::from([(
                "songs".to_string(),
                ContextDictionary {
                    terms: vec!["Bohemian Rhapsody".to_string()],
                    case_sensitive: false,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&ctx).unwrap();
        let detect_context = DetectContext::new(&[LocaleTag::EnUs], &bundle);
        let recognizer = DictionaryRecognizer::with_rulepack_fields(
            "dict/songs",
            PiiClass::Custom("song".to_string()),
            "songs",
            false,
            "counter",
            vec![LocaleTag::DeDe],
            1.0,
            0,
        );

        let registry = RecognizerRegistry::builder().register(recognizer).build();
        let hits = registry
            .detect_all("Listening to bohemian rhapsody", &detect_context)
            .expect("detect all");
        assert!(hits.is_empty());
    }

    #[test]
    fn dictionary_recognizer_emits_per_term_source() {
        let ctx = TypedContext {
            dictionaries: HashMap::from([(
                "songs".to_string(),
                ContextDictionary {
                    terms: vec![
                        "alpha-one".to_string(),
                        "bravo-two".to_string(),
                        "charlie-three".to_string(),
                    ],
                    case_sensitive: true,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&ctx).unwrap();
        let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
        let recognizer = DictionaryRecognizer::new(
            "dict/songs",
            PiiClass::Custom("song".to_string()),
            "songs",
            true,
            "counter",
        );

        let hits = recognizer
            .detect(
                "first alpha-one, second bravo-two, third charlie-three",
                &detect_context,
            )
            .unwrap();

        assert_eq!(hits.len(), 3);
        let source_shape = regex::Regex::new(r"^dictionary:[a-z_]+\[#\d+\]$").unwrap();
        for hit in &hits {
            assert!(
                source_shape.is_match(&hit.source),
                "unexpected source shape: {}",
                hit.source
            );
        }
        assert_eq!(hits[0].source, "dictionary:songs[#0]");
        assert_eq!(hits[1].source, "dictionary:songs[#1]");
        assert_eq!(hits[2].source, "dictionary:songs[#2]");
    }

    #[test]
    fn dictionary_recognizer_source_index_matches_automaton_for_duplicate_terms() {
        let ctx = TypedContext {
            dictionaries: HashMap::from([(
                "songs".to_string(),
                ContextDictionary {
                    terms: vec![
                        "same-song".to_string(),
                        "same-song".to_string(),
                        "other-song".to_string(),
                    ],
                    case_sensitive: true,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&ctx).unwrap();
        let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
        let recognizer = DictionaryRecognizer::new(
            "dict/songs",
            PiiClass::Custom("song".to_string()),
            "songs",
            true,
            "counter",
        );

        let hits = recognizer
            .detect("same-song then other-song", &detect_context)
            .unwrap();

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].source, "dictionary:songs[#0]");
        assert_eq!(hits[1].source, "dictionary:songs[#2]");
    }

    #[test]
    fn dictionary_recognizer_does_not_match_inside_identifier() {
        let ctx = TypedContext {
            dictionaries: HashMap::from([(
                "artist_refs".to_string(),
                ContextDictionary {
                    terms: vec!["Artist".to_string()],
                    case_sensitive: true,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&ctx).unwrap();
        let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
        let recognizer = DictionaryRecognizer::new(
            "dict/artist_refs",
            PiiClass::Custom("artist_ref".to_string()),
            "artist_refs",
            true,
            "counter",
        );

        let hits = recognizer
            .detect("Du antwortest als Artistfy-Support.", &detect_context)
            .unwrap();

        assert!(hits.is_empty(), "unexpected dictionary hits: {hits:?}");
    }

    fn aaa_spans(input: &str) -> Vec<std::ops::Range<usize>> {
        let ctx = TypedContext {
            dictionaries: HashMap::from([(
                "dict_alpha".to_string(),
                ContextDictionary {
                    terms: vec!["AAA".to_string()],
                    case_sensitive: true,
                },
            )]),
            class_map: HashMap::new(),
            fields: Map::new(),
            record_match_kinds: Default::default(),
            record_value_rejections: Default::default(),
        };
        let bundle = dictionary_bundle_from_context(&ctx).unwrap();
        let detect_context = DetectContext::new(&[LocaleTag::Global], &bundle);
        let recognizer = DictionaryRecognizer::new(
            "dict/dict_alpha",
            PiiClass::Custom("class_alpha".to_string()),
            "dict_alpha",
            true,
            "counter",
        );
        recognizer
            .detect(input, &detect_context)
            .unwrap()
            .into_iter()
            .map(|h| h.span)
            .collect()
    }

    #[test]
    fn dictionary_recognizer_does_not_match_prefix_inside_hyphenated_identifier() {
        let spans = aaa_spans("AAA then AAA-12345");
        assert_eq!(spans, vec![0..3], "expected only standalone AAA");
    }

    #[test]
    fn dictionary_recognizer_matches_term_with_leading_standalone_hyphen() {
        let spans = aaa_spans("-AAA AAA-");
        assert_eq!(
            spans,
            vec![1..4, 5..8],
            "expected both AAA spans in -AAA AAA-"
        );
    }

    #[test]
    fn dictionary_recognizer_does_not_match_suffix_inside_hyphenated_identifier() {
        let spans = aaa_spans("prefix-AAA-suffix");
        assert!(
            spans.is_empty(),
            "expected no match for AAA inside connected identifier, got {spans:?}"
        );
    }
}

#[cfg(test)]
mod normalization_tests {
    use super::*;
    use gaze_types::{DictionaryBundle, DictionarySource};

    #[test]
    fn normalized_prefix_cannot_hide_a_folded_longer_value() {
        let entry = DictionaryEntry::new(
            "tag",
            vec!["Ｑx7".into(), "Qx7Lm2Rt".into()],
            true,
            DictionarySource::Cli,
        )
        .unwrap();
        let dictionaries = DictionaryBundle::from_entries([("tag".into(), entry)]);
        let context = DetectContext::new(&[LocaleTag::Global], &dictionaries);
        let recognizer = DictionaryRecognizer::new(
            "tag",
            PiiClass::Custom("tag".into()),
            "tag",
            true,
            "counter",
        )
        .with_unicode_case_insensitive();
        let hits = recognizer.detect("QX7LM2RT", &context).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].span, 0..8);
    }
}

#[cfg(test)]
mod normalized_duplicate_tests {
    use super::*;
    use gaze_types::{DictionaryBundle, DictionarySource};

    #[test]
    fn normalization_collisions_keep_original_term_indices() {
        let entry = DictionaryEntry::new(
            "tag",
            vec!["Ｑx7Lm2Rt".into(), "Qx7Lm2Rt".into(), "Qx7Lm2Ru".into()],
            true,
            DictionarySource::Cli,
        )
        .unwrap();
        let dictionaries = DictionaryBundle::from_entries([("tag".into(), entry)]);
        let context = DetectContext::new(&[LocaleTag::Global], &dictionaries);
        let recognizer = DictionaryRecognizer::new(
            "tag",
            PiiClass::Custom("tag".into()),
            "tag",
            true,
            "counter",
        );
        let hits = recognizer
            .detect("Qx7Lm2Rt then Qx7Lm2Ru", &context)
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].source, "dictionary:tag[#0]");
        assert_eq!(hits[1].source, "dictionary:tag[#2]");
    }

    #[test]
    fn ineligible_duplicate_cannot_hide_an_eligible_match_kind() {
        let entry = DictionaryEntry::new(
            "tag",
            // The earlier term is only a case-folded match here; exact-only must not
            // let it shadow the exact duplicate. (An exact occurrence satisfies every
            // looser kind, so the ineligible duplicate has to be the looser spelling.)
            vec!["qorvex".into(), "ＱORVEX".into()],
            true,
            DictionarySource::Cli,
        )
        .unwrap();
        let dictionaries = DictionaryBundle::from_entries([("tag".into(), entry)]);
        let context = DetectContext::new(&[LocaleTag::Global], &dictionaries);
        let recognizer = DictionaryRecognizer::new("tag", PiiClass::Name, "tag", true, "counter")
            .with_unicode_case_insensitive()
            .with_record_allowed_kinds([RecordMatchKind::Exact].into_iter().collect());
        let hits = recognizer.detect("QORVEX", &context).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].span, 0..6);
        assert_eq!(hits[0].source, "dictionary:tag[#1]");
    }
}
