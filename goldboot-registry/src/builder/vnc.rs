//! Contains a VNC interface for automating graphical operations in Qemu. Mostly
//! we compare the state of the screen with specifications from templates in order
//! to act on timing events.

use crate::builder::serial::SerialConnection;
use crate::builder::session::{BuildSession, HoldRequest};
use anyhow::{Context, Result, bail};
pub use goldboot::registry::protocol::VmStep;
use rand::RngExt;
use sha1::{Digest, Sha1};
use std::{
    net::TcpStream,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tracing::{debug, info, trace, warn};
use vnc::client::Event;

/// Upper bound for a single wait command in a build script. Waits normally
/// end long before this; it exists so a wait that can never succeed (e.g. a
/// wrong regex) fails the build instead of hanging it.
pub const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

/// How long a serial wait tolerates a silent console by default. Installers
/// that log to the serial console are stuck long before this.
pub const DEFAULT_SERIAL_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// A rectangular snapshot of the entire screen or an arbitrary subsection.
/// Data is stored as 32bpp BGRX (blue, green, red, padding byte).
pub struct VncScreenshot {
    pub data: Vec<u8>,
    pub width: u16,
    pub height: u16,
}

impl VncScreenshot {
    /// Convert the 32bpp BGRX framebuffer to a packed RGB byte slice.
    pub fn to_rgb(&self) -> Vec<u8> {
        self.data
            .chunks_exact(4)
            .flat_map(|p| [p[2], p[1], p[0]])
            .collect()
    }

    /// Convert BGRX framebuffer to greyscale, inverted (dark text on white).
    /// OCR models expect dark text on a light background.
    fn to_ocr_grey(&self) -> Vec<u8> {
        self.data
            .chunks_exact(4)
            .map(|p| {
                // ITU BT.601 luminance from BGR
                255 - (0.299 * p[2] as f32 + 0.587 * p[1] as f32 + 0.114 * p[0] as f32) as u8
            })
            .collect()
    }
}

impl VncScreenshot {
    /// Produce a hash of the data in the screenshot to be used for comparison.
    pub fn hash(&self) -> String {
        hex::encode(Sha1::new().chain_update(&self.data).finalize())
    }

    /// Encode the screenshot as a PNG.
    pub fn to_png(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, self.width as u32, self.height as u32);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&self.to_rgb())?;
        }
        Ok(out)
    }

    /// Recognize the text in the screenshot.
    pub fn ocr_text(&self) -> Result<String> {
        let engine = ocr_engine()?;
        // Console fonts are smaller than the text the models read best
        let grey = double_size(&self.to_ocr_grey(), self.width as usize);
        let input = engine.prepare_input(ocrs::ImageSource::from_bytes(
            &grey,
            (self.width as u32 * 2, self.height as u32 * 2),
        )?)?;
        Ok(engine.get_text(&input)?)
    }

    /// Create a trimmed screenshot according to the given dimensions
    pub fn trim(&self, rect: vnc::Rect) -> Result<VncScreenshot> {
        // Validate request
        if rect.left as u32 + rect.width as u32 > self.width as u32
            || rect.top as u32 + rect.height as u32 > self.height as u32
        {
            bail!(
                "Cannot trim ({} x {}) to {:?}",
                self.width,
                self.height,
                rect
            );
        }
        trace!(
            "Trimming screenshot ({} x {}) to {:?}",
            self.width, self.height, rect
        );

        const BPP: usize = 4;
        let w = rect.width as usize;
        let h = rect.height as usize;
        let t = rect.top as usize;
        let l = rect.left as usize;
        let mut data = vec![0u8; w * h * BPP];

        for y in 0..h {
            let dst = y * w * BPP;
            let src = ((y + t) * self.width as usize + l) * BPP;
            data[dst..dst + w * BPP].copy_from_slice(&self.data[src..src + w * BPP]);
        }

        Ok(VncScreenshot {
            data,
            width: rect.width,
            height: rect.height,
        })
    }
}

