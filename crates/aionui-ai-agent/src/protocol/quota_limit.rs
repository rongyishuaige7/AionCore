//! Subscription usage limits, told apart from a passing rate limit.
//!
//! Claude Code ends a turn with "You've hit your 5-hour limit · resets 12:30pm
//! (America/New_York)" (likewise its `weekly`, `session` and model limits, and
//! "resets Dec 3, 10am (…)" when the reset is more than a day out). Codex ends
//! one with "You've hit your usage limit. … try again at 1:44 PM." (or "at
//! Dec 3rd, 2026 1:44 PM"), on the clock of the machine it runs on. Antigravity
//! says "Individual quota reached … Resets in 120h24m56s." Nothing gets through
//! until the window resets, so retrying is pointless; the reset is read out of
//! the text so the error card can show it and the conversation can go on then.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use chrono::{Datelike, Local, NaiveDate, NaiveTime, TimeZone};
use chrono_tz::Tz;
use regex::{Captures, Regex};

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
/// Past this, a reset belongs to the weekly window rather than the 5-hour one.
const FIVE_HOUR_WINDOW_MS: i64 = 5 * 60 * MINUTE_MS + 10 * MINUTE_MS;
/// A clock time this far behind now still names today: the notice was read late.
const LATE_READ_MS: i64 = 10 * MINUTE_MS;

static HIT_LIMIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"you(?:'ve| have) hit your (?:[\w-]+ ){0,3}limit\b").expect("valid regex"));

/// `resets 12:30pm (America/New_York)`, `resets Dec 3, 10am (…)`,
/// `try again at 1:44 PM`, `try again at Dec 3rd, 2026 1:44 PM`.
static CLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        (?:resets|reset\ at|try\ again\ at)\s+(?:on\s+)?
        (?P<text>
          (?:(?P<mon>jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\.?\s+
             (?P<day>\d{1,2})(?:st|nd|rd|th)?,?\s+
             (?:(?P<year>\d{4}),?\s+)?
             (?:at\s+)?)?
          (?P<hour>\d{1,2})(?::(?P<min>\d{2}))?\s*(?P<ampm>am|pm)\b
          (?:\s*\((?P<tz>UTC|[A-Za-z]+(?:/[A-Za-z0-9_+-]+)+)\))?
        )",
    )
    .expect("valid regex")
});

/// `Resets in 120h24m56s`.
static RESETS_IN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)resets?\s+in\s+(?P<text>(?:\d+\s*(?:ms|d|h|m|s)\s*)+)").expect("valid regex"));
static DURATION_PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(\d+)\s*(ms|d|h|m|s)").expect("valid regex"));

/// Claude Code's older `Claude AI usage limit reached|1754625600`.
static EPOCH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)usage limit reached\|(\d{10})\b").expect("valid regex"));

/// Whether a lowercased error text says a subscription usage window is spent.
pub(crate) fn is_quota_limit(lower: &str) -> bool {
    let lower = lower.replace('\u{2019}', "'");
    HIT_LIMIT.is_match(&lower)
        || lower.contains("usage limit reached")
        || lower.contains("usage limit exceeded")
        || lower.contains("usage_limit_reached")
        || lower.contains("the usage limit has been reached")
        || lower.contains("individual quota reached")
}

/// The error card's values for a usage-limit text: `quota_window` (`5h` or
/// `7d`), `resets_at_ms` and the `reset_text` it was read from. A clock time
/// without a zone is the machine's, which is where the CLIs write them.
pub(crate) fn quota_params(detail: &str, now_ms: i64) -> BTreeMap<String, String> {
    quota_params_in(detail, now_ms, &Local)
}

pub(crate) fn quota_params_in<Z: TimeZone>(detail: &str, now_ms: i64, local: &Z) -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    let (resets_at_ms, reset_text) = if let Some(caps) = CLOCK.captures(detail) {
        let named_zone = caps.name("tz").and_then(|tz| tz.as_str().parse::<Tz>().ok());
        let at = match named_zone {
            Some(zone) => clock_reset(&caps, now_ms, &zone),
            None => clock_reset(&caps, now_ms, local),
        };
        (at, caps.name("text").map(|m| m.as_str().trim().to_owned()))
    } else if let Some(caps) = RESETS_IN.captures(detail) {
        let text = caps.name("text").map(|m| m.as_str().trim().to_owned());
        let at = text
            .as_deref()
            .and_then(parse_duration_ms)
            .and_then(|ms| now_ms.checked_add(ms));
        (at, text)
    } else if let Some(caps) = EPOCH.captures(detail) {
        let at = caps[1].parse::<i64>().ok().and_then(|secs| secs.checked_mul(1000));
        (at, None)
    } else {
        (None, None)
    };

    let lower = detail.to_ascii_lowercase();
    let window = if contains_any(&lower, &["5-hour", "five-hour", "session limit"]) {
        Some("5h")
    } else if contains_any(&lower, &["weekly", "opus limit", "sonnet limit"]) {
        Some("7d")
    } else {
        resets_at_ms.map(|at| if at - now_ms > FIVE_HOUR_WINDOW_MS { "7d" } else { "5h" })
    };

    if let Some(window) = window {
        params.insert("quota_window".to_owned(), window.to_owned());
    }
    if let Some(at) = resets_at_ms {
        params.insert("resets_at_ms".to_owned(), at.to_string());
    }
    if let Some(text) = reset_text.filter(|text| !text.is_empty()) {
        params.insert("reset_text".to_owned(), text);
    }
    params
}

