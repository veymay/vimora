//! The screen as H.264: captured and encoded by GStreamer's command-line tool (on Wayland through
//! the desktop portal, which also lets a touch on the board move the pointer).

use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

use super::touch::Pointer;

const FPS: u32 = 30;
const MAX: (u32, u32) = (1920, 1080);

/// Where the picture comes from.
pub struct Source {
    element: String,
    /// The portal's PipeWire connection, handed to the encoder as descriptor 3.
    fd: Option<OwnedFd>,
    size: (u32, u32),
    #[allow(clippy::type_complexity)]
    pointer: Option<Box<dyn Fn() -> Option<Pointer> + Send>>,
    /// Keeps the portal session open.
    _portal: Option<super::portal::Session>,
}

impl Source {
    pub fn open(test_picture: bool) -> Result<Self> {
        if test_picture {
            return Ok(Self {
                element: "videotestsrc is-live=true pattern=ball".into(),
                fd: None,
                size: MAX,
                pointer: None,
                _portal: None,
            });
        }
        if crate::wayland_cast::is_wayland() {
            let portal = super::portal::Session::open()?;
            let fd = portal.fd.try_clone().context("portal")?;
            Ok(Self {
                // A still screen sends nothing by itself; the board wants a steady stream.
                element: format!(
                    "pipewiresrc fd=3 path={} do-timestamp=true keepalive-time=100",
                    portal.node
                ),
                fd: Some(fd),
                size: portal.size,
                pointer: portal.pointer(),
                _portal: Some(portal),
            })
        } else {
            let screen = vimora_core::capture::Capturer::new()?;
            Ok(Self {
                element: "ximagesrc use-damage=false show-pointer=true".into(),
                fd: None,
                size: screen.screen_size(),
                pointer: Some(Box::new(super::touch::x11_pointer)),
                _portal: None,
            })
        }
    }

    /// Moves this computer's pointer, for touches coming back from the board.
    pub fn pointer(&self) -> Option<Pointer> {
        self.pointer.as_ref().and_then(|make| make())
    }
}

/// The largest even size inside full HD with the screen's proportions (no black bars, so a touch
/// on the board lands where it looks).
fn fit((w, h): (u32, u32)) -> (u32, u32) {
    let (w, h) = (w.max(2), h.max(2));
    let scale = (MAX.0 as f64 / w as f64)
        .min(MAX.1 as f64 / h as f64)
        .min(1.0);
    let even = |v: f64| (v.round() as u32) & !1;
    (even(w as f64 * scale), even(h as f64 * scale))
}

/// Starts `gst-launch-1.0` with `pipeline`, its output on our pipe. It never outlives us.
pub fn launch(pipeline: &str, fd: Option<&OwnedFd>) -> Result<Child> {
    let raw = fd.map(|f| f.as_raw_fd());
    let mut cmd = Command::new("gst-launch-1.0");
    cmd.arg("-q")
        .args(pipeline.split_whitespace())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: only async-signal-safe calls (prctl / dup2 / fcntl) between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            match raw {
                Some(3) => {
                    let flags = libc::fcntl(3, libc::F_GETFD);
                    libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                }
                Some(other) if libc::dup2(other, 3) < 0 => return Err(io::Error::last_os_error()),
                _ => {}
            }
            Ok(())
        });
    }
    cmd.spawn().map_err(|_| anyhow!("NO_GSTREAMER"))
}

/// The running encoder and the thread passing its pictures to the board.
pub struct Picture {
    child: Child,
    started: Arc<AtomicBool>,
    failed: Arc<Mutex<Option<String>>>,
}

impl Picture {
    pub fn start(
        source: &Source,
        send: impl FnMut(&[u8], &[u8]) -> io::Result<()> + Send + 'static,
        paused: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (w, h) = fit(source.size);
        let pipeline = format!(
            "{} ! queue leaky=downstream max-size-buffers=1 ! videorate ! videoconvert \
             ! videoscale ! video/x-raw,format=I420,width={w},height={h},framerate={FPS}/1 \
             ! x264enc tune=zerolatency speed-preset=superfast pass=qual quantizer=21 \
             bitrate=20000 vbv-buf-capacity=500 key-int-max={} bframes=0 byte-stream=true \
             ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au \
             ! multipartmux ! fdsink fd=1 sync=false",
            source.element,
            FPS * 2
        );
        let mut child = launch(&pipeline, source.fd.as_ref())?;
        let out = child.stdout.take().context("no encoder output")?;
        let started = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(Mutex::new(None));
        let complaint = child.stderr.take().map(last_line);
        let (begun, failure) = (started.clone(), failed.clone());
        std::thread::spawn(move || {
            let why = match forward(out, send, &paused, &begun) {
                Ok(()) => complaint
                    .and_then(|c| c.recv_timeout(Duration::from_secs(1)).ok())
                    .unwrap_or_else(|| "the screen capture ended".into()),
                Err(e) => format!("the board stopped taking the picture: {e}"),
            };
            *failure.lock().unwrap() = Some(why);
        });
        Ok(Self {
            child,
            started,
            failed,
        })
    }

