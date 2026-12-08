//! terminal panel: one shell from vanta, started the first time the panel
//! is drawn. while the panel has focus its keys go to the shell.

use std::path::Path;

use aurea::render::{Color, Font, Rect};
use aurea::ui::{Align, ScrollArea, ScrollStyle, Sense, Ui};
use aurea::{AureaResult, CursorIcon, KeyCode, Modifiers};
use vanta::keys::{Action, Key, KeyEvent, KeyModes, ModifierKey, Mods, encode};
use vanta::vt::Attrs;
use vanta::{Cell, CellKind, Color as TermColor, SpawnConfig, Terminal};

use crate::app::Id;
use crate::lang::Texts;

const BAR: f32 = 14.0;
const PAD: f32 = 12.0;

const MONO: &str = if cfg!(windows) {
    "Consolas"
} else if cfg!(target_os = "macos") {
    "Menlo"
} else {
    "DejaVu Sans Mono"
};

/// the 16 ansi colours on a dark background.
const ANSI: [Color; 16] = [
    Color::rgb(0x1e, 0x22, 0x27),
    Color::rgb(0xe0, 0x6c, 0x75),
    Color::rgb(0x98, 0xc3, 0x79),
    Color::rgb(0xe5, 0xc0, 0x7b),
    Color::rgb(0x61, 0xaf, 0xef),
    Color::rgb(0xc6, 0x78, 0xdd),
    Color::rgb(0x56, 0xb6, 0xc2),
    Color::rgb(0xab, 0xb2, 0xbf),
    Color::rgb(0x5c, 0x63, 0x70),
    Color::rgb(0xff, 0x7b, 0x86),
    Color::rgb(0xb5, 0xe8, 0x90),
    Color::rgb(0xff, 0xd6, 0x8a),
    Color::rgb(0x7d, 0xc4, 0xff),
    Color::rgb(0xde, 0x95, 0xf5),
    Color::rgb(0x6c, 0xd6, 0xe2),
    Color::rgb(0xe6, 0xea, 0xf0),
];

/// escape, the start of every key sequence below.

#[derive(Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    NotStarted,
    Starting,
    Running,
    Ended,
    Failed(String),
}

#[derive(Default)]
pub struct Shell {
    term: Option<Terminal>,
    pub state: State,
    size: (u16, u16),
    scroll: f32,
    /// stay at the bottom as output comes in, until the user scrolls up.
    follow: bool,
    /// lines dropped off the top of scrollback, as of last frame.
    dropped: u64,
    /// typed while the shell was starting; sent once it runs.
    early: String,
    /// the host this shell runs on over ssh; none for this machine.
    pub remote: Option<String>,
    /// the folder on that host it starts in; its home when none.
    pub remote_dir: Option<String>,
}

/// most shells in the panel.
pub const MAX_SHELLS: usize = 16;
/// height of the strip of shells over the panel.
pub const STRIP: f32 = 26.0;

/// the shells of the terminal panel, each with an id that outlives its
/// place in the strip; one is in front.
pub struct Shells {
    list: Vec<(u32, Shell)>,
    at: usize,
    next: u32,
}

impl Default for Shells {
    fn default() -> Self {
        Self {
            list: vec![(0, Shell::default())],
            at: 0,
            next: 1,
        }
    }
}

/// what a click on the strip asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabAsk {
    Pick(usize),
    Close(usize),
    Add,
}

impl Shells {
    pub fn current(&self) -> &Shell {
        &self.list[self.at].1
    }

    pub fn current_mut(&mut self) -> &mut Shell {
        &mut self.list[self.at].1
    }

