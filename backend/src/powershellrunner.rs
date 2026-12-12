use crate::app::{APP_DATA, PowerChannels, TaskHistoryMetadata, log_base_dir};
use crate::runner::TERMINAL_PTY_ROWS;
use crate::runner::{
    RunTaskError, TERMINAL_PTY_COLS, handle_detached_action_exit,
    start_detached_task_with_requested_key, wait_for_exit,
};
use chrono::{Local, SecondsFormat};
use portable_pty::{Child, CommandBuilder, PtySize, SlavePty, native_pty_system};
use std::{
    env, fs,
    io::{Read, Write},
    path::PathBuf,
    sync::{Arc, RwLock as StdRwLock, atomic::AtomicU64, mpsc},
    thread,
    time::Duration,
};
use tokio::sync::{broadcast, mpsc as tokio_mpsc};

const POWER_OUTPUT_BROADCAST_CAPACITY: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortTaskReason {
    Aborted,
    TaskNotFound,
    NotRunning,
    AlreadyExited,
    Internal,
}

pub fn power_in(task_key: &str, input: Vec<u8>) -> anyhow::Result<()> {
    let input_tx = {
        let app = APP_DATA
            .try_read()
            .map_err(|_| anyhow::anyhow!("app lock poisoned"))?;
        let channels = app
            .tasks
            .get(task_key)
            .and_then(|task| task.power_channels.as_ref())
            .ok_or_else(|| anyhow::anyhow!("power channels not initialized for task"))?;
        channels.input_tx.clone()
    };

    input_tx
        .send(input)
        .map_err(|_| anyhow::anyhow!("power input receiver dropped"))
}

// Runs for the whole life of the PowerShell session, independent of any attached
// websocket, so history keeps growing while no page is connected.
fn spawn_output_drainer(
    task_key: String,
    output_rx: mpsc::Receiver<Vec<u8>>,
    output_stream: broadcast::Sender<Vec<u8>>,
) {
    thread::spawn(move || {
        while let Ok(output) = output_rx.recv() {
            if output.is_empty() {
                continue;
            }

            let mut app = APP_DATA.blocking_write();
            app.append_task_history(task_key.as_str(), output.as_slice());
            let _ = output_stream.send(output);
        }
    });
}

pub fn abort_task(task_key: &str) -> Result<AbortTaskReason, anyhow::Error> {
    let command_lock = {
        let mut app = APP_DATA
            .try_write()
            .map_err(|_| anyhow::anyhow!("app lock poisoned"))?;

        let Some(task) = app.tasks.get_mut(task_key) else {
            return Ok(AbortTaskReason::TaskNotFound);
        };

        let Some(command_lock) = task.running_command.take() else {
            return Ok(AbortTaskReason::NotRunning);
        };

        command_lock
    };

    let mut command = command_lock
        .write()
        .map_err(|_| anyhow::anyhow!("failed to lock running task command"))?;

    if let Err(err) = command.kill() {
        let error_message = err.to_string();
        if error_message.contains("The system cannot find the file specified")
            || error_message.contains("already exited")
        {
            return Ok(AbortTaskReason::AlreadyExited);
        }

        return Err(anyhow::anyhow!("failed to kill task {task_key}: {err}"));
    }

    let exit_code = command
        .wait()
        .map_err(|err| anyhow::anyhow!("failed waiting for task {task_key} to exit: {err}"))?;

    eprintln!("[abort_task] task {task_key} exited with code: {exit_code}");

    Ok(AbortTaskReason::Aborted)
}

