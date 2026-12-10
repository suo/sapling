/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// The most sources tracked at once. Failures of further sources are not
/// counted until tracked ones expire.
const MAX_TRACKED_SOURCES: usize = 100_000;

/// How many logins a source address may fail before it is turned away
/// without its credentials being looked at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FailedLoginLimit {
    /// Failed logins allowed in `window`.
    pub max_failures: u32,
    /// Starts at a source's first failed login. The source is turned away
    /// from its `max_failures`-th failure until the window ends.
    pub window: Duration,
}

/// An address failures are counted for. One IPv6 host commonly has a whole
/// /64 to send from, so that is counted as one source.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Source {
    V4(Ipv4Addr),
    V6Prefix([u8; 8]),
}

impl Source {
    fn of(addr: IpAddr) -> Self {
        match addr {
            IpAddr::V4(addr) => Self::V4(addr),
            IpAddr::V6(addr) => match addr.to_ipv4_mapped() {
                Some(addr) => Self::V4(addr),
                None => {
                    let mut prefix = [0; 8];
                    prefix.copy_from_slice(&addr.octets()[..8]);
                    Self::V6Prefix(prefix)
                }
            },
        }
    }
}

struct Failures {
    since: Instant,
    count: u32,
}

/// Counts failed logins by source address.
pub(crate) struct FailedLogins {
    limit: FailedLoginLimit,
    sources: Mutex<HashMap<Source, Failures>>,
}

impl FailedLogins {
    pub(crate) fn new(limit: FailedLoginLimit) -> Self {
        Self {
            limit,
            sources: Mutex::new(HashMap::new()),
        }
    }

    fn sources(&self) -> std::sync::MutexGuard<'_, HashMap<Source, Failures>> {
        self.sources
            .lock()
            .expect("should not be poisoned: nothing panics while holding it")
    }

    /// How long `addr` is turned away for, if it has failed too often.
    pub(crate) fn blocked_for(&self, addr: IpAddr) -> Option<Duration> {
        let sources = self.sources();
        let failures = sources.get(&Source::of(addr))?;
        if failures.count < self.limit.max_failures {
            return None;
        }
        self.limit
            .window
            .checked_sub(failures.since.elapsed())
            .filter(|remaining| !remaining.is_zero())
    }

    /// Counts a failed login from `addr`. True if it is the one that gets
    /// the address turned away.
    pub(crate) fn record(&self, addr: IpAddr) -> bool {
        let source = Source::of(addr);
        let window = self.limit.window;
        let mut sources = self.sources();
        if let Some(failures) = sources.get_mut(&source) {
            if failures.since.elapsed() >= window {
                *failures = Failures {
                    since: Instant::now(),
                    count: 0,
                };
            }
            failures.count = failures.count.saturating_add(1);
            return failures.count == self.limit.max_failures;
        }
        if sources.len() >= MAX_TRACKED_SOURCES {
            sources.retain(|_, failures| failures.since.elapsed() < window);
            if sources.len() >= MAX_TRACKED_SOURCES {
                return false;
            }
        }
        sources.insert(
            source,
            Failures {
                since: Instant::now(),
                count: 1,
            },
        );
        self.limit.max_failures == 1
    }
}

#[cfg(test)]
mod test {
    use mononoke_macros::mononoke;

    use super::*;

    fn addr(addr: &str) -> IpAddr {
        addr.parse().expect("an address")
    }

    fn failed_logins(max_failures: u32, window: Duration) -> FailedLogins {
        FailedLogins::new(FailedLoginLimit {
            max_failures,
            window,
        })
    }

    #[mononoke::test]
    fn source_is_blocked_at_the_limit() {
        let logins = failed_logins(3, Duration::from_secs(60));
        let source = addr("192.0.2.1");
        assert!(!logins.record(source));
        assert!(!logins.record(source));
        assert_eq!(logins.blocked_for(source), None);
        assert!(logins.record(source), "the failure that reaches the limit");
        let blocked = logins.blocked_for(source).expect("blocked");
        assert!(blocked <= Duration::from_secs(60) && blocked > Duration::from_secs(50));
        assert!(!logins.record(source));
        assert_eq!(logins.blocked_for(addr("192.0.2.2")), None);
    }

    #[mononoke::test]
    fn block_ends_with_the_window() {
        let logins = failed_logins(1, Duration::from_millis(30));
        let source = addr("192.0.2.1");
        assert!(logins.record(source));
        assert!(logins.blocked_for(source).is_some());
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(logins.blocked_for(source), None);
        // A new window starts with the next failure.
        assert!(logins.record(source));
        assert!(logins.blocked_for(source).is_some());
    }

    #[mononoke::test]
    fn ipv6_is_counted_by_network() {
        let logins = failed_logins(2, Duration::from_secs(60));
        logins.record(addr("2001:db8:1:2::1"));
        logins.record(addr("2001:db8:1:2:ffff::2"));
        assert!(logins.blocked_for(addr("2001:db8:1:2::3")).is_some());
        assert_eq!(logins.blocked_for(addr("2001:db8:1:3::1")), None);
        // The same host over IPv4 and as an IPv4-mapped address.
        logins.record(addr("192.0.2.1"));
        logins.record(addr("::ffff:192.0.2.1"));
        assert!(logins.blocked_for(addr("192.0.2.1")).is_some());
    }

    #[mononoke::test]
    fn tracked_sources_are_bounded() {
        let logins = failed_logins(1, Duration::from_secs(60));
        for i in 0..MAX_TRACKED_SOURCES as u32 {
            logins.record(IpAddr::V4(Ipv4Addr::from(i)));
        }
        assert_eq!(logins.sources().len(), MAX_TRACKED_SOURCES);
        let untracked = addr("203.0.113.1");
        assert!(!logins.record(untracked));
        assert_eq!(logins.blocked_for(untracked), None);
        assert_eq!(logins.sources().len(), MAX_TRACKED_SOURCES);
    }
}
