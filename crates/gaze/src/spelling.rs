//! How a manifest value is spelled in the text it was captured from.
//!
//! The manifest stores a value in its source spelling, the exact bytes the recognizer captured.
//! For a value captured inside a JSON string literal of a JSON document (a tool result, a JSON
//! text block), those bytes are JSON-escaped: `Robert \"Bob\" Smith`, `M\u00fcller`. Restore
//! into plain text writes the source bytes back. Restore into a decoded JSON value needs the
//! value a JSON parser reads, so the session records which spelling each token was minted with.

use std::{cell::OnceCell, ops::Range};

use serde::{Deserialize, Serialize};

/// The spelling a manifest value had where its token was first minted.
///
/// Recorded once, when the token is minted, and never changed: a later capture of the same bytes
/// in a different syntax reuses the token and keeps the first reading.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SourceSpelling {
    /// The captured bytes are the value.
    #[default]
    Plain,
    /// The value was captured inside a JSON string literal, and its escapes change it: the
    /// manifest holds the escaped spelling, and JSON-decoding it yields the value.
    JsonEscaped,
}

impl SourceSpelling {
    pub(crate) fn is_plain(&self) -> bool {
        matches!(self, Self::Plain)
    }
}

/// Decodes `raw` as the contents of a JSON string literal.
///
/// `None` when `raw` is not valid string content (a lone `"` or `\`, a raw control character, a
/// truncated escape).
pub(crate) fn decode_json_string_content(raw: &str) -> Option<String> {
    serde_json::from_str::<String>(&format!("\"{raw}\"")).ok()
}

/// Whether a manifest value can carry [`SourceSpelling::JsonEscaped`]: it decodes, and decoding
/// changes it. Values without an escape read the same either way and stay plain.
pub(crate) fn is_json_escaped_spelling(raw: &str) -> bool {
    raw.contains('\\') && decode_json_string_content(raw).is_some_and(|decoded| decoded != raw)
}

/// Source delimiters for chat aliases, which also occur in prose containing
/// JSON. Keep this separate from manifest spelling: an island is not a document.
#[derive(Debug, Default)]
pub(crate) struct ChatEdges {
    quotes: Vec<usize>,
    keys: Vec<usize>,
    escapes: Vec<Range<usize>>,
    islands: Vec<Range<usize>>,
    encoded: Vec<(Range<usize>, ChatEdges)>,
}

impl ChatEdges {
    fn scan(text: &str, document: bool) -> Option<Self> {
        let mut edges = Self::default();
        let bytes = text.as_bytes();
        if document
            || (text.trim_start().starts_with('"')
                && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok())
        {
            edges.record(text, 0..bytes.len(), 0)?;
            return Some(edges);
        }
        let mut at = 0;
        // Retry inside malformed prefixes, but bound total parser work even
        // for many nested, unterminated arrays. Fail closed on exhaustion.
        let mut budget = text.len().saturating_mul(8);
        while let Some(next) = text[at..].find(['{', '[']) {
            let start = at + next;
            let mut input = &bytes[start..];
            let mut doc = serde_json::Deserializer::from_reader(&mut input)
                .into_iter::<serde::de::IgnoredAny>();
            if !matches!(doc.next(), Some(Ok(_))) {
                budget = budget.checked_sub(bytes.len() - start - input.len())?;
                at = start + 1;
                continue;
            }
            at = start + doc.byte_offset();
            edges.record(text, start..at, 0)?;
            edges.islands.push(start..at);
        }
        Some(edges)
    }

    fn record(&mut self, text: &str, island: Range<usize>, depth: usize) -> Option<()> {
        let bytes = text.as_bytes();
        let first = self.quotes.len();
        let mut pos = island.start;
        while pos < island.end {
            match bytes[pos] {
                b'"' => self.quotes.push(pos),
                b'\\' => {
                    let width = match &bytes[pos..island.end] {
                        // A UTF-16 surrogate pair is one indivisible scalar.
                        [b'\\', b'u', b'd' | b'D', b'8' | b'9' | b'a' | b'A' | b'b' | b'B', _, _, b'\\', b'u', ..] => {
                            12
                        }
                        [b'\\', b'u', ..] => 6,
                        _ => 2,
                    };
                    self.escapes.push(pos..pos + width);
                    pos += width;
                    continue;
                }
                _ => {}
            }
            pos += 1;
        }
        // A serialized tool argument can contain several leaves inside one
        // outer literal. Check repeats against the decoded geometry as well.
        for (index, pair) in self.quotes[first..].chunks_exact(2).enumerate() {
            if depth > 0 && text[pair[1] + 1..].trim_start().starts_with(':') {
                self.keys.push(index);
            }
            let range = pair[0] + 1..pair[1];
            let raw = &text[range.clone()];
            if !raw.trim_start().starts_with(['{', '[', '\\']) {
                continue;
            }
            let decoded = decode_json_string_content(raw)?;
            if !decoded.trim_start().starts_with(['{', '['])
                || serde_json::from_str::<serde::de::IgnoredAny>(&decoded).is_err()
            {
                continue;
            }
            if depth >= 8 {
                return None;
            }
            let mut child = Self::default();
            child.record(&decoded, 0..decoded.len(), depth + 1)?;
            child.project(&crate::field_context::ArgumentSource::new(
                range.start,
                raw,
                &decoded,
            ));
            self.encoded.push((range, child));
        }
        Some(())
    }

