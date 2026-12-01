//! What is planned, and every decision about it, kept free of I/O so it can
//! be tested on its own.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
/// How long after the reset a plan fires. Codex names the reset to the minute,
/// cutting off the seconds, so a plan fired on the minute could still be
/// turned away.
const AFTER_RESET_MS: i64 = 90_000;
/// A plan never fires sooner than this from when it was made, whatever the
/// reset said: a reset already behind us would otherwise fire at once and,
/// should the limit still hold, hit it again straight away.
const MIN_LEAD_MS: i64 = MINUTE_MS;
/// The least time between two of a user's plans firing, so conversations that
/// ran into the same window do not all start again in the same second.
const STAGGER_MS: i64 = 45_000;
/// Only a window that resets within a day is waited out. A weekly limit
/// further off shows its reset time, and the user picks the work up.
pub(super) const MAX_AHEAD_MS: i64 = 24 * HOUR_MS;
/// A plan the app was not running to fire is dropped once it is this late:
/// by then the user has likely moved on.
const MAX_LATE_MS: i64 = 12 * HOUR_MS;
/// Resumes in a row that ran straight into a limit again. Past this the
/// conversation is no longer planned for on its own: the reset it reports is
/// not the one that holds it back.
const MAX_ROUNDS: u32 = 3;

/// A conversation's resume: when its window resets, and when "继续" goes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Plan {
    pub resets_at_ms: i64,
    pub fire_at_ms: i64,
}

/// One user's switch and plans.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Shelf {
    /// Every turn that runs into a limit is planned for, without asking.
    #[serde(default)]
    pub auto: bool,
    /// By conversation id.
    #[serde(default)]
    pub plans: BTreeMap<String, Plan>,
    /// By conversation id: resumes sent since its last turn that did not end
    /// on a limit.
    #[serde(default)]
    rounds: BTreeMap<String, u32>,
}

/// Everything planned, by user id. Kept as JSON in the data folder.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Book {
    #[serde(default)]
    users: BTreeMap<String, Shelf>,
}

/// A plan whose time has come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Due {
    pub user_id: String,
    pub conversation_id: String,
}

impl Shelf {
    /// Settles the end of a turn. `hit` is the reset of the limit the turn ran
    /// into: `Some(None)` when it ran into one whose reset is unknown. Any
    /// other end means the conversation got past its limit, or moved on
    /// without waiting for the plan. Returns whether anything changed.
    pub fn turn_ended(&mut self, conversation_id: &str, hit: Option<Option<i64>>, now: i64) -> bool {
        let Some(resets_at_ms) = hit else {
            let planned = self.plans.remove(conversation_id).is_some();
            let counted = self.rounds.remove(conversation_id).is_some();
            return planned || counted;
        };
        let wanted = self.auto || self.plans.contains_key(conversation_id);
        let rounds = self.rounds.get(conversation_id).copied().unwrap_or(0);
        let plan = resets_at_ms
            .filter(|resets| wanted && rounds < MAX_ROUNDS && resets - now <= MAX_AHEAD_MS)
            .map(|resets| self.plan_for(conversation_id, resets, now));
        match plan {
            Some(plan) => self.plans.insert(conversation_id.to_owned(), plan) != Some(plan),
            None => self.plans.remove(conversation_id).is_some(),
        }
    }

    /// The user asks for a conversation to be resumed after its reset.
    /// `None` when the reset is too far off to wait for.
    pub fn schedule(&mut self, conversation_id: &str, resets_at_ms: i64, now: i64) -> Option<Plan> {
        if resets_at_ms - now > MAX_AHEAD_MS {
            return None;
        }
        let plan = self.plan_for(conversation_id, resets_at_ms, now);
        self.plans.insert(conversation_id.to_owned(), plan);
        Some(plan)
    }

    pub fn cancel(&mut self, conversation_id: &str) -> bool {
        self.plans.remove(conversation_id).is_some()
    }

