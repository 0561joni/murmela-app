//! Whether the user's login session is the active one and unlocked.
//!
//! The 🌐 / Right ⌥ event tap keeps running while the screen is locked, and a
//! global shortcut can fire there too. Nobody should be able to start a
//! recording (or open the microphone) from the lock screen or from another
//! user's session after fast user switching.
use objc2::msg_send;
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2_foundation::NSString;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> *mut AnyObject;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const std::ffi::c_void);
}

/// True when the screen is locked or this session is not on the console.
/// Errs towards "usable" when macOS gives no answer.
pub fn session_locked() -> bool {
    autoreleasepool(|_| unsafe {
        let info = CGSessionCopyCurrentDictionary();
        let Some(dictionary) = info.as_ref() else {
            return false;
        };
        let flag = |key: &str| -> Option<bool> {
            let key = NSString::from_str(key);
            let value: *mut AnyObject = msg_send![dictionary, objectForKey: &*key];
            value.as_ref().map(|value| {
                let on: bool = msg_send![value, boolValue];
                on
            })
        };
        let on_console = flag("kCGSSessionOnConsoleKey");
        let locked = flag("CGSSessionScreenIsLocked");
        CFRelease(info as *const std::ffi::c_void);
        unusable(on_console, locked)
    })
}

/// Missing keys count as usable: macOS leaves out "locked" when unlocked.
fn unusable(on_console: Option<bool>, locked: Option<bool>) -> bool {
    locked.unwrap_or(false) || !on_console.unwrap_or(true)
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

/// An app holds Secure Input (a password field, Terminal's "Secure Keyboard
/// Entry", a password manager). While it does, macOS hides key presses from
/// other apps: Murmela still sees 🌐 / Right ⌥ alone, but not Esc, 🌐+arrows
/// or its other shortcuts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecureInput {
    /// The process holding it, when macOS says.
    pub pid: Option<i32>,
    /// Its name, when it is a running app.
    pub app: Option<String>,
}

/// Whether Secure Input is on now, and who holds it. Cheap: one call into
/// the window server, used at key press only.
pub fn secure_input() -> Option<SecureInput> {
    if unsafe { IsSecureEventInputEnabled() } == 0 {
        return None;
    }
    let pid = secure_input_pid();
    Some(SecureInput { pid, app: pid.and_then(app_name) })
}

fn secure_input_pid() -> Option<i32> {
    autoreleasepool(|_| unsafe {
        let info = CGSessionCopyCurrentDictionary();
        let dictionary = info.as_ref()?;
        let key = NSString::from_str("kCGSSessionSecureInputPID");
        let value: *mut AnyObject = msg_send![dictionary, objectForKey: &*key];
        let pid = value.as_ref().map(|value| {
            let pid: i32 = msg_send![value, intValue];
            pid
        });
        CFRelease(info as *const std::ffi::c_void);
        pid.filter(|pid| *pid > 0)
    })
}

fn app_name(pid: i32) -> Option<String> {
    autoreleasepool(|_| unsafe {
        let class = objc2::class!(NSRunningApplication);
        let app: *mut AnyObject = msg_send![class, runningApplicationWithProcessIdentifier: pid];
        let app = app.as_ref()?;
        let name: *mut NSString = msg_send![app, localizedName];
        name.as_ref().map(|name| name.to_string()).filter(|name| !name.trim().is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::unusable;

    /// Turns Secure Input on in this test process and reads it back.
    #[test]
    #[ignore]
    fn secure_input_is_seen_with_its_holder() {
        #[link(name = "Carbon", kind = "framework")]
        unsafe extern "C" {
            fn EnableSecureEventInput() -> i32;
            fn DisableSecureEventInput() -> i32;
        }
        let before = super::secure_input();
        unsafe { EnableSecureEventInput() };
        let during = super::secure_input();
        unsafe { DisableSecureEventInput() };
        let after = super::secure_input();
        eprintln!("before {before:?}\nduring {during:?} (this process {})\nafter {after:?}", std::process::id());
        assert!(during.is_some());
    }

    #[test]
    fn a_locked_or_switched_away_session_is_unusable() {
        assert!(!unusable(Some(true), None), "unlocked: the key is absent");
        assert!(!unusable(Some(true), Some(false)));
        assert!(unusable(Some(true), Some(true)), "screen locked");
        assert!(unusable(Some(false), None), "fast user switching: not on console");
        assert!(!unusable(None, None), "no answer: usable");
    }

    /// Reads the live session without any permission; the answer depends on
    /// whether the screen happens to be locked during the test run.
    #[test]
    fn reads_the_session_without_permission() {
        let _ = super::session_locked();
    }
}
