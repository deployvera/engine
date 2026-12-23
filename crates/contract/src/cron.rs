// SPDX-License-Identifier: FSL-1.1-ALv2
//! Five-field cron expressions in UTC: minute, hour, day of month, month, day of week. Numbers,
//! `*`, ranges (`1-5`), steps (`*/15`, `10-50/10`) and lists (`1,15`); no names, no `@daily`.

/// One bit per allowed value of each field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// The day-of-month / day-of-week field starts with `*` (see [`Cron::matches`]).
    any_day: bool,
    any_weekday: bool,
}

fn number(text: &str, min: u32, max: u32) -> Option<u32> {
    let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| text.parse().ok()).flatten().filter(|n| (min..=max).contains(n))
}

fn field(text: &str, min: u32, max: u32) -> Option<u64> {
    let mut bits = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, Some(number(step, 1, max)?)),
            None => (part, None),
        };
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (min, max),
            Some((from, to)) => (number(from, min, max)?, number(to, min, max)?),
            // A step needs a range to walk over.
            None if step.is_some() => return None,
            None => {
                let value = number(range, min, max)?;
                (value, value)
            }
        };
        if from > to {
            return None;
        }
        for value in (from..=to).step_by(step.unwrap_or(1) as usize) {
            bits |= 1 << value;
        }
    }
    Some(bits)
}

impl Cron {
    pub fn parse(text: &str) -> Result<Cron, String> {
        const RULE: &str = "cron must be five fields (minute hour day month weekday) of numbers, \
                            *, ranges, steps and lists, in UTC";
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else { return Err(RULE.into()) };
        let parsed = (|| {
            let weekdays = field(weekday, 0, 7)?;
            Some(Cron {
                minutes: field(minute, 0, 59)?,
                hours: field(hour, 0, 23)?,
                days: field(day, 1, 31)?,
                months: field(month, 1, 12)?,
                // 7 is Sunday too.
                weekdays: (weekdays | weekdays >> 7) & 0x7f,
                any_day: day.starts_with('*'),
                any_weekday: weekday.starts_with('*'),
            })
        })();
        parsed.ok_or_else(|| RULE.into())
    }

    /// `weekday` is 0 for Sunday. As in Vixie cron: when both the day of month and the day of
    /// week are restricted, either one is enough; otherwise both must match.
    pub fn matches(&self, minute: u32, hour: u32, day: u32, month: u32, weekday: u32) -> bool {
        let has = |bits: u64, value: u32| value < 64 && bits & (1 << value) != 0;
        let (day, weekday) = (has(self.days, day), has(self.weekdays, weekday));
        let date = if self.any_day || self.any_weekday { day && weekday } else { day || weekday };
        date && has(self.minutes, minute) && has(self.hours, hour) && has(self.months, month)
    }

    /// Whether `minute` (Unix time / 60) is a tick.
    pub fn is_tick(&self, minute: i64) -> bool {
        let (day, rest) = (minute.div_euclid(MINUTES_A_DAY), minute.rem_euclid(MINUTES_A_DAY));
        let (month, day_of_month) = civil(day);
        // Day 0 (1970-01-01) was a Thursday.
        let weekday = (day + 4).rem_euclid(7) as u32;
        self.matches((rest % 60) as u32, (rest / 60) as u32, day_of_month, month, weekday)
    }

    /// The last `count` ticks before `now`, newest first (both in Unix time / 60). Fewer when the
    /// expression is rarer than that within [`LOOK_BACK_DAYS`].
    pub fn ticks_before(&self, now: i64, count: usize) -> Vec<i64> {
        (now - LOOK_BACK_DAYS * MINUTES_A_DAY..now)
            .rev()
            .filter(|minute| self.is_tick(*minute))
            .take(count)
            .collect()
    }
}

const MINUTES_A_DAY: i64 = 1440;
const LOOK_BACK_DAYS: i64 = 70;

/// Month and day of month of a day counted from 1970-01-01 (Howard Hinnant's civil_from_days).
fn civil(day: i64) -> (u32, u32) {
    let doe = (day + 719_468).rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let shifted = (5 * doy + 2) / 153;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    (month as u32, (doy - (153 * shifted + 2) / 5 + 1) as u32)
}

#[cfg(test)]
mod tests {
    use super::Cron;

