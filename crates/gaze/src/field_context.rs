//! Structured-field context for whole text documents.
//!
//! Two producers locate scalar fields inside a document, in its source byte coordinates:
//! a strict parse of a document that is itself one JSON object or array
//! ([`FieldEvidence::ValidatedParse`]), and the caller's context `fields` map
//! ([`FieldEvidence::CallerDeclared`]). Context alone changes no detection. A document that
//! does not parse strictly gets no parse context; nothing is ever marked non-sensitive.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use gaze_types::json_tree::{self, JsonKind, JsonNode, JsonTreeLimits};
use gaze_types::{is_inside_word, FieldEvidence, FieldPath, FieldProvenance, JsonScalarType};
use serde_json::{Map, Value};

/// Caller-declared scalar fields, located in a document by their exact value.
///
/// Built from the context JSON `fields` map: object keys and array indices form each leaf's
/// path. String and number leaves are located wherever their exact spelling occurs without
/// cutting a word; booleans, nulls and empty strings have no locatable value. Values are
/// private: `Debug` reports only the field count.
#[derive(Clone, Default)]
pub struct CallerFields(Arc<[CallerField]>);

struct CallerField {
    provenance: FieldProvenance,
    value: String,
}

impl CallerFields {
    pub fn from_map(fields: &Map<String, Value>) -> Self {
        let mut leaves = Vec::new();
        let mut pending: Vec<(FieldPath, &Value)> = fields
            .iter()
            .rev()
            .map(|(key, value)| (FieldPath::default().child(key.clone()), value))
            .collect();
        // An explicit stack keeps document order without recursing on caller nesting.
        while let Some((path, value)) = pending.pop() {
            let (json_type, value) = match value {
                Value::Object(map) => {
                    pending.extend(
                        map.iter()
                            .rev()
                            .map(|(key, value)| (path.child(key.clone()), value)),
                    );
                    continue;
                }
                Value::Array(values) => {
                    pending.extend(
                        values
                            .iter()
                            .enumerate()
                            .rev()
                            .map(|(index, value)| (path.child(index.to_string()), value)),
                    );
                    continue;
                }
                Value::String(value) => (JsonScalarType::String, value.clone()),
                Value::Number(value) => (JsonScalarType::Number, value.to_string()),
                Value::Bool(_) | Value::Null => continue,
            };
            if value.is_empty() {
                continue;
            }
            leaves.push(CallerField {
                provenance: FieldProvenance::new(path, json_type, FieldEvidence::CallerDeclared),
                value,
            });
        }
        Self(leaves.into())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for CallerFields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallerFields")
            .field("count", &self.0.len())
            .finish_non_exhaustive()
    }
}

/// Every located scalar field in `text`, sorted by range, in source byte coordinates.
pub(crate) fn document_field_spans(
    text: &str,
    caller: &CallerFields,
) -> Result<Vec<(Range<usize>, FieldProvenance)>, crate::ProtectionError> {
    let mut spans = Vec::new();
    if let Some(tree) = document_tree(text, &FieldPath::default()) {
        let arguments = argument_interiors(&tree.root);
        parsed_field_spans(tree.root, &mut spans);
        let mut remaining = MAX_ARGUMENT_OCCURRENCES;
        for (range, path) in arguments {
            let (tree, source, _) = argument_tree(text, &range, &path, &mut remaining)?;
            if !argument_interiors(&tree.root).is_empty() {
                return Err(crate::ProtectionError::Provenance);
            }
            let start = spans.len();
            parsed_field_spans(tree.root, &mut spans);
            for (range, _) in &mut spans[start..] {
                *range = source.range(range);
            }
        }
    }
    for field in caller.0.iter() {
        for (start, matched) in text.match_indices(field.value.as_str()) {
            let end = start + matched.len();
            if !is_inside_word(text, start) && !is_inside_word(text, end) {
                spans.push((start..end, field.provenance.clone()));
            }
        }
    }
    spans.sort_by_key(|(range, _)| (range.start, range.end));
    Ok(spans)
}

