#![deny(unsafe_code)]
#![deny(clippy::all)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![warn(missing_docs)]

//! Get out of the way when the system asks to unmount a volume.
//!
//! A program holding files open on a volume makes its eject fail because the
//! volume is in use. Some systems ask the programs running on them before
//! they unmount a volume, and wait briefly for each answer; a program that
//! answers can close what it holds first, so the eject succeeds. A
//! [`VolumeWatcher`] asks to be told, and hands your code each question as an
//! [`UnmountRequest`], to allow once it has let go. Which systems ask, and how
//! long they wait, is under [Platforms](#platforms).
//!
//! # In use
//!
//! Start one watcher, and take its requests for as long as the program wants
//! to be asked. With Tokio, for example, where `might_read` and
//! `stop_reading` are the caller's own:
//!
//! ```no_run
//! # use std::path::Path;
//! # fn might_read(_: &Path) -> bool { true }
//! # async fn stop_reading(_: &Path) {}
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), last_call::StartError> {
//! use last_call::{Answered, VolumeWatcher};
//!
//! let watcher = VolumeWatcher::start()?;
//! while let Some(request) = watcher.recv().await {
//!     if might_read(request.mount_point()) {
//!         stop_reading(request.mount_point()).await;
//!     }
//!     match request.allow() {
//!         Answered::InTime => { /* the unmount goes ahead without meeting us */ }
//!         Answered::Late => { /* it went ahead first, and may have failed busy */ }
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! A program without an async runtime takes them with
//! [`VolumeWatcher::blocking_recv`] instead, on a thread of its own.
//!
//! Every answer lets the unmount go ahead: the crate has no way to refuse
//! one. What a watcher is asked about, and how it stops, is under
//! [`VolumeWatcher`]; when a request counts as answered in time, under
//! [`UnmountRequest`].
//!
//! # Platforms
//!
//! macOS asks before it unmounts a volume, and Windows before it removes a
//! drive. On every other system [`VolumeWatcher::start`] answers
//! [`StartError::Unsupported`], so a program that runs on several needs no
//! conditional code of its own.
//!
//! ## On macOS
//!
//! - **Every unmount of a mounted volume is asked about**: an eject from
//!   Finder or `diskutil`, a forced unmount, a disk image's detach.
//! - **The deadline is 8 seconds** from when a request reaches the watcher.
//!   macOS waits 10 to 11 seconds for an answer, which leaves two for the
//!   question to arrive and the answer to return.
//! - **A disk with several volumes is asked about one volume at a time**,
//!   each once the one before it is unmounted, so each request has the full
//!   deadline.
//! - **Another program can hold an eject back.** One that does not answer
//!   delays any unmount by 10 to 11 seconds, whatever yours does.
//! - **A file still open at the deadline fails the eject**, and macOS names
//!   your process as the one that refused it, though the request was allowed.
//! - **Each watcher has a thread of its own, named `last-call`**, which
//!   answers macOS. None of your code runs on it.
//!
//! ## On Windows
//!
//! - **Only a drive's removal is asked about**: Safely Remove Hardware, or a
//!   program asking Windows to remove the drive. An unmount that leaves the
//!   drive in place goes ahead without asking: Explorer's Eject on a drive
//!   with removable media, as most USB sticks are, a dismount, a volume lock,
//!   a virtual disk's detach. So does pulling the drive out.
//! - **The deadline is 8 seconds** from when a request reaches the watcher.
//!   Windows waits about 65 seconds for an answer.
//! - **On NTFS, answer within a few seconds.** Windows was seen to refuse an
//!   NTFS volume's removal when the answer took 5 seconds or more, as if a
//!   file were still open, however it was answered. That was on virtual
//!   disks; real NTFS drives were not tested.
//! - **A file still open at the deadline fails the removal**, and Windows
//!   says a program is still using the drive.
//! - **Each watcher has a thread of its own, named `last-call`**, which keeps
//!   track of volumes as they come and go. Windows asks on threads of its own.
//!   None of your code runs on any of them.
//!
//! ## Not tested
//!
//! macOS 13, Windows 10, and on Windows, USB drives that report themselves
//! fixed rather than removable, as most USB hard drives and SSDs do.
//!
//! # Testing
//!
//! With the `testing` feature,
#![cfg_attr(
    feature = "testing",
    doc = "[`testing::request`] makes requests no system asked, [`testing::watcher`] \
           makes a watcher no system feeds, and a [`testing::Probe`] sees how each \
           request was answered."
)]
#![cfg_attr(
    not(feature = "testing"),
    doc = "`testing::request` makes requests no system asked, `testing::watcher` \
           makes a watcher no system feeds, and a `testing::Probe` sees how each \
           request was answered."
)]
//! It works on every system, whether or not the system asks.

