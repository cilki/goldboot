//! The debug shell: a shell on a pseudoterminal, emulated by
//! `alacritty_terminal` and drawn into an image the UI shows.

use alacritty_terminal::{
    event::{Event, EventListener, WindowSize},
    event_loop::{EventLoop, EventLoopSender, Msg},
    grid::{Dimensions, Scroll},
    sync::FairMutex,
    term::{Config, Term, TermMode, cell::Flags},
    tty,
    vte::ansi::{Color, CursorShape, NamedColor, Rgb},
};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Arc, Mutex},
};

const FONT: &[u8] = include_bytes!("../../ui/fonts/DejaVuSansMono.ttf");

/// Font size in logical pixels
const FONT_SIZE: f32 = 15.0;

const FOREGROUND: Rgb = Rgb {
    r: 0xd4,
    g: 0xd4,
    b: 0xd4,
};
const BACKGROUND: Rgb = Rgb {
    r: 0x1e,
    g: 0x1e,
    b: 0x1e,
};
const CURSOR: Rgb = Rgb {
    r: 0xc8,
    g: 0xab,
    b: 0x37,
};

/// What the terminal tells the UI, from the thread running the shell.
pub enum Notice {
    /// There is something new to draw
    Wakeup,
    /// The shell exited
    Exit,
}

#[derive(Clone)]
struct Listener {
    notify: Arc<dyn Fn(Notice) + Send + Sync>,
    /// Where replies to the shell's queries go, once the PTY is running
    pty: Arc<Mutex<Option<EventLoopSender>>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::Wakeup => (self.notify)(Notice::Wakeup),
            Event::Exit => (self.notify)(Notice::Exit),
            Event::PtyWrite(text) => {
                if let Some(pty) = self.pty.lock().unwrap().as_ref() {
                    let _ = pty.send(Msg::Input(Cow::Owned(text.into_bytes())));
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Size {
    columns: usize,
    lines: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// A monospace font rasterized at one size, glyph by glyph.
struct Glyphs {
    font: fontdue::Font,
    px: f32,
    cell_width: u32,
    cell_height: u32,
    ascent: f32,
    cache: HashMap<char, (fontdue::Metrics, Vec<u8>)>,
}

impl Glyphs {
    fn new(scale: f32) -> Self {
        let font = fontdue::Font::from_bytes(FONT, fontdue::FontSettings::default())
            .expect("the terminal font is valid");
        let px = (FONT_SIZE * scale).round();
        let line = font
            .horizontal_line_metrics(px)
            .expect("the terminal font has horizontal metrics");
        let cell_width = font.metrics('M', px).advance_width.ceil() as u32;
        let cell_height = (line.ascent - line.descent + line.line_gap).ceil() as u32;
        Self {
            font,
            px,
            cell_width: cell_width.max(1),
            cell_height: cell_height.max(1),
            ascent: line.ascent,
            cache: HashMap::new(),
        }
    }

    fn get(&mut self, c: char) -> &(fontdue::Metrics, Vec<u8>) {
        let (font, px) = (&self.font, self.px);
        self.cache.entry(c).or_insert_with(|| font.rasterize(c, px))
    }
}

pub struct Terminal {
    term: Arc<FairMutex<Term<Listener>>>,
    pty: EventLoopSender,
    glyphs: Glyphs,
    size: Size,
    /// Size of the image, in physical pixels
    width: u32,
    height: u32,
}

impl Terminal {
    /// Start a shell. `notify` is called from the thread running it.
    pub fn spawn(
        scale: f32,
        notify: impl Fn(Notice) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| std::path::Path::new(s).exists())
            .or_else(|| {
                ["/bin/sh", "/bin/bash", "/bin/busybox"]
                    .iter()
                    .find(|p| std::path::Path::new(p).exists())
                    .map(|s| s.to_string())
            })
            .ok_or_else(|| anyhow::anyhow!("no shell at /bin/sh, /bin/bash, or /bin/busybox"))?;
        let args = if shell.ends_with("busybox") {
            vec!["sh".to_string()]
        } else {
            Vec::new()
        };

        let glyphs = Glyphs::new(scale);
        let size = Size {
            columns: 80,
            lines: 24,
        };
        let listener = Listener {
            notify: Arc::new(notify),
            pty: Arc::new(Mutex::new(None)),
        };
        let term = Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &size,
            listener.clone(),
        )));

        let options = tty::Options {
            shell: Some(tty::Shell::new(shell, args)),
            env: HashMap::from([
                ("TERM".to_string(), "xterm-256color".to_string()),
                ("COLORTERM".to_string(), "truecolor".to_string()),
            ]),
            ..Default::default()
        };
        let pty = tty::new(&options, window_size(size, &glyphs), 0)?;
        let event_loop = EventLoop::new(term.clone(), listener.clone(), pty, false, false)?;
        let sender = event_loop.channel();
        *listener.pty.lock().unwrap() = Some(event_loop.channel());
        event_loop.spawn();

        Ok(Self {
            term,
            pty: sender,
            glyphs,
            size,
            width: 0,
            height: 0,
        })
    }

