# What Disk Arbitration does, measured

What `src/macos.rs` and the deadline rest on. Each finding names when and
where it was measured. Add to this file when you measure something new; when a
later measurement disagrees, record both.

## How it was measured

On 2026-12-12, on macOS 27.0.1 (26A434), Apple silicon, with a throwaway C
program that registered Disk Arbitration sessions for unmount approval
(`DARegisterDiskUnmountApprovalCallback`), logged each callback with its time,
session, thread, disk and volume path, held its answer for a set time, and
watched each volume's path disappear through a separate session. Disk images
were made with `hdiutil create` and attached with `hdiutil attach`, mostly
`-nobrowse`. `diskarbitrationd`'s own log was read beside each run with
`log show --predicate 'process == "diskarbitrationd"'`. The program asked
through dispatch queues; the crate asks through a run loop on a thread of its
own, and its tests on a real session (`tests/session.rs`) hold the findings
below for it.

The Mac's lid was closed, and runs during which it slept (`pmset -g log`) gave
meaningless timings; they were discarded and repeated under `caffeinate -s`.

## Who is asked

- **Every registered session is asked about every unmount**, whoever started
  it: `diskutil eject`, `diskutil unmount`, `diskutil unmountDisk`,
  `hdiutil detach`, and an eject Finder made (through AppleScript, `tell
  application "Finder" to eject disk`, confirmed by Finder's own log).
- **The asking process may be any kind**: one started from a terminal, one
  launchd started (`launchctl submit`), and an app bundle opened with `open`
  were each asked.
- **Several sessions in one process are each asked**, at the same moment,
  when each has its own dispatch queue. Sharing one serial queue, the second
  was asked only after the first answered, losing that much of its wait. Two
  processes were each asked at the same moment.
- **Forced unmounts ask and wait too.** `diskutil unmountDisk force` and
  `diskutil unmount force` waited for a 3 s answer, and for a session that did
  not answer, the full limit. `hdiutil detach -force` asked and waited.
- **Only mounted volumes are asked about.** No request came for a whole disk,
  an unmounted EFI partition, or an APFS container. No request ever came
  without a volume path.

## In what order

- **A disk with several volumes is asked about one volume at a time.** Disk
  Arbitration asks about a volume, waits for its answers, unmounts it, and
  only then asks about the next. Seen with three partitions of one disk, and
  with three volumes of one APFS container. Each request has a wait of its
  own, so answers held to the deadline add up: three held 3 s each made a
  9.6 s eject.
- **Two disks ejected at once are asked about one at a time too.** The second
  disk's volume was asked about 0.16 s after the first was unmounted. No
  request was ever seen waiting behind another in a session.

## How long it waits

- **10 to 11 s**, from asking to going ahead, for a session that does not
  answer (`diskarbitrationd` logs it "not responding"). Measured from 10.21 s
  to 10.65 s; the 10.21 s came on 2026-12-12 in the test suite, and failed a
  test that had assumed at least 10.4 s. Apple's source,
  `diskarbitrationd/DAQueue.c`, has `__kDAResponseTimerLimit` (10 s) plus
  `__kDAResponseTimerGrace` (1 s). The same for a forced unmount.
- **Other processes stall unmounts.** Three times, unprompted, two sessions
  belonging to other processes on the Mac did not answer, and the unmount
  waited 10.65 s although every probe had answered within 1.2 s. Their names
  are `<private>` in the log. Per Apple's source a session marked not
  responding is skipped until it next takes its callbacks, and the next
  ejects went ahead in 0.3 s. The same 10.6 s delay was seen at a real USB
  drive's eject on 2026-11-26. It is not this crate's to prevent; tests that
  time an unmount allow for it.

## How a refusal reads

A volume with a file held open, its request let go at the deadline, fails to
unmount, and `diskutil` reports the holder: "Unmount was dissented by PID
_n_ (_path_)". `diskarbitrationd` logs the unmount itself failing ("unmounted
disk, … failure", after it looks for busy vnodes), not an approval refused.

An eject can fail after every unmount succeeded. On 2026-12-19, on GitHub's
`macos-15` and `macos-26-intel` runners, `diskutil eject` of a disk image
sometimes unmounted each volume, its requests allowed in time, and then
reported only "Volume failed to eject". `diskarbitrationd` logged "unable to
eject /dev/disk5 (status code 0x00000010)", busy, and `lsof`, run as root
just after, found `storagekitd`, which does the eject for `diskutil`, with
the disk's raw device `/dev/rdisk5` open. A forced `hdiutil detach` a moment
later failed the same way, and retrying `diskutil eject` three times over
4 s failed each time. Not seen on the Mac above. Nothing a watcher answers is
involved: the tests count such an eject as one that went ahead, when `lsof`
finds `storagekitd` holding the disk.

## What a watcher costs

On 2026-12-12, on the same Mac, a release build started 0, 1, 10 and 100
watchers, idled 3 s, and read its `phys_footprint` with `footprint`:
1,776 KB, 1,904 KB, 2,353 KB and 4,865 KB, with one thread more per watcher.
The first watcher's 130 KB is mostly the framework loading; each after it
costs about 30 KB and a thread asleep in its run loop. Dropping took 6 ms a
watcher, most of it the 5 ms the stop loop then slept between checks. Since
a stop no longer waits for the thread, dropping 1, 10 and 100 watchers took
9 µs, 96 µs and 348 µs (measured the same day).

A dispatch queue per watcher would hold no thread while idle, but would
block one of the system's for the whole wait whenever a request is in
flight; for one watcher a program, the thread's 30 KB was judged the
simpler cost.

## Stopping a run loop from another thread

On 2026-12-12, a scratch program gave a thread a run loop with one source,
called `CFRunLoopStop` on it from another thread, and only then let the
thread run it for up to 2 s. In three trials of three, the run timed out
after 2 s: a stop that lands before a run loop runs is lost. Signalling a
run loop source instead (`CFRunLoopSourceSignal`, then `CFRunLoopWakeUp`),
whose `perform` stops the run loop it runs in, stopped the same run within
55 µs in three trials of three, though the signal came first. The watcher
is stopped that way.

The window in which a watcher's stop could land early, between its thread
saying it is ready and its run loop starting, is too short to hit by
starting and stopping watchers: 200 a run, stopped with a bare
`CFRunLoopStop`, lost none in four runs. A process that uses Disk
Arbitration also keeps an idle thread from the system's dispatch pool once
the framework has loaded; counting all of a process's threads mistook it
for a watcher's thread that had not ended, so the tests count only threads
named `last-call`.

## Tools

On macOS 27, `hdiutil attach` and `hdiutil detach` print a deprecation
warning naming `diskutil image attach` and `diskutil eject`. Both still work,
and are what the tests use, since every macOS CI runs on has them.

## Not established

- **macOS 13.** Not available here, nor on GitHub's runners (macOS 15 and 26
  only). `cargo run --example watch` on such a Mac, with an eject from
  Finder and one from `diskutil`, would show whether it asks.
- **Finder's Force Eject button.** It appears only after an eject has failed,
  in a dialog; it was not pressed. `diskutil`'s forced unmounts ask.
- **Sleep.** If the Mac sleeps while a request waits, whether Disk
  Arbitration's limit and the crate's 8 s count the sleep alike is unknown.
- **Which processes stalled** the unmounts above.
