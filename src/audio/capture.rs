//! Captures what all programs play, with a process tap (macOS 14.2 and later).

use super::{
    packet::Packetizer,
    source::{Captured, to_captured},
};
use objc2::AnyThread;
use objc2_core_audio::{
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap,
    AudioHardwareDestroyAggregateDevice, AudioHardwareDestroyProcessTap,
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectPropertySelector, AudioObjectSetPropertyData, CATapDescription, CATapMuteBehavior,
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey,
    kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyDeviceIsRunningSomewhere,
    kAudioHardwareBadObjectError, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyTranslatePIDToProcessObject, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioSubTapUIDKey,
    kAudioTapPropertyFormat,
};
use objc2_core_audio_types::{AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp};
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use objc2_foundation::{NSArray, NSNumber, NSString, NSUUID};
use std::{
    ffi::{CStr, c_void},
    ptr::{self, NonNull},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::sync::mpsc;

/// frames per callback, 5 ms at 48 kHz
const BUFFER_SIZE: u32 = 240;
/// the callback is expected 200 times per second
const STALLED: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Error)]
#[error("{call} failed: {status}")]
pub(super) struct CaptureError {
    call: &'static str,
    status: i32,
}

fn check(call: &'static str, status: i32) -> Result<(), CaptureError> {
    match status {
        0 => Ok(()),
        status => Err(CaptureError { call, status }),
    }
}

/// used by the real-time thread
struct State {
    packetizer: Packetizer,
    packets: mpsc::Sender<Captured>,
    calls: Arc<AtomicU32>,
}

/// Other programs are inaudible on this device while this exists. The system
/// also ends that if this process dies.
pub(super) struct Capture {
    tap: AudioObjectID,
    device: AudioObjectID,
    callback: AudioDeviceIOProcID,
    state: *mut State,
    calls: Arc<AtomicU32>,
    rate: u32,
    seen: (u32, Instant),
}

impl Capture {
    /// Blocks until the audio system is set up, which takes a while.
    pub(super) fn start(
        packets: mpsc::Sender<Captured>,
        sequence: u32,
    ) -> Result<Self, CaptureError> {
        let mut capture = Self {
            tap: 0,
            device: 0,
            callback: None,
            state: ptr::null_mut(),
            calls: Arc::default(),
            rate: 0,
            seen: (0, Instant::now()),
        };
        // SAFETY: plain FFI calls with valid pointers. What was created before an
        // error is destroyed as `capture` is dropped.
        unsafe {
            // a microphone that this process plays would be muted and sent back
            let this = translate(
                kAudioHardwarePropertyTranslatePIDToProcessObject,
                &std::process::id(),
            )?;
            if this == 0 {
                return Err(CaptureError {
                    call: "AudioObjectGetPropertyData",
                    status: kAudioHardwareBadObjectError,
                });
            }
            let excluded = NSArray::from_retained_slice(&[NSNumber::new_u32(this)]);
            let description = CATapDescription::initStereoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &excluded,
            );
            description.setName(&NSString::from_str("Lan Mouse"));
            description.setPrivate(true);
            description.setMuteBehavior(CATapMuteBehavior::MutedWhenTapped);
            check(
                "AudioHardwareCreateProcessTap",
                AudioHardwareCreateProcessTap(Some(&description), &mut capture.tap),
            )?;
            capture.rate = tap_rate(capture.tap)?;

            let tap = dictionary(&[(
                kAudioSubTapUIDKey,
                &CFString::from_str(&description.UUID().UUIDString().to_string()),
            )]);
            let device = dictionary(&[
                (
                    kAudioAggregateDeviceNameKey,
                    &CFString::from_str("Lan Mouse"),
                ),
                (
                    kAudioAggregateDeviceUIDKey,
                    &CFString::from_str(&NSUUID::new().UUIDString().to_string()),
                ),
                (kAudioAggregateDeviceIsPrivateKey, CFBoolean::new(true)),
                (
                    kAudioAggregateDeviceTapListKey,
                    &CFArray::from_objects(&[&*tap]),
                ),
            ]);
            check(
                "AudioHardwareCreateAggregateDevice",
                AudioHardwareCreateAggregateDevice(
                    device.as_opaque(),
                    NonNull::from(&mut capture.device),
                ),
            )?;
            // larger buffers work too, they only add delay
            let mut size = BUFFER_SIZE;
            let status = AudioObjectSetPropertyData(
                capture.device,
                NonNull::from(&mut address(kAudioDevicePropertyBufferFrameSize)),
                0,
                ptr::null(),
                size_of::<u32>() as u32,
                NonNull::from(&mut size).cast(),
            );
            if status != 0 {
                log::warn!("sound: unable to set the buffer size: {status}");
            }

            capture.state = Box::into_raw(Box::new(State {
                packetizer: Packetizer::new(capture.rate, sequence),
                packets,
                calls: capture.calls.clone(),
            }));
            check(
                "AudioDeviceCreateIOProcID",
                AudioDeviceCreateIOProcID(
                    capture.device,
                    Some(callback),
                    capture.state.cast(),
                    NonNull::from(&mut capture.callback),
                ),
            )?;
            check(
                "AudioDeviceStart",
                AudioDeviceStart(capture.device, capture.callback),
            )?;
        }
        Ok(capture)
    }

    /// False if sound stopped coming, e.g. after sleep, or if its format changed.
    pub(super) fn is_healthy(&mut self) -> bool {
        let calls = self.calls.load(Ordering::Relaxed);
        if calls != self.seen.0 {
            self.seen = (calls, Instant::now());
        }
        self.seen.1.elapsed() < STALLED && tap_rate(self.tap).is_ok_and(|rate| rate == self.rate)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: each object is destroyed once, if it was created. The state is
        // freed after its user, the callback.
        unsafe {
            if self.callback.is_some() {
                AudioDeviceStop(self.device, self.callback);
                AudioDeviceDestroyIOProcID(self.device, self.callback);
            }
            if self.device != 0 {
                AudioHardwareDestroyAggregateDevice(self.device);
            }
            if self.tap != 0 {
                AudioHardwareDestroyProcessTap(self.tap);
            }
            if !self.state.is_null() {
                drop(Box::from_raw(self.state));
            }
        }
    }
}

