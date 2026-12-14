//! SRT connect attempts that failed in the last hour, per cast output
//! (ADR-0114 decision 4.6). The count comes from the receiver's authenticated
//! ladder report (`failed: {rung: "srt", stage: "connect"}`): a blocked UDP
//! port never reaches the listener, so only the app can see that failure.
//! Bounded: at most [`super::MAX_GATES`] outputs of 60 one-minute buckets.

use std::collections::HashMap;

/// Minutes of history kept.
const MINUTES: usize = 60;

/// One hour of counts, a ring of `(minute since the epoch, count)`.
#[derive(Debug, Clone)]
struct MinuteRing([(u64, u64); MINUTES]);

/// The per-output counts. Held inside the registry's lock.
#[derive(Debug, Default)]
pub(super) struct ConnectFailures(HashMap<String, MinuteRing>);

impl ConnectFailures {
    pub(super) fn record(&mut self, config_id: &str, now_ms: u64) {
        if !self.0.contains_key(config_id) && self.0.len() >= super::MAX_GATES {
            return;
        }
        let ring = self
            .0
            .entry(config_id.to_owned())
            .or_insert_with(|| MinuteRing([(0, 0); MINUTES]));
        let minute = now_ms / 60_000;
        let at = usize::try_from(minute % 60).unwrap_or(0);
        if let Some(slot) = ring.0.get_mut(at) {
            if slot.0 != minute {
                *slot = (minute, 0);
            }
            slot.1 = slot.1.saturating_add(1);
        }
    }

    pub(super) fn last_hour(&self, config_id: &str, now_ms: u64) -> u64 {
        let minute = now_ms / 60_000;
        self.0.get(config_id).map_or(0, |ring| {
            ring.0
                .iter()
                .filter(|(m, _)| *m <= minute && minute - *m < 60)
                .map(|(_, n)| *n)
                .sum()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_the_last_hour_per_output_and_stays_bounded() {
        let mut f = ConnectFailures::default();
        let t0 = 7 * 3_600_000;
        f.record("cast-1", t0);
        f.record("cast-1", t0 + 60_000);
        f.record("cast-2", t0);
        assert_eq!(f.last_hour("cast-1", t0 + 60_000), 2);
        assert_eq!(f.last_hour("cast-2", t0 + 60_000), 1);
        assert_eq!(f.last_hour("cast-3", t0), 0);
        assert_eq!(f.last_hour("cast-1", t0 + 60 * 60_000), 1);
        assert_eq!(f.last_hour("cast-1", t0 + 61 * 60_000), 0);
        // A reused slot starts over.
        f.record("cast-1", t0 + 60 * 60_000);
        assert_eq!(f.last_hour("cast-1", t0 + 60 * 60_000), 2);
        for i in 0..2 * super::super::MAX_GATES {
            f.record(&format!("o{i}"), t0);
        }
        assert_eq!(f.0.len(), super::super::MAX_GATES);
    }
}
