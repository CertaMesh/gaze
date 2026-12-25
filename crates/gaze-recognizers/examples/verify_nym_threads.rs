//! Proves Nym piece scores are bit-identical across ONNX Runtime intra-op thread counts
//! and window-worker counts.
//!
//! Reads `{"text": ...}` JSON lines on stdin and scores each text with one intra-op thread
//! and one window worker. It compares that against every intra-op count in
//! `GAZE_NYM_VERIFY_THREADS` (default "2,4,8", one window worker) and every window-worker
//! count in `GAZE_NYM_VERIFY_WINDOW_WORKERS` (default "2,4", default intra-op threads),
//! comparing tokenizer offsets, labels, begin flags and every score bit. Exits non-zero
//! on the first difference.

use std::io::{self, BufRead};
use std::num::NonZeroUsize;

use gaze_recognizers::safety_net::nym::{test_support, NymConfig, NymSafetyNet};
use serde::Deserialize;

#[derive(Deserialize)]
struct Input {
    text: String,
}

fn counts(var: &str, default: &str) -> Result<Vec<NonZeroUsize>, Box<dyn std::error::Error>> {
    let raw = std::env::var(var).unwrap_or_else(|_| default.into());
    // An empty list skips that comparison.
    Ok(raw
        .split(',')
        .filter(|n| !n.trim().is_empty())
        .map(|n| n.trim().parse::<NonZeroUsize>())
        .collect::<Result<Vec<_>, _>>()?)
}

fn net(config: NymConfig) -> Result<NymSafetyNet, Box<dyn std::error::Error>> {
    let net = NymSafetyNet::new(config);
    net.preload()?;
    Ok(net)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let threads = counts("GAZE_NYM_VERIFY_THREADS", "2,4,8")?;
    let workers = counts("GAZE_NYM_VERIFY_WINDOW_WORKERS", "2,4")?;
    let one_worker = || -> Result<NymConfig, Box<dyn std::error::Error>> {
        Ok(NymConfig::from_env()?.with_window_workers(NonZeroUsize::MIN))
    };
    let base = net(one_worker()?.with_intra_threads(NonZeroUsize::MIN))?;
    let mut others = Vec::new();
    for &n in &threads {
        others.push((
            format!("{n} intra-op threads"),
            net(one_worker()?.with_intra_threads(n))?,
        ));
    }
    for &n in &workers {
        others.push((
            format!("{n} window workers"),
            net(NymConfig::from_env()?.with_window_workers(n))?,
        ));
    }
    let (mut documents, mut pieces, mut multi_window) = (0usize, 0usize, 0usize);
    for line in io::stdin().lock().lines() {
        let input: Input = serde_json::from_str(&line?)?;
        let (offsets, scores) = test_support::capture(&base, &input.text)?;
        let bits = |s: &[test_support::PieceScore]| {
            s.iter()
                .map(|p| (p.label, p.mass.to_bits(), p.is_begin))
                .collect::<Vec<_>>()
        };
        let expected = bits(&scores);
        for (name, other) in &others {
            let (other_offsets, other_scores) = test_support::capture(other, &input.text)?;
            if other_offsets != offsets || bits(&other_scores) != expected {
                return Err(format!(
                    "document {}: {name} changed Nym piece scores",
                    documents + 1
                )
                .into());
            }
        }
        documents += 1;
        pieces += scores.len();
        if test_support::window_count(scores.len()) > 1 {
            multi_window += 1;
        }
    }
    if documents == 0 || pieces == 0 {
        return Err("equivalence proof scored no pieces".into());
    }
    if !workers.is_empty() && multi_window == 0 {
        return Err("window-worker proof needs at least one multi-window document".into());
    }
    println!(
        "{}",
        serde_json::json!({
            "documents": documents,
            "pieces": pieces,
            "multi_window_documents": multi_window,
            "threads": threads.iter().map(|n| n.get()).collect::<Vec<_>>(),
            "window_workers": workers.iter().map(|n| n.get()).collect::<Vec<_>>(),
        })
    );
    Ok(())
}
