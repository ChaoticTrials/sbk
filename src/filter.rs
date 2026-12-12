use std::path::PathBuf;

use crate::format::header::Algorithm;

pub struct CompressOptions {
    pub output: PathBuf,
    pub threads: usize,
    pub level: u32,           // compression level 1–9
    pub algorithm: Algorithm, // compression algorithm
    pub max_age: Option<u64>, // milliseconds; None = no relative age filter
    pub since: Option<i64>,   // millisecond Unix timestamp; None = no absolute filter
    pub patterns: FilterMode,
    pub include_session_lock: bool, // if true, session.lock is not excluded
    pub quiet: bool,                // if true, suppress all stdout output
}

pub enum FilterMode {
    None,
    Exclude(Vec<glob::Pattern>), // skip matching files
    Include(Vec<glob::Pattern>), // skip non-matching files
}

/// Call once before walkdir traversal. Returns current time in ms since Unix epoch.
pub fn capture_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// Oldest accepted mtime for `--max-age`: `now_ms - max_age_ms`, saturating.
///
/// An age beyond `i64::MAX` ms cannot be represented as a timestamp offset, so
/// it is clamped: it still places the cutoff far before any real mtime, which
/// means "no age limit" rather than a wrapped cutoff in the future.
pub(crate) fn max_age_cutoff_ms(now_ms: i64, max_age_ms: u64) -> i64 {
    now_ms.saturating_sub(i64::try_from(max_age_ms).unwrap_or(i64::MAX))
}

