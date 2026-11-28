use crate::runner::TERMINAL_PTY_COLS;
use crate::runner::TERMINAL_PTY_ROWS;
use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
use std::{
    env,
    io::Read,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread,
};

struct PowerChannels {
    input_tx: mpsc::Sender<Vec<u8>>,
    output_rx: Arc<Mutex<mpsc::Receiver<Vec<u8>>>>,
}

fn power_channels() -> &'static Mutex<Option<PowerChannels>> {
    static POWER_CHANNELS: OnceLock<Mutex<Option<PowerChannels>>> = OnceLock::new();
    POWER_CHANNELS.get_or_init(|| Mutex::new(None))
}

fn store_power_channels(input_tx: mpsc::Sender<Vec<u8>>, output_rx: mpsc::Receiver<Vec<u8>>) {
    if let Ok(mut state) = power_channels().lock() {
        *state = Some(PowerChannels {
            input_tx,
            output_rx: Arc::new(Mutex::new(output_rx)),
        });
    }
}

pub fn power_in(input: Vec<u8>) -> anyhow::Result<()> {
    let input_tx = {
        let state = power_channels()
            .lock()
            .map_err(|_| anyhow::anyhow!("power channel lock poisoned"))?;
        let channels = state
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("power channels not initialized"))?;
        channels.input_tx.clone()
    };

    input_tx
        .send(input)
        .map_err(|_| anyhow::anyhow!("power input receiver dropped"))
}

pub fn power_out() -> Option<Vec<u8>> {
    let output_rx = {
        let state = power_channels().lock().ok()?;
        state.as_ref()?.output_rx.clone()
    };

    let rx = output_rx.lock().ok()?;
    rx.recv().ok()
}

pub fn main_powershell(command: &str, folder: &str) -> anyhow::Result<()> {
    let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();
    let (output_tx, output_rx) = mpsc::channel::<Vec<u8>>();
    store_power_channels(input_tx, output_rx);

    let command = command.to_string();
    let folder = folder.to_string();

    thread::spawn(move || {
        if let Err(err) = run_in_powershell(input_rx, output_tx, &command, &folder) {
            eprintln!("[main_powershell] run_in_powershell error: {err}");
        }
    });

    Ok(())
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

pub fn run_in_powershell(
    input_rx: mpsc::Receiver<Vec<u8>>,
    output_tx: mpsc::Sender<Vec<u8>>,
    command: &str,
    folder: &str,
) -> anyhow::Result<()> {
    println!("[powershellrunner] run_in_powershell");
    println!("[powershellrunner] command: {command}");
    println!("[powershellrunner] cwd: {folder}");

    let pty = native_pty_system();
    let pair = pty.openpty(PtySize {
        rows: TERMINAL_PTY_ROWS,
        cols: TERMINAL_PTY_COLS,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    println!(
        "[powershellrunner] PTY opened (rows={}, cols={})",
        TERMINAL_PTY_ROWS, TERMINAL_PTY_COLS
    );

    let shell = resolve_full_path_to_shell();
    println!("[powershellrunner] shell: {shell}");

    let mut cmd = CommandBuilder::new(shell);

    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        command,
    ]);
    cmd.cwd(folder);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd.env("CLICOLOR", "1");
    cmd.env("CLICOLOR_FORCE", "1");
    println!("[powershellrunner] spawning process");

    let mut child = pair.slave.spawn_command(cmd)?;
    println!("[powershellrunner] process spawned successfully");
    let _slave = pair.slave;

    let mut reader = pair.master.try_clone_reader()?;
    let mut writer = pair.master.take_writer()?;

    let pty_output_thread = thread::spawn(move || {
        let mut buf = [0u8; 1024];

        loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    println!("[powershellrunner] PTY EOF (read 0 bytes)");
                    break;
                }
                Ok(n) => {
                    let chunk = buf[..n].to_vec();
                    eprintln!(
                        "[powershellrunner] PTY OUT {n} bytes: {:?}",
                        String::from_utf8_lossy(&chunk)
                    );

                    if output_tx.send(chunk).is_err() {
                        println!(
                            "[powershellrunner] output channel closed; stopping PTY output loop"
                        );
                        break;
                    }
                }
                Err(err) => {
                    eprintln!("[powershellrunner] PTY read error: {err}");
                    break;
                }
            }
        }
    });

    // This runner executes a single command and then exits.
    // Keep stdin open while process runs so the PTY lifecycle matches
    // normal terminal behavior.
    let _ = input_rx;

    let child_status = match child.wait() {
        Ok(status) => {
            println!("[powershellrunner] child exited: {status}");
            Some(status)
        }
        Err(err) => {
            eprintln!("[powershellrunner] child wait failed: {err}");
            None
        }
    };

    drop(writer);

    if pty_output_thread.join().is_err() {
        eprintln!("[powershellrunner] PTY output thread panicked");
    } else {
        println!("[powershellrunner] PTY output thread finished");
    }

    if let Some(ref status) = child_status {
        println!("[powershellrunner] child wait completed: {status}");
    }

    if let Some(ref status) = child_status {
        if !status.success() {
            return Err(anyhow::anyhow!(
                "powershell child exited with status: {status}"
            ));
        }
    }

    println!("[powershellrunner] run_in_powershell: finished");
    Ok(())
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
                println!("TAB");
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

fn debug_dump_stdout_chunk(bytes: &[u8]) {
    let as_string = String::from_utf8_lossy(bytes);
    let hex = bytes
        .iter()
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(" ");

    eprintln!("[powershell stdout string] {as_string}");
    eprintln!("[powershell stdout hex] {hex}");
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
