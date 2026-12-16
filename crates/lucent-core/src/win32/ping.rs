//! Demand-driven IPv4 ICMP ping monitor (`IcmpSendEcho2`, no admin rights) and on-demand
//! download-only speed test (Cloudflare edge, streamed via `resp.chunk().await` and discarded).
//!
//! Performance invariant: when no `ping` widget is visible on any dock (`set_demand(false)`),
//! the worker thread exits completely (0 threads, 0 CPU, ~0 RAM).

use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use serde::Serialize;
use windows::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, GetBestInterface, GetBestRoute2,
    ICMP_ECHO_REPLY, IP_ADAPTER_ADDRESSES_LH, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho2,
    MIB_IPFORWARD_ROW2,
};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKADDR_INET};

use crate::events::Sink;
use crate::providers::api_poller;

/// Sentinel value in the 60-sample ring buffer indicating a lost packet / timeout.
pub const LOSS_SENTINEL: u16 = 0xFFFF;
/// Number of samples retained in the ring buffer.
pub const RING_CAP: usize = 60;
/// ICMP echo timeout in milliseconds.
const ICMP_TIMEOUT_MS: u32 = 1000;
/// Speedtest caps: 25 MB or 8 seconds.
const SPEEDTEST_MAX_BYTES: u64 = 25 * 1024 * 1024;
const SPEEDTEST_MAX_SECS: f64 = 8.0;
const SPEEDTEST_URL: &str = "https://speed.cloudflare.com/__down?bytes=25000000";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingTarget {
    Cloudflare,
    Google,
    Gateway,
    Custom(String),
}

impl PingTarget {
    pub fn parse(target: &str, custom_host: &str) -> Self {
        match target.trim().to_ascii_lowercase().as_str() {
            "8.8.8.8" | "google" => Self::Google,
            "gateway" | "router" => Self::Gateway,
            "custom" => Self::Custom(custom_host.trim().to_string()),
            _ => Self::Cloudflare,
        }
    }

    pub fn as_key(&self) -> &'static str {
        match self {
            Self::Cloudflare => "1.1.1.1",
            Self::Google => "8.8.8.8",
            Self::Gateway => "gateway",
            Self::Custom(_) => "custom",
        }
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Cloudflare => "1.1.1.1".into(),
            Self::Google => "8.8.8.8".into(),
            Self::Gateway => "Gateway".into(),
            Self::Custom(h) if !h.is_empty() => h.clone(),
            Self::Custom(_) => "1.1.1.1".into(),
        }
    }
}

/// Normalizes the ping interval to one of the supported presets (1, 2 or 5 s; default 1 s).
pub fn normalize_interval(secs: u32) -> u32 {
    match secs {
        2 => 2,
        5 => 5,
        _ => 1,
    }
}

/// Fixed-capacity ring buffer of 60 ping samples (`u16` milliseconds, `LOSS_SENTINEL` = lost).
#[derive(Debug, Clone)]
pub struct PingRing {
    buf: [u16; RING_CAP],
    head: usize,
    len: usize,
}

impl Default for PingRing {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PingStats {
    pub current: Option<u16>,
    pub last_loss: bool,
    pub avg: Option<f32>,
    pub min: Option<u16>,
    pub max: Option<u16>,
    pub jitter: Option<f32>,
    pub loss_pct: f32,
}

impl PingRing {
    pub fn new() -> Self {
        Self { buf: [0; RING_CAP], head: 0, len: 0 }
    }

    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    pub fn push(&mut self, rtt: u16) {
        self.buf[self.head] = rtt;
        self.head = (self.head + 1) % RING_CAP;
        if self.len < RING_CAP {
            self.len += 1;
        }
    }

    /// Samples in chronological order (oldest first).
    pub fn samples(&self) -> Vec<u16> {
        let mut out = Vec::with_capacity(self.len);
        let start = if self.len < RING_CAP { 0 } else { self.head };
        for i in 0..self.len {
            out.push(self.buf[(start + i) % RING_CAP]);
        }
        out
    }

