//! Local LAN HTTP + WebSocket Phone Link server (Variant A).
//!
//! - Zero background threads until the user explicitly turns Phone Link on while the widget is in the dock.
//! - Binds to the default-route LAN IPv4 (skipping WSL/Docker/VPN adapters) on fixed port 47800 (fallback 47801..=47810).
//! - Blocking `accept()` loop + short-lived worker threads capped at 8 concurrent connections.
//! - Sync `tungstenite` (no TLS) for WebSocket; raw streaming file upload/download (256 MB cap, 64 KB chunks, 0 RAM buffering).
//! - Security: 32-byte random session token verified on EVERY HTTP & WS endpoint; private LAN subnets only (`10/8`, `172.16/12`, `192.168/16`).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::json;
use tungstenite::Message;
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    GetBestInterface, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

use crate::events::Sink;
use crate::win32::media_smtc::{self, MediaCommand};
use crate::win32::power::{self, PowerAction};
use crate::win32::{audio, clipboard};

pub const PORT_START: u16 = 47800;
pub const PORT_END: u16 = 47810;
pub const MAX_UPLOAD_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 8;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const STREAM_BUF_SIZE: usize = 64 * 1024;

const ASSET_INDEX: &[u8] = include_bytes!("assets/index.html");
const ASSET_APP_JS: &[u8] = include_bytes!("assets/app.js");
const ASSET_MANIFEST: &[u8] = include_bytes!("assets/manifest.json");

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedFile {
    pub id: String,
    pub name: String,
    pub size: u64,
    #[serde(skip)]
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneLinkStatus {
    pub running: bool,
    pub ip: Option<String>,
    pub port: Option<u16>,
    pub url: Option<String>,
    pub qr_url: Option<String>,
    pub connected_clients: usize,
    pub shared_count: usize,
    pub error: Option<String>,
}

struct ServerState {
    running: bool,
    ip: Option<Ipv4Addr>,
    port: Option<u16>,
    token: String,
    folder: PathBuf,
    sink: Option<Sink>,
    shared_files: Vec<SharedFile>,
    last_pc_text: String,
    ws_clients: HashMap<u64, mpsc::Sender<String>>,
    error: Option<String>,
}

impl Default for ServerState {
    fn default() -> Self {
        Self {
            running: false,
            ip: None,
            port: None,
            token: String::new(),
            folder: default_phone_link_folder(),
            sink: None,
            shared_files: Vec::new(),
            last_pc_text: String::new(),
            ws_clients: HashMap::new(),
            error: None,
        }
    }
}

static STATE: Lazy<Mutex<ServerState>> = Lazy::new(|| Mutex::new(ServerState::default()));
static STOP_FLAG: AtomicBool = AtomicBool::new(false);
static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);
static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_FILE_ID: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------------------------
// Security, HTTP parsing & filename sanitization (unit-tested)
// ---------------------------------------------------------------------------------------------

/// Generates a cryptographically random 32-byte session token encoded as 64 lowercase hex chars.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    let ok = unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.is_ok();
    if !ok {
        // Fallback mixing high-resolution clock + stack address if BCrypt unexpectedly fails.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = ((t >> ((i % 16) * 8)) as u8).wrapping_add((i as u8).wrapping_mul(37));
        }
    }
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Constant-time token comparison.
pub fn verify_token(expected: &str, provided: &str) -> bool {
    let a = expected.as_bytes();
    let b = provided.as_bytes();
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Allows only RFC 1918 private LAN IPv4 subnets (`10/8`, `172.16/12`, `192.168/16`) + `127.0.0.1`.
pub fn is_private_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168) || v4.is_loopback()
        }
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

/// Enforces the 256 MB upload limit.
pub fn check_upload_limit(size: u64) -> Result<(), &'static str> {
    if size > MAX_UPLOAD_BYTES {
        Err("file exceeds 256 MB limit")
    } else {
        Ok(())
    }
}