/// Returns true if this file should be included in the archive.
/// rel_path:    forward-slash-separated relative path within the world directory.
/// mtime_ms:    file's last-modified time in milliseconds since Unix epoch.
/// now_ms:      current time captured once at startup (used for --max-age).
/// max_age_ms:  --max-age value in milliseconds; None = no relative filter.
/// since_ms:    --since value as a millisecond Unix timestamp; None = no absolute filter.
pub fn accept(
    rel_path: &str,
    mtime_ms: i64,
    now_ms: i64,
    max_age_ms: Option<u64>,
    since_ms: Option<i64>,
    filter: &FilterMode,
    include_session_lock: bool,
) -> bool {
    // 1. Hardcoded skip (overridable)
    if !include_session_lock && rel_path == "session.lock" {
        return false;
    }

    // 2. Relative age filter: file must be newer than (now - max_age_ms)
    if let Some(age) = max_age_ms
        && mtime_ms < max_age_cutoff_ms(now_ms, age)
    {
        return false;
    }

    // 3. Absolute timestamp filter: file mtime must be >= since_ms
    if let Some(since) = since_ms
        && mtime_ms < since
    {
        return false;
    }

    // 4. Pattern filter
    match filter {
        FilterMode::None => true,
        FilterMode::Exclude(patterns) => !patterns.iter().any(|p| p.matches(rel_path)),
        FilterMode::Include(patterns) => patterns.iter().any(|p| p.matches(rel_path)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_lock_excluded_by_default() {
        assert!(!accept(
            "session.lock",
            i64::MAX,
            0,
            None,
            None,
            &FilterMode::None,
            false
        ));
    }

    #[test]
    fn session_lock_included_when_flag_set() {
        assert!(accept(
            "session.lock",
            i64::MAX,
            0,
            None,
            None,
            &FilterMode::None,
            true
        ));
    }

    #[test]
    fn max_age_boundary() {
        // now_ms = 1_000_000, max_age = 100 ms → cutoff = 999_900
        assert!(!accept(
            "level.dat",
            999_899,
            1_000_000,
            Some(100),
            None,
            &FilterMode::None,
            false
        ));
        assert!(accept(
            "level.dat",
            999_900,
            1_000_000,
            Some(100),
            None,
            &FilterMode::None,
            false
        ));
        assert!(accept(
            "level.dat",
            1_000_000,
            1_000_000,
            Some(100),
            None,
            &FilterMode::None,
            false
        ));
    }

    #[test]
    fn max_age_above_i64_max_places_no_limit_on_file_age() {
        for age in [i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            assert!(
                accept(
                    "level.dat",
                    0,
                    1_700_000_000_000,
                    Some(age),
                    None,
                    &FilterMode::None,
                    false
                ),
                "age {age} must not exclude an old file"
            );
        }
    }

    #[test]
    fn max_age_cutoff_never_wraps_or_overflows() {
        let now = 1_700_000_000_000;
        assert_eq!(max_age_cutoff_ms(now, 100), now - 100);
        assert_eq!(max_age_cutoff_ms(now, i64::MAX as u64), now - i64::MAX);
        assert_eq!(max_age_cutoff_ms(now, i64::MAX as u64 + 1), now - i64::MAX);
        assert_eq!(max_age_cutoff_ms(now, u64::MAX), now - i64::MAX);
        assert_eq!(max_age_cutoff_ms(i64::MIN, u64::MAX), i64::MIN);
        assert_eq!(max_age_cutoff_ms(i64::MIN, 1), i64::MIN);
    }

    #[test]
    fn since_boundary() {
        assert!(!accept(
            "level.dat",
            999_999,
            0,
            None,
            Some(1_000_000),
            &FilterMode::None,
            false
        ));
        assert!(accept(
            "level.dat",
            1_000_000,
            0,
            None,
            Some(1_000_000),
            &FilterMode::None,
            false
        ));
    }

    #[test]
    fn max_age_and_since_both_active() {
        // now=2_000_000, max_age=500_000 → relative cutoff=1_500_000
        // since=1_600_000 → effective cutoff is max(1_500_000, 1_600_000) = 1_600_000
        let now = 2_000_000i64;
        let age = Some(500_000u64);
        let since = Some(1_600_000i64);
        assert!(!accept(
            "f",
            1_599_999,
            now,
            age,
            since,
            &FilterMode::None,
            false
        ));
        assert!(accept(
            "f",
            1_600_000,
            now,
            age,
            since,
            &FilterMode::None,
            false
        ));
    }

    #[test]
    fn include_filter() {
        let p = glob::Pattern::new("region/*.mca").unwrap();
        let f = FilterMode::Include(vec![p]);
        assert!(accept("region/r.0.0.mca", 0, 0, None, None, &f, false));
        assert!(!accept("level.dat", 0, 0, None, None, &f, false));
    }

    #[test]
    fn exclude_filter() {
        let p = glob::Pattern::new("DIM-1/**").unwrap();
        let f = FilterMode::Exclude(vec![p]);
        assert!(!accept(
            "DIM-1/region/r.0.0.mca",
            0,
            0,
            None,
            None,
            &f,
            false
        ));
        assert!(accept("region/r.0.0.mca", 0, 0, None, None, &f, false));
    }

    #[test]
    fn star_in_an_exclude_pattern_also_matches_across_path_separators() {
        let f = FilterMode::Exclude(vec![glob::Pattern::new("region/*.mca").unwrap()]);
        assert!(!accept("region/r.0.0.mca", 0, 0, None, None, &f, false));
        assert!(!accept("region/sub/x.mca", 0, 0, None, None, &f, false));
        assert!(accept(
            "DIM-1/region/r.0.0.mca",
            0,
            0,
            None,
            None,
            &f,
            false
        ));

        let f = FilterMode::Exclude(vec![glob::Pattern::new("*.zip").unwrap()]);
        assert!(!accept("backup.zip", 0, 0, None, None, &f, false));
        assert!(!accept("a/b/backup.zip", 0, 0, None, None, &f, false));
    }

    #[test]
    fn star_in_an_include_pattern_also_matches_across_path_separators() {
        let f = FilterMode::Include(vec![glob::Pattern::new("playerdata/*").unwrap()]);
        assert!(accept("playerdata/abc.dat", 0, 0, None, None, &f, false));
        assert!(accept(
            "playerdata/old/abc.dat",
            0,
            0,
            None,
            None,
            &f,
            false
        ));
        assert!(!accept("stats/abc.json", 0, 0, None, None, &f, false));
    }
}
