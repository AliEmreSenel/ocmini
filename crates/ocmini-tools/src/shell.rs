use super::{failure, output};
use crate::types::{OperationError, ToolOutput};
use serde_json::json;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
#[cfg(unix)]
use std::sync::Mutex;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const MAX_CAPTURE: usize = 64 * 1024;

fn preview(file: &mut File) -> std::io::Result<(Vec<u8>, u64)> {
    let total = file.metadata()?.len();
    file.rewind()?;
    let mut bytes = Vec::new();
    let head = if total > MAX_CAPTURE as u64 {
        MAX_CAPTURE / 2
    } else {
        MAX_CAPTURE
    };
    Read::by_ref(file)
        .take(head as u64)
        .read_to_end(&mut bytes)?;
    if total > MAX_CAPTURE as u64 {
        file.seek(SeekFrom::End(-(MAX_CAPTURE as i64 / 2)))?;
        Read::by_ref(file)
            .take(MAX_CAPTURE as u64 / 2)
            .read_to_end(&mut bytes)?;
    }
    file.rewind()?;
    Ok((bytes, total))
}

fn exit_annotation(status: &ExitStatus) -> String {
    if status.success() {
        String::new()
    } else {
        format!(
            "\n[exit code: {}]",
            status
                .code()
                .map_or_else(|| "terminated by signal".into(), |v| v.to_string())
        )
    }
}

fn finish(
    mut stdout: File,
    mut stderr: File,
    title: String,
    exit: Option<i32>,
    annotation: String,
    directory: &Path,
) -> std::io::Result<ToolOutput> {
    let (out, stdout_total) = preview(&mut stdout)?;
    let (err, stderr_total) = preview(&mut stderr)?;
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if !err.is_empty() {
        text.push_str("\n[stderr]\n");
        text.push_str(&String::from_utf8_lossy(&err));
    }
    let omitted = stdout_total + stderr_total > (out.len() + err.len()) as u64;
    let will_spill = omitted || text.len() + annotation.len() > output::MAX_OUTPUT;
    if omitted && !will_spill {
        text.push_str(&format!(
            "\n[{} bytes omitted from captured process output]",
            stdout_total + stderr_total - (out.len() + err.len()) as u64
        ));
    }
    text.push_str(&annotation);
    let result = ToolOutput {
        title,
        output: text,
        metadata: json!({"exit":exit,"truncated":false,"outputBytes":stdout_total+stderr_total}),
    };
    if !will_spill {
        return Ok(result);
    }
    let mut file = output::create(directory)?;
    std::io::copy(&mut stdout.take(stdout_total), &mut file)?;
    if stderr_total > 0 {
        file.write_all(b"\n[stderr]\n")?;
        std::io::copy(&mut stderr.take(stderr_total), &mut file)?;
    }
    file.write_all(annotation.as_bytes())?;
    let path = file.into_temp_path().keep().map_err(std::io::Error::from)?;
    Ok(output::with_file(result, &path))
}

fn build_shell_command(
    program: &str,
    command: &str,
    directory: &Path,
    env: &serde_json::Map<String, serde_json::Value>,
) -> tokio::process::Command {
    let mut process = tokio::process::Command::new(program);
    if cfg!(windows) {
        process.args(["/C", command]);
    } else {
        process.args(["-c", command]);
    }
    process.current_dir(directory);
    for (key, value) in env {
        if let Some(value) = value.as_str() {
            process.env(key, value);
        } else {
            process.env_remove(key);
        }
    }
    process
}

fn spawn_shell(
    command: &str,
    directory: &Path,
    env: &serde_json::Map<String, serde_json::Value>,
    configure: impl Fn(&mut tokio::process::Command) -> Result<(), OperationError>,
) -> Result<tokio::process::Child, OperationError> {
    let primary = if cfg!(windows) { "cmd" } else { "bash" };
    let mut process = build_shell_command(primary, command, directory, env);
    configure(&mut process)?;
    match process.spawn() {
        Ok(child) => Ok(child),
        #[cfg(unix)]
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut fallback = build_shell_command("sh", command, directory, env);
            configure(&mut fallback)?;
            fallback.spawn().map_err(|e| spawn_failure(directory, e))
        }
        Err(error) => Err(spawn_failure(directory, error)),
    }
}

fn spawn_failure(directory: &Path, error: std::io::Error) -> OperationError {
    failure(format!(
        "Could not start shell in {}: {error}",
        directory.display()
    ))
}

async fn stop(child: &mut tokio::process::Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

enum Outcome {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

#[cfg(test)]
pub async fn shell(
    command: &str,
    directory: &Path,
    timeout: Duration,
    cancel: CancellationToken,
    output_directory: &Path,
) -> Result<ToolOutput, OperationError> {
    shell_with_env(
        command,
        directory,
        timeout,
        cancel,
        output_directory,
        &serde_json::Map::new(),
    )
    .await
}

pub async fn shell_with_env(
    command: &str,
    directory: &Path,
    timeout: Duration,
    cancel: CancellationToken,
    output_directory: &Path,
    env: &serde_json::Map<String, serde_json::Value>,
) -> Result<ToolOutput, OperationError> {
    // Let the OS capture output directly; only bounded previews enter memory.
    let capture_dir = output_directory.to_owned();
    let (stdout, stderr) = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&capture_dir)
            .map_err(|e| failure(format!("Cannot capture shell output: {e}")))?;
        let stdout = tempfile::tempfile_in(&capture_dir)
            .map_err(|e| failure(format!("Cannot capture shell output: {e}")))?;
        let stderr = tempfile::tempfile_in(&capture_dir)
            .map_err(|e| failure(format!("Cannot capture shell output: {e}")))?;
        Ok::<_, OperationError>((stdout, stderr))
    })
    .await
    .map_err(|e| failure(format!("Shell setup task failed: {e}")))??;
    let mut child = spawn_shell(command, directory, env, |process| {
        process
            .stdin(Stdio::null())
            .stdout(stdout.try_clone().map_err(|e| failure(e.to_string()))?)
            .stderr(stderr.try_clone().map_err(|e| failure(e.to_string()))?)
            .kill_on_drop(true);
        #[cfg(unix)]
        process.process_group(0);
        Ok(())
    })?;
    let group = crate::process_group::Group::new(
        child
            .id()
            .ok_or_else(|| failure("Shell has no process id"))?,
    );
    let outcome = tokio::select! {
        result = group.wait(&mut child) => result.map(Outcome::Exited).map_err(|e| failure(format!("Shell wait failed: {e}")))?,
        _ = tokio::time::sleep(timeout) => Outcome::TimedOut,
        _ = cancel.cancelled() => Outcome::Cancelled,
    };
    // Stop descendants before reading files they inherited from the shell.
    drop(group);
    let timed_out = matches!(outcome, Outcome::TimedOut);
    let (exit, annotation) = match outcome {
        Outcome::Exited(status) => (status.code(), exit_annotation(&status)),
        Outcome::TimedOut => {
            stop(&mut child).await;
            (
                None,
                format!(
                    "\n\n<shell_metadata>\nshell tool terminated command after exceeding timeout {} ms. If this command is expected to take longer, retry with a larger timeout value in milliseconds.\n</shell_metadata>",
                    timeout.as_millis()
                ),
            )
        }
        // Aborting a turn is a request to drop the work, so the anonymous
        // captures disappear without publishing a partial result.
        Outcome::Cancelled => {
            stop(&mut child).await;
            return Err(failure("Shell command cancelled"));
        }
    };
    let title = command.chars().take(80).collect();
    let directory = output_directory.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        finish(stdout, stderr, title, exit, annotation, &directory)
    })
    .await
    .map_err(|e| failure(format!("Shell output task failed: {e}")))?
    .map_err(|e| failure(format!("Cannot read or save shell output: {e}")))?;
    if timed_out {
        // OpenCode reports a command that overran its timeout as a completed
        // call carrying what it printed, with the timeout in shell_metadata;
        // the captured text is the only record of the work the limit cut short.
        let mut result = result;
        if result.output.starts_with("\n\n<shell_metadata>") {
            result.output.insert_str(0, "(no output)");
        }
        result.metadata["timeout"] = true.into();
        return Ok(result);
    }
    Ok(result)
}

