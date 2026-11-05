//! Reading numbers out of market questions.
//!
//! Two venues describe the same contract in prose, and the only machine-checkable
//! part of that prose is its numbers. `Over 108.5` and `Over 110.5` differ by two
//! characters and score about 0.97 on every text-similarity metric ever written, so
//! the numbers are what tells them apart -- both when grouping a threshold ladder
//! within one venue and when refusing a false match across two.
//!
//! Lives in `pm-core` so the scanner and the cross-venue matcher share one parser.
//! Two slightly different number parsers would be worse than none.

use rust_decimal::Decimal;

/// Every number in a question, as decimals, in the order they appear.
pub fn extract_numbers(question: &str) -> Vec<Decimal> {
    let mut out = Vec::new();
    let bytes: Vec<char> = question.chars().collect();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_digit()
            || (bytes[index] == '-' && bytes.get(index + 1).is_some_and(char::is_ascii_digit))
        {
            let start = index;
            if bytes[index] == '-' {
                index += 1;
            }
            while index < bytes.len()
                && (bytes[index].is_ascii_digit()
                    || (bytes[index] == '.'
                        && bytes.get(index + 1).is_some_and(char::is_ascii_digit)))
            {
                index += 1;
            }
            let text: String = bytes[start..index].iter().collect();
            if let Ok(value) = text.parse::<Decimal>() {
                out.push(value);
            }
        } else {
            index += 1;
        }
    }
    out
}

/// The question with every number replaced by `#`, so members of one ladder share a
/// key.
pub fn blank_numbers(question: &str) -> String {
    let mut out = String::with_capacity(question.len());
    let bytes: Vec<char> = question.chars().collect();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_digit()
            || (bytes[index] == '-' && bytes.get(index + 1).is_some_and(char::is_ascii_digit))
        {
            out.push('#');
            if bytes[index] == '-' {
                index += 1;
            }
            while index < bytes.len()
                && (bytes[index].is_ascii_digit()
                    || (bytes[index] == '.'
                        && bytes.get(index + 1).is_some_and(char::is_ascii_digit)))
            {
                index += 1;
            }
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    out
}

/// Whether two questions carry the same numbers, as a multiset.
///
/// Order is ignored but multiplicity is not: "between 50 and 60" and "between 60 and
/// 50" are the same claim, while "50 or 50" and "50" are not.
pub fn same_numbers(left: &str, right: &str) -> bool {
    let mut a = extract_numbers(left);
    let mut b = extract_numbers(right);
    a.sort();
    b.sort();
    a == b
}

const MONTHS: &[&str] = &[
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

/// Whether a word is a month name or its common three-letter abbreviation.
fn is_month(word: &str) -> bool {
    let lower = word.trim_matches(|c: char| !c.is_alphabetic()).to_lowercase();
    if lower.len() < 3 {
        return false;
    }
    MONTHS
        .iter()
        .any(|month| *month == lower || (lower.len() == 3 && month.starts_with(&lower)))
}

/// The numbers that define the *contract*, with calendar references removed.
///
/// # Why this is not just [`extract_numbers`]
///
/// Measured against live catalogues: a strict multiset comparison of title numbers
/// refused **3,034 of 3,155** scored Polymarket/Kalshi pairs. The cause is a
/// systematic asymmetry in how the two venues write titles. Polymarket names the date
/// in prose -- *"...in their December 4 matchup"*, *"...in 2026"* -- while Kalshi
/// carries it in the ticker and leaves the title clean. So the two sides disagree on
/// numbers that are not contract terms at all, and that disagreement is **already
/// checked**, properly and in calendar arithmetic, by the matcher's separate end-date
/// gate.
///
/// Keeping the redundant check would not make the matcher stricter; it would make it
/// blind. So years and month-day references are stripped here, and the real
/// thresholds -- `108.5`, `-21.5`, `3.5%` -- stay fully gated.
///
/// # The gap this leaves, stated plainly
///
/// A genuine threshold that happens to be a bare integer in 1900..=2100 escapes the
/// gate: *"Will the S&P close above 2000"* would compare equal to *"...above 2050"*.
/// Two things stand behind it -- the end-date gate and a human reading both rulebooks
/// before anything is confirmed -- and the alternative is a matcher that proposes
/// nothing at all. Note the collision needs a four-digit strike inside a two-century
/// window; a decimal strike such as `2000.5` is not stripped.
pub fn contract_numbers(text: &str) -> Vec<Decimal> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut kept = String::with_capacity(text.len());

    for (index, word) in words.iter().enumerate() {
        let bare: String = word
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '.')
            .collect();

        // A bare four-digit integer in a plausible year range is a date, not a strike.
        if !bare.contains('.')
            && bare.len() == 4
            && bare
                .parse::<u32>()
                .is_ok_and(|year| (1900..=2100).contains(&year))
        {
            continue;
        }

        // A day number sitting next to a month name is a date too.
        if !bare.is_empty()
            && !bare.contains('.')
            && bare.parse::<u32>().is_ok_and(|day| (1..=31).contains(&day))
        {
            let before = index.checked_sub(1).and_then(|i| words.get(i));
            let after = words.get(index + 1);
            if before.is_some_and(|w| is_month(w)) || after.is_some_and(|w| is_month(w)) {
                continue;
            }
        }

        kept.push_str(word);
        kept.push(' ');
    }

    extract_numbers(&kept)
}

