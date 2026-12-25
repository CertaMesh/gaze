# Document extension architecture

`gaze-document` turns PNG/JPG/PDF into a `SafeBundle` using Tesseract and
optional PDF rasterization. The shipped JSON manifest is owner-only. The signed
`DocumentExtension` envelope below is a planned integrity upgrade, not the
current on-disk format.

## Shipped in v0.7.1

`write_bundle` separates outputs using `AgentBundleDir` / `OwnerBundleDir`
newtypes and path validation. `BundleReport.bundle_version` is `2`.

## Boundary

```mermaid
flowchart LR
    A[PNG / JPG / PDF] --> B[OCR]
    B --> C[Gaze protects text]
    C --> D[Agent: clean.md and report.json]
    C --> E[Owner: manifest.json and PDF session.json]
```

Only the owner output may contain reversible PII. Never upload it with the
agent directory. `manifest.bin` signed binding remains the v0.11+ Design B
follow-up; shipped Design A uses `manifest.json`.

## Bundle files

The writer emits `clean.md`, `manifest.json`, and `report.json` for every input.
PDF bundles also include `owner/session.json`. `layout.json` and
`preview-redacted.png` belong to the `DocumentExtension` envelope below, which
hashes them; the shipped bundle does not write them.

### clean.md

`clean.md` contains a generated header and a UTF-8 body. Token spans refer to
the body. PDF bodies contain only tokens and ASCII whitespace, even for headings
and ordinary prose.

### manifest.json

`manifest.json` records token spans and classes. The owner-only PDF session
in `session.json` holds the original values for `gaze restore`.
Binding the bundle files to that session in one signed envelope
(`Session::export_with_extension` -> `manifest.bin`) is deferred.

### report.json

`report.json` is metadata-only: status, codec provenance, capability flags,
counts, warning codes, and safety-net stats. It must not contain raw PII or
token restore values.

## The DocumentExtension envelope

The envelope is the planned Design B integrity upgrade. It adds two files and
versions the bundle as one unit.

### layout.json

`layout.json` carries geometry, reading order, coordinate-space metadata, and
pointers into `clean.md`. It must not include raw OCR text, source filenames,
PDF metadata, EXIF fields, or codec stderr/stdout.

### preview-redacted.png

`preview-redacted.png` is an advisory redacted preview with boxes burned into
pixels. Its metadata is not authoritative; the signed snapshot extension is the
integrity root.

### Versioning

`DocumentExtension::schema_version` is a single bundle-level `u16`. It versions
the bundle contract as one unit. Sub-files do not carry independent schema
versions because spans and integrity data cross file boundaries.

### Rust hook

```rust
use gaze::{DocumentExtension, Scope, Session};

let session = Session::new(Scope::Conversation("doc-1".to_string()))?;
let extension = DocumentExtension::builder(1)
    .clean_md_sha256([1; 32])
    .layout_json_sha256([2; 32])
    .report_json_sha256([3; 32])
    .page_count(1)
    .audit_session_id(session.audit_session_id())
    .build()?;

let manifest_bin = session.export_with_extension(extension)?.into_bytes();
```

`Session::export()` remains unchanged for text-only adopters. `Session::import`
continues to restore both plain v3 and document-extended v4 snapshots.
