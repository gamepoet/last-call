# last-call

Get out of the way when the system asks to unmount a volume.

A program reading a USB drive or a disk image holds files open on it. When
someone ejects that drive, the eject fails because the disk is in use, and the
only remedies are to quit the program or to force the eject. But some systems
ask the programs running on them before they unmount a volume, and wait
briefly for each answer. A program that answers can close what it holds
first, so the eject succeeds.

`last-call` answers that question for a Rust program. A `VolumeWatcher` asks
to be told before any volume is unmounted. Your code takes each question from
it as an `UnmountRequest`, lets go of the volume, then allows the request.

- **Safe.** The system's calls are wrapped behind a safe API, so your code
  needs no `unsafe` of its own.
- **Never in the way.** Every answer lets the unmount go ahead: the crate has
  no way to refuse one. A request nobody takes, or nobody answers, is allowed
  at its deadline.
- **Any runtime, or none.** Take requests with `recv().await` on any async
  runtime, or with `blocking_recv()` on a thread of your own.
- **One request per volume.** An eject of a disk with three volumes is three
  requests, each naming its volume's mount point.
- **Testable.** The `testing` feature makes requests and watchers no system
  feeds, so you can test the code that takes and answers them.

## What it looks like

The [`watch`](examples/watch.rs) example prints each volume it is asked about
and lets it go. Here it is on a Mac while a disk image with three volumes is
ejected:

```text
$ cargo run --example watch
watching; eject a volume to see it asked about, Ctrl-C to stop
asked about /Volumes/LCB: allowed, InTime
asked about /Volumes/LCC: allowed, InTime
asked about /Volumes/LCA: allowed, InTime
```

## Installation

```sh
cargo add last-call
```

To test your code with requests of your own, also add it as a dev-dependency
with the `testing` feature:

```sh
cargo add --dev last-call --features testing
```

### Requirements

- Rust 1.85 or newer.
- A system that asks before it unmounts: today, macOS and Windows.
  Everywhere else the crate compiles and `VolumeWatcher::start` returns
  `StartError::Unsupported`, so a program that runs on several systems needs
  no conditional code of its own.

## Usage

Start one watcher, and take its requests for as long as you want to be
asked: with `recv().await` in async code, on any runtime, or with
`blocking_recv()` on a thread of your own. Whatever holds the volume open
lets go, then allows the request.

```rust,no_run
use last_call::{Answered, StartError, VolumeWatcher};

fn main() -> Result<(), StartError> {
    // Asked before every unmount, until it is stopped or dropped.
    let watcher = VolumeWatcher::start()?;

    while let Some(request) = watcher.blocking_recv() {
        // Close whatever is open under request.mount_point(), then:
        match request.allow() {
            Answered::InTime => { /* the unmount goes ahead without meeting us */ }
            Answered::Late => { /* it went ahead first, and may have failed busy */ }
        }
    }
    Ok(())
}
```

Each request waits on the watcher until it is taken, and the unmount waits
with it, so take requests promptly. A request is answered exactly once: by
`allow`, by being dropped, or at its deadline, whichever comes first. The
deadline is the crate's own, counted from when the request reaches the
watcher; a request nobody has taken by then is withdrawn and allowed. A
request your program does not care about can simply be dropped, which allows
it at once.

`stop()`, or dropping the watcher, stops the asking at once. A request not
yet taken is allowed, one already taken stays with whoever holds it, and
every waiting `recv` returns `None`.

The [documentation](https://docs.rs/last-call) has an example with Tokio, and
says what a watcher is asked about and how it stops.

### Testing

`testing::request` makes a request no system asked, for code that answers
one:

```rust
use last_call::Answered;

let (request, probe) = last_call::testing::request("/Volumes/Backup");

// Feed `request` to the code under test; here it is allowed directly.
assert_eq!(request.allow(), Answered::InTime);
assert_eq!(probe.answered(), Some(Answered::InTime));

// `expire` answers a request as its deadline would.
let (request, probe) = last_call::testing::request("/Volumes/Backup");
probe.expire();
assert_eq!(request.allow(), Answered::Late);
```

`testing::watcher` makes a watcher no system feeds, for code that takes
requests from one:

```rust
use last_call::Answered;

let (watcher, feed) = last_call::testing::watcher();
let probe = feed.send("/Volumes/Backup");

// Hand `watcher` to the code under test; here its request is taken directly.
let request = watcher.blocking_recv().unwrap();
assert_eq!(request.allow(), Answered::InTime);
assert_eq!(probe.answered(), Some(Answered::InTime));

// Dropping the feed stops the watcher.
drop(feed);
assert!(watcher.blocking_recv().is_none());
```

## On macOS

- **Every unmount of a mounted volume is asked about**: an eject from Finder
  or `diskutil`, a forced unmount, a disk image's detach.
- **The deadline is 8 seconds**, from when a request reaches the watcher.
  macOS waits 10 to 11 seconds for an answer; the crate answers before then,
  so your program is never treated as unresponsive.
- **A disk with several volumes is asked about one volume at a time**, each
  once the one before it is unmounted, so each request has the full deadline.
- **Another program can hold an eject back.** A program on the Mac that does
  not answer delays any unmount by 10 to 11 seconds, whatever yours does.
- **A file still open at the deadline fails the eject**, and macOS names your
  process as the one that refused it, though the crate allowed the request:
  `diskutil` reports "Unmount was dissented by PID …" with your program's
  path.

## On Windows

- **Only a drive's removal is asked about**: Safely Remove Hardware, or a
  program asking Windows to remove the drive. An unmount that leaves the
  drive in place goes ahead without asking: Explorer's Eject on a drive with
  removable media, as most USB sticks are, a dismount, a volume lock, a
  virtual disk's detach. So does pulling the drive out.
- **The deadline is 8 seconds**, from when a request reaches the watcher.
  Windows waits about 65 seconds for an answer.
- **On NTFS, answer within a few seconds.** Windows was seen to refuse an
  NTFS volume's removal when the answer took 5 seconds or more, as if a file
  were still open, however it was answered.
- **A file still open at the deadline fails the removal**, and Windows says
  "a program is still using it".

## On Linux

Nothing on Linux waits for an answer before it unmounts, so
`VolumeWatcher::start` returns `StartError::Unsupported`. GNOME and KDE
announce an unmount from their file managers, but start it without waiting.

## Authors and acknowledgements

Written by Ben Scott. Built on the [objc2](https://github.com/madsmtm/objc2)
project's bindings to Apple's frameworks, and Microsoft's
[windows-sys](https://github.com/microsoft/windows-rs) bindings to the Windows
API.

## Licence

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or
the [MIT licence](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution you submit for
inclusion in the work, as defined in the Apache-2.0 licence, is dual licensed
as above, without any additional terms or conditions.
