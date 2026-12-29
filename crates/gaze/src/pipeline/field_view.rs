//! A second, read-only view of located string fields: each value decoded and beside its field
//! name, as rules read it in a plain JSON document. Escapes and the quoting of a carried
//! document hide both from the primary view. Hits rejoin the ordinary candidate pool in
//! primary coordinates, so a token replaces the value's own source spelling and restores it.

use super::*;
use crate::field_context::member_names;
use crate::normalize::NormalizedText;
use gaze_types::{
    FieldContext, FieldPath, FieldProvenance, JsonScalarType, ProtectionOutcome,
    UntransformableReason,
};
use std::collections::{HashMap, HashSet};

/// Longer names label nothing the rules know.
const MAX_LABEL_BYTES: usize = 128;

/// The values in a view may grow to this many times the input through decoding, and the names
/// beside them to this many times, each plus a fixed allowance for short inputs.
const MAX_VALUE_FACTOR: usize = 4;
const MAX_NAME_FACTOR: usize = 16;
const VIEW_ALLOWANCE_BYTES: usize = 1 << 20;

/// Whether a rule that reads escapes in the source spelling keeps its own match, which ends at
/// `end`, over a decoded `hit` with the same start. The URL rule reads every escape of one
/// level. The hash rule reads only `\/`, so a hit that reaches further is the whole hash.
fn keeps_own_match(hit: &Candidate, end: usize, escaping: Escaping) -> bool {
    let url = hit.recognizer_id == "url.anchored";
    if !url && hit.recognizer_id != "password.hash" {
        return false;
    }
    match escaping {
        Escaping::Beyond => true,
        Escaping::Once if url => true,
        Escaping::Once | Escaping::Carried => end >= hit.span.end,
    }
}

/// Text in which every byte knows the primary bytes it stands for.
#[derive(Default)]
struct Mapped {
    text: String,
    primary: Vec<(usize, usize)>,
}

impl Mapped {
    fn push(&mut self, ch: char, primary: (usize, usize)) {
        self.text.push(ch);
        self.primary
            .extend(std::iter::repeat_n(primary, ch.len_utf8()));
    }

    /// Folding turned a fullwidth backslash into an ASCII one, which would read as an escape.
    fn identity(primary: &NormalizedText, range: Range<usize>) -> Self {
        let mut mapped = Self::default();
        for (at, ch) in primary.text[range.clone()].char_indices() {
            let at = range.start + at;
            let (from, to) = primary.spans[at];
            let shown = if ch == '\\' && to - from > 1 {
                '\u{ff3c}'
            } else {
                ch
            };
            mapped.push(shown, (at, at + ch.len_utf8()));
        }
        mapped
    }

    /// Undo one level of JSON string escaping. `None` when nothing is escaped or an escape is
    /// not valid JSON, so the text was not an escaped literal.
    fn unescaped(&self) -> Option<Self> {
        self.text.contains('\\').then_some(())?;
        let mut out = Self::default();
        let mut at = 0;
        while let Some(ch) = self.text[at..].chars().next() {
            let mut end = at + ch.len_utf8();
            let mut decoded = ch;
            if ch == '\\' {
                let escape = *self.text.as_bytes().get(at + 1)?;
                end = at + 2;
                decoded = match escape {
                    b'"' | b'\\' | b'/' => char::from(escape),
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        let unit = |at: usize| {
                            let digits = self.text.get(at..at + 4)?;
                            u32::from_str_radix(digits, 16).ok()
                        };
                        let high = unit(at + 2)?;
                        end = at + 6;
                        if (0xd800..0xdc00).contains(&high) {
                            (self.text.get(end..end + 2)? == "\\u").then_some(())?;
                            let low = unit(end + 2)?.checked_sub(0xdc00).filter(|n| *n < 0x400)?;
                            end += 6;
                            char::from_u32(0x10000 + ((high - 0xd800) << 10) + low)?
                        } else {
                            char::from_u32(high)?
                        }
                    }
                    _ => return None,
                };
            }
            out.push(decoded, (self.primary[at].0, self.primary[end - 1].1));
            at = end;
        }
        Some(out)
    }
}

/// One reading of one located value.
struct Reading {
    range: Range<usize>,
    /// What rules bind: the value's own field, or the ancestor it qualifies.
    field: FieldProvenance,
    /// The value's own field, for audit and refusals.
    source: FieldProvenance,
    /// Shown beside a name, with the value's own quotes replaced.
    labelled: bool,
    escaping: Escaping,
}

