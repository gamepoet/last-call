//! Disk Arbitration's unmount approval, and every `unsafe` block in the crate.
//!
//! Each block's `// SAFETY:` comment says what its arguments are and who owns
//! what comes back. Core Foundation's rule decides the second: a function
//! named `Create` or `Copy` hands its caller a reference to release, and one
//! named `Get` hands one the caller does not own. The binding encodes the rule
//! in each wrapper's return type, so every reference below is released
//! exactly once, by [`CFRetained`]'s `Drop`.
//!
//! Each watcher is a thread of its own, named `last-call`. The thread opens
//! the session, registers it, schedules it on its own run loop, runs that
//! run loop until the watcher is stopped, then unregisters, unschedules and
//! releases the session. Nothing of the session leaves that thread, so Disk
//! Arbitration calls [`approve`] there and nowhere else, one call at a time.
//! No caller's code runs on it: [`approve`] puts each request on the
//! watcher's inbox and waits for its answer. The only things another thread
//! touches are a run loop source and the run loop, to stop it. A plain
//! `CFRunLoopStop` that lands before the run loop starts running is lost,
//! since each run starts with its stop flag clear; a signalled source waits
//! until the run loop runs, so a stop through it never is.
//!
//! Traps, measured on macOS 27.0.1 (see `docs/macos.md` in the repository):
//!
//! - **The answer is the callback's return value**, so the callback blocks
//!   until the request is answered or its deadline passes. `NULL` approves;
//!   [`approve`] never returns anything else.
//! - **Disk Arbitration waits 10 to 11 s for an answer** (10.21 s to 10.65 s
//!   measured), then logs the session "not responding", goes ahead, and skips
//!   the session until it next takes its callbacks. [`DEADLINE`] answers well
//!   before that.
//! - **Sessions sharing a thread or a queue are asked one after another**, so
//!   the second loses part of its wait. That is why each watcher has a thread
//!   of its own.

use std::ffi::c_void;
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::thread::{self, ThreadId};
use std::time::Duration;

use objc2_core_foundation::{
    CFRetained, CFRunLoop, CFRunLoopMode, CFRunLoopRunResult, CFRunLoopSource,
    CFRunLoopSourceContext, CFString, CFType, CFURL, kCFRunLoopDefaultMode,
};
use objc2_disk_arbitration::{
    DADisk, DADissenter, DARegisterDiskUnmountApprovalCallback, DASession,
    DAUnregisterApprovalCallback, kDADiskDescriptionVolumePathKey,
};

use crate::inbox::Inbox;
use crate::{StartError, ask};

/// How long a request waits for its answer, from when it reaches the
/// watcher. Disk Arbitration waits 10 s from when it asks, plus up to a
/// second's grace (10.21 s to 10.65 s measured), which leaves two for the
/// question to arrive and the answer to return.
pub(crate) const DEADLINE: Duration = Duration::from_secs(8);

/// The thread's name, which a debugger or a crash report shows.
const THREAD_NAME: &str = "last-call";

/// A watching thread, and what stops it. The thread outlives it until the
/// request in hand, if any, is answered.
pub(crate) struct Watcher {
    thread: ThreadId,
    stopper: Stopper,
    stopping: Arc<AtomicBool>,
}

