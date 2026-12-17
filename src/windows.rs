//! Windows's query-remove, and every `unsafe` block for Windows.
//!
//! Each block's `// SAFETY:` comment says what its arguments are and who owns
//! what comes back.
//!
//! Windows asks before it removes a device, as Safely Remove Hardware does,
//! and asks each program that has registered for notifications on a handle
//! to one of the device's volumes (`CM_Register_Notification`). The answer is
//! the callback's return; an open handle is itself a program using the
//! volume, so the callback closes it before it returns.
//!
//! Each watcher is a thread of its own, named `last-call`, which holds one
//! handle and one registration per volume. It registers for volumes as they
//! arrive, then lists those already there; reopens a volume's handle when a
//! removal fails; forgets a volume once it is removed; and when the watcher
//! is stopped, unregisters everything and ends. Windows calls [`on_volume`]
//! and [`on_arrival`] on threads of its own pool, several at once. Neither
//! registers or unregisters anything, since `CM_Unregister_Notification`
//! inside a callback deadlocks: they hand that work to the thread. No caller's
//! code runs on any of them: [`on_volume`] puts each request on the watcher's
//! inbox and waits for its answer.
//!
//! Traps, measured on Windows 11 26H2 (see `docs/windows.md` in the
//! repository):
//!
//! - **Only removing the device asks.** An unmount that leaves the device in
//!   place goes ahead without a word: Explorer's Eject on a drive with
//!   removable media, a dismount, a volume lock, a virtual disk's detach.
//!   So does pulling the drive out.
//! - **Windows waits about 65 s for an answer** (65.27 s and 65.32 s
//!   measured), then refuses the removal as in use. [`DEADLINE`] answers well
//!   before that.
//! - **A removal that fails leaves the volume mounted**, and the handle closed
//!   for it must be reopened: the registration stays valid.
//! - **Windows asks about one removal at a time**, across the whole system,
//!   but asks every registration on it at once, on threads of its own: a
//!   watcher that answers slowly holds up no other.

use std::collections::HashMap;
use std::ffi::{OsString, c_void};
use std::fmt;
use std::mem;
use std::os::windows::ffi::OsStringExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, ThreadId};
use std::time::Duration;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
    CM_Get_Device_Interface_ListW, CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL,
    CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED,
    CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE, CM_NOTIFY_ACTION_DEVICEREMOVEPENDING,
    CM_NOTIFY_EVENT_DATA, CM_NOTIFY_EVENT_DATA_0_0, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_0,
    CM_NOTIFY_FILTER_0_0, CM_NOTIFY_FILTER_0_1, CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
    CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE, CM_Register_Notification, CM_Unregister_Notification,
    CR_BUFFER_SMALL, CR_SUCCESS, HCMNOTIFICATION,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_MORE_DATA, ERROR_SUCCESS, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetVolumeNameForVolumeMountPointW, GetVolumePathNamesForVolumeNameW, OPEN_EXISTING,
};
use windows_sys::Win32::System::Ioctl::GUID_DEVINTERFACE_VOLUME;

use crate::inbox::Inbox;
use crate::{StartError, ask};

/// How long a request waits for its answer, from when it reaches the
/// watcher. Windows waits about 65 s from when it asks (65.27 s and 65.32 s
/// measured), so this is a choice, not a limit: the same as macOS's. Longer
/// would gain little, since Windows refuses an NTFS volume's removal once its
/// answer takes about 5 s, and would leave Safely Remove Hardware silent for
/// longer; shorter would cut short a slow answer on exFAT or FAT, which goes
/// through. To be revisited with measurements of real drives.
pub(crate) const DEADLINE: Duration = Duration::from_secs(8);

/// The thread's name, which a debugger or a crash report shows.
const THREAD_NAME: &str = "last-call";

/// A watching thread, and the way to tell it to stop. The thread outlives it
/// until every question in hand is answered.
pub(crate) struct Watcher {
    thread: ThreadId,
    work: Sender<Work>,
}

