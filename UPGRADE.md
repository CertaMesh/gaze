# Upgrading Gaze

Migration steps for package `gaze-pii` (Rust library `gaze`).
[CHANGELOG.md](CHANGELOG.md) records release changes.

## How this file is organized

Releases run newest first. Read “Action required” entries in full;
“Additive” entries need no action. Each release starts with a short checklist.

## Pre-1.0 promise

Before 1.0, [minor versions may break APIs][semver-pre1]. Breaking changes also
appear in CHANGELOG. Non-exhaustive enums and typed errors prevent
silent runtime mismatches. The
[API stability and semver policy](docs/reference/api-stability.md) lists what
stays stable from 1.0.

The 1.0.0 prereleases, starting with 1.0.0-beta.1, preview that promise. A
later 1.0.0 prerelease may still change a stable surface; each change is listed
here. The promise binds from the final 1.0.0.

Upgrades must preserve reliability, reversibility, agentic fit, trust and
integration ease. Older minor-version manifests must restore on newer minors;
there are no exceptions.

[semver-pre1]: https://semver.org/spec/v2.0.0.html#spec-item-4

## Reversibility statement (every upgrade)

Report older manifests failing restore as `reversibility-regression`.
This is a critical defect. Never re-tokenize stored manifests to migrate.

---

## v0.17.x → v1.0.0-beta.1

Cargo selects a prerelease only when you name it, for example
`gaze-pii = "=1.0.0-beta.1"` or
`cargo install gaze-cli --locked --version 1.0.0-beta.1`. A requirement such
as `gaze-pii = "0.17"` keeps resolving to v0.17. Pin the beta exactly with `=`
and install with `--locked`: a plain `"1.0.0-beta.1"` also matches later
betas, which may still change stable surfaces.

### Upgrade order

1. Upgrade every snapshot reader before its writers. Test restore with a
   saved session. A v0.17 reader cannot read new v7 or v8 snapshots, so keep
   a compatible reader available if you roll back. Never send snapshots to a model.
2. Update Rust matches and MCP host integrations below. Give each MCP
   conversation its own session. Keep older snapshots for restore even if an
   opaque host class requires a fresh conversation.
3. Declare only trusted tools in `[proxy].restore_tools`. Check that other
   tool arguments still contain tokens. Handle `SafetyNetFallback` as a
   refusal; never retry by forwarding the original input.
