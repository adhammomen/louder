//! Starting with Windows. Run from a plain folder: one value under the user's own Run key, nothing else.
//! Installed from the Store (a package): the package's own startup task, which the user can also switch in Settings.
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

/// True when Windows runs this copy from an installed package (the Store build).
pub fn packaged() -> bool {
    static P: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        use windows::Win32::Foundation::APPMODEL_ERROR_NO_PACKAGE;
        use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
        let mut n = 0u32;
        unsafe { GetCurrentPackageFullName(&mut n, None) != APPMODEL_ERROR_NO_PACKAGE }
    })
}

/// The startup task named in the package's manifest.
const TASK: &str = "LouderStartup";

/// Runs `f` against the package's startup task on a thread of its own, so the window's thread never waits on Windows.
fn task<T: Send + 'static>(f: impl FnOnce(&windows::ApplicationModel::StartupTask) -> windows::core::Result<T> + Send + 'static) -> Option<T> {
    std::thread::spawn(move || {
        let t = windows::ApplicationModel::StartupTask::GetAsync(&windows::core::HSTRING::from(TASK))?.join()?;
        f(&t)
    })
    .join()
    .ok()?
    .ok()
}

fn task_on(s: windows::ApplicationModel::StartupTaskState) -> bool {
    use windows::ApplicationModel::StartupTaskState as S;
    s == S::Enabled || s == S::EnabledByPolicy
}

/// True when this start was Windows starting the package at sign-in.
pub fn started_by_windows() -> bool {
    use windows::ApplicationModel::Activation::ActivationKind;
    packaged() && windows::ApplicationModel::AppInstance::GetActivatedEventArgs().and_then(|a| a.Kind()).is_ok_and(|k| k == ActivationKind::StartupTask)
}

pub fn on() -> bool {
    if packaged() {
        return task(|t| t.State()).is_some_and(task_on);
    }
    read().is_some()
}

/// Turns it on or off. False when Windows refuses.
pub fn set(yes: bool) -> bool {
    if packaged() {
        return if yes { task(|t| t.RequestEnableAsync()?.join()).is_some_and(task_on) } else { task(|t| t.Disable()).is_some() };
    }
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
    if packaged() {
        return;
    }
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
