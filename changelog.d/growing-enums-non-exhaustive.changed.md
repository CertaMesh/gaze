- **Breaking:** `SafetyNetRefusalReason`, `NymLabel`, `SafetyNetPolicyBackend`,
  `RegistryBuildError` and `ManifestSweepError` are now `#[non_exhaustive]`, so
  1.x releases can add variants. A `match` on them outside their crate needs a
  wildcard arm that fails closed; UPGRADE lists the fallback for each. Detection
  output, serde, wire and audit spellings are unchanged.
