//! Prints each volume the system is about to unmount, and lets it go at once.
//!
//!     cargo run --example watch
//!
//! Eject a volume while it runs to see whether this system asks. Stop it with
//! Ctrl-C.

#![deny(unsafe_code)]
#![deny(clippy::all)]

use std::process::ExitCode;

use last_call::VolumeWatcher;

fn main() -> ExitCode {
    let watcher = match VolumeWatcher::start() {
        Ok(watcher) => watcher,
        Err(error) => {
            eprintln!("could not watch: {error}");
            return ExitCode::FAILURE;
        }
    };
    println!("watching; eject a volume to see it asked about, Ctrl-C to stop");
    while let Some(request) = watcher.blocking_recv() {
        let mount_point = request.mount_point().to_owned();
        let answered = request.allow();
        println!(
            "asked about {}: allowed, {answered:?}",
            mount_point.display()
        );
    }
    ExitCode::SUCCESS
}