pub async fn main_powershell_for_task(
    task_key: &str,
    command: &str,
    folder: &str,
) -> anyhow::Result<broadcast::Receiver<Vec<u8>>> {
    let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();
    let (output_tx, output_rx) = mpsc::channel::<Vec<u8>>();
    let (output_stream, _) = broadcast::channel::<Vec<u8>>(POWER_OUTPUT_BROADCAST_CAPACITY);
    // Subscribe before the drainer starts so the first output is not missed.
    let output_subscription = output_stream.subscribe();

    {
        let mut app = APP_DATA.write().await;
        app.set_task_power_channels(
            task_key,
            PowerChannels {
                input_tx,
                output_stream: output_stream.clone(),
            },
        )
        .map_err(|err| anyhow::anyhow!(err))?;
    }

    spawn_output_drainer(task_key.to_string(), output_rx, output_stream);

    let command = command.to_string();
    let folder = folder.to_string();

    let task_key_owned = task_key.to_string();

    thread::spawn(
        move || match run_in_powershell(input_rx, output_tx, &command, &folder) {
            Ok(ok) => {
                if let Ok(mut app) = APP_DATA.try_write() {
                    app.running_task = None;
                    let _ = app.drop_task_by_key_with_status(task_key_owned.as_str(), Some(ok));
                }
            }
            Err(err) => {
                eprintln!("[main_powershell_for_task] run_in_powershell error: {err}");
                if let Ok(mut app) = APP_DATA.try_write() {
                    app.running_task = None;
                    let _ = app.drop_task_by_key_with_status(task_key_owned.as_str(), Some(false));
                }
            }
        },
    );

    Ok(output_subscription)
}

pub async fn main_powershell_detached(
    requested_task_key: &str,
    action_name: &str,
    command: &str,
    folder: &str,
    raw_history_file_name: Option<String>,
) -> Result<String, RunTaskError> {
    if action_name != "terminal" {
        ensure_powershell_history_file(
            requested_task_key,
            action_name,
            folder,
            raw_history_file_name.as_deref(),
        );
    }
    let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();
    let (output_tx, output_rx) = mpsc::channel::<Vec<u8>>();
    let (power_output_stream, _) = broadcast::channel::<Vec<u8>>(POWER_OUTPUT_BROADCAST_CAPACITY);

    let mut child_cmd = CommandBuilder::new(resolve_powershell_exe());
    child_cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-Command",
        format!(
            "if (Get-Variable -Name PSStyle -ErrorAction SilentlyContinue) {{ $PSStyle.OutputRendering = 'Ansi' }}; Remove-Module PSReadLine -ErrorAction SilentlyContinue; {command}"
        )
        .as_str(),
    ]);
    child_cmd.cwd(folder);
    child_cmd.env("TERM", "xterm-256color");
    child_cmd.env("COLORTERM", "truecolor");
    child_cmd.env("CLICOLOR", "1");
    child_cmd.env("CLICOLOR_FORCE", "1");

    #[cfg(windows)]
    child_cmd.env(
        "PATH",
        expand_env(&std::env::var("PATH").unwrap_or_default()),
    );

    let pty = native_pty_system();
    let pair = pty
        .openpty(PtySize {
            rows: TERMINAL_PTY_ROWS,
            cols: TERMINAL_PTY_COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| RunTaskError::Internal(format!("Failed to allocate PTY: {err}")))?;

    child_cmd.env("KAJA_TERMINAL_SESSION", requested_task_key);

    let child = pair.slave.spawn_command(child_cmd).map_err(|err| {
        RunTaskError::Internal(format!("Failed to start powershell session: {err}"))
    })?;

    let reader = pair.master.try_clone_reader().map_err(|err| {
        RunTaskError::Internal(format!("Failed to open powershell reader: {err}"))
    })?;
    let writer = pair.master.take_writer().map_err(|err| {
        RunTaskError::Internal(format!("Failed to open powershell writer: {err}"))
    })?;
    let slave = pair.slave;

    let child = Arc::new(StdRwLock::new(child));
    let (task_stdin_tx, _) = tokio_mpsc::channel::<String>(1);
    let (stdout_tx, _) = broadcast::channel::<String>(1);
    let last_activity = Arc::new(AtomicU64::new(0));

    let task_key = start_detached_task_with_requested_key(
        requested_task_key,
        action_name,
        folder,
        raw_history_file_name,
        child.clone(),
        task_stdin_tx,
        stdout_tx.clone(),
        last_activity,
    )
    .await?;

    {
        let mut app = APP_DATA.write().await;
        let _ = app.set_task_power_channels(
            task_key.as_str(),
            PowerChannels {
                input_tx,
                output_stream: power_output_stream.clone(),
            },
        );
    }

    spawn_output_drainer(task_key.clone(), output_rx, power_output_stream);

    let detached_task_key = task_key.clone();
    let detached_task_key_for_ok = task_key.clone();
    let detached_task_key_for_fail = task_key.clone();
    let detached_action_name = action_name.to_string();
    let detached_folder = folder.to_string();
    let detached_command = command.to_string();
    let detached_stdout_tx = stdout_tx.clone();

    thread::spawn(move || {
        match run_in_powershell_io(input_rx, output_tx, child.clone(), reader, writer, slave) {
            Ok(ok) => {
                if ok {
                    handle_detached_action_exit(
                        detached_task_key_for_ok,
                        detached_stdout_tx,
                        child,
                        detached_action_name,
                        detached_folder,
                        Some(detached_command),
                    );
                } else {
                    let mut app = APP_DATA.blocking_write();
                    app.running_task = None;
                    let _ = app.drop_task_by_key_with_status(
                        detached_task_key_for_fail.as_str(),
                        Some(false),
                    );
                }
            }
            Err(err) => {
                eprintln!("[main_powershell_detached] run loop error: {err}");

                let mut app = APP_DATA.blocking_write();
                app.running_task = None;
                let _ = app
                    .drop_task_by_key_with_status(detached_task_key_for_fail.as_str(), Some(false));
            }
        }
    });

    Ok(task_key)
}

