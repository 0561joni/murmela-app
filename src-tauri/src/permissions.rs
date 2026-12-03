//! Microphone permission state for the first-run setup and readiness checks.

use block2::RcBlock;
use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MicrophonePermission {
    Granted,
    Denied,
    Restricted,
    NotDetermined,
}

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    static AVMediaTypeAudio: *const AnyObject;
}

fn capture_device_class() -> Option<&'static AnyClass> {
    AnyClass::get(c"AVCaptureDevice")
}

pub fn microphone_permission() -> MicrophonePermission {
    let Some(class) = capture_device_class() else {
        return MicrophonePermission::Granted;
    };
    // AVAuthorizationStatus: 0 not determined, 1 restricted, 2 denied, 3 authorized.
    let status: isize =
        unsafe { msg_send![class, authorizationStatusForMediaType: AVMediaTypeAudio] };
    match status {
        0 => MicrophonePermission::NotDetermined,
        1 => MicrophonePermission::Restricted,
        2 => MicrophonePermission::Denied,
        _ => MicrophonePermission::Granted,
    }
}

/// Shows the system prompt when the user has not decided yet. The answer
/// arrives asynchronously; callers poll `microphone_permission()`.
fn request() {
    let Some(class) = capture_device_class() else {
        return;
    };
    let handler = RcBlock::new(|_granted: Bool| {});
    unsafe {
        let _: () = msg_send![
            class,
            requestAccessForMediaType: AVMediaTypeAudio,
            completionHandler: &*handler
        ];
    }
}

/// Asks for microphone access if the user has not decided yet and returns the
/// state right after asking (usually still `NotDetermined` while the prompt is up).
pub fn request_microphone_permission() -> MicrophonePermission {
    if microphone_permission() == MicrophonePermission::NotDetermined {
        request();
    }
    microphone_permission()
}

/// Opens the System Settings pane where a denied microphone permission can be changed.
pub fn open_microphone_settings() {
    let _ = std::process::Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone")
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microphone_status_query_resolves_without_prompting() {
        // Exercises the AVFoundation binding; querying never shows a prompt.
        let state = microphone_permission();
        assert!(matches!(
            state,
            MicrophonePermission::Granted
                | MicrophonePermission::Denied
                | MicrophonePermission::Restricted
                | MicrophonePermission::NotDetermined
        ));
        println!("microphone permission: {state:?}");
    }
}

/// What System Settings calls the permission Murmela needs to paste (post ⌘V)
/// and to watch its dictation key. macOS renamed it twice:
/// - before 27: "Accessibility";
/// - 27.0–27.2: "Device Control and Data Access" (read from this Mac's own
///   System Settings strings on 27.0.1);
/// - 27.3 and later: "System & App Protection Override", the half of the
///   split permission that lets an app control other apps (Apple's 27.3
///   release notes; which half Murmela needs follows VoiceInk and still has
///   to be confirmed on a 27.3 machine).
pub fn control_permission_name() -> &'static str {
    permission_name_for(macos_version())
}

fn permission_name_for(version: Option<(u32, u32)>) -> &'static str {
    match version {
        Some((major, minor)) if major > 27 || (major == 27 && minor >= 3) => {
            "System & App Protection Override"
        }
        Some((27, _)) => "Device Control and Data Access",
        _ => "Accessibility",
    }
}

/// (major, minor) of the running macOS, from `kern.osproductversion`.
fn macos_version() -> Option<(u32, u32)> {
    let mut buffer = [0u8; 32];
    let mut length = buffer.len();
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let text = std::str::from_utf8(&buffer[..length]).ok()?.trim_end_matches('\0');
    let mut parts = text.split('.').map(|part| part.parse::<u32>().ok());
    Some((parts.next()??, parts.next().flatten().unwrap_or(0)))
}

#[cfg(test)]
mod permission_name_tests {
    use super::*;

    #[test]
    fn names_follow_the_macos_version() {
        assert_eq!(permission_name_for(Some((26, 4))), "Accessibility");
        assert_eq!(permission_name_for(Some((27, 0))), "Device Control and Data Access");
        assert_eq!(permission_name_for(Some((27, 2))), "Device Control and Data Access");
        assert_eq!(permission_name_for(Some((27, 3))), "System & App Protection Override");
        assert_eq!(permission_name_for(Some((28, 0))), "System & App Protection Override");
        assert_eq!(permission_name_for(None), "Accessibility");
        assert!(macos_version().is_some_and(|(major, _)| major >= 13));
    }
}
