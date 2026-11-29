//! Gamepads that Windows does not list through XInput, read straight from
//! HID (`VICTORY_HID_PAD`, on by default; `0` leaves XInput as the only
//! source). The pads meant are a family of HID gamepads with a touch surface
//! and motion sensors, over USB or Bluetooth; they are recognised by vendor
//! and product id ([`VENDOR`], [`PRODUCTS`]).
//!
//! Ported from trustno1-coder/VIctory-NVIDIA 025abd3 (by Blitzball996),
//! reworked: neutral names, our own stick mapping; the rumble output below
//! is written here.
//!
//! How it works: a scan thread lists the HID devices every [`SCAN`] and
//! opens the supported ones; each open pad has a reader thread that keeps the
//! latest parsed report. The title's input thread only copies those latest
//! states under a short lock, so it never waits for a device. XInput has
//! priority: HID pads are asked for only while no XInput slot answers, since
//! a remapper can show the same physical pad through both.
//!
//! Output: only rumble (`VICTORY_HID_RUMBLE`), no lights and no trigger
//! effects. The title's motor request (`rumble`) is only stored for the pad;
//! the pad's reader thread sends it (at most every [`MIN_GAP`], when it
//! changed, and again every [`REFRESH`] while a motor runs, since the pad
//! stops by itself when it hears nothing). Nothing on the title's thread
//! touches a device.
//!
//! The report layouts (the common 47-byte block with its valid-flag bytes
//! and the two motor bytes; report 0x02 over USB; 0x31 with a sequence
//! byte, a tag byte and a trailing CRC-32 over Bluetooth) are public
//! knowledge, written down by the Linux kernel's `hid-playstation` driver
//! (GPL-2.0, Roderick Colenbrander) and by SDL's HIDAPI driver for these
//! pads (zlib). The code here is our own, written from those layouts;
//! nothing is copied. See THIRD_PARTY_NOTICES.md.

use super::{
    A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};

/// The vendor id of the supported pads.
#[cfg(windows)]
const VENDOR: u16 = 0x054C;
/// Their product ids: the standard model and the one with extra controls.
#[cfg(windows)]
const PRODUCTS: [u16; 2] = [0x0CE6, 0x0DF2];

/// Whether HID pads are read at all.
#[cfg(windows)]
pub(super) fn enabled() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        // Gamepads that XInput does not list are read from HID (USB or
        // Bluetooth) in the slots XInput leaves empty (`VICTORY_HID_PAD`, on
        // unless `0`, read once; `0`: XInput only). It adds a device and
        // changes nothing for XInput pads.
        std::env::var_os("VICTORY_HID_PAD").is_none_or(|v| v != "0")
    });
    *ON
}

/// The D-pad hat (low nibble of the first button byte): 0 up, clockwise in
/// eighths, 8 and above centred.
fn hat(value: u8) -> u32 {
    match value & 0xF {
        0 => UP,
        1 => UP | RIGHT,
        2 => RIGHT,
        3 => RIGHT | DOWN,
        4 => DOWN,
        5 => DOWN | LEFT,
        6 => LEFT,
        7 => LEFT | UP,
        _ => 0,
    }
}

/// Button bits: byte of the three button bytes, mask, our button. The pad's
/// home and microphone buttons have no counterpart.
const BUTTONS: [(usize, u8, u32); 11] = [
    (0, 0x10, X), // west face button
    (0, 0x20, A), // south
    (0, 0x40, B), // east
    (0, 0x80, Y), // north
    (1, 0x01, LEFT_SHOULDER),
    (1, 0x02, RIGHT_SHOULDER),
    (1, 0x10, VIEW),  // the small left button
    (1, 0x20, MENU),  // the small right button
    (1, 0x40, LEFT_STICK),
    (1, 0x80, RIGHT_STICK),
    (2, 0x02, VIEW), // press on the touch surface
];

/// A stick byte as -1 to 1 with 128 at rest, exactly 0 there and exactly
/// -1 and 1 at the ends (raw, like our XInput reading: titles apply their
/// own dead zone). The pad counts down as positive; callers flip that.
fn axis(value: u8) -> f32 {
    let from_rest = f32::from(value) - 128.0;
    if from_rest < 0.0 {
        from_rest / 128.0
    } else {
        from_rest / 127.0
    }
}

/// The pad in one input report, `None` for a report of another kind or one
/// that is too short. `bluetooth`: the full report there is 0x31, one byte
/// further in than over USB, and 0x01 is the short report the pad sends
/// before it was asked for the full one.
pub(super) fn parse(report: &[u8], bluetooth: bool) -> Option<PadState> {
    // Offsets of the sticks (LX LY RX RY), the triggers (L2 R2) and the
    // three button bytes.
    let (sticks, triggers, buttons) = match (report.first()?, bluetooth) {
        (0x01, false) => (1, 5, 8),
        (0x31, true) => (2, 6, 9),
        (0x01, true) => (1, 8, 5),
        _ => return None,
    };
    if report.len() < sticks + 4 || report.len() < triggers + 2 || report.len() < buttons + 3 {
        return None;
    }
    let bytes = &report[buttons..buttons + 3];
    Some(PadState {
        buttons: BUTTONS
            .iter()
            .filter(|&&(byte, mask, _)| bytes[byte] & mask != 0)
            .fold(hat(bytes[0]), |all, &(_, _, bit)| all | bit),
        left_trigger: f32::from(report[triggers]) / 255.0,
        right_trigger: f32::from(report[triggers + 1]) / 255.0,
        left_x: axis(report[sticks]),
        left_y: -axis(report[sticks + 1]),
        right_x: axis(report[sticks + 2]),
        right_y: -axis(report[sticks + 3]),
    })
}

