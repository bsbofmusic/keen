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
//! 2. frontmatter `started_at` (for example a session export's start time)
//! 3. frontmatter `created`
//! 4. a date embedded in the path or filename (`YYYY-MM-DD`, `YYYY-MM`, or a
//!    whole `YYYY` segment such as `2022/` or `2022.md`; years 1900..=2100)
//! 5. frontmatter `updated`
//! 6. filesystem `mtime` — only when nothing above yielded a date
//!
//! `started_at` and `created` are not typed frontmatter fields, so they are read
//! from `meta_json.extra` (the first pair with that key); a top-level member of
//! the same name is accepted too. A timestamp such as
//! `2026-11-02T10:00:00+08:00` resolves to its leading calendar date; time
//! zones are not converted.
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
    FrontmatterStartedAt,
    FrontmatterCreated,
    PathDate,
    FrontmatterUpdated,
    Mtime,
}

impl DateSource {
    pub fn as_str(self) -> &'static str {
        match self {
            DateSource::FrontmatterDate => "frontmatter.date",
            DateSource::FrontmatterStartedAt => "frontmatter.started_at",
            DateSource::FrontmatterCreated => "frontmatter.created",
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
        // ASCII digits only: `\d` would also match full-width digits.
        Regex::new(r"(?P<y>[0-9]{4})(?:-(?P<m>[0-9]{2})(?:-(?P<d>[0-9]{2}))?)?")
            .expect("constant regex")
    })
}

