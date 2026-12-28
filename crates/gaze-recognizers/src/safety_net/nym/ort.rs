//! In-process ONNX Runtime backend for the pinned Nym-small int8 model.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ort::AsPointer;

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
/// Window workers: threads that score a request's uncached windows in parallel on
/// the one shared ORT session. Each window's scores do not depend on which thread
/// ran it, and windows merge in plan order, so output does not depend on the count;
/// `docs/reference/benchmarks/gates/nym-window-workers/` proves it for 2 and 4
/// workers. On the F8 laptop envelope two workers cut turn p50 by about 60 ms and
/// p99 by about 200 ms for about 130 MB more resident memory. Lower it with
/// [`NymConfig::with_window_workers`] to trade that latency back for memory.
pub const DEFAULT_NYM_WINDOW_WORKERS: NonZeroUsize = NonZeroUsize::new(2).unwrap();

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

    /// Reads `GAZE_NYM_MODEL_DIR` (required), `GAZE_NYM_INTRA_THREADS` and
    /// `GAZE_NYM_WINDOW_WORKERS` (both optional).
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
    session: ort::session::Session,
    auto_device_lock: std::sync::Mutex<()>,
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
        let session = ort::session::Session::builder()
            .map_err(|err| unavailable("ort session failed to initialize", &err))?
            // An embedding application's global providers may forbid concurrent Run calls.
            .with_no_environment_execution_providers()
            .map_err(|err| unavailable("ort provider isolation failed", &err))?
            .with_intra_threads(config.intra_threads.get())
            .map_err(|err| unavailable("ort intra-op threads failed", &err))?
            .with_inter_threads(1)
            .map_err(|err| unavailable("ort inter-op threads failed", &err))?
            .with_parallel_execution(false)
            .map_err(|err| unavailable("ort sequential execution failed", &err))?
            .with_deterministic_compute(true)
            .map_err(|err| unavailable("ort deterministic compute failed", &err))?
            .commit_from_file(config.model_dir.join(NYM_SMALL_MODEL_FILE))
            .map_err(|err| unavailable("ort model failed to load", &err))?;
        drop(model_load);
        Ok(Self {
            config,
            generation: reuse::model_generation(),
            tokenizer,
            session,
            auto_device_lock: std::sync::Mutex::new(()),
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
        let windows = plan_windows(ids.len());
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
                    let fresh = self.run_window(window_ids)?;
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
                    let rows = fresh[index].take().expect("every miss was run")?;
                    // A window repeated within one text was looked up before its twin's
                    // insert. Reuse the twin's rows, as the serial lookup did, so the cache
                    // counts the window once.
                    match reuse::get(&key) {
                        Some(twin) => {
                            #[cfg(feature = "test-support")]
                            if reuse::verification_enabled() {
                                if !twin
                                    .iter()
                                    .flatten()
                                    .map(|p| p.to_bits())
                                    .eq(rows.iter().flatten().map(|p| p.to_bits()))
                                {
                                    return Err(SafetyNetError::InvalidOutput {
                                        message: "Nym repeated window differs from its twin".into(),
                                    });
                                }
                                reuse::verified_twin();
                            }
                            twin
                        }
                        None => {
                            let rows = Arc::new(rows);
                            reuse::insert(key, Arc::clone(&rows));
                            rows
                        }
                    }
                }
            };
            merger.add_window(window, &probs);
        }
        let scores = merger.finish()?.iter().map(PieceScore::from_row).collect();
        Ok((offsets, scores))
    }

    /// Runs the windows at `misses` on up to `window_workers` threads sharing the session.
    /// Results come back indexed by window, so merge order never depends on scheduling.
    #[allow(clippy::type_complexity)]
    fn run_windows(
        &self,
        windows: &[std::ops::Range<usize>],
        ids: &[u32],
        misses: &[usize],
    ) -> Vec<Option<Result<Vec<[f32; NUM_LABELS]>, SafetyNetError>>> {
        let mut out = (0..windows.len()).map(|_| None).collect::<Vec<_>>();
        let workers = self.config.window_workers.get().min(misses.len());
        if workers <= 1 {
            for &index in misses {
                out[index] = Some(self.run_window(&ids[windows[index].clone()]));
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
                .map(|_| {
                    let next = &next;
                    scope.spawn(move || {
                        let mut done = Vec::new();
                        loop {
                            let slot = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(&index) = misses.get(slot) else {
                                break;
                            };
                            done.push((index, self.run_window(&ids[windows[index].clone()])));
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
        for (index, result) in results {
            out[index] = Some(result);
        }
        out
    }

    fn run_window(&self, ids: &[u32]) -> Result<Vec<[f32; NUM_LABELS]>, SafetyNetError> {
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

        // Cargo feature unification can enable ort's automatic device selection from
        // API 22 onward. Serialize across requests too when CPU-only isn't guaranteed.
        let wait_perf = gaze_types::perf_span!("nym_mutex_wait_ns");
        let guard = if ort::MINOR_VERSION >= 22 {
            Some(
                self.auto_device_lock
                    .lock()
                    .map_err(|err| runtime("session lock failed", &err))?,
            )
        } else {
            None
        };
        drop(wait_perf);
        let ort_perf = gaze_types::perf_span!("nym_ort_ns");
        gaze_types::perf_count!("nym_windows", 1);
        let logits = run_shared(&self.session, &ids_tensor, &mask_tensor)
            .map_err(|err| runtime("ort inference failed", &err))?;
        drop(guard);
        drop(ort_perf);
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

/// One inference on a session that other threads may be running at the same time.
///
/// ONNX Runtime documents `OrtApi::Run` as safe to call concurrently on one session
/// with the CPU execution provider. The caller serializes auto-selected devices.
/// `ort` exposes it only through `&mut Session`, so this calls it through `&Session`.
/// The tensors are borrowed for the whole call, so the pointers taken from them stay valid.
fn run_shared(
    session: &ort::session::Session,
    input_ids: &ort::value::Tensor<i64>,
    attention_mask: &ort::value::Tensor<i64>,
) -> Result<ort::value::DynValue, String> {
    let inputs = [input_ids.ptr(), attention_mask.ptr()];
    let output = session.outputs().first().ok_or("model has no output")?;
    let output_name =
        std::ffi::CString::new(output.name()).map_err(|_| "output name has a NUL byte")?;
    let input_names = [c"input_ids".as_ptr(), c"attention_mask".as_ptr()];
    let output_names = [output_name.as_ptr()];
    let mut out: *mut ort::sys::OrtValue = std::ptr::null_mut();
    let api = ort::api();
    // SAFETY: `session`, both borrowed tensors, `output_name` and the static input names
    // live for the whole call; each name array matches its value array's length; `out`
    // receives exactly one value, which this function then owns.
    let status = unsafe {
        (api.Run)(
            session.ptr().cast_mut(),
            std::ptr::null(),
            input_names.as_ptr(),
            inputs.as_ptr(),
            inputs.len(),
            output_names.as_ptr(),
            output_names.len(),
            &mut out,
        )
    };
    if !status.0.is_null() {
        // SAFETY: a non-null status is owned by the caller. Its NUL-terminated message is
        // copied before the status is released, and it is released exactly once.
        let message = unsafe { std::ffi::CStr::from_ptr((api.GetErrorMessage)(status.0)) }
            .to_string_lossy()
            .into_owned();
        unsafe { (api.ReleaseStatus)(status.0) };
        return Err(message);
    }
    let out = std::ptr::NonNull::new(out).ok_or("ort returned no output value")?;
    // SAFETY: `out` is the value Run just created and the caller now owns; `from_ptr`
    // takes that ownership and releases it on drop, and the session handle it holds
    // keeps the session alive as long as the value.
    Ok(unsafe { ort::value::DynValue::from_ptr(out, Some(session.inner())) })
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
