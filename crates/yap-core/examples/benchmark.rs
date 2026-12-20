//! Repeatable local speech benchmark separating model load, first decode,
//! warm median, warm p95, and optional word error rate.
//!
//! Example:
//!   cargo run --release --features local-whisper --example benchmark -- \
//!     --model path/to/ggml-base.bin --pcm path/to/clip.pcm --language en --runs 20

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use yap_core::{Acceleration, Recording, SpeechConfig, load_local_config};

struct Args {
    model: PathBuf,
    pcm: Option<PathBuf>,
    sample_rate: u32,
    silence_seconds: Option<f32>,
    target_seconds: Option<f32>,
    language: Option<String>,
    runs: usize,
    acceleration: Acceleration,
    gpu_device: Option<u32>,
    reference: Option<String>,
    show_text: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut iter = std::env::args().skip(1);
    let mut model = None;
    let mut pcm = None;
    let mut sample_rate = 16_000_u32;
    let mut silence_seconds = None;
    let mut target_seconds = None;
    let mut language = None;
    let mut runs = 20_usize;
    let mut acceleration = Acceleration::Cpu;
    let mut gpu_device = None;
    let mut reference = None;
    let mut show_text = false;

    while let Some(flag) = iter.next() {
        let next = |iter: &mut std::iter::Skip<std::env::Args>, name: &str| {
            iter.next()
                .ok_or_else(|| format!("Missing value for {name}"))
        };
        match flag.as_str() {
            "--model" => model = Some(PathBuf::from(next(&mut iter, "--model")?)),
            "--pcm" => pcm = Some(PathBuf::from(next(&mut iter, "--pcm")?)),
            "--rate" => {
                sample_rate = next(&mut iter, "--rate")?
                    .parse()
                    .map_err(|_| "Invalid --rate")?;
            }
            "--silence-seconds" => {
                silence_seconds = Some(
                    next(&mut iter, "--silence-seconds")?
                        .parse()
                        .map_err(|_| "Invalid --silence-seconds")?,
                );
            }
            "--target-seconds" => {
                target_seconds = Some(
                    next(&mut iter, "--target-seconds")?
                        .parse()
                        .map_err(|_| "Invalid --target-seconds")?,
                );
            }
            "--language" => language = Some(next(&mut iter, "--language")?),
            "--runs" => {
                runs = next(&mut iter, "--runs")?
                    .parse::<usize>()
                    .map_err(|_| "Invalid --runs")?
                    .max(1);
            }
            "--acceleration" => {
                acceleration = match next(&mut iter, "--acceleration")?.as_str() {
                    "cpu" => Acceleration::Cpu,
                    "auto" => Acceleration::Auto,
                    "gpu" => Acceleration::Gpu,
                    other => return Err(format!("Unknown acceleration: {other}")),
                };
            }
            "--gpu-device" => {
                gpu_device = Some(
                    next(&mut iter, "--gpu-device")?
                        .parse()
                        .map_err(|_| "Invalid --gpu-device")?,
                );
            }
            "--reference" => reference = Some(next(&mut iter, "--reference")?),
            "--show-text" => show_text = true,
            other => {
                return Err(format!(
                    "Unknown argument: {other}\nUsage: benchmark --model PATH [--pcm PATH | --silence-seconds N] [--rate HZ] [--target-seconds N] [--language CODE] [--runs N] [--acceleration cpu|auto|gpu] [--gpu-device N] [--reference TEXT] [--show-text]"
                ));
            }
        }
    }

    let model = model.ok_or("Missing required --model PATH")?;
    if pcm.is_none() && silence_seconds.is_none() {
        return Err("Provide either --pcm PATH or --silence-seconds N".to_owned());
    }
    Ok(Args {
        model,
        pcm,
        sample_rate,
        silence_seconds,
        target_seconds,
        language,
        runs,
        acceleration,
        gpu_device,
        reference,
        show_text,
    })
}