/// Double the width and height of a greyscale image with bicubic (Catmull-Rom)
/// interpolation.
fn double_size(pixels: &[u8], width: usize) -> Vec<u8> {
    // The center of each new pixel is a quarter of a pixel away from that of
    // the pixel it's made from, towards `near`. That makes the weights of the
    // four pixels around it the same everywhere.
    fn interpolate(far: u8, source: u8, near: u8, next: u8) -> u8 {
        let sum = -9 * far as i32 + 111 * source as i32 + 29 * near as i32 - 3 * next as i32;
        ((sum + 64) >> 7).clamp(0, 255) as u8
    }

    // Past the edges, the outermost pixels repeat
    let mut wide = Vec::with_capacity(pixels.len() * 2);
    for row in pixels.chunks_exact(width) {
        let at = |x: isize| row[x.clamp(0, width as isize - 1) as usize];
        for x in 0..width as isize {
            wide.push(interpolate(at(x + 1), at(x), at(x - 1), at(x - 2)));
            wide.push(interpolate(at(x - 1), at(x), at(x + 1), at(x + 2)));
        }
    }

    let rows: Vec<&[u8]> = wide.chunks_exact(width * 2).collect();
    let at = |y: isize| rows[y.clamp(0, rows.len() as isize - 1) as usize];
    let mut out = Vec::with_capacity(wide.len() * 2);
    for y in 0..rows.len() as isize {
        for (far, near, next) in [(y + 1, y - 1, y - 2), (y - 1, y + 1, y + 2)] {
            let (far, source, near, next) = (at(far), at(y), at(near), at(next));
            out.extend((0..width * 2).map(|x| interpolate(far[x], source[x], near[x], next[x])));
        }
    }
    out
}

/// Get the OCR engine, loading the models on first use so builds that never
/// OCR the screen don't pay for them.
fn ocr_engine() -> Result<&'static ocrs::OcrEngine> {
    static ENGINE: OnceLock<ocrs::OcrEngine> = OnceLock::new();
    if let Some(engine) = ENGINE.get() {
        return Ok(engine);
    }

    debug!("Loading OCR models");
    let detection_model =
        rten::Model::load_static_slice(include_bytes!("../../../models/text-detection.rten"))?;
    let recognition_model =
        rten::Model::load_static_slice(include_bytes!("../../../models/text-recognition.rten"))?;
    let engine = ocrs::OcrEngine::new(ocrs::OcrEngineParams {
        detection_model: Some(detection_model),
        recognition_model: Some(recognition_model),
        ..Default::default()
    })?;
    Ok(ENGINE.get_or_init(|| engine))
}

/// Capture the screen of the VM listening on the given VNC port through a
/// connection of its own, leaving the build's connection undisturbed. This
/// works whether or not the build is held.
pub fn capture(port: u16) -> Result<VncScreenshot> {
    let mut vnc = VncConnection::new("127.0.0.1", port, BuildSession::new(false))?;

    // QEMU only refreshes its VNC copy of the display while a client is
    // connected, so a new connection's first frame shows the screen as it
    // was when the previous client left. Let it refresh before capturing.
    vnc.screenshot()?;
    std::thread::sleep(Duration::from_millis(500));
    vnc.screenshot()
}

/// Map a key name to its X11 keysym.
fn keysym(name: &str) -> Result<u32> {
    Ok(match name.to_lowercase().as_str() {
        "enter" | "return" => 0xff0d,
        "tab" => 0xff09,
        "esc" | "escape" => 0xff1b,
        "space" | "spacebar" => 0x0020,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "insert" | "ins" => 0xff63,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" | "pgup" => 0xff55,
        "pagedown" | "pgdn" => 0xff56,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "shift" => 0xffe1,
        "ctrl" | "control" => 0xffe3,
        "alt" => 0xffe9,
        "super" | "meta" | "win" => 0xffeb,
        "capslock" => 0xffe5,
        "menu" => 0xff67,
        "printscreen" | "print" => 0xff61,
        other => {
            if let Some(n) = other.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
                if (1..=12).contains(&n) {
                    return Ok(0xffbe + n - 1);
                }
            }
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                // A single character is the key that types it
                (Some(ch), None) => 0x01000000 + ch as u32,
                _ => bail!("unknown key '{name}'"),
            }
        }
    })
}

