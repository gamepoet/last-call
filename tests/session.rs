//! Tests on a real Disk Arbitration session, with disk images.
//!
//! Each test holds [`serial`] while it runs: Disk Arbitration asks about one
//! unmount at a time across the whole system. Timings allow for another
//! process on the Mac not answering, which holds any unmount back for up to
//! Disk Arbitration's limit, 10 to 11 s.

#![cfg(target_os = "macos")]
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
use support::{Image, PATIENCE, Watching, is_mounted, serial, watch};

/// The crate's deadline on macOS.
const DEADLINE: Duration = Duration::from_secs(8);

/// How much sooner than the deadline an unmount may seem to go ahead, as
/// the test measures it: the request reaches the watcher a little before
/// the test's own thread sees it.
const SLACK: Duration = Duration::from_millis(100);

#[test]
fn a_request_names_the_images_mount_point() {
    let _serial = serial();
    let image = Image::single();
    let (_watching, rx) = watch(&image.mounts);

    let eject = image.eject_in_background();
    let request = rx.recv_timeout(PATIENCE).expect("the eject is asked about");
    assert_eq!(request.mount_point(), image.mount());
    assert_eq!(request.allow(), Answered::InTime);

    let ejected = eject.join().unwrap();
    assert!(ejected.succeeded, "{}", ejected.output);
    assert!(!is_mounted(image.mount()));
}

#[test]
fn a_file_held_open_is_closed_then_allowed_and_the_unmount_succeeds() {
    let _serial = serial();
    let image = Image::single();
    let file = File::create(image.mount().join("held")).unwrap();
    let (_watching, rx) = watch(&image.mounts);

    let eject = image.eject_in_background();
    let request = rx.recv_timeout(PATIENCE).expect("the eject is asked about");
    drop(file);
    assert_eq!(request.allow(), Answered::InTime);

    let ejected = eject.join().unwrap();
    assert!(ejected.succeeded, "{}", ejected.output);
    assert!(!is_mounted(image.mount()));
}

#[test]
fn a_file_held_past_the_deadline_refuses_the_unmount_busy() {
    let _serial = serial();
    let image = Image::single();
    let file = File::create(image.mount().join("held")).unwrap();
    let (_watching, rx) = watch(&image.mounts);

    let eject = image.eject_in_background();
    let request = rx.recv_timeout(PATIENCE).expect("the eject is asked about");
    let asked = Instant::now();
    let ejected = eject.join().unwrap();

    assert!(
        !ejected.succeeded,
        "the unmount went ahead with a file open: {}",
        ejected.output
    );
    // The kernel refuses the unmount busy, and Disk Arbitration names the
    // process holding the file, this one, as the dissenter. (The crate's
    // answer is never a dissent: its log shows the unmount failing, not an
    // approval refused.)
    let holder = format!("dissented by PID {} ", std::process::id());
    assert!(
        ejected.output.contains(&holder),
        "refused for another reason: {}",
        ejected.output
    );
    assert!(ejected.at - asked >= DEADLINE - SLACK);
    assert_eq!(request.allow(), Answered::Late);
    assert!(is_mounted(image.mount()));
    drop(file);
}

/// A whole-disk eject of three volumes is three requests, one for each
/// volume.
#[test]
fn a_three_volume_eject_is_three_requests() {
    let _serial = serial();
    let image = Image::with_volumes(3);
    let (tx, rx) = mpsc::channel();
    let _watching = Watching::with(move |request: UnmountRequest| {
        let _ = tx.send(request.mount_point().to_owned());
    });

    let ejected = image.eject();
    assert!(ejected.succeeded, "{}", ejected.output);

    let mut asked: Vec<_> = rx.try_iter().filter(|m| image.mounts.contains(m)).collect();
    asked.sort();
    let mut mounts = image.mounts.clone();
    mounts.sort();
    assert_eq!(asked, mounts);
}

/// Requests arrive one at a time: the next volume is asked about only once
/// the request before it is answered.
#[test]
fn requests_arrive_one_at_a_time() {
    let _serial = serial();
    let image = Image::with_volumes(3);
    let (_watching, rx) = watch(&image.mounts);

    let eject = image.eject_in_background();
    let mut asked = Vec::new();
    for _ in 0..3 {
        let request = rx.recv_timeout(PATIENCE).expect("a volume is asked about");
        thread::sleep(Duration::from_millis(500));
        assert!(
            rx.try_recv().is_err(),
            "another request came while {:?} was unanswered",
            request.mount_point()
        );
        asked.push(request.mount_point().to_owned());
        assert_eq!(request.allow(), Answered::InTime);
    }
    assert!(eject.join().unwrap().succeeded);
    asked.sort();
    let mut mounts = image.mounts.clone();
    mounts.sort();
    assert_eq!(asked, mounts);
}

/// A real watcher is awaited inside an async runtime, and its thread wakes
/// the waiting task.
#[test]
fn a_watcher_is_awaited_in_an_async_runtime() {
    let _serial = serial();
    let image = Image::single();
    let watcher = VolumeWatcher::start().expect("a watcher starts");

    let eject = image.eject_in_background();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let answered = runtime.block_on(async {
        loop {
            let request = watcher.recv().await.expect("the watcher runs");
            if request.mount_point() == image.mount() {
                return request.allow();
            }
        }
    });
    assert_eq!(answered, Answered::InTime);
    assert!(eject.join().unwrap().succeeded);
}