/// Sanitizes an untrusted filename from a phone upload:
/// - Strips all path components (protects against `../`, `..\\`, absolute paths)
/// - Replaces Windows-forbidden characters (`<>:"/\|?*` and control chars)
/// - Neutralizes reserved Windows device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`)
/// - Trims trailing dots/spaces and ensures a non-empty safe name.
pub fn sanitize_filename(raw: &str) -> String {
    let decoded = percent_decode(raw);
    let base = decoded
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let mut clean: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    while clean.ends_with('.') || clean.ends_with(' ') {
        clean.pop();
    }
    while clean.starts_with('.') {
        clean.remove(0);
    }
    let clean = clean.trim().to_string();
    if clean.is_empty() || clean == "." || clean == ".." {
        return "file.bin".into();
    }
    let stem = clean.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    );
    let mut out = if reserved { format!("_{clean}") } else { clean };
    if out.len() > 180 {
        while out.len() > 180 {
            out.pop();
        }
    }
    out
}

/// Picks a non-colliding file path inside `dir` (never overwrites an existing file).
pub fn unique_path(dir: &Path, safe_name: &str) -> PathBuf {
    let candidate = dir.join(safe_name);
    if !candidate.exists() {
        return candidate;
    }
    let p = Path::new(safe_name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = p.extension().and_then(|s| s.to_str());
    for i in 1..10_000u32 {
        let name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({i}).{e}"),
            _ => format!("{stem} ({i})"),
        };
        let next = dir.join(name);
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!("{stem}_{}", chrono::Utc::now().timestamp_millis()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
}

impl HttpRequest {
    pub fn token(&self) -> Option<&str> {
        self.headers
            .get("x-token")
            .map(String::as_str)
            .or_else(|| self.query.get("token").map(String::as_str))
    }

    pub fn content_length(&self) -> u64 {
        self.headers
            .get("content-length")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0)
    }
}

/// Parses an HTTP/1.x request head (everything up to `\r\n\r\n`).
pub fn parse_http_request(head: &[u8]) -> Result<HttpRequest, &'static str> {
    let text = std::str::from_utf8(head).map_err(|_| "non-UTF8 HTTP headers")?;
    let mut lines = text.split("\r\n");
    let req_line = lines.next().ok_or("empty HTTP request")?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or("missing method")?.to_ascii_uppercase();
    let raw_target = parts.next().ok_or("missing path")?;
    let _version = parts.next().ok_or("missing HTTP version")?;

    let (path, query_str) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q)),
        None => (raw_target.to_string(), None),
    };
    let mut query = HashMap::new();
    if let Some(qs) = query_str {
        for pair in qs.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            query.insert(percent_decode(k), percent_decode(v));
        }
    }
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(HttpRequest { method, path, query, headers })
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(hi), Some(lo)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        } else if b[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Default-route LAN IPv4 discovery & folder resolution
// ---------------------------------------------------------------------------------------------

pub fn default_phone_link_folder() -> PathBuf {
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None) {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const core::ffi::c_void));
            if let Some(dir) = s {
                return PathBuf::from(dir).join("Lucent");
            }
        }
    }
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Downloads")
        .join("Lucent")
}

pub fn resolve_folder(configured: &str) -> PathBuf {
    let t = configured.trim();
    if t.is_empty() {
        default_phone_link_folder()
    } else {
        PathBuf::from(t)
    }
}

