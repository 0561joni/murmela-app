//! Key codes for ⌘V and ⌘C in the user's keyboard layout.
//!
//! A key code is a physical key position, not a letter. On ABC, AZERTY or
//! German the "V" position (9) types v, but on Dvorak it types k (so a posted
//! ⌘9 is ⌘K) and on Turkish F it types c (a posted "paste" would copy).
//! Like Handy and VoiceInk, Murmela asks the current layout which key types
//! the letter while ⌘ is held. Layouts with a QWERTY ⌘ mode ("Dvorak – QWERTY
//! ⌘", most Cyrillic, Greek, Hebrew and Arabic layouts) answer 9 and 8.
//!
//! The Text Input Sources API must run on the main thread, so the codes are
//! read once at startup and again whenever the input source changes, and kept
//! in atomics that the paste path reads from any thread.
use std::ffi::c_void;
use std::sync::atomic::{AtomicU16, Ordering};

pub(super) const ANSI_V: u16 = 0x09;
pub(super) const ANSI_C: u16 = 0x08;

static PASTE_KEY: AtomicU16 = AtomicU16::new(ANSI_V);
static COPY_KEY: AtomicU16 = AtomicU16::new(ANSI_C);

/// The key code that types "v" with ⌘ held in the current layout.
pub(super) fn paste_key() -> u16 {
    PASTE_KEY.load(Ordering::Relaxed)
}

/// The key code that types "c" with ⌘ held in the current layout.
pub(super) fn copy_key() -> u16 {
    COPY_KEY.load(Ordering::Relaxed)
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn TISCopyCurrentKeyboardLayoutInputSource() -> *const c_void;
    fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const c_void,
        virtual_key_code: u16,
        key_action: u16,
        modifier_key_state: u32,
        keyboard_type: u32,
        key_translate_options: u32,
        dead_key_state: *mut u32,
        max_string_length: usize,
        actual_string_length: *mut usize,
        unicode_string: *mut u16,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFRelease(cf: *const c_void);
}

const K_UC_KEY_ACTION_DOWN: u16 = 0;
/// `(cmdKey >> 8) & 0xFF`: UCKeyTranslate takes the Carbon modifier byte.
const COMMAND_MODIFIER_STATE: u32 = 1;
/// `1 << kUCKeyTranslateNoDeadKeysBit`.
const NO_DEAD_KEYS: u32 = 1;

/// First key code (0–127) whose output is `letter`, ignoring case; `fallback`
/// when no key types it.
fn find_key_code(letter: char, fallback: u16, translate: impl Fn(u16) -> Option<char>) -> u16 {
    (0..128u16)
        .find(|&code| translate(code).is_some_and(|typed| typed.eq_ignore_ascii_case(&letter)))
        .unwrap_or(fallback)
}

/// What `code` types in `source`'s layout with ⌘ held.
///
/// # Safety
/// `source` must be a valid `TISInputSourceRef`.
unsafe fn typed_with_command(source: *const c_void, code: u16) -> Option<char> {
    let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
    if data.is_null() {
        return None;
    }
    let layout = CFDataGetBytePtr(data) as *const c_void;
    let mut dead_key_state = 0u32;
    let mut length = 0usize;
    let mut chars = [0u16; 4];
    let status = UCKeyTranslate(
        layout,
        code,
        K_UC_KEY_ACTION_DOWN,
        COMMAND_MODIFIER_STATE,
        LMGetKbdType() as u32,
        NO_DEAD_KEYS,
        &mut dead_key_state,
        chars.len(),
        &mut length,
        chars.as_mut_ptr(),
    );
    if status != 0 || length != 1 {
        return None;
    }
    char::from_u32(chars[0] as u32)
}

/// (paste, copy) key codes for `source`. Layouts without Unicode key data
/// (some input methods) keep the ANSI codes.
///
/// # Safety
/// `source` must be a valid `TISInputSourceRef`.
unsafe fn codes_for(source: *const c_void) -> (u16, u16) {
    let translate = |code| typed_with_command(source, code);
    (
        find_key_code('v', ANSI_V, translate),
        find_key_code('c', ANSI_C, translate),
    )
}

