//! Where a watcher's requests wait to be taken, and how a stop reaches every
//! waiter.
//!
//! The system's side offers requests; the caller's side takes them, by
//! blocking a thread or by awaiting a future. Each request goes to exactly
//! one taker. Everything here is safe code, run and tested on every platform.

use std::collections::VecDeque;
use std::future;
use std::mem;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use crate::UnmountRequest;
use crate::request::Answer;

/// Requests waiting to be taken, and who is waiting for one.
#[derive(Debug, Default)]
pub(crate) struct Inbox {
    state: Mutex<State>,
    /// Wakes threads blocked in [`Inbox::blocking_recv`].
    changed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    waiting: VecDeque<UnmountRequest>,
    stopped: bool,
    /// Tasks awaiting [`Inbox::recv`], woken all at once when a request
    /// arrives or the inbox stops; one takes the request, the rest wait
    /// again. A task whose future was dropped leaves its waker here until
    /// then, which wakes it for nothing.
    wakers: Vec<Waker>,
}

impl Inbox {
    /// Puts `request` up to be taken. On a stopped inbox it is dropped, and
    /// so allowed, at once.
    pub(crate) fn offer(&self, request: UnmountRequest) {
        let mut state = self.lock();
        if state.stopped {
            drop(state);
            drop(request);
            return;
        }
        state.waiting.push_back(request);
        self.wake(state);
    }

    /// Takes back the request `answer` belongs to, if nobody has taken it,
    /// and drops it.
    pub(crate) fn withdraw(&self, answer: &Arc<Answer>) {
        let mut state = self.lock();
        let position = state.waiting.iter().position(|r| r.answers_to(answer));
        let request = position.and_then(|at| state.waiting.remove(at));
        drop(state);
        // Dropped outside the lock: dropping answers it.
        drop(request);
    }

    /// Stops the inbox: every request waiting is dropped, and so allowed,
    /// every waiter and every later one gets `None`, and every later offer
    /// is allowed at once.
    pub(crate) fn stop(&self) {
        let mut state = self.lock();
        state.stopped = true;
        let waiting = mem::take(&mut state.waiting);
        self.wake(state);
        drop(waiting);
    }

