//! Phones that are looking for this PC and don't get any further. The user sees
//! nothing happen in either app then, so Handy has to say what's missing.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// A phone connects as soon as it hears Handy's answer. One that is still
/// asking after this long doesn't hear any.
const UNREACHABLE_AFTER: Duration = Duration::from_secs(6);
/// Longer than the pause between two searches while the app is on screen.
const GONE_AFTER: Duration = Duration::from_secs(12);
/// Anyone on the network can send a search.
const MAX_SEARCHES: usize = 16;

struct Search {
    first: Instant,
    last: Instant,
}

impl Search {
    fn is_unanswered(&self) -> bool {
        self.last.duration_since(self.first) >= UNREACHABLE_AFTER
    }
}

#[derive(Default)]
pub struct Nearby {
    /// Phones that have searched for this PC and haven't connected since.
    searches: HashMap<IpAddr, Search>,
    /// The last phone that asked to pair without being expected, and when.
    pair_request: Option<(String, Instant)>,
}

impl Nearby {
    /// Returns whether it has just become clear that this phone doesn't hear
    /// Handy's answers.
    pub fn searched(&mut self, from: IpAddr, now: Instant) -> bool {
        self.expire(now);
        if let Some(search) = self.searches.get_mut(&from) {
            let before = search.is_unanswered();
            search.last = now;
            return search.is_unanswered() && !before;
        }
        if self.searches.len() < MAX_SEARCHES {
            let search = Search {
                first: now,
                last: now,
            };
            self.searches.insert(from, search);
        }
        false
    }

    /// This phone does get through.
    pub fn connected(&mut self, from: IpAddr) {
        self.searches.remove(&from);
    }

    pub fn asked_to_pair(&mut self, phone_name: &str, now: Instant) {
        self.pair_request = Some((phone_name.to_string(), now));
    }

    pub fn forget_pair_request(&mut self) {
        self.pair_request = None;
    }

    /// Forgets phones that have gone quiet.
    pub fn expire(&mut self, now: Instant) {
        let is_recent = |at: Instant| now.saturating_duration_since(at) < GONE_AFTER;
        self.searches.retain(|_, search| is_recent(search.last));
        self.pair_request.take_if(|(_, at)| !is_recent(*at));
    }

    /// Whether some phone keeps searching but doesn't hear the answers.
    pub fn has_unreachable(&self) -> bool {
        self.searches.values().any(Search::is_unanswered)
    }

    /// The phone that wants to pair and is waiting for the user's click here.
    pub fn pair_request(&self) -> Option<&str> {
        self.pair_request.as_ref().map(|(name, _)| name.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 2, 139));
    const OTHER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 2, 20));

    #[test]
    fn notices_a_phone_that_does_not_hear_the_answers() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut nearby = Nearby::default();
        // Every search goes out twice, once for each kind of broadcast.
        for ms in [0, 0, 1_500, 1_500, 3_000, 3_000, 4_500, 4_500] {
            assert!(!nearby.searched(PHONE, at(ms)));
        }
        assert!(!nearby.has_unreachable());
        assert!(nearby.searched(PHONE, at(6_000)));
        assert!(!nearby.searched(PHONE, at(6_000)), "only reported once");
        assert!(nearby.has_unreachable());

        nearby.connected(OTHER);
        assert!(nearby.has_unreachable());
        nearby.connected(PHONE);
        assert!(!nearby.has_unreachable());
    }

    #[test]
    fn also_notices_it_at_the_slowest_pace_on_screen() {
        let start = Instant::now();
        let mut nearby = Nearby::default();
        let reported = [0, 5, 10, 15]
            .map(|seconds| nearby.searched(PHONE, start + Duration::from_secs(seconds)));
        assert_eq!(reported, [false, false, true, false]);
    }

    #[test]
    fn forgets_phones_that_stopped_asking() {
        let start = Instant::now();
        let mut nearby = Nearby::default();
        nearby.searched(PHONE, start);
        nearby.searched(PHONE, start + Duration::from_secs(8));
        nearby.asked_to_pair("Galaxy S23", start + Duration::from_secs(8));
        nearby.expire(start + Duration::from_secs(19));
        assert!(nearby.has_unreachable());
        assert_eq!(nearby.pair_request(), Some("Galaxy S23"));
        nearby.expire(start + Duration::from_secs(20));
        assert!(!nearby.has_unreachable());
        assert_eq!(nearby.pair_request(), None);

        // In the background it only asks every 30 s, which proves nothing.
        for round in 0..5 {
            let now = start + Duration::from_secs(60 + 30 * round);
            assert!(!nearby.searched(PHONE, now));
        }
        assert!(!nearby.has_unreachable());
    }
}
