//! When the automation rules fire (AutomationEngine.ts + the AI widget's burn maths), shared by both Lucent apps: the
//! fired-alert memory, the AI burn rate and its projections, the pre-meeting pause and renewal windows of the calendar
//! feed, and revenue milestones. What an alert looks like (toast text, locale) stays with the app that shows it.

use std::collections::HashMap;

use chrono::{DateTime, Local, NaiveDate, TimeZone};
use serde_json::Value;

use crate::storage::settings::{AiLimitRule, Automations, PreMeetingRule, RenewalRule};

/// `kv` keys: alerts already shown, AI burn samples.
pub const KV_FIRED: &str = "toast_fired";
pub const KV_BURN: &str = "automation_burn";

/// Fired keys are forgotten after 45 days (`pruneFired`).
const KEEP_MS: i64 = 45 * 86_400_000;
const MINUTE: i64 = 60_000;

/// Alerts already shown, key -> Unix ms: every alert fires once, across restarts.
#[derive(Default, Debug)]
pub struct Fired {
    map: HashMap<String, i64>,
    dirty: bool,
}

impl Fired {
    pub fn load(json: Option<&str>, now_ms: i64) -> Fired {
        let mut map: HashMap<String, i64> = json.and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        map.retain(|_, t| now_ms - *t < KEEP_MS);
        Fired { map, dirty: false }
    }

    /// True the first time `key` is seen.
    pub fn once(&mut self, key: &str, now_ms: i64) -> bool {
        if self.map.contains_key(key) {
            return false;
        }
        self.map.insert(key.to_string(), now_ms);
        self.dirty = true;
        true
    }

    /// Settings › Automations « Reset fired history ».
    pub fn clear(&mut self) {
        self.map.clear();
        self.dirty = true;
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// The JSON to save, once something changed.
    pub fn take_save(&mut self) -> Option<String> {
        std::mem::take(&mut self.dirty).then(|| serde_json::to_string(&self.map).unwrap_or_default())
    }
}

/// An RFC 3339 instant as Unix ms.
pub fn ms(rfc3339: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(rfc3339).ok().map(|d| d.timestamp_millis())
}

// ------------------------------------------------------------------------------------------------ AI burn

pub mod burn {
    use serde::{Deserialize, Serialize};

    /// Straight-line burn since the window opened (usage is 0 % at every reset): `projection` of AiUsageWidgets.tsx.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct Projection {
        pub start: i64,
        pub end: i64,
        /// % per ms since the window opened.
        pub pace: f64,
        /// When the tier hits 100 % at this pace, if before the reset.
        pub out_at: Option<i64>,
    }

    /// `resets` = Unix ms of the next reset, `window_secs` = the window's length.
    pub fn projection(percent: f64, resets: Option<i64>, window_secs: Option<f64>, now: i64) -> Option<Projection> {
        let (end, w) = (resets?, window_secs.filter(|w| *w > 0.0)?);
        let start = end - (w * 1000.0) as i64;
        if !(now > start && now < end) {
            return None;
        }
        let pace = percent / (now - start) as f64;
        let out = (pace > 0.0).then(|| now + ((100.0 - percent) / pace) as i64);
        Some(Projection { start, end, pace, out_at: out.filter(|o| *o < end) })
    }

    /// The burn chart's samples (`recordHistory`): one per ≥ 10 min or on any change, this window only, at most 400.
    pub fn record_history(list: &mut Vec<(i64, f64)>, percent: f64, p: &Projection, now: i64) {
        list.retain(|&(ts, _)| ts > p.start && ts <= now);
        if let Some(&(ts, pct)) = list.last() {
            if now - ts < 600_000 && pct == percent {
                return;
            }
        }
        list.push((now, percent));
        if list.len() > 400 {
            list.remove(0);
        }
    }

