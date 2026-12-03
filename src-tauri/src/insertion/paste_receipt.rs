//! A read receipt for the dictated text (plan F1).
//!
//! The text goes on the clipboard as a promise (`NSPasteboardItemDataProvider`)
//! instead of as data: macOS asks Murmela for it the moment an app reads the
//! clipboard. So Murmela knows whether ⌘V reached an app that took the text,
//! and when the user's own clipboard can come back.
//!
//! macOS asks once per item: the answer is then kept by the pasteboard
//! server, and later readers get it from there. The receipt is therefore the
//! first read.
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardItemDataProvider, NSPasteboardType};
use objc2_foundation::NSString;

/// The text promised on the clipboard and when it was first read.
pub struct Receipt {
    text: String,
    read_at: Mutex<Option<Instant>>,
    read: Condvar,
}

impl Receipt {
    pub fn new(text: &str) -> Arc<Self> {
        Arc::new(Self {
            text: text.to_string(),
            read_at: Mutex::new(None),
            read: Condvar::new(),
        })
    }

    /// When an app first read the text, if it has.
    pub fn read_at(&self) -> Option<Instant> {
        *self.read_at.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits until the text is read or `deadline` passes.
    pub fn wait_until(&self, deadline: Instant) -> Option<Instant> {
        let mut read_at = self.read_at.lock().unwrap_or_else(|e| e.into_inner());
        while read_at.is_none() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            read_at = self
                .read
                .wait_timeout(read_at, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *read_at
    }

    fn note_read(&self) {
        let mut read_at = self.read_at.lock().unwrap_or_else(|e| e.into_inner());
        if read_at.is_none() {
            *read_at = Some(Instant::now());
        }
        self.read.notify_all();
    }
}

pub struct ProviderIvars {
    receipt: Arc<Receipt>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class adds no
    // Drop and only reads its ivars.
    #[unsafe(super(NSObject))]
    #[name = "MurmelaPasteReceiptProvider"]
    #[ivars = ProviderIvars]
    pub struct ReceiptProvider;

    unsafe impl NSObjectProtocol for ReceiptProvider {}

    unsafe impl NSPasteboardItemDataProvider for ReceiptProvider {
        #[unsafe(method(pasteboard:item:provideDataForType:))]
        fn provide(&self, _pasteboard: Option<&NSPasteboard>, item: &NSPasteboardItem, r#type: &NSPasteboardType) {
            let receipt = &self.ivars().receipt;
            item.setString_forType(&NSString::from_str(&receipt.text), r#type);
            receipt.note_read();
        }
    }
);

impl ReceiptProvider {
    pub fn new(receipt: Arc<Receipt>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(ProviderIvars { receipt });
        unsafe { msg_send![super(this), init] }
    }
}

/// How long to wait for the first read after ⌘V before deciding no app took
/// the text.
/// The text type the promise answers for: plain UTF-8 text, the only type
/// Murmela ever wrote. (A plain write is not converted to UTF-16 either; the
/// probe example checks both.)
pub const PROMISED_TYPES: [&str; 1] = ["public.utf8-plain-text"];

pub(crate) const READ_WAIT: Duration = Duration::from_millis(1000);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_read_is_kept_and_wakes_a_waiter() {
        let receipt = Receipt::new("text");
        assert!(receipt.wait_until(Instant::now() + Duration::from_millis(20)).is_none());
        let waiter = {
            let receipt = receipt.clone();
            std::thread::spawn(move || receipt.wait_until(Instant::now() + Duration::from_secs(2)))
        };
        std::thread::sleep(Duration::from_millis(30));
        receipt.note_read();
        let first = waiter.join().unwrap().expect("woken by the read");
        receipt.note_read();
        assert_eq!(receipt.read_at(), Some(first), "later reads do not move it");
    }
}
