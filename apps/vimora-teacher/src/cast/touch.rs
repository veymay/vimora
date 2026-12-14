//! Touches on the board, turned into the teacher's mouse: a tap clicks, a quick drag scrolls, a
//! finger held still and then moved drags, and a long press is the right button.

use std::io::Read;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use vimora_core::input::Injector;
use vimora_core::protocol::{InputEvent, MouseButton};

/// The board reports positions on a picture of this size, whatever its real one is.
const BOARD: (f32, f32) = (1280.0, 720.0);
/// Movement (share of the height) that still counts as holding still.
const STILL: f32 = 0.012;
const HOLD: Duration = Duration::from_millis(450);
const LONG_PRESS: Duration = Duration::from_millis(800);
/// How far the page moves for each step of the finger.
const SCROLL_SPEED: f32 = 0.2;

/// Something to do with the mouse; positions and distances are shares of the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Move {
    To(f32, f32),
    Left(bool),
    Right(bool),
    /// Positive is right and down.
    Scroll(f32, f32),
}

pub type Pointer = Box<dyn FnMut(Move) + Send>;

/// A pointer on X11.
pub fn x11_pointer() -> Option<Pointer> {
    let mut injector = Injector::new()
        .inspect_err(|e| tracing::warn!("cast touch: {e:#}"))
        .ok()?;
    // The wheel moves in notches: keep what is left over.
    let mut left = (0.0f32, 0.0f32);
    Some(Box::new(move |m| {
        const NOTCH: f32 = 0.04;
        let button = |button, down| InputEvent::MouseButton { button, down };
        let event = match m {
            Move::To(x, y) => InputEvent::MouseMove { x, y },
            Move::Left(down) => button(MouseButton::Left, down),
            Move::Right(down) => button(MouseButton::Right, down),
            Move::Scroll(dx, dy) => {
                left = (left.0 + dx, left.1 + dy);
                let (nx, ny) = ((left.0 / NOTCH).trunc(), (left.1 / NOTCH).trunc());
                if nx == 0.0 && ny == 0.0 {
                    return;
                }
                left = (left.0 - nx * NOTCH, left.1 - ny * NOTCH);
                // The injector counts upwards and leftwards as positive.
                InputEvent::Scroll { dx: -nx, dy: -ny }
            }
        };
        let _ = injector.inject(&event);
    }))
}

#[derive(Default)]
enum Finger {
    #[default]
    Up,
    Resting {
        at: (f32, f32),
        since: Instant,
    },
    Scrolling((f32, f32)),
    Dragging,
}

#[derive(Default)]
struct Gesture {
    finger: Finger,
}

impl Gesture {
    /// `action`: 0 finger down, 1 up, 2 moved.
    fn event(&mut self, action: i64, x: f32, y: f32, now: Instant, out: &mut Pointer) {
        match (action, std::mem::take(&mut self.finger)) {
            (0, before) => {
                if matches!(before, Finger::Dragging) {
                    out(Move::Left(false)); // the lift got lost
                }
                out(Move::To(x, y));
                self.finger = Finger::Resting {
                    at: (x, y),
                    since: now,
                };
            }
            (2, Finger::Resting { at, since }) => {
                if (x - at.0).abs().max((y - at.1).abs()) < STILL {
                    self.finger = Finger::Resting { at, since };
                } else if now.duration_since(since) >= HOLD {
                    out(Move::To(at.0, at.1));
                    out(Move::Left(true));
                    out(Move::To(x, y));
                    self.finger = Finger::Dragging;
                } else {
                    self.finger = Finger::Scrolling((x, y));
                }
            }
            (2, Finger::Scrolling((px, py))) => {
                // The page follows the finger.
                out(Move::Scroll(
                    (px - x) * SCROLL_SPEED,
                    (py - y) * SCROLL_SPEED,
                ));
                self.finger = Finger::Scrolling((x, y));
            }
            (2, Finger::Dragging) => {
                out(Move::To(x, y));
                self.finger = Finger::Dragging;
            }
            (1, Finger::Resting { at, since }) => {
                out(Move::To(at.0, at.1));
                let button = if now.duration_since(since) >= LONG_PRESS {
                    Move::Right
                } else {
                    Move::Left
                };
                out(button(true));
                out(button(false));
            }
            (1, Finger::Dragging) => out(Move::Left(false)),
            (_, other) => self.finger = other,
        }
    }

