//! Transcribe a raw little-endian mono f32 recording without an app runtime.
use std::sync::atomic::AtomicBool;

use yap_core::{Recording, load_local};

fn main() -> Result<(), String> {
    let mut args = std::env::args_os().skip(1);
    let (Some(model), Some(pcm), Some(rate), None) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return Err("Usage: transcribe MODEL_PATH AUDIO.f32 SAMPLE_RATE_HZ".into());
    };
    let sample_rate = rate
        .to_str()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|rate| (8_000..=192_000).contains(rate))
        .ok_or("Expected a sample rate between 8000 and 192000 Hz")?;
    let bytes = std::fs::read(pcm).map_err(|e| e.to_string())?;
    let (frames, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() || frames.is_empty() {
        return Err("Expected complete mono f32 samples".into());
    }
    let recording = Recording {
        samples: frames.iter().copied().map(f32::from_le_bytes).collect(),
        sample_rate,
    };
    let mut engine = load_local(model, None).map_err(|e| e.to_string())?;
    let result = engine
        .transcribe(&recording.normalized_16k(), &AtomicBool::new(false))
        .map_err(|e| e.to_string())?;
    println!("{}", result.text);
    Ok(())
}
