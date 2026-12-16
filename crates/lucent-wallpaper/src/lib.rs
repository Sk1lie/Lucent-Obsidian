//! Native, zero-copy live wallpaper engine for Lucent Obsidian.
//!
//! Runs on a single dedicated background thread with its own Win32 message pump and adaptive sleep loop:
//! * Hardware video decoding via Windows Media Foundation (`IMFMediaEngine` + D3D11 zero-copy) with
//!   optional RAM buffering for lightweight videos (`<= 64 MB`) and 1-decoder Clone mode across monitors.
//! * Procedural WGSL shaders and static/animated images via Lucent's shared `wgpu` DX12 `Gpu`.
//! * Per-monitor occlusion pausing, display/lock/battery awareness, and Game Mode deep unload.

pub mod desktop;
pub mod occlusion;
pub mod ribbon;
pub mod scale;
pub mod video;
pub mod wgpu_backend;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lucent_core::storage::settings::WallpaperSettings;
use lucent_core::storage::wallpapers::{self, WallpaperEntry, WallpaperKind};
use lucent_core::win32::{power, working_set};
use lucent_render::Gpu;
use parking_lot::Mutex;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage};

use crate::desktop::{AttachMode, DesktopHost, WallpaperWindow, locate_desktop_host, refresh_desktop_background};
use crate::occlusion::{MonitorActivity, MonitorInfo, OcclusionScanner, PauseReason, PowerState, is_remote_session};
use crate::ribbon::{LIQUID_RIBBON_ID, RibbonRenderer, render_ribbon_thumbnail_png};
use crate::scale::FitMode;
use crate::video::{VideoContext, VideoDecoder, VideoSwapchain};
use crate::wgpu_backend::{ImageBlitter, ImageSource, ShaderPipeline, WgpuSurface, builtin_shader_source, render_shader_thumbnail_png};

/// Live engine telemetry surfaced in Lucent's Settings › Wallpaper tab.
#[derive(Debug, Clone, Default)]
pub struct WallpaperStatus {
    pub running: bool,
    pub attach_mode: Option<AttachMode>,
    pub active_monitors: usize,
    pub total_monitors: usize,
    pub paused_reason: Option<PauseReason>,
    pub deep_unloaded: bool,
    pub ram_buffered_videos: usize,
    pub last_error: Option<String>,
}

enum Command {
    Apply { settings: WallpaperSettings, library: Vec<WallpaperEntry> },
    Monitors(Vec<MonitorInfo>),
    GameMode(bool),
    DisplayPower(bool),
    SessionLocked(bool),
    PokeOcclusion,
    ExplorerRestarted,
    EnsureThumbnails(Vec<WallpaperEntry>),
    Shutdown,
}

/// Non-blocking handle owned by `lucent-app` to drive the background wallpaper thread.
pub struct WallpaperEngine {
    tx: Sender<Command>,
    status: Arc<Mutex<WallpaperStatus>>,
    thread: Option<JoinHandle<()>>,
}