    fn cron(text: &str) -> Cron {
        Cron::parse(text).unwrap()
    }

    /// The minutes of an hour the expression allows.
    fn minutes(text: &str) -> Vec<u32> {
        let cron = cron(&format!("{text} * * * *"));
        (0..60).filter(|m| cron.matches(*m, 0, 1, 1, 0)).collect()
    }

    #[test]
    fn stars_numbers_ranges_steps_and_lists() {
        assert_eq!(minutes("*").len(), 60);
        assert_eq!(minutes("7"), [7]);
        assert_eq!(minutes("1-4"), [1, 2, 3, 4]);
        assert_eq!(minutes("*/15"), [0, 15, 30, 45]);
        assert_eq!(minutes("10-40/10"), [10, 20, 30, 40]);
        assert_eq!(minutes("5,1,50-52"), [1, 5, 50, 51, 52]);
        let nightly = cron("30 3 * * *");
        assert!(nightly.matches(30, 3, 9, 6, 2));
        assert!(!nightly.matches(30, 4, 9, 6, 2) && !nightly.matches(31, 3, 9, 6, 2));
        assert!(cron("0 0 * 2 *").matches(0, 0, 1, 2, 0));
        assert!(!cron("0 0 * 2 *").matches(0, 0, 1, 3, 0));
    }

    #[test]
    fn past_ticks_follow_the_calendar() {
        // 2028-03-01 00:10 UTC, a Wednesday right after a leap day.
        let now = 1_835_481_600 / 60 + 10;
        let day = 1440;
        let midnight = now - 10;
        assert_eq!(cron("0 0 * * *").ticks_before(now, 2), [midnight, midnight - day]);
        assert_eq!(cron("10 0 * * *").ticks_before(now, 1), [midnight + 10 - day], "not yet");
        assert_eq!(cron("0 0 29 2 *").ticks_before(now, 2), [midnight - day]);
        assert_eq!(cron("0 0 * * 0").ticks_before(now, 1), [midnight - 3 * day]);
        assert_eq!(cron("*/5 * * * *").ticks_before(now, 2), [midnight + 5, midnight]);
        assert!(cron("0 0 31 2 *").ticks_before(now, 1).is_empty());
    }

    #[test]
    fn a_restricted_day_of_month_and_weekday_are_alternatives() {
        let either = cron("0 0 13 * 5");
        assert!(either.matches(0, 0, 13, 1, 2), "the 13th, not a Friday");
        assert!(either.matches(0, 0, 20, 1, 5), "a Friday, not the 13th");
        assert!(!either.matches(0, 0, 14, 1, 2));
        let weekdays = cron("0 0 * * 1-5");
        assert!(weekdays.matches(0, 0, 13, 1, 1) && !weekdays.matches(0, 0, 13, 1, 0));
        let first = cron("0 0 1 * *");
        assert!(first.matches(0, 0, 1, 1, 0) && !first.matches(0, 0, 2, 1, 1));
        // `*/2` starts with a star, so both must match.
        let both = cron("0 0 */2 * 1");
        assert!(both.matches(0, 0, 3, 1, 1));
        assert!(!both.matches(0, 0, 3, 1, 2) && !both.matches(0, 0, 4, 1, 1));
        for sunday in ["0 0 * * 0", "0 0 * * 7", "0 0 * * 5-7"] {
            assert!(cron(sunday).matches(0, 0, 9, 1, 0), "{sunday}");
        }
    }

    #[test]
    fn month_ends_match_only_where_the_day_exists() {
        let last_of_long = cron("0 0 31 * *");
        assert!(last_of_long.matches(0, 0, 31, 1, 3));
        assert!(!last_of_long.matches(0, 0, 30, 4, 3));
        let ends = cron("0 0 28-31 * *");
        assert!(ends.matches(0, 0, 28, 2, 3) && ends.matches(0, 0, 29, 2, 4));
        assert!(!ends.matches(0, 0, 1, 3, 5));
    }

    #[test]
    fn everything_else_is_refused() {
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5/10 * * * *",
            "5-1 * * * *",
            "1,,2 * * * *",
            "-1 * * * *",
            "+1 * * * *",
            "a * * * *",
            "* * * jan *",
            "@daily",
        ] {
            assert!(Cron::parse(bad).is_err(), "{bad}");
        }
    }
}