/// The moment a clock time in `zone` names: on its date when it has one, else
/// the next time the clock reads it.
fn clock_reset<Z: TimeZone>(caps: &Captures<'_>, now_ms: i64, zone: &Z) -> Option<i64> {
    let mut hour: u32 = caps.name("hour")?.as_str().parse().ok()?;
    let minute: u32 = caps.name("min").map_or(Some(0), |m| m.as_str().parse().ok())?;
    if !(1..=12).contains(&hour) {
        return None;
    }
    let pm = caps.name("ampm")?.as_str().eq_ignore_ascii_case("pm");
    hour = match (hour, pm) {
        (12, false) => 0,
        (12, true) => 12,
        (h, true) => h + 12,
        (h, false) => h,
    };
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let at = |date: NaiveDate| {
        zone.from_local_datetime(&date.and_time(time))
            .earliest()
            .map(|moment| moment.timestamp_millis())
    };
    let now = zone.timestamp_millis_opt(now_ms).single()?;

    let Some(month) = caps.name("mon").and_then(|m| month_number(m.as_str())) else {
        let today = now.date_naive();
        let today_at = at(today)?;
        return if today_at + LATE_READ_MS >= now_ms {
            Some(today_at)
        } else {
            at(today.succ_opt()?)
        };
    };
    let day: u32 = caps.name("day")?.as_str().parse().ok()?;
    if let Some(year) = caps.name("year").and_then(|y| y.as_str().parse::<i32>().ok()) {
        return at(NaiveDate::from_ymd_opt(year, month, day)?);
    }
    // No year: this year's date, unless that is behind us (a January reset read in December).
    let this_year = at(NaiveDate::from_ymd_opt(now.year(), month, day)?)?;
    if this_year + DAY_MS >= now_ms {
        Some(this_year)
    } else {
        at(NaiveDate::from_ymd_opt(now.year() + 1, month, day)?)
    }
}

fn month_number(name: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let prefix = name.get(..3)?.to_ascii_lowercase();
    MONTHS.iter().position(|m| *m == prefix).map(|i| i as u32 + 1)
}

