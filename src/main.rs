mod aws_state;
mod braille_graph;
mod shell_pane;

use std::{
    collections::HashMap,
    collections::VecDeque,
    io,
    time::{Duration, Instant},
};

use aws_state::AwsPoller;
use braille_graph::BrailleGraph;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers,
        MouseButton, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Gauge, Paragraph, Tabs},
    Frame, Terminal,
};
use shell_pane::{render_shell, ShellPane};
use sysinfo::{Disks, System};

const HISTORY: usize = 120;
const TICK_MS: u64 = 1000;
/// AWS アスキーアートアニメーションの総フレーム数（50ms × 24 = 1.2秒）
const AWS_ART_FRAMES: u32 = 24;
/// ポップアップ開くアニメーションの総フレーム数（50ms × 4 = 200ms）
const POPUP_ANIM_FRAMES: u32 = 4;

// ── タブ ──────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Tab { Local = 0, Aws = 1 }

// ── モード ────────────────────────────────────────────────────────────────────

#[derive(Clone, PartialEq)]
enum Mode {
    Normal,
    Command(String), // バッファ（`:` 以降の文字列）
}

// ── プロセス情報 ──────────────────────────────────────────────────────────────

#[derive(Clone)]
struct ProcessInfo {
    pid: sysinfo::Pid,
    name: String,
    cpu_pct: f64,
    mem_mb: f64,
    running: bool,
}

// ── ローカル状態 ──────────────────────────────────────────────────────────────

struct AppState {
    sys: System,
    disks: Disks,
    cpu_history: VecDeque<f64>,
    mem_history: VecDeque<f64>,
    processes: Vec<ProcessInfo>,
    proc_cpu_history: HashMap<sysinfo::Pid, VecDeque<f64>>,
    selected_proc: Option<sysinfo::Pid>,
}

impl AppState {
    fn new() -> Self {
        let mut sys = System::new_all();
        sys.refresh_all();
        let disks = Disks::new_with_refreshed_list();
        let mut state = Self {
            sys, disks,
            cpu_history: VecDeque::from(vec![0.0; HISTORY]),
            mem_history: VecDeque::from(vec![0.0; HISTORY]),
            processes: Vec::new(),
            proc_cpu_history: HashMap::new(),
            selected_proc: None,
        };
        state.tick();
        state
    }

    fn tick(&mut self) {
        self.sys.refresh_all();
        let num_cpus = self.sys.cpus().len().max(1) as f64;
        let cpu_pct = self.sys.cpus().iter().map(|c| c.cpu_usage() as f64).sum::<f64>() / num_cpus;
        let mem_pct = if self.sys.total_memory() > 0 {
            self.sys.used_memory() as f64 / self.sys.total_memory() as f64 * 100.0
        } else { 0.0 };

        if self.cpu_history.len() >= HISTORY { self.cpu_history.pop_front(); }
        self.cpu_history.push_back(cpu_pct);
        if self.mem_history.len() >= HISTORY { self.mem_history.pop_front(); }
        self.mem_history.push_back(mem_pct);

        self.processes = self.sys.processes().values().map(|p| ProcessInfo {
            pid: p.pid(),
            name: p.name().to_string_lossy().into_owned(),
            cpu_pct: (p.cpu_usage() as f64 / num_cpus).min(100.0),
            mem_mb: p.memory() as f64 / 1024.0 / 1024.0,
            running: matches!(p.status(), sysinfo::ProcessStatus::Run),
        }).collect();
        self.processes.sort_by(|a, b| b.cpu_pct.partial_cmp(&a.cpu_pct).unwrap_or(std::cmp::Ordering::Equal));

        for (pid, process) in self.sys.processes() {
            let h = self.proc_cpu_history.entry(*pid).or_insert_with(|| VecDeque::from(vec![0.0; HISTORY]));
            if h.len() >= HISTORY { h.pop_front(); }
            h.push_back((process.cpu_usage() as f64 / num_cpus).min(100.0));
        }
        let live: std::collections::HashSet<_> = self.sys.processes().keys().copied().collect();
        self.proc_cpu_history.retain(|pid, _| live.contains(pid));
        if let Some(pid) = self.selected_proc {
            if !self.sys.processes().contains_key(&pid) { self.selected_proc = None; }
        }
    }

    fn cpu_pct(&self) -> f64 { self.cpu_history.back().copied().unwrap_or(0.0) }
    fn mem_pct(&self) -> f64 { self.mem_history.back().copied().unwrap_or(0.0) }
    fn swap_pct(&self) -> f64 {
        if self.sys.total_swap() > 0 {
            self.sys.used_swap() as f64 / self.sys.total_swap() as f64 * 100.0
        } else { 0.0 }
    }
    fn mem_used_gb(&self) -> f64 { self.sys.used_memory() as f64 / 1024.0 / 1024.0 / 1024.0 }
    fn mem_total_gb(&self) -> f64 { self.sys.total_memory() as f64 / 1024.0 / 1024.0 / 1024.0 }
}

// ── main ──────────────────────────────────────────────────────────────────────

fn main() -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let result = run(&mut terminal);
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen, DisableMouseCapture)?;
    terminal.show_cursor()?;
    result
}

// ── イベントループ ────────────────────────────────────────────────────────────

