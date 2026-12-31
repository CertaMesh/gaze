- `gaze document clean`, the `gaze-document` library and the MCP
  `gaze_read_file` tool now withhold all PNG and JPG text from agent-visible
  output, as they do for PDFs. Text that no recognizer matched was previously
  shown as it was read. Image bundles written to disk add an owner-only
  `session.json` that `gaze restore --session-file` uses to restore the
  extracted text. Cleaning an image to disk again needs a fresh owner directory,
  and now requires macOS or Linux. The MCP tool writes no session file. Gaze no
  longer adds a final newline to the Markdown for images or PDFs.
