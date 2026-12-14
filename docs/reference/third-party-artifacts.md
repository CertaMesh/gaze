# Third-party artifacts

This page lists every third-party artifact a Gaze release binary links, or that
`gaze setup` or `scripts/fetch/*` downloads. It gives the pin, source, declared
licence, the notice Gaze shows, how to provision it offline, and how to update or
roll it back. It records facts and open rights questions. It states no legal
conclusion: "declared licence" is what the upstream card or file says.

Release binaries are built with the features in `GAZE_RELEASE_FEATURES`
(`.github/workflows/release-build.yml`): `document`, `mcp` and `proxy`, plus the
`gaze-cli` defaults `proxy` and `setup`. `setup` enables the Nym safety net. They do
not contain the OpenAI Privacy Filter safety net, `index` or `dashboard`.

## Notices

- Every GitHub Release ships `THIRD-PARTY-LICENSES.txt`, written by
  `scripts/release/third-party-licenses.sh`. It covers every Rust crate linked
  with the release feature set, C and C++ code vendored inside those crates, and
  the ONNX Runtime 1.24.2 `LICENSE` and `ThirdPartyNotices.txt`. It also points to
  the ONNX Runtime and Eigen sources, and carries the attribution and Apache-2.0
  licence of gline-rs, whose code `dob_judge.rs` adapts.
- Models are not shipped. `gaze setup` downloads them from Hugging Face and prints
  a notice for each one it installs: the repository, revision, declared model-card
  licence, and a link to this page or to the Nym licence review.

## Artifacts

| Artifact | Delivery | Pin | Declared licence |
| --- | --- | --- | --- |
| Davlan mBERT NER (int8 ONNX) | `gaze setup` (always) | Hugging Face revision and per-file SHA-256 | Mirror and base card: AFL-3.0 |
| Nym-small (int8) | `gaze setup` (default safety net) | Hugging Face revision and per-file SHA-256 | Card: MIT |
| GLiNER date-of-birth judge (int8 ONNX) | `gaze setup --dob-judge` (opt-in) | Hugging Face revision and per-file SHA-256 | Mirror card: none. Base card: Apache-2.0 |
| OpenAI Privacy Filter (OPF) | Installed by the user; source builds only | Git commit and checkpoint bundle digest | Apache-2.0 |
| ONNX Runtime 1.24.2 | Linked statically at build time by `ort-sys` | `ort =2.0.0-rc.12`, per-target archive SHA-256 | MIT, with third-party notices |
| Tesseract | Installed by the user, run as a subprocess | None | Not verified here |
| PDFium | Installed by the user, loaded at runtime | None | Not verified here |
| Embedded rulepacks, dictionaries, label map | Compiled in | In-tree | Project-authored, except one recognizer ported from Presidio |
| gline-rs-derived code in `dob_judge.rs` | Compiled in | gline-rs commit `f1f8923a7af972855909302a843063d958f69d95` | Apache-2.0 |
| Rust crates and vendored C/C++ | Linked statically | `Cargo.lock` | See `THIRD-PARTY-LICENSES.txt` |

### Davlan mBERT NER

- **Source:** `https://huggingface.co/onnx-community/bert-base-multilingual-cased-ner-hrl-ONNX`
  at revision `cfe67b1c1c4c91c1b26ac192955fc0971e62d8c8`. It is an ONNX
  conversion of `Davlan/bert-base-multilingual-cased-ner-hrl`, itself fine-tuned
  from `google-bert/bert-base-multilingual-cased` (card: Apache-2.0).
- **Pin:** `DAVLAN_NER_SHA256SUMS` and `DAVLAN_NER_BUNDLE_SHA256` in
  `crates/gaze-recognizers/src/ner/pinned.rs`. Gaze renames
  `onnx/model_int8.onnx` to `model.onnx` and adds its own `labels.json`, which is
  pinned with the other files.
