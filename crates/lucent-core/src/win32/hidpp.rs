//! Logitech devices' battery over HID++ 2.0 (the protocol G HUB and Options use): wired or Lightspeed / Unifying
//! keyboards, mice and headsets. Windows exposes no battery for them (only Bluetooth ones, see `bluetooth`).
//! Read-only queries on the vendor long-report collection (20-byte reports, report id 0x11), our own software id so
//! answers meant for G HUB are skipped. Nothing is ever written to the device's settings.

use std::time::{Duration, Instant};

use serde::Serialize;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Devices::HumanInterfaceDevice::{HIDP_CAPS, HidD_FreePreparsedData, HidD_GetHidGuid, HidD_GetPreparsedData, HidP_GetCaps, PHIDP_PREPARSED_DATA};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, WriteFile};
use windows::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::PCWSTR;

const LONG: u8 = 0x11;
const SW_ID: u8 = 0x0D;
const TIMEOUT: Duration = Duration::from_millis(150);
/// HID++ 2.0 features.
const ROOT: u16 = 0x0000;
const NAME_TYPE: u16 = 0x0005;
const BATTERY_STATUS: u16 = 0x1000;
const UNIFIED_BATTERY: u16 = 0x1004;
/// Battery voltage only: Logitech's wireless headsets (G733, G533, G935, PRO X Wireless).
const ADC_MEASUREMENT: u16 = 0x1F20;

/// A one-cell Li-ion headset battery: millivolts -> % (the discharge curve HeadsetControl and G HUB approximate).
pub fn percent_from_mv(mv: u16) -> u8 {
    const CURVE: [(u16, u8); 8] = [(3400, 0), (3600, 10), (3700, 30), (3800, 55), (3900, 75), (4000, 88), (4100, 97), (4200, 100)];
    let mv = mv.clamp(CURVE[0].0, CURVE[CURVE.len() - 1].0);
    for w in CURVE.windows(2) {
        let ((v0, p0), (v1, p1)) = (w[0], w[1]);
        if mv <= v1 {
            return (p0 as f32 + (mv - v0) as f32 / (v1 - v0) as f32 * (p1 - p0) as f32).round() as u8;
        }
    }
    100
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HidBattery {
    pub name: String,
    /// "keyboard" | "mouse" | "audio" | "controller" | "other" (the `bluetooth::kind_of` vocabulary).
    pub kind: &'static str,
    pub battery: u8,
    pub charging: bool,
}

/// HID++ device type (feature 0x0005 getDeviceType) -> icon kind.
pub fn kind_of_type(t: u8) -> &'static str {
    match t {
        0 | 2 => "keyboard",
        3..=5 => "mouse",
        8 => "audio",
        10..=12 => "controller",
        _ => "other",
    }
}

struct Owned<T: Copy>(T, fn(T));
impl<T: Copy> Drop for Owned<T> {
    fn drop(&mut self) {
        (self.1)(self.0)
    }
}

/// One open HID++ long-report collection.
struct Dev {
    h: HANDLE,
    event: HANDLE,
}

impl Drop for Dev {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.h);
        }
    }
}

impl Dev {
    /// Send `func` of feature index `feat` to device `idx` and wait for its answer: the 16 parameter bytes, None on an
    /// error answer or no answer in time.
    fn call(&self, idx: u8, feat: u8, func: u8, params: &[u8]) -> Option<[u8; 16]> {
        let mut out = [0u8; 20];
        out[..4].copy_from_slice(&[LONG, idx, feat, (func << 4) | SW_ID]);
        out[4..4 + params.len()].copy_from_slice(params);
        unsafe {
            let mut ov = OVERLAPPED { hEvent: self.event, ..Default::default() };
            if WriteFile(self.h, Some(&out), None, Some(&mut ov)).is_err() && WaitForSingleObject(self.event, 150) != WAIT_OBJECT_0 {
                let _ = CancelIo(self.h);
                return None;
            }
        }
        let end = Instant::now() + TIMEOUT;
        while Instant::now() < end {
            let mut buf = [0u8; 20];
            let mut got = 0u32;
            unsafe {
                let mut ov = OVERLAPPED { hEvent: self.event, ..Default::default() };
                let _ = ReadFile(self.h, Some(&mut buf), None, Some(&mut ov));
                let left = end.saturating_duration_since(Instant::now()).as_millis() as u32;
                if WaitForSingleObject(self.event, left.max(1)) != WAIT_OBJECT_0 {
                    let _ = CancelIo(self.h);
                    return None;
                }
                if GetOverlappedResult(self.h, &ov, &mut got, false).is_err() || got < 20 {
                    continue;
                }
            }
            if buf[0] != LONG || buf[1] != idx {
                continue;
            }
            // Error answer: feature index 0xFF, then the request's feature index and function / software id.
            if buf[2] == 0xFF && buf[3] == feat && buf[4] == (func << 4) | SW_ID {
                return None;
            }
            if buf[2] == feat && buf[3] == (func << 4) | SW_ID {
                let mut p = [0u8; 16];
                p.copy_from_slice(&buf[4..20]);
                return Some(p);
            }
        }
        None
    }

    /// The index of `feature` on device `idx` (IRoot getFeature), None if unsupported or no device there.
    fn feature(&self, idx: u8, feature: u16) -> Option<u8> {
        self.call(idx, 0, 0, &feature.to_be_bytes()).map(|p| p[0]).filter(|&i| i != 0 || feature == ROOT)
    }