impl Watcher {
    /// Starts a thread that asks to be told before any volume is removed,
    /// and puts each request on `inbox`. Returns once every volume already
    /// there is watched.
    pub(crate) fn start(inbox: Arc<Inbox>) -> Result<Watcher, StartError> {
        let (work_tx, work_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name(THREAD_NAME.to_owned())
            .spawn({
                let work_tx = work_tx.clone();
                move || watch(inbox, work_tx, &work_rx, ready_tx)
            })
            .map_err(|_| StartError::Unavailable)?;
        match ready_rx.recv() {
            // The thread is left to finish on its own once told to stop.
            Ok(Ok(())) => Ok(Watcher {
                thread: thread.thread().id(),
                work: work_tx,
            }),
            // The thread could not watch, or died before it said: it has
            // released whatever it opened, or is about to.
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(mpsc::RecvError) => {
                let _ = thread.join();
                Err(StartError::Unavailable)
            }
        }
    }

    /// Tells the thread to stop, and returns at once. The thread unregisters
    /// everything, which waits for the questions in hand to be answered,
    /// then ends. Its inbox is stopped first, so those wait only for requests
    /// someone has already taken.
    pub(crate) fn stop(&self) {
        // A thread already ended has nothing left to stop.
        let _ = self.work.send(Work::Stop);
    }
}

impl fmt::Debug for Watcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Watcher")
            .field("thread", &self.thread)
            .finish_non_exhaustive()
    }
}

/// What the callbacks hand the thread, and the stop.
enum Work {
    /// A volume arrived: watch it, at this interface path.
    Watch(Vec<u16>),
    /// A removal failed: reopen this volume's handle.
    Reopen(u64),
    /// This volume is removed: unregister it and let it go.
    Forget(u64),
    /// The watcher is stopped.
    Stop,
}

/// What every callback reaches: the inbox, and the way to the thread.
struct Shared {
    inbox: Arc<Inbox>,
    work: Sender<Work>,
}

/// One watched volume: what [`on_volume`] reaches through its context
/// pointer. Boxed, so its address holds still while Windows keeps it.
struct Volume {
    id: u64,
    shared: Arc<Shared>,
    /// The volume's device interface path, NUL-terminated.
    interface: Vec<u16>,
    /// The handle its registration watches; `None` while closed for a
    /// removal.
    handle: Mutex<Option<Handle>>,
    /// Set by the callback as the volume is removed, before the thread hears.
    removed: AtomicBool,
}

impl Volume {
    /// Closes the handle, if it is open, so it keeps no removal back.
    fn close(&self) {
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(handle);
    }
}

/// A volume handle, closed when dropped.
struct Handle(HANDLE);

#[allow(unsafe_code)]
// SAFETY: A kernel handle is a value that names an object in the process's
// handle table, the same from every thread. The handle is only closed, once,
// by `Drop`; the registration that watches it reads it only when registered.
unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        #[allow(unsafe_code)]
        // SAFETY: `self.0` is a handle `open` returned and nothing else
        // closes: this is its only owner.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// A notification registration, unregistered when dropped.
///
/// Dropped only on the watching thread, never in a callback:
/// `CM_Unregister_Notification` waits for the registration's callbacks in
/// hand to return, and inside one would wait for itself.
struct Registration(HCMNOTIFICATION);

impl Drop for Registration {
    fn drop(&mut self) {
        #[allow(unsafe_code)]
        // SAFETY: `self.0` is a live registration from
        // `CM_Register_Notification`, unregistered only here, once. It waits
        // for the callbacks in hand to return, after which no callback reads
        // the registration's context again.
        unsafe {
            CM_Unregister_Notification(self.0);
        }
    }
}

/// A volume being watched. The registration comes first, so it is
/// unregistered before the volume it points to is dropped.
struct Watched {
    registration: Registration,
    volume: Box<Volume>,
}

/// Every volume the thread watches.
#[derive(Default)]
struct Volumes {
    next: u64,
    watched: HashMap<u64, Watched>,
    by_interface: HashMap<Vec<u16>, u64>,
}

