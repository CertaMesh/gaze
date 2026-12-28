//! Invisible Unicode formatting beside and inside values.
//!
//! Normalization drops every Default_Ignorable_Code_Point character, so the detection view
//! glues the characters on both sides of one together. Without source-boundary handling such a
//! character could split a value or glue it to a word, and part of the value would reach the
//! model raw. Every case here is a leak check and a restore check: some session entry holds the
//! whole value (with any separator inside it), and strict restore returns the input byte for
//! byte.
//!
//! The 62,610 separator cases go through the pipeline in batches, because a `clean` call pays a
//! large cost per document. Cases are kept apart so they cannot interact: every case holds a
//! dropped character, so every document has the source-gap shape of each case alone;
//! [`CASE_GAP_LINES`] newlines separate two cases, more than the 64-character cue window of the
//! anchor resolver; and each document gets a fresh ephemeral session. A case passes in a batch
//! only through a span inside its own text whose token maps to an entry holding the value. The
//! repeat-value sweep can copy a value found in one case onto the same text in another case, so
//! a redaction logger flags every document in which a swept copy took part in resolution. A
//! flagged batch, a batch with a span outside a case, a batch that does not restore exactly and
//! a batch whose clean fails are rerun one case per document, and a case that fails inside a
//! batch is always rerun alone through `support::clean`, so every reported failure is a
//! single-document result.
//!
//! `GAZE_SEPARATOR_PROBE=<hex>` restricts the beside and inside cases to that one code point,
//! which must be in the inventory.

mod support;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gaze::{
    Action, CleanDocument, ConflictTier, DictionaryBundle, EmittedTokenSpan, LocaleTag, Pipeline,
    RawDocument, RedactionEntry, RedactionLogError, RedactionLogger, RuleSpec, Scope, Session,
};

const LOCALES: [LocaleTag; 2] = [LocaleTag::EnUs, LocaleTag::Global];
/// Unicode 17.0 Default_Ignorable_Code_Point, including reserved scalars, as listed in
/// https://www.unicode.org/Public/17.0.0/ucd/DerivedCoreProperties.txt. Held here, not taken
/// from the implementation, so a range dropped from both cannot go unnoticed.
const DEFAULT_IGNORABLE: [(u32, u32); 17] = [
    (0x00AD, 0x00AD),
    (0x034F, 0x034F),
    (0x061C, 0x061C),
    (0x115F, 0x1160),
    (0x17B4, 0x17B5),
    (0x180B, 0x180F),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x206F),
    (0x3164, 0x3164),
    (0xFE00, 0xFE0F),
    (0xFEFF, 0xFEFF),
    (0xFFA0, 0xFFA0),
    (0xFFF0, 0xFFF8),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0000, 0xE0FFF),
];
const INVENTORY_SCALARS: usize = 4_174;
const BESIDE_CASES: usize = 41_740;
const INSIDE_CASES: usize = 20_870;
// DIAGNOSTIC, experiment branch only: DIAG_BATCH and DIAG_WORKERS override batch size and threads.
fn batch_cases() -> usize {
    std::env::var("DIAG_BATCH").ok().and_then(|v| v.parse().ok()).unwrap_or(240)
}
/// More than the widest cue window (64 characters) any core or locale rulepack configures.
const CASE_GAP_LINES: usize = 66;
const SWEEP_ID: &str = "manifest_sweep";
const MAX_EXAMPLES: usize = 12;

// DIAGNOSTIC, experiment branch only: why batches fall back and where the time goes.
// 0 batches, 1 clean error, 2 non-text, 3 swept, 4 restore mismatch, 5 span outside a case,
// 6 single reruns, 7 batch clean ns, 8 single rerun ns.
static DIAG: [AtomicUsize; 9] = [const { AtomicUsize::new(0) }; 9];
fn diag(slot: usize, amount: usize) {
    DIAG[slot].fetch_add(amount, Ordering::Relaxed);
}
fn diag_report(what: &str) {
    let v: Vec<usize> = DIAG.iter().map(|d| d.swap(0, Ordering::Relaxed)).collect();
    eprintln!(
        "DIAG {what}: batches={} clean_error={} non_text={} swept={} restore_mismatch={} span_outside={} single_reruns={} batch_clean_s={:.1} single_rerun_s={:.1}",
        v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7] as f64 / 1e9, v[8] as f64 / 1e9
    );
}

fn inventory() -> Vec<char> {
    DEFAULT_IGNORABLE
        .iter()
        .flat_map(|&(first, last)| first..=last)
        .map(|scalar| char::from_u32(scalar).expect("Unicode scalar value"))
        .collect()
}

