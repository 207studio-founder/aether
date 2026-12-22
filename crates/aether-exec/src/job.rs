use crate::job_tree::{collect_descendants_with_times, ProcessSnapshotEntry};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::os::windows::process::CommandExt;
use std::sync::Mutex;
use tokio::process::{Child, Command};

type Handle = *mut c_void;

const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
const JOB_OBJECT_BASIC_ACCOUNTING_CLASS: u32 = 1;
const JOB_OBJECT_BASIC_PROCESS_ID_LIST_CLASS: u32 = 3;
const JOB_OBJECT_EXTENDED_LIMIT_CLASS: u32 = 9;
const CREATE_SUSPENDED: u32 = 0x4;
const TH32CS_SNAPPROCESS: u32 = 0x2;
const TH32CS_SNAPTHREAD: u32 = 0x4;
const THREAD_SUSPEND_RESUME: u32 = 0x2;
const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_TIMEOUT: u32 = 0x0000_0102;
const STILL_ACTIVE: u32 = 259;
const ERROR_MORE_DATA: i32 = 234;
const INVALID_HANDLE_VALUE: isize = -1;
const RESUME_THREAD_FAILED: u32 = u32::MAX;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileTime {
    low_date_time: u32,
    high_date_time: u32,
}

impl FileTime {
    fn as_u64(self) -> u64 {
        ((self.high_date_time as u64) << 32) | (self.low_date_time as u64)
    }
}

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
#[derive(Clone, Copy)]
struct JobObjectBasicProcessIdListHeader {
    number_of_assigned_processes: u32,
    number_of_process_ids_in_list: u32,
}

#[repr(C)]
#[allow(dead_code)]
struct ProcessEntry32W {
    size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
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
const _: () = assert!(std::mem::size_of::<FileTime>() == 8);
#[cfg(target_arch = "x86_64")]
const _: () = assert!(std::mem::size_of::<JobObjectBasicLimitInformation>() == 64);
#[cfg(target_arch = "x86_64")]
const _: () = assert!(std::mem::size_of::<JobObjectExtendedLimitInformation>() == 144);
#[cfg(target_arch = "x86_64")]
const _: () = assert!(std::mem::size_of::<JobObjectBasicAccountingInformation>() == 48);
#[cfg(target_arch = "x86_64")]
const _: () = assert!(std::mem::size_of::<JobObjectBasicProcessIdListHeader>() == 8);
#[cfg(target_arch = "x86_64")]
const _: () = assert!(std::mem::size_of::<ProcessEntry32W>() == 568);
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
    fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
    fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
    fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> Handle;
    fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
    fn GetProcessTimes(
        process: Handle,
        creation_time: *mut FileTime,
        exit_time: *mut FileTime,
        kernel_time: *mut FileTime,
        user_time: *mut FileTime,
    ) -> i32;
    fn GetExitCodeProcess(process: Handle, exit_code: *mut u32) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn GetCurrentProcessId() -> u32;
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

fn query_handle_creation_time(process: Handle) -> Option<u64> {
    let mut creation = FileTime::default();
    let mut exit = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    let ok = unsafe { GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        None
    } else {
        Some(creation.as_u64())
    }
}

fn process_handle_is_live(process: Handle, has_sync: bool) -> bool {
    if has_sync {
        return unsafe { WaitForSingleObject(process, 0) == WAIT_TIMEOUT };
    }
    let mut code = 0u32;
    unsafe { GetExitCodeProcess(process, &mut code) != 0 && code == STILL_ACTIVE }
}

fn open_process_for_query(pid: u32) -> Option<(OwnedHandle, bool)> {
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
    if !raw.is_null() {
        return Some((OwnedHandle(raw), true));
    }
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if !raw.is_null() {
        return Some((OwnedHandle(raw), false));
    }
    None
}

fn query_live_creation_time(pid: u32) -> Option<u64> {
    if pid == 0 || pid == 4 {
        return None;
    }
    let (handle, has_sync) = open_process_for_query(pid)?;
    if !process_handle_is_live(handle.0, has_sync) {
        return None;
    }
    query_handle_creation_time(handle.0)
}

fn snapshot_process_entries() -> io::Result<Vec<ProcessSnapshotEntry>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot as isize == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = OwnedHandle(snapshot);
    let mut entry: ProcessEntry32W = unsafe { std::mem::zeroed() };
    entry.size = std::mem::size_of::<ProcessEntry32W>() as u32;
    let mut entries = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) };
    while more != 0 {
        entries.push(ProcessSnapshotEntry {
            pid: entry.th32_process_id,
            ppid: entry.th32_parent_process_id,
        });
        entry.size = std::mem::size_of::<ProcessEntry32W>() as u32;
        more = unsafe { Process32NextW(snapshot.0, &mut entry) };
    }
    Ok(entries)
}

fn terminate_pid_if_matches(pid: u32, expected_ct: u64, exit_code: u32, self_pid: u32) -> bool {
    if pid == 0 || pid == 4 || pid == self_pid {
        return false;
    }
    let raw_sync = unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
            0,
            pid,
        )
    };
    let (handle, has_sync) = if !raw_sync.is_null() {
        (OwnedHandle(raw_sync), true)
    } else {
        let raw = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            return false;
        }
        (OwnedHandle(raw), false)
    };
    if !process_handle_is_live(handle.0, has_sync) {
        return false;
    }
    if query_handle_creation_time(handle.0) != Some(expected_ct) {
        return false;
    }
    unsafe { TerminateProcess(handle.0, exit_code) != 0 }
}

