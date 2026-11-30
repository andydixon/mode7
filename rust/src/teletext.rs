//! MODE 7-ish 40x25 terminal: screen buffer, colour control codes, typewriter output and key input.

use crossterm::cursor::{self, SetCursorStyle};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor};
use crossterm::{execute, queue, terminal};
use std::io::{stdout, Stdout, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const COLS: usize = 40;
pub const ROWS: usize = 25;
const DEFAULT_FG: Color = Color::White;
const FAST_FORWARD_MS: u64 = 1200;
const GARBLE: [char; 5] = ['░', '▒', '▓', '·', '•'];

// Control codes 1..=10 embedded in strings, as in the JS engine.
pub const CC_BLACK: char = '\u{1}';
pub const CC_RED: char = '\u{2}';
pub const CC_GREEN: char = '\u{3}';
pub const CC_YELLOW: char = '\u{4}';
pub const CC_BLUE: char = '\u{5}';
pub const CC_MAGENTA: char = '\u{6}';
pub const CC_CYAN: char = '\u{7}';
pub const CC_WHITE: char = '\u{8}';
pub const CC_FLASH: char = '\u{9}';
pub const CC_STEADY: char = '\u{a}';

fn is_cc(c: char) -> bool {
    (CC_BLACK..=CC_STEADY).contains(&c)
}

#[derive(Clone, Copy, PartialEq)]
struct Cell {
    ch: char,
    fg: Color,
    flash: bool,
}

const BLANK: Cell = Cell { ch: ' ', fg: DEFAULT_FG, flash: false };

#[derive(Clone, Copy)]
pub struct Area {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Area {
    fn contains(&self, x: usize, y: usize) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    // Story data supplies these numbers, so keep them on screen.
    fn clamped(self) -> Area {
        let x = self.x.min(COLS - 1);
        let y = self.y.min(ROWS - 1);
        Area { x, y, w: self.w.clamp(1, COLS - x), h: self.h.clamp(1, ROWS - y) }
    }
}

enum Key {
    Enter,
    Backspace,
    Char(char),
    Resize,
}

/// Tiny xorshift PRNG; only drives cosmetic glitches.
pub struct Rng(u64);

impl Rng {
    fn new() -> Self {
        let seed = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
        Rng(seed | 1)
    }
    /// Uniform in [0, 1).
    pub fn f(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.f() * n as f64) as usize
    }
    pub fn pick<'a>(&mut self, items: &'a [String]) -> &'a str {
        if items.is_empty() { "" } else { &items[self.below(items.len())] }
    }
}

/// Subtle one-character corruption: case flip, ASCII nudge, or a rare noise glyph.
pub fn corrupt_char(ch: char, rng: &mut Rng) -> char {
    if !(' '..='~').contains(&ch) {
        return ch;
    }
    let r = rng.f();
    if ch.is_ascii_alphabetic() && r < 0.55 {
        return if ch.is_ascii_lowercase() { ch.to_ascii_uppercase() } else { ch.to_ascii_lowercase() };
    }
    if r < 0.86 {
        let n = if rng.f() < 0.5 { ch as u8 - 1 } else { ch as u8 + 1 };
        return if (b' '..=b'~').contains(&n) { n as char } else { ch };
    }
    GARBLE[rng.below(GARBLE.len())]
}

pub fn restore() {
    let _ = execute!(
        stdout(),
        SetAttribute(Attribute::Reset),
        ResetColor,
        SetCursorStyle::DefaultUserShape,
        cursor::Show,
        terminal::LeaveAlternateScreen
    );
    let _ = terminal::disable_raw_mode();
}

pub struct Term {
    buf: [[Cell; COLS]; ROWS],
    cx: usize,
    cy: usize,
    area: Area,
    base: Area,
    fg: Color,
    flash: bool,
    busy: bool,
    pressure: f64,
    last_flicker: Instant,
    epoch: Instant,
    ff_until: Arc<AtomicU64>, // ms since epoch; Enter sets it to fast-forward typing
    rx: Receiver<Key>,
    out: Stdout,
    ox: u16,
    oy: u16,
    pub rng: Rng,
}

