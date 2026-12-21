# Contributing to Yap

Thanks for helping make Yap better. If you’ve found an app where dictation goes sideways, a setup step that left you guessing, or a way to make Yap faster, we’d love to hear about it.

## Where to start

- **Found a bug?** Search [existing issues](https://github.com/codyrowland/yap/issues) first. If someone already reported it, add any details that help reproduce it.
- **Have a small fix?** Feel free to open a pull request directly. Documentation fixes are welcome too.
- **Planning a bigger change?** [Open an issue](https://github.com/codyrowland/yap/issues/new) before diving in. For a new engine, provider, dependency, or workflow, explain who it helps and what would change for someone using Yap today.

## Reporting a bug

Try to reproduce the problem with a harmless phrase in a blank document. Include your Yap version, operating system, target app, and the steps that trigger the bug. Tell us what you expected and what happened instead. If it involves transcription, mention the engine, model, and whether clean-up was enabled.

Here’s an example of the kind of detail that helps.

> On Windows 11 with Yap [version], I’m using local Whisper base with clean-up off. In Notepad, I hold Ctrl + Space, say “buy more coffee,” then press Esc before releasing the keys. I expect the document to stay blank, but the phrase appears when I release Space. It happens every time.

**Keep private information out of public issues and pull requests.** Check logs and screenshots for API keys, private server addresses, dictation history, and anything visible in other windows. Please leave personal recordings out of reports.

## Running Yap locally

[Fork Yap](https://github.com/codyrowland/yap/fork), then clone your fork. Replace `YOUR-USERNAME` with your GitHub username.

```sh
git clone https://github.com/YOUR-USERNAME/yap.git
cd yap
git switch -c fix/cancel-dictation
```

Choose a branch name that describes your change. Check the [README](README.md) for current platform and build instructions. On Windows, install Rust 1.88 or newer, Visual Studio C++ Build Tools, and CMake. Run these commands from the repository root to start the desktop app.

```sh
cd app/src-tauri
cargo run
```

To try dictation without an API key, download a local model in Settings, select your microphone, and dictate into a text editor.

## Protect the user’s privacy

People use Yap to write things they’d never share with us. Keep that in mind when changing how Yap handles audio or text.

- Keep local dictation working offline once the model is installed. Never silently fall back to a remote provider.
- If a feature sends audio or text off the device, make the destination clear and let the user choose it first.
- Keep recordings, transcripts, and credentials out of debug logs and test fixtures. Use made-up examples for tests.
- Use the operating system’s credential store for secrets. Keep telemetry out of Yap.

## Testing your change

For Rust changes, run these checks from `app/src-tauri`. Add a regression test when you can reproduce a bug in code.

```sh
cargo fmt --check
cargo test
```

For changes to dictation, try the relevant checks below. Use your configured shortcuts if you’ve changed the defaults.

| What changed | What to try |
| --- | --- |
| Recording or text insertion | Hold Ctrl + Space, say a short phrase, and release. Check that it appears once at the cursor in the intended app. |
| Cancellation | Press Esc mid-dictation. Check that nothing gets inserted and the next recording works. |
| Toggle mode | Tap Ctrl + Shift + Space to start and again to stop. Check that recording stops and the text appears once. |
| Local inference | Download the model, disconnect from the network, and dictate again. |
| Remote providers | Try an unreachable test endpoint. Check that Yap explains the failure and lets you retry without switching providers. |
| Clean-up | Simulate a clean-up failure and confirm the original transcription still gets inserted. |

Testing on one platform is useful. Tell us what you tried and where you’d like another contributor to verify the behavior. For documentation-only changes, preview the Markdown and check any links you edited.

## Opening a pull request

Keep each pull request focused on one change. Follow the style of the surrounding code and leave unrelated formatting or refactors for another PR.

Give the PR a title that describes the result, like **Prevent canceled dictation from appearing after key release**. Use the description to cover the following points.

- What went wrong or what you wanted to improve, with a link to the issue if there is one.
- What changed and how a reviewer can verify it.
- Which checks you ran, the platforms and models you tried, and anything you couldn’t test.
- A screenshot for visible UI changes, using sample text and hiding private details.

If you’re stuck, a draft PR with a specific question is welcome.
