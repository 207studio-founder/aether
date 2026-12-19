use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::Instant;
use std::time::Duration;
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};

pub const SUPERVISOR_SUBCOMMAND: &str = "__supervise-exec";
#[cfg(unix)]
const MAX_SUPERVISOR_IPC_LINE: usize = 1024 * 1024;
#[cfg(unix)]
const CTRL_FD: libc::c_int = 3;
#[cfg(unix)]
const STATUS_FD: libc::c_int = 4;

#[cfg(unix)]
pub(crate) static SPAWN_FD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelScope {
    NoSubprocess,
    ProcessTree,
    DirectChildAndPinnedPgid,
}

impl CancelScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoSubprocess => "no_subprocess",
            Self::ProcessTree => "process_tree",
            Self::DirectChildAndPinnedPgid => "direct_child_and_pinned_pgid",
        }
    }

    pub fn full_tree_verified(self) -> bool {
        matches!(self, Self::NoSubprocess | Self::ProcessTree)
    }

    pub(crate) fn after_reap() -> Self {
        if cfg!(windows) {
            Self::ProcessTree
        } else {
            Self::DirectChildAndPinnedPgid
        }
    }
}

impl std::fmt::Display for CancelScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSubprocess => f.write_str("cancelled before subprocess launch"),
            Self::ProcessTree => f.write_str("full process tree verified terminated"),
            Self::DirectChildAndPinnedPgid => f.write_str(
                "direct child reaped, pinned PGID signaled, stdio EOF verified; detached setsid descendants unverified",
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorLauncher {
    SelfSubcommand { exe: PathBuf, subcommand: String },
    HelperBinary(PathBuf),
    Unavailable,
}

fn is_trusted_supervisor_bin(path: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&canonical).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = meta.permissions().mode();
        if mode & 0o002 != 0 || mode & 0o111 == 0 {
            return None;
        }
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid && meta.uid() != 0 {
            return None;
        }
        if let Some(parent) = canonical.parent() {
            let pmeta = std::fs::metadata(parent).ok()?;
            let pmode = pmeta.permissions().mode();
            if pmode & 0o002 != 0 && pmode & 0o1000 == 0 {
                return None;
            }
            if pmeta.uid() != euid && pmeta.uid() != 0 {
                return None;
            }
        }
    }
    Some(canonical)
}

impl SupervisorLauncher {
    pub fn self_subcommand() -> Self {
        match std::env::current_exe() {
            Ok(exe) => Self::SelfSubcommand {
                exe,
                subcommand: SUPERVISOR_SUBCOMMAND.to_string(),
            },
            Err(_) => Self::Unavailable,
        }
    }

    pub fn helper_binary(path: PathBuf) -> Self {
        Self::HelperBinary(path)
    }

    pub fn resolve_for_cli_binary() -> Self {
        if let Some(raw) = std::env::var_os("AETHER_SUPERVISOR_BIN").filter(|v| !v.is_empty()) {
            let candidate = PathBuf::from(raw);
            if let Some(trusted) = is_trusted_supervisor_bin(&candidate) {
                return Self::HelperBinary(trusted);
            }
        }
        Self::self_subcommand()
    }

    pub fn resolve_default() -> Self {
        let env_val = std::env::var_os("AETHER_SUPERVISOR_BIN");
        let exe = std::env::current_exe().ok();
        Self::resolve_with(env_val.as_deref(), exe.as_deref())
    }

