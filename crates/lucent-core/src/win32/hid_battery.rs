//! Vendor USB HID battery readers for wireless peripherals that Windows does not expose via Bluetooth
//! (2.4 GHz USB receivers and USB charging cables), complementing `bluetooth` and `hidpp`:
//! - MCHOSE G9 Pro / V9 Pro / S9 Pro / X9 headsets (`291D:385D`, 64-byte output/input report `0x55 0x65 0x01`).
//! - DriverCore `VID 0x373E` mice including Mambasnake M5 Ultra (`373E:0051` 2.4 GHz receiver, `373E:0050` USB cable)
//!   and compatible Nordic/PAW3950 OEM mice (65-byte feature report `0x00 0x00 0x00 0x02 0x02 0x00 0x83` on page `0xFFFF`).
//!
//! All queries are strictly read-only status requests; no device settings are ever modified.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDP_CAPS, HidD_FlushQueue, HidD_FreePreparsedData, HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData,
    HidD_GetProductString, HidD_SetFeature, HidP_GetCaps, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::PCWSTR;

use super::hidpp::HidBattery;

// MCHOSE G9 Pro / V9 Pro / S9 Pro / X9 (C-Media 2.4 GHz dongle & USB cable).
const MCHOSE_VID: u16 = 0x291D;
const MCHOSE_V9_PID: u16 = 0x385D;
const MCHOSE_REPORT_ID: u8 = 0x55;
const MCHOSE_CMD_BATTERY: u8 = 0x65;
const MCHOSE_HEADSET_OFF: u8 = 0x0A;
const MCHOSE_STATUS_OFF: u8 = 0x1A;
const MCHOSE_LEN: usize = 64;
const MCHOSE_BATTERY_PAGE: u16 = 0xFF90;
const MCHOSE_REPLY_TIMEOUT: Duration = Duration::from_millis(1000);
const MCHOSE_GRACE: Duration = Duration::from_secs(300);

// DriverCore (VID 0x373E): Mambasnake M5 Ultra (0051 2.4 GHz / 0050 wired) and sibling mice.
const DRIVERCORE_VID: u16 = 0x373E;
const M5_ULTRA_WIRED_PID: u16 = 0x0050;
const M5_ULTRA_DONGLE_PID: u16 = 0x0051;
const DRIVERCORE_PAGE: u16 = 0xFFFF;
const DRIVERCORE_FEAT_LEN: u16 = 65;
const DRIVERCORE_QUERY: [u8; 7] = [0x00, 0x00, 0x00, 0x02, 0x02, 0x00, 0x83];
const DRIVERCORE_GRACE: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub struct ExtraBattery {
    pub info: HidBattery,
    /// True when the value comes from the short-term cache while the wireless device is momentarily asleep/unresponsive.
    pub cached: bool,
}

struct Owned<T: Copy>(T, fn(T));
impl<T: Copy> Drop for Owned<T> {
    fn drop(&mut self) {
        (self.1)(self.0)
    }
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Debug, Clone)]
struct HidCollection {
    path: Vec<u16>,
    vid: u16,
    pid: u16,
    usage_page: u16,
    usage: u16,
    input_len: u16,
    output_len: u16,
    feature_len: u16,
    product: String,
}

/// Extracts `(vid, pid)` from a Windows HID device interface path (`\\?\hid#vid_291d&pid_385d...`).
pub fn parse_vid_pid(path: &str) -> Option<(u16, u16)> {
    let lower = path.to_ascii_lowercase();
    let hex4 = |prefix: &str| -> Option<u16> {
        let start = lower.find(prefix)? + prefix.len();
        u16::from_str_radix(lower.get(start..start + 4)?, 16).ok()
    };
    Some((hex4("vid_")?, hex4("pid_")?))
}

fn product_string(h: HANDLE) -> String {
    let mut buf = [0u16; 128];
    let ok = unsafe { HidD_GetProductString(h, buf.as_mut_ptr() as *mut _, (buf.len() * 2) as u32) };
    if !ok {
        return String::new();
    }
    super::from_wide(&buf).trim().to_string()
}

