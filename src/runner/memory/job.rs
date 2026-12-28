//! Windows: one Job Object per run, capping and measuring its processes.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

/// Largest committed memory of any process in any finished run's job.
static PEAK: AtomicU64 = AtomicU64::new(0);

const INFO_LEN: u32 = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;

/// The largest committed memory of any process in a finished run's job (the
/// baseline's, first). See [`super::watch`].
pub(crate) fn children_peak_rss() -> Option<u64> {
    let peak = PEAK.load(Ordering::Relaxed);
    (peak > 0).then_some(peak)
}

/// A new job holding process `pid`, capping each of its processes'
/// committed memory at `cap`. `None` (warned once, run uncapped) when
/// Windows refuses, e.g. fermut sits in a job that forbids nesting.
///
/// ponytail: `pid` runs a few microseconds before it joins, far too short
/// to allocate gigabytes or spawn children; spawn `CREATE_SUSPENDED` and
/// resume after assigning if that ever matters (needs the thread handle,
/// which `std::process::Child` doesn't expose).
pub(super) fn assign(pid: u32, cap: Option<u64>) -> Option<isize> {
    // SAFETY: plain Win32 calls on handles this function owns: the job
    // (closed on failure here, else by `release`) and the process handle
    // (closed before returning). The limit struct is a zeroed,
    // caller-owned local passed with its exact size.
    #[allow(unsafe_code)] // sole FFI site: put a mutant run in a capped job
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            warn_once();
            return None;
        }
        let joined = (|| {
            if let Some(cap) = cap {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY;
                info.ProcessMemoryLimit = usize::try_from(cap).unwrap_or(usize::MAX);
                let set = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&info).cast(),
                    INFO_LEN,
                );
                if set == 0 {
                    return false;
                }
            }
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if process.is_null() {
                return false;
            }
            let assigned = AssignProcessToJobObject(job, process) != 0;
            CloseHandle(process);
            assigned
        })();
        if !joined {
            warn_once();
            CloseHandle(job);
            return None;
        }
        Some(job as isize)
    }
}

/// Fold the job's peak per-process memory into [`PEAK`], then close it.
/// Closing doesn't touch the processes (no kill-on-close).
pub(super) fn release(handle: isize) {
    let job = handle as HANDLE;
    // SAFETY: `job` is the handle `assign` returned, closed exactly once
    // here; the query writes at most `INFO_LEN` bytes into a zeroed local.
    #[allow(unsafe_code)] // sole FFI site: read a finished run's peak, close its job
    unsafe {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        let read = QueryInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_mut(&mut info).cast(),
            INFO_LEN,
            std::ptr::null_mut(),
        );
        if read != 0 {
            PEAK.fetch_max(info.PeakProcessMemoryUsed as u64, Ordering::Relaxed);
        }
        CloseHandle(job);
    }
}

fn warn_once() {
    static WARNED: AtomicBool = AtomicBool::new(false);
    let err = std::io::Error::last_os_error();
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "couldn't put a test run in a Windows job object ({err}); \
             runs are not memory-capped"
        );
    }
}