/// Background jobs are `(session id, pid)`. They outlive the tool call that
/// started them, so they need an owner: the session that started them ends them
/// when it is aborted or deleted, and the runtime ends the rest when it exits.
#[cfg(unix)]
static BACKGROUND: Mutex<Vec<BackgroundJob>> = Mutex::new(Vec::new());

#[cfg(unix)]
fn lock_background() -> std::sync::MutexGuard<'static, Vec<BackgroundJob>> {
    BACKGROUND.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(unix)]
const EXITED_JOB_TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[cfg(unix)]
struct BackgroundJob {
    session: String,
    id: String,
    pid: u32,
    command: String,
    description: Option<String>,
    started_at: std::time::Instant,
    started_ms: i64,
    log: Option<File>,
    path: std::path::PathBuf,
    identity: LogIdentity,
    // None is running; Some(None) is an observed termination without an exit code.
    exit: Option<Option<i32>>,
    exited_at: Option<std::time::Instant>,
    /// The exited shell, left unreaped while other processes of its group
    /// run. Until it is reaped its PID, and with it the group's number,
    /// cannot pass to another process, so the group is only probed or
    /// signalled while the shell runs or is held here, under the registry lock.
    held: Option<tokio::process::Child>,
    /// With no usable procfs, an inherited writer keeps this job owned after
    /// the shell exits. Only the read end is retained by ocmini.
    #[cfg(target_os = "linux")]
    lifetime: Option<OwnedFd>,
    /// Stops escalating through the group keep the shell held until they
    /// finish signalling, even where the group cannot be watched.
    stops: usize,
    done: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(unix)]
impl BackgroundJob {
    fn finished_exit(&self) -> Option<Option<i32>> {
        if self.held.is_some() {
            None
        } else {
            self.exit
        }
    }

    /// Whether any process of the job remains: a worker can outlive the
    /// shell that started it. Reap the leader only after the group no longer
    /// needs it as an identity. No stop can signal its group after reaping.
    fn alive(&mut self) -> bool {
        if self.exit.is_none() {
            return true;
        }
        let Some(shell) = &mut self.held else {
            return false;
        };
        match group_state(self.pid) {
            Group::Running => return true,
            Group::Unknown if self.stops != 0 => return true,
            #[cfg(target_os = "linux")]
            Group::Unknown if self.lifetime.is_some() => {
                if self
                    .lifetime
                    .as_ref()
                    .is_some_and(|fd| !lifetime_closed(fd))
                {
                    return true;
                }
                // A descendant can close extra descriptors. Before giving up
                // the group identity, stop anything without a lifetime writer
                // that remains in it. The unreaped leader reserves the ID.
                kill_group(self.pid);
            }
            _ => {}
        }
        let _ = shell.try_wait();
        self.held = None;
        #[cfg(target_os = "linux")]
        {
            self.lifetime = None;
        }
        false
    }
}

