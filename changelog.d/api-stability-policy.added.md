- The [API stability and semver policy](docs/reference/api-stability.md)
  states what stays stable from 1.0: the CLI, policy TOML, daemon JSONL,
  token, manifest and snapshot formats, proxy behavior, and the `gaze-pii` and
  `gaze-types` crates. It also covers deprecation, MSRV and snapshot
  compatibility. CI now checks the public API of `gaze-pii` and `gaze-types`
  with `cargo-semver-checks`; a breaking change must be declared with an added
  `- **Breaking:**` changelog line.
