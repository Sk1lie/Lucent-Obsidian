//! Hardware-accelerated zero-copy video playback via Windows Media Foundation (`IMFMediaEngine`) + D3D11.
//!
//! Optimization highlights:
//! * Zero external DLLs (uses OS-native NVDEC / VCN / QuickSync through DXVA/D3D11).
//! * Audio completely muted (`SetMuted(true)`, volume `0.0`) -> 0 WASAPI audio sessions.
//! * Lightweight videos (`<= 64 MB`, configurable) are buffered in RAM via `SHCreateMemStream` +
//!   `MFCreateMFByteStreamOnStream` + `SetSourceFromByteStream` for zero disk I/O during endless looping,
//!   and freed completely on Game Mode deep unload.
//! * Clone mode shares a single `VideoDecoder` across multiple monitor swapchains (1 hardware decode total).
//! * Smart frame pacing: only calls `TransferVideoFrame` + `Present` when `OnVideoStreamTick` reports a new frame.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use lucent_core::storage::wallpapers::RAM_BUFFER_THRESHOLD_BYTES;
use windows::Win32::Foundation::{HWND, S_OK};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGISwapChain1,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFByteStream, IMFDXGIDeviceManager, IMFMediaEngine,
    IMFMediaEngineClassFactory, IMFMediaEngineEx, IMFMediaEngineNotify, IMFMediaEngineNotify_Impl,
    MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_EVENT_CANPLAY,
    MF_MEDIA_ENGINE_EVENT_ERROR, MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA, MF_MEDIA_ENGINE_REAL_TIME_MODE,
    MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, MF_VERSION, MFARGB, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateMFByteStreamOnStream, MFSTARTUP_LITE, MFShutdown, MFStartup,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::core::{BSTR, Interface, implement};

use crate::scale::{FitMode, video_transfer_rects};

/// Process-local D3D11 + DXGI Device Manager shared by all active video decoders on the wallpaper thread.
pub struct VideoContext {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub dxgi_manager: IMFDXGIDeviceManager,
    pub factory: IDXGIFactory2,
    pub dcomp: Option<IDCompositionDevice>,
    mf_started: bool,
}

impl VideoContext {
    pub fn new() -> Result<Self, String> {
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE).map_err(|e| format!("MFStartup failed: {e}"))?;

            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice (video) failed: {e}"))?;

            let device = device.ok_or_else(|| "D3D11CreateDevice returned no device".to_string())?;
            let context = context.ok_or_else(|| "D3D11CreateDevice returned no context".to_string())?;

            if let Ok(mt) = device.cast::<ID3D10Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let mut reset_token = 0u32;
            let mut dxgi_manager = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager)
                .map_err(|e| format!("MFCreateDXGIDeviceManager failed: {e}"))?;
            let dxgi_manager = dxgi_manager.ok_or_else(|| "MFCreateDXGIDeviceManager returned None".to_string())?;
            dxgi_manager
                .ResetDevice(&device, reset_token)
                .map_err(|e| format!("IMFDXGIDeviceManager::ResetDevice failed: {e}"))?;

            let dxgi_dev: IDXGIDevice = device.cast().map_err(|e| e.to_string())?;
            let adapter = dxgi_dev.GetAdapter().map_err(|e| e.to_string())?;
            let factory: IDXGIFactory2 = adapter.GetParent().map_err(|e| e.to_string())?;
            let dcomp: Option<IDCompositionDevice> = DCompositionCreateDevice(&dxgi_dev).ok();

            Ok(Self { device, context, dxgi_manager, factory, dcomp, mf_started: true })
        }
    }

    pub fn create_swapchain(&self, hwnd: HWND, width: u32, height: u32) -> Result<VideoSwapchain, String> {
        let w = width.max(1);
        let h = height.max(1);
        // Prefer DirectComposition (`CreateSwapChainForComposition` + `FLIP_SEQUENTIAL`) so DWM composites
        // video atomically behind `SHELLDLL_DefView` on Windows 11 24H2/26H2 with zero HWND/GDI flicker.
        if let Some(dcomp) = &self.dcomp {
            let mut desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            unsafe {
                let sc = self
                    .factory
                    .CreateSwapChainForComposition(&self.device, &desc, None)
                    .or_else(|_| {
                        desc.AlphaMode = DXGI_ALPHA_MODE_PREMULTIPLIED;
                        self.factory.CreateSwapChainForComposition(&self.device, &desc, None)
                    });
                if let Ok(swapchain) = sc {
                    if let (Ok(target), Ok(visual)) = (dcomp.CreateTargetForHwnd(hwnd, true), dcomp.CreateVisual()) {
                        if visual.SetContent(&swapchain).is_ok()
                            && target.SetRoot(&visual).is_ok()
                            && dcomp.Commit().is_ok()
                        {
                            return Ok(VideoSwapchain {
                                swapchain,
                                _dcomp_target: Some(target),
                                _dcomp_visual: Some(visual),
                                width: w,
                                height: h,
                            });
                        }
                    }
                }
            }
        }

        // Fallback: HWND flip-sequential swapchain.
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        unsafe {
            let swapchain = self
                .factory
                .CreateSwapChainForHwnd(&self.device, hwnd, &desc, None, None)
                .map_err(|e| format!("CreateSwapChainForHwnd failed: {e}"))?;
            Ok(VideoSwapchain {
                swapchain,
                _dcomp_target: None,
                _dcomp_visual: None,
                width: w,
                height: h,
            })
        }
    }
}