    /// Fit the terminal to an area of the given size in physical pixels.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        let size = Size {
            columns: (width / self.glyphs.cell_width).max(2) as usize,
            lines: (height / self.glyphs.cell_height).max(1) as usize,
        };
        if size != self.size {
            self.size = size;
            self.term.lock().resize(size);
            let _ = self.pty.send(Msg::Resize(window_size(size, &self.glyphs)));
        }
    }

    fn write(&self, bytes: Vec<u8>) {
        let _ = self.pty.send(Msg::Input(Cow::Owned(bytes)));
    }

    /// Type a key. Returns whether the terminal used it.
    pub fn key(&self, text: &str, control: bool, alt: bool, shift: bool) -> bool {
        if shift {
            let scroll = match text {
                "\u{f72c}" => Some(Scroll::PageUp),
                "\u{f72d}" => Some(Scroll::PageDown),
                _ => None,
            };
            if let Some(scroll) = scroll {
                self.term.lock().scroll_display(scroll);
                return true;
            }
        }
        let app_cursor = self.term.lock().mode().contains(TermMode::APP_CURSOR);
        match key_bytes(text, control, alt, app_cursor) {
            Some(bytes) => {
                self.term.lock().scroll_display(Scroll::Bottom);
                self.write(bytes);
                true
            }
            None => false,
        }
    }

    /// Scroll back through the output by a number of lines (up is positive).
    pub fn scroll(&self, lines: i32) {
        self.term.lock().scroll_display(Scroll::Delta(lines));
    }

    /// Draw the terminal's screen.
    pub fn render(&mut self) -> SharedPixelBuffer<Rgba8Pixel> {
        let (width, height) = (self.width.max(1), self.height.max(1));
        let mut image = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
        let mut canvas = Canvas {
            pixels: image.make_mut_slice(),
            width,
            height,
        };
        canvas.fill(0, 0, width, height, BACKGROUND);

        let (cell_width, cell_height) = (self.glyphs.cell_width, self.glyphs.cell_height);
        let term = self.term.lock();
        let content = term.renderable_content();
        let lines = self.size.lines as i32;
        for indexed in content.display_iter {
            let line = indexed.point.line.0 + content.display_offset as i32;
            if !(0..lines).contains(&line) {
                continue;
            }
            let cell = &indexed.cell;
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let mut fg = resolve(cell.fg, content.colors, cell.flags, true);
            let mut bg = resolve(cell.bg, content.colors, Flags::empty(), false);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            let cells = if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            let x = indexed.point.column.0 as u32 * cell_width;
            let y = line as u32 * cell_height;
            if bg != BACKGROUND {
                canvas.fill(x, y, cell_width * cells, cell_height, bg);
            }
            if !cell.flags.contains(Flags::HIDDEN) && cell.c != ' ' && cell.c != '\t' {
                canvas.glyph(&mut self.glyphs, cell.c, x, y, fg);
            }
            if cell.flags.intersects(Flags::ALL_UNDERLINES) {
                canvas.fill(x, y + cell_height - 2, cell_width * cells, 1, fg);
            }
        }

        let cursor = content.cursor;
        let line = cursor.point.line.0 + content.display_offset as i32;
        if (0..lines).contains(&line) {
            let x = cursor.point.column.0 as u32 * cell_width;
            let y = line as u32 * cell_height;
            match cursor.shape {
                CursorShape::Hidden => {}
                CursorShape::Beam => canvas.fill(x, y, 2, cell_height, CURSOR),
                CursorShape::Underline => {
                    canvas.fill(x, y + cell_height - 2, cell_width, 2, CURSOR)
                }
                CursorShape::Block | CursorShape::HollowBlock => {
                    canvas.blend(x, y, cell_width, cell_height, CURSOR, 0.6)
                }
            }
        }
        image
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.pty.send(Msg::Shutdown);
    }
}

