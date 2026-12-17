//! The surface on every platform: no system is asked here.

#![deny(unsafe_code)]
#![deny(clippy::all)]

use last_call::{Answered, StartError, UnmountRequest, VolumeWatcher};

/// Every type is `Send` and `Sync` on every platform, so a request can be
/// answered from any thread, and a watcher kept in state threads share.
#[test]
fn every_type_is_send_and_sync() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<VolumeWatcher>();
    send_sync::<UnmountRequest>();
    send_sync::<Answered>();
    send_sync::<StartError>();
    #[cfg(feature = "testing")]
    {
        send_sync::<last_call::testing::Probe>();
        send_sync::<last_call::testing::Feed>();
    }
}

/// Where the system does not ask, `start` answers `Unsupported`.
#[cfg(not(any(target_os = "macos", windows)))]
#[test]
fn start_is_unsupported_where_the_system_does_not_ask() {
    assert!(matches!(
        VolumeWatcher::start(),
        Err(StartError::Unsupported)
    ));
}

#[test]
fn a_start_error_says_what_went_wrong() {
    let error: Box<dyn std::error::Error> = Box::new(StartError::Unsupported);
    assert_eq!(
        error.to_string(),
        "this system does not ask before a volume is unmounted"
    );
    assert!(!StartError::Unavailable.to_string().is_empty());
}

/// `testing` works on every platform.
#[cfg(feature = "testing")]
mod testing {
    use std::path::Path;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use last_call::Answered;
    use last_call::testing::{request, watcher};

    #[test]
    fn a_request_names_its_mount_point_and_starts_unanswered() {
        let (request, probe) = request("/Volumes/Backup");
        assert_eq!(request.mount_point(), Path::new("/Volumes/Backup"));
        assert_eq!(probe.answered(), None);
    }

    #[test]
    fn allowing_answers_in_time() {
        let (request, probe) = request("/Volumes/Backup");
        assert_eq!(request.allow(), Answered::InTime);
        assert_eq!(probe.answered(), Some(Answered::InTime));
    }

    #[test]
    fn dropping_answers_in_time() {
        let (request, probe) = request("/Volumes/Backup");
        drop(request);
        assert_eq!(probe.answered(), Some(Answered::InTime));
    }

    #[test]
    fn an_expired_request_is_answered_late() {
        let (request, probe) = request("/Volumes/Backup");
        probe.expire();
        assert_eq!(probe.answered(), Some(Answered::Late));
        assert_eq!(request.allow(), Answered::Late);
        assert_eq!(probe.answered(), Some(Answered::Late));
    }

    #[test]
    fn expiring_an_answered_request_changes_nothing() {
        let (request, probe) = request("/Volumes/Backup");
        request.allow();
        probe.expire();
        assert_eq!(probe.answered(), Some(Answered::InTime));
    }

    #[test]
    fn a_request_is_answered_from_another_thread() {
        let (request, probe) = request("/Volumes/Backup");
        let answered = thread::spawn(move || request.allow()).join().unwrap();
        assert_eq!(answered, Answered::InTime);
        assert_eq!(probe.answered(), Some(Answered::InTime));
    }

    #[test]
    fn a_watcher_hands_out_requests_in_the_order_sent() {
        let (watcher, feed) = watcher();
        let first = feed.send("/Volumes/A");
        let second = feed.send("/Volumes/B");
        let a = watcher.blocking_recv().unwrap();
        let b = watcher.blocking_recv().unwrap();
        assert_eq!(a.mount_point(), Path::new("/Volumes/A"));
        assert_eq!(b.mount_point(), Path::new("/Volumes/B"));
        assert_eq!(a.allow(), Answered::InTime);
        drop(b);
        assert_eq!(first.answered(), Some(Answered::InTime));
        assert_eq!(second.answered(), Some(Answered::InTime));
    }