    fn project(&mut self, source: &crate::field_context::ArgumentSource) {
        for q in &mut self.quotes {
            *q = source.range(&(*q..*q + 1)).start;
        }
        for escape in &mut self.escapes {
            *escape = source.range(escape);
        }
        for (range, child) in &mut self.encoded {
            *range = source.range(range);
            child.project(source);
        }
    }

    fn encoded_at(&self, span: &Range<usize>) -> Option<&Self> {
        let next = self.encoded.partition_point(|(r, _)| r.end < span.end);
        self.encoded
            .get(next)
            .filter(|(r, _)| r.start <= span.start)
            .map(|(_, child)| child)
    }

    /// Outside the recognized tool argument paths, the field parser has no
    /// provenance for nested numbers or keys. Only string values are safe.
    pub(crate) fn unsafe_encoded_repeat(&self, span: &Range<usize>) -> bool {
        self.encoded_at(span).is_some_and(|child| {
            let before = child.quotes.partition_point(|&q| q < span.start);
            before.is_multiple_of(2)
                || child.keys.binary_search(&(before / 2)).is_ok()
                || child.unsafe_encoded_repeat(span)
        })
    }

    pub(crate) fn containing_island(&self, span: &Range<usize>) -> Option<&Range<usize>> {
        let next = self.islands.partition_point(|island| island.end < span.end);
        self.islands
            .get(next)
            .filter(|island| island.start <= span.start)
    }

    pub(crate) fn crosses_literal(&self, span: &Range<usize>) -> bool {
        let before = self.quotes.partition_point(|&q| q < span.start);
        let through = self.quotes.partition_point(|&q| q < span.end);
        // Preserve an island entirely inside a plain display name. Only a
        // literal owning one endpoint can separate it from the other.
        (before != through && (before % 2 == 1 || through % 2 == 1))
            || self
                .encoded_at(span)
                .is_some_and(|child| child.crosses_literal(span))
    }

    pub(crate) fn cuts_escape(&self, span: &Range<usize>) -> bool {
        [span.start, span.end].into_iter().any(|edge| {
            let next = self.escapes.partition_point(|r| r.end <= edge);
            self.escapes.get(next).is_some_and(|r| r.start < edge)
        }) || self
            .encoded_at(span)
            .is_some_and(|child| child.cuts_escape(span))
    }
}

/// The string-literal contents of a text that is a whole JSON document.
///
/// Empty for any other text, including prose that merely contains JSON: only a text that parses
/// as one JSON object or array gives its string literals an unambiguous JSON reading.
#[derive(Debug, Default)]
pub(crate) struct JsonStringLiterals<'a> {
    text: &'a str,
    document: bool,
    chat: OnceCell<Option<ChatEdges>>,
    /// Byte ranges between the quotes of every string literal, keys included, in order.
    contents: Vec<Range<usize>>,
}

