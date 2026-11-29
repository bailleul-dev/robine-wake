//! What the BEAM gives the v1 music receivers, for their Rust ports: a
//! GenServer-like mailbox with `Process.send_after/3` timers and a selective
//! receive, and supervised OS processes (`Port.open/2`, `MuonTrap.Daemon`)
//! whose merged stdout/stderr lines and exit arrive as messages.
//!
//! A child never outlives the thread that started it (`PR_SET_PDEATHSIG`),
//! as MuonTrap kills its process with the BEAM: receivers spawn from their
//! long-lived actor thread, never from a short-lived one.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// An actor's queue: channel messages, due timers, and messages a selective
/// receive put aside (they come first afterwards, in order).
pub struct Mailbox<M> {
    tx: Sender<M>,
    rx: Receiver<M>,
    timers: Vec<(Instant, u64, M)>,
    timer_seq: u64,
    deferred: VecDeque<M>,
}

impl<M> Mailbox<M> {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            timers: Vec::new(),
            timer_seq: 0,
            deferred: VecDeque::new(),
        }
    }

    pub fn sender(&self) -> Sender<M> {
        self.tx.clone()
    }

    /// `Process.send_after(self(), message, delay)`.
    pub fn send_after(&mut self, delay: Duration, message: M) {
        self.timer_seq += 1;
        self.timers
            .push((Instant::now() + delay, self.timer_seq, message));
    }

    fn take_due_timer(&mut self, now: Instant) -> Option<M> {
        let index = self
            .timers
            .iter()
            .enumerate()
            .filter(|(_, (at, _, _))| *at <= now)
            .min_by_key(|(_, (at, seq, _))| (*at, *seq))
            .map(|(index, _)| index)?;
        Some(self.timers.swap_remove(index).2)
    }

    fn next_timer(&self) -> Option<Instant> {
        self.timers.iter().map(|(at, _, _)| *at).min()
    }

    /// The next message, blocking.
    pub fn recv(&mut self) -> M {
        if let Some(message) = self.deferred.pop_front() {
            return message;
        }
        loop {
            let now = Instant::now();
            if let Some(message) = self.take_due_timer(now) {
                return message;
            }
            let received = match self.next_timer() {
                Some(at) => self.rx.recv_timeout(at.saturating_duration_since(now)),
                // The mailbox holds a sender: the channel never disconnects.
                None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            if let Ok(message) = received {
                return message;
            }
        }
    }

    /// A new message (not a deferred one) before `deadline`, for a selective
    /// receive: the caller [`defer`](Self::defer)s what it does not match.
    pub fn recv_until(&mut self, deadline: Instant) -> Option<M> {
        loop {
            let now = Instant::now();
            if let Some(message) = self.take_due_timer(now) {
                return Some(message);
            }
            if now >= deadline {
                return None;
            }
            let until = self.next_timer().map_or(deadline, |at| at.min(deadline));
            if let Ok(message) = self.rx.recv_timeout(until.saturating_duration_since(now)) {
                return Some(message);
            }
        }
    }

    pub fn defer(&mut self, message: M) {
        self.deferred.push_back(message);
    }
}

/// Output of a supervised process, delivered to its actor.
#[derive(Debug)]
pub enum ProcEvent {
    /// One line of merged stdout/stderr, without its newline.
    Line(u64, String),
    /// The output closed: the process exited (reap it with [`Proc::reap`]).
    Exit(u64),
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A supervised OS process.
pub struct Proc {
    pub id: u64,
    child: Child,
    stdin: Option<ChildStdin>,
}

/// stdout and stderr share one pipe (`:stderr_to_stdout`).
fn output_pipe() -> std::io::Result<(File, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let read = unsafe { File::from_raw_fd(fds[0]) };
    let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read, write))
}

