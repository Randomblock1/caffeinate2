//! The peer check at every accept: PROD admits uid 0, or gid 80 (`admin`) in the `xucred` group
//! list, or, only when that list is full at 16 groups and may be cut short,
//! `mbr_check_membership` of the uid in gid 80; DEV admits only the daemon's own uid. Tested over
//! `xucred` fixtures in tier 1.
//!
//! `mbr_check_membership` asks opendirectoryd, which can take seconds (a network directory, a
//! busy daemon), and the daemon is single-threaded: [`Membership`] asks on a thread of its own,
//! waits 200 ms at most (a slow answer refuses this connection, and the client sees `forbidden`),
//! and caches answers, positive ones for 5 minutes and negative ones for 10 s.

use std::collections::{HashMap, HashSet};
use std::os::fd::BorrowedFd;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use caffeinate2_sys::clock::{self, Mono};
use caffeinate2_sys::socket::{self, NGROUPS, PeerCred};

/// `admin` (`dscl . -read /Groups/admin PrimaryGroupID`).
const ADMIN_GID: u32 = 80;

/// Who an instance serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PeerRule {
    /// PROD: root or an administrator.
    Admins,
    /// DEV: this uid only.
    Only(u32),
}

/// The decision over the peer's credentials. `is_admin` is asked only for a full group list
/// without gid 80; an error there refuses.
pub(super) fn admits(rule: PeerRule, cred: &PeerCred, is_admin: impl FnOnce(u32) -> bool) -> bool {
    match rule {
        PeerRule::Only(uid) => cred.uid == uid,
        PeerRule::Admins => {
            cred.uid == 0
                || cred.groups.contains(&ADMIN_GID)
                || (cred.groups.len() == NGROUPS && is_admin(cred.uid))
        }
    }
}

/// The check on an accepted socket: `(uid, admitted)`. A failed `LOCAL_PEERCRED` read refuses,
/// with uid `u32::MAX`.
pub(super) fn check(rule: PeerRule, fd: BorrowedFd<'_>, members: &Membership) -> (u32, bool) {
    match socket::peer_cred(fd) {
        Ok(cred) => {
            let ok = admits(rule, &cred, |uid| members.is_admin(uid));
            (cred.uid, ok)
        }
        Err(_) => (u32::MAX, false),
    }
}

/// How long an accept waits for opendirectoryd.
const ASK_FOR: Duration = Duration::from_millis(200);
/// How long an answer is kept.
const ADMIN_FOR: Duration = Duration::from_secs(300);
const NOT_ADMIN_FOR: Duration = Duration::from_secs(10);

type Lookup = Arc<dyn Fn(u32) -> bool + Send + Sync>;

/// Bounded, cached `mbr_check_membership` of uids in `admin` (module docs).
pub(super) struct Membership {
    lookup: Lookup,
    /// uid → (admin, when asked).
    cache: Arc<Mutex<HashMap<u32, (bool, Mono)>>>,
    /// uids with a lookup on its way: a second accept does not start another.
    asking: Arc<Mutex<HashSet<u32>>>,
}

impl std::fmt::Debug for Membership {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Membership").finish_non_exhaustive()
    }
}

fn now() -> Mono {
    Mono(clock::monotonic())
}

impl Membership {
    /// Over `mbr_check_membership`.
    pub(super) fn system() -> Membership {
        Membership::over(|uid| socket::is_member(uid, ADMIN_GID).unwrap_or(false))
    }

    pub(super) fn over(lookup: impl Fn(u32) -> bool + Send + Sync + 'static) -> Membership {
        Membership {
            lookup: Arc::new(lookup),
            cache: Arc::default(),
            asking: Arc::default(),
        }
    }

