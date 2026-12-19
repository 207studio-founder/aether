use std::ffi::c_void;
use std::io;
use std::os::windows::io::RawHandle;
use tokio::process::{Child, Command};

type Handle = *mut c_void;

const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
const JOB_OBJECT_BASIC_ACCOUNTING_CLASS: u32 = 1;
const JOB_OBJECT_EXTENDED_LIMIT_CLASS: u32 = 9;
const CREATE_SUSPENDED: u32 = 0x4;
const TH32CS_SNAPTHREAD: u32 = 0x4;
const THREAD_SUSPEND_RESUME: u32 = 0x2;
const INVALID_HANDLE_VALUE: isize = -1;
const RESUME_THREAD_FAILED: u32 = u32::MAX;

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

#[repr(C)]
struct JobObjectBasicAccountingInformation {
    total_user_time: i64,
    total_kernel_time: i64,
    this_period_total_user_time: i64,
    this_period_total_kernel_time: i64,
    total_page_fault_count: u32,
    total_processes: u32,
    active_processes: u32,
    total_terminated_processes: u32,
}

#[repr(C)]
struct ThreadEntry32 {
    size: u32,
    usage: u32,
    thread_id: u32,
    owner_process_id: u32,
    base_priority: i32,
    delta_priority: i32,
    flags: u32,
}

#[cfg(target_arch = "x86_64")]
const _: () = assert!(std::mem::size_of::<JobObjectBasicLimitInformation>() == 64);
#[cfg(target_arch = "x86_64")]
const _: () = assert!(std::mem::size_of::<JobObjectExtendedLimitInformation>() == 144);
#[cfg(target_arch = "x86_64")]
const _: () = assert!(std::mem::size_of::<JobObjectBasicAccountingInformation>() == 48);
#[cfg(target_arch = "x86_64")]
const _: () = assert!(std::mem::size_of::<ThreadEntry32>() == 28);

#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, class: u32, info: *mut c_void, len: u32) -> i32;
    fn QueryInformationJobObject(
        job: Handle,
        class: u32,
        info: *mut c_void,
        len: u32,
        returned: *mut u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
    fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
    fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
    fn OpenThread(access: u32, inherit: i32, thread_id: u32) -> Handle;
    fn ResumeThread(thread: Handle) -> u32;
}

struct OwnedHandle(Handle);

unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

pub struct WindowsJobGuard {
    handle: OwnedHandle,
}

impl WindowsJobGuard {
    fn create_kill_on_close() -> io::Result<Self> {
        let raw = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self {
            handle: OwnedHandle(raw),
        };
        let mut info: JobObjectExtendedLimitInformation = unsafe { std::mem::zeroed() };
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                job.raw(),
                JOB_OBJECT_EXTENDED_LIMIT_CLASS,
                (&mut info as *mut JobObjectExtendedLimitInformation).cast(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    fn raw(&self) -> Handle {
        self.handle.0
    }

    fn assign(&self, process: RawHandle) -> io::Result<()> {
        let ok = unsafe { AssignProcessToJobObject(self.raw(), process) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn terminate(&self, exit_code: u32) -> io::Result<()> {
        let ok = unsafe { TerminateJobObject(self.raw(), exit_code) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn active_processes(&self) -> io::Result<u32> {
        let mut info: JobObjectBasicAccountingInformation = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            QueryInformationJobObject(
                self.raw(),
                JOB_OBJECT_BASIC_ACCOUNTING_CLASS,
                (&mut info as *mut JobObjectBasicAccountingInformation).cast(),
                std::mem::size_of::<JobObjectBasicAccountingInformation>() as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(info.active_processes)
        }
    }
}

fn collect_thread_ids(pid: u32) -> io::Result<Vec<u32>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot as isize == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = OwnedHandle(snapshot);
    let mut entry = ThreadEntry32 {
        size: std::mem::size_of::<ThreadEntry32>() as u32,
        usage: 0,
        thread_id: 0,
        owner_process_id: 0,
        base_priority: 0,
        delta_priority: 0,
        flags: 0,
    };
    let mut ids = Vec::new();
    let mut more = unsafe { Thread32First(snapshot.0, &mut entry) };
    while more != 0 {
        if entry.owner_process_id == pid {
            ids.push(entry.thread_id);
        }
        entry.size = std::mem::size_of::<ThreadEntry32>() as u32;
        more = unsafe { Thread32Next(snapshot.0, &mut entry) };
    }
    Ok(ids)
}

fn resume_all_threads(pid: u32) -> io::Result<()> {
    let ids = collect_thread_ids(pid)?;
    let mut resumed = 0usize;
    let mut first_error: Option<io::Error> = None;
    for id in ids {
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, id) };
        if thread.is_null() {
            first_error.get_or_insert_with(io::Error::last_os_error);
            continue;
        }
        let thread = OwnedHandle(thread);
        let previous = unsafe { ResumeThread(thread.0) };
        if previous == RESUME_THREAD_FAILED {
            first_error.get_or_insert_with(io::Error::last_os_error);
            continue;
        }
        if previous > 1 {
            return Err(io::Error::other(format!(
                "thread {id} of process {pid} stayed suspended (suspend count {previous})"
            )));
        }
        if previous == 1 {
            resumed += 1;
        }
    }
    if resumed == 0 {
        return Err(first_error.unwrap_or_else(|| {
            io::Error::other(format!("no suspended thread found to resume in process {pid}"))
        }));
    }
    Ok(())
}

fn attach_and_resume(job: &WindowsJobGuard, child: &Child) -> io::Result<()> {
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("child exited before job assignment"))?;
    let process = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("child process handle unavailable for job assignment"))?;
    job.assign(process)?;
    resume_all_threads(pid)
}

pub fn wrap_child_in_kill_on_close_job(
    cmd: &mut Command,
    extra_creation_flags: u32,
) -> io::Result<(Child, WindowsJobGuard)> {
    let job = WindowsJobGuard::create_kill_on_close()?;
    cmd.creation_flags(extra_creation_flags | CREATE_SUSPENDED);
    let mut child = cmd.spawn()?;
    match attach_and_resume(&job, &child) {
        Ok(()) => Ok((child, job)),
        Err(err) => {
            let _ = child.start_kill();
            Err(err)
        }
    }
}