fn window_size(size: Size, glyphs: &Glyphs) -> WindowSize {
    WindowSize {
        num_lines: size.lines as u16,
        num_cols: size.columns as u16,
        cell_width: glyphs.cell_width as u16,
        cell_height: glyphs.cell_height as u16,
    }
}

struct Canvas<'a> {
    pixels: &'a mut [Rgba8Pixel],
    width: u32,
    height: u32,
}

impl Canvas<'_> {
    fn fill(&mut self, x: u32, y: u32, width: u32, height: u32, color: Rgb) {
        self.blend(x, y, width, height, color, 1.0);
    }

    fn blend(&mut self, x: u32, y: u32, width: u32, height: u32, color: Rgb, alpha: f32) {
        for row in y..(y + height).min(self.height) {
            for column in x..(x + width).min(self.width) {
                self.put(column, row, color, alpha);
            }
        }
    }

    fn put(&mut self, x: u32, y: u32, color: Rgb, alpha: f32) {
        let pixel = &mut self.pixels[(y * self.width + x) as usize];
        let mix = |from: u8, to: u8| (from as f32 + (to as f32 - from as f32) * alpha) as u8;
        *pixel = Rgba8Pixel {
            r: mix(pixel.r, color.r),
            g: mix(pixel.g, color.g),
            b: mix(pixel.b, color.b),
            a: 255,
        };
    }

    fn glyph(&mut self, glyphs: &mut Glyphs, c: char, x: u32, y: u32, color: Rgb) {
        let baseline = y as f32 + glyphs.ascent;
        let (metrics, coverage) = glyphs.get(c);
        let left = x as i32 + metrics.xmin;
        let top = (baseline - metrics.height as f32 - metrics.ymin as f32).round() as i32;
        for row in 0..metrics.height {
            for column in 0..metrics.width {
                let alpha = coverage[row * metrics.width + column];
                let (px, py) = (left + column as i32, top + row as i32);
                if alpha > 0
                    && px >= 0
                    && py >= 0
                    && (px as u32) < self.width
                    && (py as u32) < self.height
                {
                    self.put(px as u32, py as u32, color, alpha as f32 / 255.0);
                }
            }
        }
    }
}

/// The 256 colors of xterm.
fn palette(index: usize) -> Rgb {
    const ANSI: [(u8, u8, u8); 16] = [
        (0x00, 0x00, 0x00),
        (0xcd, 0x31, 0x31),
        (0x0d, 0xbc, 0x79),
        (0xe5, 0xe5, 0x10),
        (0x24, 0x72, 0xc8),
        (0xbc, 0x3f, 0xbc),
        (0x11, 0xa8, 0xcd),
        (0xe5, 0xe5, 0xe5),
        (0x66, 0x66, 0x66),
        (0xf1, 0x4c, 0x4c),
        (0x23, 0xd1, 0x8b),
        (0xf5, 0xf5, 0x43),
        (0x3b, 0x8e, 0xea),
        (0xd6, 0x70, 0xd6),
        (0x29, 0xb8, 0xdb),
        (0xff, 0xff, 0xff),
    ];
    let (r, g, b) = match index {
        0..16 => ANSI[index],
        16..232 => {
            let level = |v: usize| if v == 0 { 0 } else { (55 + v * 40) as u8 };
            let i = index - 16;
            (level(i / 36), level(i / 6 % 6), level(i % 6))
        }
        _ => {
            let gray = (8 + (index.min(255) - 232) * 10) as u8;
            (gray, gray, gray)
        }
    };
    Rgb { r, g, b }
}