fn load_audio(args: &Args) -> Result<Vec<f32>, String> {
    let mut samples = if let Some(pcm) = &args.pcm {
        let bytes = std::fs::read(pcm).map_err(|error| error.to_string())?;
        let (frames, remainder) = bytes.as_chunks::<4>();
        if !remainder.is_empty() || frames.is_empty() {
            return Err("Expected complete mono f32 PCM samples".to_owned());
        }
        let recording = Recording {
            samples: frames.iter().copied().map(f32::from_le_bytes).collect(),
            sample_rate: args.sample_rate,
        };
        recording.normalized_16k()
    } else {
        let secs = args.silence_seconds.unwrap_or(1.0).max(0.2);
        vec![0.0_f32; (secs * 16_000.0) as usize]
    };

    if let Some(target) = args.target_seconds {
        let wanted = (target.max(0.2) * 16_000.0) as usize;
        if samples.len() >= wanted {
            samples.truncate(wanted);
        } else if !samples.is_empty() {
            let base = samples.clone();
            while samples.len() < wanted {
                let remaining = wanted - samples.len();
                samples.extend_from_slice(&base[..remaining.min(base.len())]);
            }
        }
    }
    Ok(samples)
}

fn normalize_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

fn word_error_rate(reference: &str, hypothesis: &str) -> f64 {
    let r = normalize_words(reference);
    let h = normalize_words(hypothesis);
    if r.is_empty() {
        return if h.is_empty() { 0.0 } else { 1.0 };
    }
    let mut dp = vec![vec![0_usize; h.len() + 1]; r.len() + 1];
    for (i, row) in dp.iter_mut().enumerate() {
        row[0] = i;
    }
    for j in 0..=h.len() {
        dp[0][j] = j;
    }
    for i in 1..=r.len() {
        for j in 1..=h.len() {
            let cost = usize::from(r[i - 1] != h[j - 1]);
            dp[i][j] = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
        }
    }
    dp[r.len()][h.len()] as f64 / r.len() as f64
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn main() -> Result<(), String> {
    let args = parse_args()?;
    let samples = load_audio(&args)?;
    let clip_seconds = samples.len() as f64 / 16_000.0;
    let config = SpeechConfig::local_with_acceleration(
        args.model.clone(),
        args.acceleration,
        args.gpu_device,
    );

    let load_started = Instant::now();
    let mut provider =
        load_local_config(&config, args.language.as_deref()).map_err(|error| error.to_string())?;
    let load_ms = load_started.elapsed().as_secs_f64() * 1000.0;
    let info = provider.execution_info();

    let cancelled = AtomicBool::new(false);
    let first_started = Instant::now();
    let first = provider
        .transcribe(&samples, &cancelled)
        .map_err(|error| error.to_string())?;
    let first_ms = first_started.elapsed().as_secs_f64() * 1000.0;

    let mut warm_ms = Vec::with_capacity(args.runs);
    let mut last_text = first.text.clone();
    for _ in 0..args.runs {
        let started = Instant::now();
        let result = provider
            .transcribe(&samples, &cancelled)
            .map_err(|error| error.to_string())?;
        warm_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        last_text = result.text;
    }
    warm_ms.sort_by(f64::total_cmp);
    let median_ms = if warm_ms.len() % 2 == 0 {
        let mid = warm_ms.len() / 2;
        (warm_ms[mid - 1] + warm_ms[mid]) / 2.0
    } else {
        warm_ms[warm_ms.len() / 2]
    };
    let p95_ms = percentile(&warm_ms, 0.95);

    println!(
        "model={} requested={:?} backend={} device=\"{}\" verified={} clip_s={:.3} load_ms={:.1} first_decode_ms={:.1} warm_median_ms={:.1} warm_p95_ms={:.1} runs={}",
        first.model_id,
        args.acceleration,
        info.backend,
        info.device,
        info.verified,
        clip_seconds,
        load_ms,
        first_ms,
        median_ms,
        p95_ms,
        args.runs,
    );
    if let Some(note) = &info.note {
        println!("note={note}");
    }
    if let Some(reference) = &args.reference {
        let wer = word_error_rate(reference, &last_text);
        println!("wer={:.4}", wer);
    }
    if args.show_text {
        println!("text={last_text}");
    }
    Ok(())
}
