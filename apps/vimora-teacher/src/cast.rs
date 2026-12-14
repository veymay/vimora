//! Wireless displays (Hisense / EShare smart boards): finds them on the network and mirrors the
//! screen to one (`engine`); closing the window (the program stays in the tray) does not end it.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(all(unix, not(target_os = "macos")))]
mod engine;
#[cfg(all(unix, not(target_os = "macos")))]
mod media;
#[cfg(all(unix, not(target_os = "macos")))]
mod portal;
#[cfg(all(unix, not(target_os = "macos")))]
mod sound;
#[cfg(all(unix, not(target_os = "macos")))]
mod touch;

const DISCOVERY_PORT: u16 = 48689;
const MAGIC: &str = "Hisense516Pro";
/// A board that has not answered for this long is taken off the list.
const FRESH: Duration = Duration::from_secs(12);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Board {
    pub name: String,
    pub ip: Ipv4Addr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
// Only the Linux engine goes through all of them.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub enum State {
    Connecting,
    Casting,
    /// Dropped, trying again (why).
    Reconnecting(String),
    Failed(String),
    Stopped,
}

/// The 50-byte probe: five big-endian numbers `[0, 0, 0, len(magic), 0]`, then the magic.
fn probe() -> [u8; 50] {
    let mut p = [0u8; 50];
    p[12..16].copy_from_slice(&(MAGIC.len() as u32).to_be_bytes());
    p[20..20 + MAGIC.len()].copy_from_slice(MAGIC.as_bytes());
    p
}

/// `Hisense516Pro:<name>:<control port>:<speaker port>:…` → the board's name.
fn parse_reply(data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(data);
    let parts: Vec<&str> = text.trim_end_matches('\0').trim().split(':').collect();
    (parts.len() >= 4 && parts[0] == MAGIC && !parts[1].is_empty()).then(|| parts[1].to_string())
}

#[derive(Default)]
struct Found {
    boards: BTreeMap<Ipv4Addr, (String, Instant)>,
    /// Every address a board ever answered from: asked directly as well, because Wi-Fi drops
    /// broadcasts now and then.
    known: std::collections::BTreeSet<Ipv4Addr>,
    /// The drawer looked at the list just now: keep asking the network.
    wanted: Option<Instant>,
    since: Option<Instant>,
}

fn discover(found: Arc<Mutex<Found>>) {
    let mut sock: Option<UdpSocket> = None;
    let mut last_probe: Option<Instant> = None;
    let mut buf = [0u8; 1024];
    loop {
        let wanted = found
            .lock()
            .unwrap()
            .wanted
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3));
        if !wanted {
            sock = None; // nobody is looking: leave the port free for others
            std::thread::sleep(Duration::from_millis(300));
            continue;
        }
        if sock.is_none() {
            // The board answers to the port asked from; its own client uses the same number.
            let s = UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT))
                .or_else(|_| UdpSocket::bind(("0.0.0.0", 0)));
            let Ok(s) = s else {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            };
            let _ = s.set_broadcast(true);
            let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
            sock = Some(s);
            last_probe = None;
        }
        let s = sock.as_ref().expect("bound above");
        if last_probe.is_none_or(|t| t.elapsed() > Duration::from_millis(700)) {
            last_probe = Some(Instant::now());
            let known: Vec<Ipv4Addr> = found.lock().unwrap().known.iter().copied().collect();
            for ip in vimora_core::net::broadcast_targets()
                .into_iter()
                .chain(known)
            {
                let _ = s.send_to(&probe(), (ip, DISCOVERY_PORT));
            }
        }
        if let Ok((n, SocketAddr::V4(from))) = s.recv_from(&mut buf) {
            if let Some(name) = parse_reply(&buf[..n]) {
                let mut f = found.lock().unwrap();
                f.known.insert(*from.ip());
                f.boards.insert(*from.ip(), (name, Instant::now()));
            }
        }
    }
}

struct Running {
    board: Board,
    paused: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
    stopping: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Running {
    #[cfg(all(unix, not(target_os = "macos")))]
    fn start(board: Board, sound_on_board: bool) -> Result<Running, String> {
        let shared = engine::Shared {
            state: Arc::new(Mutex::new(State::Connecting)),
            paused: Arc::default(),
            stop: Arc::default(),
        };
        let options = engine::Options {
            board: board.ip,
            sound_on_board,
            // Test aid: a test picture instead of the screen (no permission dialog).
            test_picture: std::env::var_os("VIMORA_CAST_TEST").is_some(),
        };
        let mine = shared.clone();
        let thread = std::thread::Builder::new()
            .name("cast".into())
            .spawn(move || engine::run(options, mine))
            .map_err(|e| e.to_string())?;
        Ok(Running {
            board,
            paused: shared.paused,
            state: shared.state,
            stopping: shared.stop,
            thread,
        })
    }

    #[cfg(not(all(unix, not(target_os = "macos"))))]
    fn start(_board: Board, _sound_on_board: bool) -> Result<Running, String> {
        Err("this computer's system cannot mirror to the board yet".into())
    }

    /// Asks the session to leave the board properly (it says goodbye to it).
    fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }
}