/// Finds the private LAN IPv4 address of the interface holding the default route (skipping WSL/Docker/VPN).
pub fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    let mut best_idx = 0u32;
    let has_best = unsafe { GetBestInterface(u32::from_ne_bytes([8, 8, 8, 8]), &mut best_idx) } == 0;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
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
        let mut physical_fallback: Option<Ipv4Addr> = None;
        let mut cur = head as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            let a = unsafe { &*cur };
            if a.OperStatus == IfOperStatusUp {
                let idx = unsafe { a.Anonymous1.Anonymous.IfIndex };
                let name = unsafe { a.FriendlyName.to_string() }.unwrap_or_default().to_ascii_lowercase();
                let is_virtual = name.contains("wsl") || name.contains("docker") || name.contains("vethernet") || name.contains("hyper-v") || name.contains("tailscale") || name.contains("zerotier") || name.contains("vpn");
                let is_physical = matches!(a.IfType, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211) && !is_virtual;
                let mut uni = a.FirstUnicastAddress;
                while !uni.is_null() {
                    let u = unsafe { &*uni };
                    if !u.Address.lpSockaddr.is_null() {
                        let sa = unsafe { &*u.Address.lpSockaddr };
                        if sa.sa_family == AF_INET {
                            let sin = unsafe { &*(u.Address.lpSockaddr as *const SOCKADDR_IN) };
                            let ip = Ipv4Addr::from(unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes());
                            if is_private_lan(IpAddr::V4(ip)) && !ip.is_loopback() {
                                if has_best && idx == best_idx && !is_virtual {
                                    return Some(ip);
                                }
                                if is_physical && physical_fallback.is_none() {
                                    physical_fallback = Some(ip);
                                }
                            }
                        }
                    }
                    uni = u.Next;
                }
            }
            cur = a.Next;
        }
        return physical_fallback;
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Public server control API
// ---------------------------------------------------------------------------------------------

pub fn is_running() -> bool {
    STATE.lock().running
}

pub fn set_folder(configured: &str) {
    STATE.lock().folder = resolve_folder(configured);
}

pub fn status() -> PhoneLinkStatus {
    let st = STATE.lock();
    let (url, qr_url) = match (st.running, st.ip, st.port) {
        (true, Some(ip), Some(port)) => {
            let base = format!("http://{ip}:{port}");
            let qr = format!("{base}/?token={}", st.token);
            (Some(base), Some(qr))
        }
        _ => (None, None),
    };
    PhoneLinkStatus {
        running: st.running,
        ip: st.ip.map(|i| i.to_string()),
        port: st.port,
        url,
        qr_url,
        connected_clients: st.ws_clients.len(),
        shared_count: st.shared_files.len(),
        error: st.error.clone(),
    }
}

fn emit_status() {
    let sink = STATE.lock().sink.clone();
    if let Some(sink) = sink {
        if let Ok(v) = serde_json::to_value(status()) {
            sink.emit("phone_link:state", v);
        }
    }
}

pub fn start(sink: Sink, folder_setting: &str) {
    {
        let mut st = STATE.lock();
        st.sink = Some(sink);
        st.folder = resolve_folder(folder_setting);
        if st.running {
            drop(st);
            emit_status();
            return;
        }
    }

    let Some(ip) = detect_lan_ipv4() else {
        let mut st = STATE.lock();
        st.running = false;
        st.error = Some("No private LAN IPv4 network detected".into());
        drop(st);
        emit_status();
        return;
    };

    let mut bound = None;
    for port in PORT_START..=PORT_END {
        if let Ok(listener) = TcpListener::bind(SocketAddr::new(IpAddr::V4(ip), port)) {
            bound = Some((listener, port));
            break;
        }
    }
    let Some((listener, port)) = bound else {
        let mut st = STATE.lock();
        st.running = false;
        st.error = Some(format!("Ports {PORT_START}–{PORT_END} are busy"));
        drop(st);
        emit_status();
        return;
    };

    STOP_FLAG.store(false, Ordering::SeqCst);
    {
        let mut st = STATE.lock();
        st.running = true;
        st.ip = Some(ip);
        st.port = Some(port);
        st.token = generate_token();
        st.error = None;
    }
    emit_status();

    let _ = std::thread::Builder::new()
        .name("lucent-phone-link".into())
        .stack_size(256 * 1024)
        .spawn(move || accept_loop(listener));
}

pub fn stop() {
    let wake_addr = {
        let mut st = STATE.lock();
        if !st.running {
            return;
        }
        st.running = false;
        st.ws_clients.clear();
        st.shared_files.clear();
        st.token.clear();
        match (st.ip, st.port) {
            (Some(ip), Some(port)) => Some(SocketAddr::new(IpAddr::V4(ip), port)),
            _ => None,
        }
    };
    STOP_FLAG.store(true, Ordering::SeqCst);
    // Wake the blocking `accept()` immediately.
    if let Some(addr) = wake_addr {
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(150));
    }
    emit_status();
}

