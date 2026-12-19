//! Virtual disks, for the tests on Windows.
//!
//! Each disk is a VHDX made in a folder of its own under the temporary
//! directory with `diskpart`, which needs an elevated process: its volumes
//! are formatted exFAT and given drive letters. Not NTFS: Windows refuses an
//! NTFS volume's removal when its answer took more than a few seconds
//! (`docs/windows.md`), so the tests of the deadline would test that instead.
//! Dropping it detaches it,
//! whatever the test did. Folder names carry the process id and a counter, so
//! no two tests, or two runs, share one.
//!
//! A removal asks Windows to remove the disk's device, as Safely Remove
//! Hardware does for a drive: `CM_Query_And_Remove_SubTreeW`, called from
//! PowerShell, since the tests hold no `unsafe`. Safely Remove's own call,
//! `CM_Request_Device_EjectW`, refuses a virtual disk, which cannot be
//! ejected.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::{note, run, timed};

/// The prefix of every test disk's folder, which names the process that made
/// it: `last-call-test-lc<pid>n<counter>`.
pub(super) const FOLDER_PREFIX: &str = "last-call-test-lc";

/// The veto Windows gives when a program still has a file open on the
/// volume: its file system refuses, `PNP_VetoDevice`.
pub const VETO_FILE_OPEN: u32 = 6;

/// The removal: finds the disk's device and asks Windows to remove it,
/// printing `removal <CONFIGRET> <veto type> <veto name>`, and how long each
/// part took.
const REMOVE: &str = r#"param([string]$Image)
$ErrorActionPreference = 'Stop'
$clock = [Diagnostics.Stopwatch]::StartNew()
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class LastCallTestPnp {
    [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
    public static extern int CM_Locate_DevNodeW(out uint devInst, string deviceId, uint flags);
    [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode)]
    public static extern int CM_Query_And_Remove_SubTreeW(uint devInst, out int vetoType, StringBuilder vetoName, uint nameLength, uint flags);
}
'@
"compiled in $($clock.ElapsedMilliseconds) ms"
$number = (Get-DiskImage -ImagePath $Image | Get-Disk).Number
$id = (Get-CimInstance Win32_DiskDrive -Filter "Index=$number").PNPDeviceID
[uint32]$devInst = 0
$located = [LastCallTestPnp]::CM_Locate_DevNodeW([ref]$devInst, $id, 0)
if ($located -ne 0) { throw "CM_Locate_DevNodeW($id): CONFIGRET $located" }
"located in $($clock.ElapsedMilliseconds) ms"
[int]$veto = 0
$name = New-Object System.Text.StringBuilder 512
# CM_REMOVE_NO_RESTART: the disk stays removed until it is detached.
$result = [LastCallTestPnp]::CM_Query_And_Remove_SubTreeW($devInst, [ref]$veto, $name, 512, 2)
"removed in $($clock.ElapsedMilliseconds) ms"
# The name is a device path, printable ASCII; what follows it is not.
"removal $result $veto $($name.ToString() -replace '[^\x20-\x7E].*$', '')"
"#;

