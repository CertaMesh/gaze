//! Payment cards next to other digits.
//!
//! Up to v0.15.0 a card was sent to the model raw when other digits touched it: a prefix whose
//! combined window passed the Luhn check by chance (about one prefix in ten) won over the card
//! and left its tail raw (fixed in #658). These tests write every 1- to 4-digit prefix before
//! four cards in three ways, and every 1- to 3-digit tail after a card, and require every card
//! digit inside a `credit_card` manifest span.
//!
//! Every case goes through the core pipeline, but many cases share one document, because a
//! `clean` call pays a large cost per document. Cases are kept apart so they cannot interact:
//! - one batch holds one card written one way, so every document has the same source-gap shape
//!   as each of its cases alone (the source-boundary regex runs for a whole document once any
//!   gap exists);
//! - [`CASE_GAP_LINES`] newlines separate two cases, more than the 64-character cue window of
//!   the anchor resolver, and the words around each case end every digit pattern;
//! - each document gets a fresh ephemeral session, so no earlier document's values are swept
//!   into it.
//!
//! The repeat-value sweep can still copy a value found in one case onto the same digits in
//! another case of the document, which could cover digits the other case leaves raw on its own.
//! A redaction logger flags every document in which a swept copy took part in resolution, as a
//! winner or as a merged loser. A flagged batch, a batch with a span outside a case, and a batch
//! whose clean fails are rerun one case per document. A case that fails inside a batch is always
//! rerun alone, so every reported failure is a single-document result.
//!
//! The scan tests run the same cases through `gaze_types::payment_card::scan_card_run` on the
//! shared detection view, the call the `card.structural` recognizer makes, without the pipeline
//! around it.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use gaze::{
    CleanDocument, ConflictTier, LocaleTag, PiiClass, Pipeline, RawDocument, RedactionEntry,
    RedactionLogError, RedactionLogger, Scope, Session,
};
use gaze_types::normalize::{normalize, raw_range};
use gaze_types::payment_card::{scan_card_run, CARD_RUN_PATTERN};
use regex::Regex;

/// 4-4-4-4, Amex 4-6-5, Diners 4-6-4 and the 19-digit 4-4-4-4-3.
const CARDS: [&str; 4] = [
    "4111 1111 1111 1111",
    "3782 822463 10005",
    "3056 930902 5904",
    "4111 1111 1111 1111 003",
];
const TAIL_CARD: &str = "4111 1111 1111 1111";
// DIAGNOSTIC, experiment branch only: DIAG_BATCH and DIAG_WORKERS override batch size and threads.
fn batch_cases() -> usize {
    std::env::var("DIAG_BATCH").ok().and_then(|v| v.parse().ok()).unwrap_or(256)
}
/// More than the widest cue window (64 characters) any core or locale rulepack configures.
const CASE_GAP_LINES: usize = 66;
const SWEEP_ID: &str = "manifest_sweep";
const MAX_EXAMPLES: usize = 12;

#[derive(Clone, Copy, Debug)]
enum Join {
    Space,
    ZeroWidthJoiner,
    Fullwidth,
}

impl Join {
    const ALL: [Join; 3] = [Join::Space, Join::ZeroWidthJoiner, Join::Fullwidth];

    /// The prefix as it is written before the card.
    fn write(self, prefix: &str) -> String {
        match self {
            Join::Space => format!("{prefix} "),
            Join::ZeroWidthJoiner => format!("{prefix}\u{200D}"),
            Join::Fullwidth => prefix
                .chars()
                .map(|digit| {
                    char::from_u32(u32::from(digit) - u32::from('0') + 0xFF10)
                        .expect("fullwidth digit")
                })
                .collect(),
        }
    }
}

struct Case {
    text: String,
    /// Every ASCII digit in this byte range must lie inside a `credit_card` span.
    required: Range<usize>,
}

/// Every number from 0 to 9999 written with 1 to 4 digits, leading zeros included.
fn prefixes() -> Vec<String> {
    (1..=4usize)
        .flat_map(|width| {
            (0..10u32.pow(width as u32)).map(move |number| format!("{number:0width$}"))
        })
        .collect()
}

/// One group per card and join, each with every prefix.
fn prefix_groups() -> Vec<(String, Vec<Case>)> {
    let prefixes = prefixes();
    assert_eq!(prefixes.len(), 11_110);
    let mut groups = Vec::new();
    for card in CARDS {
        for join in Join::ALL {
            let cases = prefixes
                .iter()
                .map(|prefix| {
                    let head = format!("Karte {}", join.write(prefix));
                    Case {
                        required: head.len()..head.len() + card.len(),
                        text: format!("{head}{card} ok"),
                    }
                })
                .collect();
            groups.push((format!("card {card:?}, {join:?}"), cases));
        }
    }
    groups
}

fn digits(text: &str) -> Vec<u8> {
    text.bytes()
        .filter(u8::is_ascii_digit)
        .map(|digit| digit - b'0')
        .collect()
}