/// Parse the first plausible calendar date at the start of `s`.
///
/// Only accepts month 1..=12 and day 1..=31; a stray `2099` style number inside
/// an identifier is therefore still accepted as a year (that is fine — it is a
/// year in the future and the age clamp handles it), but `2026-99` is rejected
/// rather than turned into a nonsense timestamp. A group followed directly by
/// another digit is part of a longer number, so `20261102`, a unix timestamp
/// such as `1730512800`, and `2026-11-022` all return `None`. Anything after
/// the date that is not a digit is ignored: `2026-10-28T09:03:21.573Z` is
/// 2026-10-28.
pub fn parse_date_prefix(s: &str) -> Option<(i64, String)> {
    let s = s.trim().trim_matches('"').trim_matches('\'');
    let caps = date_re().captures(s)?;
    // The match must start at position 0 of the candidate segment.
    let whole = caps.get(0)?;
    if whole.start() != 0 || s[whole.end()..].starts_with(char::is_numeric) {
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
/// left, because `2022/某人/2022-12.md` should resolve from the filename and
/// `2026-W45/2026-11-02-3dda3b7c.md` from the leading date of its own name.
///
/// Paths are noisier than frontmatter, so two rules apply here only: a bare
/// year counts only when it is the whole segment (`2022/`, `2022.md`), which
/// keeps `2026-W45` and `0001-adr.md` from yielding a date; and the year must
/// lie in 1900..=2100.
pub fn date_from_path(path: &str) -> Option<(i64, String)> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for seg in segs.iter().rev() {
        // Strip a trailing extension so `2022-12.md` reads as `2022-12`.
        let stem = seg.rsplit_once('.').map(|(a, _)| a).unwrap_or(seg);
        // `text` is the matched date, which starts with four ASCII digits.
        let usable = |text: &str| {
            let year_ok = text
                .get(..4)
                .and_then(|y| y.parse::<i32>().ok())
                .is_some_and(|y| (1900..=2100).contains(&y));
            year_ok && (text.len() > 4 || text == stem)
        };
        for candidate in [stem, *seg] {
            // Scan each dash-delimited window: `2026-11-02-3dda3b7c` starts
            // with a date, while `2026-W45` does not.
            let mut rest = candidate;
            while !rest.is_empty() {
                if let Some(found) = parse_date_prefix(rest).filter(|(_, t)| usable(t)) {
                    return Some(found);
                }
                match rest.split_once('-') {
                    Some((_, tail)) => rest = tail,
                    None => break,
                }
            }
        }
    }
    None
}

/// Parse a stored chunk `meta_json` object; anything unreadable is `Null`.
fn parse_meta(meta_json: &str) -> serde_json::Value {
    if meta_json.is_empty() {
        return serde_json::Value::Null;
    }
    serde_json::from_str(meta_json).unwrap_or(serde_json::Value::Null)
}

/// Read one frontmatter value from `meta_json`: a top-level member (`date`,
/// `updated`, ...) or else the first `extra` pair with exactly that key, which
/// is where untyped keys such as `started_at` and `created` are stored.
fn meta_field(meta: &serde_json::Value, key: &str) -> Option<String> {
    let from_extra = || {
        meta.get("extra")?
            .as_array()?
            .iter()
            .find(|pair| pair.get(0).and_then(|k| k.as_str()) == Some(key))?
            .get(1)?
            .as_str()
    };
    meta.get(key)
        .and_then(|x| x.as_str())
        .or_else(from_extra)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolve the business date for one document.
pub fn resolve(path: &str, meta_json: &str, mtime: i64) -> BusinessDate {
    let meta = parse_meta(meta_json);
    let leading = [
        ("date", DateSource::FrontmatterDate),
        ("started_at", DateSource::FrontmatterStartedAt),
        ("created", DateSource::FrontmatterCreated),
    ];
    for (key, source) in leading {
        if let Some((secs, text)) = meta_field(&meta, key).and_then(|t| parse_date_prefix(&t)) {
            return BusinessDate { secs, source, text };
        }
    }
    if let Some((secs, text)) = date_from_path(path) {
        return BusinessDate { secs, source: DateSource::PathDate, text };
    }
    if let Some(text) = meta_field(&meta, "updated") {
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
        let bd = resolve("2022/某人/2022-12.md", r#"{"date":"2022-12-01"}"#, mtime);
        assert_eq!(bd.source, DateSource::FrontmatterDate);
        assert_eq!(bd.secs, ymd(2022, 12, 1));
    }

    #[test]
    fn path_date_is_used_when_frontmatter_has_none() {
        let mtime = ymd(2026, 11, 29);
        let bd = resolve("2022/某人/2022-12.md", r#"{"date":null}"#, mtime);
        assert_eq!(bd.source, DateSource::PathDate);
        assert_eq!(bd.secs, ymd(2022, 12, 1));
        assert_eq!(bd.text, "2022-12");
    }

    #[test]
    fn full_date_wins_over_month_in_the_same_name() {
        let bd = resolve("some-tool/2026-W45/2026-11-02-3dda3b7c.md", "{}", 0);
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

    #[test]
    fn started_at_from_extra_beats_the_path() {
        let meta = r#"{"date":null,"extra":[["title","x"],["started_at","2026-10-28T09:03:21.573Z"]]}"#;
        let bd = resolve("some-tool/2026-W45/2026-11-02-3dda3b7c.md", meta, 0);
        assert_eq!(bd.source, DateSource::FrontmatterStartedAt);
        assert_eq!(bd.source.as_str(), "frontmatter.started_at");
        assert_eq!(bd.secs, ymd(2026, 10, 28));
        assert_eq!(bd.text, "2026-10-28");
    }

    #[test]
    fn started_at_keeps_its_calendar_date_without_timezone_conversion() {
        // 01:00 at +08:00 is the previous day in UTC; the written date wins.
        let bd = resolve("x.md", r#"{"started_at":"2026-11-02T01:00:00+08:00"}"#, 0);
        assert_eq!(bd.source, DateSource::FrontmatterStartedAt);
        assert_eq!(bd.secs, ymd(2026, 11, 2));
    }

    #[test]
    fn created_from_extra_is_used_before_the_path() {
        let meta = r#"{"extra":[["created","2024-03-05"],["created","2025-01-01"]]}"#;
        let bd = resolve("2022/某人/2022-12.md", meta, 0);
        assert_eq!(bd.source, DateSource::FrontmatterCreated);
        assert_eq!(bd.source.as_str(), "frontmatter.created");
        // The first `created` pair wins.
        assert_eq!(bd.secs, ymd(2024, 3, 5));
    }

    #[test]
    fn started_at_beats_created_and_date_beats_both() {
        let meta = r#"{"extra":[["created","2024-03-05"],["started_at","2025-06-07"]]}"#;
        assert_eq!(resolve("x.md", meta, 0).secs, ymd(2025, 6, 7));
        let meta = r#"{"date":"2022-12-01","extra":[["created","2024-03-05"],["started_at","2025-06-07"]]}"#;
        let bd = resolve("x.md", meta, 0);
        assert_eq!(bd.source, DateSource::FrontmatterDate);
        assert_eq!(bd.secs, ymd(2022, 12, 1));
    }

    #[test]
    fn digit_runs_and_timestamps_are_rejected() {
        assert!(parse_date_prefix("20261102").is_none());
        assert!(parse_date_prefix("1730512800").is_none());
        assert!(parse_date_prefix("2026-11-022").is_none());
        assert!(parse_date_prefix("2026-111").is_none());
        let bd = parse_date_prefix("2026-10-28T09:03:21.573Z").unwrap();
        assert_eq!(bd, (ymd(2026, 10, 28), "2026-10-28".to_string()));
        // A unix timestamp in `date:` no longer resolves to year 1730.
        let mtime = ymd(2026, 11, 29);
        let bd = resolve("notes/x.md", r#"{"date":"1730512800"}"#, mtime);
        assert_eq!(bd.source, DateSource::Mtime);
        // Frontmatter still accepts a bare year.
        let bd = resolve("notes/x.md", r#"{"date":"2026"}"#, mtime);
        assert_eq!((bd.source, bd.secs), (DateSource::FrontmatterDate, ymd(2026, 1, 1)));
    }

    #[test]
    fn week_directory_no_longer_yields_january_first() {
        // Previously `2026-W45` was read as the bare year 2026 -> 2026-01-01.
        assert!(date_from_path("a/2026-W45/notes.md").is_none());
        let mtime = ymd(2026, 11, 29);
        let bd = resolve("a/2026-W45/notes.md", "{}", mtime);
        assert_eq!((bd.source, bd.secs), (DateSource::Mtime, mtime));
        assert!(date_from_path("notes-2026.md").is_none());
        assert!(date_from_path("2026-notes.md").is_none());
    }

    #[test]
    fn whole_year_segments_still_count() {
        assert_eq!(date_from_path("2022/某人/note.md"), Some((ymd(2022, 1, 1), "2022".to_string())));
        assert_eq!(date_from_path("x/2022.md"), Some((ymd(2022, 1, 1), "2022".to_string())));
        assert_eq!(date_from_path("2022/某人/2022-12.md").map(|d| d.1), Some("2022-12".to_string()));
    }

    #[test]
    fn out_of_range_path_years_are_rejected() {
        assert!(date_from_path("0001-adr.md").is_none());
        assert!(date_from_path("adr/0001/x.md").is_none());
        assert!(date_from_path("1850-01-01-x.md").is_none());
        assert!(date_from_path("2101/x.md").is_none());
        assert!(date_from_path("9999-12-31.md").is_none());
        assert_eq!(date_from_path("1900/x.md").map(|d| d.0), Some(ymd(1900, 1, 1)));
        assert_eq!(date_from_path("2100-12-31.md").map(|d| d.0), Some(ymd(2100, 12, 31)));
        // A bad year does not stop the scan of later windows.
        assert_eq!(date_from_path("0001-2026-11-02.md").map(|d| d.0), Some(ymd(2026, 11, 2)));
    }

    #[test]
    fn odd_inputs_never_panic() {
        let long_digits = "1".repeat(10_000);
        let long_dashes = "2026-".repeat(500);
        let deep_json = "[".repeat(10_000);
        let odd = [
            "",
            "\"",
            "'",
            "-",
            "--",
            "/",
            "//",
            ".md",
            "9999-12-31",
            "0000-01-01",
            "2026-02-30",
            "２０２６-１１",
            "2026２",
            "锟斤拷烫烫烫",
            "\u{FFFD}\u{FFFD}2026",
            "某人/日記/２０２６年.md",
            long_digits.as_str(),
            long_dashes.as_str(),
        ];
        for s in odd {
            let _ = parse_date_prefix(s);
            let _ = date_from_path(s);
            let extra = serde_json::json!({ "extra": [["started_at", s], ["created"], [1, 2]] });
            let metas = [
                String::new(),
                "{".to_string(),
                "null".to_string(),
                "[]".to_string(),
                r#"{"date":5,"extra":"x"}"#.to_string(),
                serde_json::json!({ "date": s, "created": s, "updated": s }).to_string(),
                extra.to_string(),
                deep_json.clone(),
            ];
            for meta in &metas {
                let bd = resolve(s, meta, 7);
                let _ = bd.source.as_str();
            }
        }
        assert_eq!(parse_date_prefix("9999-12-31").map(|d| d.0), Some(ymd(9999, 12, 31)));
        assert!(parse_date_prefix("0000-01-01").is_some());
        assert!(parse_date_prefix("２０２６-１１").is_none());
        assert!(parse_date_prefix("2026２").is_none());
        assert!(parse_date_prefix(&long_digits).is_none());
        assert!(parse_date_prefix("2026-02-30").is_none());
        assert_eq!(resolve("", "", 7).source, DateSource::Mtime);
        let bd = resolve(&long_dashes, &deep_json, 7);
        assert_eq!((bd.source, bd.secs), (DateSource::Mtime, 7));
    }
}