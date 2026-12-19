# yap-core

`yap-core` is a standalone Rust library for batch and streaming speech recognition. Applications (such as Yap Desktop or Vector) can embed the same engine directly without running a separate app or pulling in Tauri, microphone, or UI dependencies.

The caller supplies mono PCM and decides where it is processed. The library normalizes audio, selects a recognizer and returns text. With `remote` enabled it also handles OpenAI-compatible HTTP requests. The application owns microphone access, credential storage, cleanup, text insertion and history.

## How Yap Desktop uses the library

1. Desktop [settings](../../app/src-tauri/src/settings.rs) select a model or endpoint. The [dictation pipeline](../../app/src-tauri/src/dictation/mod.rs) captures that configuration and the spoken language when recording begins.
2. The [engine cache](../../app/src-tauri/src/dictation/engines.rs) reuses a local provider for the same configuration and language. It creates remote providers for each job with the desktop's [credential adapter](../../app/src-tauri/src/credential_store.rs).
3. Nemotron can stream previews during capture. If no live session is available, Desktop submits the complete recording for batch recognition. A local job stays local in both paths.
4. Desktop applies any enabled cleanup and replacements, then [checks the destination](../../app/src-tauri/src/dictation/insert.rs) before handing the text to the operating system or its own window.

## Public API

Core types re-exported from the crate root:

- `Recording` — mono PCM normalization to 16 kHz (`Recording::normalized_16k`)
- `SpeechConfig` & `LocalEngine` — local, cloud, or OpenAI-compatible configuration
- `SpeechProvider` & `LiveSession` — reusable blocking recognition and optional live streaming
- `Transcript` — recognized text and model ID
- `SpeechError` & `Result<T>` — typed errors (`Cancelled`, `ModelNotFound`, `ModelUnavailable`, `InvalidAudio`, `InvalidConfig`, `InvalidCredentials`, `Network`, `Inference`, `Io`)
- `load_local` — load an on-device provider
- `load_provider`, `check_connection`, `CredentialKey`, `CredentialLookup` *(with `remote` feature)* — load or verify remote/cloud providers using caller-owned credentials
- `models` — catalog, runtime availability and installed paths in every build
- `download` and `models::download` *(with `downloads` feature)* — fetch, verify and unpack model artifacts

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

Use a dedicated worker thread for loading and inference. Providers are blocking and `Send`. Pass `None` for automatic language detection where supported. Batch cancellation is cooperative and returns `Err(SpeechError::Cancelled)`. A blocking HTTP request can continue until it finishes or reaches the 90-second request timeout.

- **Batch input:** pass mono 16 kHz `f32` samples in `[-1.0, 1.0]`. Use `Recording::normalized_16k` for other sample rates. Validate sample rate and duration limits before allocating buffers from external input.
- **Streaming:** call `engine.start_live()`. If it returns `Some(session)`, feed consecutive mono chunks with `session.feed(rate_hz, samples)`. Each return value replaces the preceding preview. Call `session.finish()` once for final text. If `start_live()` returns `None`, buffer audio for `transcribe()`.
- **Remote / cloud credentials:** implement `CredentialLookup` in your application, mapping `CredentialKey::CloudProvider`, `CredentialKey::CustomCloud`, or `CredentialKey::RemoteEndpoint` into your own application-scoped secret store (OS keychain, credential manager, etc.). `yap-core` never prescribes application-specific credential prefixes.

## Remote credentials and migration

Enable `remote` and pass the same lookup policy to `load_provider` and `check_connection`. The connection check uploads one second of silence. A provider reads credentials when it is created, so recreate it after a key or endpoint change.

| Configuration | Lookup key | When no credential is available |
| --- | --- | --- |
| Hosted cloud | `CloudProvider` with provider ID | Returns `InvalidCredentials` |
| Custom cloud | `CustomCloud` with normalized base URL | Can send an unauthenticated request |
| Self-hosted | `RemoteEndpoint` with normalized transcription URL | Can send an unauthenticated request |

If you used the `api_key_env` field of `SpeechConfig::OpenAiCompatible`, remove that field. Resolve any environment variable in your application's `CredentialLookup` and return the token only for the authorized endpoint. Use `credentials::remote_key` or `credentials::cloud_key` when saving credentials so lookup and storage use the same URL normalization. Return an error if the secret store fails or a required token is missing.

Yap Desktop still reads the legacy environment setting for the original server when no token is saved. Changing the server URL clears the setting, and saving an older copy of the settings cannot re-enable it.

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
```

## Tests

From `crates/yap-core`, run the portable tests first, then enable the features you want to check.

```sh
cargo fmt --check
cargo test --locked
cargo test --locked --features remote,downloads
cargo test --locked --features remote,downloads,local-whisper,local-sherpa
```

The [core workflow](../../.github/workflows/core.yml) runs the first three checks and type-checks the default library for ARM64 Android and iOS. The fourth command also builds the native engines. Two inference tests stay ignored until you supply external fixtures.

| Environment variable | Required fixture |
| --- | --- |
| `YAP_TEST_PCM` | Raw little-endian mono `f32` audio at 16 kHz containing the spoken words “player health” |
| `YAP_TEST_MODEL` | Path to a Whisper model file |
| `YAP_TEST_MODEL_DIR` | Parent directory containing `parakeet-tdt-0.6b-v3`, `moonshine-tiny-en` and `nemotron-streaming-en-0.6b` |

With those variables set and the native libraries available, run both fixture tests with `cargo test --locked --lib --features local-whisper,local-sherpa -- --ignored`.
