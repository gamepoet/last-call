//! Virtual disks, for the tests on Windows.
//!
//! Each disk is a VHDX made in a folder of its own under the temporary
//! directory with `diskpart`, which needs an elevated process: its volumes
//! are formatted exFAT and given drive letters. Not NTFS: Windows refuses an
//! NTFS volume's removal when its answer took more than a few seconds
//! (`docs/windows.md`), so the tests of the deadline would test that instead.
//! Dropping it detaches it, with `diskpart` too, whatever the test did.
//! Folder names carry the process id and a counter, so no two tests, or two
//! runs, share one.
//!
//! A removal asks Windows to remove the disk's device, as Safely Remove
//! Hardware does for a drive: `CM_Query_And_Remove_SubTreeW`, called from
//! PowerShell, since the tests hold no `unsafe`. Safely Remove's own call,
//! `CM_Request_Device_EjectW`, refuses a virtual disk, which cannot be
//! ejected. Everything else is `diskpart`'s: on some of GitHub's Arm runners
//! a PowerShell takes 20 to 30 seconds longer to start, and `diskpart` does
//! not.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::{note, timed};

/// The prefix of every test disk's folder, which names the process that made
/// it: `last-call-test-lc<pid>n<counter>`.
pub(super) const FOLDER_PREFIX: &str = "last-call-test-lc";

/// The veto Windows gives when a program still has a file open on the
/// volume: its file system refuses, `PNP_VetoDevice`.
pub const VETO_FILE_OPEN: u32 = 6;

/// The removal: finds the disk's device and asks Windows to remove it,
/// printing `removal <CONFIGRET> <veto type> <veto name>`, and how long each
/// part took. A removed disk is detached here: once its device is gone,
/// `diskpart` takes it for detached already, and only the disk image's own
/// detach, which is PowerShell's, lets go of it. Before that, it says whether
/// each of its volumes, `$Mounts` as `E:\;F:\`, went with it: `gone in …`, or
/// `still there: …` if one remains 2 s after the removal returned.
const REMOVE: &str = r#"param([string]$Image, [string]$Mounts)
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
if ($result -eq 0) {
    $letters = $Mounts -split ';'
    $waiting = [Diagnostics.Stopwatch]::StartNew()
    while (@($letters | Where-Object { Test-Path $_ }).Count -gt 0 -and $waiting.ElapsedMilliseconds -lt 2000) {
        Start-Sleep -Milliseconds 50
    }
    $left = @($letters | Where-Object { Test-Path $_ })
    if ($left.Count -eq 0) { "gone in $($waiting.ElapsedMilliseconds) ms" } else { "still there: $($left -join ' ')" }
    $detaching = [Diagnostics.Stopwatch]::StartNew()
    Dismount-DiskImage -ImagePath $Image | Out-Null
    "detached in $($detaching.ElapsedMilliseconds) ms"
}
"#;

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
            // Removed, it is detached only by PowerShell; this is rare.
            timed(format_args!("swept {}", dir.display()), || {
                let vhdx = dir.join("disk.vhdx");
                detach(&dir, &vhdx);
                let _ = Command::new("powershell")
                    .args(["-NoProfile", "-NonInteractive", "-Command"])
                    .arg(format!(
                        "Dismount-DiskImage -ImagePath '{}' -ErrorAction SilentlyContinue",
                        vhdx.display()
                    ))
                    .output();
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
    /// Whether every volume of the disk was gone after a successful removal,
    /// before the disk was detached; `false` for one that failed.
    pub gone: bool,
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
            // run, not the label, which names the partition. `noerr`: Windows
            // may have given the volume a letter already.
            script.push_str(&format!(
                "create partition primary{size}\n\
                 format fs=exfat quick label={}\n\
                 assign noerr\n",
                label(i)
            ));
        }
        // The volumes, with their letters and labels.
        script.push_str("detail disk\n");
        let output = timed(format_args!("made {file} with diskpart"), || {
            diskpart(&dir, "make.txt", &script)
        })
        .expect("run diskpart");
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "diskpart failed; the tests on Windows need an elevated shell: {said}"
        );
        let mounts: Vec<PathBuf> = (0..count)
            .map(|i| {
                letter(&said, &label(i))
                    .unwrap_or_else(|| panic!("diskpart lettered no {}: {said}", label(i)))
            })
            .collect();

        // A volume can be lettered a moment before it is there.
        let started = Instant::now();
        while !mounts.iter().all(|mount| mount.exists()) {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{mounts:?} never appeared"
            );
            thread::sleep(Duration::from_millis(100));
        }
        Disk { dir, vhdx, mounts }
    }

    /// The disk's one volume, or its first.
    pub fn mount(&self) -> &Path {
        &self.mounts[0]
    }

    /// Asks Windows to remove the disk, on a thread of its own, since the
    /// removal waits for every answer before it returns. Returns once the
    /// removal is about to call Windows, so a test's patience counts from
    /// there: on some of GitHub's Arm runners, PowerShell takes more than half
    /// a minute to get that far.
    pub fn remove_in_background(&self) -> thread::JoinHandle<Removed> {
        let dir = self.dir.clone();
        let vhdx = self.vhdx.clone();
        let mounts = self
            .mounts
            .iter()
            .map(|mount| mount.display().to_string())
            .collect::<Vec<_>>()
            .join(";");
        let (ready_tx, ready) = mpsc::channel();
        let removal = thread::spawn(move || {
            note(format_args!("asked Windows to remove {}", vhdx.display()));
            let started = Instant::now();
            let script = dir.join("remove.ps1");
            std::fs::write(&script, REMOVE).expect("write the removal's script");
            let mut child = Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script)
                .arg(&vhdx)
                .arg(&mounts)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("run PowerShell");
            let mut output = String::new();
            let stdout = child.stdout.take().expect("PowerShell's output");
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.starts_with("located in ") {
                    let _ = ready_tx.send(());
                }
                output.push_str(&line);
                output.push('\n');
            }
            // A script that ended before it located the disk lets the test go
            // on too, to fail on what it said.
            drop(ready_tx);
            let ended = child.wait_with_output().expect("wait for PowerShell");
            note(format_args!(
                "the removal returned, in {:.3}s",
                started.elapsed().as_secs_f64()
            ));
            note(format_args!(
                "the removal said: {}",
                output.trim().replace('\n', "; ")
            ));
            assert!(
                ended.status.success(),
                "the removal failed: {output}{}",
                String::from_utf8_lossy(&ended.stderr)
            );
            // When the removal returned: before the detach that followed it.
            let detaching = output
                .lines()
                .find_map(|line| line.trim().strip_prefix("detached in "))
                .and_then(|rest| rest.strip_suffix(" ms")?.parse().ok())
                .map_or(Duration::ZERO, Duration::from_millis);
            let at = Instant::now() - detaching;
            let fields: Vec<&str> = output
                .lines()
                .find_map(|line| line.trim().strip_prefix("removal "))
                .unwrap_or_else(|| panic!("the removal said nothing: {output}"))
                .split(' ')
                .collect();
            let gone = output.lines().any(|line| line.starts_with("gone in "));
            Removed {
                succeeded: fields.first() == Some(&"0"),
                gone,
                veto: fields.get(1).and_then(|v| v.parse().ok()).unwrap_or(0),
                output,
                at,
            }
        });
        let _ = ready.recv_timeout(Duration::from_secs(300));
        removal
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

