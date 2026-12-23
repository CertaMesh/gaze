# Reference

Look up commands, configuration, contracts and evidence. For design reasoning,
see [Explanation](../explanation/README.md).

## Commands and configuration

- [CLI](cli.md): commands, flags, protocols and exit codes.
- [Policy schema](policy.md): TOML fields, recognizers, validators and locale rules.
- [Example policy](policy.example.toml): starter TOML.
- [Redaction classes and recognizers](redaction-classes.md): drift-checked inventory,
  activation, conflict order and detection gaps.

## Observability

[Metrics catalog](metrics.md): audit columns, conflict tiers, counters,
SafeBundle fields and MCP context, with stability rules.

## Crates

- [Crate map](crates.md): ownership, dependencies and entry points.
- [API stability and semver policy](api-stability.md): what stays stable from
  1.0, deprecation, MSRV, snapshot compatibility and the CI check.

## Security and accessibility

- [Security review](security-review.md): tested invariants, unverified claims and limits.
- [1.0 known limitations](known-limitations-1.0.md): JSON and tool-output over-masking.
- [F1 supported-workflow suite](f1-supported-workflows.md): the frozen zero-leak
  fixtures for 1.0, their specification ID and the known-failure ledger.
- [Third-party artifacts](third-party-artifacts.md): pins, sources, declared
  licences, notices, offline provisioning and open rights questions for every
  linked or downloaded third-party artifact.
- [Accessibility](accessibility.md): CLI, docs and UI requirements.
- [Dashboard browser security](dashboard/browser-security.md): HTTP checks, auth and leases.
- [Dashboard verification](dashboard/accessibility-and-visual-verification.md):
  accessibility checks, 44-state matrix and evidence limits.

## Benchmarks

[Gaze Benchmarks](benchmarks/README.md) holds the measured release results,
scoring contracts, model comparisons and reproduction commands. Public claims
must trace to its committed scorecards. CI checks the page with
[`render_benchmark_doc.py`](../../scripts/bench/render_benchmark_doc.py).