/// The separators the beside and inside cases use: the whole inventory, or the one code point
/// `GAZE_SEPARATOR_PROBE` names.
fn separators() -> Vec<char> {
    let inventory = inventory();
    let Ok(probe) = std::env::var("GAZE_SEPARATOR_PROBE") else {
        return inventory;
    };
    let digits = probe.trim();
    let digits = digits
        .strip_prefix("U+")
        .or_else(|| digits.strip_prefix("u+"))
        .or_else(|| digits.strip_prefix("0x"))
        .unwrap_or(digits);
    let scalar = u32::from_str_radix(digits, 16)
        .unwrap_or_else(|_| panic!("GAZE_SEPARATOR_PROBE={probe:?} is not hexadecimal"));
    let separator = char::from_u32(scalar)
        .unwrap_or_else(|| panic!("GAZE_SEPARATOR_PROBE={probe:?} is not a scalar value"));
    assert!(
        inventory.contains(&separator),
        "GAZE_SEPARATOR_PROBE={probe:?} is not a Default_Ignorable_Code_Point"
    );
    vec![separator]
}

/// A value, the cue written before it in the inside cases, and the byte offset a separator
/// splits it at.
struct Value {
    text: String,
    cue: &'static str,
    split_at: usize,
}

fn values() -> Vec<Value> {
    let wallet = format!("0x{}", "0".repeat(40));
    assert_eq!(wallet.len(), 42);
    vec![
        Value {
            text: "4111111111111111".into(),
            cue: "Card: ",
            split_at: 4,
        },
        Value {
            text: "GB82WEST12345698765432".into(),
            cue: "IBAN: ",
            split_at: 8,
        },
        Value {
            text: wallet,
            cue: "Wallet: ",
            split_at: 12,
        },
        Value {
            text: "cedar@example.invalid".into(),
            cue: "Mail: ",
            split_at: 3,
        },
        Value {
            text: "+12025550100".into(),
            cue: "Phone: ",
            split_at: 5,
        },
    ]
}

impl Value {
    fn split(&self, separator: char) -> String {
        let (head, tail) = self.text.split_at(self.split_at);
        format!("{head}{separator}{tail}")
    }
}

struct Case {
    text: String,
    /// The bytes one session entry must hold whole.
    value: Range<usize>,
}

impl Case {
    /// `{before}{value}{after}`.
    fn new(before: &str, value: &str, after: &str) -> Self {
        Self {
            text: format!("{before}{value}{after}"),
            value: before.len()..before.len() + value.len(),
        }
    }

    fn value(&self) -> &str {
        &self.text[self.value.clone()]
    }
}

/// `word{sep}{value}; done` and `Value: {value}{sep}word; done`.
fn beside_cases(separators: &[char]) -> Vec<Case> {
    let values = values();
    let mut cases = Vec::new();
    for &separator in separators {
        for value in &values {
            cases.push(Case::new(
                &format!("word{separator}"),
                &value.text,
                "; done",
            ));
            cases.push(Case::new(
                "Value: ",
                &value.text,
                &format!("{separator}word; done"),
            ));
        }
    }
    cases
}

/// `{cue}{split value}; done`.
fn inside_cases(separators: &[char]) -> Vec<Case> {
    let values = values();
    let mut cases = Vec::new();
    for &separator in separators {
        for value in &values {
            cases.push(Case::new(value.cue, &value.split(separator), "; done"));
        }
    }
    cases
}

/// `word{sep}{split value}{sep}word; done`.
fn mixed_cases() -> Vec<Case> {
    let values = values();
    let mut cases = Vec::new();
    for separator in ['\u{200B}', '\u{034F}', '\u{2067}'] {
        for value in &values {
            cases.push(Case::new(
                &format!("word{separator}"),
                &value.split(separator),
                &format!("{separator}word; done"),
            ));
        }
    }
    cases
}

/// Records the audit session of every document in which a swept copy took part in resolution.
struct SweepWatch(Arc<Mutex<HashSet<String>>>);

impl RedactionLogger for SweepWatch {
    fn log(&self, entry: &RedactionEntry) -> Result<(), RedactionLogError> {
        let swept = entry.source == SWEEP_ID
            || entry.recognizer_id.as_deref() == Some(SWEEP_ID)
            || entry.provenance_stage.as_deref() == Some(SWEEP_ID)
            || matches!(entry.decided_by, ConflictTier::ManifestSweep);
        if swept {
            // An entry without a session taints every document.
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(entry.session_id.clone().unwrap_or_default());
        }
        Ok(())
    }
}

struct Harness {
    pipeline: Pipeline,
    swept: Arc<Mutex<HashSet<String>>>,
}