#[cfg(unix)]
fn prune_exited(jobs: &mut Vec<BackgroundJob>, now: std::time::Instant, ttl: Duration) {
    // Retention counts from the shell's exit, but a worker that outlived it
    // keeps the job registered, so stop and cleanup can still reach it.
    jobs.retain_mut(|job| {
        job.exited_at
            .is_none_or(|exited_at| now.saturating_duration_since(exited_at) < ttl)
            || job.alive()
    });
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct LogIdentity {
    dev: u64,
    ino: u64,
    created: Option<std::time::SystemTime>,
}

#[cfg(unix)]
impl LogIdentity {
    fn from_metadata(m: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: m.dev(),
            ino: m.ino(),
            created: m.created().ok(),
        }
    }
    fn matches(self, m: &std::fs::Metadata) -> bool {
        let other = Self::from_metadata(m);
        m.is_file()
            && self.dev == other.dev
            && self.ino == other.ino
            && self.created == other.created
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct BackgroundReadInput {
    pub job_id: String,
    #[serde(default)]
    pub offset: u64,
    pub limit: Option<u64>,
}

#[derive(Default, serde::Deserialize, schemars::JsonSchema)]
pub struct BackgroundListInput {}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct BackgroundStopInput {
    #[schemars(range(min = 1))]
    pub pid: u32,
}

pub fn list_background(session: &str) -> Result<ToolOutput, OperationError> {
    #[cfg(unix)]
    {
        let now = std::time::Instant::now();
        let mut jobs = BACKGROUND.lock().map_err(|e| failure(e.to_string()))?;
        prune_exited(&mut jobs, now, EXITED_JOB_TTL);
        let mut entries = Vec::new();
        let mut lines = Vec::new();
        for job in jobs.iter().filter(|job| job.session == session) {
            let finished = job.finished_exit();
            let status = if finished.is_some() {
                "exited"
            } else {
                "running"
            };
            let exit = finished.flatten();
            let elapsed_ms = job
                .exited_at
                .unwrap_or(now)
                .saturating_duration_since(job.started_at)
                .as_millis() as u64;
            let log_path = job.path.to_string_lossy().into_owned();
            let summary = job
                .description
                .as_deref()
                .filter(|d| !d.trim().is_empty())
                .unwrap_or(job.command.as_str());
            let exit_note = match finished {
                None => String::new(),
                Some(Some(code)) => format!(" exit={code}"),
                Some(None) => " exit=signal".into(),
            };
            lines.push(format!(
                "{} (pid {}) [{}{}] elapsed={}ms: {}\n  log: {}",
                job.id, job.pid, status, exit_note, elapsed_ms, summary, log_path
            ));
            let mut item = json!({
                "jobID": job.id,
                "pid": job.pid,
                "command": job.command,
                "status": status,
                "exit": exit,
                "logPath": log_path,
                "startedAt": job.started_ms,
                "elapsedMs": elapsed_ms,
            });
            if let Some(description) = &job.description {
                item["description"] = json!(description);
            }
            entries.push(item);
        }
        let count = entries.len();
        let output = if lines.is_empty() {
            "No background jobs in this session.".into()
        } else {
            lines.join("\n")
        };
        Ok(ToolOutput {
            title: format!(
                "{count} background job{}",
                if count == 1 { "" } else { "s" }
            ),
            output,
            metadata: json!({"jobs": entries, "count": count}),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = session;
        Err(failure(
            "Background job management is unavailable on this platform",
        ))
    }
}

#[cfg(unix)]
fn signal_group(pid: u32, signal: libc::c_int) -> Result<(), std::io::Error> {
    if pid <= 1 || pid > i32::MAX as u32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid process group id",
        ));
    }
    let result = unsafe { libc::kill(-(pid as i32), signal) };
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// What a probe of a process group can tell.
#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Group {
    /// A member other than a zombie runs.
    Running,
    /// No member runs.
    Empty,
    /// The group answers, but nothing here shows whether a member runs.
    Unknown,
}

/// Whether any process in group `pgid` is still running. A killed descendant
/// whose new parent never reaps it, such as PID 1 in many containers, stays a
/// zombie that still answers `kill(-pgid, 0)` but holds no ports or files;
/// so does a held shell. Use process information where available to tell
/// zombies from live members. A signal probe alone cannot do that.
#[cfg(unix)]
fn group_state(pgid: u32) -> Group {
    if let Err(err) = signal_group(pgid, 0) {
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Group::Empty;
        }
    }
    #[cfg(target_os = "linux")]
    if let Ok(entries) = std::fs::read_dir("/proc") {
        let mut members = 0;
        for entry in entries.flatten() {
            if !entry
                .file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
            {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // Fields after the command name: state, ppid, pgrp.
            let Some((_, rest)) = stat.rsplit_once(") ") else {
                continue;
            };
            let mut fields = rest.split(' ');
            let (state, group) = (fields.next(), fields.nth(1));
            if group.and_then(|g| g.parse::<u32>().ok()) != Some(pgid) {
                continue;
            }
            if !matches!(state, Some("Z" | "X")) {
                return Group::Running;
            }
            members += 1;
        }
        // No member found means this /proc does not show the group.
        return if members == 0 {
            Group::Unknown
        } else {
            Group::Empty
        };
    }
    #[cfg(target_os = "macos")]
    return macos_group_state(pgid);
    #[cfg(not(target_os = "macos"))]
    Group::Unknown
}

#[cfg(target_os = "macos")]
fn macos_group_state(pgid: u32) -> Group {
    // proc_listpgrppids includes zombies. Grow only if the list filled and
    // every listed member was a zombie.
    let mut pids = vec![0; 16];
    loop {
        let count = unsafe {
            libc::proc_listpgrppids(
                pgid as libc::pid_t,
                pids.as_mut_ptr().cast(),
                std::mem::size_of_val(pids.as_slice()) as libc::c_int,
            )
        };
        if count <= 0 {
            // libproc returns zero both on failure and for an empty list.
            return Group::Unknown;
        }
        let mut changed = false;
        for pid in &pids[..count as usize] {
            let mut info = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::uninit();
            let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
            let read = unsafe {
                // Argument 1 allows looking up zombies as well as live PIDs.
                libc::proc_pidinfo(
                    *pid,
                    libc::PROC_PIDT_SHORTBSDINFO,
                    1,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            if read != size {
                changed = true;
                continue;
            }
            let info = unsafe { info.assume_init() };
            if info.pbsi_pgid != pgid {
                changed = true;
            } else if info.pbsi_status != libc::SZOMB {
                return Group::Running;
            }
        }
        if changed {
            // A member might have forked before disappearing. Keep ownership
            // and check again on the next probe.
            return Group::Running;
        }
        if (count as usize) < pids.len() {
            return Group::Empty;
        }
        pids.resize(pids.len() * 2, 0);
    }
}

/// When the runner cannot inspect its own PID namespace through procfs,
/// descendants inherit a lifetime marker without routing their logs through
/// a pipe. The parent never exposes its read end to a spawned command.
#[cfg(target_os = "linux")]
fn lifetime_pipe() -> std::io::Result<Option<(OwnedFd, OwnedFd)>> {
    let pid = unsafe { libc::getpid() };
    if std::fs::read_to_string("/proc/self/stat")
        .is_ok_and(|stat| stat.split_once(' ').and_then(|(id, _)| id.parse().ok()) == Some(pid))
        && std::fs::read_dir("/proc").is_ok()
    {
        return Ok(None);
    }
    let mut fds = [-1; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let [read, write] = fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    // Keep out of the range ordinarily used by shell redirections.
    let fd = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Some((read, unsafe { OwnedFd::from_raw_fd(fd) })))
}

#[cfg(target_os = "linux")]
fn lifetime_closed(fd: &OwnedFd) -> bool {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    (unsafe { libc::poll(&mut poll, 1, 0) }) > 0 && poll.revents & libc::POLLHUP != 0
}

/// Whether group `pgid` may still have a running member.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
fn group_running(pgid: u32) -> bool {
    group_state(pgid) != Group::Empty
}

pub async fn stop_background(
    session: &str,
    input: &BackgroundStopInput,
    cancel: CancellationToken,
) -> Result<ToolOutput, OperationError> {
    if input.pid == 0 {
        return Err(failure("pid must be a positive integer"));
    }
    #[cfg(unix)]
    {
        let (id, pid, already_exited, initial_exit, done) = {
            let now = std::time::Instant::now();
            let mut jobs = BACKGROUND.lock().map_err(|e| failure(e.to_string()))?;
            prune_exited(&mut jobs, now, EXITED_JOB_TTL);
            let job = jobs
                .iter_mut()
                .rev()
                .find(|job| job.session == session && job.pid == input.pid)
                .ok_or_else(|| {
                    failure(format!(
                        "Background job with pid {} not found in this session",
                        input.pid
                    ))
                })?;
            // A worker the shell started can outlive the shell itself: the
            // job is over only when its whole process group is.
            let already_exited = !job.alive();
            if !already_exited {
                // Send SIGTERM to the entire process group while holding the lock
                // so the reaper cannot race to mark the leader exited first.
                job.stops += 1;
                let _ = signal_group(job.pid, libc::SIGTERM);
            }
            (
                job.id.clone(),
                job.pid,
                already_exited,
                job.exit,
                job.done.clone(),
            )
        };
        if already_exited {
            let exit = initial_exit.flatten();
            let exit_str = exit.map_or_else(|| "unknown".into(), |c| c.to_string());
            return Ok(ToolOutput {
                title: format!("background pid {pid}"),
                output: format!(
                    "Background job {id} (pid {pid}) had already exited (exit: {exit_str})."
                ),
                metadata: json!({
                    "jobID": id,
                    "pid": pid,
                    "status": "exited",
                    "stopped": false,
                    "alreadyExited": true,
                    "exit": exit,
                }),
            });
        }

        // Each concurrent stop keeps its own hold until it finishes signalling.
        struct EndStop<'a>(&'a str);
        impl Drop for EndStop<'_> {
            fn drop(&mut self) {
                if let Some(job) = lock_background().iter_mut().find(|job| job.id == self.0) {
                    job.stops -= 1;
                    // Reaps a shell held only for the stop.
                    job.alive();
                }
            }
        }
        let stop = EndStop(&id);
        // Wait briefly for graceful SIGTERM exit, then escalate to SIGKILL on the
        // process group if the leader or any descendant process remains alive.
        let wait_grace = async {
            let notified = done.notified();
            let exited = {
                let jobs = BACKGROUND.lock().unwrap();
                jobs.iter()
                    .find(|job| job.id == id)
                    .is_none_or(|job| job.exit.is_some())
            };
            if !exited {
                notified.await;
            }
        };
        tokio::select! {
            _ = tokio::time::timeout(Duration::from_millis(250), wait_grace) => {}
            _ = cancel.cancelled() => {
                escalate_job(&id)?;
                return Err(failure("Background stop cancelled"));
            }
        }

        // After the shell is reaped, a probe of the group's number can only
        // misreport, never signal: it reads exited once no member answers.
        let group_alive = || job_alive(&id) || group_state(pid) != Group::Empty;
        // Darwin can return EPERM for a group containing only the exited
        // shell we are holding. Release the hold and check whether the group
        // disappears before treating a signal error as a stop failure.
        let escalation = escalate_job(&id);
        drop(stop);
        if !matches!(&escalation, Ok(false)) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            let wait_kill = async {
                let notified = done.notified();
                let exited = {
                    let jobs = BACKGROUND.lock().unwrap();
                    jobs.iter()
                        .find(|job| job.id == id)
                        .is_none_or(|job| job.exit.is_some())
                };
                if !exited {
                    notified.await;
                }
            };
            let _ = tokio::time::timeout_at(deadline, wait_kill).await;
            // SIGKILL is delivered asynchronously, so the leader's exit does not
            // mean its descendants are gone. One still holding a port or file
            // would break an immediate restart: report the stop once the whole
            // group has exited, within the same deadline.
            while group_alive() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let group_exited = !group_alive();

        let exit = {
            let jobs = BACKGROUND.lock().unwrap();
            jobs.iter()
                .find(|job| job.id == id)
                .and_then(|job| job.exit)
                .flatten()
        };
        let output = if group_exited {
            format!("Stopped background job {id} (pid {pid}) and its process group.")
        } else if escalation? {
            format!(
                "Sent SIGKILL to background job {id} (pid {pid}); could not confirm that its process group exited."
            )
        } else {
            format!("Could not confirm that background job {id} (pid {pid}) and its process group exited.")
        };
        Ok(ToolOutput {
            title: format!("stopped background pid {pid}"),
            output,
            metadata: json!({
                "jobID": id,
                "pid": pid,
                "status": "exited",
                "stopped": true,
                "alreadyExited": false,
                "groupExited": group_exited,
                "exit": exit,
            }),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (session, input, cancel);
        Err(failure(
            "Background job management is unavailable on this platform",
        ))
    }
}

pub fn read_background(
    session: &str,
    input: &BackgroundReadInput,
) -> Result<ToolOutput, OperationError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileExt, OpenOptionsExt};
        let (id, exit, handle, path, identity) = {
            let jobs = lock_background();
            let job = jobs
                .iter()
                .find(|job| job.session == session && job.id == input.job_id)
                .ok_or_else(|| failure("Background job not found in this session"))?;
            (
                job.id.clone(),
                job.finished_exit(),
                job.log
                    .as_ref()
                    .map(File::try_clone)
                    .transpose()
                    .map_err(|e| failure(e.to_string()))?,
                job.path.clone(),
                job.identity,
            )
        };
        let file = match handle {
            Some(file) => file,
            None => {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open(path)
                    .map_err(|e| failure(format!("Cannot reopen background output: {e}")))?;
                if !identity.matches(&file.metadata().map_err(|e| failure(e.to_string()))?) {
                    return Err(failure(
                        "Background output no longer has its original identity",
                    ));
                }
                file
            }
        };
        // Reserve room for the status and for lossy UTF-8 expansion. Never let
        // the generic output limiter discard bytes covered by nextOffset.
        let limit = input
            .limit
            .map_or(output::MAX_OUTPUT, |value| {
                usize::try_from(value).unwrap_or(usize::MAX)
            })
            .min((output::MAX_OUTPUT - 512) / 3);
        let requested = limit;
        let limit = if limit == 0 { 0 } else { limit.max(4) };
        let mut bytes = vec![0; limit];
        let mut filled = 0;
        while filled < limit {
            let count = file
                .read_at(
                    &mut bytes[filled..],
                    input.offset.saturating_add(filled as u64),
                )
                .map_err(|e| failure(format!("Cannot read background output: {e}")))?;
            if count == 0 {
                break;
            }
            filled += count;
        }
        bytes.truncate(filled);
        if bytes.len() > requested {
            let mut end = requested;
            if requested > 0 {
                if let Err(error) = std::str::from_utf8(&bytes[..requested]) {
                    if error.error_len().is_none() && error.valid_up_to() == 0 {
                        while end < bytes.len() && std::str::from_utf8(&bytes[..end]).is_err() {
                            end += 1;
                        }
                    }
                }
            }
            bytes.truncate(end);
        }
        // Keep an incomplete suffix for the next page while the process runs.
        // Invalid complete sequences remain visible as replacement characters.
        let mut at = 0;
        while at < bytes.len() {
            match std::str::from_utf8(&bytes[at..]) {
                Ok(_) => break,
                Err(error) => match error.error_len() {
                    Some(len) => at += error.valid_up_to() + len,
                    None => {
                        if exit.is_none() || at + error.valid_up_to() > 0 {
                            bytes.truncate(at + error.valid_up_to());
                        }
                        break;
                    }
                },
            }
        }
        let next = input.offset.saturating_add(bytes.len() as u64);
        Ok(ToolOutput {
            title: format!("background {}", id),
            output: format!(
                "{}\n[background job {}; status: {}; exit: {}; next byte offset: {}]",
                String::from_utf8_lossy(&bytes),
                id,
                if exit.is_some() { "exited" } else { "running" },
                exit.flatten()
                    .map_or_else(|| "unknown".to_string(), |code| code.to_string()),
                next
            ),
            metadata: json!({"jobID":id,"offset":input.offset,"nextOffset":next,"status":if exit.is_some() {"exited"} else {"running"},"exit":exit.flatten()}),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (session, input);
        Err(failure(
            "Background job polling is unavailable on this platform",
        ))
    }
}

#[cfg(unix)]
use crate::process_group::kill_group;

/// Whether job `id` still has a process. Probed under the registry lock, so
/// its group's number cannot pass to another process meanwhile.
#[cfg(unix)]
fn job_alive(id: &str) -> bool {
    lock_background()
        .iter_mut()
        .find(|job| job.id == id)
        .is_some_and(BackgroundJob::alive)
}

/// Sends SIGKILL to a still-owned process group under the registry lock.
/// Returns whether the signal was sent.
#[cfg(unix)]
fn escalate_job(id: &str) -> Result<bool, OperationError> {
    let mut jobs = lock_background();
    let Some(job) = jobs.iter_mut().find(|job| job.id == id) else {
        return Ok(false);
    };
    if !job.alive() {
        return Ok(false);
    }
    let result = match signal_group(job.pid, libc::SIGKILL) {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(false),
        Err(error) => Err(failure(format!("Cannot stop background job {id}: {error}"))),
    };
    // A worker might have moved into another group and kept the marker.
    // Once our group has been signalled, that writer must not keep its
    // exited leader held. Other stops still reserve the leader as needed.
    #[cfg(target_os = "linux")]
    if result.is_ok() {
        job.lifetime = None;
    }
    result
}

#[cfg(unix)]
fn stop_matching_jobs(keep: impl Fn(&BackgroundJob) -> bool) {
    let mut jobs = lock_background();
    for job in jobs.iter_mut() {
        if !keep(job) && job.alive() {
            kill_group(job.pid);
        }
    }
    jobs.retain(keep);
}

/// Ends every background job. Called when the runtime exits, matching the
/// registry's process-local lifetime.
pub fn stop_background_jobs() {
    #[cfg(unix)]
    stop_matching_jobs(|_| false);
}

/// Background jobs of `session` that have not exited.
pub fn running_jobs(session: &str) -> usize {
    #[cfg(unix)]
    {
        BACKGROUND
            .lock()
            .map(|mut jobs| {
                jobs.iter_mut()
                    .filter(|job| job.session == session)
                    .map(BackgroundJob::alive)
                    .filter(|alive| *alive)
                    .count()
            })
            .unwrap_or(0)
    }
    #[cfg(not(unix))]
    {
        let _ = session;
        0
    }
}

/// Ends the background jobs one session started. Aborting a turn and deleting a
/// session both own their sessions' work, so their jobs end with it.
pub fn cancel_background_jobs(session_id: &str) {
    #[cfg(not(unix))]
    let _ = session_id;
    #[cfg(unix)]
    stop_matching_jobs(|job| job.session != session_id);
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub async fn shell_background(
    command: &str,
    directory: &Path,
    session_id: &str,
    output_directory: &Path,
) -> Result<ToolOutput, OperationError> {
    shell_background_with_env(
        command,
        directory,
        session_id,
        output_directory,
        &serde_json::Map::new(),
    )
    .await
}

struct CleanupPath(Option<std::path::PathBuf>);
impl CleanupPath {
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for CleanupPath {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub async fn shell_background_with_env(
    command: &str,
    directory: &Path,
    session_id: &str,
    output_directory: &Path,
    env: &serde_json::Map<String, serde_json::Value>,
) -> Result<ToolOutput, OperationError> {
    shell_background_with_description(
        command,
        None,
        directory,
        session_id,
        output_directory,
        env,
        &CancellationToken::new(),
    )
    .await
}

/// Starts a background job. `cancel` covers its startup: once the job is
/// registered, it is stopped by session cleanup, not by the call's token.
pub async fn shell_background_with_description(
    command: &str,
    description: Option<&str>,
    directory: &Path,
    session_id: &str,
    output_directory: &Path,
    env: &serde_json::Map<String, serde_json::Value>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, OperationError> {
    #[cfg(not(unix))]
    let _ = (session_id, description);
    let capture_dir = output_directory.to_owned();
    #[cfg(unix)]
    let (file, log, log_handle, identity) = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&capture_dir)
            .map_err(|e| failure(format!("Cannot capture shell output: {e}")))?;
        // The log lives with the other tool-output files so existing retention
        // rules remove it. Unlike captured shell output it is not size-bounded.
        // keep() leaves the log on disk; into_file() would unlink it.
        let (file, log) = output::create(&capture_dir)
            .map_err(|e| failure(format!("Cannot capture shell output: {e}")))?
            .keep()
            .map_err(|e| failure(format!("Cannot capture shell output: {}", e.error)))?;
        let log_handle = file.try_clone().map_err(|e| failure(e.to_string()))?;
        let identity =
            LogIdentity::from_metadata(&file.metadata().map_err(|e| failure(e.to_string()))?);
        Ok::<_, OperationError>((file, log, log_handle, identity))
    })
    .await
    .map_err(|e| failure(format!("Shell setup task failed: {e}")))??;
    #[cfg(not(unix))]
    let (file, log) = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&capture_dir)
            .map_err(|e| failure(format!("Cannot capture shell output: {e}")))?;
        let (file, log) = output::create(&capture_dir)
            .map_err(|e| failure(format!("Cannot capture shell output: {e}")))?
            .keep()
            .map_err(|e| failure(format!("Cannot capture shell output: {}", e.error)))?;
        Ok::<_, OperationError>((file, log))
    })
    .await
    .map_err(|e| failure(format!("Shell setup task failed: {e}")))??;
    let mut cleanup = CleanupPath(Some(log.clone()));
    if cancel.is_cancelled() {
        return Err(failure("Shell cancelled"));
    }
    #[cfg(target_os = "linux")]
    let lifetime = lifetime_pipe()
        .map_err(|error| failure(format!("Cannot track background shell lifetime: {error}")))?;
    let mut child = spawn_shell(command, directory, env, |process| {
        process
            .stdin(Stdio::null())
            .stdout(file.try_clone().map_err(|e| failure(e.to_string()))?)
            .stderr(file.try_clone().map_err(|e| failure(e.to_string()))?);
        #[cfg(unix)]
        // A new session keeps the job outside every process group the harness kills
        // when a command exits, and outside the terminal's own signals.
        unsafe {
            #[cfg(target_os = "linux")]
            let writer = lifetime.as_ref().map(|(_, writer)| writer.as_raw_fd());
            process.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                if let Some(fd) = writer {
                    // Enable inheritance only inside this child. The parent's
                    // copy remains close-on-exec for concurrent launches.
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(())
    })?;
    #[cfg(target_os = "linux")]
    let lifetime = lifetime.map(|(reader, _)| reader);
    drop(file);
    let pid = match child.id() {
        Some(pid) => pid,
        None => {
            let _ = child.kill().await;
            return Err(failure("Shell has no process id"));
        }
    };
    let job_id = crate::types::hex_id("job_");
    #[cfg(unix)]
    let done = std::sync::Arc::new(tokio::sync::Notify::new());
    #[cfg(unix)]
    {
        let now = std::time::Instant::now();
        let mut jobs = lock_background();
        prune_exited(&mut jobs, now, EXITED_JOB_TTL);
        jobs.push(BackgroundJob {
            session: session_id.to_string(),
            id: job_id.clone(),
            pid,
            command: command.to_owned(),
            description: description.map(str::to_owned),
            started_at: now,
            started_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64),
            log: Some(log_handle),
            path: log.clone(),
            identity,
            exit: None,
            exited_at: None,
            held: None,
            #[cfg(target_os = "linux")]
            lifetime,
            stops: 0,
            done: done.clone(),
        });
    }
    cleanup.disarm();
    // Reap the job so an exited command never stays a zombie. Wait with
    // WNOWAIT first so stop_matching_jobs can never signal a reaped PID, and
    // keep the shell unreaped while its group still runs (see `held`).
    #[cfg(unix)]
    let waiter_id = job_id.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            // The shell's exit code, read without reaping it. None when the
            // exit could not be observed that way.
            let mut observed = None;
            if let Ok(mut exits) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
            {
                loop {
                    enum Poll {
                        Retry,
                        Exited(Option<i32>),
                        Unknown,
                        Pending,
                    }
                    let state = {
                        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                        let rc = unsafe {
                            libc::waitid(
                                libc::P_PID,
                                pid,
                                &mut info,
                                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                            )
                        };
                        if rc < 0 {
                            if std::io::Error::last_os_error().kind()
                                == std::io::ErrorKind::Interrupted
                            {
                                Poll::Retry
                            } else {
                                Poll::Unknown
                            }
                        } else if unsafe { info.si_pid() } == pid as i32 {
                            Poll::Exited(
                                (info.si_code == libc::CLD_EXITED)
                                    .then(|| unsafe { info.si_status() }),
                            )
                        } else {
                            Poll::Pending
                        }
                    };
                    match state {
                        Poll::Retry => continue,
                        Poll::Exited(code) => {
                            observed = Some(code);
                            break;
                        }
                        Poll::Unknown => break,
                        Poll::Pending => {
                            if exits.recv().await.is_none() {
                                break;
                            }
                        }
                    }
                }
            }
            let mut held = false;
            if let Some(code) = observed {
                // The shell is a zombie: its group's number is still ours.
                let mut jobs = lock_background();
                if let Some(job) = jobs.iter_mut().find(|job| job.id == waiter_id) {
                    job.log = None;
                    job.exit = Some(code);
                    job.exited_at = Some(std::time::Instant::now());
                    job.held = Some(child);
                    held = job.alive();
                } else {
                    let _ = child.try_wait();
                }
            } else {
                // Without an unreaped view of the exit, the group's number is
                // given up with the shell: its job is never signalled again.
                let code = child.wait().await.ok().and_then(|status| status.code());
                if let Some(job) = lock_background().iter_mut().find(|job| job.id == waiter_id) {
                    job.log = None;
                    job.exit = Some(code);
                    job.exited_at = Some(std::time::Instant::now());
                    #[cfg(target_os = "linux")]
                    {
                        job.lifetime = None;
                    }
                }
            }
            done.notify_waiters();
            // Nothing reports when the rest of a held shell's group exits, so
            // look again with growing pauses and reap the shell once it has:
            // a zombie would still answer `kill -0` for the job's PID.
            let mut pause = Duration::from_millis(20);
            while held {
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(Duration::from_secs(1));
                let mut jobs = lock_background();
                held = jobs
                    .iter_mut()
                    .find(|job| job.id == waiter_id)
                    .is_some_and(|job| job.held.is_some() && job.alive());
            }
        }
        #[cfg(not(unix))]
        let _ = child.wait().await;
    });
    // Cleanup (a sandbox change, an abort) cancels the token before it sweeps
    // registered jobs. A job registered after that sweep sees the token and
    // ends itself, so none starts under permissions that no longer apply.
    #[cfg(unix)]
    if cancel.is_cancelled() {
        stop_matching_jobs(|job| job.id != job_id);
        return Err(failure("Shell cancelled"));
    }
    let polling = if cfg!(unix) {
        "Use background_read with job_id and offset for progress, background_list to inspect jobs, or background_stop with pid to stop it; "
    } else {
        ""
    };
    Ok(ToolOutput {
        title: format!(
            "background {}",
            command.chars().take(60).collect::<String>()
        ),
        output: format!(
            "Started in the background as job {job_id} (pid {pid}).\nOutput: {}\n{polling}`kill {pid}` stops it. It keeps running across tool calls and is stopped when ocmini exits.",
            log.display()
        ),
        metadata: json!({"background":true,"jobID":job_id,"pid":pid,"outputPath":log.to_string_lossy()}),
    })
}

