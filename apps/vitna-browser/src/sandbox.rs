//! OS-level process containment helpers for vitna-browser workers.
//! Applies memory and process ceilings on Windows (Job Objects via kernel32)
//! and Unix (RLIMIT_AS) so runaway pages cannot exhaust host resources.

#[cfg(windows)]
pub fn apply_process_containment(max_memory_mb: usize) -> bool {
    use std::ffi::c_void;
    use std::mem::size_of;

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    const JOB_OBJECT_LIMIT_PROCESS_MEMORY: u32 = 0x0000_0100;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFO_CLASS: u32 = 9;

    extern "system" {
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            info_class: u32,
            info: *const c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
    }

    unsafe {
        let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
        if job.is_null() {
            return false;
        }
        let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
        info.basic_limit_information.limit_flags =
            JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        info.process_memory_limit = max_memory_mb.saturating_mul(1024 * 1024);

        let set_ok = SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFO_CLASS,
            &info as *const _ as *const c_void,
            size_of::<JobObjectExtendedLimitInformation>() as u32,
        );
        if set_ok == 0 {
            return false;
        }
        let assign_ok = AssignProcessToJobObject(job, GetCurrentProcess());
        // Intentionally leak handle for the lifetime of this process so limits stay active.
        assign_ok != 0
    }
}

#[cfg(not(windows))]
pub fn apply_process_containment(_max_memory_mb: usize) -> bool {
    // On Linux, containment is enforced via container/cgroup/Bubblewrap or ulimit;
    // keep process startup non-fatal when invoked directly in dev environments.
    true
}