    /// Whether `uid` is in `admin`, within [`ASK_FOR`]; no answer in time is "no".
    pub(super) fn is_admin(&self, uid: u32) -> bool {
        let t = now();
        if let Some(&(admin, at)) = lock(&self.cache).get(&uid) {
            let keep = if admin { ADMIN_FOR } else { NOT_ADMIN_FOR };
            if t.since(at) < keep {
                return admin;
            }
        }
        if !lock(&self.asking).insert(uid) {
            return false;
        }
        let (tx, rx) = mpsc::channel();
        let (lookup, cache, asking) = (
            Arc::clone(&self.lookup),
            Arc::clone(&self.cache),
            Arc::clone(&self.asking),
        );
        let spawned = std::thread::Builder::new()
            .name("caffeinate2-membership".to_owned())
            .spawn(move || {
                let admin = lookup(uid);
                lock(&cache).insert(uid, (admin, now()));
                lock(&asking).remove(&uid);
                let _ = tx.send(admin);
            });
        if spawned.is_err() {
            lock(&self.asking).remove(&uid);
            return false;
        }
        rx.recv_timeout(ASK_FOR).unwrap_or(false)
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use caffeinate2_sys::clock;

    use super::{Membership, PeerRule, admits};
    use caffeinate2_sys::socket::PeerCred;

    fn cred(uid: u32, groups: &[u32]) -> PeerCred {
        PeerCred {
            uid,
            groups: groups.to_vec(),
        }
    }

    /// Sixteen groups without 80: the list the kernel cut short for this account (17 groups).
    const SIXTEEN: [u32; 16] = [
        20, 12, 61, 79, 81, 98, 701, 33, 100, 204, 250, 395, 398, 399, 400, 702,
    ];

    // The tier-1 cases over xucred fixtures: uid 0.
    #[test]
    fn t1_peer_uid_0() {
        assert!(admits(PeerRule::Admins, &cred(0, &[0]), |_| false));
        assert!(admits(PeerRule::Admins, &cred(0, &[]), |_| false));
    }

    // 80 listed.
    #[test]
    fn t1_peer_80_listed() {
        let asked = Cell::new(false);
        let ask = |_| {
            asked.set(true);
            false
        };
        assert!(admits(PeerRule::Admins, &cred(501, &[20, 12, 61, 80]), ask));
        assert!(!asked.get(), "a listed 80 needs no directory lookup");
    }

    // 16 groups without 80, with and without membership.
    #[test]
    fn t1_peer_16_groups_without_80() {
        let asked = Cell::new(None);
        assert!(admits(PeerRule::Admins, &cred(501, &SIXTEEN), |uid| {
            asked.set(Some(uid));
            true
        }));
        assert_eq!(asked.get(), Some(501));
        assert!(!admits(PeerRule::Admins, &cred(501, &SIXTEEN), |_| false));
    }

    // Other groups. Fewer than 16 groups without 80 is complete, so membership is not asked.
    #[test]
    fn t1_peer_other() {
        let ask = |_| panic!("an incomplete list is not truncated");
        assert!(!admits(PeerRule::Admins, &cred(502, &[20, 12, 61]), ask));
        assert!(!admits(PeerRule::Admins, &cred(502, &SIXTEEN[..15]), ask));
        assert!(!admits(PeerRule::Admins, &cred(u32::MAX, &[]), ask));
    }

    // DEV admits only the daemon's own uid, root included.
    #[test]
    fn sec5_3_dev_admits_its_own_uid() {
        let ask = |_| panic!("DEV never asks the directory");
        assert!(admits(PeerRule::Only(501), &cred(501, &[20]), ask));
        assert!(!admits(PeerRule::Only(501), &cred(0, &[0, 80]), ask));
        assert!(!admits(PeerRule::Only(501), &cred(502, &[80]), ask));
    }

    // A slow directory refuses within 200 ms instead of stalling accept; its answer, once in, is
    // cached, and one lookup at a time runs per uid.
    #[test]
    fn membership_is_bounded_and_cached() {
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let m = Membership::over(move |uid| {
            counter.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(400));
            uid == 501
        });
        let t = clock::monotonic();
        assert!(!m.is_admin(501), "no answer yet");
        assert!(clock::monotonic().saturating_sub(t) < Duration::from_millis(350));
        assert!(!m.is_admin(501), "the first lookup is still running");
        std::thread::sleep(Duration::from_millis(400));
        assert!(m.is_admin(501), "cached");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let quick = Membership::over(|uid| uid == 501);
        assert!(quick.is_admin(501));
        assert!(!quick.is_admin(502));
    }
}
