//! One question from the system, from its arrival to its answer.
//!
//! The platform's module calls [`ask`] while the system waits, and gives the
//! system its answer when `ask` returns. No caller's code runs here: the
//! request is put on the watcher's [`Inbox`], and the caller takes it from
//! there. Everything here is safe code, run and tested on every platform.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::inbox::Inbox;
use crate::{Answered, UnmountRequest};

/// Puts a request for the volume at `mount_point` on `inbox`, and waits until
/// it is answered or `deadline` has passed since then.
///
/// - No mount point: allowed without reaching the inbox, and `None`.
/// - A request still unanswered at the deadline is answered
///   [`Answered::Late`]. If nobody has taken it, it is withdrawn, so no one
///   takes it after; if someone has, a later `allow` returns `Late` too.
/// - On a stopped inbox, the request is allowed at once.
pub(crate) fn ask(
    inbox: &Inbox,
    mount_point: Option<PathBuf>,
    deadline: Duration,
) -> Option<Answered> {
    let mount_point = mount_point?;
    let (request, answer) = UnmountRequest::new(mount_point);
    answer.set_deadline(Instant::now() + deadline);
    inbox.offer(request);
    let answered = answer.wait();
    inbox.withdraw(&answer);
    Some(answered)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;

    /// Long enough that a slow machine's delay in waking a thread, seen at
    /// 130 ms on a CI runner, is not mistaken for a late or early answer.
    const DEADLINE: Duration = Duration::from_secs(1);

    fn mount_point() -> Option<PathBuf> {
        Some(PathBuf::from("/Volumes/Test"))
    }

    /// Takes the next request on another thread, and hands it to `answer`.
    fn take(
        inbox: &Arc<Inbox>,
        answer: impl FnOnce(UnmountRequest) -> Option<Answered> + Send + 'static,
    ) -> thread::JoinHandle<Option<Answered>> {
        let inbox = Arc::clone(inbox);
        thread::spawn(move || answer(inbox.blocking_recv().expect("a request")))
    }

    #[test]
    fn a_request_taken_and_allowed_is_answered_in_time() {
        let inbox = Arc::new(Inbox::default());
        let taker = take(&inbox, |request| {
            assert_eq!(Some(request.mount_point().to_owned()), mount_point());
            thread::sleep(DEADLINE / 3);
            Some(request.allow())
        });
        let started = Instant::now();
        assert_eq!(ask(&inbox, mount_point(), DEADLINE), Some(Answered::InTime));
        assert!(started.elapsed() < DEADLINE);
        assert_eq!(taker.join().unwrap(), Some(Answered::InTime));
    }

    #[test]
    fn a_request_taken_and_dropped_is_answered_in_time_at_once() {
        let inbox = Arc::new(Inbox::default());
        let taker = take(&inbox, |request| {
            drop(request);
            None
        });
        let started = Instant::now();
        assert_eq!(ask(&inbox, mount_point(), DEADLINE), Some(Answered::InTime));
        assert!(started.elapsed() < DEADLINE / 2);
        taker.join().unwrap();
    }

    /// A request nobody takes is withdrawn at its deadline, and allowed.
    #[test]
    fn a_request_nobody_takes_is_withdrawn_at_its_deadline() {
        let inbox = Inbox::default();
        let started = Instant::now();
        assert_eq!(ask(&inbox, mount_point(), DEADLINE), Some(Answered::Late));
        let elapsed = started.elapsed();
        assert!(elapsed >= DEADLINE, "took {elapsed:?}");
        assert!(elapsed < DEADLINE * 3 / 2, "took {elapsed:?}");
        assert_eq!(inbox.waiting(), 0);
    }

    /// A request taken but kept past its deadline is allowed then, and a
    /// later `allow` says so.
    #[test]
    fn a_kept_request_is_answered_at_its_deadline() {
        let inbox = Arc::new(Inbox::default());
        let taker = take(&inbox, |request| {
            thread::sleep(DEADLINE * 3 / 2);
            Some(request.allow())
        });
        let started = Instant::now();
        assert_eq!(ask(&inbox, mount_point(), DEADLINE), Some(Answered::Late));
        let elapsed = started.elapsed();
        assert!(elapsed >= DEADLINE, "took {elapsed:?}");
        assert!(elapsed < DEADLINE * 3 / 2, "took {elapsed:?}");
        assert_eq!(taker.join().unwrap(), Some(Answered::Late));
    }

    /// The deadline counts from when the request reaches the inbox, not from
    /// when it is taken: a request taken and kept is answered before a
    /// deadline counted from its taking would end.
    #[test]
    fn the_deadline_counts_from_the_requests_arrival() {
        let inbox = Arc::new(Inbox::default());
        let taker = thread::spawn({
            let inbox = Arc::clone(&inbox);
            move || {
                // Taken halfway to the deadline, and kept.
                thread::sleep(DEADLINE / 2);
                let request = inbox.blocking_recv().expect("a request");
                let taken = Instant::now();
                thread::sleep(DEADLINE);
                (taken, request.allow())
            }
        });
        let started = Instant::now();
        assert_eq!(ask(&inbox, mount_point(), DEADLINE), Some(Answered::Late));
        let answered = Instant::now();
        let (taken, allowed) = taker.join().unwrap();
        let elapsed = answered - started;
        assert!(elapsed >= DEADLINE, "took {elapsed:?}");
        // Counted from its taking, it would take at least half again as long.
        assert!(elapsed < DEADLINE * 7 / 5, "took {elapsed:?}");
        let since_taken = answered.saturating_duration_since(taken);
        assert!(
            answered < taken + DEADLINE,
            "answered {since_taken:?} after it was taken"
        );
        assert_eq!(allowed, Answered::Late);
    }

    #[test]
    fn a_request_on_a_stopped_inbox_is_allowed_at_once() {
        let inbox = Inbox::default();
        inbox.stop();
        let started = Instant::now();
        assert_eq!(ask(&inbox, mount_point(), DEADLINE), Some(Answered::InTime));
        assert!(started.elapsed() < DEADLINE / 2);
    }

    #[test]
    fn stopping_allows_a_waiting_request_at_once() {
        let inbox = Arc::new(Inbox::default());
        let stopper = thread::spawn({
            let inbox = Arc::clone(&inbox);
            move || {
                thread::sleep(DEADLINE / 4);
                inbox.stop();
            }
        });
        let started = Instant::now();
        assert_eq!(ask(&inbox, mount_point(), DEADLINE), Some(Answered::InTime));
        assert!(started.elapsed() < DEADLINE / 2);
        stopper.join().unwrap();
    }

    /// A volume with no mount point is allowed without reaching the inbox.
    #[test]
    fn no_mount_point_never_reaches_the_inbox() {
        let inbox = Inbox::default();
        assert_eq!(ask(&inbox, None, DEADLINE), None);
        assert_eq!(inbox.waiting(), 0);
    }
}
