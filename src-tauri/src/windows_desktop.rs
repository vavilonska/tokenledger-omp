//! Windows can launch an installer child on a desktop that Explorer cannot reach.
//! Check before Tauri takes the single-instance mutex or opens the WebView2 profile.

use std::mem::size_of_val;

use windows_sys::Win32::{
    Foundation::HANDLE,
    System::{
        StationsAndDesktops::{
            GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW, UOI_IO, UOI_NAME,
        },
        Threading::{GetCurrentThreadId, GetStartupInfoW, STARTF_TITLEISLINKNAME, STARTUPINFOW},
    },
};

fn object_name(handle: HANDLE) -> Option<String> {
    let mut name = [0u16; 256];
    // SAFETY: the borrowed handle belongs to this process. The size is in bytes.
    let ok = unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    let len = name.iter().position(|&c| c == 0)?;
    String::from_utf16(&name[..len]).ok()
}

fn can_host_ui(station: Option<&str>, desktop: Option<&str>, input: Option<bool>) -> bool {
    // WinSta0\Default can be temporarily inactive during sign-in, lock or UAC.
    // Allow an active custom desktop too. Don't block startup on a failed query.
    if station.is_some_and(|s| !s.eq_ignore_ascii_case("WinSta0")) {
        return false;
    }
    input != Some(false) || desktop.is_none_or(|s| s.eq_ignore_ascii_case("Default"))
}

pub fn can_start() -> bool {
    // SAFETY: these are borrowed handles. Neither should be closed by the caller.
    let station = unsafe { GetProcessWindowStation() };
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    let mut input = 0i32;
    // SAFETY: UOI_IO writes a Win32 BOOL to the supplied buffer.
    let ok = unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_IO,
            (&raw mut input).cast(),
            size_of_val(&input) as u32,
            std::ptr::null_mut(),
        )
    };
    can_host_ui(
        object_name(station).as_deref(),
        object_name(desktop).as_deref(),
        (ok != 0).then_some(input != 0),
    )
}

/// Explorer sets this flag for .lnk launches. Our existing Run entry launches
/// the executable directly, so a login still respects the saved tray mode.
pub fn launched_from_shortcut() -> bool {
    let mut startup = STARTUPINFOW::default();
    // SAFETY: the buffer is a valid STARTUPINFOW. No returned pointer is retained.
    unsafe { GetStartupInfoW(&mut startup) };
    startup.dwFlags & STARTF_TITLEISLINKNAME != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_and_lock_do_not_block_the_normal_desktop() {
        for input in [Some(false), Some(true), None] {
            assert!(can_host_ui(Some("winsta0"), Some("DEFAULT"), input));
        }
    }

    #[test]
    fn an_inaccessible_instance_must_not_occupy_the_profile() {
        assert!(!can_host_ui(Some("WinSta0"), Some("isolated"), Some(false)));
        assert!(!can_host_ui(Some("service"), Some("Default"), Some(false)));
        assert!(can_host_ui(Some("WinSta0"), Some("custom"), Some(true)));
        assert!(can_host_ui(None, None, None));
    }
}
