//! Bridges a VM's VNC display to a client of `/v1/vms/{id}/display`, which
//! can't speak VNC itself (the web UI runs in a browser).
//!
//! The bridge keeps a copy of the screen, and after each VNC frame sends the
//! part that changed as a PNG ([`DISPLAY_UPDATE`]). Input from the client is
//! passed on as VNC key and pointer events.

use crate::builder::{
    session::BuildSession,
    vnc::{self, VncConnection, VncScreenshot},
};
use anyhow::Result;
use goldboot::registry::protocol::{DISPLAY_RESIZE, DISPLAY_UPDATE, DisplayInput};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use tracing::{debug, warn};

/// The shortest time between frames, which caps them at 20 per second.
const FRAME_INTERVAL: Duration = Duration::from_millis(50);

/// The message announcing a new screen size.
pub fn resize_message(width: u16, height: u16) -> Vec<u8> {
    let mut message = vec![DISPLAY_RESIZE];
    message.extend_from_slice(&width.to_be_bytes());
    message.extend_from_slice(&height.to_be_bytes());
    message
}

/// The message carrying the given part of the screen.
pub fn update_message(screen: &VncScreenshot, rect: ::vnc::Rect) -> Result<Vec<u8>> {
    let mut message = vec![DISPLAY_UPDATE];
    for value in [rect.left, rect.top, rect.width, rect.height] {
        message.extend_from_slice(&value.to_be_bytes());
    }
    message.extend_from_slice(&screen.trim(rect)?.to_png()?);
    Ok(message)
}

/// Copy pixels the VNC server sent into the screen. Parts that fall outside
/// it are dropped.
fn put_pixels(screen: &mut VncScreenshot, rect: ::vnc::Rect, pixels: &[u8]) {
    const BPP: usize = 4;
    let width = rect.width as usize;
    let left = rect.left as usize;
    if left >= screen.width as usize {
        return;
    }
    let copy = width.min(screen.width as usize - left) * BPP;
    for y in 0..rect.height as usize {
        let row = rect.top as usize + y;
        let src = y * width * BPP;
        if row >= screen.height as usize || src + copy > pixels.len() {
            break;
        }
        let dst = (row * screen.width as usize + left) * BPP;
        screen.data[dst..dst + copy].copy_from_slice(&pixels[src..src + copy]);
    }
}

/// The smallest rectangle covering both, clipped to the screen.
fn union(a: Option<::vnc::Rect>, b: ::vnc::Rect, screen: &VncScreenshot) -> Option<::vnc::Rect> {
    let right = (b.left as u32 + b.width as u32).min(screen.width as u32);
    let bottom = (b.top as u32 + b.height as u32).min(screen.height as u32);
    if b.left as u32 >= right || b.top as u32 >= bottom {
        return a;
    }
    let (left, top, right, bottom) = match a {
        Some(a) => (
            a.left.min(b.left),
            a.top.min(b.top),
            (a.left as u32 + a.width as u32).max(right),
            (a.top as u32 + a.height as u32).max(bottom),
        ),
        None => (b.left, b.top, right, bottom),
    };
    Some(::vnc::Rect {
        left,
        top,
        width: (right - left as u32) as u16,
        height: (bottom - top as u32) as u16,
    })
}

fn blank(width: u16, height: u16) -> VncScreenshot {
    VncScreenshot {
        data: vec![0; width as usize * height as usize * 4],
        width,
        height,
    }
}

fn full(screen: &VncScreenshot) -> ::vnc::Rect {
    ::vnc::Rect {
        left: 0,
        top: 0,
        width: screen.width,
        height: screen.height,
    }
}

fn apply(client: &mut ::vnc::Client, input: DisplayInput) -> Result<()> {
    match input {
        DisplayInput::Key { keysym, down } => client.send_key_event(down, keysym)?,
        DisplayInput::Pointer { x, y, buttons } => client.send_pointer_event(buttons, x, y)?,
        DisplayInput::Chord { keys } => match vnc::parse_chord(&keys) {
            Ok(keys) => {
                for key in &keys {
                    client.send_key_event(true, *key)?;
                }
                for key in keys.iter().rev() {
                    client.send_key_event(false, *key)?;
                }
            }
            Err(e) => warn!("Ignoring display input: {e:#}"),
        },
    }
    Ok(())
}