impl Drop for VideoContext {
    fn drop(&mut self) {
        if self.mf_started {
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

pub struct VideoSwapchain {
    pub swapchain: IDXGISwapChain1,
    _dcomp_target: Option<IDCompositionTarget>,
    _dcomp_visual: Option<IDCompositionVisual>,
    pub width: u32,
    pub height: u32,
}

impl VideoSwapchain {
    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h {
            return;
        }
        unsafe {
            if self.swapchain.ResizeBuffers(0, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0)).is_ok() {
                self.width = w;
                self.height = h;
            }
        }
    }

    pub fn backbuffer(&self) -> Result<ID3D11Texture2D, String> {
        unsafe { self.swapchain.GetBuffer::<ID3D11Texture2D>(0).map_err(|e| e.to_string()) }
    }

    pub fn present(&self) -> Result<(), String> {
        unsafe { self.swapchain.Present(1, DXGI_PRESENT(0)).ok().map_err(|e| e.to_string()) }
    }
}

#[derive(Default)]
struct NotifyState {
    ready: AtomicBool,
    error_code: AtomicU32,
}

#[implement(IMFMediaEngineNotify)]
struct MediaNotify {
    state: Arc<NotifyState>,
}

impl IMFMediaEngineNotify_Impl for MediaNotify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, _param2: u32) -> windows_core::Result<()> {
        if event == MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA.0 as u32
            || event == MF_MEDIA_ENGINE_EVENT_CANPLAY.0 as u32
        {
            self.state.ready.store(true, Ordering::Release);
        } else if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
            self.state.error_code.store((param1 as u32).max(1), Ordering::Release);
        }
        Ok(())
    }
}

/// One hardware video decoder (`IMFMediaEngine`), shareable across multiple monitors in Clone mode.
pub struct VideoDecoder {
    pub path: PathBuf,
    engine: IMFMediaEngine,
    state: Arc<NotifyState>,
    /// Retained RAM byte stream when buffered in memory (`<= 64 MB`), dropped cleanly on unload.
    _ram_stream: Option<IMFByteStream>,
    pub in_ram: bool,
    paused: bool,
    pending_seek: Option<f64>,
    native_size: (u32, u32),
    last_pts: i64,
}