fn run(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<()> {
    let mut state = AppState::new();
    let mut last_tick = Instant::now();
    let mut shell: Option<ShellPane> = None;
    let mut aws_shell: Option<ShellPane> = None;
    let mut current_tab = Tab::Local;
    let mut aws = AwsPoller::new();
    let mut mode = Mode::Normal;
    let mut show_sso_popup = false;
    let mut show_profile_popup = false;
    let mut profiles = aws_state::load_profiles();
    let mut selected_profile_idx: Option<usize> = if profiles.is_empty() { None } else { Some(0) };
    let mut show_s3_popup = false;
    let mut s3_fetcher = aws_state::S3Fetcher::new();
    let mut selected_s3_idx: usize = 0;
    let mut show_s3_object_popup = false;
    let mut s3_object_fetcher = aws_state::S3ObjectFetcher::new();
    let mut selected_s3_object_idx: usize = 0;
    let mut s3_delete_pending = false; // dd 1打目待ち
    let mut s3_filter = String::new();
    let mut s3_filter_insert = false;
    let mut s3_global_search = aws_state::S3GlobalSearch::new();
    let mut aws_art_frame: u32 = 0;   // AWS アスキーアートアニメーション
    let mut aws_art_animating = false;
    let mut popup_anim_frame: u32 = 0; // ポップアップ開くアニメーション
    let mut popup_animating = false;

    // クリック判定用エリア（毎フレーム更新）
    let mut proc_list_area = Rect::default();
    let mut tab_bar_area = Rect::default();
    let mut aws_list_area = Rect::default();

    loop {
        // バックグラウンド更新
        if let Some(ref mut s) = shell {
            if !s.process_output() { shell = None; }
        }
        if let Some(ref mut s) = aws_shell {
            if !s.process_output() { aws_shell = None; }
        }
        aws.poll();
        s3_fetcher.poll();
        s3_object_fetcher.poll();
        s3_global_search.poll();

        let cpu_vals: Vec<f64> = state.cpu_history.iter().copied().collect();
        let mem_vals: Vec<f64> = state.mem_history.iter().copied().collect();
        let shell_info = shell.as_ref().map(|s| (&s.parser, s.focused));
        let aws_shell_info = aws_shell.as_ref().map(|s| (&s.parser, s.focused));

        terminal.draw(|f| {
            let areas = ui(f, &state, &cpu_vals, &mem_vals, shell_info, current_tab, &aws, aws_shell_info, &mode, show_sso_popup, show_profile_popup, &profiles, selected_profile_idx, show_s3_popup, &s3_fetcher, selected_s3_idx, show_s3_object_popup, &s3_object_fetcher, selected_s3_object_idx, s3_delete_pending, aws_art_frame, popup_anim_frame, &s3_filter, s3_filter_insert, &s3_global_search);
            proc_list_area = areas.0;
            tab_bar_area   = areas.1;
            aws_list_area  = areas.2;
        })?;

        // アニメーションフレーム進行
        if aws_art_animating && current_tab == Tab::Aws {
            aws_art_frame += 1;
            if aws_art_frame >= AWS_ART_FRAMES { aws_art_animating = false; }
        }
        if popup_animating {
            popup_anim_frame += 1;
            if popup_anim_frame >= POPUP_ANIM_FRAMES { popup_animating = false; }
        }

        let poll_timeout = if shell.is_some() || aws_shell.is_some() || aws_art_animating || popup_animating {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(TICK_MS).saturating_sub(last_tick.elapsed())
        };

        if event::poll(poll_timeout)? {
            match event::read()? {
                Event::Key(key) => {
                    if aws_shell.as_ref().map_or(false, |s| s.focused) {
                        // AWS SSO ログインシェルフォーカス
                        if key.code == KeyCode::Char('b') && key.modifiers.contains(KeyModifiers::CONTROL) {
                            if let Some(ref mut s) = aws_shell { s.focused = false; }
                        } else {
                            let dead = aws_shell.as_mut().map_or(false, |s| s.send_key(key).is_err());
                            if dead { aws_shell = None; }
                        }
                    } else if shell.as_ref().map_or(false, |s| s.focused) {
                        // ローカルシェルフォーカス
                        if key.code == KeyCode::Char('b') && key.modifiers.contains(KeyModifiers::CONTROL) {
                            if let Some(ref mut s) = shell { s.focused = false; }
                        } else {
                            let dead = shell.as_mut().map_or(false, |s| s.send_key(key).is_err());
                            if dead { shell = None; }
                        }
                    } else {
                        match &mut mode {
                            // ── コマンドモード ────────────────────────────────
                            Mode::Command(buf) => {
                                match key.code {
                                    KeyCode::Esc => {
                                        mode = Mode::Normal;
                                    }
                                    KeyCode::Enter => {
                                        let cmd = buf.trim().to_string();
                                        mode = Mode::Normal;
                                        match cmd.as_str() {
                                            "q" | "quit" | "wq" => break,
                                            "sso-ls" => {
                                                show_sso_popup = true;
                                                popup_anim_frame = 0; popup_animating = true;
                                            }
                                            "profile-ls" => {
                                                show_profile_popup = true;
                                                popup_anim_frame = 0; popup_animating = true;
                                            }
                                            "s3" => {
                                                let enabled: Vec<String> = profiles.iter()
                                                    .filter(|p| p.enabled)
                                                    .map(|p| p.name.clone())
                                                    .collect();
                                                s3_fetcher.start(enabled);
                                                selected_s3_idx = 0;
                                                show_s3_popup = true;
                                                popup_anim_frame = 0; popup_animating = true;
                                                s3_filter.clear();
                                                s3_filter_insert = false;
                                                s3_global_search.reset();
                                            }
                                            _ => {
                                                // :o <バケット名> でバケット作成
                                                if let Some(name) = cmd.strip_prefix("o ") {
                                                    let name = name.trim().to_string();
                                                    if !name.is_empty() && show_s3_popup {
                                                        let profile = s3_fetcher.buckets
                                                            .get(selected_s3_idx)
                                                            .map(|b| b.profile.clone())
                                                            .unwrap_or_else(|| "default".to_string());
                                                        s3_fetcher.start_create(profile, name);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    KeyCode::Backspace => { buf.pop(); }
                                    KeyCode::Char(c) => { buf.push(c); }
                                    _ => {}
                                }
                            }
                            // ── S3 フィルター入力モード ───────────────────────
                            Mode::Normal if s3_filter_insert && show_s3_popup && !show_s3_object_popup => {
                                match key.code {
                                    KeyCode::Esc | KeyCode::Enter => {
                                        s3_filter_insert = false;
                                    }
                                    KeyCode::Backspace => {
                                        s3_filter.pop();
                                        selected_s3_idx = 0;
                                        if s3_filter.is_empty() { s3_global_search.reset(); }
                                    }
                                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                                        s3_filter.push(c);
                                        selected_s3_idx = 0;
                                        // 初回入力時にグローバル検索を開始
                                        if !s3_global_search.is_started() && !s3_fetcher.buckets.is_empty() {
                                            let bkts = s3_fetcher.buckets.iter()
                                                .map(|b| (b.profile.clone(), b.name.clone()))
                                                .collect();
                                            s3_global_search.start(bkts);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            // ── ノーマルモード ────────────────────────────────
                            Mode::Normal => {
                                match key.code {
                                    KeyCode::Esc => {
                                        if show_s3_object_popup {
                                            show_s3_object_popup = false;
                                        } else if s3_delete_pending {
                                            s3_delete_pending = false;
                                        } else if !s3_filter.is_empty() && show_s3_popup {
                                            s3_filter.clear();
                                            s3_filter_insert = false;
                                            s3_global_search.reset();
                                            selected_s3_idx = 0;
                                        } else if show_s3_popup {
                                            show_s3_popup = false;
                                            s3_delete_pending = false;
                                        } else if show_profile_popup {
                                            show_profile_popup = false;
                                        } else if show_sso_popup {
                                            show_sso_popup = false;
                                        } else if state.selected_proc.is_some() {
                                            state.selected_proc = None;
                                        } else {
                                            aws.selected_id = None;
                                        }
                                    }
                                    // S3 オブジェクトポップアップカーソル移動
                                    KeyCode::Up | KeyCode::Char('k') if show_s3_object_popup => {
                                        selected_s3_object_idx = selected_s3_object_idx.saturating_sub(1);
                                    }
                                    KeyCode::Down | KeyCode::Char('j') if show_s3_object_popup => {
                                        let max = s3_object_fetcher.objects.len().saturating_sub(1);
                                        if selected_s3_object_idx < max { selected_s3_object_idx += 1; }
                                    }
                                    // h: オブジェクト一覧を閉じてバケット一覧に戻る
                                    KeyCode::Char('h') if show_s3_object_popup => {
                                        show_s3_object_popup = false;
                                    }
                                    // dd: バケット削除（d で確認待ち、y で実行）
                                    KeyCode::Char('d') if show_s3_popup && !show_s3_object_popup && !s3_delete_pending => {
                                        s3_delete_pending = true;
                                    }
                                    KeyCode::Char('y') if s3_delete_pending => {
                                        if let Some(bucket) = s3_fetcher.buckets.get(selected_s3_idx) {
                                            s3_fetcher.start_delete(bucket.profile.clone(), bucket.name.clone());
                                            if selected_s3_idx > 0 {
                                                selected_s3_idx -= 1;
                                            }
                                        }
                                        s3_delete_pending = false;
                                    }
                                    // S3 バケット内ファイル一覧を開く
                                    KeyCode::Enter | KeyCode::Char('l') if show_s3_popup && !show_s3_object_popup => {
                                        let pb = if s3_filter.is_empty() {
                                            s3_fetcher.buckets.get(selected_s3_idx)
                                                .map(|b| (b.profile.clone(), b.name.clone()))
                                        } else {
                                            filtered_item_bucket(&s3_fetcher.buckets, &s3_global_search.results, &s3_filter, selected_s3_idx)
                                        };
                                        if let Some((profile, bucket)) = pb {
                                            s3_object_fetcher.start(profile, bucket);
                                            selected_s3_object_idx = 0;
                                            show_s3_object_popup = true;
                                            popup_anim_frame = 0; popup_animating = true;
                                        }
                                    }
                                    // / でフィルター入力モード起動
                                    KeyCode::Char('/') if show_s3_popup && !show_s3_object_popup => {
                                        s3_filter_insert = true;
                                    }
                                    // h: フィルターがあればクリア、なければ閉じる
                                    KeyCode::Char('h') if show_s3_popup && !show_s3_object_popup => {
                                        if !s3_filter.is_empty() {
                                            s3_filter.clear();
                                            s3_filter_insert = false;
                                            s3_global_search.reset();
                                            selected_s3_idx = 0;
                                        } else {
                                            show_s3_popup = false;
                                            s3_delete_pending = false;
                                        }
                                    }
                                    // S3 バケットポップアップカーソル移動
                                    KeyCode::Up | KeyCode::Char('k') if show_s3_popup => {
                                        selected_s3_idx = selected_s3_idx.saturating_sub(1);
                                    }
                                    KeyCode::Down | KeyCode::Char('j') if show_s3_popup => {
                                        let max = if s3_filter.is_empty() {
                                            s3_fetcher.buckets.len().saturating_sub(1)
                                        } else {
                                            filtered_list_len(&s3_fetcher.buckets, &s3_global_search.results, &s3_filter).saturating_sub(1)
                                        };
                                        if selected_s3_idx < max { selected_s3_idx += 1; }
                                    }
                                    // プロファイルポップアップ操作
                                    KeyCode::Up | KeyCode::Char('k') if show_profile_popup => {
                                        let len = profiles.len();
                                        if len > 0 {
                                            selected_profile_idx = Some(match selected_profile_idx {
                                                None | Some(0) => len - 1,
                                                Some(i) => i - 1,
                                            });
                                        }
                                    }
                                    KeyCode::Down | KeyCode::Char('j') if show_profile_popup => {
                                        let len = profiles.len();
                                        if len > 0 {
                                            selected_profile_idx = Some(match selected_profile_idx {
                                                None => 0,
                                                Some(i) => (i + 1) % len,
                                            });
                                        }
                                    }
                                    // h: プロファイル一覧を閉じる
                                    KeyCode::Char('h') if show_profile_popup => {
                                        show_profile_popup = false;
                                    }
                                    KeyCode::Char(' ') if show_profile_popup => {
                                        if let Some(idx) = selected_profile_idx {
                                            if let Some(p) = profiles.get_mut(idx) {
                                                p.enabled = !p.enabled;
                                            }
                                        }
                                    }
                                    KeyCode::Char(':') => {
                                        mode = Mode::Command(String::new());
                                    }
                                    // タブ切り替え
                                    KeyCode::Char('1') => current_tab = Tab::Local,
                                    KeyCode::Char('2') => {
                                        current_tab = Tab::Aws;
                                        aws_art_frame = 0; aws_art_animating = true;
                                    }
                                    KeyCode::Tab => {
                                        current_tab = if current_tab == Tab::Local { Tab::Aws } else { Tab::Local };
                                        if current_tab == Tab::Aws { aws_art_frame = 0; aws_art_animating = true; }
                                    }
                                    // SSO セッションカーソル（SSO ポップアップ内 or AWS タブ）
                                    KeyCode::Up | KeyCode::Char('k') if show_sso_popup || current_tab == Tab::Aws => {
                                        let len = aws.sso_sessions.len();
                                        if len > 0 {
                                            aws.selected_sso_idx = Some(match aws.selected_sso_idx {
                                                None | Some(0) => len - 1,
                                                Some(i) => i - 1,
                                            });
                                        }
                                    }
                                    KeyCode::Down | KeyCode::Char('j') if show_sso_popup || current_tab == Tab::Aws => {
                                        let len = aws.sso_sessions.len();
                                        if len > 0 {
                                            aws.selected_sso_idx = Some(match aws.selected_sso_idx {
                                                None => 0,
                                                Some(i) => (i + 1) % len,
                                            });
                                        }
                                    }
                                    // h: SSO ポップアップを閉じる
                                    KeyCode::Char('h') if show_sso_popup => {
                                        show_sso_popup = false;
                                    }
                                    // Enter: 選択 SSO セッションでログイン
                                    KeyCode::Enter if current_tab == Tab::Aws => {
                                        if let Some(idx) = aws.selected_sso_idx {
                                            if let Some(session) = aws.sso_sessions.get(idx) {
                                                let name = session.name.clone();
                                                let sz = terminal.size()?;
                                                let cols = sz.width.saturating_sub(2);
                                                if let Ok(s) = ShellPane::spawn_command(
                                                    "aws",
                                                    &["sso", "login", "--sso-session", &name],
                                                    12,
                                                    cols.max(20),
                                                ) {
                                                    aws_shell = Some(s);
                                                }
                                            }
                                        }
                                    }
                                    // シェル操作
                                    KeyCode::Char('b') if current_tab == Tab::Local => {
                                        if shell.is_none() {
                                            let sz = terminal.size()?;
                                            // centered_rect(80, 60) の内側サイズに合わせる
                                            let cols = (sz.width * 80 / 100).saturating_sub(2);
                                            let rows = (sz.height * 60 / 100).saturating_sub(2);
                                            if let Ok(s) = ShellPane::new(rows.max(5), cols.max(20)) {
                                                shell = Some(s);
                                            }
                                        } else if let Some(ref mut s) = shell {
                                            s.focused = true;
                                        }
                                    }
                                    KeyCode::Char('d') if current_tab == Tab::Local => { shell = None; }
                                    _ => {}
                                }
                            }
                        }
                    }
                }

                Event::Mouse(mouse) => {
                    if shell.as_ref().map_or(false, |s| s.focused) { continue; }
                    if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                        let (mx, my) = (mouse.column, mouse.row);

                        // タブバークリック
                        if in_rect(mx, my, tab_bar_area) {
                            if mx < tab_bar_area.left() + tab_bar_area.width / 2 {
                                current_tab = Tab::Local;
                            } else {
                                current_tab = Tab::Aws;
                                aws_art_frame = 0; aws_art_animating = true;
                            }
                        }
                        // プロセスリストクリック（Local タブ）
                        else if current_tab == Tab::Local && in_rect(mx, my, proc_list_area) {
                            let row = my.saturating_sub(proc_list_area.top());
                            if row >= 2 {
                                let idx = (row - 2) as usize;
                                if idx < state.processes.len() {
                                    let pid = state.processes[idx].pid;
                                    state.selected_proc = if state.selected_proc == Some(pid) { None } else { Some(pid) };
                                }
                            } else {
                                state.selected_proc = None;
                            }
                        }
                        // EC2 インスタンスリストクリック（AWS タブ）
                        else if current_tab == Tab::Aws && in_rect(mx, my, aws_list_area) {
                            let row = my.saturating_sub(aws_list_area.top());
                            if row >= 2 {
                                let idx = (row - 2) as usize;
                                if idx < aws.instances.len() {
                                    let id = aws.instances[idx].instance_id.clone();
                                    aws.selected_id = if aws.selected_id.as_deref() == Some(&id) { None } else { Some(id) };
                                }
                            } else {
                                aws.selected_id = None;
                            }
                        } else {
                            // その他の場所 → ポップアップを閉じる
                            state.selected_proc = None;
                            aws.selected_id = None;
                        }
                    }
                }

                _ => {}
            }
        }

        if last_tick.elapsed() >= Duration::from_millis(TICK_MS) {
            state.tick();
            last_tick = Instant::now();
        }
    }
    Ok(())
}

fn in_rect(x: u16, y: u16, r: Rect) -> bool {
    x >= r.left() && x < r.right() && y >= r.top() && y < r.bottom()
}

// ── UI ───────────────────────────────────────────────────────────────────────
// 戻り値: (proc_list_area, tab_bar_area, aws_list_area)

fn ui(
    f: &mut Frame,
    state: &AppState,
    cpu_data: &[f64],
    mem_data: &[f64],
    shell: Option<(&vt100::Parser, bool)>,
    current_tab: Tab,
    aws: &AwsPoller,
    aws_shell: Option<(&vt100::Parser, bool)>,
    mode: &Mode,
    show_sso_popup: bool,
    show_profile_popup: bool,
    profiles: &[aws_state::AwsProfile],
    selected_profile_idx: Option<usize>,
    show_s3_popup: bool,
    s3_fetcher: &aws_state::S3Fetcher,
    selected_s3_idx: usize,
    show_s3_object_popup: bool,
    s3_object_fetcher: &aws_state::S3ObjectFetcher,
    selected_s3_object_idx: usize,
    s3_delete_pending: bool,
    aws_art_frame: u32,
    popup_anim_frame: u32,
    s3_filter: &str,
    s3_filter_insert: bool,
    s3_global_search: &aws_state::S3GlobalSearch,
) -> (Rect, Rect, Rect) {
    let size = f.area();

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // title
            Constraint::Length(1), // tab bar
            Constraint::Min(0),    // content
            Constraint::Length(1), // status bar
        ])
        .split(size);

    // ── タイトルバー ──────────────────────────────────────────────────────────
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" forge ", Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled("  Your integrated workspace  ", Style::default().fg(Color::Cyan)),
            Span::styled("[q] quit  [1/2 or Tab] switch tab", Style::default().fg(Color::DarkGray)),
        ])),
        root[0],
    );

    // ── タブバー ──────────────────────────────────────────────────────────────
    let tab_titles = vec![" Local ", " AWS "];
    let tabs = Tabs::new(tab_titles)
        .select(current_tab as usize)
        .style(Style::default().fg(Color::DarkGray))
        .highlight_style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))
        .divider(Span::styled("|", Style::default().fg(Color::DarkGray)));
    f.render_widget(tabs, root[1]);
    let tab_bar_area = root[1];

    // ── コンテンツエリア ──────────────────────────────────────────────────────
    let (proc_area, aws_area) = match current_tab {
        Tab::Local => {
            let area = render_local_tab(f, state, cpu_data, mem_data, shell);
            (area, Rect::default())
        }
        Tab::Aws => {
            let area = render_aws_tab(f, aws, aws_shell, root[2], aws_art_frame);
            (Rect::default(), area)
        }
    };

    // ── SSO セッション一覧ポップアップ ────────────────────────────────────────
    if show_sso_popup {
        render_sso_popup(f, &aws.sso_sessions, aws.selected_sso_idx, popup_anim_frame);
    }

    // ── プロファイル一覧ポップアップ ──────────────────────────────────────────
    if show_profile_popup {
        render_profile_popup(f, profiles, selected_profile_idx, popup_anim_frame);
    }

    // ── S3 バケット一覧ポップアップ ───────────────────────────────────────────
    if show_s3_popup {
        render_s3_popup(f, s3_fetcher, selected_s3_idx, popup_anim_frame, s3_filter, s3_filter_insert, s3_global_search);
    }

    // ── S3 オブジェクト一覧ポップアップ ──────────────────────────────────────
    if show_s3_object_popup {
        render_s3_object_popup(f, s3_object_fetcher, selected_s3_object_idx, popup_anim_frame);
    }

    // ── ステータスバー ────────────────────────────────────────────────────────
    let status_text = if let Mode::Command(buf) = mode {
        // コマンドモード: vim スタイルのコマンドライン
        Line::from(vec![
            Span::styled(":", Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
            Span::styled(buf.clone(), Style::default().fg(Color::White)),
            Span::styled("█", Style::default().fg(Color::White)),  // カーソル
        ])
    } else {
        match current_tab {
            Tab::Local => {
                let load = System::load_average();
                Line::from(vec![
                    Span::styled(" forge v0.1.0 ", Style::default().fg(Color::DarkGray)),
                    Span::styled(" | ", Style::default().fg(Color::DarkGray)),
                    Span::styled(format!("Load: {:.2} {:.2} {:.2}", load.one, load.five, load.fifteen), Style::default().fg(Color::Yellow)),
                    Span::styled("  [:q] quit", Style::default().fg(Color::DarkGray)),
                ])
            }
            Tab::Aws => {
                if s3_delete_pending && show_s3_popup {
                    let name = s3_fetcher.buckets.get(selected_s3_idx)
                        .map(|b| b.name.as_str())
                        .unwrap_or("?");
                    Line::from(vec![
                        Span::styled(format!(" Delete bucket '{}' ? ", name), Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
                        Span::styled("[y]", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
                        Span::styled(" confirm  ", Style::default().fg(Color::Red)),
                        Span::styled("[Esc] cancel", Style::default().fg(Color::DarkGray)),
                    ])
                } else {
                    let active = aws.sso_sessions.iter().filter(|s| s.active).count();
                    let total  = aws.sso_sessions.len();
                    let status = Span::styled(
                        format!(" AWS  SSO: {}/{} active  [:sso-ls] sessions  [:profile-ls] profiles  [:s3] S3 ", active, total),
                        Style::default().fg(Color::Green),
                    );
                    Line::from(vec![status, Span::styled("  [:q] quit", Style::default().fg(Color::DarkGray))])
                }
            }
        }
    };
    f.render_widget(Paragraph::new(status_text), root[3]);

    (proc_area, tab_bar_area, aws_area)
}

// ── ローカルタブ ──────────────────────────────────────────────────────────────

fn render_local_tab(
    f: &mut Frame,
    state: &AppState,
    cpu_data: &[f64],
    mem_data: &[f64],
    shell: Option<(&vt100::Parser, bool)>,
) -> Rect {
    let area = f.area();
    // タイトル(1) + タブ(1) + ステータス(1) = 3 行を除いた残り
    let content = Rect {
        x: area.x,
        y: area.y + 2,
        width: area.width,
        height: area.height.saturating_sub(3),
    };

    let main = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(content);

    let top = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(main[0]);

    // グラフ
    let outer_block = Block::default()
        .title(Span::styled(" CPU & Memory History ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)))
        .borders(Borders::ALL).border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));
    let graph_area = outer_block.inner(top[0]);
    f.render_widget(outer_block, top[0]);

    let halves = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(graph_area);

    f.render_widget(
        BrailleGraph::new(cpu_data).color(Color::Cyan)
            .block(Block::default()
                .title(Span::styled(format!(" CPU {:.1}% ", state.cpu_pct()), Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)))
                .borders(Borders::BOTTOM).border_style(Style::default().fg(Color::DarkGray))),
        halves[0],
    );
    f.render_widget(
        BrailleGraph::new(mem_data).color(Color::Green)
            .block(Block::default()
                .title(Span::styled(format!(" MEM {:.1}% ", state.mem_pct()), Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)))
                .borders(Borders::NONE)),
        halves[1],
    );

    // ゲージ
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4), Constraint::Length(4), Constraint::Length(4), Constraint::Min(0)])
        .split(top[1]);

    for (i, (label, pct, color)) in [
        ("CPU Usage", state.cpu_pct().round().min(100.0) as u16, Color::Cyan),
        ("Memory  ", state.mem_pct().round().min(100.0) as u16, Color::Green),
        ("Swap    ", state.swap_pct().round().min(100.0) as u16, Color::Yellow),
    ].iter().enumerate() {
        f.render_widget(
            Gauge::default()
                .block(Block::default().title(format!(" {label} ")).borders(Borders::ALL).border_type(BorderType::Rounded).border_style(Style::default().fg(Color::DarkGray)))
                .gauge_style(Style::default().fg(*color).bg(Color::Black))
                .percent(*pct).label(format!("{pct}%")),
            right[i],
        );
    }

    let mut disk_lines = vec![Line::from(vec![
        Span::styled("  RAM    ", Style::default().fg(Color::DarkGray)),
        Span::styled(format!("{:.1} GB", state.mem_used_gb()), Style::default().fg(Color::White)),
        Span::styled(" / ", Style::default().fg(Color::DarkGray)),
        Span::styled(format!("{:.1} GB", state.mem_total_gb()), Style::default().fg(Color::White)),
    ])];
    for disk in state.disks.list() {
        let total = disk.total_space() as f64 / 1024.0 / 1024.0 / 1024.0;
        let used = total - disk.available_space() as f64 / 1024.0 / 1024.0 / 1024.0;
        disk_lines.push(Line::from(vec![
            Span::styled(format!("  {:<7}", disk.mount_point().to_string_lossy()), Style::default().fg(Color::DarkGray)),
            Span::styled(format!("{:.1} GB", used), Style::default().fg(Color::White)),
            Span::styled(" / ", Style::default().fg(Color::DarkGray)),
            Span::styled(format!("{:.1} GB", total), Style::default().fg(Color::White)),
        ]));
    }
    f.render_widget(
        Paragraph::new(disk_lines).block(Block::default().title(" Disk & Memory ").borders(Borders::ALL).border_type(BorderType::Rounded).border_style(Style::default().fg(Color::DarkGray))),
        right[3],
    );

    // プロセスリスト
    let proc_area = main[1];
    let max_rows = proc_area.height.saturating_sub(3) as usize;
    let header = Line::from(Span::styled(
        format!("  {:<8} {:<20} {:>6} {:>6}  {}", "PID", "NAME", "CPU%", "MEM MB", "STATUS"),
        Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
    ));
    let mut lines = vec![header];
    for (i, p) in state.processes.iter().take(max_rows).enumerate() {
        let is_sel = state.selected_proc == Some(p.pid);
        let (fg, bg) = if is_sel { (Color::Black, Color::Yellow) }
            else if i % 2 == 0 { (Color::White, Color::Reset) }
            else { (Color::Gray, Color::Reset) };
        let sc = if is_sel { Color::Black } else if p.running { Color::Green } else { Color::DarkGray };
        lines.push(Line::from(vec![
            Span::styled(format!("  {:<8} {:<20} {:>6.1} {:>6.1}  ", p.pid, truncate(&p.name, 20), p.cpu_pct, p.mem_mb), Style::default().fg(fg).bg(bg)),
            Span::styled(format!("{:<8}", if p.running { "running" } else { "sleeping" }), Style::default().fg(sc).bg(bg)),
        ]));
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::default()
            .title(Span::styled(" Processes  [click] show CPU graph ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)))
            .borders(Borders::ALL).border_type(BorderType::Rounded).border_style(Style::default().fg(Color::DarkGray))),
        proc_area,
    );

    // シェルダイアログ（中央ポップアップ）
    if let Some((parser, focused)) = shell {
        let dialog = centered_rect(80, 60, f.area());
        f.render_widget(Clear, dialog);
        let (bc, ts) = if focused {
            (Color::Cyan, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD))
        } else {
            (Color::DarkGray, Style::default().fg(Color::DarkGray))
        };
        let hint = if focused { " [Ctrl+B] unfocus  [d] close " } else { " [b] focus  [d] close " };
        render_shell(parser, dialog, f.buffer_mut(), focused,
            Block::default()
                .title(Span::styled(format!(" Shell {hint}"), ts))
                .title_bottom(Line::from(Span::styled(" [d] close ", Style::default().fg(Color::DarkGray))))
                .borders(Borders::ALL).border_type(BorderType::Rounded)
                .border_style(Style::default().fg(bc)));
    }

    // プロセス CPU ポップアップ
    if let Some(pid) = state.selected_proc {
        if let Some(history) = state.proc_cpu_history.get(&pid) {
            let name = state.processes.iter().find(|p| p.pid == pid).map(|p| p.name.as_str()).unwrap_or("?");
            let proc = state.processes.iter().find(|p| p.pid == pid);
            render_cpu_popup(f, centered_rect(62, 45, f.area()), &format!("{} (PID: {})", name, pid), history.iter().copied().collect::<Vec<_>>().as_slice(),
                proc.map(|p| (p.cpu_pct, p.mem_mb)));
        }
    }

    proc_area
}

