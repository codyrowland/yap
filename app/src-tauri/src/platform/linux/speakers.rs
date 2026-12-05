use std::process::Command;
use std::sync::Once;

fn pactl(args: &[&str]) -> Option<String> {
    let output = Command::new("pactl")
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn unavailable() -> Option<String> {
    static LOGGED: Once = Once::new();
    LOGGED.call_once(|| {
        crate::logfile::write("speakers: pactl (PulseAudio 15 or later) isn't available, so Yap can't mute while recording");
    });
    None
}

pub fn mute() -> Option<String> {
    let Some(sink) = pactl(&["get-default-sink"]).filter(|sink| !sink.is_empty()) else {
        return unavailable();
    };
    let Some(state) = pactl(&["get-sink-mute", &sink]) else {
        return unavailable();
    };
    if state.ends_with("yes") {
        return None;
    }

    pactl(&["set-sink-mute", &sink, "1"]).map(|_| sink)
}

pub fn unmute(device: &str) {
    pactl(&["set-sink-mute", device, "0"]);
}