/// The Bluetooth address in a pairing feature report (id 0x09, the address
/// at 1..7 over both transports), `None` when it is too short or all zeros.
/// It tells one pad seen over USB and over Bluetooth from two pads.
fn address(pairing: &[u8]) -> Option<[u8; 6]> {
    let address: [u8; 6] = pairing.get(1..7)?.try_into().ok()?;
    (address != [0; 6]).then_some(address)
}

/// The slots for this poll: XInput's, and where `enabled` and no XInput slot
/// answers, the HID pads (asked for only then) in the free slots. A HID pad
/// keeps its slot while it stays connected: `assigned` holds each slot's
/// owner (a connection id) between calls.
pub(super) fn slots(
    enabled: bool,
    mut xinput: [Option<PadState>; super::PADS],
    assigned: &mut [Option<u64>; super::PADS],
    hid: impl FnOnce() -> Vec<(u64, PadState)>,
) -> [Option<PadState>; super::PADS] {
    if !enabled || xinput.iter().any(Option::is_some) {
        assigned.fill(None);
        return xinput;
    }
    let pads = hid();
    for (slot, owner) in xinput.iter_mut().zip(assigned.iter_mut()) {
        match pads.iter().find(|(id, _)| Some(*id) == *owner) {
            Some((_, state)) => *slot = Some(*state),
            None => *owner = None,
        }
    }
    for (id, state) in pads {
        if assigned.contains(&Some(id)) {
            continue;
        }
        let Some(slot) = xinput.iter().position(Option::is_none) else {
            break;
        };
        xinput[slot] = Some(state);
        assigned[slot] = Some(id);
    }
    xinput
}

/// Whether the rumble output is sent at all.
#[cfg(windows)]
fn rumble_enabled() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        // Rumble for the HID pads: the title's motor levels are sent to the
        // pad as output reports from the pad's reader thread, over USB and
        // Bluetooth (`VICTORY_HID_RUMBLE`, on unless `0`, read once; `0`:
        // the pads do not vibrate). Reading the pad is not affected.
        std::env::var_os("VICTORY_HID_RUMBLE").is_none_or(|v| v != "0")
    });
    *ON
}

/// The two motors as the pad takes them: 0 off to 255. The title's levels
/// arrive as 16-bit speeds (XInput's scale) and keep their high byte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) struct Motors {
    /// The large, low-frequency motor (left).
    low: u8,
    /// The small, high-frequency motor (right).
    high: u8,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Motors {
    pub(super) fn from_speeds(low: u16, high: u16) -> Motors {
        Motors {
            low: (low >> 8) as u8,
            high: (high >> 8) as u8,
        }
    }

    fn running(self) -> bool {
        self != Motors::default()
    }
}

/// The least time between two output reports to one pad.
#[cfg_attr(not(windows), allow(dead_code))]
const MIN_GAP: std::time::Duration = std::time::Duration::from_millis(10);
/// A running motor is asked again this often: the pad stops it after a
/// few seconds without news.
#[cfg_attr(not(windows), allow(dead_code))]
const REFRESH: std::time::Duration = std::time::Duration::from_secs(1);

/// What to do about the motors now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum Plan {
    /// Send a report now.
    Send,
    /// Nothing yet; look again after this long (or when the request changes).
    After(std::time::Duration),
    /// Nothing to send until the request changes.
    Idle,
}

/// The rate limit: `wanted` is the latest request, `last` the motors the
/// last report set and how long ago it was sent (`None` before any: the pad
/// starts quiet). A change goes out at once unless a report left less than
/// [`MIN_GAP`] ago; an unchanged running motor is refreshed after
/// [`REFRESH`]; stopped motors need nothing more.
#[cfg_attr(not(windows), allow(dead_code))]
fn plan(wanted: Motors, last: Option<(Motors, std::time::Duration)>) -> Plan {
    let Some((sent, ago)) = last else {
        return if wanted.running() {
            Plan::Send
        } else {
            Plan::Idle
        };
    };
    if wanted != sent {
        return match MIN_GAP.checked_sub(ago) {
            Some(left) if !left.is_zero() => Plan::After(left),
            _ => Plan::Send,
        };
    }
    if !wanted.running() {
        return Plan::Idle;
    }
    match REFRESH.checked_sub(ago) {
        Some(left) if !left.is_zero() => Plan::After(left),
        _ => Plan::Send,
    }
}

/// Whether the pad's firmware has the improved rumble emulation (its own
/// valid-flag bit and full-range motor bytes; older firmware takes the
/// compatibility bit and halved bytes). `firmware` is the firmware
/// information feature report (id 0x20) with its id byte, when it could be
/// read: the version is the little-endian word at 44, and 0 (as over
/// Bluetooth on some pads) counts as updated. The pro model always has it.
#[cfg_attr(not(windows), allow(dead_code))]
fn enhanced_rumble(product: u16, firmware: Option<&[u8]>) -> bool {
    if product == 0x0DF2 {
        return true;
    }
    let Some(version) = firmware.and_then(|report| report.get(44..46)) else {
        return false;
    };
    let version = u16::from_le_bytes([version[0], version[1]]);
    version == 0 || version >= 0x0224
}