#[cfg(windows)]
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;

#[cfg(windows)]
fn expand_env(s: &str) -> String {
    let input: Vec<u16> = s.encode_utf16().chain([0]).collect();

    unsafe {
        let len = ExpandEnvironmentStringsW(input.as_ptr(), std::ptr::null_mut(), 0);
        let mut output = vec![0u16; len as usize];

        ExpandEnvironmentStringsW(input.as_ptr(), output.as_mut_ptr(), len);

        String::from_utf16_lossy(&output[..len as usize - 1])
    }
}

fn resolve_windows_powershell_exe() -> String {
    // Prefer PowerShell 7 (pwsh) because it emits ANSI/VT output more reliably
    // for downstream renderers than legacy Windows PowerShell 5.1.
    let mut candidates = Vec::<PathBuf>::new();

    for key in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Ok(base) = env::var(key) {
            let trimmed = base.trim();
            if trimmed.is_empty() {
                continue;
            }

            let root = PathBuf::from(trimmed).join("PowerShell");
            candidates.push(root.join("7").join("pwsh.exe"));
            candidates.push(root.join("7-preview").join("pwsh.exe"));
        }
    }

    for candidate in candidates {
        if candidate.is_file() {
            return candidate.to_string_lossy().to_string();
        }
    }

    if let Ok(system_root) = env::var("SystemRoot") {
        let trimmed = system_root.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe");
            if candidate.is_file() {
                return candidate.to_string_lossy().to_string();
            }
        }
    }

    r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".to_string()
}

pub fn is_windows_shell_command(command: &str) -> bool {
    matches!(
        command.trim().to_ascii_lowercase().as_str(),
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe"
    )
}