    /// the id of the shell in front.
    pub fn current_id(&self) -> u32 {
        self.list[self.at].0
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut Shell> {
        self.list.iter_mut().find(|(i, _)| *i == id).map(|(_, s)| s)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.list.len()
    }

    /// a new shell in front, not started yet. none past the cap.
    pub fn add(&mut self) -> Option<u32> {
        if self.list.len() >= MAX_SHELLS {
            return None;
        }
        let id = self.next;
        self.next += 1;
        self.list.push((id, Shell::default()));
        self.at = self.list.len() - 1;
        Some(id)
    }

    /// a new shell on `host` over ssh, in front. none past the cap.
    pub fn add_remote(&mut self, host: &str) -> Option<u32> {
        let id = self.add()?;
        self.current_mut().remote = Some(host.to_owned());
        Some(id)
    }

    /// a new shell on `host` over ssh, starting in `dir` there.
    pub fn add_remote_at(&mut self, host: &str, dir: &str) -> Option<u32> {
        let id = self.add_remote(host)?;
        self.current_mut().remote_dir = Some(dir.to_owned());
        Some(id)
    }

    pub fn pick(&mut self, i: usize) {
        if i < self.list.len() {
            self.at = i;
        }
    }

    /// takes the shell at `i` out, to be dropped off the ui thread. the
    /// last one going leaves a fresh one in its place.
    pub fn close(&mut self, i: usize) -> Option<Shell> {
        if i >= self.list.len() {
            return None;
        }
        let (_, shell) = self.list.remove(i);
        if self.list.is_empty() {
            self.list.push((self.next, Shell::default()));
            self.next += 1;
        }
        if self.at >= i && self.at > 0 {
            self.at -= 1;
        }
        self.at = self.at.min(self.list.len() - 1);
        Some(shell)
    }
}

/// the strip over the panel: a tab per shell with a close mark, and `+`.
pub fn strip(ui: &mut Ui<'_, Id>, shells: &Shells, rect: Rect) -> AureaResult<Option<TabAsk>> {
    let palette = ui.theme.palette;
    let font = ui.theme.font(12.0);
    ui.fill(
        Rect::new(rect.x, rect.y + rect.height - 1.0, rect.width, 1.0),
        palette.border,
    )?;
    let mut ask = None;
    let mut x = rect.x + 8.0;
    // tabs share the strip when they don't fit, room kept for `+`
    let room = (rect.width - 8.0 - 32.0).max(0.0);
    let count = shells.list.len().max(1) as f32;
    let fair = (room / count - 4.0).max(44.0);
    for (i, (_, shell)) in shells.list.iter().enumerate() {
        let n = u16::try_from(i).unwrap_or(u16::MAX);
        let label = match &shell.remote {
            Some(host) => format!("⇄ {}", host.chars().take(24).collect::<String>()),
            None => format!("{}", i + 1),
        };
        let w = (ui.text_width(&label, &font) + 34.0).min(fair);
        let tab = Rect::new(x, rect.y + 3.0, w, rect.height - 6.0);
        let front = i == shells.at;
        let input = ui.interact(Id::TerminalTab(n), 0, tab, Sense::Click, true);
        if front {
            ui.round(tab, 5.0, palette.raised)?;
        } else if input.hovered {
            ui.round(tab, 5.0, palette.hover)?;
        }
        let colour = match shell.state {
            State::Ended | State::Failed(_) => palette.faint,
            _ if front => palette.text,
            _ => palette.dim,
        };
        let text = Rect::new(tab.x + 10.0, tab.y, w - 30.0, tab.height);
        ui.text_clipped(&label, text, &font, colour, Align::Start)?;
        // the close mark, only when there is more than one
        let close = Rect::new(
            tab.x + w - 20.0,
            tab.y + (tab.height - 16.0) / 2.0,
            16.0,
            16.0,
        );
        let shut = shells.list.len() > 1
            && ui
                .interact(Id::TerminalTab(n), 1, close, Sense::Click, true)
                .clicked;
        if shells.list.len() > 1 && (input.hovered || front) {
            ui.text("×", close, &font, palette.dim, Align::Center)?;
        }
        if input.hovered {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if shut {
            ask = Some(TabAsk::Close(i));
        } else if input.clicked {
            ask = Some(TabAsk::Pick(i));
        }
        x += w + 4.0;
    }
    if shells.list.len() < MAX_SHELLS {
        let add = Rect::new(x, rect.y + 3.0, 24.0, rect.height - 6.0);
        let input = ui.interact(Id::TerminalTab(u16::MAX), 0, add, Sense::Click, true);
        if input.hovered {
            ui.round(add, 5.0, palette.hover)?;
            ui.set_cursor(CursorIcon::Pointer);
        }
        ui.text("+", add, &font, palette.dim, Align::Center)?;
        if input.clicked {
            ask = Some(TabAsk::Add);
        }
    }
    Ok(ask)
}

/// a host name ssh may be given: `user@host`, `host:port` is not ssh's
/// way, but names, ips and `[v6]` are. never starts with `-`, so it can't
/// pass as an option.
pub fn host_ok(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && !host.starts_with('-')
        && host.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'@' | b':' | b'[' | b']')
        })
}

