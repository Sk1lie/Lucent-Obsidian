//! « Micro » widget: the default communications microphone, its mute switch, its live level, and
//! which apps are using it right now.
//!
//! * Level: `IAudioMeterInformation` peak, non-zero only while some app is capturing (Lucent never
//!   opens a capture stream itself, so it never lights Windows' "microphone in use" indicator).
//! * In use: the registry Windows' own privacy indicator reads,
//!   `HKCU\…\CapabilityAccessManager\ConsentStore\microphone` (packaged apps by family name, desktop apps
//!   under `NonPackaged` with `#` for `\`): an app is capturing while `LastUsedTimeStop` is 0.
//! * Every call initialises COM on its own blocking thread (invariant 5) and holds nothing afterwards.

use serde::Serialize;
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eCommunications};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_QWORD, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows::core::{GUID, PCWSTR, PWSTR};

use super::{from_wide, wide};

/// Event context so our own mute changes are recognisable in endpoint callbacks.
const LUCENT_MIC_CONTEXT: GUID = GUID::from_u128(0x4c554d41_4241_5200_0000_6d6963726f70);
const CONSENT_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\microphone";

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicState {
    pub available: bool,
    pub name: String,
    pub muted: bool,
    /// Input volume 0..100.
    pub volume: u32,
    /// Peak 0..1 (0 unless an app is capturing).
    pub level: f32,
    /// Apps capturing right now ("Discord", "WindowsSoundRecorder").
    pub in_use: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Pure helpers (unit tested)
// ---------------------------------------------------------------------------------------------

/// Readable name for a consent-store key: `C:#Program Files#Discord#Discord.exe` -> "Discord",
/// `Microsoft.WindowsSoundRecorder_8wekyb3d8bbwe` -> "WindowsSoundRecorder".
fn app_label(key: &str, packaged: bool) -> String {
    if packaged {
        let family = key.split('_').next().unwrap_or(key);
        return family.rsplit('.').next().unwrap_or(family).to_string();
    }
    let file = key.rsplit(['#', '\\']).next().unwrap_or(key);
    file.strip_suffix(".exe").or_else(|| file.strip_suffix(".EXE")).unwrap_or(file).to_string()
}

/// Capturing: started at some point and not stopped since.
fn capturing(start: Option<u64>, stop: Option<u64>) -> bool {
    start.is_some_and(|s| s > 0) && stop == Some(0)
}

// ---------------------------------------------------------------------------------------------
// Registry: who is using the microphone
// ---------------------------------------------------------------------------------------------

fn qword(key: HKEY, subkey: &[u16], value: &str) -> Option<u64> {
    let wvalue = wide(value);
    let mut data = 0u64;
    let mut size = 8u32;
    let err = unsafe {
        RegGetValueW(
            key,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(wvalue.as_ptr()),
            RRF_RT_REG_QWORD,
            None,
            Some(&mut data as *mut u64 as *mut core::ffi::c_void),
            Some(&mut size),
        )
    };
    err.is_ok().then_some(data)
}

/// Subkeys of `path` whose app is capturing, as labels.
fn scan(path: &str, packaged: bool, out: &mut Vec<String>) {
    let wpath = wide(path);
    let mut key = HKEY::default();
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(wpath.as_ptr()), None, KEY_READ, &mut key) }.is_err() {
        return;
    }
    let mut index = 0u32;
    loop {
        let mut name = [0u16; 512];
        let mut len = name.len() as u32;
        if unsafe { RegEnumKeyExW(key, index, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None) }.is_err() {
            break;
        }
        index += 1;
        let sub = &name[..=len as usize]; // NUL-terminated for PCWSTR
        let label = from_wide(&name[..len as usize]);
        if packaged && label == "NonPackaged" {
            continue;
        }
        if capturing(qword(key, sub, "LastUsedTimeStart"), qword(key, sub, "LastUsedTimeStop")) {
            let app = app_label(&label, packaged);
            if !app.is_empty() && !out.contains(&app) {
                out.push(app);
            }
        }
    }
    unsafe {
        let _ = RegCloseKey(key);
    }
}

fn apps_in_use() -> Vec<String> {
    let mut out = Vec::new();
    scan(CONSENT_KEY, true, &mut out);
    scan(&format!("{CONSENT_KEY}\\NonPackaged"), false, &mut out);
    out
}

// ---------------------------------------------------------------------------------------------
// WASAPI: default capture device
// ---------------------------------------------------------------------------------------------

struct ComGuard(bool);
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

fn default_mic() -> Option<(ComGuard, IMMDevice)> {
    unsafe {
        let guard = ComGuard(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok());
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications).ok()?;
        Some((guard, device))
    }
}

fn read(device: &IMMDevice) -> MicState {
    unsafe {
        let endpoint: Option<IAudioEndpointVolume> = device.Activate(CLSCTX_ALL, None).ok();
        let meter: Option<IAudioMeterInformation> = device.Activate(CLSCTX_ALL, None).ok();
        MicState {
            available: true,
            name: super::audio::device_name(device),
            muted: endpoint.as_ref().and_then(|e| e.GetMute().ok()).is_some_and(|m| m.as_bool()),
            volume: endpoint.as_ref().and_then(|e| e.GetMasterVolumeLevelScalar().ok()).map_or(0, |v| (v.clamp(0.0, 1.0) * 100.0).round() as u32),
            level: meter.and_then(|m| m.GetPeakValue().ok()).unwrap_or(0.0).clamp(0.0, 1.0),
            in_use: apps_in_use(),
        }
    }
}

/// Polled by the widget while the dock is visible.
pub fn state() -> MicState {
    match default_mic() {
        Some((_com, device)) => read(&device),
        None => MicState { in_use: apps_in_use(), ..Default::default() },
    }
}

pub fn set_mute(muted: bool) -> Result<MicState, String> {
    let (_com, device) = default_mic().ok_or("no microphone found")?;
    unsafe {
        let endpoint: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).map_err(|e| e.to_string())?;
        endpoint.SetMute(muted, &LUCENT_MIC_CONTEXT).map_err(|e| e.to_string())?;
    }
    Ok(read(&device))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_from_consent_keys() {
        assert_eq!(app_label("C:#Program Files#Discord#Discord.exe", false), "Discord");
        assert_eq!(app_label("C:#Users#me#AppData#Local#Zoom#bin#Zoom.EXE", false), "Zoom");
        assert_eq!(app_label("Microsoft.WindowsSoundRecorder_8wekyb3d8bbwe", true), "WindowsSoundRecorder");
        assert_eq!(app_label("MSTeams_8wekyb3d8bbwe", true), "MSTeams");
    }

    #[test]
    fn capturing_only_while_not_stopped() {
        assert!(capturing(Some(133_000_000_000_000_000), Some(0)));
        assert!(!capturing(Some(133_000_000_000_000_000), Some(133_000_000_100_000_000)));
        assert!(!capturing(None, Some(0)));
        assert!(!capturing(Some(0), Some(0)));
    }
}