/// The Luhn check, written here so the test does not trust the implementation's.
fn luhn(digits: &[u8]) -> bool {
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(index, &digit)| {
            let digit = u32::from(digit);
            if index % 2 == 1 {
                let doubled = digit * 2;
                if doubled > 9 {
                    doubled - 9
                } else {
                    doubled
                }
            } else {
                digit
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

/// `Karte {card} {tail} ok` for every tail from 0 to 999 with 1 to 3 digits, and how many of
/// them make a Luhn-valid run with the card.
fn tail_cases() -> (Vec<Case>, usize) {
    let card_start = "Karte ".len();
    let card_end = card_start + TAIL_CARD.len();
    let mut cases = Vec::new();
    let mut valid_runs = 0;
    for width in 1..=3usize {
        for number in 0..10u32.pow(width as u32) {
            let tail = format!("{number:0width$}");
            let mut run = digits(TAIL_CARD);
            run.extend(digits(&tail));
            let valid = luhn(&run);
            valid_runs += usize::from(valid);
            let end = if valid {
                card_end + 1 + tail.len()
            } else {
                card_end
            };
            cases.push(Case {
                text: format!("Karte {TAIL_CARD} {tail} ok"),
                required: card_start..end,
            });
        }
    }
    (cases, valid_runs)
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
    card: PiiClass,
}

fn harness() -> &'static Harness {
    static HARNESS: OnceLock<Harness> = OnceLock::new();
    HARNESS.get_or_init(|| {
        let swept: Arc<Mutex<HashSet<String>>> = Arc::default();
        let pipeline = gaze_assembly::CorePipelineConfig::new()
            .build()
            .expect("core pipeline")
            .into_pipeline()
            .with_redaction_logger(SweepWatch(Arc::clone(&swept)));
        let card = PiiClass::custom("credit_card")
            .unwrap_or_else(|_| panic!("credit_card is a valid class name"));
        Harness {
            pipeline,
            swept,
            card,
        }
    })
}

/// "Does some span contain this byte", for spans that may overlap.
struct Cover {
    starts: Vec<usize>,
    max_end: Vec<usize>,
}

impl Cover {
    fn new(mut spans: Vec<Range<usize>>) -> Self {
        spans.sort_by_key(|span| span.start);
        let starts = spans.iter().map(|span| span.start).collect();
        let max_end = spans
            .iter()
            .scan(0, |max, span| {
                *max = span.end.max(*max);
                Some(*max)
            })
            .collect();
        Self { starts, max_end }
    }

    fn contains(&self, at: usize) -> bool {
        let before = self.starts.partition_point(|&start| start <= at);
        before > 0 && self.max_end[before - 1] > at
    }
}

/// How many required digits of `case`, placed at `offset` in the document, no span covers.
fn raw_digits(case: &Case, offset: usize, cover: &Cover) -> usize {
    case.text.as_bytes()[case.required.clone()]
        .iter()
        .enumerate()
        .filter(|(index, byte)| {
            byte.is_ascii_digit() && !cover.contains(offset + case.required.start + index)
        })
        .count()
}

struct Cleaned {
    cards: Cover,
    spans: Vec<Range<usize>>,
    swept: bool,
}

/// The core pipeline on one document, in a fresh ephemeral session.
fn clean(text: &str) -> Result<Cleaned, String> {
    let harness = harness();
    let session = Session::new(Scope::Ephemeral).expect("session");
    let (clean, spans, _) = harness
        .pipeline
        .clean_with_safety_net(
            &session,
            RawDocument::Text(text.to_string()),
            &[LocaleTag::Global],
        )
        .map_err(|error| error.to_string())?;
    if !matches!(clean, CleanDocument::Text(_)) {
        return Err("clean returned a non-text document".into());
    }
    let swept = {
        let swept = harness
            .swept
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        swept.contains(session.audit_session_id()) || swept.contains("")
    };
    let cards = spans
        .iter()
        .filter(|span| span.class == harness.card)
        .map(|span| span.raw_span.clone())
        .collect();
    Ok(Cleaned {
        cards: Cover::new(cards),
        spans: spans.into_iter().map(|span| span.raw_span).collect(),
        swept,
    })
}

/// Why `case` fails as a document of its own, or `None` when every required digit is covered.
fn fails_alone(case: &Case) -> Option<String> {
    match clean(&case.text) {
        Err(error) => Some(format!("clean failed: {error}")),
        Ok(cleaned) => {
            let raw = raw_digits(case, 0, &cleaned.cards);
            (raw > 0).then(|| format!("{raw} digit(s) outside a credit_card span"))
        }
    }
}

/// True when every span lies inside one case region (regions sorted and disjoint).
fn spans_stay_in_cases(spans: &[Range<usize>], regions: &[Range<usize>]) -> bool {
    spans.iter().all(|span| {
        let before = regions.partition_point(|region| region.start <= span.start);
        before > 0 && {
            let region = &regions[before - 1];
            span.start < span.end && span.end <= region.end
        }
    })
}

/// The failing cases of `cases`, by index, each confirmed as a document of its own.
fn failures_in(cases: &[Case]) -> Vec<(usize, String)> {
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
    let batch = clean(&document)
        .ok()
        .filter(|cleaned| !cleaned.swept && spans_stay_in_cases(&cleaned.spans, &regions));
    cases
        .iter()
        .zip(&regions)
        .enumerate()
        .filter_map(|(index, (case, region))| {
            let passed = batch
                .as_ref()
                .is_some_and(|cleaned| raw_digits(case, region.start, &cleaned.cards) == 0);
            if passed {
                return None;
            }
            fails_alone(case).map(|reason| (index, reason))
        })
        .collect()
}

fn card_run_regex() -> &'static Regex {
    static RUN: OnceLock<Regex> = OnceLock::new();
    RUN.get_or_init(|| Regex::new(CARD_RUN_PATTERN).expect("card run pattern"))
}

/// The cards `scan_card_run` finds in `text`, as raw byte ranges: the shared detection view,
/// every match of the card-run pattern, the scan with source spans, mapped back to the source.
fn scanned_cards(text: &str) -> Vec<Range<usize>> {
    let view = normalize(text);
    card_run_regex()
        .find_iter(&view.text)
        .flat_map(|run| scan_card_run(&view.text, run.range(), Some(view.spans.as_slice())).cards)
        .filter_map(|card| raw_range(card, &view.spans))
        .collect()
}

fn fails_scan(case: &Case) -> Option<String> {
    let raw = raw_digits(case, 0, &Cover::new(scanned_cards(&case.text)));
    (raw > 0).then(|| format!("{raw} digit(s) outside every scanned card"))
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

/// Fails with the count per group and a few examples when any case failed.
fn report(what: &str, groups: &[(String, Vec<Case>)], failures: &[(usize, usize, String)]) {
    if failures.is_empty() {
        return;
    }
    let mut message = format!("{what}: {} case(s) leave card digits raw\n", failures.len());
    for (group, (label, cases)) in groups.iter().enumerate() {
        let count = failures.iter().filter(|failure| failure.0 == group).count();
        if count > 0 {
            message.push_str(&format!("  {label}: {count} of {}\n", cases.len()));
        }
    }
    message.push_str("examples:\n");
    for (group, case, reason) in failures.iter().take(MAX_EXAMPLES) {
        let text = &groups[*group].1[*case].text;
        message.push_str(&format!("  {text:?}: {reason}\n"));
    }
    panic!("{message}");
}

/// Every case of every group through the pipeline, in batches.
fn pipeline_failures(groups: &[(String, Vec<Case>)]) -> Vec<(usize, usize, String)> {
    let batches: Vec<(usize, usize, &[Case])> = groups
        .iter()
        .enumerate()
        .flat_map(|(group, (_, cases))| {
            cases
                .chunks(batch_cases())
                .enumerate()
                .map(move |(chunk, batch)| (group, chunk * batch_cases(), batch))
        })
        .collect();
    parallel(&batches, |(group, first, batch)| {
        failures_in(batch)
            .into_iter()
            .map(|(index, reason)| (*group, first + index, reason))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect()
}

/// Every case of every group through the scan alone.
fn scan_failures(groups: &[(String, Vec<Case>)]) -> Vec<(usize, usize, String)> {
    let all: Vec<(usize, usize, &Case)> = groups
        .iter()
        .enumerate()
        .flat_map(|(group, (_, cases))| {
            cases
                .iter()
                .enumerate()
                .map(move |(index, case)| (group, index, case))
        })
        .collect();
    let chunks: Vec<&[(usize, usize, &Case)]> = all.chunks(batch_cases()).collect();
    parallel(&chunks, |chunk| {
        chunk
            .iter()
            .filter_map(|(group, index, case)| {
                fails_scan(case).map(|reason| (*group, *index, reason))
            })
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect()
}

#[test]
fn no_card_digit_survives_any_prefix() {
    let groups = prefix_groups();
    let total: usize = groups.iter().map(|(_, cases)| cases.len()).sum();
    assert_eq!(total, 133_320);
    report(
        "prefix before a card, core pipeline",
        &groups,
        &pipeline_failures(&groups),
    );
}

#[test]
fn scan_covers_every_card_digit_after_any_prefix() {
    let groups = prefix_groups();
    report(
        "prefix before a card, scan_card_run",
        &groups,
        &scan_failures(&groups),
    );
}

fn tail_groups() -> Vec<(String, Vec<Case>)> {
    let (cases, valid_runs) = tail_cases();
    assert_eq!(cases.len(), 1_110);
    // Ten per cent of the tails make a Luhn-valid run (1 + 10 + 100); the case must occur.
    assert!(
        valid_runs >= 100,
        "only {valid_runs} Luhn-valid card-and-tail runs"
    );
    vec![(format!("card {TAIL_CARD:?}, space, tail"), cases)]
}

#[test]
fn luhn_valid_run_is_tokenized_through_its_tail() {
    let groups = tail_groups();
    report(
        "tail after a card, core pipeline",
        &groups,
        &pipeline_failures(&groups),
    );
}

#[test]
fn scan_reaches_the_tail_of_a_luhn_valid_run() {
    let groups = tail_groups();
    report(
        "tail after a card, scan_card_run",
        &groups,
        &scan_failures(&groups),
    );
}