    #[test]
    fn a_watcher_is_awaited_on_any_runtime() {
        let (watcher, feed) = watcher();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let probe = feed.send("/Volumes/Backup");
            (feed, probe)
        });
        let request = runtime.block_on(watcher.recv()).unwrap();
        assert_eq!(request.mount_point(), Path::new("/Volumes/Backup"));
        request.allow();
        let (_feed, probe) = sender.join().unwrap();
        assert_eq!(probe.answered(), Some(Answered::InTime));
    }

    /// The future `recv` returns can move between threads, as a
    /// multi-threaded runtime's tasks do.
    #[test]
    fn a_watchers_recv_future_is_send() {
        fn send<T: Send>(_: &T) {}
        let (watcher, _feed) = watcher();
        let future = watcher.recv();
        send(&future);
    }

    #[test]
    fn stopping_returns_at_once_and_leaves_a_taken_request_with_its_holder() {
        let (watcher, feed) = watcher();
        let taken = feed.send("/Volumes/Taken");
        let untaken = feed.send("/Volumes/Untaken");
        let request = watcher.blocking_recv().unwrap();

        watcher.stop();
        assert_eq!(untaken.answered(), Some(Answered::InTime));
        assert_eq!(taken.answered(), None, "the holder still has it");
        assert!(watcher.blocking_recv().is_none());

        assert_eq!(request.allow(), Answered::InTime);
        assert_eq!(taken.answered(), Some(Answered::InTime));
    }

    #[test]
    fn stopping_wakes_a_blocked_wait_with_none() {
        let (watcher, _feed) = watcher();
        let watcher = Arc::new(watcher);
        let waiter = thread::spawn({
            let watcher = Arc::clone(&watcher);
            move || watcher.blocking_recv().is_none()
        });
        thread::sleep(Duration::from_millis(50));
        watcher.stop();
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn stopping_twice_changes_nothing() {
        let (watcher, _feed) = watcher();
        watcher.stop();
        watcher.stop();
        assert!(watcher.blocking_recv().is_none());
    }

    #[test]
    fn dropping_the_feed_stops_the_watcher() {
        let (watcher, feed) = watcher();
        let probe = feed.send("/Volumes/Backup");
        drop(feed);
        assert_eq!(probe.answered(), Some(Answered::InTime));
        assert!(watcher.blocking_recv().is_none());
    }

    #[test]
    fn a_request_sent_to_a_stopped_watcher_is_allowed_at_once() {
        let (watcher, feed) = watcher();
        watcher.stop();
        let probe = feed.send("/Volumes/Backup");
        assert_eq!(probe.answered(), Some(Answered::InTime));
    }

    /// Expiring a request still waiting withdraws it, as the deadline does:
    /// nothing takes it after.
    #[test]
    fn an_expired_request_is_withdrawn_from_the_watcher() {
        let (watcher, feed) = watcher();
        let expired = feed.send("/Volumes/Expired");
        let next = feed.send("/Volumes/Next");
        expired.expire();
        assert_eq!(expired.answered(), Some(Answered::Late));
        let request = watcher.blocking_recv().unwrap();
        assert_eq!(request.mount_point(), Path::new("/Volumes/Next"));
        drop(request);
        assert_eq!(next.answered(), Some(Answered::InTime));
    }

    #[test]
    fn each_request_goes_to_one_waiter() {
        let (watcher, feed) = watcher();
        let watcher = Arc::new(watcher);
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                let watcher = Arc::clone(&watcher);
                thread::spawn(move || {
                    watcher
                        .blocking_recv()
                        .map(|request| request.mount_point().to_owned())
                })
            })
            .collect();
        let _a = feed.send("/Volumes/A");
        let _b = feed.send("/Volumes/B");
        let mut taken: Vec<_> = waiters
            .into_iter()
            .map(|waiter| waiter.join().unwrap().unwrap())
            .collect();
        taken.sort();
        assert_eq!(taken, [Path::new("/Volumes/A"), Path::new("/Volumes/B")]);
    }
}