/// Whether two questions agree on their contract-defining numbers.
///
/// The decisive gate on a cross-venue match. See [`contract_numbers`] for what is
/// deliberately excluded and why.
pub fn same_contract_numbers(left: &str, right: &str) -> bool {
    let mut a = contract_numbers(left);
    let mut b = contract_numbers(right);
    a.sort();
    b.sort();
    a == b
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn decimals_and_negatives_are_read_whole() {
        assert_eq!(
            extract_numbers("Spread: Chiefs (-21.5) vs 3 others"),
            vec![dec!(-21.5), dec!(3)]
        );
    }

    #[test]
    fn a_trailing_full_stop_is_not_part_of_the_number() {
        assert_eq!(extract_numbers("Above 3.5."), vec![dec!(3.5)]);
    }

    #[test]
    fn blanking_collapses_a_ladder_to_one_shape() {
        assert_eq!(blank_numbers("Will the total be over 108.5?"), "Will the total be over #?");
        assert_eq!(
            blank_numbers("Will the total be over 108.5?"),
            blank_numbers("Will the total be over 110.5?")
        );
    }

    #[test]
    fn two_questions_differing_only_in_a_threshold_do_not_share_numbers() {
        // The reason this module is in pm-core. These two score ~0.97 on any text
        // metric and are different contracts; the numbers are the only thing that
        // says so.
        assert!(!same_numbers("Total over 108.5", "Total over 110.5"));
        assert!(same_numbers("Total over 108.5", "total OVER 108.5?"));
    }

    #[test]
    fn number_order_does_not_matter_but_multiplicity_does() {
        assert!(same_numbers("between 50 and 60", "between 60 and 50"));
        assert!(!same_numbers("50 or 50", "50"));
    }

    #[test]
    fn a_question_with_no_numbers_matches_another_with_none() {
        assert!(same_numbers("Who wins the election?", "Will Macron leave office?"));
    }

    #[test]
    fn a_year_in_the_title_is_a_date_not_a_strike() {
        // Measured: this asymmetry alone refused 3,034 of 3,155 live pairs. The two
        // venues' end dates are compared properly elsewhere.
        assert_eq!(contract_numbers("Will X happen in 2026?"), Vec::new());
        assert!(same_contract_numbers(
            "Will X happen in 2026?",
            "Will X happen?"
        ));
    }

    #[test]
    fn a_day_beside_a_month_name_is_a_date_not_a_strike() {
        assert_eq!(
            contract_numbers("Mavericks beat Grizzlies by more than 5.5 in their December 4 matchup"),
            vec![dec!(5.5)]
        );
        assert_eq!(contract_numbers("Resolves on 4 December"), Vec::new());
        assert_eq!(contract_numbers("Resolves on Dec 4"), Vec::new());
    }

    #[test]
    fn real_thresholds_survive_the_calendar_stripping() {
        // The gate must still do its actual job.
        assert!(!same_contract_numbers(
            "Total over 108.5 points on December 4",
            "Total over 110.5 points"
        ));
        assert!(!same_contract_numbers(
            "US headline CPI in December 2031: Above 3.5%",
            "US headline CPI in December 2031: Above 4.0%"
        ));
        assert!(same_contract_numbers(
            "US headline CPI in December 2031: Above 3.5%",
            "CPI above 3.5%"
        ));
    }

    #[test]
    fn a_bare_number_that_is_not_beside_a_month_is_still_a_strike() {
        // 4 on its own is a contract term; only a calendar context removes it.
        assert_eq!(contract_numbers("Will they win by 4 goals?"), vec![dec!(4)]);
    }

    #[test]
    fn a_decimal_strike_in_the_year_range_is_not_stripped() {
        // The documented gap is only bare four-digit integers. 2000.5 stays.
        assert_eq!(contract_numbers("S&P above 2000.5"), vec![dec!(2000.5)]);
    }
}
