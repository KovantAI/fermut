//! macOS: a thread that samples running mutants and kills those past the cap.

use crate::sync::lock_recover;
use std::sync::{Mutex, Once};
use std::time::Duration;

/// How often memory is sampled. A doubling loop can overshoot the cap by
/// what it allocates in one tick; still far below an uncapped run.
const TICK: Duration = Duration::from_millis(50);

/// (group leader pid, cap) of every running mutant.
static WATCHED: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());
static START: Once = Once::new();

pub(super) fn add(pid: u32, cap: u64) {
    START.call_once(|| {
        std::thread::Builder::new()
            .name("fermut-memory-watchdog".into())
            .spawn(run)
            .expect("spawning the memory watchdog");
    });
    lock_recover(&WATCHED).push((pid, cap));
}

pub(super) fn remove(pid: u32) {
    lock_recover(&WATCHED).retain(|&(p, _)| p != pid);
}

fn run() {
    loop {
        std::thread::sleep(TICK);
        // Sampled and killed under the lock, so a run that has removed
        // itself is never signalled after.
        let watched = lock_recover(&WATCHED);
        for &(pid, cap) in watched.iter() {
            if resident(pid).is_some_and(|rss| rss > cap) {
                crate::runner::process_group::kill_pgid(pid);
            }
        }
    }
}

/// Resident memory of `pid` in bytes; `None` once it's gone.
fn resident(pid: u32) -> Option<u64> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into a caller-owned,
    // zeroed proc_taskinfo; nothing is shared with the process.
    #[allow(unsafe_code)] // sole FFI site: sample a mutant's resident memory
    unsafe {
        let mut info: libc::proc_taskinfo = std::mem::zeroed();
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            std::ptr::from_mut(&mut info).cast(),
            size,
        );
        (n == size).then_some(info.pti_resident_size)
    }
}