impl Volumes {
    /// Opens a handle on the volume at `interface` and registers for its
    /// notifications, unless it is watched already. A volume that will not
    /// open, as one already going away, is not watched.
    fn watch(&mut self, shared: &Arc<Shared>, interface: Vec<u16>) {
        if let Some(id) = self.by_interface.get(&interface) {
            if self
                .watched
                .get(id)
                .is_some_and(|w| !w.volume.removed.load(Ordering::Acquire))
            {
                return;
            }
        }
        let Some(handle) = open(&interface) else {
            return;
        };
        self.next += 1;
        let id = self.next;
        let target = handle.0;
        let volume = Box::new(Volume {
            id,
            shared: Arc::clone(shared),
            interface: interface.clone(),
            handle: Mutex::new(Some(handle)),
            removed: AtomicBool::new(false),
        });
        let filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            Flags: 0,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
            Reserved: 0,
            u: CM_NOTIFY_FILTER_0 {
                DeviceHandle: CM_NOTIFY_FILTER_0_1 { hTarget: target },
            },
        };
        let context = ptr::from_ref::<Volume>(&volume).cast::<c_void>();
        let mut notify: HCMNOTIFICATION = ptr::null_mut();
        #[allow(unsafe_code)]
        // SAFETY: `filter` is a live device-handle filter, its size in
        // `cbSize`, naming `target`, an open handle the volume owns. Windows
        // copies the filter, so it need not outlive the call. `on_volume` has
        // the signature `PCM_NOTIFY_CALLBACK` names, and never unwinds.
        // `context` points to `volume`, whose box is kept, unmoved, in
        // `self.watched` until after the registration is dropped (see
        // `Watched`); dropped here instead if registering fails. `notify` is
        // written with the registration, which `Registration` owns.
        let result =
            unsafe { CM_Register_Notification(&filter, context, Some(on_volume), &mut notify) };
        if result != CR_SUCCESS {
            return;
        }
        let watched = Watched {
            registration: Registration(notify),
            volume,
        };
        self.by_interface.insert(interface, id);
        self.watched.insert(id, watched);
    }

    /// Reopens the volume's handle after a removal failed, so the next one is
    /// asked about too.
    fn reopen(&mut self, id: u64) {
        let Some(watched) = self.watched.get(&id) else {
            return;
        };
        let volume = &watched.volume;
        let mut handle = volume.handle.lock().unwrap_or_else(PoisonError::into_inner);
        if handle.is_none() && !volume.removed.load(Ordering::Acquire) {
            *handle = open(&volume.interface);
        }
    }

    /// Unregisters a removed volume, closes its handle and lets it go.
    fn forget(&mut self, id: u64) {
        let Some(watched) = self.watched.remove(&id) else {
            return;
        };
        if self.by_interface.get(&watched.volume.interface) == Some(&id) {
            self.by_interface.remove(&watched.volume.interface);
        }
        // Unregistering waits for the volume's callbacks in hand; only then
        // can the volume they point to go.
        drop(watched.registration);
        drop(watched.volume);
    }
}

/// The watching thread: registers for arrivals, watches every volume there,
/// says whether that worked, does what the callbacks hand it until told to
/// stop, then takes it all down.
fn watch(
    inbox: Arc<Inbox>,
    work_tx: Sender<Work>,
    work_rx: &Receiver<Work>,
    ready: SyncSender<Result<(), StartError>>,
) {
    let shared = Arc::new(Shared {
        inbox,
        work: work_tx,
    });

    // Arrivals first, then the volumes already there, so none arrives
    // between the two unseen: one seen twice is watched once.
    let filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: 0,
        FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
        Reserved: 0,
        u: CM_NOTIFY_FILTER_0 {
            DeviceInterface: CM_NOTIFY_FILTER_0_0 {
                ClassGuid: GUID_DEVINTERFACE_VOLUME,
            },
        },
    };
    let context = Arc::as_ptr(&shared).cast::<c_void>();
    let mut notify: HCMNOTIFICATION = ptr::null_mut();
    #[allow(unsafe_code)]
    // SAFETY: `filter` is a live device-interface filter for volumes, its size
    // in `cbSize`; Windows copies it. `on_arrival` has the signature
    // `PCM_NOTIFY_CALLBACK` names, and never unwinds. `context` points to
    // `shared`, which this frame holds until after the registration is
    // dropped below. `notify` is written with the registration, which
    // `Registration` owns.
    let result =
        unsafe { CM_Register_Notification(&filter, context, Some(on_arrival), &mut notify) };
    if result != CR_SUCCESS {
        let _ = ready.send(Err(StartError::Unavailable));
        return;
    }
    let arrivals = Registration(notify);

    let mut volumes = Volumes::default();
    for interface in present_volumes() {
        volumes.watch(&shared, interface);
    }
    let _ = ready.send(Ok(()));
    drop(ready);

    // `shared` holds a sender, so the channel never closes: only a stop ends
    // this.
    for work in work_rx {
        match work {
            Work::Watch(interface) => volumes.watch(&shared, interface),
            Work::Reopen(id) => volumes.reopen(id),
            Work::Forget(id) => volumes.forget(id),
            Work::Stop => break,
        }
    }

    // No more arrivals, then no more volumes: each unregistration waits for
    // its question in hand, if any, to be answered.
    drop(arrivals);
    drop(volumes);
    drop(shared);
}