fn run_in_powershell_io(
    input_rx: mpsc::Receiver<Vec<u8>>,
    output_tx: mpsc::Sender<Vec<u8>>,
    child: Arc<StdRwLock<Box<dyn Child + Send + Sync>>>,
    mut reader: Box<dyn Read + Send>,
    mut writer: Box<dyn Write + Send>,
    _slave: Box<dyn SlavePty + Send>,
) -> anyhow::Result<bool> {
    let (auto_input_tx, auto_input_rx) = mpsc::channel::<Vec<u8>>();
    let output_tx_for_exit = output_tx.clone();

    let startup_banner = b"Shell starting.\r\n".to_vec();
    let _ = output_tx.send(startup_banner);

    let pty_output_thread = thread::spawn(move || {
        let mut buf = [0u8; 1024];
        let mut pending = Vec::new();

        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    eprintln!("[pty] EOF");
                    break;
                }
                Ok(n) => {
                    let mut combined = pending;
                    combined.extend_from_slice(&buf[..n]);

                    let (sanitized_out, cpr_count, trailing_pending) = strip_cpr_queries(&combined);
                    pending = trailing_pending;

                    for _ in 0..cpr_count {
                        let reply = format!("\x1b[{};{}R", TERMINAL_PTY_ROWS, TERMINAL_PTY_COLS)
                            .into_bytes();
                        let _ = auto_input_tx.send(reply);
                    }

                    if !sanitized_out.is_empty() {
                        if output_tx.send(sanitized_out).is_err() {
                            eprintln!("[pty->main] output receiver dropped");
                            break;
                        }
                    }
                }
                Err(err) => {
                    eprintln!("[pty] read error: {err}");
                    break;
                }
            }
        }

        eprintln!("[pty output thread] exiting");
    });

    writer.flush()?;

    let (child_exit_tx, child_exit_rx) = mpsc::channel::<bool>();
    let child_wait_thread = thread::spawn(move || {
        let status = wait_for_exit(child).ok();
        let ok = status.as_ref().is_some_and(|exit| exit.exit_code() == 0);
        let exit_message = match status.as_ref() {
            Some(exit) => format!("OK. Exited with code: {}\n", exit.exit_code()),
            None => "OK. Exited with code: unknown\n".to_string(),
        };

        let _ = output_tx_for_exit.send(exit_message.into_bytes());
        eprintln!("[power child] exited with status: {status:?}");
        let _ = child_exit_tx.send(ok);
    });

    let mut pending_prefix = None;
    let mut pending_ss3 = Vec::new();
    let mut exit_ok = false;

    loop {
        if let Ok(ok) = child_exit_rx.try_recv() {
            exit_ok = ok;
            break;
        }

        while let Ok(auto) = auto_input_rx.try_recv() {
            if writer.write_all(&auto).is_err() || writer.flush().is_err() {
                break;
            }
        }

        match input_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(mapped) => {
                let mapped =
                    normalize_windows_extended_keys(&mapped, &mut pending_prefix, &mut pending_ss3);
                let mapped = normalize_line_endings_for_pty(&mapped);

                if writer.write_all(&mapped).is_err() || writer.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    drop(writer);
    let _ = pty_output_thread.join();
    let _ = child_wait_thread.join();

    Ok(exit_ok)
}

pub fn run_in_powershell(
    input_rx: mpsc::Receiver<Vec<u8>>,
    output_tx: mpsc::Sender<Vec<u8>>,
    command: &str,
    folder: &str,
) -> anyhow::Result<bool> {
    let pty = native_pty_system();
    let pair = pty.openpty(PtySize {
        rows: TERMINAL_PTY_ROWS,
        cols: TERMINAL_PTY_COLS,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    let mut cmd = CommandBuilder::new(resolve_powershell_exe());
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NoExit",
        "-Command",
        format!(
            "if (Get-Variable -Name PSStyle -ErrorAction SilentlyContinue) {{ $PSStyle.OutputRendering = 'Ansi' }}; Remove-Module PSReadLine -ErrorAction SilentlyContinue; {command}"
        )
        .as_str(),
    ]);
    cmd.cwd(folder);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd.env("CLICOLOR", "1");
    cmd.env("CLICOLOR_FORCE", "1");

    #[cfg(windows)]
    cmd.env("PATH", expand_env(&std::env::var("PATH")?));

    let child = pair.slave.spawn_command(cmd)?;
    let reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;
    let slave = pair.slave;

    let ok = run_in_powershell_io(
        input_rx,
        output_tx,
        Arc::new(StdRwLock::new(child)),
        reader,
        writer,
        slave,
    )?;

    Ok(ok)
}

pub fn resolve_full_path_to_shell() -> String {
    //return "/snap/bin/powershell".to_string();
    return resolve_powershell_windows();
}

fn resolve_powershell_windows() -> String {
    // Prefer PowerShell 7 (pwsh) because it emits ANSI/VT output more reliably
    // for downstream renderers than legacy Windows PowerShell 5.1.
    let mut candidates = Vec::<PathBuf>::new();

    for key in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Ok(base) = env::var(key) {
            let trimmed = base.trim();
            if trimmed.is_empty() {
                continue;
            }

            let root = PathBuf::from(trimmed).join("PowerShell");
            candidates.push(root.join("7").join("pwsh.exe"));
            candidates.push(root.join("7-preview").join("pwsh.exe"));
        }
    }

    for candidate in candidates {
        if candidate.is_file() {
            return candidate.to_string_lossy().to_string();
        }
    }

    if let Ok(system_root) = env::var("SystemRoot") {
        let trimmed = system_root.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed)
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe");
            if candidate.is_file() {
                return candidate.to_string_lossy().to_string();
            }
        }
    }

    r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".to_string()
}

fn power_env_override() -> Option<String> {
    let override_value = env::var("POWER").ok()?;
    let trimmed = override_value.trim();

    if trimmed.is_empty() {
        return None;
    }

    let normalized = trimmed.to_ascii_lowercase();
    if matches!(normalized.as_str(), "1" | "true" | "yes" | "on") {
        return None;
    }

    Some(trimmed.to_string())
}

