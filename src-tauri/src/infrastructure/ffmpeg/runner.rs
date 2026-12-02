use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::application::error::{AppError, AppResult};

/// Upper bound on retained stderr lines.
///
/// FFmpeg can emit tens of thousands of warning lines on a damaged file. Keeping
/// them all would grow unbounded for the lifetime of a long export, so only the
/// tail is kept: the failure reason is always in the last few lines.
const MAX_STDERR_LINES: usize = 80;

/// Live encoding progress, derived from FFmpeg's machine-readable stream.
#[derive(Debug, Clone, Copy, Default)]
pub struct Progress {
    /// Output position in seconds, which is what maps onto a progress bar.
    pub out_time: f64,
    pub frame: u64,
    pub fps: f64,
    /// Encoding rate relative to real time, as reported by FFmpeg.
    pub speed: f64,
}

/// How hard the system is asked to run a child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// Whatever the scheduler decides. Right for work the editor starts on its
    /// own account, such as the filmstrip, which must not take the processor
    /// away from the window the user is working in.
    Ordinary,
    /// Work the editor itself is waiting on: the preview copy a file cannot be
    /// edited without.
    ///
    /// Kept at the ordinary priority class, so the editor stays as responsive
    /// while it runs as it ever was, but exempt from the throttling described
    /// under `Export`. That throttling only begins once the editor is no longer
    /// in front — when there is nothing on screen of ours left to protect, and
    /// the person who opened a long recording and went to read something else
    /// came back to find it still "preparing".
    Awaited,
    /// Work the user is sitting and waiting for: an export.
    ///
    /// Windows 11 decides how fast a process may run from whether its windows
    /// are in front, and FFmpeg has none, so it inherits the verdict on the
    /// editor. The moment the editor loses the focus the encoder is moved to
    /// low quality of service — slower clocks, the efficiency cores on a hybrid
    /// processor — and an export that ran at a steady pace crawls until the
    /// window comes back. An export does not become less wanted because the
    /// person waiting for it opened a browser, so this opts the process out of
    /// that throttling and lifts it one step above ordinary work, which is what
    /// keeps its pace when it is no longer the thing on screen.
    ///
    /// One step and not `HIGH_PRIORITY_CLASS`: an encoder saturates every core,
    /// and at high priority the browser the user switched to would stutter
    /// under it, which trades one complaint for another.
    Export,
}

/// Builds a child process that never flashes a console window on Windows.
///
/// Without `CREATE_NO_WINDOW` every FFmpeg invocation pops a black console for a
/// few frames. With one process per thumbnail that is a visible strobe.
fn spawn_command(program: &Path, priority: Priority) -> Command {
    let mut command = Command::new(program);
    command.kill_on_drop(true);

    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::ABOVE_NORMAL_PRIORITY_CLASS;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // The priority class is a creation flag rather than a call after the
        // spawn, so the process never runs a single instruction without it.
        let class = match priority {
            Priority::Ordinary | Priority::Awaited => 0,
            Priority::Export => ABOVE_NORMAL_PRIORITY_CLASS,
        };
        command.creation_flags(CREATE_NO_WINDOW | class);
    }

    command
}

/// Starts a tool with both output streams piped, at the given priority.
fn spawn_piped(program: &Path, args: &[String], priority: Priority) -> AppResult<Child> {
    let child = spawn_command(program, priority)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AppError::Internal(format!("could not start FFmpeg: {e}")))?;

    if priority != Priority::Ordinary {
        exempt_from_throttling(&child);
    }

    Ok(child)
}

/// Tells Windows never to apply EcoQoS to the process.
///
/// Throttling has no creation flag, so this runs on the handle straight after
/// the spawn. Setting `EXECUTION_SPEED` in the control mask with the state left
/// clear is the documented way to say "high quality of service, always", which
/// overrides the heuristic that follows window focus; `IGNORE_TIMER_RESOLUTION`
/// is cleared the same way so a backgrounded encoder keeps its timer requests.
///
/// A failure is logged and otherwise ignored: an export that runs at the
/// ordinary pace is still an export, and older Windows 10 builds refuse the
/// call outright.
#[cfg(windows)]
fn exempt_from_throttling(child: &Child) {
    use windows_sys::Win32::System::Threading::{
        ProcessPowerThrottling, SetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE,
    };

    let Some(handle) = child.raw_handle() else {
        return;
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: the handle belongs to a child this process spawned and still
    // owns, so it is open and carries every access right; the pointer and the
    // size describe one live, correctly laid out structure.
    let applied = unsafe {
        SetProcessInformation(
            handle,
            ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if applied == 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "the export could not be exempted from power throttling"
        );
    }
}

#[cfg(not(windows))]
fn exempt_from_throttling(_child: &Child) {}

/// Runs a tool to completion and returns its stdout.
///
/// Used for short, bounded invocations such as probing. Arguments are passed as a
/// vector and never interpolated into a shell string, so a file name containing
/// quotes, semicolons or ampersands is inert.
pub async fn run_capturing_stdout(program: &Path, args: &[String]) -> AppResult<String> {
    let output = spawn_command(program, Priority::Ordinary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| AppError::Internal(format!("could not start {}: {e}", program.display())))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::ProbeFailed(tail(&stderr, 10)));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Runs a tool to completion and returns its raw stdout bytes.
///
/// Separate from the string variant because image data piped out of FFmpeg is
/// binary; decoding it as UTF-8 would replace every invalid byte and corrupt the
/// result beyond recovery.
pub async fn run_capturing_bytes(program: &Path, args: &[String]) -> AppResult<Vec<u8>> {
    let output = spawn_command(program, Priority::Ordinary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| AppError::Internal(format!("could not start {}: {e}", program.display())))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::EncodeFailed(tail(&stderr, 6)));
    }

    Ok(output.stdout)
}