    /// AutomationEngine's burn sample: when, the percent, the reset it belongs to.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct Sample {
        pub t: i64,
        pub p: f64,
        pub reset: Option<String>,
    }

    /// `recordBurn`: samples of the last 6 h; a new window (other reset, or a drop of more than 5 points) starts over.
    pub fn record(samples: &mut Vec<Sample>, percent: f64, reset: Option<&str>, now: i64) {
        samples.retain(|s| now - s.t < 6 * 3_600_000);
        if samples.last().is_some_and(|l| l.reset.as_deref() != reset || percent < l.p - 5.0) {
            samples.clear();
        }
        samples.push(Sample { t: now, p: percent, reset: reset.map(String::from) });
        if samples.len() > 120 {
            samples.drain(..samples.len() - 120);
        }
    }

    /// `projectDepletion`: when 100 % is reached at the rate of the last ≥ 10 minutes, if usage is rising.
    pub fn depletion(samples: &[Sample]) -> Option<i64> {
        let last = samples.last()?;
        let first = samples.iter().find(|s| last.t - s.t >= 10 * 60_000)?;
        let rate = (last.p - first.p) / (last.t - first.t) as f64;
        (rate > 0.0).then(|| last.t + ((100.0 - last.p) / rate) as i64)
    }
}

/// The quota rule's level for a tier (`aiAlertLevel`, it also rings the tile).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiLevel {
    Warn,
    Critical,
}

pub fn ai_level(percent: f64, rule: &AiLimitRule) -> Option<AiLevel> {
    if !rule.enabled {
        None
    } else if percent >= rule.critical_percent {
        Some(AiLevel::Critical)
    } else if percent >= rule.threshold_percent {
        Some(AiLevel::Warn)
    } else {
        None
    }
}

/// One tier's verdict (`onAiUsage`): the level it reached and / or a run-out projected before its reset within the
/// rule's horizon. `once` is the fired key: one alert per level (or projection) per reset window.
#[derive(Debug, Clone, PartialEq)]
pub struct AiAlert {
    pub level: Option<AiLevel>,
    /// Projected 100 % (Unix ms), from the burn samples.
    pub depletion: Option<i64>,
    pub once: String,
}

pub fn ai_alert(provider: &str, tier: &str, percent: f64, resets: Option<&str>, samples: &[burn::Sample], rule: &AiLimitRule, now: i64) -> Option<AiAlert> {
    if !rule.enabled {
        return None;
    }
    let depletion = burn::depletion(samples);
    let reset_at = resets.and_then(ms);
    let hours_left = depletion.map(|d| (d - now) as f64 / 3_600_000.0);
    let before_reset = depletion.is_some_and(|d| reset_at.is_none_or(|r| d < r));
    let projected = hours_left.is_some_and(|h| h < rule.horizon_hours) && before_reset;
    let level = ai_level(percent, rule);
    if level.is_none() && !projected {
        return None;
    }
    let tag = match level {
        Some(AiLevel::Critical) => "critical",
        Some(AiLevel::Warn) => "warn",
        None => "projected",
    };
    Some(AiAlert { level, depletion, once: format!("ai:{provider}:{tier}:{}:{tag}", resets.unwrap_or("none")) })
}

/// Burn samples of every provider tier (`provider:tier` -> samples), kept in `kv.automation_burn`.
#[derive(Default, Debug)]
pub struct Burns {
    pub map: HashMap<String, Vec<burn::Sample>>,
    dirty: bool,
}

impl Burns {
    pub fn load(json: Option<&str>) -> Burns {
        Burns { map: json.and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default(), dirty: false }
    }

    pub fn record(&mut self, key: &str, percent: f64, reset: Option<&str>, now: i64) -> &[burn::Sample] {
        self.dirty = true;
        let list = self.map.entry(key.to_string()).or_default();
        burn::record(list, percent, reset, now);
        list
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.dirty = true;
    }

    pub fn take_save(&mut self) -> Option<String> {
        std::mem::take(&mut self.dirty).then(|| serde_json::to_string(&self.map).unwrap_or_default())
    }
}

// ------------------------------------------------------------------------------------------------ calendar

/// A coming calendar event (the feed's `CalendarEvent`), as the rules read it.
#[derive(Debug, Clone, PartialEq)]
pub struct Upcoming {
    pub uid: String,
    pub title: String,
    pub start: DateTime<Local>,
    pub all_day: bool,
    pub url: Option<String>,
    pub recurring: bool,
}

