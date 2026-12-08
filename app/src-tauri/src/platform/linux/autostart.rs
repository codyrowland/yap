use std::path::PathBuf;

use crate::platform::BACKGROUND_ARG;

const FILE_NAME: &str = "com.yap.desktop.desktop";

fn entry_path() -> Result<PathBuf, String> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or("Could not find the home folder")?;
    Ok(config.join("autostart").join(FILE_NAME))
}

pub(super) fn quote(path: &str) -> String {
    let escaped = path
        .replace('\\', "\\\\\\\\")
        .replace('"', "\\\\\"")
        .replace('`', "\\\\`")
        .replace('$', "\\\\$")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

fn entry(executable: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Yap\nExec={} {BACKGROUND_ARG}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        quote(executable)
    )
}

pub(super) fn executable() -> Result<String, String> {
    if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|path| !path.is_empty()) {
        return Ok(appimage.to_string_lossy().into_owned());
    }

    std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| error.to_string())
}

pub fn set(enabled: bool) -> Result<(), String> {
    let path = entry_path()?;
    if !enabled {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err("Could not update the login applications".to_owned()),
        };
    }

    let executable = executable()?;
    let parent = path.parent().ok_or("Invalid autostart folder")?;
    std::fs::create_dir_all(parent)
        .and_then(|()| std::fs::write(&path, entry(&executable)))
        .map_err(|_| "Could not update the login applications".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_starts_yap_in_the_background() {
        let entry = entry("/opt/Yap $1/yap-app");
        assert!(entry.contains("Exec=\"/opt/Yap \\\\$1/yap-app\" --background\n"));
        assert!(entry.starts_with("[Desktop Entry]\nType=Application\n"));
        assert_eq!(quote("/a/100%"), "\"/a/100%%\"");
    }
}
