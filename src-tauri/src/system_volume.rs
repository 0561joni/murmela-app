//! Ducks the Mac's output volume while dictating, then restores it.

use std::process::Command;
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

const DUCK_FACTOR: f32 = 0.30;

#[derive(Debug, Clone)]
pub struct VolumeSnapshot {
    volume: f32,
    muted: bool,
    /// The output device that was ducked, so a switch during the dictation
    /// (headphones plugged in) restores the right one. None: set through
    /// AppleScript, which only knows the current device.
    device: Option<u32>,
}

enum VolumeJob {
    Duck,
    Restore,
    Flush(SyncSender<()>),
}

/// Ducks and restores on its own thread, in order, so neither step delays
/// opening the microphone or delivering the text. CoreAudio first (about a
/// millisecond); `osascript` (about 140 ms per run) only if CoreAudio refuses.
pub struct VolumeDucker {
    jobs: Mutex<Sender<VolumeJob>>,
}

impl VolumeDucker {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<VolumeJob>();
        std::thread::Builder::new()
            .name("murmela-volume".into())
            .spawn(move || {
                let mut snapshot: Option<VolumeSnapshot> = None;
                for job in rx {
                    match job {
                        VolumeJob::Duck if snapshot.is_none() => {
                            match duck_to_30_percent_of_current() {
                                Ok(taken) => snapshot = taken,
                                Err(error) => eprintln!("[volume] ducking failed: {error:?}"),
                            }
                        }
                        VolumeJob::Duck => {}
                        VolumeJob::Restore => {
                            if let Some(taken) = snapshot.take() {
                                if let Err(error) = restore(taken) {
                                    eprintln!("[volume] restore failed: {error:?}");
                                }
                            }
                        }
                        VolumeJob::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .expect("volume thread");
        Self {
            jobs: Mutex::new(tx),
        }
    }

    fn send(&self, job: VolumeJob) {
        if let Ok(jobs) = self.jobs.lock() {
            let _ = jobs.send(job);
        }
    }

    pub fn duck(&self) {
        self.send(VolumeJob::Duck);
    }

    pub fn restore(&self) {
        self.send(VolumeJob::Restore);
    }

    /// Waits until queued ducks and restores have run (used when quitting).
    pub fn flush(&self, timeout: Duration) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(VolumeJob::Flush(tx));
        let _ = rx.recv_timeout(timeout);
    }
}

impl Default for VolumeDucker {
    fn default() -> Self {
        Self::new()
    }
}

/// Lowers the output volume to 30% of its current level while dictating.
/// Returns `None` when the output is muted or silent already.
fn duck_to_30_percent_of_current() -> Result<Option<VolumeSnapshot>> {
    match core_audio::duck(DUCK_FACTOR) {
        Ok(snapshot) => Ok(snapshot),
        Err(error) => {
            eprintln!("[volume] CoreAudio unavailable ({error:#}); using AppleScript");
            duck_with_osascript()
        }
    }
}

/// Reading and setting share one `osascript` run.
fn duck_with_osascript() -> Result<Option<VolumeSnapshot>> {
    let output = run_osascript(&[
        "set s to get volume settings",
        &format!(
            "if not output muted of s and output volume of s > 0 then set volume output volume (((output volume of s) * {DUCK_FACTOR}) as integer)"
        ),
        "return s",
    ])?;
    let snapshot = parse_volume_settings(&output)?;
    if snapshot.muted || snapshot.volume <= 0.0 {
        return Ok(None);
    }
    Ok(Some(snapshot))
}

fn restore(snapshot: VolumeSnapshot) -> Result<()> {
    if let Some(device) = snapshot.device {
        return core_audio::set_volume(device, snapshot.volume);
    }
    let volume_percent = (snapshot.volume.clamp(0.0, 1.0) * 100.0).round() as u8;
    run_osascript(&[
        &format!("set volume output volume {volume_percent}"),
        if snapshot.muted {
            "set volume with output muted"
        } else {
            "set volume without output muted"
        },
    ])?;
    Ok(())
}

fn run_osascript(lines: &[&str]) -> Result<String> {
    let mut command = Command::new("osascript");
    for line in lines {
        command.args(["-e", line]);
    }
    let output = command
        .output()
        .with_context(|| format!("failed to run osascript: {}", lines.join("; ")))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(anyhow!(
            "osascript failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn parse_volume_settings(output: &str) -> Result<VolumeSnapshot> {
    let mut volume = None;
    let mut muted = None;

    for part in output.split(',') {
        let part = part.trim();
        if let Some(raw) = part.strip_prefix("output volume:") {
            let parsed = raw
                .trim()
                .parse::<f32>()
                .context("failed to parse macOS output volume")?;
            volume = Some((parsed / 100.0).clamp(0.0, 1.0));
        } else if let Some(raw) = part.strip_prefix("output muted:") {
            let raw = raw.trim();
            muted = Some(match raw {
                "true" => true,
                "false" => false,
                _ => return Err(anyhow!("failed to parse macOS output mute state: {raw}")),
            });
        }
    }

    Ok(VolumeSnapshot {
        volume: volume.ok_or_else(|| anyhow!("macOS output volume missing"))?,
        muted: muted.ok_or_else(|| anyhow!("macOS output mute state missing"))?,
        device: None,
    })
}

/// The system output volume through CoreAudio, as the volume keys set it:
/// the device's virtual main volume (AudioToolbox's hardware service), which
/// also works for devices that only have per-channel volume controls.
mod core_audio {
    use std::ffi::c_void;

    use anyhow::{anyhow, Result};

    use super::VolumeSnapshot;

    #[repr(C)]
    struct PropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    const fn four_cc(code: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*code)
    }
    const SYSTEM_OBJECT: u32 = 1;
    const DEFAULT_OUTPUT_DEVICE: u32 = four_cc(b"dOut");
    const VIRTUAL_MAIN_VOLUME: u32 = four_cc(b"vmvc");
    const MUTE: u32 = four_cc(b"mute");
    const SCOPE_GLOBAL: u32 = four_cc(b"glob");
    const SCOPE_OUTPUT: u32 = four_cc(b"outp");
    const ELEMENT_MAIN: u32 = 0;

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            data_size: *mut u32,
            data: *mut c_void,
        ) -> i32;
    }
    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        fn AudioHardwareServiceGetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            data_size: *mut u32,
            data: *mut c_void,
        ) -> i32;
        fn AudioHardwareServiceSetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            data_size: u32,
            data: *const c_void,
        ) -> i32;
    }

    fn get<T: Default>(
        read: unsafe extern "C" fn(u32, *const PropertyAddress, u32, *const c_void, *mut u32, *mut c_void) -> i32,
        object: u32,
        selector: u32,
        scope: u32,
    ) -> Result<T> {
        let address = PropertyAddress { selector, scope, element: ELEMENT_MAIN };
        let mut value = T::default();
        let mut size = std::mem::size_of::<T>() as u32;
        let status = unsafe {
            read(object, &address, 0, std::ptr::null(), &mut size, &mut value as *mut T as *mut c_void)
        };
        if status != 0 {
            return Err(anyhow!("CoreAudio status {status} reading {selector:#x}"));
        }
        Ok(value)
    }

    fn default_output() -> Result<u32> {
        let device: u32 = get(AudioObjectGetPropertyData, SYSTEM_OBJECT, DEFAULT_OUTPUT_DEVICE, SCOPE_GLOBAL)?;
        if device == 0 {
            return Err(anyhow!("no default output device"));
        }
        Ok(device)
    }

    pub(super) fn set_volume(device: u32, volume: f32) -> Result<()> {
        let address = PropertyAddress {
            selector: VIRTUAL_MAIN_VOLUME,
            scope: SCOPE_OUTPUT,
            element: ELEMENT_MAIN,
        };
        let volume = volume.clamp(0.0, 1.0);
        let status = unsafe {
            AudioHardwareServiceSetPropertyData(
                device,
                &address,
                0,
                std::ptr::null(),
                std::mem::size_of::<f32>() as u32,
                &volume as *const f32 as *const c_void,
            )
        };
        if status != 0 {
            return Err(anyhow!("CoreAudio status {status} setting the volume"));
        }
        Ok(())
    }

    /// Ducks the current output device to `factor` of its volume. None when
    /// it is muted or silent already (nothing to restore).
    pub(super) fn duck(factor: f32) -> Result<Option<VolumeSnapshot>> {
        let device = default_output()?;
        let volume: f32 = get(AudioHardwareServiceGetPropertyData, device, VIRTUAL_MAIN_VOLUME, SCOPE_OUTPUT)?;
        // Devices without a mute control count as not muted.
        let muted = get::<u32>(AudioObjectGetPropertyData, device, MUTE, SCOPE_OUTPUT).unwrap_or(0) != 0;
        if muted || volume <= 0.0 {
            return Ok(None);
        }
        set_volume(device, volume * factor)?;
        Ok(Some(VolumeSnapshot {
            volume,
            muted,
            device: Some(device),
        }))
    }

    #[cfg(test)]
    pub(super) fn read_volume_for_test() -> Result<f32> {
        get(AudioHardwareServiceGetPropertyData, default_output()?, VIRTUAL_MAIN_VOLUME, SCOPE_OUTPUT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_volume_settings() {
        let parsed = parse_volume_settings(
            "output volume:72, input volume:50, alert volume:100, output muted:false",
        )
        .expect("settings should parse");

        assert!((parsed.volume - 0.72).abs() < f32::EPSILON);
        assert!(!parsed.muted);
    }

    /// Reads only; never changes the volume during a test run.
    #[test]
    fn core_audio_reads_the_output_volume() {
        // Machines without an output device (CI) have nothing to read.
        let read = core_audio::read_volume_for_test();
        eprintln!("output volume via CoreAudio: {read:?}");
        if let Ok(volume) = read {
            assert!((0.0..=1.0).contains(&volume), "{volume}");
        }
    }

    #[test]
    fn duck_factor_renders_as_an_applescript_number() {
        assert_eq!(format!("{DUCK_FACTOR}"), "0.3");
    }
}
