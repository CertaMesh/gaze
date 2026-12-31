# API stability and semver policy

What Gaze promises to keep stable from 1.0, how it changes what it promised,
and how CI enforces the Rust part. Gaze follows
[Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html). Every
breaking change also appears in [CHANGELOG](../../CHANGELOG.md) and, with
migration steps, in [UPGRADE](../../UPGRADE.md).

## Stable from 1.0

From 1.0, a 1.x minor or patch release does not break any of these. A
breaking change waits for 2.0.

| Surface | Contract |
| --- | --- |
| CLI | Commands, flags, stdin/stdout formats, stderr error JSON and [exit codes](../../crates/gaze-cli/README.md#exit-codes). See [CLI](cli.md). |
| Policy TOML | The [policy schema](policy.md): every accepted key keeps its meaning, and a policy valid on 1.x stays valid on later 1.y. |
| Daemon JSONL | The request and response messages of every [`gaze daemon`](cli.md#gaze-daemon) protocol version a 1.x release ships. |
| Tokens, manifests and snapshots | Token spelling, the versioned manifest format and the `session_blob` / `SensitiveSnapshot` envelope; see [snapshot compatibility](#snapshot-and-manifest-compatibility). |
| Proxy | [`gaze proxy`](cli.md#gaze-proxy) request rewriting, restore and refusal behavior for each provider contract it ships. |
| `gaze-pii` (Rust library `gaze`) | Its public Rust API and Cargo features. |
| `gaze-types` | Its public Rust API and Cargo features. |

Detection output is not frozen. A 1.x release may detect more or less, as
measured by the [benchmark gate](benchmarks/README.md); it never changes how
existing tokens restore.

## Outside the promise

Every other workspace crate (see the [crate map](crates.md)), including
`gaze-recognizers`, `gaze-assembly`, `gaze-cli` as a library, `gaze-proxy`,
`gaze-audit`, the MCP crates, `gaze-document`, `gaze-inspection` and the
dashboard, may change its Rust API in a minor release. Use them through the
stable surfaces above, or pin an exact version. Also outside the promise:
items marked `#[doc(hidden)]`, the `test-support` and `perf-timers` features,
log and tracing text, `Debug` output, and benchmark harness files.

`Pipeline::with_safety_net_registry` and `register_safety_net_registry` in
`gaze-pii` take `gaze_recognizers::LocaleAwareModelRegistry`, a type from an
unstable crate, so those two methods are outside the promise too.

## Growing enums

A public enum in a stable crate marked `#[non_exhaustive]`, such as
`PiiClass`, may gain variants in a minor release, so a `match` on it needs a
wildcard arm. An exhaustive public enum gains a variant only in a major
release. Versioned wire enums (`*V1`) stay closed: a new variant ships in a
new version type.

`#[non_exhaustive]` changes Rust matching only. Serde still rejects unknown
wire values. A wildcard arm must fail closed: an unknown variant never
releases a span or skips protection.

These enums may grow in 1.x, with the fail-closed meaning of an unknown
variant:

| Enum | An unknown variant means |
| --- | --- |
| `gaze_types::SafetyNetRefusalReason` | still a refusal; keep the span refused |
| `gaze_types::nym::NymLabel` | still a detection; protect the span |
| `gaze::SafetyNetPolicyBackend` | a configured safety net; never `None` |
| `gaze::RegistryBuildError` | the registry was not built |
| `gaze::ManifestSweepError` | the sweep refused; fail the request |

These stay exhaustive for 1.x because a new variant would change what the
type means:

- `gaze_types::RecordMatchKind` is adopter-selected policy input, and no
  wildcard has a safe meaning. A new kind first needs a compatibility
  relation, and an unknown kind rejects the policy.
- `gaze_types::EvidenceKind` decides whether a value may propagate in the
  repeat-value sweep; only `Rule` propagates.
- `gaze_types::json_tree::JsonKind` follows the JSON grammar.
- `gaze::FieldPiece` and `gaze::PrefixCacheWriteMode` are two-way switches.
- `gaze_types::inspection::*V1` wire enums are versioned.

## Deprecation

A stable item is removed only in a major release, and only after at least one
minor release that marks it `#[deprecated]` with a `since` version and a note
naming the replacement. The UPGRADE entry for that minor release lists the
migration. The same applies to CLI flags and policy keys: a deprecated flag or
key keeps working and warns on stderr until the next major release.

## Snapshot and manifest compatibility

- A 1.x release restores every manifest and reads every snapshot envelope
  version written by Gaze 0.4.0-rc.1 or later: today envelopes v2 through v8.
  Envelope v1 (Gaze 0.3.x) is not read. Dropping read support for a version
  needs a major release.
- A minor release may write a new envelope version. Older releases are not
  required to read it, so upgrade readers before writers.
- Never re-tokenize a stored manifest to migrate it. A stored manifest that
  fails to restore on a newer release is a critical defect; report it as
  `reversibility-regression`.

## Minimum supported Rust version

The MSRV is the `rust-version` of `gaze-pii` and `gaze-types`, currently Rust
1.100. CI checks the workspace's default features on Rust 1.100.1. A minor release may
raise it, with a CHANGELOG entry; a patch release never does.

## Before 1.0

Before 1.0, a minor release may break any API
([semver item 4](https://semver.org/spec/v2.0.0.html#spec-item-4)). The
remaining planned breaks land before 1.0 so that 1.0 starts from the frozen
API. Until then, a PR that breaks the public API of `gaze-pii` or `gaze-types`
must declare it with an added changelog fragment line that starts with
`- **Breaking:**`, and with an UPGRADE entry.

## How CI enforces it

The `semver` job in `.github/workflows/test.yml` runs
[`scripts/ci/semver_gate.py`](../../scripts/ci/semver_gate.py), which compares
`gaze-pii` and `gaze-types` with the commit the change lands on, using a
pinned `cargo-semver-checks`:

- Before 1.0, a breaking change fails unless the change adds a
  `- **Breaking:**` changelog fragment line. Editing or rewording an existing
  declaration does not count. The same applies while the workspace version is
  a prerelease of a new major version, such as `1.0.0-beta.1`. A prerelease of
  a minor or patch release, such as `1.1.0-beta.1`, admits no break.
- From the final 1.0, a breaking change fails unless the change also bumps the
  major version.

The check covers every Cargo feature, including `perf-timers`, so it is
stricter than the promise there. `ci/integration` requires the job. To run it
locally with `cargo-semver-checks` installed (it writes about 2.5 GB under
`target/semver-checks`):

```sh
python3 scripts/ci/semver_gate.py --event push --base origin/main
```

`cargo-semver-checks` covers the Rust API only. The CLI, policy, daemon,
token, snapshot and proxy contracts are held by their own tests, such as the
snapshot compatibility fixtures and the tutorial gate.