fn harness() -> &'static Harness {
    static HARNESS: OnceLock<Harness> = OnceLock::new();
    HARNESS.get_or_init(|| {
        let swept: Arc<Mutex<HashSet<String>>> = Arc::default();
        let pipeline = support::pipeline_for(
            &LOCALES,
            &["core", "locale-en"],
            vec![RuleSpec::Default {
                action: Action::Tokenize,
            }],
            true,
        )
        .with_redaction_logger(SweepWatch(Arc::clone(&swept)));
        Harness { pipeline, swept }
    })
}

/// Why `case` is not protected as a document of its own, or `None` when it is.
fn unprotected_alone(case: &Case) -> Option<String> {
    diag(6, 1);
    let started = std::time::Instant::now();
    let result = unprotected_alone_inner(case);
    diag(8, started.elapsed().as_nanos() as usize);
    result
}

fn unprotected_alone_inner(case: &Case) -> Option<String> {
    let session = Session::new(Scope::Ephemeral).expect("session");
    let clean = support::clean(&harness().pipeline, &session, &case.text, &LOCALES);
    let mut problems = Vec::new();
    if !session
        .snapshot_entries()
        .iter()
        .any(|entry| entry.raw.contains(case.value()))
    {
        problems.push("no session entry holds the whole value".to_string());
    }
    match session.restore_strict_text(&clean) {
        Ok(restored) if restored == case.text => {}
        Ok(_) => problems.push("strict restore changed the input".to_string()),
        Err(error) => problems.push(format!("strict restore failed: {error}")),
    }
    (!problems.is_empty()).then(|| problems.join("; "))
}

/// True when every span lies inside one case region (regions sorted and disjoint).
fn spans_stay_in_cases(spans: &[EmittedTokenSpan], regions: &[Range<usize>]) -> bool {
    spans.iter().all(|span| {
        let span = &span.raw_span;
        let before = regions.partition_point(|region| region.start <= span.start);
        before > 0 && {
            let region = &regions[before - 1];
            span.start < span.end && span.end <= region.end
        }
    })
}

/// A clean batch document whose outcome can stand for each of its cases.
struct Batch {
    clean: String,
    spans: Vec<EmittedTokenSpan>,
    /// Token to raw value, from the session.
    entries: HashMap<String, String>,
}

fn clean_batch(document: &str, regions: &[Range<usize>]) -> Option<Batch> {
    let harness = harness();
    let session = Session::new(Scope::Ephemeral).expect("session");
    diag(0, 1);
    let started = std::time::Instant::now();
    // The call `support::clean` makes, keeping the emitted spans.
    let cleaned = harness
        .pipeline
        .clean_with_safety_net_detect_context(
            &session,
            RawDocument::Text(document.to_string()),
            &LOCALES,
            &DictionaryBundle::default(),
        );
    diag(7, started.elapsed().as_nanos() as usize);
    let Ok((clean, spans, _)) = cleaned else {
        diag(1, 1);
        return None;
    };
    let CleanDocument::Text(clean) = clean else {
        diag(2, 1);
        return None;
    };
    let swept = {
        let swept = harness
            .swept
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        swept.contains(session.audit_session_id()) || swept.contains("")
    };
    let restores = session
        .restore_strict_text(&clean)
        .is_ok_and(|restored| restored == document);
    let inside = spans_stay_in_cases(&spans, regions);
    diag(3, usize::from(swept));
    diag(4, usize::from(!restores));
    diag(5, usize::from(!inside));
    if swept || !restores || !inside {
        return None;
    }
    let entries = session
        .snapshot_entries()
        .into_iter()
        .map(|entry| (entry.token, entry.raw))
        .collect();
    Some(Batch {
        clean,
        spans,
        entries,
    })
}

/// True when a span holding the case's whole value carries a token whose entry holds it.
fn protected_in_batch(batch: &Batch, case: &Case, offset: usize) -> bool {
    let value = offset + case.value.start..offset + case.value.end;
    batch.spans.iter().any(|span| {
        span.raw_span.start <= value.start
            && value.end <= span.raw_span.end
            && batch
                .clean
                .get(span.clean_span.clone())
                .and_then(|token| batch.entries.get(token))
                .is_some_and(|raw| raw.contains(case.value()))
    })
}

/// The unprotected cases of `cases`, by index, each confirmed as a document of its own.
fn unprotected_in(cases: &[Case]) -> Vec<(usize, String)> {
    let gap = "\n".repeat(CASE_GAP_LINES);
    let mut document = String::new();
    let mut regions = Vec::with_capacity(cases.len());
    for (index, case) in cases.iter().enumerate() {
        if index > 0 {
            document.push_str(&gap);
        }
        regions.push(document.len()..document.len() + case.text.len());
        document.push_str(&case.text);
    }
    let batch = clean_batch(&document, &regions);
    cases
        .iter()
        .zip(&regions)
        .enumerate()
        .filter_map(|(index, (case, region))| {
            let passed = batch
                .as_ref()
                .is_some_and(|batch| protected_in_batch(batch, case, region.start));
            if passed {
                return None;
            }
            unprotected_alone(case).map(|reason| (index, reason))
        })
        .collect()
}

