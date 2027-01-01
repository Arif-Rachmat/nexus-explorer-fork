//! Each shell owns a fresh pair of queues. Dropping the input sender requests
//! shutdown, including when a tab disappears before startup completes.
use flume::{Receiver, Sender};
use portable_pty::{native_pty_system, Child, CommandBuilder, ExitStatus, MasterPty, PtySize};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

const IDLE: Duration = Duration::from_millis(8);

#[derive(Debug)]
pub enum PtyEvent {
    Started(Option<u32>),
    Output(Vec<u8>),
    Exited(u32),
    Failed(String),
}

enum Input {
    Bytes(Vec<u8>),
    Resize(PtySize),
}

pub struct PtyService {
    input: Sender<Input>,
}

impl PtyService {
    pub fn start(path: PathBuf, size: PtySize) -> io::Result<(Self, Receiver<PtyEvent>)> {
        Self::spawn(None, path, size)
    }

    pub fn start_profile(
        path: PathBuf,
        size: PtySize,
        shell: Option<&std::path::Path>,
        args: &[String],
    ) -> io::Result<(Self, Receiver<PtyEvent>)> {
        let Some(shell) = shell else {
            if !args.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Shell arguments require an explicit shell",
                ));
            }
            return Self::start(path, size);
        };
        if !shell.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Shell path must be absolute",
            ));
        }
        let mut cmd = CommandBuilder::new(shell);
        cmd.args(args);
        #[cfg(unix)]
        cmd.env("SHELL", shell);
        Self::spawn(Some(cmd), path, size)
    }

    fn spawn(
        cmd: Option<CommandBuilder>,
        path: PathBuf,
        size: PtySize,
    ) -> io::Result<(Self, Receiver<PtyEvent>)> {
        let (input, commands) = flume::bounded(128);
        let (events, output) = flume::bounded(64);
        thread::Builder::new()
            .name("terminal-pty".into())
            .spawn(move || {
                let result = (|| -> io::Result<ExitStatus> {
                    if !path.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "Shell directory unavailable",
                        ));
                    }
                    let mut cmd = cmd.unwrap_or_else(default_shell);
                    cmd.cwd(path);
                    cmd.env("TERM", "xterm-256color");
                    cmd.env_remove("TERM_PROGRAM");
                    cmd.env_remove("TMUX");
                    let pair = native_pty_system()
                        .openpty(size)
                        .map_err(io::Error::other)?;
                    let mut child = pair.slave.spawn_command(cmd).map_err(io::Error::other)?;
                    drop(pair.slave);
                    let _ = events.send(PtyEvent::Started(child.process_id()));
                    let result = drive(pair.master, child.as_mut(), &commands, &events);
                    // A transport error must not orphan the shell.
                    if result.is_err() && matches!(child.try_wait(), Ok(None)) {
                        let _ = child.kill();
                        child.wait()?;
                    }
                    result
                })();
                let _ = events.send(match result {
                    Ok(status) => PtyEvent::Exited(status.exit_code()),
                    Err(err) => PtyEvent::Failed(err.to_string()),
                });
            })?;
        Ok((Self { input }, output))
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), &'static str> {
        if bytes.len() > 1024 * 1024 {
            return Err("Terminal input exceeds 1 MiB");
        }
        self.send(Input::Bytes(bytes.to_vec()))
    }

    pub fn resize(&self, size: PtySize) -> Result<(), &'static str> {
        self.send(Input::Resize(size))
    }

    fn send(&self, input: Input) -> Result<(), &'static str> {
        self.input.try_send(input).map_err(|e| match e {
            flume::TrySendError::Full(_) => "Terminal input queue full",
            flume::TrySendError::Disconnected(_) => "Shell is no longer running",
        })
    }
}

fn default_shell() -> CommandBuilder {
    // portable-pty 0.8 replaces SHELL with the passwd entry in its base environment.
    #[cfg(unix)]
    if let Some(shell) = std::env::var_os("SHELL")
        .map(PathBuf::from)
        .filter(|s| s.is_absolute() && s.is_file())
    {
        let mut cmd = CommandBuilder::new(&shell);
        cmd.env("SHELL", shell);
        return cmd;
    }
    CommandBuilder::new_default_prog()
}