/// How a reading's decoding relates to the escaping its value really has.
#[derive(Clone, Copy, PartialEq)]
enum Escaping {
    /// The document itself holds the value, so the source shows it escaped once.
    Once,
    /// A carried document holds the value, so the source shows it escaped more than once.
    Carried,
    /// Decoded further than the documents around the value account for.
    Beyond,
}

/// Every reading of the located values, one per line, and where each value sits in it.
#[derive(Default)]
struct FieldView {
    mapped: Mapped,
    readings: Vec<Reading>,
    /// Where a labelled reading replaced a quote of the value, ascending.
    replaced: Vec<usize>,
    /// Bytes of `mapped` that belong to names, not to values.
    names: usize,
    /// Where each escape of the documents around a value ends in the primary text, and its earliest start.
    escapes: HashMap<usize, usize>,
}

impl FieldView {
    /// Whether the primary view already shows `label` directly before the value.
    fn shows(primary: &str, start: usize, label: &str, quoted: bool) -> bool {
        let before = &primary[..start];
        if quoted {
            before.strip_suffix('"')
        } else {
            Some(before)
        }
        .map(str::trim_end)
        .and_then(|before| before.strip_suffix(':'))
        .map(str::trim_end)
        .and_then(|before| before.strip_suffix('"'))
        .and_then(|before| before.strip_suffix(label))
        .is_some_and(|before| before.ends_with('"') && !before.ends_with("\\\""))
    }

    /// How many times the documents around a value escape it, from the backslashes before its
    /// opening quote. `None` when that quote is itself written as an escape.
    fn levels(primary: &str, start: usize) -> Option<usize> {
        let before = primary[..start].strip_suffix('"')?;
        let backslashes = before.len() - before.trim_end_matches('\\').len();
        Some((backslashes + 1).ilog2() as usize + 1)
    }

    /// Without a label the value keeps its own quotes, as rules read any other text.
    fn add(
        &mut self,
        label: Option<&str>,
        value: &Mapped,
        field: &FieldProvenance,
        source: &FieldProvenance,
        escaping: Escaping,
    ) {
        let quote = (source.json_type == JsonScalarType::String).then_some('"');
        let name = label.map(|label| format!("\"{label}\":"));
        for ch in name.iter().flat_map(|name| name.chars()).chain(quote) {
            self.mapped.push(ch, (0, 0));
            self.names += ch.len_utf8();
        }
        let start = self.mapped.text.len();
        let mut before = None;
        let mut chars = value.text.char_indices().peekable();
        while let Some((at, ch)) = chars.next() {
            // A quote inside a labelled value must not end it for a rule that reads to the quote.
            let after = chars.peek().map(|(_, ch)| *ch);
            let shown = match ch {
                '"' | '\u{ff02}' if label.is_none() => ch,
                '"' | '\u{ff02}'
                    if before.is_some_and(char::is_alphanumeric)
                        && after.is_some_and(char::is_alphanumeric) =>
                {
                    '_'
                }
                '"' | '\u{ff02}' => ' ',
                _ => ch,
            };
            if shown != ch {
                self.replaced.push(self.mapped.text.len());
            }
            self.mapped.push(shown, value.primary[at]);
            before = Some(ch);
        }
        self.readings.push(Reading {
            range: start..self.mapped.text.len(),
            field: field.clone(),
            source: source.clone(),
            labelled: label.is_some(),
            escaping,
        });
        for ch in quote.into_iter().chain(['\n']) {
            self.mapped.push(ch, (0, 0));
        }
    }

