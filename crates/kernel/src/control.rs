//! The control channel: what the VMM tells the kernel, and what the
//! kernel tells it back (contract v1; the format is `jk_core::control`).
//!
//! The kernel says `HELLO` and waits for `CONFIG` before it starts the
//! program: the environment, the host name and the time come with it. It
//! says `READY` when the program runs and `EXIT` with its status when it
//! ends. Meanwhile a thread listens for `SHUTDOWN` and `SIGNAL`.
//!
//! Everything that arrives is input. A message that is not the protocol
//! closes the channel and changes nothing else: the program goes on with
//! the configuration it had.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use jk_core::control::{Config, FEATURE_SIGNAL, Frames, ToGuest, ToHost, VERSION};
use jk_hal::sync::{Once, SpinLock};

use crate::dev::Stream;
use crate::process::Process;
use crate::signal::{self, SigInfo};
use crate::{klog, report, sched};

/// How long the host has to answer `HELLO`.
const CONFIG_WAIT_NS: u64 = 5_000_000_000;

static PORT: Once<Arc<dyn Stream>> = Once::new();
/// `HELLO` was sent and answered: the host follows what the kernel says.
static OPEN: AtomicBool = AtomicBool::new(false);
static HOSTNAME: Once<String> = Once::new();

/// The program, once it runs, and a shutdown asked for before it did.
struct Program {
    process: Option<Arc<Process>>,
    /// Signal and grace, in milliseconds, of a shutdown that waits for
    /// the program to exist.
    pending: Option<(u8, u32)>,
}

static PROGRAM: SpinLock<Program> = SpinLock::new(Program {
    process: None,
    pending: None,
});

/// Takes the stream the channel runs over. The first one found is it.
pub fn attach(port: Arc<dyn Stream>) {
    PORT.call_once(|| port);
}

/// The host name the VMM gave, if it gave one.
pub fn hostname() -> Option<&'static str> {
    HOSTNAME.get().map(String::as_str)
}

/// Why the kernel has no configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The port stopped working.
    Closed,
    /// The host sent something that is not the protocol.
    Protocol,
    /// No `CONFIG` within the time the contract gives.
    Silence,
}

/// What has arrived and is not yet a whole message.
struct Inbox {
    frames: Frames,
    bytes: Vec<u8>,
    at: usize,
}

impl Inbox {
    /// The next message, waiting until `deadline` for the bytes of it.
    /// `Ok(None)` when the time passed first.
    fn next(
        &mut self,
        port: &dyn Stream,
        deadline: Option<u64>,
    ) -> Result<Option<ToGuest>, Failure> {
        loop {
            let mut input = &self.bytes[self.at..];
            let before = input.len();
            let frame = self.frames.next(&mut input).map_err(|e| {
                klog!("control: {e:?}");
                Failure::Protocol
            })?;
            self.at += before - input.len();
            if let Some((kind, body)) = frame {
                match ToGuest::decode(kind, &body) {
                    Ok(Some(message)) => return Ok(Some(message)),
                    // A message of a later version that may be ignored.
                    Ok(None) => continue,
                    Err(e) => {
                        klog!("control: {e:?}");
                        return Err(Failure::Protocol);
                    }
                }
            }
            self.bytes.clear();
            self.at = 0;
            if port
                .receive(&mut self.bytes, deadline)
                .map_err(|_| Failure::Closed)?
                == 0
            {
                return Ok(None);
            }
        }
    }
}

fn send(message: &ToHost) {
    if let Some(port) = PORT.get()
        && port.send(&message.encode()).is_err()
    {
        OPEN.store(false, Ordering::Release);
    }
}

/// Says `HELLO` and waits for the configuration. `Ok(None)` on a machine
/// without the channel: the kernel then runs with what its command line
/// says, as under a test harness.
pub fn configure() -> Result<Option<Config>, Failure> {
    let Some(port) = PORT.get() else {
        return Ok(None);
    };
    let hello = ToHost::Hello {
        version: VERSION,
        features: FEATURE_SIGNAL,
        kernel: concat!("Jerboa kernel ", env!("CARGO_PKG_VERSION")).into(),
    };
    port.send(&hello.encode()).map_err(|_| Failure::Closed)?;
    let mut inbox = Inbox {
        frames: Frames::new(),
        bytes: Vec::new(),
        at: 0,
    };
    let deadline = jk_hal::time::now_ns() + CONFIG_WAIT_NS;
    let config = loop {
        match inbox.next(port.as_ref(), Some(deadline)) {
            Ok(Some(ToGuest::Config(config))) => break config,
            Ok(Some(ToGuest::Ping(_))) => {}
            // Nothing else comes before the configuration.
            Ok(Some(_)) => {
                port.close();
                return Err(Failure::Protocol);
            }
            Ok(None) => {
                port.close();
                return Err(Failure::Silence);
            }
            Err(e) => {
                port.close();
                return Err(e);
            }
        }
    };
    if !config.hostname.is_empty() {
        HOSTNAME.call_once(|| config.hostname.clone());
    }
    OPEN.store(true, Ordering::Release);
    let listener = sched::spawn(
        sched::Spawn {
            name: "control",
            process: None,
            tls: None,
            inherit: false,
        },
        move || listen(inbox),
    );
    if listener.is_none() {
        report!(
            crate::log::WARNING,
            "control: no memory for the thread that listens; the host cannot stop the program"
        );
    }
    Ok(Some(config))
}

