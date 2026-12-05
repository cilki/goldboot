//! A test VM's screen as streamed over its display WebSocket
//! (`/v1/vms/{id}/display`), and the keyboard input sent back.

use crate::registry::protocol::{DISPLAY_RESIZE, DISPLAY_UPDATE};

/// Pointer button bits of `DisplayInput::Pointer`.
pub const BUTTON_LEFT: u8 = 1;
pub const BUTTON_MIDDLE: u8 = 2;
pub const BUTTON_RIGHT: u8 = 4;
pub const WHEEL_UP: u8 = 8;
pub const WHEEL_DOWN: u8 = 16;

/// A copy of a VM's screen as RGBA, kept up to date from the messages of
/// its display.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Framebuffer {
    /// Apply a message of the display.
    pub fn apply(&mut self, message: &[u8]) -> Result<(), String> {
        let field = |n: usize| -> Result<u32, String> {
            message
                .get(1 + n * 2..3 + n * 2)
                .map(|b| u16::from_be_bytes([b[0], b[1]]) as u32)
                .ok_or_else(|| "truncated display message".to_string())
        };
        match message.first() {
            Some(&DISPLAY_RESIZE) => {
                self.width = field(0)?;
                self.height = field(1)?;
                self.rgba = vec![0; (self.width * self.height * 4) as usize];
                // Opaque black until the first update
                for pixel in self.rgba.as_chunks_mut::<4>().0 {
                    pixel[3] = 255;
                }
                Ok(())
            }
            Some(&DISPLAY_UPDATE) => {
                let (left, top, width, height) = (field(0)?, field(1)?, field(2)?, field(3)?);
                let rgb = decode_png(&message[9..], width, height)?;
                if left + width > self.width || top + height > self.height {
                    return Err("display update outside the screen".into());
                }
                for y in 0..height {
                    let src = &rgb[(y * width * 3) as usize..((y + 1) * width * 3) as usize];
                    let start = (((top + y) * self.width + left) * 4) as usize;
                    let dst = &mut self.rgba[start..start + (width * 4) as usize];
                    for (to, from) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<3>().0)
                    {
                        *to = [from[0], from[1], from[2], 255];
                    }
                }
                Ok(())
            }
            _ => Err("unknown display message".into()),
        }
    }

    pub fn to_pixels(&self) -> slint::SharedPixelBuffer<slint::Rgba8Pixel> {
        slint::SharedPixelBuffer::clone_from_slice(&self.rgba, self.width, self.height)
    }
}

/// The point of a screen under a point of an area the screen is shown in,
/// scaled to fit and centered (Slint's `image-fit: contain`). `None` outside
/// the screen.
pub fn point(
    (width, height): (u32, u32),
    x: f32,
    y: f32,
    area_width: f32,
    area_height: f32,
) -> Option<(u16, u16)> {
    if width == 0 || height == 0 || area_width <= 0.0 || area_height <= 0.0 {
        return None;
    }
    let scale = (area_width / width as f32).min(area_height / height as f32);
    let x = (x - (area_width - width as f32 * scale) / 2.0) / scale;
    let y = (y - (area_height - height as f32 * scale) / 2.0) / scale;
    if x < 0.0 || y < 0.0 || x >= width as f32 || y >= height as f32 {
        return None;
    }
    Some((x as u16, y as u16))
}

/// Decode a PNG of the given size into packed RGB.
fn decode_png(png: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .map_err(|e| format!("invalid display update: {e}"))?;
    let mut buffer = vec![0; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut buffer)
        .map_err(|e| format!("invalid display update: {e}"))?;
    if info.width != width
        || info.height != height
        || info.color_type != png::ColorType::Rgb
        || info.bit_depth != png::BitDepth::Eight
    {
        return Err("display update doesn't match its geometry".into());
    }
    buffer.truncate(info.buffer_size());
    Ok(buffer)
}