/// `work` over `items` on every available core, results in item order.
fn parallel<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .clamp(1, 16)
        .min(std::env::var("DIAG_WORKERS").ok().and_then(|v| v.parse().ok()).unwrap_or(16))
        .min(items.len().max(1));
    let next = AtomicUsize::new(0);
    let (next, work) = (&next, &work);
    let mut results: Vec<(usize, R)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(move || {
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else {
                            break done;
                        };
                        done.push((index, work(item)));
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

/// Runs every case through the pipeline in batches and fails with examples when any case is
/// not protected.
fn assert_protected(what: &str, cases: &[Case]) {
    let batches: Vec<(usize, &[Case])> = cases
        .chunks(batch_cases())
        .enumerate()
        .map(|(chunk, batch)| (chunk * batch_cases(), batch))
        .collect();
    let failures: Vec<(usize, String)> = parallel(&batches, |(first, batch)| {
        unprotected_in(batch)
            .into_iter()
            .map(|(index, reason)| (first + index, reason))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect();
    diag_report(what);
    if failures.is_empty() {
        return;
    }
    let mut message = format!(
        "{what}: {} of {} case(s) not protected\n",
        failures.len(),
        cases.len()
    );
    for (index, reason) in failures.iter().take(MAX_EXAMPLES) {
        message.push_str(&format!("  {:?}: {reason}\n", cases[*index].text));
    }
    panic!("{message}");
}

#[test]
fn inventory_is_the_unicode_17_default_ignorable_set() {
    for pair in DEFAULT_IGNORABLE.windows(2) {
        assert!(pair[0].0 <= pair[0].1 && pair[0].1 < pair[1].0, "{pair:?}");
    }
    let inventory = inventory();
    assert_eq!(inventory.len(), INVENTORY_SCALARS);
    // Every scalar reaches both the beside and the inside cases.
    let all: HashSet<char> = inventory.iter().copied().collect();
    for (what, cases, expected) in [
        ("beside", beside_cases(&inventory), BESIDE_CASES),
        ("inside", inside_cases(&inventory), INSIDE_CASES),
    ] {
        assert_eq!(cases.len(), expected, "{what}");
        let used: HashSet<char> = cases
            .iter()
            .flat_map(|case| case.text.chars())
            .filter(|ch| all.contains(ch))
            .collect();
        assert_eq!(used, all, "{what}");
    }
}

#[test]
fn separator_beside_a_value_is_protected() {
    let separators = separators();
    let cases = beside_cases(&separators);
    assert_eq!(cases.len(), separators.len() * 10);
    if separators.len() > 1 {
        assert_eq!(cases.len(), BESIDE_CASES);
    }
    assert_protected("separator beside a value", &cases);
}

#[test]
fn separator_inside_a_value_keeps_every_source_byte() {
    let separators = separators();
    let cases = inside_cases(&separators);
    assert_eq!(cases.len(), separators.len() * 5);
    if separators.len() > 1 {
        assert_eq!(cases.len(), INSIDE_CASES);
    }
    assert_protected("separator inside a value", &cases);
}

#[test]
fn legitimate_invisible_formatting_stays_untouched() {
    let mut failures = Vec::new();
    for text in [
        // A red heart with VS16, a family and a scientist, written as escapes so no invisible
        // character can be lost in an edit.
        "Emoji: \u{2764}\u{fe0f}; family \u{1f469}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}; \
         scientist \u{1f469}\u{200d}\u{1f52c}.",
        // A black flag with the tag sequence for England.
        "Flag: \u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}.",
        "Persian: می\u{200c}روم and خانه\u{200c}ها.",
        "Arabic: ب\u{200d}ب and ب\u{200c}ب.",
        "Indic: क्\u{200d}ष and क्\u{200c}ष; ന്\u{200d}.",
        "RTL: \u{200f}مرحبا\u{200e}; \u{202b}שלום\u{202c}; \u{2067}سلام\u{2069}.",
        "const label = \"co\u{34f}operative\";\n",
    ] {
        let session = Session::new(Scope::Ephemeral).expect("session");
        let clean = support::clean(&harness().pipeline, &session, text, &LOCALES);
        let entries = session.snapshot_entries().len();
        if clean != text || entries > 0 {
            failures.push(format!(
                "{text:?}: clean {clean:?}, {entries} session entr(y/ies)"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn inner_and_outer_separators_together_are_protected() {
    let cases = mixed_cases();
    assert_eq!(cases.len(), 15);
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|case| {
            unprotected_alone(case).map(|reason| format!("{:?}: {reason}", case.text))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