/// `120h24m56s` → milliseconds.
fn parse_duration_ms(text: &str) -> Option<i64> {
    let mut total: i64 = 0;
    for caps in DURATION_PART.captures_iter(text) {
        let value: i64 = caps[1].parse().ok()?;
        let unit = match caps[2].to_ascii_lowercase().as_str() {
            "ms" => 1,
            "s" => 1000,
            "m" => MINUTE_MS,
            "h" => 60 * MINUTE_MS,
            "d" => DAY_MS,
            _ => return None,
        };
        total = total.checked_add(value.checked_mul(unit)?)?;
    }
    (total > 0).then_some(total)
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

#[cfg(test)]
mod tests {
    use chrono_tz::America::New_York;

    use super::*;

    fn params(detail: &str, now_ms: i64) -> BTreeMap<String, String> {
        quota_params_in(detail, now_ms, &New_York)
    }

    fn get<'a>(params: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
        params.get(key).map(String::as_str)
    }

    #[test]
    fn recognizes_subscription_limits_only() {
        for text in [
            "You've hit your 5-hour limit · resets 12:30pm (America/New_York)",
            "You\u{2019}ve hit your weekly limit · resets Dec 3, 10am (America/New_York)",
            "You've hit your session limit · resets 11am (America/New_York)",
            "You've hit your Opus limit · resets 3pm (America/New_York)",
            "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at 1:44 PM.",
            "Claude AI usage limit reached|1754625600",
            r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached"}}"#,
            "RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 120h24m56s.",
        ] {
            assert!(is_quota_limit(&text.to_ascii_lowercase()), "{text}");
        }
        for text in [
            "API error 429: Too Many Requests",
            "Rate limited, retry after 5000ms",
            "disk quota exceeded",
            "You've hit a snag",
            "context window limit exceeded",
        ] {
            assert!(!is_quota_limit(&text.to_ascii_lowercase()), "{text}");
        }
    }

    #[test]
    fn claude_five_hour_limit_resets_at_its_clock_time() {
        // Seen 2026-11-28 15:33:39Z; the user went on at 17:40Z.
        let p = params(
            "You've hit your 5-hour limit · resets 12:30pm (America/New_York)",
            1_795_880_019_000,
        );
        assert_eq!(get(&p, "quota_window"), Some("5h"));
        assert_eq!(get(&p, "resets_at_ms"), Some("1795887000000"));
        assert_eq!(get(&p, "reset_text"), Some("12:30pm (America/New_York)"));
    }

    #[test]
    fn claude_weekly_limit_with_a_date() {
        let p = params(
            "You've hit your weekly limit · resets Dec 3, 10am (America/New_York)",
            1_796_007_600_000,
        );
        assert_eq!(get(&p, "quota_window"), Some("7d"));
        assert_eq!(get(&p, "resets_at_ms"), Some("1796310000000"));
    }

    #[test]
    fn a_date_without_a_year_rolls_into_next_year() {
        let p = params(
            "You've hit your weekly limit · resets Jan 2, 9am (America/New_York)",
            1_798_642_800_000,
        );
        assert_eq!(get(&p, "resets_at_ms"), Some("1798898400000"));
    }

    #[test]
    fn a_clock_time_already_past_is_tomorrow_unless_just_past() {
        let p = params(
            "You've hit your 5-hour limit · resets 3am (America/New_York)",
            1_795_924_800_000,
        );
        assert_eq!(get(&p, "resets_at_ms"), Some("1795939200000"));
        let late = params(
            "You've hit your 5-hour limit · resets 12:30pm (America/New_York)",
            1_795_887_300_000,
        );
        assert_eq!(get(&late, "resets_at_ms"), Some("1795887000000"));
    }

    #[test]
    fn the_named_zone_wins_over_the_machine_clock() {
        let p = params(
            "You've hit your session limit · resets 12am (Asia/Shanghai)",
            1_795_874_400_000,
        );
        assert_eq!(get(&p, "quota_window"), Some("5h"));
        assert_eq!(get(&p, "resets_at_ms"), Some("1795881600000"));
    }

    #[test]
    fn codex_limit_on_another_day_carries_its_date() {
        // Seen 2026-11-28 04:03:31Z (23:03 the day before in New York); the
        // gateway said the window reset at 05:44:54Z.
        let p = params(
            "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at Nov 28th, 2026 12:44 AM.",
            1_795_838_611_000,
        );
        assert_eq!(get(&p, "quota_window"), Some("5h"));
        assert_eq!(get(&p, "resets_at_ms"), Some("1795844640000"));
        assert_eq!(get(&p, "reset_text"), Some("Nov 28th, 2026 12:44 AM"));
    }

    #[test]
    fn codex_limit_through_the_acp_bridge() {
        // codex-acp's stderr, as recorded in `stderr_error_extractor`'s tests.
        let p = params(
            "You've hit your usage limit. To get more access now, send a request to your admin or try again at May 14th, 2026 8:16 PM.",
            1_778_700_000_000,
        );
        assert_eq!(get(&p, "reset_text"), Some("May 14th, 2026 8:16 PM"));
        assert_eq!(get(&p, "resets_at_ms"), Some("1778804160000"));
    }

    #[test]
    fn codex_limit_later_the_same_day() {
        let p = params(
            "You've hit your usage limit. … or try again at 1:44 PM.",
            1_795_878_000_000,
        );
        assert_eq!(get(&p, "resets_at_ms"), Some("1795891440000"));
        assert_eq!(get(&p, "quota_window"), Some("5h"));
    }

    #[test]
    fn a_reset_days_out_is_the_weekly_window() {
        let p = params(
            "You've hit your usage limit. try again at Dec 3rd, 2026 1:44 PM.",
            1_795_878_000_000,
        );
        assert_eq!(get(&p, "quota_window"), Some("7d"));
    }

    #[test]
    fn antigravity_counts_down_and_old_claude_gives_an_epoch() {
        let now = 1_795_878_000_000;
        let p = params(
            "RESOURCE_EXHAUSTED (code 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 120h24m56s.",
            now,
        );
        let in_ms = ((120 * 60 + 24) * 60 + 56) * 1000;
        assert_eq!(get(&p, "resets_at_ms"), Some((now + in_ms).to_string().as_str()));
        assert_eq!(get(&p, "reset_text"), Some("120h24m56s"));
        assert_eq!(get(&p, "quota_window"), Some("7d"));

        let old = params("Claude AI usage limit reached|1754625600", now);
        assert_eq!(get(&old, "resets_at_ms"), Some("1754625600000"));
    }

    #[test]
    fn no_reset_named_leaves_only_what_is_known() {
        let p = params(
            "You've hit your usage limit. Upgrade to Pro or try again later.",
            1_795_878_000_000,
        );
        assert!(p.is_empty());
        let weekly = params("You've hit your weekly limit", 1_795_878_000_000);
        assert_eq!(get(&weekly, "quota_window"), Some("7d"));
        assert_eq!(get(&weekly, "resets_at_ms"), None);
    }
}
