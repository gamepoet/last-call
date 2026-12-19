# Changelog

## 0.1.0 - 2026-12-19

The first release.

- **`VolumeWatcher`** asks to be told before a volume is unmounted. Take its
  requests with `recv().await` on any async runtime, or with
  `blocking_recv()` on a thread of your own. `stop()`, or dropping the
  watcher, ends the asking at once.
- **`UnmountRequest`** names the volume's mount point. Close what you hold on
  the volume, then call `allow()`, which lets the unmount go ahead and returns
  `Answered::InTime` or `Answered::Late`. Dropping a request allows it too, and
  one still unanswered after 8 seconds is allowed for you. No answer refuses
  an unmount.
- **macOS** asks before every unmount of a mounted volume, forced ones
  included.
- **Windows** asks only before a drive is removed, as by Safely Remove
  Hardware, and not before an unmount that leaves the drive in place, such as
  Explorer's Eject on most USB sticks.
- **Every other system** compiles, and `VolumeWatcher::start` returns
  `StartError::Unsupported`.
- **The `testing` feature** makes requests and watchers that no system feeds,
  to test your own code with on any system.

Needs Rust 1.85 or newer.
