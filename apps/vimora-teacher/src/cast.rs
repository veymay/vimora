//! Wireless displays (Hisense / EShare smart boards): finds them on the network and mirrors the
//! screen to one. The mirroring itself (screen capture, H.264, sound, touch coming back from the
//! board) is done by the bundled `hicast` engine (`third_party/hicast`), run as a child process;
//! closing the window (the program stays in the tray) does not end it.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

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

/// Where the engine lives: `VIMORA_HICAST_DIR`, next to the installed program, or the source tree.
fn engine_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("VIMORA_HICAST_DIR") {
        return Some(d.into());
    }
    let exe = std::env::current_exe().ok()?;
    let installed = exe.parent()?.parent()?.join("hicast");
    let source = PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../third_party/hicast"
    ));
    [installed, source]
        .into_iter()
        .find(|d| d.join("hicast").join("__main__.py").is_file())
}

/// `[streaming] 1920x1080@30 …` → the state it tells.
fn parse_state(line: &str) -> Option<State> {
    let (tag, msg) = line.strip_prefix('[')?.split_once(']')?;
    let msg = msg.trim().to_string();
    Some(match tag {
        "connecting" => State::Connecting,
        "streaming" => State::Casting,
        "reconnecting" => State::Reconnecting(msg),
        "failed" => State::Failed(msg),
        "stopped" => State::Stopped,
        _ => return None,
    })
}

struct Running {
    board: Board,
    paused: Arc<AtomicBool>,
    child: Arc<Mutex<Child>>,
    state: Arc<Mutex<State>>,
    stopping: Arc<AtomicBool>,
}

impl Running {
    fn start(board: Board, sound_on_board: bool) -> Result<Running, String> {
        if !cfg!(unix) {
            return Err("this computer's system cannot mirror to the board yet".into());
        }
        let dir = engine_dir().ok_or("the mirroring engine is not installed")?;
        let mut cmd = Command::new("python3");
        cmd.args(["-u", "-m", "hicast", "--connect"])
            .arg(board.ip.to_string())
            .arg("--touch")
            .args(["--sound", if sound_on_board { "board" } else { "laptop" }])
            .env("PYTHONPATH", &dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Test aid: a test picture instead of the screen (no permission dialog).
        if std::env::var_os("VIMORA_CAST_TEST").is_some() {
            cmd.args(["--test-pattern", "--no-audio"]);
        }
        let mut child = cmd.spawn().map_err(|e| format!("python3: {e}"))?;
        let stdout = child.stdout.take().ok_or("no engine output")?;
        let stderr = child.stderr.take().ok_or("no engine output")?;
        let child = Arc::new(Mutex::new(child));
        let state = Arc::new(Mutex::new(State::Connecting));
        let stopping = Arc::new(AtomicBool::new(false));
        // Its complaints go to the teacher's log; the last one explains a sudden end.
        let complaint = Arc::new(Mutex::new(String::new()));
        let last = complaint.clone();
        let errors = std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                tracing::warn!("cast engine: {line}");
                if !line.trim().is_empty() {
                    *last.lock().unwrap() = line;
                }
            }
        });
        let paused = Arc::new(AtomicBool::new(false));
        let (st, stop, ch) = (state.clone(), stopping.clone(), child.clone());
        let held = paused.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                tracing::info!("cast engine: {line}");
                match line.as_str() {
                    "[paused]" => held.store(true, Ordering::Relaxed),
                    "[resumed]" => held.store(false, Ordering::Relaxed),
                    _ => {
                        if let Some(s) = parse_state(&line) {
                            *st.lock().unwrap() = s;
                        }
                    }
                }
            }
            let _ = errors.join();
            let _ = ch.lock().unwrap().wait();
            let mut s = st.lock().unwrap();
            if stop.load(Ordering::Relaxed) {
                *s = State::Stopped;
            } else if !matches!(*s, State::Failed(_) | State::Stopped) {
                *s = State::Failed(complaint.lock().unwrap().clone());
            }
        });
        Ok(Running {
            board,
            paused,
            child,
            state,
            stopping,
        })
    }

    fn signal(&self, name: &str) {
        #[cfg(unix)]
        {
            let pid = self.child.lock().unwrap().id().to_string();
            let _ = Command::new("kill").args([name, &pid]).status();
        }
        #[cfg(not(unix))]
        let _ = name;
    }

    /// Asks the engine to leave the board properly (it says goodbye to it); kills it if it
    /// does not within a few seconds.
    fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        let child = self.child.clone();
        self.signal("-INT");
        std::thread::spawn(move || {
            for _ in 0..40 {
                if matches!(child.lock().unwrap().try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = child.lock().unwrap().kill();
        });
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
            r.signal("-USR1");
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
            for _ in 0..30 {
                if matches!(r.child.lock().unwrap().try_wait(), Ok(Some(_))) {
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

    #[test]
    fn engine_lines_become_states() {
        assert_eq!(
            parse_state("[streaming] 1920x1080@30"),
            Some(State::Casting)
        );
        assert_eq!(
            parse_state("[failed] another device took over the screen"),
            Some(State::Failed("another device took over the screen".into()))
        );
        assert_eq!(parse_state("stopping…"), None);
    }

    /// Against the pretend board (`third_party/hicast/fake_receiver.py` on 127.0.0.1) with the
    /// real engine: needs python3 and GStreamer. `cargo test -p vimora-teacher cast -- --ignored`
    #[test]
    #[ignore]
    fn mirrors_a_test_picture_to_the_pretend_board() {
        std::env::set_var("VIMORA_CAST_TEST", "1");
        manager().connect(Board {
            name: "fake".into(),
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
        std::thread::sleep(Duration::from_secs(4));
        manager().shutdown();
    }
}