/// Runs FFmpeg to completion, reporting progress and honouring cancellation.
///
/// Answers with the last progress FFmpeg reported, which is how a caller can
/// tell a run that wrote nothing from one that wrote what was asked: FFmpeg
/// exits with zero either way.
///
/// `on_progress` is called from the reader task, so it must be cheap and must not
/// block; emitting a Tauri event is fine, doing file IO is not.
pub async fn run_with_progress<F>(
    program: &Path,
    args: &[String],
    priority: Priority,
    mut cancel: watch::Receiver<bool>,
    mut on_progress: F,
) -> AppResult<Progress>
where
    F: FnMut(Progress) + Send + 'static,
{
    let mut child = spawn_piped(program, args, priority)?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::Internal("FFmpeg stdout was not captured".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| AppError::Internal("FFmpeg stderr was not captured".into()))?;

    // Progress arrives on stdout as `key=value` lines terminated by `progress=`.
    let progress_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut pending = Progress::default();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some((key, value)) = line.split_once('=') {
                apply_progress_field(&mut pending, key.trim(), value.trim());
                if key.trim() == "progress" {
                    on_progress(pending);
                }
            }
        }
        pending
    });

    // Diagnostics are read concurrently; leaving stderr unread would deadlock
    // FFmpeg once the pipe buffer fills on a file that produces many warnings.
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut kept: VecDeque<String> = VecDeque::with_capacity(MAX_STDERR_LINES);
        while let Ok(Some(line)) = lines.next_line().await {
            if kept.len() == MAX_STDERR_LINES {
                kept.pop_front();
            }
            kept.push_back(line);
        }
        kept.into_iter().collect::<Vec<_>>().join("\n")
    });

    let status = tokio::select! {
        status = child.wait() => {
            status.map_err(|e| AppError::Internal(format!("FFmpeg could not be awaited: {e}")))?
        }
        _ = wait_for_cancel(&mut cancel) => {
            // Terminate the child, then still await both readers so their pipes
            // close and the tasks cannot outlive this call.
            let _ = child.kill().await;
            progress_task.abort();
            let _ = stderr_task.await;
            return Err(AppError::Cancelled);
        }
    };

    let last = progress_task.await.unwrap_or_default();
    let diagnostics = stderr_task.await.unwrap_or_default();

    if !status.success() {
        return Err(AppError::EncodeFailed(tail(&diagnostics, 12)));
    }

    Ok(last)
}

/// Resolves when the cancellation flag is set.
///
/// The flag is copied out of the watch guard before any await point. Holding the
/// guard across one would make the whole future non-Send, which a Tauri command
/// cannot be.
async fn wait_for_cancel(receiver: &mut watch::Receiver<bool>) {
    loop {
        let cancelled = *receiver.borrow();
        if cancelled {
            return;
        }
        if receiver.changed().await.is_err() {
            // Every sender is gone, so the flag can never be set. Parking here
            // leaves the sibling branch of the select to decide the outcome.
            std::future::pending::<()>().await;
        }
    }
}

fn apply_progress_field(progress: &mut Progress, key: &str, value: &str) {
    match key {
        // Microseconds. Older builds spell the same field `out_time_ms`, which is
        // also microseconds despite the name, so both are treated identically.
        "out_time_us" | "out_time_ms" => {
            if let Ok(micros) = value.parse::<i64>() {
                progress.out_time = (micros.max(0) as f64) / 1_000_000.0;
            }
        }
        "frame" => {
            if let Ok(frame) = value.parse::<u64>() {
                progress.frame = frame;
            }
        }
        "fps" => {
            if let Ok(fps) = value.parse::<f64>() {
                progress.fps = fps;
            }
        }
        "speed" => {
            if let Ok(speed) = value.trim_end_matches('x').parse::<f64>() {
                progress.speed = speed;
            }
        }
        _ => {}
    }
}