/// Two watchers in one process are each asked.
#[test]
fn two_watchers_in_one_process_are_each_asked() {
    let _serial = serial();
    let image = Image::single();
    let (_first, first_rx) = watch(&image.mounts);
    let (_second, second_rx) = watch(&image.mounts);

    let eject = image.eject_in_background();
    // Both are asked before either answers: each has its own thread.
    let first = first_rx.recv_timeout(PATIENCE).expect("the first is asked");
    let second = second_rx
        .recv_timeout(PATIENCE)
        .expect("the second is asked");
    assert_eq!(first.allow(), Answered::InTime);
    assert_eq!(second.allow(), Answered::InTime);
    assert!(eject.join().unwrap().succeeded);
}

/// The environment variable that makes [`child_watcher`] watch, naming the
/// mount point it waits to be asked about.
const CHILD_MOUNT: &str = "LAST_CALL_TEST_CHILD_MOUNT";

/// A watcher in another process is asked too. The other process is this
/// test binary again, running [`child_watcher`].
#[test]
fn a_watcher_in_another_process_is_asked_too() {
    let _serial = serial();
    let image = Image::single();
    let (_watching, rx) = watch(&image.mounts);

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_watcher",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_MOUNT, image.mount())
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

    let eject = image.eject_in_background();
    let request = rx.recv_timeout(PATIENCE).expect("this process is asked");
    let expected = format!("asked {}", image.mount().display());
    assert_eq!(
        lines.recv_timeout(PATIENCE).as_deref(),
        Ok(expected.as_str())
    );
    drop(request);
    assert!(eject.join().unwrap().succeeded);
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

/// A request taken but kept unanswered is let go at the deadline, 8 s on
/// macOS, and a later `allow` says so.
#[test]
fn a_kept_request_is_let_go_at_the_deadline() {
    let _serial = serial();
    let image = Image::single();
    let (_watching, rx) = watch(&image.mounts);

    let eject = image.eject_in_background();
    let request = rx.recv_timeout(PATIENCE).expect("the eject is asked about");
    let asked = Instant::now();
    let ejected = eject.join().unwrap();

    assert!(ejected.succeeded, "{}", ejected.output);
    assert!(ejected.at - asked >= DEADLINE - SLACK);
    assert_eq!(request.allow(), Answered::Late);
}

/// A request nobody takes is let go at the deadline, and withdrawn: nothing
/// takes it after.
#[test]
fn a_request_nobody_takes_is_withdrawn_at_the_deadline() {
    let _serial = serial();
    let image = Image::single();
    let watcher = Arc::new(VolumeWatcher::start().expect("a watcher starts"));

    let started = Instant::now();
    let ejected = image.eject();
    assert!(ejected.succeeded, "{}", ejected.output);
    assert!(ejected.at - started >= DEADLINE - SLACK);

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

/// However a request is answered, an unmount nothing holds back goes ahead.
/// The deadline's answers are the two tests' above.
#[test]
fn every_answer_lets_the_unmount_go_ahead() {
    let _serial = serial();
    type Answer = fn(UnmountRequest);
    let answers: [(&str, Answer); 2] = [
        ("allowed", |request| {
            request.allow();
        }),
        ("dropped", drop),
    ];
    for (how, answer) in answers {
        let image = Image::single();
        let (_watching, rx) = watch(&image.mounts);
        let eject = image.eject_in_background();
        answer(rx.recv_timeout(PATIENCE).expect("the eject is asked about"));
        let ejected = eject.join().unwrap();
        assert!(ejected.succeeded, "{how}: {}", ejected.output);
        assert!(!is_mounted(image.mount()), "{how}");
    }
}

/// Stopping a watcher returns at once, leaves a request already taken with
/// whoever holds it, and ends the asking.
#[test]
fn stopping_returns_at_once_and_leaves_a_taken_request_with_its_holder() {
    let _serial = serial();
    let first = Image::single();
    let second = Image::single();
    let (watching, rx) = watch(&[first.mounts.clone(), second.mounts.clone()].concat());

    let eject = first.eject_in_background();
    let request = rx.recv_timeout(PATIENCE).expect("the eject is asked about");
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
    assert!(eject.join().unwrap().succeeded);

    // The thread taking requests saw the end of them, and dropped its
    // sender; the next eject reaches no one.
    assert_eq!(
        rx.recv_timeout(PATIENCE).unwrap_err(),
        mpsc::RecvTimeoutError::Disconnected
    );
    assert!(second.eject().succeeded);
}

/// A watcher's thread ends on its own once stopped, even when stopped the
/// moment it has started. (Whether a stop can land before the run loop runs
/// is too narrow a race to hit from here; `docs/macos.md` records how the
/// stop was tested for it.)
#[test]
fn a_stopped_watchers_thread_ends_even_when_stopped_at_once() {
    let _serial = serial();
    let before = watcher_threads();
    for _ in 0..20 {
        VolumeWatcher::start().expect("a watcher starts").stop();
    }
    let waiting = Instant::now();
    loop {
        let running = watcher_threads();
        if running <= before {
            break;
        }
        assert!(
            waiting.elapsed() < Duration::from_secs(5),
            "{running} watcher threads still running, of {before} before"
        );
    }
}

/// This process's threads named `last-call`, as `sample` names them, which
/// takes it about a second. Only watchers' threads count: the system starts
/// threads of its own in a process that uses Disk Arbitration, and keeps
/// them.
fn watcher_threads() -> usize {
    let pid = std::process::id().to_string();
    let output = Command::new("/usr/bin/sample")
        .args([pid.as_str(), "1"])
        .output()
        .expect("run sample");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains(": last-call"))
        .count()
}
