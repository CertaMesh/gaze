- Release builds are now installed on a fresh runner per target and checked end
  to end before the GitHub release is published: setup and its doctor check, strict restore, the
  stdio daemon, and the proxy in the foreground and as a daemon against a mock
  provider whose received bytes must hold no fixture value. A killed proxy
  daemon and missing models must fail closed. A `rehearse` dispatch input runs
  the same builds and checks without publishing.
- The CLI reference now lists `gaze eval`.
