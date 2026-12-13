//! Disk images for the tests on a real session.
//!
//! Each image is made in a folder of its own under the temporary directory,
//! attached with `hdiutil attach -nobrowse` so Finder never shows it, and
//! detached by force when dropped, whatever the test did. Volume names carry
//! the process id and a counter, so no two tests, or two runs, share one.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use last_call::{UnmountRequest, VolumeWatcher};

/// Disk Arbitration asks about one unmount at a time across the whole
/// system, so a test holding a request would hold up another's eject. Every
/// test on a real session holds this while it runs.
/// The first call also sweeps up what interrupted runs left behind.
pub fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    static SWEEP: Once = Once::new();
    let guard = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    SWEEP.call_once(sweep_leftovers);
    guard
}

/// The prefix of every test image's folder, which names the process that
/// made it: `last-call-test-lc<pid>n<counter>`.
const FOLDER_PREFIX: &str = "last-call-test-lc";

/// A run stopped by Ctrl-C never drops its images, so they stay attached and
/// their folders stay behind. Detaches and deletes those whose process is
/// gone; a run still going keeps its own.
fn sweep_leftovers() {
    let stale = |name: &str| {
        let pid = name
            .strip_prefix(FOLDER_PREFIX)
            .and_then(|rest| rest.split('n').next());
        pid.is_some_and(|pid| {
            !Command::new("kill")
                .args(["-0", pid])
                .output()
                .is_ok_and(|o| o.status.success())
        })
    };
    let info = Command::new("hdiutil")
        .arg("info")
        .output()
        .expect("run hdiutil info");
    let mut folder: Option<String> = None;
    for line in String::from_utf8_lossy(&info.stdout).lines() {
        if let Some(path) = line.strip_prefix("image-path") {
            folder = Path::new(path.trim_start_matches([' ', ':']))
                .parent()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned());
        } else if let Some(device) = line
            .split('\t')
            .next()
            .filter(|d| d.starts_with("/dev/disk"))
        {
            // The first device listed after an image's path is its whole disk.
            if folder.take().is_some_and(|name| stale(&name)) {
                let _ = Command::new("hdiutil")
                    .args(["detach", "-force", "-quiet", device.trim()])
                    .output();
            }
        }
    }
    for entry in std::fs::read_dir(std::env::temp_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if stale(&name) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// An attached disk image, detached by force when dropped.
pub struct Image {
    dir: PathBuf,
    device: String,
    /// Where its volumes are mounted, in the order `hdiutil` lists them.
    pub mounts: Vec<PathBuf>,
}

/// How an eject went.
#[derive(Debug)]
pub struct Ejected {
    pub succeeded: bool,
    /// What `diskutil` printed, both streams.
    pub output: String,
    /// When it returned.
    pub at: Instant,
}

impl Image {
    /// An image with one volume.
    pub fn single() -> Image {
        Image::with_volumes(1)
    }

    /// An image with `count` volumes, each a partition of its own.
    pub fn with_volumes(count: usize) -> Image {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = format!(
            "lc{}n{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(format!("last-call-test-{id}"));
        std::fs::create_dir_all(&dir).expect("make the image's folder");
        let path = dir.join("image.dmg");
        let path_arg = path.to_str().expect("a UTF-8 temporary path");
        let name = |i: usize| format!("{id}v{i}");

        if count == 1 {
            run(
                "hdiutil",
                &[
                    "create",
                    "-quiet",
                    "-size",
                    "16m",
                    "-fs",
                    "HFS+",
                    "-volname",
                    &name(0),
                    path_arg,
                ],
            );
        } else {
            // `hdiutil` makes one volume at most, so the partitions are cut
            // by `diskutil` on the image attached unmounted, which mounts
            // them; the image is then ejected, to attach hidden below.
            let size = format!("{}m", count * 16 + 8);
            run(
                "hdiutil",
                &[
                    "create", "-quiet", "-size", &size, "-layout", "NONE", path_arg,
                ],
            );
            let (device, _) = attach(&path, &["-nomount"]);
            let mut args = vec![
                "partitionDisk".to_owned(),
                device.clone(),
                count.to_string(),
                "GPT".to_owned(),
            ];
            for i in 0..count {
                let size = if i + 1 == count { "R" } else { "16M" };
                args.extend(["JHFS+".to_owned(), name(i), size.to_owned()]);
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            run("diskutil", &args);
            run("diskutil", &["eject", &device]);
        }

        let (device, mounts) = attach(&path, &["-nobrowse"]);
        assert_eq!(mounts.len(), count, "{device} mounted {mounts:?}");
        Image {
            dir,
            device,
            mounts,
        }
    }

    /// The image's one volume, or its first.
    pub fn mount(&self) -> &Path {
        &self.mounts[0]
    }

    /// Ejects the whole image with `diskutil eject`, on a thread of its own,
    /// since `diskutil` waits for every answer before it returns.
    pub fn eject_in_background(&self) -> thread::JoinHandle<Ejected> {
        let device = self.device.clone();
        thread::spawn(move || {
            let output = Command::new("diskutil")
                .args(["eject", &device])
                .output()
                .expect("run diskutil");
            Ejected {
                succeeded: output.status.success(),
                output: format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                ),
                at: Instant::now(),
            }
        })
    }

    /// Ejects the whole image and waits for `diskutil` to return.
    pub fn eject(&self) -> Ejected {
        self.eject_in_background()
            .join()
            .expect("the eject's thread")
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force", "-quiet", &self.device])
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Whether anything is mounted at `mount`, by the system's mount table.
pub fn is_mounted(mount: &Path) -> bool {
    let output = Command::new("/sbin/mount").output().expect("run mount");
    let needle = format!(" on {} (", mount.display());
    String::from_utf8_lossy(&output.stdout).contains(&needle)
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

/// Attaches `path` with `extra` options, and returns its device and the
/// mount points `hdiutil` names.
fn attach(path: &Path, extra: &[&str]) -> (String, Vec<PathBuf>) {
    let path = path.to_str().expect("a UTF-8 temporary path");
    let mut args = vec!["attach", "-noverify", "-noautofsck"];
    args.extend_from_slice(extra);
    args.push(path);
    let stdout = run("hdiutil", &args);
    let mut device = None;
    let mut mounts = Vec::new();
    for line in stdout.lines() {
        let fields: Vec<&str> = line.split('\t').map(str::trim).collect();
        if device.is_none() {
            device = fields.first().map(|f| (*f).to_owned());
        }
        if let Some(mount) = fields.get(2).filter(|m| !m.is_empty()) {
            mounts.push(PathBuf::from(mount));
        }
    }
    (device.expect("hdiutil names the device"), mounts)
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
