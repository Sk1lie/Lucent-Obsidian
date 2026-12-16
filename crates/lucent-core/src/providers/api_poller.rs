//! HTTPS providers: AI usage limits, weather and calendar. Every provider returns a
//! `ProviderResult` with status `unconfigured | ok | error | simulated`, so widgets always have a
//! clean state to render.
//!
//! Secrets are read through DPAPI only inside this process; nothing but the parsed metrics is
//! sent to the webviews.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Local, TimeZone, Timelike, Utc};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use reqwest::{Client, RequestBuilder};
use serde::Serialize;
use serde_json::{Value, json};

use super::{accounts, ical_parser};
use crate::host::HostRef;
use crate::storage::secrets;
use crate::storage::settings::Settings;

pub const PROVIDERS: &[&str] = &[
    "claude", "chatgpt", "gemini", "antigravity", "grok", "deepseek", "glm", "weather", "calendar",
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderResult {
    pub id: String,
    pub status: String,
    pub data: Option<Value>,
    pub error: Option<String>,
    pub fetched_at: i64,
}

impl ProviderResult {
    fn new(id: &str, status: &str, data: Option<Value>, error: Option<String>) -> Self {
        Self { id: id.into(), status: status.into(), data, error, fetched_at: Utc::now().timestamp_millis() }
    }
}

enum Outcome {
    Unconfigured(String),
    Data(Value),
}

type R<T> = Result<T, String>;

static CACHE: Lazy<Mutex<HashMap<String, ProviderResult>>> = Lazy::new(|| Mutex::new(HashMap::new()));
pub static CLIENT: Lazy<Client> = Lazy::new(|| {
    Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(Duration::from_secs(15))
        .user_agent(concat!("Lucent/", env!("CARGO_PKG_VERSION"), " (Windows)"))
        .build()
        .expect("build HTTP client")
});

pub fn snapshot() -> Vec<ProviderResult> {
    CACHE.lock().values().cloned().collect()
}

struct Ctx {
    app: HostRef,
    settings: Settings,
}

impl Ctx {
    fn secret(&self, name: &str) -> Option<String> {
        secrets::get(self.app.db(), name)
    }
    fn kv_get(&self, key: &str) -> Option<String> {
        self.app.db().kv_get(key)
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------------------------

async fn send_json(req: RequestBuilder) -> R<Value> {
    let resp = req.send().await.map_err(|e| format!("network error: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        let snippet: String = text.chars().take(160).collect();
        return Err(format!("HTTP {}: {}", status.as_u16(), snippet.trim()));
    }
    serde_json::from_str(&text).map_err(|e| format!("invalid JSON: {e}"))
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn path<'a>(v: &'a Value, p: &str) -> Option<&'a Value> {
    let mut cur = v;
    for seg in p.trim_start_matches('/').split(['.', '/']).filter(|s| !s.is_empty()) {
        cur = match cur {
            Value::Array(arr) => arr.get(seg.parse::<usize>().ok()?)?,
            Value::Object(map) => map.get(seg)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn home_file(rel: &str) -> Option<Value> {
    let home = std::env::var_os("USERPROFILE")?;
    let text = std::fs::read_to_string(std::path::PathBuf::from(home).join(rel)).ok()?;
    serde_json::from_str(&text).ok()
}

fn tier(key: &str, label: &str, percent: f64, resets_at: Option<String>, window_seconds: Option<f64>) -> Value {
    json!({
        "key": key,
        "label": label,
        "percent": percent.clamp(0.0, 100.0),
        "resetsAt": resets_at,
        "windowSeconds": window_seconds,
    })
}

fn epoch_to_iso(secs: f64) -> Option<String> {
    Utc.timestamp_opt(secs as i64, 0).single().map(|d| d.to_rfc3339())
}

// ---------------------------------------------------------------------------------------------
// AI usage
// ---------------------------------------------------------------------------------------------

fn parse_claude_usage(v: &Value) -> Value {
    let mut tiers = Vec::new();
    for (key, label) in [("five_hour", "Session"), ("seven_day", "Weekly"), ("seven_day_opus", "Opus")] {
        if let Some(t) = v.get(key).filter(|t| !t.is_null()) {
            let pct = t.get("utilization").and_then(num).unwrap_or(0.0);
            let resets = t.get("resets_at").and_then(|r| r.as_str()).map(String::from);
            let window = if key == "five_hour" { 5.0 * 3600.0 } else { 7.0 * 86400.0 };
            tiers.push(tier(key, label, pct, resets, Some(window)));
        } else if key == "seven_day_opus" {
            tiers.push(tier(key, label, 0.0, None, Some(7.0 * 86400.0)));
        }
    }
    json!({ "provider": "Claude", "plan": Value::Null, "tiers": tiers })
}

async fn claude_oauth_usage(token: &str) -> R<Value> {
    send_json(
        CLIENT
            .get("https://api.anthropic.com/api/oauth/usage")
            .bearer_auth(token)
            .header("anthropic-beta", "oauth-2025-04-20"),
    )
    .await
}

async fn fetch_claude(ctx: &Ctx) -> R<Outcome> {
    if let Some(token) = ctx.secret("claude_oauth_token") {
        return Ok(Outcome::Data(parse_claude_usage(&claude_oauth_usage(&token).await?)));
    }
    if ctx.settings.providers.use_local_cli_credentials {
        // Claude Code's own sign-in (~/.claude/.credentials.json), refreshed when expired.
        if let Some(token) = accounts::claude_cli_token(&CLIENT, false).await? {
            let usage = match claude_oauth_usage(&token).await {
                // Revoked early (e.g. signed in elsewhere): rotate once and retry.
                Err(err) if err.starts_with("HTTP 401") => {
                    let fresh = accounts::claude_cli_token(&CLIENT, true).await?.ok_or(err)?;
                    claude_oauth_usage(&fresh).await?
                }
                other => other?,
            };
            return Ok(Outcome::Data(parse_claude_usage(&usage)));
        }
    }
    let Some(session) = ctx.secret("claude_session_key") else {
        return Ok(Outcome::Unconfigured("Sign in with Claude (or add a session key / OAuth token) in Settings › Accounts".into()));
    };
    let cookie = format!("sessionKey={session}");
    let orgs = send_json(CLIENT.get("https://claude.ai/api/organizations").header("Cookie", &cookie)).await?;
    let list = orgs.as_array().ok_or("unexpected organizations response")?;
    let org = list
        .iter()
        .find(|o| {
            o.get("capabilities")
                .and_then(|c| c.as_array())
                .map(|caps| caps.iter().any(|c| c.as_str() == Some("chat")))
                .unwrap_or(false)
        })
        .or_else(|| list.first())
        .and_then(|o| o.get("uuid"))
        .and_then(|u| u.as_str())
        .ok_or("no Claude organization found for this session")?;
    let usage = send_json(
        CLIENT.get(format!("https://claude.ai/api/organizations/{org}/usage")).header("Cookie", &cookie),
    )
    .await?;
    Ok(Outcome::Data(parse_claude_usage(&usage)))
}

async fn fetch_chatgpt(ctx: &Ctx) -> R<Outcome> {
    let mut token = ctx.secret("chatgpt_access_token");
    let mut account = ctx.secret("chatgpt_account_id");
    if token.is_none() && ctx.settings.providers.use_local_cli_credentials {
        if let Some(auth) = home_file(".codex\\auth.json") {
            token = path(&auth, "tokens.access_token").and_then(|v| v.as_str()).map(String::from);
            account = account.or_else(|| path(&auth, "tokens.account_id").and_then(|v| v.as_str()).map(String::from));
        }
    }
    let Some(token) = token else {
        return Ok(Outcome::Unconfigured("Sign in with ChatGPT (or add an access token) in Settings › Accounts".into()));
    };
    let mut req = CLIENT.get("https://chatgpt.com/backend-api/wham/usage").bearer_auth(token);
    if let Some(account) = account {
        req = req.header("ChatGPT-Account-Id", account);
    }
    let v = send_json(req).await?;
    let mut tiers = Vec::new();
    for key in ["primary_window", "secondary_window"] {
        let Some(w) = path(&v, &format!("rate_limit.{key}")).filter(|w| !w.is_null()) else { continue };
        let pct = w.get("used_percent").and_then(num).unwrap_or(0.0);
        let window = w.get("limit_window_seconds").and_then(num);
        let reset = w
            .get("reset_at")
            .and_then(num)
            .and_then(epoch_to_iso)
            .or_else(|| {
                w.get("reset_after_seconds")
                    .and_then(num)
                    .map(|s| (Utc::now() + ChronoDuration::seconds(s as i64)).to_rfc3339())
            });
        let label = match window {
            Some(s) if s >= 6.0 * 86400.0 => "Weekly",
            Some(s) if s <= 6.0 * 3600.0 => "5h",
            _ if key == "primary_window" => "5h",
            _ => "Weekly",
        };
        tiers.push(tier(key, label, pct, reset, window));
    }
    if tiers.is_empty() {
        return Err("usage response contained no rate-limit windows".into());
    }
    let plan = v.get("plan_type").and_then(|p| p.as_str()).map(String::from);
    Ok(Outcome::Data(json!({ "provider": "ChatGPT", "plan": plan, "tiers": tiers })))
}

const GEMINI_NO_PROJECT: &str = "Google has not set up Gemini Code Assist for this account yet: run `gemini` once and send it a message, then refresh. Work or school accounts also need a Google Cloud project id (paste it below).";

/// `cloudaicompanionProject` from loadCodeAssist: a plain id, or `{ "id": ... }` in newer answers.
fn code_assist_project(load: &Value) -> Option<String> {
    let p = load.get("cloudaicompanionProject")?;
    p.as_str().or_else(|| p.get("id").and_then(|i| i.as_str())).filter(|s| !s.is_empty()).map(String::from)
}

/// Google's raw 403 ("You do not have a valid license of this product") as something a user can act on.
fn gemini_error(e: String) -> String {
    if e.starts_with("HTTP 403") && (e.contains("license") || e.contains("PERMISSION_DENIED") || e.contains("project")) {
        GEMINI_NO_PROJECT.into()
    } else if e.starts_with("HTTP 401") {
        "Gemini sign-in expired: click « Sign in with Gemini » again".into()
    } else {
        e
    }
}

async fn fetch_gemini(ctx: &Ctx) -> R<Outcome> {
    let mut token = ctx.secret("gemini_oauth_token");
    if token.is_none() && ctx.settings.providers.use_local_cli_credentials {
        if let Some(creds) = home_file(".gemini\\oauth_creds.json") {
            let expiry_ms = creds.get("expiry_date").and_then(num).unwrap_or(f64::MAX);
            if expiry_ms < Utc::now().timestamp_millis() as f64 {
                return Err("Gemini CLI token expired. Run `gemini` once to refresh it".into());
            }
            token = creds.get("access_token").and_then(|t| t.as_str()).map(String::from);
        }
    }
    let Some(token) = token else {
        return Ok(Outcome::Unconfigured("Sign in with Gemini (or add an OAuth token) in Settings › Accounts".into()));
    };
    // Same project lookup as the Gemini CLI: the pasted id, then GOOGLE_CLOUD_PROJECT (work / school
    // accounts need one), then the project Google set up for the account (loadCodeAssist).
    let mut project = ctx
        .secret("gemini_project_id")
        .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT").ok())
        .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT_ID").ok())
        .filter(|p| !p.trim().is_empty());
    let mut metadata = json!({ "ideType": "IDE_UNSPECIFIED", "platform": "PLATFORM_UNSPECIFIED", "pluginType": "GEMINI" });
    let mut load_body = json!({ "metadata": metadata });
    if let Some(p) = &project {
        metadata["duetProject"] = json!(p);
        load_body = json!({ "cloudaicompanionProject": p, "metadata": metadata });
    }
    let load = send_json(CLIENT.post("https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist").bearer_auth(&token).json(&load_body))
        .await
        .map_err(gemini_error)?;
    if project.is_none() {
        project = code_assist_project(&load);
    }
    // Without a project the quota call answers 403 "no valid license": say what to do instead.
    let Some(project) = project else {
        return Err(GEMINI_NO_PROJECT.into());
    };
    let v = send_json(
        CLIENT.post("https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota").bearer_auth(&token).json(&json!({ "project": project })),
    )
    .await
    .map_err(gemini_error)?;
    let buckets = v.get("buckets").and_then(|b| b.as_array()).cloned().unwrap_or_default();
    let mut best: HashMap<&str, (f64, Option<String>)> = HashMap::new();
    for b in &buckets {
        let model = b.get("modelId").and_then(|m| m.as_str()).unwrap_or("").to_ascii_lowercase();
        let family = if model.contains("pro") {
            "pro"
        } else if model.contains("flash") {
            "flash"
        } else {
            continue;
        };
        let remaining = b.get("remainingFraction").and_then(num).unwrap_or(1.0);
        let used = (1.0 - remaining) * 100.0;
        let reset = b.get("resetTime").and_then(|r| r.as_str()).map(String::from);
        let entry = best.entry(family).or_insert((used, reset.clone()));
        if used > entry.0 {
            *entry = (used, reset);
        }
    }
    if best.is_empty() {
        return Err("quota response contained no Pro/Flash buckets".into());
    }
    let mut tiers = Vec::new();
    for (key, label) in [("pro", "Pro"), ("flash", "Flash")] {
        if let Some((used, reset)) = best.get(key) {
            tiers.push(tier(key, label, *used, reset.clone(), Some(86400.0)));
        }
    }
    Ok(Outcome::Data(json!({ "provider": "Gemini", "plan": Value::Null, "tiers": tiers })))
}

/// Runs `agy` with `args` silently (no console window) and a hard timeout so a hung CLI never stalls other providers.
fn run_agy_command(exe: &std::path::Path, args: &[&str], timeout: Duration) -> Result<(bool, String, String), String> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("failed to start agy: {e}"))?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut r) = stdout_pipe.take() {
            let _ = r.read_to_string(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(mut r) = stderr_pipe.take() {
            let _ = r.read_to_string(&mut buf);
        }
        buf
    });

    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Antigravity CLI timed out while checking quotas".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("agy wait error: {e}")),
        }
    };
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok((status.success(), stdout, stderr))
}

fn agy_reset_time(v: &Value) -> Option<String> {
    let raw = v
        .get("reset_time")
        .or_else(|| v.get("resetTime"))
        .or_else(|| v.get("resets_at"))
        .or_else(|| v.get("resetsAt"))
        .and_then(Value::as_str)?
        .trim();
    if raw.is_empty() || raw.starts_with("1970-01-01") {
        return None;
    }
    DateTime::parse_from_rfc3339(raw).ok().map(|dt| dt.to_rfc3339())
}

fn agy_used_percent(v: &Value) -> Option<f64> {
    if let Some(rem) = v.get("remaining_fraction").or_else(|| v.get("remainingFraction")).and_then(num) {
        return Some(((1.0 - rem) * 100.0).clamp(0.0, 100.0));
    }
    if let Some(rem_pct) = v
        .get("remaining_percent")
        .or_else(|| v.get("remainingPercent"))
        .or_else(|| v.get("remaining"))
        .and_then(num)
    {
        return Some((100.0 - rem_pct).clamp(0.0, 100.0));
    }
    v.get("used_percent")
        .or_else(|| v.get("usedPercent"))
        .or_else(|| v.get("percent"))
        .and_then(num)
        .map(|p| p.clamp(0.0, 100.0))
}

fn agy_window(v: &Value) -> (String, Option<f64>, u8) {
    if let Some(secs) = v.get("window_seconds").or_else(|| v.get("windowSeconds")).and_then(num).filter(|s| *s > 0.0) {
        if secs <= 21_600.0 {
            return ("5h".into(), Some(secs), 0);
        }
        if secs <= 90_000.0 {
            return ("24h".into(), Some(secs), 1);
        }
        return ("7d".into(), Some(secs), 2);
    }
    let win = v.get("window").and_then(Value::as_str).unwrap_or("");
    let id = v.get("id").and_then(Value::as_str).unwrap_or("");
    let name = v.get("name").or_else(|| v.get("label")).and_then(Value::as_str).unwrap_or("");
    let combo = format!("{win} {id} {name}").to_ascii_lowercase();
    if combo.contains("5h") || combo.contains("5-hour") || combo.contains("5 hour") || combo.contains("five hour") || combo.contains("session") {
        ("5h".into(), Some(18_000.0), 0)
    } else if combo.contains("24h") || combo.contains("daily") || combo.contains("day") {
        ("24h".into(), Some(86_400.0), 1)
    } else if combo.contains("7d") || combo.contains("week") {
        ("7d".into(), Some(604_800.0), 2)
    } else {
        let short = if !win.is_empty() { win } else if !id.is_empty() { id } else { name };
        (short.chars().take(4).collect(), None, 3)
    }
}

fn agy_group_prefix(id: &str, name: &str) -> String {
    let combo = format!("{id} {name}").to_ascii_lowercase();
    if combo.contains("flash") {
        "Flash".into()
    } else if combo.contains("pro") && combo.contains("gemini") {
        "Pro".into()
    } else if combo.contains("gemini") {
        "Gem".into()
    } else if combo.contains("claude") || combo.contains("external") {
        "Cld".into()
    } else if combo.contains("gpt") || combo.contains("openai") {
        "GPT".into()
    } else {
        let word = name.split_whitespace().next().unwrap_or(id);
        word.chars().take(5).collect()
    }
}

/// Parses the JSON output of `agy usage --json` (or `agy -p "/usage" --output-format json`) into Lucent's `AiUsage` data.
pub fn parse_antigravity_usage(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    let json_slice = match (trimmed.find('{'), trimmed.rfind('}')) {
        (Some(a), Some(b)) if b > a => &trimmed[a..=b],
        _ => return Err("Antigravity CLI returned no JSON output".into()),
    };
    let v: Value = serde_json::from_str(json_slice).map_err(|e| format!("invalid Antigravity JSON: {e}"))?;

    // Check top-level or nested command error envelopes.
    let status = v
        .pointer("/command/status")
        .or_else(|| v.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if status.eq_ignore_ascii_case("error") {
        let msg = v
            .pointer("/command/error")
            .or_else(|| v.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("Antigravity quota check failed");
        return Err(msg.chars().take(160).collect());
    }

    let root = v.pointer("/command/data").or_else(|| v.get("data")).unwrap_or(&v);
    let plan = root
        .get("plan")
        .or_else(|| root.get("tier"))
        .or_else(|| root.get("subscription"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| json!(s))
        .unwrap_or(Value::Null);

    let mut collected: Vec<(u8, String, Value)> = Vec::new();
    if let Some(groups) = root.get("groups").and_then(Value::as_array) {
        for (gi, g) in groups.iter().enumerate() {
            let gid = g.get("id").and_then(Value::as_str).unwrap_or("");
            let gname = g.get("name").and_then(Value::as_str).unwrap_or(gid);
            let prefix = agy_group_prefix(gid, gname);
            let buckets = g
                .get("buckets")
                .or_else(|| g.get("limits"))
                .or_else(|| g.get("quotas"))
                .and_then(Value::as_array);
            let Some(buckets) = buckets else { continue };
            let single_bucket = buckets.len() == 1;
            for (bi, b) in buckets.iter().enumerate() {
                let Some(used) = agy_used_percent(b) else { continue };
                let (win_label, win_secs, rank) = agy_window(b);
                let label = if single_bucket || win_label.is_empty() {
                    if prefix == "Gem" { "Gemini".into() } else if prefix == "Cld" { "Claude".into() } else { prefix.clone() }
                } else {
                    format!("{prefix} {win_label}")
                };
                let key = format!("ag_{gi}_{bi}");
                collected.push((rank, format!("{gi:02}_{bi:02}"), tier(&key, &label, used, agy_reset_time(b), win_secs)));
            }
        }
    } else if let Some(buckets) = root.get("buckets").or_else(|| root.get("quotas")).and_then(Value::as_array) {
        for (bi, b) in buckets.iter().enumerate() {
            let Some(used) = agy_used_percent(b) else { continue };
            let model = b.get("modelId").or_else(|| b.get("name")).or_else(|| b.get("id")).and_then(Value::as_str).unwrap_or("Quota");
            let label = agy_group_prefix(model, model);
            let (_, win_secs, rank) = agy_window(b);
            collected.push((rank, format!("{bi:02}"), tier(&format!("ag_{bi}"), &label, used, agy_reset_time(b), win_secs)));
        }
    }

    if collected.is_empty() {
        return Err("Antigravity quota response contained no model buckets".into());
    }
    // Show shorter (5h) active windows first on the dock tile, then weekly limits.
    collected.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let tiers: Vec<Value> = collected.into_iter().map(|(_, _, t)| t).collect();
    Ok(json!({ "provider": "Antigravity", "plan": plan, "tiers": tiers }))
}

async fn fetch_antigravity(_ctx: &Ctx) -> R<Outcome> {
    use std::sync::atomic::{AtomicBool, Ordering};
    // Remember if the installed `agy` CLI needs `-p "/usage" --output-format json` (< 1.5.22)
    // so we don't spawn a failing `agy usage --json` process on every poll.
    static USE_PRINT_USAGE: AtomicBool = AtomicBool::new(false);

    let Some(exe) = accounts::find_cli("antigravity") else {
        return Ok(Outcome::Unconfigured("Install Antigravity CLI (`agy`) and sign in to view quotas".into()));
    };
    let res = tokio::task::spawn_blocking(move || {
        if USE_PRINT_USAGE.load(Ordering::Relaxed) {
            let (ok, stdout, stderr) = run_agy_command(&exe, &["-p", "/usage", "--output-format", "json"], Duration::from_secs(20))?;
            if ok && stdout.contains('{') {
                return parse_antigravity_usage(&stdout);
            }
            if stdout.contains('{') {
                return parse_antigravity_usage(&stdout);
            }
            let detail = stderr.lines().chain(stdout.lines()).find(|l| !l.trim().is_empty()).unwrap_or("agy /usage failed");
            return Err(detail.chars().take(160).collect());
        }

        // Primary documented command (Antigravity CLI v1.5.22+): `agy usage --json`.
        let (ok, stdout, stderr) = run_agy_command(&exe, &["usage", "--json"], Duration::from_secs(20))?;
        if ok && stdout.contains('{') {
            return parse_antigravity_usage(&stdout);
        }

        // Older CLI (< 1.5.22) does not have the `usage` subcommand: fall back to `agy -p "/usage" --output-format json`.
        let combined = format!("{stdout}\n{stderr}");
        if !stdout.contains('{') || combined.contains("unexpected argument") {
            let (ok2, out2, err2) = run_agy_command(&exe, &["-p", "/usage", "--output-format", "json"], Duration::from_secs(20))?;
            if ok2 && out2.contains('{') {
                USE_PRINT_USAGE.store(true, Ordering::Relaxed);
                return parse_antigravity_usage(&out2);
            }
            if out2.contains('{') {
                return parse_antigravity_usage(&out2);
            }
            let detail = err2.lines().chain(stderr.lines()).find(|l| !l.trim().is_empty()).unwrap_or("agy usage failed");
            return Err(detail.chars().take(160).collect());
        }
        parse_antigravity_usage(&stdout)
    })
    .await
    .map_err(|e| format!("Antigravity worker failed: {e}"))?;

    res.map(Outcome::Data)
}

/// Balance-style providers: usage% = spent / budget, where spent = budget - remaining balance.
fn balance_tiers(provider: &str, remaining: f64, budget: f64, currency: &str) -> Value {
    let used_pct = if budget > 0.0 { ((budget - remaining) / budget * 100.0).clamp(0.0, 100.0) } else { 0.0 };
    json!({
        "provider": provider,
        "plan": Value::Null,
        "tiers": [ tier("credits", "Credits", used_pct, None, None) ],
        "balance": remaining,
        "budget": budget,
        "currency": currency,
    })
}

async fn fetch_grok(ctx: &Ctx) -> R<Outcome> {
    let (Some(key), Some(team)) = (ctx.secret("xai_management_key"), ctx.secret("xai_team_id")) else {
        return Ok(Outcome::Unconfigured("Add an xAI management key and team id".into()));
    };
    let v = send_json(
        CLIENT.get(format!("https://management-api.x.ai/v1/billing/teams/{team}/prepaid/balance")).bearer_auth(key),
    )
    .await?;
    // Balance is reported in cents; prepaid credit appears as a negative running total.
    let cents = path(&v, "total.val").and_then(num).or_else(|| v.get("total").and_then(num)).ok_or("no balance in response")?;
    let remaining = cents.abs() / 100.0;
    Ok(Outcome::Data(balance_tiers("Grok", remaining, ctx.settings.providers.grok_budget, "USD")))
}

async fn fetch_deepseek(ctx: &Ctx) -> R<Outcome> {
    let Some(key) = ctx.secret("deepseek_api_key") else {
        return Ok(Outcome::Unconfigured("Add a DeepSeek API key".into()));
    };
    let v = send_json(CLIENT.get("https://api.deepseek.com/user/balance").bearer_auth(key)).await?;
    let info = path(&v, "balance_infos.0").ok_or("no balance info")?;
    let remaining = info.get("total_balance").and_then(num).unwrap_or(0.0);
    let currency = info.get("currency").and_then(|c| c.as_str()).unwrap_or("USD").to_string();
    Ok(Outcome::Data(balance_tiers("DeepSeek", remaining, ctx.settings.providers.deepseek_budget, &currency)))
}

async fn fetch_glm(ctx: &Ctx) -> R<Outcome> {
    let Some(key) = ctx.secret("glm_api_key") else {
        return Ok(Outcome::Unconfigured("Add a Z.ai (GLM Coding Plan) API key".into()));
    };
    let url = "https://api.z.ai/api/monitor/usage/quota/limit";
    // The monitor endpoint accepts the raw key; fall back to Bearer for accounts that require it.
    let v = match send_json(CLIENT.get(url).header("Authorization", &key)).await {
        Ok(v) => v,
        Err(_) => send_json(CLIENT.get(url).bearer_auth(&key)).await?,
    };
    let limits = path(&v, "data.limits").and_then(|l| l.as_array()).cloned().unwrap_or_default();
    let mut tiers = Vec::new();
    for l in &limits {
        let kind = l.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let pct = l.get("percentage").and_then(num).unwrap_or(0.0);
        let reset = l.get("nextResetTime").and_then(num).filter(|ms| *ms > 0.0).and_then(|ms| epoch_to_iso(ms / 1000.0));
        match kind {
            "TOKENS_LIMIT" => tiers.push(tier("tokens", "5h", pct, reset, Some(5.0 * 3600.0))),
            "TIME_LIMIT" => tiers.push(tier("mcp", "MCP", pct, reset, None)),
            _ => {}
        }
    }
    if tiers.is_empty() {
        return Err(v.get("msg").and_then(|m| m.as_str()).unwrap_or("no quota limits in response").to_string());
    }
    let plan = path(&v, "data.level").and_then(|l| l.as_str()).map(String::from);
    Ok(Outcome::Data(json!({ "provider": "GLM", "plan": plan, "tiers": tiers })))
}

// ---------------------------------------------------------------------------------------------
// Weather (Open-Meteo, no key) & calendar
// ---------------------------------------------------------------------------------------------

async fn fetch_weather(ctx: &Ctx) -> R<Outcome> {
    let p = &ctx.settings.providers;
    let unit = if p.weather_fahrenheit { "fahrenheit" } else { "celsius" };
    let v = send_json(CLIENT.get("https://api.open-meteo.com/v1/forecast").query(&[
        ("latitude", p.weather_latitude.to_string()),
        ("longitude", p.weather_longitude.to_string()),
        ("hourly", "temperature_2m,weather_code,precipitation_probability".to_string()),
        ("current", "temperature_2m,weather_code,is_day".to_string()),
        ("daily", "weather_code,temperature_2m_max,temperature_2m_min".to_string()),
        ("temperature_unit", unit.to_string()),
        ("timezone", "auto".to_string()),
        ("forecast_days", "7".to_string()),
    ]))
    .await?;
    let times = path(&v, "hourly.time").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    let temps = path(&v, "hourly.temperature_2m").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    let codes = path(&v, "hourly.weather_code").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    let precip = path(&v, "hourly.precipitation_probability").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    let now_local = path(&v, "current.time").and_then(|t| t.as_str()).unwrap_or("").to_string();
    let now_hour = now_local.get(..13).unwrap_or("");
    let start = times.iter().position(|t| t.as_str().map(|s| s.get(..13).unwrap_or("") >= now_hour).unwrap_or(false)).unwrap_or(0);
    let hourly: Vec<Value> = (start..(start + 12).min(times.len()))
        .map(|i| {
            json!({
                "time": times[i],
                "temp": temps.get(i).and_then(num),
                "code": codes.get(i).and_then(num),
                "precip": precip.get(i).and_then(num),
            })
        })
        .collect();
    let daily_times = path(&v, "daily.time").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    let daily: Vec<Value> = daily_times
        .iter()
        .enumerate()
        .map(|(i, date)| {
            json!({
                "date": date,
                "code": path(&v, &format!("daily.weather_code.{i}")).and_then(num),
                "high": path(&v, &format!("daily.temperature_2m_max.{i}")).and_then(num),
                "low": path(&v, &format!("daily.temperature_2m_min.{i}")).and_then(num),
            })
        })
        .collect();
    Ok(Outcome::Data(json!({
        "city": p.weather_city,
        "unit": if p.weather_fahrenheit { "F" } else { "C" },
        "current": path(&v, "current.temperature_2m").and_then(num),
        "code": path(&v, "current.weather_code").and_then(num),
        "isDay": path(&v, "current.is_day").and_then(num).map(|d| d > 0.0).unwrap_or(true),
        "high": path(&v, "daily.temperature_2m_max.0").and_then(num),
        "low": path(&v, "daily.temperature_2m_min.0").and_then(num),
        "hourly": hourly,
        "daily": daily,
    })))
}

/// The language codes Open-Meteo geocoding answers in; anything else falls back to English, because the
/// geocoder matches the script of the language asked for — a Cyrillic name sent as `fr` comes back empty.
fn geo_language(language: &str) -> &'static str {
    match language {
        "de" => "de",
        "fr" => "fr",
        "es" => "es",
        "it" => "it",
        "pt" => "pt",
        "ru" => "ru",
        "tr" => "tr",
        "hi" => "hi",
        "ja" => "ja",
        "zh" => "zh",
        _ => "en",
    }
}

/// Open-Meteo geocoding (free, no key): city auto-complete for weather and prayer times.
pub async fn geocode(query: &str, language: &str) -> R<Vec<Value>> {
    let q = query.trim();
    if q.chars().count() < 2 {
        return Ok(Vec::new());
    }
    let lang = geo_language(language);
    let v = send_json(CLIENT.get("https://geocoding-api.open-meteo.com/v1/search").query(&[
        ("name", q),
        ("count", "8"),
        ("language", lang),
        ("format", "json"),
    ]))
    .await?;
    Ok(v["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            Some(json!({
                "name": r["name"].as_str()?,
                "country": r["country"].as_str().unwrap_or(""),
                "admin": r["admin1"].as_str().unwrap_or(""),
                "latitude": r["latitude"].as_f64()?,
                "longitude": r["longitude"].as_f64()?,
            }))
        })
        .collect())
}

