# gaze-pii

[![Crates.io](https://img.shields.io/crates/v/gaze-pii.svg)](https://crates.io/crates/gaze-pii)
[![docs.rs](https://docs.rs/gaze-pii/badge.svg)](https://docs.rs/gaze-pii)
[![License](https://img.shields.io/crates/l/gaze-pii.svg)](https://github.com/CertaMesh/gaze#license)

Gaze’s core runtime owns `Pipeline`, `Session`, `Policy`, `RecognizerRegistry`, the rulepack schema, token shape, and the signed restore manifest.

The crate is published as `gaze-pii`; the import path remains `use gaze::...` because `[lib].name = "gaze"` is preserved.

## Install

```toml
[dependencies]
gaze-pii = "1.0.0-beta.1"
gaze-assembly = "1.0.0-beta.1"
gaze-recognizers = "1.0.0-beta.1"
```

`gaze-assembly` provides `CorePipelineConfig`, bundled defaults so you don't hand-wire the `core` rulepack (emails, names, phones, IBANs, payment cards, national IDs and other structured identifiers, plus locale cues). Locations and organizations come from NER.

## Minimal example

```rust
use gaze::{CleanDocument, Scope, Session};
use gaze_assembly::CorePipelineConfig;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let core = CorePipelineConfig::new().build()?;
    let session = Session::new(Scope::Conversation("conv-42".into()))?;

    let CleanDocument::Text(clean) = core.pseudonymize_text(
        &session,
        &format!("Email {}@{} about ORD-789012.", "alice", "example.invalid"),
    )? else { unreachable!() };
    // "Email <{session_hex}:Email_1> about ORD-789012."

    // Persist `session.export()?` server-side, encrypted, keyed to the
    // conversation. Send only `clean` to the LLM.
    let _snapshot = session.export()?;

    Ok(())
}
```

For restore, call `Session::restore_strict_text` on the complete LLM response and keep its restored output on the owner side. Full walk-through: [`docs/tutorials/getting-started.md`](https://github.com/CertaMesh/gaze/blob/main/docs/tutorials/getting-started.md).

## What this crate owns

| Area | Types |
|------|-------|
| Pipeline execution | `Pipeline`, `PipelineBuilder`, `Error`, `Result` |
| Sessions and restore | `Session`, `Scope`, `SensitiveSnapshot` |
| Policy model | `Policy`, `PolicyError`, `RuleSpec`, `RulepackPolicy`, `NerPolicy`, `SessionPolicy`, `SessionScope` |
| Recognizer API | `Recognizer`, `RecognizerRegistry`, `DetectContext`, `Candidate`, `Validator`, `Canonicalizer` |
| Locale chain | `LocaleChain`, `LocaleTag`, `LocaleError` |
| Rulepacks | `Rulepack`, `RulepackSource`, `RulepackError`, `RecognizerSpec`, `TokenSpec`, `LocaleData` |
| Rules and classes | `PiiClass`, `Action`, `ClassRule`, `ColumnRule`, `DefaultRule`, `Rule` |
| Documents | `RawDocument`, `CleanDocument`, `Value` |
| Audit logging | `RedactionLogger`, `RedactionEntry`, `ConflictTier`, `DocumentKind` (concrete SQLite sink: `gaze-audit`) |

The full re-export list lives in [`src/lib.rs`](src/lib.rs).

## What this crate does not own

Concrete detectors: `gaze-recognizers`. Assembly: `gaze-assembly`. SQLite logging: `gaze-audit` (`gaze-pii` has no `rusqlite` dependency). Binary: `gaze-cli`.

## Guarantees

- Fail closed on unknown rulepack validators or normalizers: typed errors at load, no silent degradation.
- Fail closed on recognizer backend failure at runtime: `Recognizer::detect` returns `Result<Vec<Candidate>, DetectError>`, so a backend error surfaces as `Error::RecognizerDetect` and aborts outbound redaction instead of emitting partially cleaned output ([P0 #908](https://github.com/CertaMesh/gaze/blob/main/docs/explanation/detection/ner-failclosed.md)).
- Reversible by design. Tokens are session-scoped and counted by class; restore goes through the signed snapshot, not string substitution.
- Deterministic detection as the floor. NER is an opt-in recognizer. Safety nets are opt-in observers: a net only reports suspects, and the pipeline acts on the report (the default `resolve` mode tokenizes a suspect as a restorable token).
- Auditable. Every emitted token traces to a recognizer + rule. Conflict losers are logged with `decided_by: ConflictTier`.

Full project north star + five-axis contract: [AGENTS.md](https://github.com/CertaMesh/gaze/blob/main/AGENTS.md#project-north-star).

Observable APIs, audit fields, and stability guarantees:
[`docs/reference/metrics.md`](https://github.com/CertaMesh/gaze/blob/main/docs/reference/metrics.md).

## Features

| Feature | Default | Effect |
|---------|---------|--------|
| `bundled-recognizers` | on | Re-exports `gaze-recognizers` so adopters can register built-in detectors without an extra dependency. Disable for a recognizer-trait-only build. |
| `safety-net` | off | Compiles the Pass-3 SafetyNet observer surface. A backend is supplied separately: Nym through `gaze-assembly`'s `safety-net-nym` feature, or the OpenAI-filter subprocess through `gaze-cli`'s `safety-net-openai` feature. |
| `perf-timers` | off | Internal timing instrumentation; outside the stability promise. |

## License

Licensed under either [Apache-2.0](https://github.com/CertaMesh/gaze/blob/main/LICENSE-APACHE) or [MIT](https://github.com/CertaMesh/gaze/blob/main/LICENSE-MIT).
