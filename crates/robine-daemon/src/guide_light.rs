//! Guide light: the LED strip wired to the ESP32 (port of `RobineWake.GuideLight`).
//!
//! The dawn of an alarm and the other programs are rendered by the ESP32 on
//! its own; this side only sends API-002 envelopes (`light.set`,
//! `light.program`, `light.get`), one JSON object per line on the UART of the
//! GPIO header (GPIO 14 TX, 15 RX).
//!
//! As the v1 UART driver: lines that are not our answer are skipped, an
//! unanswered request is sent again with the same id (the ESP32 runs it at
//! most once and repeats its answer), and a failure is logged while the
//! caller carries on without the light. Requests are serialized on one
//! worker thread, so an `off` never overtakes the program before it.

use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const SPEED: libc::speed_t = libc::B115200;
const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(300);
const ATTEMPTS: usize = 4;
/// How long a caller waiting for an answer (the web UI) waits.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LINE: usize = 1_024;

/// A line-oriented link to the ESP32.
pub trait Link: Send {
    /// Drops what was received so far (console output, late answers).
    fn flush_input(&mut self) -> io::Result<()>;
    /// Writes one line; the separator is appended here.
    fn write_line(&mut self, line: &str) -> io::Result<()>;
    /// The next line received before `deadline`, or `None` on timeout.
    fn read_line(&mut self, deadline: Instant) -> io::Result<Option<String>>;
}

/// Opens the link; called again after a failure.
pub type Opener = Box<dyn FnMut() -> io::Result<Box<dyn Link>> + Send>;

struct Request {
    op: String,
    body: Value,
    reply: Option<mpsc::Sender<Result<Value, String>>>,
}

#[derive(Default)]
struct Status {
    last_error: Option<String>,
}

pub struct GuideLight {
    requests: Mutex<mpsc::Sender<Request>>,
    status: Arc<Mutex<Status>>,
    device: String,
}

impl GuideLight {
    /// The light on a serial device, e.g. `/dev/ttyAMA0`.
    pub fn serial(device: impl Into<PathBuf>) -> Arc<Self> {
        let device = device.into();
        let name = device.display().to_string();
        Self::with_opener(
            name,
            Box::new(move || Ok(Box::new(SerialLink::open(&device)?) as Box<dyn Link>)),
        )
    }

    /// `ROBINE_GUIDE_LIGHT_DEVICE`, or no light at all.
    pub fn from_env() -> Option<Arc<Self>> {
        match std::env::var("ROBINE_GUIDE_LIGHT_DEVICE") {
            Ok(device) if !device.is_empty() => Some(Self::serial(device)),
            _ => None,
        }
    }

    pub fn with_opener(device: String, opener: Opener) -> Arc<Self> {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let worker_status = status.clone();
        std::thread::Builder::new()
            .name("guide-light".into())
            .spawn(move || worker(rx, opener, worker_status))
            .expect("cannot start the guide light thread");
        Arc::new(Self {
            requests: Mutex::new(tx),
            status,
            device,
        })
    }

    /// Queues a `light.program`; returns at once (the wake session must not
    /// wait on the light).
    pub fn start_program(&self, body: Value) {
        self.send(Request {
            op: "light.program".into(),
            body,
            reply: None,
        });
    }

    /// Sends a request and waits for the ESP32's answer body
    /// (`GenServer.call` with a 5 s timeout).
    pub fn request_blocking(&self, op: &str, body: Value) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        self.send(Request {
            op: op.into(),
            body,
            reply: Some(tx),
        });
        match rx.recv_timeout(CALL_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("light_unavailable".into()),
            Err(mpsc::RecvTimeoutError::Timeout) => Err("light_timeout".into()),
        }
    }

    /// [`GuideLight::request_blocking`] off the async runtime.
    #[allow(dead_code)]
    pub async fn request(self: &Arc<Self>, op: &str, body: Value) -> Result<Value, String> {
        let light = self.clone();
        let op = op.to_string();
        tokio::task::spawn_blocking(move || light.request_blocking(&op, body))
            .await
            .unwrap_or_else(|_| Err("light_unavailable".into()))
    }

    pub fn status(&self) -> Value {
        let last_error = self.status.lock().unwrap().last_error.clone();
        json!({
            "state": if last_error.is_some() { "unavailable" } else { "available" },
            "device": self.device,
            "last_error": last_error,
        })
    }

    fn send(&self, request: Request) {
        let _ = self.requests.lock().unwrap().send(request);
    }
}

