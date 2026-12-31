<p align="center">
  <img src="docs/assets/gaze-logo.png" alt="Gaze" width="600">
</p>

[![Crates.io](https://img.shields.io/crates/v/gaze-pii.svg)](https://crates.io/crates/gaze-pii) [![License](https://img.shields.io/crates/l/gaze-pii.svg)](https://github.com/CertaMesh/gaze#license) [![docs.rs](https://docs.rs/gaze-pii/badge.svg)](https://docs.rs/gaze-pii) [![Tests](https://github.com/CertaMesh/gaze/actions/workflows/test.yml/badge.svg)](https://github.com/CertaMesh/gaze/actions/workflows/test.yml) [![GitHub stars](https://img.shields.io/github/stars/CertaMesh/gaze?style=social)](https://github.com/CertaMesh/gaze/stargazers)

Gaze replaces personal details with placeholders before an AI model sees them,
then restores them in the reply. The model sees `<Name_N>`; your server keeps
the originals in a restore manifest. The goal is zero PII bytes reaching the
model outside that contract.

This page describes the source checkout. The quickstart installs the
[v1.0.0-beta.1](https://github.com/CertaMesh/gaze/releases/tag/v1.0.0-beta.1)
prerelease. The latest stable release,
[v0.17.0](https://github.com/CertaMesh/gaze/releases/tag/v0.17.0), has
different safety-net and tool restore defaults.
Read [UPGRADE.md](UPGRADE.md) before mixing versions, especially for proxy
tool calls and session snapshots.

![Gaze replaces personal details before the model and restores them after; the manifest stays on your server.](docs/assets/gaze-promise-loop.svg)

Gaze controls outbound PII. It does not defend against prompt injection or filter
unsafe content. Tool-call JSON carries placeholders too; Gaze restores them
before the tool runs, but only for tools you declare
([integration](docs/explanation/how-gaze-works.md#how-it-fits-your-stack),
[`[proxy] restore_tools`](docs/reference/policy.md#proxy)).

## How good is it

The v0.17.0 measurements pass the accepted own-policy numeric and external F2
criteria. Strict own-policy identity remains `not_comparable`, and TRACE's
original net-byte gate fails. [Results and limits](docs/reference/benchmarks/README.md#v017-final-candidate-evidence)
retain the measured source and provenance. The own-corpus panel includes tagged
v0.17.0. Fresh external byte-micro results appear first; historical external
character panels keep their measured version labels.

The [tagged-release benchmark panels](docs/reference/benchmarks/README.md#benchmark-panels)
compare the `gaze setup` policy with Presidio, DataFog, scrubadub, GLiNER and
OPF on their declared configurations. “Leaked” counts PII bytes still reaching
the model. The target is zero.

<!-- BEGIN GENERATED: external-release -->



<!-- END GENERATED: external-release -->

<!-- BEGIN GENERATED: readme-chart -->

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/benchmarks/benchmark-panels-dark.svg">
  <img alt="One byte-micro F2 panel per dataset, Gaze v0.16 and v0.17 with measured competitors; leaked PII bytes under each bar." src="docs/assets/benchmarks/benchmark-panels-light.svg">
</picture>

Gaze v0.17.0 leaks 9,717 PII bytes on our holdout under contract v4 (byte-micro F2 0.901). All five panels use byte-micro F2 and leaked bytes. † marks competitor results awaiting receipt regeneration. [Measurements, setups and limits](docs/reference/benchmarks/README.md#benchmark-panels).

<!-- END GENERATED: readme-chart -->

## How does it work

![Steps 1 to 4, normalize, recognize, resolve and swap, are the deterministic floor. Step 5, the safety net enabled by the gaze setup policy, and step 6, the output check, give a second opinion. The AI model sees placeholders only, and step 7 restores the reply.](docs/assets/gaze-seven-steps.svg)

1. Bundled rules find structured details using formats, checksums and cues.
2. NER finds names and places.
3. The resolver picks one candidate per span; Gaze emits a placeholder and manifest entry.
   Each session has its own placeholder namespace. Placeholders trace to rules or recognizers.
4. The `gaze setup` policy runs local Nym to find missed PII and tokenize it.
5. Restore replaces issued placeholders with originals. Unknown placeholders are refused.

Gaze fails closed on missing configured models and unknown rules. With a safety
net enabled, this checkout defaults to `resolve` with a `refuse` fallback:
Gaze tries reversible tokenization and refuses if that fails. The v0.17.0
default fallback writes one-way markers instead. See [safety-net modes](docs/explanation/safety-net/safety-net-modes.md).

[How Gaze works](docs/explanation/how-gaze-works.md) covers the seven steps,
a support ticket and safety-net modes.

## Quickstart

Try this in Bash with Rust and `jq` installed. Setup downloads the pinned
models. The example simulates a reply locally, without calling an AI service.

```sh
cargo install gaze-cli --locked --version 1.0.0-beta.1
gaze setup --non-interactive
result=$(printf 'From: %s %s <%s@%s>' Ada Example ada example.invalid | gaze clean --policy gaze.toml)
jq -r .clean_text <<< "$result"
```

Only send `clean_text` to the model. It looks like `From: <Name_N> <<Email_N>>`
with a random session prefix on each token. Keep `result` private: its
`session_blob` contains the originals.

Change `From:` to `Reply to:` while keeping the tokens intact. Restore the
reply locally:

```sh
jq '{session_blob, text: (.clean_text | sub("^From:"; "Reply to:"))}' <<< "$result" |
  gaze restore | jq -r .text
```

You should see `Reply to: Ada Example <ada [at] example.invalid>` with a real
`@`. Now change the email token’s number to one the session never issued.
`gaze restore` rejects it with `UnknownToken` (exit 3) and prints no reply:

```sh
jq '{session_blob, text: (.clean_text | sub("Email_[0-9]+"; "Email_999"))}' <<< "$result" | gaze restore
```

`gaze setup` verifies pinned NER and Nym bundles, writes `gaze.toml` with Nym on,
and checks both detectors. It prints Nym's MIT model licence and the open
[training-data licence review](docs/explanation/safety-net/safety-nets.md#licence-review-open).
Use `gaze setup --safety-net none` for NER only. OPF stays opt-in.

`gaze setup --dob-judge` installs a SHA-pinned local GLiNER bundle and enables
cue-less birth-date judgments. It stays opt-in while its bundle is 352 MB:
the benchmark reduces leaked DOB bytes from 810 to 725, adds no false-positive
bytes, and adds 664 MiB peak memory
([mechanism arms](docs/reference/benchmarks/README.md#per-mechanism-arms)).
`--dob-model-dir <path>` selects its directory. Setup checks a synthetic birth
date before writing the policy.

## Where next

- [How Gaze works](docs/explanation/how-gaze-works.md): a support ticket from input to restore, the seven steps, the safety-net modes, and a glossary.
- [Feature comparison](docs/explanation/feature-comparison.md): sourced capabilities and limits alongside Presidio, DataFog, scrubadub, GLiNER, OPF, and LLM Guard.
- [Getting started](docs/tutorials/getting-started.md): the same round trip from Rust, in about ten minutes.
- [Use the `gaze setup` policy from Rust](docs/how-to/rust-library.md): the Nym-enabled pipeline as a library.
- [Audit and restore](docs/how-to/audit-and-restore.md): the metadata audit log and the restore contract.
- [AI support drafts in production](docs/explanation/support-drafts-in-production.md): how [`gaze-ghostwriter`](https://github.com/CertaMesh/gaze-ghostwriter) keeps the customer out of the model.
- [CLI reference](crates/gaze-cli/README.md) and [policy reference](docs/reference/policy.md).
- [All documentation](docs/README.md).

## Install

Install the CLI from crates.io. Cargo installs a prerelease only when you name
its version:

```sh
cargo install gaze-cli --locked --version 1.0.0-beta.1
```

Or build from source (latest `main`, or to enable extra features):

```sh
git clone https://github.com/CertaMesh/gaze.git
cd gaze
cargo install --path crates/gaze-cli
```

The [release workflow](.github/workflows/release-build.yml) builds these binaries
with a matching `.sha256` file and the `document`, `mcp` and `proxy` features. The
[v0.17.0 release](https://github.com/CertaMesh/gaze/releases/tag/v0.17.0)
has only the first two targets and does not include MCP.

| Platform | Artifact |
| --- | --- |
| Apple Silicon macOS | `gaze-aarch64-apple-darwin` |
| Linux x86_64, glibc 2.39+ | `gaze-x86_64-linux-gnu` |
| Linux arm64, glibc 2.39+ | `gaze-aarch64-linux-gnu` |

Use the arm64 Linux binary in arm64 containers, including containers on Apple
Silicon. Other targets: `cargo build --release -p gaze-cli`.

Before using the proxy with tools, check `gaze --version`. The v0.17.0 proxy
restores originals into all tool arguments. From v1.0.0-beta.1 on, the proxy
restores them only into
[declared tools](docs/how-to/proxy/set-up-proxy.md#declare-the-tools-that-receive-originals).
After the quickstart, start the proxy:

```sh
gaze proxy start --policy gaze.toml
export OPENAI_BASE_URL=http://127.0.0.1:8787/v1
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787
```

Claude Code also needs an explicit beta allowlist. See
[proxy setup](docs/how-to/proxy/set-up-proxy.md#point-your-sdk-at-the-proxy)
for the flags, supported request shapes, and documented refusals.

For MCP hosts (Claude Code, Claude Desktop, Cursor), check `gaze mcp --help`.
The default Cargo install omits MCP. From a source checkout, build it with
the `mcp` feature, which also enables `document`:

```sh
cargo install --path crates/gaze-cli --features mcp
gaze mcp install --client=claude-code
gaze mcp doctor
```

The MCP server exposes `gaze_read_file` and `gaze_read_text`, returning tokenized
content plus a `manifest_id` that identifies the call record. It uses bundled rules,
without the NER or Nym models from `gaze setup`. Client config paths:
[`crates/gaze-cli/README.md`](crates/gaze-cli/README.md#mcp-installation).

For library use, see [Use the `gaze setup` policy from Rust](docs/how-to/rust-library.md).

## Workspace and crates.io

Choose from the 14 published crates in the [crate map](docs/reference/crates.md).
For the Rust runtime (package `gaze-pii`, library name `gaze`):

```sh
cargo add gaze-pii@1.0.0-beta.1
```

The core has no `rusqlite` dependency; SQLite auditing lives in `gaze-audit`.
[Document codec extensions](docs/explanation/document/document-extension.md).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for local gates and signed DCO commits (`git commit -S -s`, no CLA). Governance: [`docs/explanation/governance.md`](docs/explanation/governance.md).

## License

Dual-licensed under either of [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
