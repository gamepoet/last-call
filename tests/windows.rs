//! Tests on Windows's query-remove, with virtual disks.
//!
//! They need an elevated shell, since `diskpart` makes the disks. Each test
//! holds [`serial`] while it runs: Windows asks about one removal at a time
//! across the whole system.

#![cfg(windows)]
#![deny(unsafe_code)]
#![deny(clippy::all)]

mod support;

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use last_call::{Answered, UnmountRequest, VolumeWatcher};
use support::{Disk, PATIENCE, VETO_FILE_OPEN, Watching, is_mounted, serial, watch};

/// The crate's deadline on Windows.
const DEADLINE: Duration = Duration::from_secs(8);

/// How much sooner than the deadline a removal may seem to go ahead, as the
/// test measures it: the request reaches the watcher a little before the
/// test's own thread sees it.
const SLACK: Duration = Duration::from_millis(100);

#[test]
fn a_request_names_the_volumes_mount_point() {
    let _serial = serial();
    let disk = Disk::single();
    let (_watching, rx) = watch(&disk.mounts);

    let removal = disk.remove_in_background();
    let request = rx
        .recv_timeout(PATIENCE)
        .expect("the removal is asked about");
    assert_eq!(request.mount_point(), disk.mount());
    assert_eq!(request.allow(), Answered::InTime);

    let removed = removal.join().unwrap();
    assert!(removed.succeeded, "{}", removed.output);
    assert!(removed.gone, "{}", removed.output);
}

#[test]
fn a_file_held_open_is_closed_then_allowed_and_the_removal_succeeds() {
    let _serial = serial();
    let disk = Disk::single();
    let file = File::create(disk.mount().join("held")).unwrap();
    let (_watching, rx) = watch(&disk.mounts);

    let removal = disk.remove_in_background();
    let request = rx
        .recv_timeout(PATIENCE)
        .expect("the removal is asked about");
    drop(file);
    assert_eq!(request.allow(), Answered::InTime);

    let removed = removal.join().unwrap();
    assert!(removed.succeeded, "{}", removed.output);
    assert!(removed.gone, "{}", removed.output);
}

/// The crate lets the removal go ahead at the deadline, and Windows refuses
/// it: a file is still open.
#[test]
fn a_file_held_past_the_deadline_refuses_the_removal_in_use() {
    let _serial = serial();
    let disk = Disk::single();
    let file = File::create(disk.mount().join("held")).unwrap();
    let (_watching, rx) = watch(&disk.mounts);

    let removal = disk.remove_in_background();
    let request = rx
        .recv_timeout(PATIENCE)
        .expect("the removal is asked about");
    let asked = Instant::now();
    let removed = removal.join().unwrap();

    assert!(
        !removed.succeeded,
        "the removal went ahead with a file open: {}",
        removed.output
    );
    assert_eq!(removed.veto, VETO_FILE_OPEN, "{}", removed.output);
    assert!(removed.at - asked >= DEADLINE - SLACK);
    assert_eq!(request.allow(), Answered::Late);
    assert!(is_mounted(disk.mount()));
    drop(file);
}

/// After a removal is refused, the watcher is asked about the next one too.
#[test]
fn a_refused_removal_is_asked_about_again() {
    let _serial = serial();
    let disk = Disk::single();
    let file = File::create(disk.mount().join("held")).unwrap();
    let (_watching, rx) = watch(&disk.mounts);

    // Allowed while the file is still open: refused.
    let removal = disk.remove_in_background();
    let request = rx
        .recv_timeout(PATIENCE)
        .expect("the removal is asked about");
    assert_eq!(request.allow(), Answered::InTime);
    let removed = removal.join().unwrap();
    assert!(!removed.succeeded, "{}", removed.output);
    assert_eq!(removed.veto, VETO_FILE_OPEN, "{}", removed.output);

    drop(file);
    let removal = disk.remove_in_background();
    let request = rx
        .recv_timeout(PATIENCE)
        .expect("the second removal is asked about");
    assert_eq!(request.allow(), Answered::InTime);
    let removed = removal.join().unwrap();
    assert!(removed.succeeded, "{}", removed.output);
}