impl WallpaperEngine {
    pub fn start(
        gpu: Gpu,
        settings: WallpaperSettings,
        library: Vec<WallpaperEntry>,
        monitors: Vec<MonitorInfo>,
        gaming: bool,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(WallpaperStatus { running: true, ..Default::default() }));
        let st_clone = status.clone();
        let thread = std::thread::Builder::new()
            .name("lucent-wallpaper".into())
            .spawn(move || {
                run_thread(gpu, settings, library, monitors, gaming, rx, st_clone);
            })
            .ok();
        Self { tx, status, thread }
    }

    pub fn apply(&self, settings: WallpaperSettings, library: Vec<WallpaperEntry>) {
        let _ = self.tx.send(Command::Apply { settings, library });
    }

    pub fn set_monitors(&self, monitors: Vec<MonitorInfo>) {
        let _ = self.tx.send(Command::Monitors(monitors));
    }

    pub fn set_gaming(&self, on: bool) {
        let _ = self.tx.send(Command::GameMode(on));
    }

    pub fn set_display_power(&self, on: bool) {
        let _ = self.tx.send(Command::DisplayPower(on));
    }

    pub fn set_session_locked(&self, locked: bool) {
        let _ = self.tx.send(Command::SessionLocked(locked));
    }

    pub fn poke_occlusion(&self) {
        let _ = self.tx.send(Command::PokeOcclusion);
    }

    pub fn explorer_restarted(&self) {
        let _ = self.tx.send(Command::ExplorerRestarted);
    }

    pub fn ensure_thumbnails(&self, entries: Vec<WallpaperEntry>) {
        let _ = self.tx.send(Command::EnsureThumbnails(entries));
    }

    pub fn status(&self) -> WallpaperStatus {
        self.status.lock().clone()
    }

    pub fn shutdown(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WallpaperEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Generate missing PNG thumbnails for built-in and custom WGSL shaders on the provided `Gpu`.
pub fn generate_missing_shader_thumbnails(gpu: &Gpu, entries: &[WallpaperEntry]) -> usize {
    let mut created = 0;
    for e in entries {
        if e.kind != WallpaperKind::Shader || e.thumb_name.is_empty() {
            continue;
        }
        let Some(thumb_path) = wallpapers::thumb_path(&e.thumb_name) else { continue };
        if thumb_path.is_file() {
            continue;
        }
        if e.id == LIQUID_RIBBON_ID {
            if let Ok(png) = render_ribbon_thumbnail_png(gpu) {
                if wallpapers::save_thumbnail_png(&e.thumb_name, &png).is_ok() {
                    created += 1;
                }
            }
            continue;
        }
        let src = if e.builtin {
            builtin_shader_source(&e.id).map(str::to_string)
        } else {
            wallpapers::file_path(e).and_then(|p| std::fs::read_to_string(p).ok())
        };
        let Some(src) = src else { continue };
        if let Ok(png) = render_shader_thumbnail_png(gpu, &src) {
            if wallpapers::save_thumbnail_png(&e.thumb_name, &png).is_ok() {
                created += 1;
            }
        }
    }
    created
}

enum MonitorBackend {
    None,
    /// Video uses a shared `VideoDecoder` keyed by wallpaper ID + its own DXGI swapchain.
    Video { wallpaper_id: String, swapchain: VideoSwapchain },
    Shader { surface: WgpuSurface, pipeline: ShaderPipeline },
    Ribbon { surface: WgpuSurface, renderer: RibbonRenderer },
    Image { surface: WgpuSurface, source: ImageSource },
}

struct MonitorSlot {
    info: MonitorInfo,
    window: WallpaperWindow,
    activity: MonitorActivity,
    backend: MonitorBackend,
    assigned_id: Option<String>,
    last_render: Instant,
}

struct EngineRuntime {
    gpu: Gpu,
    blitter: ImageBlitter,
    video_ctx: Option<VideoContext>,
    /// Shared video decoders keyed by wallpaper ID (Clone mode = 1 decoder for N monitors!).
    decoders: HashMap<String, VideoDecoder>,
    /// Saved playback timestamps across Game Mode deep unloads.
    saved_times: HashMap<String, f64>,
    host: Option<DesktopHost>,
    slots: Vec<MonitorSlot>,
    settings: WallpaperSettings,
    library: Vec<WallpaperEntry>,
    monitors: Vec<MonitorInfo>,
    power: PowerState,
    scanner: OcclusionScanner,
    last_occlusion_check: Instant,
    last_battery_check: Instant,
    deep_unloaded: bool,
    last_error: Option<String>,
    status: Arc<Mutex<WallpaperStatus>>,
}

impl EngineRuntime {
    fn new(
        gpu: Gpu,
        settings: WallpaperSettings,
        library: Vec<WallpaperEntry>,
        monitors: Vec<MonitorInfo>,
        gaming: bool,
        status: Arc<Mutex<WallpaperStatus>>,
    ) -> Self {
        let blitter = ImageBlitter::new(&gpu);
        let power = PowerState {
            display_off: false,
            session_locked: false,
            gaming,
            on_battery: power::on_battery(),
            rdp: is_remote_session(),
        };
        Self {
            gpu,
            blitter,
            video_ctx: None,
            decoders: HashMap::new(),
            saved_times: HashMap::new(),
            host: None,
            slots: Vec::new(),
            settings,
            library,
            monitors,
            power,
            scanner: OcclusionScanner::default(),
            last_occlusion_check: Instant::now() - Duration::from_secs(10),
            last_battery_check: Instant::now(),
            deep_unloaded: false,
            last_error: None,
            status,
        }
    }

    fn ensure_host(&mut self) -> bool {
        if self.host.is_some() && self.slots.iter().all(|s| s.window.is_alive()) {
            return true;
        }
        self.teardown_all_slots();
        match locate_desktop_host() {
            Ok(h) => {
                self.host = Some(h);
                self.last_error = None;
                true
            }
            Err(e) => {
                self.last_error = Some(e);
                self.publish_status();
                false
            }
        }
    }

    fn teardown_all_slots(&mut self) {
        self.slots.clear();
        self.decoders.clear();
        refresh_desktop_background();
    }

    fn desired_id_for(&self, mon_index: usize, mon_id: &str) -> Option<String> {
        if self.settings.multi_monitor_mode == "per_monitor" {
            self.settings
                .per_monitor
                .get(mon_id)
                .or_else(|| self.settings.per_monitor.get(&mon_index.to_string()))
                .cloned()
                .or_else(|| self.settings.active_id.clone())
        } else {
            self.settings.active_id.clone()
        }
    }

    fn find_entry(&self, id: &str) -> Option<&WallpaperEntry> {
        self.library.iter().find(|e| e.id == id)
    }

    fn rebuild_slots(&mut self) {
        if !self.settings.enabled || self.deep_unloaded {
            self.teardown_all_slots();
            self.publish_status();
            return;
        }
        if !self.ensure_host() {
            return;
        }
        let Some(host) = self.host else { return };

        // Rebuild windows if monitor count/ids changed or any window died.
        let need_windows = self.slots.len() != self.monitors.len()
            || self.slots.iter().zip(&self.monitors).any(|(s, m)| s.info.id != m.id || !s.window.is_alive());

        if need_windows {
            self.slots.clear();
            for m in &self.monitors {
                match WallpaperWindow::create(host, m.rect.to_win()) {
                    Ok(window) => {
                        self.slots.push(MonitorSlot {
                            info: m.clone(),
                            window,
                            activity: MonitorActivity::Active,
                            backend: MonitorBackend::None,
                            assigned_id: None,
                            last_render: Instant::now(),
                        });
                    }
                    Err(e) => {
                        self.last_error = Some(e);
                    }
                }
            }
        } else {
            for (slot, m) in self.slots.iter_mut().zip(&self.monitors) {
                if slot.info.rect != m.rect {
                    slot.window.reposition(host, m.rect.to_win());
                    match &mut slot.backend {
                        MonitorBackend::Video { swapchain, .. } => swapchain.resize(slot.window.width, slot.window.height),
                        MonitorBackend::Shader { surface, .. } => surface.resize(&self.gpu, slot.window.width, slot.window.height),
                        MonitorBackend::Ribbon { surface, renderer } => {
                            surface.resize(&self.gpu, slot.window.width, slot.window.height);
                            renderer.resize(&self.gpu, slot.window.width, slot.window.height);
                        }
                        MonitorBackend::Image { surface, source, .. } => {
                            surface.resize(&self.gpu, slot.window.width, slot.window.height);
                            source.mark_dirty();
                        }
                        MonitorBackend::None => {}
                    }
                }
                slot.info = m.clone();
                slot.window.ensure_z_order(host);
            }
        }

        // Bind desired wallpaper backends per slot.
        let mut used_video_ids: Vec<String> = Vec::new();
        let fit = FitMode::parse(&self.settings.fit);
        for idx in 0..self.slots.len() {
            let mon_id = self.slots[idx].info.id.clone();
            let desired = self.desired_id_for(idx, &mon_id);

            let unchanged = self.slots[idx].assigned_id == desired && !matches!(self.slots[idx].backend, MonitorBackend::None);
            if unchanged {
                if let MonitorBackend::Image { source, .. } = &mut self.slots[idx].backend {
                    // Re-blit once in case fit mode changed.
                    source.mark_dirty();
                }
                if let MonitorBackend::Video { wallpaper_id, .. } = &self.slots[idx].backend {
                    used_video_ids.push(wallpaper_id.clone());
                }
                continue;
            }

            self.slots[idx].backend = MonitorBackend::None;
            self.slots[idx].assigned_id = desired.clone();

            let Some(wp_id) = desired else {
                self.slots[idx].window.set_visible(false);
                continue;
            };
            let Some(entry) = self.find_entry(&wp_id).cloned() else {
                self.slots[idx].window.set_visible(false);
                continue;
            };

            self.slots[idx].window.set_visible(true);
            let hwnd = self.slots[idx].window.hwnd;
            let (w, h) = (self.slots[idx].window.width, self.slots[idx].window.height);

            match entry.kind {
                WallpaperKind::Video => {
                    let Some(path) = wallpapers::file_path(&entry) else {
                        self.last_error = Some(format!("Video file missing for {}", entry.name));
                        continue;
                    };
                    if self.video_ctx.is_none() {
                        match VideoContext::new() {
                            Ok(vc) => self.video_ctx = Some(vc),
                            Err(e) => {
                                self.last_error = Some(e);
                                continue;
                            }
                        }
                    }
                    let vc = self.video_ctx.as_ref().unwrap();
                    if !self.decoders.contains_key(&wp_id) {
                        let start_t = self.saved_times.remove(&wp_id);
                        match VideoDecoder::open(vc, &path, self.settings.ram_buffer_light_videos, start_t) {
                            Ok(dec) => {
                                self.decoders.insert(wp_id.clone(), dec);
                                self.last_error = None;
                            }
                            Err(e) => {
                                self.last_error = Some(e);
                                continue;
                            }
                        }
                    }
                    match vc.create_swapchain(hwnd, w, h) {
                        Ok(swapchain) => {
                            used_video_ids.push(wp_id.clone());
                            self.slots[idx].backend = MonitorBackend::Video { wallpaper_id: wp_id, swapchain };
                        }
                        Err(e) => self.last_error = Some(e),
                    }
                }
                WallpaperKind::Shader => {
                    if entry.id == LIQUID_RIBBON_ID {
                        match WgpuSurface::new(&self.gpu, hwnd, w, h) {
                            Ok(surface) => {
                                let renderer = RibbonRenderer::new(&self.gpu, surface.config.format, w, h);
                                self.slots[idx].backend = MonitorBackend::Ribbon { surface, renderer };
                                self.last_error = None;
                            }
                            Err(e) => {
                                self.slots[idx].window.set_visible(false);
                                self.last_error = Some(e);
                            }
                        }
                        continue;
                    }
                    let src = if entry.builtin {
                        builtin_shader_source(&entry.id).map(str::to_string)
                    } else {
                        wallpapers::file_path(&entry).and_then(|p| std::fs::read_to_string(p).ok())
                    };
                    let Some(src) = src else {
                        self.slots[idx].window.set_visible(false);
                        self.last_error = Some(format!("Shader source missing for {}", entry.name));
                        continue;
                    };
                    match WgpuSurface::new(&self.gpu, hwnd, w, h) {
                        Ok(surface) => match ShaderPipeline::compile(&self.gpu, &src, surface.config.format) {
                            Ok(pipeline) => {
                                self.slots[idx].backend = MonitorBackend::Shader { surface, pipeline };
                                self.last_error = None;
                            }
                            Err(e) => {
                                self.slots[idx].window.set_visible(false);
                                self.last_error = Some(e);
                            }
                        },
                        Err(e) => {
                            self.slots[idx].window.set_visible(false);
                            self.last_error = Some(e);
                        }
                    }
                }
                WallpaperKind::StaticImage | WallpaperKind::AnimatedImage => {
                    let Some(path) = wallpapers::file_path(&entry) else {
                        self.last_error = Some(format!("Image file missing for {}", entry.name));
                        continue;
                    };
                    let animated = entry.kind == WallpaperKind::AnimatedImage;
                    match WgpuSurface::new(&self.gpu, hwnd, w, h) {
                        Ok(mut surface) => match ImageSource::load(&self.gpu, &self.blitter, &path, animated) {
                            Ok(mut source) => {
                                let _ = source.render_if_due(&self.gpu, &mut self.blitter, &mut surface, fit);
                                self.slots[idx].backend = MonitorBackend::Image { surface, source };
                                self.last_error = None;
                            }
                            Err(e) => self.last_error = Some(e),
                        },
                        Err(e) => self.last_error = Some(e),
                    }
                }
            }
        }

        // Drop any video decoders that are no longer assigned to any monitor.
        self.decoders.retain(|id, _| used_video_ids.contains(id));
        if self.decoders.is_empty() {
            self.video_ctx = None;
        }

        self.refresh_occlusion(true);
        self.publish_status();
    }

    fn enter_deep_unload(&mut self) {
        if self.deep_unloaded {
            return;
        }
        self.deep_unloaded = true;
        // Preserve video timestamps so playback resumes seamlessly after exiting the game.
        for (id, dec) in &self.decoders {
            self.saved_times.insert(id.clone(), dec.current_time());
        }
        self.decoders.clear();
        self.video_ctx = None;
        for slot in &mut self.slots {
            slot.backend = MonitorBackend::None;
            slot.activity = MonitorActivity::DeepUnloaded;
            slot.window.set_visible(false);
        }
        refresh_desktop_background();
        working_set::trim_own_working_set();
        self.publish_status();
    }

    fn leave_deep_unload(&mut self) {
        if !self.deep_unloaded {
            return;
        }
        self.deep_unloaded = false;
        self.rebuild_slots();
    }

    fn refresh_occlusion(&mut self, force: bool) {
        let now = Instant::now();
        if !force && now.duration_since(self.last_occlusion_check) < Duration::from_millis(250) {
            return;
        }
        self.last_occlusion_check = now;
        if now.duration_since(self.last_battery_check) >= Duration::from_secs(5) {
            self.last_battery_check = now;
            self.power.on_battery = power::on_battery();
            self.power.rdp = is_remote_session();
        }

        let activities = self.scanner.evaluate(&self.monitors, &self.settings, self.power);
        let want_deep_unload = activities.iter().all(|a| *a == MonitorActivity::DeepUnloaded) && !activities.is_empty();
        if want_deep_unload {
            self.enter_deep_unload();
            return;
        } else if self.deep_unloaded {
            self.leave_deep_unload();
            return;
        }

        for (slot, act) in self.slots.iter_mut().zip(activities.iter().copied()) {
            slot.activity = act;
        }

        // Pause each shared video decoder if and only if ALL monitors using it are paused.
        for (wp_id, dec) in &mut self.decoders {
            let any_active = self.slots.iter().any(|s| {
                s.activity == MonitorActivity::Active
                    && matches!(&s.backend, MonitorBackend::Video { wallpaper_id, .. } if wallpaper_id == wp_id)
            });
            dec.set_paused(!any_active);
        }
        self.publish_status();
    }

    /// Steps active renderers and returns the optimal sleep duration before the next frame or check.
    fn tick_render(&mut self) -> Duration {
        if !self.settings.enabled || self.deep_unloaded || self.slots.is_empty() {
            return Duration::from_secs(3600);
        }
        let now = Instant::now();
        let fit = FitMode::parse(&self.settings.fit);

        // 1. Tick each active shared video decoder ONCE, then transfer to all visible monitors sharing it.
        let mut has_active_video = false;
        let video_ids: Vec<String> = self.decoders.keys().cloned().collect();
        for wp_id in video_ids {
            let any_active = self.slots.iter().any(|s| {
                s.activity == MonitorActivity::Active
                    && matches!(&s.backend, MonitorBackend::Video { wallpaper_id, .. } if wallpaper_id == &wp_id)
            });
            if !any_active {
                continue;
            }
            has_active_video = true;
            let tick_res = self.decoders.get_mut(&wp_id).map(|d| d.tick());
            match tick_res {
                Some(Ok(true)) => {
                    if let Some(dec) = self.decoders.get(&wp_id) {
                        for slot in &mut self.slots {
                            if slot.activity != MonitorActivity::Active {
                                continue;
                            }
                            if let MonitorBackend::Video { wallpaper_id, swapchain } = &slot.backend {
                                if wallpaper_id == &wp_id {
                                    if let Err(e) = dec.transfer_to(swapchain, fit) {
                                        self.last_error = Some(e);
                                    } else {
                                        slot.last_render = now;
                                    }
                                }
                            }
                        }
                    }
                }
                Some(Err(e)) => {
                    self.last_error = Some(e);
                    self.publish_status();
                }
                _ => {}
            }
        }

        // 2. Tick active WGSL shaders & images according to their frame pacing.
        let mut next_wake = Duration::from_millis(250);
        let mut any_continuous_work = has_active_video;

        for slot in &mut self.slots {
            if slot.activity != MonitorActivity::Active {
                continue;
            }
            match &mut slot.backend {
                MonitorBackend::Shader { surface, pipeline, .. } => {
                    any_continuous_work = true;
                    let target_fps = if self.settings.fps_limit == 0 {
                        slot.info.refresh_hz.clamp(30, 240)
                    } else {
                        self.settings.fps_limit.clamp(10, 240)
                    };
                    let interval = Duration::from_secs_f64(1.0 / target_fps as f64);
                    let elapsed = now.saturating_duration_since(slot.last_render);
                    if elapsed >= interval {
                        let dt = elapsed.as_secs_f32().min(0.25);
                        if let Err(e) = pipeline.render(&self.gpu, surface, dt) {
                            self.last_error = Some(e);
                        }
                        slot.last_render = now;
                        next_wake = next_wake.min(interval);
                    } else {
                        next_wake = next_wake.min(interval - elapsed);
                    }
                }
                MonitorBackend::Ribbon { surface, renderer } => {
                    any_continuous_work = true;
                    let target_fps = if self.settings.fps_limit == 0 {
                        slot.info.refresh_hz.clamp(30, 240)
                    } else {
                        self.settings.fps_limit.clamp(10, 240)
                    };
                    let interval = Duration::from_secs_f64(1.0 / target_fps as f64);
                    let elapsed = now.saturating_duration_since(slot.last_render);
                    if elapsed >= interval {
                        let dt = elapsed.as_secs_f32().min(0.25);
                        if let Err(e) = renderer.render(&self.gpu, surface, dt) {
                            self.last_error = Some(e);
                        }
                        slot.last_render = now;
                        next_wake = next_wake.min(interval);
                    } else {
                        next_wake = next_wake.min(interval - elapsed);
                    }
                }
                MonitorBackend::Image { surface, source, .. } => {
                    if let Err(e) = source.render_if_due(&self.gpu, &mut self.blitter, surface, fit) {
                        self.last_error = Some(e);
                    }
                    if let Some(due) = source.next_frame_due() {
                        any_continuous_work = true;
                        let wait = due.saturating_duration_since(Instant::now());
                        next_wake = next_wake.min(wait.max(Duration::from_millis(4)));
                    }
                }
                MonitorBackend::Video { .. } | MonitorBackend::None => {}
            }
        }

        if has_active_video {
            // Light 8 ms poll for OnVideoStreamTick (zero GPU work unless a new frame PTS arrived).
            next_wake = next_wake.min(Duration::from_millis(8));
        } else if !any_continuous_work {
            // Static image or all monitors paused -> wake only for periodic occlusion/battery check (or immediately on command!).
            return Duration::from_millis(300);
        }
        next_wake.max(Duration::from_millis(2))
    }

    fn publish_status(&self) {
        let active_monitors = self.slots.iter().filter(|s| s.activity == MonitorActivity::Active).count();
        let paused_reason = if active_monitors == 0 {
            self.slots.iter().find_map(|s| match s.activity {
                MonitorActivity::Paused(r) => Some(r),
                MonitorActivity::DeepUnloaded => Some(PauseReason::GameMode),
                MonitorActivity::Active => None,
            })
        } else {
            None
        };
        let ram_buffered_videos = self.decoders.values().filter(|d| d.in_ram).count();
        let mut st = self.status.lock();
        *st = WallpaperStatus {
            running: self.settings.enabled,
            attach_mode: self.host.map(|h| h.mode),
            active_monitors,
            total_monitors: self.slots.len(),
            paused_reason,
            deep_unloaded: self.deep_unloaded,
            ram_buffered_videos,
            last_error: self.last_error.clone(),
        };
    }
}

fn pump_win32_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn run_thread(
    gpu: Gpu,
    settings: WallpaperSettings,
    library: Vec<WallpaperEntry>,
    monitors: Vec<MonitorInfo>,
    gaming: bool,
    rx: Receiver<Command>,
    status: Arc<Mutex<WallpaperStatus>>,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    // Generate built-in shader thumbnails lazily on startup if missing.
    let _ = generate_missing_shader_thumbnails(&gpu, &library);

    let mut rt = EngineRuntime::new(gpu, settings, library, monitors, gaming, status);
    rt.rebuild_slots();

    loop {
        pump_win32_messages();

        let wait = rt.tick_render();
        let mut shutdown = false;

        // Wait up to `wait` for the next command (instant wakeup on foreground/game/settings changes!).
        let first = if rt.deep_unloaded || !rt.settings.enabled {
            rx.recv().ok()
        } else {
            rx.recv_timeout(wait).ok()
        };

        let handle_cmd = |cmd: Command, rt: &mut EngineRuntime| -> bool {
            match cmd {
                Command::Apply { settings, library } => {
                    let ram_changed = rt.settings.ram_buffer_light_videos != settings.ram_buffer_light_videos;
                    rt.settings = settings;
                    rt.library = library;
                    if ram_changed {
                        // Re-open active video decoders to apply the new RAM-buffering preference.
                        for (id, dec) in &rt.decoders {
                            rt.saved_times.insert(id.clone(), dec.current_time());
                        }
                        rt.decoders.clear();
                        for s in &mut rt.slots {
                            if matches!(s.backend, MonitorBackend::Video { .. }) {
                                s.backend = MonitorBackend::None;
                            }
                        }
                    }
                    rt.rebuild_slots();
                }
                Command::Monitors(monitors) => {
                    rt.monitors = monitors;
                    rt.rebuild_slots();
                }
                Command::GameMode(on) => {
                    rt.power.gaming = on;
                    rt.refresh_occlusion(true);
                }
                Command::DisplayPower(on) => {
                    rt.power.display_off = !on;
                    rt.refresh_occlusion(true);
                }
                Command::SessionLocked(locked) => {
                    rt.power.session_locked = locked;
                    rt.refresh_occlusion(true);
                }
                Command::PokeOcclusion => {
                    rt.refresh_occlusion(true);
                }
                Command::ExplorerRestarted => {
                    rt.host = None;
                    rt.teardown_all_slots();
                    // Give Explorer a moment to recreate Progman / SHELLDLL_DefView.
                    std::thread::sleep(Duration::from_millis(400));
                    rt.rebuild_slots();
                }
                Command::EnsureThumbnails(entries) => {
                    let _ = generate_missing_shader_thumbnails(&rt.gpu, &entries);
                }
                Command::Shutdown => return true,
            }
            false
        };

        if let Some(cmd) = first {
            if handle_cmd(cmd, &mut rt) {
                shutdown = true;
            }
        }
        // Drain any burst of queued commands before next render.
        while !shutdown {
            match rx.try_recv() {
                Ok(cmd) => {
                    if handle_cmd(cmd, &mut rt) {
                        shutdown = true;
                    }
                }
                Err(_) => break,
            }
        }
        if shutdown {
            break;
        }

        rt.refresh_occlusion(false);
    }

    rt.teardown_all_slots();
    drop(rt);
    unsafe {
        CoUninitialize();
    }
}