const LOCAL_EVENTS_KEY: &str = "calendar_local_events";

/// Events added from the calendar flyout's quick-add bar (kept in SQLite, merged into every feed).
pub fn local_events(db: &crate::storage::db::Db) -> Vec<Value> {
    db.kv_get(LOCAL_EVENTS_KEY).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn save_local_events(db: &crate::storage::db::Db, events: &[Value]) -> R<()> {
    let json = serde_json::to_string(events).map_err(|e| e.to_string())?;
    db.kv_set(LOCAL_EVENTS_KEY, &json).map_err(|e| e.to_string())
}

/// Quick-add from the calendar flyout: validates and stores a local event (refresh the `calendar` provider after).
pub fn add_local_event(db: &crate::storage::db::Db, title: &str, start: &str, end: &str) -> R<()> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 200 {
        return Err("invalid event title".into());
    }
    let parse = |s: &str| chrono::DateTime::parse_from_rfc3339(s).map_err(|_| format!("invalid date '{s}'"));
    let (from, to) = (parse(start)?, parse(end)?);
    if to <= from {
        return Err("the event must end after it starts".into());
    }
    let mut events = local_events(db);
    events.push(json!({
        "uid": format!("local-{}", chrono::Utc::now().timestamp_millis()),
        "title": title,
        "start": from.to_rfc3339(),
        "end": to.to_rfc3339(),
        "allDay": false,
        "location": null,
        "url": null,
        "calendar": "Lucent",
    }));
    // Past events are pruned so the list stays small.
    let cutoff = chrono::Utc::now() - chrono::Duration::days(30);
    events.retain(|e| e["end"].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).is_some_and(|d| d > cutoff));
    save_local_events(db, &events)
}

