//! The virtual microphone that programs on this Mac listen to. It records what is
//! played on a second virtual device. `build-aux/macos-microphone.sh` builds the
//! driver for both.

use super::capture::{property, translate};
use cpal::traits::HostTrait;
use objc2_core_audio::{
    AudioObjectID, kAudioDevicePropertyDeviceIsRunningSomewhere,
    kAudioHardwarePropertyTranslateUIDToDevice,
};
use objc2_core_foundation::CFString;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

pub(super) const MICROPHONE: &str = "LanMouseMicrophone_UID";
const OUTPUT: &str = "LanMouseMicrophone_2_UID";
/// the first words are lost until a program that starts to listen is noticed
const INTERVAL: Duration = Duration::from_millis(100);

/// where to play what the microphone is to record
pub(super) fn output() -> Option<cpal::Device> {
    device(OUTPUT)
}

pub(super) fn device(uid: &str) -> Option<cpal::Device> {
    cpal::default_host().device_by_id(&cpal::DeviceId::new(cpal::HostId::CoreAudio, uid))
}

/// Tells whether any program is listening to the microphone.
pub(super) fn watch() -> io::Result<Arc<AtomicBool>> {
    let used = Arc::new(AtomicBool::new(false));
    let watched = used.clone();
    thread::Builder::new()
        .name("microphone".into())
        .spawn(move || {
            if object().is_none() {
                log::warn!("microphone unavailable: its driver is not installed");
            }
            while Arc::strong_count(&watched) > 1 {
                let used = object().is_some_and(|device| {
                    property::<u32>(device, kAudioDevicePropertyDeviceIsRunningSomewhere)
                        .is_ok_and(|running| running != 0)
                });
                if watched.swap(used, Ordering::Relaxed) != used {
                    log::info!("microphone {}in use", if used { "" } else { "no longer " });
                }
                thread::sleep(INTERVAL);
            }
        })?;
    Ok(used)
}

/// The device changes when the audio system restarts.
fn object() -> Option<AudioObjectID> {
    let uid = CFString::from_static_str(MICROPHONE);
    translate(kAudioHardwarePropertyTranslateUIDToDevice, &&*uid)
        .ok()
        .filter(|&device| device != 0)
}
