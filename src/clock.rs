//! The local date and time of a moment.

use std::fmt;

/// In seconds.
const DAY: u64 = 86_400;

/// A date and time on the wall clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateTime {
    pub year: i64,
    /// From 1.
    pub month: i64,
    pub day: i64,
    pub hour: i64,
    pub minute: i64,
    pub second: i64,
}

impl DateTime {
    /// `unix_secs` in the local time zone (UTC where that can't be read).
    pub fn local(unix_secs: u64) -> Self {
        in_local_zone(unix_secs).unwrap_or_else(|| Self::utc(unix_secs))
    }

    fn utc(unix_secs: u64) -> Self {
        let (year, month, day) = date_of((unix_secs / DAY).cast_signed());
        let second = (unix_secs % DAY).cast_signed();
        Self {
            year,
            month,
            day,
            hour: second / 3600,
            minute: second / 60 % 60,
            second: second % 60,
        }
    }
}

/// `2026-12-26 14:30`.
impl fmt::Display for DateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute
        )
    }
}

/// The year, month and day that is `days` after 1970-01-01.
///
/// Counts in years that start in March, so that a leap day is a year's last day, and in eras of
/// 400 years, which all have the same length (Howard Hinnant's `civil_from_days`).
fn date_of(days: i64) -> (i64, i64, i64) {
    const ERA: i64 = 146_097;
    // Era 0 starts on 0000-03-01, this many days before 1970-01-01.
    let days = days + 719_468;
    let (era, day_of_era) = (days / ERA, days % ERA);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let leap_days = year_of_era / 4 - year_of_era / 100;
    let day_of_year = day_of_era - (365 * year_of_era + leap_days);
    let from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * from_march + 2) / 5 + 1;
    let month = (from_march + 2) % 12 + 1;
    let year = era * 400 + year_of_era + i64::from(month < 3);
    (year, month, day)
}

#[cfg(unix)]
fn in_local_zone(unix_secs: u64) -> Option<DateTime> {
    let t = libc::time_t::try_from(unix_secs).ok()?;
    // SAFETY: a zeroed `tm` is valid, and `localtime_r` only writes into the one we pass.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return None;
    }
    Some(DateTime {
        year: i64::from(tm.tm_year) + 1900,
        month: i64::from(tm.tm_mon) + 1,
        day: tm.tm_mday.into(),
        hour: tm.tm_hour.into(),
        minute: tm.tm_min.into(),
        second: tm.tm_sec.into(),
    })
}

#[cfg(not(unix))]
fn in_local_zone(_unix_secs: u64) -> Option<DateTime> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_knows_leap_years_and_the_ends_of_months() {
        // The seconds are from `date -u -j -f '%F %T' <date> +%s`.
        let cases = [
            (0, (1970, 1, 1, 0, 0, 0)),
            (951_782_399, (2000, 2, 28, 23, 59, 59)),
            (951_782_400, (2000, 2, 29, 0, 0, 0)),
            (951_868_800, (2000, 3, 1, 0, 0, 0)),
            (1_798_295_405, (2026, 12, 26, 14, 30, 5)),
            (1_798_761_599, (2026, 12, 31, 23, 59, 59)),
            (4_107_542_400, (2100, 3, 1, 0, 0, 0)),
        ];
        for (secs, (year, month, day, hour, minute, second)) in cases {
            let expected = DateTime {
                year,
                month,
                day,
                hour,
                minute,
                second,
            };
            assert_eq!(DateTime::utc(secs), expected, "{secs}");
        }
    }

    #[test]
    fn it_is_written_to_the_minute() {
        assert_eq!(DateTime::utc(951_782_400).to_string(), "2000-02-29 00:00");
        assert_eq!(DateTime::utc(1_798_295_405).to_string(), "2026-12-26 14:30");
    }

    #[test]
    fn a_time_zone_is_less_than_a_day_from_utc() {
        for secs in [951_782_400, 1_798_295_405] {
            let local = DateTime::local(secs);
            let near = [secs - DAY, secs, secs + DAY].map(DateTime::utc);
            let date = |t: DateTime| (t.year, t.month, t.day);
            assert!(near.map(date).contains(&date(local)), "{local:?}");
            assert_eq!(local.second, DateTime::utc(secs).second);
        }
    }
}
