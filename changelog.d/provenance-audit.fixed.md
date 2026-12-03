- `gaze setup` now prints a notice for the Davlan NER model it always installs:
  the repository, revision and declared AFL-3.0 model-card licence. The GLiNER
  notice now says that the pinned ONNX conversion declares no licence and that
  Apache-2.0 is its base model's licence. Both link to the new
  [third-party artifacts](docs/reference/third-party-artifacts.md) reference,
  which lists every linked or downloaded artifact with its pin, source, declared
  licence, offline provisioning and open rights questions.
- `THIRD-PARTY-LICENSES.txt` now covers the crates linked through the `mcp`
  feature, which release binaries have included since it shipped. The script
  reads the feature set from the release build.
- Releases refuse to publish a `SHA256SUMS.ner` asset that differs from the NER
  pin compiled into Gaze, and the release build refuses a cached ONNX Runtime
  download on macOS runners as well as Linux.