/// A volume that arrives after the watcher started is asked about too.
#[test]
fn a_volume_that_arrives_later_is_asked_about() {
    let _serial = serial();
    let (tx, rx) = mpsc::channel();
    let _watching = Watching::with(move |request: UnmountRequest| {
        let _ = tx.send(request);
    });
    let disk = Disk::single();

    let removal = disk.remove_in_background();
    let request = loop {
        let request = rx
            .recv_timeout(PATIENCE)
            .expect("the removal is asked about");
        if request.mount_point() == disk.mount() {
            break request;
        }
    };
    assert_eq!(request.allow(), Answered::InTime);
    let removed = removal.join().unwrap();
    assert!(removed.succeeded, "{}", removed.output);
}

/// Removing a disk of two volumes is two requests, one for each.
#[test]
fn a_two_volume_removal_is_two_requests() {
    let _serial = serial();
    let disk = Disk::with_volumes(2);
    let (tx, rx) = mpsc::channel();
    let _watching = Watching::with(move |request: UnmountRequest| {
        let _ = tx.send(request.mount_point().to_owned());
    });

    let removed = disk.remove();
    assert!(removed.succeeded, "{}", removed.output);

    let mut asked: Vec<_> = rx.try_iter().filter(|m| disk.mounts.contains(m)).collect();
    asked.sort();
    let mut mounts = disk.mounts.clone();
    mounts.sort();
    assert_eq!(asked, mounts);
}

/// A real watcher is awaited inside an async runtime, and Windows's call
/// wakes the waiting task.
#[test]
fn a_watcher_is_awaited_in_an_async_runtime() {
    let _serial = serial();
    let disk = Disk::single();
    let watcher = VolumeWatcher::start().expect("a watcher starts");

    let removal = disk.remove_in_background();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let answered = runtime.block_on(async {
        loop {
            let request = watcher.recv().await.expect("the watcher runs");
            if request.mount_point() == disk.mount() {
                return request.allow();
            }
        }
    });
    assert_eq!(answered, Answered::InTime);
    assert!(removal.join().unwrap().succeeded);
}

/// Two watchers in one process are each asked, both before either answers.
#[test]
fn two_watchers_in_one_process_are_each_asked() {
    let _serial = serial();
    let disk = Disk::single();
    let (_first, first_rx) = watch(&disk.mounts);
    let (_second, second_rx) = watch(&disk.mounts);

    let removal = disk.remove_in_background();
    let first = first_rx.recv_timeout(PATIENCE).expect("the first is asked");
    let second = second_rx
        .recv_timeout(PATIENCE)
        .expect("the second is asked");
    assert_eq!(first.allow(), Answered::InTime);
    assert_eq!(second.allow(), Answered::InTime);
    assert!(removal.join().unwrap().succeeded);
}

/// The environment variable that makes [`child_watcher`] watch, naming the
/// mount point it waits to be asked about.
const CHILD_MOUNT: &str = "LAST_CALL_TEST_CHILD_MOUNT";

/// A watcher in another process is asked too. The other process is this
/// test binary again, running [`child_watcher`].
#[test]
fn a_watcher_in_another_process_is_asked_too() {
    let _serial = serial();
    let disk = Disk::single();
    let (_watching, rx) = watch(&disk.mounts);

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_watcher",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_MOUNT, disk.mount())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the child");
    let (lines_tx, lines) = mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            // The test runner may print `test child_watcher ... ` first, on
            // the same line.
            if let Some((_, said)) = line.split_once("last-call-child: ") {
                let _ = lines_tx.send(said.to_owned());
            }
        }
    });
    assert_eq!(lines.recv_timeout(PATIENCE).as_deref(), Ok("ready"));

    let removal = disk.remove_in_background();
    let request = rx.recv_timeout(PATIENCE).expect("this process is asked");
    let expected = format!("asked {}", disk.mount().display());
    assert_eq!(
        lines.recv_timeout(PATIENCE).as_deref(),
        Ok(expected.as_str())
    );
    drop(request);
    assert!(removal.join().unwrap().succeeded);
    assert!(child.wait().unwrap().success());
}

