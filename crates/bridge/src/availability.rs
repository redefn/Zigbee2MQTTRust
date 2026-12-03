//! Whether devices are reachable.
//!
//! Any frame from a device marks it online. Routers (mains powered, always
//! listening) that stay silent for the active timeout get a check: a read of
//! Basic `zclVersion`; no answer marks them offline. End devices sleep and
//! cannot be asked, so they go offline after the passive timeout without a
//! frame. Until a device is seen or checked its availability is unknown.
//!
//! This module only keeps time; the bridge loop sends the checks.

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;
use znp::mt::Eui64;

/// How often [`Availability::due`] and [`Availability::expire`] are asked.
pub const TICK: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Can be asked: routers.
    Active,
    /// Sleeps: end devices.
    Passive,
}

#[derive(Debug)]
struct Entry {
    kind: Kind,
    last_seen: Option<Instant>,
    /// When a check was sent and has not been answered yet.
    checking: bool,
    online: Option<bool>,
}

#[derive(Debug)]
pub struct Availability {
    devices: HashMap<Eui64, Entry>,
    active_timeout: Duration,
    passive_timeout: Duration,
}

impl Availability {
    pub fn new(config: &crate::config::Availability) -> Self {
        Self {
            devices: HashMap::new(),
            active_timeout: Duration::from_secs(config.active_timeout * 60),
            passive_timeout: Duration::from_secs(config.passive_timeout * 3600),
        }
    }

    pub fn track(&mut self, ieee: Eui64, kind: Kind) {
        self.devices.entry(ieee).or_insert(Entry {
            kind,
            last_seen: None,
            checking: false,
            online: None,
        });
    }

    pub fn online(&self, ieee: Eui64) -> Option<bool> {
        self.devices.get(&ieee).and_then(|e| e.online)
    }

    pub fn last_seen(&self, ieee: Eui64) -> Option<Instant> {
        self.devices.get(&ieee).and_then(|e| e.last_seen)
    }

    /// A frame came from the device. Returns `true` when it was not online.
    pub fn seen(&mut self, ieee: Eui64, now: Instant) -> bool {
        let Some(e) = self.devices.get_mut(&ieee) else {
            return false;
        };
        e.last_seen = Some(now);
        e.online.replace(true) != Some(true)
    }

    /// Routers to check now: silent for the active timeout, or never seen.
    /// They count as being checked until [`Availability::checked`].
    pub fn due(&mut self, now: Instant) -> Vec<Eui64> {
        let timeout = self.active_timeout;
        let mut due: Vec<Eui64> = self
            .devices
            .iter_mut()
            .filter(|(_, e)| e.kind == Kind::Active && !e.checking)
            .filter(|(_, e)| {
                e.last_seen
                    .is_none_or(|seen| now.duration_since(seen) >= timeout)
            })
            .map(|(ieee, e)| {
                e.checking = true;
                *ieee
            })
            .collect();
        due.sort_by_key(|ieee| ieee.0);
        due
    }

    /// The answer to a check. Returns the new availability if it changed.
    pub fn checked(&mut self, ieee: Eui64, answered: bool, now: Instant) -> Option<bool> {
        let timeout = self.active_timeout;
        let e = self.devices.get_mut(&ieee)?;
        e.checking = false;
        if answered {
            e.last_seen = Some(now);
        } else if e
            .last_seen
            .is_some_and(|seen| now.duration_since(seen) < timeout)
        {
            // A frame arrived while the check was out: the device is there.
            return None;
        }
        (e.online.replace(answered) != Some(answered)).then_some(answered)
    }

    /// End devices silent for the passive timeout go offline; returns them.
    pub fn expire(&mut self, now: Instant) -> Vec<Eui64> {
        let timeout = self.passive_timeout;
        let mut gone: Vec<Eui64> = self
            .devices
            .iter_mut()
            .filter(|(_, e)| e.kind == Kind::Passive && e.online == Some(true))
            .filter(|(_, e)| {
                e.last_seen
                    .is_some_and(|seen| now.duration_since(seen) >= timeout)
            })
            .map(|(ieee, e)| {
                e.online = Some(false);
                *ieee
            })
            .collect();
        gone.sort_by_key(|ieee| ieee.0);
        gone
    }
}