// ── AWS タブ ──────────────────────────────────────────────────────────────────

fn render_sso_popup(f: &mut Frame, sessions: &[aws_state::SsoSession], selected: Option<usize>, anim_frame: u32) {
    let area = animated_centered_rect(70, 70, f.area(), anim_frame);
    f.render_widget(Clear, area);

    let block = Block::default()
        .title(Span::styled(" AWS SSO Sessions ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)))
        .title_bottom(Line::from(Span::styled(" [Esc] close ", Style::default().fg(Color::DarkGray))))
        .borders(Borders::ALL).border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if sessions.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled("  No [sso-session] blocks found in ~/.aws/config", Style::default().fg(Color::DarkGray))),
            inner,
        );
        return;
    }

    // ヘッダー
    let header = Line::from(Span::styled(
        format!("  {:<2} {:<24} {:<16} {}", "  ", "NAME", "REGION", "STATUS"),
        Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
    ));

    let mut lines = vec![header];
    for (i, s) in sessions.iter().enumerate() {
        let is_sel = selected == Some(i);
        let (dot, dot_color) = if s.active {
            ("● ", if is_sel { Color::Black } else { Color::Green })
        } else {
            ("○ ", if is_sel { Color::Black } else { Color::DarkGray })
        };
        let (fg, bg) = if is_sel { (Color::Black, Color::Cyan) } else { (Color::White, Color::Reset) };
        let status_color = if is_sel { Color::Black } else if s.active { Color::Green } else { Color::DarkGray };
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().bg(bg)),
            Span::styled(dot, Style::default().fg(dot_color).bg(bg)),
            Span::styled(format!("{:<24}", truncate(&s.name, 24)), Style::default().fg(fg).bg(bg)),
            Span::styled(format!("{:<16}", truncate(&s.region, 16)), Style::default().fg(if is_sel { Color::Black } else { Color::Cyan }).bg(bg)),
            Span::styled(s.status.clone(), Style::default().fg(status_color).bg(bg)),
        ]));
    }

    f.render_widget(Paragraph::new(lines), inner);
}

