# gaze-types

[![Crates.io](https://img.shields.io/crates/v/gaze-types.svg)](https://crates.io/crates/gaze-types)
[![docs.rs](https://docs.rs/gaze-types/badge.svg)](https://docs.rs/gaze-types)
[![License](https://img.shields.io/crates/l/gaze-types.svg)](https://github.com/CertaMesh/gaze#license)

Serde-only value contracts; no ML, SQLite, or ONNX dependencies.

## When to depend on this crate directly

Use for restore adapters, audit sinks implementing `RedactionLogger`, or consumers needing values without the pipeline. `gaze` re-exports these types for pipeline users.

## Cargo

```toml
[dependencies]
gaze-types = "1.0.0-beta.1"
```

## Key types

| Type | Purpose |
|------|---------|
| `PiiClass` | PII category vocabulary: `Email`, `Name`, `Location`, `Organization`, first-class built-ins such as `Phone`, `Iban` and `CreditCard`, `Ambiguous(String)` and `Custom(String)`: `#[non_exhaustive]` |
| `Action` | Disposition for a detected span: `#[non_exhaustive]` |
| `RawDocument` | Input variant: `Text(String)` or `Structured(BTreeMap<String, Value>)`: `#[non_exhaustive]` |
| `CleanDocument` | Cleaned output variant: same shape as `RawDocument`: `#[non_exhaustive]` |
| `RedactionLogger` | Trait for audit sinks (metadata-only contract) |
| `RedactionEntry` | One audit row: class, action, span, session, timestamp: no raw PII |
| `ConflictTier` | Precedence tier for resolving overlapping detections |
| `SafetyNet` | Observer-only post-clean trait (does not mutate the manifest) |
| `LeakReport` / `LeakKind` | Suspected-miss report from a `SafetyNet` |

First-class built-ins such as `PiiClass::Phone` keep their historical wire spelling
(`custom:phone`), so audit rows and manifests are unchanged. A hand-built `Custom("phone")`
compares equal to `Phone`.

## Features

| Feature | Default | Effect |
|---------|---------|--------|
| `phone-parser` | off | Adds the libphonenumber-backed phone validator kinds to `ValidatorKind`. |
| `perf-timers` | off | Internal timing instrumentation; outside the stability promise. |

## `#[non_exhaustive]` enums

`PiiClass`, `Action`, `RawDocument`, `CleanDocument`, `LeakKind`, `SafetyNet`-related variants
are `#[non_exhaustive]`. Always include a wildcard arm in match statements:

```rust
use gaze_types::PiiClass;

fn label(class: &PiiClass) -> &'static str {
    match class {
        PiiClass::Email        => "email",
        PiiClass::Name         => "name",
        PiiClass::Location     => "location",
        PiiClass::Organization => "org",
        PiiClass::Custom(_)    => "pii",
        _                      => "pii", // forward-compat fallback
    }
}
```

## MSRV

`rust-version = "1.100"` (matches the workspace).