/// Receives what the host sends for as long as the VM runs.
fn listen(mut inbox: Inbox) {
    let Some(port) = PORT.get() else {
        return;
    };
    loop {
        match inbox.next(port.as_ref(), None) {
            Ok(Some(ToGuest::Shutdown {
                id,
                grace_ms,
                signal,
            })) => {
                send(&ToHost::ShutdownAck(id));
                let process = {
                    let mut program = PROGRAM.lock();
                    if program.process.is_none() {
                        program.pending = Some((signal, grace_ms));
                    }
                    program.process.clone()
                };
                if let Some(process) = process {
                    stop(process, signal, grace_ms);
                }
            }
            Ok(Some(ToGuest::Signal(signo))) => {
                let process = PROGRAM.lock().process.clone();
                if let Some(process) = process {
                    deliver(&process, signo);
                }
            }
            Ok(Some(ToGuest::Ping(_))) => {}
            // The configuration is taken once: a second one changes
            // nothing the program has already been started with.
            Ok(Some(ToGuest::Config(_))) => klog!("control: a second CONFIG is ignored"),
            Ok(None) => {}
            Err(e) => {
                klog!("control: channel closed ({e:?}); the program goes on");
                OPEN.store(false, Ordering::Release);
                port.close();
                return;
            }
        }
    }
}

/// Sends the program a signal the host asked for, if it is one.
fn deliver(process: &Arc<Process>, signo: u8) {
    if (1..=64).contains(&signo) {
        signal::send_process(process, SigInfo::user(signo, 0, 0));
    } else {
        klog!("control: {signo} is not a signal");
    }
}

/// An orderly stop: the signal now, and the end whether the program
/// heeds it or not once the grace has passed.
fn stop(process: Arc<Process>, signo: u8, grace_ms: u32) {
    deliver(&process, if signo == 0 { signal::SIGTERM } else { signo });
    let deadline = jk_hal::time::now_ns() + u64::from(grace_ms) * 1_000_000;
    let timer = sched::spawn(
        sched::Spawn {
            name: "grace",
            process: None,
            tls: None,
            inherit: false,
        },
        move || {
            sched::wait::sleep_until(deadline, false);
            if !process.exiting() {
                klog!(
                    "{} (pid {}): still running {grace_ms} ms after the host asked it to stop",
                    process.name,
                    process.pid
                );
                process.kill_by(signal::SIGKILL);
            }
        },
    );
    if timer.is_none() {
        klog!("control: no memory to time the shutdown; the program is not forced to end");
    }
}

/// The program runs: the host is told, and a shutdown that came before
/// there was a program to stop is carried out.
pub fn started(process: &Arc<Process>) {
    let pending = {
        let mut program = PROGRAM.lock();
        program.process = Some(process.clone());
        program.pending.take()
    };
    if OPEN.load(Ordering::Acquire) {
        send(&ToHost::Ready);
    }
    if let Some((signo, grace_ms)) = pending {
        stop(process.clone(), signo, grace_ms);
    }
}

/// `LOG`: a line for the host's operator. Nothing when the channel is
/// not open; a line too long for a message is cut.
pub fn log(level: u8, args: core::fmt::Arguments) {
    /// Well under what a frame may carry, and what a person reads.
    const MAX: usize = 1024;
    if !OPEN.load(Ordering::Acquire) {
        return;
    }
    let mut message = alloc::format!("{args}");
    if message.len() > MAX {
        let mut end = MAX;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    send(&ToHost::Log { level, message });
}

/// The program ended with `code`: the last thing the host hears.
pub fn exit(code: i32) {
    if OPEN.swap(false, Ordering::AcqRel) {
        send(&ToHost::Exit(code));
    }
}
