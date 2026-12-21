# Yap

Hold a key, talk, let go. Yap puts your words in the text field you're using, whether you're writing an email, replying in Slack or working in your code editor.

Out of the many tools that are made for productivity, voice typing has been one that has stuck with me in my workflow. However, most options want an account, a subscription and your audio on their servers.

![Yap app](assets/screenshots/02-settings-talk-keys-dark.png)

## Your voice is yours

What you say can be private: messages, notes, work you can't share. So Yap leaves the choice of where your audio goes to you, and the default is that it goes nowhere.

- **On your computer.** Download a speech model once and everything happens on your PC. No account, no internet needed, nothing uploaded.
- **Your own server.** Running Whisper on a box at home? Your audio stays on your network.
- **A cloud provider, if you want one.** Use your own API key with a service you already trust. Yap only sends audio there when you've picked it.

Yap doesn't keep recordings. Today's dictation history stays on your computer. Yap stores saved API keys in Windows Credential Manager, the macOS Keychain or a Linux Secret Service keyring.

There's no analytics, no telemetry and no account. Once you've downloaded a local model, you can dictate offline. If the model fails, Yap won't send your audio to a server as a fallback.

**Automatic updates** are on by default. Yap checks GitHub shortly after startup and once a day while running. It downloads available updates in the background and installs them when you quit. To stop these checks, turn off **Install updates automatically** in Settings.

## What's good about it

