//! Starting with Windows: one value under the user's own Run key, nothing else.
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::System::Registry::*;
use windows::core::{PCWSTR, w};

const NAME: PCWSTR = w!("Louder");

/// Tests use a key of their own.
fn key() -> Vec<u16> {
    let k = std::env::var_os("LO_RUN").unwrap_or_else(|| r"Software\Microsoft\Windows\CurrentVersion\Run".into());
    k.encode_wide().chain([0]).collect()
}

/// What Windows is told to start.
pub fn command(exe: &Path) -> String {
    format!("\"{}\" quiet", exe.display())
}

/// The program named in such a command.
pub fn program(cmd: &str) -> Option<PathBuf> {
    let (p, _) = cmd.strip_prefix('"')?.split_once('"')?;
    (!p.is_empty()).then(|| p.into())
}

fn read() -> Option<String> {
    let (k, mut b, mut n) = (key(), [0u16; 1024], 2048u32);
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), NAME, RRF_RT_REG_SZ, None, Some(b.as_mut_ptr() as _), Some(&mut n)) };
    let len = (n as usize / 2).saturating_sub(1).min(b.len());
    (r.is_ok()).then(|| std::ffi::OsString::from_wide(&b[..len]).to_string_lossy().into_owned())
}

pub fn on() -> bool {
    read().is_some()
}

/// Turns it on or off. False when Windows refuses.
pub fn set(yes: bool) -> bool {
    let k = key();
    unsafe {
        if !yes {
            return RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), NAME).is_ok();
        }
        let Ok(me) = std::env::current_exe() else { return false };
        let v: Vec<u16> = command(&me).encode_utf16().chain([0]).collect();
        RegSetKeyValueW(HKEY_CURRENT_USER, PCWSTR(k.as_ptr()), NAME, REG_SZ.0, Some(v.as_ptr() as _), v.len() as u32 * 2).is_ok()
    }
}

/// If it is on and the program it names is gone, this one was moved here: correct it.
pub fn repair() {
    if read().is_some_and(|c| program(&c).is_none_or(|p| !p.exists())) {
        set(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_names_its_program() {
        let p = Path::new(r"C:\My apps\louder (1).exe");
        assert_eq!(program(&command(p)).as_deref(), Some(p));
        assert_eq!(program("louder.exe"), None);
        assert_eq!(program("\"\" quiet"), None);
    }
}
