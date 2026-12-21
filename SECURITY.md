# Yap security policy

Yap handles microphone audio, dictated text, and provider credentials. If you think a bug could expose someone’s data or compromise their device, please report it privately, even if you’re unsure how serious it is.

## Report a vulnerability

[Submit a private vulnerability report on GitHub](https://github.com/codyrowland/yap/security/advisories/new).

If the form is unavailable, [open an issue](https://github.com/codyrowland/yap/issues/new) asking only for a private security contact. A title like “How can I contact the maintainer privately?” is enough. **Leave vulnerability details, logs, screenshots, and proposed fixes out of public issues and pull requests.**

In the private report, include what you know.

- Which Yap version or commit, operating system, and dictation mode were you using?
- What did you expect, and what happened instead?
- What steps reproduce the issue with a harmless sample phrase and dummy credentials?
- Who could be affected, what could someone access or change, and what conditions are required?

Please use only devices, accounts, and endpoints you have permission to test. Even in a private report, omit real API keys, personal recordings, private transcripts, and unredacted logs. If you encounter someone else’s data, stop testing and describe what happened without copying the data.

## What to report privately

These are examples of issues worth reporting privately.

- The microphone continues capturing audio after you stop or cancel dictation.
- Local dictation sends audio or text to a remote service without your consent.
- A provider receives credentials intended for a different endpoint.
- Logs or temporary files expose sensitive data to another user.
- Yap accepts a tampered model download despite a failed integrity check.

For ordinary bugs like inaccurate transcription or a shortcut conflict, use [GitHub Issues](https://github.com/codyrowland/yap/issues). If there’s a possible privacy or security impact, use the private channel first.

## Supported versions

Security fixes target the latest [public release](https://github.com/codyrowland/yap/releases). Older releases do not receive routine backports. Reports about older versions and development builds are still welcome. If you can safely confirm the issue on the latest release, include that result.

## What happens next

The maintainer will review the report, ask for any missing details privately, and assess the impact. For confirmed vulnerabilities, the maintainer will coordinate a fix or mitigation and discuss disclosure timing with you. Please keep the details private while that work is underway.

If you’d like credit in a published advisory, include the name or GitHub handle you’d like to use. You can also ask to remain anonymous.