/// a login shell on unix: an app started from the finder or a desktop
/// launcher gets a bare `PATH`, and only a login shell reads the profile
/// that adds homebrew, cargo and the rest.
fn local_shell_args() -> Vec<std::ffi::OsString> {
    if cfg!(unix) {
        vec!["-l".into()]
    } else {
        Vec::new()
    }
}

/// a UTF-8 locale for the shell when the app got none, as a mac app from
/// the finder does; without one korean and other text come out broken.
/// a locale the user set is left alone.
fn utf8_locale(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let set = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .any(|name| var(name).is_some_and(|v| !v.is_empty()));
    if set || cfg!(windows) {
        return Vec::new();
    }
    let utf8 = if cfg!(target_os = "macos") {
        "en_US.UTF-8"
    } else {
        "C.UTF-8"
    };
    vec![("LANG".into(), utf8.into())]
}

/// starts a shell in `root`, or `ssh` to `remote` from there. runs on the
/// worker; `wake` runs on vanta's reader thread after each chunk of output.
pub fn spawn(
    root: &Path,
    remote: Option<&str>,
    remote_dir: Option<&str>,
    wake: impl Fn() + Send + 'static,
) -> Result<Terminal, String> {
    let mut config = SpawnConfig {
        cwd: Some(root.to_path_buf()),
        args: local_shell_args(),
        env: utf8_locale(|name| std::env::var_os(name)),
        ..SpawnConfig::default()
    };
    if let Some(host) = remote {
        if !host_ok(host) {
            return Err(format!("not a host name: {host}"));
        }
        // `--` ends ssh's options; the host can only be a host
        config.program = Some("ssh".into());
        config.args = vec!["-t".into(), "--".into(), host.into()];
        // a folder there: go in, then the login shell; quoted as one word
        if let Some(dir) = remote_dir
            && let Some(q) = crate::remote::quote(dir)
        {
            config
                .args
                .push(format!("cd {q} && exec \"${{SHELL:-sh}}\" -l").into());
        }
    }
    Terminal::spawn_notify(&config, wake).map_err(|e| e.to_string())
}

impl Shell {
    /// the start job came back.
    pub fn started(&mut self, result: Result<Terminal, String>) {
        match result {
            Ok(term) => {
                if !self.early.is_empty() {
                    let _ = term.write_str(&std::mem::take(&mut self.early));
                }
                self.term = Some(term);
                self.state = State::Running;
                self.size = (0, 0);
                self.follow = true;
            }
            Err(why) => self.state = State::Failed(why),
        }
    }

    /// sends typed bytes to the shell.
    pub fn write(&mut self, bytes: &str) {
        match (&self.term, &self.state) {
            (Some(term), State::Running) => {
                let _ = term.write_str(bytes);
            }
            // starting (again): it waits, a few lines at most; past that
            // typing ahead is a mistake
            (_, State::NotStarted | State::Starting) if self.early.len() < 4096 => {
                self.early.push_str(bytes);
            }
            // ended or failed: nothing reads it
            _ => {}
        }
    }

    /// pastes text, in bracketed-paste markers when the shell wants them.
    /// an ended shell takes nothing; a paste past the cap is cut on a char
    /// edge.
    pub fn paste(&self, text: &str) {
        const MAX_PASTE: usize = 1024 * 1024;
        if self.state != State::Running {
            return;
        }
        let mut end = text.len().min(MAX_PASTE);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if let Some(term) = &self.term {
            let _ = term.paste_str(&text[..end]);
        }
    }

