//! In-process ONNX Runtime backend for the pinned Nym-small int8 model.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::reuse::{self, InferenceRequest, View, WindowKey};

use gaze_types::nym::NymOperatingPoint;
use gaze_types::SafetyNetError;

use super::artifacts::{
    verify_id2label, verify_nym_bundle_with_digest, NYM_SMALL_CONFIG_FILE,
    NYM_SMALL_INT8_BUNDLE_SHA256, NYM_SMALL_MODEL_FILE, NYM_SMALL_TOKENIZER_FILE,
};
use super::decode::{
    check_char_coverage, decode_pieces, plan_windows, softmax_row, NymSpan, PieceScore, RowMerger,
    ScoredPieces, NUM_LABELS,
};

const DEFAULT_MAX_INPUT_BYTES: usize = 1024 * 1024;
/// Four intra-op threads by default. Piece scores are bit-identical across thread
/// counts (see `docs/reference/benchmarks/gates/nym-intra-threads/`), so the count only
/// trades latency against CPU. Lower it with [`NymConfig::with_intra_threads`] when
/// the caller's own thread pool needs the cores.
pub const DEFAULT_NYM_INTRA_THREADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();
/// Window workers: ORT sessions that share prepacked weights and score a request's
/// uncached windows in parallel. Each window's scores do not depend on which
/// session ran it, and windows merge in plan order, so output is identical for any count.
pub const DEFAULT_NYM_WINDOW_WORKERS: NonZeroUsize = NonZeroUsize::new(1).unwrap();

/// Configuration for the Nym-small safety net.
#[derive(Debug, Clone)]
pub struct NymConfig {
    model_dir: PathBuf,
    operating_point: NymOperatingPoint,
    intra_threads: NonZeroUsize,
    window_workers: NonZeroUsize,
    max_input_bytes: usize,
    expected_bundle_sha256: &'static str,
}

impl NymConfig {
    /// A config for the bundle at `model_dir` with the op-B operating point.
    pub fn new(model_dir: impl Into<PathBuf>) -> Self {
        Self {
            model_dir: model_dir.into(),
            operating_point: NymOperatingPoint::op_b(),
            intra_threads: DEFAULT_NYM_INTRA_THREADS,
            window_workers: DEFAULT_NYM_WINDOW_WORKERS,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            expected_bundle_sha256: NYM_SMALL_INT8_BUNDLE_SHA256,
        }
    }

    /// Reads `GAZE_NYM_MODEL_DIR` (required) and `GAZE_NYM_INTRA_THREADS` (optional).
    pub fn from_env() -> Result<Self, SafetyNetError> {
        let model_dir =
            std::env::var_os("GAZE_NYM_MODEL_DIR").ok_or_else(|| SafetyNetError::Unavailable {
                reason: "GAZE_NYM_MODEL_DIR is not set".to_string(),
            })?;
        let mut config = Self::new(model_dir);
        if let Some(raw) = std::env::var_os("GAZE_NYM_INTRA_THREADS") {
            let threads = raw
                .to_str()
                .and_then(|value| value.parse::<NonZeroUsize>().ok())
                .ok_or_else(|| SafetyNetError::Unavailable {
                    reason: "GAZE_NYM_INTRA_THREADS must be a positive integer".to_string(),
                })?;
            config = config.with_intra_threads(threads);
        }
        if let Some(raw) = std::env::var_os("GAZE_NYM_WINDOW_WORKERS") {
            let workers = raw
                .to_str()
                .and_then(|value| value.parse::<NonZeroUsize>().ok())
                .ok_or_else(|| SafetyNetError::Unavailable {
                    reason: "GAZE_NYM_WINDOW_WORKERS must be a positive integer".to_string(),
                })?;
            config = config.with_window_workers(workers);
        }
        Ok(config)
    }

    pub fn with_operating_point(mut self, operating_point: NymOperatingPoint) -> Self {
        self.operating_point = operating_point;
        self
    }

    pub fn with_intra_threads(mut self, intra_threads: NonZeroUsize) -> Self {
        self.intra_threads = intra_threads;
        self
    }

    pub fn with_window_workers(mut self, window_workers: NonZeroUsize) -> Self {
        self.window_workers = window_workers;
        self
    }