/// Scalar leaves of a JSON document carried as text inside one field, such as an OpenAI tool
/// call's `arguments`, in that text's byte coordinates. Each leaf's path is the carrier's path
/// followed by the leaf's own, so a labelled key inside the carried document binds exactly as
/// it would in a whole JSON document. Empty unless the text strictly parses as one JSON object
/// or array: arbitrary prose that merely contains JSON is not a carrier.
pub(crate) fn json_text_field_spans(
    text: &str,
    carrier: &FieldPath,
) -> Vec<(Range<usize>, FieldProvenance)> {
    let mut spans = Vec::new();
    if let Some(tree) = document_tree(text, carrier) {
        parsed_field_spans(tree.root, &mut spans);
    }
    spans
}

/// Bound total expansion across argument documents, counting keys as well as values.
const MAX_ARGUMENT_OCCURRENCES: usize = 100_000;

/// Locate carriers on the parsed tree: JSON pointers alone cannot tell a numeric key
/// from an array index. Empty strings have no argument bytes to inspect.
fn argument_interiors(root: &JsonNode) -> Vec<(Range<usize>, FieldPath)> {
    fn member<'a>(node: &'a JsonNode, key: &str) -> Option<&'a JsonNode> {
        let JsonKind::Object(members) = &node.kind else {
            return None;
        };
        members
            .iter()
            .find(|m| m.key.value == key)
            .map(|m| &m.value)
    }
    let mut arguments = Vec::new();
    let mut visit_function = |function: &JsonNode| {
        if let Some(arg) = member(function, "arguments") {
            if matches!(&arg.kind, JsonKind::String(s) if !s.value.is_empty()) {
                arguments.push((arg.span.start + 1..arg.span.end - 1, arg.path.clone()));
            }
        }
    };
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        match &node.kind {
            JsonKind::Object(members) => {
                for m in members {
                    match (m.key.value.as_str(), &m.value.kind) {
                        ("tool_calls", JsonKind::Array(calls)) => {
                            for function in calls.iter().filter_map(|call| member(call, "function"))
                            {
                                visit_function(function);
                            }
                        }
                        ("function_call", _) => visit_function(&m.value),
                        _ => {}
                    }
                    pending.push(&m.value);
                }
            }
            JsonKind::Array(items) => pending.extend(items),
            _ => {}
        }
    }
    arguments
}

/// Source coordinates at decoded character boundaries. Only escapes change the offset.
pub(crate) struct ArgumentSource {
    start: usize,
    escapes: Vec<(usize, usize)>,
}

impl ArgumentSource {
    pub(crate) fn range(&self, range: &Range<usize>) -> Range<usize> {
        let offset = |at| {
            let n = self.escapes.partition_point(|(end, _)| *end <= at);
            self.start + at + self.escapes[..n].last().map_or(0, |(_, extra)| *extra)
        };
        offset(range.start)..offset(range.end)
    }
}

fn argument_tree(
    text: &str,
    interior: &Range<usize>,
    path: &FieldPath,
    remaining: &mut usize,
) -> Result<(json_tree::JsonTree, ArgumentSource, String), crate::ProtectionError> {
    let raw = &text[interior.clone()];
    let decoded = crate::spelling::decode_json_string_content(raw)
        .ok_or(crate::ProtectionError::Provenance)?;
    let tree = document_tree(&decoded, path).ok_or(crate::ProtectionError::Provenance)?;
    *remaining = remaining
        .checked_sub(tree.occurrence_count)
        .ok_or(crate::ProtectionError::Provenance)?;
    Ok((
        tree,
        ArgumentSource::new(interior.start, raw, &decoded),
        decoded,
    ))
}

impl ArgumentSource {
    pub(crate) fn new(start: usize, raw: &str, decoded: &str) -> Self {
        let mut escapes = Vec::new();
        let mut src = 0;
        for (at, ch) in decoded.char_indices() {
            if raw.as_bytes()[src] == b'\\' {
                src += match raw.as_bytes()[src + 1] {
                    b'u' if ch.len_utf8() == 4 => 12, // a UTF-16 surrogate pair
                    b'u' => 6,
                    _ => 2,
                };
                let end = at + ch.len_utf8();
                escapes.push((end, src - end));
            } else {
                src += ch.len_utf8();
            }
        }
        Self { start, escapes }
    }
}

