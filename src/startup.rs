//! "Start with Windows": a value under HKCU\...\Run pointing at this exe.

use crate::winreg;
use std::path::Path;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "fastrecord";

/// The Run value for an exe path (quoted, so spaces are fine).
pub fn run_value(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

/// True if a stored Run value launches this exe.
pub fn matches_exe(stored: Option<&str>, exe: &Path) -> bool {
    stored.map_or(false, |s| s.trim().eq_ignore_ascii_case(&run_value(exe)))
}

pub fn is_enabled() -> bool {
    match std::env::current_exe() {
        Ok(exe) => matches_exe(winreg::get_string(RUN_KEY, VALUE_NAME).as_deref(), &exe),
        Err(_) => false,
    }
}

pub fn set_enabled(on: bool) -> anyhow::Result<()> {
    if on {
        let exe = std::env::current_exe()?;
        winreg::set_string(RUN_KEY, VALUE_NAME, &run_value(&exe))
    } else {
        winreg::delete_value(RUN_KEY, VALUE_NAME)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn value_is_quoted() {
        let p = PathBuf::from(r"C:\Users\me\AppData\Local\Programs\fast record\fastrecord.exe");
        assert_eq!(run_value(&p), r#""C:\Users\me\AppData\Local\Programs\fast record\fastrecord.exe""#);
    }

    #[test]
    fn matching() {
        let p = PathBuf::from(r"C:\x\fastrecord.exe");
        assert!(matches_exe(Some(r#""C:\x\fastrecord.exe""#), &p));
        assert!(matches_exe(Some(r#""c:\X\FastRecord.exe""#), &p));
        assert!(!matches_exe(Some(r#""C:\y\fastrecord.exe""#), &p));
        assert!(!matches_exe(None, &p));
    }
}