    fn name(&self, idx: u8, f: u8) -> Option<String> {
        let len = self.call(idx, f, 0, &[])?[0] as usize;
        let mut name = Vec::new();
        while name.len() < len.min(64) {
            let chunk = self.call(idx, f, 1, &[name.len() as u8])?;
            let take = (len - name.len()).min(16);
            name.extend_from_slice(&chunk[..take]);
        }
        let name = String::from_utf8_lossy(&name).trim_matches(char::from(0)).trim().to_string();
        (!name.is_empty()).then_some(name)
    }

    /// The device at `idx`: name, kind and battery, when it has a battery feature.
    fn battery(&self, idx: u8) -> Option<HidBattery> {
        let (level, charging) = if let Some(f) = self.feature(idx, UNIFIED_BATTERY) {
            let p = self.call(idx, f, 1, &[])?;
            // state of charge, level flags, charging status (1 charging, 2 slow, 3 full).
            (p[0], matches!(p[2], 1 | 2))
        } else if let Some(f) = self.feature(idx, BATTERY_STATUS) {
            let p = self.call(idx, f, 0, &[])?;
            (p[0], matches!(p[2], 1..=3))
        } else {
            let f = self.feature(idx, ADC_MEASUREMENT)?;
            let p = self.call(idx, f, 0, &[])?;
            // Voltage (mV, big endian), then the charge state (3 = charging). 0 mV: the headset is off.
            let mv = u16::from_be_bytes([p[0], p[1]]);
            if mv == 0 {
                return None;
            }
            (percent_from_mv(mv), p[2] == 3)
        };
        let nt = self.feature(idx, NAME_TYPE);
        let name = nt.and_then(|f| self.name(idx, f)).unwrap_or_else(|| "Logitech".into());
        let kind = nt.and_then(|f| self.call(idx, f, 2, &[])).map_or("other", |p| kind_of_type(p[0]));
        Some(HidBattery { name, kind, battery: level.min(100), charging })
    }
}

/// Paths of Logitech HID collections that take 20-byte output reports (HID++ long).
fn long_collections() -> Vec<Vec<u16>> {
    let mut out = Vec::new();
    unsafe {
        let guid = HidD_GetHidGuid();
        let Ok(set) = SetupDiGetClassDevsW(Some(&guid), PCWSTR::null(), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE) else { return out };
        let _set = Owned(set, |s: HDEVINFO| {
            let _ = SetupDiDestroyDeviceInfoList(s);
        });
        for index in 0..512u32 {
            let mut iface = SP_DEVICE_INTERFACE_DATA { cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32, ..Default::default() };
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
            if !String::from_utf16_lossy(&path).to_ascii_lowercase().contains("vid_046d") {
                continue;
            }
            // Capabilities need no access rights: open with none first.
            let Ok(h) = CreateFileW(PCWSTR(path.as_ptr()), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, Default::default(), None) else { continue };
            let mut pre = PHIDP_PREPARSED_DATA::default();
            let mut caps = HIDP_CAPS::default();
            let ok = if HidD_GetPreparsedData(h, &mut pre) {
                let got = HidP_GetCaps(pre, &mut caps).is_ok();
                let _ = HidD_FreePreparsedData(pre);
                got
            } else {
                false
            };
            let _ = CloseHandle(h);
            if ok && caps.UsagePage >= 0xFF00 && caps.OutputReportByteLength == 20 {
                out.push(path);
            }
        }
    }
    out
}

/// Every Logitech HID++ device with a battery: a device plugged directly (index 0xFF), then up to six paired to a
/// receiver (indices 1..6).
pub fn batteries() -> Vec<HidBattery> {
    let mut out = Vec::new();
    for path in long_collections() {
        let dev = unsafe {
            let Ok(h) = CreateFileW(PCWSTR(path.as_ptr()), (GENERIC_READ | GENERIC_WRITE).0, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, None) else { continue };
            let Ok(event) = CreateEventW(None, true, false, PCWSTR::null()) else {
                let _ = CloseHandle(h);
                continue;
            };
            Dev { h, event }
        };
        if let Some(b) = dev.battery(0xFF) {
            out.push(b);
            continue;
        }
        out.extend((1..=6).filter_map(|i| dev.battery(i)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headset_voltage_reads_as_a_charge() {
        assert_eq!(percent_from_mv(3000), 0);
        assert_eq!(percent_from_mv(3800), 55);
        assert_eq!(percent_from_mv(3850), 65);
        assert_eq!(percent_from_mv(4300), 100);
    }

    #[test]
    fn device_types_map_to_icons() {
        assert_eq!(kind_of_type(0), "keyboard");
        assert_eq!(kind_of_type(3), "mouse");
        assert_eq!(kind_of_type(8), "audio");
        assert_eq!(kind_of_type(12), "controller");
        assert_eq!(kind_of_type(7), "other");
    }

    /// Live: Logitech devices on this PC and their charge.
    #[test]
    #[ignore]
    fn live_hidpp() {
        let t = Instant::now();
        let found = batteries();
        println!("{} collection(s) scanned in {:?}: {found:?}", long_collections().len(), t.elapsed());
    }
}
