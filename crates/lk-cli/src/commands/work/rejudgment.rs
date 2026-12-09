//! When a request its host answered without a usable result is asked again unattended. An
//! answer that held its request (a needs-action, an unusable reply, a refusal, a request that
//! failed again after its host answered others) is one judgment of that request, and a model
//! may judge it otherwise later; an operator's retry still asks it at once.
//!
//! Every hold keeps its judgment in its own record, written in the plan that records the hold:
//! an operational hold in its failure (`HostEnd`), a semantic hold as `Judged`. A hold recorded
//! without one, before judgments were kept with their holds, is due at once, which costs one
//! call and never holds a request longer.

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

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

/// When a semantic hold was judged, and how many consecutive re-judgments held its request
/// before. Later judgments order after earlier ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Judged {
    at: Timestamp,
    #[serde(default, skip_serializing_if = "is_zero")]
    rejudgments: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl Judged {
    /// The first judgment of a request its store did not hold before.
    pub(in crate::commands) fn first() -> Self {
        Self {
            at: Timestamp::now(),
            rejudgments: 0,
        }
    }

    /// The judgment a store records for a request: a renewal of `prior`, the judgment of the same
    /// request a record held before (`Some(None)` when that hold kept none), or a first one.
    pub(in crate::commands) fn recorded(prior: Option<Option<Self>>) -> Self {
        prior.map_or_else(Self::first, Self::renew)
    }

    /// The judgment a store records for a request it held before under `prior`, `None` when that
    /// hold kept none: a hold recorded again while it stands keeps its judgment, and a renewal
    /// once it came due counts one more re-judgment, which spaces the next.
    pub(in crate::commands) fn renew(prior: Option<Self>) -> Self {
        Self::renew_at(prior, Timestamp::now())
    }

    fn renew_at(prior: Option<Self>, now: Timestamp) -> Self {
        match prior {
            Some(prior) if now < prior.due() => prior,
            Some(prior) => Self {
                at: now,
                rejudgments: prior.rejudgments.saturating_add(1),
            },
            None => Self {
                at: now,
                rejudgments: 1,
            },
        }
    }

    /// The judgment taking the most bytes, which a record reserves room for.
    pub(in crate::commands) fn widest() -> Self {
        Self {
            at: Timestamp::MAX,
            rejudgments: u32::MAX,
        }
    }

    fn due(self) -> Timestamp {
        due(self.at, self.rejudgments)
    }

    /// This judgment moved back by `elapsed`, as if made that much earlier.
    #[cfg(test)]
    fn aged(self, elapsed: SignedDuration) -> Self {
        Self {
            at: self.at.checked_sub(elapsed).unwrap(),
            ..self
        }
    }
}

/// Until when a hold judged `judged` stands: `None` once due, or for a hold recorded without its
/// judgment. A store refuses a different answer to a held request only before this time, since
/// admission sends no request while its hold stands, so such an answer was asked by a writer
/// that found the hold due.
pub(in crate::commands) fn held_until(judged: Option<Judged>) -> Option<Timestamp> {
    judged
        .map(Judged::due)
        .filter(|due| Timestamp::now() < *due)
}

/// `reason` while a hold judged `judged` stands, naming when it is asked again; `None` once it
/// is due, so its request is asked again.
pub(in crate::commands) fn standing(judged: Option<Judged>, reason: String) -> Option<String> {
    held_until(judged).map(|due| format!("{reason}; asked again automatically after {due}"))
}

/// Moves every judgment in the record at `path` back by `elapsed`, as if made that much earlier,
/// leaving every other byte as it was, since stores refuse records not in their canonical form.
#[cfg(test)]
pub(in crate::commands) fn age(path: &std::path::Path, elapsed: SignedDuration) {
    let mut raw = std::fs::read_to_string(path).unwrap();
    let mut from = 0;
    while let Some(found) = raw[from..].find("\"judged\"") {
        let key = from + found;
        let at = key + raw[key..].find("\"at\"").unwrap() + 4;
        let open = at + raw[at..].find('"').unwrap();
        let close = open + 1 + raw[open + 1..].find('"').unwrap();
        let earlier = (raw[open + 1..close].parse::<Timestamp>().unwrap() - elapsed).to_string();
        raw.replace_range(open + 1..close, &earlier);
        from = open + 1 + earlier.len();
    }
    std::fs::write(path, raw).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_second(seconds).unwrap()
    }

    #[test]
    fn a_held_request_is_asked_again_after_a_day_then_doubling_up_to_a_week() {
        let days = |rejudgments| interval(rejudgments).as_hours() / 24;
        assert_eq!((0..6).map(days).collect::<Vec<_>>(), [1, 2, 4, 7, 7, 7]);
        assert_eq!(days(u32::MAX), 7);
        assert_eq!(due(at(0), 1), at(2 * DAY));
        assert_eq!(due(Timestamp::MAX, 0), Timestamp::MAX);
    }

    #[test]
    fn a_renewal_keeps_a_standing_judgment_and_spaces_one_that_came_due() {
        let first = Judged {
            at: at(10),
            rejudgments: 0,
        };
        assert_eq!(
            Judged::renew_at(Some(first), at(10 + DAY - 1)),
            first,
            "a hold recorded again while it stands keeps its judgment"
        );
        let renewed = Judged::renew_at(Some(first), at(10 + DAY));
        assert_eq!(
            renewed,
            Judged {
                at: at(10 + DAY),
                rejudgments: 1
            }
        );
        assert_eq!(renewed.due(), at(10 + 3 * DAY));
        assert_eq!(
            Judged::renew_at(None, at(5)),
            Judged {
                at: at(5),
                rejudgments: 1
            },
            "a renewal of a hold recorded without its judgment counts one"
        );
        assert_eq!(standing(None, "held".into()), None);
        assert!(
            standing(Some(Judged::first()), "held".into())
                .unwrap()
                .starts_with("held; asked again automatically after")
        );
        assert_eq!(
            held_until(Some(Judged::first().aged(SignedDuration::from_hours(24)))),
            None
        );
    }
}
