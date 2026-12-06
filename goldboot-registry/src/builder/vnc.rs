//! Contains a VNC interface for automating graphical operations in Qemu. Mostly
//! we compare the state of the screen with specifications from templates in order
//! to act on timing events.

use crate::builder::serial::SerialConnection;
use crate::builder::session::{BuildSession, HoldRequest};
use anyhow::{Context, Result, bail};
use goldboot::registry::protocol::VmStep;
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

    /// Convert BGRX framebuffer to greyscale-as-RGB, inverted (dark text on white).
    /// OCR models expect dark text on a light background.
    pub fn to_ocr_rgb(&self) -> Vec<u8> {
        self.data
            .chunks_exact(4)
            .flat_map(|p| {
                // ITU BT.601 luminance from BGR
                let luma = (0.299 * p[2] as f32 + 0.587 * p[1] as f32 + 0.114 * p[0] as f32) as u8;
                let inv = 255 - luma;
                [inv, inv, inv]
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
        let rgb = self.to_ocr_rgb();
        let input = engine.prepare_input(ocrs::ImageSource::from_bytes(
            &rgb,
            (self.width as u32, self.height as u32),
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

/// Expand an interactive step into the commands the equivalent macro
/// produces, so a step behaves the same sent by hand as it does in a
/// `build()`.
pub fn expand(step: &VmStep) -> Vec<VncCmd> {
    use crate::{
        enter, input, key, tab, wait, wait_screen, wait_screen_rect, wait_text_ocr,
        wait_text_serial,
    };
    match step {
        VmStep::Enter(Some(text)) => enter!(text),
        VmStep::Enter(None) => enter!(),
        VmStep::Input(text) => input!(text),
        VmStep::Tab(Some(text)) => tab!(text),
        VmStep::Tab(None) => tab!(),
        VmStep::Key(chord) => key!(chord),
        VmStep::Wait(seconds) => wait!(*seconds),
        VmStep::WaitScreen(hash) => wait_screen!(hash),
        VmStep::WaitScreenRect {
            hash,
            top,
            left,
            width,
            height,
        } => wait_screen_rect!(hash, *top, *left, *width, *height),
        VmStep::WaitTextOcr(pattern) => wait_text_ocr!(pattern),
        VmStep::WaitTextSerial(pattern) => wait_text_serial!(pattern),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VncCmd {
    /// Input the given text characters with a short delay between each.
    Type(String),

    /// Press a named key or a chord of keys joined by `+`.
    Key(String),

    /// Wait the given amount of seconds.
    Wait(u64),

    /// Wait for the screen to match the given hash.
    WaitScreen(String),

    /// Wait for a subsection of the screen to match the given hash.
    WaitScreenRect(String, u16, u16, u16, u16),

    /// Wait for text matching the given regex to appear on screen via OCR.
    WaitTextOcr(String),

    /// Wait for text matching the given regex to appear on the serial console.
    WaitTextSerial(String),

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

    /// Run the given sequence of VNC commands.
    ///
    /// When the build allows holds, a `hold!()` marker or a failing command
    /// pauses here with the VM alive until the build is told to continue.
    pub fn run(&mut self, commands: Vec<Vec<VncCmd>>) -> Result<()> {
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

    /// Run the steps of one command of a build script.
    fn run_command(&mut self, cmd: &[VncCmd]) -> Result<()> {
        for step in cmd {
            match step {
                VncCmd::Hold => {
                    if !self.session.hold_enabled {
                        bail!(
                            "reached a hold!() marker: the build script is unfinished (build with --hold to drive the VM from here)"
                        );
                    }
                    self.hold("hold!() marker".to_string(), false)?;
                }
                step => self.exec(step)?,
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
                for cmd in expand(step) {
                    self.exec(&cmd)?;
                }
                self.session.push_history(step.clone());
            }
            Ok(())
        })();

        self.wait_timeout = saved;
        result
    }

    /// Execute a single command against the VM.
    fn exec(&mut self, step: &VncCmd) -> Result<()> {
        self.session.check_aborted()?;
        let deadline = Instant::now() + self.wait_timeout;

        match step {
            VncCmd::Hold => bail!("a hold cannot be nested inside another command"),
            VncCmd::Type(text) => {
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
            }
            VncCmd::Key(chord) => {
                let keys = parse_chord(chord)?;
                for key in &keys {
                    self.vnc.send_key_event(true, *key)?;
                }
                for key in keys.iter().rev() {
                    self.vnc.send_key_event(false, *key)?;
                }
            }
            VncCmd::Wait(duration) => {
                debug!("Waiting {} seconds", duration);
                for _ in 0..*duration {
                    self.session.check_aborted()?;
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            VncCmd::WaitScreen(hash) => {
                debug!("Waiting for screen hash to equal: {}", hash);

                // Track the screen hash over time because we should
                // exit if nothing happens for a really long time.
                let mut running_hash = String::new();
                let mut running_count = 0;
                let mut total_count = 0;

                loop {
                    self.check_wait(deadline, "the screen to match a hash")?;
                    total_count += 1;
                    running_count += 1;

                    std::thread::sleep(Duration::from_millis(rand::rng().random_range(500..1000)));

                    let screenshot = self.screenshot()?;
                    if &screenshot.hash() == hash {
                        debug!(total_count, "Finished screen wait");

                        // Don't continue immediately
                        std::thread::sleep(Duration::from_secs(1));
                        break;
                    } else if screenshot.hash() == running_hash {
                        // TODO configurable
                        if running_count > 600 {
                            bail!("Screen has not changed in 600 sec");
                        }
                    } else {
                        running_hash = screenshot.hash();
                        running_count = 0;
                    }
                }
            }
            VncCmd::WaitScreenRect(hash, top, left, width, height) => {
                debug!("Waiting for screen hash to equal: {}", hash);
                loop {
                    self.check_wait(deadline, "part of the screen to match a hash")?;
                    std::thread::sleep(Duration::from_secs(1));

                    // If the trim fails, the screen may not be the right size yet
                    if let Ok(screenshot) = self.screenshot()?.trim(vnc::Rect {
                        top: *top,
                        left: *left,
                        width: *width,
                        height: *height,
                    }) {
                        if &screenshot.hash() == hash {
                            // Wait a few before continuing
                            std::thread::sleep(Duration::from_secs(1));
                            break;
                        }
                    }
                }
            }
            VncCmd::WaitTextOcr(pattern) => {
                let re = regex::Regex::new(pattern)?;
                debug!("Waiting for text matching: {}", pattern);

                let mut total_count = 0u64;
                loop {
                    self.check_wait(deadline, &format!("on-screen text matching '{pattern}'"))?;
                    total_count += 1;
                    std::thread::sleep(Duration::from_millis(rand::rng().random_range(500..1000)));

                    let text = self.screenshot()?.ocr_text()?;
                    trace!("OCR text: {}", &text);

                    if re.is_match(&text) {
                        debug!(total_count, "Finished text wait");
                        std::thread::sleep(Duration::from_secs(1));
                        break;
                    }
                }
            }
            VncCmd::WaitTextSerial(pattern) => {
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
            VncCmd::Screenshot => {
                debug!("Taking the image's screenshot");
                let screen = self.screenshot()?;
                self.session.set_final_screen(screen);
            }
        }
        Ok(())
    }
}

pub mod macros {

    #[macro_export]
    macro_rules! enter {
        ($text:expr) => {
            vec![
                $crate::builder::vnc::VncCmd::Type($text.to_string()),
                $crate::builder::vnc::VncCmd::Key("enter".into()),
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
        () => {
            vec![
                $crate::builder::vnc::VncCmd::Key("enter".into()),
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
    }

    #[macro_export]
    macro_rules! spacebar {
        () => {
            vec![
                $crate::builder::vnc::VncCmd::Key("space".into()),
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
    }

    #[macro_export]
    macro_rules! tab {
        ($text:expr) => {
            vec![
                $crate::builder::vnc::VncCmd::Type($text.to_string()),
                $crate::builder::vnc::VncCmd::Key("tab".into()),
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
        () => {
            vec![
                $crate::builder::vnc::VncCmd::Key("tab".into()),
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
    }

    /// Press a named key or a chord of keys joined by `+`, e.g. `key!("f12")`
    /// or `key!("ctrl+alt+delete")`.
    #[macro_export]
    macro_rules! key {
        ($chord:expr) => {
            vec![
                $crate::builder::vnc::VncCmd::Key($chord.to_string()),
                $crate::builder::vnc::VncCmd::Wait(1),
            ]
        };
    }

    /// Pause the build here with the VM alive so it can be inspected and
    /// driven with `goldboot vm`. Put it after the last command known to
    /// work while writing a `build()`; a finished one must not contain it.
    #[macro_export]
    macro_rules! hold {
        () => {
            vec![$crate::builder::vnc::VncCmd::Hold]
        };
    }

    /// Take the screenshot stored in the image from the screen as it is now.
    /// Put it right after the install completes, while the screen shows the
    /// installed system; builds without one take it just before shutdown,
    /// when the guest may already have blanked the screen.
    #[macro_export]
    macro_rules! screenshot {
        () => {
            vec![$crate::builder::vnc::VncCmd::Screenshot]
        };
    }

    #[macro_export]
    macro_rules! wait {
        ($duration:expr) => {
            vec![$crate::builder::vnc::VncCmd::Wait($duration)]
        };
    }

    #[macro_export]
    macro_rules! wait_screen {
        ($hash:expr) => {
            vec![$crate::builder::vnc::VncCmd::WaitScreen($hash.to_string())]
        };
    }

    #[macro_export]
    macro_rules! wait_screen_rect {
        ($hash:expr, $top:expr, $left:expr, $width:expr, $height:expr) => {
            vec![$crate::builder::vnc::VncCmd::WaitScreenRect(
                $hash.to_string(),
                $top,
                $left,
                $width,
                $height,
            )]
        };
    }

    #[macro_export]
    macro_rules! input {
        ($text:expr) => {
            vec![
                $crate::builder::vnc::VncCmd::Type($text.to_string()),
                $crate::builder::vnc::VncCmd::Wait(1),
            ]
        };
    }

    #[macro_export]
    macro_rules! leftSuper {
        () => {
            vec![
                $crate::builder::vnc::VncCmd::Key("super".into()),
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
    }

    /// Wait for text matching the given regex to appear on screen via OCR.
    /// Prefer `wait_text_serial!` when the guest can direct output to the
    /// serial console, since OCR is much more compute intensive.
    #[macro_export]
    macro_rules! wait_text_ocr {
        ($pattern:expr) => {
            vec![$crate::builder::vnc::VncCmd::WaitTextOcr(
                $pattern.to_string(),
            )]
        };
    }

    /// Wait for text matching the given regex to appear on the serial console.
    #[macro_export]
    macro_rules! wait_text_serial {
        ($pattern:expr) => {
            vec![$crate::builder::vnc::VncCmd::WaitTextSerial(
                $pattern.to_string(),
            )]
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{enter, hold, key};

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

    #[test]
    fn interactive_steps_expand_like_their_macros() {
        assert_eq!(expand(&VmStep::Enter(Some("ls".into()))), enter!("ls"));
        assert_eq!(expand(&VmStep::Enter(None)), enter!());
        assert_eq!(expand(&VmStep::Key("f12".into())), key!("f12"));
        assert_eq!(
            expand(&VmStep::WaitTextOcr("login:".into())),
            vec![VncCmd::WaitTextOcr("login:".to_string())]
        );
        assert_eq!(hold!(), vec![VncCmd::Hold]);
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
    fn ocr_models_load() {
        ocr_engine().unwrap();
    }
}