pub fn reset_token() {
    {
        let mut st = STATE.lock();
        if !st.running {
            return;
        }
        st.token = generate_token();
        st.ws_clients.clear();
    }
    emit_status();
}

pub fn push_text_to_phone(text: String) {
    let payload = json!({ "type": "clipboard", "text": text }).to_string();
    let clients: Vec<mpsc::Sender<String>> = {
        let mut st = STATE.lock();
        st.last_pc_text = text;
        st.ws_clients.values().cloned().collect()
    };
    for tx in clients {
        let _ = tx.send(payload.clone());
    }
}

pub fn share_files(paths: Vec<PathBuf>) {
    let mut added = false;
    {
        let mut st = STATE.lock();
        for path in paths {
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            if !meta.is_file() {
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".into());
            let id = format!("f{}", NEXT_FILE_ID.fetch_add(1, Ordering::SeqCst));
            st.shared_files.push(SharedFile { id, name, size: meta.len(), path });
            if st.shared_files.len() > 24 {
                st.shared_files.remove(0);
            }
            added = true;
        }
    }
    if added {
        broadcast_files();
        emit_status();
    }
}

fn broadcast_files() {
    let (files, clients) = {
        let st = STATE.lock();
        (st.shared_files.clone(), st.ws_clients.values().cloned().collect::<Vec<_>>())
    };
    let payload = json!({ "type": "files", "files": files }).to_string();
    for tx in clients {
        let _ = tx.send(payload.clone());
    }
}

// ---------------------------------------------------------------------------------------------
// Accept loop & capped short-lived worker threads
// ---------------------------------------------------------------------------------------------

struct ConnGuard;
impl Drop for ConnGuard {
    fn drop(&mut self) {
        ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept_loop(listener: TcpListener) {
    for incoming in listener.incoming() {
        if STOP_FLAG.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = incoming else { continue };
        if STOP_FLAG.load(Ordering::SeqCst) {
            break;
        }
        let Ok(peer) = stream.peer_addr() else { continue };
        if !is_private_lan(peer.ip()) {
            continue;
        }
        if ACTIVE_CONNS.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
            let _ = write_http(stream, "503 Service Unavailable", "text/plain", b"Too many connections");
            continue;
        }
        let _ = std::thread::Builder::new()
            .name("lucent-pl-worker".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let _guard = ConnGuard;
                handle_connection(stream);
            });
    }
}

/// Wrapper that replays already-read HTTP head bytes before reading from the underlying `TcpStream`,
/// allowing clean handoff to `tungstenite::accept` after token verification.
struct PrefixedStream {
    prefix: io::Cursor<Vec<u8>>,
    inner: TcpStream,
}

impl Read for PrefixedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.prefix.read(buf)?;
        if n > 0 {
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl Write for PrefixedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn handle_connection(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut raw = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if raw.len() >= MAX_HEADER_BYTES {
            let _ = write_http(stream, "431 Request Header Fields Too Large", "text/plain", b"Headers too large");
            return;
        }
        let Ok(n) = stream.read(&mut chunk) else { return };
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&raw) {
            break pos;
        }
    };

    let req = match parse_http_request(&raw[..header_end]) {
        Ok(r) => r,
        Err(_) => {
            let _ = write_http(stream, "400 Bad Request", "text/plain", b"Bad request");
            return;
        }
    };

    // Static public app shell assets (`/app.js`, `/manifest.json`) are inert code/metadata;
    // `/`, `/ws`, and ALL `/api/*` endpoints require a valid session token!
    let expected_token = STATE.lock().token.clone();
    let is_public_static = req.method == "GET" && matches!(req.path.as_str(), "/app.js" | "/manifest.json");
    if !is_public_static {
        let provided = req.token().unwrap_or("");
        if !verify_token(&expected_token, provided) {
            let _ = write_http(stream, "401 Unauthorized", "text/plain", b"Unauthorized");
            return;
        }
    }

    let body_prefix = &raw[header_end + 4..];

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/" | "/index.html") => {
            let _ = write_http(stream, "200 OK", "text/html; charset=utf-8", ASSET_INDEX);
        }
        ("GET", "/app.js") => {
            let _ = write_http(stream, "200 OK", "application/javascript; charset=utf-8", ASSET_APP_JS);
        }
        ("GET", "/manifest.json") => {
            let _ = write_http(stream, "200 OK", "application/manifest+json", ASSET_MANIFEST);
        }
        ("GET", "/ws") => {
            handle_ws(stream, raw);
        }
        ("GET", "/api/clipboard") => {
            let txt = clipboard::read_text().unwrap_or_default();
            let body = json!({ "text": txt }).to_string();
            let _ = write_http(stream, "200 OK", "application/json", body.as_bytes());
        }
        ("POST", "/api/clipboard") => {
            let len = req.content_length().min(1024 * 1024) as usize;
            let mut data = Vec::with_capacity(len.min(64 * 1024));
            let take = body_prefix.len().min(len);
            data.extend_from_slice(&body_prefix[..take]);
            let mut rem = len - take;
            let mut buf = [0u8; 4096];
            while rem > 0 {
                let to_read = rem.min(buf.len());
                match stream.read(&mut buf[..to_read]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        data.extend_from_slice(&buf[..n]);
                        rem -= n;
                    }
                }
            }
            let text = String::from_utf8_lossy(&data).into_owned();
            if !text.is_empty() {
                let _ = clipboard::copy_text(&text);
                emit_toast("phone-link-clip", "Phone Link", Some("Text copied to PC clipboard".into()));
            }
            let _ = write_http(stream, "200 OK", "application/json", br#"{"ok":true}"#);
        }
        ("POST", "/api/upload") => {
            handle_upload(stream, &req, body_prefix);
        }
        ("GET", "/api/files") => {
            let files = STATE.lock().shared_files.clone();
            let body = serde_json::to_vec(&files).unwrap_or_else(|_| b"[]".to_vec());
            let _ = write_http(stream, "200 OK", "application/json", &body);
        }
        ("GET", p) if p.starts_with("/api/files/") => {
            let id = &p["/api/files/".len()..];
            handle_download(stream, id);
        }
        _ => {
            let _ = write_http(stream, "404 Not Found", "text/plain", b"Not Found");
        }
    }
}