/// フィルター適用後のリスト長を返す（バケット一致 + オブジェクト一致）
fn filtered_list_len(
    buckets: &[aws_state::S3BucketEntry],
    results: &[aws_state::S3SearchResult],
    filter: &str,
) -> usize {
    let lf = filter.to_lowercase();
    let b = buckets.iter().filter(|b| b.name.to_lowercase().contains(&lf)).count();
    let o = results.iter().filter(|r| r.key.to_lowercase().contains(&lf) || r.bucket.to_lowercase().contains(&lf)).count();
    b + o
}

/// フィルター適用後のリストで index 番目の (profile, bucket) を返す
fn filtered_item_bucket(
    buckets: &[aws_state::S3BucketEntry],
    results: &[aws_state::S3SearchResult],
    filter: &str,
    index: usize,
) -> Option<(String, String)> {
    let lf = filter.to_lowercase();
    let mut i = 0;
    for b in buckets.iter().filter(|b| b.name.to_lowercase().contains(&lf)) {
        if i == index { return Some((b.profile.clone(), b.name.clone())); }
        i += 1;
    }
    for r in results.iter().filter(|r| r.key.to_lowercase().contains(&lf) || r.bucket.to_lowercase().contains(&lf)) {
        if i == index { return Some((r.profile.clone(), r.bucket.clone())); }
        i += 1;
    }
    None
}