/// The events of the calendar provider's data (`{ events: [...] }`) that start after `now`.
pub fn upcoming(data: &Value, now: DateTime<Local>) -> Vec<Upcoming> {
    let s = |e: &Value, k: &str| e.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    data.get("events")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let raw = s(e, "start");
            // All-day events may come as a bare date: local midnight.
            let start = DateTime::parse_from_rfc3339(&raw)
                .map(|d| d.with_timezone(&Local))
                .ok()
                .or_else(|| NaiveDate::parse_from_str(&raw, "%Y-%m-%d").ok().and_then(|d| Local.from_local_datetime(&d.and_hms_opt(0, 0, 0)?).earliest()))?;
            (start > now).then(|| Upcoming {
                uid: s(e, "uid"),
                title: s(e, "title"),
                start,
                all_day: e.get("allDay").and_then(Value::as_bool).unwrap_or(false),
                url: e.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()).map(String::from),
                recurring: e.get("recurring").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

fn until_ms(e: &Upcoming, now: DateTime<Local>) -> i64 {
    (e.start - now).num_milliseconds()
}

/// Rule 1: timed events starting within the rule's minutes while music plays (`onCalendarTick`).
pub fn meeting_due<'a>(events: &'a [Upcoming], rule: &PreMeetingRule, playing: bool, now: DateTime<Local>) -> Vec<&'a Upcoming> {
    if !rule.enabled || !playing {
        return Vec::new();
    }
    let window = rule.minutes as i64 * MINUTE;
    events.iter().filter(|e| !e.all_day && (1..=window).contains(&until_ms(e, now))).collect()
}

/// Rule 4: events whose title holds a renewal keyword, starting within the rule's hours.
pub fn renewal_due<'a>(events: &'a [Upcoming], rule: &RenewalRule, now: DateTime<Local>) -> Vec<&'a Upcoming> {
    if !rule.enabled {
        return Vec::new();
    }
    let keywords: Vec<String> = rule.keywords.iter().map(|k| k.trim().to_lowercase()).filter(|k| !k.is_empty()).collect();
    let window = (rule.hours * 60.0) as i64 * MINUTE;
    events
        .iter()
        .filter(|e| {
            let title = e.title.to_lowercase();
            (1..=window).contains(&until_ms(e, now)) && keywords.iter().any(|k| title.contains(k.as_str()))
        })
        .collect()
}