fn dim(color: Rgb) -> Rgb {
    Rgb {
        r: (color.r as f32 * 0.66) as u8,
        g: (color.g as f32 * 0.66) as u8,
        b: (color.b as f32 * 0.66) as u8,
    }
}

/// The color a cell is drawn in. Bold text in one of the first eight colors
/// is drawn in its bright variant.
fn resolve(
    color: Color,
    colors: &alacritty_terminal::term::color::Colors,
    flags: Flags,
    foreground: bool,
) -> Rgb {
    let indexed = |index: usize| colors[index].unwrap_or_else(|| palette(index));
    let rgb = match color {
        Color::Spec(rgb) => rgb,
        Color::Indexed(index) => {
            let index = index as usize;
            if foreground && index < 8 && flags.contains(Flags::BOLD) {
                indexed(index + 8)
            } else {
                indexed(index)
            }
        }
        Color::Named(name) => {
            let index = name as usize;
            match name {
                NamedColor::Foreground | NamedColor::BrightForeground => {
                    colors[NamedColor::Foreground].unwrap_or(FOREGROUND)
                }
                NamedColor::Background => colors[NamedColor::Background].unwrap_or(BACKGROUND),
                NamedColor::Cursor => CURSOR,
                NamedColor::DimForeground => {
                    dim(colors[NamedColor::Foreground].unwrap_or(FOREGROUND))
                }
                _ if index < 8 && foreground && flags.contains(Flags::BOLD) => indexed(index + 8),
                _ if index < 16 => indexed(index),
                // The dim colors follow the cursor color, black first
                _ => dim(indexed((index - NamedColor::DimBlack as usize) % 8)),
            }
        }
    };
    if foreground && flags.contains(Flags::DIM) {
        dim(rgb)
    } else {
        rgb
    }
}

