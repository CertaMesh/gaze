//! Structured-field context for whole text documents.
//!
//! Two producers locate scalar fields inside a document, in its source byte coordinates:
//! a strict parse of a document that is itself one JSON object or array
//! ([`FieldEvidence::ValidatedParse`]), and the caller's context `fields` map
//! ([`FieldEvidence::CallerDeclared`]). Context alone changes no detection. A document that
//! does not parse strictly gets no parse context; nothing is ever marked non-sensitive.
//!
//! A string value that is itself one strict JSON object or array carries its own fields. They
//! are located the same way, however deeply such documents nest, up to a fixed level.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gaze_types::json_tree::{self, JsonKind, JsonNode, JsonTree, JsonTreeError, JsonTreeLimits};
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

/// Whether a field path binds a structured field label. A carrier under a label is one labelled
/// value, so its own fields stay out.
type IsLabel<'a> = &'a dyn Fn(&[&str]) -> bool;

/// Every located scalar field in `text`, sorted by range, in source byte coordinates.
pub(crate) fn document_field_spans(
    text: &str,
    caller: &CallerFields,
    is_label: IsLabel<'_>,
) -> Result<Vec<(Range<usize>, FieldProvenance)>, crate::ProtectionError> {
    let mut spans = json_text_field_spans(text, &FieldPath::default(), is_label)?;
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

/// Scalar leaves of a JSON document in `text`'s byte coordinates, sorted and disjoint. Each
/// leaf's path is `carrier` followed by its own, so a labelled key inside a document carried by
/// a field, such as an OpenAI tool call's `arguments`, binds exactly as it would in a whole JSON
/// document. A string value that carries a document yields that document's leaves instead of
/// itself. Empty unless the text strictly parses as one JSON object or array: arbitrary prose
/// that merely contains JSON is not a carrier.
pub(crate) fn json_text_field_spans(
    text: &str,
    carrier: &FieldPath,
    is_label: IsLabel<'_>,
) -> Result<Vec<(Range<usize>, FieldProvenance)>, crate::ProtectionError> {
    let mut spans = locate(text, carrier, is_label, false)?
        .map(|located| located.scalars)
        .unwrap_or_default();
    spans.sort_by_key(|(range, _)| (range.start, range.end));
    Ok(spans)
}

/// Bound total expansion across carried documents, counting keys as well as values.
const MAX_CARRIED_OCCURRENCES: usize = 100_000;

/// Documents may carry documents this many times over. A string that carries one more refuses.
/// Backslash escaping doubles with every level, so what a serializer writes never gets this deep.
/// Escapes spelled `\u005c` grow by a constant instead, and only this limit bounds their work.
const MAX_CARRIED_LEVELS: usize = 32;

/// Everything located in one text and in the documents it carries, in `text`'s coordinates.
#[derive(Default)]
struct Located {
    scalars: Vec<(Range<usize>, FieldProvenance)>,
    keys: Vec<(Range<usize>, FieldPath)>,
}

/// One document still to walk: the text itself, or one carried inside it.
struct Document<'a> {
    root: JsonNode,
    text: Cow<'a, str>,
    source: Option<Rc<CarriedSource>>,
    level: usize,
    /// Tool calls here must hold parseable arguments. True for the text itself and for tool
    /// arguments inside it; a document in any other string is ordinary data.
    strict: bool,
}