#[cfg(windows)]
pub fn resolve_powershell_exe() -> String {
    power_env_override().unwrap_or_else(resolve_windows_powershell_exe)
}

#[cfg(not(windows))]
pub fn resolve_powershell_exe() -> String {
    power_env_override().unwrap_or_else(|| "pwsh".to_string())
}

fn normalize_line_endings_for_pty(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;

    while i < input.len() {
        match input[i] {
            b'\r' => {
                out.push(b'\r');
                // Collapse CRLF into a single CR so Enter is submitted once.
                if i + 1 < input.len() && input[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'\n' => {
                // Map bare LF to CR for PowerShell/PSReadLine compatibility.
                out.push(b'\r');
                i += 1;
            }
            b'\t' => {
                out.push(b'\t');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }

    out
}

fn normalize_windows_extended_keys(
    input: &[u8],
    pending_prefix: &mut Option<u8>,
    pending_ss3: &mut Vec<u8>,
) -> Vec<u8> {
    // In some Windows console paths, arrows arrive as legacy extended key bytes
    // (0x00/0xE0 prefix + scan code) instead of ANSI CSI sequences.
    let mut buffer = Vec::with_capacity(pending_ss3.len() + input.len());
    buffer.extend_from_slice(pending_ss3);
    buffer.extend_from_slice(input);
    pending_ss3.clear();

    let mut out = Vec::with_capacity(buffer.len());
    let mut i = 0;

    if let Some(prefix) = pending_prefix.take() {
        if let Some(&scan) = buffer.first() {
            match (prefix, scan) {
                (0x00 | 0xE0, 0x48) => out.extend_from_slice(b"\x1b[A"), // Up
                (0x00 | 0xE0, 0x50) => out.extend_from_slice(b"\x1b[B"), // Down
                _ => {
                    out.push(prefix);
                    out.push(scan);
                }
            }
            i = 1;
        } else {
            *pending_prefix = Some(prefix);
            return out;
        }
    }

    while i < buffer.len() {
        // Some terminal paths emit SS3 cursor sequences (ESC O A/B) for arrows.
        // Normalize to CSI (ESC [ A/B) so shells/readline receive a stable form.
        if buffer[i] == 0x1B {
            if i + 1 >= buffer.len() {
                pending_ss3.extend_from_slice(&buffer[i..]);
                break;
            }
            if buffer[i + 1] == b'O' {
                if i + 2 >= buffer.len() {
                    pending_ss3.extend_from_slice(&buffer[i..]);
                    break;
                }
                match buffer[i + 2] {
                    b'A' => {
                        out.extend_from_slice(b"\x1b[A"); // Up
                        i += 3;
                        continue;
                    }
                    b'B' => {
                        out.extend_from_slice(b"\x1b[B"); // Down
                        i += 3;
                        continue;
                    }
                    _ => {}
                }
            }
        }

        if buffer[i] == 0x00 || buffer[i] == 0xE0 {
            if i + 1 >= buffer.len() {
                *pending_prefix = Some(buffer[i]);
                break;
            }

            match buffer[i + 1] {
                0x48 => {
                    out.extend_from_slice(b"\x1b[A"); // Up
                    i += 2;
                    continue;
                }
                0x50 => {
                    out.extend_from_slice(b"\x1b[B"); // Down
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        out.push(buffer[i]);
        i += 1;
    }

    out
}

fn ensure_powershell_history_file(
    task_key: &str,
    action_name: &str,
    project_folder: &str,
    raw_history_file_name: Option<&str>,
) {
    let base_dir = log_base_dir();
    if let Err(err) = fs::create_dir_all(base_dir.as_path()) {
        eprintln!(
            "[powershellrunner] failed to create history directory {}: {}",
            base_dir.display(),
            err
        );
        return;
    }

    let datestamp = Local::now().format("%Y%m%dT%H%M%S%.3f%z").to_string();
    let raw_file_name = raw_history_file_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("{}.raw", datestamp));
    let raw_path = base_dir.join(raw_file_name);
    let meta_path = base_dir.join(format!("{}.json", datestamp));

    if let Err(err) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(raw_path.as_path())
    {
        eprintln!(
            "[powershellrunner] failed to create/open raw history file {}: {}",
            raw_path.display(),
            err
        );
        return;
    }

    let metadata = TaskHistoryMetadata {
        datestamp,
        task_key: task_key.to_string(),
        project: project_folder.to_string(),
        action: action_name.to_string(),
        status: "running".to_string(),
        started_at: Local::now().to_rfc3339_opts(SecondsFormat::Secs, false),
        finished_at: None,
        raw_file: raw_path.to_string_lossy().to_string(),
        branch: String::new(),
        latest_built_commit: String::new(),
    };

    let serialized = match serde_json::to_string_pretty(&metadata) {
        Ok(value) => value,
        Err(err) => {
            eprintln!(
                "[powershellrunner] failed to serialize history metadata for {}: {}",
                task_key, err
            );
            return;
        }
    };

    if let Err(err) = fs::write(meta_path.as_path(), serialized) {
        eprintln!(
            "[powershellrunner] failed to write history metadata {}: {}",
            meta_path.display(),
            err
        );
        return;
    }

    if let Ok(mut app) = APP_DATA.try_write() {
        app.task_history_metadata
            .insert(task_key.to_string(), metadata);
    }
}

fn strip_cpr_queries(input: &[u8]) -> (Vec<u8>, usize, Vec<u8>) {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    let mut cpr_count = 0;

    while i < input.len() {
        if input[i] == 0x1B {
            // Keep incomplete escape tails for the next read.
            if i + 1 >= input.len() {
                return (out, cpr_count, input[i..].to_vec());
            }

            if input[i + 1] == b'[' {
                if i + 2 >= input.len() {
                    return (out, cpr_count, input[i..].to_vec());
                }

                if input[i + 2] == b'6' {
                    if i + 3 >= input.len() {
                        return (out, cpr_count, input[i..].to_vec());
                    }

                    if input[i + 3] == b'n' {
                        cpr_count += 1;
                        i += 4;
                        continue;
                    }
                }

                if input[i + 2] == b'?' {
                    if i + 4 >= input.len() {
                        return (out, cpr_count, input[i..].to_vec());
                    }

                    if input[i + 3] == b'6' && input[i + 4] == b'n' {
                        cpr_count += 1;
                        i += 5;
                        continue;
                    }
                }
            }
        }

        out.push(input[i]);
        i += 1;
    }

    (out, cpr_count, Vec::new())
}

fn sanitize_cpr_sequences(input: &[u8], max_rows: u16, max_cols: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;

    while i < input.len() {
        if input[i] == 0x1B && i + 1 < input.len() && input[i + 1] == b'[' {
            let start = i;
            i += 2;

            let row_start = i;
            while i < input.len() && input[i].is_ascii_digit() {
                i += 1;
            }

            if i == row_start || i >= input.len() || input[i] != b';' {
                out.push(input[start]);
                i = start + 1;
                continue;
            }

            let row = std::str::from_utf8(&input[row_start..i])
                .ok()
                .and_then(|s| s.parse::<u16>().ok());

            i += 1;
            let col_start = i;
            while i < input.len() && input[i].is_ascii_digit() {
                i += 1;
            }

            if i == col_start || i >= input.len() || input[i] != b'R' {
                out.push(input[start]);
                i = start + 1;
                continue;
            }

            let col = std::str::from_utf8(&input[col_start..i])
                .ok()
                .and_then(|s| s.parse::<u16>().ok());

            if let (Some(row), Some(col)) = (row, col) {
                let row = row.clamp(1, max_rows);
                let col = col.clamp(1, max_cols);
                let rewritten = format!("\x1b[{row};{col}R");
                out.extend_from_slice(rewritten.as_bytes());
                i += 1;
                continue;
            }

            out.push(input[start]);
            i = start + 1;
            continue;
        }

        out.push(input[i]);
        i += 1;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::{
        normalize_line_endings_for_pty, normalize_windows_extended_keys, sanitize_cpr_sequences,
        strip_cpr_queries,
    };

    #[test]
    fn clamps_cpr_to_pty_bounds() {
        let input = b"\x1b[30;140R\r";
        let out = sanitize_cpr_sequences(input, 24, 80);
        assert_eq!(out, b"\x1b[24;80R\r");
    }

    #[test]
    fn leaves_non_cpr_escape_sequences_unchanged() {
        let input = b"\x1b[?25h\x1b[6n";
        let out = sanitize_cpr_sequences(input, 24, 80);
        assert_eq!(out, input);
    }

    #[test]
    fn keeps_cr_as_cr() {
        let out = normalize_line_endings_for_pty(b"\r");
        assert_eq!(out, b"\r");
    }

    #[test]
    fn maps_lf_to_cr() {
        let out = normalize_line_endings_for_pty(b"\n");
        assert_eq!(out, b"\r");
    }

    #[test]
    fn collapses_crlf_to_single_cr() {
        let out = normalize_line_endings_for_pty(b"\r\n");
        assert_eq!(out, b"\r");
    }

    #[test]
    fn maps_windows_up_extended_key_to_ansi() {
        let mut pending = None;
        let mut pending_ss3 = Vec::new();
        let out = normalize_windows_extended_keys(&[0xE0, 0x48], &mut pending, &mut pending_ss3);
        assert_eq!(out, b"\x1b[A");
        assert_eq!(pending, None);
    }

    #[test]
    fn maps_windows_down_extended_key_to_ansi() {
        let mut pending = None;
        let mut pending_ss3 = Vec::new();
        let out = normalize_windows_extended_keys(&[0xE0, 0x50], &mut pending, &mut pending_ss3);
        assert_eq!(out, b"\x1b[B");
        assert_eq!(pending, None);
    }

    #[test]
    fn strips_single_cpr_query() {
        let (out, count, pending) = strip_cpr_queries(b"\x1b[6nPS>");
        assert_eq!(out, b"PS>");
        assert_eq!(count, 1);
        assert_eq!(pending, b"");
    }

    #[test]
    fn strips_private_cpr_query() {
        let (out, count, pending) = strip_cpr_queries(b"\x1b[?6nPS>");
        assert_eq!(out, b"PS>");
        assert_eq!(count, 1);
        assert_eq!(pending, b"");
    }

    #[test]
    fn keeps_incomplete_cpr_as_pending() {
        let (out, count, pending) = strip_cpr_queries(b"abc\x1b[6");
        assert_eq!(out, b"abc");
        assert_eq!(count, 0);
        assert_eq!(pending, b"\x1b[6");
    }

    #[test]
    fn maps_split_extended_up_across_reads() {
        let mut pending = None;
        let mut pending_ss3 = Vec::new();
        let out1 = normalize_windows_extended_keys(&[0xE0], &mut pending, &mut pending_ss3);
        assert_eq!(out1, b"");
        assert_eq!(pending, Some(0xE0));

        let out2 = normalize_windows_extended_keys(&[0x48], &mut pending, &mut pending_ss3);
        assert_eq!(out2, b"\x1b[A");
        assert_eq!(pending, None);
    }

    #[test]
    fn maps_ss3_up_to_csi_up() {
        let mut pending = None;
        let mut pending_ss3 = Vec::new();
        let out = normalize_windows_extended_keys(b"\x1bOA", &mut pending, &mut pending_ss3);
        assert_eq!(out, b"\x1b[A");
    }

    #[test]
    fn maps_ss3_down_to_csi_down() {
        let mut pending = None;
        let mut pending_ss3 = Vec::new();
        let out = normalize_windows_extended_keys(b"\x1bOB", &mut pending, &mut pending_ss3);
        assert_eq!(out, b"\x1b[B");
    }

    #[test]
    fn maps_split_ss3_up_across_reads() {
        let mut pending = None;
        let mut pending_ss3 = Vec::new();

        let out1 = normalize_windows_extended_keys(b"\x1b", &mut pending, &mut pending_ss3);
        assert_eq!(out1, b"");
        assert_eq!(pending_ss3, b"\x1b");

        let out2 = normalize_windows_extended_keys(b"OA", &mut pending, &mut pending_ss3);
        assert_eq!(out2, b"\x1b[A");
        assert!(pending_ss3.is_empty());
    }

    #[test]
    fn maps_split_ss3_down_across_reads() {
        let mut pending = None;
        let mut pending_ss3 = Vec::new();

        let out1 = normalize_windows_extended_keys(b"\x1bO", &mut pending, &mut pending_ss3);
        assert_eq!(out1, b"");
        assert_eq!(pending_ss3, b"\x1bO");

        let out2 = normalize_windows_extended_keys(b"B", &mut pending, &mut pending_ss3);
        assert_eq!(out2, b"\x1b[B");
        assert!(pending_ss3.is_empty());
    }
}