    pub(crate) fn resolve_with(
        env_override: Option<&std::ffi::OsStr>,
        current_exe: Option<&Path>,
    ) -> Self {
        if let Some(raw) = env_override.filter(|v| !v.is_empty()) {
            let candidate = PathBuf::from(raw);
            if let Some(trusted) = is_trusted_supervisor_bin(&candidate) {
                return Self::HelperBinary(trusted);
            }
        }
        let exe_name = if cfg!(windows) {
            "aether-supervisor.exe"
        } else {
            "aether-supervisor"
        };
        if let Some(exe) = current_exe {
            if let Some(dir) = exe.parent() {
                let mut search_dirs: Vec<&Path> = vec![dir];
                if let Some(parent_dir) = dir.parent() {
                    search_dirs.push(parent_dir);
                }
                let in_build_out = dir.file_name().and_then(|s| s.to_str()) == Some("out")
                    && dir
                        .ancestors()
                        .nth(3)
                        .and_then(|p| p.file_name())
                        .and_then(|s| s.to_str())
                        == Some("build");
                if let Some(profile_dir) = in_build_out.then(|| dir.ancestors().nth(4)).flatten() {
                    search_dirs.push(profile_dir);
                }
                for candidate_dir in &search_dirs {
                    let candidate = candidate_dir.join(exe_name);
                    if candidate.is_file() {
                        return Self::HelperBinary(candidate);
                    }
                }
                let cli_name = if cfg!(windows) { "aether.exe" } else { "aether" };
                for candidate_dir in &search_dirs {
                    let candidate = candidate_dir.join(cli_name);
                    if candidate.is_file() {
                        return Self::SelfSubcommand {
                            exe: candidate,
                            subcommand: SUPERVISOR_SUBCOMMAND.to_string(),
                        };
                    }
                }
            }
            if exe
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| stem == "aether")
            {
                return Self::SelfSubcommand {
                    exe: exe.to_path_buf(),
                    subcommand: SUPERVISOR_SUBCOMMAND.to_string(),
                };
            }
        }
        Self::Unavailable
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub timeout_ms: u64,
    pub cancel_grace_ms: u64,
    pub drain_grace_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlCmd {
    Spawn { spec: SpawnSpec },
    KillGroup,
    CleanupAndReap,
    Reap,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SupervisorEvent {
    Spawned,
    ChildExited,
    Reaped {
        exit_code: i32,
        pgid_signaled: bool,
        #[serde(default)]
        lingering: u32,
    },
    Cancelled {
        direct_child_reaped: bool,
        pgid_signaled: bool,
        full_tree_verified: bool,
        scope: CancelScope,
    },
    TimedOut {
        direct_child_reaped: bool,
        pgid_signaled: bool,
        full_tree_verified: bool,
        scope: CancelScope,
    },
    Unconfirmed {
        reason: String,
    },
}

pub struct LineFramer {
    buf: Vec<u8>,
    max_bytes: usize,
}

impl LineFramer {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_bytes,
        }
    }

    pub fn has_trailing_partial(&self) -> bool {
        !self.buf.is_empty()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>, String> {
        if self.buf.len().saturating_add(chunk.len()) > self.max_bytes {
            return Err("IPC line exceeded maximum frame size".into());
        }
        self.buf.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.buf.drain(..=pos).collect();
            let text = String::from_utf8(raw[..raw.len() - 1].to_vec())
                .map_err(|e| format!("invalid UTF-8 in IPC frame: {e}"))?;
            let trimmed = text.trim_end_matches('\r').trim();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_string());
            }
        }
        Ok(lines)
    }
}

pub struct SupervisedProcess {
    #[cfg(unix)]
    helper: Child,
    #[cfg(unix)]
    ctrl_w: Option<tokio::fs::File>,
    #[cfg(unix)]
    status_r: Option<tokio::fs::File>,
    #[cfg(unix)]
    framer: LineFramer,
    #[cfg(unix)]
    queued_lines: VecDeque<String>,
    #[cfg(windows)]
    win: WinState,
    cancel_sent: bool,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
}