/// The disk's drive letters, in partition order, as `E:\`, one a line.
const LETTERS: &str = r#"param([string]$Image)
$ErrorActionPreference = 'Stop'
Get-DiskImage -ImagePath $Image | Get-Disk | Get-Partition |
    Where-Object DriveLetter | Sort-Object PartitionNumber |
    ForEach-Object { "$($_.DriveLetter):\" }
"#;

/// Detaches the disk, if it is attached.
const DETACH: &str = r"param([string]$Image)
Dismount-DiskImage -ImagePath $Image -ErrorAction SilentlyContinue | Out-Null
";

/// A run stopped by Ctrl-C never drops its disks, so they stay attached and
/// their folders stay behind. Detaches and deletes those whose process is
/// gone; a run still going keeps its own.
pub(super) fn sweep_leftovers() {
    for entry in std::fs::read_dir(std::env::temp_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        let pid = name
            .strip_prefix(FOLDER_PREFIX)
            .and_then(|rest| rest.split('n').next());
        if pid.is_some_and(|pid| !is_running(pid)) {
            let dir = entry.path();
            timed(format_args!("swept {}", dir.display()), || {
                detach(&dir, &dir.join("disk.vhdx"))
            });
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Whether a process with this id is running, by `tasklist`.
fn is_running(pid: &str) -> bool {
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output();
    output.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
}

/// An attached virtual disk, detached when dropped.
pub struct Disk {
    dir: PathBuf,
    vhdx: PathBuf,
    /// Its volumes' drive letters, as `E:\`, in partition order.
    pub mounts: Vec<PathBuf>,
}

/// How a removal went.
#[derive(Debug)]
pub struct Removed {
    pub succeeded: bool,
    /// The veto type Windows gave, `0` for none.
    pub veto: u32,
    /// What the removal printed, both streams.
    pub output: String,
    /// When it returned.
    pub at: Instant,
}

impl Disk {
    /// A disk with one volume.
    pub fn single() -> Disk {
        Disk::with_volumes(1)
    }

    /// A disk with `count` volumes, each a partition of its own.
    pub fn with_volumes(count: usize) -> Disk {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = format!(
            "lc{}n{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(format!("last-call-test-{id}"));
        std::fs::create_dir_all(&dir).expect("make the disk's folder");
        let vhdx = dir.join("disk.vhdx");
        let file = vhdx.display();

        let mut script = format!(
            "create vdisk file=\"{file}\" maximum={} type=expandable\n\
             select vdisk file=\"{file}\"\n\
             attach vdisk\n",
            count * 32 + 8
        );
        for i in 0..count {
            let size = if i + 1 == count { "" } else { " size=32" };
            // exFAT labels are 11 characters at most, so the folder names the
            // run, not the label. `noerr`: Windows may have given the volume a
            // letter already.
            script.push_str(&format!(
                "create partition primary{size}\n\
                 format fs=exfat quick label=lastcall{i}\n\
                 assign noerr\n"
            ));
        }
        let script_path = dir.join("make.txt");
        std::fs::write(&script_path, script).expect("write the diskpart script");
        let output = timed(format_args!("made {file} with diskpart"), || {
            Command::new("diskpart")
                .arg("/s")
                .arg(&script_path)
                .output()
        })
        .expect("run diskpart");
        assert!(
            output.status.success(),
            "diskpart failed; the tests on Windows need an elevated shell: {}",
            String::from_utf8_lossy(&output.stdout)
        );

        // Windows may finish lettering the volumes just after `diskpart`.
        let started = Instant::now();
        let mounts = timed(format_args!("found {file}'s letters"), || {
            loop {
                let mounts: Vec<PathBuf> = powershell(&dir, "letters.ps1", LETTERS, &vhdx)
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(PathBuf::from)
                    .collect();
                if mounts.len() == count && mounts.iter().all(|m| m.exists()) {
                    break mounts;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "{} lettered {mounts:?}",
                    vhdx.display()
                );
                thread::sleep(Duration::from_millis(250));
            }
        });
        Disk { dir, vhdx, mounts }
    }

    /// The disk's one volume, or its first.
    pub fn mount(&self) -> &Path {
        &self.mounts[0]
    }

    /// Asks Windows to remove the disk, on a thread of its own, since the
    /// removal waits for every answer before it returns.
    pub fn remove_in_background(&self) -> thread::JoinHandle<Removed> {
        let dir = self.dir.clone();
        let vhdx = self.vhdx.clone();
        thread::spawn(move || {
            note(format_args!("asked Windows to remove {}", vhdx.display()));
            let output = timed("the removal returned", || {
                powershell(&dir, "remove.ps1", REMOVE, &vhdx)
            });
            let at = Instant::now();
            note(format_args!(
                "the removal said: {}",
                output.trim().replace("\r\n", "; ")
            ));
            let fields: Vec<&str> = output
                .lines()
                .find_map(|line| line.trim().strip_prefix("removal "))
                .unwrap_or_else(|| panic!("the removal said nothing: {output}"))
                .split(' ')
                .collect();
            Removed {
                succeeded: fields.first() == Some(&"0"),
                veto: fields.get(1).and_then(|v| v.parse().ok()).unwrap_or(0),
                output,
                at,
            }
        })
    }

    /// Asks Windows to remove the disk, and waits for the removal to return.
    pub fn remove(&self) -> Removed {
        self.remove_in_background()
            .join()
            .expect("the removal's thread")
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        timed(format_args!("detached {}", self.vhdx.display()), || {
            detach(&self.dir, &self.vhdx)
        });
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Detaches the disk at `vhdx`, if it is attached.
fn detach(dir: &Path, vhdx: &Path) {
    let script = dir.join("detach.ps1");
    if std::fs::write(&script, DETACH).is_ok() {
        let _ = Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .arg(vhdx)
            .output();
    }
}

/// Runs `body`, saved as `name` in `dir`, with `vhdx` as its argument, and
/// returns what it printed. It must succeed.
fn powershell(dir: &Path, name: &str, body: &str, vhdx: &Path) -> String {
    let script = dir.join(name);
    std::fs::write(&script, body).expect("write a PowerShell script");
    let script = script.to_str().expect("a UTF-8 temporary path");
    let vhdx = vhdx.to_str().expect("a UTF-8 temporary path");
    run(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            script,
            vhdx,
        ],
    )
}

/// Whether the volume at `mount` is there.
pub fn is_mounted(mount: &Path) -> bool {
    mount.exists()
}
