//! A test VM's screen as streamed over its display WebSocket
//! (`/v1/vms/{id}/display`), and the keyboard input sent back.

use crate::registry::protocol::DisplayMessage;
use anyhow::{Context, Result, bail};
use png::Transformations;
use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Pointer button bits of `DisplayInput::Pointer`.
pub const BUTTON_LEFT: u8 = 1;
pub const BUTTON_MIDDLE: u8 = 2;
pub const BUTTON_RIGHT: u8 = 4;
pub const WHEEL_UP: u8 = 8;
pub const WHEEL_DOWN: u8 = 16;

/// Apply a message of a VM's display to a copy of its screen.
pub fn apply(screen: &mut SharedPixelBuffer<Rgba8Pixel>, message: &[u8]) -> Result<()> {
    match DisplayMessage::from_bytes(message).context("invalid display message")? {
        DisplayMessage::Resize { width, height } => {
            *screen = SharedPixelBuffer::new(width.into(), height.into());
            // Black until the first update
            screen.make_mut_slice().fill(Rgba8Pixel::new(0, 0, 0, 255));
        }
        DisplayMessage::Update {
            left,
            top,
            width,
            height,
            png,
        } => {
            let (left, top) = (left as usize, top as usize);
            let (width, height) = (width as usize, height as usize);
            let part = decode_screenshot(&png)
                .filter(|part| (part.width() as usize, part.height() as usize) == (width, height))
                .context("display update without a picture of its size")?;
            let stride = screen.width() as usize;
            if left + width > stride || top + height > screen.height() as usize {
                bail!("display update outside the screen");
            }
            for (to, from) in screen
                .make_mut_slice()
                .chunks_exact_mut(stride)
                .skip(top)
                .zip(part.as_slice().chunks_exact(width))
            {
                to[left..left + width].copy_from_slice(from);
            }
        }
    }
    Ok(())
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

/// Decode a PNG from the registry, which only makes RGB ones, into pixels
/// Slint can show.
pub fn decode_screenshot(png: &[u8]) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(Transformations::normalize_to_color8() | Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    if reader.output_color_type() != (png::ColorType::Rgba, png::BitDepth::Eight) {
        return None;
    }
    let (width, height) = reader.info().size();
    let mut pixels = SharedPixelBuffer::new(width, height);
    reader.next_frame(pixels.make_mut_bytes()).ok()?;
    Some(pixels)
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

    fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(rgb)
            .unwrap();
        png
    }

    #[test]
    fn screens_follow_display_messages() {
        let mut screen = SharedPixelBuffer::new(0, 0);
        let resize = DisplayMessage::Resize {
            width: 3,
            height: 2,
        };
        apply(&mut screen, &resize.to_bytes().unwrap()).unwrap();
        assert_eq!((screen.width(), screen.height()), (3, 2));
        assert_eq!(screen.as_bytes(), [0, 0, 0, 255].repeat(6));

        let mut update = |left, width, png| {
            let update = DisplayMessage::Update {
                left,
                top: 1,
                width,
                height: 1,
                png,
            };
            apply(&mut screen, &update.to_bytes().unwrap())
        };
        update(1, 2, png(2, 1, &[1, 2, 3, 4, 5, 6])).unwrap();
        // Outside the screen, of another size, and not a picture at all
        assert!(update(2, 2, png(2, 1, &[0; 6])).is_err());
        assert!(update(0, 2, png(1, 1, &[0; 3])).is_err());
        assert!(update(0, 2, b"not a png".to_vec()).is_err());

        assert_eq!(screen.as_bytes()[..16], [0, 0, 0, 255].repeat(4));
        assert_eq!(screen.as_bytes()[16..], [1, 2, 3, 255, 4, 5, 6, 255]);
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