fn render_s3_popup(
    f: &mut Frame,
    fetcher: &aws_state::S3Fetcher,
    selected: usize,
    anim_frame: u32,
    filter: &str,
    filter_insert: bool,
    global_search: &aws_state::S3GlobalSearch,
) {
    let area = animated_centered_rect(75, 75, f.area(), anim_frame);
    f.render_widget(Clear, area);

    // 作成結果メッセージがある場合はフッターに表示
    let footer = if let Some(ref result) = fetcher.create_msg {
        match result {
            Ok(msg)  => Line::from(Span::styled(format!(" ✓ {}  [Esc] close", msg), Style::default().fg(Color::Green))),
            Err(msg) => Line::from(Span::styled(format!(" ✗ {}  [Esc] close", msg), Style::default().fg(Color::Red))),
        }
    } else {
        Line::from(vec![
            Span::styled(" [↑↓] move  [Enter] open  ", Style::default().fg(Color::DarkGray)),
            Span::styled("[dd]", Style::default().fg(Color::Red)),
            Span::styled(" delete  ", Style::default().fg(Color::DarkGray)),
            Span::styled("[:o name]", Style::default().fg(Color::Yellow)),
            Span::styled(" create  [Esc] close", Style::default().fg(Color::DarkGray)),
        ])
    };
    let block = Block::default()
        .title(Span::styled(" S3 Buckets ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)))
        .title_bottom(footer)
        .borders(Borders::ALL).border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    f.render_widget(block, area);

    // inner を リスト領域(上) と フィルター入力行(下1行) に分割
    if inner.height < 2 { return; }
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);
    let list_area = split[0];
    let filter_area = split[1];

    // ── フィルター入力行 ───────────────────────────────────────────────────────
    let filter_line = if filter_insert {
        // 入力中: カーソルを表示
        Line::from(vec![
            Span::styled(" / ", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
            Span::styled(filter.to_string(), Style::default().fg(Color::White)),
            Span::styled("█", Style::default().fg(Color::Yellow)),
        ])
    } else if filter.is_empty() {
        Line::from(vec![
            Span::styled(" [/] filter", Style::default().fg(Color::DarkGray)),
        ])
    } else {
        // フィルター有・非入力中
        let loading_hint = if global_search.loading { "  searching…" } else { "" };
        Line::from(vec![
            Span::styled(" / ", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
            Span::styled(filter.to_string(), Style::default().fg(Color::White)),
            Span::styled(loading_hint, Style::default().fg(Color::DarkGray)),
            Span::styled("  [/] edit  [Esc] clear", Style::default().fg(Color::DarkGray)),
        ])
    };
    f.render_widget(Paragraph::new(filter_line), filter_area);

    // ── ローディング / エラー / 空 ─────────────────────────────────────────────
    if fetcher.loading {
        f.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled("  Fetching S3 buckets...", Style::default().fg(Color::Yellow))),
            ]),
            list_area,
        );
        return;
    }

    if let Some(ref e) = fetcher.error {
        f.render_widget(
            Paragraph::new(Span::styled(format!("  Error: {}", e), Style::default().fg(Color::Red))),
            list_area,
        );
        return;
    }

    if fetcher.buckets.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled("  No buckets found in enabled profiles.", Style::default().fg(Color::DarkGray))),
            list_area,
        );
        return;
    }

    // ── フィルターなし: 通常バケット一覧 ──────────────────────────────────────
    if filter.is_empty() {
        let header = Line::from(Span::styled(
            format!("  {:<30} {:<20} {}", "BUCKET NAME", "PROFILE", "CREATED"),
            Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
        ));

        let mut lines = vec![header];
        for (i, b) in fetcher.buckets.iter().enumerate() {
            let is_sel = i == selected;
            let (fg, bg) = if is_sel {
                (Color::Black, Color::Yellow)
            } else if i % 2 == 0 {
                (Color::White, Color::Reset)
            } else {
                (Color::Gray, Color::Reset)
            };
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default().bg(bg)),
                Span::styled(format!("{:<30}", truncate(&b.name, 30)), Style::default().fg(fg).bg(bg)),
                Span::styled(format!("{:<20}", truncate(&b.profile, 20)), Style::default().fg(if is_sel { Color::Black } else { Color::Cyan }).bg(bg)),
                Span::styled(b.creation_date.clone(), Style::default().fg(if is_sel { Color::Black } else { Color::DarkGray }).bg(bg)),
            ]));
        }

        let visible_rows = list_area.height.saturating_sub(1) as usize;
        let scroll = if selected >= visible_rows { (selected + 1).saturating_sub(visible_rows) } else { 0 };
        f.render_widget(Paragraph::new(lines).scroll((scroll as u16, 0)), list_area);
        return;
    }

    // ── フィルターあり: バケット名一致 + オブジェクトキー一致 ─────────────────
    let lf = filter.to_lowercase();
    let date_width: usize = 17;
    let name_width = (list_area.width as usize).saturating_sub(12 + 20 + date_width + 2).max(20);

    let header = Line::from(Span::styled(
        format!("  {:<width$} {:>10}  {:<20} {}", "NAME / PATH", "SIZE", "BUCKET / PROFILE", "DATE", width = name_width),
        Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
    ));

    let mut lines = vec![header];
    let mut idx = 0usize;

    // バケット名一致
    for b in fetcher.buckets.iter().filter(|b| b.name.to_lowercase().contains(&lf)) {
        let is_sel = idx == selected;
        let (fg, bg) = if is_sel { (Color::Black, Color::Yellow) }
            else if idx % 2 == 0 { (Color::White, Color::Reset) }
            else { (Color::Gray, Color::Reset) };
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().bg(bg)),
            Span::styled(
                format!("{:<width$}", truncate(&b.name, name_width), width = name_width),
                Style::default().fg(fg).bg(bg),
            ),
            Span::styled(
                format!(" {:>10}  ", "[bucket]"),
                Style::default().fg(if is_sel { Color::Black } else { Color::DarkGray }).bg(bg),
            ),
            Span::styled(
                format!("{:<20} ", truncate(&b.profile, 20)),
                Style::default().fg(if is_sel { Color::Black } else { Color::Cyan }).bg(bg),
            ),
            Span::styled(
                truncate(&b.creation_date, date_width),
                Style::default().fg(if is_sel { Color::Black } else { Color::DarkGray }).bg(bg),
            ),
        ]));
        idx += 1;
    }

    // オブジェクトキー一致
    for r in global_search.results.iter().filter(|r| r.key.to_lowercase().contains(&lf) || r.bucket.to_lowercase().contains(&lf)) {
        let is_sel = idx == selected;
        let (fg, bg) = if is_sel { (Color::Black, Color::Yellow) }
            else if idx % 2 == 0 { (Color::White, Color::Reset) }
            else { (Color::Gray, Color::Reset) };
        let bucket_prof = format!("{}/{}", truncate(&r.bucket, 14), truncate(&r.profile, 6));
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().bg(bg)),
            Span::styled(
                format!("{:<width$}", truncate(&r.key, name_width), width = name_width),
                Style::default().fg(fg).bg(bg),
            ),
            Span::styled(
                format!(" {:>10}  ", r.size),
                Style::default().fg(if is_sel { Color::Black } else { Color::Cyan }).bg(bg),
            ),
            Span::styled(
                format!("{:<20} ", truncate(&bucket_prof, 20)),
                Style::default().fg(if is_sel { Color::Black } else { Color::DarkGray }).bg(bg),
            ),
            Span::styled(
                truncate(&r.last_modified, date_width),
                Style::default().fg(if is_sel { Color::Black } else { Color::DarkGray }).bg(bg),
            ),
        ]));
        idx += 1;
    }

    if idx == 0 {
        if global_search.loading {
            lines.push(Line::from(Span::styled("  Searching objects…", Style::default().fg(Color::Yellow))));
        } else {
            lines.push(Line::from(Span::styled("  No matches found.", Style::default().fg(Color::DarkGray))));
        }
    }

    let visible_rows = list_area.height.saturating_sub(1) as usize;
    let scroll = if selected >= visible_rows { (selected + 1).saturating_sub(visible_rows) } else { 0 };
    f.render_widget(Paragraph::new(lines).scroll((scroll as u16, 0)), list_area);
}

