use crate::powershellrunner::*;
use actix_web::{Error, HttpRequest, web};
use actix_ws::{Message, Session, handle};
use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
use serde::Deserialize;
use std::collections::VecDeque;
use std::fmt::{Display, Formatter, Write as _};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{
    Arc, OnceLock, RwLock as StdRwLock,
    atomic::{AtomicU64, Ordering},
};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs};

use tokio::sync::{Mutex, broadcast, mpsc};

const TASK_IDLE_TIMEOUT_SECONDS: u64 = 60 * 60;
const TASK_IDLE_CHECK_INTERVAL_SECONDS: u64 = 30;
pub const TERMINAL_PTY_ROWS: u16 = 20;
pub const TERMINAL_PTY_COLS: u16 = 113;
const ALL_STREAM_CAPACITY: usize = 4096;

static ALL_STREAM: OnceLock<broadcast::Sender<String>> = OnceLock::new();

fn all_stream() -> &'static broadcast::Sender<String> {
    ALL_STREAM.get_or_init(|| broadcast::channel(ALL_STREAM_CAPACITY).0)
}

pub fn publish_all_stdout(text: &str) {
    if let Some(payload) = stdout_response_json(text.to_string()) {
        let _ = all_stream().send(payload);
    }
}

// Log lines from this module and powershellrunner.rs are printed and streamed to `all-` attaches.
macro_rules! log_out {
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        std::println!("{line}");
        crate::runner::publish_all_stdout(format!("{line}\r\n").as_str());
    }};
}

macro_rules! log_err {
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        std::eprintln!("{line}");
        crate::runner::publish_all_stdout(format!("{line}\r\n").as_str());
    }};
}

pub(crate) use log_err;
pub(crate) use log_out;

macro_rules! println {
    ($($arg:tt)*) => { log_out!($($arg)*) };
}

macro_rules! eprintln {
    ($($arg:tt)*) => { log_err!($($arg)*) };
}

#[path = "../../frontend/src/rest.rs"]
mod rest;

use crate::app::{APP_DATA, AppData, Task, all_history_file_path, load_all_history_file};
use crate::clone::{
    clone_target_dir_from_command, ensure_project_ci_defaults, ensure_project_in_settings,
};
use rest::{Action, ActionResponse, BuildCommands};

#[derive(Deserialize)]
pub struct ProjectGetParams {
    pub project: String,
    pub custom_label: Option<String>,
}

#[derive(Deserialize)]
pub struct RunGetParams {
    pub project: String,
    pub task_key: String,
    pub command: Option<String>,
}

#[derive(Debug)]
pub enum RunTaskError {
    AlreadyRunning(String),
    InvalidProjectFolder,
    NoCommandConfigured(String),
    Internal(String),
    ConflictingTask(String),
}

impl Display for RunTaskError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning(_) => {
                write!(f, "There is already a task running.")
            }
            Self::InvalidProjectFolder => write!(f, "Can't find writable project folder."),
            Self::NoCommandConfigured(action_name) => {
                write!(f, "No command configured for action '{}'.", action_name)
            }
            Self::Internal(message) => write!(f, "{message}"),
            Self::ConflictingTask(action_name) => {
                write!(
                    f,
                    "Can't start '{}' while another task is running.",
                    action_name
                )
            }
        }
    }
}

#[derive(Default)]
pub struct BuildInputState {
    task_key: Option<String>,
    pending: VecDeque<String>,
    direct_stdin_tx: Option<mpsc::Sender<String>>,
}

struct OutputPacket {
    websocket_payload: String,
    history_chunk: String,
}

#[derive(Clone, Copy)]
enum EscapeState {
    Esc,
    Csi,
    Osc,
    EscIntermediate,
}

struct TerminalScreen {
    rows: usize,
    cols: usize,
    grid: Vec<Vec<char>>,
    cursor_row: usize,
    cursor_col: usize,
    saved_cursor: Option<(usize, usize)>,
    escape_state: Option<EscapeState>,
    csi_params: String,
    osc_esc_pending: bool,
    scroll_top: usize,
    scroll_bottom: usize,
    alternate_screen: bool,
    insert_mode: bool,
}

impl TerminalScreen {
    fn new(rows: usize, cols: usize) -> Self {
        Self {
            rows,
            cols,
            grid: vec![vec![' '; cols]; rows],
            cursor_row: 0,
            cursor_col: 0,
            saved_cursor: None,
            escape_state: None,
            csi_params: String::new(),
            osc_esc_pending: false,
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            alternate_screen: false,
            insert_mode: false,
        }
    }

    fn feed(&mut self, input: &str) {
        for ch in input.chars() {
            self.process_char(ch);
        }
    }

    fn process_char(&mut self, ch: char) {
        if ch.is_ascii() {
            self.process_byte(ch as u8);
            return;
        }

        match self.escape_state {
            None => self.put_char(ch),
            Some(EscapeState::Osc) => {
                if self.osc_esc_pending {
                    self.osc_esc_pending = false;
                }
            }
            Some(EscapeState::Esc) | Some(EscapeState::EscIntermediate) => {
                self.escape_state = None;
            }
            Some(EscapeState::Csi) => {}
        }
    }

    fn process_byte(&mut self, b: u8) {
        match self.escape_state {
            Some(EscapeState::Esc) => match b {
                b'[' => {
                    // ESC [ : CSI (Control Sequence Introducer)
                    self.escape_state = Some(EscapeState::Csi);
                    self.csi_params.clear();
                }
                b']' => {
                    // ESC ] : OSC (Operating System Command)
                    self.escape_state = Some(EscapeState::Osc);
                    self.osc_esc_pending = false;
                }
                b'7' => {
                    // ESC 7 : DECSC (save cursor)
                    self.saved_cursor = Some((self.cursor_row, self.cursor_col));
                    self.escape_state = None;
                }
                b'8' => {
                    // ESC 8 : DECRC (restore cursor)
                    if let Some((row, col)) = self.saved_cursor {
                        self.cursor_row = row.min(self.rows.saturating_sub(1));
                        self.cursor_col = col.min(self.cols.saturating_sub(1));
                    }
                    self.escape_state = None;
                }
                b'M' => {
                    // ESC M : RI (reverse index)
                    self.reverse_index();
                    self.escape_state = None;
                }
                b if (0x20..=0x2f).contains(&b) => {
                    // ESC intermediates (0x20..0x2F)
                    self.escape_state = Some(EscapeState::EscIntermediate);
                }
                b if (0x30..=0x7e).contains(&b) => {
                    // ESC final byte (0x30..0x7E)
                    self.escape_state = None;
                }
                _ => {
                    self.escape_state = None;
                }
            },
            Some(EscapeState::Csi) => {
                if (0x40..=0x7e).contains(&b) {
                    // CSI final byte (0x40..0x7E)
                    let final_byte = b as char;
                    let params = self.csi_params.clone();
                    self.apply_csi(final_byte, &params);
                    self.csi_params.clear();
                    self.escape_state = None;
                } else {
                    // CSI parameter/intermediate bytes
                    self.csi_params.push(b as char);
                }
            }
            Some(EscapeState::Osc) => {
                if self.osc_esc_pending {
                    if b == b'\\' {
                        self.escape_state = None;
                    }
                    self.osc_esc_pending = false;
                    return;
                }

                match b {
                    0x07 => {
                        // BEL (bell) terminator
                        self.escape_state = None;
                    }
                    0x1b => {
                        // ESC (escape), possible ST terminator: ESC \
                        self.osc_esc_pending = true;
                    }
                    _ => {}
                }
            }
            Some(EscapeState::EscIntermediate) => {
                if (0x30..=0x7e).contains(&b) {
                    self.escape_state = None;
                }
            }
            None => match b {
                0x1b => self.escape_state = Some(EscapeState::Esc), // ESC (escape)
                b'\r' => self.cursor_col = 0,                       // CR (carriage return)
                b'\n' => self.new_line(),                           // LF (line feed / newline)
                0x08 => {
                    // BS (backspace)
                    self.cursor_col = self.cursor_col.saturating_sub(1);
                }
                b'\t' => {
                    // HT (horizontal tab)
                    let spaces = 8 - (self.cursor_col % 8);
                    for _ in 0..spaces {
                        self.put_char(' ');
                    }
                }
                0x20..=0x7e => self.put_char(b as char),
                _ => {}
            },
        }
    }

