# yap-core

`yap-core` is a standalone Rust library for batch and streaming speech recognition. Applications (such as Yap Desktop or Vector) can embed the same engine directly without running a separate app or pulling in Tauri, microphone, or UI dependencies.

The caller supplies mono PCM and decides where it is processed. Microphone access, UI, transport, credential storage and key naming, text cleanup, and text insertion belong to the consuming application.

## Public API

Core types re-exported from the crate root:

- `Recording` — mono PCM normalization to 16 kHz (`Recording::normalized_16k`)
- `SpeechConfig` & `LocalEngine` — local, cloud, or OpenAI-compatible configuration
- `SpeechProvider` & `LiveSession` — reusable blocking recognition and optional live streaming
- `Transcript` — recognized text and model ID
- `SpeechError` & `Result<T>` — typed errors (`Cancelled`, `ModelNotFound`, `ModelUnavailable`, `InvalidAudio`, `InvalidConfig`, `InvalidCredentials`, `Network`, `Inference`, `Io`)
- `load_local` — load an on-device provider
- `load_provider`, `check_connection`, `CredentialKey`, `CredentialLookup` *(with `remote` feature)* — load or verify remote/cloud providers using caller-owned credentials
- `models` & `download` *(with `downloads` feature)* — model catalog, availability, verification, and downloads

Engine implementations (`whisper`, `sherpa`, `openai_compatible`) are internal to the crate.

## Embed a local engine

For a sibling checkout, add `yap-core` under `[workspace.dependencies]` in the consuming workspace's root `Cargo.toml`, and add `yap-core.workspace = true` to the member crate that runs inference:

```toml
yap-core = { path = "../yap/crates/yap-core", features = ["local-whisper"] }
```

To pin a published Git revision, replace `path` with `git` and `rev`:

```toml
yap-core = { git = "https://github.com/codyrowland/yap.git", rev = "<commit>", features = ["local-whisper"] }
```

```rust
use std::sync::atomic::AtomicBool;
use yap_core::{Recording, SpeechError, load_local};

fn transcribe(recordings: Vec<Recording>) -> Result<Vec<String>, SpeechError> {
    let mut engine = load_local("models/ggml-base.bin", Some("en"))?;
    let cancelled = AtomicBool::new(false);
    let mut drafts = Vec::new();
    for recording in recordings {
        let samples = recording.normalized_16k();
        drafts.push(engine.transcribe(&samples, &cancelled)?.text);
    }
    Ok(drafts)
}
```

Use a dedicated worker thread for loading and inference. Providers are blocking and `Send`, and should be reused across utterances. Pass `None` for automatic language detection where supported. Cancellation is cooperative and returns `Err(SpeechError::Cancelled)`.

- **Batch input:** pass mono 16 kHz `f32` samples in `[-1.0, 1.0]`. Use `Recording::normalized_16k` for other sample rates. Validate sample rate and duration limits before allocating buffers from external input.
- **Streaming:** call `engine.start_live()`. If it returns `Some(session)`, feed consecutive mono chunks with `session.feed(rate_hz, samples)`. Each return value replaces the preceding preview. Call `session.finish()` once for final text. If `start_live()` returns `None`, buffer audio for `transcribe()`.
- **Remote / cloud credentials:** implement `CredentialLookup` in your application, mapping `CredentialKey::CloudProvider`, `CredentialKey::CustomCloud`, or `CredentialKey::RemoteEndpoint` into your own application-scoped secret store (OS keychain, credential manager, etc.). `yap-core` never prescribes application-specific credential prefixes.

## Features

The default build includes audio normalization, the model catalog, typed errors, and provider traits with no native inference backend, networking, Tauri, or audio device dependencies.

| Cargo feature | Capability |
| --- | --- |
| `local-whisper` | `whisper.cpp` using a local model file. Requires a C++ toolchain, CMake, and libclang. |
| `whisper-cuda` | Whisper with CUDA support. Requires the CUDA toolchain. |
| `local-sherpa` | Parakeet, Moonshine, and streaming Nemotron via `sherpa-onnx`. Uses prebuilt shared libraries that must be bundled alongside the executable. |
| `downloads` | Download, SHA-256 verify, and unpack catalog models into a caller-selected directory. |
| `remote` | OpenAI-compatible HTTP transcription through `load_provider` and `check_connection` with a caller-supplied `CredentialLookup`. |

Use `models::model(id)` and `model.family.available()` to check runtime support, then `models::installed` and `models::path` to locate artifacts. With `downloads` enabled, `models::download` returns the verified artifact path. Keep Sherpa directories named after their catalog IDs. Unknown files are treated as custom Whisper models. A missing local model never falls back to remote transcription.

## Run without a microphone

From `crates/yap-core`, supply an installed model and a raw little-endian mono `f32` file without a WAV header. The final argument is the sample rate in Hz:

```sh
cargo run --locked --example transcribe --features local-whisper -- models/ggml-base.bin speech.f32 16000
cargo test --locked
cargo test --locked --features remote,downloads,local-whisper,local-sherpa
```

The two ignored native inference tests use external fixtures (see `src/speech/whisper.rs` and `src/speech/sherpa.rs` for environment variables).