fn render_s3_object_popup(f: &mut Frame, fetcher: &aws_state::S3ObjectFetcher, selected: usize, anim_frame: u32) {
    let area = animated_centered_rect(85, 80, f.area(), anim_frame);
    f.render_widget(Clear, area);

    let title = if fetcher.bucket.is_empty() {
        " S3 Objects ".to_string()
    } else {
        format!(" s3://{} ", fetcher.bucket)
    };
    let block = Block::default()
        .title(Span::styled(title, Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)))
        .title_bottom(Line::from(vec![
            Span::styled(" [↑↓] move  ", Style::default().fg(Color::DarkGray)),
            Span::styled("[Esc] back", Style::default().fg(Color::DarkGray)),
        ]))
        .borders(Borders::ALL).border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Green));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if fetcher.loading {
        f.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled("  Fetching objects...", Style::default().fg(Color::Yellow))),
            ]),
            inner,
        );
        return;
    }

    if let Some(ref e) = fetcher.error {
        f.render_widget(
            Paragraph::new(Span::styled(format!("  Error: {}", e), Style::default().fg(Color::Red))),
            inner,
        );
        return;
    }

    if fetcher.objects.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled("  No objects found.", Style::default().fg(Color::DarkGray))),
            inner,
        );
        return;
    }

    let key_width = (inner.width as usize).saturating_sub(22).max(20);
    let header = Line::from(Span::styled(
        format!("  {:<width$} {:>10}  {}", "KEY", "SIZE", "LAST MODIFIED", width = key_width),
        Style::default().fg(Color::Black).bg(Color::Green).add_modifier(Modifier::BOLD),
    ));

    let mut lines = vec![header];
    for (i, obj) in fetcher.objects.iter().enumerate() {
        let is_sel = i == selected;
        let (fg, bg) = if is_sel {
            (Color::Black, Color::Yellow)
        } else if i % 2 == 0 {
            (Color::White, Color::Reset)
        } else {
            (Color::Gray, Color::Reset)
        };
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().bg(bg)),
            Span::styled(
                format!("{:<width$}", truncate(&obj.key, key_width), width = key_width),
                Style::default().fg(fg).bg(bg),
            ),
            Span::styled(
                format!(" {:>10} ", obj.size),
                Style::default().fg(if is_sel { Color::Black } else { Color::Cyan }).bg(bg),
            ),
            Span::styled(obj.last_modified.clone(), Style::default().fg(if is_sel { Color::Black } else { Color::DarkGray }).bg(bg)),
        ]));
    }

    let visible_rows = inner.height.saturating_sub(1) as usize;
    let scroll = if selected >= visible_rows {
        (selected + 1).saturating_sub(visible_rows)
    } else {
        0
    };

    let total = fetcher.objects.len();
    let count_line = Line::from(Span::styled(
        format!("  {} object(s) total", total),
        Style::default().fg(Color::DarkGray),
    ));
    // カウント行をヘッダー後に挿入してからスクロール
    let mut all_lines = lines;
    all_lines.push(count_line);

    f.render_widget(Paragraph::new(all_lines).scroll((scroll as u16, 0)), inner);
}