/// The next moment an event enters a rule's window (the meeting one only matters with music playing, but its window
/// opens whatever plays): a wake-up instead of a per-minute tick.
pub fn next_check(events: &[Upcoming], rules: &Automations, now: DateTime<Local>) -> Option<DateTime<Local>> {
    let lead = |e: &Upcoming| {
        let mut v = Vec::new();
        if rules.pre_meeting_pause.enabled && !e.all_day {
            v.push(e.start - chrono::Duration::minutes(rules.pre_meeting_pause.minutes as i64));
        }
        if rules.renewal_reminder.enabled {
            v.push(e.start - chrono::Duration::minutes((rules.renewal_reminder.hours * 60.0) as i64));
        }
        v
    };
    events.iter().flat_map(lead).filter(|t| *t > now).min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const H: i64 = 3_600_000;

    #[test]
    fn fired_keys_fire_once_survive_a_restart_and_expire() {
        let mut f = Fired::default();
        assert!(f.once("a", 1000) && !f.once("a", 2000));
        let saved = f.take_save().unwrap();
        assert!(f.take_save().is_none(), "nothing new to save");
        assert!(!Fired::load(Some(&saved), 5000).once("a", 5000));
        assert!(Fired::load(Some(&saved), 1000 + KEEP_MS + 1).is_empty());
        f.clear();
        assert!(f.once("a", 3000));
    }

    #[test]
    fn the_widget_projection_follows_the_webview() {
        // Weekly window, 30 % after 1 day of 7: on pace to run out before the reset.
        let (now, end) = (1_000 * H, 1_000 * H + 6 * 24 * H);
        let p = burn::projection(30.0, Some(end), Some(7.0 * 86_400.0), now).unwrap();
        assert_eq!(p.start, now - 24 * H);
        assert_eq!(p.out_at, Some(now + (70.0 / (30.0 / (24 * H) as f64)) as i64));
        assert!(burn::projection(5.0, Some(end), Some(7.0 * 86_400.0), now).unwrap().out_at.is_none(), "slow burn: safe");
        assert!(burn::projection(30.0, Some(end), None, now).is_none());
        let mut hist = Vec::new();
        burn::record_history(&mut hist, 30.0, &p, now);
        burn::record_history(&mut hist, 30.0, &p, now + 60_000);
        assert_eq!(hist.len(), 1, "same value within 10 min");
        burn::record_history(&mut hist, 31.0, &p, now + 120_000);
        assert_eq!(hist.len(), 2);
    }

    #[test]
    fn depletion_needs_ten_rising_minutes_and_a_new_window_starts_over() {
        let mut s = Vec::new();
        burn::record(&mut s, 40.0, Some("r1"), 0);
        burn::record(&mut s, 45.0, Some("r1"), 5 * MINUTE);
        assert_eq!(burn::depletion(&s), None, "under 10 minutes");
        burn::record(&mut s, 50.0, Some("r1"), 10 * MINUTE);
        // 10 points in 10 min -> 50 more points in 50 min.
        assert_eq!(burn::depletion(&s), Some(60 * MINUTE));
        burn::record(&mut s, 2.0, Some("r2"), 11 * MINUTE);
        assert_eq!(s.len(), 1, "reset window");
        let flat = vec![burn::Sample { t: 0, p: 50.0, reset: None }, burn::Sample { t: 20 * MINUTE, p: 50.0, reset: None }];
        assert_eq!(burn::depletion(&flat), None);
    }

    #[test]
    fn ai_alerts_warn_by_level_or_projection_once_per_window() {
        let rule = AiLimitRule::default();
        let none: Vec<burn::Sample> = Vec::new();
        assert!(ai_alert("claude", "weekly", 40.0, Some("2026-12-08T10:00:00Z"), &none, &rule, 0).is_none());
        let w = ai_alert("claude", "weekly", 86.0, Some("2026-12-08T10:00:00Z"), &none, &rule, 0).unwrap();
        assert_eq!((w.level, w.once.as_str()), (Some(AiLevel::Warn), "ai:claude:weekly:2026-12-08T10:00:00Z:warn"));
        assert_eq!(ai_alert("claude", "weekly", 96.0, None, &none, &rule, 0).unwrap().level, Some(AiLevel::Critical));
        // 60 % but burning 10 points per 10 minutes: out in 40 minutes, inside the 24 h horizon and before the reset.
        let rising = vec![burn::Sample { t: 0, p: 50.0, reset: None }, burn::Sample { t: 10 * MINUTE, p: 60.0, reset: None }];
        let p = ai_alert("claude", "five_hour", 60.0, None, &rising, &rule, 10 * MINUTE).unwrap();
        assert_eq!((p.level, p.depletion), (None, Some(50 * MINUTE)));
        assert!(p.once.ends_with(":projected"));
        assert!(ai_alert("claude", "weekly", 99.0, None, &none, &AiLimitRule { enabled: false, ..rule }, 0).is_none());
    }

    #[test]
    fn calendar_rules_open_their_windows_and_wake_on_time() {
        let now = Local.with_ymd_and_hms(2026, 12, 6, 10, 0, 0).unwrap();
        let at = |m: i64| (now + chrono::Duration::minutes(m)).to_rfc3339();
        let data = json!({ "events": [
            { "uid": "m", "title": "Standup", "start": at(2), "allDay": false },
            { "uid": "later", "title": "Review", "start": at(30), "allDay": false },
            { "uid": "netflix", "title": "Netflix renewal", "start": at(20 * 60), "allDay": false, "recurring": true },
            { "uid": "past", "title": "Gone", "start": at(-5), "allDay": false },
            { "uid": "day", "title": "Holiday", "start": "2026-12-07", "allDay": true },
        ]});
        let ev = upcoming(&data, now);
        assert_eq!(ev.len(), 4, "past events left out, bare dates read");
        let rules = Automations::default();
        let m: Vec<&str> = meeting_due(&ev, &rules.pre_meeting_pause, true, now).iter().map(|e| e.uid.as_str()).collect();
        assert_eq!(m, ["m"]);
        assert!(meeting_due(&ev, &rules.pre_meeting_pause, false, now).is_empty(), "nothing playing");
        let r: Vec<&str> = renewal_due(&ev, &rules.renewal_reminder, now).iter().map(|e| e.uid.as_str()).collect();
        assert_eq!(r, ["netflix"]);
        // Next: « Review » enters the 2-minute window at 10:28.
        assert_eq!(next_check(&ev, &rules, now), Some(now + chrono::Duration::minutes(28)));
    }
}