pub fn tracked_background(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // A held shell is tracked too: it keeps its group's number reserved
        // for the job, so no generic reaper may free it.
        lock_background()
            .iter()
            .any(|job| job.pid == pid && (job.exit.is_none() || job.held.is_some()))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[cfg(unix)]
    async fn large_shell_output_preserves_the_middle_stderr_and_exit_status() {
        let root = tempfile::tempdir().unwrap();
        let text = format!(
            "BEGIN\n{}MIDDLE_MARKER\n{}END\n",
            "ordinary line\n".repeat(10_000),
            "ordinary line\n".repeat(10_000)
        );
        std::fs::write(root.path().join("input.txt"), &text).unwrap();
        let result = shell(
            "cat input.txt; cat input.txt >&2; exit 7",
            root.path(),
            Duration::from_secs(5),
            CancellationToken::new(),
            &root.path().join("output"),
        )
        .await
        .unwrap();
        assert!(result.output.starts_with("BEGIN"));
        assert!(result.output.contains("END"));
        assert!(result.output.contains("exit code: 7"));
        assert!(!result.output.contains("MIDDLE_MARKER"));
        assert!(result.output.len() < output::MAX_OUTPUT + 1024);
        assert_eq!(result.metadata["exit"], 7);
        assert_eq!(result.metadata["outputBytes"], text.len() * 2);
        let path = result.metadata["outputPath"].as_str().unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("{text}\n[stderr]\n{text}\n[exit code: 7]")
        );
        let read = crate::tools::files::run(
            root.path().to_str().unwrap(),
            "read",
            &json!({"filePath":path,"offset":10002,"limit":1}),
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(read.output.contains("MIDDLE_MARKER"));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn shell_spill_boundaries_preserve_exact_bytes() {
        let root = tempfile::tempdir().unwrap();
        for size in [
            output::MAX_OUTPUT,
            output::MAX_OUTPUT + 1,
            MAX_CAPTURE,
            MAX_CAPTURE + 1,
        ] {
            let directory = root.path().join(format!("output-{size}"));
            let mut bytes = vec![b'x'; size];
            bytes[size / 2] = 0xff;
            std::fs::write(root.path().join("input"), &bytes).unwrap();
            let result = shell(
                "cat input",
                root.path(),
                Duration::from_secs(5),
                CancellationToken::new(),
                &directory,
            )
            .await
            .unwrap();
            // Lossy UTF-8 rendering can cross the preview limit even when the
            // raw byte count is exactly at it. The saved file must stay exact.
            assert_eq!(
                std::fs::read(result.metadata["outputPath"].as_str().unwrap()).unwrap(),
                bytes
            );
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn cancelled_large_capture_leaves_no_saved_output() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("output");
        let cancel = CancellationToken::new();
        let flag = cancel.clone();
        let ready = root.path().join("ready");
        tokio::spawn(async move {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            flag.cancel();
        });
        let result = shell(
            "head -c 1048576 /dev/zero; touch ready; sleep 30",
            root.path(),
            Duration::from_secs(5),
            cancel,
            &directory,
        )
        .await;
        assert!(result.unwrap_err().message.contains("cancelled"));
        // Anonymous capture files close and disappear without publishing an
        // incomplete result when execution is cancelled.
        assert!(std::fs::read_dir(directory).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("tool_")
        }));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn shell_uses_directory_and_reports_exit() {
        let root = crate::test_tempdir().unwrap();
        let directory = root.path();
        let result = shell(
            "pwd; printf 'problem' >&2; exit 7",
            directory,
            Duration::from_secs(2),
            CancellationToken::new(),
            directory,
        )
        .await
        .unwrap();
        assert!(result.output.contains(&directory.display().to_string()));
        assert!(result.output.contains("problem"));
        assert_eq!(result.metadata["exit"], 7);
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn timeout_kills_descendants_and_reaps_shell() {
        let directory = std::env::temp_dir();
        let pidfile = directory.join(format!("ocmini-test-{}", crate::types::hex_id("pid_")));
        let command = format!("sleep 30 & echo $$ $! > '{}'; wait", pidfile.display());
        let result = shell(
            &command,
            &directory,
            Duration::from_secs(1),
            CancellationToken::new(),
            &directory,
        )
        .await;
        assert_eq!(result.unwrap().metadata["timeout"], true);
        let pids: Vec<i32> = std::fs::read_to_string(&pidfile)
            .unwrap()
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        let _ = std::fs::remove_file(pidfile);
        assert!(
            !Path::new(&format!("/proc/{}", pids[0])).exists(),
            "Shell was not reaped"
        );
        assert_process_stopped(pids[1]).await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn cancellation_is_prompt() {
        let cancel = CancellationToken::new();
        let flag = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            flag.cancel();
        });
        let result = shell(
            "sleep 30",
            &std::env::temp_dir(),
            Duration::from_secs(30),
            cancel,
            &std::env::temp_dir(),
        )
        .await;
        assert!(result.unwrap_err().message.contains("cancelled"));
    }
    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn dropping_execution_kills_the_process_group() {
        let pidfile = std::env::temp_dir().join(crate::types::hex_id("ocmini-drop-pid-"));
        let path = pidfile.clone();
        let task = tokio::spawn(async move {
            let command = format!("sleep 30 & echo $! > '{}'; wait", path.display());
            shell(
                &command,
                &std::env::temp_dir(),
                Duration::from_secs(30),
                CancellationToken::new(),
                &std::env::temp_dir(),
            )
            .await
        });
        for _ in 0..100 {
            if pidfile.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        task.abort();
        let _ = task.await;
        let _ = std::fs::remove_file(pidfile);
        assert_process_stopped(pid).await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn timeout_reports_the_output_captured_before_the_limit() {
        let root = tempfile::tempdir().unwrap();
        let result = shell(
            "echo BEFORE_LIMIT; echo BEFORE_STDERR >&2; sleep 30",
            root.path(),
            Duration::from_millis(500),
            CancellationToken::new(),
            &root.path().join("output"),
        )
        .await
        .unwrap();
        // The captured output survives the limit and the timeout is metadata.
        assert!(result.output.contains("BEFORE_LIMIT"), "{}", result.output);
        assert!(result.output.contains("BEFORE_STDERR"), "{}", result.output);
        assert!(
            result.output.contains("exceeding timeout 500 ms"),
            "{}",
            result.output
        );
        assert_eq!(result.metadata["timeout"], true);
        assert!(result.metadata["exit"].is_null());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_timed_out_silent_command_reports_no_output() {
        let root = tempfile::tempdir().unwrap();
        let result = shell(
            "sleep 30",
            root.path(),
            Duration::from_millis(300),
            CancellationToken::new(),
            &root.path().join("output"),
        )
        .await
        .unwrap();
        assert!(
            result.output.starts_with("(no output)"),
            "{}",
            result.output
        );
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn background_commands_survive_the_tool_call_and_stop_with_their_session() {
        let root = tempfile::tempdir().unwrap();
        let result = shell_background(
            "for i in 1 2 3 4 5 6; do echo tick $i; sleep 0.2; done",
            root.path(),
            "ses_owner",
            &root.path().join("output"),
        )
        .await
        .unwrap();
        let pid = result.metadata["pid"].as_u64().unwrap() as i32;
        let log = std::path::PathBuf::from(result.metadata["outputPath"].as_str().unwrap());
        for _ in 0..100 {
            if std::fs::read_to_string(&log).is_ok_and(|text| text.contains("tick 3")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // The tool call returned long before the job finished its later ticks.
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("tick 3"), "{text}");
        assert!(
            Path::new(&format!("/proc/{pid}")).exists(),
            "background job was stopped with the command"
        );
        // Another session's abort leaves this job alone; its own session ends it.
        cancel_background_jobs("ses_other");
        assert!(Path::new(&format!("/proc/{pid}")).exists());
        cancel_background_jobs("ses_owner");
        assert_process_stopped(pid).await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn background_poll_tracks_offsets_status_and_owner() {
        let root = tempfile::tempdir().unwrap();
        let result = shell_background_with_env(
            "printf first; sleep 0.2; printf second; exit 7",
            root.path(),
            "poll_owner",
            root.path(),
            &serde_json::Map::new(),
        )
        .await
        .unwrap();
        let id = result.metadata["jobID"].as_str().unwrap().to_owned();
        let input = |offset, limit| BackgroundReadInput {
            job_id: id.clone(),
            offset,
            limit,
        };
        assert!(read_background("poll_other", &input(0, None)).is_err());
        tokio::time::sleep(Duration::from_millis(60)).await;
        let first = read_background("poll_owner", &input(0, Some(5))).unwrap();
        assert!(first.output.starts_with("first\n[background job"));
        assert_eq!(first.metadata["status"], "running");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let next = read_background("poll_owner", &input(5, None)).unwrap();
                if next.metadata["status"] == "exited" {
                    assert!(next.output.starts_with("second\n[background job"));
                    assert_eq!(next.metadata["nextOffset"], 11);
                    assert_eq!(next.metadata["exit"], 7);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        cancel_background_jobs("poll_owner");
        assert!(read_background("poll_owner", &input(0, None)).is_err());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn polling_pages_are_bounded_and_reject_replaced_logs() {
        let root = tempfile::tempdir().unwrap();
        let source = format!("{}🙂end", "x".repeat(output::MAX_OUTPUT));
        std::fs::write(root.path().join("source"), &source).unwrap();
        let launch = shell_background_with_env(
            "cat source",
            root.path(),
            "page_owner",
            root.path(),
            &serde_json::Map::new(),
        )
        .await
        .unwrap();
        let id = launch.metadata["jobID"].as_str().unwrap().to_owned();
        let input = |offset| BackgroundReadInput {
            job_id: id.clone(),
            offset,
            limit: Some(u64::MAX),
        };
        let mut offset = 0;
        let mut text = String::new();
        loop {
            let page = read_background("page_owner", &input(offset)).unwrap();
            let end = page.metadata["nextOffset"].as_u64().unwrap();
            assert!(page.output.len() <= output::MAX_OUTPUT);
            let content = page.output.split("\n[background job ").next().unwrap();
            text.push_str(content);
            offset = end;
            if page.metadata["status"] == "exited" && offset == source.len() as u64 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(text, source);
        let path = launch.metadata["outputPath"].as_str().unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::write(path, "replacement").unwrap();
        assert!(read_background("page_owner", &input(0)).is_err());
        cancel_background_jobs("page_owner");
    }

    #[tokio::test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn background_poll_survives_grandchild_writes_after_shell_exit() {
        let root = tempfile::tempdir().unwrap();
        let launch = shell_background_with_env(
            "printf early; (printf '\\360\\237'; : > ready; while [ -d \"$PWD\" ] && [ ! -e release ]; do sleep 0.02; done; printf '\\231\\202late') & exit 0",
            root.path(),
            "grandchild_owner",
            root.path(),
            &serde_json::Map::new(),
        )
        .await
        .unwrap();
        let id = launch.metadata["jobID"].as_str().unwrap().to_owned();
        let input = |offset| BackgroundReadInput {
            job_id: id.clone(),
            offset,
            limit: None,
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while !root.path().join("ready").exists()
                || !lock_background()
                    .iter()
                    .any(|job| job.id == id && job.held.is_some())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the shell exited and its worker wrote a partial character");
        let page = read_background("grandchild_owner", &input(0)).unwrap();
        assert_eq!(page.metadata["status"], "running");
        let mut offset = page.metadata["nextOffset"].as_u64().unwrap();
        assert_eq!(offset, 5);
        let mut combined = page
            .output
            .split("\n[background job ")
            .next()
            .unwrap()
            .to_owned();
        std::fs::write(root.path().join("release"), b"").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let page = read_background("grandchild_owner", &input(offset)).unwrap();
                let content = page.output.split("\n[background job ").next().unwrap();
                combined.push_str(content);
                offset = page.metadata["nextOffset"].as_u64().unwrap();
                if page.metadata["status"] == "exited" {
                    assert_eq!(page.metadata["exit"], 0);
                    assert_eq!(combined, "early🙂late");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        cancel_background_jobs("grandchild_owner");
    }

    #[tokio::test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn cleanup_stops_workers_that_outlive_their_shell() {
        let root = tempfile::tempdir().unwrap();
        let launch = shell_background(
            "sleep 30 & exit 0",
            root.path(),
            "orphan_owner",
            root.path(),
        )
        .await
        .unwrap();
        let pid = launch.metadata["pid"].as_u64().unwrap() as u32;
        let id = launch.metadata["jobID"].as_str().unwrap().to_owned();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !lock_background()
                .iter()
                .any(|job| job.id == id && job.held.is_some())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(group_running(pid), "the worker outlives its shell");
        // The shell stays unreaped while its worker runs, so the group's
        // number cannot pass to an unrelated process before cleanup.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let unreaped = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } == 0
            && unsafe { info.si_pid() } == pid as i32;
        assert!(unreaped, "the exited shell is held");
        // A runner's generic reaper must leave it alone too.
        assert!(tracked_background(pid), "a held shell stays tracked");
        assert_eq!(running_jobs("orphan_owner"), 1);
        assert_eq!(
            list_background("orphan_owner").unwrap().metadata["jobs"][0]["status"],
            "running"
        );
        {
            let mut jobs = lock_background();
            let now = std::time::Instant::now();
            let job = jobs.iter_mut().find(|job| job.id == id).unwrap();
            job.exited_at = Some(now - EXITED_JOB_TTL);
            prune_exited(&mut jobs, now, EXITED_JOB_TTL);
            assert!(
                jobs.iter().any(|job| job.id == id),
                "a live worker stays tracked past the shell's retention period"
            );
        }
        cancel_background_jobs("orphan_owner");
        tokio::time::timeout(Duration::from_secs(2), async {
            while group_running(pid) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cleanup must stop the surviving worker");
    }

    #[test]
    #[cfg(unix)]
    fn prune_exited_reclaims_only_expired_finished_jobs() {
        let root = tempfile::tempdir().unwrap();
        let log_path = root.path().join("job.txt");
        std::fs::write(&log_path, "ok").unwrap();
        let identity = LogIdentity::from_metadata(&std::fs::metadata(&log_path).unwrap());
        let now = std::time::Instant::now();
        let ttl = Duration::from_secs(60);
        let mut jobs = vec![
            BackgroundJob {
                session: "s".into(),
                id: "running".into(),
                pid: 1,
                command: "sleep 10".into(),
                description: None,
                started_at: now,
                started_ms: 0,
                log: None,
                path: log_path.clone(),
                identity,
                exit: None,
                exited_at: None,
                held: None,
                #[cfg(target_os = "linux")]
                lifetime: None,
                stops: 0,
                done: std::sync::Arc::new(tokio::sync::Notify::new()),
            },
            BackgroundJob {
                session: "s".into(),
                id: "recent".into(),
                pid: 2,
                command: "true".into(),
                description: None,
                started_at: now,
                started_ms: 0,
                log: None,
                path: log_path.clone(),
                identity,
                exit: Some(Some(0)),
                exited_at: Some(now),
                held: None,
                #[cfg(target_os = "linux")]
                lifetime: None,
                stops: 0,
                done: std::sync::Arc::new(tokio::sync::Notify::new()),
            },
            BackgroundJob {
                session: "s".into(),
                id: "expired".into(),
                pid: 3,
                command: "true".into(),
                description: None,
                started_at: now - Duration::from_secs(120),
                started_ms: 0,
                log: None,
                path: log_path,
                identity,
                exit: Some(Some(0)),
                exited_at: Some(now - Duration::from_secs(120)),
                held: None,
                #[cfg(target_os = "linux")]
                lifetime: None,
                stops: 0,
                done: std::sync::Arc::new(tokio::sync::Notify::new()),
            },
        ];
        prune_exited(&mut jobs, now, ttl);
        let kept: Vec<_> = jobs.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(kept, vec!["running", "recent"]);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_cancelled_launch_leaves_no_job_running() {
        let root = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let launched = shell_background_with_description(
            "touch started-anyway",
            None,
            root.path(),
            "cancelled_launch",
            root.path(),
            &serde_json::Map::new(),
            &cancel,
        )
        .await;
        assert!(launched.is_err());
        assert_eq!(running_jobs("cancelled_launch"), 0);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!root.path().join("started-anyway").exists());
    }

    #[cfg(target_os = "linux")]
    async fn assert_process_stopped(pid: i32) {
        // SIGKILL delivery is asynchronous; the descendant can still be runnable
        // after its parent has been reaped. Accept an exited or zombie process.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound
                            || error.raw_os_error() == Some(libc::ESRCH) =>
                    {
                        return
                    }
                    Ok(state) if state.rsplit_once(") ").unwrap().1.starts_with('Z') => return,
                    Err(error) => panic!("Cannot inspect process {pid}: {error}"),
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("Shell descendant survived process group termination");
    }
    #[tokio::test]
    async fn shell_environment_is_local_to_each_process() {
        let root = tempfile::tempdir().unwrap();
        let key = "OCMINI_TEST_PROCESS_LOCAL_ENV";
        let env = serde_json::json!({(key):"private value"});
        let first = shell_with_env(
            if cfg!(windows) {
                "echo %OCMINI_TEST_PROCESS_LOCAL_ENV%"
            } else {
                r#"printf '%s' "$OCMINI_TEST_PROCESS_LOCAL_ENV""#
            },
            root.path(),
            Duration::from_secs(5),
            CancellationToken::new(),
            root.path(),
            env.as_object().unwrap(),
        );
        let second = shell(
            if cfg!(windows) {
                "if defined OCMINI_TEST_PROCESS_LOCAL_ENV (echo %OCMINI_TEST_PROCESS_LOCAL_ENV%) else (echo unset)"
            } else {
                r#"printf '%s' "${OCMINI_TEST_PROCESS_LOCAL_ENV-unset}""#
            },
            root.path(),
            Duration::from_secs(5),
            CancellationToken::new(),
            root.path(),
        );
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.unwrap().output.trim_end(), "private value");
        assert_eq!(second.unwrap().output.trim_end(), "unset");
        assert!(std::env::var_os(key).is_none());
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn background_list_and_stop_manage_session_jobs_and_kill_process_group() {
        let root = tempfile::tempdir().unwrap();
        let pidfile = root.path().join("child.pid");
        let cmd = format!(
            "trap '' TERM; sleep 30 & echo $! > '{}'; wait",
            pidfile.display()
        );
        let launched = shell_background_with_description(
            &cmd,
            Some("stubborn worker"),
            root.path(),
            "bg_mgmt_owner",
            root.path(),
            &serde_json::Map::new(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let pid = launched.metadata["pid"].as_u64().unwrap() as u32;
        let job_id = launched.metadata["jobID"].as_str().unwrap().to_owned();
        for _ in 0..100 {
            if pidfile.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let child_pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        // Owner sees the job; another session does not.
        let other_list = list_background("bg_mgmt_other").unwrap();
        assert_eq!(other_list.metadata["count"], 0);
        let list = list_background("bg_mgmt_owner").unwrap();
        assert_eq!(list.metadata["count"], 1);
        let item = &list.metadata["jobs"][0];
        assert_eq!(item["jobID"], job_id);
        assert_eq!(item["pid"], pid);
        assert_eq!(item["description"], "stubborn worker");
        assert_eq!(item["command"], cmd);
        assert_eq!(item["status"], "running");
        assert!(item["logPath"].as_str().is_some_and(|p| !p.is_empty()));
        assert!(item["startedAt"].as_i64().is_some());
        assert!(item["elapsedMs"].as_u64().is_some());

        // Another session cannot stop the job; invalid pid 0 is rejected.
        assert!(stop_background(
            "bg_mgmt_other",
            &BackgroundStopInput { pid },
            CancellationToken::new()
        )
        .await
        .is_err());
        assert!(stop_background(
            "bg_mgmt_owner",
            &BackgroundStopInput { pid: 0 },
            CancellationToken::new()
        )
        .await
        .is_err());

        // Owner stops the job; both leader (trapping TERM) and child die via process group.
        let stopped = stop_background(
            "bg_mgmt_owner",
            &BackgroundStopInput { pid },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(stopped.metadata["stopped"], true);
        assert_eq!(stopped.metadata["alreadyExited"], false);
        assert_eq!(stopped.metadata["status"], "exited");
        assert_eq!(stopped.metadata["groupExited"], true);
        assert_process_stopped(pid as i32).await;
        assert_process_stopped(child_pid).await;

        // Listing now shows exited, and stopping again reports alreadyExited cleanly.
        let after = list_background("bg_mgmt_owner").unwrap();
        assert_eq!(after.metadata["jobs"][0]["status"], "exited");
        let again = stop_background(
            "bg_mgmt_owner",
            &BackgroundStopInput { pid },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(again.metadata["stopped"], false);
        assert_eq!(again.metadata["alreadyExited"], true);
        cancel_background_jobs("bg_mgmt_owner");
    }
}
