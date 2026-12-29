//! A second, read-only view of located string fields: each value decoded and beside its field
//! name, as rules read it in a plain JSON document. Escapes and the quoting of a carried
//! document hide both from the primary view. Hits rejoin the ordinary candidate pool in
//! primary coordinates, so a token replaces the value's own source spelling and restores it.

use super::*;
use crate::field_context::member_names;
use crate::normalize::NormalizedText;
use gaze_types::{FieldContext, FieldProvenance, JsonScalarType};
use std::borrow::Cow;

/// Longer names label nothing the rules know.
const MAX_LABEL_BYTES: usize = 128;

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

    fn identity(text: &str, start: usize) -> Self {
        let mut mapped = Self::default();
        for (at, ch) in text.char_indices() {
            mapped.push(ch, (start + at, start + at + ch.len_utf8()));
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

/// Every reading of the located strings, one per line, and where each value sits in it.
#[derive(Default)]
struct FieldView {
    mapped: Mapped,
    values: Vec<(Range<usize>, FieldProvenance)>,
}

impl FieldView {
    /// Whether the primary view already shows `label` directly before the value.
    fn shows(primary: &str, start: usize, label: &str) -> bool {
        primary[..start]
            .strip_suffix('"')
            .map(str::trim_end)
            .and_then(|before| before.strip_suffix(':'))
            .map(str::trim_end)
            .and_then(|before| before.strip_suffix('"'))
            .and_then(|before| before.strip_suffix(label))
            .is_some_and(|before| before.ends_with('"') && !before.ends_with("\\\""))
    }

    fn add(&mut self, label: Option<&str>, value: &Mapped, field: &FieldProvenance) {
        for ch in label
            .map_or(Cow::Borrowed("\""), |label| {
                Cow::Owned(format!("\"{label}\":\""))
            })
            .chars()
        {
            self.mapped.push(ch, (0, 0));
        }
        let start = self.mapped.text.len();
        let mut before = None;
        let mut chars = value.text.char_indices().peekable();
        while let Some((at, ch)) = chars.next() {
            // A quote inside the value must not end it for a rule that reads to the quote.
            let after = chars.peek().map(|(_, ch)| *ch);
            let shown = match ch {
                '"' if before.is_some_and(char::is_alphanumeric)
                    && after.is_some_and(char::is_alphanumeric) =>
                {
                    '_'
                }
                '"' => ' ',
                _ => ch,
            };
            self.mapped.push(shown, value.primary[at]);
            before = Some(ch);
        }
        self.values
            .push((start..self.mapped.text.len(), field.clone()));
        self.mapped.push('"', (0, 0));
        self.mapped.push('\n', (0, 0));
    }

    /// `standalone` is a whole leaf: already decoded, with no field name around it.
    fn read(
        &mut self,
        primary: &str,
        range: Range<usize>,
        field: &FieldProvenance,
        standalone: bool,
    ) {
        let Some(text) = primary.get(range.clone()).filter(|text| !text.is_empty()) else {
            return;
        };
        if field.json_type != JsonScalarType::String {
            return;
        }
        let segments = field.path.segments();
        let (name, ancestor) = member_names(&segments);
        let labels = || {
            name.into_iter().chain(ancestor).filter(|label| {
                label.len() <= MAX_LABEL_BYTES && !label.contains(['"', '\\', '\n'])
            })
        };
        let mut value = Mapped::identity(text, range.start);
        // A leaf cannot say how many documents carry it, so read every level it decodes at.
        let mut decoded = false;
        loop {
            let mut labelled = false;
            for label in labels() {
                if decoded || standalone || !Self::shows(primary, range.start, label) {
                    self.add(Some(label), &value, field);
                }
                labelled = true;
            }
            if decoded && !labelled {
                self.add(None, &value, field);
            }
            match value.unescaped().filter(|_| !standalone) {
                Some(next) => value = next,
                None => break,
            }
            decoded = true;
        }
    }
}

impl Pipeline {
    /// `field` is in `normalized` coordinates. A fragment cannot establish a whole value, so it
    /// has no such reading.
    pub(super) fn add_field_views(
        &self,
        normalized: &NormalizedText,
        field: Option<FieldContext<'_>>,
        ctx: &DetectContext<'_>,
        pool: &mut crate::resolver::CandidatePool,
        vetoed: &mut Vec<crate::validator_veto::VetoedCandidate>,
    ) -> Result<()> {
        let mut view = FieldView::default();
        match field {
            Some(FieldContext::WholeInput(field)) => {
                view.read(&normalized.text, 0..normalized.text.len(), field, true);
            }
            Some(FieldContext::Spans(fields)) => {
                for (range, field) in fields {
                    view.read(&normalized.text, range.clone(), field, false);
                }
            }
            _ => {}
        }
        if view.values.is_empty() {
            return Ok(());
        }
        // Decoding can produce separators and invisible characters the primary view folds.
        let folded = normalize(&view.mapped.text);
        let fields = project_to_normalized(&view.values, &folded.spans, &folded.text);
        let mut view_ctx = DetectContext::new(ctx.locale_chain, ctx.dictionaries)
            .with_source_spans(&folded.spans)
            .with_fields(FieldContext::Spans(&fields));
        view_ctx.structured_carrier = true;
        // Rules only: a learned detector must not judge a text nobody sent.
        let (mut extra, rejected) = self
            .registry
            .deterministic_only()
            .detect_candidate_pool(&folded.text, &view_ctx)?;
        let place = |mut candidate: Candidate| {
            let at = fields.partition_point(|(range, _)| range.end < candidate.span.end);
            let (range, _) = fields.get(at)?;
            if candidate.span.is_empty() || candidate.span.start < range.start {
                return None;
            }
            // Digits joined over a removed invisible character are weak evidence; the encoded
            // view judges those. Here only a complete value can be one.
            let joined = folded.spans[candidate.span.clone()]
                .windows(2)
                .any(|pair| pair[0].1 < pair[1].0);
            if joined && candidate.span != *range {
                return None;
            }
            let primary = |at: usize| {
                let (start, end) = folded.spans[at];
                (view.mapped.primary[start].0, view.mapped.primary[end - 1].1)
            };
            candidate.labelled_value_capture_end = candidate
                .labelled_value_capture_end
                .map(|end| primary(end.clamp(range.start + 1, range.end) - 1).1);
            candidate.span = primary(candidate.span.start).0..primary(candidate.span.end - 1).1;
            Some(candidate)
        };
        let mut candidates = pool.take_originals();
        let mut seen = candidates
            .iter()
            .map(|c| (c.span.start, c.span.end, c.recognizer_id.clone()))
            .collect::<std::collections::HashSet<_>>();
        for candidate in extra.take_originals().into_iter().filter_map(place) {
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
            if let Some(candidate) = place(row.candidate) {
                row.candidate = candidate;
                vetoed.push(row);
            }
        }
        Ok(())
    }
}