    /// a key press or release for the shell. true when vanta gave the key
    /// bytes, so the ui does not see it. meta keys stay with the app, as in
    /// glacia.
    pub fn key(&mut self, key: KeyCode, mods: Modifiers, pressed: bool) -> bool {
        if mods.meta {
            return false;
        }
        let Some(event) = key_event(key, mods, pressed) else {
            return false;
        };
        match (&self.term, &self.state) {
            (Some(term), State::Running) => matches!(term.send_key(&event), Ok(true)),
            // not running: the bytes as a plain shell takes them, the way
            // `write` queues them
            _ => {
                let bytes = encode(&event, KeyModes::default());
                let sent = !bytes.is_empty();
                self.write(&String::from_utf8_lossy(&bytes));
                sent
            }
        }
    }

    /// typed text for the shell. control characters are left out: those
    /// come as keys. true when some text was typed.
    pub fn type_text(&mut self, text: &str) -> bool {
        let typed: String = text.chars().filter(|c| !c.is_control()).collect();
        if typed.is_empty() {
            return false;
        }
        self.write(&typed);
        true
    }
}

/// the event for `key`, or none when the key only types text (that comes
/// as `TextInput`) or is not a key a terminal sends. vanta picks the bytes:
/// legacy xterm, modifyOtherKeys or the kitty protocol, whatever the shell
/// asked for.
pub fn key_event(key: KeyCode, mods: Modifiers, pressed: bool) -> Option<KeyEvent<'static>> {
    let key = vanta_key(key)?;
    let held = Mods {
        shift: mods.shift,
        alt: mods.alt,
        ctrl: mods.ctrl,
        logo: mods.meta,
        ..Mods::default()
    };
    let types = matches!(key, Key::Char(_) | Key::Space);
    if types && !held.alt && !held.ctrl && !held.logo {
        return None;
    }
    Some(KeyEvent {
        action: if pressed {
            Action::Press
        } else {
            Action::Release
        },
        ..KeyEvent::press(key, held)
    })
}

