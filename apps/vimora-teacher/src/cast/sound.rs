//! The teacher computer's sound on the board: while casting it plays into a silent output of our
//! own, which is recorded, encoded as AAC-ELD (by the system's libfdk-aac) and sent.

use std::ffi::{c_int, c_uint, c_void};
use std::io::Read;
use std::net::Ipv4Addr;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};

const SINK: &str = "vimora_board";
/// Samples per channel in one AAC-ELD frame.
const FRAME: usize = 480;
const PCM_BYTES: usize = FRAME * 2 * 2;

fn pactl(args: &[&str]) -> Result<String> {
    let out = Command::new("pactl").args(args).output().context("pactl")?;
    if !out.status.success() {
        bail!("pactl {}", args.join(" "));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Sends everything that plays now to `sink`.
fn move_players(sink: &str) {
    let Ok(list) = pactl(&["list", "short", "sink-inputs"]) else {
        return;
    };
    for id in list.lines().filter_map(|l| l.split_whitespace().next()) {
        let _ = pactl(&["move-sink-input", id, sink]);
    }
}

/// Removes our output if an earlier run left it behind.
pub fn remove_leftovers() {
    let Ok(list) = pactl(&["list", "short", "modules"]) else {
        return;
    };
    for line in list
        .lines()
        .filter(|l| l.contains(&format!("sink_name={SINK}")))
    {
        if let Some(id) = line.split_whitespace().next() {
            let _ = pactl(&["unload-module", id]);
        }
    }
}

/// Our output as the default one; dropping it gives the teacher the old output back.
struct Route {
    before: String,
}

impl Route {
    fn new() -> Result<Self> {
        remove_leftovers();
        let before = pactl(&["get-default-sink"])?;
        pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={SINK}"),
            "sink_properties=device.description=Vimora",
        ])?;
        let route = Self { before };
        pactl(&["set-default-sink", SINK])?;
        move_players(SINK);
        Ok(route)
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        let _ = pactl(&["set-default-sink", &self.before]);
        move_players(&self.before);
        remove_leftovers();
    }
}

pub struct Stream {
    recorder: Child,
    worker: Option<std::thread::JoinHandle<()>>,
    _route: Route,
}