impl SupervisedProcess {
    pub async fn spawn(
        launcher: &SupervisorLauncher,
        spec: SpawnSpec,
        pipe_stdin: bool,
    ) -> Result<Self, String> {
        #[cfg(windows)]
        {
            Self::spawn_in_job_object(launcher, spec, pipe_stdin).await
        }
        #[cfg(unix)]
        {
            use std::os::unix::io::FromRawFd;
            let (program, fixed_args): (&Path, Vec<&str>) = match launcher {
                SupervisorLauncher::SelfSubcommand { exe, subcommand } => {
                    (exe.as_path(), vec![subcommand.as_str()])
                }
                SupervisorLauncher::HelperBinary(path) => (path.as_path(), Vec::new()),
                SupervisorLauncher::Unavailable => {
                    return Err("supervisor helper binary is unavailable".into());
                }
            };

            let (mut helper, ctrl_w_fd, status_r_fd) = {
                let _lock = SPAWN_FD_LOCK
                    .lock()
                    .map_err(|_| "supervisor spawn fd lock poisoned".to_string())?;
                let (ctrl_r, ctrl_w) = create_cloexec_pipe()?;
                let ctrl_r = ensure_fd_above_4(ctrl_r)?;
                let (status_r, status_w) = create_cloexec_pipe()?;
                let status_w = ensure_fd_above_4(status_w)?;
                let ctrl_r_raw = ctrl_r.fd();
                let status_w_raw = status_w.fd();
                let (max_fd, extra_high_fds) = compute_fd_sweep_plan();

                let mut cmd = tokio::process::Command::new(program);
                cmd.args(fixed_args)
                    .stdin(if pipe_stdin {
                        std::process::Stdio::piped()
                    } else {
                        std::process::Stdio::null()
                    })
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(false);

                unsafe {
                    cmd.pre_exec(move || {
                        if libc::setpgid(0, 0) != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        setup_helper_ipc_fds(ctrl_r_raw, status_w_raw, max_fd, &extra_high_fds)
                    });
                }

                let helper = cmd.spawn().map_err(|e| format!("spawn supervisor: {e}"))?;
                drop(ctrl_r);
                drop(status_w);
                (helper, ctrl_w.into_raw_fd(), status_r.into_raw_fd())
            };

            let ctrl_w = unsafe { tokio::fs::File::from_raw_fd(ctrl_w_fd) };
            let status_r = unsafe { tokio::fs::File::from_raw_fd(status_r_fd) };
            let stdin = helper.stdin.take();
            let stdout = helper.stdout.take();
            let stderr = helper.stderr.take();

            let mut sup = Self {
                helper,
                ctrl_w: Some(ctrl_w),
                status_r: Some(status_r),
                framer: LineFramer::new(MAX_SUPERVISOR_IPC_LINE),
                queued_lines: VecDeque::new(),
                cancel_sent: false,
                stdin,
                stdout,
                stderr,
            };

            sup.send_cmd(&ControlCmd::Spawn { spec }).await?;
            let spawn_wait = tokio::time::timeout(Duration::from_secs(5), sup.next_event())
                .await
                .map_err(|_| "timed out waiting for supervisor Spawned event".to_string())?;
            match spawn_wait? {
                Some(SupervisorEvent::Spawned) => Ok(sup),
                Some(SupervisorEvent::Unconfirmed { reason }) => {
                    sup.close_ctrl();
                    sup.wait_helper_exit(Duration::from_millis(500)).await;
                    Err(reason)
                }
                Some(other) => {
                    sup.close_ctrl();
                    sup.wait_helper_exit(Duration::from_millis(500)).await;
                    Err(format!("unexpected supervisor startup event: {other:?}"))
                }
                None => {
                    sup.close_ctrl();
                    sup.wait_helper_exit(Duration::from_millis(500)).await;
                    Err("supervisor exited before confirming spawn".into())
                }
            }
        }
    }

