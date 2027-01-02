//! The console of a test VM: its screen, streamed over the display
//! WebSocket, and the keyboard and pointer input sent back.

use super::display::{self, Keyboard};
use crate::registry::{Client, protocol::DisplayInput};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use tracing::debug;
use tungstenite::Message;

/// How long a read waits before the thread looks for input to send
const POLL: Duration = Duration::from_millis(15);

/// The fewest milliseconds between two frames passed to the UI
const FRAME_INTERVAL: Duration = Duration::from_millis(30);

/// What the display's thread reports.
pub enum Update {
    Frame(SharedPixelBuffer<Rgba8Pixel>),
    Status(String),
    /// The display is gone, though the console wasn't closed: the VM is
    /// over, unless this says why the connection failed
    Closed(Option<String>),
}

/// An open console. Dropping it closes the display.
pub struct Session {
    pub id: String,
    input: mpsc::Sender<DisplayInput>,
    keyboard: Keyboard,
    /// Pointer buttons held down
    buttons: u8,
    /// Size of the VM's screen
    pub screen: (u32, u32),
    /// Whether Right Ctrl went down with no other key since, so releasing
    /// it leaves the console
    host_key: bool,
}

impl Session {
    /// Connect to a VM's display. `update` is called on the display's thread.
    pub fn open(client: Arc<Client>, id: String, update: impl Fn(Update) + Send + 'static) -> Self {
        let (input, input_rx) = mpsc::channel();
        let vm = id.clone();
        std::thread::spawn(move || {
            let failure = match run(&client, &vm, input_rx, &update) {
                Ok(true) => return,
                Ok(false) => None,
                Err(e) => Some(format!("{e:#}")),
            };
            debug!(vm, ?failure, "Display closed");
            update(Update::Closed(failure));
        });
        Self {
            id,
            input,
            keyboard: Keyboard::default(),
            buttons: 0,
            screen: (0, 0),
            host_key: false,
        }
    }

    fn send(&self, input: DisplayInput) {
        let _ = self.input.send(input);
    }

    /// Press or release a key. Returns true when Right Ctrl was tapped on its
    /// own, asking to leave the console.
    pub fn key(&mut self, text: &str, down: bool) -> bool {
        const CTRL: &str = "\u{0011}";
        const RIGHT_CTRL: &str = "\u{0016}";
        // Some backends report Right Ctrl as Ctrl too, so that one doesn't
        // count as another key
        let leave = match (down, text) {
            (true, RIGHT_CTRL) => {
                self.host_key = true;
                false
            }
            (true, CTRL) => false,
            (true, _) => {
                self.host_key = false;
                false
            }
            (false, RIGHT_CTRL) => std::mem::take(&mut self.host_key),
            (false, _) => false,
        };

        let keysym = if down {
            self.keyboard.press(text)
        } else {
            self.keyboard.release(text)
        };
        if let Some(keysym) = keysym {
            self.send(DisplayInput::Key { keysym, down });
        }
        leave
    }

    pub fn chord(&self, keys: &str) {
        self.send(DisplayInput::Chord {
            keys: keys.to_string(),
        });
    }

    /// Release every key held down, e.g. when the console loses the focus.
    pub fn release_keys(&mut self) {
        self.host_key = false;
        for keysym in self.keyboard.release_all() {
            self.send(DisplayInput::Key {
                keysym,
                down: false,
            });
        }
    }

    /// The pointer moved (kind 0), or a button went down (1) or up (2).
    pub fn pointer(&mut self, x: f32, y: f32, width: f32, height: f32, kind: i32, button: i32) {
        self.host_key = false;
        let button = match button {
            1 => display::BUTTON_LEFT,
            2 => display::BUTTON_MIDDLE,
            4 => display::BUTTON_RIGHT,
            _ => 0,
        };
        match kind {
            1 => self.buttons |= button,
            2 => self.buttons &= !button,
            _ => {}
        }
        if let Some((x, y)) = display::point(self.screen, x, y, width, height) {
            self.send(DisplayInput::Pointer {
                x,
                y,
                buttons: self.buttons,
            });
        }
    }

    pub fn scroll(&mut self, x: f32, y: f32, width: f32, height: f32, delta: f32) {
        let Some((x, y)) = display::point(self.screen, x, y, width, height) else {
            return;
        };
        // A wheel notch is a press and release of its button
        let wheel = if delta > 0.0 {
            display::WHEEL_UP
        } else {
            display::WHEEL_DOWN
        };
        for buttons in [self.buttons | wheel, self.buttons] {
            self.send(DisplayInput::Pointer { x, y, buttons });
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.release_keys();
    }
}

/// Pass the display's screen to the UI and the UI's input to the display
/// until either side closes it. Returns whether the UI did.
fn run(
    client: &Client,
    id: &str,
    input: mpsc::Receiver<DisplayInput>,
    update: &impl Fn(Update),
) -> anyhow::Result<bool> {
    let mut socket = client.open_display(id, POLL)?;
    update(Update::Status("Connected".into()));

    let mut screen = SharedPixelBuffer::new(0, 0);
    let mut dirty = false;
    let mut last_frame = Instant::now() - FRAME_INTERVAL;
    loop {
        match socket.read() {
            Ok(Message::Binary(bytes)) => {
                display::apply(&mut screen, &bytes)?;
                dirty = true;
            }
            Ok(Message::Close(_)) => return Ok(false),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        }

        if dirty && last_frame.elapsed() >= FRAME_INTERVAL && screen.width() > 0 {
            update(Update::Frame(screen.clone()));
            dirty = false;
            last_frame = Instant::now();
        }

        loop {
            match input.try_recv() {
                Ok(event) => {
                    let json = serde_json::to_string(&event)?;
                    socket.send(Message::Text(json.into()))?;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                // The console was closed
                Err(mpsc::TryRecvError::Disconnected) => {
                    let _ = socket.close(None);
                    return Ok(true);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> (Session, mpsc::Receiver<DisplayInput>) {
        let (input, rx) = mpsc::channel();
        let session = Session {
            id: "vm".into(),
            input,
            keyboard: Keyboard::default(),
            buttons: 0,
            screen: (0, 0),
            host_key: false,
        };
        (session, rx)
    }

    #[test]
    fn tapping_right_ctrl_leaves() {
        let (mut session, rx) = session();
        // As winit reports it: Ctrl and Right Ctrl both
        assert!(!session.key("\u{0011}", true));
        assert!(!session.key("\u{0016}", true));
        assert!(!session.key("\u{0011}", false));
        assert!(session.key("\u{0016}", false));
        // The VM saw the keys go down and up
        assert_eq!(rx.try_iter().count(), 4);

        // Not when it was held for a chord
        assert!(!session.key("\u{0016}", true));
        assert!(!session.key("c", true));
        assert!(!session.key("c", false));
        assert!(!session.key("\u{0016}", false));
    }
}