impl Stream {
    pub fn start(board: Ipv4Addr, port: u16, done: Arc<AtomicBool>) -> Result<Self> {
        let mut encoder = Encoder::new()?;
        let mut send = super::engine::audio_sender(board, port)?;
        let route = Route::new()?;
        let mut recorder = super::media::launch(
            &format!(
                "pulsesrc device={SINK}.monitor buffer-time=40000 latency-time=10000 \
                 ! audio/x-raw,format=S16LE,rate=44100,channels=2 ! fdsink fd=1 sync=false"
            ),
            None,
        )?;
        let mut pcm_in = recorder
            .stdout
            .take()
            .context("no sound from the recorder")?;
        drop(recorder.stderr.take());
        let worker = std::thread::spawn(move || {
            let mut pcm = [0u8; PCM_BYTES];
            while !done.load(Ordering::Relaxed) && pcm_in.read_exact(&mut pcm).is_ok() {
                let frame = encoder.encode(&pcm);
                if !frame.is_empty() {
                    send(frame);
                }
            }
        });
        Ok(Self {
            recorder,
            worker: Some(worker),
            _route: route,
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.recorder.kill();
        let _ = self.recorder.wait();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

// ------------------------------------------------------------------- libfdk-aac (aacenc_lib.h)

#[repr(C)]
struct BufDesc {
    count: c_int,
    bufs: *mut *mut c_void,
    ids: *mut c_int,
    sizes: *mut c_int,
    element_sizes: *mut c_int,
}

#[repr(C)]
struct InArgs {
    samples: c_int,
    ancillary: c_int,
}

#[repr(C)]
#[derive(Default)]
struct OutArgs {
    bytes: c_int,
    samples: c_int,
    ancillary: c_int,
    reservoir: c_int,
}

type Open = unsafe extern "C" fn(*mut *mut c_void, c_uint, c_uint) -> c_int;
type SetParam = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int;
type Encode = unsafe extern "C" fn(
    *mut c_void,
    *const BufDesc,
    *const BufDesc,
    *const InArgs,
    *mut OutArgs,
) -> c_int;
type Close = unsafe extern "C" fn(*mut *mut c_void) -> c_int;

/// Loaded when first needed, so the program runs without the library (just no sound).
struct Encoder {
    handle: *mut c_void,
    encode: Encode,
    close: Close,
    out: [u8; 4096],
}

// SAFETY: the handle is only ever used by the thread that owns the value.
unsafe impl Send for Encoder {}

impl Encoder {
    fn new() -> Result<Self> {
        // SAFETY: the symbols and their signatures are those of libfdk-aac 2.
        unsafe {
            let lib = libc::dlopen(c"libfdk-aac.so.2".as_ptr(), libc::RTLD_NOW);
            if lib.is_null() {
                bail!("libfdk-aac2 is not installed");
            }
            let symbol = |name: &std::ffi::CStr| {
                let p = libc::dlsym(lib, name.as_ptr());
                (!p.is_null()).then_some(p).context("libfdk-aac is too old")
            };
            let open: Open = std::mem::transmute::<*mut c_void, Open>(symbol(c"aacEncOpen")?);
            let set: SetParam =
                std::mem::transmute::<*mut c_void, SetParam>(symbol(c"aacEncoder_SetParam")?);
            let encode: Encode =
                std::mem::transmute::<*mut c_void, Encode>(symbol(c"aacEncEncode")?);
            let close: Close = std::mem::transmute::<*mut c_void, Close>(symbol(c"aacEncClose")?);
            let mut handle = std::ptr::null_mut();
            if open(&mut handle, 0, 2) != 0 {
                bail!("the AAC encoder did not open");
            }
            let encoder = Self {
                handle,
                encode,
                close,
                out: [0; 4096],
            };
            for (param, value) in [
                (0x0100, 39),              // object type: ER AAC ELD
                (0x0103, 44_100),          // sample rate
                (0x0106, 2),               // stereo
                (0x0101, 96_000),          // bit rate
                (0x0105, FRAME as c_uint), // frame length
                (0x0300, 0),               // raw frames, no container
                (0x0200, 1),               // better quality
            ] {
                if set(handle, param, value) != 0 {
                    bail!("the AAC encoder refused setting {param:#x}");
                }
            }
            if encode(
                handle,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
            ) != 0
            {
                bail!("the AAC encoder did not start");
            }
            Ok(encoder)
        }
    }

    /// One frame of interleaved 16-bit stereo; empty while the encoder is still filling up.
    fn encode(&mut self, pcm: &[u8; PCM_BYTES]) -> &[u8] {
        let mut samples = [0i16; FRAME * 2];
        for (s, b) in samples.iter_mut().zip(pcm.as_chunks::<2>().0) {
            *s = i16::from_le_bytes(*b);
        }
        let mut in_buf = samples.as_mut_ptr().cast::<c_void>();
        let (mut in_id, mut in_size, mut in_element) = (0 as c_int, PCM_BYTES as c_int, 2);
        let mut out_buf = self.out.as_mut_ptr().cast::<c_void>();
        let (mut out_id, mut out_size, mut out_element) = (3 as c_int, self.out.len() as c_int, 1);
        let input = BufDesc {
            count: 1,
            bufs: &mut in_buf,
            ids: &mut in_id,
            sizes: &mut in_size,
            element_sizes: &mut in_element,
        };
        let output = BufDesc {
            count: 1,
            bufs: &mut out_buf,
            ids: &mut out_id,
            sizes: &mut out_size,
            element_sizes: &mut out_element,
        };
        let args = InArgs {
            samples: (FRAME * 2) as c_int,
            ancillary: 0,
        };
        let mut result = OutArgs::default();
        // SAFETY: every pointer describes a buffer that lives across the call.
        let status = unsafe { (self.encode)(self.handle, &input, &output, &args, &mut result) };
        if status != 0 {
            return &[];
        }
        &self.out[..(result.bytes.max(0) as usize).min(self.out.len())]
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the handle came from aacEncOpen and is closed once.
        unsafe {
            (self.close)(&mut self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs libfdk-aac2: `cargo test -p vimora-teacher aac -- --ignored`.
    #[test]
    #[ignore]
    fn aac_eld_frames_come_out() {
        let mut e = Encoder::new().expect("encoder");
        let mut pcm = [0u8; PCM_BYTES];
        for (i, b) in pcm.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let sizes: Vec<usize> = (0..10).map(|_| e.encode(&pcm).len()).collect();
        assert!(sizes.iter().any(|n| *n > 0), "{sizes:?}");
    }

    /// Switches this computer's sound for a moment and gives it back (needs PipeWire/PulseAudio):
    /// `cargo test -p vimora-teacher sound_reaches -- --ignored`
    #[test]
    #[ignore]
    fn sound_reaches_the_board_and_the_old_output_comes_back() {
        let board = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        board
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let before = pactl(&["get-default-sink"]).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let port = board.local_addr().unwrap().port();
        let stream = Stream::start(Ipv4Addr::LOCALHOST, port, done.clone()).expect("sound");
        let mut packet = [0u8; 2048];
        for n in 0..50u16 {
            let size = board.recv(&mut packet).expect("a sound packet");
            assert!(size > 12);
            assert_eq!(packet[..2], [0x80, 0x60]);
            assert_eq!(u16::from_be_bytes([packet[2], packet[3]]), n);
        }
        done.store(true, Ordering::Relaxed);
        drop(stream);
        assert_eq!(pactl(&["get-default-sink"]).unwrap(), before);
        assert!(!pactl(&["list", "short", "modules"]).unwrap().contains(SINK));
    }
}