impl Watcher {
    /// Starts a thread that asks to be told before any volume is unmounted,
    /// and puts each request on `inbox`.
    pub(crate) fn start(inbox: Arc<Inbox>) -> Result<Watcher, StartError> {
        let stopping = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name(THREAD_NAME.to_owned())
            .spawn({
                let stopping = Arc::clone(&stopping);
                move || watch(inbox, &stopping, ready_tx)
            })
            .map_err(|_| StartError::Unavailable)?;
        match ready_rx.recv() {
            // The thread is left to finish on its own once told to stop.
            Ok(Ok(stopper)) => Ok(Watcher {
                thread: thread.thread().id(),
                stopper,
                stopping,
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

    /// Tells the thread to stop, and returns at once. The thread finishes
    /// the question in hand, if any, then closes the session and ends. Its
    /// inbox is stopped first, so that question waits only for a request
    /// someone has already taken.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.stopper.source.signal();
        self.stopper.run_loop.wake_up();
    }
}

impl fmt::Debug for Watcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Watcher")
            .field("thread", &self.thread)
            .finish_non_exhaustive()
    }
}

/// The watching thread's run loop, and the source that stops it.
struct Stopper {
    run_loop: CFRetained<CFRunLoop>,
    source: CFRetained<CFRunLoopSource>,
}

#[allow(unsafe_code)]
// SAFETY: From outside the watching thread, the watcher only signals the
// source, wakes the run loop, and releases both. That is how Apple's
// Threading Programming Guide has another thread fire a custom input source
// ("Defining a Custom Input Source"): `CFRunLoopSourceSignal` then
// `CFRunLoopWakeUp`, both thread-safe, as Core Foundation's retain and
// release are. Nothing else of either is reached from outside that thread.
unsafe impl Send for Stopper {}

#[allow(unsafe_code)]
// SAFETY: A shared reference reaches only `signal` and `wake_up`, which are
// thread-safe, as above.
unsafe impl Sync for Stopper {}

/// What the callback reaches through its context pointer.
struct Context {
    inbox: Arc<Inbox>,
}

/// The watching thread: opens and registers the session, says whether that
/// worked, runs the run loop until told to stop, then takes it all down.
fn watch(inbox: Arc<Inbox>, stopping: &AtomicBool, ready: SyncSender<Result<Stopper, StartError>>) {
    #[allow(unsafe_code)]
    // SAFETY: `None` asks for the default allocator. The session follows the
    // Create rule, and the wrapper adopts that reference into the
    // `CFRetained`, which releases it as this function returns.
    let session = unsafe { DASession::new(None) };
    let Some(session) = session else {
        let _ = ready.send(Err(StartError::Unavailable));
        return;
    };
    let Some(run_loop) = CFRunLoop::current() else {
        let _ = ready.send(Err(StartError::Unavailable));
        return;
    };
    #[allow(unsafe_code)]
    // SAFETY: An immutable static Core Foundation exports, set before any of
    // this process's code runs. The string is a constant and never released.
    let mode: Option<&'static CFRunLoopMode> = unsafe { kCFRunLoopDefaultMode };
    let Some(mode) = mode else {
        let _ = ready.send(Err(StartError::Unavailable));
        return;
    };

    let mut source_context = CFRunLoopSourceContext {
        version: 0,
        info: ptr::null_mut(),
        retain: None,
        release: None,
        copyDescription: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(stop_this_run_loop),
    };
    #[allow(unsafe_code)]
    // SAFETY: `None` asks for the default allocator, and order 0 is the
    // usual one. `source_context` is a live version 0 context, which Core
    // Foundation copies, so it need not outlive the call: its `info` is null,
    // and its only callback is `perform`, which takes no `info` and never
    // unwinds. The source follows the Create rule, and the wrapper adopts that
    // reference into the `CFRetained`.
    let source = unsafe { CFRunLoopSource::new(None, 0, &mut source_context) };
    let Some(source) = source else {
        let _ = ready.send(Err(StartError::Unavailable));
        return;
    };
    run_loop.add_source(Some(&source), Some(mode));

    // Boxed so its address holds still while Disk Arbitration keeps it, and
    // dropped only after the callback is unregistered and the session is
    // unscheduled, so no call can reach it after.
    let context = Box::new(Context { inbox });
    let context_ptr = ptr::from_ref::<Context>(&*context)
        .cast_mut()
        .cast::<c_void>();

    #[allow(unsafe_code)]
    // SAFETY: `session` is a live session. `None` matches every disk.
    // `approve` has the signature `DADiskUnmountApprovalCallback` names and
    // keeps its contract: it returns `NULL` or a dissenter it owns a reference
    // to, and it never unwinds. `context_ptr` points to `context`, which
    // outlives the registration (see above) and which `approve` reaches only
    // on this thread, the one the session is scheduled on.
    unsafe {
        DARegisterDiskUnmountApprovalCallback(&session, None, Some(approve), context_ptr);
    }
    #[allow(unsafe_code)]
    // SAFETY: `session` is a live session; `run_loop` is this thread's run
    // loop, retained in this frame; `mode` is the default mode, a static
    // constant. Disk Arbitration retains what it needs of each.
    unsafe {
        session.schedule_with_run_loop(&run_loop, mode);
    }
    let _ = ready.send(Ok(Stopper {
        run_loop: run_loop.clone(),
        source: source.clone(),
    }));
    drop(ready);

    while !stopping.load(Ordering::Acquire) {
        // Returns when the stop source fires. With the session scheduled it
        // does not run out of sources; if it ever did, waiting a moment keeps
        // it from spinning until the watcher stops.
        let result = CFRunLoop::run_in_mode(Some(mode), 1.0e10, false);
        if result == CFRunLoopRunResult::Finished {
            thread::sleep(Duration::from_millis(250));
        }
    }

    // The registration is named by the callback's address and its context.
    // A function's address is never null.
    let callback = approve as unsafe extern "C-unwind" fn(_, _) -> _;
    if let Some(callback) = NonNull::new(callback as *mut c_void) {
        #[allow(unsafe_code)]
        // SAFETY: `session` is the live session `approve` was registered on,
        // with `context_ptr`; `callback` is `approve`'s address. The pair
        // names that registration, which this removes.
        unsafe {
            DAUnregisterApprovalCallback(&session, callback, context_ptr);
        }
    }
    #[allow(unsafe_code)]
    // SAFETY: The same session, run loop and mode it was scheduled with.
    unsafe {
        session.unschedule_from_run_loop(&run_loop, mode);
    }
    source.invalidate();
    drop(session);
    drop(context);
}

/// The stop source's `perform`, which the run loop calls on the watching
/// thread, inside a run, once the source is signalled: so a stop is never
/// lost, however early it is asked for.
extern "C-unwind" fn stop_this_run_loop(_info: *mut c_void) {
    if let Some(run_loop) = CFRunLoop::current() {
        run_loop.stop();
    }
}

/// Disk Arbitration's unmount approval callback. Always `NULL`, which
/// approves: the crate never refuses an unmount.
///
/// # Safety
///
/// Called only by Disk Arbitration, as registered in [`watch`]: `disk` is a
/// live disk, and `context` that registration's `context_ptr`, on the thread
/// the session is scheduled on.
#[allow(unsafe_code)]
unsafe extern "C-unwind" fn approve(
    disk: NonNull<DADisk>,
    context: *mut c_void,
) -> *const DADissenter {
    // Nothing may unwind into Disk Arbitration. Nothing here should panic,
    // but were it to, this stops it.
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        #[allow(unsafe_code)]
        // SAFETY: `context` is the `context_ptr` registered with this
        // callback, pointing to the `Context` its thread keeps alive until
        // after the callback is unregistered. This runs on that thread, which
        // only ever reads it through this shared reference.
        let context = unsafe { &*context.cast::<Context>() };
        #[allow(unsafe_code)]
        // SAFETY: Disk Arbitration passes a live disk, valid for the call.
        let disk = unsafe { disk.as_ref() };
        ask::ask(&context.inbox, mount_point(disk), DEADLINE);
    }));
    ptr::null()
}

/// The disk's mount point, from its description's volume path, if it names
/// one that is a file URL.
fn mount_point(disk: &DADisk) -> Option<PathBuf> {
    #[allow(unsafe_code)]
    // SAFETY: `disk` is a live disk. The description follows the Copy rule,
    // and the wrapper adopts that reference into the `CFRetained`.
    let description = unsafe { disk.description() }?;
    #[allow(unsafe_code)]
    // SAFETY: An immutable static Disk Arbitration exports, set before any of
    // this process's code runs. The string is a constant and never released.
    let key: &'static CFString = unsafe { kDADiskDescriptionVolumePathKey };
    #[allow(unsafe_code)]
    // SAFETY: `description` is a live dictionary and `key` a live string,
    // the kind of key it holds. The value follows the Get rule: it belongs to
    // `description`, which outlives every use of it below. NULL means absent.
    let value = unsafe { description.value(ptr::from_ref(key).cast::<c_void>()) };
    #[allow(unsafe_code)]
    // SAFETY: A non-NULL value from a Core Foundation dictionary is a Core
    // Foundation object, borrowed from `description` as above.
    let value = unsafe { value.cast::<CFType>().as_ref() }?;
    value.downcast_ref::<CFURL>()?.to_file_path()
}
