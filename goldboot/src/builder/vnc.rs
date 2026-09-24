//! Contains a VNC interface for automating graphical operations in Qemu. Mostly
//! we compare the state of the screen with specifications from templates in order
//! to act on timing events.

use crate::builder::serial::SerialConnection;
use anyhow::Result;
use anyhow::bail;
use rand::RngExt;
use sha1::{Digest, Sha1};
use std::{fs::File, io::BufWriter, net::TcpStream, path::Path, time::Duration};
use tracing::{debug, info, trace};
use vnc::client::Event;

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

    /// Write the screenshot to a png file (probably for debugging).
    pub fn write_png(&self, output_path: &Path) -> Result<()> {
        std::fs::create_dir_all(output_path.parent().unwrap())?;
        let w = &mut BufWriter::new(File::create(output_path)?);

        let mut encoder = png::Encoder::new(w, self.width as u32, self.height as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&self.to_rgb()).unwrap();

        debug!(
            "Saved screenshot to: {:?}",
            std::fs::canonicalize(output_path)?
        );
        Ok(())
    }

    /// Create a trimmed screenshot according to the given dimensions
    pub fn trim(&self, rect: vnc::Rect) -> Result<VncScreenshot> {
        // Validate request
        if rect.left + rect.width > self.width || rect.top + rect.height > self.height {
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

#[derive(Debug, Clone)]
pub enum VncCmd {
    /// Input the enter key.
    Enter,

    /// Input the escape key.
    Escape,

    /// Input the left super button.
    LeftSuper,

    /// Input the spacebar key.
    Spacebar,

    /// Input the tab key.
    Tab,

    /// Input the given text characters with a short delay between each.
    Type(String),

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
}

/// Represents a VNC session to a running VM.
pub struct VncConnection {
    pub width: u16,
    pub height: u16,
    pub vnc: vnc::Client,
    pub record: bool,
    pub debug: bool,
    pub serial: Option<SerialConnection>,
    ocr_engine: Option<ocrs::OcrEngine>,
}

impl VncConnection {
    pub fn new(host: &str, port: u16, record: bool, debug: bool) -> Result<VncConnection> {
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
            record,
            debug,
            serial: None,
            ocr_engine: None,
        })
    }

    /// Get the OCR engine, loading the models on first use so builds that
    /// never OCR the screen don't pay for them.
    fn ocr_engine(&mut self) -> Result<&ocrs::OcrEngine> {
        if self.ocr_engine.is_none() {
            debug!("Loading OCR models");
            let detection_model = rten::Model::load_static_slice(include_bytes!(
                "../../../models/text-detection.rten"
            ))?;
            let recognition_model = rten::Model::load_static_slice(include_bytes!(
                "../../../models/text-recognition.rten"
            ))?;
            self.ocr_engine = Some(ocrs::OcrEngine::new(ocrs::OcrEngineParams {
                detection_model: Some(detection_model),
                recognition_model: Some(recognition_model),
                ..Default::default()
            })?);
        }
        Ok(self.ocr_engine.as_ref().unwrap())
    }

    pub fn screenshot(&mut self) -> Result<VncScreenshot> {
        // Attempt to clear the framebuffer, but don't discard any resize events
        for event in self.vnc.poll_iter() {
            if let Event::Resize(width, height) = event {
                self.width = width;
                self.height = height;
            }
        }

        loop {
            let request_rect = vnc::Rect {
                left: 0,
                top: 0,
                width: self.width,
                height: self.height,
            };

            // Request a full screen update
            self.vnc.request_update(request_rect, false).unwrap();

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

    fn handle_breakpoint(&mut self, cmd: &VncCmd) -> Result<()> {
        loop {
            info!(
                "(breakpoint)['c' to continue, 's' to screenshot, 'q' to skip remaining breakpoints] Next command: {:?}",
                cmd
            );

            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            let mut words = line.split_whitespace();

            match words.next() {
                Some("c") => break Ok(()),
                Some("s") => {
                    // Check for optional dimensions
                    let screenshot = match (words.next(), words.next(), words.next(), words.next())
                    {
                        (Some(top), Some(left), Some(width), Some(height)) => {
                            self.screenshot()?.trim(vnc::Rect {
                                top: top.parse::<u16>()?,
                                left: left.parse::<u16>()?,
                                width: width.parse::<u16>()?,
                                height: height.parse::<u16>()?,
                            })?
                        }
                        _ => self.screenshot()?,
                    };
                    let hash = screenshot.hash();
                    info!(
                        "Captured screen hash: {} ({} x {})",
                        hash, screenshot.width, screenshot.height
                    );

                    screenshot.write_png(Path::new(&format!("screenshots/{hash}.png")))?;
                }
                Some("q") => {
                    self.debug = false;
                    break Ok(());
                }
                _ => continue,
            }
        }
    }

    /// Run the given sequence of VNC commands.
    pub fn run(&mut self, commands: Vec<Vec<VncCmd>>) -> Result<()> {
        info!("Running VNC commands");

        let mut cmd_number = 0;
        for cmd in commands {
            cmd_number += 1;
            for step in cmd {
                if self.debug {
                    match &step {
                        VncCmd::Wait(_) => {}
                        _ => self.handle_breakpoint(&step)?,
                    }
                }
                match step {
                    VncCmd::Type(ref text) => {
                        for ch in text.chars() {
                            if ch == '\n' {
                                self.vnc.send_key_event(true, 0xff0d)?;
                                self.vnc.send_key_event(false, 0xff0d)?;
                            } else if ch.is_uppercase() {
                                self.vnc.send_key_event(true, 0xffe1)?;
                                self.vnc.send_key_event(true, 0x01000000 + ch as u32)?;
                                self.vnc.send_key_event(false, 0x01000000 + ch as u32)?;
                                self.vnc.send_key_event(false, 0xffe1)?;
                            } else {
                                match ch {
                                    '~' | '!' | '@' | '#' | '$' | '%' | '^' | '&' | '*' | '('
                                    | ')' | '_' | '+' | '{' | '}' | '|' | ':' | '"' | '<' | '>'
                                    | '?' => {
                                        self.vnc.send_key_event(true, 0xffe1)?;
                                        self.vnc.send_key_event(true, 0x01000000 + ch as u32)?;
                                        self.vnc.send_key_event(false, 0x01000000 + ch as u32)?;
                                        self.vnc.send_key_event(false, 0xffe1)?;
                                    }
                                    _ => {
                                        self.vnc.send_key_event(true, 0x01000000 + ch as u32)?;
                                        self.vnc.send_key_event(false, 0x01000000 + ch as u32)?;
                                    }
                                }
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    VncCmd::Wait(duration) => {
                        debug!("Waiting {} seconds", &duration);
                        std::thread::sleep(Duration::from_secs(duration));
                    }
                    VncCmd::WaitScreen(hash) => {
                        debug!("Waiting for screen hash to equal: {}", &hash);

                        let timeout_secs = crate::builder::serial::idle_timeout_secs();
                        // The poll interval jitters between 500ms and 1000ms, so
                        // convert the timeout using the ~750ms average.
                        let max_idle_polls = timeout_secs * 1000 / 750;

                        // Track the screen hash over time because we should
                        // exit if nothing happens for a really long time.
                        let mut running_hash = String::new();
                        let mut running_count = 0u64;
                        let mut total_count = 0;

                        loop {
                            total_count += 1;
                            running_count += 1;

                            std::thread::sleep(Duration::from_millis(
                                rand::rng().random_range(500..1000),
                            ));

                            let screenshot = self.screenshot()?;
                            if screenshot.hash() == hash {
                                debug!(total_count, "Finished screen wait");

                                // Don't continue immediately
                                std::thread::sleep(Duration::from_secs(1));
                                break;
                            } else if screenshot.hash() == running_hash {
                                if running_count > max_idle_polls {
                                    // Write out the screen that's frozen
                                    screenshot.write_png(Path::new("screenshots/frozen.png"))?;
                                    bail!("Screen has not changed in {timeout_secs} sec");
                                }
                            } else {
                                running_hash = screenshot.hash();
                                running_count = 0;
                            }
                        }
                    }
                    VncCmd::WaitScreenRect(hash, top, left, width, height) => {
                        debug!("Waiting for screen hash to equal: {}", &hash);
                        loop {
                            std::thread::sleep(Duration::from_secs(1));
                            match self.screenshot()?.trim(vnc::Rect {
                                top,
                                left,
                                width,
                                height,
                            }) {
                                Ok(screenshot) => {
                                    if screenshot.hash() == hash {
                                        // Wait a few before continuing
                                        std::thread::sleep(Duration::from_secs(1));
                                        break;
                                    }
                                }
                                // If the trim failed, the screen may not be the right size yet
                                Err(_) => continue,
                            }
                        }
                    }
                    VncCmd::Enter => {
                        self.vnc.send_key_event(true, 0xff0d)?;
                        self.vnc.send_key_event(false, 0xff0d)?;
                    }
                    VncCmd::Tab => {
                        self.vnc.send_key_event(true, 0xff09)?;
                        self.vnc.send_key_event(false, 0xff09)?;
                    }
                    VncCmd::Spacebar => {
                        self.vnc.send_key_event(true, 0x0020)?;
                        self.vnc.send_key_event(false, 0x0020)?;
                    }
                    VncCmd::LeftSuper => {
                        self.vnc.send_key_event(true, 0xffeb)?;
                        self.vnc.send_key_event(false, 0xffeb)?;
                    }
                    VncCmd::Escape => {
                        self.vnc.send_key_event(true, 0xff1b)?;
                        self.vnc.send_key_event(false, 0xff1b)?;
                    }
                    VncCmd::WaitTextOcr(pattern) => {
                        let re = regex::Regex::new(&pattern)?;
                        debug!("Waiting for text matching: {}", &pattern);

                        let mut total_count = 0u64;
                        loop {
                            total_count += 1;
                            std::thread::sleep(Duration::from_millis(
                                rand::rng().random_range(500..1000),
                            ));

                            let screenshot = self.screenshot()?;
                            let rgb = screenshot.to_ocr_rgb();
                            let ocr_engine = self.ocr_engine()?;
                            let input = ocr_engine.prepare_input(ocrs::ImageSource::from_bytes(
                                &rgb,
                                (screenshot.width as u32, screenshot.height as u32),
                            )?)?;
                            let text = ocr_engine.get_text(&input)?;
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
                        serial.wait_for_match(&pattern)?;
                    }
                }
                if self.record {
                    self.screenshot()?
                        .write_png(Path::new(&format!("screenshots/{cmd_number}.png")))?;
                }
            }
        }
        Ok(())
    }
}

pub mod macros {

    /// Spawn a temporary SSH server on the VM.
    #[macro_export]
    macro_rules! ssh_server {
        ($port:expr) => {
            todo!()
        };
    }

    #[macro_export]
    macro_rules! upload {
        ($port:expr) => {
            todo!()
        };
    }

    #[macro_export]
    macro_rules! enter {
        ($text:expr) => {
            vec![
                $crate::builder::vnc::VncCmd::Type($text.to_string()),
                $crate::builder::vnc::VncCmd::Enter,
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
        () => {
            vec![
                $crate::builder::vnc::VncCmd::Enter,
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
    }

    #[macro_export]
    macro_rules! spacebar {
        () => {
            vec![
                $crate::builder::vnc::VncCmd::Spacebar,
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
    }

    #[macro_export]
    macro_rules! escape {
        () => {
            vec![
                $crate::builder::vnc::VncCmd::Escape,
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
    }

    #[macro_export]
    macro_rules! tab {
        ($text:expr) => {
            vec![
                $crate::builder::vnc::VncCmd::Type($text.to_string()),
                $crate::builder::vnc::VncCmd::Tab,
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
        };
        () => {
            vec![
                $crate::builder::vnc::VncCmd::Tab,
                $crate::builder::vnc::VncCmd::Wait(2),
            ]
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
                $crate::builder::vnc::VncCmd::LeftSuper,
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
            vec![$crate::builder::vnc::VncCmd::WaitTextOcr($pattern.to_string())]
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