/// What to send the shell for a key, given the text Slint reports for it.
fn key_bytes(text: &str, control: bool, alt: bool, app_cursor: bool) -> Option<Vec<u8>> {
    let mut chars = text.chars();
    let first = chars.next()?;
    let single = chars.next().is_none();

    let cursor = |key: u8| {
        if app_cursor {
            vec![0x1b, b'O', key]
        } else {
            vec![0x1b, b'[', key]
        }
    };
    let tilde = |code: &str| format!("\x1b[{code}~").into_bytes();

    let bytes = match (single, first) {
        (true, '\u{0008}') => vec![0x7f],
        (true, '\u{0009}') => vec![b'\t'],
        (true, '\u{0019}') => b"\x1b[Z".to_vec(),
        (true, '\u{000a}') => vec![b'\r'],
        (true, '\u{001b}') => vec![0x1b],
        (true, '\u{007f}') => tilde("3"),
        // Modifiers on their own
        (true, '\u{0010}'..='\u{0018}') => return None,
        (true, '\u{f700}') => cursor(b'A'),
        (true, '\u{f701}') => cursor(b'B'),
        (true, '\u{f702}') => cursor(b'D'),
        (true, '\u{f703}') => cursor(b'C'),
        (true, '\u{f729}') => cursor(b'H'),
        (true, '\u{f72b}') => cursor(b'F'),
        (true, '\u{f727}') => tilde("2"),
        (true, '\u{f72c}') => tilde("5"),
        (true, '\u{f72d}') => tilde("6"),
        (true, f @ '\u{f704}'..='\u{f707}') => {
            vec![0x1b, b'O', b'P' + (f as u32 - 0xf704) as u8]
        }
        (true, f @ '\u{f708}'..='\u{f70f}') => {
            const CODES: [&str; 8] = ["15", "17", "18", "19", "20", "21", "23", "24"];
            tilde(CODES[(f as u32 - 0xf708) as usize])
        }
        // Other keys Slint reports in the private use area
        (true, '\u{e000}'..='\u{f8ff}') => return None,
        (true, c) if control => match c.to_ascii_lowercase() {
            c @ 'a'..='z' => vec![c as u8 - b'a' + 1],
            '@' | ' ' | '2' => vec![0],
            '[' | '3' => vec![0x1b],
            '\\' | '4' => vec![0x1c],
            ']' | '5' => vec![0x1d],
            '^' | '6' => vec![0x1e],
            '_' | '7' | '/' => vec![0x1f],
            '8' | '?' => vec![0x7f],
            _ => return None,
        },
        _ => text.as_bytes().to_vec(),
    };
    Some(if alt {
        [vec![0x1b], bytes].concat()
    } else {
        bytes
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_become_what_shells_expect() {
        let key = |text: &str, control: bool, alt: bool| key_bytes(text, control, alt, false);
        assert_eq!(key("a", false, false), Some(b"a".to_vec()));
        assert_eq!(key("é", false, false), Some("é".as_bytes().to_vec()));
        assert_eq!(key("\n", false, false), Some(b"\r".to_vec()));
        assert_eq!(key("\u{0008}", false, false), Some(vec![0x7f]));
        assert_eq!(key("c", true, false), Some(vec![3]));
        assert_eq!(key("C", true, false), Some(vec![3]));
        assert_eq!(key("[", true, false), Some(vec![0x1b]));
        assert_eq!(key("b", false, true), Some(b"\x1bb".to_vec()));
        assert_eq!(key("\u{f700}", false, false), Some(b"\x1b[A".to_vec()));
        assert_eq!(
            key_bytes("\u{f700}", false, false, true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(key("\u{f704}", false, false), Some(b"\x1bOP".to_vec())); // F1
        assert_eq!(key("\u{f70f}", false, false), Some(b"\x1b[24~".to_vec())); // F12
        assert_eq!(key("\u{007f}", false, false), Some(b"\x1b[3~".to_vec()));
        assert_eq!(key("\u{0011}", true, false), None); // Control itself
        assert_eq!(key("\u{f72e}", false, false), None);
        assert_eq!(key("", false, false), None);
    }

    #[test]
    fn the_palette_is_xterms() {
        assert_eq!(palette(16), Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(palette(196), Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(
            palette(231),
            Rgb {
                r: 255,
                g: 255,
                b: 255
            }
        );
        assert_eq!(palette(232), Rgb { r: 8, g: 8, b: 8 });
        assert_eq!(
            palette(255),
            Rgb {
                r: 238,
                g: 238,
                b: 238
            }
        );
    }

    #[test]
    fn bold_text_is_bright() {
        let colors = alacritty_terminal::term::color::Colors::default();
        let red = Color::Named(NamedColor::Red);
        assert_eq!(resolve(red, &colors, Flags::empty(), true), palette(1));
        assert_eq!(resolve(red, &colors, Flags::BOLD, true), palette(9));
        // Backgrounds stay as they are
        assert_eq!(resolve(red, &colors, Flags::BOLD, false), palette(1));
        let dim_red = Color::Named(NamedColor::DimRed);
        assert_eq!(
            resolve(dim_red, &colors, Flags::empty(), true),
            dim(palette(1))
        );
    }

    #[test]
    fn shells_run_and_draw() {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let mut terminal = Terminal::spawn(1.0, move |notice| {
            let _ = tx.lock().unwrap().send(matches!(notice, Notice::Exit));
        })
        .unwrap();
        terminal.resize(400, 200);
        assert!(terminal.key("e", false, false, false));
        for c in "xit\n".chars() {
            terminal.key(&c.to_string(), false, false, false);
        }
        // The shell exits after echoing what was typed
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !rx
            .recv_timeout(deadline - std::time::Instant::now())
            .unwrap()
        {}
        let image = terminal.render();
        assert_eq!((image.width(), image.height()), (400, 200));
        let drawn = image
            .as_slice()
            .iter()
            .any(|p| p.r != BACKGROUND.r || p.g != BACKGROUND.g || p.b != BACKGROUND.b);
        assert!(drawn, "nothing was drawn");
    }
}
