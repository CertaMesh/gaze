- `gaze document clean`, the `gaze-document` library and the MCP
  `gaze_read_file` tool now withhold all PNG and JPG text from agent-visible
  output, as they do for PDFs. Text that no recognizer matched was previously
  shown as it was read. Image bundles add an
  owner-only `session.json` that `gaze restore --session-file` uses to restore
  the extracted text. Cleaning an image again needs a fresh owner directory,
  and now requires macOS or Linux. The Markdown no longer ends with a newline.