pub struct WindowsJobGuard {
    handle: OwnedHandle,
    tracked_roots: Mutex<HashMap<u32, u64>>,
}

impl WindowsJobGuard {
    fn create_kill_on_close() -> io::Result<Self> {
        let raw = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self {
            handle: OwnedHandle(raw),
            tracked_roots: Mutex::new(HashMap::new()),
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

    fn record_root(&self, pid: u32, creation_time: u64) {
        if pid == 0 || pid == 4 {
            return;
        }
        let mut roots = match self.tracked_roots.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        roots.insert(pid, creation_time);
    }

    pub fn track_root_pid(&self, pid: u32) -> bool {
        let Some(ct) = query_live_creation_time(pid) else {
            return false;
        };
        self.record_root(pid, ct);
        true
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

    pub fn job_process_ids(&self) -> io::Result<Vec<u32>> {
        let header_slots = std::mem::size_of::<JobObjectBasicProcessIdListHeader>()
            / std::mem::size_of::<usize>();
        let mut capacity = 64usize;
        for _ in 0..8 {
            let mut buf = vec![0usize; header_slots + capacity];
            let byte_len = (buf.len() * std::mem::size_of::<usize>()) as u32;
            let mut returned = 0u32;
            let ok = unsafe {
                QueryInformationJobObject(
                    self.raw(),
                    JOB_OBJECT_BASIC_PROCESS_ID_LIST_CLASS,
                    buf.as_mut_ptr().cast(),
                    byte_len,
                    &mut returned,
                )
            };
            let header = unsafe { *buf.as_ptr().cast::<JobObjectBasicProcessIdListHeader>() };
            if ok != 0 {
                let count = (header.number_of_process_ids_in_list as usize).min(capacity);
                let mut pids = Vec::with_capacity(count);
                for &raw_pid in &buf[header_slots..header_slots + count] {
                    if let Ok(pid) = u32::try_from(raw_pid) {
                        pids.push(pid);
                    }
                }
                return Ok(pids);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_MORE_DATA) {
                capacity = (header.number_of_assigned_processes as usize)
                    .max(capacity.saturating_mul(2))
                    .max(16);
                continue;
            }
            return Err(err);
        }
        Err(io::Error::other("job process list kept growing"))
    }

    pub fn refresh_tracked_processes(&self) -> Vec<(u32, u64)> {
        let mut roots = match self.tracked_roots.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Ok(job_pids) = self.job_process_ids() {
            for pid in job_pids {
                if let Some(ct) = query_live_creation_time(pid) {
                    roots.insert(pid, ct);
                }
            }
        }
        if roots.is_empty() {
            return Vec::new();
        }
        let entries = snapshot_process_entries().unwrap_or_default();
        let self_pid = unsafe { GetCurrentProcessId() };
        collect_descendants_with_times(&mut roots, &entries, self_pid, query_live_creation_time)
    }

    pub fn active_tree_processes(&self) -> io::Result<u32> {
        let job_active = self.active_processes()?;
        let live_tracked = self.refresh_tracked_processes().len() as u32;
        Ok(job_active.max(live_tracked))
    }

    pub fn terminate_escaped_descendants(&self, exit_code: u32) -> usize {
        let live = self.refresh_tracked_processes();
        let self_pid = unsafe { GetCurrentProcessId() };
        let mut killed = 0usize;
        for (pid, ct) in live {
            if terminate_pid_if_matches(pid, ct, exit_code, self_pid) {
                killed += 1;
            }
        }
        killed
    }

    pub fn terminate_all(&self, exit_code: u32) -> io::Result<()> {
        let live_before = self.refresh_tracked_processes();
        let job_res = self.terminate(exit_code);
        let self_pid = unsafe { GetCurrentProcessId() };
        for (pid, ct) in live_before {
            let _ = terminate_pid_if_matches(pid, ct, exit_code, self_pid);
        }
        let live_after = self.refresh_tracked_processes();
        for (pid, ct) in live_after {
            let _ = terminate_pid_if_matches(pid, ct, exit_code, self_pid);
        }
        job_res
    }
}

impl Drop for WindowsJobGuard {
    fn drop(&mut self) {
        let has_roots = match self.tracked_roots.lock() {
            Ok(g) => !g.is_empty(),
            Err(poisoned) => !poisoned.into_inner().is_empty(),
        };
        if has_roots {
            let _ = self.terminate_all(1);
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

fn attach_and_resume_handle(job: &WindowsJobGuard, pid: u32, process: RawHandle) -> io::Result<()> {
    job.assign(process)?;
    if let Some(ct) = query_handle_creation_time(process) {
        job.record_root(pid, ct);
    }
    resume_all_threads(pid)?;
    let needs_track = match job.tracked_roots.lock() {
        Ok(g) => !g.contains_key(&pid),
        Err(poisoned) => !poisoned.into_inner().contains_key(&pid),
    };
    if needs_track {
        let _ = job.track_root_pid(pid);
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
    attach_and_resume_handle(job, pid, process)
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

pub fn wrap_std_child_in_kill_on_close_job(
    cmd: &mut std::process::Command,
    extra_creation_flags: u32,
) -> io::Result<(std::process::Child, WindowsJobGuard)> {
    let job = WindowsJobGuard::create_kill_on_close()?;
    CommandExt::creation_flags(cmd, extra_creation_flags | CREATE_SUSPENDED);
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let process = child.as_raw_handle();
    match attach_and_resume_handle(&job, pid, process) {
        Ok(()) => Ok((child, job)),
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(err)
        }
    }
}