    fn release(&mut self, out: &mut Pointer) {
        if matches!(std::mem::take(&mut self.finger), Finger::Dragging) {
            out(Move::Left(false));
        }
    }
}

/// One message of the board: `{"mouse_action":…,"x":…,"y":…}` (numbers or numbers in quotes).
fn parse(object: &[u8]) -> Option<(i64, f32, f32)> {
    let v: serde_json::Value = serde_json::from_slice(object).ok()?;
    let number = |key: &str| {
        let v = v.get(key)?;
        v.as_f64().or_else(|| v.as_str()?.parse().ok())
    };
    Some((
        number("mouse_action")? as i64,
        (number("x")? as f32 / BOARD.0).clamp(0.0, 1.0),
        (number("y")? as f32 / BOARD.1).clamp(0.0, 1.0),
    ))
}

/// Takes the next `{…}` out of the buffer (the messages are flat objects).
fn next_object(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let end = buf.iter().position(|b| *b == b'}')?;
    let mut object: Vec<u8> = buf.drain(..=end).collect();
    let start = object.iter().position(|b| *b == b'{')?;
    object.drain(..start);
    Some(object)
}

pub fn listen(mut sock: TcpStream, mut pointer: Pointer, done: Arc<AtomicBool>) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
    std::thread::spawn(move || {
        let mut gesture = Gesture::default();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while !done.load(Ordering::Relaxed) {
            match sock.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if super::engine::timed_out(&e) => continue,
                Err(_) => break,
            }
            while let Some(object) = next_object(&mut buf) {
                if let Some((action, x, y)) = parse(&object) {
                    gesture.event(action, x, y, Instant::now(), &mut pointer);
                }
            }
            if buf.len() > 64 * 1024 {
                buf.clear();
            }
        }
        gesture.release(&mut pointer);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn play(steps: &[(i64, f32, f32, u64)]) -> Vec<Move> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let mut out: Pointer = Box::new(move |m| log.lock().unwrap().push(m));
        let start = Instant::now();
        let mut g = Gesture::default();
        for &(a, x, y, ms) in steps {
            g.event(a, x, y, start + Duration::from_millis(ms), &mut out);
        }
        let v = seen.lock().unwrap().clone();
        v
    }

    #[test]
    fn a_tap_clicks_and_a_long_press_is_the_right_button() {
        let tap = play(&[(0, 0.5, 0.5, 0), (1, 0.5, 0.5, 100)]);
        assert_eq!(tap[tap.len() - 2..], [Move::Left(true), Move::Left(false)]);
        let long = play(&[(0, 0.5, 0.5, 0), (1, 0.5, 0.5, 900)]);
        assert_eq!(
            long[long.len() - 2..],
            [Move::Right(true), Move::Right(false)]
        );
    }

    #[test]
    fn a_quick_drag_scrolls_and_a_held_one_drags() {
        let scroll = play(&[(0, 0.5, 0.5, 0), (2, 0.5, 0.4, 50), (2, 0.5, 0.3, 80)]);
        assert!(matches!(scroll.last(), Some(Move::Scroll(_, dy)) if *dy > 0.0));
        assert!(!scroll.contains(&Move::Left(true)));
        let drag = play(&[(0, 0.5, 0.5, 0), (2, 0.6, 0.5, 600), (1, 0.6, 0.5, 700)]);
        assert!(drag.contains(&Move::Left(true)));
        assert_eq!(drag.last(), Some(&Move::Left(false)));
    }

    #[test]
    fn messages_are_read_even_when_they_arrive_joined() {
        let mut buf =
            br#"{"mouse_action":"0","x":"640","y":360}{"mouse_action":1,"x":0,"y":0}"#.to_vec();
        let a = next_object(&mut buf).and_then(|o| parse(&o));
        assert_eq!(a, Some((0, 0.5, 0.5)));
        let b = next_object(&mut buf).and_then(|o| parse(&o));
        assert_eq!(b, Some((1, 0.0, 0.0)));
        assert_eq!(next_object(&mut buf), None);
    }
}