pub fn delete_local_event(db: &crate::storage::db::Db, uid: &str) -> R<()> {
    let mut events = local_events(db);
    events.retain(|e| e["uid"].as_str() != Some(uid));
    save_local_events(db, &events)
}

async fn fetch_calendar(ctx: &Ctx) -> R<Outcome> {
    let local = local_events(ctx.app.db());
    let Some(urls) = ctx.secret("ics_urls") else {
        if !local.is_empty() {
            return Ok(Outcome::Data(json!({ "events": local })));
        }
        return Ok(Outcome::Unconfigured("Add a private ICS / iCal feed URL in Settings › Calendar".into()));
    };
    let events = ical_parser::fetch_all(&CLIENT, &urls).await?;
    let mut events = serde_json::to_value(events).map_err(|e| e.to_string())?;
    if let Some(list) = events.as_array_mut() {
        list.extend(local);
    }
    Ok(Outcome::Data(json!({ "events": events })))
}

// ---------------------------------------------------------------------------------------------
// Simulation (offline testing). Values drift with time so automations can be exercised.
// ---------------------------------------------------------------------------------------------

fn wave(period_secs: f64, phase: f64) -> f64 {
    let t = Utc::now().timestamp() as f64;
    ((t / period_secs) * std::f64::consts::TAU + phase).sin()
}

