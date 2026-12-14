//! One mirroring session with a board: the control connection, the picture, the sound, and what
//! the board sends back (touches, "another sender took over"). The wire format is described in
//! `docs/SCREENSHARE.md`.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use plist::{Dictionary, Value};
use vimora_ui::tr;

use super::media::{self, Source};
use super::{sound, touch, State};

const CONTROL_PORT: u16 = 51040;
const VIDEO_PORT: u16 = 51030;
const TOUCH_PORT: u16 = 52020;
const TAKEOVER_PORT: u16 = 52030;
/// Video packets carry this much header before the H.264 bytes.
const VIDEO_HEADER: usize = 128;
const KIND_PARAMETERS: u16 = 256;
const KIND_PICTURE: u16 = 257;
const AUDIO_AAC_ELD_44100_STEREO: u64 = 0x0100_0000;
/// Attempts in a row before giving up on a board.
const ATTEMPTS: u32 = 5;

/// What the teacher's window shares with a running session.
#[derive(Clone)]
pub struct Shared {
    pub state: Arc<Mutex<State>>,
    /// The board keeps the last picture while this is on.
    pub paused: Arc<AtomicBool>,
    pub stop: Arc<AtomicBool>,
}

impl Shared {
    fn set(&self, state: State) {
        tracing::info!("cast: {state:?}");
        *self.state.lock().unwrap() = state;
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

pub struct Options {
    pub board: Ipv4Addr,
    pub sound_on_board: bool,
    /// A moving test picture instead of the screen, and no sound (tests).
    pub test_picture: bool,
}

/// Runs until stopped or until the board is given up on.
pub fn run(options: Options, shared: Shared) {
    // The screen is asked for once and kept across reconnects.
    let source = match Source::open(options.test_picture) {
        Ok(s) => s,
        Err(e) => return shared.set(State::Failed(plain(&format!("{e:#}")))),
    };
    let mut failures = 0;
    while !shared.stopped() {
        let mut shown = None;
        let outcome = session(&options, &source, &shared, &mut shown);
        if shared.stopped() {
            break;
        }
        match outcome {
            Ok(()) => {
                let why = tr("Doskaga boshqa qurilma ulandi.");
                return shared.set(State::Failed(why.into()));
            }
            Err(e) => {
                // A session that showed the picture for a while earns a fresh set of attempts.
                if shown.is_some_and(|t: Instant| t.elapsed() > Duration::from_secs(10)) {
                    failures = 0;
                }
                failures += 1;
                let why = format!("{e:#}");
                tracing::warn!("cast to {}: {why}", options.board);
                if failures >= ATTEMPTS {
                    return shared.set(State::Failed(plain(&why)));
                }
                shared.set(State::Reconnecting(why));
                let until = Instant::now() + Duration::from_secs(u64::from(failures));
                while Instant::now() < until && !shared.stopped() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
    shared.set(State::Stopped);
}

/// The reason in the teacher's language (the log keeps the technical one).
fn plain(why: &str) -> String {
    if why.contains("CAST_DENIED") {
        tr("Namoyish bekor qilindi: ekranni ulashishga ruxsat berilmadi.")
    } else if why.contains("NO_GSTREAMER") {
        tr("Namoyish uchun GStreamer kerak: sudo apt install gstreamer1.0-tools gstreamer1.0-pipewire")
    } else if why.contains("PORTAL") || why.contains("CAST_TIMEOUT") {
        tr("Namoyish boshlanmadi: tizim ekranni ulashishga javob bermadi.")
    } else if why.contains("the board") {
        tr("Doska javob bermadi.")
    } else {
        tr("Namoyish to'xtadi: ekranni olib bo'lmadi.")
    }
    .into()
}

/// `Ok` when another sender took the board over (or we were told to stop), `Err` to try again.
fn session(
    options: &Options,
    source: &Source,
    shared: &Shared,
    shown: &mut Option<Instant>,
) -> Result<()> {
    let ip = options.board;
    let mut control = Control::connect(ip)?;
    control.setup_video()?;
    let audio_port = if options.sound_on_board && !options.test_picture {
        control.setup_audio().unwrap_or_else(|e| {
            tracing::warn!("cast: no sound ({e:#})");
            None
        })
    } else {
        None
    };
    // Ends every helper of this session, whatever way it is left.
    let done = Done(Arc::new(AtomicBool::new(false)));
    let video = connect(ip, VIDEO_PORT)?;
    video.set_write_timeout(Some(Duration::from_secs(5)))?;
    let picture = media::Picture::start(source, video_sender(video), shared.paused.clone())?;
    let _sound = audio_port.and_then(|port| {
        sound::Stream::start(ip, port, done.0.clone())
            .inspect_err(|e| tracing::warn!("cast: no sound ({e:#})"))
            .ok()
    });
    let touches = connect(ip, TOUCH_PORT)
        .ok()
        .zip(source.pointer())
        .map(|(sock, pointer)| touch::listen(sock, pointer, done.0.clone()))
        .is_some();
    let taken = watch_takeover(ip, done.0.clone());

    let mut next_keepalive = Instant::now();
    let connected = Instant::now();
    loop {
        if shared.stopped() {
            control.teardown();
            return Ok(());
        }
        if taken.load(Ordering::Relaxed) {
            control.teardown();
            return Ok(());
        }
        if let Some(why) = picture.failed() {
            bail!("{why}");
        }
        if shown.is_none() {
            if picture.started() {
                *shown = Some(Instant::now());
                shared.set(State::Casting);
            } else if connected.elapsed() > Duration::from_secs(15) {
                bail!("no picture from the screen");
            }
        }
        if Instant::now() >= next_keepalive {
            next_keepalive = Instant::now() + Duration::from_secs(1);
            control.keepalive(touches)?;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Done(Arc<AtomicBool>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn connect(ip: Ipv4Addr, port: u16) -> Result<TcpStream> {
    let s = TcpStream::connect_timeout(&SocketAddr::from((ip, port)), Duration::from_secs(4))
        .with_context(|| format!("the board does not answer on port {port}"))?;
    let _ = s.set_nodelay(true);
    Ok(s)
}

/// The board writes `STOP_MIRROR` here when someone else starts showing on it.
fn watch_takeover(ip: Ipv4Addr, done: Arc<AtomicBool>) -> Arc<AtomicBool> {
    let taken = Arc::new(AtomicBool::new(false));
    if let Ok(mut s) = connect(ip, TAKEOVER_PORT) {
        let flag = taken.clone();
        let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            while !done.load(Ordering::Relaxed) {
                match s.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if buf[..n].windows(11).any(|w| w == b"STOP_MIRROR") {
                            flag.store(true, Ordering::Relaxed);
                        }
                    }
                    Err(e) if timed_out(&e) => {}
                    Err(_) => break,
                }
            }
        });
    }
    taken
}

pub fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

// --------------------------------------------------------------------------------- control

struct Control {
    sock: TcpStream,
    url: String,
    sequence: u32,
    buffered: Vec<u8>,
}

impl Control {
    fn connect(ip: Ipv4Addr) -> Result<Self> {
        let sock = connect(ip, CONTROL_PORT)?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        sock.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(Self {
            sock,
            url: format!("rtsp://{ip}"),
            sequence: 0,
            buffered: Vec::new(),
        })
    }

    /// Sends one request and returns the body of the answer.
    fn request(&mut self, method: &str, header: &str, body: &[u8]) -> Result<Vec<u8>> {
        self.sequence += 1;
        let mut message = format!(
            "{method} {} RTSP/1.0\r\nCSeq: {}\r\n{header}Content-Length: {}\r\n\r\n",
            self.url,
            self.sequence,
            body.len()
        )
        .into_bytes();
        message.extend_from_slice(body);
        self.sock.write_all(&message)?;
        let mut chunk = [0u8; 4096];
        loop {
            if let Some((used, answer)) = response(&self.buffered)? {
                self.buffered.drain(..used);
                return Ok(answer);
            }
            let n = self.sock.read(&mut chunk)?;
            if n == 0 {
                bail!("the board closed the connection");
            }
            self.buffered.extend_from_slice(&chunk[..n]);
        }
    }

    fn setup(&mut self, stream: Dictionary) -> Result<Vec<u8>> {
        self.request("SETUP", "", &streams(stream)?)
    }

    fn setup_video(&mut self) -> Result<()> {
        let name = hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "Vimora".into());
        let mut s = Dictionary::new();
        s.insert("type".into(), Value::from(110u64));
        // The board picks its decoder by this flag; this is the one whose video layout is known.
        s.insert("androdstream".into(), Value::from(true));
        s.insert("dataPort".into(), Value::from(0u64));
        s.insert("controlPort".into(), Value::from(0u64));
        s.insert("androidVersion".into(), Value::from(30u64));
        s.insert("machine_name".into(), Value::Data(name.into_bytes()));
        self.setup(s).context("the board refused the picture")?;
        Ok(())
    }

    /// The UDP port the board wants the sound on.
    fn setup_audio(&mut self) -> Result<Option<u16>> {
        let mut s = Dictionary::new();
        s.insert("type".into(), Value::from(96u64));
        s.insert(
            "audioFormat".into(),
            Value::from(AUDIO_AAC_ELD_44100_STEREO),
        );
        let answer = self.setup(s)?;
        Ok(data_port(&answer))
    }

    /// Once a second, or the board drops the session. Touches are sent back only when asked for.
    fn keepalive(&mut self, touches: bool) -> Result<()> {
        let header = format!("AndroidFeedBack: {}\r\n", u8::from(touches));
        self.request("OPTIONS", &header, &[])
            .context("the board stopped answering")?;
        Ok(())
    }

    fn teardown(&mut self) {
        let mut s = Dictionary::new();
        s.insert("type".into(), Value::from(110u64));
        s.insert("dataPort".into(), Value::from(0u64));
        s.insert("controlPort".into(), Value::from(0u64));
        if let Ok(body) = streams(s) {
            let _ = self.request("TEARDOWN", "", &body);
        }
    }
}

/// `{"streams": [stream]}` as a binary property list.
fn streams(stream: Dictionary) -> Result<Vec<u8>> {
    let mut root = Dictionary::new();
    root.insert(
        "streams".into(),
        Value::Array(vec![Value::Dictionary(stream)]),
    );
    let mut out = Vec::new();
    Value::Dictionary(root).to_writer_binary(&mut out)?;
    Ok(out)
}

fn data_port(answer: &[u8]) -> Option<u16> {
    let v = Value::from_reader(io::Cursor::new(answer)).ok()?;
    let first = v.as_dictionary()?.get("streams")?.as_array()?.first()?;
    let port = first
        .as_dictionary()?
        .get("dataPort")?
        .as_unsigned_integer()?;
    u16::try_from(port).ok().filter(|p| *p != 0)
}

/// A whole answer at the start of `buf`: how many bytes it takes and its body.
fn response(buf: &[u8]) -> Result<Option<(usize, Vec<u8>)>> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        if buf.len() > 64 * 1024 {
            bail!("the board sent an endless header");
        }
        return Ok(None);
    };
    let head = String::from_utf8_lossy(&buf[..end]);
    let length = head
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.trim().parse::<usize>())
        .transpose()
        .map_err(|_| anyhow!("the board sent a bad length"))?
        .unwrap_or(0);
    if length > 1 << 20 {
        bail!("the board sent a bad length");
    }
    let total = end + 4 + length;
    Ok((buf.len() >= total).then(|| (total, buf[end + 4..total].to_vec())))
}

// --------------------------------------------------------------------------------- picture

/// Header of one video packet: length, kind, then the time as fraction and seconds.
fn video_header(length: usize, kind: u16, milliseconds: u64) -> [u8; VIDEO_HEADER] {
    let mut h = [0u8; VIDEO_HEADER];
    h[0..4].copy_from_slice(&(length as u32).to_le_bytes());
    h[4..6].copy_from_slice(&kind.to_le_bytes());
    let fraction = ((milliseconds % 1000) << 32) / 1000;
    h[8..12].copy_from_slice(&(fraction as u32).to_le_bytes());
    h[12..16].copy_from_slice(&((milliseconds / 1000) as u32).to_le_bytes());
    h
}

/// Sends one encoded picture: its parameter sets (when it carries them) and its slices.
fn video_sender(mut sock: TcpStream) -> impl FnMut(&[u8], &[u8]) -> io::Result<()> + Send {
    let began = Instant::now();
    move |parameters: &[u8], picture: &[u8]| {
        let ms = began.elapsed().as_millis() as u64;
        for (kind, data) in [(KIND_PARAMETERS, parameters), (KIND_PICTURE, picture)] {
            if data.is_empty() {
                continue;
            }
            sock.write_all(&video_header(data.len(), kind, ms))?;
            sock.write_all(data)?;
        }
        Ok(())
    }
}

/// Sends AAC frames to the board's sound port.
pub fn audio_sender(ip: Ipv4Addr, port: u16) -> io::Result<impl FnMut(&[u8])> {
    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
    sock.connect((ip, port))?;
    let (mut sequence, mut time) = (0u16, 0u32);
    let mut packet = Vec::with_capacity(1500);
    Ok(move |frame: &[u8]| {
        packet.clear();
        packet.extend_from_slice(&[0x80, 0x60]);
        packet.extend_from_slice(&sequence.to_be_bytes());
        packet.extend_from_slice(&time.to_be_bytes());
        packet.extend_from_slice(&[1, 0, 0, 0]);
        packet.extend_from_slice(frame);
        let _ = sock.send(&packet);
        sequence = sequence.wrapping_add(1);
        time = time.wrapping_add(480);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_cut_by_their_length() {
        let one = b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: 3\r\n\r\nabcRTSP";
        let (used, body) = response(one).unwrap().unwrap();
        assert_eq!(body, b"abc");
        assert_eq!(&one[used..], b"RTSP");
        assert!(response(&one[..used - 1]).unwrap().is_none());
    }

    #[test]
    fn a_video_header_carries_length_kind_and_time() {
        let h = video_header(5, KIND_PICTURE, 2500);
        assert_eq!(&h[..8], &[5, 0, 0, 0, 1, 1, 0, 0]);
        assert_eq!(u32::from_le_bytes(h[8..12].try_into().unwrap()), 1 << 31);
        assert_eq!(u32::from_le_bytes(h[12..16].try_into().unwrap()), 2);
        assert!(h[16..].iter().all(|b| *b == 0));
    }

    #[test]
    fn the_sound_port_is_read_from_the_answer() {
        let mut s = Dictionary::new();
        s.insert("dataPort".into(), Value::from(43999u64));
        assert_eq!(data_port(&streams(s).unwrap()), Some(43999));
        assert_eq!(data_port(b"nonsense"), None);
    }
}
