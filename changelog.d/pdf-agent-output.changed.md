- `gaze document clean` and the MCP `gaze_read_file` tool now withhold all PDF
  text from agent-visible output. Headings and ordinary prose become reversible
  tokens, like recognized values. PDF bundles add an owner-only `session.json`
  that `gaze restore --session-file` uses to restore the extracted text.
  Cleaning a PDF again needs a fresh owner directory, because Gaze refuses to
  replace an existing `session.json`.