/// The other process of the test above. Ignored, so it runs only when that
/// test starts it.
#[test]
#[ignore = "run by a_watcher_in_another_process_is_asked_too"]
fn child_watcher() {
    let Some(mount) = std::env::var_os(CHILD_MOUNT) else {
        return;
    };
    let (_watching, rx) = watch(&[mount.into()]);
    println!("last-call-child: ready");
    let request = rx.recv_timeout(PATIENCE).expect("the child is asked");
    println!("last-call-child: asked {}", request.mount_point().display());
}

/// A request taken but kept unanswered is let go at the deadline, and a
/// later `allow` says so.
#[test]
fn a_kept_request_is_let_go_at_the_deadline() {
    let _serial = serial();
    let disk = Disk::single();
    let (_watching, rx) = watch(&disk.mounts);

    let removal = disk.remove_in_background();
    let request = rx
        .recv_timeout(PATIENCE)
        .expect("the removal is asked about");
    let asked = Instant::now();
    let removed = removal.join().unwrap();

    assert!(removed.succeeded, "{}", removed.output);
    assert!(removed.at - asked >= DEADLINE - SLACK);
    assert_eq!(request.allow(), Answered::Late);
}

/// A request nobody takes is let go at the deadline, and withdrawn: nothing
/// takes it after.
#[test]
fn a_request_nobody_takes_is_withdrawn_at_the_deadline() {
    let _serial = serial();
    let disk = Disk::single();
    let watcher = Arc::new(VolumeWatcher::start().expect("a watcher starts"));

    let started = Instant::now();
    let removed = disk.remove();
    assert!(removed.succeeded, "{}", removed.output);
    assert!(removed.at - started >= DEADLINE - SLACK);

    let (taken_tx, taken) = mpsc::channel();
    thread::spawn({
        let watcher = Arc::clone(&watcher);
        move || {
            let request = watcher.blocking_recv();
            let _ = taken_tx.send(request.map(|r| r.mount_point().to_owned()));
        }
    });
    assert!(
        taken.recv_timeout(Duration::from_millis(500)).is_err(),
        "a request was left to take"
    );
    watcher.stop();
    assert_eq!(taken.recv_timeout(PATIENCE), Ok(None));
}

/// However a request is answered, a removal nothing holds back goes ahead.
/// The deadline's answers are the two tests' above.
#[test]
fn every_answer_lets_the_removal_go_ahead() {
    let _serial = serial();
    type Answer = fn(UnmountRequest);
    let answers: [(&str, Answer); 2] = [
        ("allowed", |request| {
            request.allow();
        }),
        ("dropped", drop),
    ];
    for (how, answer) in answers {
        let disk = Disk::single();
        let (_watching, rx) = watch(&disk.mounts);
        let removal = disk.remove_in_background();
        answer(
            rx.recv_timeout(PATIENCE)
                .expect("the removal is asked about"),
        );
        let removed = removal.join().unwrap();
        assert!(removed.succeeded, "{how}: {}", removed.output);
        assert!(removed.gone, "{how}: {}", removed.output);
    }
}

/// Stopping a watcher returns at once, leaves a request already taken with
/// whoever holds it, and ends the asking.
#[test]
fn stopping_returns_at_once_and_leaves_a_taken_request_with_its_holder() {
    let _serial = serial();
    let first = Disk::single();
    let second = Disk::single();
    let (watching, rx) = watch(&[first.mounts.clone(), second.mounts.clone()].concat());

    let removal = first.remove_in_background();
    let request = rx
        .recv_timeout(PATIENCE)
        .expect("the removal is asked about");
    let (allowed_tx, allowed) = mpsc::channel();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        let _ = allowed_tx.send(request.allow());
    });
    let stopping = Instant::now();
    watching.stop();
    assert!(
        stopping.elapsed() < Duration::from_millis(100),
        "the stop waited {:?}",
        stopping.elapsed()
    );
    assert_eq!(allowed.recv().unwrap(), Answered::InTime);
    assert!(removal.join().unwrap().succeeded);

    // The thread taking requests saw the end of them, and dropped its
    // sender; the next removal reaches no one.
    assert_eq!(
        rx.recv_timeout(PATIENCE).unwrap_err(),
        mpsc::RecvTimeoutError::Disconnected
    );
    assert!(second.remove().succeeded);
}
