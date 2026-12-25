//! Pure-Rust civil-date conversion (Howard Hinnant's algorithm) using a cached UTC offset so hot
//! card rendering and UI-thread query parsing never touch SQLite for timestamps.

use shelf_core::{LocalTime, ParsedQuery};
use shelf_store::WallTime;

const SECS_PER_DAY: i64 = 86_400;
/// `WallTime::day_number` offset for 1970-01-01 (matches `julianday('1970-01-01') - 1721059.5`).
const UNIX_EPOCH_DAY_NUMBER: i64 = 719_528;

/// Converts a Unix timestamp in milliseconds to a [`WallTime`] using a fixed `utc_offset_secs`
/// (seconds east of UTC). Zero allocations, zero syscalls, zero SQLite calls.
#[must_use]
pub(crate) fn wall_time_with_offset(unix_ms: u64, utc_offset_secs: i64) -> WallTime {
    let utc_secs = i64::try_from(unix_ms / 1_000).unwrap_or(i64::MAX / 2);
    let local_secs = utc_secs.saturating_add(utc_offset_secs);
    let unix_days = local_secs.div_euclid(SECS_PER_DAY);
    let secs_of_day = local_secs.rem_euclid(SECS_PER_DAY);
    let (year, month, day) = civil_from_days(unix_days);
    let day_number = unix_days.saturating_add(UNIX_EPOCH_DAY_NUMBER);
    WallTime {
        year: u32::try_from(year.max(0)).unwrap_or(0),
        month,
        day,
        hour: u32::try_from(secs_of_day / 3_600).unwrap_or(0),
        minute: u32::try_from((secs_of_day % 3_600) / 60).unwrap_or(0),
        day_number: u32::try_from(day_number.max(0)).unwrap_or(0),
    }
}

/// Derives the local UTC offset in seconds (rounded to the nearest minute) by comparing a Unix
/// timestamp against SQLite's [`WallTime`] for the same instant.
#[must_use]
pub(crate) fn offset_secs_from_wall(unix_ms: u64, wall: WallTime) -> i64 {
    let local_days = days_from_civil(
        i64::from(wall.year),
        i64::from(wall.month),
        i64::from(wall.day),
    );
    let local_secs =
        local_days * SECS_PER_DAY + i64::from(wall.hour) * 3_600 + i64::from(wall.minute) * 60;
    let utc_secs = (i64::try_from(unix_ms / 1_000).unwrap_or(0) / 60) * 60;
    local_secs - utc_secs
}

/// Parses a search string synchronously using a cached UTC offset (zero SQLite calls).
#[must_use]
pub(crate) fn parse_query_with_offset(
    input: &str,
    now_ms: u64,
    utc_offset_secs: i64,
) -> ParsedQuery {
    let offset = |_unix_s: i64| utc_offset_secs;
    ParsedQuery::parse_local(
        input,
        &LocalTime {
            now_ms,
            utc_offset_at: &offset,
        },
    )
}

/// Howard Hinnant's `civil_from_days`: converts days since 1970-01-01 to `(year, month, day)`.
#[must_use]
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (
        year,
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

/// Howard Hinnant's `days_from_civil`: converts `(year, month, day)` to days since 1970-01-01.
#[must_use]
pub(crate) fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m_shifted = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_shifted + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_protocol::DeviceId;
    use shelf_store::{ShelfStore, StoreConfig};

    #[test]
    fn wall_time_matches_sqlite_local_time() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            ShelfStore::open(&StoreConfig::new(dir.path().into()), DeviceId::new("test")).unwrap();
        let samples = [
            1_700_000_000_000u64, // 2023-11-14T22:13:20Z
            1_766_586_000_000u64, // 2025-12-24
            1_780_000_000_000u64, // 2026-05-28
        ];
        for ms in samples {
            let expected = store.local_time(ms).unwrap();
            let offset = offset_secs_from_wall(ms, expected);
            let actual = wall_time_with_offset(ms, offset);
            assert_eq!(actual, expected, "mismatch for {ms} (offset={offset})");
        }
    }

    #[test]
    fn epoch_and_leap_day_round_trip() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        let leap = days_from_civil(2024, 2, 29);
        assert_eq!(civil_from_days(leap), (2024, 2, 29));
        assert_eq!(civil_from_days(leap + 1), (2024, 3, 1));
        let thursday = wall_time_with_offset(0, 0);
        assert_eq!(thursday.day_number % 7, 5, "Thursday in theme::format_when");
    }
}