/// Parse a key or chord like `f12` or `ctrl+alt+delete` into the keysyms to
/// hold down, in order.
pub fn parse_chord(chord: &str) -> Result<Vec<u32>> {
    if chord == "+" {
        return Ok(vec![keysym("+")?]);
    }
    let keys = chord
        .split('+')
        .map(|name| keysym(name.trim()))
        .collect::<Result<Vec<u32>>>()
        .with_context(|| format!("invalid key chord '{chord}'"))?;
    if keys.is_empty() {
        bail!("empty key chord");
    }
    Ok(keys)
}

/// One command of a build script, as written with the macros below.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VncCmd {
    /// A step that can also be sent to a held build, and does the same there.
    Step(VmStep),

    /// Keep the screen as it is now as the screenshot stored in the image.
    Screenshot,

    /// Pause the build with the VM alive so it can be driven interactively.
    /// Marks the point up to which a build script has been written.
    Hold,
}

/// How a hold ended.
#[derive(Debug, PartialEq, Eq)]
enum HoldOutcome {
    /// Resume with the next command
    Continue,
    /// Run the command that failed again
    Retry,
}

/// Represents a VNC session to a running VM.
pub struct VncConnection {
    pub width: u16,
    pub height: u16,
    pub vnc: vnc::Client,
    pub serial: Option<SerialConnection>,
    pub session: Arc<BuildSession>,
    /// Upper bound for a single wait command
    pub wait_timeout: Duration,
    /// Fail a serial wait once the console has been silent this long; `None`
    /// for guests that print nothing until they're done
    pub serial_idle_timeout: Option<Duration>,
}

impl VncConnection {
    pub fn new(host: &str, port: u16, session: Arc<BuildSession>) -> Result<VncConnection> {
        debug!("Attempting VNC connection to: {}:{}", host, port);

        let mut vnc =
            vnc::Client::from_tcp_stream(TcpStream::connect((host, port))?, true, |_| {
                Some(vnc::client::AuthChoice::None)
            })?;

        let (width, height) = vnc.size();

        vnc.set_format(vnc::PixelFormat {
            bits_per_pixel: 32,
            depth: 24,
            big_endian: false,
            true_colour: true,
            red_max: 255,
            green_max: 255,
            blue_max: 255,
            red_shift: 16,
            green_shift: 8,
            blue_shift: 0,
        })?;
        vnc.set_encodings(&[vnc::Encoding::Raw, vnc::Encoding::DesktopSize])?;

        debug!("Connected to VNC ({} x {})", width, height);

        Ok(Self {
            width,
            height,
            vnc,
            serial: None,
            session,
            wait_timeout: DEFAULT_WAIT_TIMEOUT,
            serial_idle_timeout: Some(DEFAULT_SERIAL_IDLE_TIMEOUT),
        })
    }

    pub fn screenshot(&mut self) -> Result<VncScreenshot> {
        // Attempt to clear the framebuffer, but don't discard any resize events
        for event in self.vnc.poll_iter() {
            if let Event::Resize(width, height) = event {
                self.width = width;
                self.height = height;
            }
        }

        // A VM that stops answering must not hang whoever wants its screen
        let deadline = Instant::now() + Duration::from_secs(30);

        loop {
            if Instant::now() >= deadline {
                bail!("timed out waiting for a framebuffer update");
            }

            let request_rect = vnc::Rect {
                left: 0,
                top: 0,
                width: self.width,
                height: self.height,
            };

            // Request a full screen update
            self.vnc.request_update(request_rect, false)?;

            for event in self.vnc.poll_iter() {
                match event {
                    Event::Resize(width, height) => {
                        self.width = width;
                        self.height = height;
                    }
                    Event::PutPixels(vnc_rect, ref pixels) => {
                        if vnc_rect == request_rect {
                            return Ok(VncScreenshot {
                                width: vnc_rect.width,
                                height: vnc_rect.height,
                                data: pixels.clone(),
                            });
                        }
                    }
                    Event::EndOfFrame => {}
                    _ => bail!("VNC poll failed"),
                }
            }
        }
    }