/// Reads the current layout. Main thread only.
fn refresh() {
    unsafe {
        let source = TISCopyCurrentKeyboardLayoutInputSource();
        if source.is_null() {
            return;
        }
        let (paste, copy) = codes_for(source);
        CFRelease(source);
        let paste_changed = PASTE_KEY.swap(paste, Ordering::Relaxed) != paste;
        let copy_changed = COPY_KEY.swap(copy, Ordering::Relaxed) != copy;
        let changed = paste_changed || copy_changed;
        if changed || paste != ANSI_V || copy != ANSI_C {
            eprintln!("[insertion] keyboard layout: ⌘V key {paste}, ⌘C key {copy}");
        }
    }
}

/// Reads the layout now and again after every input-source change. Call once,
/// on the main thread.
pub fn watch_keyboard_layout() {
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;
    use std::ptr::NonNull;

    refresh();
    let name = NSString::from_str("com.apple.Carbon.TISNotifySelectedKeyboardInputSourceChanged");
    let block = RcBlock::new(move |_notification: NonNull<AnyObject>| refresh());
    unsafe {
        let (Some(center_class), Some(queue_class)) = (
            AnyClass::get(c"NSDistributedNotificationCenter"),
            AnyClass::get(c"NSOperationQueue"),
        ) else {
            return;
        };
        let center: *mut AnyObject = msg_send![center_class, defaultCenter];
        let queue: *mut AnyObject = msg_send![queue_class, mainQueue];
        let Some(center) = center.as_ref() else { return };
        // The centre copies the block and keeps the observer until the app quits.
        let _: *mut AnyObject = msg_send![
            center,
            addObserverForName: &*name,
            object: std::ptr::null::<AnyObject>(),
            queue: queue,
            usingBlock: &*block
        ];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_key_that_types_the_letter_and_falls_back_to_ansi() {
        let dvorak = |code: u16| match code {
            9 => Some('k'),
            47 => Some('v'),
            8 => Some('j'),
            34 => Some('C'),
            _ => Some('x'),
        };
        assert_eq!(find_key_code('v', ANSI_V, dvorak), 47);
        assert_eq!(find_key_code('c', ANSI_C, dvorak), 34, "case is ignored");
        assert_eq!(find_key_code('v', ANSI_V, |_| None), ANSI_V);
    }

    /// Reads real layouts from the system without changing the user's input
    /// source.
    #[test]
    fn system_layouts_map_command_v_and_c() {
        use objc2_foundation::NSString;
        #[link(name = "Carbon", kind = "framework")]
        unsafe extern "C" {
            fn TISCreateInputSourceList(properties: *const c_void, include_all: bool) -> *const c_void;
            static kTISPropertyInputSourceID: *const c_void;
        }
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFArrayGetCount(array: *const c_void) -> isize;
            fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        }
        use crate::insertion::{
            kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFDictionaryCreate,
        };
        let codes = |id: &str| unsafe {
            let id = NSString::from_str(id);
            let keys = [kTISPropertyInputSourceID];
            let values = [&*id as *const NSString as *const c_void];
            let filter = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let list = TISCreateInputSourceList(filter, true);
            CFRelease(filter);
            if list.is_null() || CFArrayGetCount(list) == 0 {
                return None;
            }
            let found = codes_for(CFArrayGetValueAtIndex(list, 0));
            CFRelease(list);
            Some(found)
        };
        // Layouts ship with macOS; skip quietly where one is missing.
        if let Some(abc) = codes("com.apple.keylayout.ABC") {
            assert_eq!(abc, (ANSI_V, ANSI_C));
        }
        if let Some(dvorak) = codes("com.apple.keylayout.Dvorak") {
            assert_eq!(dvorak, (47, 34));
        }
        if let Some(qwerty_command) = codes("com.apple.keylayout.DVORAK-QWERTYCMD") {
            assert_eq!(qwerty_command, (ANSI_V, ANSI_C));
        }
        if let Some(turkish_f) = codes("com.apple.keylayout.Turkish") {
            assert_eq!(turkish_f, (ANSI_C, ANSI_V), "Turkish F swaps the two keys");
        }
    }
}