    pub fn with_max_input_bytes(mut self, max_input_bytes: usize) -> Self {
        self.max_input_bytes = max_input_bytes;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn with_expected_bundle_sha256_for_tests(mut self, sha256: &'static str) -> Self {
        self.expected_bundle_sha256 = sha256;
        self
    }

    pub fn model_dir(&self) -> &Path {
        &self.model_dir
    }

    pub fn operating_point(&self) -> &NymOperatingPoint {
        &self.operating_point
    }

    pub fn intra_threads(&self) -> NonZeroUsize {
        self.intra_threads
    }

    pub fn window_workers(&self) -> NonZeroUsize {
        self.window_workers
    }
}

/// Loaded tokenizer and ORT session.
pub(crate) struct NymOrtBackend {
    config: NymConfig,
    generation: u64,
    tokenizer: tokenizers::Tokenizer,
    /// One session per window worker; they share prepacked weights.
    sessions: Vec<Mutex<ort::session::Session>>,
    bos: u32,
    eos: u32,
}

impl std::fmt::Debug for NymOrtBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NymOrtBackend")
            .field("intra_threads", &self.config.intra_threads)
            .finish_non_exhaustive()
    }
}

impl NymOrtBackend {
    pub(crate) fn new(config: NymConfig) -> Result<Self, SafetyNetError> {
        let _constructor = gaze_types::perf_span!("nym_model_constructor_ns");
        verify_nym_bundle_with_digest(&config.model_dir, config.expected_bundle_sha256)?;
        let config_json =
            std::fs::read(config.model_dir.join(NYM_SMALL_CONFIG_FILE)).map_err(|_| {
                SafetyNetError::WeightsMissing {
                    path: format!("<missing:{NYM_SMALL_CONFIG_FILE}>"),
                }
            })?;
        verify_id2label(&config_json)?;

        let unavailable =
            |what: &str, err: &dyn std::fmt::Display| SafetyNetError::ModelUnavailable {
                reason: format!("nym {what}: {}", sanitize_error(&err.to_string())),
            };
        let tokenizer_load = gaze_types::perf_span!("tokenizer_load_ns");
        let mut tokenizer =
            tokenizers::Tokenizer::from_file(config.model_dir.join(NYM_SMALL_TOKENIZER_FILE))
                .map_err(|err| unavailable("tokenizer failed to load", &err))?;
        tokenizer
            .with_truncation(None)
            .map_err(|err| unavailable("tokenizer truncation could not be disabled", &err))?;
        tokenizer.with_padding(None);
        let special = |token: &str| {
            tokenizer
                .token_to_id(token)
                .ok_or_else(|| SafetyNetError::ModelUnavailable {
                    reason: format!("nym tokenizer has no {token} token"),
                })
        };
        let (bos, eos) = (special("<bos>")?, special("<eos>")?);

        drop(tokenizer_load);
        let model_load = gaze_types::perf_span!("model_load_ns");
        let prepacked = ort::session::builder::PrepackedWeights::new();
        let sessions = (0..config.window_workers.get())
            .map(|_| {
                ort::session::Session::builder()
                    .map_err(|err| unavailable("ort session failed to initialize", &err))?
                    .with_intra_threads(config.intra_threads.get())
                    .map_err(|err| unavailable("ort intra-op threads failed", &err))?
                    .with_inter_threads(1)
                    .map_err(|err| unavailable("ort inter-op threads failed", &err))?
                    .with_parallel_execution(false)
                    .map_err(|err| unavailable("ort sequential execution failed", &err))?
                    .with_deterministic_compute(true)
                    .map_err(|err| unavailable("ort deterministic compute failed", &err))?
                    .with_prepacked_weights(&prepacked)
                    .map_err(|err| unavailable("ort prepacked weights failed", &err))?
                    .commit_from_file(config.model_dir.join(NYM_SMALL_MODEL_FILE))
                    .map(Mutex::new)
                    .map_err(|err| unavailable("ort model failed to load", &err))
            })
            .collect::<Result<Vec<_>, _>>()?;
        drop(model_load);
        Ok(Self {
            config,
            generation: reuse::model_generation(),
            tokenizer,
            sessions,
            bos,
            eos,
        })
    }