fn vanta_key(key: KeyCode) -> Option<Key> {
    let letter = |c: char| Some(Key::Char(c));
    match key {
        KeyCode::A => letter('a'),
        KeyCode::B => letter('b'),
        KeyCode::C => letter('c'),
        KeyCode::D => letter('d'),
        KeyCode::E => letter('e'),
        KeyCode::F => letter('f'),
        KeyCode::G => letter('g'),
        KeyCode::H => letter('h'),
        KeyCode::I => letter('i'),
        KeyCode::J => letter('j'),
        KeyCode::K => letter('k'),
        KeyCode::L => letter('l'),
        KeyCode::M => letter('m'),
        KeyCode::N => letter('n'),
        KeyCode::O => letter('o'),
        KeyCode::P => letter('p'),
        KeyCode::Q => letter('q'),
        KeyCode::R => letter('r'),
        KeyCode::S => letter('s'),
        KeyCode::T => letter('t'),
        KeyCode::U => letter('u'),
        KeyCode::V => letter('v'),
        KeyCode::W => letter('w'),
        KeyCode::X => letter('x'),
        KeyCode::Y => letter('y'),
        KeyCode::Z => letter('z'),
        KeyCode::Key0 => letter('0'),
        KeyCode::Key1 => letter('1'),
        KeyCode::Key2 => letter('2'),
        KeyCode::Key3 => letter('3'),
        KeyCode::Key4 => letter('4'),
        KeyCode::Key5 => letter('5'),
        KeyCode::Key6 => letter('6'),
        KeyCode::Key7 => letter('7'),
        KeyCode::Key8 => letter('8'),
        KeyCode::Key9 => letter('9'),
        KeyCode::Minus => letter('-'),
        KeyCode::Equals => letter('='),
        KeyCode::LeftBracket => letter('['),
        KeyCode::RightBracket => letter(']'),
        KeyCode::Backslash => letter('\\'),
        KeyCode::Semicolon => letter(';'),
        KeyCode::Apostrophe => letter('\''),
        KeyCode::Grave => letter('`'),
        KeyCode::Comma => letter(','),
        KeyCode::Period => letter('.'),
        KeyCode::Slash => letter('/'),
        KeyCode::Space => Some(Key::Space),
        KeyCode::Enter => Some(Key::Enter),
        KeyCode::Escape => Some(Key::Escape),
        KeyCode::Tab => Some(Key::Tab),
        KeyCode::Backspace => Some(Key::Backspace),
        KeyCode::Delete => Some(Key::Delete),
        KeyCode::Insert => Some(Key::Insert),
        KeyCode::Home => Some(Key::Home),
        KeyCode::End => Some(Key::End),
        KeyCode::PageUp => Some(Key::PageUp),
        KeyCode::PageDown => Some(Key::PageDown),
        KeyCode::Up => Some(Key::Up),
        KeyCode::Down => Some(Key::Down),
        KeyCode::Left => Some(Key::Left),
        KeyCode::Right => Some(Key::Right),
        KeyCode::F1 => Some(Key::F(1)),
        KeyCode::F2 => Some(Key::F(2)),
        KeyCode::F3 => Some(Key::F(3)),
        KeyCode::F4 => Some(Key::F(4)),
        KeyCode::F5 => Some(Key::F(5)),
        KeyCode::F6 => Some(Key::F(6)),
        KeyCode::F7 => Some(Key::F(7)),
        KeyCode::F8 => Some(Key::F(8)),
        KeyCode::F9 => Some(Key::F(9)),
        KeyCode::F10 => Some(Key::F(10)),
        KeyCode::F11 => Some(Key::F(11)),
        KeyCode::F12 => Some(Key::F(12)),
        // aurea doesn't say which side; kitty reports left
        KeyCode::Shift => Some(Key::Modifier(ModifierKey::LeftShift)),
        KeyCode::Control => Some(Key::Modifier(ModifierKey::LeftCtrl)),
        KeyCode::Alt => Some(Key::Modifier(ModifierKey::LeftAlt)),
        KeyCode::Meta => Some(Key::Modifier(ModifierKey::LeftSuper)),
        _ => None,
    }
}

fn resolve(color: TermColor, default: Color) -> Color {
    match color {
        TermColor::Default => default,
        TermColor::Indexed(i @ 0..=15) => ANSI[usize::from(i)],
        TermColor::Indexed(i @ 16..=231) => {
            let i = i - 16;
            let scale = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            Color::rgb(scale(i / 36), scale((i % 36) / 6), scale(i % 6))
        }
        TermColor::Indexed(i) => {
            let v = 8 + (i - 232) * 10;
            Color::rgb(v, v, v)
        }
        TermColor::Rgb(r, g, b) => Color::rgb(r, g, b),
    }
}

/// a cell's look, for grouping cells into runs.
fn look(cell: &Cell) -> (TermColor, TermColor, bool) {
    (cell.fg, cell.bg, cell.attrs.contains(Attrs::INVERSE))
}

fn push_text(cell: &Cell, out: &mut String) {
    match &cell.kind {
        CellKind::Empty => out.push(' '),
        CellKind::Char(c) => out.push(*c),
        CellKind::Cluster(s) => out.push_str(s),
        CellKind::Continuation => {}
    }
}

/// one line: runs of narrow cells as text, wide cells one by one at their
/// column so a font's own width can't push the grid out of line.
fn draw_row(
    ui: &mut Ui<'_, Id>,
    line: &[Cell],
    (x0, y): (f32, f32),
    (cell, line_h): (f32, f32),
    font: &Font,
) -> AureaResult<()> {
    let palette = ui.theme.palette;
    let mut col = 0;
    while col < line.len() {
        let first = &line[col];
        let wide = first.width > 1;
        let end = if wide {
            (col + 1..line.len())
                .find(|&i| !matches!(line[i].kind, CellKind::Continuation))
                .unwrap_or(line.len())
        } else {
            (col + 1..line.len())
                .find(|&i| line[i].width != 1 || look(&line[i]) != look(first))
                .unwrap_or(line.len())
        };
        let (fg, bg, inverse) = look(first);
        let (mut fg, mut bg) = (resolve(fg, palette.text), resolve(bg, palette.background));
        if inverse {
            std::mem::swap(&mut fg, &mut bg);
        }
        let at = Rect::new(x0 + col as f32 * cell, y, (end - col) as f32 * cell, line_h);
        if first.bg != TermColor::Default || inverse {
            ui.fill(at, bg)?;
        }
        let mut text = String::new();
        for c in &line[col..end] {
            push_text(c, &mut text);
        }
        if !text.trim().is_empty() {
            ui.text(&text, at, font, fg, Align::Start)?;
        }
        col = end.max(col + 1);
    }
    Ok(())
}

