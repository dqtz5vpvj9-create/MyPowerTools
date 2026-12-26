//! Pure-Rust Gregorian calendar helpers for UI-only builds without `chrono`.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CivilDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl CivilDate {
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().split('-');
        let year = parts.next()?.parse::<i32>().ok()?;
        let month = parts.next()?.parse::<u32>().ok()?;
        let day = parts.next()?.parse::<u32>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        if !(1..=12).contains(&month) {
            return None;
        }
        let max_day = days_in_month(year, month);
        if day < 1 || day > max_day {
            return None;
        }
        Some(Self { year, month, day })
    }

    pub fn format(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    pub fn add_days(self, delta: i64) -> Self {
        let days = days_from_civil(self.year, self.month, self.day) + delta;
        let (year, month, day) = civil_from_days(days);
        Self { year, month, day }
    }

    pub fn period_start(self, grain: &str) -> Self {
        match grain {
            "month" => Self {
                year: self.year,
                month: self.month,
                day: 1,
            },
            "quarter" => Self {
                year: self.year,
                month: ((self.month - 1) / 3) * 3 + 1,
                day: 1,
            },
            "year" => Self {
                year: self.year,
                month: 1,
                day: 1,
            },
            _ => self,
        }
    }

    pub fn shift_period(self, grain: &str, delta: i32) -> Self {
        match grain {
            "month" => add_months(self.period_start("month"), delta),
            "quarter" => add_months(self.period_start("quarter"), delta * 3),
            "year" => Self {
                year: (self.year + delta).max(1),
                month: 1,
                day: 1,
            },
            _ => self.add_days(delta as i64),
        }
    }

    pub fn period_label(self, grain: &str) -> String {
        match grain {
            "month" => format!("{}年{}月", self.year, self.month),
            "quarter" => format!("{}年第{}季度", self.year, (self.month - 1) / 3 + 1),
            "year" => format!("{}年", self.year),
            _ => format!("{}/{}/{}", self.year, self.month, self.day),
        }
    }

    pub fn heat_day_label(self, today: Option<CivilDate>) -> String {
        if let Some(t) = today {
            if self == t {
                return "今天".to_string();
            }
            if self == t.add_days(-1) {
                return "昨天".to_string();
            }
        }
        format!("{:02}-{:02}", self.month, self.day)
    }
}

pub fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

fn add_months(date: CivilDate, delta: i32) -> CivilDate {
    let total = date.year * 12 + (date.month as i32 - 1) + delta;
    let year = total.div_euclid(12).max(1);
    let month = (total.rem_euclid(12) + 1) as u32;
    let max_day = days_in_month(year, month);
    CivilDate {
        year,
        month,
        day: date.day.min(max_day),
    }
}

/// Howard Hinnant's proleptic Gregorian days-since-Unix-epoch formula.
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Inverse of `days_from_civil`.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}