fn worker(requests: mpsc::Receiver<Request>, mut opener: Opener, status: Arc<Mutex<Status>>) {
    // The ESP32 remembers request ids across our restarts: a new prefix per
    // boot keeps a fresh request from being answered as a repeated one.
    let boot = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let mut sequence: u64 = 0;
    let mut link: Option<Box<dyn Link>> = None;

    for request in requests {
        sequence += 1;
        let id = format!("guide-light-{boot}-{sequence}");
        let line = json!({ "v": 1, "id": id, "op": request.op, "body": request.body }).to_string();

        let result = match link.take().map(Ok).unwrap_or_else(&mut opener) {
            Ok(mut open) => match exchange(open.as_mut(), &id, &line) {
                Ok(answer) => {
                    link = Some(open);
                    check_answer(&answer)
                }
                // The link is reopened on the next request.
                Err(e) => Err(Failure::Link(e.to_string())),
            },
            Err(e) => Err(Failure::Link(format!("open: {e}"))),
        };

        let reply = match result {
            Ok(body) => {
                status.lock().unwrap().last_error = None;
                Ok(body)
            }
            // A rejected request is the caller's mistake: the link stays up.
            Err(Failure::Rejected(code)) => Err(format!("rejected:{code}")),
            Err(Failure::Link(reason)) => {
                let mut status = status.lock().unwrap();
                if status.last_error.is_none() {
                    eprintln!("guide light: {reason}");
                }
                status.last_error = Some(reason);
                Err("light_unavailable".into())
            }
        };
        if let Some(tx) = request.reply {
            let _ = tx.send(reply);
        }
    }
}

enum Failure {
    Rejected(String),
    Link(String),
}

/// Sends `line` until the answer carrying `id` comes back, `ATTEMPTS` times.
fn exchange(link: &mut dyn Link, id: &str, line: &str) -> io::Result<Value> {
    for _ in 0..ATTEMPTS {
        // Stale lines (console output, late answers) must not be taken for ours.
        link.flush_input()?;
        link.write_line(line)?;
        let deadline = Instant::now() + ATTEMPT_TIMEOUT;
        while let Some(received) = link.read_line(deadline)? {
            if let Ok(answer) = serde_json::from_str::<Value>(received.trim()) {
                if answer.get("id").and_then(Value::as_str) == Some(id) {
                    return Ok(answer);
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "guide_light_timeout",
    ))
}

fn check_answer(answer: &Value) -> Result<Value, Failure> {
    if answer.get("status").and_then(Value::as_str) == Some("ok") {
        return Ok(answer.get("body").cloned().unwrap_or_else(|| json!({})));
    }
    match answer.pointer("/error/code").and_then(Value::as_str) {
        Some(code) => Err(Failure::Rejected(code.to_string())),
        None => Err(Failure::Link("invalid_guide_light_response".into())),
    }
}

/// A raw 115200 8N1 tty.
pub struct SerialLink {
    fd: libc::c_int,
    pending: Vec<u8>,
}

impl SerialLink {
    pub fn open(path: &std::path::Path) -> io::Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in path"))?;
        // SAFETY: plain libc calls on a descriptor owned by this struct.
        unsafe {
            let fd = libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let link = SerialLink {
                fd,
                pending: Vec::new(),
            };
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut tio) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::cfmakeraw(&mut tio);
            tio.c_cflag |= libc::CLOCAL | libc::CREAD;
            tio.c_cflag &= !(libc::CSTOPB | libc::CRTSCTS);
            // Reads return after 100 ms without data.
            tio.c_cc[libc::VMIN] = 0;
            tio.c_cc[libc::VTIME] = 1;
            if libc::cfsetispeed(&mut tio, SPEED) != 0
                || libc::cfsetospeed(&mut tio, SPEED) != 0
                || libc::tcsetattr(fd, libc::TCSANOW, &tio) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(link)
        }
    }
}

impl Drop for SerialLink {
    fn drop(&mut self) {
        // SAFETY: the descriptor is ours and closed once.
        unsafe {
            libc::close(self.fd);
        }
    }
}

