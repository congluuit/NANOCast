//! "Sound only on the TV": mutes the Mac's default output device while a cast sends sound.
//!
//! ScreenCaptureKit audio (`audio.rs`) is taken from the system mix before the device mute
//! is applied (checked on macOS 26: same level muted or not), so the TV keeps getting
//! everything that plays while the Mac's own speakers stay quiet. Same API as
//! `nanocast_win::speaker`; the id is the device UID, stable across restarts, so a mute left
//! behind by a crash can be undone on the next start.
//!
//! Plain CoreAudio HAL calls (`AudioObject*PropertyData`): the mute is set on the main
//! element when the device has one there, else on each channel that can be muted. Devices
//! with no mute at all (some HDMI / DisplayPort outputs) give an error and stay audible.

use std::ffi::c_void;
use std::ptr;

use anyhow::{bail, Result};
use objc2_core_foundation::{CFRetained, CFString};

type AudioObjectId = u32;
type OsStatus = i32;

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

const fn fourcc(s: &[u8; 4]) -> u32 {
    (s[0] as u32) << 24 | (s[1] as u32) << 16 | (s[2] as u32) << 8 | s[3] as u32
}

const SYSTEM_OBJECT: AudioObjectId = 1;
const DEFAULT_OUTPUT_DEVICE: u32 = fourcc(b"dOut");
const TRANSLATE_UID_TO_DEVICE: u32 = fourcc(b"uidd");
const DEVICE_UID: u32 = fourcc(b"uid ");
const MUTE: u32 = fourcc(b"mute");
const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const SCOPE_OUTPUT: u32 = fourcc(b"outp");
const ELEMENT_MAIN: u32 = 0;
/// Channels tried when the main element has no mute (stereo outputs).
const CHANNELS: [u32; 2] = [1, 2];
const UNKNOWN_DEVICE: AudioObjectId = 0;

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectHasProperty(id: AudioObjectId, address: *const Address) -> u8;
    fn AudioObjectIsPropertySettable(id: AudioObjectId, address: *const Address, settable: *mut u8) -> OsStatus;
    fn AudioObjectGetPropertyData(
        id: AudioObjectId,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        data_size: *mut u32,
        data: *mut c_void,
    ) -> OsStatus;
    fn AudioObjectSetPropertyData(
        id: AudioObjectId,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        data_size: u32,
        data: *const c_void,
    ) -> OsStatus;
}

/// Mutes the default output device. Returns its UID when this call muted it (give it to
/// [`unmute`] later), `None` when it was muted already (then there is nothing to undo).
pub fn mute_default() -> Result<Option<String>> {
    let device = default_output()?;
    let elements = mute_elements(device);
    if elements.is_empty() {
        bail!("the Mac's sound output ({}) cannot be muted", uid(device).unwrap_or_default());
    }
    if elements.iter().all(|&e| get_mute(device, e) == Some(true)) {
        return Ok(None);
    }
    let id = uid(device)?;
    for &e in &elements {
        set_mute(device, e, true)?;
    }
    log::info!("Mac speakers muted ({id})");
    Ok(Some(id))
}

/// Unmutes the device [`mute_default`] muted (also after the default device changed). A
/// device that is gone (unplugged headphones) is not an error.
pub fn unmute(id: &str) -> Result<()> {
    let device = device_by_uid(id);
    if device == UNKNOWN_DEVICE {
        log::info!("Mac speakers {id} gone, nothing to unmute");
        return Ok(());
    }
    for e in mute_elements(device) {
        set_mute(device, e, false)?;
    }
    log::info!("Mac speakers unmuted ({id})");
    Ok(())
}

fn default_output() -> Result<AudioObjectId> {
    let address = Address { selector: DEFAULT_OUTPUT_DEVICE, scope: SCOPE_GLOBAL, element: ELEMENT_MAIN };
    let mut device: AudioObjectId = UNKNOWN_DEVICE;
    let mut size = std::mem::size_of::<AudioObjectId>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(SYSTEM_OBJECT, &address, 0, ptr::null(), &mut size, (&mut device as *mut AudioObjectId).cast())
    };
    if status != 0 || device == UNKNOWN_DEVICE {
        bail!("no default sound output ({status})");
    }
    Ok(device)
}