fn handle_upload(mut stream: TcpStream, req: &HttpRequest, body_prefix: &[u8]) {
    let total_len = req.content_length();
    if check_upload_limit(total_len).is_err() {
        let _ = write_http(stream, "413 Payload Too Large", "text/plain", b"File exceeds 256 MB limit");
        return;
    }
    let raw_name = req
        .headers
        .get("x-filename")
        .or_else(|| req.query.get("name"))
        .map(String::as_str)
        .unwrap_or("upload.bin");
    let safe_name = sanitize_filename(raw_name);
    let folder = STATE.lock().folder.clone();
    if std::fs::create_dir_all(&folder).is_err() {
        let _ = write_http(stream, "500 Internal Server Error", "text/plain", b"Failed to create destination folder");
        return;
    }
    let dest = unique_path(&folder, &safe_name);
    let Ok(mut file) = std::fs::File::create(&dest) else {
        let _ = write_http(stream, "500 Internal Server Error", "text/plain", b"Failed to create file");
        return;
    };

    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let mut written = 0u64;
    let first = (body_prefix.len() as u64).min(total_len) as usize;
    if first > 0 {
        if file.write_all(&body_prefix[..first]).is_err() {
            drop(file);
            let _ = std::fs::remove_file(&dest);
            let _ = write_http(stream, "500 Internal Server Error", "text/plain", b"Disk write failed");
            return;
        }
        written += first as u64;
    }

    let mut buf = vec![0u8; STREAM_BUF_SIZE];
    while written < total_len {
        if STOP_FLAG.load(Ordering::SeqCst) {
            drop(file);
            let _ = std::fs::remove_file(&dest);
            return;
        }
        let want = ((total_len - written) as usize).min(buf.len());
        match stream.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => {
                written += n as u64;
                if check_upload_limit(written).is_err() || file.write_all(&buf[..n]).is_err() {
                    drop(file);
                    let _ = std::fs::remove_file(&dest);
                    let _ = write_http(stream, "413 Payload Too Large", "text/plain", b"Upload aborted");
                    return;
                }
            }
            Err(_) => {
                drop(file);
                let _ = std::fs::remove_file(&dest);
                return;
            }
        }
    }
    let _ = file.flush();
    let final_name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(safe_name);
    emit_toast("phone-link-file", "Phone Link", Some(format!("Saved {final_name}")));
    let body = json!({ "ok": true, "filename": final_name, "bytes": written }).to_string();
    let _ = write_http(stream, "200 OK", "application/json", body.as_bytes());
}