    /// Waits for a request, or `None` once the inbox is stopped. Cancel-safe:
    /// a request is taken only by the poll that returns it.
    pub(crate) async fn recv(&self) -> Option<UnmountRequest> {
        future::poll_fn(|cx| {
            let mut state = self.lock();
            if let Some(request) = state.waiting.pop_front() {
                return Poll::Ready(Some(request));
            }
            if state.stopped {
                return Poll::Ready(None);
            }
            if !state.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                state.wakers.push(cx.waker().clone());
            }
            Poll::Pending
        })
        .await
    }

    /// As [`Inbox::recv`], blocking the calling thread.
    pub(crate) fn blocking_recv(&self) -> Option<UnmountRequest> {
        let mut state = self.lock();
        loop {
            if let Some(request) = state.waiting.pop_front() {
                return Some(request);
            }
            if state.stopped {
                return None;
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Wakes every waiter, once the lock is let go: a waker may run an
    /// executor's code.
    fn wake(&self, mut state: MutexGuard<'_, State>) {
        let wakers = mem::take(&mut state.wakers);
        drop(state);
        self.changed.notify_all();
        wakers.into_iter().for_each(Waker::wake);
    }

    /// No code holding the lock can panic, but a poisoned lock still holds a
    /// sound state, so it is taken as it stands.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.lock().waiting.len()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};
    use std::thread;
    use std::time::Duration;

    use super::Inbox;
    use crate::{Answered, UnmountRequest};

    fn offer(inbox: &Inbox, mount_point: &str) -> Arc<crate::request::Answer> {
        let (request, answer) = UnmountRequest::new(PathBuf::from(mount_point));
        inbox.offer(request);
        answer
    }

    #[test]
    fn requests_are_taken_in_the_order_offered() {
        let inbox = Inbox::default();
        offer(&inbox, "/a");
        offer(&inbox, "/b");
        let first = inbox.blocking_recv().unwrap();
        let second = inbox.blocking_recv().unwrap();
        assert_eq!(first.mount_point(), PathBuf::from("/a"));
        assert_eq!(second.mount_point(), PathBuf::from("/b"));
    }

    #[test]
    fn a_blocked_taker_is_woken_by_an_offer() {
        let inbox = Arc::new(Inbox::default());
        let taker = thread::spawn({
            let inbox = Arc::clone(&inbox);
            move || inbox.blocking_recv().map(|r| r.mount_point().to_owned())
        });
        thread::sleep(Duration::from_millis(50));
        offer(&inbox, "/a");
        assert_eq!(taker.join().unwrap(), Some(PathBuf::from("/a")));
    }

    #[test]
    fn stopping_wakes_every_taker_with_none() {
        let inbox = Arc::new(Inbox::default());
        let takers: Vec<_> = (0..2)
            .map(|_| {
                let inbox = Arc::clone(&inbox);
                thread::spawn(move || inbox.blocking_recv().is_none())
            })
            .collect();
        thread::sleep(Duration::from_millis(50));
        inbox.stop();
        for taker in takers {
            assert!(taker.join().unwrap());
        }
    }

    #[test]
    fn stopping_allows_every_request_waiting() {
        let inbox = Inbox::default();
        let answer = offer(&inbox, "/a");
        inbox.stop();
        assert_eq!(answer.get(), Some(Answered::InTime));
        assert!(inbox.blocking_recv().is_none());
    }

    #[test]
    fn an_offer_to_a_stopped_inbox_is_allowed_at_once() {
        let inbox = Inbox::default();
        inbox.stop();
        let answer = offer(&inbox, "/a");
        assert_eq!(answer.get(), Some(Answered::InTime));
        assert_eq!(inbox.waiting(), 0);
    }

    #[test]
    fn withdrawing_drops_only_its_own_request_and_only_if_untaken() {
        let inbox = Inbox::default();
        let a = offer(&inbox, "/a");
        let b = offer(&inbox, "/b");
        inbox.withdraw(&b);
        assert_eq!(b.get(), Some(Answered::InTime));
        assert_eq!(a.get(), None);
        let taken = inbox.blocking_recv().unwrap();
        inbox.withdraw(&a);
        assert_eq!(a.get(), None, "a taken request stays with its taker");
        drop(taken);
    }

    #[test]
    fn each_request_goes_to_one_taker() {
        let inbox = Arc::new(Inbox::default());
        let takers: Vec<_> = (0..2)
            .map(|_| {
                let inbox = Arc::clone(&inbox);
                thread::spawn(move || inbox.blocking_recv().map(|r| r.mount_point().to_owned()))
            })
            .collect();
        offer(&inbox, "/a");
        offer(&inbox, "/b");
        let mut taken: Vec<_> = takers.into_iter().map(|t| t.join().unwrap()).collect();
        taken.sort();
        assert_eq!(
            taken,
            [Some(PathBuf::from("/a")), Some(PathBuf::from("/b"))]
        );
    }

    #[test]
    fn a_dropped_recv_loses_no_request() {
        let inbox = Inbox::default();
        let mut cx = Context::from_waker(Waker::noop());
        {
            let pending = pin!(inbox.recv());
            assert!(pending.poll(&mut cx).is_pending());
        }
        offer(&inbox, "/a");
        let ready = pin!(inbox.recv());
        match ready.poll(&mut cx) {
            Poll::Ready(Some(request)) => {
                assert_eq!(request.mount_point(), PathBuf::from("/a"));
            }
            other => panic!("expected the request, got {other:?}"),
        }
    }

    #[test]
    fn an_awaiting_task_is_woken_by_an_offer_from_another_thread() {
        let inbox = Arc::new(Inbox::default());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let offerer = thread::spawn({
            let inbox = Arc::clone(&inbox);
            move || {
                thread::sleep(Duration::from_millis(50));
                offer(&inbox, "/a");
            }
        });
        let taken = runtime.block_on(inbox.recv());
        offerer.join().unwrap();
        assert_eq!(taken.unwrap().mount_point(), PathBuf::from("/a"));
    }

    #[test]
    fn an_awaiting_task_is_woken_by_a_stop() {
        let inbox = Arc::new(Inbox::default());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let stopper = thread::spawn({
            let inbox = Arc::clone(&inbox);
            move || {
                thread::sleep(Duration::from_millis(50));
                inbox.stop();
            }
        });
        assert!(runtime.block_on(inbox.recv()).is_none());
        stopper.join().unwrap();
    }
}
