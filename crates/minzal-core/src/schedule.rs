use chrono::{Datelike, Days, NaiveDateTime, NaiveTime};
use serde::{Deserialize, Serialize};

/// Daily working hours of a queue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    pub start: NaiveTime,
    /// Without an end the queue runs until it is empty, for up to 24 hours.
    pub stop: Option<NaiveTime>,
    /// Monday first.
    pub days: [bool; 7],
}

impl Schedule {
    /// Whether the queue should be running. `now` is local time.
    ///
    /// Hours may pass midnight: 23:00 to 06:00 on Mondays ends on Tuesday.
    pub fn is_open(&self, now: NaiveDateTime) -> bool {
        [0, 1].into_iter().any(|back| {
            let Some(day) = now.date().checked_sub_days(Days::new(back)) else { return false };
            if !self.days[day.weekday().num_days_from_monday() as usize] {
                return false;
            }
            let start = day.and_time(self.start);
            let stop = match self.stop {
                Some(t) if t > self.start => day.and_time(t),
                Some(t) => day.and_time(t) + Days::new(1),
                None => start + Days::new(1),
            };
            (start..stop).contains(&now)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    /// 2026-12-28 is a Monday.
    fn at(day: u32, h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, day).unwrap().and_hms_opt(h, m, 0).unwrap()
    }

    fn t(h: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, 0, 0).unwrap()
    }

    #[test]
    fn hours_that_pass_midnight_belong_to_the_day_they_start() {
        let mut days = [false; 7];
        days[0] = true;
        let s = Schedule { start: t(23), stop: Some(t(6)), days };
        assert!(!s.is_open(at(28, 5, 0)), "Monday morning belongs to Sunday");
        assert!(s.is_open(at(28, 23, 0)));
        assert!(s.is_open(at(29, 5, 59)));
        assert!(!s.is_open(at(29, 6, 0)));
        assert!(!s.is_open(at(29, 23, 30)));
    }

    #[test]
    fn simple_hours() {
        let s = Schedule { start: t(2), stop: Some(t(8)), days: [true; 7] };
        assert!(!s.is_open(at(28, 1, 59)));
        assert!(s.is_open(at(28, 2, 0)));
        assert!(!s.is_open(at(28, 8, 0)));
    }
}