    fn plan_for(&self, conversation_id: &str, resets_at_ms: i64, now: i64) -> Plan {
        let mut others: Vec<i64> = self
            .plans
            .iter()
            .filter(|(id, _)| id.as_str() != conversation_id)
            .map(|(_, plan)| plan.fire_at_ms)
            .collect();
        others.sort_unstable();
        let mut fire_at_ms = (resets_at_ms + AFTER_RESET_MS).max(now + MIN_LEAD_MS);
        for other in others {
            if (other - fire_at_ms).abs() < STAGGER_MS {
                fire_at_ms = other + STAGGER_MS;
            }
        }
        Plan {
            resets_at_ms,
            fire_at_ms,
        }
    }
}

impl Book {
    pub fn shelf(&self, user_id: &str) -> Shelf {
        self.users.get(user_id).cloned().unwrap_or_default()
    }

    pub fn shelf_mut(&mut self, user_id: &str) -> &mut Shelf {
        self.users.entry(user_id.to_owned()).or_default()
    }

    /// Takes out the plans whose time has come. Those the app missed by too
    /// much are dropped; each of the rest counts as a round.
    pub fn take_due(&mut self, now: i64) -> (Vec<Due>, Vec<String>) {
        let mut due = Vec::new();
        let mut touched = Vec::new();
        for (user_id, shelf) in &mut self.users {
            let ripe: Vec<(String, Plan)> = shelf
                .plans
                .iter()
                .filter(|(_, plan)| plan.fire_at_ms <= now)
                .map(|(id, plan)| (id.clone(), *plan))
                .collect();
            if ripe.is_empty() {
                continue;
            }
            touched.push(user_id.clone());
            for (conversation_id, plan) in ripe {
                shelf.plans.remove(&conversation_id);
                if now - plan.fire_at_ms > MAX_LATE_MS {
                    continue;
                }
                *shelf.rounds.entry(conversation_id.clone()).or_default() += 1;
                due.push(Due {
                    user_id: user_id.clone(),
                    conversation_id,
                });
            }
        }
        (due, touched)
    }