#[cfg(unix)]
fn drive(
    master: Box<dyn MasterPty + Send>,
    child: &mut dyn Child,
    commands: &Receiver<Input>,
    events: &Sender<PtyEvent>,
) -> io::Result<ExitStatus> {
    use std::os::fd::BorrowedFd;

    let fd = master
        .as_raw_fd()
        .ok_or_else(|| io::Error::other("Missing PTY descriptor"))?;
    // SAFETY: master owns this open descriptor for the duration of the borrow.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let mut stream = std::fs::File::from(fd.try_clone_to_owned()?);
    // A stalled foreground program must not block shutdown or output draining.
    use std::os::fd::AsRawFd;
    let mut nonblocking: libc::c_int = 1;
    // SAFETY: FIONBIO takes a pointer to a live int and does not retain it.
    if unsafe { libc::ioctl(stream.as_raw_fd(), libc::FIONBIO, &mut nonblocking) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = [0; 8192];
    let mut pending = Vec::new();
    let mut offset = 0;
    let mut status = None;
    let mut drained = 0;
    let mut blocked_output = None;
    loop {
        if status.is_none() {
            status = child.try_wait()?;
            if status.is_none() && (commands.is_disconnected() || events.is_disconnected()) {
                child.kill()?;
                status = Some(child.wait()?);
            }
        }
        // Retry a full queue without reading ahead or losing bytes. Check
        // cancellation and reap the shell even while the UI is stalled.
        if let Some(packet) = blocked_output.take() {
            if let Err(flume::SendTimeoutError::Timeout(packet)) = events.send_timeout(packet, IDLE)
            {
                blocked_output = Some(packet);
            }
            continue;
        }
        // Check for exit before reading. Descendants may still hold a slave:
        // finish once the shell is reaped and its buffered bytes are drained.
        let idle = match stream.read(&mut buffer) {
            Ok(0) => true,
            Ok(n) => {
                if status.is_some() {
                    // Bound a surviving descendant that continues writing after shell exit.
                    drained += n;
                    if drained > 1024 * 1024 {
                        return Err(io::Error::other("PTY output continued after shell exit"));
                    }
                }
                let packet = PtyEvent::Output(buffer[..n].to_vec());
                if let Err(flume::TrySendError::Full(packet)) = events.try_send(packet) {
                    blocked_output = Some(packet);
                    continue;
                }
                false
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.raw_os_error() == Some(libc::EIO) =>
            {
                true
            }
            Err(e) => return Err(e),
        };
        if let Some(exit) = &status {
            if idle || events.is_disconnected() {
                return Ok(exit.clone());
            }
            continue;
        }
        if offset == pending.len() {
            let timeout = if idle { IDLE } else { Duration::ZERO };
            match commands.recv_timeout(timeout) {
                Ok(Input::Bytes(bytes)) => {
                    pending = bytes;
                    offset = 0;
                }
                Ok(Input::Resize(size)) => {
                    master.resize(size).map_err(io::Error::other)?;
                    continue;
                }
                Err(_) => continue,
            }
        }
        if offset < pending.len() {
            match stream.write(&pending[offset..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => offset += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if idle {
                        thread::sleep(IDLE);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(windows)]
fn drive(
    master: Box<dyn MasterPty + Send>,
    child: &mut dyn Child,
    commands: &Receiver<Input>,
    events: &Sender<PtyEvent>,
) -> io::Result<ExitStatus> {
    let mut reader = master.try_clone_reader().map_err(io::Error::other)?;
    let mut writer = master.take_writer().map_err(io::Error::other)?;
    // ConPTY's synchronous pipes require independent readers and writers.
    // Keep draining output while closing the pseudoconsole, then join off-UI.
    thread::scope(|scope| {
        let (writes, input) = flume::bounded::<Vec<u8>>(128);
        let read = scope.spawn(move || -> io::Result<()> {
            let mut buffer = [0; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => return Ok(()),
                    Ok(n) => {
                        let _ = events.send(PtyEvent::Output(buffer[..n].to_vec()));
                    }
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
        });
        let write = scope.spawn(move || -> io::Result<()> {
            for bytes in input {
                writer.write_all(&bytes)?;
            }
            Ok(())
        });
        let result = (|| loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if commands.is_disconnected()
                || events.is_disconnected()
                || read.is_finished()
                || write.is_finished()
            {
                child.kill()?;
                return child.wait();
            }
            match commands.recv_timeout(IDLE) {
                Ok(Input::Bytes(bytes)) => writes
                    .try_send(bytes)
                    .map_err(|_| io::Error::other("Terminal writer unavailable"))?,
                Ok(Input::Resize(size)) => master.resize(size).map_err(io::Error::other)?,
                Err(_) => (),
            }
        })();
        drop(writes);
        drop(master);
        read.join()
            .map_err(|_| io::Error::other("Terminal reader failed"))??;
        write
            .join()
            .map_err(|_| io::Error::other("Terminal writer failed"))??;
        result
    })
}

pub mod key_codes {
    pub const ENTER: &[u8] = b"\r";
    pub const TAB: &[u8] = b"\t";
    pub const BACKSPACE: &[u8] = b"\x7f";
    pub const ESCAPE: &[u8] = b"\x1b";
    pub const DELETE: &[u8] = b"\x1b[3~";

    pub const UP: &[u8] = b"\x1b[A";
    pub const DOWN: &[u8] = b"\x1b[B";
    pub const RIGHT: &[u8] = b"\x1b[C";
    pub const LEFT: &[u8] = b"\x1b[D";

    pub const HOME: &[u8] = b"\x1b[H";
    pub const END: &[u8] = b"\x1b[F";
    pub const PAGE_UP: &[u8] = b"\x1b[5~";
    pub const PAGE_DOWN: &[u8] = b"\x1b[6~";

    pub const CTRL_C: &[u8] = b"\x03";
    pub const CTRL_D: &[u8] = b"\x04";
    pub const CTRL_Z: &[u8] = b"\x1a";
    pub const CTRL_L: &[u8] = b"\x0c";
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn shell() -> (PtyService, Receiver<PtyEvent>, u32) {
        #[cfg(unix)]
        let cmd = CommandBuilder::new("/bin/sh");
        #[cfg(windows)]
        let cmd = CommandBuilder::new("cmd.exe");
        let (pty, events) =
            PtyService::spawn(Some(cmd), std::env::temp_dir(), PtySize::default()).unwrap();
        let PtyEvent::Started(Some(pid)) = events.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("shell did not start");
        };
        (pty, events, pid)
    }

    fn finish(events: Receiver<PtyEvent>) -> (u32, String) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        loop {
            match events.recv_deadline(deadline).expect("shell did not exit") {
                PtyEvent::Output(bytes) => output.extend(bytes),
                PtyEvent::Exited(code) => {
                    return (code, String::from_utf8_lossy(&output).into_owned())
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn profiles_reject_ambiguous_commands() {
        for shell in [None, Some(std::path::Path::new("local"))] {
            assert!(PtyService::start_profile(
                std::env::temp_dir(),
                PtySize::default(),
                shell,
                &["-i".into()]
            )
            .is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn profile_preserves_argument_boundaries() {
        let args = ["-c", "printf '%s' \"$1\"", "shell", "a b; $HOME"].map(String::from);
        let (_pty, events) = PtyService::start_profile(
            std::env::temp_dir(),
            PtySize::default(),
            Some(std::path::Path::new("/bin/sh")),
            &args,
        )
        .unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(PtyEvent::Started(_))
        ));
        assert_eq!(finish(events), (0, "a b; $HOME".into()));
    }

    #[test]
    fn invalid_program_reports_failure() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = CommandBuilder::new(dir.path().join("no-such-shell"));
        let (_pty, events) =
            PtyService::spawn(Some(cmd), dir.path().into(), PtySize::default()).unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(PtyEvent::Failed(_))
        ));
    }

    #[test]
    fn exit_preserves_final_output_and_status() {
        let (pty, events, _) = shell();
        #[cfg(unix)]
        pty.write(b"printf '%s%s' final output; exit 7\r").unwrap();
        #[cfg(windows)]
        pty.write(b"echo finaloutput & exit 7\r").unwrap();
        let (code, text) = finish(events);
        assert_eq!(code, 7);
        assert!(text.contains("finaloutput"), "{text}");
    }

    #[test]
    fn terminate_waits_for_child_off_caller_thread() {
        let (pty, events, _) = shell();
        drop(pty);
        finish(events);
    }

    #[cfg(unix)]
    #[test]
    fn resize_and_control_d() {
        let (pty, events, _) = shell();
        pty.resize(PtySize {
            cols: 99,
            rows: 31,
            ..Default::default()
        })
        .unwrap();
        // In canonical mode an early Ctrl+D can be consumed before the
        // shell switches back to its interactive line editor.
        pty.write(b"PS1='rea''dy> '; stty size\r").unwrap();
        let output = wait_for_output(&events, "ready> ");
        assert!(output.contains("31 99"), "{output}");
        pty.write(key_codes::CTRL_D).unwrap();
        assert_eq!(finish(events).0, 0);
    }

    #[cfg(unix)]
    fn wait_for_output(events: &Receiver<PtyEvent>, expected: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut text = Vec::new();
        while !String::from_utf8_lossy(&text).contains(expected) {
            let Ok(PtyEvent::Output(bytes)) = events.recv_deadline(deadline) else {
                panic!(
                    "expected {expected:?}, received {:?}",
                    String::from_utf8_lossy(&text)
                );
            };
            text.extend(bytes);
        }
        String::from_utf8_lossy(&text).into_owned()
    }

    #[cfg(unix)]
    #[test]
    fn control_c_recovers_prompt_and_input() {
        let (pty, events, _) = shell();
        pty.write(b"printf '%s%s' read ing; read name\r").unwrap();
        wait_for_output(&events, "reading");
        pty.write(key_codes::CTRL_C).unwrap();
        pty.write(b"\rexit 9\r").unwrap();
        assert_eq!(finish(events).0, 9);
    }

    #[cfg(unix)]
    #[test]
    fn termination_survives_backpressure() {
        let (pty, events, pid) = shell();
        pty.write(b"while :; do echo 12345678901234567890; done\r")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !events.is_full() {
            assert!(Instant::now() < deadline, "output queue did not fill");
            thread::sleep(Duration::from_millis(5));
        }
        drop(pty);
        // A stalled UI should not have to drain output to let the worker
        // terminate and reap the shell. Signal zero only checks existence.
        let deadline = Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(pid as i32, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "shell still present with full output queue"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        finish(events);
    }

    #[cfg(unix)]
    #[test]
    fn repeated_sessions_reap_every_child() {
        for _ in 0..100 {
            let (pty, events, pid) = shell();
            pty.write(b"exit 0\r").unwrap();
            assert_eq!(finish(events).0, 0);
            // SAFETY: WNOHANG never blocks and a null status discards the code.
            assert_eq!(
                unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
        }
    }
}