    fn apply_csi(&mut self, final_byte: char, params: &str) {
        let private_mode = params.starts_with('?');
        let params = params.trim_start_matches('?');

        match final_byte {
            'A' => {
                // CUU: Cursor Up (arrow up)
                let n = parse_csi_n(params, 1);
                self.cursor_row = self.cursor_row.saturating_sub(n);
            }
            'B' => {
                // CUD: Cursor Down (arrow down)
                let n = parse_csi_n(params, 1);
                self.cursor_row = (self.cursor_row + n).min(self.rows.saturating_sub(1));
            }
            'C' => {
                // CUF: Cursor Forward (arrow right)
                let n = parse_csi_n(params, 1);
                self.cursor_col = (self.cursor_col + n).min(self.cols.saturating_sub(1));
            }
            'D' => {
                // CUB: Cursor Backward (arrow left)
                let n = parse_csi_n(params, 1);
                self.cursor_col = self.cursor_col.saturating_sub(n);
            }
            'E' => {
                // CNL: Cursor Next Line
                let n = parse_csi_n(params, 1);
                self.cursor_row = (self.cursor_row + n).min(self.rows.saturating_sub(1));
                self.cursor_col = 0;
            }
            'F' => {
                // CPL: Cursor Previous Line
                let n = parse_csi_n(params, 1);
                self.cursor_row = self.cursor_row.saturating_sub(n);
                self.cursor_col = 0;
            }
            'G' => {
                // CHA: Cursor Horizontal Absolute (set column)
                let col = parse_csi_n(params, 1).saturating_sub(1);
                self.cursor_col = col.min(self.cols.saturating_sub(1));
            }
            'H' | 'f' => {
                // CUP / HVP: Cursor Position / Horizontal and Vertical Position
                let (row, col) = parse_cup(params);
                self.cursor_row = row.min(self.rows.saturating_sub(1));
                self.cursor_col = col.min(self.cols.saturating_sub(1));
            }
            'd' => {
                // VPA: Vertical Position Absolute (set row)
                let row = parse_csi_n(params, 1).saturating_sub(1);
                self.cursor_row = row.min(self.rows.saturating_sub(1));
            }
            'J' => {
                // ED: Erase in Display
                let mode = parse_csi_n(params, 0);
                self.erase_display(mode);
            }
            'K' => {
                // EL: Erase in Line
                let mode = parse_csi_n(params, 0);
                self.erase_line(mode);
            }
            '@' => {
                // ICH: Insert Character(s)
                let n = parse_csi_n(params, 1);
                self.insert_chars(n);
            }
            'P' => {
                // DCH: Delete Character(s)
                let n = parse_csi_n(params, 1);
                self.delete_chars(n);
            }
            'L' => {
                // IL: Insert Line(s)
                let n = parse_csi_n(params, 1);
                self.insert_lines(n);
            }
            'M' => {
                // DL: Delete Line(s)
                let n = parse_csi_n(params, 1);
                self.delete_lines(n);
            }
            'X' => {
                // ECH: Erase Character(s)
                let n = parse_csi_n(params, 1);
                self.erase_chars(n);
            }
            'S' => {
                // SU: Scroll Up
                let n = parse_csi_n(params, 1);
                self.scroll_up_region(n);
            }
            'T' => {
                // SD: Scroll Down
                let n = parse_csi_n(params, 1);
                self.scroll_down_region(n);
            }
            'r' => {
                // DECSTBM: Set top/bottom scrolling region
                self.set_scroll_region(params);
            }
            's' => {
                // SCP: Save cursor position
                self.saved_cursor = Some((self.cursor_row, self.cursor_col));
            }
            'u' => {
                // RCP: Restore cursor position
                if let Some((row, col)) = self.saved_cursor {
                    self.cursor_row = row.min(self.rows.saturating_sub(1));
                    self.cursor_col = col.min(self.cols.saturating_sub(1));
                }
            }
            'm' => {} // SGR: Select Graphic Rendition
            'h' | 'l' => {
                let enable = final_byte == 'h';

                if private_mode {
                    for raw in params.split(';') {
                        let code = raw.parse::<usize>().ok();
                        match code {
                            Some(47) | Some(1047) | Some(1049) => {
                                self.alternate_screen = enable;
                                if enable {
                                    self.erase_display(2);
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    for raw in params.split(';') {
                        if raw == "4" {
                            self.insert_mode = enable;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn in_alternate_screen(&self) -> bool {
        self.alternate_screen
    }

    fn erase_display(&mut self, mode: usize) {
        match mode {
            0 => {
                self.erase_line(0);
                for row in (self.cursor_row + 1)..self.rows {
                    for col in 0..self.cols {
                        self.grid[row][col] = ' ';
                    }
                }
            }
            1 => {
                for row in 0..self.cursor_row {
                    for col in 0..self.cols {
                        self.grid[row][col] = ' ';
                    }
                }
                for col in 0..=self.cursor_col.min(self.cols.saturating_sub(1)) {
                    self.grid[self.cursor_row][col] = ' ';
                }
            }
            2 => {
                for row in 0..self.rows {
                    for col in 0..self.cols {
                        self.grid[row][col] = ' ';
                    }
                }
                self.cursor_row = 0;
                self.cursor_col = 0;
                self.scroll_top = 0;
                self.scroll_bottom = self.rows.saturating_sub(1);
            }
            _ => {}
        }
    }

    fn erase_line(&mut self, mode: usize) {
        match mode {
            0 => {
                for col in self.cursor_col..self.cols {
                    self.grid[self.cursor_row][col] = ' ';
                }
            }
            1 => {
                for col in 0..=self.cursor_col.min(self.cols.saturating_sub(1)) {
                    self.grid[self.cursor_row][col] = ' ';
                }
            }
            2 => {
                for col in 0..self.cols {
                    self.grid[self.cursor_row][col] = ' ';
                }
            }
            _ => {}
        }
    }

    fn insert_chars(&mut self, n: usize) {
        if self.rows == 0 || self.cols == 0 {
            return;
        }

        let row = self.cursor_row.min(self.rows - 1);
        let col = self.cursor_col.min(self.cols - 1);
        let shift = n.min(self.cols.saturating_sub(col));

        if shift == 0 {
            return;
        }

        for i in (col..self.cols).rev() {
            let src = i.saturating_sub(shift);
            self.grid[row][i] = if src >= col { self.grid[row][src] } else { ' ' };
        }
    }

    fn delete_chars(&mut self, n: usize) {
        if self.rows == 0 || self.cols == 0 {
            return;
        }

        let row = self.cursor_row.min(self.rows - 1);
        let col = self.cursor_col.min(self.cols - 1);
        let shift = n.min(self.cols.saturating_sub(col));

        if shift == 0 {
            return;
        }

        for i in col..self.cols {
            let src = i + shift;
            self.grid[row][i] = if src < self.cols {
                self.grid[row][src]
            } else {
                ' '
            };
        }
    }

    fn erase_chars(&mut self, n: usize) {
        if self.rows == 0 || self.cols == 0 {
            return;
        }

        let row = self.cursor_row.min(self.rows - 1);
        let col = self.cursor_col.min(self.cols - 1);
        let end = (col + n).min(self.cols);

        for i in col..end {
            self.grid[row][i] = ' ';
        }
    }

    fn insert_lines(&mut self, n: usize) {
        if self.rows == 0 || self.cols == 0 {
            return;
        }

        let row = self.cursor_row.min(self.rows - 1);
        if row < self.scroll_top || row > self.scroll_bottom {
            return;
        }

        let count = n.min(self.scroll_bottom.saturating_sub(row) + 1);

        for _ in 0..count {
            self.grid.insert(row, vec![' '; self.cols]);
            self.grid.remove(self.scroll_bottom + 1);
        }
    }

    fn delete_lines(&mut self, n: usize) {
        if self.rows == 0 || self.cols == 0 {
            return;
        }

        let row = self.cursor_row.min(self.rows - 1);
        if row < self.scroll_top || row > self.scroll_bottom {
            return;
        }

        let count = n.min(self.scroll_bottom.saturating_sub(row) + 1);

        for _ in 0..count {
            self.grid.remove(row);
            self.grid.insert(self.scroll_bottom, vec![' '; self.cols]);
        }
    }

    fn put_char(&mut self, ch: char) {
        if self.rows == 0 || self.cols == 0 {
            return;
        }

        if self.cursor_row >= self.rows {
            self.cursor_row = self.rows - 1;
        }

        if self.cursor_col >= self.cols {
            self.cursor_col = 0;
            self.new_line();
        }

        if self.insert_mode {
            self.insert_chars(1);
        }

        self.grid[self.cursor_row][self.cursor_col] = ch;
        self.cursor_col += 1;

        if self.cursor_col >= self.cols {
            self.cursor_col = 0;
            self.new_line();
        }
    }

    fn new_line(&mut self) {
        if self.rows == 0 || self.cols == 0 {
            return;
        }

        if self.cursor_row == self.scroll_bottom {
            self.scroll_up_region(1);
            return;
        }

        if self.cursor_row + 1 >= self.rows {
            self.cursor_row = self.rows.saturating_sub(1);
            return;
        }

        self.cursor_row += 1;
    }

    fn reverse_index(&mut self) {
        if self.rows == 0 || self.cols == 0 {
            return;
        }

        if self.cursor_row == self.scroll_top {
            self.scroll_down_region(1);
        } else {
            self.cursor_row = self.cursor_row.saturating_sub(1);
        }
    }

    fn scroll_up_region(&mut self, n: usize) {
        if self.rows == 0 || self.cols == 0 || self.scroll_top > self.scroll_bottom {
            return;
        }

        let count = n.min(self.scroll_bottom.saturating_sub(self.scroll_top) + 1);

        for _ in 0..count {
            self.grid.remove(self.scroll_top);
            self.grid.insert(self.scroll_bottom, vec![' '; self.cols]);
        }
    }

    fn scroll_down_region(&mut self, n: usize) {
        if self.rows == 0 || self.cols == 0 || self.scroll_top > self.scroll_bottom {
            return;
        }

        let count = n.min(self.scroll_bottom.saturating_sub(self.scroll_top) + 1);

        for _ in 0..count {
            self.grid.remove(self.scroll_bottom);
            self.grid.insert(self.scroll_top, vec![' '; self.cols]);
        }
    }

    fn set_scroll_region(&mut self, params: &str) {
        if self.rows == 0 {
            return;
        }

        if params.is_empty() {
            self.scroll_top = 0;
            self.scroll_bottom = self.rows.saturating_sub(1);
            self.cursor_row = 0;
            self.cursor_col = 0;
            return;
        }

        let mut parts = params.split(';');
        let top = parts
            .next()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(1)
            - 1;
        let bottom = parts
            .next()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(self.rows)
            - 1;

        if top < bottom && bottom < self.rows {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
        } else {
            self.scroll_top = 0;
            self.scroll_bottom = self.rows.saturating_sub(1);
        }

        self.cursor_row = 0;
        self.cursor_col = 0;
    }

    fn to_text(&self) -> String {
        let mut out = String::with_capacity(self.rows * (self.cols + 1));

        for (idx, row) in self.grid.iter().enumerate() {
            for ch in row {
                let _ = out.write_char(*ch);
            }

            if idx + 1 < self.rows {
                out.push('\n');
            }
        }

        out
    }
}

fn parse_csi_n(params: &str, default: usize) -> usize {
    if params.is_empty() {
        return default;
    }

    params
        .split(';')
        .next()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

fn parse_cup(params: &str) -> (usize, usize) {
    if params.is_empty() {
        return (0, 0);
    }

    let mut parts = params.split(';');
    let row = parts
        .next()
        .and_then(|v| v.parse::<usize>().ok())
        .and_then(|n| n.checked_sub(1))
        .unwrap_or(0);
    let col = parts
        .next()
        .and_then(|v| v.parse::<usize>().ok())
        .and_then(|n| n.checked_sub(1))
        .unwrap_or(0);

    (row, col)
}

fn decode_utf8_chunk(pending: &mut Vec<u8>) -> String {
    let mut out = String::new();

    loop {
        if pending.is_empty() {
            break;
        }

        match std::str::from_utf8(pending) {
            Ok(valid) => {
                out.push_str(valid);
                pending.clear();
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();

                if valid_up_to > 0 {
                    let valid = std::str::from_utf8(&pending[..valid_up_to])
                        .expect("UTF-8 prefix should be valid");
                    out.push_str(valid);
                }

                match err.error_len() {
                    Some(error_len) => {
                        out.push('\u{fffd}');
                        pending.drain(..valid_up_to + error_len);
                    }
                    None => {
                        pending.drain(..valid_up_to);
                        break;
                    }
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_charset_designation_is_consumed() {
        let mut screen = TerminalScreen::new(1, 32);
        screen.feed("\u{1b}(B^X Exit");
        let text = screen.to_text();

        assert!(!text.contains("B^X Exit"));
        assert!(text.contains("^X Exit"));
    }

    #[test]
    fn osc_payload_is_consumed() {
        let mut screen = TerminalScreen::new(1, 64);
        screen.feed("A\u{1b}]666;vte.shell.precmd!\u{7}B");
        let text = screen.to_text();

        assert!(text.starts_with("AB"));
        assert!(!text.contains("666;vte.shell"));
    }

    #[test]
    fn insert_mode_inserts_text_at_cursor() {
        let mut screen = TerminalScreen::new(1, 16);
        screen.feed("abcd\u{1b}[2D\u{1b}[4hX\u{1b}[4l");
        let text = screen.to_text();
        assert_eq!(text.trim_end(), "abXcd");
    }

    #[test]
    fn default_mode_overwrites_text_at_cursor() {
        let mut screen = TerminalScreen::new(1, 16);
        screen.feed("abcd\u{1b}[2DX");
        let text = screen.to_text();
        assert_eq!(text.trim_end(), "abXd");
    }

    #[test]
    fn unicode_text_is_rendered() {
        let mut screen = TerminalScreen::new(1, 16);
        screen.feed("åäö");
        assert_eq!(screen.to_text().trim_end(), "åäö");
    }

    #[test]
    fn terminal_payload_uses_screen_action_in_alternate_screen() {
        let mut screen = TerminalScreen::new(2, 8);
        screen.feed("\u{1b}[?1049hhi");

        let payload = build_terminal_action_payload(&screen, "ignored", false).unwrap();
        let response: ActionResponse = serde_json::from_str(payload.as_str()).unwrap();

        assert_eq!(response.action, "SCREEN");
        assert_eq!(response.stdout.unwrap(), screen.to_text());
        assert_eq!(response.cursor_row, Some(screen.cursor_row));
        assert_eq!(response.cursor_col, Some(screen.cursor_col));
    }

    #[test]
    fn terminal_payload_uses_stdout_action_outside_alternate_screen() {
        let mut screen = TerminalScreen::new(2, 8);
        screen.feed("hello");

        let payload = build_terminal_action_payload(&screen, "hello", false).unwrap();
        let response: ActionResponse = serde_json::from_str(payload.as_str()).unwrap();

        assert_eq!(response.action, "STDOUT");
        assert_eq!(response.stdout.unwrap(), "hello");
        assert_eq!(response.cursor_row, None);
        assert_eq!(response.cursor_col, Some(screen.cursor_col));
    }

    #[test]
    fn terminal_payload_keeps_stdout_action_for_cr_progress_updates() {
        let mut screen = TerminalScreen::new(2, 80);
        let chunk = "Downloading 61 crates, remaining bytes: 8.1MiB\r";
        screen.feed(chunk);

        let payload = build_terminal_action_payload(&screen, chunk, false).unwrap();
        let response: ActionResponse = serde_json::from_str(payload.as_str()).unwrap();

        assert_eq!(response.action, "STDOUT");
        assert_eq!(response.cursor_row, None);
        assert_eq!(response.cursor_col, Some(screen.cursor_col));
        assert_eq!(response.stdout.unwrap(), chunk);
    }

    #[test]
    fn terminal_payload_keeps_stdout_action_for_ansi_cursor_controls() {
        let mut screen = TerminalScreen::new(2, 80);
        let chunk = "\u{1b}[112X\u{1b}[112C";
        screen.feed(chunk);

        let payload = build_terminal_action_payload(&screen, chunk, false).unwrap();
        let response: ActionResponse = serde_json::from_str(payload.as_str()).unwrap();

        assert_eq!(response.action, "STDOUT");
        assert_eq!(response.stdout.unwrap(), chunk);
    }

    #[test]
    fn utf8_decoder_handles_split_multibyte_sequences() {
        let mut pending = vec![0xC3];
        assert_eq!(decode_utf8_chunk(&mut pending), "");
        assert_eq!(pending, vec![0xC3]);

        pending.push(0xA5);
        assert_eq!(decode_utf8_chunk(&mut pending), "å");
        assert!(pending.is_empty());
    }

    #[test]
    fn terminal_detached_task_keys_are_unique() {
        let first = build_detached_task_key("terminal", "/tmp/project");
        let second = build_detached_task_key("terminal", "/tmp/project");

        assert_ne!(first, second);
        assert!(is_terminal_task_key(first.as_str()));
        assert!(is_terminal_task_key(second.as_str()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn prepends_http11_for_git_commands_on_macos() {
        let args = vec![
            "clone".to_string(),
            "https://example.com/repo.git".to_string(),
        ];

        let adjusted = apply_git_http_workaround("git", &args);

        assert_eq!(adjusted[0], "-c");
        assert_eq!(adjusted[1], "http.version=HTTP/1.1");
        assert_eq!(&adjusted[2..], args.as_slice());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn keeps_existing_http_version_override_for_git() {
        let args = vec![
            "-c".to_string(),
            "http.version=HTTP/2".to_string(),
            "clone".to_string(),
            "https://example.com/repo.git".to_string(),
        ];

        let adjusted = apply_git_http_workaround("git", &args);

        assert_eq!(adjusted, args);
    }

    #[test]
    fn non_terminal_detached_task_key_uses_default_shape() {
        assert_eq!(
            build_detached_task_key("build", "/tmp/project"),
            "build-/tmp/project"
        );
    }
}

pub async fn control_ws(
    req: HttpRequest,
    body: web::Payload,
) -> Result<actix_web::HttpResponse, Error> {
    println!("New websocket request in runner");

    let (response, session, mut msg_stream) = handle(&req, body)?;
    let stdin_state = Arc::new(Mutex::new(BuildInputState::default()));

    actix_web::rt::spawn(async move {
        let mut session = session;

        while let Some(Ok(msg)) = msg_stream.recv().await {
            handle_message(msg, &mut session, stdin_state.clone()).await;
        }
    });

    Ok(response)
}

fn normalize_project_folder(path: &str) -> PathBuf {
    let mut normalized = path.trim().to_string();

    // Accept Windows paths where URL/JSON encoding accidentally used '/'.
    // Example: C:/Users/johan/.kaja-ci/projects/kaja-web
    #[cfg(windows)]
    {
        normalized = normalized.replace('/', "\\");
    }

    PathBuf::from(normalized)
}

fn folder_exists(path: &str) -> bool {
    let path = normalize_project_folder(path);

    if !path.is_dir() {
        return false;
    }

    match std::fs::metadata(&path) {
        Ok(metadata) => !metadata.permissions().readonly(),
        Err(_) => false,
    }
}

static TERMINAL_TASK_COUNTER: AtomicU64 = AtomicU64::new(1);

fn build_task_key(action: &str, folder: &str) -> String {
    format!("{}-{}", action, folder)
}

fn is_terminal_action(action: &str) -> bool {
    action == "terminal"
}

#[cfg(test)]
fn is_terminal_task_key(task_key: &str) -> bool {
    task_key.starts_with("terminal-")
}

fn build_detached_task_key(action_name: &str, folder: &str) -> String {
    if is_terminal_action(action_name) {
        let id = TERMINAL_TASK_COUNTER.fetch_add(1, Ordering::Relaxed);
        return format!("terminal-{}-{id}", folder);
    }

    build_task_key(action_name, folder)
}

fn task_key_for_action(action: &Action) -> Option<String> {
    if let Some(task_key) = action.task_key.as_ref().filter(|value| !value.is_empty()) {
        return Some(task_key.clone());
    }

    Some(build_task_key(&action.action, action.folder.as_deref()?))
}

fn now_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn mark_activity(last_activity: &Arc<AtomicU64>) {
    last_activity.store(now_unix_seconds(), Ordering::Relaxed);
}

async fn task_stdin_sender(task_key: &str) -> Option<mpsc::Sender<String>> {
    APP_DATA
        .read()
        .await
        .tasks
        .get(task_key)
        .and_then(|task| task.stdin_tx.clone())
}

async fn task_last_activity(task_key: &str) -> Option<Arc<AtomicU64>> {
    APP_DATA
        .read()
        .await
        .tasks
        .get(task_key)
        .map(|task| task.last_activity.clone())
}

async fn append_task_history(task_key: &str, output: &str) {
    if output.is_empty() {
        return;
    }

    let mut app = APP_DATA.write().await;
    app.append_task_history(task_key, output.as_bytes());
}

async fn flush_pending_stdin(task_key: &str, stdin_state: Arc<Mutex<BuildInputState>>) {
    loop {
        let pending = {
            let mut state = stdin_state.lock().await;

            if state.task_key.as_deref() != Some(task_key) {
                return;
            }

            state.pending.pop_front()
        };

        let Some(pending) = pending else {
            break;
        };

        let Some(tx) = task_stdin_sender(task_key).await else {
            let mut state = stdin_state.lock().await;
            state.pending.push_front(pending);
            break;
        };

        if tx.try_send(pending.clone()).is_err() {
            let mut state = stdin_state.lock().await;
            state.pending.push_front(pending);
            break;
        }

        if let Some(last_activity) = task_last_activity(task_key).await {
            mark_activity(&last_activity);
        }
    }
}

async fn flush_pending_powershell_stdin(task_key: &str, stdin_state: Arc<Mutex<BuildInputState>>) {
    loop {
        let pending = {
            let mut state = stdin_state.lock().await;

            if state.task_key.as_deref() != Some(task_key) {
                return;
            }

            state.pending.pop_front()
        };

        let Some(pending) = pending else {
            break;
        };

        if power_in(task_key, pending.clone().into_bytes()).is_err() {
            let mut state = stdin_state.lock().await;
            state.pending.push_front(pending);
            break;
        }
    }
}

fn attach_to_all_stream(session: &Session, mut all_rx: broadcast::Receiver<String>) {
    let mut forward_session = session.clone();

    actix_web::rt::spawn(async move {
        loop {
            match all_rx.recv().await {
                Ok(payload) => {
                    if forward_session.text(payload).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    std::eprintln!("All stream lagged, skipped {skipped} lines.");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

async fn attach_to_powershell_session(
    session: &mut Session,
    stdin_state: Arc<Mutex<BuildInputState>>,
    task_key: &str,
) -> bool {
    println!("Attaching to key {task_key}");

    // Snapshot and subscribe under one read guard: the drainer appends and broadcasts
    // under the write lock, so no chunk can fall between the two.
    let (history, output_rx) = {
        let app = APP_DATA.read().await;
        let Some(task) = app.tasks.get(task_key) else {
            return false;
        };

        let Some(channels) = task.power_channels.as_ref() else {
            return false;
        };

        (
            app.task_history(task_key)
                .unwrap_or_else(|| task.history.clone()),
            channels.output_stream.subscribe(),
        )
    };

    if !history.is_empty() {
        let history = String::from_utf8_lossy(&history);
        send_stdout(session, history.as_ref()).await;
    }

    send_status(session, "RUNNING").await;
    flush_pending_powershell_stdin(task_key, stdin_state).await;

    spawn_log_forwarder(session, LogSource::Powershell { output_rx });

    true
}

async fn attach_to_running_task(
    session: &mut Session,
    stdin_state: Arc<Mutex<BuildInputState>>,
    task_key: &str,
) -> bool {
    // Snapshot history and subscribe under the same APP_DATA read guard: appends
    // need the write lock, so no chunk can fall between the snapshot and the subscription.
    let (history, is_running, stdout_rx, final_status) = {
        let app = APP_DATA.read().await;

        let Some(task) = app.tasks.get(task_key) else {
            return false;
        };

        (
            app.task_history(task_key)
                .unwrap_or_else(|| task.history.clone()),
            task.running_command.is_some(),
            task.stdout_tx
                .as_ref()
                .map(|stdout_tx| stdout_tx.subscribe()),
            task_final_status(&app, task_key),
        )
    };

    if !history.is_empty() {
        let history = String::from_utf8_lossy(&history);
        send_stdout(session, history.as_ref()).await;
    }

    if !is_running {
        if let Some(status) = final_status {
            send_status(session, status).await;
        }
        return true;
    }

    let Some(stdout_rx) = stdout_rx else {
        return false;
    };

    send_status(session, "RUNNING").await;
    flush_pending_stdin(task_key, stdin_state).await;

    spawn_log_forwarder(session, LogSource::Broadcast(stdout_rx));

    true
}

enum LogSource {
    Powershell {
        output_rx: broadcast::Receiver<Vec<u8>>,
    },
    Broadcast(broadcast::Receiver<String>),
}

fn spawn_log_forwarder(session: &Session, source: LogSource) {
    let mut forward_session = session.clone();

    match source {
        LogSource::Powershell { mut output_rx } => {
            actix_web::rt::spawn(async move {
                let mut state =
                    TerminalScreen::new(TERMINAL_PTY_ROWS as usize, TERMINAL_PTY_COLS as usize);
                let mut utf8_pending = Vec::new();

                loop {
                    let chunk = match output_rx.recv().await {
                        Ok(chunk) => chunk,
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            eprintln!("Log forwarder lagged, skipped {skipped} output chunks.");
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    };

                    utf8_pending.extend_from_slice(&chunk);
                    let output = decode_utf8_chunk(&mut utf8_pending);

                    if output.is_empty() {
                        continue;
                    }

                    std::println!("Forwarder: {}", output.trim_end());
                    state.feed(output.as_str());

                    if send_powerline(&mut forward_session, &state, output.as_str())
                        .await
                        .is_err()
                    {
                        // Client went away. History keeps filling via the drainer.
                        println!("Log forwarder exited.");
                        break;
                    }
                }
            });
        }
        LogSource::Broadcast(mut stdout_rx) => {
            actix_web::rt::spawn(async move {
                loop {
                    match stdout_rx.recv().await {
                        Ok(chunk) => {
                            std::println!("{}", chunk.trim_end());
                            if send_ws_text(&mut forward_session, chunk).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            eprintln!("Log forwarder lagged, skipped {skipped} output chunks.");
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }
    }
}

async fn process_action(
    action: Action,
    session: &mut Session,
    stdin_state: Arc<Mutex<BuildInputState>>,
) {
    let folder = match action.folder.as_deref() {
        Some(folder) => folder,
        None => {
            send_stdout(session, "Action is missing a project folder.").await;
            send_status(session, "FAILED").await;
            return;
        }
    };

    if !folder_exists(folder) {
        eprintln!("Project folder does not exist or is not writable.");
        send_stdout(session, "Can't find writable project folder.").await;
        send_status(session, "FAILED").await;
        return;
    }

    let Some(task_key) = task_key_for_action(&action) else {
        send_stdout(session, "Unable to build task key.").await;
        send_status(session, "FAILED").await;
        return;
    };

    {
        let mut state = stdin_state.lock().await;
        state.task_key = Some(task_key.clone());
    }

    if attach_to_running_task(session, stdin_state.clone(), task_key.as_str()).await {
        return;
    }

    let mut build_session = session.clone();
    let build_stdin_state = stdin_state.clone();

    actix_web::rt::spawn(async move {
        start_build(&mut build_session, build_stdin_state, action, task_key).await;
    });
}

pub async fn delete_previous_history(project: &str) {
    if let Some(history_path) = all_history_file_path(project) {
        let _ = fs::remove_file(&history_path);
    }
}

async fn send_previous_history(action: &Action, session: &mut Session) {
    let Some(project) = action.project.as_deref() else {
        eprintln!("No project in history call.");
        return;
    };

    let Some(history_path) = all_history_file_path(project) else {
        eprintln!("No project name in history call: {}", project);
        return;
    };

    let history = load_all_history_file(history_path.as_path());

    if history.is_empty() {
        println!(
            "No history in log all file: {}",
            history_path.to_string_lossy().replace('\\', "/")
        );
        return;
    }

    let mut utf8_pending = history;
    let output = decode_utf8_chunk(&mut utf8_pending);

    if output.is_empty() {
        println!("Histoty file was empty",);
        return;
    }

    #[cfg(not(windows))]
    {
        send_stdout(session, output.as_str()).await;
        return;
    }

    #[cfg(windows)]
    {
        let mut state = TerminalScreen::new(TERMINAL_PTY_ROWS as usize, TERMINAL_PTY_COLS as usize);
        state.feed(output.as_str());
        let _ = send_powerline(session, &state, output.as_str()).await;
    }
}

async fn is_conflict(action: &Action) -> bool {
    let app = APP_DATA.read().await;

    println!(
        "all for project {:?}     {:?}",
        action.project.as_deref(),
        Some(app.running_project.as_str())
    );

    let task_key = action.task_key.as_deref().unwrap_or_default();
    let is_terminal = task_key.starts_with("terminal-");
    let same_project = action.project.as_deref() == Some(app.running_project.as_str());
    let running_task_key = app.running_task_key_for_project(app.running_project.as_str());
    let matching_key = action.task_key.is_some() && action.task_key == running_task_key;

    println!(
        "is_terminal: {:?}     {:?}     {:?}",
        is_terminal,
        &task_key,
        Some("terminal")
    );

    println!(
        "matching_key????       {:?}     {:?} ",
        action.task_key.as_ref(),
        running_task_key
    );

    println!(
        "same_project????       {:?}     {:?} ",
        action.project.as_deref(),
        Some(app.running_project.as_str()),
    );

    if is_terminal {
        println!("is_terminal");
        return false;
    }

    if matching_key {
        println!(
            "matching_key {:?} {:?} ",
            action.task_key.as_ref(),
            running_task_key
        );
        return false;
    }

    if !same_project && app.running_project != "".to_string() {
        println!("not same_project");
        return true;
    }

    if action.log_all {
        return false;
    }

    true
}

async fn process_attach_action(
    action: Action,
    session: &mut Session,
    stdin_state: Arc<Mutex<BuildInputState>>,
) {
    let Some(ref task_key) = action.task_key else {
        send_stdout(session, "Attach action is missing task_key.").await;
        send_status(session, "FAILED").await;
        return;
    };

    println!("WebSocket attached to task: {task_key}");

    let mut all_rx = None;

    if is_conflict(&action).await {
        if action.log_all {
            if let Some(path) = action
                .project
                .as_deref()
                .and_then(all_history_file_path)
                .filter(|path| path.is_file())
            {
                let content = load_all_history_file(&path);
                send_stdout(session, String::from_utf8_lossy(&content).as_ref()).await;
                let _ = session.clone().close(None).await;
                return;
            }
        }

        send_test_message(
            "There is already another task running.",
            session,
            task_key.as_str(),
        )
        .await;
        return;
    }

    if !task_key.starts_with("terminal-") {
        let app = APP_DATA.read().await;

        if action.project.as_deref() == Some(app.running_project.as_str()) {
            all_rx = Some(all_stream().subscribe());
        }
    }

    if !task_key.starts_with("terminal-") {
        let mut state = stdin_state.lock().await;
        state.task_key = Some(task_key.clone());
        println!("Task to attatch {:?}", state.task_key);
        send_test_message("TEST_MESSAGE_START", session, task_key.as_str()).await;
        send_previous_history(&action, session).await;
        send_test_message("TEST_MESSAGE_HISTORY_SENT", session, task_key.as_str()).await;
    }

    if let Some(all_rx) = all_rx {
        attach_to_all_stream(session, all_rx);
        return;
    }

    if use_powershell_mode() {
        if attach_to_powershell_session(session, stdin_state.clone(), task_key.as_str()).await {
            return;
        }
    }

    if attach_to_running_task(session, stdin_state, task_key.as_str()).await {
        return;
    }

    let (history, final_status) = {
        let app = APP_DATA.read().await;
        let history = app.task_history(task_key.as_str());
        let final_status = task_final_status(&app, task_key.as_str());

        (history, final_status)
    };

    if let Some(history) = history.filter(|history| !history.is_empty()) {
        let history = String::from_utf8_lossy(&history);
        send_stdout(session, history.as_ref()).await;
    }

    if let Some(status) = final_status {
        send_status(session, status).await;
    }
}

fn task_final_status(app: &AppData, task_key: &str) -> Option<&'static str> {
    app.task_history_metadata
        .get(task_key)
        .and_then(|metadata| match metadata.status.as_str() {
            "success" => Some("SUCCESS"),
            "fail" | "failed" => Some("FAILED"),
            "running" => {
                if app.task_is_running(task_key) {
                    Some("RUNNING")
                } else {
                    Some("FAILED")
                }
            }
            _ => None,
        })
}

async fn send_test_message(mess: &str, session: &mut Session, task_key: &str) {
    let message = format!("{mess} {task_key}");
    println!("Sending test message to websocket: {message}");

    let action = ActionResponse {
        stdout: Some(message),
        action: "TEST".to_string(),
        status: None,
        cursor_row: None,
        cursor_col: None,
    };

    if let Ok(json) = serde_json::to_string(&action) {
        let _ = send_ws_text(session, json).await;
    }
}

async fn send_ws_text(session: &mut Session, text: String) -> Result<(), actix_ws::Closed> {
    std::println!("WS send {text}");
    session.text(text).await
}

async fn send_stdout(session: &mut Session, line: &str) {
    let action = ActionResponse {
        stdout: Some(line.to_string()),
        action: "STDOUT".to_string(),
        status: None,
        cursor_row: None,
        cursor_col: None,
    };

    if let Ok(json) = serde_json::to_string(&action) {
        let _ = send_ws_text(session, json).await;
    }
}

fn is_power_autocomplete_chunk(chunk: &str) -> bool {
    let bytes = chunk.as_bytes();

    if bytes.windows(6).any(|w| w == b"\x1b[?25l") || bytes.windows(6).any(|w| w == b"\x1b[?25h") {
        return true;
    }

    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let mut j = i + 2;

            while j < bytes.len() {
                let b = bytes[j];
                if (0x40..=0x7e).contains(&b) {
                    break;
                }
                j += 1;
            }

            if j < bytes.len() {
                let final_byte = bytes[j];
                let params = &bytes[i + 2..j];

                if (final_byte == b'H' || final_byte == b'f') && params.contains(&b';') {
                    return true;
                }

                i = j + 1;
                continue;
            }

            break;
        }

        i += 1;
    }

    false
}

async fn send_powerline(
    session: &mut Session,
    state: &TerminalScreen,
    chunk: &str,
) -> Result<(), actix_ws::Closed> {
    let action = if state.in_alternate_screen() {
        ActionResponse {
            stdout: Some(state.to_text()),
            action: "POWERLINE".to_string(),
            status: None,
            cursor_row: Some(state.cursor_row),
            cursor_col: Some(state.cursor_col),
        }
    } else {
        let action_name = if is_power_autocomplete_chunk(chunk) {
            "POWER_AUTO_COMPLETE"
        } else {
            "POWER_SINGLE_LINE"
        };

        ActionResponse {
            stdout: Some(chunk.to_string()),
            action: action_name.to_string(),
            status: None,
            cursor_row: None,
            cursor_col: Some(state.cursor_col),
        }
    };

    match serde_json::to_string(&action) {
        Ok(json) => send_ws_text(session, json).await,
        Err(_) => Ok(()),
    }
}

async fn send_stdout_for_task(session: &mut Session, task_key: &str, line: &str) {
    append_task_history(task_key, line).await;
    send_stdout(session, line).await;
}

pub async fn send_status(session: &mut Session, line: &str) {
    let action = ActionResponse {
        stdout: None,
        action: "STATUS".to_string(),
        status: Some(format!("status: {line}")),
        cursor_row: None,
        cursor_col: None,
    };

    if let Ok(json) = serde_json::to_string(&action) {
        let _ = send_ws_text(session, json).await;
    }
}

async fn handle_message(
    msg: Message,
    session: &mut Session,
    stdin_state: Arc<Mutex<BuildInputState>>,
) {
    match msg {
        Message::Text(text) => {
            let text = text.to_string();
            println!("WS {text}");

            process_ws_message(text, session, stdin_state).await
        }
        Message::Close(_) => {}
        _ => {
            println!("Unexpected WebSocket message");
        }
    }
}

async fn process_ws_message(
    text: String,
    session: &mut Session,
    stdin_state: Arc<Mutex<BuildInputState>>,
) {
    let action = serde_json::from_str(text.as_str());

    if action.is_err() {
        println!("Failed to parse action. {:?}", text);
        return;
    }

    let action: Action = action.unwrap();

    if action.stdin.is_some() {
        process_std_in(action, stdin_state).await;
        return;
    }

    if action.action == "attach" {
        process_attach_action(action, session, stdin_state).await;
        return;
    }

    process_action(action, session, stdin_state).await;
}

async fn process_std_in(action: Action, stdin_state: Arc<Mutex<BuildInputState>>) {
    let Some(input_line) = action.stdin else {
        return;
    };

    let (task_key, direct_stdin_tx) = {
        let state = stdin_state.lock().await;
        (state.task_key.clone(), state.direct_stdin_tx.clone())
    };

    if use_powershell_mode() {
        if let Some(task_key) = task_key.as_deref() {
            if power_in(task_key, input_line.clone().into_bytes()).is_err() {
                let mut state = stdin_state.lock().await;
                state.pending.push_front(input_line);
            }
        } else {
            let mut state = stdin_state.lock().await;
            state.pending.push_front(input_line);
        }
        return;
    }

    let Some(task_key) = task_key else {
        if let Some(tx) = direct_stdin_tx {
            if tx.try_send(input_line).is_err() {
                eprintln!("Direct STDIN send failed.");
            }
            return;
        }

        let mut state = stdin_state.lock().await;
        state.pending.push_back(input_line);
        return;
    };

    if let Some(tx) = task_stdin_sender(task_key.as_str()).await {
        if tx.try_send(input_line.clone()).is_err() {
            eprintln!("STDIN send failed, buffering input.");
            let mut state = stdin_state.lock().await;
            state.pending.push_front(input_line);
            return;
        }

        if let Some(last_activity) = task_last_activity(task_key.as_str()).await {
            mark_activity(&last_activity);
        }
        return;
    }

    if let Some(tx) = direct_stdin_tx {
        if tx.try_send(input_line).is_err() {
            eprintln!("Direct STDIN send failed.");
        }
        return;
    }

    let mut state = stdin_state.lock().await;
    state.pending.push_back(input_line);
}

fn resolve_builtin_action_name(action_name: &str) -> Option<String> {
    let normalized = action_name.trim().to_ascii_lowercase();

    match normalized.as_str() {
        "git" | "git fetch" | "git-fetch" => Some("git".to_string()),
        "clone" => Some("clone".to_string()),
        "build" => Some("build".to_string()),
        "test" => Some("test".to_string()),
        "release" => Some("release".to_string()),
        "clean" => Some("clean".to_string()),
        "terminal" => Some("terminal".to_string()),
        _ => None,
    }
}

fn resolve_action_command(action: &Action) -> Option<String> {
    if action.command.is_some() {
        return action.command.clone();
    }

    let folder = action.folder.as_deref()?;
    let mut project_dir = PathBuf::from(folder);
    project_dir.push("ci.json");

    let config_string = match std::fs::read_to_string(&project_dir) {
        Ok(contents) => contents,
        Err(err) => {
            eprintln!("Failed to read {}: {err}", project_dir.display());
            return None;
        }
    };

    let resolved_action = resolve_builtin_action_name(action.action.as_str())
        .unwrap_or_else(|| action.action.trim().to_ascii_lowercase());

    if let Ok(config_json) = serde_json::from_str::<serde_json::Value>(&config_string)
        && let Some(command) = find_task_command_in_json(&config_json, resolved_action.as_str())
    {
        return Some(command);
    }

    let config_commands: BuildCommands = match serde_json::from_str(&config_string) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("Failed to parse {}: {err}", project_dir.display());
            return None;
        }
    };

    match resolved_action.as_str() {
        "build" => config_commands.build.clone(),
        "clone" => config_commands.clone,
        "git" => config_commands.git,
        "test" => config_commands.test,
        "release" => config_commands.release,
        "clean" => config_commands.clean,
        "terminal" => config_commands.terminal,
        _ => find_custom_command_by_label(&config_commands, action.action.as_str()),
    }
}

fn command_to_executable(action: &Action) -> Option<CommandBuilder> {
    let folder = action.folder.as_deref()?;
    let command = resolve_action_command(action)?;
    parse_command(
        Some(command),
        folder,
        is_terminal_action(action.action.as_str()),
    )
    .ok()
}

fn find_task_command_in_json(config_json: &serde_json::Value, task_name: &str) -> Option<String> {
    let tasks = config_json.get("tasks")?.as_array()?;
    let task_name = task_name.trim().to_ascii_lowercase();

    tasks.iter().find_map(|value| {
        let map = value.as_object()?;
        let task = map
            .get("task")
            .and_then(|value| value.as_str())
            .or_else(|| map.get("label").and_then(|value| value.as_str()))
            .or_else(|| map.get("name").and_then(|value| value.as_str()))
            .or_else(|| map.get("key").and_then(|value| value.as_str()))
            .or_else(|| map.get("action").and_then(|value| value.as_str()))?
            .trim()
            .to_ascii_lowercase();

        if task != task_name {
            return None;
        }

        map.get("command")
            .and_then(|value| value.as_str())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

fn find_custom_command_by_label(config_commands: &BuildCommands, label: &str) -> Option<String> {
    let label = label.trim();

    config_commands
        .custom_comands
        .as_ref()?
        .iter()
        .find_map(|custom| {
            let custom_label = custom.label.as_deref()?.trim();
            if custom_label == label {
                return custom.command.clone();
            }

            None
        })
}

fn apply_terminal_env(cmd: &mut CommandBuilder, rows: u16, cols: u16) {
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd.env("CLICOLOR", "1");
    cmd.env("CLICOLOR_FORCE", "1");
    cmd.env("LINES", rows.to_string());
    cmd.env("COLUMNS", cols.to_string());
}

fn should_force_ls_color(program: &str, args: &[String]) -> bool {
    let binary = program.rsplit('/').next().unwrap_or(program);

    if binary != "ls" {
        return false;
    }

    !args
        .iter()
        .any(|arg| arg == "--color" || arg.starts_with("--color=") || arg == "-G")
}

#[cfg(target_os = "macos")]
fn is_git_program(program: &str) -> bool {
    let binary = program.rsplit('/').next().unwrap_or(program);
    binary == "git" || binary == "git.exe"
}

#[cfg(target_os = "macos")]
fn has_git_http_version_override(args: &[String]) -> bool {
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = &args[idx];

        if arg == "-c" {
            if let Some(value) = args.get(idx + 1)
                && value.starts_with("http.version=")
            {
                return true;
            }

            idx += 2;
            continue;
        }

        if let Some(value) = arg.strip_prefix("-c")
            && value.starts_with("http.version=")
        {
            return true;
        }

        idx += 1;
    }

    false
}

fn apply_git_http_workaround(program: &str, args: &[String]) -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        if is_git_program(program) && !has_git_http_version_override(args) {
            let mut adjusted = Vec::with_capacity(args.len() + 2);
            adjusted.push("-c".to_string());
            adjusted.push("http.version=HTTP/1.1".to_string());
            adjusted.extend(args.iter().cloned());
            return adjusted;
        }
    }

    let _ = program;
    args.to_vec()
}

fn use_powershell_mode() -> bool {
    if cfg!(windows) {
        return true;
    }

    env::var("POWER")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

fn runner_shell_label() -> String {
    if use_powershell_mode() {
        format!("powershell ({})", resolve_powershell_exe())
    } else {
        "sh".to_string()
    }
}

fn debug_log_shell_output(chunk: &str) {
    println!("stdout:\n{}", chunk);
}

fn mirror_powershell_stdout_to_terminal(
    task_key: &str,
    stdout_tx: &broadcast::Sender<String>,
    chunk: &str,
) {
    let _ = (task_key, stdout_tx, chunk);
    // Intentionally no-op.
    //
    // The PTY read loop already emits a normalized terminal update payload
    // (including cursor position) for every chunk via `queue_terminal_update`.
    // Mirroring the raw chunk a second time causes duplicate/concatenated
    // command lines in the web terminal (for example `lsls ls -ls -h`).
}

fn normalize_windows_stdin(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    let mut prev_was_cr = false;

    for ch in input.chars() {
        match ch {
            // In Windows console apps (including PowerShell), backspace is
            // typically consumed as BS (0x08). Browser key handling often
            // emits DEL (0x7F), so normalize here for PTY stdin.
            '\u{007f}' => {
                out.push('\u{0008}');
                prev_was_cr = false;
            }
            '\n' if !prev_was_cr => {
                out.push('\r');
                out.push('\n');
                prev_was_cr = false;
            }
            _ => {
                out.push(ch);
                prev_was_cr = ch == '\r';
            }
        }
    }

    out
}

fn windows_ascii_label(byte: u8) -> String {
    match byte {
        b'\r' => "CR".to_string(),
        b'\n' => "LF".to_string(),
        b'\t' => "TAB".to_string(),
        0x08 => "BS".to_string(),
        0x1B => "ESC".to_string(),
        0x20..=0x7E => (byte as char).to_string(),
        _ => ".".to_string(),
    }
}

fn debug_log_windows_stdin_bytes(input: &str) {
    let bytes = input.as_bytes();

    if bytes.is_empty() {
        println!("powershell stdin: <empty>");
        return;
    }

    let mut rendered = String::new();

    for (idx, byte) in bytes.iter().enumerate() {
        if idx > 0 {
            rendered.push_str(" ");
        }

        let _ = write!(
            &mut rendered,
            "{}(0x{:02X})",
            windows_ascii_label(*byte),
            byte
        );
    }

    println!("powershell stdin bytes: {rendered}");
}

fn parse_command(
    command: Option<String>,
    folder: &str,
    interactive_terminal: bool,
) -> Result<CommandBuilder, String> {
    let command = command.ok_or_else(|| "No command".to_string())?;

    let mut cmd = if cfg!(windows) {
        let mut cmd = CommandBuilder::new(resolve_powershell_exe());
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]);
        cmd.arg(command.as_str());
        cmd
    } else {
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-lc");
        cmd.arg(command.as_str());
        cmd
    };

    cmd.cwd(folder);
    apply_terminal_env(&mut cmd, TERMINAL_PTY_ROWS, TERMINAL_PTY_COLS);
    Ok(cmd)
}

async fn register_process(
    action: &Action,
    process: Arc<StdRwLock<Box<dyn Child + Send + Sync>>>,
    stdin_tx: mpsc::Sender<String>,
    stdout_tx: broadcast::Sender<String>,
    last_activity: Arc<AtomicU64>,
) {
    let _ = APP_DATA.write().await.start_task(
        Some(action.action.clone()),
        action.folder.clone(),
        None,
        None,
        process,
        stdin_tx,
        stdout_tx,
        last_activity,
    );
}

async fn unregister_process(action: &Action) {
    let _ = APP_DATA
        .write()
        .await
        .drop_task(Some(action.action.clone()), action.folder.clone());
}

pub(crate) fn wait_for_exit(
    process: Arc<StdRwLock<Box<dyn Child + Send + Sync>>>,
) -> std::io::Result<portable_pty::ExitStatus> {
    loop {
        let status = {
            let mut child = process
                .write()
                .map_err(|_| std::io::Error::other("process lock poisoned"))?;
            child.try_wait()
        };

        match status {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(err) => return Err(err),
        }
    }
}

fn run_idle_timeout_watchdog_loop(
    task_key: String,
    process: Arc<StdRwLock<Box<dyn Child + Send + Sync>>>,
    stdout_tx: broadcast::Sender<String>,
    last_activity: Arc<AtomicU64>,
) {
    loop {
        thread::sleep(Duration::from_secs(TASK_IDLE_CHECK_INTERVAL_SECONDS));

        let status = {
            match process.write() {
                Ok(mut child) => child.try_wait(),
                Err(_) => return,
            }
        };

        match status {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(_) => return,
        }

        let now = now_unix_seconds();
        let last = last_activity.load(Ordering::Relaxed);

        if now.saturating_sub(last) < TASK_IDLE_TIMEOUT_SECONDS {
            continue;
        }

        broadcast_task_stdout(task_key.as_str(), &stdout_tx, "Timeout".to_string());
        let _ = process.write().ok().and_then(|mut child| child.kill().ok());
        return;
    }
}

fn spawn_idle_timeout_watchdog(
    task_key: String,
    process: Arc<StdRwLock<Box<dyn Child + Send + Sync>>>,
    stdout_tx: broadcast::Sender<String>,
    last_activity: Arc<AtomicU64>,
) {
    std::thread::spawn(move || {
        run_idle_timeout_watchdog_loop(task_key, process, stdout_tx, last_activity);
    });
}

fn run_detached_action_pty_reader_loop<R: Read>(
    mut reader: R,
    rows: u16,
    cols: u16,
    task_key: String,
    stdout_tx: broadcast::Sender<String>,
    force_screen: bool,
) {
    let mut buf = [0_u8; 4096];
    let mut utf8_pending = Vec::new();
    let mut state = TerminalScreen::new(rows as usize, cols as usize);

    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                if !utf8_pending.is_empty() {
                    let mut chunk = decode_utf8_chunk(&mut utf8_pending);

                    if !utf8_pending.is_empty() {
                        chunk.push_str(&String::from_utf8_lossy(&utf8_pending));
                        utf8_pending.clear();
                    }

                    if !chunk.is_empty() {
                        debug_log_shell_output(chunk.as_str());
                        mirror_powershell_stdout_to_terminal(
                            task_key.as_str(),
                            &stdout_tx,
                            chunk.as_str(),
                        );
                        state.feed(chunk.as_str());
                        broadcast_terminal_update(
                            task_key.as_str(),
                            &stdout_tx,
                            &state,
                            chunk.as_str(),
                            force_screen,
                        );
                    }
                }

                break;
            }
            Ok(n) => {
                utf8_pending.extend_from_slice(&buf[..n]);
                let chunk = decode_utf8_chunk(&mut utf8_pending);

                if chunk.is_empty() {
                    continue;
                }

                debug_log_shell_output(chunk.as_str());
                mirror_powershell_stdout_to_terminal(task_key.as_str(), &stdout_tx, chunk.as_str());
                state.feed(chunk.as_str());
                broadcast_terminal_update(
                    task_key.as_str(),
                    &stdout_tx,
                    &state,
                    chunk.as_str(),
                    force_screen,
                );
            }
            Err(err) if err.raw_os_error() == Some(5) => {
                break;
            }
            Err(err) => {
                let line = format!("PTY read error: {err}");
                broadcast_task_stdout(task_key.as_str(), &stdout_tx, line);
                break;
            }
        }
    }
}

fn run_detached_action_pty_writer_loop<W: Write>(
    mut writer: W,
    mut input_rx: mpsc::Receiver<String>,
    last_activity: Arc<AtomicU64>,
) {
    while let Some(data) = input_rx.blocking_recv() {
        if writer.write_all(data.as_bytes()).is_err() {
            break;
        }

        if writer.flush().is_err() {
            break;
        }

        mark_activity(&last_activity);
    }
}

pub fn handle_detached_action_exit(
    task_key: String,
    stdout_tx: broadcast::Sender<String>,
    child: Arc<StdRwLock<Box<dyn Child + Send + Sync>>>,
    action_name: String,
    project_folder: String,
    command: Option<String>,
) {
    let status = wait_for_exit(child);
    let aborted = APP_DATA
        .blocking_write()
        .aborted_task_keys
        .remove(task_key.as_str());

    let ok = if let Ok(status) = status {
        let exit_code = status.exit_code();
        let out = format!("Task {action_name} finished, exit code: {:?}\n", exit_code);
        broadcast_task_stdout(task_key.as_str(), &stdout_tx, out);

        if aborted {
            broadcast_task_status(&stdout_tx, "ABORTED");
            false
        } else if exit_code == 0 {
            if action_name == "clone"
                && let Some(clone_command) = command.as_deref()
            {
                let project_folder_path = PathBuf::from(project_folder.as_str());
                match clone_target_dir_from_command(clone_command, project_folder_path.as_path()) {
                    Ok(target_dir) => {
                        if let Err(err) = ensure_project_in_settings(target_dir.as_path()) {
                            broadcast_task_stdout(
                                task_key.as_str(),
                                &stdout_tx,
                                format!("Failed to save project in settings: {err}\n"),
                            );
                        } else {
                            match crate::clone::load_settings() {
                                Ok(settings) => {
                                    println!("{:?}", settings);
                                }
                                Err(err) => {
                                    eprintln!("No settings.")
                                }
                            }
                        }

                        if let Err(err) = ensure_project_ci_defaults(target_dir.as_path()) {
                            broadcast_task_stdout(
                                task_key.as_str(),
                                &stdout_tx,
                                format!("Failed to write default ci settings: {err}\n"),
                            );
                        }
                    }
                    Err(err) => {
                        broadcast_task_stdout(
                            task_key.as_str(),
                            &stdout_tx,
                            format!("Failed to resolve clone target directory: {err}\n"),
                        );
                    }
                }
            }

            broadcast_task_status(&stdout_tx, "SUCCESS");
            true
        } else {
            broadcast_task_status(&stdout_tx, "FAILED");
            false
        }
    } else {
        let out = "Task failed while waiting for exit.".to_string();
        broadcast_task_stdout(task_key.as_str(), &stdout_tx, out);
        broadcast_task_status(&stdout_tx, "FAILED");
        false
    };

    let mut app = APP_DATA.blocking_write();
    let _ = app.drop_task_by_key_with_status(task_key.as_str(), Some(ok));
}

pub async fn start_run_task(
    project_folder: String,
    run_task_key: String,
    command: Option<String>,
) -> Result<String, RunTaskError> {
    let action_name = run_task_key;

    start_detached_action(action_name.as_str(), project_folder, command).await
}

async fn check_requested_task_state(
    action_name: &str,
    requested_task_key: &str,
) -> Result<Option<String>, RunTaskError> {
    let mut app = APP_DATA.write().await;
    app.reconcile_running_state();

    if app.task_is_running(requested_task_key) {
        return Ok(Some(requested_task_key.to_string()));
    }

    // Allow terminal sessions to run in parallel with everything else.
    // Also allow non-terminal actions to proceed independently so /run for
    // terminal is never blocked behind another running builder task.
    if is_terminal_action(action_name) {
        return Ok(None);
    }

    Ok(None)
}

async fn persist_detached_start_failure(
    task_key: &str,
    action_name: &str,
    project_folder: &str,
    raw_history_file_name: Option<String>,
    message: &str,
) {
    let mut app = APP_DATA.write().await;
    app.record_failed_task_start(
        task_key,
        action_name,
        project_folder,
        raw_history_file_name,
        message.as_bytes(),
    );
}

async fn handle_detached_task_key_start_error(
    requested_task_key: &str,
    action_name: &str,
    project_folder: &str,
    raw_history_file_name: Option<String>,
    child: Arc<StdRwLock<Box<dyn Child + Send + Sync>>>,
    err: String,
) -> RunTaskError {
    if let Ok(mut process) = child.write() {
        let _ = process.kill();
    }

    let message = format!("{err}\n");
    persist_detached_start_failure(
        requested_task_key,
        action_name,
        project_folder,
        raw_history_file_name,
        message.as_str(),
    )
    .await;

    RunTaskError::Internal(err)
}

pub async fn start_detached_task_with_requested_key(
    requested_task_key: &str,
    action_name: &str,
    project_folder: &str,
    raw_history_file_name: Option<String>,
    child: Arc<StdRwLock<Box<dyn Child + Send + Sync>>>,
    input_tx: mpsc::Sender<String>,
    stdout_tx: broadcast::Sender<String>,
    last_activity: Arc<AtomicU64>,
) -> Result<String, RunTaskError> {
    let mut app = APP_DATA.write().await;

    let task_key = app.start_task(
        Some(action_name.to_string()),
        Some(project_folder.to_string()),
        Some(requested_task_key.to_string()),
        raw_history_file_name.clone(),
        child.clone(),
        input_tx,
        stdout_tx,
        last_activity,
    );

    drop(app);

    match task_key {
        Ok(task_key) => Ok(task_key),
        Err(err) => Err(handle_detached_task_key_start_error(
            requested_task_key,
            action_name,
            project_folder,
            raw_history_file_name,
            child,
            err,
        )
        .await),
    }
}

async fn start_detached_action(
    action_name: &str,
    project_folder: String,
    command: Option<String>,
) -> Result<String, RunTaskError> {
    if !folder_exists(project_folder.as_str()) {
        return Err(RunTaskError::InvalidProjectFolder);
    }

    if action_name == "clone"
        && command
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
    {
        return Err(RunTaskError::NoCommandConfigured(action_name.to_string()));
    }

    let normalized_project_folder = normalize_project_folder(project_folder.as_str());
    let normalized_project_folder = normalized_project_folder.to_string_lossy().to_string();

    let task_key = build_detached_task_key(action_name, normalized_project_folder.as_str());
    let existing_task_key = check_requested_task_state(action_name, task_key.as_str()).await?;

    if let Some(existing_task_key) = existing_task_key {
        return Ok(existing_task_key);
    }

    let action_name = action_name.to_string();

    let action = Action {
        action: action_name.clone(),
        command,
        log_all: false,
        folder: Some(normalized_project_folder.clone()),
        stdin: None,
        task_key: Some(task_key.clone()),
        project: Some(normalized_project_folder.clone()),
    };

    if use_powershell_mode() {
        println!("Powershell enabled, running.");
        return start_detached_action_powershell(task_key.as_str(), &action, None).await;
    }

    println!("Regular *nix shell.");
    start_detached_action_nix(
        task_key.as_str(),
        action_name.as_str(),
        normalized_project_folder.as_str(),
        None,
        action,
    )
    .await
}

async fn start_detached_action_powershell(
    requested_task_key: &str,
    action: &Action,
    raw_history_file_name: Option<String>,
) -> Result<String, RunTaskError> {
    {
        let app = APP_DATA.read().await;

        if !app.running_project.is_empty() && !requested_task_key.starts_with("terminal-") {
            eprintln!("A ci task is already running.");
            return Err(RunTaskError::ConflictingTask(action.action.clone()));
        }
    }

    let action_name = action.action.as_str();
    println!("start_detached_action_powershell {action_name}");

    let Some(configured_command) = resolve_action_command(action) else {
        println!("No command in start_detached_action_powershell");
        return Err(RunTaskError::NoCommandConfigured(action.action.clone()));
    };

    let Some(project_folder) = action.folder.as_deref() else {
        return Err(RunTaskError::InvalidProjectFolder);
    };

    main_powershell_detached(
        requested_task_key,
        action_name,
        configured_command.as_str(),
        project_folder,
        raw_history_file_name,
    )
    .await
}

async fn start_detached_action_nix(
    requested_task_key: &str,
    action_name: &str,
    project_folder: &str,
    raw_history_file_name: Option<String>,
    action: Action,
) -> Result<String, RunTaskError> {
    let Some(cmd) = command_to_executable(&action) else {
        return Err(RunTaskError::NoCommandConfigured(action_name.to_string()));
    };

    let pty_system = native_pty_system();
    let rows = TERMINAL_PTY_ROWS;
    let cols = TERMINAL_PTY_COLS;

    let pty_pair = match pty_system.openpty(PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }) {
        Ok(pair) => pair,
        Err(err) => {
            let message = format!("failed to allocate PTY: {err}\n");
            persist_detached_start_failure(
                requested_task_key,
                action_name,
                project_folder,
                raw_history_file_name.clone(),
                message.as_str(),
            )
            .await;
            return Err(RunTaskError::Internal(message.trim_end().to_string()));
        }
    };

    let mut child = match pty_pair.slave.spawn_command(cmd) {
        Ok(child) => child,
        Err(err) => {
            eprintln!("Failed to start command\n{err}\n");
            let message = format!("Failed to start command\n{err}\n");
            persist_detached_start_failure(
                requested_task_key,
                action_name,
                project_folder,
                raw_history_file_name.clone(),
                message.as_str(),
            )
            .await;
            return Err(RunTaskError::Internal(
                "Failed to start command".to_string(),
            ));
        }
    };

    let reader = match pty_pair.master.try_clone_reader() {
        Ok(reader) => reader,
        Err(err) => {
            let _ = child.kill();
            let message = format!("failed to open PTY reader: {err}\n");
            persist_detached_start_failure(
                requested_task_key,
                action_name,
                project_folder,
                raw_history_file_name.clone(),
                message.as_str(),
            )
            .await;
            return Err(RunTaskError::Internal(message.trim_end().to_string()));
        }
    };

    let mut writer = match pty_pair.master.take_writer() {
        Ok(writer) => writer,
        Err(err) => {
            let _ = child.kill();
            let message = format!("failed to open PTY writer: {err}\n");
            persist_detached_start_failure(
                requested_task_key,
                action_name,
                project_folder,
                raw_history_file_name.clone(),
                message.as_str(),
            )
            .await;
            return Err(RunTaskError::Internal(message.trim_end().to_string()));
        }
    };

    let (input_tx, mut input_rx) = mpsc::channel::<String>(100);
    let (stdout_tx, _) = broadcast::channel::<String>(200);
    let child = Arc::new(StdRwLock::new(child));
    let last_activity = Arc::new(AtomicU64::new(now_unix_seconds()));

    let task_key = start_detached_task_with_requested_key(
        requested_task_key,
        action_name,
        project_folder,
        raw_history_file_name.clone(),
        child.clone(),
        input_tx,
        stdout_tx.clone(),
        last_activity.clone(),
    )
    .await?;

    broadcast_task_status(&stdout_tx, "RUNNING");

    if !is_terminal_action(action_name) {
        broadcast_task_stdout(
            task_key.as_str(),
            &stdout_tx,
            format!("Running '{}' task...\n", action_name),
        );
        broadcast_task_stdout(
            task_key.as_str(),
            &stdout_tx,
            format!("[runner] shell: {}\n", runner_shell_label()),
        );
    }

    drop(pty_pair.slave);

    spawn_idle_timeout_watchdog(
        task_key.clone(),
        child.clone(),
        stdout_tx.clone(),
        last_activity.clone(),
    );

    let task_key_stdout = task_key.clone();
    let stdout_tx_reader = stdout_tx.clone();
    let force_screen = false;

    std::thread::spawn(move || {
        run_detached_action_pty_reader_loop(
            reader,
            rows,
            cols,
            task_key_stdout,
            stdout_tx_reader,
            force_screen,
        );
    });

    let last_activity_writer = last_activity.clone();

    std::thread::spawn(move || {
        run_detached_action_pty_writer_loop(writer, input_rx, last_activity_writer);
    });

    let task_key_exit = task_key.clone();
    let stdout_tx_exit = stdout_tx.clone();
    let child_exit = child.clone();
    let action_name_exit = action_name.to_string();
    let project_folder_exit = project_folder.to_string();
    let command_exit = action.command.clone();

    std::thread::spawn(move || {
        handle_detached_action_exit(
            task_key_exit,
            stdout_tx_exit,
            child_exit,
            action_name_exit,
            project_folder_exit,
            command_exit,
        );
    });

    Ok(task_key)
}

fn stdout_response_json(line: String) -> Option<String> {
    serde_json::to_string(&ActionResponse {
        stdout: Some(line),
        action: "STDOUT".to_string(),
        status: None,
        cursor_row: None,
        cursor_col: None,
    })
    .ok()
}

fn status_response_json(line: &str) -> Option<String> {
    serde_json::to_string(&ActionResponse {
        stdout: None,
        action: "STATUS".to_string(),
        status: Some(format!("status: {line}")),
        cursor_row: None,
        cursor_col: None,
    })
    .ok()
}

fn append_task_history_blocking(task_key: &str, output: &str) {
    if output.is_empty() {
        return;
    }

    if let Ok(mut app) = APP_DATA.try_write() {
        app.append_task_history(task_key, output.as_bytes());
    }
}

fn task_last_activity_blocking(task_key: &str) -> Option<Arc<AtomicU64>> {
    APP_DATA.try_read().ok().and_then(|app| {
        app.tasks
            .get(task_key)
            .map(|task| task.last_activity.clone())
    })
}

fn broadcast_task_stdout(task_key: &str, stdout_tx: &broadcast::Sender<String>, line: String) {
    append_task_history_blocking(task_key, line.as_str());

    if let Some(last_activity) = task_last_activity_blocking(task_key) {
        mark_activity(&last_activity);
    }

    if let Some(payload) = stdout_response_json(line) {
        let _ = stdout_tx.send(payload);
    }
}

fn broadcast_task_status(stdout_tx: &broadcast::Sender<String>, status: &str) {
    if let Some(payload) = status_response_json(status) {
        let _ = stdout_tx.send(payload);
    }
}

fn build_terminal_action_payload(
    state: &TerminalScreen,
    chunk: &str,
    force_screen: bool,
) -> Option<String> {
    let needs_screen = force_screen || state.in_alternate_screen();

    let action = if needs_screen {
        ActionResponse {
            stdout: Some(state.to_text()),
            action: "SCREEN".to_string(),
            status: None,
            cursor_row: Some(state.cursor_row),
            cursor_col: Some(state.cursor_col),
        }
    } else {
        ActionResponse {
            stdout: Some(chunk.to_string()),
            action: "STDOUT".to_string(),
            status: None,
            cursor_row: None,
            cursor_col: Some(state.cursor_col),
        }
    };

    serde_json::to_string(&action).ok()
}

fn queue_terminal_update(
    tx: &mpsc::Sender<OutputPacket>,
    state: &TerminalScreen,
    chunk: String,
    force_screen: bool,
) -> bool {
    let Some(websocket_payload) =
        build_terminal_action_payload(state, chunk.as_str(), force_screen)
    else {
        eprintln!("Failed to build response package.");
        return false;
    };

    tx.blocking_send(OutputPacket {
        websocket_payload,
        history_chunk: chunk,
    })
    .is_ok()
}

fn run_build_pty_reader_loop<R: Read>(
    mut reader: R,
    rows: u16,
    cols: u16,
    task_key: String,
    stdout_tx: broadcast::Sender<String>,
    tx: mpsc::Sender<OutputPacket>,
    last_activity: Arc<AtomicU64>,
    force_screen: bool,
) {
    let mut buf = [0_u8; 4096];
    let mut state = TerminalScreen::new(rows as usize, cols as usize);
    let mut utf8_pending = Vec::new();

    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                if !utf8_pending.is_empty() {
                    let mut chunk = decode_utf8_chunk(&mut utf8_pending);

                    if !utf8_pending.is_empty() {
                        chunk.push_str(&String::from_utf8_lossy(&utf8_pending));
                        utf8_pending.clear();
                    }

                    if !chunk.is_empty() {
                        debug_log_shell_output(chunk.as_str());
                        mirror_powershell_stdout_to_terminal(
                            task_key.as_str(),
                            &stdout_tx,
                            chunk.as_str(),
                        );
                        state.feed(&chunk);
                        if !queue_terminal_update(&tx, &state, chunk, force_screen) {
                            break;
                        }
                    }
                }

                break;
            }
            Ok(n) => {
                utf8_pending.extend_from_slice(&buf[..n]);
                let chunk = decode_utf8_chunk(&mut utf8_pending);

                if chunk.is_empty() {
                    continue;
                }

                debug_log_shell_output(chunk.as_str());
                mirror_powershell_stdout_to_terminal(task_key.as_str(), &stdout_tx, chunk.as_str());
                state.feed(&chunk);
                mark_activity(&last_activity);

                if !queue_terminal_update(&tx, &state, chunk, force_screen) {
                    break;
                }
            }
            Err(err) if err.raw_os_error() == Some(5) => {
                // EIO: normal PTY termination on Linux.
                break;
            }
            Err(err) => {
                let line = format!("PTY read error: {err}");

                if let Some(payload) = stdout_response_json(line.clone()) {
                    let _ = tx.blocking_send(OutputPacket {
                        websocket_payload: payload,
                        history_chunk: line,
                    });
                }

                break;
            }
        }
    }
}

fn run_build_pty_writer_loop<W: Write>(
    mut writer: W,
    mut input_rx: mpsc::Receiver<String>,
    last_activity: Arc<AtomicU64>,
) {
    while let Some(data) = input_rx.blocking_recv() {
        let data = normalize_windows_stdin(data.as_str());
        debug_log_windows_stdin_bytes(data.as_str());

        if writer.write_all(data.as_bytes()).is_err() {
            break;
        }

        if writer.flush().is_err() {
            break;
        }

        mark_activity(&last_activity);
    }
}

fn broadcast_terminal_update(
    task_key: &str,
    stdout_tx: &broadcast::Sender<String>,
    state: &TerminalScreen,
    chunk: &str,
    force_screen: bool,
) {
    append_task_history_blocking(task_key, chunk);

    if let Some(last_activity) = task_last_activity_blocking(task_key) {
        mark_activity(&last_activity);
    }

    let Some(payload) = build_terminal_action_payload(state, chunk, force_screen) else {
        eprintln!("Failed to build response package.");
        return;
    };

    let _ = stdout_tx.send(payload);
}

async fn start_build(
    session: &mut Session,
    stdin_state: Arc<Mutex<BuildInputState>>,
    action: Action,
    task_key: String,
) {
    send_status(session, "RUNNING").await;

    if !is_terminal_action(action.action.as_str()) {
        send_stdout_for_task(
            session,
            task_key.as_str(),
            format!("Running '{}' task...\n", action.action).as_str(),
        )
        .await;
        send_stdout_for_task(
            session,
            task_key.as_str(),
            format!("[runner] shell: {}\n", runner_shell_label()).as_str(),
        )
        .await;
    }

    if let Some(configured_command) = resolve_action_command(&action) {
        send_stdout_for_task(
            session,
            task_key.as_str(),
            format!("[runner] command: {}\n", configured_command).as_str(),
        )
        .await;
    }

    let rows = TERMINAL_PTY_ROWS;
    let cols = TERMINAL_PTY_COLS;

    let Some(configured_command) = resolve_action_command(&action) else {
        send_status(session, "FAILED").await;
        send_stdout_for_task(
            session,
            task_key.as_str(),
            format!("No command configured for action '{}'.\n", action.action).as_str(),
        )
        .await;
        return;
    };

    if is_windows_shell_command(configured_command.as_str()) {
        let Some(folder) = action.folder.as_deref() else {
            send_status(session, "FAILED").await;
            send_stdout_for_task(
                session,
                task_key.as_str(),
                "Action is missing a project folder.\n",
            )
            .await;
            return;
        };

        let mut output_rx =
            match main_powershell_for_task(task_key.as_str(), configured_command.as_str(), folder)
                .await
            {
                Ok(output_rx) => output_rx,
                Err(err) => {
                    send_status(session, "FAILED").await;
                    send_stdout_for_task(
                        session,
                        task_key.as_str(),
                        format!("Failed to start powershell session: {err}\n").as_str(),
                    )
                    .await;
                    return;
                }
            };
        {
            let mut state = stdin_state.lock().await;
            state.task_key = Some(task_key.to_string());
            state.direct_stdin_tx = None;
        }

        flush_pending_powershell_stdin(task_key.as_str(), stdin_state.clone()).await;

        let mut state = TerminalScreen::new(rows as usize, cols as usize);
        let mut utf8_pending = Vec::new();

        loop {
            let bytes = match output_rx.recv().await {
                Ok(bytes) => bytes,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            };

            utf8_pending.extend_from_slice(&bytes);
            let chunk = decode_utf8_chunk(&mut utf8_pending);

            if chunk.is_empty() {
                continue;
            }

            state.feed(chunk.as_str());
            let _ = send_powerline(session, &state, chunk.as_str()).await;
        }

        send_status(session, "SUCCESS").await;

        let mut state = stdin_state.lock().await;
        state.task_key = None;
        state.pending.clear();
        state.direct_stdin_tx = None;

        return;
    }

    let (input_tx, mut input_rx) = mpsc::channel::<String>(100);
    let (stdout_tx, _) = broadcast::channel::<String>(200);

    let (child, reader, mut writer) = {
        let pty_system = native_pty_system();

        let pty_pair = match pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }) {
            Ok(pair) => pair,
            Err(err) => {
                send_status(session, "FAILED").await;
                send_stdout_for_task(
                    session,
                    task_key.as_str(),
                    format!("failed to allocate PTY: {err}\n").as_str(),
                )
                .await;
                return;
            }
        };

        let Some(cmd) = command_to_executable(&action) else {
            send_status(session, "FAILED").await;
            send_stdout_for_task(
                session,
                task_key.as_str(),
                format!("No command configured for action '{}'.\n", action.action).as_str(),
            )
            .await;
            return;
        };

        let child = match pty_pair.slave.spawn_command(cmd) {
            Ok(child) => child,
            Err(err) => {
                eprintln!("Failed to start command\n{err}\n");
                send_status(session, "FAILED").await;
                send_stdout_for_task(
                    session,
                    task_key.as_str(),
                    format!("Failed to start command\n{err}\n").as_str(),
                )
                .await;
                return;
            }
        };

        let reader = match pty_pair.master.try_clone_reader() {
            Ok(reader) => reader,
            Err(err) => {
                send_status(session, "FAILED").await;
                send_stdout_for_task(
                    session,
                    task_key.as_str(),
                    format!("failed to open PTY reader: {err}").as_str(),
                )
                .await;
                return;
            }
        };

        let writer = match pty_pair.master.take_writer() {
            Ok(writer) => writer,
            Err(err) => {
                send_status(session, "FAILED").await;
                send_stdout_for_task(
                    session,
                    task_key.as_str(),
                    format!("failed to open PTY writer: {err}").as_str(),
                )
                .await;
                return;
            }
        };

        drop(pty_pair.slave);
        (child, reader, writer)
    };

    let child = Arc::new(StdRwLock::new(child));
    let last_activity = Arc::new(AtomicU64::new(now_unix_seconds()));

    register_process(
        &action,
        child.clone(),
        input_tx.clone(),
        stdout_tx.clone(),
        last_activity.clone(),
    )
    .await;

    spawn_idle_timeout_watchdog(
        task_key.clone(),
        child.clone(),
        stdout_tx.clone(),
        last_activity.clone(),
    );

    flush_pending_stdin(task_key.as_str(), stdin_state.clone()).await;

    let (sender, mut receiver) = mpsc::channel::<OutputPacket>(100);
    let tx = sender.clone();
    // Do not force SCREEN mode for terminal actions.
    // SCREEN payloads are plain character grids and do not carry ANSI style
    // state, so forcing SCREEN strips color information from normal streams.
    // We still switch to SCREEN automatically when the process enters the
    // alternate screen buffer (handled by TerminalScreen state).
    let force_screen = false;

    let last_activity_reader = last_activity.clone();
    let task_key_reader = task_key.clone();
    let stdout_tx_reader = stdout_tx.clone();

    std::thread::spawn(move || {
        run_build_pty_reader_loop(
            reader,
            rows,
            cols,
            task_key_reader,
            stdout_tx_reader,
            tx,
            last_activity_reader,
            force_screen,
        );
    });

    // Write WebSocket input to PTY.
    let last_activity_writer = last_activity.clone();

    std::thread::spawn(move || {
        run_build_pty_writer_loop(writer, input_rx, last_activity_writer);
    });

    drop(sender);

    let mut session_open = true;
    let mut child_wait_started = false;

    while let Some(packet) = receiver.recv().await {
        append_task_history(task_key.as_str(), packet.history_chunk.as_str()).await;
        let _ = stdout_tx.send(packet.websocket_payload.clone());

        if session_open
            && send_ws_text(session, packet.websocket_payload)
                .await
                .is_err()
        {
            session_open = false;
        }

        if !child_wait_started {
            child_wait_started = true;
            actix_web::rt::task::yield_now().await;
        }
    }

    let mut old_task;
    let status = wait_for_exit(child);

    unregister_process(&action).await;
    {
        let mut app = APP_DATA.write().await;
        old_task = app.running_task_name.clone();

        app.running_task = None;
        app.running_task_name.clear();
        app.running_project.clear();
    }

    if let Ok(status) = status {
        let exit_code = status.exit_code();
        let out = format!("Task {old_task} finished, exit code: {:?}\n", exit_code);

        send_stdout_for_task(session, task_key.as_str(), out.as_str()).await;

        if exit_code == 0 {
            send_status(session, "SUCCESS").await;
        } else {
            send_status(session, "FAILED").await;
        }
    } else {
        send_status(session, "FAILED").await;
        send_stdout_for_task(session, task_key.as_str(), "Error").await;
    }

    let mut state = stdin_state.lock().await;

    if state.task_key.as_deref() == Some(task_key.as_str()) {
        state.task_key = None;
        state.pending.clear();
    }
    state.direct_stdin_tx = None;
}
