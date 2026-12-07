//! When a request its host answered without a usable result is asked again unattended. An
//! answer that held its request (a needs-action, an unusable reply, a refusal, a request that
//! failed again after its host answered others) is one judgment of that request, and a model
//! may judge it otherwise later; an operator's retry still asks it at once.

use jiff::{SignedDuration, Timestamp};

/// How long a request held for the `rejudgments + 1`th consecutive time stands before it is
/// asked again: a day, then two, four, and a week from then on. A request held for its own
/// sake therefore costs at most one call per interval.
pub(in crate::commands) fn interval(rejudgments: u32) -> SignedDuration {
    const DAYS: [i64; 4] = [1, 2, 4, 7];
    let days = DAYS
        [usize::try_from(rejudgments).map_or(DAYS.len() - 1, |index| index.min(DAYS.len() - 1))];
    SignedDuration::from_hours(24 * days)
}

/// When a hold recorded at `held_at` after `rejudgments` earlier re-judgments is asked again.
pub(in crate::commands) fn due(held_at: Timestamp, rejudgments: u32) -> Timestamp {
    held_at
        .checked_add(interval(rejudgments))
        .unwrap_or(Timestamp::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_request_is_asked_again_after_a_day_then_doubling_up_to_a_week() {
        let days = |rejudgments| interval(rejudgments).as_hours() / 24;
        assert_eq!((0..6).map(days).collect::<Vec<_>>(), [1, 2, 4, 7, 7, 7]);
        assert_eq!(days(u32::MAX), 7);
        let at = Timestamp::from_second(0).unwrap();
        assert_eq!(due(at, 1), Timestamp::from_second(2 * 86_400).unwrap());
        assert_eq!(due(Timestamp::MAX, 0), Timestamp::MAX);
    }
}
