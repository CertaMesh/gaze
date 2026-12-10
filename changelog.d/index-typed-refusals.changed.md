- **Breaking:** `gaze index ingest` reports its remaining refusals with the same
  typed errors as `gaze clean` instead of free-text detail. An untransformable
  value exits 8 with `{"error":"Untransformable",...}` (was `PolicyConfig`,
  exit 2), and a failing safety net exits 3 with
  `{"error":"SafetyNet","exit":3,"variant":"<variant>"}` (was `SafetyNetConfig`
  with a `detail` string). `gaze_token_bridge::BridgeError` is now
  `#[non_exhaustive]` and gains `Untransformable`, `SafetyNet` and
  `SafetyNetSuspects { count }`, which replace the matching `Session` strings.
  Detection output is unchanged.