/// Decode a screenshot into pixels Slint can show.
pub fn decode_screenshot(png: &[u8]) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buffer).ok()?;
    let pixels = info.width as usize * info.height as usize;
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => buffer[..pixels * 4].to_vec(),
        png::ColorType::Rgb => buffer[..pixels * 3]
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => buffer[..pixels * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => buffer[..pixels]
            .iter()
            .flat_map(|&p| [p, p, p, 255])
            .collect(),
        png::ColorType::Indexed => return None,
    };
    Some(slint::SharedPixelBuffer::clone_from_slice(
        &rgba,
        info.width,
        info.height,
    ))
}

/// The X11 keysym of a key, given the text Slint reports for it.
pub fn keysym(text: &str) -> Option<u32> {
    let mut chars = text.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return None;
    };
    Some(match ch {
        '\u{0008}' => 0xff08,              // BackSpace
        '\u{0009}' | '\u{0019}' => 0xff09, // Tab, BackTab (Shift is already down)
        '\u{000a}' => 0xff0d,              // Return
        '\u{001b}' => 0xff1b,              // Escape
        '\u{007f}' => 0xffff,              // Delete
        '\u{0010}' => 0xffe1,              // Shift_L
        '\u{0011}' => 0xffe3,              // Control_L
        '\u{0012}' => 0xffe9,              // Alt_L
        '\u{0013}' => 0xfe03,              // AltGr (ISO_Level3_Shift)
        '\u{0014}' => 0xffe5,              // Caps_Lock
        '\u{0015}' => 0xffe2,              // Shift_R
        '\u{0016}' => 0xffe4,              // Control_R
        '\u{0017}' => 0xffeb,              // Super_L
        '\u{0018}' => 0xffec,              // Super_R
        '\u{f700}' => 0xff52,              // Up
        '\u{f701}' => 0xff54,              // Down
        '\u{f702}' => 0xff51,              // Left
        '\u{f703}' => 0xff53,              // Right
        // F1 to F24
        '\u{f704}'..='\u{f71b}' => 0xffbe + (ch as u32 - 0xf704),
        '\u{f727}' => 0xff63, // Insert
        '\u{f729}' => 0xff50, // Home
        '\u{f72b}' => 0xff57, // End
        '\u{f72c}' => 0xff55, // Page_Up
        '\u{f72d}' => 0xff56, // Page_Down
        '\u{f72f}' => 0xff14, // Scroll_Lock
        '\u{f730}' => 0xff13, // Pause
        '\u{f731}' => 0xff61, // Print
        '\u{f735}' => 0xff67, // Menu
        // Latin-1 keysyms are their code points
        '\u{0020}'..='\u{007e}' | '\u{00a0}'..='\u{00ff}' => ch as u32,
        // Other keys Slint reports in the private use area have no keysym
        '\u{e000}'..='\u{f8ff}' => return None,
        ch if ch.is_control() => return None,
        ch => 0x0100_0000 + ch as u32,
    })
}

/// The keys held down on a VM's display, so each release matches its press
/// and nothing stays stuck down when the display loses focus.
#[derive(Debug, Default)]
pub struct Keyboard {
    down: Vec<u32>,
}

impl Keyboard {
    /// The keysym to press for the given key, if any.
    pub fn press(&mut self, text: &str) -> Option<u32> {
        let keysym = keysym(text)?;
        if !self.down.contains(&keysym) {
            self.down.push(keysym);
        }
        Some(keysym)
    }

    /// The keysym to release for the given key, if it was down. A letter
    /// pressed before Shift and released after it is reported in the other
    /// case, so that case is released instead.
    pub fn release(&mut self, text: &str) -> Option<u32> {
        let candidates = [
            keysym(text),
            keysym(&text.to_lowercase()),
            keysym(&text.to_uppercase()),
        ];
        let keysym = candidates
            .into_iter()
            .flatten()
            .find(|keysym| self.down.contains(keysym))?;
        self.down.retain(|k| *k != keysym);
        Some(keysym)
    }