    #[cfg(windows)]
    async fn spawn_in_job_object(
        launcher: &SupervisorLauncher,
        spec: SpawnSpec,
        pipe_stdin: bool,
    ) -> Result<Self, String> {
        if matches!(launcher, SupervisorLauncher::Unavailable) {
            return Err("supervisor helper binary is unavailable".into());
        }
        let SpawnSpec {
            program,
            args,
            cwd,
            env,
            timeout_ms,
            cancel_grace_ms,
            drain_grace_ms,
        } = spec;
        let mut cmd = tokio::process::Command::new(&program);
        match crate::shell::windows_raw_args(&program, &args) {
            Some(raw) => {
                for fragment in raw {
                    cmd.raw_arg(fragment);
                }
            }
            None => {
                cmd.args(&args);
            }
        }
        cmd.current_dir(&cwd)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(if pipe_stdin {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(false);
        let (mut child, job) = crate::job::wrap_child_in_kill_on_close_job(&mut cmd, 0)
            .map_err(|e| format!("spawn supervised child: {e}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let deadline = (timeout_ms > 0)
            .then(|| tokio::time::Instant::now() + Duration::from_millis(timeout_ms));
        Ok(Self {
            win: WinState {
                job,
                child,
                deadline,
                cancel_grace: Duration::from_millis(cancel_grace_ms.max(100)),
                drain_grace: Duration::from_millis(drain_grace_ms.max(50)),
                phase: WinPhase::Running,
                exit_code: None,
                signaled: false,
                lingering: 0,
                events: VecDeque::new(),
            },
            cancel_sent: false,
            stdin,
            stdout,
            stderr,
        })
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.stderr.take()
    }

    pub fn close_ctrl(&mut self) {
        #[cfg(unix)]
        {
            self.ctrl_w = None;
        }
        #[cfg(windows)]
        {
            self.win.terminate_now();
        }
    }

    pub async fn send_cmd(&mut self, cmd: &ControlCmd) -> Result<(), String> {
        #[cfg(windows)]
        {
            self.win.apply_cmd(cmd).await
        }
        #[cfg(unix)]
        {
            let Some(ctrl) = self.ctrl_w.as_mut() else {
                return Err("supervisor control pipe already closed".into());
            };
            let mut bytes = serde_json::to_vec(cmd).map_err(|e| e.to_string())?;
            bytes.push(b'\n');
            ctrl.write_all(&bytes).await.map_err(|e| e.to_string())?;
            ctrl.flush().await.map_err(|e| e.to_string())?;
            Ok(())
        }
    }

    pub async fn send_cancel_once(&mut self) -> Result<(), String> {
        if self.cancel_sent {
            return Ok(());
        }
        self.cancel_sent = true;
        self.send_cmd(&ControlCmd::Cancel).await
    }

    pub async fn next_event(&mut self) -> Result<Option<SupervisorEvent>, String> {
        #[cfg(windows)]
        {
            self.win.next_event().await
        }
        #[cfg(unix)]
        {
            loop {
                if let Some(line) = self.queued_lines.pop_front() {
                    let ev: SupervisorEvent = serde_json::from_str(&line)
                        .map_err(|e| format!("invalid supervisor event JSON: {e}"))?;
                    return Ok(Some(ev));
                }
                let Some(status_r) = self.status_r.as_mut() else {
                    if self.framer.has_trailing_partial() {
                        return Err("truncated supervisor event on EOF".into());
                    }
                    return Ok(None);
                };
                let mut tmp = [0u8; 4096];
                let n = status_r.read(&mut tmp).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    self.status_r = None;
                    if self.framer.has_trailing_partial() {
                        return Err("truncated supervisor event on EOF".into());
                    }
                    return Ok(None);
                }
                let parsed = self.framer.push(&tmp[..n])?;
                self.queued_lines.extend(parsed);
            }
        }
    }

    #[cfg(unix)]
    pub async fn wait_helper_exit(&mut self, grace: Duration) {
        self.close_ctrl();
        if tokio::time::timeout(grace, self.helper.wait()).await.is_err() {
            let _ = self.helper.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(250), self.helper.wait()).await;
        }
    }

    #[cfg(windows)]
    pub async fn wait_helper_exit(&mut self, grace: Duration) {
        self.close_ctrl();
        if tokio::time::timeout(grace, self.win.child.wait()).await.is_err() {
            let _ = self.win.child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(250), self.win.child.wait()).await;
        }
    }
}

impl Drop for SupervisedProcess {
    fn drop(&mut self) {
        self.close_ctrl();
    }
}

#[cfg(unix)]
struct FdGuard(Option<libc::c_int>);

#[cfg(unix)]
impl FdGuard {
    fn fd(&self) -> libc::c_int {
        self.0.unwrap_or(-1)
    }