    pub(crate) fn operating_point(&self) -> &NymOperatingPoint {
        &self.config.operating_point
    }

    pub(crate) fn infer_view(
        &self,
        clean: &str,
        view: View,
    ) -> Result<Vec<NymSpan>, SafetyNetError> {
        let scores = self.score_pieces_view(clean, view)?;
        decode_pieces(clean, &scores.0, &scores.1, &self.config.operating_point)
    }

    /// Tokenizes `clean` and scores every piece: `(char offsets, per-piece scores)`.
    #[cfg(feature = "test-support")]
    pub(crate) fn score_pieces(&self, clean: &str) -> Result<ScoredPieces, SafetyNetError> {
        self.score_pieces_view(clean, View::Stable)
    }

    fn score_pieces_view(&self, clean: &str, view: View) -> Result<ScoredPieces, SafetyNetError> {
        let _request = InferenceRequest::if_absent();
        if clean.len() > self.config.max_input_bytes {
            return Err(SafetyNetError::InputTooLarge {
                limit: self.config.max_input_bytes,
                actual: clean.len(),
            });
        }
        let tokenize_perf = gaze_types::perf_span!("nym_tokenize_ns");
        let encoding = self
            .tokenizer
            .encode_char_offsets(clean, false)
            .map_err(|err| SafetyNetError::Runtime {
                message: format!("nym tokenizer failed: {}", sanitize_error(&err.to_string())),
            })?;
        drop(tokenize_perf);
        let ids = encoding.get_ids();
        let offsets = encoding.get_offsets().to_vec();
        let chars = clean.chars().collect::<Vec<_>>();
        check_char_coverage(&chars, &offsets)?;
        let mut merger = RowMerger::new(ids.len());
        let windows = plan_windows(ids.len()).collect::<Vec<_>>();
        let mut planned = Vec::with_capacity(windows.len());
        for window in &windows {
            let window_ids = &ids[window.clone()];
            let (start, end) = offsets[window.clone()]
                .iter()
                .fold((chars.len(), 0), |(start, end), &(a, b)| {
                    (start.min(a), end.max(b))
                });
            let bytes = chars[start..end].iter().collect::<String>();
            let key = WindowKey::new(
                self.generation,
                &self.config.operating_point,
                view,
                bytes,
                window_ids,
            );
            let cached = reuse::get(&key);
            #[cfg(feature = "test-support")]
            if let Some(rows) = &cached {
                if reuse::verification_enabled() {
                    let fresh = self.run_window(0, window_ids)?;
                    if !rows
                        .iter()
                        .flatten()
                        .map(|p| p.to_bits())
                        .eq(fresh.iter().flatten().map(|p| p.to_bits()))
                    {
                        return Err(SafetyNetError::InvalidOutput {
                            message: "Nym reused window differs from fresh inference".into(),
                        });
                    }
                    reuse::verified_window();
                }
            }
            planned.push((key, cached));
        }
        let misses = planned
            .iter()
            .enumerate()
            .filter(|(_, (_, cached))| cached.is_none())
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let mut fresh = self.run_windows(&windows, ids, &misses);
        for ((window, (key, cached)), index) in windows.into_iter().zip(planned).zip(0..) {
            let probs = match cached {
                Some(rows) => rows,
                None => {
                    let rows = Arc::new(fresh[index].take().expect("every miss was run")?);
                    reuse::insert(key, Arc::clone(&rows));
                    rows
                }
            };
            merger.add_window(window, &probs);
        }
        let scores = merger.finish()?.iter().map(PieceScore::from_row).collect();
        Ok((offsets, scores))
    }