    /// Release every key, most recently pressed first.
    pub fn release_all(&mut self) -> Vec<u32> {
        let mut keys = std::mem::take(&mut self.down);
        keys.reverse();
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A display update message carrying the given RGB pixels.
    fn update(left: u16, top: u16, width: u16, height: u16, rgb: &[u8]) -> Vec<u8> {
        let mut message = vec![DISPLAY_UPDATE];
        for value in [left, top, width, height] {
            message.extend_from_slice(&value.to_be_bytes());
        }
        let mut encoder = png::Encoder::new(&mut message, width as u32, height as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(rgb)
            .unwrap();
        message
    }

    #[test]
    fn framebuffers_follow_display_messages() {
        let mut screen = Framebuffer::default();
        screen.apply(&[DISPLAY_RESIZE, 0, 3, 0, 2]).unwrap();
        assert_eq!((screen.width, screen.height), (3, 2));
        assert_eq!(&screen.rgba[..4], [0, 0, 0, 255]);

        screen
            .apply(&update(1, 1, 2, 1, &[1, 2, 3, 4, 5, 6]))
            .unwrap();
        assert_eq!(&screen.rgba[12..16], [0, 0, 0, 255]);
        assert_eq!(&screen.rgba[16..], [1, 2, 3, 255, 4, 5, 6, 255]);

        assert!(screen.apply(&update(2, 1, 2, 1, &[0; 6])).is_err());
        assert!(screen.apply(&[DISPLAY_UPDATE, 0]).is_err());
        assert!(screen.apply(&[9]).is_err());
    }

    #[test]
    fn screenshots_decode_to_rgba() {
        let png = &update(0, 0, 2, 1, &[1, 2, 3, 4, 5, 6])[9..];
        let pixels = decode_screenshot(png).unwrap();
        assert_eq!((pixels.width(), pixels.height()), (2, 1));
        assert_eq!(pixels.as_bytes(), [1, 2, 3, 255, 4, 5, 6, 255].as_slice());
        assert!(decode_screenshot(b"not a png").is_none());
    }

    #[test]
    fn points_map_through_the_letterbox() {
        let screen = (800, 600);
        // Shown at half size, centered in a wider area
        assert_eq!(point(screen, 100.0, 0.0, 600.0, 300.0), Some((0, 0)));
        assert_eq!(point(screen, 300.0, 150.0, 600.0, 300.0), Some((400, 300)));
        assert_eq!(point(screen, 99.0, 10.0, 600.0, 300.0), None);
        assert_eq!(point(screen, 500.0, 10.0, 600.0, 300.0), None);
        assert_eq!(point((0, 0), 1.0, 1.0, 10.0, 10.0), None);
    }

    #[test]
    fn keys_map_to_keysyms() {
        assert_eq!(keysym("a"), Some('a' as u32));
        assert_eq!(keysym("A"), Some('A' as u32));
        assert_eq!(keysym("é"), Some(0xe9));
        assert_eq!(keysym("€"), Some(0x0100_20ac));
        assert_eq!(keysym("\n"), Some(0xff0d));
        assert_eq!(keysym("\u{f704}"), Some(0xffbe)); // F1
        assert_eq!(keysym("\u{f70f}"), Some(0xffc9)); // F12
        assert_eq!(keysym("\u{0011}"), Some(0xffe3)); // Control
        assert_eq!(keysym("\u{f72e}"), None);
        assert_eq!(keysym(""), None);
        assert_eq!(keysym("ab"), None);
    }

    #[test]
    fn releases_match_presses() {
        let mut keyboard = Keyboard::default();
        assert_eq!(keyboard.press("a"), Some('a' as u32));
        assert_eq!(keyboard.press("\u{0010}"), Some(0xffe1));
        // The letter comes back up shifted
        assert_eq!(keyboard.release("A"), Some('a' as u32));
        assert_eq!(keyboard.release("A"), None);
        assert_eq!(keyboard.press("x"), Some('x' as u32));
        assert_eq!(keyboard.release_all(), vec!['x' as u32, 0xffe1]);
        assert!(keyboard.release_all().is_empty());
    }
}