pub struct Manager {
    found: OnceLock<Arc<Mutex<Found>>>,
    session: Mutex<Option<Running>>,
    /// A cast that could not even start: the board and why.
    broken: Mutex<Option<(Board, String)>>,
    /// Desktop sound goes to the laptop instead of the board.
    sound_on_laptop: AtomicBool,
}

pub fn manager() -> &'static Manager {
    static M: OnceLock<Manager> = OnceLock::new();
    M.get_or_init(|| Manager {
        found: OnceLock::new(),
        session: Mutex::new(None),
        broken: Mutex::new(None),
        sound_on_laptop: AtomicBool::new(false),
    })
}

impl Manager {
    fn found(&self) -> &Arc<Mutex<Found>> {
        self.found.get_or_init(|| {
            let f: Arc<Mutex<Found>> = Arc::default();
            let thread = f.clone();
            std::thread::spawn(move || discover(thread));
            // A crashed run may have left its sound output behind.
            #[cfg(all(unix, not(target_os = "macos")))]
            std::thread::spawn(sound::remove_leftovers);
            f
        })
    }

    /// The boards heard lately, by name. Calling it keeps the search running.
    pub fn boards(&self) -> Vec<Board> {
        let mut f = self.found().lock().unwrap();
        if f.wanted
            .is_none_or(|t| t.elapsed() > Duration::from_secs(3))
        {
            f.since = Some(Instant::now());
        }
        f.wanted = Some(Instant::now());
        f.boards.retain(|_, (_, t)| t.elapsed() < FRESH);
        let mut list: Vec<Board> = f
            .boards
            .iter()
            .map(|(ip, (name, _))| Board {
                name: name.clone(),
                ip: *ip,
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name).then(a.ip.cmp(&b.ip)));
        list
    }

    /// Forgets the list and looks again.
    pub fn rescan(&self) {
        let mut f = self.found().lock().unwrap();
        f.boards.clear();
        f.since = Some(Instant::now());
    }

    /// Seconds since the search (re)started.
    pub fn scan_age(&self) -> f32 {
        self.found()
            .lock()
            .unwrap()
            .since
            .map_or(0.0, |t| t.elapsed().as_secs_f32())
    }

    /// The board being cast to (or tried), and how it is going.
    pub fn current(&self) -> Option<(Board, State)> {
        if let Some(r) = self.session.lock().unwrap().as_ref() {
            return Some((r.board.clone(), r.state.lock().unwrap().clone()));
        }
        self.broken
            .lock()
            .unwrap()
            .as_ref()
            .map(|(b, why)| (b.clone(), State::Failed(why.clone())))
    }

    /// Mirrors the screen to `board` (ending any other cast first).
    pub fn connect(&self, board: Board) {
        self.shutdown();
        *self.broken.lock().unwrap() = None;
        match Running::start(board.clone(), self.sound_on_board()) {
            Ok(r) => *self.session.lock().unwrap() = Some(r),
            Err(why) => {
                tracing::warn!("cast to {}: {why}", board.name);
                *self.broken.lock().unwrap() = Some((board, why));
            }
        }
    }

    pub fn sound_on_board(&self) -> bool {
        !self.sound_on_laptop.load(Ordering::Relaxed)
    }

    /// Moves the sound to the board or back; a running cast starts again with the new choice.
    pub fn set_sound_on_board(&self, on: bool) {
        self.sound_on_laptop.store(!on, Ordering::Relaxed);
        let running = self
            .session
            .lock()
            .unwrap()
            .as_ref()
            .map(|r| r.board.clone());
        if let Some(board) = running {
            self.connect(board);
        }
    }

