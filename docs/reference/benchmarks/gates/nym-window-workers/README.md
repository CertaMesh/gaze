# Nym window-worker proof

Nym scores a text in overlapping windows of 512 pieces. A request's uncached windows
now run on two worker threads by default instead of one after another. The workers share
one ONNX Runtime session, which runs with deterministic compute, one inter-op thread and
sequential execution. Each window's scores come back indexed by its place in the window
plan, and the merger adds them in plan order, so scheduling cannot reorder them. That is
safe only if a window's scores do not depend on which thread ran it, or on another
window running at the same time. If they did, the worker count would change detection
output.

## What the proof compares

`verify_nym_threads` loads one session with one intra-op thread and one window worker,
and one session per count in `GAZE_NYM_VERIFY_WINDOW_WORKERS` (default `2,4`) with the
default four intra-op threads. It scores every input text with each session, without
inference reuse, so every window of a text runs through the worker pool. It then compares
the tokenizer char offsets and, for every piece, the label, the begin flag and every bit
of the score mass. Any difference exits with an error naming the document and worker
count. The proof fails unless at least one input spans more than one window.

The inputs are the F8 envelope workload: for generator seeds 20261126 to 20261225, every
history block and the new message from `scripts/perf/f8_envelope.py` `conversation()`,
plus each whole conversation joined into one text. That is 1,400 synthetic EN/DE texts;
the 100 joined conversations are about 36 KiB each and span many windows.

## Run it

```sh
cargo build --release -p gaze-recognizers --features safety-net-nym,test-support \
  --example verify_nym_threads
mkdir -p target/nym-window-workers
python3 - <<'EOF'
import importlib.util, json
spec = importlib.util.spec_from_file_location("f8", "scripts/perf/f8_envelope.py")
f8 = importlib.util.module_from_spec(spec); spec.loader.exec_module(f8)
with open("target/nym-window-workers/inputs.jsonl", "w") as out:
    for seed in range(100):
        history, new = f8.conversation(20261126 + seed, 1)
        for text in history + new + ["\n\n".join(history + new)]:
            out.write(json.dumps({"text": text}, ensure_ascii=False) + "\n")
EOF
GAZE_NYM_VERIFY_THREADS= \
GAZE_NYM_MODEL_DIR="$HOME/.local/share/gaze/models/nym-small-int8" \
  target/release/examples/verify_nym_threads < target/nym-window-workers/inputs.jsonl
```

`GAZE_NYM_VERIFY_THREADS=` skips the intra-op comparison, which
[its own proof](../nym-intra-threads/README.md) covers.

## Result

RESULT_PENDING

## Limits

The proof covers the CPU execution provider and the machines it ran on. A new ONNX
Runtime version, execution provider or CPU architecture needs a fresh run. Detection
output is also checked end to end: the F8 laptop envelope gave the same output digest,
`c5a39f4aa98aceb3de0e0abad374ffd1067137c8a3d1fc99c55e3b41cfdd7b51`, for main with one
worker and for two workers in every run, and `compare` requires byte-identical output.