    pub fn next_fire_at(&self) -> Option<i64> {
        self.users
            .values()
            .flat_map(|shelf| shelf.plans.values())
            .map(|plan| plan.fire_at_ms)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_795_800_000_000;

    fn auto_shelf() -> Shelf {
        Shelf {
            auto: true,
            ..Shelf::default()
        }
    }

    #[test]
    fn with_the_switch_on_a_limit_is_planned_for_a_little_after_its_reset() {
        let mut shelf = auto_shelf();
        let resets = NOW + 2 * HOUR_MS;
        assert!(shelf.turn_ended("c1", Some(Some(resets)), NOW));
        assert_eq!(
            shelf.plans["c1"],
            Plan {
                resets_at_ms: resets,
                fire_at_ms: resets + AFTER_RESET_MS
            }
        );
    }

    #[test]
    fn with_the_switch_off_a_limit_waits_for_the_user_to_ask() {
        let mut shelf = Shelf::default();
        assert!(!shelf.turn_ended("c1", Some(Some(NOW + HOUR_MS)), NOW));
        assert!(shelf.plans.is_empty());

        let plan = shelf.schedule("c1", NOW + HOUR_MS, NOW).expect("planned");
        assert_eq!(plan.fire_at_ms, NOW + HOUR_MS + AFTER_RESET_MS);
        // Running into the limit again keeps the plan the user asked for.
        assert!(shelf.turn_ended("c1", Some(Some(NOW + 2 * HOUR_MS)), NOW));
        assert_eq!(shelf.plans["c1"].resets_at_ms, NOW + 2 * HOUR_MS);
    }

    #[test]
    fn a_reset_more_than_a_day_off_or_unknown_is_not_waited_for() {
        let mut shelf = auto_shelf();
        assert!(!shelf.turn_ended("c1", Some(Some(NOW + MAX_AHEAD_MS + 1)), NOW));
        assert!(!shelf.turn_ended("c1", Some(None), NOW));
        assert!(shelf.plans.is_empty());
        assert_eq!(shelf.schedule("c1", NOW + 5 * 24 * HOUR_MS, NOW), None);
    }

    #[test]
    fn a_turn_that_ends_otherwise_means_the_conversation_moved_on() {
        let mut shelf = auto_shelf();
        shelf.turn_ended("c1", Some(Some(NOW + HOUR_MS)), NOW);
        assert!(shelf.turn_ended("c1", None, NOW + HOUR_MS / 2));
        assert!(shelf.plans.is_empty());
        assert!(!shelf.turn_ended("c1", None, NOW + HOUR_MS));
    }

    #[test]
    fn a_reset_already_behind_us_still_leaves_a_minute() {
        let mut shelf = auto_shelf();
        shelf.turn_ended("c1", Some(Some(NOW - 5 * MINUTE_MS)), NOW);
        assert_eq!(shelf.plans["c1"].fire_at_ms, NOW + MIN_LEAD_MS);
    }

    #[test]
    fn conversations_held_by_the_same_window_start_again_apart() {
        let mut shelf = auto_shelf();
        let resets = NOW + HOUR_MS;
        for id in ["a", "b", "c"] {
            shelf.turn_ended(id, Some(Some(resets)), NOW);
        }
        let mut fires: Vec<i64> = shelf.plans.values().map(|plan| plan.fire_at_ms).collect();
        fires.sort_unstable();
        assert_eq!(
            fires,
            vec![
                resets + AFTER_RESET_MS,
                resets + AFTER_RESET_MS + STAGGER_MS,
                resets + AFTER_RESET_MS + 2 * STAGGER_MS
            ]
        );
    }

    #[test]
    fn due_plans_are_taken_once_and_missed_ones_are_dropped() {
        let mut book = Book::default();
        let shelf = book.shelf_mut("u1");
        shelf.auto = true;
        shelf.turn_ended("soon", Some(Some(NOW)), NOW - HOUR_MS);
        shelf.turn_ended("missed", Some(Some(NOW - 13 * HOUR_MS)), NOW - 20 * HOUR_MS);
        shelf.turn_ended("later", Some(Some(NOW + HOUR_MS)), NOW);
        assert_eq!(book.next_fire_at(), Some(NOW - 13 * HOUR_MS + AFTER_RESET_MS));

        let (due, touched) = book.take_due(NOW + AFTER_RESET_MS);
        assert_eq!(
            due,
            vec![Due {
                user_id: "u1".into(),
                conversation_id: "soon".into()
            }]
        );
        assert_eq!(touched, vec!["u1".to_owned()]);
        assert_eq!(book.shelf("u1").plans.keys().collect::<Vec<_>>(), vec!["later"]);
        assert!(book.take_due(NOW + AFTER_RESET_MS).0.is_empty());
    }

    #[test]
    fn resumes_that_keep_running_into_a_limit_stop_after_three() {
        let mut book = Book::default();
        book.shelf_mut("u1").auto = true;
        let mut now = NOW;
        for _ in 0..MAX_ROUNDS {
            assert!(book.shelf_mut("u1").turn_ended("c1", Some(Some(now)), now));
            now += 2 * MINUTE_MS;
            assert_eq!(book.take_due(now).0.len(), 1);
        }
        assert!(!book.shelf_mut("u1").turn_ended("c1", Some(Some(now + HOUR_MS)), now));

        // Getting past the limit starts the count again.
        book.shelf_mut("u1").turn_ended("c1", None, now);
        assert!(book.shelf_mut("u1").turn_ended("c1", Some(Some(now + HOUR_MS)), now));
    }

    #[test]
    fn the_book_reads_back_what_it_wrote() {
        let mut book = Book::default();
        book.shelf_mut("u1").auto = true;
        book.shelf_mut("u1").turn_ended("c1", Some(Some(NOW + HOUR_MS)), NOW);
        let json = serde_json::to_string(&book).expect("json");
        assert_eq!(serde_json::from_str::<Book>(&json).expect("book"), book);
        assert_eq!(serde_json::from_str::<Book>("{}").expect("empty"), Book::default());
    }
}