use std::fmt;
use std::sync::Arc;

// Where no system asks, only the tests ask.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
mod ask;
// Where no system asks, only `testing` and the tests offer requests.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
mod inbox;
#[cfg(target_os = "macos")]
mod macos;
mod request;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(windows)]
mod windows;

// The system's side of a watcher, by one name on every system that asks.
#[cfg(target_os = "macos")]
use macos as system;
#[cfg(windows)]
use windows as system;

use inbox::Inbox;
pub use request::{Answered, UnmountRequest};

/// Asks to be told before a volume is unmounted, until it is stopped.
///
/// The watcher is asked whenever the system asks, one request per volume: a
/// whole-disk eject of three volumes is three requests. On macOS that is every
/// unmount of a mounted volume; on Windows, only a drive's removal. Each waits
/// on the watcher, in the order the system asked, until
/// [`recv`](VolumeWatcher::recv) or
/// [`blocking_recv`](VolumeWatcher::blocking_recv) takes it. There is no
/// filter: a request for a volume you do not care about is simply dropped,
/// which allows it. A volume the system names no mount point for is allowed
/// without reaching the watcher. Several watchers may live at once, in one
/// process or several, and each is asked on its own.
///
/// Take requests promptly: an unmount waits for its request to be taken and
/// answered, up to the request's deadline. A request nobody has taken by then
/// is withdrawn and allowed.
#[derive(Debug)]
#[must_use = "dropping the watcher stops the asking"]
pub struct VolumeWatcher {
    inbox: Arc<Inbox>,
    /// What the system asks through; `None` for a watcher from `testing`.
    #[cfg(any(target_os = "macos", windows))]
    system: Option<system::Watcher>,
}

impl VolumeWatcher {
    /// Starts watching.
    ///
    /// # Errors
    ///
    /// [`StartError::Unsupported`] on a system that does not ask, and
    /// [`StartError::Unavailable`] when it will not take the watcher.
    pub fn start() -> Result<VolumeWatcher, StartError> {
        #[cfg(any(target_os = "macos", windows))]
        {
            let inbox = Arc::new(Inbox::default());
            let system = system::Watcher::start(Arc::clone(&inbox))?;
            Ok(VolumeWatcher {
                inbox,
                system: Some(system),
            })
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            Err(StartError::Unsupported)
        }
    }

    /// A watcher no system feeds: its requests come from `inbox`.
    #[cfg(feature = "testing")]
    pub(crate) fn unfed(inbox: Arc<Inbox>) -> VolumeWatcher {
        VolumeWatcher {
            inbox,
            #[cfg(any(target_os = "macos", windows))]
            system: None,
        }
    }

    /// Waits for the next request, and returns `None` once the watcher is
    /// stopped. Works on any async runtime.
    ///
    /// Cancel-safe: a request is never lost to a dropped future. When several
    /// tasks or threads wait, each request goes to one of them.
    pub async fn recv(&self) -> Option<UnmountRequest> {
        self.inbox.recv().await
    }

    /// As [`recv`](VolumeWatcher::recv), blocking the calling thread. Never
    /// call it inside an async runtime.
    pub fn blocking_recv(&self) -> Option<UnmountRequest> {
        self.inbox.blocking_recv()
    }

    /// Stops the asking, and returns at once. A request not yet taken is
    /// allowed, one already taken stays with whoever holds it, and every
    /// waiting and later `recv` returns `None`. Stopping twice changes
    /// nothing.
    pub fn stop(&self) {
        // The inbox first, so the question the system has in hand waits only
        // for a request someone has already taken.
        self.inbox.stop();
        #[cfg(any(target_os = "macos", windows))]
        if let Some(system) = &self.system {
            system.stop();
        }
    }
}

/// Dropping a watcher stops it, as [`VolumeWatcher::stop`] does.
impl Drop for VolumeWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Why a watcher did not start.
#[derive(Debug)]
pub enum StartError {
    /// The system has no way to ask: every target but macOS and Windows.
    Unsupported,
    /// The system would not register the watcher to be asked.
    Unavailable,
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            StartError::Unsupported => "this system does not ask before a volume is unmounted",
            StartError::Unavailable => {
                "the system would not register the watcher to be asked before a volume is unmounted"
            }
        })
    }
}

impl std::error::Error for StartError {}

/// The README's examples, compiled with the doctests so they cannot rot. One
/// uses `testing`, so they are compiled when it is on, as CI's tests run.
#[cfg(all(doctest, feature = "testing"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