/// The label of a test disk's partition `i`, counted from 0.
fn label(i: usize) -> String {
    format!("lastcall{i}")
}

/// The drive letter, as `E:\`, that `diskpart`'s `detail disk` gives the
/// volume labelled `label`. In its table of volumes a letter stands between
/// the volume's number and its label, alone in its column; a volume with no
/// letter has its number there.
fn letter(detail: &str, label: &str) -> Option<PathBuf> {
    detail.lines().find_map(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        let at = words.iter().position(|w| w.eq_ignore_ascii_case(label))?;
        let letter = words.get(at.checked_sub(1)?)?;
        let letter = letter
            .chars()
            .next()
            .filter(|c| letter.len() == 1 && c.is_ascii_alphabetic())?;
        Some(PathBuf::from(format!("{letter}:\\")))
    })
}

/// Detaches the disk at `vhdx`, if it is attached.
fn detach(dir: &Path, vhdx: &Path) {
    let script = format!(
        "select vdisk file=\"{}\"\ndetach vdisk noerr\n",
        vhdx.display()
    );
    let _ = diskpart(dir, "detach.txt", &script);
}

/// Runs `script`, saved as `name` in `dir`, with `diskpart`.
fn diskpart(dir: &Path, name: &str, script: &str) -> std::io::Result<Output> {
    let path = dir.join(name);
    std::fs::write(&path, script)?;
    Command::new("diskpart").arg("/s").arg(&path).output()
}

/// Whether the volume at `mount` is there.
pub fn is_mounted(mount: &Path) -> bool {
    mount.exists()
}
