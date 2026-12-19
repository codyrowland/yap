# yap-core

Yap Desktop uses this Rust library for batch and streaming speech recognition. A client or a host process can load exactly the same engine. The caller supplies mono PCM and decides where it is processed. Microphone access, UI, transport, credential storage, text cleanup and insertion belong to the application.

## Embed a local engine

For a sibling checkout, add this dependency to the consuming workspace's root Cargo.toml under `[workspace.dependencies]`. In the member that runs inference, add `yap-core.workspace = true` under `[dependencies]`.

```toml
yap-core = { path = "../yap/crates/yap-core", features = ["local-whisper"] }
```

For a standalone crate, put the dependency under `[dependencies]` and adjust the path relative to that manifest. To consume a published Git revision, replace the path with `git` and `rev` pointing at a commit containing this crate.

```rust
use std::sync::atomic::AtomicBool;
use yap_core::{Recording, load_local};

fn transcribe(recordings: Vec<Recording>) -> Result<Vec<String>, String> {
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

Use a worker thread for loading and inference. Providers are blocking and can be moved between threads. Keep a provider loaded across utterances. Pass `None` for automatic language detection where supported. Cancellation is cooperative and may take until a native call or HTTP request returns.

- For batch input, pass mono 16 kHz `f32` samples in the range ?1 to 1. Use `Recording::normalized_16k` for other rates. Validate input rate and limit recording length before allocating buffers from external input.
- For streaming, call `engine.start_live()`. If it returns a session, feed consecutive mono chunks with `session.feed(rate_hz, samples)`. Each result replaces the previous partial text. Call `session.finish()` once for final text. If no session is available, buffer audio for batch transcription.
- For a paired client and host, keep the recording on the client until the application explicitly selects a destination. The crate implements no pairing or client-to-host protocol.

## Features

The default build includes audio normalization, the model catalog and provider interfaces. It has no inference backend, networking, Tauri or device dependencies.

| Cargo feature | Capability |
| --- | --- |
| `local-whisper` | whisper.cpp using a local model file. Requires a C++ toolchain, CMake and libclang. |
| `whisper-cuda` | Whisper with CUDA support. Requires the CUDA toolchain. |
| `local-sherpa` | Parakeet, Moonshine and streaming Nemotron. The native build uses prebuilt shared libraries. Bundle them with the executable. |
| `downloads` | Download, verify and unpack catalog models into a caller-selected directory. |
| `remote` | OpenAI-compatible HTTP transcription through `speech::load_provider` with a caller-supplied `credential_store::CredentialStore`. |

Use `models::model(id)` and `model.family.available()` to check runtime support, then `models::installed` and `models::path` to locate the artifact. With `downloads` enabled, `models::download` returns the verified artifact path. Keep Sherpa directories named after their catalog IDs. Unknown files are treated as custom Whisper models. A missing local model never triggers remote transcription.

## Run without a microphone

From this directory, supply an installed model and a raw little-endian mono f32 file without a WAV header. The final argument is the sample rate in Hz.

```sh
cargo run --locked --example transcribe --features local-whisper -- models/ggml-base.bin speech.f32 16000
cargo test --locked
cargo test --locked --features remote,downloads,local-whisper,local-sherpa
```

The two ignored native inference tests use external fixtures. See the tests in `src/speech/whisper.rs` and `src/speech/sherpa.rs` for environment variables. The portable build can be checked for mobile targets independently of native engine packaging and device testing.