/// Serve one client of the display of the VM listening on the given VNC
/// port, until the client goes away (`input` disconnects or `output`
/// closes) or the VM does.
pub fn bridge(
    port: u16,
    input: mpsc::Receiver<DisplayInput>,
    output: tokio::sync::mpsc::Sender<Vec<u8>>,
) -> Result<()> {
    // A connection of its own, shared with any other viewer
    let VncConnection {
        vnc: mut client,
        width,
        height,
        ..
    } = VncConnection::new("127.0.0.1", port, BuildSession::new(false))?;
    debug!(port, width, height, "Display client connected");

    let send = |message: Vec<u8>| output.blocking_send(message).is_ok();

    let mut screen = blank(width, height);
    if !send(resize_message(width, height)) {
        return Ok(());
    }
    client.request_update(full(&screen), false)?;
    let mut requested = Instant::now();
    let mut pending = true;
    let mut dirty = None;

    loop {
        let mut idle = true;

        loop {
            match input.try_recv() {
                Ok(event) => {
                    idle = false;
                    apply(&mut client, event)?;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
            }
        }

        while let Some(event) = client.poll_event() {
            idle = false;
            match event {
                ::vnc::client::Event::Resize(width, height) => {
                    screen = blank(width, height);
                    dirty = None;
                    if !send(resize_message(width, height)) {
                        return Ok(());
                    }
                    client.request_update(full(&screen), false)?;
                    requested = Instant::now();
                    pending = true;
                }
                ::vnc::client::Event::PutPixels(rect, pixels) => {
                    put_pixels(&mut screen, rect, &pixels);
                    dirty = union(dirty, rect, &screen);
                }
                ::vnc::client::Event::EndOfFrame => {
                    if let Some(rect) = dirty.take() {
                        if !send(update_message(&screen, rect)?) {
                            return Ok(());
                        }
                    }
                    pending = false;
                }
                // The VM is gone
                ::vnc::client::Event::Disconnected(_) => return Ok(()),
                _ => {}
            }
        }

        // QEMU answers an incremental request once something changes
        if !pending && requested.elapsed() >= FRAME_INTERVAL {
            client.request_update(full(&screen), true)?;
            requested = Instant::now();
            pending = true;
        }

        if idle {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: u16, top: u16, width: u16, height: u16) -> ::vnc::Rect {
        ::vnc::Rect {
            left,
            top,
            width,
            height,
        }
    }

    #[test]
    fn pixels_land_where_they_belong() {
        let mut screen = blank(4, 3);
        // A 2x2 square at (1, 1), each pixel's blue byte numbering it
        let pixels: Vec<u8> = (1..=4u8).flat_map(|n| [n, 0, 0, 0]).collect();
        put_pixels(&mut screen, rect(1, 1, 2, 2), &pixels);
        let blues: Vec<u8> = screen.data.chunks(4).map(|p| p[0]).collect();
        assert_eq!(blues, [0, 0, 0, 0, 0, 1, 2, 0, 0, 3, 4, 0]);

        // Anything past the edge is dropped
        put_pixels(&mut screen, rect(3, 2, 2, 2), &pixels);
        let blues: Vec<u8> = screen.data.chunks(4).map(|p| p[0]).collect();
        assert_eq!(blues, [0, 0, 0, 0, 0, 1, 2, 0, 0, 3, 4, 1]);
        put_pixels(&mut screen, rect(9, 0, 2, 2), &pixels);
    }

    #[test]
    fn dirty_rectangles_merge_within_the_screen() {
        let screen = blank(100, 50);
        let dirty = union(None, rect(10, 10, 5, 5), &screen);
        assert_eq!(dirty, Some(rect(10, 10, 5, 5)));
        let dirty = union(dirty, rect(0, 20, 2, 40), &screen);
        assert_eq!(dirty, Some(rect(0, 10, 15, 40)));
        // Entirely off screen changes nothing
        assert_eq!(union(dirty, rect(200, 0, 5, 5), &screen), dirty);
    }

    #[test]
    fn messages_carry_their_geometry() {
        assert_eq!(resize_message(1024, 768), [DISPLAY_RESIZE, 4, 0, 3, 0]);

        let screen = blank(8, 8);
        let message = update_message(&screen, rect(1, 2, 3, 4)).unwrap();
        assert_eq!(&message[..9], [DISPLAY_UPDATE, 0, 1, 0, 2, 0, 3, 0, 4]);
        assert_eq!(&message[9..13], b"\x89PNG");
    }
}
