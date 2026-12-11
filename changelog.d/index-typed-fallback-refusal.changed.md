- `gaze index ingest` reports a safety-net fallback refusal the way `gaze clean`
  does: `{"error":"SafetyNetFallback","exit":3,"reason":"safety_net_fallback_<reason>"}`
  instead of a `SafetyNetConfig` error with free-text detail. The exit code
  stays 3.
  `gaze_token_bridge::BridgeError` gains a `SafetyNetFallback` variant carrying
  the closed reason.