fn handle_download(mut stream: TcpStream, id: &str) {
    let found = STATE.lock().shared_files.iter().find(|f| f.id == id).cloned();
    let Some(entry) = found else {
        let _ = write_http(stream, "404 Not Found", "text/plain", b"File not found");
        return;
    };
    let Ok(mut file) = std::fs::File::open(&entry.path) else {
        let _ = write_http(stream, "404 Not Found", "text/plain", b"File unavailable");
        return;
    };
    let size = file.metadata().map(|m| m.len()).unwrap_or(entry.size);
    let safe_hdr = sanitize_filename(&entry.name);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {size}\r\nContent-Disposition: attachment; filename=\"{safe_hdr}\"\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    let mut buf = vec![0u8; STREAM_BUF_SIZE];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = stream.flush();
}

fn handle_ws(stream: TcpStream, raw_head: Vec<u8>) {
    let prefixed = PrefixedStream { prefix: io::Cursor::new(raw_head), inner: stream };
    let Ok(mut ws) = tungstenite::accept(prefixed) else { return };
    let _ = ws.get_ref().inner.set_read_timeout(Some(Duration::from_millis(120)));

    let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel::<String>();
    let (init_text, init_files) = {
        let mut st = STATE.lock();
        st.ws_clients.insert(client_id, tx);
        (st.last_pc_text.clone(), st.shared_files.clone())
    };
    emit_status();

    if !init_text.is_empty() {
        let _ = ws.send(Message::Text(json!({ "type": "clipboard", "text": init_text }).to_string().into()));
    }
    let _ = ws.send(Message::Text(json!({ "type": "files", "files": init_files }).to_string().into()));
    let a = audio::latest();
    if a.available {
        let _ = ws.send(Message::Text(json!({ "type": "audio", "volume": a.volume, "muted": a.muted }).to_string().into()));
    }

    loop {
        if STOP_FLAG.load(Ordering::SeqCst) {
            let _ = ws.close(None);
            break;
        }
        // Check token was not reset.
        if !STATE.lock().ws_clients.contains_key(&client_id) {
            let _ = ws.close(None);
            break;
        }
        while let Ok(out) = rx.try_recv() {
            if ws.send(Message::Text(out.into())).is_err() {
                break;
            }
        }
        match ws.read() {
            Ok(Message::Text(txt)) => handle_ws_command(&txt, &mut ws),
            Ok(Message::Ping(p)) => {
                let _ = ws.send(Message::Pong(p));
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref e))
                if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }

    STATE.lock().ws_clients.remove(&client_id);
    emit_status();
}