/// Runs on a real-time thread, so it must neither block nor allocate.
unsafe extern "C-unwind" fn callback(
    _device: AudioObjectID,
    _now: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    _input_time: NonNull<AudioTimeStamp>,
    _output: NonNull<AudioBufferList>,
    _output_time: NonNull<AudioTimeStamp>,
    state: *mut c_void,
) -> i32 {
    // SAFETY: the callback is destroyed before the state, and never runs twice at
    // once. The tap delivers one buffer of interleaved 32 bit floats.
    let (state, buffer) = unsafe { (&mut *state.cast::<State>(), input.as_ref().mBuffers[0]) };
    state.calls.fetch_add(1, Ordering::Relaxed);
    if buffer.mData.is_null() || buffer.mNumberChannels != 2 {
        return 0;
    }
    let samples = unsafe {
        std::slice::from_raw_parts(
            buffer.mData.cast::<f32>(),
            buffer.mDataByteSize as usize / size_of::<f32>(),
        )
    };
    let State {
        packetizer,
        packets,
        ..
    } = state;
    packetizer.packetize(samples, |data| {
        // better lose sound than delay it
        let _ = packets.try_send(to_captured(data));
    });
    0
}

/// whether any program is using the speakers or headphones of this device
pub(super) fn is_active() -> bool {
    property::<AudioObjectID>(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyDefaultOutputDevice,
    )
    .and_then(|device| property::<u32>(device, kAudioDevicePropertyDeviceIsRunningSomewhere))
    .is_ok_and(|running| running != 0)
}

fn tap_rate(tap: AudioObjectID) -> Result<u32, CaptureError> {
    let format: AudioStreamBasicDescription = property(tap, kAudioTapPropertyFormat)?;
    Ok(format.mSampleRate as u32)
}

fn address(selector: AudioObjectPropertySelector) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// `T` must be the type of the property.
pub(super) fn property<T: Copy>(
    object: AudioObjectID,
    selector: AudioObjectPropertySelector,
) -> Result<T, CaptureError> {
    qualified_property(object, selector, &())
}

/// The object that `from` identifies, 0 if there is none. `Q` must be the type
/// of the qualifier.
pub(super) fn translate<Q>(
    selector: AudioObjectPropertySelector,
    from: &Q,
) -> Result<AudioObjectID, CaptureError> {
    qualified_property(kAudioObjectSystemObject as AudioObjectID, selector, from)
}

fn qualified_property<Q, T: Copy>(
    object: AudioObjectID,
    selector: AudioObjectPropertySelector,
    qualifier: &Q,
) -> Result<T, CaptureError> {
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    let mut size = size_of::<T>() as u32;
    // SAFETY: at most `size` bytes are written to `value`, all of them on success
    unsafe {
        check(
            "AudioObjectGetPropertyData",
            AudioObjectGetPropertyData(
                object,
                NonNull::from(&mut address(selector)),
                size_of::<Q>() as u32,
                ptr::from_ref(qualifier).cast(),
                NonNull::from(&mut size),
                NonNull::from(&mut value).cast(),
            ),
        )?;
        Ok(value.assume_init())
    }
}

fn dictionary(entries: &[(&CStr, &CFType)]) -> CFRetained<CFDictionary<CFString, CFType>> {
    let keys: Vec<_> = entries
        .iter()
        .map(|(key, _)| CFString::from_str(key.to_str().expect("ascii")))
        .collect();
    let keys: Vec<&CFString> = keys.iter().map(|key| &**key).collect();
    let values: Vec<&CFType> = entries.iter().map(|(_, value)| *value).collect();
    CFDictionary::from_slices(&keys, &values)
}