    /// Keep the screen as it is now so it can still be inspected once the VM
    /// is gone.
    pub fn save_last_screen(&mut self) {
        if let Ok(screen) = self.screenshot() {
            self.session.set_last_screen(screen);
        }
    }

    /// Press and release a single key.
    fn press(&mut self, keysym: u32) -> Result<()> {
        self.vnc.send_key_event(true, keysym)?;
        self.vnc.send_key_event(false, keysym)?;
        Ok(())
    }

    /// Press and release a named key or a chord of keys joined by `+`.
    fn press_chord(&mut self, chord: &str) -> Result<()> {
        let keys = parse_chord(chord)?;
        for key in &keys {
            self.vnc.send_key_event(true, *key)?;
        }
        for key in keys.iter().rev() {
            self.vnc.send_key_event(false, *key)?;
        }
        Ok(())
    }

    /// Input the given text characters with a short delay between each.
    fn type_text(&mut self, text: &str) -> Result<()> {
        for ch in text.chars() {
            let shifted = ch.is_uppercase() || "~!@#$%^&*()_+{}|:\"<>?".contains(ch);
            if shifted {
                self.vnc.send_key_event(true, 0xffe1)?;
            }
            if ch == '\n' {
                self.press(0xff0d)?;
            } else {
                self.press(0x01000000 + ch as u32)?;
            }
            if shifted {
                self.vnc.send_key_event(false, 0xffe1)?;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    /// Wait the given number of seconds, unless the build is aborted.
    fn pause(&self, seconds: u64) -> Result<()> {
        debug!("Waiting {} seconds", seconds);
        for _ in 0..seconds {
            self.session.check_aborted()?;
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok(())
    }

    /// Fail if a wait has outlived its deadline or the build was aborted.
    fn check_wait(&self, deadline: Instant, what: &str) -> Result<()> {
        self.session.check_aborted()?;
        if Instant::now() >= deadline {
            bail!(
                "timed out after {} sec waiting for {what}",
                self.wait_timeout.as_secs()
            );
        }
        Ok(())
    }

    /// Poll the screen until `matches` accepts it, failing once `deadline`
    /// passes.
    fn wait_for_screen(
        &mut self,
        deadline: Instant,
        what: &str,
        mut matches: impl FnMut(&VncScreenshot) -> Result<bool>,
    ) -> Result<()> {
        let mut polls = 0u64;
        loop {
            self.check_wait(deadline, what)?;
            polls += 1;
            std::thread::sleep(Duration::from_millis(rand::rng().random_range(500..1000)));

            if matches(&self.screenshot()?)? {
                debug!(polls, "Finished waiting for {what}");
                // Don't continue immediately
                std::thread::sleep(Duration::from_secs(1));
                return Ok(());
            }
        }
    }

    /// Run the given sequence of VNC commands.
    ///
    /// When the build allows holds, a `hold!()` marker or a failing command
    /// pauses here with the VM alive until the build is told to continue.
    pub fn run(&mut self, commands: Vec<VncCmd>) -> Result<()> {
        info!("Running VNC commands");

        for cmd in commands {
            let number = self.session.next_command();
            loop {
                let error = match self.run_command(&cmd) {
                    Ok(()) => break,
                    Err(error) => error,
                };

                if !self.session.hold_enabled || self.session.is_aborted() {
                    self.save_last_screen();
                    return Err(error.context(format!("VNC command {number} failed")));
                }

                warn!(command = number, "VNC command failed: {error:#}");
                match self.hold(format!("command {number} failed: {error:#}"), true)? {
                    HoldOutcome::Retry => continue,
                    HoldOutcome::Continue => break,
                }
            }
        }
        Ok(())
    }

    /// Run one command of a build script.
    fn run_command(&mut self, cmd: &VncCmd) -> Result<()> {
        match cmd {
            VncCmd::Step(step) => self.run_step(step)?,
            VncCmd::Screenshot => {
                debug!("Taking the image's screenshot");
                let screen = self.screenshot()?;
                self.session.set_final_screen(screen);
            }
            VncCmd::Hold => {
                if !self.session.hold_enabled {
                    bail!(
                        "reached a hold!() marker: the build script is unfinished (build with --hold to drive the VM from here)"
                    );
                }
                self.hold("hold!() marker".to_string(), false)?;
            }
        }
        Ok(())
    }

    /// Stop running the build script and serve interactive requests until
    /// told to continue.
    fn hold(&mut self, reason: String, failed: bool) -> Result<HoldOutcome> {
        info!(reason, "Build is held");
        self.session.enter_hold(reason, failed);

        let outcome = loop {
            match self.session.next_request()? {
                HoldRequest::Run {
                    steps,
                    timeout,
                    reply,
                } => {
                    let result = self.run_interactive(&steps, timeout);
                    // The requester may have given up waiting
                    let _ = reply.send(result.map_err(|e| format!("{e:#}")));
                }
                HoldRequest::Continue { retry: true } => break HoldOutcome::Retry,
                HoldRequest::Continue { retry: false } => break HoldOutcome::Continue,
            }
        };

        self.session.leave_hold();
        info!("Build resumed");
        Ok(outcome)
    }

    /// Run steps sent to a held build, recording each one that succeeds.
    fn run_interactive(&mut self, steps: &[VmStep], timeout: Option<Duration>) -> Result<()> {
        let saved = self.wait_timeout;
        if let Some(timeout) = timeout {
            self.wait_timeout = timeout;
        }

        let result = (|| {
            for step in steps {
                debug!(?step, "Running interactive step");
                self.run_step(step)?;
                self.session.push_history(step.clone());
            }
            Ok(())
        })();

        self.wait_timeout = saved;
        result
    }

    /// Run a single step against the VM.
    fn run_step(&mut self, step: &VmStep) -> Result<()> {
        self.session.check_aborted()?;
        let deadline = Instant::now() + self.wait_timeout;

        match step {
            VmStep::Enter(text) => {
                self.type_text(text.as_deref().unwrap_or_default())?;
                self.press_chord("enter")?;
                self.pause(2)?;
            }
            VmStep::Input(text) => {
                self.type_text(text)?;
                self.pause(1)?;
            }
            VmStep::Tab(text) => {
                self.type_text(text.as_deref().unwrap_or_default())?;
                self.press_chord("tab")?;
                self.pause(2)?;
            }
            VmStep::Key(chord) => {
                self.press_chord(chord)?;
                self.pause(1)?;
            }
            VmStep::Wait(seconds) => self.pause(*seconds)?,
            VmStep::WaitScreen(hash) => {
                debug!("Waiting for screen hash to equal: {}", hash);
                self.wait_for_screen(deadline, "the screen to match a hash", |screen| {
                    Ok(&screen.hash() == hash)
                })?;
            }
            VmStep::WaitScreenRect {
                hash,
                top,
                left,
                width,
                height,
            } => {
                debug!("Waiting for screen hash to equal: {}", hash);
                let rect = vnc::Rect {
                    top: *top,
                    left: *left,
                    width: *width,
                    height: *height,
                };
                self.wait_for_screen(deadline, "part of the screen to match a hash", |screen| {
                    // If the trim fails, the screen may not be the right size yet
                    Ok(screen.trim(rect).is_ok_and(|part| &part.hash() == hash))
                })?;
            }
            VmStep::WaitTextOcr(pattern) => {
                let re = regex::Regex::new(pattern)?;
                debug!("Waiting for text matching: {}", pattern);
                let what = format!("on-screen text matching '{pattern}'");
                self.wait_for_screen(deadline, &what, |screen| {
                    let text = screen.ocr_text()?;
                    trace!("OCR text: {}", &text);
                    Ok(re.is_match(&text))
                })?;
            }
            VmStep::WaitTextSerial(pattern) => {
                let Some(serial) = &self.serial else {
                    bail!("The VM has no serial console connection");
                };
                serial.wait_for_match(
                    pattern,
                    self.wait_timeout,
                    self.serial_idle_timeout,
                    &self.session,
                )?;
            }
        }
        Ok(())
    }
}

pub mod macros {
    /// Wrap a [`VmStep`](super::VmStep) as a command of a build script.
    #[macro_export]
    macro_rules! vm_step {
        ($($step:tt)*) => {
            $crate::builder::vnc::VncCmd::Step($crate::builder::vnc::VmStep::$($step)*)
        };
    }

    #[macro_export]
    macro_rules! enter {
        ($text:expr) => {
            $crate::vm_step!(Enter(Some($text.to_string())))
        };
        () => {
            $crate::vm_step!(Enter(None))
        };
    }

    #[macro_export]
    macro_rules! tab {
        ($text:expr) => {
            $crate::vm_step!(Tab(Some($text.to_string())))
        };
        () => {
            $crate::vm_step!(Tab(None))
        };
    }

    /// Press a named key or a chord of keys joined by `+`, e.g. `key!("f12")`
    /// or `key!("ctrl+alt+delete")`.
    #[macro_export]
    macro_rules! key {
        ($chord:expr) => {
            $crate::vm_step!(Key($chord.to_string()))
        };
    }

    /// Pause the build here with the VM alive so it can be inspected and
    /// driven with `goldboot vm`. Put it after the last command known to
    /// work while writing a `build()`; a finished one must not contain it.
    #[macro_export]
    macro_rules! hold {
        () => {
            $crate::builder::vnc::VncCmd::Hold
        };
    }

    /// Take the screenshot stored in the image from the screen as it is now.
    /// Put it right after the install completes, while the screen shows the
    /// installed system; builds without one take it just before shutdown,
    /// when the guest may already have blanked the screen.
    #[macro_export]
    macro_rules! screenshot {
        () => {
            $crate::builder::vnc::VncCmd::Screenshot
        };
    }

    #[macro_export]
    macro_rules! wait {
        ($duration:expr) => {
            $crate::vm_step!(Wait($duration))
        };
    }

    #[macro_export]
    macro_rules! wait_screen {
        ($hash:expr) => {
            $crate::vm_step!(WaitScreen($hash.to_string()))
        };
    }

    #[macro_export]
    macro_rules! wait_screen_rect {
        ($hash:expr, $top:expr, $left:expr, $width:expr, $height:expr) => {
            $crate::vm_step!(WaitScreenRect {
                hash: $hash.to_string(),
                top: $top,
                left: $left,
                width: $width,
                height: $height,
            })
        };
    }

    #[macro_export]
    macro_rules! input {
        ($text:expr) => {
            $crate::vm_step!(Input($text.to_string()))
        };
    }

    /// Wait for text matching the given regex to appear on screen via OCR.
    /// Prefer `wait_text_serial!` when the guest can direct output to the
    /// serial console, since OCR is much more compute intensive.
    #[macro_export]
    macro_rules! wait_text_ocr {
        ($pattern:expr) => {
            $crate::vm_step!(WaitTextOcr($pattern.to_string()))
        };
    }

    /// Wait for text matching the given regex to appear on the serial console.
    #[macro_export]
    macro_rules! wait_text_serial {
        ($pattern:expr) => {
            $crate::vm_step!(WaitTextSerial($pattern.to_string()))
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        enter, input, key, tab, wait, wait_screen, wait_screen_rect, wait_text_ocr,
        wait_text_serial,
    };

    #[test]
    fn parses_keys_and_chords() {
        assert_eq!(parse_chord("f1").unwrap(), vec![0xffbe]);
        assert_eq!(parse_chord("F12").unwrap(), vec![0xffc9]);
        assert_eq!(parse_chord("Up").unwrap(), vec![0xff52]);
        assert_eq!(
            parse_chord("ctrl+alt+delete").unwrap(),
            vec![0xffe3, 0xffe9, 0xffff]
        );
        assert_eq!(
            parse_chord("ctrl + c").unwrap(),
            vec![0xffe3, 0x01000000 + 'c' as u32]
        );
        assert_eq!(parse_chord("+").unwrap(), vec![0x01000000 + '+' as u32]);

        // The keys the macros press by name
        assert_eq!(parse_chord("enter").unwrap(), vec![0xff0d]);
        assert_eq!(parse_chord("tab").unwrap(), vec![0xff09]);
        assert_eq!(parse_chord("space").unwrap(), vec![0x0020]);
        assert_eq!(parse_chord("super").unwrap(), vec![0xffeb]);

        assert!(parse_chord("f13").is_err());
        assert!(parse_chord("ctrl+bogus").is_err());
        assert!(parse_chord("").is_err());
    }

    /// `goldboot vm history` prints steps as macros to paste into a `build()`,
    /// so each has to be read back as the step it was.
    #[test]
    fn macros_make_the_step_they_are_printed_for() {
        macro_rules! check {
            ($($cmd:expr),* $(,)?) => {$(
                let VncCmd::Step(step) = $cmd else { panic!("not a step") };
                assert_eq!(step.to_macro(), stringify!($cmd));
            )*};
        }
        check!(
            enter!("ls"),
            enter!(),
            input!("root"),
            tab!("name"),
            tab!(),
            key!("f12"),
            wait!(30),
            wait_screen!("abc"),
            wait_screen_rect!("abc", 1, 2, 3, 4),
            wait_text_ocr!("login:"),
            wait_text_serial!("login:"),
        );
    }

    #[test]
    fn screenshots_trim_and_encode() {
        // 2x2 BGRX image: blue, green / red, white
        let screenshot = VncScreenshot {
            data: vec![
                255, 0, 0, 0, 0, 255, 0, 0, //
                0, 0, 255, 0, 255, 255, 255, 0,
            ],
            width: 2,
            height: 2,
        };

        let bottom_right = screenshot
            .trim(vnc::Rect {
                top: 1,
                left: 1,
                width: 1,
                height: 1,
            })
            .unwrap();
        assert_eq!(bottom_right.data, vec![255, 255, 255, 0]);
        assert_ne!(bottom_right.hash(), screenshot.hash());

        assert!(
            screenshot
                .trim(vnc::Rect {
                    top: 1,
                    left: 1,
                    width: 2,
                    height: 1,
                })
                .is_err()
        );

        let png = screenshot.to_png().unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }

    #[test]
    fn doubles_the_size_of_an_image() {
        // Even areas stay as they are
        assert_eq!(double_size(&[7; 6], 3), [7; 24]);

        // An edge between columns is as sharp in both directions, and the rows
        // it's repeated in are the same
        let row = [0, 0, 0, 52, 203, 255, 255, 255];
        assert_eq!(double_size(&[0, 0, 255, 255], 4), [row, row].concat());

        // Rows are treated like columns
        let column: Vec<u8> = row.iter().flat_map(|p| [*p, *p]).collect();
        assert_eq!(double_size(&[0, 0, 255, 255], 1), column);
    }

    #[test]
    fn ocr_models_load() {
        ocr_engine().unwrap();
    }
}