    /// Is the board held on a still picture?
    pub fn paused(&self) -> bool {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|r| r.paused.load(Ordering::Relaxed))
    }

    /// Freezes the board on the current picture (to work unseen), or carries on.
    pub fn toggle_pause(&self) {
        if let Some(r) = self.session.lock().unwrap().as_ref() {
            r.paused.fetch_xor(true, Ordering::Relaxed);
        }
    }

    pub fn stop(&self) {
        *self.broken.lock().unwrap() = None;
        if let Some(r) = self.session.lock().unwrap().take() {
            r.stop();
        }
    }

    /// The program is quitting: the board is left before it goes.
    pub fn shutdown(&self) {
        let running = self.session.lock().unwrap().take();
        if let Some(r) = running {
            r.stop();
            for _ in 0..40 {
                if r.thread.is_finished() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_is_the_boards_50_bytes() {
        let p = probe();
        assert_eq!(&p[..12], &[0u8; 12]);
        assert_eq!(&p[12..16], &[0, 0, 0, 13]);
        assert_eq!(&p[20..33], b"Hisense516Pro");
        assert!(p[33..].iter().all(|b| *b == 0));
    }

    #[test]
    fn reads_a_real_reply_and_ignores_our_own_probe() {
        let r = b"Hisense516Pro:2-XONA:8121:25123:56789:sn=0x3001ff:8";
        assert_eq!(parse_reply(r).as_deref(), Some("2-XONA"));
        assert_eq!(parse_reply(&probe()), None);
        assert_eq!(parse_reply(b"Hisense516Pro:x"), None);
    }

    /// The whole session against a pretend board on this computer (needs GStreamer):
    /// `cargo test -p vimora-teacher pretend_board -- --ignored`
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    #[ignore]
    fn mirrors_a_test_picture_to_the_pretend_board() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let control = TcpListener::bind("127.0.0.1:51040").unwrap();
        let video = TcpListener::bind("127.0.0.1:51030").unwrap();
        let methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = methods.clone();
        std::thread::spawn(move || {
            let (mut c, _) = control.accept().unwrap();
            let mut chunk = [0u8; 4096];
            while let Ok(n @ 1..) = c.read(&mut chunk) {
                let text = String::from_utf8_lossy(&chunk[..n]).into_owned();
                seen.lock()
                    .unwrap()
                    .push(text.split(' ').next().unwrap_or("").to_string());
                let _ = c.write_all(b"RTSP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
        });
        let (keys, pictures) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (k, p) = (keys.clone(), pictures.clone());
        std::thread::spawn(move || {
            let (mut c, _) = video.accept().unwrap();
            let mut head = [0u8; 128];
            while c.read_exact(&mut head).is_ok() {
                let length = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
                let mut data = vec![0u8; length];
                if c.read_exact(&mut data).is_err() {
                    break;
                }
                assert!(data.starts_with(&[0, 0, 0, 1]), "not Annex-B");
                match u16::from_le_bytes([head[4], head[5]]) {
                    256 => k.fetch_add(1, Ordering::Relaxed),
                    _ => p.fetch_add(1, Ordering::Relaxed),
                };
            }
        });

        std::env::set_var("VIMORA_CAST_TEST", "1");
        manager().connect(Board {
            name: "pretend".into(),
            ip: Ipv4Addr::LOCALHOST,
        });
        let t0 = Instant::now();
        while !matches!(manager().current(), Some((_, State::Casting))) {
            assert!(
                t0.elapsed() < Duration::from_secs(20),
                "not casting: {:?}",
                manager().current()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_secs(5));
        let before = pictures.load(Ordering::Relaxed);
        assert!(before > 100, "only {before} pictures");
        assert!(keys.load(Ordering::Relaxed) >= 2);
        manager().toggle_pause();
        std::thread::sleep(Duration::from_millis(500));
        let held = pictures.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(pictures.load(Ordering::Relaxed), held, "not frozen");
        manager().toggle_pause();
        std::thread::sleep(Duration::from_secs(3));
        assert!(pictures.load(Ordering::Relaxed) > held, "did not carry on");
        manager().shutdown();
        let methods = methods.lock().unwrap();
        assert_eq!(methods.first().map(String::as_str), Some("SETUP"));
        assert!(methods.iter().any(|m| m == "OPTIONS"));
        assert_eq!(methods.last().map(String::as_str), Some("TEARDOWN"));
    }

    /// A test picture on a real board for a few seconds (never the screen):
    /// `VIMORA_CAST_BOARD=<ip> cargo test -p vimora-teacher real_board -- --ignored --nocapture`
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    #[ignore]
    fn mirrors_a_test_picture_to_a_real_board() {
        let Ok(ip) = std::env::var("VIMORA_CAST_BOARD") else {
            return;
        };
        std::env::set_var("VIMORA_CAST_TEST", "1");
        manager().connect(Board {
            name: "board".into(),
            ip: ip.parse().expect("address"),
        });
        for _ in 0..16 {
            std::thread::sleep(Duration::from_millis(500));
            println!("{:?}", manager().current().map(|c| c.1));
        }
        assert!(matches!(manager().current(), Some((_, State::Casting))));
        manager().shutdown();
    }
}
