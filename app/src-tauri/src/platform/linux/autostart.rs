use super::NOT_YET;

pub fn set(_enabled: bool) -> Result<(), String> {
    Err(format!("Open at login {NOT_YET}"))
}
