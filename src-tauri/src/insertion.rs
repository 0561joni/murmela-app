use std::ffi::c_void;
use std::process::Command;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use crate::settings::InsertBehavior;

mod clipboard_restore;
mod key_codes;
pub mod paste_receipt;

use clipboard_restore::{ClipboardSnapshot, Promise, WrittenClip};
pub use key_codes::watch_keyboard_layout;

const KCG_HID_EVENT_TAP: u32 = 0;
const KCG_EVENT_FLAG_MASK_COMMAND: u64 = 1 << 20;

/// Time between writing the clipboard and posting ⌘V. The write is
/// synchronous in this process; the wait only covers apps that read the
/// clipboard lazily. Handy ships 60 ms.
const PRE_PASTE_WAIT: Duration = Duration::from_millis(50);
/// How long the target app gets to read the pasted text before the user's
/// own clipboard comes back. Runs in the background, after the paste.
const RESTORE_AFTER: Duration = Duration::from_millis(300);
/// Longest wait for a re-activated app to come to the front.
const REFOCUS_TIMEOUT: Duration = Duration::from_millis(400);
/// After it is in front, a moment for its window to become key.
const REFOCUS_SETTLE: Duration = Duration::from_millis(60);
/// After the target app read the text, how long before the user's own
/// clipboard comes back: some apps read twice (plain and styled text).
const RESTORE_AFTER_READ: Duration = Duration::from_millis(200);
/// Longest wait for the previous paste's clipboard restore.
const RESTORE_WAIT_LIMIT: Duration = Duration::from_secs(2);

/// One clipboard sequence at a time (dictation, "Paste last", quick
/// translate's insert and its ⌘C). These used to be serialised by the main
/// thread; they now run on their callers' threads.
static SEQUENCE: Mutex<()> = Mutex::new(());
/// True while a paste's clipboard restore is still waiting to run.
static RESTORE_PENDING: Mutex<bool> = Mutex::new(false);
static RESTORE_DONE: Condvar = Condvar::new();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Starts a clipboard sequence: waits for the previous paste's restore, so a
/// new snapshot sees the user's clipboard and not Murmela's temporary text.
fn begin_sequence() -> MutexGuard<'static, ()> {
    let guard = lock(&SEQUENCE);
    let deadline = Instant::now() + RESTORE_WAIT_LIMIT;
    let mut pending = lock(&RESTORE_PENDING);
    while *pending {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        pending = RESTORE_DONE
            .wait_timeout(pending, left)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0;
    }
    guard
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    static kAXTrustedCheckOptionPrompt: *const c_void;
    fn CGEventCreateKeyboardEvent(
        source: *const c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> *mut c_void;
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventPost(tap: u32, event: *mut c_void);
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: isize,
        key_callbacks: *const CFDictionaryCallBacks,
        value_callbacks: *const CFDictionaryCallBacks,
    ) -> *const c_void;
    static kCFBooleanTrue: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: CFDictionaryCallBacks;
    static kCFTypeDictionaryValueCallBacks: CFDictionaryCallBacks;
}

#[repr(C)]
struct CFDictionaryCallBacks {
    _opaque: [u8; 0],
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertionOutcome {
    Pasted,
    ClipboardOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertionWarning {
    AccessibilityRequired,
    PasteUnavailable,
}

impl InsertionWarning {
    pub fn message(self) -> String {
        match self {
            Self::AccessibilityRequired => format!(
                "Text copied. To paste automatically, use Grant access and allow Murmela under Privacy & Security → {}. Already allowed? Remove Murmela there and add it again.",
                crate::permissions::control_permission_name()
            ),
            Self::PasteUnavailable => {
                "Text copied, but Murmela couldn't paste it into the app. Paste it yourself.".into()
            }
        }
    }

    pub fn overlay_label(self) -> &'static str {
        match self {
            Self::AccessibilityRequired => "Copied · Enable auto-paste",
            Self::PasteUnavailable => "Copied · Paste manually",
        }
    }
}

#[derive(Debug)]
pub struct InsertionReport {
    pub outcome: InsertionOutcome,
    pub warning: Option<InsertionWarning>,
}

impl InsertionReport {
    fn copied(warning: Option<InsertionWarning>) -> Self {
        Self {
            outcome: InsertionOutcome::ClipboardOnly,
            warning,
        }
    }