fn handle_ws_command(raw: &str, ws: &mut tungstenite::WebSocket<PrefixedStream>) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else { return };
    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        "clipboard" => {
            if let Some(txt) = v.get("text").and_then(|t| t.as_str()) {
                if !txt.is_empty() {
                    let _ = clipboard::copy_text(txt);
                    emit_toast("phone-link-clip", "Phone Link", Some("Text copied to PC clipboard".into()));
                }
            }
        }
        "volume" => {
            if let Some(vol) = v.get("value").and_then(|x| x.as_u64()) {
                if let Ok(a) = audio::set_volume(vol.min(100) as u32) {
                    let _ = ws.send(Message::Text(json!({ "type": "audio", "volume": a.volume, "muted": a.muted }).to_string().into()));
                }
            }
        }
        "mute" => {
            if let Ok(a) = audio::set_mute(None) {
                let _ = ws.send(Message::Text(json!({ "type": "audio", "volume": a.volume, "muted": a.muted }).to_string().into()));
            }
        }
        "media" => {
            let cmd = match v.get("cmd").and_then(|c| c.as_str()).unwrap_or("") {
                "next" => Some(MediaCommand::Next),
                "prev" => Some(MediaCommand::Previous),
                "play_pause" => Some(MediaCommand::TogglePlayPause),
                _ => None,
            };
            if let Some(c) = cmd {
                let _ = media_smtc::send(c);
            }
        }
        "lock" => {
            let _ = power::run(PowerAction::Lock);
        }
        _ => {}
    }
}

fn emit_toast(id: &str, title: &str, subtitle: Option<String>) {
    let sink = STATE.lock().sink.clone();
    if let Some(sink) = sink {
        sink.emit("toast", json!({ "id": id, "kind": "info", "title": title, "subtitle": subtitle }));
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn write_http(mut stream: TcpStream, status: &str, content_type: &str, body: &[u8]) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_request_and_query_and_headers() {
        let raw = b"POST /api/upload?token=abc123&name=hello%20world.png HTTP/1.1\r\nHost: 192.168.1.5:47800\r\nContent-Length: 4096\r\nX-Token: hdrtok\r\n";
        let req = parse_http_request(raw).expect("valid HTTP");
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/api/upload");
        assert_eq!(req.query.get("token").map(String::as_str), Some("abc123"));
        assert_eq!(req.query.get("name").map(String::as_str), Some("hello world.png"));
        assert_eq!(req.content_length(), 4096);
        assert_eq!(req.token(), Some("hdrtok"));

        assert!(parse_http_request(b"BADLINE").is_err());
    }

    #[test]
    fn verifies_session_token_strictly() {
        let tok = generate_token();
        assert_eq!(tok.len(), 64);
        assert!(verify_token(&tok, &tok));
        assert!(!verify_token(&tok, ""));
        assert!(!verify_token(&tok, "wrong"));
        let mut wrong = tok.clone();
        wrong.pop();
        wrong.push(if tok.ends_with('a') { 'b' } else { 'a' });
        assert!(!verify_token(&tok, &wrong));
        assert!(!verify_token("", ""));
    }

    #[test]
    fn filters_private_lan_subnets_only() {
        assert!(is_private_lan(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(is_private_lan(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(is_private_lan(IpAddr::V4(Ipv4Addr::new(172, 31, 255, 254))));
        assert!(is_private_lan(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42))));
        assert!(is_private_lan(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));

        assert!(!is_private_lan(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_private_lan(IpAddr::V4(Ipv4Addr::new(172, 15, 255, 1))));
        assert!(!is_private_lan(IpAddr::V4(Ipv4Addr::new(172, 32, 0, 1))));
        assert!(!is_private_lan(IpAddr::V4(Ipv4Addr::new(192, 167, 1, 1))));
        assert!(!is_private_lan(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    }

    #[test]
    fn sanitizes_filenames_and_blocks_path_traversal_and_reserved_names() {
        assert_eq!(sanitize_filename("../../Windows/System32/evil.exe"), "evil.exe");
        assert_eq!(sanitize_filename(r"C:\Users\test\..\secret.txt"), "secret.txt");
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("nul"), "_nul");
        assert_eq!(sanitize_filename("a:b*c?d<e>f|g.png"), "a_b_c_d_e_f_g.png");
        assert_eq!(sanitize_filename("..."), "file.bin");
        assert_eq!(sanitize_filename("   "), "file.bin");
        assert_eq!(sanitize_filename("photo.jpg... "), "photo.jpg");
    }

    #[test]
    fn enforces_256mb_upload_limit() {
        assert!(check_upload_limit(0).is_ok());
        assert!(check_upload_limit(MAX_UPLOAD_BYTES).is_ok());
        assert!(check_upload_limit(MAX_UPLOAD_BYTES + 1).is_err());
    }
}