    pub fn stats(&self) -> PingStats {
        if self.len == 0 {
            return PingStats::default();
        }
        let samples = self.samples();
        let last = *samples.last().unwrap();
        let last_loss = last == LOSS_SENTINEL;
        let current = (!last_loss).then_some(last);

        let mut sum = 0u64;
        let mut ok_count = 0u32;
        let mut min = u16::MAX;
        let mut max = 0u16;
        let mut jitter_sum = 0u64;
        let mut jitter_pairs = 0u32;
        let mut prev_ok: Option<u16> = None;

        for &s in &samples {
            if s == LOSS_SENTINEL {
                prev_ok = None;
                continue;
            }
            sum += s as u64;
            ok_count += 1;
            min = min.min(s);
            max = max.max(s);
            if let Some(p) = prev_ok {
                jitter_sum += (s as i32 - p as i32).unsigned_abs() as u64;
                jitter_pairs += 1;
            }
            prev_ok = Some(s);
        }

        let lost = samples.len() as u32 - ok_count;
        let loss_pct = (lost as f32 * 100.0) / samples.len() as f32;
        PingStats {
            current,
            last_loss,
            avg: (ok_count > 0).then(|| sum as f32 / ok_count as f32),
            min: (ok_count > 0).then_some(min),
            max: (ok_count > 0).then_some(max),
            jitter: (jitter_pairs > 0).then(|| jitter_sum as f32 / jitter_pairs as f32),
            loss_pct,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PingSnapshot {
    pub target: String,
    pub host: String,
    pub label: String,
    pub resolved_ip: Option<String>,
    pub interval_secs: u32,
    pub current_ms: Option<u16>,
    pub last_loss: bool,
    pub avg_ms: Option<f32>,
    pub min_ms: Option<u16>,
    pub max_ms: Option<u16>,
    pub jitter_ms: Option<f32>,
    pub loss_pct: f32,
    pub samples: Vec<u16>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Config {
    target: String,
    host: String,
    interval_secs: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self { target: "1.1.1.1".into(), host: String::new(), interval_secs: 1 }
    }
}

struct Shared {
    wanted: bool,
    running: bool,
    config: Config,
    config_gen: u64,
    sink: Option<Sink>,
}

static STATE: Lazy<(Mutex<Shared>, Condvar)> = Lazy::new(|| {
    (
        Mutex::new(Shared {
            wanted: false,
            running: false,
            config: Config::default(),
            config_gen: 0,
            sink: None,
        }),
        Condvar::new(),
    )
});

/// Updates ping target / custom host / interval. If the target or host changed, the running
/// worker immediately resets its ring buffer and re-resolves the destination IP.
pub fn configure(target: &str, host: &str, interval_secs: u32) {
    let next = Config {
        target: PingTarget::parse(target, host).as_key().to_string(),
        host: host.trim().to_string(),
        interval_secs: normalize_interval(interval_secs),
    };
    let (lock, cv) = &*STATE;
    let mut st = lock.lock().unwrap();
    if st.config != next {
        st.config = next;
        st.config_gen = st.config_gen.wrapping_add(1);
        cv.notify_all();
    }
}

/// Demand-driven lifecycle: spawns the ping thread when `wanted` becomes `true`,
/// and wakes it to exit cleanly (0 threads) when `wanted` becomes `false`.
pub fn set_demand(wanted: bool, sink: Sink) {
    let (lock, cv) = &*STATE;
    let mut st = lock.lock().unwrap();
    st.sink = Some(sink);
    st.wanted = wanted;
    if wanted && !st.running {
        st.running = true;
        drop(st);
        let _ = std::thread::Builder::new()
            .name("lucent-ping".into())
            .stack_size(256 * 1024)
            .spawn(worker_loop);
    } else {
        cv.notify_all();
    }
}

fn worker_loop() {
    let handle = unsafe { IcmpCreateFile() };
    let icmp_ok = handle.is_ok() && handle.as_ref().is_ok_and(|h| *h != INVALID_HANDLE_VALUE && !h.is_invalid());
    let icmp_handle = handle.ok();

    let mut ring = PingRing::new();
    let mut last_gen = u64::MAX;
    let mut last_target = String::new();
    let mut last_host = String::new();
    let mut cached_ip: Option<Ipv4Addr> = None;

    loop {
        let (cfg, epoch, sink) = {
            let (lock, _) = &*STATE;
            let mut st = lock.lock().unwrap();
            if !st.wanted {
                st.running = false;
                break;
            }
            (st.config.clone(), st.config_gen, st.sink.clone())
        };

        let target_changed = epoch != last_gen && (cfg.target != last_target || cfg.host != last_host);
        if target_changed || last_gen == u64::MAX {
            ring.clear();
            cached_ip = None;
            last_target = cfg.target.clone();
            last_host = cfg.host.clone();
        }
        last_gen = epoch;

        let parsed = PingTarget::parse(&cfg.target, &cfg.host);
        let mut error = None;
        if cached_ip.is_none() {
            match resolve_target(&parsed) {
                Ok(ip) => cached_ip = Some(ip),
                Err(e) => error = Some(e),
            }
        }

        if let (Some(h), Some(ip)) = (icmp_handle.filter(|_| icmp_ok), cached_ip) {
            match icmp_ping(h, ip, ICMP_TIMEOUT_MS) {
                Some(ms) => ring.push(ms),
                None => {
                    ring.push(LOSS_SENTINEL);
                    // For gateway target, allow re-resolving next time if route changed.
                    if matches!(parsed, PingTarget::Gateway) {
                        cached_ip = None;
                    }
                }
            }
        } else {
            ring.push(LOSS_SENTINEL);
            if !icmp_ok && error.is_none() {
                error = Some("IcmpCreateFile failed".into());
            }
        }

        if let Some(sink) = sink {
            let stats = ring.stats();
            let snap = PingSnapshot {
                target: cfg.target.clone(),
                host: cfg.host.clone(),
                label: parsed.display_label(),
                resolved_ip: cached_ip.map(|ip| ip.to_string()),
                interval_secs: cfg.interval_secs,
                current_ms: stats.current,
                last_loss: stats.last_loss,
                avg_ms: stats.avg,
                min_ms: stats.min,
                max_ms: stats.max,
                jitter_ms: stats.jitter,
                loss_pct: stats.loss_pct,
                samples: ring.samples(),
                error,
            };
            if let Ok(v) = serde_json::to_value(snap) {
                sink.emit("ping:state", v);
            }
        }

        // Wait on Condvar so shutdown or config changes wake immediately without polling.
        let wait = Duration::from_secs(cfg.interval_secs as u64);
        let (lock, cv) = &*STATE;
        let st = lock.lock().unwrap();
        if !st.wanted {
            let mut st = st;
            st.running = false;
            break;
        }
        if st.config_gen != epoch {
            continue;
        }
        let (mut st, _) = cv.wait_timeout(st, wait).unwrap();
        if !st.wanted {
            st.running = false;
            break;
        }
    }

    if let Some(h) = icmp_handle.filter(|_| icmp_ok) {
        unsafe {
            let _ = IcmpCloseHandle(h);
        }
    }
}

/// Resolves the target into an IPv4 address (once, cached until target/host changes).
fn resolve_target(target: &PingTarget) -> Result<Ipv4Addr, String> {
    match target {
        PingTarget::Cloudflare => Ok(Ipv4Addr::new(1, 1, 1, 1)),
        PingTarget::Google => Ok(Ipv4Addr::new(8, 8, 8, 8)),
        PingTarget::Gateway => default_gateway_ipv4().ok_or_else(|| "no default gateway".to_string()),
        PingTarget::Custom(host) => {
            let h = host.trim();
            if h.is_empty() {
                return Ok(Ipv4Addr::new(1, 1, 1, 1));
            }
            if let Ok(ip) = h.parse::<Ipv4Addr>() {
                return Ok(ip);
            }
            let addrs = (h, 0u16).to_socket_addrs().map_err(|e| format!("DNS error: {e}"))?;
            for addr in addrs {
                if let SocketAddr::V4(v4) = addr {
                    return Ok(*v4.ip());
                }
            }
            Err("no IPv4 address found".to_string())
        }
    }
}

/// Finds the IPv4 default gateway using `GetBestRoute2` (AF_INET to 0.0.0.0), with
/// `GetAdaptersAddresses` fallback.
pub fn default_gateway_ipv4() -> Option<Ipv4Addr> {
    unsafe {
        let mut dest = SOCKADDR_INET::default();
        dest.Ipv4 = SOCKADDR_IN {
            sin_family: AF_INET,
            ..Default::default()
        };
        let mut route = MIB_IPFORWARD_ROW2::default();
        let mut best_src = SOCKADDR_INET::default();
        let err = GetBestRoute2(None, 0, None, &dest, 0, &mut route, &mut best_src);
        if err.0 == 0 && route.NextHop.si_family == AF_INET {
            let bytes = route.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes();
            let ip = Ipv4Addr::from(bytes);
            if !ip.is_unspecified() {
                return Some(ip);
            }
        }
    }
    gateway_from_adapters()
}

fn gateway_from_adapters() -> Option<Ipv4Addr> {
    let mut best_idx = 0u32;
    let best = unsafe { GetBestInterface(u32::from_ne_bytes([1, 1, 1, 1]), &mut best_idx) } == 0;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_INCLUDE_GATEWAYS;
    let mut size: u32 = 16 * 1024;
    for _ in 0..3 {
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let head = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        let err = unsafe { GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(head), &mut size) };
        if err == windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW.0 {
            continue;
        }
        if err != 0 {
            return None;
        }
        let mut fallback = None;
        let mut cur = head as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            let a = unsafe { &*cur };
            let idx = unsafe { a.Anonymous1.Anonymous.IfIndex };
            let mut gw = a.FirstGatewayAddress;
            while !gw.is_null() {
                let g = unsafe { &*gw };
                if !g.Address.lpSockaddr.is_null() {
                    let sa = unsafe { &*g.Address.lpSockaddr };
                    if sa.sa_family == AF_INET {
                        let sin = unsafe { &*(g.Address.lpSockaddr as *const SOCKADDR_IN) };
                        let ip = Ipv4Addr::from(unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes());
                        if !ip.is_unspecified() {
                            if best && idx == best_idx {
                                return Some(ip);
                            }
                            if fallback.is_none() {
                                fallback = Some(ip);
                            }
                        }
                    }
                }
                gw = g.Next;
            }
            cur = a.Next;
        }
        return fallback;
    }
    None
}

/// Sends a single IPv4 ICMP Echo Request via `IcmpSendEcho2` and returns RTT in ms (capped at 65534).
fn icmp_ping(handle: HANDLE, ip: Ipv4Addr, timeout_ms: u32) -> Option<u16> {
    let payload = b"lucent-ping-0123";
    let dest = u32::from_ne_bytes(ip.octets());
    // Reply buffer must hold ICMP_ECHO_REPLY + payload + 8 bytes ICMP error overhead + IO_STATUS_BLOCK.
    let mut reply_buf = [0u8; 128];
    let count = unsafe {
        IcmpSendEcho2(
            handle,
            None,
            None,
            None,
            dest,
            payload.as_ptr().cast(),
            payload.len() as u16,
            None,
            reply_buf.as_mut_ptr().cast(),
            reply_buf.len() as u32,
            timeout_ms,
        )
    };
    if count == 0 {
        return None;
    }
    let reply = unsafe { &*(reply_buf.as_ptr() as *const ICMP_ECHO_REPLY) };
    // IP_SUCCESS == 0
    if reply.Status != 0 {
        return None;
    }
    Some(reply.RoundTripTime.min((LOSS_SENTINEL - 1) as u32) as u16)
}

// ---------------------------------------------------------------------------------------------
// On-demand Download Speedtest (Cloudflare edge, streaming chunk discard, cancellable)
// ---------------------------------------------------------------------------------------------

static SPEEDTEST_RUNNING: AtomicBool = AtomicBool::new(false);
static SPEEDTEST_CANCEL: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedtestState {
    pub running: bool,
    pub progress: f32,
    pub mbps: Option<f64>,
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub done: bool,
    pub cancelled: bool,
    pub error: Option<String>,
}

pub fn cancel_speedtest() {
    SPEEDTEST_CANCEL.store(true, Ordering::SeqCst);
}

pub fn start_speedtest(host: crate::host::HostRef, rt: &tokio::runtime::Handle) {
    if SPEEDTEST_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    SPEEDTEST_CANCEL.store(false, Ordering::SeqCst);
    rt.spawn(async move {
        let emit = |s: &SpeedtestState| {
            if let Ok(v) = serde_json::to_value(s) {
                host.emit("ping:speedtest", v);
            }
        };
        emit(&SpeedtestState {
            running: true,
            progress: 0.0,
            mbps: None,
            bytes: 0,
            elapsed_ms: 0,
            done: false,
            cancelled: false,
            error: None,
        });

        let result = run_speedtest_inner(host.clone()).await;
        SPEEDTEST_RUNNING.store(false, Ordering::SeqCst);

        match result {
            Ok(final_state) => emit(&final_state),
            Err(err) => emit(&SpeedtestState {
                running: false,
                progress: 0.0,
                mbps: None,
                bytes: 0,
                elapsed_ms: 0,
                done: false,
                cancelled: SPEEDTEST_CANCEL.load(Ordering::SeqCst),
                error: Some(err),
            }),
        }
    });
}

async fn run_speedtest_inner(host: crate::host::HostRef) -> Result<SpeedtestState, String> {
    let mut resp = api_poller::CLIENT
        .get(SPEEDTEST_URL)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| format!("Network error: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }

    let start = Instant::now();
    let mut last_emit = Instant::now();
    let mut total_bytes = 0u64;

    loop {
        if SPEEDTEST_CANCEL.load(Ordering::SeqCst) {
            let elapsed = start.elapsed().as_secs_f64();
            let mbps = (elapsed > 0.05 && total_bytes > 0).then(|| (total_bytes as f64 * 8.0) / (elapsed * 1_000_000.0));
            return Ok(SpeedtestState {
                running: false,
                progress: 0.0,
                mbps,
                bytes: total_bytes,
                elapsed_ms: (elapsed * 1000.0) as u64,
                done: false,
                cancelled: true,
                error: None,
            });
        }

        let elapsed = start.elapsed().as_secs_f64();
        if elapsed >= SPEEDTEST_MAX_SECS || total_bytes >= SPEEDTEST_MAX_BYTES {
            break;
        }

        let remaining = Duration::from_secs_f64((SPEEDTEST_MAX_SECS - elapsed).max(0.05));
        let chunk = match tokio::time::timeout(remaining, resp.chunk()).await {
            Ok(Ok(Some(c))) => c,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => return Err(format!("Read error: {e}")),
            Err(_) => break,
        };
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        drop(chunk);

        if last_emit.elapsed() >= Duration::from_millis(120) {
            last_emit = Instant::now();
            let dt = start.elapsed().as_secs_f64().max(0.001);
            let mbps = (total_bytes as f64 * 8.0) / (dt * 1_000_000.0);
            let prog = (total_bytes as f32 / SPEEDTEST_MAX_BYTES as f32).max((dt / SPEEDTEST_MAX_SECS) as f32).clamp(0.0, 0.99);
            let st = SpeedtestState {
                running: true,
                progress: prog,
                mbps: Some(mbps),
                bytes: total_bytes,
                elapsed_ms: (dt * 1000.0) as u64,
                done: false,
                cancelled: false,
                error: None,
            };
            if let Ok(v) = serde_json::to_value(st) {
                host.emit("ping:speedtest", v);
            }
        }
    }

    let elapsed = start.elapsed().as_secs_f64().max(0.001);
    let mbps = (total_bytes as f64 * 8.0) / (elapsed * 1_000_000.0);
    Ok(SpeedtestState {
        running: false,
        progress: 1.0,
        mbps: Some(mbps),
        bytes: total_bytes,
        elapsed_ms: (elapsed * 1000.0) as u64,
        done: true,
        cancelled: false,
        error: None,
    })
}

/// Ensures `FreeMibTable` isn't left unused if referenced later.
#[allow(dead_code)]
fn _keep_imports() {
    let _ = FreeMibTable;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_computes_avg_min_max_jitter_and_loss() {
        let mut r = PingRing::new();
        // Samples: 10, 20, 14, LOSS, 30, 36
        // Successes: 10, 20, 14, 30, 36 -> count 5, sum 110 -> avg 22.0, min 10, max 36
        // Adjacent success pairs: (10,20)->10, (20,14)->6, (30,36)->6 -> jitter = 22/3
        // Loss: 1 / 6 = 16.6667%
        for s in [10, 20, 14, LOSS_SENTINEL, 30, 36] {
            r.push(s);
        }
        let st = r.stats();
        assert_eq!(st.current, Some(36));
        assert!(!st.last_loss);
        assert_eq!(st.min, Some(10));
        assert_eq!(st.max, Some(36));
        assert!((st.avg.unwrap() - 22.0).abs() < 1e-4);
        assert!((st.jitter.unwrap() - (22.0 / 3.0)).abs() < 1e-4);
        assert!((st.loss_pct - (100.0 / 6.0)).abs() < 1e-3);
    }

    #[test]
    fn ring_wraps_at_60_and_clears_on_target_reset() {
        let mut r = PingRing::new();
        for i in 0..80u16 {
            r.push(i);
        }
        let samples = r.samples();
        assert_eq!(samples.len(), RING_CAP);
        assert_eq!(samples[0], 20);
        assert_eq!(samples[RING_CAP - 1], 79);

        r.push(LOSS_SENTINEL);
        let st = r.stats();
        assert_eq!(st.current, None);
        assert!(st.last_loss);

        r.clear();
        assert!(r.samples().is_empty());
        assert_eq!(r.stats(), PingStats::default());
    }

    #[test]
    fn parses_targets_and_intervals() {
        assert_eq!(PingTarget::parse("1.1.1.1", ""), PingTarget::Cloudflare);
        assert_eq!(PingTarget::parse("8.8.8.8", ""), PingTarget::Google);
        assert_eq!(PingTarget::parse("gateway", ""), PingTarget::Gateway);
        assert_eq!(PingTarget::parse("custom", "  example.com "), PingTarget::Custom("example.com".into()));
        assert_eq!(PingTarget::parse("unknown", ""), PingTarget::Cloudflare);

        assert_eq!(normalize_interval(1), 1);
        assert_eq!(normalize_interval(2), 2);
        assert_eq!(normalize_interval(5), 5);
        assert_eq!(normalize_interval(99), 1);
    }
}