    fn pasted() -> Self {
        Self {
            outcome: InsertionOutcome::Pasted,
            warning: None,
        }
    }
}

fn paste_warning(trusted: bool) -> Option<InsertionWarning> {
    (!trusted).then_some(InsertionWarning::AccessibilityRequired)
}

/// The app that was frontmost when dictation started, by bundle identifier.
#[derive(Debug, Clone)]
pub struct PasteTarget(String);

/// Puts `text` on the clipboard and, when allowed, pastes it into the app in
/// front with ⌘V, then gives the user's clipboard back.
///
/// Runs on the caller's thread, never on the main thread: the main thread
/// must stay free, both for Murmela's interface and because a ⌘V aimed at
/// Murmela's own window is handled there. Returns right after the key event;
/// the clipboard restore follows in the background.
pub fn insert_text(
    _app: &AppHandle,
    text: &str,
    behavior: InsertBehavior,
    paste_target: Option<&PasteTarget>,
    check_active: impl Fn() -> Result<()>,
) -> Result<InsertionReport> {
    let _sequence = begin_sequence();
    check_active()?;
    let warning = paste_warning(accessibility_trusted());
    let can_paste = should_attempt_paste(behavior, warning.is_none());
    let clipboard_snapshot = can_paste.then(ClipboardSnapshot::capture);

    check_active()?;
    crate::quick_translate::note_own_clipboard_write();
    // Text that will be pasted is temporary and marked private, and goes on
    // the clipboard as a promise so Murmela learns when the app reads it (plan
    // F1); text left on the clipboard for the user to paste is plain.
    let (written, promise) = if can_paste && matches!(behavior, InsertBehavior::Paste) {
        let (written, promise) = clipboard_restore::write_promise(text)?;
        (written, Some(promise))
    } else {
        (clipboard_restore::write_text(text, can_paste)?, None)
    };

    // A reset may arrive during the wait, refocusing, or a retry. Restore only
    // our unchanged temporary clipboard, then stop before the key event.
    macro_rules! ensure_current {
        () => {
            if let Err(error) = check_active() {
                restore_now(clipboard_snapshot, &written);
                return Err(error);
            }
        };
    }

    match behavior {
        InsertBehavior::ClipboardOnly => Ok(InsertionReport::copied(None)),
        InsertBehavior::Paste => {
            if !can_paste {
                return Ok(InsertionReport::copied(warning));
            }

            thread::sleep(PRE_PASTE_WAIT);
            ensure_current!();

            let focus = refocus_paste_target(paste_target);
            ensure_current!();
            if focus.is_err() {
                keep_for_manual_paste(text);
                return Ok(InsertionReport::copied(Some(
                    InsertionWarning::PasteUnavailable,
                )));
            }

            match simulate_paste_with_retry(3, &check_active, simulate_paste) {
                Ok(()) => {
                    let posted = Instant::now();
                    let Some(promise) = promise else {
                        restore_in_background(clipboard_snapshot, written, None, RESTORE_AFTER);
                        return Ok(InsertionReport::pasted());
                    };
                    match read_receipt(promise.receipt.wait_until(posted + paste_receipt::READ_WAIT), posted) {
                        Receipt::Read(after) => {
                            eprintln!("[insertion] the app read the text {} ms after ⌘V", after.as_millis());
                            restore_in_background(clipboard_snapshot, written, Some(promise), RESTORE_AFTER_READ);
                            Ok(InsertionReport::pasted())
                        }
                        Receipt::ReadBefore => {
                            // Something read the clipboard before ⌘V (a clipboard
                            // manager): the app's own read is not seen. As before.
                            eprintln!("[insertion] the text was read before ⌘V; no receipt for the paste");
                            restore_in_background(clipboard_snapshot, written, Some(promise), RESTORE_AFTER);
                            Ok(InsertionReport::pasted())
                        }
                        Receipt::NotRead => {
                            // No app took the text: leave it for a manual paste
                            // instead of claiming it was pasted.
                            eprintln!(
                                "[insertion] no app read the text within {} ms of ⌘V",
                                paste_receipt::READ_WAIT.as_millis()
                            );
                            keep_for_manual_paste(text);
                            drop(promise);
                            Ok(InsertionReport::copied(Some(InsertionWarning::PasteUnavailable)))
                        }
                    }
                }
                Err(_) => {
                    ensure_current!();
                    keep_for_manual_paste(text);
                    Ok(InsertionReport::copied(Some(
                        paste_warning(accessibility_trusted())
                            .unwrap_or(InsertionWarning::PasteUnavailable),
                    )))
                }
            }
        }
    }
}

/// The paste did not happen and the user will paste by hand: rewrite the text
/// without the private markers, like a normal copy.
fn keep_for_manual_paste(text: &str) {
    crate::quick_translate::note_own_clipboard_write();
    if let Err(error) = clipboard_restore::write_text(text, false) {
        eprintln!("failed to leave the text on the clipboard: {error:#}");
    }
}

/// Gives the user's clipboard back at once (a dictation was reset before ⌘V).
fn restore_now(snapshot: Option<ClipboardSnapshot>, written: &WrittenClip) {
    let Some(snapshot) = snapshot else { return };
    crate::quick_translate::note_own_clipboard_write();
    if let Err(error) = snapshot.restore_if_still_ours(written) {
        eprintln!("failed to restore clipboard: {error:#}");
    }
}

/// What the first read of the promised text says about the paste.
#[derive(Debug, PartialEq, Eq)]
enum Receipt {
    /// Read this long after ⌘V: the app took the text.
    Read(Duration),
    /// Read before ⌘V was posted, by something else; the app's read is not
    /// seen, since macOS asks only once.
    ReadBefore,
    /// Not read in time: no app took it.
    NotRead,
}

fn read_receipt(read_at: Option<Instant>, posted: Instant) -> Receipt {
    match read_at {
        Some(at) if at >= posted => Receipt::Read(at - posted),
        Some(_) => Receipt::ReadBefore,
        None => Receipt::NotRead,
    }
}

/// The snapshot and the promise are moved to the restore thread once and
/// never shared.
struct SnapshotForRestore(Option<ClipboardSnapshot>, WrittenClip, Option<Promise>);
// SAFETY: the pasteboard items are owned only by this value, which moves to a
// single thread and is consumed there; NSPasteboard is safe to use off the
// main thread (quick translate already restores from worker threads). The
// promise's provider is only kept alive here (its reference count is atomic);
// macOS calls it on the main thread, and it reads nothing but its
// `Arc<Receipt>`, which is Send and Sync.
unsafe impl Send for SnapshotForRestore {}

/// The user's own clipboard comes back `after` this long, off the
/// dictation's critical path: once the app read the text (`RESTORE_AFTER_READ`),
/// or after `RESTORE_AFTER` when no receipt says so. The promise stays alive
/// until then. The next clipboard sequence waits for it (`begin_sequence`).
fn restore_in_background(
    snapshot: Option<ClipboardSnapshot>,
    written: WrittenClip,
    promise: Option<Promise>,
    after: Duration,
) {
    if snapshot.is_none() {
        return;
    }
    *lock(&RESTORE_PENDING) = true;
    let parcel = SnapshotForRestore(snapshot, written, promise);
    let spawned = thread::Builder::new()
        .name("clipboard-restore".into())
        .spawn(move || {
            let parcel = parcel;
            thread::sleep(after);
            restore_now(parcel.0, &parcel.1);
            drop(parcel.2);
            *lock(&RESTORE_PENDING) = false;
            RESTORE_DONE.notify_all();
        });
    if spawned.is_err() {
        *lock(&RESTORE_PENDING) = false;
        RESTORE_DONE.notify_all();
    }
}

/// Waits until no modifier key is held (or `timeout` passes), so a paste
/// triggered from a shortcut does not combine with the shortcut's modifiers.
pub fn wait_for_modifier_release(timeout: Duration) {
    // kCGEventSourceStateCombinedSessionState; Shift, Control, Option, Command.
    const COMBINED_SESSION_STATE: i32 = 0;
    const MODIFIERS: u64 = (1 << 17) | (1 << 18) | (1 << 19) | (1 << 20);
    let started = std::time::Instant::now();
    while started.elapsed() < timeout {
        if unsafe { CGEventSourceFlagsState(COMBINED_SESSION_STATE) } & MODIFIERS == 0 {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Whether macOS trusts Murmela to synthesize keystrokes (Accessibility
/// access), which auto-paste needs.
pub fn accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// Shows macOS's own Accessibility prompt ("would like to control this
/// computer"), which also adds Murmela to the list in System Settings so the
/// user only has to switch it on. Call it only after Murmela has explained why
/// it asks; nothing else in the app may trigger the prompt.
pub fn request_accessibility_access() {
    unsafe {
        let keys = [kAXTrustedCheckOptionPrompt];
        let values = [kCFBooleanTrue];
        let options = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        if options.is_null() {
            return;
        }
        let _ = AXIsProcessTrustedWithOptions(options);
        CFRelease(options);
    }
}

/// Opens the System Settings pane where the user grants Accessibility access.
pub fn open_accessibility_settings() {
    let _ = Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        .spawn();
}

fn should_attempt_paste(behavior: InsertBehavior, accessibility_trusted: bool) -> bool {
    matches!(behavior, InsertBehavior::Paste) && accessibility_trusted
}

fn simulate_paste_with_retry(
    attempts: usize,
    check_active: &impl Fn() -> Result<()>,
    mut paste: impl FnMut() -> Result<()>,
) -> Result<()> {
    let mut last_error = None;
    for index in 0..attempts {
        check_active()?;
        match paste() {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if index + 1 < attempts {
                    thread::sleep(Duration::from_millis(120));
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("paste simulation failed")))
}

/// Brings the app where dictation started back to the front, but only when
/// something else came forward meanwhile. Usually it is still in front, and
/// then no `open` process and no wait are needed.
fn refocus_paste_target(paste_target: Option<&PasteTarget>) -> Result<()> {
    let Some(PasteTarget(bundle_id)) = paste_target else {
        return Ok(());
    };
    let in_front = || frontmost_app().is_some_and(|front| front.bundle_id == *bundle_id);
    if in_front() {
        return Ok(());
    }
    let status = Command::new("open").arg("-b").arg(bundle_id).status()?;
    if !status.success() {
        return Err(anyhow!("failed to reactivate target app for paste"));
    }
    let started = Instant::now();
    while started.elapsed() < REFOCUS_TIMEOUT {
        if in_front() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    thread::sleep(REFOCUS_SETTLE);
    Ok(())
}

fn simulate_paste() -> Result<()> {
    simulate_command_key(key_codes::paste_key())
}

/// Copies the selection in the app in front with ⌘C and returns it as text,
/// then puts back what the clipboard held before. None when nothing was copied
/// (no selection, or the app ignored ⌘C). Needs Accessibility.
pub fn copy_selection() -> Result<Option<String>> {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    let _sequence = begin_sequence();
    let snapshot = ClipboardSnapshot::capture();
    let before = clipboard_restore::change_count();
    crate::quick_translate::note_own_clipboard_write();
    simulate_command_key(key_codes::copy_key())?;
    let started = std::time::Instant::now();
    while clipboard_restore::change_count() == before {
        if started.elapsed() > Duration::from_millis(500) {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(15));
    }
    // Some apps clear the clipboard first and write the text a moment later.
    thread::sleep(Duration::from_millis(40));
    let copied = clipboard_restore::change_count();
    let text = NSPasteboard::generalPasteboard()
        .stringForType(unsafe { NSPasteboardTypeString })
        .map(|text| text.to_string());
    crate::quick_translate::note_own_clipboard_write();
    if let Err(error) = snapshot.restore_if_unchanged(copied) {
        eprintln!("failed to restore clipboard after copying the selection: {error:#}");
    }
    Ok(text.filter(|text| !text.trim().is_empty()))
}

fn simulate_command_key(key: u16) -> Result<()> {
    unsafe {
        if !AXIsProcessTrusted() {
            return Err(anyhow!(InsertionWarning::AccessibilityRequired.message()));
        }

        let key_down = CGEventCreateKeyboardEvent(std::ptr::null(), key, true);
        let key_up = CGEventCreateKeyboardEvent(std::ptr::null(), key, false);

        if key_down.is_null() || key_up.is_null() {
            if !key_down.is_null() {
                CFRelease(key_down);
            }
            if !key_up.is_null() {
                CFRelease(key_up);
            }
            return Err(anyhow!(
                "paste simulation failed: could not create keyboard event"
            ));
        }

        CGEventSetFlags(key_down, KCG_EVENT_FLAG_MASK_COMMAND);
        CGEventSetFlags(key_up, KCG_EVENT_FLAG_MASK_COMMAND);
        CGEventPost(KCG_HID_EVENT_TAP, key_down);
        CGEventPost(KCG_HID_EVENT_TAP, key_up);
        CFRelease(key_down);
        CFRelease(key_up);
    }

    Ok(())
}

/// The app to bring back before pasting. None when Murmela itself is in front
/// (for example its welcome practice box): ⌘V then goes to its own window, and
/// a development build has no bundle identifier to reactivate.
///
/// Read from NSWorkspace, which needs no permission. Asking System Events
/// instead made macOS ask to let Murmela "control System Events" on the first
/// dictation.
pub fn detect_frontmost_paste_target() -> Option<PasteTarget> {
    let front = frontmost_app()?;
    paste_target_from(front.pid, &front.bundle_id, std::process::id())
}

/// The app in front, read from NSWorkspace (no permission needed).
#[derive(Debug, Clone)]
pub struct FrontmostApp {
    pub pid: i32,
    /// "" when the app has none (a development build, a script).
    pub bundle_id: String,
    pub name: Option<String>,
}

impl FrontmostApp {
    pub fn is_murmela(&self) -> bool {
        u32::try_from(self.pid).ok() == Some(std::process::id())
    }

    /// Where a paste goes back to; None for Murmela itself.
    pub fn paste_target(&self) -> Option<PasteTarget> {
        paste_target_from(self.pid, &self.bundle_id, std::process::id())
    }
}

pub fn frontmost_app() -> Option<FrontmostApp> {
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject};

    autoreleasepool(|_| unsafe {
        let workspace: *mut AnyObject = msg_send![AnyClass::get(c"NSWorkspace")?, sharedWorkspace];
        let app: *mut AnyObject = msg_send![workspace.as_ref()?, frontmostApplication];
        Some(running_app(app.as_ref()?))
    })
}

/// Reads an `NSRunningApplication`.
///
/// # Safety
/// `app` must be an `NSRunningApplication`.
unsafe fn running_app(app: &objc2::runtime::AnyObject) -> FrontmostApp {
    use objc2::msg_send;
    use objc2_foundation::NSString;

    let pid: i32 = msg_send![app, processIdentifier];
    let bundle_id: *mut NSString = msg_send![app, bundleIdentifier];
    let name: *mut NSString = msg_send![app, localizedName];
    FrontmostApp {
        pid,
        bundle_id: bundle_id.as_ref().map(|id| id.to_string()).unwrap_or_default(),
        name: name.as_ref().map(|name| name.to_string()),
    }
}

/// Calls `on_activate` on the main thread with each app that comes to the
/// front, from NSWorkspace's notification (no polling, no permission).
/// Returns false when the observer could not be added.
pub fn observe_app_activation(on_activate: impl Fn(FrontmostApp) + 'static) -> bool {
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;
    use std::ptr::NonNull;

    let name = NSString::from_str("NSWorkspaceDidActivateApplicationNotification");
    let key = NSString::from_str("NSWorkspaceApplicationKey");
    let block = RcBlock::new(move |notification: NonNull<AnyObject>| {
        autoreleasepool(|_| unsafe {
            let info: *mut AnyObject = msg_send![notification.as_ref(), userInfo];
            let Some(info) = info.as_ref() else { return };
            let app: *mut AnyObject = msg_send![info, objectForKey: &*key];
            if let Some(app) = app.as_ref() {
                on_activate(running_app(app));
            }
        })
    });
    unsafe {
        let Some(class) = AnyClass::get(c"NSWorkspace") else {
            return false;
        };
        let workspace: *mut AnyObject = msg_send![class, sharedWorkspace];
        let Some(workspace) = workspace.as_ref() else {
            return false;
        };
        let center: *mut AnyObject = msg_send![workspace, notificationCenter];
        let Some(center) = center.as_ref() else {
            return false;
        };
        // The centre copies the block and keeps the observer until the app quits.
        let observer: *mut AnyObject = msg_send![
            center,
            addObserverForName: &*name,
            object: std::ptr::null::<AnyObject>(),
            queue: std::ptr::null::<AnyObject>(),
            usingBlock: &*block
        ];
        !observer.is_null()
    }
}

fn paste_target_from(pid: i32, bundle_id: &str, own_pid: u32) -> Option<PasteTarget> {
    if u32::try_from(pid).ok() == Some(own_pid) {
        return None;
    }
    let bundle_id = bundle_id.trim();
    (!bundle_id.is_empty()).then(|| PasteTarget(bundle_id.to_string()))
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_first_read_after_cmd_v_is_the_receipt() {
        let posted = Instant::now();
        let later = posted + Duration::from_millis(40);
        assert_eq!(read_receipt(Some(later), posted), Receipt::Read(Duration::from_millis(40)));
        assert_eq!(read_receipt(Some(posted), posted), Receipt::Read(Duration::ZERO));
        let before = posted.checked_sub(Duration::from_millis(10)).unwrap();
        assert_eq!(read_receipt(Some(before), posted), Receipt::ReadBefore);
        assert_eq!(read_receipt(None, posted), Receipt::NotRead);
    }
    use super::*;

    #[test]
    fn murmela_in_front_needs_no_app_to_reactivate() {
        assert_eq!(paste_target_from(42, "com.apple.TextEdit", 7).map(|t| t.0), Some("com.apple.TextEdit".into()));
        assert!(paste_target_from(7, "com.murmela.app", 7).is_none(), "Murmela itself");
        assert!(paste_target_from(42, "", 7).is_none(), "no bundle to reactivate");
    }

    #[test]
    fn reads_the_frontmost_app_without_system_events() {
        // Runs in the test process; NSWorkspace answers without any permission.
        // A headless run may have no frontmost app, which is fine.
        if let Some(front) = frontmost_app() {
            assert!(front.pid > 0);
        }
    }

    #[test]
    fn missing_accessibility_keeps_a_copy_and_explains_why_paste_was_skipped() {
        let warning = paste_warning(false);
        assert!(!should_attempt_paste(
            InsertBehavior::Paste,
            warning.is_none()
        ));
        let report = InsertionReport::copied(warning);
        assert!(matches!(report.outcome, InsertionOutcome::ClipboardOnly));
        assert_eq!(
            report.warning,
            Some(InsertionWarning::AccessibilityRequired)
        );
        assert!(report.warning.unwrap().message().contains("Grant access"));
        assert_eq!(paste_warning(true), None);
        assert!(InsertionReport::copied(None).warning.is_none());
    }

    #[test]
    fn cancellation_before_a_paste_or_retry_never_sends_another_key_event() {
        let active = std::cell::Cell::new(false);
        let attempts = std::cell::Cell::new(0);
        let check = || {
            if active.get() {
                Ok(())
            } else {
                Err(anyhow!("canceled"))
            }
        };
        let paste = || {
            attempts.set(attempts.get() + 1);
            active.set(false);
            Err(anyhow!("temporary insertion failure"))
        };
        assert!(simulate_paste_with_retry(3, &check, paste).is_err());
        assert_eq!(attempts.get(), 0);
        active.set(true);
        assert!(simulate_paste_with_retry(3, &check, paste).is_err());
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn a_new_clipboard_sequence_waits_for_the_previous_restore() {
        *lock(&RESTORE_PENDING) = true;
        let started = Instant::now();
        let finisher = thread::spawn(|| {
            thread::sleep(Duration::from_millis(80));
            *lock(&RESTORE_PENDING) = false;
            RESTORE_DONE.notify_all();
        });
        drop(begin_sequence());
        assert!(started.elapsed() >= Duration::from_millis(70));
        assert!(started.elapsed() < RESTORE_WAIT_LIMIT);
        finisher.join().unwrap();
    }

    #[test]
    fn paste_is_attempted_only_when_pasting_is_allowed() {
        assert!(!should_attempt_paste(InsertBehavior::Paste, false));
        assert!(should_attempt_paste(InsertBehavior::Paste, true));
        assert!(!should_attempt_paste(InsertBehavior::ClipboardOnly, true));
    }
}
