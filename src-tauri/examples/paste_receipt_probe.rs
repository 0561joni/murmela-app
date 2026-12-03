//! Native probe for the paste read receipt (plan F1). Puts a promise on a
//! private pasteboard (never the user's clipboard), reads it from another
//! process the way an app reads on ⌘V, and reports whether Murmela was asked
//! for the text. The request arrives on the main thread's run loop, which
//! this probe runs, as Murmela's main thread does.
//! cargo run --example paste_receipt_probe
use std::time::{Duration, Instant};

use murmela_lib::insertion::paste_receipt::{Receipt, ReceiptProvider};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSPasteboard, NSPasteboardItem};
use objc2_foundation::{NSArray, NSString};

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: *const std::ffi::c_void;
    fn CFRunLoopRunInMode(mode: *const std::ffi::c_void, seconds: f64, return_after_source: u8) -> i32;
}

fn read_from_another_process(name: &str, kind: &str) -> std::thread::JoinHandle<String> {
    let script = format!(
        "ObjC.import('AppKit'); var p = $.NSPasteboard.pasteboardWithName('{name}'); var d = p.dataForType('{kind}'); d.isNil() ? 'nil' : $.NSString.alloc.initWithDataEncoding(d, '{kind}'.indexOf('utf16') >= 0 || '{kind}' === 'NSStringPboardType' ? 10 : 4).js"
    );
    std::thread::spawn(move || {
        let output = std::process::Command::new("osascript")
            .args(["-l", "JavaScript", "-e", &script])
            .output()
            .expect("osascript");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    })
}

fn read(name: &str, kind: &str) -> String {
    let started = Instant::now();
    let reader = read_from_another_process(name, kind);
    while !reader.is_finished() && started.elapsed() < Duration::from_secs(10) {
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, 1) };
    }
    if reader.is_finished() { reader.join().unwrap() } else { "(reader still waiting)".into() }
}

const KINDS: [&str; 4] = ["public.utf8-plain-text", "public.utf16-external-plain-text", "public.utf16-plain-text", "NSStringPboardType"];

fn main() {
    let text = "Dictated – mit Umlauten äöü";
    for kind in KINDS {
        // Plain data, as Murmela wrote it before the receipt.
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        let item = NSPasteboardItem::new();
        item.setString_forType(&NSString::from_str(text), &NSString::from_str("public.utf8-plain-text"));
        pasteboard.clearContents();
        pasteboard.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(item)]));
        println!("[probe] plain   {kind}: {:?}", read(&pasteboard.name().to_string(), kind));
        let _: () = unsafe { objc2::msg_send![&pasteboard, releaseGlobally] };

        // The promise, for every text type the receipt offers.
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        let receipt = Receipt::new(text);
        let provider = ReceiptProvider::new(receipt.clone());
        let item = NSPasteboardItem::new();
        let promised: Vec<_> = murmela_lib::insertion::paste_receipt::PROMISED_TYPES.iter().map(|t| NSString::from_str(t)).collect();
        assert!(item.setDataProvider_forTypes(ProtocolObject::from_ref(&*provider), &NSArray::from_retained_slice(&promised)));
        pasteboard.clearContents();
        pasteboard.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(item)]));
        let started = Instant::now();
        let got = read(&pasteboard.name().to_string(), kind);
        println!("[probe] promise {kind}: {got:?}; receipt {:?}", receipt.read_at().map(|at| at.saturating_duration_since(started).as_millis()));
        let _: () = unsafe { objc2::msg_send![&pasteboard, releaseGlobally] };
    }
}
