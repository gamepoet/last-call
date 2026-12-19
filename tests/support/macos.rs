//! Disk images, for the tests on a real Disk Arbitration session.
//!
//! Each image is made in a folder of its own under the temporary directory,
//! attached with `hdiutil attach -nobrowse` so Finder never shows it, and
//! detached by force when dropped, whatever the test did. Volume names carry
//! the process id and a counter, so no two tests, or two runs, share one.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Instant;

use super::{note, run};

/// The prefix of every test image's folder, which names the process that
/// made it: `last-call-test-lc<pid>n<counter>`.
pub(super) const FOLDER_PREFIX: &str = "last-call-test-lc";

/// A run stopped by Ctrl-C never drops its images, so they stay attached and
/// their folders stay behind. Detaches and deletes those whose process is
/// gone; a run still going keeps its own.
pub(super) fn sweep_leftovers() {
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
    /// Whether the eject went ahead: every volume unmounted, and the disk
    /// ejected, unless `storagekitd` held it (see `eject_in_background`).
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
            let (device, mounts) = attach(&path, &["-nobrowse"]);
            assert_eq!(mounts.len(), 1, "{device} mounted {mounts:?}");
            return Image {
                dir,
                device,
                mounts,
            };
        }

        // `hdiutil` makes one volume at most, so the partitions are cut by
        // `diskutil` on the image attached unmounted, which mounts them where
        // Finder shows them; they are unmounted, and mounted again hidden.
        // Never ejected and attached again: on GitHub's runners, the eject of
        // a disk just partitioned was refused for half a minute (see
        // `eject_in_background`).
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
        run("diskutil", &["unmountDisk", &device]);
        let list = run("diskutil", &["list", &device]);
        let mounts = (0..count)
            .map(|i| {
                // `   2:   Apple_HFS lc…v1   16.0 MB   disk4s2`
                let slice = list
                    .lines()
                    .find(|line| line.split_whitespace().any(|w| w == name(i)))
                    .and_then(|line| line.split_whitespace().last())
                    .unwrap_or_else(|| panic!("{device} has no {}: {list}", name(i)));
                run("diskutil", &["mount", "-mountOptions", "nobrowse", slice]);
                mount_point(&format!("/dev/{slice}"))
                    .unwrap_or_else(|| panic!("/dev/{slice} is not mounted"))
            })
            .collect();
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
    ///
    /// On GitHub's runners, `diskutil` sometimes unmounted every volume and
    /// then failed to eject the disk, busy, because `storagekitd`, which does
    /// the eject for it, held the disk's raw device open, for longer than
    /// retrying could wait out. The unmounts are what a watcher answers, so
    /// such an eject counts as one that went ahead, and is noted; but only
    /// when `lsof` finds `storagekitd` holding the disk, so a disk kept back
    /// by anything else, the crate included, still fails the eject. A failed
    /// eject's output ends with what `lsof` finds open on each volume still
    /// mounted, and on the disk's devices, since `diskutil` does not always
    /// name who held it.
    pub fn eject_in_background(&self) -> thread::JoinHandle<Ejected> {
        let device = self.device.clone();
        let mounts = self.mounts.clone();
        thread::spawn(move || {
            let output = Command::new("diskutil")
                .args(["eject", &device])
                .output()
                .expect("run diskutil");
            let at = Instant::now();
            let mut said = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if output.status.success() {
                return Ejected {
                    succeeded: true,
                    output: said,
                    at,
                };
            }
            let mounted: Vec<&PathBuf> = mounts.iter().filter(|mount| is_mounted(mount)).collect();
            for mount in &mounted {
                said.push_str(&format!(
                    "\nopen on {}:\n{}",
                    mount.display(),
                    open_on(mount)
                ));
            }
            let holders = open_devices(&device);
            // `lsof` cuts a command's name to 9 characters.
            let storagekitd = holders.lines().any(|line| line.starts_with("storageki"));
            said.push_str(&format!("\nopen on {device}'s devices:\n{holders}"));
            let went_ahead = mounted.is_empty() && storagekitd;
            if went_ahead {
                note(format_args!(
                    "every volume unmounted, but storagekitd held {device}: {}",
                    said.trim().replace('\n', "; ")
                ));
            }
            Ejected {
                succeeded: went_ahead,
                output: said,
                at,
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

/// What `lsof` finds open on the file system mounted at `mount`, one file a
/// line with the process holding it.
fn open_on(mount: &Path) -> String {
    let mount = mount.to_str().expect("a UTF-8 mount point");
    lsof(&["-n", "-P", "+f", "--", mount])
}

/// What `lsof` finds open on the disk `device`, as `/dev/disk4`: the disk
/// and its partitions, and their raw devices, `/dev/rdisk4…`.
fn open_devices(device: &str) -> String {
    let raw = device.replacen("/dev/disk", "/dev/rdisk", 1);
    let is_ours = |word: &str| {
        [device, raw.as_str()].iter().any(|disk| {
            word.strip_prefix(disk)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('s'))
        })
    };
    lsof(&["-n", "-P"])
        .lines()
        .filter(|line| line.split_whitespace().any(is_ours))
        .map(|line| format!("{line}\n"))
        .collect()
}

/// What `lsof` prints with `args`: as root where `sudo` needs no password, as
/// on GitHub's runners, since only root sees every process's files; as the
/// user elsewhere.
fn lsof(args: &[&str]) -> String {
    let as_root = Command::new("sudo")
        .args(["-n", "/usr/sbin/lsof"])
        .args(args)
        .output();
    let output = match as_root {
        Ok(output) if output.status.success() || !output.stdout.is_empty() => Ok(output),
        _ => Command::new("/usr/sbin/lsof").args(args).output(),
    };
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout).into_owned(),
        Err(e) => format!("lsof: {e}"),
    }
}

/// Where `device`, as `/dev/disk4s2`, is mounted, by the system's mount
/// table.
fn mount_point(device: &str) -> Option<PathBuf> {
    let output = Command::new("/sbin/mount").output().expect("run mount");
    let prefix = format!("{device} on ");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix(&prefix)?;
            Some(PathBuf::from(&rest[..rest.rfind(" (")?]))
        })
}

/// Whether anything is mounted at `mount`, by the system's mount table.
pub fn is_mounted(mount: &Path) -> bool {
    let output = Command::new("/sbin/mount").output().expect("run mount");
    let needle = format!(" on {} (", mount.display());
    String::from_utf8_lossy(&output.stdout).contains(&needle)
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