    /// `standalone` is a whole leaf: already decoded, with no field name around it.
    fn read(
        &mut self,
        primary: &NormalizedText,
        range: Range<usize>,
        field: &FieldProvenance,
        standalone: bool,
    ) -> Result<()> {
        let Some(text) = primary
            .text
            .get(range.clone())
            .filter(|text| !text.is_empty())
        else {
            return Ok(());
        };
        let quoted = match field.json_type {
            JsonScalarType::String => true,
            // Other number spellings are not identifiers as written.
            JsonScalarType::Number
                if !standalone && text.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                false
            }
            _ => return Ok(()),
        };
        let segments = field.path.segments();
        let (name, ancestor) = member_names(&segments);
        let mut labels = Vec::with_capacity(2);
        labels.extend(name.map(|name| (name, field.clone())));
        // The value of an ancestor's qualifier is the ancestor's own value.
        labels.extend(ancestor.and_then(|name| {
            let end = segments.iter().rposition(|segment| *segment == name)?;
            let path = FieldPath::new(segments[..=end].iter().map(|key| key.to_string()));
            Some((
                name,
                FieldProvenance::new(path, field.json_type, field.evidence),
            ))
        }));
        labels.retain(|(label, _)| {
            label.len() <= MAX_LABEL_BYTES && !label.contains(['"', '\\', '\n'])
        });
        let limit = |factor: usize| primary.text.len() * factor + VIEW_ALLOWANCE_BYTES;
        let levels = Self::levels(&primary.text, range.start);
        let mut value = Mapped::identity(primary, range.clone());
        // A leaf cannot say how many documents carry it, so read every level it decodes at.
        let mut passes = 0;
        loop {
            let decoded = passes > 0;
            let escaping = match levels {
                Some(levels) if passes > levels => Escaping::Beyond,
                Some(1) => Escaping::Once,
                _ => Escaping::Carried,
            };
            for (at, (label, bound)) in labels.iter().enumerate() {
                if decoded
                    || standalone
                    || !Self::shows(&primary.text, range.start, label, quoted)
                    || at > 0
                {
                    self.add(Some(label), &value, bound, field, escaping);
                }
            }
            if decoded && (labels.is_empty() || value.text.contains(['"', '\u{ff02}'])) {
                self.add(None, &value, field, field, escaping);
            }
            if self.names > limit(MAX_NAME_FACTOR)
                || self.mapped.text.len() - self.names > limit(MAX_VALUE_FACTOR)
            {
                return Err(ProtectionError::Provenance.into());
            }
            match value.unescaped().filter(|_| quoted && !standalone) {
                Some(next) => value = next,
                None => break,
            }
            passes += 1;
            if passes > levels.unwrap_or(1) {
                continue;
            }
            for (from, to) in &value.primary {
                if to - from > 1 {
                    let start = self.escapes.entry(*to).or_insert(*from);
                    *start = (*start).min(*from);
                }
            }
        }
        Ok(())
    }
}

