# Linux release checks

The [release workflow](../.github/workflows/build.yml) builds an x86-64 AppImage on Ubuntu 22.04 and checks the bundled Sherpa and ONNX Runtime libraries. A successful build doesn't exercise desktop permissions, focus changes or clipboard transfers. The latest Wayland safeguards still need a live session test.

## Automated checks

From the repository root, run the following in a Linux development environment with the [desktop build dependencies](../README.md#macos-and-linux-builds).

```sh
cd app/src-tauri
cargo fmt --check
cargo test --locked --no-default-features
cargo test --locked
```

The [Wayland tests](../app/src-tauri/src/platform/linux/wayland_state.rs) also run in Windows and macOS desktop test builds. They simulate field changes, ownership loss, key failures, oversized transfers, cancellation and timeouts. See the [Yap Core tests](../crates/yap-core/README.md#tests) for real speech fixtures.

## Desktop sessions

Use a disposable document and sample text. For each run, record the build revision, distribution, desktop version, session type, target application and whether a clipboard manager is running. Check the session type with `echo "$XDG_SESSION_TYPE"`.

| Session | What to verify |
| --- | --- |
| X11 | Test both insertion settings. Paste into an editor and verify that previously copied text and images can still be pasted. Try an app that ignores Ctrl+V and check that the typing fallback inserts only once. |
| GNOME 48+ on Wayland | Test a fresh permission grant, a restart with saved permissions and a denied request. Verify both talk keys. Select typing and confirm external insertion still uses paste. Cancel from the recording bar. |
| KDE Plasma 6 on Wayland | Repeat the Wayland checks before claiming compatibility. Record any missing portal or accessibility support. |

On each desktop, launch the AppImage, open Settings and History from the tray, download a model and try offline dictation. Test a saved credential with a disposable account, then remove it. If `pactl` is available, check that muting preserves the original speaker state.

## Cancellation and paste

- With a controlled test endpoint, choose **Cancel** while recording in hold and toggle modes. Repeat with the minimal bar and with **Cancel recording** in the tray menu while the overlay is disabled. Release any held shortcut. Verify no request, insertion or history entry occurs and the next recording works.
- Choose **Stop** in toggle mode. Verify one request and one insertion. Cancel another job as its result arrives and check that the sample transcript never appears in `yap.log`.
- On X11, use a slow clipboard source. Change fields while Yap reads the existing formats. Check that neither field receives text, the original clipboard survives and no typing fallback occurs. Repeat with a new copy during the delay.

## Wayland focus and clipboard

Use a native editor, a browser text box and a terminal with an empty prompt. Use harmless text without commands or line breaks.

| Action | Expected result |
| --- | --- |
| Keep the original field focused through transcription. | The transcript appears once. Yap uses Ctrl+V for ordinary fields and Ctrl+Shift+V for a recognized terminal. |
| Change windows or move to another field in the same window before insertion. Repeat while a permission prompt is open. | Neither field receives a paste if the original target is no longer focused. |
| Start in a password field or an app that exposes no verifiable field through AT-SPI. | Yap skips external insertion. |
| Insert text, then focus another field before clicking Undo. | The new field stays unchanged. Repeat without switching fields to check normal undo. |
| Copy a distinctive marker before dictating. Deny clipboard access or simulate a failed selection offer. | Yap sends no paste shortcut. The marker never appears in the document. |
| Copy a new value while Yap is pasting. | Once the portal reports another owner, Yap skips restoration of the old value. |
| Offer more than 64 formats, more than 16 MiB in total or a stalled clipboard source. | Yap abandons the snapshot and skips paste. A subsequent dictation with a small clipboard item can proceed. |

The [portal implementation](../app/src-tauri/src/platform/linux/remote.rs) gives the snapshot reads a shared two-second deadline and each data write its own two-second deadline. Permission prompts and other portal calls have separate timeouts. A completed clipboard transfer alone cannot prove which app consumed the text, so check the actual document and the clipboard after each case.

## Credential migration

Use two controlled test endpoints and a dummy token. Start with an older profile that references an environment variable for server A. Verify that **Test connection** uses the token for A, then switch to server B without saving a token. Confirm B receives no token from A. Repeat after restarting and after saving unrelated settings from an older window. Save a token for B and check that each server uses only its own credential.