impl<'a> JsonStringLiterals<'a> {
    pub(crate) fn scan(text: &'a str) -> Self {
        if !matches!(text.trim_start().as_bytes().first(), Some(b'{' | b'['))
            || serde_json::from_str::<serde::de::IgnoredAny>(text).is_err()
        {
            return Self {
                text,
                ..Self::default()
            };
        }
        // The text is valid JSON, so outside a literal a `"` always opens one, and inside a
        // literal a `\` always starts a two-byte-or-longer escape whose second byte is ASCII.
        let bytes = text.as_bytes();
        let mut contents = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'"' {
                let start = index + 1;
                index = start;
                while bytes[index] != b'"' {
                    index += if bytes[index] == b'\\' { 2 } else { 1 };
                }
                contents.push(start..index);
            }
            index += 1;
        }
        Self {
            text,
            contents,
            document: true,
            chat: OnceCell::new(),
        }
    }

    pub(crate) fn is_document(&self) -> bool {
        self.document
    }

    fn containing_literal(&self, span: &Range<usize>) -> Option<&Range<usize>> {
        let after = self
            .contents
            .partition_point(|literal| literal.end < span.end);
        self.contents
            .get(after)
            .filter(|literal| literal.start <= span.start && span.end <= literal.end)
    }

    pub(crate) fn chat_edges(&self) -> Result<&ChatEdges, crate::ProtectionError> {
        self.chat
            .get_or_init(|| ChatEdges::scan(self.text, self.document))
            .as_ref()
            .ok_or(crate::ProtectionError::UnsupportedCoverage)
    }

    /// The spelling of `raw`, captured at `span` of the scanned text.
    pub(crate) fn spelling(&self, span: &Range<usize>, raw: &str) -> SourceSpelling {
        let Some(literal) = self.containing_literal(span) else {
            return SourceSpelling::Plain;
        };
        if self.text.get(span.clone()) != Some(raw) {
            return SourceSpelling::Plain;
        }
        let Some(decoded) = decode_json_string_content(raw).filter(|decoded| decoded != raw) else {
            return SourceSpelling::Plain;
        };
        // A valid prefix ends between complete escapes, including a complete surrogate pair.
        // Decoding both prefixes establishes the capture's offsets in the parsed string.
        let (Some(before), Some(through), Some(value)) = (
            decode_json_string_content(&self.text[literal.start..span.start]),
            decode_json_string_content(&self.text[literal.start..span.end]),
            decode_json_string_content(&self.text[literal.clone()]),
        ) else {
            return SourceSpelling::Plain;
        };
        if value.get(before.len()..through.len()) == Some(decoded.as_str()) {
            SourceSpelling::JsonEscaped
        } else {
            SourceSpelling::Plain
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spelling_of(text: &str, raw: &str) -> SourceSpelling {
        let start = text.find(raw).expect("raw in text");
        JsonStringLiterals::scan(text).spelling(&(start..start + raw.len()), raw)
    }

    #[test]
    fn capture_must_not_start_in_the_middle_of_an_escape() {
        assert_eq!(
            spelling_of(r#"{"path":"\\new"}"#, r"\new"),
            SourceSpelling::Plain
        );
    }

    #[test]
    fn captures_with_partial_escape_boundaries_keep_source_bytes() {
        for (document, raw) in [
            (r#"{"a":"x\n\\tail"}"#, r"x\n\"),
            (r#"{"a":"x\n\u0041"}"#, r"x\n\u00"),
            (r#"{"a":"\u0041\n"}"#, r"0041\n"),
            (r#"{"a":"x\n\uD83D\uDE00"}"#, r"x\n\uD83D"),
            (r#"{"a":"\uD83D\uDE00\n"}"#, r"\uDE00\n"),
            (r#"{"a":"\uD83D\uDE00\n"}"#, r"DE00\n"),
        ] {
            assert_eq!(spelling_of(document, raw), SourceSpelling::Plain, "{raw}");
        }
    }

    #[test]
    fn complete_escape_boundaries_match_the_parsed_value_slice() {
        let document = r#"{"a":"pré\\path\u0041\uD83D\uDE00\nsuffix"}"#;
        for raw in [r"\\path", r"\u0041", r"\uD83D\uDE00", r"\n"] {
            assert_eq!(spelling_of(document, raw), SourceSpelling::JsonEscaped);
        }
    }

    #[test]
    fn escaped_values_inside_a_json_document_literal_are_json_spelled() {
        let document = r#"{"a": "Robert \"Bob\" Smith", "b": ["M\u00fcller"]}"#;
        assert_eq!(
            spelling_of(document, r#"Robert \"Bob\" Smith"#),
            SourceSpelling::JsonEscaped
        );
        assert_eq!(
            spelling_of(document, r"M\u00fcller"),
            SourceSpelling::JsonEscaped
        );
        let keyed = r#"{"Robert \"Bob\" Smith": 1}"#;
        assert_eq!(
            spelling_of(keyed, r#"Robert \"Bob\" Smith"#),
            SourceSpelling::JsonEscaped
        );
    }

    #[test]
    fn values_that_decode_unchanged_or_sit_outside_a_literal_stay_plain() {
        // No escape: both readings agree.
        assert_eq!(
            spelling_of(r#"{"a": "Robert Smith"}"#, "Robert Smith"),
            SourceSpelling::Plain
        );
        // Prose is not a JSON document, whatever it contains.
        assert_eq!(
            spelling_of(
                r#"note {"a": "Robert \"Bob\" Smith"}"#,
                r#"Robert \"Bob\" Smith"#
            ),
            SourceSpelling::Plain
        );
        // A broken document has no reading.
        assert_eq!(
            spelling_of(r#"{"a": "Robert \"Bob\" Smith""#, r#"Robert \"Bob\" Smith"#),
            SourceSpelling::Plain
        );
        // A span across two literals is in neither.
        let document = r#"{"a": "x\"", "b": "\"y"}"#;
        assert_eq!(
            spelling_of(document, r#"\"", "b": "\""#),
            SourceSpelling::Plain
        );
        // A span ending in half an escape does not decode.
        assert_eq!(
            spelling_of(r#"{"a": "path\\more"}"#, r"path\"),
            SourceSpelling::Plain
        );
    }
}