    fn into_raw_fd(mut self) -> libc::c_int {
        self.0.take().unwrap_or(-1)
    }
}

#[cfg(unix)]
impl Drop for FdGuard {
    fn drop(&mut self) {
        if let Some(fd) = self.0.take() {
            if fd >= 0 {
                unsafe {
                    libc::close(fd);
                }
            }
        }
    }
}

#[cfg(unix)]
fn set_fd_cloexec(fd: libc::c_int, cloexec: bool) -> std::io::Result<()> {
    let flags = if cloexec { libc::FD_CLOEXEC } else { 0 };
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags) };
    if rc == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn create_cloexec_pipe() -> Result<(FdGuard, FdGuard), String> {
    let mut fds = [-1 as libc::c_int; 2];
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
        }
        Ok((FdGuard(Some(fds[0])), FdGuard(Some(fds[1]))))
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(format!("pipe failed: {}", std::io::Error::last_os_error()));
        }
        let r = FdGuard(Some(fds[0]));
        let w = FdGuard(Some(fds[1]));
        set_fd_cloexec(r.fd(), true).map_err(|e| format!("fcntl cloexec read end: {e}"))?;
        set_fd_cloexec(w.fd(), true).map_err(|e| format!("fcntl cloexec write end: {e}"))?;
        Ok((r, w))
    }
}

