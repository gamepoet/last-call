//! What the tests on a real system share: one test at a time, and a real
//! watcher whose requests a thread of the test's own takes. The disks are
//! each system's own: disk images on macOS (`macos.rs`), virtual disks on
//! Windows (`windows.rs`).

#![allow(dead_code)]

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(windows)]
pub use windows::*;

use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};
use std::thread;
use std::time::Duration;

use last_call::{UnmountRequest, VolumeWatcher};

/// The system asks about one unmount at a time across the whole system, so
/// a test holding a request would hold up another's. Every test on a real
/// system holds this while it runs.
/// The first call also sweeps up what interrupted runs left behind.
pub fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    static SWEEP: Once = Once::new();
    let guard = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    SWEEP.call_once(sweep_leftovers);
    guard
}

/// A real watcher whose requests a thread of the test's own takes, and
/// hands to `take`. Dropping it stops the watcher, which ends that thread.
pub struct Watching {
    watcher: Arc<VolumeWatcher>,
}

impl Watching {
    /// Starts a watcher, and a thread that takes each of its requests and
    /// hands it to `take`.
    pub fn with(mut take: impl FnMut(UnmountRequest) + Send + 'static) -> Watching {
        let watcher = Arc::new(VolumeWatcher::start().expect("a watcher starts"));
        thread::spawn({
            let watcher = Arc::clone(&watcher);
            move || {
                while let Some(request) = watcher.blocking_recv() {
                    take(request);
                }
            }
        });
        Watching { watcher }
    }

    /// Stops the watcher, as dropping this does.
    pub fn stop(&self) {
        self.watcher.stop();
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.watcher.stop();
    }
}

/// A real watcher that forwards requests for `mounts`, and drops every
/// other, so volumes the test did not make are allowed at once.
pub fn watch(mounts: &[PathBuf]) -> (Watching, Receiver<UnmountRequest>) {
    let (tx, rx): (Sender<UnmountRequest>, _) = mpsc::channel();
    let mounts = mounts.to_vec();
    let watching = Watching::with(move |request| {
        if mounts.iter().any(|mount| mount == request.mount_point()) {
            let _ = tx.send(request);
        }
    });
    (watching, rx)
}

/// Runs a command that must succeed, and returns what it printed.
fn run(program: &str, args: &[&str]) -> String {
    let output = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("run {program}: {e}"));
    assert!(
        output.status.success(),
        "{program} {args:?} failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Waits a generous while for something the system does in its own time.
pub const PATIENCE: Duration = Duration::from_secs(40);