fn uid(device: AudioObjectId) -> Result<String> {
    let address = Address { selector: DEVICE_UID, scope: SCOPE_GLOBAL, element: ELEMENT_MAIN };
    let mut value: *const CFString = ptr::null();
    let mut size = std::mem::size_of::<*const CFString>() as u32;
    let status =
        unsafe { AudioObjectGetPropertyData(device, &address, 0, ptr::null(), &mut size, (&mut value as *mut *const CFString).cast()) };
    let Some(value) = ptr::NonNull::new(value as *mut CFString).filter(|_| status == 0) else {
        bail!("sound output UID ({status})");
    };
    // The HAL hands out a +1 reference (Copy rule).
    let value = unsafe { CFRetained::from_raw(value) };
    Ok(value.to_string())
}

fn device_by_uid(id: &str) -> AudioObjectId {
    let address = Address { selector: TRANSLATE_UID_TO_DEVICE, scope: SCOPE_GLOBAL, element: ELEMENT_MAIN };
    let text = CFString::from_str(id);
    let qualifier: *const CFString = &*text;
    let mut device: AudioObjectId = UNKNOWN_DEVICE;
    let mut size = std::mem::size_of::<AudioObjectId>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &address,
            std::mem::size_of::<*const CFString>() as u32,
            (&qualifier as *const *const CFString).cast(),
            &mut size,
            (&mut device as *mut AudioObjectId).cast(),
        )
    };
    if status != 0 {
        UNKNOWN_DEVICE
    } else {
        device
    }
}

/// Where this device's output can be muted: the main element, else each channel.
fn mute_elements(device: AudioObjectId) -> Vec<u32> {
    if settable(device, ELEMENT_MAIN) {
        return vec![ELEMENT_MAIN];
    }
    CHANNELS.into_iter().filter(|&e| settable(device, e)).collect()
}

fn settable(device: AudioObjectId, element: u32) -> bool {
    let address = Address { selector: MUTE, scope: SCOPE_OUTPUT, element };
    let mut ok = 0u8;
    unsafe { AudioObjectHasProperty(device, &address) != 0 && AudioObjectIsPropertySettable(device, &address, &mut ok) == 0 && ok != 0 }
}

fn get_mute(device: AudioObjectId, element: u32) -> Option<bool> {
    let address = Address { selector: MUTE, scope: SCOPE_OUTPUT, element };
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe { AudioObjectGetPropertyData(device, &address, 0, ptr::null(), &mut size, (&mut value as *mut u32).cast()) };
    (status == 0).then_some(value != 0)
}

fn set_mute(device: AudioObjectId, element: u32, on: bool) -> Result<()> {
    let address = Address { selector: MUTE, scope: SCOPE_OUTPUT, element };
    let value = u32::from(on);
    let status = unsafe {
        AudioObjectSetPropertyData(device, &address, 0, ptr::null(), std::mem::size_of::<u32>() as u32, (&value as *const u32).cast())
    };
    if status != 0 {
        bail!("{} Mac speakers ({status})", if on { "muting" } else { "unmuting" });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors() {
        assert_eq!(DEFAULT_OUTPUT_DEVICE, 0x644F_7574);
        assert_eq!(MUTE, 0x6D75_7465);
        assert_eq!(SCOPE_OUTPUT, 0x6F75_7470);
    }

    /// Mutes and unmutes the real default output: run by hand (`--ignored`).
    #[test]
    #[ignore]
    fn mute_round_trip() {
        let id = mute_default().unwrap();
        if let Some(id) = &id {
            assert_eq!(get_mute(default_output().unwrap(), mute_elements(default_output().unwrap())[0]), Some(true));
            unmute(id).unwrap();
        }
        let device = default_output().unwrap();
        println!("{} elements {:?} muted {:?}", uid(device).unwrap(), mute_elements(device), get_mute(device, mute_elements(device)[0]));
    }
}
