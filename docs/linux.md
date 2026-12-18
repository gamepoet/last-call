# What Linux does, read from the sources

Why Linux has no watcher: `VolumeWatcher::start` returns
`StartError::Unsupported` there. Nothing here was measured; it was read from
the sources on 2026-12-18. Measure it before building on it (see the end), and
record what you measure here, beside what was read.

## Sources read

- gvfs, at commit `32c17da9d688` (2026-12-17):
  `monitor/udisks2/gvfsudisks2mount.c`,
  `monitor/proxy/gvfsproxyvolumemonitordaemon.c` and
  `monitor/proxy/dbus-interfaces.xml`.
- KDE's Solid, at commit `aa99f92b6ad3` (2026-12-15):
  `src/solid/devices/backends/udisks2/udisksstorageaccess.cpp` and
  `src/solid/devices/ifaces/device.cpp`.

## Nothing asks

Nothing on Linux waits for a program's answer before it unmounts.

- **The kernel** neither asks nor tells. `umount` fails with "target is busy"
  while a file is open, or detaches the volume at once with `-l`.
- **udisks**, which desktops ask to mount and unmount, calls `umount` and
  tells no one first.
- So `umount`, `udisksctl unmount`, and every unmount on a system without a
  desktop session, are never announced.

## Desktops announce, then unmount at once

- **gvfs** (GNOME, and the desktops on GIO: Xfce, Cinnamon, MATE, Budgie).
  An unmount through its volume monitor emits GIO's `mount-pre-unmount`,
  which the monitor's daemon sends on the session bus as `MountPreUnmount` on
  `org.gtk.Private.RemoteVolumeMonitor`, then calls udisks without waiting.
  If the volume is busy and the unmount came with a mount operation, as from
  Files, it lists the processes holding the volume ("Volume is busy") and
  retries every 2 seconds while that dialog is open. So a program that lets
  go when told should see the unmount go through on a retry. The D-Bus
  interface is named private; GIO's signal is the stable form, but needs
  GIO, a C library.
- **Solid** (KDE). A teardown sends `teardownRequested` on
  `org.kde.Solid.Device` on the session bus, then unmounts at once. No retry
  was found: letting go when told helps only the user's next try.

## To do

Measure whether listening is worth building:

- In a Linux virtual machine with GNOME, then with KDE, have a prototype
  listen for the announcement and let go of a file held open on a USB stick
  or loop device.
- Record, for an eject from Files or Dolphin: whether the announcement
  arrives before the unmount, whether the unmount then succeeds, after how
  long, and whether the user saw "Volume is busy" first.
- Check what `gio mount -u`, `udisksctl unmount` and an eject from the
  desktop's own panel or tray announce.

If letting go turns a busy eject into one that succeeds, plan a Linux
watcher; it needs a D-Bus client, a change to the public docs, and tests with
a desktop session. If not, record that here and keep Linux unsupported.