/// Enumerates present HID collections matching any of the target vendor IDs.
fn enumerate_collections(vids: &[u16]) -> Vec<HidCollection> {
    let mut out = Vec::new();
    unsafe {
        let guid = HidD_GetHidGuid();
        let Ok(set) = SetupDiGetClassDevsW(Some(&guid), PCWSTR::null(), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE) else {
            return out;
        };
        let _set = Owned(set, |s: HDEVINFO| {
            let _ = SetupDiDestroyDeviceInfoList(s);
        });
        for index in 0..512u32 {
            let mut iface = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(set, None, &guid, index, &mut iface).is_err() {
                break;
            }
            let mut required = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(set, &iface, None, 0, Some(&mut required), None);
            if required == 0 {
                continue;
            }
            let mut storage = vec![0u32; (required as usize).div_ceil(4)];
            let detail = storage.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set, &iface, Some(detail), required, None, None).is_err() {
                continue;
            }
            let p = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
            let len = (0..).take_while(|&i| *p.add(i) != 0).count();
            let path: Vec<u16> = std::slice::from_raw_parts(p, len + 1).to_vec();
            let path_str = String::from_utf16_lossy(&path[..len]);
            let Some((vid, pid)) = parse_vid_pid(&path_str) else {
                continue;
            };
            if !vids.contains(&vid) {
                continue;
            }
            let Ok(h) = CreateFileW(PCWSTR(path.as_ptr()), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, Default::default(), None) else {
                continue;
            };
            let _guard = HandleGuard(h);
            let mut pre = PHIDP_PREPARSED_DATA::default();
            let mut caps = HIDP_CAPS::default();
            let ok = if HidD_GetPreparsedData(h, &mut pre) {
                let got = HidP_GetCaps(pre, &mut caps).is_ok();
                let _ = HidD_FreePreparsedData(pre);
                got
            } else {
                false
            };
            if !ok {
                continue;
            }
            let product = product_string(h);
            out.push(HidCollection {
                path,
                vid,
                pid,
                usage_page: caps.UsagePage,
                usage: caps.Usage,
                input_len: caps.InputReportByteLength,
                output_len: caps.OutputReportByteLength,
                feature_len: caps.FeatureReportByteLength,
                product,
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// MCHOSE G9 Pro / V9 Pro / S9 Pro / X9 (291D:385D)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MchoseReply {
    Battery { battery: u8, charging: bool },
    Off,
}

pub fn mchose_request() -> [u8; MCHOSE_LEN] {
    let mut buf = [0u8; MCHOSE_LEN];
    buf[0] = MCHOSE_REPORT_ID;
    buf[1] = MCHOSE_CMD_BATTERY;
    buf[2] = 0x01;
    buf
}

/// Parses a 64-byte MCHOSE V9/G9 Pro battery reply (report ID included).
pub fn parse_mchose_reply(r: &[u8]) -> Option<MchoseReply> {
    match *r {
        [MCHOSE_REPORT_ID, MCHOSE_HEADSET_OFF, ..] | [MCHOSE_REPORT_ID, MCHOSE_CMD_BATTERY, _, MCHOSE_STATUS_OFF, ..] => {
            Some(MchoseReply::Off)
        }
        [MCHOSE_REPORT_ID, MCHOSE_CMD_BATTERY, level @ 0..=100, status, ..] => Some(MchoseReply::Battery {
            battery: level,
            charging: matches!(status, 0x00 | 0x03),
        }),
        _ => None,
    }
}

fn query_mchose_collection(c: &HidCollection, tries: u32) -> Option<MchoseReply> {
    let h = unsafe {
        CreateFileW(
            PCWSTR(c.path.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            None,
        )
        .ok()?
    };
    let _h = HandleGuard(h);
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()).ok()? };
    let _ev = HandleGuard(event);
    let req = mchose_request();

    for _ in 0..tries {
        unsafe {
            let _ = HidD_FlushQueue(h);
            let mut ov = OVERLAPPED { hEvent: event, ..Default::default() };
            if WriteFile(h, Some(&req), None, Some(&mut ov)).is_err() && WaitForSingleObject(event, 250) != WAIT_OBJECT_0 {
                let _ = CancelIo(h);
                continue;
            }
        }
        let end = Instant::now() + MCHOSE_REPLY_TIMEOUT;
        while Instant::now() < end {
            let mut buf = [0u8; MCHOSE_LEN];
            let mut got = 0u32;
            unsafe {
                let mut ov = OVERLAPPED { hEvent: event, ..Default::default() };
                let _ = ReadFile(h, Some(&mut buf), None, Some(&mut ov));
                let left = end.saturating_duration_since(Instant::now()).as_millis() as u32;
                if WaitForSingleObject(event, left.max(1)) != WAIT_OBJECT_0 {
                    let _ = CancelIo(h);
                    break;
                }
                if GetOverlappedResult(h, &ov, &mut got, false).is_err() || got < 4 {
                    continue;
                }
            }
            if let Some(reply) = parse_mchose_reply(&buf[..got as usize]) {
                return Some(reply);
            }
        }
    }
    None
}

fn poll_mchose(colls: &[HidCollection]) -> Option<ExtraBattery> {
    static ANSWERED: AtomicBool = AtomicBool::new(true);
    static CACHE: Mutex<Option<(HidBattery, Instant)>> = Mutex::new(None);

    let mut matching: Vec<&HidCollection> = colls
        .iter()
        .filter(|c| {
            c.vid == MCHOSE_VID
                && c.pid == MCHOSE_V9_PID
                && c.usage_page >= 0xFF00
                && c.output_len as usize == MCHOSE_LEN
                && c.input_len as usize == MCHOSE_LEN
        })
        .collect();
    if matching.is_empty() {
        *CACHE.lock().unwrap() = None;
        return None;
    }
    matching.sort_by_key(|c| c.usage_page != MCHOSE_BATTERY_PAGE);

    let name = matching
        .iter()
        .find(|c| !c.product.is_empty())
        .map(|c| c.product.clone())
        .unwrap_or_else(|| "MCHOSE G9 Pro".into());

    let tries = if ANSWERED.load(Ordering::Relaxed) { 2 } else { 1 };
    let reply = matching.iter().find_map(|c| query_mchose_collection(c, tries));
    ANSWERED.store(reply.is_some(), Ordering::Relaxed);

    match reply {
        Some(MchoseReply::Battery { battery, charging }) => {
            let info = HidBattery { name, kind: "audio", battery, charging };
            *CACHE.lock().unwrap() = Some((info.clone(), Instant::now()));
            Some(ExtraBattery { info, cached: false })
        }
        Some(MchoseReply::Off) => {
            *CACHE.lock().unwrap() = None;
            None
        }
        None => {
            let mut guard = CACHE.lock().unwrap();
            if let Some((info, at)) = guard.as_ref() {
                if at.elapsed() <= MCHOSE_GRACE {
                    return Some(ExtraBattery { info: info.clone(), cached: true });
                }
                *guard = None;
            }
            None
        }
    }
}

// ---------------------------------------------------------------------------
// DriverCore VID 0x373E mice (Mambasnake M5 Ultra, Attack Shark R5/R6, etc.)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverCoreReply {
    Battery { battery: u8, charging: bool },
    Offline,
}

/// Decodes a 65-byte DriverCore feature report (with or without leading report ID 0x00).
pub fn parse_drivercore_reply(r: &[u8]) -> Option<DriverCoreReply> {
    let (status, charging_flag, level) = if r.len() >= 9 && r[0] == 0x00 && r[4] == 0x02 && r[6] == 0x83 {
        (r[1], r[7], r[8])
    } else if r.len() >= 8 && r[3] == 0x02 && r[5] == 0x83 {
        (r[0], r[6], r[7])
    } else {
        return None;
    };
    match status {
        0xA0 => Some(DriverCoreReply::Offline),
        0xA1 | 0xA2 if level == 0 && charging_flag == 0 => Some(DriverCoreReply::Offline),
        0xA1 | 0xA2 if level <= 100 => Some(DriverCoreReply::Battery {
            battery: level,
            charging: charging_flag == 0x01,
        }),
        // 0xA3 (busy) or unknown: keep polling.
        _ => None,
    }
}

fn drivercore_name(pid: u16, product: &str) -> String {
    let clean = product.trim();
    if !clean.is_empty() && clean != "?" && !clean.eq_ignore_ascii_case("2.4g") {
        return clean.to_string();
    }
    match pid {
        M5_ULTRA_WIRED_PID | M5_ULTRA_DONGLE_PID => "Mambasnake M5 Ultra".into(),
        _ => format!("Wireless Mouse ({pid:04X})"),
    }
}

fn query_drivercore_collection(c: &HidCollection) -> Option<DriverCoreReply> {
    let open = |access: u32| unsafe {
        CreateFileW(
            PCWSTR(c.path.as_ptr()),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        )
        .ok()
    };
    // Feature-only access (0) avoids exclusive locks when vendor software is also open.
    let h = open(0).or_else(|| open((GENERIC_READ | GENERIC_WRITE).0))?;
    let _h = HandleGuard(h);

    let mut req = [0u8; DRIVERCORE_FEAT_LEN as usize];
    req[..DRIVERCORE_QUERY.len()].copy_from_slice(&DRIVERCORE_QUERY);
    let sent = unsafe { HidD_SetFeature(h, req.as_ptr() as *const _, req.len() as u32) };
    if !sent {
        return None;
    }

    const DELAYS_MS: [u64; 12] = [20, 40, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50];
    for delay in DELAYS_MS {
        std::thread::sleep(Duration::from_millis(delay));
        let mut buf = [0u8; DRIVERCORE_FEAT_LEN as usize];
        buf[0] = 0x00;
        let ok = unsafe { HidD_GetFeature(h, buf.as_mut_ptr() as *mut _, buf.len() as u32) };
        if !ok {
            continue;
        }
        if let Some(reply) = parse_drivercore_reply(&buf) {
            return Some(reply);
        }
    }
    None
}

fn poll_drivercore(colls: &[HidCollection]) -> Vec<ExtraBattery> {
    static CACHE: Mutex<Option<HashMap<u16, (HidBattery, Instant)>>> = Mutex::new(None);

    let mut by_pid: HashMap<u16, Vec<&HidCollection>> = HashMap::new();
    for c in colls {
        if c.vid == DRIVERCORE_VID && c.usage_page == DRIVERCORE_PAGE && c.feature_len == DRIVERCORE_FEAT_LEN {
            by_pid.entry(c.pid).or_default().push(c);
        }
    }

    let mut cache_guard = CACHE.lock().unwrap();
    let cache = cache_guard.get_or_insert_with(HashMap::new);
    // Drop cached readings for receivers/cables that are no longer plugged in.
    cache.retain(|pid, _| by_pid.contains_key(pid));

    let mut pids: Vec<u16> = by_pid.keys().copied().collect();
    pids.sort_unstable();

    let mut out = Vec::new();
    for pid in pids {
        let group = by_pid.get_mut(&pid).unwrap();
        group.sort_by_key(|c| c.usage != 0);
        let name = group
            .iter()
            .find(|c| !c.product.is_empty())
            .map(|c| drivercore_name(pid, &c.product))
            .unwrap_or_else(|| drivercore_name(pid, ""));

        match group.iter().find_map(|c| query_drivercore_collection(c)) {
            Some(DriverCoreReply::Battery { battery, charging }) => {
                let info = HidBattery { name, kind: "mouse", battery, charging };
                cache.insert(pid, (info.clone(), Instant::now()));
                out.push(ExtraBattery { info, cached: false });
            }
            Some(DriverCoreReply::Offline) | None => {
                if let Some((info, at)) = cache.get(&pid) {
                    if at.elapsed() <= DRIVERCORE_GRACE {
                        out.push(ExtraBattery { info: info.clone(), cached: true });
                    } else {
                        cache.remove(&pid);
                    }
                }
            }
        }
    }

    // If both cable (e.g. 0050) and dongle (0051) are plugged in at the same time, keep the live reading.
    if out.iter().any(|b| !b.cached) {
        out.retain(|b| !b.cached);
    }
    out
}

/// Polls all supported non-Logitech USB HID wireless peripherals.
pub fn batteries() -> Vec<ExtraBattery> {
    let colls = enumerate_collections(&[MCHOSE_VID, DRIVERCORE_VID]);
    if colls.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(mchose) = poll_mchose(&colls) {
        out.push(mchose);
    }
    out.extend(poll_drivercore(&colls));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vid_and_pid_from_windows_hid_path() {
        let p = r"\\?\hid#vid_291d&pid_385d&mi_00&col01#8&1a6d0895&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(parse_vid_pid(p), Some((0x291D, 0x385D)));
        let m = r"\\?\HID#VID_373E&PID_0051&MI_01&COL05#8&9A72C90&0&0004#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(parse_vid_pid(m), Some((0x373E, 0x0051)));
        assert_eq!(parse_vid_pid(r"\\?\hid#invalid"), None);
    }

    #[test]
    fn decodes_mchose_v9_and_g9_pro_replies() {
        assert_eq!(mchose_request()[..4], [0x55, 0x65, 0x01, 0x00]);
        // On USB cable (charging)
        assert_eq!(
            parse_mchose_reply(&[0x55, 0x65, 60, 0x00, 0x00]),
            Some(MchoseReply::Battery { battery: 60, charging: true })
        );
        // Discharging on 2.4 GHz
        assert_eq!(
            parse_mchose_reply(&[0x55, 0x65, 85, 0x02, 0x00]),
            Some(MchoseReply::Battery { battery: 85, charging: false })
        );
        // Charging (0x03) and full (0x04)
        assert_eq!(
            parse_mchose_reply(&[0x55, 0x65, 72, 0x03, 0x00]),
            Some(MchoseReply::Battery { battery: 72, charging: true })
        );
        assert_eq!(
            parse_mchose_reply(&[0x55, 0x65, 100, 0x04, 0x00]),
            Some(MchoseReply::Battery { battery: 100, charging: false })
        );
        // Headset switched off
        assert_eq!(parse_mchose_reply(&[0x55, 0x65, 0, 0x1A, 0x00]), Some(MchoseReply::Off));
        assert_eq!(parse_mchose_reply(&[0x55, 0x0A, 0, 0x00, 0x00]), Some(MchoseReply::Off));
        // Out of range or unrelated report
        assert_eq!(parse_mchose_reply(&[0x55, 0x65, 101, 0x02]), None);
        assert_eq!(parse_mchose_reply(&[0x11, 0x65, 80, 0x02]), None);
    }

    #[test]
    fn decodes_drivercore_373e_replies() {
        // With leading report ID 0x00
        let mut frame = [0u8; 65];
        frame[..9].copy_from_slice(&[0x00, 0xA1, 0x00, 0x00, 0x02, 0x02, 0x83, 0x00, 77]);
        assert_eq!(
            parse_drivercore_reply(&frame),
            Some(DriverCoreReply::Battery { battery: 77, charging: false })
        );
        // Charging flag set
        frame[1] = 0xA2;
        frame[7] = 0x01;
        frame[8] = 52;
        assert_eq!(
            parse_drivercore_reply(&frame),
            Some(DriverCoreReply::Battery { battery: 52, charging: true })
        );
        // Without leading report ID
        assert_eq!(
            parse_drivercore_reply(&frame[1..]),
            Some(DriverCoreReply::Battery { battery: 52, charging: true })
        );
        // Sleeping / offline
        frame[1] = 0xA0;
        assert_eq!(parse_drivercore_reply(&frame), Some(DriverCoreReply::Offline));
        frame[1] = 0xA1;
        frame[7] = 0x00;
        frame[8] = 0x00;
        assert_eq!(parse_drivercore_reply(&frame), Some(DriverCoreReply::Offline));
        // Busy (0xA3) -> None so caller retries
        frame[1] = 0xA3;
        frame[8] = 80;
        assert_eq!(parse_drivercore_reply(&frame), None);
        // Echoed query or invalid level
        assert_eq!(parse_drivercore_reply(&DRIVERCORE_QUERY), None);
        frame[1] = 0xA1;
        frame[8] = 101;
        assert_eq!(parse_drivercore_reply(&frame), None);
    }

    #[test]
    fn drivercore_fallback_names() {
        assert_eq!(drivercore_name(M5_ULTRA_DONGLE_PID, ""), "Mambasnake M5 Ultra");
        assert_eq!(drivercore_name(M5_ULTRA_WIRED_PID, "2.4G"), "Mambasnake M5 Ultra");
        assert_eq!(drivercore_name(M5_ULTRA_DONGLE_PID, "M5 Ultra Mouse"), "M5 Ultra Mouse");
    }

    /// Live test: scans present MCHOSE / DriverCore HID devices on this PC.
    #[test]
    #[ignore]
    fn live_hid_batteries() {
        let t = Instant::now();
        let found = batteries();
        println!("scanned in {:?}: {found:?}", t.elapsed());
    }
}