/// Walk `text` and every document it carries. `None` when `text` is not a document. Each level
/// decodes and parses at most the bytes of the level above, so work stays linear in `text`.
fn locate(
    text: &str,
    path: &FieldPath,
    is_label: IsLabel<'_>,
    with_keys: bool,
) -> Result<Option<Located>, crate::ProtectionError> {
    // The caller already holds `text`, so its size bounds the parse. Depth keeps its limit.
    let limits = JsonTreeLimits::default()
        .with_max_body_bytes(text.len())
        .with_max_nodes(text.len())
        .with_max_string_bytes(text.len())
        .with_max_number_bytes(text.len());
    let tree = match document_tree(text, path, limits) {
        Some(Ok(tree)) => tree,
        Some(Err(error)) if !is_plain_text(error) => {
            return Err(crate::ProtectionError::Provenance)
        }
        _ => return Ok(None),
    };
    let mut located = Located::default();
    let mut remaining = MAX_CARRIED_OCCURRENCES;
    let mut documents = vec![Document {
        root: tree.root,
        text: Cow::Borrowed(text),
        source: None,
        level: 0,
        strict: true,
    }];
    while let Some(document) = documents.pop() {
        let Document {
            root,
            text,
            source,
            level,
            strict,
        } = document;
        let arguments = if strict {
            call_arguments(&root)
        } else {
            HashSet::new()
        };
        let lift = |range: Range<usize>| match &source {
            Some(source) => source.range(range),
            None => range,
        };
        let mut nodes = vec![root];
        while let Some(node) = nodes.pop() {
            let JsonNode {
                path,
                occurrence,
                span,
                kind,
            } = node;
            let (range, json_type) = match kind {
                JsonKind::Object(members) => {
                    for member in members {
                        if with_keys {
                            if let Some(key) =
                                key_interior(text.as_bytes(), member.value.span.start)
                            {
                                located.keys.push((lift(key), member.value.path.clone()));
                            }
                        }
                        nodes.push(member.value);
                    }
                    continue;
                }
                JsonKind::Array(values) => {
                    nodes.extend(values);
                    continue;
                }
                // String ranges exclude their quotes.
                JsonKind::String(string) => {
                    let interior = span.start + 1..span.end - 1;
                    let required = arguments.contains(&occurrence);
                    let carried =
                        carried_tree(&string.value, &path, required, level, is_label, remaining)?;
                    if let Some(tree) = carried {
                        remaining = remaining
                            .checked_sub(tree.occurrence_count)
                            .ok_or(crate::ProtectionError::Provenance)?;
                        let source = CarriedSource::new(
                            &text[interior.clone()],
                            interior.start,
                            &string.value,
                            source.clone(),
                        );
                        documents.push(Document {
                            root: tree.root,
                            text: Cow::Owned(string.value),
                            source: Some(Rc::new(source)),
                            level: level + 1,
                            strict: required,
                        });
                        continue;
                    }
                    (interior, JsonScalarType::String)
                }
                JsonKind::Number(_) => (span, JsonScalarType::Number),
                JsonKind::Bool(_) => (span, JsonScalarType::Bool),
                JsonKind::Null => (span, JsonScalarType::Null),
            };
            if !range.is_empty() {
                located.scalars.push((
                    lift(range),
                    FieldProvenance::new(path, json_type, FieldEvidence::ValidatedParse),
                ));
            }
        }
    }
    Ok(Some(located))
}

/// Whether a failed parse means that the text is no document, not that a limit stopped it.
fn is_plain_text(error: JsonTreeError) -> bool {
    matches!(
        error,
        JsonTreeError::InvalidUtf8 | JsonTreeError::InvalidJson | JsonTreeError::DuplicateObjectKey
    )
}

/// The document a string value carries, if any. A value that only looks like one is ordinary
/// text, unless a tool call requires it to parse. A value past a parse, occurrence or level
/// limit refuses, because its fields would go unread. The occurrence budget caps the parse.
fn carried_tree(
    value: &str,
    path: &FieldPath,
    required: bool,
    level: usize,
    is_label: IsLabel<'_>,
    remaining: usize,
) -> Result<Option<JsonTree>, crate::ProtectionError> {
    if !required && (!opens_document(value) || is_label(&path.segments())) {
        return Ok(None);
    }
    let limits = JsonTreeLimits::default()
        .with_max_nodes(remaining)
        .with_max_number_bytes(value.len());
    match document_tree(value, path, limits) {
        Some(Ok(tree)) if level < MAX_CARRIED_LEVELS => Ok(Some(tree)),
        Some(Err(error)) if !required && is_plain_text(error) => Ok(None),
        _ => Err(crate::ProtectionError::Provenance),
    }
}