fn render_profile_popup(f: &mut Frame, profiles: &[aws_state::AwsProfile], selected: Option<usize>, anim_frame: u32) {
    let area = animated_centered_rect(60, 70, f.area(), anim_frame);
    f.render_widget(Clear, area);

    let block = Block::default()
        .title(Span::styled(" AWS Profiles ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)))
        .title_bottom(Line::from(vec![
            Span::styled(" [↑↓] move  ", Style::default().fg(Color::DarkGray)),
            Span::styled("[Space]", Style::default().fg(Color::Yellow)),
            Span::styled(" toggle  ", Style::default().fg(Color::DarkGray)),
            Span::styled("[Esc]", Style::default().fg(Color::DarkGray)),
            Span::styled(" close ", Style::default().fg(Color::DarkGray)),
        ]))
        .borders(Borders::ALL).border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if profiles.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(
                "  No [profile] blocks found in ~/.aws/config",
                Style::default().fg(Color::DarkGray),
            )),
            inner,
        );
        return;
    }

    let header = Line::from(Span::styled(
        format!("  {:<4} {}", "", "PROFILE NAME"),
        Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
    ));

    let mut lines = vec![header];
    for (i, p) in profiles.iter().enumerate() {
        let is_sel = selected == Some(i);
        let (fg, bg) = if is_sel { (Color::Black, Color::Yellow) } else { (Color::White, Color::Reset) };
        let (check, check_color) = if p.enabled {
            ("[x]", if is_sel { Color::Black } else { Color::Green })
        } else {
            ("[ ]", if is_sel { Color::Black } else { Color::DarkGray })
        };
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default().bg(bg)),
            Span::styled(check, Style::default().fg(check_color).bg(bg).add_modifier(Modifier::BOLD)),
            Span::styled(format!(" {}", p.name), Style::default().fg(fg).bg(bg)),
        ]));
    }

    f.render_widget(Paragraph::new(lines), inner);
}

/// アニメーション中のアスキーアート1行をレンダリング
/// frame が進むにつれて左から右へキャラクターが「解決」する
fn art_line_animated(line: &str, row: usize, frame: u32) -> Line<'static> {
    let chars: Vec<char> = line.chars().collect();
    let max_col = chars.len().max(1);
    // ノイズ文字（ブロック系）
    const NOISE: &[u8] = b"#@%$&*!?/|+~^";
    let mut spans: Vec<Span<'static>> = Vec::new();

    // 最初の数フレームは全体がランダムノイズ、その後左→右へ解決
    let sweep_start: u32 = 2;
    let sweep_end: u32 = AWS_ART_FRAMES - 4;

    for (col, &ch) in chars.iter().enumerate() {
        // このカラムの解決フレーム（sweep_start〜sweep_end に均等分布）
        let reveal_at = sweep_start + (col as u32 * (sweep_end - sweep_start)) / max_col as u32;

        let span = if frame >= reveal_at + 2 {
            // 完全解決: 正しいキャラクターを黄色で表示
            Span::styled(ch.to_string(),
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))
        } else if frame >= reveal_at {
            // 解決直後: 白くフラッシュ
            Span::styled(ch.to_string(),
                Style::default().fg(Color::White).add_modifier(Modifier::BOLD))
        } else {
            // 未解決: ノイズ文字を緑で（マトリックス風）
            let idx = (frame.wrapping_mul(7331)
                .wrapping_add(row as u32 * 1009)
                .wrapping_add(col as u32 * 997)) as usize % NOISE.len();
            let noise_ch = NOISE[idx] as char;
            // 解決が近いほど明るい緑
            let color = if reveal_at.saturating_sub(frame) <= 2 {
                Color::Green
            } else {
                Color::DarkGray
            };
            Span::styled(noise_ch.to_string(), Style::default().fg(color))
        };
        spans.push(span);
    }
    Line::from(spans)
}