impl Proc {
    /// Starts `executable`; every output line and the exit reach `tx`
    /// through `wrap`. `with_stdin` keeps a pipe open to its standard input.
    pub fn spawn<M: Send + 'static>(
        executable: &Path,
        args: &[String],
        with_stdin: bool,
        tx: Sender<M>,
        wrap: fn(ProcEvent) -> M,
    ) -> std::io::Result<Proc> {
        let (read, write) = output_pipe()?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut child = {
            // The command holds the write end until it is dropped: the reader
            // sees the end of the output only once the child closed its copies.
            let mut command = Command::new(executable);
            command
                .args(args)
                .stdin(if with_stdin {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::from(write.try_clone()?))
                .stderr(Stdio::from(write));
            unsafe {
                command.pre_exec(|| {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            command.spawn()?
        };
        let stdin = child.stdin.take();
        std::thread::Builder::new()
            .name(format!("proc-{id}"))
            .spawn(move || {
                let mut reader = BufReader::new(read);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match reader.read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            while line.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                                line.pop();
                            }
                            let text = String::from_utf8_lossy(&line).into_owned();
                            if tx.send(wrap(ProcEvent::Line(id, text))).is_err() {
                                return;
                            }
                        }
                    }
                }
                let _ = tx.send(wrap(ProcEvent::Exit(id)));
            })?;
        Ok(Proc { id, child, stdin })
    }

    /// `Port.command/2`; a process that is gone is not an error here.
    pub fn write(&mut self, data: &[u8]) {
        if let Some(stdin) = &mut self.stdin {
            if stdin.write_all(data).and_then(|()| stdin.flush()).is_err() {
                self.stdin = None;
            }
        }
    }

    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// Once its output closed: the exit status, killing a process that
    /// closed its output but lingers.
    pub fn reap(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                _ => return self.kill(),
            }
        }
    }

    /// `kill -9`, then reaped.
    pub fn kill(&mut self) -> ExitStatus {
        self.stdin = None;
        let _ = self.child.kill();
        self.child
            .wait()
            .unwrap_or_else(|_| ExitStatus::from_raw(libc::SIGKILL))
    }

    /// `MuonTrap.Daemon` stop: SIGTERM, SIGKILL after `grace`.
    pub fn terminate(&mut self, grace: Duration) -> ExitStatus {
        self.stdin = None;
        if let Ok(Some(status)) = self.child.try_wait() {
            return status;
        }
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.kill()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            self.kill();
        }
    }
}

/// An Erlang port's `exit_status`: the exit code, or 128 + the signal.
pub fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// `System.find_executable/1`.
pub fn find_executable(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// `true`/`1` (any case) in an environment flag.
pub fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Ok("1" | "true" | "yes" | "on")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timers_fire_in_order_and_deferred_messages_come_first() {
        let mut mailbox: Mailbox<u32> = Mailbox::new();
        mailbox.send_after(Duration::from_millis(30), 2);
        mailbox.send_after(Duration::from_millis(10), 1);
        mailbox.sender().send(0).unwrap();
        assert_eq!(mailbox.recv(), 0);
        assert_eq!(mailbox.recv(), 1);
        mailbox.defer(9);
        assert_eq!(
            mailbox.recv_until(Instant::now() + Duration::from_millis(5)),
            None
        );
        assert_eq!(mailbox.recv(), 9);
        assert_eq!(mailbox.recv(), 2);
    }

    #[test]
    fn merged_output_lines_then_exit() {
        let mut mailbox: Mailbox<ProcEvent> = Mailbox::new();
        let mut proc = Proc::spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "echo out; echo err >&2; exit 3".into()],
            false,
            mailbox.sender(),
            |event| event,
        )
        .unwrap();
        let mut lines = Vec::new();
        loop {
            match mailbox.recv() {
                ProcEvent::Line(id, line) if id == proc.id => lines.push(line),
                ProcEvent::Exit(id) if id == proc.id => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        lines.sort();
        assert_eq!(lines, ["err", "out"]);
        assert_eq!(exit_code(proc.reap()), 3);
    }

    #[test]
    fn terminate_escalates_to_sigkill() {
        let mailbox: Mailbox<ProcEvent> = Mailbox::new();
        let mut proc = Proc::spawn(
            Path::new("/bin/sh"),
            &[
                "-c".into(),
                "trap '' TERM; while :; do sleep 0.05; done".into(),
            ],
            false,
            mailbox.sender(),
            |event| event,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        let status = proc.terminate(Duration::from_millis(100));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }
}