fn sim_reset(hours: i64) -> Option<String> {
    Some((Utc::now() + ChronoDuration::hours(hours)).with_minute(0).unwrap_or_else(Utc::now).to_rfc3339())
}

fn simulate(id: &str, settings: &Settings) -> Option<Value> {
    Some(match id {
        "claude" => json!({ "provider": "Claude", "plan": "Max", "tiers": [
            tier("five_hour", "Session", 46.0 + 20.0 * wave(3600.0, 0.3), sim_reset(2), Some(18000.0)),
            tier("seven_day", "Weekly", 86.0 + 3.0 * wave(7200.0, 1.0), Some((Utc::now() + ChronoDuration::days(2)).to_rfc3339()), Some(604800.0)),
            tier("seven_day_opus", "Opus", 31.0 + 6.0 * wave(5400.0, 2.0), Some((Utc::now() + ChronoDuration::days(2)).to_rfc3339()), Some(604800.0)),
        ]}),
        "chatgpt" => json!({ "provider": "ChatGPT", "plan": "plus", "tiers": [
            tier("primary_window", "5h", 38.0 + 15.0 * wave(2400.0, 0.0), sim_reset(3), Some(18000.0)),
            tier("secondary_window", "Weekly", 54.0, Some((Utc::now() + ChronoDuration::days(4)).to_rfc3339()), Some(604800.0)),
        ]}),
        "gemini" => json!({ "provider": "Gemini", "plan": Value::Null, "tiers": [
            tier("pro", "Pro", 62.0 + 8.0 * wave(3000.0, 0.5), sim_reset(9), Some(86400.0)),
            tier("flash", "Flash", 18.0 + 5.0 * wave(3000.0, 1.5), sim_reset(9), Some(86400.0)),
        ]}),
        "antigravity" => json!({ "provider": "Antigravity", "plan": "Pro", "tiers": [
            tier("ag_0_0", "Gem 5h", 34.0 + 12.0 * wave(3000.0, 0.2), sim_reset(3), Some(18000.0)),
            tier("ag_1_0", "Cld 5h", 58.0 + 10.0 * wave(3600.0, 1.1), sim_reset(2), Some(18000.0)),
            tier("ag_0_1", "Gem 7d", 22.0, Some((Utc::now() + ChronoDuration::days(4)).to_rfc3339()), Some(604800.0)),
            tier("ag_1_1", "Cld 7d", 41.0, Some((Utc::now() + ChronoDuration::days(4)).to_rfc3339()), Some(604800.0)),
        ]}),
        "grok" => balance_tiers("Grok", 21.4, settings.providers.grok_budget, "USD"),
        "deepseek" => balance_tiers("DeepSeek", 37.9, settings.providers.deepseek_budget, "USD"),
        "glm" => json!({ "provider": "GLM", "plan": "pro", "tiers": [
            tier("tokens", "5h", 24.0 + 10.0 * wave(2000.0, 0.0), sim_reset(4), Some(18000.0)),
            tier("mcp", "MCP", 12.0, Some((Utc::now() + ChronoDuration::days(12)).to_rfc3339()), None),
        ]}),
        "weather" => {
            let now = Local::now();
            let hourly: Vec<Value> = (0..12).map(|i| {
                let t = now + ChronoDuration::hours(i);
                json!({ "time": t.format("%Y-%m-%dT%H:00").to_string(), "temp": 36.0 - (i as f64 * 0.3).round(), "code": if i < 4 { 1 } else { 3 }, "precip": i * 5 })
            }).collect();
            let daily: Vec<Value> = (0..7).map(|i| {
                let d = now + ChronoDuration::days(i);
                let code = [1, 2, 3, 61, 1, 0, 2][i as usize];
                json!({ "date": d.format("%Y-%m-%d").to_string(), "code": code, "high": 38 - i % 3, "low": 29 - i % 2 })
            }).collect();
            json!({ "city": settings.providers.weather_city, "unit": if settings.providers.weather_fahrenheit { "F" } else { "C" }, "current": 36, "code": 1, "isDay": true, "high": 38, "low": 29, "hourly": hourly, "daily": daily })
        }
        "calendar" => {
            // Anchor the meeting to the current 20-minute block so it is always 0-20 minutes away.
            let now = Utc::now();
            let block = now.timestamp() / 1200;
            let meeting = Utc.timestamp_opt((block + 1) * 1200 - 120, 0).single().unwrap_or(now);
            let meeting = if meeting <= now { meeting + ChronoDuration::minutes(20) } else { meeting };
            let renewal = now + ChronoDuration::hours(20);
            let lunch = now + ChronoDuration::hours(3);
            json!({ "events": [
                { "uid": format!("sim-design-{block}"), "title": "Design review", "start": meeting.to_rfc3339(), "end": (meeting + ChronoDuration::minutes(30)).to_rfc3339(), "allDay": false, "location": "Zoom", "url": "https://calendar.google.com", "calendar": "Work" },
                { "uid": "sim-lunch", "title": "Lunch with Sam", "start": lunch.to_rfc3339(), "end": (lunch + ChronoDuration::hours(1)).to_rfc3339(), "allDay": false, "location": Value::Null, "url": Value::Null, "calendar": "Personal" },
                { "uid": "sim-renewal", "title": "Figma subscription renewal", "start": renewal.to_rfc3339(), "end": (renewal + ChronoDuration::minutes(15)).to_rfc3339(), "allDay": false, "location": Value::Null, "url": "https://www.figma.com/settings", "calendar": "Billing", "recurring": true },
            ]})
        }
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// Dispatch & polling
// ---------------------------------------------------------------------------------------------

async fn fetch_one(ctx: &Ctx, id: &str) -> R<Outcome> {
    match id {
        "claude" => fetch_claude(ctx).await,
        "chatgpt" => fetch_chatgpt(ctx).await,
        "gemini" => fetch_gemini(ctx).await,
        "antigravity" => fetch_antigravity(ctx).await,
        "grok" => fetch_grok(ctx).await,
        "deepseek" => fetch_deepseek(ctx).await,
        "glm" => fetch_glm(ctx).await,
        "weather" => fetch_weather(ctx).await,
        "calendar" => fetch_calendar(ctx).await,
        other => Err(format!("unknown provider '{other}'")),
    }
}

const WEATHER_CACHE_KEY: &str = "weather_cache";

pub async fn refresh(app: &HostRef, id: &str) -> ProviderResult {
    let settings = app.settings();
    let result = if settings.simulation {
        match simulate(id, &settings) {
            Some(mut data) => {
                // Quick-added events show in simulation too.
                if let (true, Some(list)) = (id == "calendar", data["events"].as_array_mut()) {
                    list.extend(local_events(app.db()));
                }
                ProviderResult::new(id, "simulated", Some(data), None)
            }
            None => ProviderResult::new(id, "error", None, Some(format!("unknown provider '{id}'"))),
        }
    } else {
        let ctx = Ctx { app: app.clone(), settings };
        match fetch_one(&ctx, id).await {
            Ok(Outcome::Data(data)) => ProviderResult::new(id, "ok", Some(data), None),
            Ok(Outcome::Unconfigured(hint)) => ProviderResult::new(id, "unconfigured", None, Some(hint)),
            Err(err) => {
                // Keep showing the last good data alongside the error (weather: even after a
                // restart while offline, from SQLite).
                let previous = CACHE.lock().get(id).and_then(|p| p.data.clone()).or_else(|| {
                    (id == "weather").then(|| ctx.kv_get(WEATHER_CACHE_KEY)).flatten().and_then(|s| serde_json::from_str(&s).ok())
                });
                ProviderResult::new(id, "error", previous, Some(err))
            }
        }
    };
    if id == "weather" && result.status == "ok" {
        if let Some(data) = result.data.as_ref().and_then(|d| serde_json::to_string(d).ok()) {
            let _ = app.db().kv_set(WEATHER_CACHE_KEY, &data);
        }
    }
    CACHE.lock().insert(id.to_string(), result.clone());
    app.emit("provider:update", serde_json::to_value(&result).unwrap_or_default());
    result
}

/// Sequential on purpose: unconfigured providers return instantly, and serial requests keep
/// lucent a polite API citizen.
pub async fn refresh_all(app: &HostRef) {
    for id in PROVIDERS {
        refresh(app, id).await;
    }
}

/// The poll loop: every provider now, then each `pollMinutes` (weather every 30 min). Runs forever on the caller's
/// Tokio runtime (Tauri's async runtime, or the native app's own).
pub async fn run(app: HostRef) {
    {
        let mut minute: u64 = 0;
        refresh_all(&app).await;
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            minute += 1;
            let (poll, simulation) = {
                let s = app.settings();
                (s.providers.poll_minutes.max(1) as u64, s.simulation)
            };
            // Simulation refreshes every minute so drifting values exercise the automations.
            if simulation || minute % poll == 0 {
                refresh_all(&app).await;
            } else if minute % 30 == 0 {
                refresh(&app, "weather").await;
            }
        }
    }
}

#[cfg(test)]
mod geo_tests {
    use super::*;

    #[test]
    fn the_geocoder_gets_a_language_it_can_match_the_query_against() {
        // A Cyrillic name with `fr` returns nothing, so a Russian UI must send `ru`, not a fallback.
        assert_eq!(geo_language("ru"), "ru");
        assert_eq!(geo_language("en"), "en");
        assert_eq!(geo_language("uk"), "en");
        assert_eq!(geo_language(""), "en");
    }
}

#[cfg(test)]
mod gemini_tests {
    use super::*;

    #[test]
    fn project_is_read_as_string_or_object() {
        assert_eq!(code_assist_project(&json!({ "cloudaicompanionProject": "p-1" })).as_deref(), Some("p-1"));
        assert_eq!(code_assist_project(&json!({ "cloudaicompanionProject": { "id": "p-2" } })).as_deref(), Some("p-2"));
        assert_eq!(code_assist_project(&json!({ "currentTier": { "id": "free-tier" } })), None);
        assert_eq!(code_assist_project(&json!({ "cloudaicompanionProject": "" })), None);
    }

    #[test]
    fn license_403_becomes_a_readable_message() {
        let raw = r#"HTTP 403: { "error": { "code": 403, "message": "You do not have a valid license of this product."#.to_string();
        assert_eq!(gemini_error(raw), GEMINI_NO_PROJECT);
        assert!(gemini_error("HTTP 401: x".into()).contains("Sign in"));
        assert_eq!(gemini_error("network error: x".into()), "network error: x");
    }
}

#[cfg(test)]
mod antigravity_tests {
    use super::*;

    #[test]
    fn parses_agy_usage_json_groups_and_orders_5h_first() {
        let raw = r#"{
            "command": {
                "name": "usage",
                "status": "SUCCESS",
                "data": {
                    "plan": "Google AI Pro",
                    "groups": [
                        {
                            "id": "gemini-models",
                            "name": "Gemini Models",
                            "buckets": [
                                { "id": "7d", "name": "Weekly Limit", "remaining_fraction": 0.80, "reset_time": "1970-01-01T00:00:00Z" },
                                { "id": "5h", "name": "5-Hour Limit", "remaining_fraction": 0.65, "reset_time": "2026-12-14T15:30:00Z" }
                            ]
                        },
                        {
                            "id": "external-models",
                            "name": "Claude & GPT Models",
                            "buckets": [
                                { "id": "5h", "name": "5-Hour Limit", "remaining_fraction": 0.15, "reset_time": "2026-12-14T13:45:00Z" },
                                { "id": "7d", "name": "Weekly Limit", "remaining_fraction": 0.62, "reset_time": "2026-12-18T00:00:00Z" }
                            ]
                        }
                    ]
                }
            }
        }"#;
        let v = parse_antigravity_usage(raw).expect("parse");
        assert_eq!(v["provider"], "Antigravity");
        assert_eq!(v["plan"], "Google AI Pro");
        let tiers = v["tiers"].as_array().unwrap();
        assert_eq!(tiers.len(), 4);
        assert_eq!(tiers[0]["label"], "Gem 5h");
        assert!((tiers[0]["percent"].as_f64().unwrap() - 35.0).abs() < 0.01);
        assert_eq!(tiers[0]["windowSeconds"], 18000.0);
        assert_eq!(tiers[1]["label"], "Cld 5h");
        assert!((tiers[1]["percent"].as_f64().unwrap() - 85.0).abs() < 0.01);
        // Epoch reset time (1970-01-01) is dropped as None.
        assert_eq!(tiers[2]["label"], "Gem 7d");
        assert!(tiers[2]["resetsAt"].is_null());
        assert_eq!(tiers[3]["label"], "Cld 7d");
        assert!(tiers[3]["resetsAt"].is_string());
    }

    #[test]
    fn surfaces_agy_error_envelopes() {
        let raw = r#"{"status":"ERROR","error":"Eligibility check failed"}"#;
        let err = parse_antigravity_usage(raw).unwrap_err();
        assert!(err.contains("Eligibility check failed"));
    }

    #[test]
    fn parses_real_agy_1_5_18_print_usage_json() {
        let raw = r#"{"conversation_id":"","status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.66435,"reset_time":"2026-12-21T10:52:15Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.68399,"reset_time":"2026-12-16T23:00:38Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#;
        let v = parse_antigravity_usage(raw).expect("parse real agy 1.5.18 output");
        let tiers = v["tiers"].as_array().unwrap();
        assert_eq!(tiers.len(), 4);
        assert_eq!(tiers[0]["label"], "Gem 5h");
        assert!((tiers[0]["percent"].as_f64().unwrap() - 31.601).abs() < 0.05);
        assert_eq!(tiers[1]["label"], "Cld 5h");
        assert_eq!(tiers[1]["percent"].as_f64().unwrap(), 0.0);
        assert_eq!(tiers[2]["label"], "Gem 7d");
        assert_eq!(tiers[3]["label"], "Cld 7d");
    }
}
