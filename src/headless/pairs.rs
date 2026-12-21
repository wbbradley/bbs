//! One turn for a message and its group copy (D138 item 4), as Hub's
//! runner does. A member that is also a cc may get both the original and
//! the group's copy of it; whichever arrives first takes the turn, and the
//! other, already marked read by the consuming read, takes none. They pair
//! only by the full rule, which the server reads from each message's exact
//! bytes as a key (the original's ID) and a digest (`pair_key`,
//! `pair_digest`): a copy that differs in any part is a separate message
//! and takes its own turn.

use std::collections::{HashMap, VecDeque};

use crate::proto;

/// How many originals the runner remembers for pairing.
const MAX_PAIRS: usize = 1000;

/// Recent originals and member copies by the original's ID. Each of at most
/// [`MAX_PAIRS`] keys holds the original's digest once it has arrived and,
/// until then, the latest copy's, so what is kept stays bounded whatever a
/// peer sends. A matching copy displaced by a later differing one before
/// the original arrives only costs the original its own turn.
#[derive(Default)]
pub(crate) struct Pairs {
    held: HashMap<String, Slot>,
    order: VecDeque<String>,
}

#[derive(Default)]
struct Slot {
    original: Option<String>,
    copy: Option<String>,
}

impl Pairs {
    /// Record `m`; whether it pairs with a message already held, so it
    /// takes no turn of its own.
    pub(crate) fn second(&mut self, m: &proto::Message) -> bool {
        let (Some(key), Some(digest)) = (&m.pair_key, &m.pair_digest) else {
            return false;
        };
        let copy = m.original_from.is_some() || m.group_notice == Some(true);
        if !self.held.contains_key(key) {
            self.order.push_back(key.clone());
            if self.order.len() > MAX_PAIRS
                && let Some(old) = self.order.pop_front()
            {
                self.held.remove(&old);
            }
        }
        let slot = self.held.entry(key.clone()).or_default();
        if copy {
            if let Some(original) = &slot.original {
                return original == digest;
            }
            slot.copy = Some(digest.clone());
            return false;
        }
        if slot.original.is_some() {
            return false; // the original's ID again: not a pair
        }
        slot.original = Some(digest.clone());
        slot.copy.as_ref() == Some(digest)
    }

    /// Drop from `mail` what pairs with a message already taken, returning
    /// the IDs dropped.
    pub(crate) fn filter(&mut self, mail: &mut Vec<proto::Message>) -> Vec<i64> {
        let mut dropped = Vec::new();
        mail.retain(|m| {
            let second = self.second(m);
            if second {
                dropped.push(m.id);
            }
            !second
        });
        dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn original(id: i64, digest: &str) -> proto::Message {
        proto::Message {
            id,
            from_name: "id:ann@work".into(),
            body: "hello".into(),
            pair_key: Some("work:m1".into()),
            pair_digest: Some(digest.into()),
            ..Default::default()
        }
    }

    fn copy(id: i64, digest: &str) -> proto::Message {
        proto::Message {
            from_name: "id:ops@hub".into(),
            original_from: Some("id:ann@work".into()),
            ..original(id, digest)
        }
    }

    fn turns(mail: Vec<proto::Message>) -> Vec<i64> {
        let mut pairs = Pairs::default();
        let mut taken = Vec::new();
        // One message per batch, as they may arrive apart.
        for m in mail {
            let mut batch = vec![m];
            pairs.filter(&mut batch);
            taken.extend(batch.iter().map(|m| m.id));
        }
        taken
    }

    #[test]
    fn an_original_and_its_copy_take_one_turn_in_either_order() {
        assert_eq!(turns(vec![original(1, "d"), copy(2, "d")]), [1]);
        assert_eq!(turns(vec![copy(2, "d"), original(1, "d")]), [2]);
        // In one batch too.
        let mut pairs = Pairs::default();
        let mut batch = vec![original(1, "d"), copy(2, "d")];
        assert_eq!(pairs.filter(&mut batch), [2]);
        assert_eq!(batch.len(), 1);
    }

    /// A copy that differs in any part the rule compares (body, original
    /// sender, original cc, thread) has another digest: two turns.
    #[test]
    fn a_mismatched_copy_takes_its_own_turn_in_either_order() {
        assert_eq!(turns(vec![original(1, "d"), copy(2, "x")]), [1, 2]);
        assert_eq!(turns(vec![copy(2, "x"), original(1, "d")]), [2, 1]);
        // A later differing copy displaces the matching one held: the
        // original then takes its own turn, never a lost one.
        assert_eq!(
            turns(vec![copy(2, "d"), copy(3, "x"), original(1, "d")]),
            [2, 3, 1]
        );
        // The original's ID again, or a message without a digest, is no pair.
        assert_eq!(turns(vec![original(1, "d"), original(4, "d")]), [1, 4]);
        let plain = proto::Message {
            id: 5,
            ..Default::default()
        };
        assert_eq!(turns(vec![plain.clone(), plain]), [5, 5]);
    }

    #[test]
    fn memory_is_bounded() {
        let mut pairs = Pairs::default();
        for i in 0..(MAX_PAIRS as i64 + 10) {
            let mut m = original(i, "d");
            m.pair_key = Some(format!("work:m{i}"));
            assert!(!pairs.second(&m));
        }
        assert_eq!(pairs.held.len(), MAX_PAIRS);
        assert_eq!(pairs.order.len(), MAX_PAIRS);
        // The oldest is forgotten: its copy is a separate message now.
        let mut c = copy(1, "d");
        c.pair_key = Some("work:m0".into());
        assert!(!pairs.second(&c));
    }
}