/// Keeps the last `lines` lines of a diagnostic blob, trimmed.
fn tail(text: &str, lines: usize) -> String {
    let collected: Vec<&str> =
        text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let start = collected.len().saturating_sub(lines);
    collected[start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_fields_are_parsed() {
        let mut progress = Progress::default();
        apply_progress_field(&mut progress, "out_time_us", "4120000");
        apply_progress_field(&mut progress, "frame", "123");
        apply_progress_field(&mut progress, "speed", "1.5x");

        assert!((progress.out_time - 4.12).abs() < 1e-9);
        assert_eq!(progress.frame, 123);
        assert!((progress.speed - 1.5).abs() < 1e-9);
    }

    #[test]
    fn negative_timestamps_clamp_to_zero() {
        let mut progress = Progress::default();
        apply_progress_field(&mut progress, "out_time_us", "-42");
        assert_eq!(progress.out_time, 0.0);
    }

    #[test]
    fn unparsable_values_leave_progress_untouched() {
        let mut progress = Progress { frame: 7, ..Progress::default() };
        apply_progress_field(&mut progress, "frame", "N/A");
        assert_eq!(progress.frame, 7);
    }

    /// Reads back what Windows recorded for a child: its priority class, and
    /// the power throttling control and state masks.
    #[cfg(windows)]
    fn scheduling_of(child: &Child) -> (u32, u32, u32) {
        use windows_sys::Win32::System::Threading::{
            GetPriorityClass, GetProcessInformation, ProcessPowerThrottling,
            PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_STATE,
        };

        let handle = child.raw_handle().expect("a running child has a handle");
        let mut state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ..Default::default()
        };
        // SAFETY: the handle is the live child's own; the buffer is one
        // structure of exactly the size passed.
        let (class, read) = unsafe {
            (
                GetPriorityClass(handle),
                GetProcessInformation(
                    handle,
                    ProcessPowerThrottling,
                    std::ptr::from_mut(&mut state).cast(),
                    std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
                ),
            )
        };
        assert_ne!(read, 0, "{}", std::io::Error::last_os_error());
        (class, state.ControlMask, state.StateMask)
    }

    /// A child that stays alive long enough to be inspected and needs nothing
    /// that a test machine might lack.
    #[cfg(windows)]
    fn idle_child(priority: Priority) -> Child {
        let ping = Path::new(&std::env::var("SystemRoot").expect("SystemRoot is set"))
            .join("System32")
            .join("PING.EXE");
        let args = ["-n", "30", "127.0.0.1"].map(String::from);
        spawn_piped(&ping, &args, priority).expect("ping starts")
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_export_is_never_throttled_and_runs_above_ordinary_work() {
        use windows_sys::Win32::System::Threading::{
            ABOVE_NORMAL_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        };

        let mut child = idle_child(Priority::Export);
        let (class, control, state) = scheduling_of(&child);
        child.kill().await.ok();

        assert_eq!(class, ABOVE_NORMAL_PRIORITY_CLASS);
        // Taken under control with the state clear means "never throttle",
        // which is different from both masks clear, "let Windows decide".
        let both = PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
        assert_eq!(control & both, both);
        assert_eq!(state & both, 0);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn ordinary_work_is_left_to_the_scheduler() {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetPriorityClass};

        let mut child = idle_child(Priority::Ordinary);
        let (class, control, _) = scheduling_of(&child);
        child.kill().await.ok();

        // Not NORMAL_PRIORITY_CLASS: a child that names no class inherits a
        // below-normal one from its parent, which is what a test runner
        // launched from a backgrounded shell often is.
        // SAFETY: the pseudo-handle of the current process is always valid.
        let parent = unsafe { GetPriorityClass(GetCurrentProcess()) };
        assert_eq!(class, parent);
        assert_eq!(control, 0);
    }

    /// The preview copy: never throttled, but no higher than the editor
    /// itself, so building it cannot make the window it is built for stutter.
    #[cfg(windows)]
    #[tokio::test]
    async fn awaited_work_is_never_throttled_but_stays_at_ordinary_priority() {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetPriorityClass, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        };

        let mut child = idle_child(Priority::Awaited);
        let (class, control, state) = scheduling_of(&child);
        child.kill().await.ok();

        // SAFETY: the pseudo-handle of the current process is always valid.
        let parent = unsafe { GetPriorityClass(GetCurrentProcess()) };
        assert_eq!(class, parent);
        assert_ne!(control & PROCESS_POWER_THROTTLING_EXECUTION_SPEED, 0);
        assert_eq!(state & PROCESS_POWER_THROTTLING_EXECUTION_SPEED, 0);
    }

    #[test]
    fn tail_keeps_only_the_last_lines() {
        let text = "one\n\ntwo\nthree\nfour";
        assert_eq!(tail(text, 2), "three\nfour");
    }
}