impl Term {
    pub fn new() -> std::io::Result<Term> {
        terminal::enable_raw_mode()?;
        execute!(stdout(), terminal::EnterAlternateScreen)?;

        let epoch = Instant::now();
        let ff_until = Arc::new(AtomicU64::new(0));
        let (tx, rx) = sync_channel(64); // bounded so key repeat cannot grow memory
        let ff = ff_until.clone();
        thread::spawn(move || loop {
            let key = match event::read() {
                Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => match k.code {
                    KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        restore();
                        std::process::exit(130);
                    }
                    KeyCode::Esc => {
                        restore();
                        std::process::exit(0);
                    }
                    KeyCode::Enter => {
                        ff.store(epoch.elapsed().as_millis() as u64 + FAST_FORWARD_MS, Ordering::Relaxed);
                        Key::Enter
                    }
                    KeyCode::Backspace => Key::Backspace,
                    KeyCode::Char(c) => Key::Char(c),
                    _ => continue,
                },
                Ok(Event::Resize(..)) => Key::Resize,
                Ok(_) => continue,
                Err(_) => return, // dropping tx makes the reader quit
            };
            let _ = tx.try_send(key); // shortcut: drops newest key when 64 are queued (JS drops oldest)
        });

        let area = Area { x: 1, y: 4, w: 38, h: 16 };
        let mut t = Term {
            buf: [[BLANK; COLS]; ROWS],
            cx: 0,
            cy: 0,
            area,
            base: area,
            fg: DEFAULT_FG,
            flash: false,
            busy: false,
            pressure: 0.0,
            last_flicker: epoch,
            epoch,
            ff_until,
            rx,
            out: stdout(),
            ox: 0,
            oy: 0,
            rng: Rng::new(),
        };
        t.relayout();
        Ok(t)
    }

    // ---- rendering ----

    fn relayout(&mut self) {
        let (w, h) = terminal::size().unwrap_or((COLS as u16, ROWS as u16));
        self.ox = w.saturating_sub(COLS as u16) / 2;
        self.oy = h.saturating_sub(ROWS as u16) / 2;
        let _ = queue!(self.out, SetBackgroundColor(Color::Black), terminal::Clear(terminal::ClearType::All));
        for y in 0..ROWS {
            for x in 0..COLS {
                self.draw_cell(x, y);
            }
        }
        self.present();
    }

    fn draw_cell(&mut self, x: usize, y: usize) {
        let c = self.buf[y][x];
        let blink = if c.flash { Attribute::SlowBlink } else { Attribute::NoBlink };
        let _ = queue!(
            self.out,
            cursor::MoveTo(self.ox + x as u16, self.oy + y as u16),
            SetBackgroundColor(Color::Black),
            SetForegroundColor(c.fg),
            SetAttribute(blink),
            Print(c.ch)
        );
    }

    fn set(&mut self, x: usize, y: usize, cell: Cell) {
        if x < COLS && y < ROWS {
            self.buf[y][x] = cell;
            self.draw_cell(x, y);
        }
    }

    fn present(&mut self) {
        // Thin bar while "working", solid block while waiting for the reader.
        let style = if self.busy { SetCursorStyle::BlinkingBar } else { SetCursorStyle::SteadyBlock };
        let x = self.ox + self.cx.min(COLS - 1) as u16;
        let y = self.oy + self.cy.min(ROWS - 1) as u16;
        let _ = queue!(self.out, cursor::MoveTo(x, y), style, cursor::Show);
        let _ = self.out.flush();
    }

    fn fill(&mut self, a: Area) {
        for y in a.y..a.y + a.h {
            for x in a.x..a.x + a.w {
                self.set(x, y, BLANK);
            }
        }
    }

    // ---- screen and area control ----

    pub fn pressure(&self) -> f64 {
        self.pressure
    }

    pub fn set_pressure(&mut self, p: f64) {
        self.pressure = p.clamp(0.0, 1.0);
    }

    pub fn clear_screen(&mut self) {
        self.fill(Area { x: 0, y: 0, w: COLS, h: ROWS });
        self.cx = 0;
        self.cy = 0;
        self.fg = DEFAULT_FG;
        self.flash = false;
        self.present();
    }

    /// Clear only the print area.
    pub fn clear(&mut self) {
        self.fill(self.area);
        self.cx = self.area.x;
        self.cy = self.area.y;
        self.fg = DEFAULT_FG;
        self.flash = false;
        self.present();
    }

    pub fn set_area(&mut self, a: Area) {
        self.clear_screen();
        self.area = a.clamped();
        self.base = self.area;
        self.cx = self.area.x;
        self.cy = self.area.y;
        self.present();
    }

    /// Shrink the print area inward from its base, blanking anything left outside.
    pub fn tighten(&mut self, step: usize) {
        let s = step.min(10);
        let b = self.base;
        let new = Area { x: b.x + s, y: b.y + s, w: b.w.saturating_sub(s * 2).max(10), h: b.h.saturating_sub(s * 2).max(6) }.clamped();
        let old = self.area;
        for y in old.y..old.y + old.h {
            for x in old.x..old.x + old.w {
                if !new.contains(x, y) {
                    self.set(x, y, BLANK);
                }
            }
        }
        self.area = new;
        self.cx = new.x;
        self.cy = new.y;
        self.present();
    }

    fn apply_cc(&mut self, c: char) -> bool {
        self.fg = match c {
            CC_BLACK => Color::Black,
            CC_RED => Color::Red,
            CC_GREEN => Color::Green,
            CC_YELLOW => Color::Yellow,
            CC_BLUE => Color::Blue,
            CC_MAGENTA => Color::Magenta,
            CC_CYAN => Color::Cyan,
            CC_WHITE => Color::White,
            CC_FLASH => {
                self.flash = true;
                return true;
            }
            CC_STEADY => {
                self.flash = false;
                return true;
            }
            _ => return false,
        };
        true
    }

    /// Print at fixed coordinates, no wrapping inside the area.
    pub fn print_at(&mut self, x: usize, y: usize, text: &str) {
        let (mut x, mut y) = (x, y);
        for ch in text.chars() {
            if self.apply_cc(ch) {
                continue;
            }
            self.set(x, y, Cell { ch, fg: self.fg, flash: self.flash });
            x += 1;
            if x >= COLS {
                x = 0;
                y += 1;
                if y >= ROWS {
                    break;
                }
            }
        }
        self.present();
    }

    fn scroll_area(&mut self) {
        let a = self.area;
        for y in a.y..a.y + a.h - 1 {
            for x in a.x..a.x + a.w {
                let below = self.buf[y + 1][x];
                self.set(x, y, below);
            }
        }
        for x in a.x..a.x + a.w {
            self.set(x, a.y + a.h - 1, BLANK);
        }
    }

    fn newline(&mut self) {
        self.cx = self.area.x;
        self.cy += 1;
        let max_y = self.area.y + self.area.h - 1;
        if self.cy > max_y {
            self.scroll_area();
            self.cy = max_y;
        }
    }

    fn put_char(&mut self, ch: char) {
        if self.cx >= self.area.x + self.area.w {
            self.newline();
        }
        if self.cy > self.area.y + self.area.h - 1 {
            self.scroll_area();
            self.cy = self.area.y + self.area.h - 1;
        }
        self.set(self.cx, self.cy, Cell { ch, fg: self.fg, flash: self.flash });
        self.cx += 1;
    }

    fn fast_forward(&self) -> bool {
        self.ff_until.load(Ordering::Relaxed) > self.epoch.elapsed().as_millis() as u64
    }

    fn should_flicker(&mut self) -> bool {
        let p = self.pressure;
        let rate = 0.00055 + 0.006 * p * p * (3.0 - 2.0 * p);
        let min_gap = Duration::from_millis(140 - (p * 70.0) as u64);
        self.last_flicker.elapsed() >= min_gap && self.rng.f() < rate
    }

    fn flicker(&mut self, x: usize, y: usize) {
        let cell = self.buf[y][x];
        let ch = corrupt_char(cell.ch, &mut self.rng);
        if ch == cell.ch {
            return;
        }
        self.set(x, y, Cell { ch, ..cell });
        self.present();
        thread::sleep(Duration::from_millis(16 + self.rng.below(34) as u64));
        self.set(x, y, cell);
        self.present();
        self.last_flicker = Instant::now();
    }

    /// Print a wrapped line with typewriter pacing. Enter fast-forwards.
    pub fn line(&mut self, text: &str) {
        self.busy = true;
        let chars: Vec<char> = text.chars().collect();
        for line in wrap(&chars, self.area.w) {
            if self.cx != self.area.x {
                self.newline();
            }
            for ch in line {
                if self.apply_cc(ch) {
                    continue;
                }
                self.put_char(ch);
                self.present();
                if self.pressure > 0.0 && self.should_flicker() {
                    let fx = self.cx - 1;
                    if self.area.contains(fx, self.cy) {
                        self.flicker(fx, self.cy);
                    }
                }
                if self.fast_forward() {
                    continue;
                }
                if ch == '.' {
                    thread::sleep(Duration::from_millis(250 + self.rng.below(180) as u64));
                    self.put_char(' '); // the old teletext rhythm
                } else {
                    thread::sleep(Duration::from_millis(7 + self.rng.below(16) as u64));
                }
            }
            self.newline();
        }
        self.busy = false;
        self.present();
    }

    pub fn beep(&mut self) {
        let _ = queue!(self.out, Print('\u{7}'));
        let _ = self.out.flush();
    }

    // ---- input ----

    fn next_key(&mut self, timeout: Option<Duration>) -> Option<Key> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let got = match deadline {
                None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(d) => self.rx.recv_timeout(d.saturating_duration_since(Instant::now())),
            };
            match got {
                Ok(Key::Resize) => self.relayout(),
                Ok(k) => return Some(k),
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => {
                    restore();
                    eprintln!("input closed");
                    std::process::exit(1);
                }
            }
        }
    }

    fn flush_keys(&mut self) {
        while let Ok(k) = self.rx.try_recv() {
            if matches!(k, Key::Resize) {
                self.relayout();
            }
        }
    }

    pub fn wait_enter(&mut self) {
        while !matches!(self.next_key(None), Some(Key::Enter)) {}
    }

    /// Wait for Enter or until `ms` elapses. Returns true on Enter.
    pub fn wait_enter_or_timeout(&mut self, ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            if matches!(self.next_key(Some(left)), Some(Key::Enter)) {
                return true;
            }
        }
    }

    /// Free-text input of printable ASCII, up to `max_len` characters.
    pub fn read_text(&mut self, max_len: usize) -> String {
        self.busy = false;
        self.flush_keys(); // drop "typing early" so it doesn't spill into the field
        let (sx, sy) = (self.cx, self.cy);
        let blank = Cell { ch: ' ', fg: self.fg, flash: false };
        for i in 0..max_len {
            self.set(sx + i, sy, blank);
        }
        let mut s = String::new();
        self.present();
        loop {
            match self.next_key(None) {
                Some(Key::Enter) => break,
                Some(Key::Backspace) => {
                    if s.pop().is_some() {
                        self.set(sx + s.len(), sy, blank);
                    } else {
                        self.beep();
                    }
                }
                Some(Key::Char(c)) if (' '..='~').contains(&c) && s.len() < max_len => {
                    self.set(sx + s.len(), sy, Cell { ch: c, ..blank });
                    s.push(c);
                }
                Some(Key::Char(_)) => self.beep(),
                _ => {}
            }
            self.cx = sx + s.len();
            self.cy = sy;
            self.present();
        }
        self.newline();
        self.present();
        s
    }

    /// Single-key Y/N. Returns true for Y.
    pub fn yes_no(&mut self) -> bool {
        self.busy = false;
        self.flush_keys();
        let (fx, fy) = (self.cx, self.cy);
        for i in 0..3 {
            self.set(fx + i, fy, Cell { ch: ' ', fg: self.fg, flash: false });
        }
        self.present();
        loop {
            match self.next_key(None) {
                Some(Key::Char(c)) if matches!(c, 'y' | 'Y' | 'n' | 'N') => {
                    let up = c.to_ascii_uppercase();
                    self.set(fx, fy, Cell { ch: up, fg: self.fg, flash: false });
                    self.cx = fx + 1;
                    self.newline();
                    self.present();
                    return up == 'Y';
                }
                Some(_) => self.beep(),
                None => {}
            }
        }
    }
}