/// The field context of one stretch of a leaf, from [`field_pieces`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldPiece {
    /// The complete scalars inside this piece, in piece coordinates; possibly none.
    Spans(Vec<(Range<usize>, FieldProvenance)>),
    /// The part of one scalar that an owned token cuts. It cannot prove the whole value.
    Fragment {
        /// The cut scalar's provenance.
        field: FieldProvenance,
        /// Byte offset of this part inside the scalar.
        offset: usize,
    },
}

/// Split `gap` (a stretch of a leaf between owned tokens) so each piece carries one honest
/// field context: scalars wholly inside the gap stay complete spans, and the part of a scalar
/// that an owned token cuts becomes its own fragment piece. `spans` are disjoint, in leaf
/// coordinates, as [`crate::Pipeline::json_text_field_spans`] returns them. Empty pieces are omitted.
pub fn field_pieces(
    gap: Range<usize>,
    spans: &[(Range<usize>, FieldProvenance)],
) -> Vec<(Range<usize>, FieldPiece)> {
    let mut pieces = Vec::new();
    let mut cursor = gap.start;
    let mut contained: Vec<(Range<usize>, FieldProvenance)> = Vec::new();
    let flush = |pieces: &mut Vec<_>,
                 contained: &mut Vec<(Range<usize>, FieldProvenance)>,
                 start: usize,
                 end: usize| {
        if start < end {
            let spans = contained
                .drain(..)
                .map(|(range, provenance)| (range.start - start..range.end - start, provenance))
                .collect();
            pieces.push((start..end, FieldPiece::Spans(spans)));
        }
    };
    let mut ordered: Vec<_> = spans.iter().collect();
    ordered.sort_by_key(|(range, _)| (range.start, range.end));
    for (range, provenance) in ordered {
        if range.is_empty() || range.end <= gap.start || gap.end <= range.start {
            continue;
        }
        if gap.start <= range.start && range.end <= gap.end {
            contained.push((range.clone(), provenance.clone()));
            continue;
        }
        let cut = range.start.max(gap.start)..range.end.min(gap.end);
        flush(&mut pieces, &mut contained, cursor, cut.start);
        pieces.push((
            cut.clone(),
            FieldPiece::Fragment {
                field: provenance.clone(),
                offset: cut.start - range.start,
            },
        ));
        cursor = cut.end;
    }
    flush(&mut pieces, &mut contained, cursor, gap.end);
    pieces
}

/// Strict, bounded parse of a whole JSON object or array.
fn document_tree(text: &str, path: &FieldPath) -> Option<json_tree::JsonTree> {
    if !matches!(text.trim_start().as_bytes().first(), Some(b'{' | b'[')) {
        return None;
    }
    gaze_types::perf_count!("document_json_parses", 1);
    // Unlike the proxy codec, keys may be non-ASCII: German and other locale keys are fields.
    json_tree::parse_at(text.as_bytes(), JsonTreeLimits::default(), path).ok()
}

/// Scalar leaves in source coordinates. String ranges exclude their quotes.
fn parsed_field_spans(root: JsonNode, spans: &mut Vec<(Range<usize>, FieldProvenance)>) {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        let JsonNode {
            path, span, kind, ..
        } = node;
        let (range, json_type) = match kind {
            JsonKind::Object(members) => {
                pending.extend(members.into_iter().rev().map(|member| member.value));
                continue;
            }
            JsonKind::Array(values) => {
                pending.extend(values.into_iter().rev());
                continue;
            }
            JsonKind::String(_) => (span.start + 1..span.end - 1, JsonScalarType::String),
            JsonKind::Number(_) => (span, JsonScalarType::Number),
            JsonKind::Bool(_) => (span, JsonScalarType::Bool),
            JsonKind::Null => (span, JsonScalarType::Null),
        };
        if !range.is_empty() {
            spans.push((
                range,
                FieldProvenance::new(path, json_type, FieldEvidence::ValidatedParse),
            ));
        }
    }
}

