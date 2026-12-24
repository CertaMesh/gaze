- **Breaking:** `ProtectionError` can no longer be cast to an integer. The
  numeric values of existing `BoundedRestoreError` and `LabelledValueScanReason`
  variants changed. Match named variants instead of persisting Rust enum casts.
