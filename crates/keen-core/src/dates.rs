//! Business-date resolution for recency decay.
//!
//! `mtime` answers "when was this file last written", which is not the same
//! question as "when does this conversation/note belong". A bulk re-clean (for
//! example a WeChat export rewritten with a newer cleaner) stamps every old
//! conversation with today's mtime, and recency decay then treats 2022 chats and
//! 2026 chats identically — the exact failure this module exists to prevent.
//!
//! Resolution order, most trustworthy first:
//!
//! 1. frontmatter `date`
//! 2. a date embedded in the path or filename (`YYYY-MM-DD`, `YYYY-MM`, `YYYY/`)
//! 3. frontmatter `updated`
//! 4. filesystem `mtime` — only when nothing above yielded a date
//!
//! The function is pure and cheap (one metadata string, one path), so search
//! uses it at query time. No re-embedding is needed to correct recency, which
//! matters when a collection already holds hundreds of thousands of vectors.

use regex::Regex;
use std::sync::OnceLock;

/// Where the resolved date came from. Reported in `--explain` so a suspicious
/// ordering can be traced to its input rather than guessed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateSource {
    FrontmatterDate,
    PathDate,
    FrontmatterUpdated,
    Mtime,
}

impl DateSource {
    pub fn as_str(self) -> &'static str {
        match self {
            DateSource::FrontmatterDate => "frontmatter.date",
            DateSource::PathDate => "path",
            DateSource::FrontmatterUpdated => "frontmatter.updated",
            DateSource::Mtime => "mtime",
        }
    }
}

/// A resolved business date.
#[derive(Debug, Clone)]
pub struct BusinessDate {
    /// Unix seconds at 00:00 UTC of the resolved day.
    pub secs: i64,
    pub source: DateSource,
    /// The literal date text that produced it, for transparency.
    pub text: String,
}

fn date_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // Longest form first so `2026-11-02` is not read as `2026-11`.
    RE.get_or_init(|| {
        Regex::new(r"(?P<y>\d{4})(?:-(?P<m>\d{2})(?:-(?P<d>\d{2}))?)?").expect("constant regex")
    })
}

/// Parse the first plausible calendar date at the start of `s`.
///
/// Only accepts month 1..=12 and day 1..=31; a stray `2099` style number inside
/// an identifier is therefore still accepted as a year (that is fine — it is a
/// year in the future and the age clamp handles it), but `2026-99` is rejected
/// rather than turned into a nonsense timestamp.
pub fn parse_date_prefix(s: &str) -> Option<(i64, String)> {
    let s = s.trim().trim_matches('"').trim_matches('\'');
    let caps = date_re().captures(s)?;
    // The match must start at position 0 of the candidate segment.
    let whole = caps.get(0)?;
    if whole.start() != 0 {
        return None;
    }
    let y: i32 = caps.name("y")?.as_str().parse().ok()?;
    let m: u32 = caps
        .name("m")
        .map(|x| x.as_str().parse().ok())
        .unwrap_or(Some(1))?;
    let d: u32 = caps
        .name("d")
        .map(|x| x.as_str().parse().ok())
        .unwrap_or(Some(1))?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let dt = chrono::NaiveDate::from_ymd_opt(y, m, d)?;
    let secs = dt.and_hms_opt(0, 0, 0)?.and_utc().timestamp();
    Some((secs, whole.as_str().to_string()))
}

/// Find the most specific date inside a vault-relative path.
///
/// The *last* segment wins (the filename), then parents are scanned right to
/// left, because `2022/陈超凤/2022-12.md` should resolve from the filename and
/// `2026-W45/2026-11-02-3dda3b7c.md` from the leading date of its own name.
pub fn date_from_path(path: &str) -> Option<(i64, String)> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for seg in segs.iter().rev() {
        // Strip a trailing extension so `2022-12.md` reads as `2022-12`.
        let stem = seg.rsplit_once('.').map(|(a, _)| a).unwrap_or(seg);
        for candidate in [stem, *seg] {
            // Scan each dash-delimited window: `2026-11-02-3dda3b7c` starts
            // with a date, while `2026-W45` does not.
            let mut rest = candidate;
            while !rest.is_empty() {
                if let Some(found) = parse_date_prefix(rest) {
                    return Some(found);
                }
                match rest.split_once('-') {
                    Some((_, tail)) => rest = tail,
                    None => break,
                }
            }
            if let Some(found) = parse_date_prefix(candidate) {
                return Some(found);
            }
        }
    }
    None
}

