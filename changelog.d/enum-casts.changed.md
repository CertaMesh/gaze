- **Breaking:** `ProtectionError` can no longer be cast to an integer. The
  numeric values of existing `BoundedRestoreError`, `LabelledValueScanReason`
  and `ProxyErrorCode` variants changed. Match named variants instead of
  persisting Rust enum casts. Exhaustive matches need an arm for the new
  `ProxyErrorCode::ProviderOriginPii` and `BuildError::Untransformable`.