    /// Runs the windows at `misses` on the worker sessions, each on one session at a time.
    /// Results come back indexed by window, so merge order never depends on scheduling.
    #[allow(clippy::type_complexity)]
    fn run_windows(
        &self,
        windows: &[std::ops::Range<usize>],
        ids: &[u32],
        misses: &[usize],
    ) -> Vec<Option<Result<Vec<[f32; NUM_LABELS]>, SafetyNetError>>> {
        let mut out = (0..windows.len()).map(|_| None).collect::<Vec<_>>();
        let workers = self.sessions.len().min(misses.len());
        if workers <= 1 {
            for &index in misses {
                out[index] = Some(self.run_window(0, &ids[windows[index].clone()]));
            }
            return out;
        }
        // Worker threads have no perf record. The calling thread books the parallel
        // section's wall time as ORT time, with one wait and one ORT invocation per
        // window, so leaf clocks stay within their view's serial parent.
        let started = std::time::Instant::now();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let results = std::thread::scope(|scope| {
            let handles = (0..workers)
                .map(|worker| {
                    let next = &next;
                    scope.spawn(move || {
                        let mut done = Vec::new();
                        loop {
                            let slot = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(&index) = misses.get(slot) else { break };
                            done.push((index, self.run_window(worker, &ids[windows[index].clone()])));
                        }
                        done
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().expect("nym window worker panicked"))
                .collect::<Vec<_>>()
        });
        let wall = started.elapsed().as_nanos().min(u64::MAX as u128);
        gaze_types::perf_add!("nym_mutex_wait_ns", 0, misses.len());
        gaze_types::perf_add!("nym_ort_ns", wall, misses.len());
        gaze_types::perf_count!("nym_windows", misses.len());
        let _ = wall;
        for (index, result) in results {
            out[index] = Some(result);
        }
        out
    }

    fn run_window(
        &self,
        worker: usize,
        ids: &[u32],
    ) -> Result<Vec<[f32; NUM_LABELS]>, SafetyNetError> {
        let runtime = |what: &str, err: &dyn std::fmt::Display| SafetyNetError::Runtime {
            message: format!("nym {what}: {}", sanitize_error(&err.to_string())),
        };
        let input_ids = std::iter::once(self.bos)
            .chain(ids.iter().copied())
            .chain(std::iter::once(self.eos))
            .map(i64::from)
            .collect::<Vec<_>>();
        let seq_len = input_ids.len();
        let shape = [1usize, seq_len];
        let ids_tensor = ort::value::Tensor::from_array((shape, input_ids))
            .map_err(|err| runtime("input_ids tensor failed", &err))?;
        let mask_tensor = ort::value::Tensor::from_array((shape, vec![1i64; seq_len]))
            .map_err(|err| runtime("attention_mask tensor failed", &err))?;

        let wait_perf = gaze_types::perf_span!("nym_mutex_wait_ns");
        let mut session = self.sessions[worker].lock().map_err(|_| SafetyNetError::Runtime {
            message: "nym ort session lock poisoned".to_string(),
        })?;
        drop(wait_perf);
        let ort_perf = gaze_types::perf_span!("nym_ort_ns");
        gaze_types::perf_count!("nym_windows", 1);
        let outputs = session
            .run(ort::inputs![
                "input_ids" => ids_tensor,
                "attention_mask" => mask_tensor,
            ])
            .map_err(|err| runtime("ort inference failed", &err))?;
        drop(ort_perf);
        let (_, logits) = outputs
            .iter()
            .next()
            .ok_or_else(|| SafetyNetError::InvalidOutput {
                message: "nym ort returned no output tensor".to_string(),
            })?;
        let (dims, flat) =
            logits
                .try_extract_tensor::<f32>()
                .map_err(|_| SafetyNetError::InvalidOutput {
                    message: "nym ort returned invalid output tensor".to_string(),
                })?;
        if dims.len() != 3
            || dims[0] != 1
            || dims[1] as usize != seq_len
            || dims[2] as usize != NUM_LABELS
            || flat.len() != seq_len * NUM_LABELS
        {
            return Err(SafetyNetError::InvalidOutput {
                message: "nym ort returned invalid logits shape".to_string(),
            });
        }
        // Drop the <bos>/<eos> rows; row k + 1 belongs to content piece k.
        (1..seq_len - 1)
            .map(|position| softmax_row(&flat[position * NUM_LABELS..(position + 1) * NUM_LABELS]))
            .collect()
    }
}

/// Drops tokens that could echo input (emails, long digit runs) from runtime error text.
fn sanitize_error(message: &str) -> String {
    message
        .split_ascii_whitespace()
        .map(|token| {
            if token.contains('@') || token.bytes().filter(u8::is_ascii_digit).count() >= 7 {
                "<redacted>"
            } else {
                token
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