impl VideoDecoder {
    pub fn open(ctx: &VideoContext, path: &Path, ram_buffer: bool, start_time: Option<f64>) -> Result<Self, String> {
        unsafe {
            let state = Arc::new(NotifyState::default());
            let notify: IMFMediaEngineNotify = MediaNotify { state: state.clone() }.into();

            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 4).map_err(|e| format!("MFCreateAttributes: {e}"))?;
            let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned None".to_string())?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify).map_err(|e| e.to_string())?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &ctx.dxgi_manager).map_err(|e| e.to_string())?;
            attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)
                .map_err(|e| e.to_string())?;

            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("CoCreateInstance(MFMediaEngineClassFactory): {e}"))?;
            let engine = factory
                .CreateInstance(MF_MEDIA_ENGINE_REAL_TIME_MODE.0 as u32, &attrs)
                .map_err(|e| format!("IMFMediaEngineClassFactory::CreateInstance: {e}"))?;

            // Strictly visual-only: zero audio output / zero WASAPI sessions.
            let _ = engine.SetMuted(true);
            let _ = engine.SetVolume(0.0);
            let _ = engine.SetLoop(true);
            let _ = engine.SetAutoPlay(true);

            // Buffer lightweight videos (<= 64 MB) in RAM for 0 disk I/O during endless looping!
            let file_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX);
            let mut ram_stream = None;
            let mut in_ram = false;
            if ram_buffer && file_len > 0 && file_len <= RAM_BUFFER_THRESHOLD_BYTES {
                if let (Ok(bytes), Ok(ex)) = (std::fs::read(path), engine.cast::<IMFMediaEngineEx>()) {
                    if let Some(istream) = SHCreateMemStream(Some(&bytes)) {
                        if let Ok(mf_stream) = MFCreateMFByteStreamOnStream(&istream) {
                            let url = BSTR::from(path_to_file_url(path));
                            if ex.SetSourceFromByteStream(&mf_stream, &url).is_ok() {
                                ram_stream = Some(mf_stream);
                                in_ram = true;
                            }
                        }
                    }
                }
            }

            if !in_ram {
                let url = BSTR::from(path_to_file_url(path));
                engine.SetSource(&url).map_err(|e| format!("SetSource failed: {e}"))?;
            }
            let _ = engine.Load();
            let _ = engine.Play();

            Ok(Self {
                path: path.to_path_buf(),
                engine,
                state,
                _ram_stream: ram_stream,
                in_ram,
                paused: false,
                pending_seek: start_time.filter(|&t| t > 0.1),
                native_size: (0, 0),
                last_pts: i64::MIN,
            })
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        unsafe {
            if paused {
                let _ = self.engine.Pause();
            } else {
                let _ = self.engine.Play();
            }
        }
    }

    pub fn current_time(&self) -> f64 {
        unsafe {
            let t = self.engine.GetCurrentTime();
            if t.is_finite() && t >= 0.0 { t } else { 0.0 }
        }
    }

    pub fn check_error(&self) -> Option<String> {
        let code = self.state.error_code.load(Ordering::Acquire);
        if code == 0 {
            return None;
        }
        let detail = match code {
            3 => "Decode error (missing Windows video codec — try H.264 MP4 or install VP9/HEVC/AV1 extension)",
            4 => "Unsupported video format or codec",
            _ => "Video playback error",
        };
        Some(detail.to_string())
    }

    /// Checks whether a new decoded video frame is ready (`OnVideoStreamTick`).
    /// Returns `Ok(true)` if a new frame is ready to transfer, `Ok(false)` if unchanged (skip GPU work!).
    pub fn tick(&mut self) -> Result<bool, String> {
        if let Some(err) = self.check_error() {
            return Err(err);
        }
        if self.paused || !self.state.ready.load(Ordering::Acquire) {
            return Ok(false);
        }
        unsafe {
            if let Some(t) = self.pending_seek.take() {
                let _ = self.engine.SetCurrentTime(t);
            }
            if self.native_size == (0, 0) {
                let (mut w, mut h) = (0u32, 0u32);
                if self.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h)).is_ok() && w > 0 && h > 0 {
                    self.native_size = (w, h);
                }
            }
            // Call raw vtable so we strictly distinguish `S_OK` (new frame ready) from `S_FALSE` (no new frame).
            // In COM `SUCCEEDED(S_FALSE)` is true, so `Result::is_ok()` would falsely report a new frame at 125 Hz
            // and cause violent flickering when presenting discarded/unrendered buffers.
            let mut pts: i64 = i64::MIN;
            let hr = (Interface::vtable(&self.engine).OnVideoStreamTick)(
                Interface::as_raw(&self.engine),
                &mut pts,
            );
            if hr == S_OK && pts != self.last_pts {
                self.last_pts = pts;
                Ok(true)
            } else {
                Ok(false)
            }
        }
    }

    /// Blits the current decoded frame directly into `swapchain`'s backbuffer on GPU and presents it.
    /// Can be called once per active monitor sharing this decoder (Clone mode = 1 decode total!).
    pub fn transfer_to(&self, swapchain: &VideoSwapchain, fit: FitMode) -> Result<(), String> {
        let backbuffer = swapchain.backbuffer()?;
        let (src_w, src_h) = self.native_size;
        let (src_rect, dst_rect) = video_transfer_rects(src_w, src_h, swapchain.width, swapchain.height, fit);
        let border = MFARGB { rgbBlue: 6, rgbGreen: 5, rgbRed: 5, rgbAlpha: 255 };
        unsafe {
            self.engine
                .TransferVideoFrame(&backbuffer, Some(&src_rect), &dst_rect, Some(&border))
                .map_err(|e| format!("TransferVideoFrame failed: {e}"))?;
        }
        swapchain.present()
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.engine.Pause();
            let _ = self.engine.Shutdown();
        }
    }
}

fn path_to_file_url(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let stripped = raw.strip_prefix("//?/").unwrap_or(&raw);
    format!("file:///{stripped}")
}