impl Pipeline {
    /// `field` is in `normalized` coordinates. A fragment cannot establish a whole value, so it
    /// has no such reading.
    pub(super) fn add_field_views(
        &self,
        normalized: &NormalizedText,
        field: Option<FieldContext<'_>>,
        field_name: Option<&str>,
        ctx: &DetectContext<'_>,
        pool: &mut crate::resolver::CandidatePool,
        vetoed: &mut Vec<crate::validator_veto::VetoedCandidate>,
    ) -> Result<()> {
        let mut view = FieldView::default();
        match field {
            Some(FieldContext::WholeInput(field)) => {
                view.read(normalized, 0..normalized.text.len(), field, true)?;
            }
            Some(FieldContext::Spans(fields)) => {
                for (range, field) in fields {
                    view.read(normalized, range.clone(), field, false)?;
                }
            }
            _ => {}
        }
        if view.readings.is_empty() {
            return Ok(());
        }
        // Decoding can produce separators and invisible characters the primary view folds.
        let folded = normalize(&view.mapped.text);
        let bound = view
            .readings
            .iter()
            .map(|reading| (reading.range.clone(), reading.field.clone()))
            .collect::<Vec<_>>();
        let fields = project_to_normalized(&bound, &folded.spans, &folded.text);
        let mut view_ctx = DetectContext::new(ctx.locale_chain, ctx.dictionaries)
            .with_source_spans(&folded.spans)
            .with_fields(FieldContext::Spans(&fields));
        view_ctx.structured_carrier = true;
        // Rules only: a learned detector must not judge a text nobody sent.
        let (mut extra, rejected) = self
            .registry
            .deterministic_only()
            .detect_candidate_pool(&folded.text, &view_ctx)?;
        // The candidate in primary coordinates, its reading, and whether it crosses a quote that
        // the reading replaced.
        let place = |mut candidate: Candidate| {
            let at = fields.partition_point(|(range, _)| range.end < candidate.span.end);
            let (range, _) = fields.get(at)?;
            if candidate.span.is_empty() || candidate.span.start < range.start {
                return None;
            }
            // Digits joined over a removed invisible character are weak evidence; the encoded
            // view judges those. Here only a complete value, an email address, an access token or
            // a checksum over the whole run of digits can prove one.
            let joined = folded.spans[candidate.span.clone()]
                .windows(2)
                .any(|pair| pair[0].1 < pair[1].0);
            let bytes = folded.text.as_bytes();
            let whole_run = !bytes[candidate.span.start - 1].is_ascii_digit()
                && !bytes[candidate.span.end].is_ascii_digit();
            if joined
                && candidate.span != *range
                && !matches!(candidate.class, PiiClass::Email | PiiClass::SecurityToken)
                && !(whole_run && candidate.checksum_validated())
            {
                return None;
            }
            let (shown, _) = folded.spans[range.start];
            let reading = view
                .readings
                .partition_point(|reading| reading.range.end <= shown);
            let reading = view.readings.get(reading)?;
            let primary = |at: usize| {
                let (start, end) = folded.spans[at];
                (view.mapped.primary[start].0, view.mapped.primary[end - 1].1)
            };
            let (from, _) = folded.spans[candidate.span.start];
            let (_, to) = folded.spans[candidate.span.end - 1];
            let next = view.replaced.partition_point(|quote| *quote < from);
            let crosses = view.replaced.get(next).is_some_and(|quote| *quote < to);
            candidate.labelled_value_capture_end = candidate
                .labelled_value_capture_end
                .map(|end| primary(end.clamp(range.start + 1, range.end) - 1).1);
            candidate.span = primary(candidate.span.start).0..primary(candidate.span.end - 1).1;
            if candidate.field.is_some() {
                candidate.field = Some(reading.source.clone());
            }
            if reading.source.json_type == JsonScalarType::Number {
                candidate.field = Some(reading.source.clone());
                candidate.outcome = Some(ProtectionOutcome::ConfirmedUntransformable(
                    UntransformableReason::JsonNumberNoTextOnlyPath,
                ));
            }
            Some((candidate, reading, crosses))
        };
        let placed = extra
            .take_originals()
            .into_iter()
            .filter_map(place)
            .collect::<Vec<_>>();
        // A rule that matches without the label is judged with the value's quotes in place.
        let unlabelled = placed
            .iter()
            .filter(|(_, reading, _)| !reading.labelled)
            .map(|(c, ..)| (c.recognizer_id.clone(), c.span.start))
            .collect::<HashSet<_>>();
        let mut candidates = pool.take_originals();
        let mut matched = HashMap::new();
        for c in &candidates {
            let end = matched
                .entry((c.recognizer_id.clone(), c.span.start))
                .or_insert(c.span.end);
            *end = c.span.end.max(*end);
        }
        let context = build_context(field_name);
        let mut added = Vec::new();
        for (candidate, reading, crosses) in placed {
            let start = (candidate.recognizer_id.clone(), candidate.span.start);
            let own_reading = matched
                .get(&start)
                .is_some_and(|end| keeps_own_match(&candidate, *end, reading.escaping));
            // A number the primary view already protects needs no refusal.
            let protected_number = reading.source.json_type == JsonScalarType::Number
                && candidates.iter().any(|primary| {
                    primary.span.start <= candidate.span.start
                        && candidate.span.end <= primary.span.end
                        && self
                            .resolve_action(&primary.class, &context)
                            .action
                            .is_protective()
                });
            if !(crosses && unlabelled.contains(&start) || own_reading || protected_number) {
                added.push(candidate);
            }
        }
        // The letter of an escape is not part of the value after it: `\nalice@…`.
        let mut after_escapes = BTreeMap::<usize, Vec<(usize, &Candidate)>>::new();
        for hit in &added {
            if let Some(from) = view.escapes.get(&hit.span.start) {
                let hits = after_escapes.entry(hit.span.start).or_default();
                hits.push((*from, hit));
            }
        }
        let takes_escape_letter = |taken: &Candidate| {
            let inside = taken.span.start + 1..taken.span.end.max(taken.span.start + 1);
            after_escapes
                .range(inside)
                .flat_map(|(_, hits)| hits)
                .any(|(from, hit)| {
                    *from < taken.span.start
                        && hit.class == taken.class
                        && hit.span.end >= taken.span.end
                })
        };
        candidates.retain(|primary| !takes_escape_letter(primary));
        let added = added
            .iter()
            .filter(|hit| !takes_escape_letter(hit))
            .cloned()
            .collect::<Vec<_>>();
        let mut seen = candidates
            .iter()
            .map(|c| (c.span.start, c.span.end, c.recognizer_id.clone()))
            .collect::<HashSet<_>>();
        for candidate in added {
            let key = (
                candidate.span.start,
                candidate.span.end,
                candidate.recognizer_id.clone(),
            );
            if seen.insert(key) {
                candidates.push(candidate);
            }
        }
        *pool = crate::resolver::CandidatePool::new(candidates);
        for mut row in rejected {
            if let Some((candidate, ..)) = place(row.candidate) {
                row.candidate = candidate;
                vetoed.push(row);
            }
        }
        Ok(())
    }
}
