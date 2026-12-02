use std::path::Path;

use thiserror::Error;
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
};
use windows::core::{PCWSTR, w};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE_NAME: PCWSTR = w!("Cliptrace");

#[derive(Debug, Error)]
pub enum AutostartError {
    #[error("registry error {0}")]
    Registry(u32),
    #[error("app path is not valid unicode")]
    Path,
}

/// What to do about the "start with Windows" default at launch.
#[derive(Debug, PartialEq, Eq)]
pub enum DefaultAction {
    /// The default was already applied, or must not be, so leave everything alone.
    Skip,
    /// Record the default as applied without touching the registry.
    MarkDone,
    /// Register the Run entry. `notice` asks the popup to tell the user, for an upgrade.
    Enable { notice: bool },
}

/// Decide the one-time default. Pure so it can be tested without the registry.
pub fn plan_default(
    already_initialized: bool,
    is_new_install: bool,
    registry_enabled: bool,
) -> DefaultAction {
    if already_initialized {
        DefaultAction::Skip
    } else if registry_enabled {
        // The user already turned it on, so there is nothing to switch on or explain.
        DefaultAction::MarkDone
    } else {
        DefaultAction::Enable {
            notice: !is_new_install,
        }
    }
}

pub fn set_autostart(enabled: bool, exe: &Path) -> Result<(), AutostartError> {
    let mut key = HKEY::default();
    // Safety: RUN_KEY is a static UTF-16 string; key out-pointer is valid.
    let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_SET_VALUE, &mut key) };
    if status.is_err() {
        return Err(AutostartError::Registry(status.0));
    }
    let result = if enabled {
        let wide = path_to_wide(exe)?;
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2)
        };
        // Safety: key opened above; value is NUL-terminated UTF-16 bytes.
        let status = unsafe { RegSetValueExW(key, VALUE_NAME, 0, REG_SZ, Some(bytes)) };
        if status.is_err() {
            Err(AutostartError::Registry(status.0))
        } else {
            Ok(())
        }
    } else {
        // Safety: key opened above.
        let status = unsafe { RegDeleteValueW(key, VALUE_NAME) };
        if status.is_err() && status != ERROR_FILE_NOT_FOUND {
            Err(AutostartError::Registry(status.0))
        } else {
            Ok(())
        }
    };
    // Safety: key was opened above and is closed exactly once.
    unsafe {
        let _ = RegCloseKey(key);
    }
    result
}

fn path_to_wide(path: &Path) -> Result<Vec<u16>, AutostartError> {
    let s = path.to_str().ok_or(AutostartError::Path)?;
    let quoted = format!("\"{s}\"");
    let mut wide: Vec<u16> = quoted.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

/// True when the HKCU Run entry for Cliptrace exists. The registry is the
/// source of truth, so this also sees entries made by `cliptrace autostart`.
pub fn is_autostart_enabled() -> bool {
    let mut key = HKEY::default();
    // Safety: RUN_KEY is a static UTF-16 string; key out-pointer is valid.
    let opened =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_QUERY_VALUE, &mut key) };
    if opened.is_err() {
        return false;
    }
    // Safety: key was opened above; all optional out-pointers are None, so this
    // only reports whether the value exists.
    let found = unsafe { RegQueryValueExW(key, VALUE_NAME, None, None, None, None) };
    // Safety: key was opened above and is closed exactly once.
    unsafe {
        let _ = RegCloseKey(key);
    }
    found.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applied_default_is_never_applied_again() {
        assert_eq!(plan_default(true, false, false), DefaultAction::Skip);
        assert_eq!(plan_default(true, true, false), DefaultAction::Skip);
    }

    #[test]
    fn new_install_turns_it_on_without_a_notice() {
        assert_eq!(
            plan_default(false, true, false),
            DefaultAction::Enable { notice: false }
        );
    }

    #[test]
    fn upgrade_turns_it_on_with_a_notice() {
        assert_eq!(
            plan_default(false, false, false),
            DefaultAction::Enable { notice: true }
        );
    }

    #[test]
    fn existing_run_entry_is_left_alone() {
        assert_eq!(plan_default(false, false, true), DefaultAction::MarkDone);
        assert_eq!(plan_default(false, true, true), DefaultAction::MarkDone);
    }
}