#[cfg(unix)]
fn dup_above_5(fd: libc::c_int) -> std::io::Result<libc::c_int> {
    loop {
        let new_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 5) };
        if new_fd >= 0 {
            return Ok(new_fd);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

#[cfg(unix)]
fn dup2_retry(src: libc::c_int, dst: libc::c_int) -> std::io::Result<()> {
    loop {
        let rc = unsafe { libc::dup2(src, dst) };
        if rc >= 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

#[cfg(unix)]
fn ensure_fd_above_4(guard: FdGuard) -> Result<FdGuard, String> {
    if guard.fd() > STATUS_FD {
        return Ok(guard);
    }
    let duped = dup_above_5(guard.fd()).map_err(|e| format!("fcntl dup_above_5 failed: {e}"))?;
    drop(guard);
    Ok(FdGuard(Some(duped)))
}

#[cfg(unix)]
unsafe fn setup_helper_ipc_fds(
    ctrl_r: libc::c_int,
    status_w: libc::c_int,
    max_fd: libc::c_int,
    extra_high_fds: &[libc::c_int],
) -> std::io::Result<()> {
    let mut cr = ctrl_r;
    let mut sw = status_w;
    if cr == STATUS_FD {
        cr = dup_above_5(cr)?;
    }
    if sw == CTRL_FD {
        sw = dup_above_5(sw)?;
    }
    if cr != CTRL_FD {
        dup2_retry(cr, CTRL_FD)?;
    }
    if sw != STATUS_FD {
        dup2_retry(sw, STATUS_FD)?;
    }
    set_fd_cloexec(CTRL_FD, false)?;
    set_fd_cloexec(STATUS_FD, false)?;
    for fd in 5..max_fd {
        let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    for &fd in extra_high_fds {
        if fd >= max_fd {
            let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    Ok(())
}

#[cfg(all(unix, test))]
pub(crate) fn compute_fd_sweep_limit() -> libc::c_int {
    compute_fd_sweep_plan().0
}

#[cfg(unix)]
pub(crate) fn compute_fd_sweep_plan() -> (libc::c_int, Vec<libc::c_int>) {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) };
    let rlim_floor = if rc == 0 && rl.rlim_cur > 0 {
        rl.rlim_cur.min(16384) as libc::c_int
    } else {
        1024
    };
    let fd_dir = if cfg!(target_os = "macos") {
        Path::new("/dev/fd")
    } else {
        Path::new("/proc/self/fd")
    };
    let mut highest_open: libc::c_int = 0;
    let mut extra_high = Vec::new();
    if let Ok(entries) = std::fs::read_dir(fd_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if let Ok(fd) = name.parse::<libc::c_int>() {
                    if fd > highest_open {
                        highest_open = fd;
                    }
                    if fd >= 65536 {
                        extra_high.push(fd);
                    }
                }
            }
        }
    }
    let limit = rlim_floor.max(highest_open.saturating_add(64)).min(65536);
    (limit, extra_high)
}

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

#[cfg(windows)]
const JOB_TERMINATE_EXIT_CODE: u32 = 1;
#[cfg(windows)]
const LINGERING_STABILIZE_MAX: Duration = Duration::from_millis(100);
#[cfg(windows)]
const LINGERING_STABILIZE_STEP: Duration = Duration::from_millis(10);
#[cfg(windows)]
const JOB_POLL_STEP: Duration = Duration::from_millis(5);

#[cfg(windows)]
#[derive(Clone, Copy)]
enum WinPhase {
    Running,
    Exited { drain_deadline: tokio::time::Instant },
    Finished,
}

#[cfg(windows)]
enum WinStep {
    Exited(std::io::Result<std::process::ExitStatus>),
    TimedOut,
}

#[cfg(windows)]
struct WinState {
    job: crate::job::WindowsJobGuard,
    child: Child,
    deadline: Option<tokio::time::Instant>,
    cancel_grace: Duration,
    drain_grace: Duration,
    phase: WinPhase,
    exit_code: Option<i32>,
    signaled: bool,
    lingering: u32,
    events: VecDeque<SupervisorEvent>,
}

#[cfg(windows)]
impl WinState {
    fn terminate_now(&mut self) {
        if !self.signaled && self.job.terminate(JOB_TERMINATE_EXIT_CODE).is_ok() {
            self.signaled = true;
        }
    }

    fn signal_job_once(&mut self) -> Result<(), String> {
        if self.signaled {
            return Ok(());
        }
        if let Err(e) = self.job.terminate(JOB_TERMINATE_EXIT_CODE) {
            let active = self
                .job
                .active_processes()
                .map_err(|q| format!("TerminateJobObject failed: {e}; job query failed: {q}"))?;
            if active != 0 {
                return Err(format!("TerminateJobObject failed: {e}"));
            }
        }
        self.signaled = true;
        Ok(())
    }

    async fn stable_active_count(&self) -> u32 {
        let Ok(mut last) = self.job.active_processes() else {
            return 0;
        };
        if last == 0 {
            return 0;
        }
        let deadline = tokio::time::Instant::now() + LINGERING_STABILIZE_MAX;
        loop {
            tokio::time::sleep(LINGERING_STABILIZE_STEP).await;
            let Ok(now) = self.job.active_processes() else {
                return last;
            };
            if now == last || tokio::time::Instant::now() >= deadline {
                return now;
            }
            last = now;
        }
    }

    async fn note_stragglers_once(&mut self) {
        if matches!(self.phase, WinPhase::Exited { .. }) && !self.signaled {
            self.lingering = self.stable_active_count().await;
        }
    }

    async fn terminate_verified(&mut self) -> Result<(), String> {
        self.signal_job_once()?;
        let deadline = tokio::time::Instant::now() + self.cancel_grace;
        loop {
            let active = self
                .job
                .active_processes()
                .map_err(|e| format!("QueryInformationJobObject failed: {e}"))?;
            if active == 0 {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "{active} process(es) still active in job object {}ms after termination",
                    self.cancel_grace.as_millis()
                ));
            }
            tokio::time::sleep(JOB_POLL_STEP).await;
        }
    }

    async fn reap_direct_child(&mut self) -> Result<i32, String> {
        if let Some(code) = self.exit_code {
            return Ok(code);
        }
        match tokio::time::timeout(self.cancel_grace, self.child.wait()).await {
            Ok(Ok(status)) => {
                let code = status.code().unwrap_or(-1);
                self.exit_code = Some(code);
                Ok(code)
            }
            Ok(Err(e)) => Err(format!("waiting for direct child failed: {e}")),
            Err(_) => Err(format!(
                "direct child did not exit within {}ms grace",
                self.cancel_grace.as_millis()
            )),
        }
    }

    fn finish_with(&mut self, ev: SupervisorEvent) {
        self.events.push_back(ev);
        self.phase = WinPhase::Finished;
    }

    async fn terminate_and_report(&mut self, is_timeout: bool) {
        let outcome = match self.terminate_verified().await {
            Ok(()) => self.reap_direct_child().await.map(|_| ()),
            Err(reason) => Err(reason),
        };
        let ev = match outcome {
            Err(reason) => SupervisorEvent::Unconfirmed { reason },
            Ok(()) if is_timeout => SupervisorEvent::TimedOut {
                direct_child_reaped: true,
                pgid_signaled: true,
                full_tree_verified: true,
                scope: CancelScope::ProcessTree,
            },
            Ok(()) => SupervisorEvent::Cancelled {
                direct_child_reaped: true,
                pgid_signaled: true,
                full_tree_verified: true,
                scope: CancelScope::ProcessTree,
            },
        };
        self.finish_with(ev);
    }

    async fn cleanup_and_reap(&mut self) {
        self.note_stragglers_once().await;
        let outcome = match self.terminate_verified().await {
            Ok(()) => self.reap_direct_child().await,
            Err(reason) => Err(reason),
        };
        let ev = match outcome {
            Ok(exit_code) => SupervisorEvent::Reaped {
                exit_code,
                pgid_signaled: self.signaled,
                lingering: self.lingering,
            },
            Err(reason) => SupervisorEvent::Unconfirmed { reason },
        };
        self.finish_with(ev);
    }

    async fn reap_without_kill(&mut self) {
        let ev = match self.reap_direct_child().await {
            Ok(exit_code) => SupervisorEvent::Reaped {
                exit_code,
                pgid_signaled: self.signaled,
                lingering: self.lingering,
            },
            Err(reason) => SupervisorEvent::Unconfirmed { reason },
        };
        self.finish_with(ev);
    }

    async fn apply_cmd(&mut self, cmd: &ControlCmd) -> Result<(), String> {
        if matches!(self.phase, WinPhase::Finished) {
            return Err("supervisor control pipe already closed".into());
        }
        match cmd {
            ControlCmd::Cancel => self.terminate_and_report(false).await,
            ControlCmd::KillGroup => {
                self.note_stragglers_once().await;
                if let Err(reason) = self.terminate_verified().await {
                    self.finish_with(SupervisorEvent::Unconfirmed { reason });
                }
            }
            ControlCmd::CleanupAndReap => self.cleanup_and_reap().await,
            ControlCmd::Reap => self.reap_without_kill().await,
            ControlCmd::Spawn { .. } => {
                self.terminate_now();
                self.finish_with(SupervisorEvent::Unconfirmed {
                    reason: "unexpected duplicate Spawn command".into(),
                });
            }
        }
        Ok(())
    }

    async fn next_event(&mut self) -> Result<Option<SupervisorEvent>, String> {
        loop {
            if let Some(ev) = self.events.pop_front() {
                return Ok(Some(ev));
            }
            match self.phase {
                WinPhase::Finished => return Ok(None),
                WinPhase::Running => {
                    let step = match self.deadline {
                        Some(deadline) => tokio::select! {
                            status = self.child.wait() => WinStep::Exited(status),
                            _ = tokio::time::sleep_until(deadline) => WinStep::TimedOut,
                        },
                        None => WinStep::Exited(self.child.wait().await),
                    };
                    match step {
                        WinStep::Exited(Ok(status)) => {
                            self.exit_code = Some(status.code().unwrap_or(-1));
                            self.phase = WinPhase::Exited {
                                drain_deadline: tokio::time::Instant::now() + self.drain_grace,
                            };
                            return Ok(Some(SupervisorEvent::ChildExited));
                        }
                        WinStep::Exited(Err(e)) => {
                            self.terminate_now();
                            self.finish_with(SupervisorEvent::Unconfirmed {
                                reason: format!("waiting for supervised child failed: {e}"),
                            });
                        }
                        WinStep::TimedOut => self.terminate_and_report(true).await,
                    }
                }
                WinPhase::Exited { drain_deadline } => {
                    tokio::time::sleep_until(drain_deadline).await;
                    self.cleanup_and_reap().await;
                }
            }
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
