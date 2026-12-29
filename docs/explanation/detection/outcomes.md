# Protection outcomes and field evidence

Gaze declares four typed outcomes in `gaze_types::outcome` so sensitivity and
replacement safety can be evaluated separately:

- `Protected` describes a sensitive value that can be substituted reversibly.
- `NonSensitive(reason)` requires evidence that the position is not sensitive.
- `PossiblySensitive(reason)` records uncertainty about a value or its binding.
- `ConfirmedUntransformable(reason)` identifies confirmed sensitivity without a
  safe reversible rendering. Privacy-enforcing consumers must refuse it.

The bundled `field_labelled` recognizers (`customer_id.field`,
`employee_id.field`, `record_id.field`) produce them; see
[Field-labelled record IDs](#field-labelled-record-ids). Caller record
admission separately refuses unsafe short values at enforcing boundaries with
the closed `caller_value_too_short` reason. Owner-side eval instead warns and
measures. `Candidate.outcome == None` denotes the legacy protected-candidate
contract. It does not prove that an input contains no other sensitive values.

`FieldProvenance` carries a field path, its original JSON scalar type, and the
source of that context. Caller-declared context and validated parsing provide
the strongest evidence. A fence language, filename extension, content type, or
tool name is only a hint. A hint alone can never justify `Protected` or
`NonSensitive`.

`FieldContext::WholeInput` describes one scalar input. `FieldContext::Spans`
describes scalar fields by half-open UTF-8 byte ranges in the detection input.
Producers must translate ranges when normalizing that input. `DetectContext::new`
sets no field context; `with_fields` attaches it explicitly.

### Whole-document field context

Every text clean (`gaze clean`, the daemon, library `RawDocument::Text`) passes
`FieldContext::Spans` to recognizers when it can locate fields. It has two
producers:

- `ValidatedParse`: the document strictly parses as one JSON object or array.
  Every scalar leaf becomes a span. A string's span covers its literal interior,
  still in escaped source spelling. Numbers, booleans and nulls cover their
  literal.
- `CallerDeclared`: string and number leaves of the context JSON `fields` map
  are located wherever their exact spelling occurs without cutting a word.
  Object keys and array indices form the path.

The parser is `gaze_types::json_tree`, the strict parser the Anthropic codec
uses. It refuses duplicate keys, lone surrogates, trailing bytes and limit
overruns. Unlike the codec, `gaze clean` accepts non-ASCII keys. A document
that does not parse strictly gets no parse context and keeps legacy detection.
It is never marked `NonSensitive`. Spans are projected onto the normalized
detection input; a range that would split a normalized character is dropped.
`field_labelled` recognizers bind this context.

A string value that is itself one strict JSON object or array is a document too:
Responses `arguments`, a tool message's JSON `content`, or a JSON body stored
in a string. Its scalars become spans in place of the string, with ranges mapped
through every level of escaping. Documents may nest eight levels deep. A string
that carries one more level, or that passes the parser's or the shared
100,000-occurrence limit, refuses with `Provenance`, because its fields would go
unread. A string that does not parse strictly stays ordinary text, except
non-empty Chat Completions `tool_calls[].function.arguments` and
`function_call.arguments`, which must parse.

### String values and their field names

Escapes and nesting change how a value looks to a text rule. For each located
string value, Gaze therefore also reads the decoded value beside its field name,
as a plain JSON document would show it. Only rules run on this reading. A hit
inside the value competes with every other candidate, and its token replaces the
value's own source bytes, so restore stays byte-exact. The name never changes.
A token stands for the source spelling: a date sent as `01\/02\/1980` is restored
with its backslashes, also where a model reuses the token in its reply.

Numbers written as plain digits are read beside their field name too. A token
would change a number's type, so a hit that the ordinary reading does not already
protect refuses with `json_number_no_text_only_path`.

The field name is the nearest object key; array indices are skipped. When that
key only qualifies its parent, the nearest ancestor that names something is read
too, as in `{"phone": {"value": …}}`. `field_labelled` recognizers then bind that
ancestor, so `{"customer_id": {"primary": …}}` is a customer ID. The qualifiers are `id`, `value`, `values`,
`number`, `num`, `no`, `nr`, `const`, `enum`, `items`, `anyOf`, `oneOf`, `allOf`,
`home`, `work`, `office`, `business`, `private`, `personal`, `primary`,
`secondary`, `main`, `other`, `preferred` and `current`.

Reading every level of escaping can multiply a value, and an array repeats its
name beside every element. Text refuses with `Provenance` when its decoded values
pass four times its own size plus 1 MiB, or the names beside them sixteen times
plus 1 MiB. That includes compact arrays of numbers under a long name. Text that
opens more than 128 nested objects or arrays refuses the same way, because its
fields would go unread.

Reasons contain closed variants rather than input values. Field paths store
unescaped JSON-pointer segments without scalar values. Object keys can contain
PII, so path Debug and Display hide their text. Path serialization retains the
segments for trusted structural consumers and requires a separate disclosure
policy at untrusted boundaries. `ProtectionError::Untransformable` names the
first refused field and lists every further one in `others`, in document order.

## Field-labelled record IDs

A `field_labelled` recognizer binds a scalar by its structured label. Labels
compare through the shared detection normalization, so a fullwidth key or one
containing a default-ignorable code point such as U+200B binds like its ASCII
spelling; rulepack validation rejects generic labels (`id`, `value`, `uuid`, …)
in the same folded form. Array indices are transparent anywhere in the path:
`{"customer_id": [{"value": …}]}` binds, while the parent is always the nearest
object key, so `{"customer_id": [{"meta": {"value": …}}]}` does not.

Only a whole leaf can prove a complete identifier. When a session-owned token
splits a labelled leaf, each remaining fragment's identifier bytes are
`PossiblySensitive(label_value_shape_unclear)`, never `Protected`; the owned
token keeps its authority. The rest of the identifier is therefore protected,
refused or passed with an audit row, as `[outcomes]` says.

| Leaf | Evidence | Outcome |
|---|---|---|
| string, digit-bearing, at most 40 bytes and four groups | validated parse or caller | `Protected`, whole leaf |
| any other string | validated parse or caller | `PossiblySensitive(label_value_shape_unclear)` |
| any | hint only | `PossiblySensitive(label_binding_unproven)` |
| JSON number | validated parse or caller | `ConfirmedUntransformable(json_number_no_text_only_path)` |
| boolean or null | any | none |

The pipeline enforces outcomes on the raw candidate pool, after validator veto
and before conflict resolution, token allocation or output, so no overlapping
candidate can discard a refusal and nothing is staged first. Refusals are
collected rather than raised at the first stage: a direct refusal waits for the
repeat-value sweep below, and one typed error names every refused field of the
input, direct and repeat alike (a leaf split by owned tokens is the exception;
see Known limits). A confirmed
untransformable candidate refuses the input. `[outcomes] possibly_sensitive`
protects (default), refuses with `no_safe_rendering`, or passes with an audit
row; a possibly sensitive JSON number refuses under `protect`. A class the
policy preserves has nothing to refuse. Possible and confirmed protection
stay distinct in the audit row and the final protection trace.

A field-bound value enters the session with rule evidence, so the repeat-value
sweep copies it elsewhere in the document and in later turns. A copy may not
become a token inside a JSON number or object key, in the document itself or in
one a string carries: a repeat that is or
overlaps such a literal (`731284`, `-731284`, `731284.5`, a key
`C-731284:EUR`) refuses, typed (`json_number_no_text_only_path` for a number,
`no_safe_rendering` for a key), before any token is minted. Splitting the
literal would corrupt the document, and dropping the copy would ship the bound
identifier's bytes raw. The sweep's length floors still apply, so short values
never trigger it.

Boundaries apply the same contract. Anthropic `tool_use.input` numbers pass
typed scalar admission: each number is scanned as a whole leaf with its path,
so an unlabelled number nothing detects is forwarded unchanged and a labelled
one refuses. Gemini and OpenAI legacy routes scan every forwarded number the
same way. MCP keeps refusing undeclared numbers with `UndeclaredNumber`.

A string whose whole text strictly parses as one JSON object or array is a
JSON-text carrier: an OpenAI `tool_calls[].function.arguments` or Responses
`arguments` string, a JSON tool result, or an MCP string argument. Its scalars
get validated-parse context, the carrier's path followed by their own, which
is the same evidence a whole-document clean uses. Labelled strings inside
protect and the inner document stays valid; labelled numbers refuse with
`json_number_no_text_only_path`. Documents nested inside a carrier bind the same
way, up to the same limits. `Pipeline::json_text_field_spans` locates them and
`ProtectionContext::with_field_spans` attaches them. A carrier whose own key is
a label, such as `customer_id` holding JSON text, is one labelled value: it
keeps that binding as a whole, as a whole-document clean does. When owned tokens split
such a string, scalars wholly between tokens stay complete and the part of a
scalar cut by a token is a fragment, as above.

### Known limits

These are not protected surfaces. Each keeps today's legacy detection.

- JSON inside prose. A string that does not strictly parse as one JSON object
  or array as a whole, such as prose quoting JSON, has no field context.
- Strict-parse fallback. Duplicate keys, malformed JSON and NDJSON fail the
  strict parse, so the document falls back to legacy detection and labelled
  values there are not bound.
- Escaped and decoded spellings. The repeat sweep matches the raw spelling, so
  an escaped copy (`C\u002D731284`) and a decoded copy (`C-731284`) of a bound
  value are not joined, in either direction.
- Owned-token remainders under `pass_audited`. The bytes beside an owned token
  in a labelled leaf are possibly sensitive, even when they form a complete
  identifier shape, because the token's raw value may be part of the
  identifier. The default `protect` tokenizes them, and `refuse` refuses; under
  `possibly_sensitive = "pass_audited"` they are forwarded raw with a
  `possibly_sensitive` audit row. Adopters who choose `pass_audited` accept that.
- Repeats inside a split JSON-text carrier. When owned tokens split a JSON-text
  carrier, a repeat of a bound value inside one of its numbers is not refused:
  it is tokenized, which leaves that inner document invalid (never raw).
- Refusals in a split leaf. When owned tokens split a leaf, its pieces are
  protected in order and the first refusal fails the leaf, so the typed error
  names that piece's refused fields, not every refused field of the leaf. The
  leaf still fails closed.

## Audit metadata

`RedactionEntry::with_protection_outcome` sets two closed labels together:
`outcome` identifies the category and `outcome_reason` identifies the reason.
`protected` and `possibly_sensitive` remain separate even when both use a
protection action. `protection_outcome()` rebuilds the typed decision and
rejects missing or mismatched reason families. Typed SQLite reads enforce the
same pairing. Family ambiguity stays in `AmbiguityRecord`.

`with_field_provenance` copies only `field_path_depth` and `field_evidence`.
JSON object keys can contain PII, so audit entries never copy the path segments.
The depth column counts unescaped JSON-pointer segments, with zero for the root.
It leaves room for a separate path identifier under a future disclosure policy.
Evidence contains only closed variants, including the kind of an unvalidated hint.

A refusal row keeps the candidate's own outcome and reason: a possibly
sensitive value refused under `possibly_sensitive = "refuse"` stays
`possibly_sensitive` with its reason, and only a swept repeat without a typed
outcome records `confirmed_untransformable` with the refusal reason. Every
refusal row carries `provenance_stage = "primary_pipeline.outcome_refusal"`,
which records the refusal disposition separately and is filterable through the
existing `provenance_stage` column.

`SqliteLogger` adds these four nullable columns to existing databases. Existing
rows retain NULL metadata, and read-only queries support databases that have not
been migrated. A NULL outcome is legacy metadata, not a confirmed decision.
New fields are omitted from serialized `RedactionEntry` when absent.
The pipeline writes them on every field-bound winner, refusal and
`pass_audited` row.

The restricted audit projection includes the four value-free columns.
`gaze audit query` and `gaze audit export` accept `--outcome` and
`--outcome-reason`. Filters use canonical snake_case labels and also accept
kebab-case spellings. Filters combine with AND and omit rows with NULL labels.
