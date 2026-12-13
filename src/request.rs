//! A request, and the one answer it gets.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// A volume about to be unmounted. It is answered once: by
/// [`UnmountRequest::allow`], by being dropped, or at its deadline, whichever
/// comes first. Every answer lets the unmount go ahead.
///
/// The deadline is the crate's own. It counts from when the request reaches
/// the watcher, and is set inside the time the system waits for an answer,
/// so the watcher is free for the next question and the program is never
/// treated as unresponsive. A request nobody has taken by then is withdrawn
/// and allowed; one taken but not yet answered is allowed by the crate, and
/// a later `allow` returns [`Answered::Late`].
#[derive(Debug)]
pub struct UnmountRequest {
    mount_point: PathBuf,
    answer: Arc<Answer>,
}

impl UnmountRequest {
    /// A request for `mount_point`, and the answer whoever asked waits on.
    pub(crate) fn new(mount_point: PathBuf) -> (UnmountRequest, Arc<Answer>) {
        let answer = Arc::new(Answer::default());
        let request = UnmountRequest {
            mount_point,
            answer: Arc::clone(&answer),
        };
        (request, answer)
    }

    /// Whether `answer` is this request's.
    pub(crate) fn answers_to(&self, answer: &Arc<Answer>) -> bool {
        Arc::ptr_eq(&self.answer, answer)
    }

    /// Where the volume is mounted.
    pub fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    /// Lets the unmount go ahead now, and says whether that was in time.
    pub fn allow(self) -> Answered {
        // The drop that follows finds the answer given, and changes nothing.
        self.answer.give(Answered::InTime)
    }
}

/// Dropping a request allows it, as [`UnmountRequest::allow`] does.
impl Drop for UnmountRequest {
    fn drop(&mut self) {
        self.answer.give(Answered::InTime);
    }
}

/// Whether a request was answered before its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answered {
    /// Before its deadline: by [`UnmountRequest::allow`], or by being dropped.
    InTime,
    /// After its deadline. The crate had already allowed the unmount, so it
    /// may have gone ahead while you still held files on the volume.
    Late,
}

/// A request's answer, shared between the request and whoever waits for it.
/// The first answer given is the answer; later ones change nothing. Once a
/// deadline is set, an answer given at or after it is
/// [`Answered::Late`], whoever gives it.
#[derive(Debug, Default)]
pub(crate) struct Answer {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    given: Option<Answered>,
    deadline: Option<Instant>,
}

impl Answer {
    /// Sets the deadline. Before it is set, the request has none.
    pub(crate) fn set_deadline(&self, deadline: Instant) {
        self.lock().deadline = Some(deadline);
    }

    /// Gives `how` unless an answer was given already, and returns the answer.
    /// `InTime` given at or after the deadline is given as `Late`.
    pub(crate) fn give(&self, how: Answered) -> Answered {
        let mut state = self.lock();
        if let Some(answered) = state.given {
            return answered;
        }
        let late = state
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        let answered = if late { Answered::Late } else { how };
        state.given = Some(answered);
        self.changed.notify_all();
        answered
    }

    /// The answer, if one was given.
    #[cfg_attr(not(feature = "testing"), allow(dead_code))]
    pub(crate) fn get(&self) -> Option<Answered> {
        self.lock().given
    }

    /// Waits for an answer until the deadline, and gives
    /// [`Answered::Late`] if none came by then. Returns the answer.
    /// With no deadline set, waits for an answer however long it takes.
    pub(crate) fn wait(&self) -> Answered {
        let mut state = self.lock();
        loop {
            if let Some(answered) = state.given {
                return answered;
            }
            state = match state.deadline {
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        state.given = Some(Answered::Late);
                        self.changed.notify_all();
                        return Answered::Late;
                    }
                    self.changed
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }

    /// No code holding the lock can panic, but a poisoned lock still holds a
    /// sound answer, so it is taken as it stands.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
