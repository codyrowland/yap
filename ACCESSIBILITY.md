# Accessibility in Yap

Yap lets you dictate into the app you’re already using. Our goal is for you to be able to set up Yap, control the microphone, and review the result using the input methods and assistive technology that work for you.

## Dictate without holding down keys

If holding a shortcut while you speak is uncomfortable, try **toggle mode**.

1. Place the cursor where you want your text to appear.
2. Press and release the toggle shortcut. On Windows, the default is **Ctrl + Shift + Space**.
3. Say a short phrase.
4. Press the same shortcut again to stop recording and insert the text.

To discard a recording before it’s inserted, press **Esc** while recording.

If you prefer to hold a shortcut, the Windows default is **Ctrl + Space**. Hold it while speaking, then release it to finish.

You can change the shortcuts in **Settings** if a key combination is difficult to reach or conflicts with another app or assistive tool. Try the new shortcut in a blank document first.

## Report an accessibility barrier

[Open an accessibility issue on GitHub](https://github.com/codyrowland/yap/issues/new?title=Accessibility%3A%20). A short description of where you got stuck is enough. You don’t need to identify the cause or disclose a disability.

Here’s an example of a useful report.

> I use a screen reader. After I press the toggle shortcut, I can’t tell whether the microphone is on. I’d like to confirm that recording has started without looking at the overlay.

If you can, include the following details.

- What you were trying to do, what happened, and what you expected.
- Your operating system, Yap version, and the app you were dictating into.
- Any relevant input device, assistive software, or display setting.
- Whether you found a way to finish the task.

GitHub issues are public. Leave out personal recordings, actual dictation, credentials, and medical information. If the problem could expose private data, such as the microphone continuing to capture audio after you stop, follow the [security reporting instructions](SECURITY.md).

## Accessibility checks for contributors

When changing the interface or dictation controls, try the checks relevant to your change. These are testing goals. We haven’t verified every platform or assistive technology combination.

- **Keyboard navigation.** From the keyboard alone, select a microphone, change a shortcut, save it, and return to the editor. Check that focus stays visible and you can leave each control or dialog.
- **Screen readers.** Try a screen reader such as Narrator on Windows. Check that controls have meaningful names and that you can tell when recording starts, stops, fails, or is canceled without watching the overlay.
- **Focus and insertion.** Start dictation in a text field. Check that the overlay leaves focus in the editor and that the text lands at the intended cursor position.
- **Speech and pauses.** Dictate slowly, pause between phrases, and resume. Check whether Yap drops words or ends the session unexpectedly.
- **Display settings.** Increase display scaling to 200% and try a high-contrast theme. Check that labels stay readable, controls remain reachable, and microphone status is clear without relying on color alone.
- **Error recovery.** Try dictating with microphone access disabled. Check that the error explains how to recover and that you can retry using the keyboard.

In your pull request, mention what you tested and any checks you’d like help with. See the [contributing guide](CONTRIBUTING.md) for setup instructions.
