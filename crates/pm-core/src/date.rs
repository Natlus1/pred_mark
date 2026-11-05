//! A deliberately tiny date helper.
//!
//! This system needs very little from a calendar -- how many days until an ISO date,
//! and whether two venues' settlement dates agree -- and pulling a full datetime
//! library in for that would be the larger cost.
//!
//! Lives in `pm-core` rather than in the scanner because the cross-venue matcher
//! needs the same arithmetic and must stay free of I/O.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl Date {
    /// Parses the leading `YYYY-MM-DD` of a string, ignoring any time component.
    pub fn parse_prefix(raw: &str) -> Option<Self> {
        let bytes = raw.as_bytes();
        if bytes.len() < 10 {
            return None;
        }
        Some(Self {
            year: raw.get(0..4)?.parse().ok()?,
            month: raw.get(5..7)?.parse().ok()?,
            day: raw.get(8..10)?.parse().ok()?,
        })
    }

    /// Days from `other` to `self`, floored at zero.
    ///
    /// The clamp happens *before* the cast. Saturating in `i64` and then casting a
    /// negative to `u32` wraps it into a number in the billions, which would make a
    /// market that resolved last month look like the most distant one on the board.
    pub fn days_since(self, other: Self) -> u32 {
        (self.to_days() - other.to_days()).max(0) as u32
    }

    /// Signed day difference, `self - other`.
    ///
    /// The matcher needs the magnitude of a disagreement between two venues' dates,
    /// in both directions, so it cannot use the clamped [`Self::days_since`].
    pub fn signed_days_since(self, other: Self) -> i64 {
        self.to_days() - other.to_days()
    }

    /// Days since an arbitrary epoch, via the standard civil-date algorithm.
    pub fn to_days(self) -> i64 {
        let year = if self.month <= 2 {
            self.year - 1
        } else {
            self.year
        } as i64;
        let era = if year >= 0 { year } else { year - 399 } / 400;
        let year_of_era = year - era * 400;
        let month = self.month as i64;
        let day = self.day as i64;
        let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era - 719_468
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_iso_timestamp_parses_down_to_its_date() {
        assert_eq!(
            Date::parse_prefix("2026-11-02T15:33:58.344201Z"),
            Some(Date {
                year: 2026,
                month: 11,
                day: 2
            })
        );
    }

    #[test]
    fn a_string_too_short_to_hold_a_date_parses_to_nothing() {
        assert_eq!(Date::parse_prefix("2026-11"), None);
    }

    #[test]
    fn a_date_already_past_is_zero_days_away_not_four_billion() {
        // The clamp must happen before the cast to u32. Without it a market that
        // resolved last month reads as the most distant one on the board.
        let today = Date {
            year: 2026,
            month: 11,
            day: 2,
        };
        let last_month = Date {
            year: 2026,
            month: 10,
            day: 2,
        };
        assert_eq!(last_month.days_since(today), 0);
        assert_eq!(today.days_since(last_month), 31);
    }

    #[test]
    fn the_signed_difference_keeps_its_sign() {
        let earlier = Date {
            year: 2026,
            month: 11,
            day: 2,
        };
        let later = Date {
            year: 2026,
            month: 11,
            day: 5,
        };
        assert_eq!(later.signed_days_since(earlier), 3);
        assert_eq!(earlier.signed_days_since(later), -3);
    }

    #[test]
    fn leap_days_are_counted() {
        let before = Date {
            year: 2028,
            month: 2,
            day: 28,
        };
        let after = Date {
            year: 2028,
            month: 3,
            day: 1,
        };
        assert_eq!(after.days_since(before), 2);
    }
}
