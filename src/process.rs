use serde::Serialize;
use std::path::Path;
use std::{
    fs,
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Verifier isolation backends, selected by host OS and never by the job.
enum Backend {
    /// macOS `sandbox-exec` with a deny-default Seatbelt profile.
    Seatbelt,
    /// Linux bubblewrap: unshared namespaces, read-only system binds, writable candidate.
    Bubblewrap(PathBuf),
}

fn select_backend() -> Result<Backend, String> {
    if cfg!(target_os = "macos") {
        return Ok(Backend::Seatbelt);
    }
    if cfg!(target_os = "linux") {
        for candidate in ["/usr/bin/bwrap", "/usr/local/bin/bwrap", "/bin/bwrap"] {
            if Path::new(candidate).is_file() {
                return Ok(Backend::Bubblewrap(candidate.into()));
            }
        }
        return Err("sandbox unavailable: bubblewrap (bwrap) is not installed; the verifier never runs unsandboxed".into());
    }
    Err("sandbox unavailable: execution is supported only on macOS (Seatbelt) and Linux (bubblewrap)".into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SystemEntry {
    Dir(PathBuf),
    Symlink { link: PathBuf, target: PathBuf },
}

fn validate_path_str(path: &Path, require_absolute: bool) -> Result<String, String> {
    let s = path.to_str().ok_or("non-UTF8 sandbox path")?;
    if s.contains(['\n', '\r', '\0']) || s.is_empty() || (require_absolute && !path.is_absolute()) {
        return Err("invalid sandbox path".into());
    }
    Ok(s.to_owned())
}

fn discover_system_entries() -> Result<Vec<SystemEntry>, String> {
    let mut entries = Vec::new();
    for dir in [
        "/usr", "/lib", "/lib64", "/lib32", "/bin", "/sbin", "/etc", "/opt", "/nix",
    ] {
        let Ok(meta) = fs::symlink_metadata(dir) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            // Preserve merged-/usr symlinks (e.g. /lib -> usr/lib) instead of
            // bind-mounting a host symlink target on newer bubblewrap releases.
            if Path::new(dir).is_dir() {
                let target = fs::read_link(dir).map_err(|e| format!("sandbox link {dir}: {e}"))?;
                entries.push(SystemEntry::Symlink {
                    link: PathBuf::from(dir),
                    target,
                });
            }
        } else if meta.is_dir() {
            entries.push(SystemEntry::Dir(PathBuf::from(dir)));
        }
    }
    Ok(entries)
}

/// bubblewrap arguments mirroring the Seatbelt profile: read-only system
/// directories that exist on this host (preserving merged-/usr symlinks),
/// the executable, launcher and explicit external files read-only, only the
/// candidate writable, inert read-only tmpfs home, no network or other
/// inherited namespaces. Pure given resolved host system entries.
pub fn bubblewrap_args(
    root: &Path,
    executable: &Path,
    launcher: &Path,
    files: &[PathBuf],
) -> Result<Vec<String>, String> {
    let system_entries = discover_system_entries()?;
    bubblewrap_args_with_entries(root, executable, launcher, files, &system_entries)
}

fn bubblewrap_args_with_entries(
    root: &Path,
    executable: &Path,
    launcher: &Path,
    files: &[PathBuf],
    system_entries: &[SystemEntry],
) -> Result<Vec<String>, String> {
    let mut args: Vec<String> = ["--unshare-all", "--die-with-parent", "--new-session"]
        .map(String::from)
        .to_vec();
    args.extend(["--dev", "/dev", "--proc", "/proc"].map(String::from));
    let mut bound_dirs = Vec::new();
    for entry in system_entries {
        match entry {
            SystemEntry::Dir(dir) => {
                let s = validate_path_str(dir, true)?;
                args.extend(["--ro-bind".into(), s.clone(), s]);
                bound_dirs.push(dir.as_path());
            }
            SystemEntry::Symlink { link, target } => {
                args.extend([
                    "--symlink".into(),
                    validate_path_str(target, false)?,
                    validate_path_str(link, true)?,
                ]);
            }
        }
    }
    for file in [executable, launcher]
        .into_iter()
        .chain(files.iter().map(PathBuf::as_path))
    {
        let p = validate_path_str(file, true)?;
        // Avoid redundant nested bind mounts inside an already read-only system directory.
        if !bound_dirs.iter().any(|dir| file.starts_with(dir)) {
            args.extend(["--ro-bind".into(), p.clone(), p]);
        }
    }
    let root = validate_path_str(root, true)?;
    args.extend(["--bind".into(), root.clone(), root.clone()]);
    args.extend(["--chdir".into(), root]);
    // Mount a dedicated tmpfs at /var/empty so --remount-ro has a real mount point.
    args.extend(["--tmpfs", "/var/empty", "--remount-ro", "/var/empty"].map(String::from));
    Ok(args)
}

#[derive(Debug, Serialize)]
pub struct ProcessResult {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub output_limit: bool,
}
fn literal(path: &Path) -> Result<String, String> {
    let s = path.to_str().ok_or("non-UTF8 sandbox path")?;
    if s.contains(['\n', '\r', '\0']) {
        return Err("invalid sandbox path".into());
    }
    Ok(format!(
        "\"{}\"",
        s.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}
const MAX_PIPE_BYTES: usize = 128 * 1024;
const POST_EXIT_DRAIN_GRACE: Duration = Duration::from_millis(250);
const MAX_IDLE_POLL_MS: u64 = 50;

#[derive(Clone, Copy)]
enum PipeKind {
    Launch,
    Stdout,
    Stderr,
}

struct PipeSlot<R> {
    reader: Option<R>,
    buf: Vec<u8>,
}

impl<R: Read + std::os::fd::AsRawFd> PipeSlot<R> {
    fn new(reader: R) -> Self {
        Self {
            reader: Some(reader),
            buf: Vec::new(),
        }
    }

    fn raw_fd(&self) -> Option<i32> {
        self.reader.as_ref().map(std::os::fd::AsRawFd::as_raw_fd)
    }

    fn close(&mut self) {
        self.reader = None;
    }

    fn read_once(&mut self, scratch: &mut [u8; 8192]) -> std::io::Result<bool> {
        let Some(reader) = self.reader.as_mut() else {
            return Ok(false);
        };
        match reader.read(scratch) {
            Ok(0) => {
                self.reader = None;
                Ok(false)
            }
            Ok(n) => {
                let remaining = MAX_PIPE_BYTES.saturating_sub(self.buf.len());
                self.buf.extend_from_slice(&scratch[..n.min(remaining)]);
                if n > remaining {
                    self.reader = None;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => Ok(false),
            Err(error) => Err(error),
        }
    }
}

struct PipeSet {
    launch: PipeSlot<std::os::unix::net::UnixStream>,
    stdout: PipeSlot<std::process::ChildStdout>,
    stderr: PipeSlot<std::process::ChildStderr>,
}

impl PipeSet {
    fn new(
        launch: std::os::unix::net::UnixStream,
        stdout: std::process::ChildStdout,
        stderr: std::process::ChildStderr,
    ) -> Self {
        Self {
            launch: PipeSlot::new(launch),
            stdout: PipeSlot::new(stdout),
            stderr: PipeSlot::new(stderr),
        }
    }

    fn has_open(&self) -> bool {
        self.launch.reader.is_some() || self.stdout.reader.is_some() || self.stderr.reader.is_some()
    }

    fn close_all(&mut self) {
        self.launch.close();
        self.stdout.close();
        self.stderr.close();
    }

    fn build_pollfds(&self) -> ([libc::pollfd; 3], [PipeKind; 3], usize) {
        let mut pollfds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 3];
        let mut kinds = [PipeKind::Launch; 3];
        let mut count = 0;
        for (kind, fd) in [
            (PipeKind::Launch, self.launch.raw_fd()),
            (PipeKind::Stdout, self.stdout.raw_fd()),
            (PipeKind::Stderr, self.stderr.raw_fd()),
        ] {
            if let Some(fd) = fd {
                pollfds[count] = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                kinds[count] = kind;
                count += 1;
            }
        }
        (pollfds, kinds, count)
    }

    fn read_kind(&mut self, kind: PipeKind, scratch: &mut [u8; 8192]) -> Result<bool, String> {
        match kind {
            PipeKind::Launch => self
                .launch
                .read_once(scratch)
                .map_err(|e| format!("verifier launch channel failed: {e}")),
            PipeKind::Stdout => self.stdout.read_once(scratch).map_err(|e| e.to_string()),
            PipeKind::Stderr => self.stderr.read_once(scratch).map_err(|e| e.to_string()),
        }
    }
}

fn kill_group(pid: i32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

fn kill_and_reap(
    child: &mut std::process::Child,
    pid: i32,
) -> std::io::Result<std::process::ExitStatus> {
    kill_group(pid);
    let _ = child.kill();
    child.wait()
}

/// Run only user-selected verifier argv. macOS Seatbelt is a required boundary;
/// unsupported hosts fail closed rather than silently running unsandboxed.
/// `launcher` must be the trusted Zeus executable, selected by the host (never
/// by the candidate/model). Its native exec helper runs inside Seatbelt and
/// reports launch errors over a private close-on-exec channel.
pub fn verify(
    argv: &[String],
    cwd: &Path,
    timeout_secs: u64,
    launcher: &Path,
) -> Result<ProcessResult, String> {
    if argv.is_empty()
        || argv.len() > 128
        || argv.iter().any(|a| a.len() > 32768 || a.contains('\0'))
    {
        return Err("invalid verifier argv".into());
    }
    if !(1..=120).contains(&timeout_secs) {
        return Err("verifier timeout must be 1..120 seconds".into());
    }
    let backend = select_backend()?;
    verify_sandboxed(argv, cwd, timeout_secs, launcher, backend)
}

fn verify_sandboxed(
    argv: &[String],
    cwd: &Path,
    timeout_secs: u64,
    launcher: &Path,
    backend: Backend,
) -> Result<ProcessResult, String> {
    use std::os::{fd::AsRawFd, unix::net::UnixStream};
    let root = fs::canonicalize(cwd).map_err(|e| e.to_string())?;
    let launcher = fs::canonicalize(launcher).map_err(|e| format!("verifier launcher: {e}"))?;
    if launcher.starts_with(&root) {
        return Err("verifier launcher must be outside candidate".into());
    }
    let executable = Path::new(&argv[0]);
    if !executable.is_absolute() {
        return Err("verifier executable must be absolute".into());
    }
    let executable = fs::canonicalize(executable).map_err(|e| e.to_string())?;
    if executable.starts_with(&root) {
        return Err("verifier executable must be outside candidate".into());
    }
    let tmp = root.join(".native-tmp");
    if let Ok(meta) = fs::symlink_metadata(&tmp) {
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err("unsafe verifier scratch path".into());
        }
    }
    fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    // Explicit external regular-file arguments (e.g. immutable check.py) can be read, not modified.
    let mut external_files = Vec::new();
    for arg in &argv[1..] {
        let path = PathBuf::from(arg);
        if path.is_absolute() && path.is_file() {
            external_files.push(fs::canonicalize(path).map_err(|e| e.to_string())?);
        }
    }
    let mut command = match &backend {
        Backend::Bubblewrap(bwrap) => {
            let mut command = Command::new(bwrap);
            command.args(bubblewrap_args(
                &root,
                &executable,
                &launcher,
                &external_files,
            )?);
            command
        }
        Backend::Seatbelt => {
            let mut command = Command::new("/usr/bin/sandbox-exec");
            command.args([
                "-p",
                &seatbelt_profile(&root, &executable, &launcher, &external_files)?,
            ]);
            command
        }
    };
    // Private launch-status channel, not stdout/stderr or a candidate file.
    // The native helper closes this descriptor on successful exec. The target
    // and all of its descendants therefore cannot forge launch diagnostics.
    let (launch_reader, launch_writer) = UnixStream::pair().map_err(|e| e.to_string())?;
    let launch_fd = launch_writer.as_raw_fd();
    command
        .arg(&launcher)
        .arg("--internal-verifier-exec")
        .arg(launch_fd.to_string())
        .arg(&executable)
        .args(&argv[1..])
        .current_dir(&root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin")
        // Never use a writable candidate directory for interpreter startup.
        // No read/write sandbox grant is added for this inert system home.
        .env("HOME", "/var/empty")
        .env("TMPDIR", &tmp)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        // Disable Python user-site startup explicitly. Also keep cwd
        // off Python's implicit import path (3.11+); explicit trusted wrappers
        // remain responsible for imports and other interpreter-specific flags.
        .env("PYTHONNOUSERSITE", "1")
        .env("PYTHONSAFEPATH", "1")
        .env("LANG", "en_US.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    supervise(
        command,
        launch_fd,
        launch_reader,
        launch_writer,
        timeout_secs,
    )
}

/// macOS Seatbelt profile: deny-default, no network, no Mach/XPC lookups,
/// read-only system directories plus the executable, launcher and explicit
/// external files, and writes restricted to the candidate and `/dev/null`.
pub fn seatbelt_profile(
    root: &Path,
    executable: &Path,
    launcher: &Path,
    external_files: &[PathBuf],
) -> Result<String, String> {
    // Deny Mach lookups by default so sandboxed verifiers cannot reach
    // user-session Mach/XPC services (e.g. pasteboard, launchservicesd).
    let mut profile = String::from(
        "(version 1)(deny default)(allow process*)(allow sysctl-read)(allow file-read-metadata)",
    );
    // System executables need root-directory reads at startup. Literal means only
    // that directory, not its descendants (in particular not users' homes).
    profile.push_str("(allow file-read-data (literal \"/\"))");
    for path in [
        "/System",
        "/Library",
        "/usr",
        "/bin",
        "/sbin",
        "/opt/homebrew",
        "/private/etc",
        "/private/var/db/dyld",
    ] {
        profile.push_str(&format!(
            "(allow file-read* (subpath {}))",
            literal(Path::new(path))?
        ));
    }
    for path in ["/dev/null", "/dev/random", "/dev/urandom"] {
        profile.push_str(&format!(
            "(allow file-read* (literal {}))",
            literal(Path::new(path))?
        ));
    }
    profile.push_str("(allow file-write* (literal \"/dev/null\"))");
    profile.push_str(&format!(
        "(allow file-read* file-write* (subpath {}))",
        literal(root)?
    ));
    profile.push_str(&format!(
        "(allow file-read* (literal {}))",
        literal(executable)?
    ));
    profile.push_str(&format!(
        "(allow file-read* (literal {}))",
        literal(launcher)?
    ));
    for path in external_files {
        profile.push_str(&format!("(allow file-read* (literal {}))", literal(path)?));
    }
    Ok(profile)
}

#[cfg(unix)]
unsafe fn ensure_cloexec(fd: i32) -> std::io::Result<()> {
    let flags = libc::fcntl(fd, libc::F_GETFD);
    if flags != -1
        && (flags & libc::FD_CLOEXEC) == 0
        && libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) == -1
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn non_cloexec_fds(launch_fd: i32) -> Vec<i32> {
    let mut fds = Vec::new();
    for dir in ["/dev/fd", "/proc/self/fd"] {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(fd) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i32>().ok())
            else {
                continue;
            };
            if fd < 3 || fd == launch_fd {
                continue;
            }
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags != -1 && (flags & libc::FD_CLOEXEC) == 0 {
                fds.push(fd);
            }
        }
        break;
    }
    fds
}

/// Shared supervision for every backend: launch handshake, output capture
/// with deadline and size bounds, CPU/file/descriptor limits, process-group
/// cleanup, and cancellation.
fn supervise(
    mut command: Command,
    launch_fd: i32,
    launch_reader: std::os::unix::net::UnixStream,
    launch_writer: std::os::unix::net::UnixStream,
    timeout_secs: u64,
) -> Result<ProcessResult, String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let extra_fds = non_cloexec_fds(launch_fd);
        unsafe {
            command.pre_exec(move || {
                // Only this child inherits the channel through sandbox-exec;
                // the helper restores CLOEXEC before executing verifier code.
                if libc::fcntl(launch_fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // Prevent parent-inherited descriptors (e.g. IDE/CI sockets)
                // from leaking into the sandbox or verifier child on exec.
                for &fd in extra_fds.iter() {
                    ensure_cloexec(fd)?;
                }
                for fd in 3..256 {
                    if fd != launch_fd {
                        ensure_cloexec(fd)?;
                    }
                }
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let cpu = libc::rlimit {
                    rlim_cur: timeout_secs + 1,
                    rlim_max: timeout_secs + 1,
                };
                let file = libc::rlimit {
                    rlim_cur: 16 * 1024 * 1024,
                    rlim_max: 16 * 1024 * 1024,
                };
                let descriptors = libc::rlimit {
                    rlim_cur: 128,
                    rlim_max: 128,
                };
                for (resource, limit) in [
                    (libc::RLIMIT_CPU, cpu),
                    (libc::RLIMIT_FSIZE, file),
                    (libc::RLIMIT_NOFILE, descriptors),
                ] {
                    if libc::setrlimit(resource, &limit) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    let start = Instant::now();
    let deadline = start + Duration::from_secs(timeout_secs);
    let mut child = command
        .spawn()
        .map_err(|e| format!("verifier spawn failed: {e}"))?;
    drop(launch_writer);
    let pid = child.id() as i32;
    let mut pipes = PipeSet::new(
        launch_reader,
        child.stdout.take().ok_or("missing stdout")?,
        child.stderr.take().ok_or("missing stderr")?,
    );
    let mut scratch = [0u8; 8192];
    let mut timed_out = false;
    let mut output_limit = false;
    let mut idle_poll_ms = 1u64;

    let status = loop {
        if crate::cancel::reason().is_some() {
            let _ = kill_and_reap(&mut child, pid);
            pipes.close_all();
            crate::cancel::check()?;
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Err(error) => break Err(error),
            Ok(None) => (),
        }
        let now = Instant::now();
        if now >= deadline || output_limit {
            timed_out = now >= deadline;
            break kill_and_reap(&mut child, pid);
        }
        let (mut pollfds, kinds, nfds) = pipes.build_pollfds();
        let remaining_ms = (deadline - now).as_millis().clamp(1, i32::MAX as u128) as i32;
        let timeout_ms = (idle_poll_ms as i32).min(remaining_ms).max(1);
        let ready = unsafe { libc::poll(pollfds.as_mut_ptr(), nfds as libc::nfds_t, timeout_ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                if crate::cancel::reason().is_some() {
                    let _ = kill_and_reap(&mut child, pid);
                    pipes.close_all();
                    crate::cancel::check()?;
                }
                continue;
            }
            let _ = kill_and_reap(&mut child, pid);
            pipes.close_all();
            return Err(error.to_string());
        }
        if ready == 0 {
            idle_poll_ms = (idle_poll_ms * 2).min(MAX_IDLE_POLL_MS);
            continue;
        }
        idle_poll_ms = 1;
        for i in 0..nfds {
            let revents = pollfds[i].revents;
            if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) == 0 {
                continue;
            }
            match pipes.read_kind(kinds[i], &mut scratch) {
                Ok(hit_limit) => output_limit |= hit_limit,
                Err(error) => {
                    let _ = kill_and_reap(&mut child, pid);
                    pipes.close_all();
                    return Err(error);
                }
            }
            if crate::cancel::reason().is_some() {
                let _ = kill_and_reap(&mut child, pid);
                pipes.close_all();
                crate::cancel::check()?;
            }
            if output_limit {
                break;
            }
        }
        if output_limit {
            break kill_and_reap(&mut child, pid);
        }
    };

    // Kill same-group descendants even on success. setsid/setpgid escape this
    // cleanup: this is not a general hostile-process containment facility.
    kill_group(pid);

    let drain_deadline = (Instant::now() + POST_EXIT_DRAIN_GRACE).min(deadline);
    while pipes.has_open() {
        if crate::cancel::reason().is_some() {
            pipes.close_all();
            crate::cancel::check()?;
        }
        let now = Instant::now();
        let past_grace = now >= drain_deadline;
        let timeout_ms = if past_grace {
            0
        } else {
            (drain_deadline - now)
                .as_millis()
                .clamp(1, MAX_IDLE_POLL_MS as u128) as i32
        };
        let (mut pollfds, kinds, nfds) = pipes.build_pollfds();
        let ready = unsafe { libc::poll(pollfds.as_mut_ptr(), nfds as libc::nfds_t, timeout_ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                if crate::cancel::reason().is_some() {
                    pipes.close_all();
                    crate::cancel::check()?;
                }
                continue;
            }
            pipes.close_all();
            return Err(error.to_string());
        }
        if ready == 0 {
            if past_grace || Instant::now() >= drain_deadline {
                break;
            }
            continue;
        }
        for i in 0..nfds {
            let revents = pollfds[i].revents;
            if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) == 0 {
                continue;
            }
            if pipes.read_kind(kinds[i], &mut scratch)? {
                output_limit = true;
            }
            if crate::cancel::reason().is_some() {
                pipes.close_all();
                crate::cancel::check()?;
            }
        }
    }
    if pipes.has_open() && !timed_out && !output_limit {
        timed_out = true;
    }
    pipes.close_all();

    crate::cancel::check()?;
    let status = status.map_err(|e| e.to_string())?;
    let launch = pipes.launch.buf;
    let out = pipes.stdout.buf;
    let err = pipes.stderr.buf;
    if launch != b"R" {
        return Err(format!(
            "verifier launch failed: {}; {}",
            String::from_utf8_lossy(&launch),
            String::from_utf8_lossy(&err)
        ));
    }
    Ok(ProcessResult {
        success: status.success() && !timed_out && !output_limit,
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
        exit_code: status.code(),
        timed_out,
        output_limit,
    })
}

#[cfg(test)]
mod tests {
    use super::{bubblewrap_args_with_entries, supervise, SystemEntry};
    use std::io::Write;
    use std::os::{fd::AsRawFd, unix::net::UnixStream};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    static SUPERVISE_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct CancelResetGuard;
    impl Drop for CancelResetGuard {
        fn drop(&mut self) {
            crate::cancel::reset();
        }
    }

    fn run_supervised_with_launch_fd(
        mut build_command: impl FnMut(i32) -> Command,
        timeout_secs: u64,
    ) -> Result<super::ProcessResult, String> {
        let (launch_reader, mut launch_writer) = UnixStream::pair().unwrap();
        let launch_fd = launch_writer.as_raw_fd();
        launch_writer.write_all(b"R").unwrap();
        let mut command = build_command(launch_fd);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        supervise(
            command,
            launch_fd,
            launch_reader,
            launch_writer,
            timeout_secs,
        )
    }

    fn run_supervised(command: Command, timeout_secs: u64) -> Result<super::ProcessResult, String> {
        let mut command = Some(command);
        run_supervised_with_launch_fd(|_| command.take().unwrap(), timeout_secs)
    }

    fn kill_detached_pid(pid_file: &std::path::Path) {
        if let Ok(contents) = std::fs::read_to_string(pid_file) {
            if let Ok(pid) = contents.trim().parse::<i32>() {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    #[test]
    fn supervise_cancels_promptly_with_detached_pipe_holder() {
        // Isolate the process-wide SIGTERM handler and cancellation flag in a
        // dedicated test subprocess so parallel unit tests (e.g. MCP dispatch)
        // never observe this test's signal.
        const CHILD: &str = "ZEUS_PROCESS_CANCEL_TEST";
        if std::env::var_os(CHILD).is_none() {
            let result = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process::tests::supervise_cancels_promptly_with_detached_pipe_holder",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&result.stdout);
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(
                result.status.success() && stdout.contains("1 passed"),
                "cancellation subprocess failed (status={:?})\n{stdout}{stderr}",
                result.status
            );
            return;
        }
        let _lock = SUPERVISE_TEST_LOCK.lock().unwrap();
        let _guard = CancelResetGuard;
        crate::cancel::reset();
        crate::cancel::install().unwrap();

        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("detached.pid");
        let pid_file_for_thread = pid_file.clone();
        let signal_time = std::sync::Arc::new(Mutex::new(None::<Instant>));
        let signal_time_for_thread = signal_time.clone();

        let signaller = std::thread::spawn(move || {
            let wait_deadline = Instant::now() + Duration::from_secs(5);
            while !pid_file_for_thread.exists() && Instant::now() < wait_deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                pid_file_for_thread.exists(),
                "detached child never wrote pid file"
            );
            *signal_time_for_thread.lock().unwrap() = Some(Instant::now());
            unsafe {
                assert_eq!(libc::kill(std::process::id() as i32, libc::SIGTERM), 0);
            }
        });

        let script = r#"
            my ($launch_fd, $pid_file) = @ARGV;
            POSIX::close($launch_fd);
            my $child = fork();
            die "fork failed" unless defined $child;
            if ($child == 0) {
                POSIX::setsid() >= 0 or die;
                open(my $f, '>', $pid_file) or die;
                print $f $$;
                close($f);
                sleep 30;
                exit 0;
            }
            sleep 30;
        "#;
        let result = run_supervised_with_launch_fd(
            |launch_fd| {
                let mut cmd = Command::new("/usr/bin/perl");
                cmd.args([
                    "-MPOSIX",
                    "-e",
                    script,
                    &launch_fd.to_string(),
                    pid_file.to_str().unwrap(),
                ]);
                cmd
            },
            30,
        );
        signaller.join().unwrap();
        kill_detached_pid(&pid_file);

        let signalled_at = signal_time.lock().unwrap().expect("signal sent");
        let elapsed = signalled_at.elapsed();
        let err = result.unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
        assert!(
            elapsed < Duration::from_secs(2),
            "cancellation blocked on detached pipe holder: {elapsed:?}"
        );
    }

    #[test]
    fn supervise_stops_promptly_on_output_limit_with_lingering_sibling_pipe() {
        let _lock = SUPERVISE_TEST_LOCK.lock().unwrap();
        let _guard = CancelResetGuard;
        crate::cancel::reset();

        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("detached.pid");
        let script = r#"
            my ($launch_fd, $pid_file) = @ARGV;
            POSIX::close($launch_fd);
            my $child = fork();
            die "fork failed" unless defined $child;
            if ($child == 0) {
                POSIX::setsid() >= 0 or die;
                POSIX::close(1);
                open(my $f, '>', $pid_file) or die;
                print $f $$;
                close($f);
                sleep 30;
                exit 0;
            }
            while (!-e $pid_file) { select(undef, undef, undef, 0.01); }
            $| = 1;
            print 'x' x (256 * 1024);
            sleep 30;
        "#;
        let start = Instant::now();
        let result = run_supervised_with_launch_fd(
            |launch_fd| {
                let mut cmd = Command::new("/usr/bin/perl");
                cmd.args([
                    "-MPOSIX",
                    "-e",
                    script,
                    &launch_fd.to_string(),
                    pid_file.to_str().unwrap(),
                ]);
                cmd
            },
            30,
        )
        .unwrap();
        let elapsed = start.elapsed();
        kill_detached_pid(&pid_file);

        assert!(
            result.output_limit && !result.success && !result.timed_out,
            "{result:?}"
        );
        assert_eq!(result.stdout.len(), super::MAX_PIPE_BYTES);
        assert!(
            elapsed < Duration::from_secs(2),
            "output-limit stop blocked on lingering sibling pipe: {elapsed:?}"
        );
    }

    #[test]
    fn supervise_detached_pipe_holder_marks_timed_out_within_grace_window() {
        let _lock = SUPERVISE_TEST_LOCK.lock().unwrap();
        let _guard = CancelResetGuard;
        crate::cancel::reset();

        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("detached.pid");
        let script = r#"
            my ($launch_fd, $pid_file) = @ARGV;
            POSIX::close($launch_fd);
            my $child = fork();
            die "fork failed" unless defined $child;
            if ($child == 0) {
                POSIX::setsid() >= 0 or die;
                open(my $f, '>', $pid_file) or die;
                print $f $$;
                close($f);
                sleep 30;
                exit 0;
            }
            while (!-e $pid_file) { select(undef, undef, undef, 0.01); }
            $| = 1;
            print "before-exit";
            exit 0;
        "#;
        let start = Instant::now();
        let result = run_supervised_with_launch_fd(
            |launch_fd| {
                let mut cmd = Command::new("/usr/bin/perl");
                cmd.args([
                    "-MPOSIX",
                    "-e",
                    script,
                    &launch_fd.to_string(),
                    pid_file.to_str().unwrap(),
                ]);
                cmd
            },
            30,
        )
        .unwrap();
        let elapsed = start.elapsed();
        kill_detached_pid(&pid_file);

        assert!(
            result.timed_out && !result.success && !result.output_limit,
            "{result:?}"
        );
        assert_eq!(result.stdout, "before-exit");
        assert!(
            elapsed < Duration::from_secs(2),
            "post-exit drain exceeded grace window: {elapsed:?}"
        );
    }

    #[test]
    fn supervise_clean_exit_has_low_latency() {
        let _lock = SUPERVISE_TEST_LOCK.lock().unwrap();
        let _guard = CancelResetGuard;
        crate::cancel::reset();

        let mut samples = Vec::with_capacity(50);
        for _ in 0..50 {
            let start = Instant::now();
            let result = run_supervised(Command::new("/usr/bin/true"), 5).unwrap();
            let elapsed = start.elapsed();
            assert!(
                result.success && !result.timed_out && !result.output_limit,
                "{result:?}"
            );
            samples.push(elapsed);
        }
        samples.sort();
        let median = samples[samples.len() / 2];
        let p95 = samples[(samples.len() * 95) / 100];
        eprintln!("supervise 50x /usr/bin/true: median={median:?} p95={p95:?}");
        assert!(
            median < Duration::from_millis(25),
            "unexpectedly high clean-exit median: {median:?} (p95={p95:?})"
        );
    }

    #[test]
    fn bubblewrap_preserves_merged_usr_symlinks_and_skips_nested_ro_file_bind() {
        let entries = vec![
            SystemEntry::Dir(PathBuf::from("/usr")),
            SystemEntry::Symlink {
                link: PathBuf::from("/lib"),
                target: PathBuf::from("usr/lib"),
            },
            SystemEntry::Symlink {
                link: PathBuf::from("/lib64"),
                target: PathBuf::from("usr/lib64"),
            },
            SystemEntry::Symlink {
                link: PathBuf::from("/bin"),
                target: PathBuf::from("usr/bin"),
            },
            SystemEntry::Dir(PathBuf::from("/etc")),
        ];
        let args = bubblewrap_args_with_entries(
            &PathBuf::from("/tmp/work/candidate"),
            &PathBuf::from("/usr/bin/python3.14"),
            &PathBuf::from("/tmp/zeus"),
            &[PathBuf::from("/tmp/verify.py")],
            &entries,
        )
        .unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("--ro-bind /usr /usr"), "{joined}");
        assert!(joined.contains("--symlink usr/lib /lib"), "{joined}");
        assert!(joined.contains("--symlink usr/lib64 /lib64"), "{joined}");
        assert!(joined.contains("--symlink usr/bin /bin"), "{joined}");
        assert!(!joined.contains("--ro-bind /lib /lib"), "{joined}");
        assert!(
            !joined.contains("--ro-bind /usr/bin/python3.14 /usr/bin/python3.14"),
            "{joined}"
        );
        assert!(joined.contains("--ro-bind /tmp/zeus /tmp/zeus"), "{joined}");
        assert!(
            joined.contains("--ro-bind /tmp/verify.py /tmp/verify.py"),
            "{joined}"
        );
        assert!(
            joined.contains("--tmpfs /var/empty --remount-ro /var/empty"),
            "{joined}"
        );
    }
}