    pub fn started(&self) -> bool {
        self.started.load(Ordering::Relaxed)
    }

    pub fn failed(&self) -> Option<String> {
        self.failed.lock().unwrap().clone()
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Logs what the tool complains about; tells the last such line when it ends.
fn last_line(err: std::process::ChildStderr) -> mpsc::Receiver<String> {
    use std::io::BufRead;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut last = String::new();
        for line in io::BufReader::new(err).lines().map_while(Result::ok) {
            tracing::warn!("cast capture: {line}");
            if line.starts_with("ERROR") {
                last = line;
            }
        }
        if !last.is_empty() {
            let _ = tx.send(last);
        }
    });
    rx
}

/// Reads the encoder's output until it ends; `Err` when the board cannot be written to.
fn forward(
    mut out: ChildStdout,
    mut send: impl FnMut(&[u8], &[u8]) -> io::Result<()>,
    paused: &AtomicBool,
    begun: &AtomicBool,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(1 << 20);
    let mut chunk = vec![0u8; 256 * 1024];
    // After a freeze the next picture must be a whole one, or the board shows rubbish.
    let mut need_whole = false;
    loop {
        let n = match out.read(&mut chunk) {
            Ok(0) | Err(_) => return Ok(()),
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        while let Some((start, end)) = next_part(&buf) {
            let unit = split(&buf[start..end]);
            buf.drain(..end);
            if paused.load(Ordering::Relaxed) && begun.load(Ordering::Relaxed) {
                need_whole = true;
                continue;
            }
            if need_whole && !unit.whole {
                continue;
            }
            need_whole = false;
            send(&unit.parameters, &unit.picture)?;
            begun.store(true, Ordering::Relaxed);
        }
        if buf.len() > 32 << 20 {
            return Ok(());
        }
    }
}

/// The first complete part of a `multipartmux` stream: where its data starts and ends.
fn next_part(buf: &[u8]) -> Option<(usize, usize)> {
    let head = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    // The stream may begin with an empty line of its own.
    let text = String::from_utf8_lossy(&buf[..head]);
    let Some(length) = text
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
    else {
        return next_part(&buf[head + 4..]).map(|(s, e)| (s + head + 4, e + head + 4));
    };
    let start = head + 4;
    (buf.len() >= start + length).then(|| (start, start + length))
}

struct Unit {
    parameters: Vec<u8>,
    picture: Vec<u8>,
    /// A key picture: it can be shown on its own.
    whole: bool,
}

/// Sorts the NAL units of one picture: parameter sets apart, delimiters and notes dropped.
fn split(data: &[u8]) -> Unit {
    let mut unit = Unit {
        parameters: Vec::new(),
        picture: Vec::new(),
        whole: false,
    };
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    for (n, &from) in starts.iter().enumerate() {
        let mut to = starts.get(n + 1).map_or(data.len(), |next| next - 3);
        while to > from && data[to - 1] == 0 {
            to -= 1;
        }
        if from >= to {
            continue;
        }
        let target = match data[from] & 0x1F {
            6 | 9 => continue,
            7 | 8 => &mut unit.parameters,
            kind => {
                unit.whole |= kind == 5;
                &mut unit.picture
            }
        };
        target.extend_from_slice(&[0, 0, 0, 1]);
        target.extend_from_slice(&data[from..to]);
    }
    unit
}

/// Is GStreamer's tool there at all?
pub fn available() -> Result<()> {
    if Command::new("gst-launch-1.0")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_err()
    {
        bail!("NO_GSTREAMER");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_keep_their_proportions_and_stay_even() {
        assert_eq!(fit((1920, 1080)), (1920, 1080));
        assert_eq!(fit((2560, 1600)), (1728, 1080));
        assert_eq!(fit((1366, 768)), (1366, 768));
        assert_eq!(fit((3840, 2160)), (1920, 1080));
    }

    #[test]
    fn parts_of_the_stream_are_found_one_by_one() {
        let s = b"\r\n--x\r\nContent-Type: video/x-h264\r\nContent-Length: 3\r\n\r\nabc\r\n--x";
        let (a, b) = next_part(s).unwrap();
        assert_eq!(&s[a..b], b"abc");
        assert_eq!(next_part(&s[..b - 1]), None);
    }

    #[test]
    fn parameters_are_told_apart_from_the_picture() {
        let data = [
            0, 0, 0, 1, 9, 0xF0, 0, 0, 0, 1, 7, 1, 0, 0, 1, 8, 2, 0, 0, 1, 6, 3, 0, 0, 1, 0x65, 4,
        ];
        let u = split(&data);
        assert_eq!(u.parameters, [0, 0, 0, 1, 7, 1, 0, 0, 0, 1, 8, 2]);
        assert_eq!(u.picture, [0, 0, 0, 1, 0x65, 4]);
        assert!(u.whole);
    }
}