4. Test against your provider before switching traffic. Anthropic requests
   containing bare identifiers such as `toolu_1` can fail with HTTP 502
   `InvalidToken` before dispatch. See the [supported workflows](docs/reference/f1-supported-workflows.md)
   and [issue #994](https://github.com/CertaMesh/gaze/issues/994).

### Action required: install the pinned OPF checkpoint

`gaze clean`, `gaze eval`, `gaze daemon` and `gaze index` now compare the OpenAI
Privacy Filter checkpoint with the pinned bundle digest before they start `opf`,
as `gaze setup --safety-net opf` already did. Any other checkpoint is refused:
`gaze clean`, `gaze eval` and `gaze index ingest` exit `3` with
`{"error":"SafetyNet","exit":3,"variant":"ModelIntegrityMismatch"}`, `gaze daemon`
answers with the same variant, and `gaze index search` exits `2` with
`index search failed closed`. With `--safety-net-registry`, a failed OPF check
can surface as `Runtime` instead. To diagnose either generic error, set
`OPF_CHECKPOINT` to the directory you passed at runtime and run
`gaze setup --safety-net opf` in a setup-enabled build. Builds without the
`safety-net-openai` feature are unaffected.

- Install the pinned checkpoint with `scripts/fetch/fetch-openai-privacy-filter.sh`,
  which now downloads Hugging Face revision
  `7ffa9a043d54d1be65afb281eddf0ffbe629385b`, or check an existing one with
  `gaze setup --safety-net opf`.
- If you build Gaze with `safety-net-openai`, the command line no longer runs
  a checkpoint you fine-tuned or converted yourself: `gaze clean`, `gaze eval`,
  `gaze daemon` and `gaze index` refuse it, and the CLI has no option to accept
  another digest. Library callers can keep their own checkpoint by passing
  its bundle digest to
  `SubprocessOpenAiFilterConfig::with_expected_checkpoint_bundle_sha256`.
  Keep the pinned checkpoint separate from your own: pass
  `--checkpoint-dir` with an empty directory to the fetch script, set
  `OPF_CHECKPOINT` to that directory for setup and point `--opf-checkpoint`
  there at runtime. Extra `.safetensors` files also cause a refusal because OPF
  opens every weight shard in the directory.

The CLI reads the full checkpoint, including the 2.8 GB `model.safetensors`,
before each OPF launch, including subsequent documents in a batch, so each OPF check
starts more slowly than in v0.17. Detection output with the pinned checkpoint
does not change.

### Behavior change: more memory on busy servers

The Nym safety net now scores a request's windows on two worker threads, and
Nym runs from concurrent requests no longer wait for each other. On the F8
laptop envelope this cuts p99 turn latency by 204 ms for 133 MB more resident
memory. A server that handles several requests at once can use more
memory than with v0.17. Measure your peak resident memory before you switch
traffic. The CLI, daemon and proxy have no setting for the worker count;
library callers can lower it with `NymConfig::with_window_workers`, or with
`GAZE_NYM_WINDOW_WORKERS` through `NymConfig::from_env`.

### Known limitation: re-cleaning misses its target

Re-cleaning a whole conversation takes about 2.9 seconds at p95 on the F8
laptop envelope, against a 2-second target. Faster re-cleaning is planned after
v1.0.

### Action required: build with Rust 1.100 or later

All workspace crates now declare Rust 1.100 as their minimum, including the
dashboard (previously 1.85; the other crates required 1.89). If you build
from source on an older Rust minor version, upgrade your compiler and CI images
before updating Gaze. The repository pins Rust 1.100.1; install that version
with `rustup toolchain install 1.100.1`. Prebuilt binaries do not require Rust.

### Action required: expect documents without readable text

`gaze document clean`, `gaze_document::clean` and the MCP `gaze_read_file` tool
now replace all text extracted from a PDF, PNG or JPG with tokens. Labels,
headings and prose were readable before.

- Do not parse labels in `clean.md` or `clean_markdown`. Gaze no longer adds a
  final newline. Do not trim the Markdown if you need an exact restore.
- `gaze document clean` and `gaze_document::clean` write a new
  `owner/session.json`. Keep it private; it contains the original text. To
  restore, run `gaze restore --session-file owner/session.json` on the Markdown.
- Write each run to a fresh owner directory. Gaze refuses to replace an existing
  `session.json`: the CLI exits `5` and the library returns `DocumentError::Io`.
- Clean documents to disk on macOS or Linux. Other systems cannot create the
  owner-only session file, so cleaning refuses there.
- `gaze_read_file` writes no session file, so the three points above do not
  apply to it. With `gaze mcp serve`, the original text stays in memory and is
  lost when the connection ends. Use `gaze document clean` if you need to
  restore the text later.
- With `gaze_read_file`, values that only the MCP server's own rules recognized,
  such as customer IDs and IBANs, now carry a `Custom:document_text` token
  instead of their own class. They stay hidden.

### Action required: match the first-class `PiiClass` variants

Every class a shipped rulepack emits is now its own `PiiClass` variant, for
example `PiiClass::Phone`, `PiiClass::Iban` and `PiiClass::PostalCode`.
Collision-family classes are `PiiClass::Ambiguous(family)`, holding the family
name without the `family:` prefix. `PiiClass::Custom(String)` remains for
classes that Gaze does not ship.

- `PiiClass` is now `#[non_exhaustive]`. A `match` on it outside `gaze-types`
  needs an unguarded wildcard arm. A guard such as `_ if class.is_custom_like()`
  can precede that arm, but cannot replace it. Protect unknown classes or
  refuse the operation.
  Minor releases may add a variant for each newly shipped class; the
  `shipped-class-coverage` gate makes every shipped class a variant.
- `PiiClass::custom("phone")`, `from_policy_name("custom:phone")`,
  `from_canonical_str("custom:phone")` and serde all return `PiiClass::Phone`.
  A hand-built `PiiClass::Custom("phone".into())` compares, orders and hashes
  equal to `PiiClass::Phone`, but a pattern `PiiClass::Custom(name) if name ==
  "phone"` no longer matches parsed classes. Match the variant instead, or
  compare `class.to_canonical_str()` with `"custom:phone"`.
- `as_custom_name()` returns `None` for first-class and family variants. Use
  `legacy_custom_name()` for the name after `custom:`, `as_family_name()` for
  a family, and `is_custom_like()` to test for every non-built-in class.
- Equal values can differ on `as_custom_name()`: `Custom("family:x")` equals
  `Ambiguous("x")`, but only the first returns a custom name. Constructors and
  parsers normalize, so read classes through `as_family_name()` and
  `legacy_custom_name()` rather than matching on the `Custom` or `Ambiguous`
  variant.
- `Debug` output of `PiiClass` changed. A class that printed `Custom("phone")`
  now prints `Phone`, and a family prints `Ambiguous("x")`. Update `{:?}`
  assertions and any code that matches error messages built with `Debug`. Use
  `legacy_debug_label()` for the old spelling.

The wire format is unchanged. Tokens stay `Custom:phone_1`, audit and policy
names stay `custom:phone`, serde stays `{"Custom":"phone"}`, and stored
manifests restore as before. Safety-net `raw_label` audit values and the
rulepack and class-map error messages keep the old `Custom("phone")` spelling.

### Action required: add a wildcard arm to five growing enums

These public enums are now `#[non_exhaustive]`, so a 1.x minor release can
add a variant. A `match` on them outside their defining crate needs a wildcard
arm. Make that arm fail closed:

- `gaze_types::SafetyNetRefusalReason`: an unknown reason is still a refusal.
  Record `as_str()` and keep the span refused; never treat it as allowed.
- `gaze_types::nym::NymLabel`: an unknown label is still a detection. Protect
  the span (tokenize or refuse); never drop it. `NymLabel::ALL` and
  `NymLabel::parse` are unchanged.
- `gaze::SafetyNetPolicyBackend`: an unknown backend is still a configured
  safety net. Refuse to run without it; never treat it as `None`.
- `gaze::RegistryBuildError`: an unknown variant is still a build failure.
- `gaze::ManifestSweepError`: an unknown variant means the sweep refused, so
  fail the request.

Constructing and comparing these values is unchanged, as are serde, wire and
audit spellings. Detection output does not change. `RecordMatchKind`,
`EvidenceKind`, `JsonKind`, `FieldPiece`, `PrefixCacheWriteMode` and the
versioned `*V1` wire enums stay exhaustive; see the
[API stability policy](docs/reference/api-stability.md#growing-enums).

### Action required: match typed `gaze index ingest` refusals

`gaze index ingest` no longer reports refusals as free text. Scripts that read
its stderr see the same errors as `gaze clean`:

- An untransformable value exits `8` with `{"error":"Untransformable",...}`
  instead of `PolicyConfig` (exit `2`) with a `detail` string.
- A failing safety net exits `3` with
  `{"error":"SafetyNet","exit":3,"variant":"<variant>"}`, such as
  `InvalidOutput` or `Timeout`, instead of `SafetyNetConfig` with a `detail`
  string.

Rust callers of `gaze-token-bridge`: `BridgeError` is now `#[non_exhaustive]`
and gains `Untransformable(UntransformableReason)`, `SafetyNet(SafetyNetError)`
and `SafetyNetSuspects { count }`. They replace the `Session` strings
"failed to clean corpus text: …" for those errors and
"safety net reported N possible ingest leak(s)". Match the variants instead of
the message, and add a wildcard arm that treats an unknown variant as a refusal:
nothing was ingested. Detection output and the index format do not change.

### Action required: expect refusals where the safety net used to redact

The default safety-net fallback changed from `redact` to `refuse`. Output is
now either fully restorable or refused: where Gaze used to write a one-way
`[REDACTED:<class>]` marker, `gaze clean`, `gaze eval` and `gaze index ingest`
exit `3` with
`{"error":"SafetyNetFallback","exit":3,"reason":"safety_net_fallback_<reason>"}`,
`gaze daemon` answers `"error":"SafetyNetFallback"` with the same `reason`, and
Rust callers of `SafetyNetPolicy::default()` or `clean_with_safety_net*` get
`Error::SafetyNetFallback(reason)`. A residual that used to ship raw in the leak
report, such as a sub-word, is now refused too. Suspects the resolve pass can
tokenize are unaffected.

- To keep the old behavior, pass `--safety-net-fallback redact` (index ingest:
  `--on-residual redact`) or `SafetyNetPolicy::new(SafetyNetMode::Resolve,
  SafetyNetFallback::Redact)`. Markers remain one-way and never restore.
- Handle the refusal like any other typed refusal: retry without the flagged
  content, or route it to a human. Scripts that matched `"error":"Pipeline"` for
  a `--safety-net-fallback strict` refusal now see `"SafetyNetFallback"`.
- `match` on `SafetyNetFallback` needs an arm for the new `Refuse` variant if it
  does not already have a wildcard (the enum is `#[non_exhaustive]`).

Manifests and snapshots are unchanged; older manifests still restore.

### Action required: expect refusals for JSON values Gaze cannot replace

Gaze now reads JSON values together with their field names, also in documents
stored inside string values such as tool arguments. It tokenizes detected
strings in place. Where it cannot replace a detected value, it refuses the
document or request:

- `json_number_no_text_only_path`: the proxy detects a JSON number, alone or
  with its field name, for example a phone number sent as a number. `gaze clean`
  refuses this way for labelled record IDs, for numbers in stored documents and
  for numbers under a qualifier such as `{"phone": {"home": …}}`. Send the value
  as a string where the route can rewrite it.
- `no_safe_rendering`: on the OpenAI and Gemini proxy routes, an object key of
  the request matches a rule, such as an email address used as a key, or a
  detected string is in a position the route does not rewrite. Move the value
  out of the key or that position.
- `const` and `enum` literals in tool schemas are read with their property name.
  A detected number refuses with `json_number_no_text_only_path`. On the Anthropic
  route a detected string refuses with `ControlWouldMutate`, for example a word
  list under a `password` property. Remove such literals from the schema.
- OpenAI Responses requests refuse when tool arguments or tool output contain a
  detected value, because that route does not rewrite them. The error is
  `UnsurfacedPii` or `Refused`. Use Chat Completions if these strings must carry
  such values.
- `Provenance`: a document nests more than 32 strings deep or more than 128
  objects or arrays deep, holds more than 100,000 keys and values in stored
  documents, or passes the [size limits for reading values with their
  names](docs/explanation/detection/outcomes.md#string-values-and-their-field-names).
  `gaze clean` reports this as `{"error":"Pipeline","exit":3}`. Split the document
  or nest it less deeply.

The proxy reports the first two and `Provenance` inside `refusal`; see
[field names in structured requests](docs/explanation/proxy/proxy-runtime.md#field-names-in-structured-requests).
Test representative requests, including your tool definitions, before you switch
traffic. This change does not alter manifests or snapshots; older manifests still
restore.

### Action required: declare the tools whose proxy arguments restore

Proxy restore is now sink-scoped, like the MCP bridge. Before, the proxy restored
originals into every tool call's arguments (Anthropic `tool_use.input`, OpenAI
`tool_calls[].function.arguments` and Responses `function_call`/`mcp_call`
arguments, Gemini `functionCall.args`), so originals reached any tool or
external service the model chose. Tool results, documents, reasoning and
Gemini thought summaries also restored.

Now only the assistant text the client shows its user restores by default.
Tool arguments restore only for tools you declare; everything else keeps its
tokens. An agent that must act on original values in a tool call needs that
tool declared:

```toml
[proxy]
restore_tools = ["save_contact"]
```

Library users call `ProxyConfig::with_restore_tools(["save_contact"])`. Names
match exactly. Custom `ProviderAdapter` implementations must classify each
response surface with `PiiSurface::with_sink`; an unclassified surface is
`RestoreSink::Withheld` and keeps its tokens. Code that builds `PiiSurface` with
a struct literal must add `sink` or use `PiiSurface::new`. Adapters whose
streamed tool arguments do not name their tool implement
`ProviderAdapter::sse_event_tool_calls`.

Two streamed positions keep their tokens even for a declared tool, because they
cannot be tied to one tool name: OpenAI Responses `*_arguments.done` events
(read the restored arguments from the deltas, `output_item.done`, or
`response.completed`) and tool input streamed through the legacy Anthropic
adapter. The direct Anthropic profile that `gaze proxy serve` uses restores
streamed input for declared tools. A tool-call stream renamed by a later chunk,
including a chunk whose call index cannot be read, keeps its tokens. `gaze proxy serve` rejects
empty or padded `restore_tools` names at startup.

### Action required: stop depending on `gaze-model-setup`

The `gaze-model-setup` crate is no longer published; its code moved into
`gaze-cli`. Rust callers of `install_ner_bundle`, `install_nym_bundle`,
`install_gliner_dob_bundle` or the `default_*_model_dir` helpers should run
`gaze setup` (or `gaze setup --non-interactive --model-dir <dir>`) instead, or
keep the last published `gaze-model-setup` 0.17 release pinned. The bundle
pins and verification (`gaze_recognizers::verify_davlan_ner_bundle`,
`gaze_recognizers::verify_gliner_dob_bundle` and
`gaze_recognizers::safety_net::nym::verify_nym_bundle`) are unchanged.

### Action required: detect NER through `NerRecognizer`

`gaze_recognizers::NerDetector` no longer implements `gaze_types::Detector`.
Its `detect` panicked on a backend failure, and both `detect` and `try_detect`
ignored the configured score threshold and returned spans without a score or
recognizer version. `NerDetector::load`, `load_with_options`, `locale`,
`backend_kind` and `recognizer_version_id` are no longer public, and the
detector holds no threshold or locale. Each NER candidate still carries the
recognizer version id.

Load NER with `NerRecognizer::load_with_options` (or
`NerRecognizer::load_pinned_davlan` for the pinned Davlan bundle) and register
it with `Pipeline::builder().recognizer(..)`. It applies `NerOptions::threshold`,
records the score and recognizer version on each candidate, and returns a
backend failure as `DetectError::Backend` instead of panicking. Policy
`[ner].locale` is still accepted and logged; NER detection never depended on
it. `NerDetector::verify_artifacts`, `merge_bio_spans` and
`merge_bio_span_results` are unchanged.

### Action required: expect strict restore to refuse malformed token spellings

`gaze restore` (strict is the default) and daemon v1 `restore` now refuse text
containing a malformed token spelling with `UnknownToken` (exit 3), as the
library strict restore and daemon v2 already did. Besides spellings without an
ordinal such as `<deadbeef:Email_>`, this covers bare class tags such as
`<name>`, `<Email>`, `<organization>` or `<custom:x>` in model output. Closing
tags such as `</name>` are unaffected. To keep such text, ask the model not to
emit those tags, escape them, or restore with `--restore-mode tolerant`.

### Action required: handle caller-context dictionary refusals

`dictionary_bundle_from_context` and `DictionaryBundleExt::from_context` now
return `Result<DictionaryBundle, UntransformableReason>`. Propagate the result
with `?` before passing the bundle to a manually built pipeline. Unsafe short
caller values refuse with `CallerValueTooShort`, including when another record
value is accepted. Policy assembly also refuses by default through
`BuildError::Untransformable`.

Observer-only tools must explicitly inspect `Context::untransformable_reason()`,
warn without caller values, and clear `record_value_rejections` before conversion
or assembly. Owner-side `gaze eval` makes this choice explicitly.

### Behavior change: declared spellings satisfy looser record kinds

An occurrence closer to a declared record value now satisfies every looser
enabled kind in `record_match_kinds`. By default, an unlisted single name such
as `Qorvex` is protected in its declared spelling as well as in other letter
cases, and a same-case full name with extra spaces is protected like its
upper-case copy. Before, these spellings could stay raw. Common single names
still need corroboration, and that set now includes English given names that
are also ordinary words (`Summer`, `Dawn`): a declared `Summer` that appears
alone, without a neighbouring record name or NER person evidence, stays raw in
every letter case. Restore is unchanged. A list such as
`{"name_single": ["case_folded"]}` now also protects exact occurrences; to
protect only one spelling, list only the stricter kind.

### Action required: update proxy adapters and field-path readers

Custom `ProviderAdapter::request_pii_surfaces` implementations now return
`RequestSurfaces<'a>` instead of `Vec<PiiSurface<'a>>`. Convert an existing vector
with `RequestSurfaces::from(strings)`. Iteration yields all stored string targets.
Numbers are not rewrite targets and have no retained inventory in this version.
The existing residual scan still controls numeric admission.

`PiiSurface` and `RequestSurfaces` are now `#[non_exhaustive]`. Construct a surface
with `PiiSurface::new(path, text, syntax)` and attach parsed provenance through its
optional `field` member. Its `field_path` is now `CoveragePath`. Convert a legacy
string with `.into()` and call `.to_legacy_string()` only when you need the legacy
spelling.
Materializing every descendant spelling copies ancestor bytes for each call.
Debug output hides path keys.

`FieldPath::segments()` now returns `Vec<&str>` instead of `&[String]`. Replace
`.segments().iter().map(String::as_str)` with `.segments().into_iter()`.
`FieldPath::child(segment)` shares its ancestors. JSON serialization still uses
an array of unescaped segments.

`ProtectionContext::with_field` attaches a complete scalar location.
`with_field_fragment(field, offset)` instead marks a fragment at a byte offset in
the original leaf. `FieldContext::Fragment` cannot establish a whole-value match.
When owned tokens split a `with_field` leaf, `protect_text_transaction` passes
each gap between them as a `Fragment` at that gap's leaf offset.
`Pipeline::resolve_boundary_text_transaction_in_context` accepts this context for
strict boundary protection. Recognizers must handle absent context and translate
fragment offsets through their normalized source spans.

These APIs carry provenance only. They do not enable structured-field detection
or change restore, audit, or admission policy.


### Action required: construct audit filters from defaults

`gaze-audit::AuditFilter` and `AuditLogRow` are now `#[non_exhaustive]`.
Replace filter struct literals with `let mut filter = AuditFilter::default();`
and assign each desired field. Obtain audit rows from `SqliteLogger::query`;
replace exhaustive row patterns with patterns containing `..`.

### Action required: update recognizer context and protection error usage

Rust adopters must account for these public API changes:

- `DetectContext.fields` changes from `&'a ()` to `Option<FieldContext<'a>>`.
  Handle `None` when reading it, and attach context with
  `DetectContext::new(locales, dictionaries).with_fields(field_context)`.
- `ProtectionError` no longer implements `Copy`. Use `.clone()` when you need
  an owned error, or match by reference to keep borrowing it.
- `ProtectionError::as_str` now takes `&self`. Replace
  `.map(ProtectionError::as_str)` over owned errors with
  `.map(|error| error.as_str())`; ordinary `error.as_str()` calls need no change.
- Replace numeric casts of `ProtectionError` with `as_str()` or a match.
  `Untransformable` carries data, so an integer cast no longer compiles.
- An exhaustive `match` on `gaze_proxy::ProxyErrorCode` needs an arm for the new
  `ProviderOriginPii`: the provider's response was refused, so never forward it.
  An exhaustive `match` on `gaze_assembly::BuildError` needs an arm for the new
  `Untransformable`: treat it as a build failure.
- If you store numeric casts of `BoundedRestoreError`, `LabelledValueScanReason`
  or `ProxyErrorCode`, decode old records using the version that wrote them.
  The same number can now mean a different variant. Match by name and assign
  your own stable codes. Treat unknown errors as refusals.

| Enum | Variant | 0.17.0 | 1.0 |
| --- | --- | ---: | ---: |
| `BoundedRestoreError` | `CapExceeded` | 1 | 3 |
| `BoundedRestoreError` | `MalformedToken` | 2 | 4 |
| `LabelledValueScanReason` | `DateBoundary` | 1 | 2 |
| `LabelledValueScanReason` | `LabelBoundary` | 2 | 3 |
| `LabelledValueScanReason` | `OtherClassBoundary` | 3 | 4 |
| `ProxyErrorCode` | `OpaqueMediaUninspected` to `ProtectionRefused`, in declaration order (each moves up by one) | 23 to 48 | 24 to 49 |

Bundled `field_labelled` recognizers now produce `ProtectionOutcome` values.
If you receive `ProtectionError::Untransformable { reason, field_path, others }`,
refuse the operation. Never forward the original input. `others` lists additional
refused fields in document order. See [Protection outcomes and field
evidence](docs/explanation/detection/outcomes.md) for `FieldProvenance` and
`FieldContext`.

### Breaking: trusted snapshot version 8 for private host identifiers

MCP private class and dictionary labels now use domain-separated HMAC identifiers
under a dedicated random session key. Identical names have stable labels within
one session and different labels in independent sessions. No original identifier
is retained for this translation. Record-generated dictionary names receive the
same protection, including audit recognizer labels.

When this namespace is used, `Session::export` writes a version 8 snapshot with
the key in the signed trusted payload. Import preserves the key, labels and later
turn protection. Treat this blob as sensitive owner data, like its original
values. Do not send it to the model. Upgrade readers before opening version 8
blobs; earlier readers reject them. Sessions that never use the namespace keep
the existing version 6 or 7 encoding.

Each label authenticates its namespace under the key. Merely allocating a new
key does not make legacy or foreign labels valid for dispatch. Within MCP,
`host_` followed by 32 or 64 hexadecimal digits is reserved for these labels;
rename hand-written custom classes that use this form.

Old snapshots without the key still restore their tokens. MCP dispatch refuses
old opaque `host_` classes before invocation or audit instead of guessing their
policy aliases. Restore owner data and start a fresh session to continue those
legacy conversations. Ordinary old snapshots without opaque classes remain usable.

### Action required: pass an explicit MCP host context selection

`DispatchHost::dispatch`, `PiiEnvelope::dispatch`, and `dispatch_request` now take
`HostContextSelection` as the final argument. Pass `HostContextSelection::Absent`
for existing behavior. A host that supports private records forwards `Present`
to an envelope configured with the exact resident policy and rulepacks through
`with_context_policy`. Other hosts must return `HostContextError::Unsupported`.

The rmcp adapter ignores the legacy `_session_id` tool argument. For optional audit
correlation, embedded middleware supplies `HostCallContext::audit_session_id` in
request extensions. The host selects the Session independently of that id.
`DispatchArgs::session_id` is removed. `rmcp_args_to_dispatch_args` now returns
`DispatchArgs` directly because translation no longer validates an argument id.

### Action required: give each MCP conversation its own Session

`HostCallContext` gains a `conversation: Option<ConversationId>` field. Struct
literals must set it or end with `..HostCallContext::default()`.

A host that serves several conversations must not share one `Session` across
them. Build a `gaze_mcp_core::ConversationRegistry` whose factory,
`Fn(&ConversationId, &Principal)`, returns a host with that conversation's own
Session, then
serve it with `RmcpFrontend::into_conversation_handler`. Middleware sets
`HostCallContext::conversation` from an authenticated identity; calls without it
fail with `conversation-required`. Do not build hosts in the rmcp service factory
for isolation: under protocol 2026-07-28 rmcp calls it once per request.

A live conversation answers only the principal id that opened it; another
principal gets `conversation-forbidden`. Ownership is not persisted: a factory
that imports a snapshot must check that its recorded owner equals the principal
id, and build an empty Session otherwise. `ConversationLimits::new(max, idle)` returns a
`Result` and refuses zero for either value; its fields are now private, so read
them with `max_conversations()` and `idle_timeout()`.

The built-in HTTP transport no longer shares one host across callers.
`Frontend::serve(host, ...)` on `RmcpFrontend::http(..)` now returns
`RmcpFrontendError::SharedHttpHost`. Serve it with
`RmcpFrontend::serve_conversations(registry, shutdown)` instead, which opens one
conversation per resolved principal id. It refuses HTTP with the same error when
`PrincipalResolver::distinguishes_callers` is false, as it is for
`FixedPrincipalResolver`, because every caller would resolve to one principal.
Give each HTTP caller its own principal, and override `distinguishes_callers`
to return false in a resolver that does not.

### Action required: replace positional context arrays

Context JSON now requires a top-level object. `gaze clean --context-json`
rejects previously accepted positional arrays with `PolicyConfig` and an
object-form migration hint. Daemon clean frames use the same context schema.

Replace `[{}, {}, {}, {"full_name":"[customer name]"}]` with
`{"record":{"full_name":"[customer name]"}}`, using your trusted record values.
The old array's positions were `dictionaries`, `class_map`, `fields`, `record`,
`field_map`, and `record_match_kinds`, in that order. Arrays with zero through
six elements were accepted when their fields passed validation. Omitted
trailing fields defaulted. Name each supplied field in the replacement object;
replace an empty array with `{}`. Existing objects need no migration.

### Breaking: `session_blob` envelope version 7 for JSON-escaped values

Upgrade every process that restores a blob before, or together with, every
process that writes one.

A session now records whether each value was captured inside a JSON string
literal in its escaped spelling. Unless the session uses the private host identifier namespace described above,
a manifest that holds such a value exports as envelope version 7; other
manifests export as version 6.

- A v0.17 or older reader refuses a v7 blob with `InvalidSnapshotVersion(7)`.
  It fails closed; nothing is restored.
- This release imports v2 to v8 blobs. Older blobs restore exactly as before;
  their values read as plain text.

`gaze-proxy` restores such a value into Anthropic `tool_use.input` as the value
its escapes spell, not with literal backslashes. Text blocks and other
plain-text destinations still receive the bytes the client sent.

---

## v0.16.x → v0.17.0

### TL;DR

Run `gaze setup --force` to regenerate an existing policy with credential
protection, or add `"secrets"` to `[policy.rulepacks].bundled` in your policy.
Existing policies keep their selected rulepacks until you update them.

The default Nym operating point now maps eligible `GIVEN_NAME` and `SURNAME`
predictions to reversible `Name` tokens at thresholds of 0.5. This also applies
to existing Nym policies without an explicit label override. Explicit label and
threshold overrides stay in effect. Review these overrides to adopt name
protection. The pinned model weights and stored restore manifests need no
migration.

### Action required: valid recognizer registration

Every recognizer ID must be unique, and each collision membership must name an
admitted recognizer. `RecognizerRegistryBuilder::try_build()` returns
`RegistryBuildError::DuplicateRecognizerId` or
`RegistryBuildError::OrphanCollisionMembership` for an invalid batch.
`RecognizerRegistryBuilder::build()` keeps its signature but now panics with
`invalid recognizer registration` instead of admitting that batch.
`PipelineBuilder::build()` returns `Error::RegistryBuild`; assembly preserves
that error as `BuildError::Pipeline`. No registry or document is returned.

Prefer `register_with_membership(recognizer, membership)` (or its Arc
counterpart) and `PipelineBuilder::recognizer_with_membership` to attach optional
metadata in the same call. Existing separate setters still work before or after
registration, and the last declaration wins. Standalone resolver callers can
compile metadata with `FamilyPolicyTable::from_memberships` without constructing
a runtime registry.

Multiple `RegexDetector::new` recognizers share the ID `regex`. Give each an
explicit unique ID with `RegexDetector::with_source` when registering them as
recognizers.

Legacy `PipelineBuilder::detector()` adapters now have builder-local IDs:
`legacy-detector`, `legacy-detector/1`, `legacy-detector/2`, and so on.
Detection sources and public candidate provenance stay unchanged. A collision
declaration for `legacy-detector` binds only the first adapter; declare the
specific later ID when needed, or migrate to named recognizers.

### Additive: typed proxy daemon stop timeout

`gaze_proxy::ProxyError` adds `DaemonStopTimeout { pid: u32, timeout:
std::time::Duration }`. Handle this variant when a graceful stop exceeds its
configured timeout. `DaemonAlreadyRunning` remains the start-conflict error;
`DaemonNotRunning` remains distinct. The timeout diagnostic contains only the
PID and duration.

`daemon::restart` and `gaze proxy restart` now preserve any stop failure except
`DaemonNotRunning` and do not attempt a new start after such a failure. A
graceful timeout leaves the live daemon and its pidfile intact. Resolve the
stop failure before retrying, or explicitly choose `--force` when appropriate.
Force-stop semantics and pidfile ownership fencing remain unchanged. Detection
and restore behavior are unchanged.

### Action required: finite custom recognizer scores

Custom recognizers must emit finite `Candidate.score` values. NaN, positive
infinity and negative infinity now abort the entire detection call with
`DetectError::Backend { recognizer_id: "registry.score-admission", message:
"invalid_score" }`, propagated by the pipeline as `Error::RecognizerDetect`.
The error contains no input, candidate value or custom recognizer identifier;
no partial candidate batch or clean document is returned.
Finite negative scores keep their existing behavior: resolved detection and
pseudonymization drop them below the 0.0 floor; `detect_all` returns them as
unresolved candidates. Zero and other finite scores remain accepted.

### Action required: custom CorePipeline dictionaries

`CorePipelineConfig::with_rulepack_path` now loads inline dictionary terms and
`terms_file` contents through the same resolver as policy-driven assembly.
Previously the dictionary recognizers were registered but their terms were
silently dropped. Missing, unreadable, or non-UTF-8 term files now fail at build
with `BuildError::Policy(PolicyError::BadDictionary)`; make them readable by the
process before constructing the pipeline. Term paths keep the policy resolver's
semantics: relative paths resolve against the process working directory.

Enabled `terms_from_context` dictionaries now fail CorePipeline construction
with `BuildError::Policy(PolicyError::BadDictionary)`: this convenience API has
no context input. Supply inline/file terms, or use policy assembly with caller
context. All rulepack loading paths now reject `terms_from_context` combined
with nonempty `terms` or `terms_file` as
`BuildError::Rulepack(RulepackError::DictionarySourceConflict)` during assembly.
Choose one source; inline terms may still accompany `terms_file`.

Use `CorePipeline::pseudonymize_text` to pass the resolved dictionaries and
locales automatically. Low-level callers can use `dictionaries()` or
`into_parts()` to retain these inputs and pass them to
`Pipeline::pseudonymize_with_detect_context`. `into_pipeline()` remains available,
but discards the dictionaries and locale chain.

### Action required: direct proxy adapter replacement

If you use `ProxyConfig::anthropic_direct`, keep its adapter allocation in
`ProxyConfig::adapters`. Removing or replacing that entry now fails readiness
with `ProxyError::DirectAdapterMismatch`, even when the replacement uses the
same upstream origin. Rebuild the configuration with `anthropic_direct` to
change its resolver, allowlists, timeouts, session policy or codec limits.
Cloning the configuration or its existing adapter `Arc` remains supported.

`ProxyConfig::new` keeps its compatibility defaults, including the default-deny
beta allowlist. Readiness rejects duplicate direct adapters as before. The
identity check runs before accepting request bodies or performing upstream I/O.

## v0.15.x → v0.16.0

### TL;DR

Typed `Context` literals: add both `record_match_kinds: Default::default()`
and `record_value_rejections: Default::default()`.
Full names now match by default with measured exact, case-folded and combined
whitespace/case kinds. If your caller-known records rely on exact single names,
address parts, email or other off-by-default kinds, specify them in
`record_match_kinds` in the context JSON; ordinary detectors still run.
Exact single names and address parts were disabled after benign counterweights
outweighed their gains; a same-case single-name copy may now be raw unless
another detector finds it. Exact declared phone and credit-card values remain on
despite measured benign matches, by user decision.

Context JSON callers: files over 4 MiB now fail with a typed size error.
Duplicate keys now fail instead of silently keeping the last value. JSON parse
errors are generic and no longer include source text; use a local JSON
validator when you need line-level diagnostics. These changes also apply when
the new `record`/`field_map` envelope is absent.

1. Custom `gaze-proxy` adapters must declare a contract. Add a
   `contract()` method to every `ProviderAdapter` you implement.
2. `session_blob` moves to envelope version 6. Blobs written by v0.16
   cannot be read by v0.15 or older. Upgrade every process that restores a
   blob before (or together with) every process that writes one.
3. The `Redact` safety-net fallback tokenizes when it can. Expect fewer
   `[REDACTED:<class>]` markers and more tokens; nothing to change unless you
   count markers.
4. Custom recognizers declare their evidence. A `Recognizer` or
   `Detector` you implement yourself no longer seeds the repeat-value sweep
   unless it returns `EvidenceKind::Rule` from `evidence()`. It also ranks
   lower in cross-class containment, so its spans no longer swallow an
   enclosed rule match of another class.

### Changed: loopback IP addresses stay raw

No action required. The bundled IPv4 and IPv6 rules no longer tokenize
loopback addresses (`127.0.0.0/8`, `::1`, IPv4-mapped or IPv4-compatible
loopback): they never leave the host. Each rejection writes a loser audit row
with `ipv4_loopback_range` or `ipv6_loopback_range`. Private and link-local
addresses stay protected. A rulepack that declares the never-released
`[recognizers.context] benign_lookalikes` key fails to load with
`RulepackError::RemovedKey`; delete the key.

### Changed: `SafetyNetFallback::Redact` tokenizes a resolvable residual

Action required only if you count or assert redaction markers.
The shipped default is `Resolve` + `Redact`. After resolve rounds, the fallback
now tokenizes every residual if all are reversibly tokenizable: uncovered text
or the uncovered part of a partly tokenized span. Otherwise it redacts all,
including class mismatches or overlap with a value the session does not own.
A first-pass refusal still redacts.

Restore is now exact for these newly tokenized documents. Audit rows use
`Tokenize` and retain `fallback_triggered`, distinguishing them from resolve
rounds. Scan count is unchanged.

### Breaking: the repeat-value sweep reads declared evidence

If your custom `gaze::Recognizer` or `gaze::Detector` relies on repeat-value
sweeping across occurrences or turns, declare deterministic rule evidence:

```rust
fn evidence(&self) -> gaze::EvidenceKind {
    gaze::EvidenceKind::Rule
}
```

Undeclared emitters default to `Learned`: recorded, never swept. Evidence also
ranks cross-class containment. An undeclared span splits around an enclosed
rule match of another class (for example organization/email/organization
instead of one organization). No raw bytes ship; restore stays exact, but
tokens and audit rows change. Declaring `Rule` keeps v0.15 behavior.

Keep the default for model-backed or heuristic emitters. The registry overwrites
`Candidate::evidence`; per-candidate changes have no effect. Rulepacks and
`[[policy.custom_recognizers]]` already declare `Rule`. Blobs remain v6,
which already stores evidence tiers.

### Breaking: `ProviderAdapter::contract()` has no default

Custom `gaze_proxy::ProviderAdapter` implementations must define `contract()`.
Omitting it now fails with `E0046`; the previous default was
`AdapterContract::legacy()`. To retain that behavior:

```rust
fn contract(&self) -> AdapterContract<'_> {
    AdapterContract::legacy()
}
```

On the legacy contract the proxy redacts the surfaces your adapter returns,
then re-scans the whole outbound request body and refuses the request if
anything is left unprotected. `PiiSurface` is unchanged. The bundled OpenAI,
Gemini and Anthropic adapters need no action.

### Breaking: `session_blob` / `SensitiveSnapshot` envelope version 6

When blobs cross versions, upgrade readers before writers. The envelope byte
is now `6`; each entry stores whether evidence was rule- or model-found.

- A v0.15 or older reader refuses a v6 blob with
  `InvalidSnapshotVersion(6)`. It fails closed; nothing is restored.
- A v0.16 reader imports v2 to v6 blobs. A blob of version 5 or older
  restores exactly as before, but its values do not seed the sweep, because
  their tier is unknown. Values tokenized after the import do.

Upgrade readers first. See
[`docs/explanation/detection/manifest-sweep.md`](docs/explanation/detection/manifest-sweep.md).

---

## v0.14.x → v0.15.0

### TL;DR

1. Regenerate your `gaze setup` policy. Policies written by v0.11.2
   through v0.14.0 preserve detected phone numbers, IBANs, payment cards and
   IP addresses raw. Back up any custom rules, run `gaze setup --force`, then
   re-add them. The v0.15 policy tokenized by default, loaded every bundled PII
   rulepack except `secrets`, used the Davlan NER model, and turned Nym on.
   Current `gaze setup` policies also load `secrets`.
2. Re-ingest every `gaze index` and pass it the NER model
   (`--ner-model-dir` or `GAZE_NER_MODEL_DIR`).
3. Load `secrets` if you relied on Gaze to tokenize API keys, tokens or
   passwords.
4. Expect more, and differently shaped, tokens. Containment precedence,
   per-character residual coverage, the strictest-member family action and the
   `core` floor under custom rulepack paths all protect bytes that used to
   pass through raw. Manifests written by v0.14.x still restore.

### Security fix: `gaze setup` policies tokenize every detected class

Policies generated by v0.11.2–v0.14.0 used `default = preserve`, leaving
unruled classes (phones, IBANs, cards and IPs) raw with a success exit.
Repair them:

- Regenerate. Back up any custom rules in the policy, run
  `gaze setup --force`, then re-add the custom rules.
- Or repair by hand. Set the `kind = "default"` rule's action to
  `"tokenize"`, delete the old per-class rules (the old
  `location = generalize` rule emits a one-way marker), and add the other
  bundled packs and their locales to `[policy.rulepacks]` and `[locale]`.
- Watch stderr. `gaze clean`, `gaze daemon` and `gaze proxy` now name any
  detected class a loaded policy still sends through raw, and any reachable
  one-way `generalize` rule. The warning does not change output or exit code.

### `gaze setup` turns on Nym; safety-net flags changed

Action required if you script `gaze setup` or `--safety-net-backend`.

- `gaze setup` installs the SHA-pinned Nym-small bundle and writes
  `[safety_net] backend = "nym"` with `[safety_net.nym] model_dir`. Pass
  `gaze setup --safety-net none` for a policy without a net.
  `--safety-net ner` is removed; `none` is its replacement.
- `--safety-net-backend nym` now needs one explicit `--safety-net nym`. The
  old backend-only form succeeded without activating any net.
- `--safety-net` is repeatable. Values given on the command line stack and
  replace the policy's selection for that run; `--safety-net none` disables
  every net for one run and prints a notice.
- A policy without `[safety_net]` still runs no net. `[safety_net.nym]` alone
  configures Nym but does not activate it.

### `gaze-mcp-rmcp`, `gaze-mcp-bridge` and `gaze-document` move to rmcp 2.x

Action required if you name rmcp types next to these crates. Upgrade your
own rmcp dependency to 2.x with them; rmcp's `ContentBlock` replaces `Content`
and `RawContent`. MSRV stays 1.89. Bridge ingress now refuses non-text content
variants and any text-block or `annotations` field it does not redact
(`unsupported_content_field`).

### Custom rulepack paths retain core detection

Custom `[policy.rulepacks].paths` and `gaze clean --rulepack-path` now load
`core` too when `bundled` or `--rulepack-bundled` is omitted. This closes a core-class leak and may add
tokens. Policies without a rulepack table still load `core`.

To keep an intentional custom-only setup, set `bundled = []` in
`[policy.rulepacks]` or pass `--rulepack-bundled=none` with your CLI custom
path. Gaze emits one stderr notice after a successful build whenever the
resolved bundled selection omits `core` and its `core-extended` alias, including
selection of another bundled pack without a custom path.

### One entity, one token; protection beats preservation

Action required if you count manifest entries per entity, pin token
shapes for nested identifiers, or rely on `preserve` shielding every byte
of a span. Two resolver changes, both breaking in
0.x.

1. A span that wholly contains a differently-classed span now wins the
   whole span as one token (`ConflictTier::ContainmentPrecedence`), unless
   it is less certain than what it would swallow (validator passed > anchored
   or cue-structured match > plain regex or dictionary > learned NER; ties go
   to the container). `IBAN PL56 0942 … 4500 BIC` (a spaced Polish IBAN) is one
   `<iban_n>` where it used to be `<iban_n><phone_n><iban_m><iban_k>
   <postal_code_n>`; a card number whose tail is a phone shape is one card
   token; a cue-less IBAN over a phone shape is one family token. Fewer
   manifest entries, never more; leaked bytes are unchanged or lower on every
   measured corpus. Partial overlaps are unchanged. A learned NER span or a
   plain adopter regex still cannot relabel a validated phone, email or IBAN
   inside it. Audit: the swallowed candidate's loser row carries
   `containment_precedence`.
2. `preserve` keeps a class's characters unless the same characters are
   also PII of a class you protect. With `custom:url = preserve` and
   `email = tokenize` the email inside a URL now leaves as one `<Email_n>`
   fragment inside the otherwise raw URL; with `custom:postal_code =
   preserve` a postal code that is also part of a protected IBAN is
   protected. The fragment takes the protected class's own action (`redact`
   writes `[REDACTED:<class>]`, `generalize` the placeholder) and its audit
   row says `decided_by: protection_override`. The candidates a preserved
   span represents are not affected: an explicit
   `custom:family:<name> = preserve` rule still leaves the ambiguous span
   raw. If you need a preserved span left entirely raw although a protected
   class claims part of it, preserve that class too.
3. Residual fragments merge per claimant. One losing candidate yields one
   fragment per uncovered run; a fragment is no longer split where an inner
   candidate starts or ends.

Manifests written before this change still restore. `redact` and
`generalize` fragments are one-way, like whole spans under those actions.

### Policy regex collision families protect their family token

Review policies with `[policy.custom_recognizers.collision]` on `kind = "regex"`
that expect family tokens to remain raw. Previously the registry used
`legacy-detector` rather than the policy `name`, so family actions fell back
to `default`; `default = preserve` leaked spans even if every member tokenized.
Precedence, ties and anchors still decided, and dictionary families
(`dict/<name>`) were unaffected.

1. Family tokens over regex members now derive the strictest member action,
   exactly as bundled and dictionary families do
   ([How a family-level token picks its action](docs/reference/policy.md#how-a-family-level-token-picks-its-action)).
   To keep such a token raw on purpose, declare a rule for the family class
   before your `default` rule:

   ```toml
   [[rule]]
   kind = "class"
   class = "custom:family:tenant-orders"
   action = "preserve"
   ```

2. Audit rows. Loser rows of a regex-member family carry the member's own
   class (they carried the winner's family class), and the family token's
   `ambiguity_record.losing_candidates` lists every member (it was empty).
   `recognizer_id` is unchanged: it was already the policy `name`.
3. Library API. `Pipeline::registry()` exposes the built
   `RecognizerRegistry`; `FamilyPolicyTable::anchored_families()` lists the
   families with a `mandatory_anchor` member; `RegexDetector::with_base_score()`
   sets the emitted confidence; `gaze` re-exports `AmbiguityRecord`,
   `AmbiguityReason`, `LosingCandidate` and `DerivedFamilyAction`.
   `PipelineBuilder::detector` is unchanged: a `Detector` registered through it
   still reports the constant id and cannot join a collision family.

Manifests, tokens and restore are unchanged.

### The safety net redacts with a marker instead of deleting

The default `Resolve` + `Redact` fallback now writes a one-way
`[REDACTED:<class>]` marker (such as `[REDACTED:name]` or
`[REDACTED:custom:phone]`) and records it in the manifest, instead of deleting
flagged bytes. The selected spans are unchanged. Update consumers:

1. Expect clean output to be longer, not shorter, for redacted spans. Any
   assertion that clean text is no longer than the raw input, or that a
   redaction shrinks the document, no longer holds. Byte-count diffing between
   raw and clean needs to account for marker text.

2. Call `gaze::is_redaction_marker`, `redaction_marker_spans` or
   `redaction_marker_byte_len` rather than copying the marker pattern. These
   helpers use manifest authority where the runtime does.

3. Restore passes markers through verbatim; strict restore does not flag them.
   Redacted bytes remain unrecoverable.

4. Expect one manifest entry per redaction: `Action::Redact`, unowned,
   representing the covered originals. Check the entry rather than inferring
   redaction from an absent entry.

5. Custom classes render lowercase. Every non-alphanumeric byte except `:`
   becomes `-`: `custom:address_2` → `[REDACTED:custom:address-2]`.
   This keeps markers outside the trailing `_<digits>` token grammar and makes
   `gaze::is_redaction_marker(gaze::redaction_marker(&class))` true for every
   `PiiClass`, including custom SafetyNet classes. Consumers such as the index
   recognize protected output; audit rows retain the exact class.

### The Kiji DistilBERT safety net is removed

If you used `gaze setup`, `gaze index` or Kiji, migrate away from the removed
Kiji DistilBERT safety net. No net runs without a selecting policy;
`gaze setup` selects Nym. The removed API surface is listed in
[CHANGELOG](CHANGELOG.md).

1. Re-run `gaze setup`. Earlier `gaze setup` runs installed the Kiji
   distilbert-NER bundle as the primary `[ner]` model in the policy they wrote.
   `gaze setup` now installs the pinned Davlan mBERT bundle
   (`onnx-community/bert-base-multilingual-cased-ner-hrl-ONNX` at
   `cfe67b1c1c4c91c1b26ac192955fc0971e62d8c8`) into
   `$XDG_DATA_HOME/gaze/models/davlan-mbert-ner-hrl` (else
   `~/.local/share/gaze/models/davlan-mbert-ner-hrl`), the model the benchmark
   scores. Re-run it, with `--force` if you want it to overwrite the old
   policy file, or point `[ner].model_dir` at the new directory yourself.
2. Replace Kiji flags. Drop `--safety-net kiji-distilbert`,
   `--safety-net-backend kiji-distilbert`, `--safety-net-add kiji-distilbert`,
   `--kiji-backend`, `--kiji-distilbert-precision`,
   `--kiji-distilbert-command`, `--kiji-distilbert-model-dir`,
   `--kiji-distilbert-locales`, and the `GAZE_KIJI_DISTILBERT_*` variables.
   If you want a second opinion after the deterministic passes, use
   `--safety-net openai-filter` (bring your own `opf` and checkpoint) or
   `--safety-net nym` (install with `gaze setup --safety-net nym`). With
   `--safety-net-registry`, `openai-filter` is the only registry-capable
   backend.
3. Pass the NER model to `gaze index ingest`. It now requires
   `--ner-model-dir <dir>` or `GAZE_NER_MODEL_DIR` pointing at the pinned
   Davlan bundle. Without it, or with an unpinned directory, ingest fails
   closed with `IndexNerModelMissing` (exit 2) and writes nothing.
   `gaze setup` prints the `export GAZE_NER_MODEL_DIR=<dir>` line. The net,
   `gaze index --safety-net {openai-filter|nym}`, is optional for ingest and
   required for `gaze index search`, which fails closed with `SafetyNetConfig`
   without one.
4. Rebuild without removed features. Remove `safety-net-kiji`,
   `runtime-tract` and `runtime-candle` from Cargo feature lists. There is no
   musl-static build path through `tract` any more. Rust callers of
   `gaze_recognizers::safety_net::kiji_distilbert` or the `gaze-model-setup`
   Kiji installers move to `OpenAiFilterSafetyNet`, `NymSafetyNet`, or
   `gaze_model_setup::install_ner_bundle` for the NER model.

Manifests written before this change still restore. Only which spans get
detected differs.

### Collision-family tokens take the strictest member action

Action required only if you relied on a family token falling to a `preserve`
default, or run `redact` / `generalize` / `format_preserve` member rules behind
the MCP or proxy chokepoint. A collision-family token
(`custom:family:<name>`, today `custom:family:payment-card-or-iban`, emitted
when no IBAN cue is in range or a Luhn-valid card run collides with the IBAN)
no longer takes the `default` rule when no reachable rule names the family
class. It takes the strictest action among its member classes' resolved rules
and its own default (`redact` > `tokenize` > `generalize` > `format_preserve`
> `preserve`); an explicit family rule declared before the default still wins
verbatim. Full contract:
[How a family-level token picks its action](docs/reference/policy.md#how-a-family-level-token-picks-its-action).

1. To keep family tokens raw, say so explicitly. A member-only policy
   (`custom:iban = tokenize`, `default = preserve`) now tokenizes the family
   token instead of shipping the ambiguous IBAN raw. If that raw output was
   intended, add, before your `default` rule:

   ```toml
   [[rule]]
   kind = "class"
   class = "custom:family:payment-card-or-iban"
   action = "preserve"
   ```

   A rule placed after the `default` rule is dead (`default` matches
   unconditionally); `gaze clean` prints a load-time `warning:` naming the
   family class whenever a member or family rule shows intent without a
   reachable family rule, dead post-default rules included.
2. Behind a protection trace, a derived `redact` fails closed. The MCP
   and proxy chokepoints accept only `tokenize` and `preserve`. A family token
   that derives `redact`, `generalize` or `format_preserve` from a member rule
   now fails the request with `UnsupportedActionVariant`, the same error an
   explicit rule with that action on a member class already produced there.
   Either tokenize the member, or add an explicit `tokenize` family rule
   before the default.
3. Residual coverage is unchanged in output shape, wider in reach. The
   cells that cover a losing candidate's bytes beside an overlapping winner
   are now planned whenever every action in the overlap protects its span,
   not only under `tokenize`; they still emit tokens.
4. Audit rows. A family token's `ambiguity_record` gains
   `derived_action = { action, member_class }`; `member_class` names the
   member whose explicit rule set the action, or is `null` when the default
   applied. Rows written before this change are unchanged.

Manifests written before this change still restore. Only which action an
ambiguous span takes differs.

### Security fix: `gaze clean` without `--policy` runs `core`

Through v0.14.0, `gaze clean` with no `--policy` and no rulepack flag ran an
email-only stub, so cards, IBANs, IPs and the other `core` classes passed
through raw. It now runs the bundled `core` rulepack, the same as
`--rulepack-bundled core`.

- Expect more tokens. Policy-less output now tokenizes every `core` class.
  Anything downstream that relied on those values arriving raw was relying on
  the leak; restore round-trips them as before.
- Audit rows name real recognizers. Emails log `source` and
  `recognizer_id` `email.global` instead of `regex`. Update `gaze audit
  query --source regex` filters.
- Emails on `test.local` are no longer tokenized without a policy: `core`
  excludes that fixture domain by design.
- Older releases: pass `--rulepack-bundled core`, or a policy, to get the
  protected default.

### Security fix: `gaze index ingest` runs `core`

From v0.11.0 through v0.14.0, `gaze index ingest` detected only emails,
`Label: value` fields and NER names and organizations. Cards, IBANs, IPs,
phones and the other `core` classes stayed raw in the stored snippets, and
`gaze index search` printed them. Ingest now runs the same `core` floor as a
policy-less `gaze clean`.

- Re-ingest every index. Run `gaze index ingest` again over the same
  directory and domain; it replaces the domain's documents. Until then search
  keeps printing the raw values stored by the old ingest.
- Expect more tokens in search snippets for every `core` class. They are
  protected, not searchable: `gaze index search` still looks up names, emails,
  organizations and field classes only.
- Emails on `test.local` are no longer tokenized at ingest: `core`
  excludes that fixture domain by design.
- Older releases: there is no workaround flag. Do not hand their search
  output to an agent for documents that contain structured identifiers.

### Security fix: prefix reuse disabled

`enable_prefix_cache()` and `PipelineOptimizationConfig::with_prefix_cache(true)`
remain source-compatible but no longer skip detection or retain raw prefixes.
Every input is fully rescanned under its current field, locale, dictionaries,
recognizers and rules. Both transactional prefix-cache modes use that same path.

Adopters that enabled prefix reuse should budget for full-scan latency on growing
inputs and update audit consumers to expect actual recognizer/rule rows instead
of `prefix_cache` provenance. Token mappings and manifest restoration retain their
normal behavior. See [the safety rationale](docs/explanation/pipeline/tier4-pipeline-gating.md).

### Credential recognizers moved to the separate `secrets` rulepack

In v0.15, the `core` rulepack (0.6.0) stopped detecting credentials:

- `security_token.anchored` (`custom:security_token`: AWS access keys, JWTs,
  cue-anchored API keys and tokens) and `password.field` (`custom:password`:
  `password:` / `passwort:` records) moved unchanged into the bundled `secrets`
  rulepack. It was opt-in in v0.15; current `gaze setup` policies include it.
- `username.field` (`custom:username`) is removed. No bundled recognizer emits
  `custom:username` any more; keep a custom recognizer if you need it.

Hand-authored policies and direct library callers load `secrets` next to `core`:

```toml
[policy.rulepacks]
bundled = ["core", "secrets"]
```

or, for one CLI run, `gaze clean --rulepack-bundled core,secrets`. Library
callers using `CorePipelineConfig` add
`.with_bundled_rulepack("secrets")`.

Manifests written before this change still restore: token spellings and the
restore contract are unchanged, only which spans get detected differs. Policy
rules that name `custom:security_token`, `custom:password` or
`custom:username` still parse; without `secrets` loaded the first two never match.

### Policy `schema_version` needs a patch component

The loader now accepts `0.1.x` only. A bare `schema_version = "0.1"` fails
closed, as do `0.10.0` and `0.2.0`:

```text
{"error":"PolicySchemaUnsupported","exit":2,"found":"0.1","supported":"0.1."}
```

Write `schema_version = "0.1.0"`. Policies written by `gaze setup` already do.
If you match on the error's `supported` field, it now reads `"0.1."`.

---

## v0.9.0 → v0.9.1

### TL;DR

1. Document bundles now split agent and owner outputs. `gaze document clean`
   requires either `--agent-out` + `--owner-out` or the `--out` shorthand that
   creates `<PATH>/agent` + `<PATH>/owner`.

### gaze document clean — bundle layout split (axis 1)

`gaze document clean` now separates agent and owner files. Use
`--agent-out` + `--owner-out`, or `--out` for `<PATH>/agent` + `<PATH>/owner`.
`clean.md` and `report.json` go to the agent path; `manifest.json` goes to the
owner path. Never upload the owner path. Equal or nested paths fail with
`DocumentError::BundleLayoutInvalid`.

Migration:

- If you used `--out <PATH>` and you intend `<PATH>` to remain agent-shippable,
  switch to `--agent-out <PATH> --owner-out <SOMEWHERE_ELSE>`.
- If you can accept the agent/ + owner/ subdir split, keep `--out <PATH>` :
  the shorthand now creates both subdirs for you.
- Downstream tooling that read files from `<PATH>` must move manifest reads
  to `<PATH>/owner/manifest.json` (or the explicit owner path).

---

## v0.8.x → v0.9.0

### Perf wave

v0.9 added opt-in Kiji ORT/int8, daemon sessions, pipeline optimizations and
`tract`/`candle`. Kiji and alternative runtime features were later removed;
see [removal steps](#the-kiji-distilbert-safety-net-is-removed).

### New CLI flags (opt-in)

- `--kiji-backend {subprocess|ort}` (default `subprocess`): selects Kiji DistilBERT runtime.
- `--kiji-distilbert-precision {fp32|int8}` (default `fp32`): selects precision for ORT path.
- Pipeline-optimization flags wired through CLI: skip-class-gating, capitals-heuristic-gate, prefix-cache, length-bucketing (opt-in default-off).

### New subcommand

- `gaze daemon --policy <path> [--idle-timeout <secs>]` : long-lived JSONL stdio session manager. Protocol: `{session_id, text}` request, `{session_id, clean_text, manifest, tokens}` response. SIGTERM-graceful, multi-session-isolated.

### New opt-in features (Cargo)

- `gaze-recognizers` features: `runtime-tract`, `runtime-candle` : alternative ONNX runtimes for static-binary deployments.

### Reversibility

Manifest restore semantics + signed snapshot wire format unchanged from v0.8.1.

---

## v0.8.0 → v0.8.1

v0.8.1 made SafetyNet `resolve` the default mode, added Kiji DistilBERT bundle
SHA verification, and introduced the `LocaleAwareModel` registry groundwork in
`gaze-recognizers`. The public default `--safety-net-mode` flipped from
`strict` to `resolve`; adopters who require strict hard-fail semantics must opt
back in explicitly with `--safety-net-mode=strict`.

---

## v0.7.x → v0.8.0

### TL;DR

1. Bundle unification. If your CLI invocation or `policy.toml`
   references `core-extended`, switch to `core` and pass an explicit
   `--locale` (or `policy.locale`). `core-extended` is now a deprecation
   alias that warns at runtime. See "Tier 1.5".
2. Audit-row schema. If you persist `gaze-audit` SQLite rows, the
   `recognizer_id` and `recognizer_version_id` columns are now populated.
   Forward-compatible: pre-v0.8 rows stay readable, new rows carry
   `_vN`-suffixed lineage. See "Tier 1".
3. Custom recognizers in `[[policy.custom_recognizers]]` may now
   declare an optional `safety_tier`. When omitted, the loader defaults
   to `safe_default` : your existing policy files keep working without
   edits.

Other v0.8 additions need no migration.

### Tier 1 — Versioned recognizer-IDs (additive)

- `RedactionEntry` now carries both `recognizer_id` (semantic slug used
  for registry/collision lookup, unchanged shape) and
  `recognizer_version_id` (audit-facing, suffixed with `_vN`).
- `gaze-audit`'s SQLite schema gains nullable `recognizer_id` +
  `recognizer_version_id` columns. The schema migrates forward without
  rewriting existing rows; legacy rows carry a `legacy_unversioned`
  marker.
- The NER recognizer's bare `"ner"` slug is now extended with the loaded
  model id (e.g. `ner.distilbert.v1`).

Action required: none. If you query the audit table directly, your
existing SQL keeps working. If you want to consume the new columns, they
are nullable so a simple `SELECT recognizer_id, recognizer_version_id
FROM gaze_audit_log` is forward-safe.

### Tier 1.5 — Bundled rulepack unification (action required for some)

The two embedded rulepacks (`core` with 6 recognizers, `core-extended`
with 10) have been collapsed into one unified `core` bundle. Each
recognizer now declares a closed-enum `safety_tier` that machine-encodes
its activation contract:

| Tier            | Activation rule                                                 |
| --------------- | --------------------------------------------------------------- |
| `safe_default`  | Active whenever the bundle is loaded.                           |
| `locale_gated`  | Active only when the resolved locale matches `recognizer.locales`. |
| `opt_in`        | Active only when explicitly named under `[[policy.custom_recognizers]]` or future opt-in surface. |

The pre-v0.8 PR #58 no-policy surprise activation (where
`--rulepack-bundled core-extended` silently turned on
`phone.national.{de,us}` + `postal.{de,us}`) is gone. Those recognizers
are now `locale_gated` and require an explicit `--locale=de-DE` or
`--locale=en-US`.

Action required

- If your CLI scripts pass `--rulepack-bundled core-extended`, they
  keep working in v0.8.x: the flag aliases to `--rulepack-bundled core`
  and emits a deprecation warning. The alias will be removed in a future
  major. Update at your convenience.
- If your scripts rely on bare 5-digit postal or German/US national
  phone tokenization without passing a locale, you will see those
  spans pass through untokenized. Add the matching locale flag (or
  `policy.locale` field) to restore behavior. The deprecation warning
  on `core-extended` calls this out at runtime.
- If your `[[policy.custom_recognizers]]` blocks need explicit tier
  declarations, set `safety_tier = "safe_default"` (or the tier you
  want) on each entry. When omitted, the loader defaults to
  `safe_default` so existing policies load unchanged.

No action required

- Manifest contracts are unchanged. Tokens emitted by v0.7.x deserialize
  + restore on v0.8.x.
- Adopters who already passed `--locale` were unaffected by PR #58
  surprise activation and are unaffected by this change.

### Tier 2 — Checksum-backed locale parity (additive)

Checksum-backed locale additions:

| Entity     | Locale | Validator        | `ValidatorKind`         |
| ---------- | ------ | ---------------- | ----------------------- |
| Aadhaar    | IN     | Verhoeff         | `AadhaarVerhoeff`       |
| NIR        | FR     | MOD-97 variant   | `FrNirMod97`            |
| Steuer-ID  | DE     | MOD 11,10        | `DeSteuerIdMod1110`     |
| BSN        | NL     | MOD-11           | `BsnMod11`              |
| CPF        | BR     | MOD-11           | `CpfMod11`              |
| CNPJ       | BR     | MOD-11           | `CnpjMod11`             |
| NHS number | UK     | MOD-11           | `UkNhsMod11`            |

All seven ship with `safety_tier = "safe_default"` (activated whenever
the `core` bundle is loaded). New locale packs ship at `locale-fr`,
`locale-nl`, `locale-br`, `locale-in`, `locale-uk`.

Action required: none : every entity is additive, gated by locale
unless your policy enables it globally. Adopters in BR / FR / NL / IN /
UK get out-of-box coverage; everyone else sees no behavior change.

### Tier 2.5 — Kiji DistilBERT SafetyNet backend (opt-in)

A second Pass-3 SafetyNet observer is available alongside the existing
OpenAI Privacy Filter. Subprocess contract is identical to
`OpenAiFilterSafetyNet` : read clean text on stdin, emit JSON spans on
stdout, never mutate the manifest. New CLI flags:

- `--safety-net-backend {openai-filter|kiji-distilbert}`
- `--kiji-distilbert-command <path>`
- `--kiji-distilbert-model-dir <dir>`

Fetcher: `scripts/fetch/fetch-kiji-safetynet-model.sh`. Pinned-artifact
contract: model dir must carry `SHA256SUMS`, `labels.json`,
`model.onnx`, `tokenizer.json` with `0o700` directory + `0o600` file
permissions on Unix. Missing artifacts fail closed with typed
`CliError::SafetyNetArtifactMissing` (exit `2`) before the subprocess
spawns.

Setup walkthrough: removed together with the backend; see the [removal section](#the-kiji-distilbert-safety-net-is-removed).

Action required: none. The backend is opt-in. If you do not select
it, your current SafetyNet configuration (OpenAI Privacy Filter or
none) is unchanged.

### Tier 3 — Regex-only locale recognizers (additive)

Adds US SSN, UK NINO, and Indian PAN as `safety_tier = "locale_gated"`
recognizers : they fire only when the resolved locale matches. No
validator math; regex shape plus cue context only.

| Entity     | Locale | Cue examples                              | ValidatorKind |
| ---------- | ------ | ----------------------------------------- | ------------- |
| US SSN     | US     | `SSN`, `Social Security Number`, `SS#`    | None          |
| UK NINO    | UK     | `NINO`, `NI Number`, `National Insurance` | None          |
| Indian PAN | IN     | `PAN`, `Permanent Account Number`, `पैन`  | None          |

Action required: none : pure additive coverage when the relevant
locale is set.

### Depending on v0.8.0

The workspace is published to crates.io. Pin by version:

```toml
[dependencies]
gaze-pii = "0.8.0"
```

The exact crate name is `gaze-pii` (cargo package); the library imports
as `gaze` (e.g. `use gaze::Pipeline;`).

### Schema-version field on `policy.toml`

Set an explicit policy schema:

```toml
schema_version = "0.1.0"
```

The loader checks the `major.minor.` prefix against the supported version
and fails closed with
`{"error":"PolicySchemaUnsupported","exit":2,"found":"...","supported":"0.1."}`.
Since v0.15.0 a bare `"0.1"` no longer loads (see the v0.15.0 section above).
Existing policies without the field continue to load via a soft default;
add it explicitly to lock yourself onto a known schema.

### gaze-proxy

The new off-by-default `proxy` feature adds `gaze-proxy` and `gaze proxy`
subcommands for multi-provider LLM SDK base-URL swaps. OpenAI, Anthropic, and
Gemini ship as separate provider adapters from day one. The proxy uses native
provider wire shapes and does not transcode between providers.

Daemon UX is available through:

```bash
gaze proxy serve
gaze proxy start
gaze proxy status
gaze proxy logs --follow
gaze proxy stop
gaze proxy restart
```

Pidfiles are stored in platform local-data directories and stale pidfiles are
cleaned after process liveness checks.

---

## v0.6.x → v0.7.0

- New crate `gaze-document` for OSS document → SafeBundle ingestion
  (PNG/JPG/PDF → Tesseract OCR → redact → `clean.md` + `manifest.json`
  + `report.json`). Opt-in via `gaze-cli`'s `document` feature.
- MCP runtime split. `gaze-mcp-core` (transport-free) +
  `gaze-mcp-rmcp` (rmcp transport sink) replace the prior in-tree MCP
  surface. Opt-in via `gaze-cli`'s `mcp` feature.
- Validator-veto pre-resolver rejects invalid candidates before
  conflict resolution, logs loser-only audit rows with
  `decided_by: ValidatorVeto`. See
  [`docs/explanation/detection/validator-veto.md`](docs/explanation/detection/validator-veto.md).
- Collision-family metadata + `FamilyPolicyTable` for cross-class
  recognizer rivalries (PAN-vs-IBAN, phone family). See
  [`docs/explanation/detection/collision-family.md`](docs/explanation/detection/collision-family.md).
- Mandatory-anchor resolution keeps structural candidates on their
  precise variant when a `[locale.cues.<key>]` cue is in scope, else
  emits a family-level fallback token. See
  [`docs/explanation/detection/anchor-resolution.md`](docs/explanation/detection/anchor-resolution.md).
- `PiiClass::Custom("eth_address")` for EIP-55 Ethereum addresses;
  new `Ipv4Parse`/`Ipv6Parse`/`EthEip55` validator kinds.
- `gaze_pii::default_policy` falls back to `Tokenize` (axis-1
  fail-closed). Adopters who relied on the previous default-allow path
  must declare per-class policy explicitly.

Action required

- The `Tokenize` default change may surface previously-allowed classes
  as tokens. Review your `[policy.classes]` block and set explicit
  policies for any class you want to allow through.
- The MCP runtime split changes the import path: replace any
  `gaze::mcp::*` imports with `gaze_mcp_core::*` or `gaze_mcp_rmcp::*`.

---

## v0.5.x → v0.6.0

- `KijiDistilbertSafetyNet`'s predecessor : the OpenAI Privacy Filter
  Pass-3 SafetyNet : landed as an observer-only backend. Manifests are
  not mutated by Pass-3; restore round-trip is unaffected.
- Cue-anchored Name detection (`anchored_match` recognizer kind +
  `forward_markers` / `agent_recipient_cues` / `footer_cues` locale
  buckets). Adopters using `locale-de` or `locale-en` get this for
  free.
- `gaze` no longer carries `rusqlite` in any feature graph. Adopters
  who want SQLite audit logging now depend on `gaze-audit` directly:

  ```rust
  use gaze_audit::SqliteLogger;
  ```

  The one-minor `audit` feature shim on `gaze` (introduced in v0.5
  Phase C) is gone. `gaze::SqliteLogger` no longer compiles.

---

## v0.4.x → v0.5.0

- New crate `gaze-types` for shared value contracts (serde-only, no
  ML/sql deps). Adopters who want the contract surface without
  `ort` / `tokenizers` / `ndarray` should depend on `gaze-types`
  directly.
- The `RedactionLogger` trait moved into `gaze-types`. `gaze`
  re-exports it for source compatibility.
- Audit-sink protected-path enforcement switched from the legacy
  syn-walker to a Dylint resolver-based gate
  (`xtask dylint-gate`).
