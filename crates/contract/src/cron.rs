// SPDX-License-Identifier: FSL-1.1-ALv2
//! Five-field cron expressions in UTC: minute, hour, day of month, month, day of week. Numbers,
//! `*`, ranges (`1-5`), steps (`*/15`, `10-50/10`) and lists (`1,15`); no names, no `@daily`.
//! The calendar itself (which day a minute falls on) is Postgres's.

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