/// Word-wrap to `max` visible columns; control codes take no width.
fn wrap(chars: &[char], max: usize) -> Vec<Vec<char>> {
    let visible = |v: &[char]| v.iter().filter(|c| !is_cc(**c)).count();
    let mut lines = Vec::new();
    let mut cur: Vec<char> = Vec::new();
    for &c in chars {
        cur.push(c);
        if visible(&cur) <= max {
            continue;
        }
        if let Some(i) = cur.iter().rposition(|&c| c == ' ') {
            let tail = cur.split_off(i + 1);
            cur.pop(); // the space we broke on
            lines.push(std::mem::replace(&mut cur, tail));
        } else {
            let mut w = 0;
            let cut = cur.iter().position(|&c| {
                if !is_cc(c) {
                    w += 1;
                }
                w >= max
            });
            let mut tail = cur.split_off(cut.map_or(cur.len(), |i| i + 1));
            let lead = tail.iter().take_while(|&&c| c == ' ').count();
            tail.drain(..lead);
            lines.push(std::mem::replace(&mut cur, tail));
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(lines: Vec<Vec<char>>) -> Vec<String> {
        lines.into_iter().map(|l| l.into_iter().collect()).collect()
    }

    #[test]
    fn wraps_on_spaces_and_ignores_control_codes() {
        let text: Vec<char> = format!("{CC_RED}hello there {CC_CYAN}world").chars().collect();
        assert_eq!(s(wrap(&text, 11)), vec![format!("{CC_RED}hello there"), format!("{CC_CYAN}world")]);
    }

    #[test]
    fn hard_splits_long_words() {
        let text: Vec<char> = "abcdefgh".chars().collect();
        assert_eq!(s(wrap(&text, 3)), vec!["abc", "def", "gh"]);
    }

    #[test]
    fn area_is_clamped_to_screen() {
        let a = Area { x: 50, y: 30, w: 100, h: 100 }.clamped();
        assert!(a.x + a.w <= COLS && a.y + a.h <= ROWS && a.w >= 1 && a.h >= 1);
    }
}
