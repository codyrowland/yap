use std::path::PathBuf;

use super::autostart::{executable, quote};
use super::portal::APP_ID;

pub(super) fn data_home() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
}

fn entry_path() -> Option<PathBuf> {
    Some(
        data_home()?
            .join("applications")
            .join(format!("{APP_ID}.desktop")),
    )
}

fn entry(executable: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Yap\nComment=Voice typing\nExec={}\nTerminal=false\nCategories=Utility;\n",
        quote(executable)
    )
}

pub fn install() {
    let (Some(path), Ok(executable)) = (entry_path(), executable()) else {
        return;
    };
    let wanted = entry(&executable);
    if std::fs::read_to_string(&path).is_ok_and(|current| current == wanted) {
        return;
    }

    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, wanted));
    match written {
        Ok(()) => crate::logfile::write(&format!("installed launcher {}", path.display())),
        Err(error) => crate::logfile::write(&format!("couldn't install launcher: {error}")),
    }
}