impl Link for SerialLink {
    fn flush_input(&mut self) -> io::Result<()> {
        self.pending.clear();
        // SAFETY: valid descriptor.
        if unsafe { libc::tcflush(self.fd, libc::TCIFLUSH) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\n');
        let mut written = 0;
        while written < bytes.len() {
            // SAFETY: the slice outlives the call.
            let n = unsafe {
                libc::write(
                    self.fd,
                    bytes[written..].as_ptr().cast(),
                    bytes.len() - written,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            written += n as usize;
        }
        Ok(())
    }

    fn read_line(&mut self, deadline: Instant) -> io::Result<Option<String>> {
        loop {
            if let Some(end) = self.pending.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
            if self.pending.len() > MAX_LINE {
                // Garbage without a separator (strip glitches): start over.
                self.pending.clear();
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let mut buffer = [0u8; 256];
            // SAFETY: the buffer outlives the call.
            let n = unsafe { libc::read(self.fd, buffer.as_mut_ptr().cast(), buffer.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            self.pending.extend_from_slice(&buffer[..n as usize]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// An ESP32 that drops the first `drop_first` requests, prints console
    /// noise, and answers `light.get` with an error for `op == "bad"`.
    struct FakeEsp {
        sent: Arc<Mutex<Vec<Value>>>,
        inbox: VecDeque<String>,
        drop_first: usize,
    }

    impl Link for FakeEsp {
        fn flush_input(&mut self) -> io::Result<()> {
            self.inbox.clear();
            Ok(())
        }

        fn write_line(&mut self, line: &str) -> io::Result<()> {
            let request: Value = serde_json::from_str(line).unwrap();
            self.sent.lock().unwrap().push(request.clone());
            self.inbox
                .push_back("[  12.3] kernel console noise\n".into());
            if self.drop_first > 0 {
                self.drop_first -= 1;
                return Ok(());
            }
            self.inbox
                .push_back(json!({ "id": "someone-else", "status": "ok" }).to_string() + "\n");
            let answer = if request["op"] == "bad" {
                json!({ "id": request["id"], "status": "error", "error": { "code": "validation_failed" } })
            } else {
                json!({ "id": request["id"], "status": "ok", "body": { "op": request["op"] } })
            };
            self.inbox.push_back(answer.to_string() + "\n");
            Ok(())
        }

        fn read_line(&mut self, _deadline: Instant) -> io::Result<Option<String>> {
            Ok(self.inbox.pop_front())
        }
    }

    fn fake_light(drop_first: usize) -> (Arc<GuideLight>, Arc<Mutex<Vec<Value>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = sent.clone();
        let mut drop_first = Some(drop_first);
        let light = GuideLight::with_opener(
            "fake".into(),
            Box::new(move || {
                Ok(Box::new(FakeEsp {
                    sent: log.clone(),
                    inbox: VecDeque::new(),
                    drop_first: drop_first.take().unwrap_or(0),
                }) as Box<dyn Link>)
            }),
        );
        (light, sent)
    }

    #[tokio::test]
    async fn sends_envelopes_and_matches_answers_by_id() {
        let (light, sent) = fake_light(0);
        let body = light.request("light.get", json!({})).await.unwrap();
        assert_eq!(body, json!({ "op": "light.get" }));

        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["v"], 1);
        assert_eq!(sent[0]["op"], "light.get");
        assert!(sent[0]["id"].as_str().unwrap().starts_with("guide-light-"));
        assert_eq!(light.status()["state"], "available");
    }

    #[tokio::test]
    async fn repeats_an_unanswered_request_with_the_same_id() {
        let (light, sent) = fake_light(2);
        light
            .request("light.program", json!({ "program": "off" }))
            .await
            .unwrap();
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert!(sent.iter().all(|r| r["id"] == sent[0]["id"]));
    }

    #[tokio::test]
    async fn gives_up_after_four_attempts_and_reports_it() {
        let (light, sent) = fake_light(10);
        let error = light.request("light.get", json!({})).await.unwrap_err();
        assert_eq!(error, "light_unavailable");
        assert_eq!(sent.lock().unwrap().len(), ATTEMPTS);
        assert_eq!(light.status()["state"], "unavailable");
    }

    #[tokio::test]
    async fn passes_rejections_through_and_keeps_programs_in_order() {
        let (light, sent) = fake_light(0);
        assert_eq!(
            light.request("bad", json!({})).await.unwrap_err(),
            "rejected:validation_failed"
        );
        light.start_program(json!({ "program": "dawn", "duration_ms": 600_000 }));
        light.start_program(json!({ "program": "off" }));
        light.request("light.get", json!({})).await.unwrap();

        let sent = sent.lock().unwrap();
        let programs: Vec<&Value> = sent.iter().map(|r| &r["body"]["program"]).collect();
        assert_eq!(programs[1..3], [&json!("dawn"), &json!("off")]);
        let ids: std::collections::HashSet<&str> =
            sent.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 4, "each request has its own id");
    }

    #[test]
    fn serial_link_reports_a_missing_device() {
        assert!(SerialLink::open(std::path::Path::new("/dev/does-not-exist")).is_err());
    }
}