- **Dictate into other apps.** Keep the same text field focused until your words appear. [Wayland](#linux) has additional requirements.
- **Lots of models to choose from.** Cohere Transcribe, Fluid Speech, Qwen3-ASR, Parakeet, Whisper, Moonshine and Nemotron, from tiny and fast to big and accurate.
- **Live text.** With a streaming model, your words show up while you're still talking.
- **Optional clean-up on Windows.** A small model on your computer can strip out the "um"s and false starts, fix punctuation and turn spoken lists into bullet points.

## How to use it

1. Hold **Ctrl + Space** and talk.
2. Let go and keep the field focused while Yap inserts your words.
3. To discard audio while recording, press **Esc** (outside Wayland) or choose **Cancel recording** in the tray menu. In toggle mode, **Stop** ends recording and sends the audio to your selected engine for transcription.

After insertion, **Undo** is briefly available on the full overlay. Undo cannot recall audio already sent to a remote provider.

For longer stuff, tap **Ctrl + Shift + Space** to start and tap it again when you're done (up to 5 minutes). Don't like those keys? Change them in Settings.

While you're talking, a small bar at the bottom of the screen lets you know Yap is listening. The tray icon lets you switch engines or look back at what you dictated today.

## Pick where the speech-to-text happens

### On your computer

Grab a model in Settings and Yap runs it locally. No internet needed after the download, and every download is checked against a pinned checksum.

| Model | Download | Good for |
| --- | --- | --- |
| Cohere Transcribe 2.0 Nano | 516 MB | The recommended default. Fast and accurate on CPU, 14 languages, detects language automatically. (643 MB full-precision GPU variant also available.) |
| Cohere Transcribe 2.0 (2B) | 2.3 GB | Highest accuracy across 14 languages with auto language detection; runs on CPU or GPU (Vulkan/Metal) via a lightweight `llama-server` runtime. |
| Cohere Transcribe 14-lang (2B) | 1.7 GB | Previous-generation 2B model across 14 languages. |
| Fluid Speech Pro / Pro (Clean) | 801 MB | Dictation-tuned across 25 European languages; Clean mode removes filler words and repeats. Very fast with NVIDIA GPU acceleration. |
| Qwen3-ASR 1.7B (Q8) | 2.3 GB | 30 languages and 22 Chinese dialects, auto-detects language, high accuracy (CPU or NVIDIA GPU). |
| Parakeet TDT 0.6B v3 | 488 MB | Fast on CPU, 25 European languages, figures out the language on its own. |
| Parakeet TDT 0.6B v2 | 482 MB | English only, really quick. |
| Whisper tiny / base / small | 78 MB to 488 MB | 99 languages. Smaller is faster, bigger is more accurate. |
| Whisper medium / large-v3 / large-v3-turbo | 1.5 GB to 3.1 GB | 99 languages, best accuracy. large-v3-turbo is nearly as good as large-v3 and a lot faster (especially on GPU). |
| Moonshine tiny / base | 30 MB / 111 MB | English. Light enough for older or low-power laptops. |
| Nemotron Streaming (EN, or 3.5 multilingual) | about 470 MB | Shows your words in the overlay while you're still talking. |

**Optional GPU acceleration:** Off by default (CPU-only installs stay lightweight and need no GPU drivers). In **Settings → On-device**, you can switch **Hardware acceleration** to **Automatic** or **GPU preferred**. On Windows with an NVIDIA RTX/CUDA 13-compatible GPU, Yap isolates GPU inference in an optional worker process for Whisper, Fluid Speech Pro, Cohere 2.0 Nano (GPU), and Qwen3-ASR; **Cohere Transcribe 2.0 (2B)** uses a lightweight Vulkan `llama-server` runtime (verified on Windows RTX 3080). Yap falls back to local CPU if the GPU is unavailable, and removing GPU runtimes leaves downloaded CPU models intact.

### Cloud API

Already paying for a speech API? Add your key in Settings. Your audio goes to that provider for each dictation and it's billed to your account.

- Works now: OpenAI, Groq, Fireworks AI, and any OpenAI-compatible API (just give it a base URL).
- On the list: Deepgram, AssemblyAI, ElevenLabs, Google Cloud, Azure, AWS Transcribe and Speechmatics.

### Your own server

If you run Whisper or another speech model on a home server or GPU box, drop its URL into Settings. Anything that speaks the OpenAI transcription format (`/v1/audio/transcriptions`) works, with an optional auth token.

Yap saves a token for each server URL and a key for each custom API base URL. After switching URLs, check the saved credential for that address. Changing the server URL also clears the environment-variable fallback from older settings. Save a token for the new address if it needs one. **Test connection** sends one second of silence to the selected server or provider.

## Clean-up on Windows

Off by default. Download one of the clean-up models in Settings and flip it on: S1-mini by Superwhisper (484 MB, English, the default), Utter dictation cleanup (1.4 GB, English and Hindi) or Dictation Cleanup Qwen3.5 4B (2.8 GB, English). With S1-mini you can also pick a style from casual to formal, and turn bulleted lists or email layout on or off. It runs entirely on your computer and only tidies up your words. It won't answer questions or add anything. If it ever fails or takes too long, Yap just inserts what you actually said.

## What you need

- Windows 10 or 11 (64-bit), macOS 11.3 or later (Apple Silicon or Intel), or x86-64 Linux (AppImage built on Ubuntu 22.04, see [Linux](#linux) for session requirements)
- A microphone
- For Whisper on x86-64, a processor with AVX2, FMA and F16C.
- For on-device models, some disk space for the model you pick. Cohere 2.0 Nano, Parakeet, and the smaller Whisper models run fine on a normal laptop CPU.

## Install

### Windows

Grab the latest `Yap_x.y.z_x64-setup.exe` from [Releases](https://github.com/codyrowland/yap/releases) and run it. It installs just for your user and adds Yap to the Start menu. If you're missing the Microsoft Visual C++ runtime, the installer adds it (Windows will ask for permission once).

The installer is signed, but Windows may still say "Windows protected your PC" while the certificate is new. Under **More info**, the publisher should read **Cody Rowland**; click **Run anyway**.

### macOS

Grab the latest `Yap_x.y.z_aarch64.dmg` (Apple Silicon) or `Yap_x.y.z_x64.dmg` (Intel) from [Releases](https://github.com/codyrowland/yap/releases), open it and drag Yap to **Applications**. Yap is signed and notarized by Apple.

Yap needs the Accessibility permission to hear your talk keys and type into other apps. Turn Yap on in **System Settings › Privacy & Security › Accessibility**.

### Linux

Look for `Yap_x.y.z_amd64.AppImage` in the [release assets](https://github.com/codyrowland/yap/releases). If the release includes it, download it, make it executable with `chmod +x Yap_x.y.z_amd64.AppImage` and run `./Yap_x.y.z_amd64.AppImage`. Replace `x.y.z` with the downloaded version. Keep the file somewhere you can write to so Yap can update it in place.

- **X11** supports typing and pasting. If your desktop offers an Xorg session, try it when Wayland permissions or field checks prevent dictation.
- **Wayland** targets GNOME 48 or later. KDE Plasma 6 remains unverified. During setup, allow the talk keys, remote keyboard interaction and clipboard access. Yap uses paste for other apps even when you select typing. Use **Cancel** on the recording bar or **Cancel recording** in the tray menu.

**If Wayland won't paste**, click back into an editable field before pressing the talk key. Keep it focused through any permission prompts. Yap checks the original window and field through Linux accessibility services (AT-SPI) before pasting or undoing. It skips the action if it can't confirm the target or detects a password field. Some apps don't expose enough accessibility information.

On Wayland, Yap temporarily puts the transcript on the clipboard. It waits for ownership confirmation before sending the paste shortcut and attempts to restore your previous clipboard only while it still owns it. Clipboard history tools may retain the transcript.

If Yap reports that the original field lost focus even though you stayed in the same field, the clipboard check may have failed. Try copying a short piece of plain text first. Yap allows up to 64 clipboard formats and 16 MiB total, with two seconds to read them all. Each write also has a two-second deadline.

Open Settings and History from the tray icon. GNOME needs the AppIndicator extension for tray icons. Saving keys requires a Secret Service keyring such as GNOME Keyring or a compatible KWallet setup. Muting speakers while you dictate requires `pactl`.

### First run

The first time you open it, a quick setup checks your mic, has you pick an engine and talk keys, and lets you try it out.

## Embed speech recognition in another app

[Yap Core](crates/yap-core/README.md) is the Rust library behind Yap. Supply audio from your own app and get back a transcript or live partial results. You can choose which engines to include and run it without the desktop interface.

## Build it yourself

Use Rust 1.88 or newer, CMake, a C++ toolchain and libclang. The desktop and [Yap Core](crates/yap-core/README.md) have separate Cargo manifests and lockfiles. Run the following commands from the repository root. The bundle configuration expects native libraries under `app/src-tauri/target/release`, so use the default Cargo target directory for packaging.

### Windows builds and tests

Install the Visual Studio C++ build tools. In PowerShell, run

```powershell
cargo install tauri-cli --version 2.12.4 --locked
powershell -ExecutionPolicy Bypass -File app/src-tauri/windows/build-installer.ps1
```

The unsigned installer goes to `app/src-tauri/target/release/bundle/nsis/`. To test or run the desktop app without a previous release build, open a separate PowerShell session at the repository root. Disable bundle resources for that session only.

```powershell
cd app/src-tauri
$env:TAURI_CONFIG = '{"bundle":{"resources":[]}}'
cargo test --locked --target-dir target
cargo run --locked --target-dir target
```

### macOS and Linux builds

On macOS, install Xcode Command Line Tools and build on the architecture you want to run. On Ubuntu 22.04, install the dependencies used by the Linux build first.

```sh
sudo apt-get update
sudo apt-get install -y build-essential file libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libasound2-dev libxdo-dev libdbus-1-dev cmake clang
```

Then on either platform, run

```sh
cargo install tauri-cli --version 2.12.4 --locked
cd app/src-tauri
cargo tauri build -- --locked
```

Look under `target/release/bundle/` for `macos/` and `dmg/` on macOS or `appimage/` on Linux. The [release workflow](.github/workflows/build.yml) handles signing and updater artifacts. See the [Linux test checklist](docs/linux-testing.md) for checks that need a real desktop session.

## Where it's at

Yap is in early testing, so expect some rough edges. If something breaks or you have an idea, open an issue.