/// draws the panel. true when it has the keyboard.
pub fn show(
    ui: &mut Ui<'_, Id>,
    shell: &mut Shell,
    rect: Rect,
    texts: &Texts,
    size: f32,
) -> AureaResult<bool> {
    let palette = ui.theme.palette;
    let font = Font::new(MONO, size);
    let line_h = (size * 1.38).round();
    let hint = |ui: &mut Ui<'_, Id>, text: &str| {
        let small = ui.theme.font(13.0);
        ui.text(text, rect, &small, palette.dim, Align::Center)
    };
    match &shell.state {
        // the panel keeps the keyboard while the shell starts
        State::NotStarted | State::Starting => {
            let focused = ui
                .interact(Id::Terminal, 1, rect, Sense::Click, true)
                .focused;
            if focused {
                // typing ahead goes through the input method too
                ui.set_ime_area(Rect::new(rect.x + PAD, rect.y + PAD, 8.0, line_h));
            }
            hint(ui, texts.tr("Starting shell…"))?;
            return Ok(focused);
        }
        State::Failed(why) => {
            hint(ui, &format!("{}: {why}", texts.tr("Shell failed to start")))?;
            return Ok(false);
        }
        State::Running | State::Ended => {}
    }
    let Some(term) = &shell.term else {
        return Ok(false);
    };
    if !term.is_running() || term.is_closed() {
        shell.state = State::Ended;
    }
    let cell = ui.text_width("M", &font).max(1.0);
    let cols = ((rect.width - BAR - 2.0 * PAD) / cell).floor().max(10.0) as u16;
    let rows = ((rect.height - 2.0 * PAD) / line_h).floor().max(2.0) as u16;
    if shell.size != (cols, rows) {
        shell.size = (cols, rows);
        let _ = term.resize(cols, rows);
    }
    let ended = shell.state == State::Ended;
    // only the lines in sight are copied out, never the whole scrollback
    let head = term.window(0, 0);
    let total = head.lines;
    let height = (total + usize::from(ended)) as f32 * line_h + 2.0 * PAD;
    // scrolled back while old lines fall off the top: every line moved up
    // that much, so the view moves with them, at once, not eased
    let gone = head.dropped.saturating_sub(shell.dropped);
    shell.dropped = head.dropped;
    let shifted = !shell.follow && gone > 0;
    if shifted {
        shell.scroll = (shell.scroll - gone as f32 * line_h).max(0.0);
    }
    if shell.follow {
        shell.scroll = (height - rect.height).max(0.0);
    }
    let mut style = ScrollStyle::new(ui.theme);
    style.smooth = !shifted;
    let mut focused = false;
    ScrollArea::new(&mut shell.scroll, height)
        .style(style)
        .show(ui, Id::Terminal, rect, |ui, content, seen| {
            let hit = Rect::new(seen.x, seen.y, (seen.width - BAR).max(0.0), seen.height);
            focused = ui
                .interact(Id::Terminal, 1, hit, Sense::Click, true)
                .focused;
            let first = ((seen.y - content.y - PAD) / line_h).floor().max(0.0) as usize;
            let count = (seen.height / line_h).ceil() as usize + 1;
            let x0 = content.x + PAD;
            let window = term.window(first, count);
            for (i, line) in window.rows.iter().enumerate() {
                let y = content.y + PAD + (first + i) as f32 * line_h;
                draw_row(ui, line, (x0, y), (cell, line_h), &font)?;
            }
            if ended {
                let y = content.y + PAD + window.lines as f32 * line_h;
                let row = Rect::new(x0, y, content.width, line_h);
                let small = ui.theme.font(12.0);
                ui.text(
                    texts.tr("Shell exited. Press Enter to start a new one."),
                    row,
                    &small,
                    palette.dim,
                    Align::Start,
                )?;
            } else if focused {
                let (line, col) = window.cursor;
                let col = col.min(usize::from(cols).saturating_sub(1));
                let at = Rect::new(
                    x0 + col as f32 * cell,
                    content.y + PAD + line as f32 * line_h,
                    cell,
                    line_h,
                );
                // macos types text only through the input method, which
                // stays shut without an area; it also places korean
                // composing at the cursor
                ui.set_ime_area(at);
                if window.cursor_visible {
                    ui.fill(at, palette.text.with_alpha(120))?;
                }
            }
            Ok(())
        })?;
    // scrolled back to the bottom: follow again
    shell.follow = shell.scroll + rect.height >= height - line_h;
    Ok(focused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanta::keys::{DISAMBIGUATE, EVENT_TYPES};

    #[cfg(unix)]
    #[test]
    fn a_shell_without_a_locale_gets_utf8_and_a_set_one_is_kept() {
        let none = |_: &str| None;
        let added = utf8_locale(none);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].0, "LANG");
        assert!(added[0].1.to_string_lossy().ends_with("UTF-8"));
        let korean = |name: &str| (name == "LC_ALL").then(|| "ko_KR.UTF-8".into());
        assert!(utf8_locale(korean).is_empty(), "the user's locale wins");
        let empty = |name: &str| (name == "LANG").then(std::ffi::OsString::new);
        assert_eq!(utf8_locale(empty).len(), 1, "an empty LANG counts as none");
        assert_eq!(local_shell_args(), ["-l"]);
    }

    #[test]
    fn hosts_are_names_never_options() {
        for ok in ["box", "eira@box.local", "10.0.0.2", "[::1]", "a_b-c"] {
            assert!(host_ok(ok), "{ok}");
        }
        for bad in [
            "",
            "-oProxyCommand=x",
            "a b",
            "a;b",
            "a$(x)",
            "a
b",
            "ü",
        ] {
            assert!(!host_ok(bad), "{bad}");
        }
    }

    #[test]
    fn shells_add_pick_and_close() {
        let mut s = Shells::default();
        assert_eq!((s.len(), s.current_id()), (1, 0));
        assert_eq!(s.add(), Some(1));
        assert_eq!(s.add(), Some(2));
        assert_eq!(s.current_id(), 2);
        s.pick(0);
        assert_eq!(s.current_id(), 0);
        assert!(s.close(0).is_some());
        assert_eq!(s.current_id(), 1, "the next one comes to the front");
        s.pick(1);
        assert!(s.close(1).is_some());
        assert_eq!(s.current_id(), 1);
        assert!(s.close(0).is_some());
        assert_eq!(s.len(), 1, "never none");
        assert_ne!(s.current_id(), 1);
        assert!(s.close(5).is_none());
        for _ in 0..40 {
            s.add();
        }
        assert_eq!(s.len(), MAX_SHELLS);
        assert!(s.get_mut(9999).is_none());
    }

    /// what the shell gets for a key, under `modes`; empty when none.
    fn sent(key: KeyCode, mods: Modifiers, modes: KeyModes) -> String {
        match key_event(key, mods, true) {
            Some(event) => String::from_utf8(encode(&event, modes)).expect("ascii"),
            None => String::new(),
        }
    }

    #[test]
    fn keys_turn_into_xterm_bytes() {
        let none = Modifiers::default();
        let ctrl = Modifiers { ctrl: true, ..none };
        let alt = Modifiers { alt: true, ..none };
        let shift = Modifiers {
            shift: true,
            ..none
        };
        let legacy = KeyModes::default();
        let sent = |k, m| sent(k, m, legacy);
        assert_eq!(sent(KeyCode::Enter, none), "\r");
        assert_eq!(sent(KeyCode::Up, none), "\x1b[A");
        assert_eq!(sent(KeyCode::C, ctrl), "\x03");
        assert_eq!(sent(KeyCode::A, none), "", "letters come as text");
        assert_eq!(sent(KeyCode::B, alt), "\x1bb");
        assert_eq!(sent(KeyCode::Backspace, alt), "\x1b\x7f");
        assert_eq!(sent(KeyCode::Left, ctrl), "\x1b[1;5D");
        assert_eq!(sent(KeyCode::Tab, shift), "\x1b[Z");
        assert_eq!(sent(KeyCode::Backspace, ctrl), "\x08");
        assert_eq!(sent(KeyCode::Delete, ctrl), "\x1b[3;5~");
        assert_eq!(sent(KeyCode::F1, none), "\x1bOP");
        assert_eq!(sent(KeyCode::F12, shift), "\x1b[24;2~");
        assert_eq!(sent(KeyCode::Space, ctrl), "\0");
        assert_eq!(sent(KeyCode::Insert, none), "\x1b[2~");
    }

    #[test]
    fn app_cursor_keys_use_esc_o() {
        let none = Modifiers::default();
        let ctrl = Modifiers { ctrl: true, ..none };
        let app = KeyModes {
            app_cursor: true,
            ..KeyModes::default()
        };
        assert_eq!(sent(KeyCode::Up, none, app), "\x1bOA");
        assert_eq!(
            sent(KeyCode::Up, ctrl, app),
            "\x1b[1;5A",
            "modified arrows keep the CSI form"
        );
    }

    #[test]
    fn kitty_apps_get_escape_as_a_csi_u() {
        let kitty = KeyModes {
            kitty: DISAMBIGUATE,
            ..KeyModes::default()
        };
        let none = Modifiers::default();
        assert_eq!(sent(KeyCode::Escape, none, kitty), "\x1b[27u");
        // a plain enter still types `reset` after an app died mid mode
        assert_eq!(sent(KeyCode::Enter, none, kitty), "\r");
    }

    #[test]
    fn releases_go_only_to_apps_that_asked() {
        let none = Modifiers::default();
        let up = key_event(KeyCode::Escape, none, false).expect("event");
        assert!(encode(&up, KeyModes::default()).is_empty());
        let types = KeyModes {
            kitty: DISAMBIGUATE | EVENT_TYPES,
            ..KeyModes::default()
        };
        assert_eq!(encode(&up, types), b"\x1b[27;1:3u");
    }

    #[test]
    fn typed_text_and_meta_keys_stay_out_of_key_events() {
        let none = Modifiers::default();
        assert!(key_event(KeyCode::A, none, true).is_none());
        assert!(key_event(KeyCode::Space, none, true).is_none());
        let meta = Modifiers { meta: true, ..none };
        let mut shell = Shell::default();
        assert!(
            !shell.key(KeyCode::C, meta, true),
            "meta stays with the app"
        );
        assert!(shell.early.is_empty());
    }

    #[test]
    fn typed_text_drops_control_characters() {
        let mut shell = Shell::default();
        assert!(shell.type_text("ls\u{3}"));
        assert_eq!(shell.early, "ls");
        assert!(!shell.type_text("\u{3}"));
    }

    #[test]
    fn keys_before_start_are_queued_as_bytes() {
        let mut shell = Shell::default();
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        assert!(shell.key(KeyCode::Enter, Modifiers::default(), true));
        assert!(shell.key(KeyCode::C, ctrl, true));
        assert_eq!(shell.early, "\r\x03");
    }

    #[test]
    fn colours_resolve() {
        let d = Color::rgb(1, 2, 3);
        assert_eq!(resolve(TermColor::Default, d), d);
        assert_eq!(resolve(TermColor::Indexed(1), d), ANSI[1]);
        assert_eq!(resolve(TermColor::Indexed(16), d), Color::rgb(0, 0, 0));
        assert_eq!(
            resolve(TermColor::Indexed(231), d),
            Color::rgb(255, 255, 255)
        );
        assert_eq!(
            resolve(TermColor::Indexed(255), d),
            Color::rgb(238, 238, 238)
        );
    }
}