/// Read `date` / `updated` out of a stored chunk `meta_json` object.
fn meta_field(meta_json: &str, key: &str) -> Option<String> {
    if meta_json.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(meta_json).ok()?;
    v.get(key)
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolve the business date for one document.
pub fn resolve(path: &str, meta_json: &str, mtime: i64) -> BusinessDate {
    if let Some(text) = meta_field(meta_json, "date") {
        if let Some((secs, text)) = parse_date_prefix(&text) {
            return BusinessDate { secs, source: DateSource::FrontmatterDate, text };
        }
    }
    if let Some((secs, text)) = date_from_path(path) {
        return BusinessDate { secs, source: DateSource::PathDate, text };
    }
    if let Some(text) = meta_field(meta_json, "updated") {
        if let Some((secs, text)) = parse_date_prefix(&text) {
            return BusinessDate { secs, source: DateSource::FrontmatterUpdated, text };
        }
    }
    BusinessDate {
        secs: mtime,
        source: DateSource::Mtime,
        text: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;

    fn ymd(y: i32, m: u32, d: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp()
    }

    #[test]
    fn frontmatter_date_beats_a_fresh_mtime() {
        // The real failure: a re-clean rewrote a 2022 chat in 2026.
        let mtime = ymd(2026, 11, 29);
        let bd = resolve("2022/陈超凤/2022-12.md", r#"{"date":"2022-12-01"}"#, mtime);
        assert_eq!(bd.source, DateSource::FrontmatterDate);
        assert_eq!(bd.secs, ymd(2022, 12, 1));
    }

    #[test]
    fn path_date_is_used_when_frontmatter_has_none() {
        let mtime = ymd(2026, 11, 29);
        let bd = resolve("2022/陈超凤/2022-12.md", r#"{"date":null}"#, mtime);
        assert_eq!(bd.source, DateSource::PathDate);
        assert_eq!(bd.secs, ymd(2022, 12, 1));
        assert_eq!(bd.text, "2022-12");
    }

    #[test]
    fn full_date_wins_over_month_in_the_same_name() {
        let bd = resolve("deepseek-harness/2026-W45/2026-11-02-3dda3b7c.md", "{}", 0);
        assert_eq!(bd.source, DateSource::PathDate);
        assert_eq!(bd.secs, ymd(2026, 11, 2));
    }

    #[test]
    fn week_style_directory_does_not_parse_as_a_month() {
        // `2026-W45` must not be read as 2026-??; the filename supplies the day.
        let bd = resolve("a/2026-W45/2026-11-02-x.md", "{}", 0);
        assert_eq!(bd.secs, ymd(2026, 11, 2));
    }

    #[test]
    fn mtime_is_only_the_last_resort() {
        let mtime = ymd(2026, 11, 29);
        let bd = resolve("concepts/现金流.md", "{}", mtime);
        assert_eq!(bd.source, DateSource::Mtime);
        assert_eq!(bd.secs, mtime);
    }

    #[test]
    fn invalid_calendar_dates_are_rejected() {
        assert!(parse_date_prefix("2026-99-01").is_none());
        assert!(parse_date_prefix("2026-11-45").is_none());
        assert!(parse_date_prefix("2026-11-02").is_some());
        assert!(parse_date_prefix("2026").is_some());
        assert!(parse_date_prefix("no date here").is_none());
    }

    #[test]
    fn future_and_old_dates_are_both_resolved() {
        let bd = resolve("libraries/2024/2024-01-05-note.md", "{}", 0);
        assert_eq!(bd.secs, ymd(2024, 1, 5));
        let bd2 = resolve("x/2099-01-01.md", "{}", 0);
        assert!(bd2.secs > ymd(2090, 1, 1));
        let _ = DAY;
    }
}