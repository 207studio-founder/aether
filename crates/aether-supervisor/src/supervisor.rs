#[cfg(unix)]
use aether_exec::supervisor::{
    compute_fd_sweep_plan, dup2_retry, set_fd_cloexec, CancelScope, ControlCmd, LineFramer, SpawnSpec,
    SupervisorEvent, CTRL_FD, MAX_SUPERVISOR_IPC_LINE, STATUS_FD,
};
#[cfg(unix)]
use std::collections::VecDeque;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
fn emit_status_event(ev: &SupervisorEvent) {
    if let Ok(mut bytes) = serde_json::to_vec(ev) {
        bytes.push(b'\n');
        let mut written = 0usize;
        while written < bytes.len() {
            let rc = unsafe {
                libc::write(
                    STATUS_FD,
                    bytes[written..].as_ptr().cast(),
                    bytes.len() - written,
                )
            };
            if rc > 0 {
                written += rc as usize;
            } else if rc == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
            {
                continue;
            } else {
                break;
            }
        }
    }
}

#[cfg(unix)]
fn reset_and_verify_signals() -> Result<(), String> {
    unsafe {
        let mut empty: libc::sigset_t = std::mem::zeroed();
        if libc::sigemptyset(&mut empty) != 0 {
            return Err("sigemptyset failed".into());
        }
        if libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) != 0 {
            return Err(format!(
                "sigprocmask reset failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        sa.sa_flags = 0;
        if libc::sigemptyset(&mut sa.sa_mask) != 0 {
            return Err("sigemptyset sa_mask failed".into());
        }
        if libc::sigaction(libc::SIGCHLD, &sa, std::ptr::null_mut()) != 0 {
            return Err(format!(
                "sigaction SIGCHLD reset failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut check: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut check) != 0 {
            return Err("sigaction SIGCHLD verify failed".into());
        }
        if check.sa_sigaction != libc::SIG_DFL || (check.sa_flags & libc::SA_NOCLDWAIT) != 0 {
            return Err("SIGCHLD policy remained auto-reap after reset".into());
        }
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    Ok(())
}

#[cfg(unix)]
fn set_nonblocking(fd: libc::c_int) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(format!("fcntl F_GETFL failed: {}", std::io::Error::last_os_error()));
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc == -1 {
        return Err(format!("fcntl F_SETFL failed: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(unix)]
enum ReadLinesResult {
    Data { lines: Vec<String>, closed: bool },
    Err(String),
}

#[cfg(unix)]
fn read_ctrl_available(framer: &mut LineFramer) -> ReadLinesResult {
    let mut out_lines = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let rc = unsafe { libc::read(CTRL_FD, buf.as_mut_ptr().cast(), buf.len()) };
        if rc > 0 {
            match framer.push(&buf[..rc as usize]) {
                Ok(mut parsed) => out_lines.append(&mut parsed),
                Err(e) => return ReadLinesResult::Err(e),
            }
        } else if rc == 0 {
            return ReadLinesResult::Data {
                lines: out_lines,
                closed: true,
            };
        } else {
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
            if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK {
                return ReadLinesResult::Data {
                    lines: out_lines,
                    closed: false,
                };
            }
            return ReadLinesResult::Err(format!(
                "ctrl read failed: {}",
                std::io::Error::from_raw_os_error(errno)
            ));
        }
    }
}

#[cfg(unix)]
fn read_initial_spawn_cmd(
    framer: &mut LineFramer,
) -> Result<(SpawnSpec, VecDeque<String>), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("timed out waiting for Spawn command on supervisor ctrl fd".into());
        }
        let mut pfd = libc::pollfd {
            fd: CTRL_FD,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = rem.as_millis().min(100) as libc::c_int;
        let prc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if prc < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
            return Err(format!("poll ctrl fd failed: {}", std::io::Error::from_raw_os_error(errno)));
        }
        if prc == 0 {
            continue;
        }
        let mut buf = [0u8; 4096];
        let rc = unsafe { libc::read(CTRL_FD, buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            return Err("supervisor ctrl fd closed before Spawn command".into());
        }
        if rc < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
            return Err(format!("read Spawn failed: {}", std::io::Error::from_raw_os_error(errno)));
        }
        let lines = framer.push(&buf[..rc as usize])?;
        let mut queue: VecDeque<String> = lines.into_iter().collect();
        if let Some(first) = queue.pop_front() {
            let cmd: ControlCmd = serde_json::from_str(&first)
                .map_err(|e| format!("invalid Spawn command JSON: {e}"))?;
            match cmd {
                ControlCmd::Spawn { spec } => return Ok((spec, queue)),
                other => return Err(format!("expected Spawn command first, got {other:?}")),
            }
        }
    }
}

#[cfg(unix)]
fn decode_wait_status(raw_status: libc::c_int) -> i32 {
    if libc::WIFEXITED(raw_status) {
        libc::WEXITSTATUS(raw_status)
    } else if libc::WIFSIGNALED(raw_status) {
        128 + libc::WTERMSIG(raw_status)
    } else {
        -1
    }
}

#[cfg(target_os = "macos")]
fn count_group_stragglers(pgid: i32, leader_pid: i32) -> u32 {
    const MAX_PIDS: usize = 4096;
    let mut pids = vec![0 as libc::pid_t; MAX_PIDS];
    let filled = unsafe {
        libc::proc_listpgrppids(
            pgid,
            pids.as_mut_ptr().cast(),
            (MAX_PIDS * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    if filled <= 0 {
        return 0;
    }
    let listed = (filled as usize).min(MAX_PIDS);
    let info_size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    pids[..listed]
        .iter()
        .filter(|&&pid| pid > 0 && pid != leader_pid)
        .filter(|&&pid| {
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    info_size,
                )
            };
            got == info_size && info.pbi_status != libc::SZOMB
        })
        .count() as u32
}

#[cfg(target_os = "linux")]
fn count_group_stragglers(pgid: i32, leader_pid: i32) -> u32 {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return 0;
    };
    let mut count = 0u32;
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == leader_pid {
            continue;
        }
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else {
            continue;
        };
        let Some(close) = stat.iter().rposition(|&b| b == b')') else {
            continue;
        };
        let Ok(tail) = std::str::from_utf8(&stat[close + 1..]) else {
            continue;
        };
        let mut fields = tail.split_ascii_whitespace();
        let state = fields.next();
        let pgrp = fields.nth(1).and_then(|f| f.parse::<i32>().ok());
        if state.is_some_and(|s| s != "Z") && pgrp == Some(pgid) {
            count += 1;
        }
    }
    count
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn count_group_stragglers(_pgid: i32, _leader_pid: i32) -> u32 {
    0
}

#[cfg(unix)]
fn note_stragglers_once(
    lingering: &mut u32,
    child_exited: bool,
    pgid_signaled: bool,
    child_pid: libc::pid_t,
) {
    if child_exited && !pgid_signaled {
        *lingering = count_group_stragglers(child_pid, child_pid);
    }
}

#[cfg(unix)]
fn signal_group_once(
    pgid_signaled: &mut bool,
    reaped: &mut bool,
    pre_exit_code: &mut Option<i32>,
    child_pid: libc::pid_t,
) -> Result<(), String> {
    if *reaped || *pgid_signaled {
        return Ok(());
    }
    let rc = unsafe { libc::killpg(child_pid, libc::SIGKILL) };
    if rc == 0 {
        *pgid_signaled = true;
        return Ok(());
    }
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if errno == libc::ESRCH {
        *pgid_signaled = true;
        return Ok(());
    }
    if errno == libc::EPERM {
        let mut raw_status: libc::c_int = 0;
        let wrc = loop {
            let r = unsafe { libc::waitpid(child_pid, &mut raw_status, libc::WNOHANG) };
            if r == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break r;
        };
        if wrc == child_pid {
            *reaped = true;
            *pre_exit_code = Some(decode_wait_status(raw_status));
            let rc2 = unsafe { libc::killpg(child_pid, libc::SIGKILL) };
            if rc2 == 0 {
                *pgid_signaled = true;
                return Ok(());
            }
            let errno2 = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno2 == libc::ESRCH {
                *pgid_signaled = true;
                return Ok(());
            }
            return Err(format!(
                "killpg({child_pid}, SIGKILL) failed after reap: {}",
                std::io::Error::from_raw_os_error(errno2)
            ));
        }
    }
    Err(format!(
        "killpg({child_pid}, SIGKILL) failed: {}",
        std::io::Error::from_raw_os_error(errno)
    ))
}

#[cfg(unix)]
fn reap_with_grace(
    child_pid: libc::pid_t,
    reaped: &mut bool,
    pre_exit_code: &mut Option<i32>,
    grace: Duration,
) -> Result<i32, String> {
    if *reaped {
        return pre_exit_code
            .take()
            .ok_or_else(|| "child already reaped".into());
    }
    let deadline = Instant::now() + grace;
    loop {
        let mut raw_status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(child_pid, &mut raw_status, libc::WNOHANG) };
        if rc == child_pid {
            *reaped = true;
            return Ok(decode_wait_status(raw_status));
        }
        if rc == -1 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
            return Err(format!(
                "waitpid failed while reaping child: {}",
                std::io::Error::from_raw_os_error(errno)
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "direct child {child_pid} did not exit within {}ms grace (possible kernel D-state)",
                grace.as_millis()
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
fn terminate_child(
    is_timeout: bool,
    pgid_signaled: &mut bool,
    reaped: &mut bool,
    pre_exit_code: &mut Option<i32>,
    child_pid: libc::pid_t,
    grace: Duration,
) {
    let sig_res = signal_group_once(pgid_signaled, reaped, pre_exit_code, child_pid);
    let reap_res = reap_with_grace(child_pid, reaped, pre_exit_code, grace);
    if let Err(sig_err) = sig_res {
        emit_status_event(&SupervisorEvent::Unconfirmed { reason: sig_err });
        return;
    }
    match reap_res {
        Ok(_) => {
            if is_timeout {
                emit_status_event(&SupervisorEvent::TimedOut {
                    direct_child_reaped: true,
                    pgid_signaled: *pgid_signaled,
                    full_tree_verified: false,
                    scope: CancelScope::DirectChildAndPinnedPgid,
                });
            } else {
                emit_status_event(&SupervisorEvent::Cancelled {
                    direct_child_reaped: true,
                    pgid_signaled: *pgid_signaled,
                    full_tree_verified: false,
                    scope: CancelScope::DirectChildAndPinnedPgid,
                });
            }
        }
        Err(reason) => {
            emit_status_event(&SupervisorEvent::Unconfirmed { reason });
        }
    }
}

pub fn run_supervisor_main() -> i32 {
    #[cfg(windows)]
    {
        eprintln!(
            "aether-supervisor: not used on Windows; process supervision runs in-process through a Job Object"
        );
        1
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        let _ = set_fd_cloexec(CTRL_FD, true);
        let _ = set_fd_cloexec(STATUS_FD, true);

        if let Err(reason) = reset_and_verify_signals() {
            emit_status_event(&SupervisorEvent::Unconfirmed { reason });
            return 1;
        }

        let mut framer = LineFramer::new(MAX_SUPERVISOR_IPC_LINE);
        let (spec, mut pending_lines) = match read_initial_spawn_cmd(&mut framer) {
            Ok(pair) => pair,
            Err(reason) => {
                emit_status_event(&SupervisorEvent::Unconfirmed { reason });
                return 1;
            }
        };

        let (max_fd, extra_high_fds) = compute_fd_sweep_plan();
        let mut cmd = std::process::Command::new(&spec.program);
        cmd.args(&spec.args)
            .current_dir(&spec.cwd)
            .env_clear()
            .envs(spec.env)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit());

        unsafe {
            cmd.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                for fd in 3..max_fd {
                    let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                for &fd in &extra_high_fds {
                    if fd >= max_fd {
                        let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    }
                }
                Ok(())
            });
        }

        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                emit_status_event(&SupervisorEvent::Unconfirmed {
                    reason: format!("spawn supervised child failed: {e}"),
                });
                return 1;
            }
        };

        unsafe {
            let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
            if devnull >= 0 {
                let _ = dup2_retry(devnull, libc::STDIN_FILENO);
                let _ = dup2_retry(devnull, libc::STDOUT_FILENO);
                let _ = dup2_retry(devnull, libc::STDERR_FILENO);
                if devnull > libc::STDERR_FILENO {
                    libc::close(devnull);
                }
            } else {
                libc::close(libc::STDIN_FILENO);
                libc::close(libc::STDOUT_FILENO);
                libc::close(libc::STDERR_FILENO);
            }
        }

        let child_pid = child.id() as libc::pid_t;
        if let Err(reason) = set_nonblocking(CTRL_FD) {
            let mut pgid_signaled = false;
            let mut reaped = false;
            let mut pre_exit_code = None;
            let _ = signal_group_once(&mut pgid_signaled, &mut reaped, &mut pre_exit_code, child_pid);
            let _ = reap_with_grace(child_pid, &mut reaped, &mut pre_exit_code, Duration::from_secs(2));
            emit_status_event(&SupervisorEvent::Unconfirmed { reason });
            return 1;
        }

        emit_status_event(&SupervisorEvent::Spawned);

        let started = Instant::now();
        let timeout_dur = (spec.timeout_ms > 0).then(|| Duration::from_millis(spec.timeout_ms));
        let cancel_grace = Duration::from_millis(spec.cancel_grace_ms.max(100));
        let drain_grace = Duration::from_millis(spec.drain_grace_ms.max(50));

        let mut pgid_signaled = false;
        let mut reaped = false;
        let mut pre_exit_code: Option<i32> = None;
        let mut child_exited = false;
        let mut drain_deadline: Option<Instant> = None;
        let mut lingering: u32 = 0;

        loop {
            let (lines, closed) = match read_ctrl_available(&mut framer) {
                ReadLinesResult::Data { lines, closed } => {
                    for l in lines {
                        pending_lines.push_back(l);
                    }
                    (std::mem::take(&mut pending_lines), closed)
                }
                ReadLinesResult::Err(reason) => {
                    let _ = signal_group_once(&mut pgid_signaled, &mut reaped, &mut pre_exit_code, child_pid);
                    let _ = reap_with_grace(child_pid, &mut reaped, &mut pre_exit_code, cancel_grace);
                    emit_status_event(&SupervisorEvent::Unconfirmed { reason });
                    return 1;
                }
            };

            for line in lines {
                let parsed: Result<ControlCmd, _> = serde_json::from_str(&line);
                match parsed {
                    Ok(ControlCmd::Cancel) => {
                        terminate_child(
                            false,
                            &mut pgid_signaled,
                            &mut reaped,
                            &mut pre_exit_code,
                            child_pid,
                            cancel_grace,
                        );
                        return 0;
                    }
                    Ok(ControlCmd::KillGroup) => {
                        note_stragglers_once(&mut lingering, child_exited, pgid_signaled, child_pid);
                        if let Err(reason) =
                            signal_group_once(&mut pgid_signaled, &mut reaped, &mut pre_exit_code, child_pid)
                        {
                            let _ = reap_with_grace(
                                child_pid,
                                &mut reaped,
                                &mut pre_exit_code,
                                Duration::from_millis(50),
                            );
                            emit_status_event(&SupervisorEvent::Unconfirmed { reason });
                            return 1;
                        }
                    }
                    Ok(ControlCmd::CleanupAndReap) => {
                        note_stragglers_once(&mut lingering, child_exited, pgid_signaled, child_pid);
                        let sig_res =
                            signal_group_once(&mut pgid_signaled, &mut reaped, &mut pre_exit_code, child_pid);
                        let reap_res =
                            reap_with_grace(child_pid, &mut reaped, &mut pre_exit_code, cancel_grace);
                        if let Err(reason) = sig_res {
                            emit_status_event(&SupervisorEvent::Unconfirmed { reason });
                            return 1;
                        }
                        match reap_res {
                            Ok(exit_code) => emit_status_event(&SupervisorEvent::Reaped {
                                exit_code,
                                pgid_signaled,
                                lingering,
                            }),
                            Err(reason) => {
                                emit_status_event(&SupervisorEvent::Unconfirmed { reason })
                            }
                        }
                        return 0;
                    }
                    Ok(ControlCmd::Reap) => {
                        match reap_with_grace(child_pid, &mut reaped, &mut pre_exit_code, cancel_grace) {
                            Ok(exit_code) => emit_status_event(&SupervisorEvent::Reaped {
                                exit_code,
                                pgid_signaled,
                                lingering,
                            }),
                            Err(reason) => {
                                emit_status_event(&SupervisorEvent::Unconfirmed { reason })
                            }
                        }
                        return 0;
                    }
                    Ok(ControlCmd::Spawn { .. }) => {
                        let _ = signal_group_once(&mut pgid_signaled, &mut reaped, &mut pre_exit_code, child_pid);
                        let _ = reap_with_grace(child_pid, &mut reaped, &mut pre_exit_code, cancel_grace);
                        emit_status_event(&SupervisorEvent::Unconfirmed {
                            reason: "unexpected duplicate Spawn command".into(),
                        });
                        return 1;
                    }
                    Err(e) => {
                        let _ = signal_group_once(&mut pgid_signaled, &mut reaped, &mut pre_exit_code, child_pid);
                        let _ = reap_with_grace(child_pid, &mut reaped, &mut pre_exit_code, cancel_grace);
                        emit_status_event(&SupervisorEvent::Unconfirmed {
                            reason: format!("invalid control command JSON: {e}"),
                        });
                        return 1;
                    }
                }
            }
            if closed {
                if framer.has_trailing_partial() {
                    let _ = signal_group_once(&mut pgid_signaled, &mut reaped, &mut pre_exit_code, child_pid);
                    let _ = reap_with_grace(child_pid, &mut reaped, &mut pre_exit_code, cancel_grace);
                    emit_status_event(&SupervisorEvent::Unconfirmed {
                        reason: "truncated control command on EOF".into(),
                    });
                    return 1;
                }
                terminate_child(
                    false,
                    &mut pgid_signaled,
                    &mut reaped,
                    &mut pre_exit_code,
                    child_pid,
                    cancel_grace,
                );
                return 0;
            }

            if !child_exited {
                if timeout_dur.is_some_and(|dur| started.elapsed() >= dur) {
                    terminate_child(
                        true,
                        &mut pgid_signaled,
                        &mut reaped,
                        &mut pre_exit_code,
                        child_pid,
                        cancel_grace,
                    );
                    return 0;
                }
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                let rc = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        child_pid as libc::id_t,
                        &mut info,
                        libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                    )
                };
                if rc == 0 {
                    #[cfg(target_os = "linux")]
                    let exited_pid = unsafe { info.si_pid() };
                    #[cfg(not(target_os = "linux"))]
                    let exited_pid = info.si_pid;
                    if info.si_signo != 0 && exited_pid == child_pid {
                        child_exited = true;
                        drain_deadline = Some(Instant::now() + drain_grace);
                        emit_status_event(&SupervisorEvent::ChildExited);
                    }
                } else {
                    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if errno != libc::EINTR {
                        emit_status_event(&SupervisorEvent::Unconfirmed {
                            reason: format!(
                                "supervisor waitid failed: {}",
                                std::io::Error::from_raw_os_error(errno)
                            ),
                        });
                        return 1;
                    }
                }
            } else if drain_deadline.is_some_and(|d| Instant::now() >= d) {
                note_stragglers_once(&mut lingering, child_exited, pgid_signaled, child_pid);
                let sig_res =
                    signal_group_once(&mut pgid_signaled, &mut reaped, &mut pre_exit_code, child_pid);
                let reap_res =
                    reap_with_grace(child_pid, &mut reaped, &mut pre_exit_code, cancel_grace);
                if let Err(reason) = sig_res {
                    emit_status_event(&SupervisorEvent::Unconfirmed { reason });
                    return 1;
                }
                match reap_res {
                    Ok(exit_code) => emit_status_event(&SupervisorEvent::Reaped {
                        exit_code,
                        pgid_signaled,
                        lingering,
                    }),
                    Err(reason) => emit_status_event(&SupervisorEvent::Unconfirmed { reason }),
                }
                return 0;
            }

            let mut pfd = libc::pollfd {
                fd: CTRL_FD,
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            };
            let _ = unsafe { libc::poll(&mut pfd, 1, 10) };
        }
    }
}

#[cfg(all(test, unix))]
mod straggler_tests {
    use super::count_group_stragglers;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    fn spawn_group_leader(script: &str) -> Child {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().unwrap()
    }

    fn wait_for_count(pid: i32, want: u32) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let got = count_group_stragglers(pid, pid);
            if got == want || Instant::now() >= deadline {
                return got;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn counts_running_group_members_but_not_leader() {
        let mut leader = spawn_group_leader("sleep 30 & sleep 30 & wait");
        let pid = leader.id() as i32;
        let counted = wait_for_count(pid, 2);
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
        let _ = leader.wait();
        assert_eq!(counted, 2, "two running members, leader excluded");
        assert_eq!(wait_for_count(pid, 0), 0, "group must be empty after kill and reap");
    }

    #[test]
    fn exited_leader_alone_and_unreaped_zombies_are_not_counted() {
        let mut quick = spawn_group_leader("exit 0");
        let quick_pid = quick.id() as i32;
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(count_group_stragglers(quick_pid, quick_pid), 0);
        let _ = quick.wait();

        let mut zombie_parent = spawn_group_leader("sh -c 'exit 0' & exec sleep 30");
        let zp = zombie_parent.id() as i32;
        std::thread::sleep(Duration::from_millis(500));
        let counted = count_group_stragglers(zp, zp);
        unsafe {
            libc::killpg(zp, libc::SIGKILL);
        }
        let _ = zombie_parent.wait();
        assert_eq!(counted, 0, "unreaped zombie child must not count as a running straggler");
    }

    #[test]
    fn unknown_or_empty_group_counts_zero() {
        assert_eq!(count_group_stragglers(i32::MAX - 7, i32::MAX - 7), 0);
    }
}
