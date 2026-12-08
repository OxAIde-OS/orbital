//! Frame streaming (old-tracker#33): send the composited desktop as raw BGRA frames
//! (width*height*4 bytes, top row first, back to back) over TCP, so a machine without a
//! panel (the GPU VM on gpu-host) can be watched. Enabled by creating `/etc/orbital-stream`
//! containing `host port fps format` (for example `10.0.2.2 5600 12 jpeg`; all but host optional,
//! format `raw` (default) or `jpeg`). Raw frames are for ffmpeg `-f rawvideo -pix_fmt bgra`;
//! `jpeg` sends back-to-back JPEG images (ffmpeg `-f mjpeg`, about 50x less data, for slow
//! links such as QEMU user networking). A frame is only sent when the screen changed since
//! the last one sent; the sender thread encodes, so the compositor only copies the screen.
//! It reconnects every 2 s when the receiver is away.

use std::io::Write;
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::{info, warn};

/// A frame is repeated after this long without a change.
const IDLE_REPEAT: Duration = Duration::from_secs(1);

pub const CONFIG_PATH: &str = "/etc/orbital-stream";

type Latest = Arc<Mutex<Option<(u32, u32, Arc<Vec<u8>>)>>>;

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Raw,
    Jpeg,
}

pub struct Streamer {
    latest: Latest,
    interval: Duration,
    last_offer: Instant,
}

impl Streamer {
    pub fn from_config() -> Option<Streamer> {
        let text = std::fs::read_to_string(CONFIG_PATH).ok()?;
        let mut it = text.split_whitespace();
        let host = it.next().unwrap_or("10.0.2.2").to_string();
        let port: u16 = it.next().and_then(|s| s.parse().ok()).unwrap_or(5600);
        let fps: u64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(12).clamp(1, 60);
        let format = match it.next() {
            Some("jpeg") | Some("mjpeg") => Format::Jpeg,
            _ => Format::Raw,
        };
        let latest: Latest = Arc::new(Mutex::new(None));
        let thread_latest = latest.clone();
        let period = Duration::from_millis(1000 / fps);
        std::thread::Builder::new()
            .name("orbital-stream".into())
            .spawn(move || sender(host, port, period, format, thread_latest))
            .ok()?;
        info!("frame stream enabled: {} fps", fps);
        Some(Streamer { latest, interval: period / 2, last_offer: Instant::now() - period })
    }

    /// Time for a new capture? (Captures are rate limited: the sender repeats the last one.)
    pub fn due(&self) -> bool {
        self.last_offer.elapsed() >= self.interval
    }

    /// Hand over a frame of BGRA pixels.
    pub fn offer(&mut self, w: u32, h: u32, bgra: &[u8]) {
        self.last_offer = Instant::now();
        let frame = Arc::new(bgra.to_vec());
        if let Ok(mut l) = self.latest.lock() {
            *l = Some((w, h, frame));
        }
    }
}

/// Connect from a helper thread so a connect that never completes (no route yet, before DHCP)
/// cannot hang the sender: the attempt is abandoned after `timeout`.
fn connect_timeout(host: &str, port: u16, timeout: Duration) -> std::io::Result<TcpStream> {
    let (tx, rx) = std::sync::mpsc::channel();
    let host = host.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(TcpStream::connect((host.as_str(), port)));
    });
    match rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out")),
    }
}

fn dl(msg: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open("/tmp/orbital-stream.log") {
        let _ = writeln!(f, "{msg}");
    }
}

/// One connection: a writer thread encodes and writes the frames it is handed. The sender
/// watches `progress`; a connection whose write has not completed for 10 s (for instance a
/// connect that never really established) is abandoned and replaced.
struct Conn {
    tx: std::sync::mpsc::SyncSender<(u32, u32, Arc<Vec<u8>>)>,
    progress: Arc<Mutex<Instant>>,
    dead: Arc<std::sync::atomic::AtomicBool>,
}

fn open_conn(host: &str, port: u16, format: Format) -> std::io::Result<Conn> {
    let mut stream = connect_timeout(host, port, Duration::from_secs(4))?;
    let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, u32, Arc<Vec<u8>>)>(1);
    let progress = Arc::new(Mutex::new(Instant::now()));
    let dead = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (p, d) = (progress.clone(), dead.clone());
    std::thread::spawn(move || {
        while let Ok((w, h, data)) = rx.recv() {
            let payload: Vec<u8>;
            let bytes: &[u8] = match format {
                Format::Raw => &data,
                Format::Jpeg => {
                    let mut out = Vec::new();
                    let enc = jpeg_encoder::Encoder::new(&mut out, 70);
                    if let Err(err) = enc.encode(&data, w as u16, h as u16, jpeg_encoder::ColorType::Bgra) {
                        warn!("frame stream: jpeg encode: {err}");
                        continue;
                    }
                    payload = out;
                    &payload
                }
            };
            if let Err(err) = stream.write_all(bytes) {
                warn!("frame stream: send failed: {err}");
                d.store(true, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            if let Ok(mut t) = p.lock() {
                *t = Instant::now();
            }
        }
    });
    Ok(Conn { tx, progress, dead })
}

fn sender(host: String, port: u16, period: Duration, format: Format, latest: Latest) {
    let mut conn: Option<Conn> = None;
    let mut next = Instant::now();
    let (mut sent, mut report) = (0u64, Instant::now());
    let mut last_sent: Option<Arc<Vec<u8>>> = None;
    let mut last_send = Instant::now();
    loop {
        let frame = latest.lock().ok().and_then(|l| l.clone());
        // Skip a frame that is the one already sent (idle screen), but repeat it every
        // IDLE_REPEAT so a viewer that needs steady input (ffmpeg) keeps getting frames.
        let idle = last_send.elapsed() >= IDLE_REPEAT;
        let frame = frame.filter(|(_, _, d)| idle || !last_sent.as_ref().is_some_and(|l| Arc::ptr_eq(l, d)));
        if let Some((w, h, data)) = frame {
            if let Some(c) = &conn {
                let stuck = c.progress.lock().map(|t| t.elapsed() > Duration::from_secs(10)).unwrap_or(false);
                if c.dead.load(std::sync::atomic::Ordering::Relaxed) || stuck {
                    dl("connection dead/stuck, reconnecting");
                    warn!("frame stream: connection stuck, reconnecting");
                    conn = None;
                }
            }
            if conn.is_none() {
                dl("connecting");
                match open_conn(&host, port, format) {
                    Ok(c) => {
                        dl("connected");
                        info!("frame stream: connected to {host}:{port} ({w}x{h})");
                        conn = Some(c);
                        // A new connection starts with a full frame of the current screen.
                        last_sent = None;
                    }
                    Err(err) => {
                        dl(&format!("connect err {err}"));
                        warn!("frame stream: connect {host}:{port}: {err}");
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                }
            }
            if let Some(c) = &conn {
                match c.tx.try_send((w, h, data.clone())) {
                    Ok(()) => {
                        sent += 1;
                        last_sent = Some(data);
                        last_send = Instant::now();
                    }
                    Err(std::sync::mpsc::TrySendError::Full(_)) => {} // writer busy: this frame is dropped
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => conn = None,
                }
            }
        }
        if report.elapsed() >= Duration::from_secs(30) {
            info!("frame stream: {sent} frames queued");
            dl(&format!("{sent} frames queued"));
            report = Instant::now();
        }
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}