/// The device interface paths of every volume there, each NUL-terminated.
fn present_volumes() -> Vec<Vec<u16>> {
    // The list can grow between its size and its copy: then ask again.
    for _ in 0..8 {
        let mut len = 0u32;
        #[allow(unsafe_code)]
        // SAFETY: `len` is written with the list's length in characters. The
        // class is a live GUID; a null device ID asks for every device.
        let result = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut len,
                &GUID_DEVINTERFACE_VOLUME,
                ptr::null(),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if result != CR_SUCCESS {
            return Vec::new();
        }
        let mut list = vec![0u16; len as usize];
        #[allow(unsafe_code)]
        // SAFETY: `list` is a live buffer of `len` characters, which Windows
        // fills with NUL-separated paths and a final NUL, or refuses with
        // `CR_BUFFER_SMALL`.
        let result = unsafe {
            CM_Get_Device_Interface_ListW(
                &GUID_DEVINTERFACE_VOLUME,
                ptr::null(),
                list.as_mut_ptr(),
                len,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        if result != CR_SUCCESS {
            return Vec::new();
        }
        return list
            .split(|&c| c == 0)
            .filter(|path| !path.is_empty())
            .map(|path| path.iter().copied().chain([0]).collect())
            .collect();
    }
    Vec::new()
}

/// Opens a handle on the volume at `interface` that reads and writes
/// nothing, and shares everything, so it keeps no one else out.
fn open(interface: &[u16]) -> Option<Handle> {
    #[allow(unsafe_code)]
    // SAFETY: `interface` is a NUL-terminated path. No access, no security
    // attributes, no flags and no template: the handle only names the volume.
    // The handle returned is the caller's, closed by `Handle`'s `Drop`.
    let handle = unsafe {
        CreateFileW(
            interface.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    (handle != INVALID_HANDLE_VALUE).then_some(Handle(handle))
}

/// The volume's first mount path, as `E:\`, from its device interface path,
/// if it has one.
fn mount_point(interface: &[u16]) -> Option<PathBuf> {
    // The interface path, as a mount point, ends with a backslash.
    let mut path: Vec<u16> = interface.iter().copied().take_while(|&c| c != 0).collect();
    path.extend([u16::from(b'\\'), 0]);
    // `\\?\Volume{GUID}\`: 49 characters and a NUL.
    let mut name = [0u16; 50];
    #[allow(unsafe_code)]
    // SAFETY: `path` is NUL-terminated; `name` is a live buffer of the length
    // given, which Windows fills with a NUL-terminated volume name.
    let named = unsafe { GetVolumeNameForVolumeMountPointW(path.as_ptr(), name.as_mut_ptr(), 50) };
    if named == 0 {
        return None;
    }
    let mut paths = vec![0u16; 64];
    for _ in 0..4 {
        let mut len = 0u32;
        #[allow(unsafe_code)]
        // SAFETY: `name` is the NUL-terminated volume name from above; `paths`
        // is a live buffer of the length given, which Windows fills with
        // NUL-separated paths, or refuses with the length it needs in `len`.
        let listed = unsafe {
            GetVolumePathNamesForVolumeNameW(
                name.as_ptr(),
                paths.as_mut_ptr(),
                paths.len() as u32,
                &mut len,
            )
        };
        if listed != 0 {
            let first: Vec<u16> = paths.iter().copied().take_while(|&c| c != 0).collect();
            return (!first.is_empty()).then(|| PathBuf::from(OsString::from_wide(&first)));
        }
        #[allow(unsafe_code)]
        // SAFETY: Reads this thread's last error, which the call above set.
        let error = unsafe { GetLastError() };
        if error != ERROR_MORE_DATA {
            return None;
        }
        paths.resize((len as usize).max(paths.len() * 2), 0);
    }
    None
}

/// A volume's notifications. A query-remove is asked about, and the handle
/// closed before the answer; the rest is handed to the thread. Always
/// `ERROR_SUCCESS`, which allows: the crate never refuses a removal.
///
/// # Safety
///
/// Called only by Windows, as registered in [`Volumes::watch`]: `context` is
/// that registration's `Volume`, alive until after it is unregistered.
#[allow(unsafe_code)]
unsafe extern "system" fn on_volume(
    _notify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    #[allow(unsafe_code)]
    // SAFETY: `context` is the `Volume` registered with this callback, kept
    // alive and unmoved until after the registration is dropped, which waits
    // for this call to return. It is only ever read through shared
    // references, and its mutable parts are behind a mutex and an atomic.
    let volume = unsafe { &*context.cast::<Volume>() };
    // Nothing may unwind into Windows. Nothing here should panic, but were
    // it to, this stops it.
    let _ = panic::catch_unwind(AssertUnwindSafe(|| match action {
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVE => {
            ask::ask(
                &volume.shared.inbox,
                mount_point(&volume.interface),
                DEADLINE,
            );
        }
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED => {
            let _ = volume.shared.work.send(Work::Reopen(volume.id));
        }
        CM_NOTIFY_ACTION_DEVICEREMOVEPENDING | CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE => {
            volume.removed.store(true, Ordering::Release);
            let _ = volume.shared.work.send(Work::Forget(volume.id));
        }
        _ => {}
    }));
    // Whatever happened above: an open handle would keep the removal back.
    if matches!(
        action,
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVE
            | CM_NOTIFY_ACTION_DEVICEREMOVEPENDING
            | CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE
    ) {
        volume.close();
    }
    ERROR_SUCCESS
}

/// A volume's arrival: handed to the thread to watch. Always
/// `ERROR_SUCCESS`.
///
/// # Safety
///
/// Called only by Windows, as registered in [`watch`]: `context` is that
/// registration's `Shared`, alive until after it is unregistered, and `data`
/// is `size` bytes of event data for a device interface.
#[allow(unsafe_code)]
unsafe extern "system" fn on_arrival(
    _notify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    data: *const CM_NOTIFY_EVENT_DATA,
    size: u32,
) -> u32 {
    if action != CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL || data.is_null() {
        return ERROR_SUCCESS;
    }
    #[allow(unsafe_code)]
    // SAFETY: `context` is the `Shared` registered with this callback, which
    // the watching thread holds until after the registration is dropped,
    // which waits for this call to return. It is only ever read.
    let shared = unsafe { &*context.cast::<Shared>() };
    // The interface's path starts at its symbolic link, in the union every
    // field of which starts where it does, and runs to the event data's end.
    let offset = mem::offset_of!(CM_NOTIFY_EVENT_DATA, u)
        + mem::offset_of!(CM_NOTIFY_EVENT_DATA_0_0, SymbolicLink);
    let len = (size as usize).saturating_sub(offset) / size_of::<u16>();
    #[allow(unsafe_code)]
    // SAFETY: `data` is `size` bytes of event data, live for the call and
    // aligned for the struct. `offset` is within it, and even, so the link's
    // `len` characters lie inside those bytes and are aligned for `u16`.
    let link = unsafe { slice::from_raw_parts(data.cast::<u8>().add(offset).cast::<u16>(), len) };
    // Nothing may unwind into Windows, as in `on_volume`.
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        let interface = link.iter().copied().take_while(|&c| c != 0).chain([0]);
        let _ = shared.work.send(Work::Watch(interface.collect()));
    }));
    ERROR_SUCCESS
}
