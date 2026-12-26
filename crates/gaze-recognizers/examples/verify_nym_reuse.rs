use std::io::{self, BufRead};

use gaze_recognizers::safety_net::nym::{test_support, NymSafetyNet};
use serde::Deserialize;

#[derive(Deserialize)]
struct Input {
    text: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let net = NymSafetyNet::from_env()?;
    let mut documents = 0;
    let mut windows = 0;
    let mut twins = 0;
    // `--require-twins` fails the run unless some input repeats a window within one text.
    let require_twins = std::env::args().any(|arg| arg == "--require-twins");
    for line in io::stdin().lock().lines() {
        let input: Input = serde_json::from_str(&line?)?;
        let (verified, verified_twins) = test_support::verify_window_reuse(&net, &input.text)?;
        windows += verified;
        twins += verified_twins;
        documents += 1;
        println!(
            "{}",
            serde_json::json!({
                "documents": documents,
                "verified_windows": windows,
                "verified_twins": twins,
            })
        );
    }
    if documents == 0 || windows == 0 {
        return Err("window equivalence proof executed no model windows".into());
    }
    if require_twins && twins == 0 {
        return Err("twin reuse check found no repeated window".into());
    }
    Ok(())
}