/// The occurrences of the tool-call `arguments` strings in one parsed document. Locate them on
/// the tree: JSON pointers alone cannot tell a numeric key from an array index. Empty strings
/// have no argument bytes to inspect.
fn call_arguments(root: &JsonNode) -> HashSet<usize> {
    fn member<'a>(node: &'a JsonNode, key: &str) -> Option<&'a JsonNode> {
        let JsonKind::Object(members) = &node.kind else {
            return None;
        };
        members
            .iter()
            .find(|m| m.key.value == key)
            .map(|m| &m.value)
    }
    let mut arguments = HashSet::new();
    let mut visit_function = |function: &JsonNode| {
        if let Some(arg) = member(function, "arguments") {
            if matches!(&arg.kind, JsonKind::String(s) if !s.value.is_empty()) {
                arguments.insert(arg.occurrence);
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

/// Maps a carried document's decoded text back to the outermost text, one escaping level at a
/// time. Only escapes change an offset, so the map records decoded boundaries after each one.
struct CarriedSource {
    start: usize,
    escapes: Vec<(usize, usize)>,
    outer: Option<Rc<CarriedSource>>,
}

impl CarriedSource {
    /// `raw` is the string literal's interior, which starts at `start` in the text around it.
    fn new(raw: &str, start: usize, decoded: &str, outer: Option<Rc<Self>>) -> Self {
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
        Self {
            start,
            escapes,
            outer,
        }
    }

    fn range(&self, range: Range<usize>) -> Range<usize> {
        let offset = |at: usize| {
            let n = self.escapes.partition_point(|(end, _)| *end <= at);
            self.start + at + self.escapes[..n].last().map_or(0, |(_, extra)| *extra)
        };
        let range = offset(range.start)..offset(range.end);
        match &self.outer {
            Some(outer) => outer.range(range),
            None => range,
        }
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

/// Keys that qualify the value of the object holding them and name nothing themselves, in
/// [`gaze_types::normalize::fold_field_label`] form. Schema bounds stay out: `minimum` and
/// `maximum` limit a value and `default` is nobody's, so an `age` property may declare them.
const QUALIFIER_KEYS: [&str; 25] = [
    "id",
    "value",
    "values",
    "number",
    "num",
    "no",
    "nr",
    "const",
    "enum",
    "items",
    "anyof",
    "oneof",
    "allof",
    "home",
    "work",
    "office",
    "business",
    "private",
    "personal",
    "primary",
    "secondary",
    "main",
    "other",
    "preferred",
    "current",
];
const MAX_QUALIFIER_BYTES: usize = 32;

fn is_qualifier(key: &str) -> bool {
    key.len() <= MAX_QUALIFIER_BYTES
        && QUALIFIER_KEYS.contains(&gaze_types::normalize::fold_field_label(key).as_str())
}

/// The nearest key above a scalar and, when that key is only a qualifier, the nearest ancestor
/// that names something. Array indices name nothing.
pub fn member_names<'a>(segments: &[&'a str]) -> (Option<&'a str>, Option<&'a str>) {
    let mut keys = segments
        .iter()
        .rev()
        .copied()
        .filter(|key| key.len() > 20 || !key.bytes().all(|b| b.is_ascii_digit()));
    let nearest = keys.next();
    let ancestor = match nearest {
        Some(key) if is_qualifier(key) => keys.find(|key| !is_qualifier(key)),
        _ => None,
    };
    (nearest, ancestor)
}

/// Whether `text` opens like a JSON object or array, the only documents that carry fields.
fn opens_document(text: &str) -> bool {
    matches!(text.trim_start().as_bytes().first(), Some(b'{' | b'['))
}

/// Strict, bounded parse of a whole JSON object or array. `None` for any other text.
fn document_tree(
    text: &str,
    path: &FieldPath,
    limits: JsonTreeLimits,
) -> Option<Result<JsonTree, JsonTreeError>> {
    if !opens_document(text) {
        return None;
    }
    gaze_types::perf_count!("document_json_parses", 1);
    // Unlike the proxy codec, keys may be non-ASCII: German and other locale keys are fields.
    Some(json_tree::parse_at(text.as_bytes(), limits, path))
}

/// Carriers a token may not replace in a document that strictly parses as JSON: number
/// literals, and object keys (the interior of the key literal, in source spelling). Each
/// carries the path of the value it holds or names. Documents carried inside string values
/// count too. `None` when the document does not parse.
pub(crate) struct JsonCarriers {
    pub(crate) numbers: Vec<(Range<usize>, FieldPath)>,
    pub(crate) keys: Vec<(Range<usize>, FieldPath)>,
}

pub(crate) fn json_carriers(
    text: &str,
    is_label: IsLabel<'_>,
) -> Result<Option<JsonCarriers>, crate::ProtectionError> {
    let located = locate(text, &FieldPath::default(), is_label, true)?;
    Ok(located.map(|located| JsonCarriers {
        numbers: located
            .scalars
            .into_iter()
            .filter(|(_, field)| field.json_type == JsonScalarType::Number)
            .map(|(range, field)| (range, field.path))
            .collect(),
        keys: located.keys,
    }))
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
