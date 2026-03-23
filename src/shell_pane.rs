use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Block, Widget},
};

pub struct ShellPane {
    pub focused: bool,
    #[allow(dead_code)]
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    rx: Receiver<Vec<u8>>,
    pub parser: vt100::Parser,
}

impl ShellPane {
    /// 任意のコマンドを PTY で直接起動する（コマンド終了で自動クローズ）
    pub fn spawn_command(program: &str, args: &[&str], rows: u16, cols: u16) -> std::io::Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;

        let mut cmd = CommandBuilder::new(program);
        for arg in args { cmd.arg(arg); }
        cmd.env("TERM", "xterm-256color");

        Self::build(pair, cmd, rows, cols)
    }

    pub fn new(rows: u16, cols: u16) -> std::io::Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;

        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let mut cmd = CommandBuilder::new(&shell);
        cmd.env("TERM", "xterm-256color");

        Self::build(pair, cmd, rows, cols)
    }

    fn build(pair: portable_pty::PtyPair, cmd: CommandBuilder, rows: u16, cols: u16) -> std::io::Result<Self> {
        let child = pair.slave.spawn_command(cmd)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;

        let writer = pair.master.take_writer()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;

        let mut reader = pair.master.try_clone_reader()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Ok(Self {
            focused: true,
            master: pair.master,
            writer,
            child,
            rx,
            parser: vt100::Parser::new(rows, cols, 1000),
        })
    }

    #[allow(dead_code)]
    pub fn resize(&mut self, rows: u16, cols: u16) -> std::io::Result<()> {
        self.master
            .resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
    }

    /// PTY から受け取った出力を vt100 パーサに流す。
    /// チャネルが切断された（シェル終了）場合は false を返す。
    pub fn process_output(&mut self) -> bool {
        loop {
            match self.rx.try_recv() {
                Ok(bytes) => self.parser.process(&bytes),
                Err(std::sync::mpsc::TryRecvError::Empty) => return true,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return false,
            }
        }
    }

    /// キーイベントをバイト列に変換してシェルに送る
    pub fn send_key(&mut self, key: KeyEvent) -> std::io::Result<()> {
        let bytes: Vec<u8> = match key.code {
            KeyCode::Char(c) => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    vec![(c as u8) & 0x1f]
                } else {
                    let mut buf = [0u8; 4];
                    c.encode_utf8(&mut buf).as_bytes().to_vec()
                }
            }
            KeyCode::Enter => vec![b'\r'],
            KeyCode::Backspace => vec![0x7f],
            KeyCode::Tab => vec![b'\t'],
            KeyCode::Esc => vec![0x1b],
            KeyCode::Up => b"\x1b[A".to_vec(),
            KeyCode::Down => b"\x1b[B".to_vec(),
            KeyCode::Right => b"\x1b[C".to_vec(),
            KeyCode::Left => b"\x1b[D".to_vec(),
            KeyCode::Home => b"\x1b[H".to_vec(),
            KeyCode::End => b"\x1b[F".to_vec(),
            KeyCode::Delete => b"\x1b[3~".to_vec(),
            KeyCode::PageUp => b"\x1b[5~".to_vec(),
            KeyCode::PageDown => b"\x1b[6~".to_vec(),
            _ => return Ok(()),
        };
        self.writer.write_all(&bytes)?;
        self.writer.flush()
    }
}

impl Drop for ShellPane {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

// ── レンダリング ──────────────────────────────────────────────────────────────

fn vt100_to_ratatui_color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// vt100 スクリーンを ratatui の Buffer に直接書き込む
pub fn render_shell(
    parser: &vt100::Parser,
    area: Rect,
    buf: &mut Buffer,
    focused: bool,
    block: Block,
) {
    let inner = block.inner(area);
    block.render(area, buf);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let screen = parser.screen();
    let (screen_rows, screen_cols) = screen.size();
    let (cursor_row, cursor_col) = screen.cursor_position();
    let show_cursor = focused && !screen.hide_cursor();

    let rows = inner.height.min(screen_rows);
    let cols = inner.width.min(screen_cols);

    for row in 0..rows {
        for col in 0..cols {
            let (symbol, mut style) = match screen.cell(row, col) {
                Some(cell) => {
                    let raw = cell.contents();
                    let symbol = if raw.is_empty() { " ".to_string() } else { raw };
                    let mut s = Style::default()
                        .fg(vt100_to_ratatui_color(cell.fgcolor()))
                        .bg(vt100_to_ratatui_color(cell.bgcolor()));
                    if cell.bold() { s = s.add_modifier(Modifier::BOLD); }
                    if cell.italic() { s = s.add_modifier(Modifier::ITALIC); }
                    if cell.underline() { s = s.add_modifier(Modifier::UNDERLINED); }
                    if cell.inverse() { s = s.add_modifier(Modifier::REVERSED); }
                    (symbol, s)
                }
                None => (" ".to_string(), Style::default()),
            };

            // カーソル位置を反転表示
            if show_cursor && row == cursor_row && col == cursor_col {
                style = style.add_modifier(Modifier::REVERSED);
            }

            if let Some(cell) = buf.cell_mut((inner.left() + col, inner.top() + row)) {
                cell.set_symbol(&symbol);
                cell.set_style(style);
            }
        }
    }
}