- **Notice:** setup names both the mirror and the base model, and links the
  [AFL-3.0 text](https://opensource.org/license/afl-3-0-php) that both cards
  declare.
- **Release asset:** `SHA256SUMS.ner`. The release workflow regenerates it from
  Hugging Face and refuses to publish unless it is byte-identical to
  `DAVLAN_NER_SHA256SUMS` (`scripts/release/check_ner_sums.py`).
- **Verification:** `gaze setup` verifies the bundle against the pin. At runtime,
  the NER loader verifies each file against the `SHA256SUMS` inside the model
  directory, not against the pin, so `[ner].model_dir` can point at an adopter's
  own bundle. Provenance is therefore enforced at install time.

### Nym-small

- **Source:** `https://huggingface.co/Wismut/nym-pii-multilingual-small` at
  revision `4348999cd3c2e20c49615e9af7c6bbb45b64cd85`, files under `int8/`.
- **Pin:** `crates/gaze-recognizers/src/safety_net/nym/artifacts.rs`. Setup and
  runtime both verify the pinned bundle digest.
- **Licence review:** open; see
  [Safety nets](../explanation/safety-net/safety-nets.md#licence-review-open).

### GLiNER date-of-birth judge

- **Source:** `https://huggingface.co/onnx-community/gliner_multi_pii-v1` at
  revision `2e0397a7e8a250d76c37122232b3cbde42c8d629`. It is an ONNX conversion
  of `urchade/gliner_multi_pii-v1` (card: Apache-2.0).
- **Pin:** `GLINER_DOB_SHA256SUMS` and `GLINER_DOB_BUNDLE_SHA256` in
  `crates/gaze-recognizers/src/dob_judge.rs`. Setup and runtime both verify the
  pinned bundle digest; a `[dob_judge]` policy with a missing or tampered bundle
  fails to build.
- **Training data:** LLM-annotated Pile text with mixed source terms; see
  question 5 under [Rights questions](#rights-questions).

### OpenAI Privacy Filter

- **Source:** `https://github.com/openai/privacy-filter` at commit
  `f7f00ca7fb869683eb732c010299d901457f19c3`, installed by
  `scripts/fetch/fetch-openai-privacy-filter.sh`. The checkpoint comes from
  `hf download openai/privacy-filter --include "original/*"` with no revision; the
  script then checks the checkpoint bundle digest and exits `5` on a mismatch. The
  script also runs `pip install` without pinned Python dependencies.
- **Pin:** `OPF_CHECKPOINT_BUNDLE_SHA256` in
  `crates/gaze-recognizers/src/safety_net/openai_filter/backend/subprocess.rs`.
- **Verification today:** only source builds with the `safety-net-openai`
  feature can use OPF. `gaze setup --safety-net opf` checks the pinned
  checkpoint digest. At runtime, `gaze clean --safety-net openai-filter` and
  `gaze index --safety-net openai-filter` check that the checkpoint exists and
  has safe ownership and modes, but do not compare it with the pinned digest, so
  a different checkpoint loads.

### ONNX Runtime

`ort-sys 2.0.0-rc.12` downloads a prebuilt ONNX Runtime 1.24.2 archive from
`cdn.pyke.io/0/pyke:ort-rs/ms@1.24.2/<target>.tar.lzma2` at build time,
checks its pinned SHA-256, and links it statically. Nothing is downloaded at
runtime. `ort-sys` reuses an extracted cache directory without re-hashing it, so
the release build refuses to start when a cached extract exists in any of the
directories `ort-sys` uses. `ORT_LIB_LOCATION` links a locally built ONNX
Runtime instead.

## Offline provisioning

Copy pinned bundles from a networked machine, then point Gaze at them:

| Artifact | Command on the offline machine |
| --- | --- |
| Davlan NER | `gaze setup --model-dir <dir>` reuses a directory whose files match the pin and skips only the Davlan download. Setup still installs the Nym safety net, its default with or without `--non-interactive`, so also pre-provision Nym (next row), or pass `--safety-net none` to deliberately set up NER without a safety net. `scripts/fetch/fetch-ner-model.sh [dest_dir]` builds a Davlan directory on a networked machine. |
| Nym | Place the bundle in `$XDG_DATA_HOME/gaze/models/nym-small-int8` (else `~/.local/share/gaze/models/nym-small-int8`); `gaze setup` reuses it. At runtime, `--nym-model-dir`, `GAZE_NYM_MODEL_DIR` or `[safety_net.nym].model_dir` select another directory. |
| GLiNER | `gaze setup --dob-judge --dob-model-dir <dir>` reuses a verified directory. |
| OPF | `gaze setup --safety-net opf` reuses a checkpoint in `OPF_CHECKPOINT` or `~/.opf/privacy_filter` whose digest matches the pin. |

Bundle directories must be mode `0700`, owned by the user running Gaze, and
contain no symlinks. Setup repairs loose modes only for Davlan NER and Nym
directories.

## Update and rollback

Pins are compile-time constants, so a new pin ships only in a new Gaze release.
Setup refuses to reuse a non-empty directory that fails verification; delete it
or pass another directory. Installs are atomic: download to a temporary
directory, verify, then rename. To roll back, run the older Gaze release against
a bundle that matches its pin.

## Rights questions

Questions keep the numbers they were first recorded with. This page states no legal conclusion.

### Decided

The project decided these on 2026-12-03, except where an entry gives its own date.

- **Question 1: Davlan NER training data.** Affects: Davlan NER. The
  [Davlan card](https://huggingface.co/Davlan/bert-base-multilingual-cased-ner-hrl)
  lists CoNLL-2003, whose English text is Reuters RCV1 distributed by NIST under
  [research agreements](https://trec.nist.gov/data/reuters/reuters.html) and
  whose German text is from the ECI/MCI corpus,
  [for research purposes only](https://catalog.ldc.upenn.edu/license/eci-slash-mci-user-agreement.pdf).
  It also lists [I-CAB](https://ontotext.fbk.eu/icab.html), available for
  research under a licence agreement. Gaze states no conclusion on whether these
  terms reach weights trained on that data. Decision (2026-12-04): keep Davlan
  NER as the default model and disclose its training data here. A search found
  no better fit. The multilingual NER models found that avoid research-only
  training data are trained on WikiANN, whose labels are generated from
  Wikipedia links rather than annotated by people, and are individual uploads
  without a maintained source. Changing the default model changes detection, so a
  replacement must also pass the benchmark gain gate. Evaluating one stays open
  for a later release.
- **Question 2: AFL-3.0 attribution.** Affects: Davlan NER. AFL-3.0 §6 asks derivative
  works to retain copyright, licensing and Attribution Notices; the upstream
  cards carry a licence tag and no copyright line or Attribution Notice.
  Decision: setup prints the source, revision and declared licence, and links the
  [AFL-3.0 text](https://opensource.org/license/afl-3-0-php).
- **Question 3: AFL-3.0 on the ONNX conversion.** Affects: Davlan NER. The onnx-community
  mirror re-declares `afl-3.0` with no statement from Davlan. Decision: cite both
  the mirror and the base model, whose cards both declare AFL-3.0.
- **Question 4: GLiNER conversion without a licence.** Affects: GLiNER judge. The
  [pinned mirror card](https://huggingface.co/onnx-community/gliner_multi_pii-v1)
  declares no licence; the
  [base model card](https://huggingface.co/urchade/gliner_multi_pii-v1) declares
  Apache-2.0. Gaze states no conclusion on whether Apache-2.0 covers the conversion or
  who the licensor is. Decision (2026-12-12): the judge stays opt-in
  (`gaze setup --dob-judge`), and this page discloses that the pinned
  conversion declares no licence.
- **Question 5: GLiNER training lineage.** Affects: GLiNER judge. The base model was
  fine-tuned on `urchade/synthetic-pii-ner-mistral-v1` from
  `urchade/gliner_multi-v2.1`, trained on `urchade/pile-mistral-v0.1` (all cards:
  Apache-2.0). That data is LLM-annotated Pile text, whose sources have mixed
  terms, and earlier GLiNER releases were CC-BY-NC-4.0. Gaze states no
  conclusion on whether those terms reach the weights. Decision (2026-12-13):
  the declared Apache-2.0 lineage is sufficient for an opt-in model; the judge
  stays opt-in and this page discloses its training lineage.
- **Question 6: OPF checkpoint revision.** Affects: OPF. The checkpoint was downloaded from
  Hugging Face without a revision. Decision: pin the Hugging Face revision as
  well as the checkpoint digest, and enforce the digest at runtime. Not yet
  implemented; until it is, OPF behaves as described above.
- **Question 7: ONNX Runtime component set and distributor terms.** Affects: every release
  binary. Decision: keep shipping the full upstream notices and add pointers to
  the ONNX Runtime 1.24.2 and Eigen sources in `THIRD-PARTY-LICENSES.txt`. The
  upstream ONNX Runtime repository has returned 404 since 2026-11-17, which the
  pointer states.
- **Question 8: gline-rs licence copy.** Affects: every release binary. Decision:
  `THIRD-PARTY-LICENSES.txt` carries the gline-rs attribution and its Apache-2.0
  licence text, taken from gline-rs at the adapted commit.
- **Question 9: Homebrew formula.** Affects: `dist/homebrew/gaze.rb`. The formula installs
  the v0.6.4 binary and declares `Apache-2.0`, which matches that release; Gaze is
  `Apache-2.0 OR MIT` from v0.6.5. Decision: at the next release, update the
  formula's version, checksum and licence together. Its licence does not change
  while it still installs v0.6.4.

### Open

No question on this page is open.


The Nym training-data question is tracked in
[Safety nets](../explanation/safety-net/safety-nets.md#licence-review-open).