/// Carriers a token may not replace in a document that strictly parses as JSON: number
/// literals, and object keys (the interior of the key literal, in source spelling). Each
/// carries the path of the value it holds or names. `None` when the document does not parse.
pub(crate) struct JsonCarriers {
    pub(crate) numbers: Vec<(Range<usize>, FieldPath)>,
    pub(crate) keys: Vec<(Range<usize>, FieldPath)>,
}

pub(crate) fn json_carriers(text: &str) -> Result<Option<JsonCarriers>, crate::ProtectionError> {
    document_tree(text, &FieldPath::default())
        .map(|tree| collect_carriers(text, tree.root, true))
        .transpose()
}

fn collect_carriers(
    text: &str,
    root: JsonNode,
    include_arguments: bool,
) -> Result<JsonCarriers, crate::ProtectionError> {
    let mut carriers = JsonCarriers {
        numbers: Vec::new(),
        keys: Vec::new(),
    };
    if include_arguments {
        let mut remaining = MAX_ARGUMENT_OCCURRENCES;
        for (range, path) in argument_interiors(&root) {
            let (tree, source, decoded) = argument_tree(text, &range, &path, &mut remaining)?;
            let nested = collect_carriers(&decoded, tree.root, false)?;
            let lift = |(range, path): (Range<usize>, FieldPath)| (source.range(&range), path);
            carriers
                .numbers
                .extend(nested.numbers.into_iter().map(lift));
            carriers.keys.extend(nested.keys.into_iter().map(lift));
        }
    }
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        match node.kind {
            JsonKind::Object(members) => {
                for member in members {
                    if let Some(key) = key_interior(text.as_bytes(), member.value.span.start) {
                        carriers.keys.push((key, member.value.path.clone()));
                    }
                    pending.push(member.value);
                }
            }
            JsonKind::Array(values) => pending.extend(values),
            JsonKind::Number(_) => carriers.numbers.push((node.span, node.path)),
            _ => {}
        }
    }
    Ok(carriers)
}

/// The key literal's interior before a member value starting at `value_start`, walking back
/// over `"key" :` in a document the strict parser accepted.
fn key_interior(bytes: &[u8], value_start: usize) -> Option<Range<usize>> {
    let mut at = value_start;
    let skip_ws = |at: &mut usize| {
        while *at > 0 && bytes[*at - 1].is_ascii_whitespace() {
            *at -= 1;
        }
    };
    skip_ws(&mut at);
    (at > 0 && bytes[at - 1] == b':').then_some(())?;
    at -= 1;
    skip_ws(&mut at);
    (at > 0 && bytes[at - 1] == b'"').then_some(())?;
    let end = at - 1;
    let mut start = end;
    while start > 0 {
        start -= 1;
        if bytes[start] == b'"' {
            let escapes = bytes[..start]
                .iter()
                .rev()
                .take_while(|b| **b == b'\\')
                .count();
            if escapes % 2 == 0 {
                return Some(start + 1..end);
            }
        }
    }
    None
}

/// Translate source ranges into a normalized view of the same text.
///
/// `source_spans[i]` is the source range of normalized byte `i`; both ends are monotone. A
/// range keeps the normalized bytes whose source lies wholly inside it. Ranges that become
/// empty or would split a normalized character are dropped rather than guessed.
pub(crate) fn project_to_normalized(
    spans: &[(Range<usize>, FieldProvenance)],
    source_spans: &[(usize, usize)],
    normalized: &str,
) -> Vec<(Range<usize>, FieldProvenance)> {
    spans
        .iter()
        .filter_map(|(range, field)| {
            let start = source_spans.partition_point(|(from, _)| *from < range.start);
            let end = source_spans.partition_point(|(_, to)| *to <= range.end);
            (start < end && normalized.is_char_boundary(start) && normalized.is_char_boundary(end))
                .then(|| (start..end, field.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests;