/// "teraz", "5 min temu", "3 godz. temu", "2 dni temu".
pub fn ago(elapsed: Duration) -> String {
    let s = elapsed.as_secs();
    match s {
        0..60 => "teraz".into(),
        60..3600 => format!("{} min temu", s / 60),
        3600..86400 => format!("{} godz. temu", s / 3600),
        _ if s / 86400 == 1 => "1 dzień temu".into(),
        _ => format!("{} dni temu", s / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTER: Eui64 = Eui64([1; 8]);
    const ACTIVE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
    const PASSIVE_TIMEOUT: Duration = Duration::from_secs(25 * 60 * 60);

    fn empty() -> Availability {
        Availability::new(&crate::config::Availability::default())
    }
    const SENSOR: Eui64 = Eui64([2; 8]);

    fn tracked() -> Availability {
        let mut a = empty();
        a.track(ROUTER, Kind::Active);
        a.track(SENSOR, Kind::Passive);
        a
    }

    #[test]
    fn routers_are_checked_when_silent() {
        let mut a = tracked();
        let t0 = Instant::now();
        assert_eq!(a.online(ROUTER), None);
        // Never seen: checked at once, but only once at a time.
        assert_eq!(a.due(t0), [ROUTER]);
        assert!(a.due(t0).is_empty());
        assert_eq!(a.checked(ROUTER, true, t0), Some(true));
        assert!(a.due(t0 + Duration::from_secs(60)).is_empty());

        let later = t0 + ACTIVE_TIMEOUT;
        assert_eq!(a.due(later), [ROUTER]);
        assert_eq!(a.checked(ROUTER, false, later), Some(false));
        assert_eq!(a.online(ROUTER), Some(false));
        // A frame brings it back.
        assert!(a.seen(ROUTER, later + Duration::from_secs(5)));
        assert!(!a.seen(ROUTER, later + Duration::from_secs(6)));
        assert_eq!(a.online(ROUTER), Some(true));
    }

    #[test]
    fn a_frame_during_a_check_wins_over_its_failure() {
        let mut a = tracked();
        let t0 = Instant::now();
        a.seen(ROUTER, t0);
        let t1 = t0 + ACTIVE_TIMEOUT;
        assert_eq!(a.due(t1), [ROUTER]);
        a.seen(ROUTER, t1 + Duration::from_secs(1));
        assert_eq!(a.checked(ROUTER, false, t1 + Duration::from_secs(10)), None);
        assert_eq!(a.online(ROUTER), Some(true));
    }

    #[test]
    fn end_devices_time_out_without_checks() {
        let mut a = tracked();
        let t0 = Instant::now();
        assert!(a.seen(SENSOR, t0));
        assert!(a.due(t0 + PASSIVE_TIMEOUT).iter().all(|d| *d != SENSOR));
        assert!(a
            .expire(t0 + PASSIVE_TIMEOUT - Duration::from_secs(1))
            .is_empty());
        assert_eq!(a.expire(t0 + PASSIVE_TIMEOUT), [SENSOR]);
        assert!(a.expire(t0 + PASSIVE_TIMEOUT * 2).is_empty());
        assert_eq!(a.online(SENSOR), Some(false));
    }

    #[test]
    fn untracked_devices_are_ignored() {
        let mut a = empty();
        assert!(!a.seen(ROUTER, Instant::now()));
        assert_eq!(a.checked(ROUTER, true, Instant::now()), None);
    }

    #[test]
    fn says_how_long_ago() {
        assert_eq!(ago(Duration::from_secs(10)), "teraz");
        assert_eq!(ago(Duration::from_secs(300)), "5 min temu");
        assert_eq!(ago(Duration::from_secs(3 * 3600)), "3 godz. temu");
        assert_eq!(ago(Duration::from_secs(86400 + 5)), "1 dzień temu");
        assert_eq!(ago(Duration::from_secs(5 * 86400)), "5 dni temu");
    }
}