fn render_aws_tab(f: &mut Frame, _aws: &AwsPoller, aws_shell: Option<(&vt100::Parser, bool)>, content_area: Rect, anim_frame: u32) -> Rect {
    let area = content_area;

    // SSO ログインシェルが開いている場合は上部に表示
    let main_area = if aws_shell.is_some() {
        let s = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(14), Constraint::Min(0)])
            .split(area);
        if let Some((parser, focused)) = aws_shell {
            let (bc, ts) = if focused {
                (Color::Green, Style::default().fg(Color::Green).add_modifier(Modifier::BOLD))
            } else {
                (Color::DarkGray, Style::default().fg(Color::DarkGray))
            };
            let hint = if focused { " [Ctrl+B] unfocus " } else { " [Enter] focus " };
            render_shell(parser, s[0], f.buffer_mut(), focused,
                Block::default()
                    .title(Span::styled(format!(" AWS SSO Login {hint}"), ts))
                    .borders(Borders::ALL).border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(bc)));
        }
        s[1]
    } else {
        area
    };

    // ── アスキーアート ────────────────────────────────────────────────────────
    const AWS_ART: &[&str] = &[
        " █████╗ ██╗    ██╗███████╗",
        "██╔══██╗██║    ██║██╔════╝",
        "███████║██║ █╗ ██║███████╗",
        "██╔══██║██║███╗██║╚════██║",
        "██║  ██║╚███╔███╔╝███████║",
        "╚═╝  ╚═╝ ╚══╝╚══╝ ╚══════╝",
    ];

    let art_height = AWS_ART.len() as u16;
    let art_width = AWS_ART.iter().map(|l| l.chars().count()).max().unwrap_or(0) as u16;

    let top_pad = main_area.height.saturating_sub(art_height + 3) / 2;
    let left_pad = main_area.width.saturating_sub(art_width) / 2;
    let pad = " ".repeat(left_pad as usize);

    let animating = anim_frame < AWS_ART_FRAMES;
    let mut art_lines: Vec<Line> = (0..top_pad).map(|_| Line::from("")).collect();

    for (row, line) in AWS_ART.iter().enumerate() {
        if animating {
            // ノイズ→解決アニメーション
            let mut spans = vec![Span::raw(pad.clone())];
            spans.extend(art_line_animated(line, row, anim_frame).spans);
            art_lines.push(Line::from(spans));
        } else {
            art_lines.push(Line::from(vec![
                Span::raw(pad.clone()),
                Span::styled(*line, Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
            ]));
        }
    }

    art_lines.push(Line::from(""));
    // ヒントはアニメーション完了後にフェードイン
    let hint_style = if anim_frame >= AWS_ART_FRAMES {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default().fg(Color::Rgb(0, 60, 0)) // アニメーション中は暗く
    };
    art_lines.push(Line::from(vec![
        Span::raw(" ".repeat(left_pad as usize + 2)),
        Span::styled("[:sso-ls] SSO sessions    [:profile-ls] profiles", hint_style),
    ]));

    f.render_widget(Paragraph::new(art_lines), main_area);

    Rect::default()
}

#[allow(dead_code)]
fn render_ec2_instances(f: &mut Frame, aws: &AwsPoller, area: Rect) -> Rect {
    if aws.loading {
        let block = Block::default()
            .title(Span::styled(" AWS / EC2 Instances ", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)))
            .borders(Borders::ALL).border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow));
        let inner = block.inner(area);
        f.render_widget(block, area);
        f.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled("  Fetching AWS data...", Style::default().fg(Color::Yellow))),
                Line::from(""),
                Line::from(Span::styled("  Requires AWS credentials (env vars, ~/.aws/credentials, or IAM role)", Style::default().fg(Color::DarkGray))),
            ]),
            inner,
        );
        return Rect::default();
    }

    if let Some(ref e) = aws.error {
        let block = Block::default()
            .title(Span::styled(" AWS / EC2 Instances — Error ", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)))
            .borders(Borders::ALL).border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Red));
        let inner = block.inner(area);
        f.render_widget(block, area);
        f.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(format!("  {}", e), Style::default().fg(Color::Red))),
                Line::from(""),
                Line::from(Span::styled("  Hint: set AWS_PROFILE, AWS_REGION, AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY,", Style::default().fg(Color::DarkGray))),
                Line::from(Span::styled("        or use ~/.aws/credentials + ~/.aws/config", Style::default().fg(Color::DarkGray))),
            ]),
            inner,
        );
        return Rect::default();
    }

    let max_rows = area.height.saturating_sub(3) as usize;
    let header = Line::from(Span::styled(
        format!("  {:<20} {:<22} {:<14} {:<12} {:>6}", "NAME", "INSTANCE ID", "TYPE", "STATE", "CPU%"),
        Style::default().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    let mut lines = vec![header];
    for (i, inst) in aws.instances.iter().take(max_rows).enumerate() {
        let is_sel = aws.selected_id.as_deref() == Some(&inst.instance_id);
        let (fg, bg) = if is_sel { (Color::Black, Color::Yellow) }
            else if i % 2 == 0 { (Color::White, Color::Reset) }
            else { (Color::Gray, Color::Reset) };
        let state_color = if is_sel { Color::Black }
            else if inst.state == "running" { Color::Green }
            else { Color::DarkGray };
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {:<20} {:<22} {:<14} ", truncate(inst.display_name(), 20), inst.instance_id, truncate(&inst.instance_type, 14)),
                Style::default().fg(fg).bg(bg),
            ),
            Span::styled(format!("{:<12}", inst.state), Style::default().fg(state_color).bg(bg)),
            Span::styled(format!("{:>6.1}", inst.current_cpu()), Style::default().fg(if is_sel { Color::Black } else { Color::Cyan }).bg(bg)),
        ]));
    }
    if aws.instances.is_empty() {
        lines.push(Line::from(Span::styled("  No EC2 instances found in the configured region.", Style::default().fg(Color::DarkGray))));
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::default()
            .title(Span::styled(" AWS / EC2 Instances  [click] show CPU graph ", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)))
            .borders(Borders::ALL).border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow))),
        area,
    );
    if let Some(inst) = aws.selected_instance() {
        let title = format!("{} ({})", inst.display_name(), inst.instance_id);
        render_cpu_popup(f, centered_rect(62, 45, f.area()), &title, &inst.cpu_history,
            Some((inst.current_cpu(), 0.0)));
    }
    area
}

// ── 共通ポップアップ ──────────────────────────────────────────────────────────

fn render_cpu_popup(
    f: &mut Frame,
    area: Rect,
    title: &str,
    history: &[f64],
    stats: Option<(f64, f64)>, // (cpu%, mem_mb)
) {
    f.render_widget(Clear, area);
    let block = Block::default()
        .title(Span::styled(format!(" {} ", title), Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)))
        .title_bottom(Line::from(Span::styled(" [click same row / Esc] close ", Style::default().fg(Color::DarkGray))))
        .borders(Borders::ALL).border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(inner);

    let current = history.last().copied().unwrap_or(0.0);
    let peak = history.iter().copied().fold(0.0f64, f64::max);
    f.render_widget(
        BrailleGraph::new(history).color(Color::Yellow)
            .block(Block::default()
                .title(Span::styled(format!(" CPU History  now: {current:.1}%  peak: {peak:.1}% "), Style::default().fg(Color::Yellow)))
                .borders(Borders::NONE)),
        sections[0],
    );

    let stat_text = if let Some((cpu, mem)) = stats {
        if mem > 0.0 {
            format!("  CPU: {:>5.1}%   MEM: {:>7.1} MB", cpu, mem)
        } else {
            format!("  CPU: {:>5.1}%   (CloudWatch 5-min avg)", cpu)
        }
    } else {
        "  No data".to_string()
    };
    f.render_widget(
        Paragraph::new(Span::styled(stat_text, Style::default().fg(Color::White))),
        sections[1],
    );
}

// ── ユーティリティ ────────────────────────────────────────────────────────────

/// ease-out cubic でポップアップを中央から拡大する Rect を返す
fn animated_centered_rect(pct_x: u16, pct_y: u16, r: Rect, frame: u32) -> Rect {
    if frame >= POPUP_ANIM_FRAMES {
        return centered_rect(pct_x, pct_y, r);
    }
    let t = frame as f32 / POPUP_ANIM_FRAMES as f32;
    let eased = 1.0 - (1.0 - t).powi(3); // ease-out cubic
    let cur_x = ((pct_x as f32 * eased) as u16).max(4);
    let cur_y = ((pct_y as f32 * eased) as u16).max(4);
    centered_rect(cur_x, cur_y, r)
}

fn centered_rect(pct_x: u16, pct_y: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage((100 - pct_y) / 2), Constraint::Percentage(pct_y), Constraint::Percentage((100 - pct_y) / 2)])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage((100 - pct_x) / 2), Constraint::Percentage(pct_x), Constraint::Percentage((100 - pct_x) / 2)])
        .split(vert[1])[1]
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max { s.to_string() } else { format!("{}…", &s[..max.saturating_sub(1)]) }
}