/// The CRC-32 (reflected, polynomial 0xEDB88320, initial value and final xor
/// all ones) of `seed` followed by `data`. Bluetooth output reports carry
/// it with the seed byte 0xA2 in front of the report.
#[cfg_attr(not(windows), allow(dead_code))]
fn crc32(seed: u8, data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in std::iter::once(&seed).chain(data) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// Valid-flag bits of the common output block: byte 0 `COMPAT` (the
/// compatibility rumble emulation) and `HAPTICS` (rumble, not the audio
/// haptics, drives the motors); byte 38 `IMPROVED` (the improved emulation).
const FLAG0_COMPAT: u8 = 0x01;
const FLAG0_HAPTICS: u8 = 0x02;
const FLAG2_IMPROVED: u8 = 0x04;
/// Where the common block's valid-flag byte 2 sits.
const FLAG2: usize = 38;
/// The common block, in both reports: valid flags 0 and 1, the two motors,
/// 35 bytes of audio, mute light, trigger effects and the like, valid
/// flag 2, and 8 bytes of lights.
const COMMON: usize = 47;

/// The common block asking for the given motors and nothing else (no valid
/// bit for lights, audio or trigger effects, so those stay as they are).
#[cfg_attr(not(windows), allow(dead_code))]
fn common(motors: Motors, enhanced: bool) -> [u8; COMMON] {
    let mut block = [0; COMMON];
    block[0] = FLAG0_HAPTICS;
    if enhanced {
        block[FLAG2] = FLAG2_IMPROVED;
        block[2] = motors.high;
        block[3] = motors.low;
    } else {
        block[0] |= FLAG0_COMPAT;
        // The older emulation runs stronger; halved it feels like the
        // console's.
        block[2] = motors.high >> 1;
        block[3] = motors.low >> 1;
    }
    block
}

/// The USB output report: id 0x02 and the common block, 48 bytes.
#[cfg_attr(not(windows), allow(dead_code))]
fn usb_report(motors: Motors, enhanced: bool) -> [u8; 1 + COMMON] {
    let mut report = [0; 1 + COMMON];
    report[0] = 0x02;
    report[1..].copy_from_slice(&common(motors, enhanced));
    report
}

/// The Bluetooth output report: id 0x31, the sequence number (it counts up
/// to 15 and wraps; `sequence`'s low nibble) in the high nibble of byte 1,
/// the tag 0x10 in byte 2, the common block from byte 3, zeros, and in the
/// last four bytes the little-endian CRC-32 of the first 74 with the seed
/// byte 0xA2; 78 bytes.
#[cfg_attr(not(windows), allow(dead_code))]
fn bluetooth_report(motors: Motors, enhanced: bool, sequence: u8) -> [u8; 78] {
    let mut report = [0; 78];
    report[0] = 0x31;
    report[1] = sequence << 4;
    report[2] = 0x10;
    report[3..3 + COMMON].copy_from_slice(&common(motors, enhanced));
    let crc = crc32(0xA2, &report[..74]);
    report[74..].copy_from_slice(&crc.to_le_bytes());
    report
}

#[cfg(windows)]
pub(super) use host::{pads, rumble};

#[cfg(windows)]
mod host {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{LazyLock, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    };
    use windows_sys::Win32::Devices::HumanInterfaceDevice::{
        HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData,
        HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData, HidP_GetCaps,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, GetOverlappedResult, OVERLAPPED,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
    };

    use super::{
        Motors, PRODUCTS, PadState, Plan, VENDOR, address, bluetooth_report, enhanced_rumble,
        parse, plan, rumble_enabled, usb_report,
    };

    /// How often to look for newly connected pads.
    const SCAN: Duration = Duration::from_secs(2);

    /// A pad in full-report mode sends reports all the time; this long
    /// without one and we ask it whether it is still there. Over Bluetooth
    /// Windows can keep the device after the pad is switched off or out of
    /// range, and a read then waits for ever.
    const QUIET_MS: u32 = 500;

    /// A write to a pad that does not complete in this long is cancelled:
    /// the reader thread, the only one that writes, goes on reading.
    const WRITE_MS: u32 = 100;

    struct Pad {
        /// This connection's: a pad that reconnects gets a new one.
        id: u64,
        path: Vec<u16>,
        /// The pad's Bluetooth address, the same over USB and Bluetooth:
        /// one pad seen through both is opened once.
        address: Option<[u8; 6]>,
        /// `None` until the first report, and while the pad is silent.
        state: Option<PadState>,
        /// The latest motor request; the reader thread sends it.
        motors: Motors,
        /// Auto-reset event (a `HANDLE` as an integer) that tells the reader
        /// thread the request changed. Closed by the reader after the pad
        /// leaves the list, so it is valid whenever the list is locked.
        wake: usize,
    }

    /// The open pads, in the order they were found.
    static PADS: Mutex<Vec<Pad>> = Mutex::new(Vec::new());

    fn lock() -> std::sync::MutexGuard<'static, Vec<Pad>> {
        PADS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Paths found to be a pad that is already open over its other
    /// transport, with its address: not opened again on every scan while
    /// that pad stays open.
    static TWINS: Mutex<Vec<(Vec<u16>, [u8; 6])>> = Mutex::new(Vec::new());

    fn twins() -> std::sync::MutexGuard<'static, Vec<(Vec<u16>, [u8; 6])>> {
        TWINS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The open pads' latest states with their connection ids, oldest
    /// connection first, without the pads that are silent or yet to report.
    /// Never touches a device; the first call starts the scan thread.
    pub(in super::super) fn pads() -> Vec<(u64, PadState)> {
        static STARTED: LazyLock<()> = LazyLock::new(|| {
            let started = std::thread::Builder::new()
                .name("HID pad scan".into())
                .spawn(|| {
                    loop {
                        scan();
                        std::thread::sleep(SCAN);
                    }
                });
            if let Err(error) = started {
                tracing::warn!(%error, "could not start the HID pad scan");
            }
        });
        LazyLock::force(&STARTED);
        lock()
            .iter()
            .filter_map(|pad| Some((pad.id, pad.state?)))
            .collect()
    }

    /// The title's motor request for the pad with connection id `id`
    /// (XInput's 16-bit speeds). It is stored and the reader thread told;
    /// no device is touched here, so this is safe on the title's thread. A
    /// pad that is gone, or `VICTORY_HID_RUMBLE=0`, ignores it.
    pub(in super::super) fn rumble(id: u64, low: u16, high: u16) {
        if !rumble_enabled() {
            return;
        }
        let motors = Motors::from_speeds(low, high);
        if let Some(pad) = lock().iter_mut().find(|pad| pad.id == id)
            && pad.motors != motors
        {
            pad.motors = motors;
            // SAFETY: the event is open while the pad is in the list.
            unsafe { SetEvent(pad.wake as HANDLE) };
        }
    }

    /// Windows sizes each report buffer for its top-level HID collection.
    struct Reports {
        input: Vec<u8>,
        feature: Vec<u8>,
        /// The output report length; 0: the pad takes none.
        output: usize,
        product: u16,
    }

    impl Reports {
        fn for_device(handle: HANDLE) -> Option<Self> {
            let mut data = 0;
            // SAFETY: the device is open and the output is writable.
            if !unsafe { HidD_GetPreparsedData(handle, &mut data) } {
                return None;
            }
            let mut caps = HIDP_CAPS::default();
            // SAFETY: `data` was obtained above and is released after its last use.
            let status = unsafe { HidP_GetCaps(data, &mut caps) };
            // SAFETY: as above; not used again.
            unsafe { HidD_FreePreparsedData(data) };
            if status != HIDP_STATUS_SUCCESS
                || caps.InputReportByteLength == 0
                || caps.FeatureReportByteLength == 0
            {
                return None;
            }
            Some(Self {
                input: vec![0; usize::from(caps.InputReportByteLength)],
                feature: vec![0; usize::from(caps.FeatureReportByteLength)],
                output: usize::from(caps.OutputReportByteLength),
                product: 0,
            })
        }
    }

    /// Feature report `id` into `buffer`, `false` when the pad did not
    /// answer. A round trip to the pad, so over Bluetooth it also tells
    /// whether the pad is still there.
    fn feature(handle: HANDLE, id: u8, buffer: &mut [u8]) -> bool {
        buffer.fill(0);
        buffer[0] = id;
        // SAFETY: the buffer is as long as we say.
        unsafe { HidD_GetFeature(handle, buffer.as_mut_ptr().cast(), buffer.len() as u32) }
    }

    /// Asks for the calibration report (id 0x05): it switches a pad on
    /// Bluetooth to full reports, again after it reconnected; over USB it
    /// changes nothing. `false` when the pad did not answer.
    fn full_reports(handle: HANDLE, buffer: &mut [u8]) -> bool {
        feature(handle, 0x05, buffer)
    }

    /// Opens the pads not open yet, each with a reader thread.
    fn scan() {
        let paths = hid_paths();
        {
            let pads = lock();
            // A twin whose pad went away is opened again: over USB, say,
            // after the Bluetooth link dropped with the cable still in.
            twins().retain(|(path, address)| {
                paths.contains(path) && pads.iter().any(|pad| pad.address == Some(*address))
            });
        }
        for path in paths {
            // Cheap filter before opening anything: the vendor id is in the
            // path, as `vid_054c` (USB) or `vid&0002054c` (Bluetooth).
            let lower = String::from_utf16_lossy(&path).to_ascii_lowercase();
            if !lower.contains(&format!("{VENDOR:04x}")) {
                continue;
            }
            if lock().iter().any(|pad| pad.path == path)
                || twins().iter().any(|(twin, _)| *twin == path)
            {
                continue;
            }
            let Some((handle, mut reports)) = open(&path) else {
                continue;
            };
            let bluetooth = lower.contains("{00001124-");
            // A paired pad that is switched off can still be listed over
            // Bluetooth: it does not answer.
            if !full_reports(handle, &mut reports.feature) {
                tracing::debug!("HID pad listed but not answering");
                // SAFETY: just opened, nothing else has it.
                unsafe { CloseHandle(handle) };
                continue;
            }
            let address = if feature(handle, 0x09, &mut reports.feature) {
                address(&reports.feature)
            } else {
                None
            };
            // SAFETY: an unnamed auto-reset event; no security attributes.
            let wake = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
            if wake.is_null() {
                // SAFETY: just opened, nothing else has it.
                unsafe { CloseHandle(handle) };
                continue;
            }
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let id = {
                let mut pads = lock();
                let twin = address.is_some() && pads.iter().any(|pad| pad.address == address);
                (!twin).then(|| {
                    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                    pads.push(Pad {
                        id,
                        path: path.clone(),
                        address,
                        state: None,
                        motors: Motors::default(),
                        wake: wake as usize,
                    });
                    id
                })
            };
            let Some(id) = id else {
                tracing::info!(bluetooth, "HID pad already open over the other transport");
                if let Some(address) = address {
                    twins().push((path, address));
                }
                // SAFETY: just opened, nothing else has them.
                unsafe {
                    CloseHandle(wake);
                    CloseHandle(handle);
                }
                continue;
            };
            // The firmware decides how rumble is asked for (the report is
            // read after the pad's identity; a failure means the older way).
            let firmware = feature(handle, 0x20, &mut reports.feature).then(|| reports.feature.clone());
            let enhanced = enhanced_rumble(reports.product, firmware.as_deref());
            tracing::info!(bluetooth, enhanced, "HID pad connected");
            let raw = (handle as usize, wake as usize);
            if let Err(error) = std::thread::Builder::new()
                .name("HID pad reader".into())
                .spawn(move || {
                    read(raw.0 as HANDLE, raw.1 as HANDLE, id, (bluetooth, enhanced), reports);
                })
            {
                lock().retain(|pad| pad.id != id);
                // SAFETY: just opened, and no reader has them.
                unsafe {
                    CloseHandle(wake);
                    CloseHandle(handle);
                }
                tracing::warn!(%error, "could not start a HID pad reader");
            }
        }
    }

    /// Writes one output report, `false` when the pad did not take it. The
    /// handle is overlapped; a write that is still pending after
    /// [`WRITE_MS`] is cancelled, so a stuck pad costs this thread that
    /// long and nothing else. The buffer is padded with zeros to the
    /// length Windows wants for output reports.
    fn write(handle: HANDLE, event: HANDLE, report: &[u8], length: usize) -> bool {
        let mut buffer = report.to_vec();
        buffer.resize(length.max(report.len()), 0);
        // SAFETY: plain data; only the event is set.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event;
        // SAFETY: the buffer and `overlapped` outlive the write: a pending
        // one is waited for (after a cancel) before returning.
        let started = unsafe {
            WriteFile(
                handle,
                buffer.as_ptr(),
                buffer.len() as u32,
                std::ptr::null_mut(),
                &mut overlapped,
            )
        };
        // SAFETY: plain query.
        if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
            return false;
        }
        let mut done = 0;
        // SAFETY: the write started above (or finished: then this returns
        // its result at once).
        unsafe {
            if started == 0 && WaitForSingleObject(event, WRITE_MS) != WAIT_OBJECT_0 {
                CancelIoEx(handle, &overlapped);
            }
            GetOverlappedResult(handle, &overlapped, &mut done, 1) != 0
        }
    }

    /// Reads reports until the pad goes away, then forgets it. Also sends
    /// the motor request (see [`rumble`]) between reads: `link` is whether
    /// the pad is on Bluetooth and whether it has the improved rumble.
    fn read(handle: HANDLE, wake: HANDLE, id: u64, link: (bool, bool), mut reports: Reports) {
        let (bluetooth, enhanced) = link;
        let set = |state: Option<PadState>| {
            if let Some(pad) = lock().iter_mut().find(|pad| pad.id == id) {
                pad.state = state;
            }
        };
        // SAFETY: unnamed manual-reset events; no security attributes.
        let (event, write_event) = unsafe {
            (
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
            )
        };
        // The last report's motors and when it went out; the Bluetooth
        // sequence number.
        let mut sent: Option<(Motors, Instant)> = None;
        let mut sequence = 0u8;
        let why = 'pad: loop {
            if event.is_null() || write_event.is_null() {
                break 'pad "no event";
            }
            // SAFETY: plain data; only the event is set.
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event;
            let mut got = 0;
            // SAFETY: the buffer and `overlapped` outlive the read: every way
            // out below waits for it to end first.
            let started = unsafe {
                ReadFile(
                    handle,
                    reports.input.as_mut_ptr(),
                    reports.input.len() as u32,
                    std::ptr::null_mut(),
                    &mut overlapped,
                )
            };
            // SAFETY: plain query.
            if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                break 'pad "read failed";
            }
            // SAFETY: cancel the read and wait for it to end, so nothing
            // writes into the input buffer once we return.
            let cancel = |overlapped: &OVERLAPPED, got: &mut u32| unsafe {
                CancelIoEx(handle, overlapped);
                GetOverlappedResult(handle, overlapped, got, 1);
            };
            let mut quiet_at = Instant::now() + Duration::from_millis(u64::from(QUIET_MS));
            loop {
                let wanted = if reports.output == 0 {
                    Motors::default()
                } else {
                    lock()
                        .iter()
                        .find(|pad| pad.id == id)
                        .map_or_else(Motors::default, |pad| pad.motors)
                };
                let now = Instant::now();
                let until_quiet = quiet_at.saturating_duration_since(now);
                let wait = match plan(
                    wanted,
                    sent.map(|(motors, at)| (motors, now.saturating_duration_since(at))),
                ) {
                    Plan::Send => {
                        let report = if bluetooth {
                            let report = bluetooth_report(wanted, enhanced, sequence);
                            sequence = (sequence + 1) % 16;
                            report.to_vec()
                        } else {
                            usb_report(wanted, enhanced).to_vec()
                        };
                        if !write(handle, write_event, &report, reports.output) {
                            tracing::debug!(bluetooth, "HID pad rumble not written");
                        }
                        // Counted as sent either way: a pad that refuses is
                        // asked again at the refresh rate, not in a loop.
                        sent = Some((wanted, Instant::now()));
                        continue;
                    }
                    Plan::After(left) => left.min(until_quiet),
                    Plan::Idle => until_quiet,
                };
                // Whole milliseconds, rounded up: waking early would plan
                // the same wait again.
                let ms = wait.as_micros().div_ceil(1000) as u32;
                let events = [event, wake];
                // SAFETY: two open events.
                let woke = unsafe { WaitForMultipleObjects(2, events.as_ptr(), 0, ms) };
                if woke == WAIT_OBJECT_0 {
                    // SAFETY: the read started above and has completed.
                    if unsafe { GetOverlappedResult(handle, &overlapped, &mut got, 0) } == 0 {
                        break 'pad "read failed";
                    }
                    if got == 0 {
                        break 'pad "read nothing";
                    }
                    break;
                }
                if woke == WAIT_OBJECT_0 + 1 {
                    // The request changed: plan again.
                    continue;
                }
                if woke != WAIT_TIMEOUT {
                    cancel(&overlapped, &mut got);
                    break 'pad "read failed";
                }
                if Instant::now() < quiet_at {
                    continue;
                }
                quiet_at = Instant::now() + Duration::from_millis(u64::from(QUIET_MS));
                // Silent: whatever was held is not held any more, and the
                // pad may be gone without the read failing.
                set(None);
                if !full_reports(handle, &mut reports.feature) {
                    cancel(&overlapped, &mut got);
                    break 'pad "not answering";
                }
            }
            if let Some(state) = parse(&reports.input[..got as usize], bluetooth) {
                set(Some(state));
            }
        };
        tracing::info!(why, bluetooth, "HID pad disconnected");
        lock().retain(|pad| pad.id != id);
        // SAFETY: ours, and nothing uses them any more (the wake event was
        // last used under the list's lock, before the pad left it).
        unsafe {
            for open in [event, write_event, wake] {
                if !open.is_null() {
                    CloseHandle(open);
                }
            }
            CloseHandle(handle);
        }
    }

    /// The pad at `path` opened for reading, `None` when it is something else
    /// or cannot be opened.
    fn open(path: &[u16]) -> Option<(HANDLE, Reports)> {
        let mut name = path.to_vec();
        name.push(0);
        // SAFETY: a terminated path; no security attributes or template.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut attributes = HIDD_ATTRIBUTES {
            Size: size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        // SAFETY: an open device and room for its attributes.
        let ours = unsafe { HidD_GetAttributes(handle, &mut attributes) }
            && attributes.VendorID == VENDOR
            && PRODUCTS.contains(&attributes.ProductID);
        if ours && let Some(reports) = Reports::for_device(handle) {
            let product = attributes.ProductID;
            return Some((handle, Reports { product, ..reports }));
        }
        // SAFETY: just opened.
        unsafe { CloseHandle(handle) };
        None
    }

    /// The device paths of the HID devices present, without terminators.
    fn hid_paths() -> Vec<Vec<u16>> {
        let mut paths = Vec::new();
        // SAFETY: plain queries into buffers we own; the list is destroyed
        // before returning.
        unsafe {
            let mut guid = std::mem::zeroed();
            HidD_GetHidGuid(&mut guid);
            let set = SetupDiGetClassDevsW(
                &guid,
                std::ptr::null(),
                std::ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            );
            if set == INVALID_HANDLE_VALUE as isize {
                return paths;
            }
            for index in 0.. {
                let mut interface = SP_DEVICE_INTERFACE_DATA {
                    cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                    ..std::mem::zeroed()
                };
                if SetupDiEnumDeviceInterfaces(set, std::ptr::null(), &guid, index, &mut interface)
                    == 0
                {
                    break;
                }
                let mut size = 0;
                SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &interface,
                    std::ptr::null_mut(),
                    0,
                    &mut size,
                    std::ptr::null_mut(),
                );
                if size == 0 {
                    continue;
                }
                // u64s keep the detail's alignment.
                let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
                let detail = buffer
                    .as_mut_ptr()
                    .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
                (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &interface,
                    detail,
                    size,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ) == 0
                {
                    continue;
                }
                let start = std::ptr::addr_of!((*detail).DevicePath).cast::<u16>();
                let room = (size as usize
                    - std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath))
                    / 2;
                let wide = std::slice::from_raw_parts(start, room);
                let end = wide.iter().position(|&c| c == 0).unwrap_or(room);
                paths.push(wide[..end].to_vec());
            }
            SetupDiDestroyDeviceInfoList(set);
        }
        paths
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PADS: usize = super::super::PADS;

    fn pressing(buttons: u32) -> PadState {
        PadState {
            buttons,
            ..PadState::default()
        }
    }

    fn usb(sticks: [u8; 4], triggers: [u8; 2], buttons: [u8; 3]) -> [u8; 64] {
        let mut report = [0u8; 64];
        report[0] = 0x01;
        report[1..5].copy_from_slice(&sticks);
        report[5..7].copy_from_slice(&triggers);
        report[8..11].copy_from_slice(&buttons);
        report
    }

    fn bluetooth(sticks: [u8; 4], triggers: [u8; 2], buttons: [u8; 3]) -> [u8; 78] {
        let mut report = [0u8; 78];
        report[0] = 0x31;
        report[2..6].copy_from_slice(&sticks);
        report[6..8].copy_from_slice(&triggers);
        report[9..12].copy_from_slice(&buttons);
        report
    }

    const REST: [u8; 4] = [128; 4];
    const CENTRED: u8 = 8;

    #[test]
    fn every_button_reads_on_both_transports() {
        for &(byte, mask, button) in &BUTTONS {
            let mut held = [CENTRED, 0, 0];
            held[byte] |= mask;
            let over_usb = parse(&usb(REST, [0; 2], held), false).unwrap();
            let over_bluetooth = parse(&bluetooth(REST, [0; 2], held), true).unwrap();
            assert_eq!(over_usb.buttons, button, "byte {byte} mask {mask:#x}");
            assert_eq!(over_bluetooth, over_usb);
        }
        // all at once, apart from the shared one
        let all = [0xF0 | CENTRED, 0xF3, 0x02];
        let pad = parse(&usb(REST, [0; 2], all), false).unwrap();
        assert_eq!(
            pad.buttons,
            X | A
                | B
                | Y
                | LEFT_SHOULDER
                | RIGHT_SHOULDER
                | VIEW
                | MENU
                | LEFT_STICK
                | RIGHT_STICK
        );
        // bits that mean nothing here
        let pad = parse(&usb(REST, [0; 2], [CENTRED, 0x0C, 0xFD]), false).unwrap();
        assert_eq!(pad.buttons, 0);
    }

    #[test]
    fn the_hat_reads_all_eight_directions_and_rest() {
        let expected = [
            UP,
            UP | RIGHT,
            RIGHT,
            RIGHT | DOWN,
            DOWN,
            DOWN | LEFT,
            LEFT,
            LEFT | UP,
        ];
        for (value, buttons) in (0u8..).zip(expected) {
            let report = usb(REST, [0; 2], [value, 0, 0]);
            assert_eq!(parse(&report, false).unwrap().buttons, buttons);
        }
        for value in 8..16 {
            let report = usb(REST, [0; 2], [value, 0, 0]);
            assert_eq!(parse(&report, false).unwrap().buttons, 0);
        }
        // the face buttons in the high nibble do not disturb the hat
        let report = usb(REST, [0; 2], [0x20 | 2, 0, 0]);
        assert_eq!(parse(&report, false).unwrap().buttons, A | RIGHT);
    }

    #[test]
    fn sticks_read_raw_with_exact_rest_and_ends() {
        // rest: no dead zone is applied, so exactly zero
        let pad = parse(&usb(REST, [0; 2], [CENTRED, 0, 0]), false).unwrap();
        assert_eq!(
            (pad.left_x, pad.left_y, pad.right_x, pad.right_y),
            (0.0, 0.0, 0.0, 0.0)
        );
        // left and up are the low bytes; up is positive for us
        let pad = parse(&usb([0, 0, 255, 255], [0; 2], [CENTRED, 0, 0]), false).unwrap();
        assert_eq!(
            (pad.left_x, pad.left_y, pad.right_x, pad.right_y),
            (-1.0, 1.0, 1.0, -1.0)
        );
        let pad = parse(&usb([255, 255, 0, 0], [0; 2], [CENTRED, 0, 0]), false).unwrap();
        assert_eq!(
            (pad.left_x, pad.left_y, pad.right_x, pad.right_y),
            (1.0, -1.0, -1.0, 1.0)
        );
        // every byte stays within range and rises monotonically
        let mut last = -2.0;
        for value in 0..=255u8 {
            let v = axis(value);
            assert!((-1.0..=1.0).contains(&v) && v > last);
            last = v;
        }
        // the Bluetooth report carries the same values one byte further in
        let pad = parse(&bluetooth([0, 255, 128, 64], [0; 2], [CENTRED, 0, 0]), true).unwrap();
        assert_eq!(
            (pad.left_x, pad.left_y, pad.right_x, pad.right_y),
            (-1.0, -1.0, 0.0, 0.5)
        );
    }

    #[test]
    fn triggers_read_zero_to_one() {
        let b = [CENTRED, 0, 0];
        let pad = parse(&usb(REST, [0, 255], b), false).unwrap();
        assert_eq!((pad.left_trigger, pad.right_trigger), (0.0, 1.0));
        let pad = parse(&usb(REST, [255, 0], b), false).unwrap();
        assert_eq!((pad.left_trigger, pad.right_trigger), (1.0, 0.0));
        let pad = parse(&bluetooth(REST, [51, 255], b), true).unwrap();
        assert_eq!((pad.left_trigger, pad.right_trigger), (0.2, 1.0));
    }

    #[test]
    fn the_short_bluetooth_report_reads_too() {
        let mut report = [0u8; 78];
        report[0] = 0x01;
        report[1..5].copy_from_slice(&[0, 255, 128, 128]);
        report[5] = 0x40 | 4; // east face button, hat down
        report[6] = 0x20; // small right button
        report[7] = 0x02; // touch surface press
        report[8] = 255; // left trigger
        report[9] = 0; // right trigger
        let pad = parse(&report, true).unwrap();
        assert_eq!(pad.buttons, B | DOWN | MENU | VIEW);
        assert_eq!(
            (pad.left_x, pad.left_y, pad.left_trigger, pad.right_trigger),
            (-1.0, -1.0, 1.0, 0.0)
        );
    }

    #[test]
    fn other_or_short_reports_are_not_pads() {
        let report = bluetooth(REST, [0; 2], [CENTRED, 0, 0]);
        // a Bluetooth report on a USB device, and the reverse
        assert_eq!(parse(&report, false), None);
        assert_eq!(parse(&[], false), None);
        assert_eq!(parse(&[0x01; 10], false), None);
        assert_eq!(parse(&[0x31; 11], true), None);
        assert_eq!(parse(&[0x02; 64], false), None);
        assert_eq!(parse(&[0x01; 7], true), None);
    }

    #[test]
    fn the_pairing_report_holds_the_address() {
        let mut pairing = [0u8; 20];
        pairing[0] = 0x09;
        pairing[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        assert_eq!(address(&pairing), Some([1, 2, 3, 4, 5, 6]));
        assert_eq!(address(&[0x09; 1]), None);
        assert_eq!(address(&[0x09, 0, 0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn xinput_comes_first_and_off_means_xinput_only() {
        let hid_pad = pressing(A);
        let xinput_pad = pressing(Y);
        let none = [None; PADS];
        let mut assigned = [None; PADS];

        // XInput answering anywhere: HID is not even asked
        let xinput = [None, None, Some(xinput_pad), None];
        let got = slots(true, xinput, &mut assigned, || panic!("HID not needed"));
        assert_eq!(got, xinput);
        // switched off: the same, with nothing to fill
        assert_eq!(slots(false, none, &mut assigned, || panic!("off")), none);
        // nothing from XInput: the HID pad takes the first slot
        let got = slots(true, none, &mut assigned, || vec![(1, hid_pad)]);
        assert_eq!(got, [Some(hid_pad), None, None, None]);
    }

    #[test]
    fn a_hid_pad_keeps_its_slot_through_another_pads_disconnect() {
        let (a, b, c) = (pressing(A), pressing(B), pressing(X));
        let none = [None; PADS];
        let mut assigned = [None; PADS];
        let got = slots(true, none, &mut assigned, || vec![(7, a), (8, b)]);
        assert_eq!(got, [Some(a), Some(b), None, None]);
        // the first goes away: the second stays in slot 1
        let got = slots(true, none, &mut assigned, || vec![(8, b)]);
        assert_eq!(got, [None, Some(b), None, None]);
        // a new connection takes the free slot, the old one stays
        let got = slots(true, none, &mut assigned, || vec![(8, b), (9, c)]);
        assert_eq!(got, [Some(c), Some(b), None, None]);
        // more pads than slots: the extra one waits
        let many = vec![(8, b), (9, c), (10, a), (11, a), (12, a)];
        let got = slots(true, none, &mut assigned, || many);
        assert_eq!(got.iter().flatten().count(), PADS);
        // XInput appearing releases every HID slot
        let xinput = [Some(a), None, None, None];
        slots(true, xinput, &mut assigned, || panic!("not needed"));
        assert_eq!(assigned, [None; PADS]);
    }

    fn motors(low: u8, high: u8) -> Motors {
        Motors { low, high }
    }

    #[test]
    fn the_crc_matches_the_standard_check_value() {
        // CRC-32 of "123456789" is 0xCBF43926: seed '1' then the rest.
        assert_eq!(crc32(b'1', b"23456789"), 0xCBF4_3926);
        assert_eq!(crc32(0, &[]), 0xD202_EF8D);
    }

    #[test]
    fn speeds_keep_their_high_byte() {
        assert_eq!(Motors::from_speeds(0xFFFF, 0), motors(255, 0));
        assert_eq!(Motors::from_speeds(0x8000, 0x4012), motors(0x80, 0x40));
        assert_eq!(Motors::from_speeds(0x00FF, 0), Motors::default());
    }

    #[test]
    fn the_usb_report_sets_the_motors_and_nothing_else() {
        let report = usb_report(motors(0x80, 0x40), true);
        assert_eq!(report.len(), 48);
        assert_eq!(report[0], 0x02);
        // valid flag 0: haptics select; flag 1: none; motors: right (high
        // frequency) then left (low); flag 2: improved emulation
        assert_eq!(&report[1..5], [0x02, 0x00, 0x40, 0x80]);
        assert_eq!(report[1 + 38], 0x04);
        let mut rest = report;
        rest[..5].fill(0);
        rest[1 + 38] = 0;
        assert!(rest.iter().all(|&b| b == 0), "no lights, audio or triggers");
        // older firmware: the compatibility bit, halved motor bytes
        let report = usb_report(motors(0xFF, 0x41), false);
        assert_eq!(&report[1..5], [0x03, 0x00, 0x20, 0x7F]);
        assert_eq!(report[1 + 38], 0);
        // stopping is a report too, with the same valid bits
        assert_eq!(&usb_report(Motors::default(), true)[1..5], [0x02, 0, 0, 0]);
    }

    #[test]
    fn the_bluetooth_report_has_a_sequence_a_tag_and_a_crc() {
        // Vectors computed independently (Python's zlib.crc32 over 0xA2
        // and the first 74 bytes, the layout written out by hand).
        let report = bluetooth_report(motors(0x80, 0x40), true, 3);
        assert_eq!(report.len(), 78);
        assert_eq!(&report[..8], [0x31, 0x30, 0x10, 0x02, 0x00, 0x40, 0x80, 0x00]);
        assert_eq!(report[3 + 38], 0x04);
        assert_eq!(report[74..], 0xA1CF_F317_u32.to_le_bytes());
        let report = bluetooth_report(motors(0xFF, 0x00), false, 15);
        assert_eq!(&report[..8], [0x31, 0xF0, 0x10, 0x03, 0x00, 0x00, 0x7F, 0x00]);
        assert_eq!(report[74..], 0xC6B7_DFDD_u32.to_le_bytes());
        let report = bluetooth_report(Motors::default(), true, 0);
        assert_eq!(report[74..], 0x97DD_F9E8_u32.to_le_bytes());
        // the sequence wraps in its nibble and the CRC follows the content
        let a = bluetooth_report(motors(1, 1), true, 16);
        let b = bluetooth_report(motors(1, 1), true, 0);
        assert_eq!(a, b);
        assert_ne!(
            bluetooth_report(motors(1, 1), true, 1)[74..],
            b[74..],
            "the sequence is covered"
        );
    }

    #[test]
    fn firmware_decides_the_rumble_flavour() {
        let report = |version: u16| {
            let mut r = [0u8; 64];
            r[0] = 0x20;
            r[44..46].copy_from_slice(&version.to_le_bytes());
            r
        };
        assert!(enhanced_rumble(0x0CE6, Some(&report(0x0224))));
        assert!(enhanced_rumble(0x0CE6, Some(&report(0x0300))));
        assert!(enhanced_rumble(0x0CE6, Some(&report(0))));
        assert!(!enhanced_rumble(0x0CE6, Some(&report(0x0215))));
        assert!(!enhanced_rumble(0x0CE6, Some(&[0x20; 10])));
        assert!(!enhanced_rumble(0x0CE6, None));
        // the pro model has it whatever the report says
        assert!(enhanced_rumble(0x0DF2, Some(&report(0x0100))));
        assert!(enhanced_rumble(0x0DF2, None));
    }

    #[test]
    fn rumble_is_sent_on_change_rate_limited_and_refreshed_while_running() {
        use std::time::Duration as D;
        let (off, weak, strong) = (Motors::default(), motors(0, 90), motors(200, 90));
        let ms = D::from_millis;
        // a quiet pad asked for nothing needs nothing; a request goes out
        assert_eq!(plan(off, None), Plan::Idle);
        assert_eq!(plan(weak, None), Plan::Send);
        // a change within the minimum gap waits out the rest of it
        assert_eq!(plan(strong, Some((weak, ms(4)))), Plan::After(ms(6)));
        assert_eq!(plan(strong, Some((weak, ms(10)))), Plan::Send);
        assert_eq!(plan(strong, Some((weak, ms(500)))), Plan::Send);
        // stopping is a change like any other
        assert_eq!(plan(off, Some((weak, ms(50)))), Plan::Send);
        assert_eq!(plan(off, Some((weak, ms(3)))), Plan::After(ms(7)));
        // unchanged and running: refreshed every second, not before
        assert_eq!(plan(weak, Some((weak, ms(0)))), Plan::After(ms(1000)));
        assert_eq!(plan(weak, Some((weak, ms(999)))), Plan::After(ms(1)));
        assert_eq!(plan(weak, Some((weak, ms(1000)))), Plan::Send);
        assert_eq!(plan(weak, Some((weak, ms(5000)))), Plan::Send);
        // unchanged and stopped: nothing, for ever
        assert_eq!(plan(off, Some((off, ms(60_000)))), Plan::Idle);
    }
}
