# What Windows does, measured

What `src/windows.rs` and its deadline rest on. Each finding names when and
where it was measured. Add to this file when you measure something new; when a
later measurement disagrees, record both.

## How it was measured

On 2026-12-14, on Windows 11 Pro 26H2 (build 26300), ARM64, in a UTM 5.0.9
virtual machine on an Apple silicon Mac, over SSH from an elevated
administrator's session. A throwaway Rust program opened a handle on every
volume, registered for its notifications (`CM_Register_Notification`, a
device-handle filter on a handle that reads and writes nothing), registered
for volumes' arrival, logged every notification with its time and thread,
and on a query-remove held its answer for a set time, then closed its handle
and allowed. Volumes were 64 MB NTFS virtual disks (VHDX) made with
`diskpart`, and a 128 GB Samsung FIT USB stick, FAT32, passed through to the
virtual machine by UTM. Windows on Intel, and drives that report themselves
fixed rather than removable, were not measured (see the end).

## Who is asked

Windows asks before it removes a device, and only then: the query-remove
(`CM_NOTIFY_ACTION_DEVICEQUERYREMOVE`) reaches every registration on a handle
to the device or one of its volumes.

- **Asked:** Safely Remove Hardware, on the USB stick; and a program's
  `CM_Query_And_Remove_SubTreeW` on a virtual disk's device, which is what
  the tests use.
- **Not asked, told after:** each of these went ahead without a query, and
  the registration saw only what had happened (volume lock, dismount, and on
  a removal, `REMOVECOMPLETE`):
  - Explorer's Eject on the USB stick. The stick reports removable media, so
    Eject ejects the medium and leaves the device: Windows then lists the
    disk as "No Media". It locked the volume first; the probe's open handle
    did not stop the lock.
  - Explorer's Eject on a virtual disk's volume, which detached the disk. Its
    lock failed, and the volume was dismounted anyway.
  - Detaching a virtual disk (`Dismount-DiskImage`): locked, dismounted and
    removed within 50 ms.
  - `mountvol X: /p`, `fsutil volume dismount X:`, and a program's
    `FSCTL_LOCK_VOLUME` and `FSCTL_DISMOUNT_VOLUME`: the volume was locked
    or dismounted, and mounted again on its next use.
  - Pulling the stick out (UTM's disconnect): `REMOVECOMPLETE`.
- **Refused at once:** `CM_Request_Device_EjectW` on a virtual disk, with
  `PNP_VetoIllegalDeviceRequest`: a virtual disk cannot be ejected.
- **The open handle keeps no one out.** Opened with no access and every
  sharing mode, it stopped no lock and no dismount.

A volume's device is not a child of its disk's (volumes hang off the volume
manager); Windows reaches them through the disk's removal relations.

## In what order

- **One removal at a time, across the whole system.** With two virtual disks
  removed at the same moment, Windows asked about the second only once the
  first's removal had ended, 1 ms after it was refused.
- **Every registration is asked at once.** Two registrations on one volume,
  in one process, were asked within 2 ms of each other, on different threads,
  and held their answers in parallel.
- **On threads of Windows's own pool**, whose ids vary from call to call. A
  registration's next notification waits for its callback in hand to return:
  the failure that followed a 180 s hold reached it only then.

## How long it waits

- **About 65 s.** With the answer held 180 s, Windows gave up on the virtual
  disk after 65.27 s and 65.32 s, and refused the removal with
  `PNP_VetoOutstandingOpen` on the volume, since the probe's handle was still
  open. On the USB stick, held 90 s, Safely Remove Hardware reported
  "Windows can't stop your 'Volume' device because a program is still using
  it. Close any programs that might be using the device, and then try again
  later." The volume stayed mounted and usable.
- **Nothing is shown while it waits.** Safely Remove Hardware gave no sign of
  progress during a 20 s hold, then its usual "safe to remove" notice.
- **On NTFS, an answer that takes seconds gets the removal refused.** On
  NTFS virtual disks left 30 s to settle, with the answer held 1, 2, 3, 5 and
  10 s, the removal went ahead 0.13 s, 4.0 s and 1.5 s after the first three
  answers, and was refused `PNP_VetoOutstandingOpen` 5.4 s and 5.3 s after the
  last two. Earlier, held 20 s, it went ahead 3.6 s after the answer once and
  was refused 5.3 s after it twice; held 5 s, refused twice on one volume,
  through 0.36 s after the answer on another. With no hold it never was.
  Something opens the volume while the answer is pending, and Windows waits
  about 5 s for it to let go. On exFAT, held 20 s, the removal went ahead 9 ms
  after the answer; on the FAT32 USB stick, 3 ms. Windows's log (below) named
  no program for these refusals. Whether real NTFS drives do the same was not
  measured; the tests use exFAT, so they test the crate and not this.

## How a refusal reads

`CM_Query_And_Remove_SubTreeW` returns `CR_REMOVE_VETOED` with a veto type
and the vetoing device, the volume:

- **A file open on the volume**: `PNP_VetoDevice` (6), on exFAT, the file
  system refusing.
- **A handle open on the volume itself**, as the probe's own, held past
  Windows's limit: `PNP_VetoOutstandingOpen` (5).

Windows logs each refusal in the System log, event 225 from
`Microsoft-Windows-Kernel-PnP`: "The application _path_ with process id _n_
stopped the removal or ejection for the device _disk_", with the process's
command line and the volumes affected. A file held open by a test named the
test's process, and also "System" (process 4).

## Not established

- **Drives that report themselves fixed**, as most USB hard drives and SSDs
  do. Explorer's Eject on those should remove the device, and so ask, unlike
  on a stick with removable media; not measured.
- **Windows on Intel**, and Windows 10.
- **What opens an NTFS volume** while an answer is pending, above, and
  whether it happens on real NTFS drives too. Sysinternals' `handle` would
  say.
