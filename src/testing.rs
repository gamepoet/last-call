//! Requests and watchers no system feeds, for testing the code that takes
//! and answers requests. Behind the `testing` feature.
//!
//! A program's tests take the feature as a dev-dependency. Code that answers
//! an [`UnmountRequest`] is fed one from [`request`]:
//!
//! ```
//! use last_call::Answered;
//!
//! let (request, probe) = last_call::testing::request("/Volumes/Backup");
//! assert_eq!(probe.answered(), None);
//!
//! // The code under test lets go of the volume, then allows the request.
//! assert_eq!(request.allow(), Answered::InTime);
//! assert_eq!(probe.answered(), Some(Answered::InTime));
//!
//! // A request whose deadline passes first.
//! let (request, probe) = last_call::testing::request("/Volumes/Backup");
//! probe.expire();
//! assert_eq!(request.allow(), Answered::Late);
//! ```
//!
//! Code that takes requests from a [`VolumeWatcher`] is given one from
//! [`watcher`], and the test feeds it:
//!
//! ```
//! use last_call::Answered;
//!
//! let (watcher, feed) = last_call::testing::watcher();
//! let probe = feed.send("/Volumes/Backup");
//!
//! // The code under test takes the request, and allows it.
//! let request = watcher.blocking_recv().unwrap();
//! request.allow();
//! assert_eq!(probe.answered(), Some(Answered::InTime));
//!
//! // Dropping the feed stops the watcher, as the system's end would.
//! drop(feed);
//! assert!(watcher.blocking_recv().is_none());
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use crate::inbox::Inbox;
use crate::request::Answer;
use crate::{Answered, UnmountRequest, VolumeWatcher};

/// A request for a volume mounted at `mount_point`, and a probe that sees
/// how it is answered. It has no deadline of its own: [`Probe::expire`]
/// stands in for one.
pub fn request(mount_point: impl Into<PathBuf>) -> (UnmountRequest, Probe) {
    let (request, answer) = UnmountRequest::new(mount_point.into());
    let probe = Probe {
        answer,
        inbox: None,
    };
    (request, probe)
}

/// A watcher no system feeds, and the feed that fills it. Its requests have
/// no deadline of their own: [`Probe::expire`] stands in for one.
pub fn watcher() -> (VolumeWatcher, Feed) {
    let inbox = Arc::new(Inbox::default());
    let watcher = VolumeWatcher::unfed(Arc::clone(&inbox));
    (watcher, Feed { inbox })
}

/// Puts requests on a watcher from [`watcher`]. Dropping it stops the
/// watcher, as [`VolumeWatcher::stop`] does.
#[derive(Debug)]
pub struct Feed {
    inbox: Arc<Inbox>,
}

impl Feed {
    /// Puts a request for `mount_point` on the watcher, and returns a probe
    /// that sees how it is answered. On a stopped watcher, the request is
    /// allowed at once.
    pub fn send(&self, mount_point: impl Into<PathBuf>) -> Probe {
        let (request, answer) = UnmountRequest::new(mount_point.into());
        self.inbox.offer(request);
        Probe {
            answer,
            inbox: Some(Arc::clone(&self.inbox)),
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.inbox.stop();
    }
}

/// Sees how a request from [`request`] or [`Feed::send`] was answered.
#[derive(Debug)]
pub struct Probe {
    answer: Arc<Answer>,
    /// The watcher's inbox, for a request sent through a [`Feed`].
    inbox: Option<Arc<Inbox>>,
}

impl Probe {
    /// How the request has been answered, if it has.
    pub fn answered(&self) -> Option<Answered> {
        self.answer.get()
    }

    /// Answers the request as its deadline would. A request already answered
    /// keeps its answer. One still waiting on a watcher is withdrawn, so
    /// nothing takes it after.
    pub fn expire(&self) {
        self.answer.give(Answered::Late);
        if let Some(inbox) = &self.inbox {
            inbox.withdraw(&self.answer);
        }
    }
}
