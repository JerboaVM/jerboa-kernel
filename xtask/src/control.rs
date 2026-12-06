//! The host's end of the control channel, played by the test harness.
//!
//! QEMU connects its virtio-console to a socket; this is who answers on
//! it: `CONFIG` to the kernel's `HELLO`, and whatever a test wants said
//! when a line appears on the console. Everything the kernel says is kept
//! for the test to look at.

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jk_core::control::{Config, Frames, ToGuest, ToHost, VERSION};

/// Something for the host to say.
#[derive(Clone, Copy)]
pub enum Say {
    Shutdown {
        id: u64,
        grace_ms: u32,
        signal: u8,
    },
    Signal(u8),
    /// Bytes as they are: what a broken or hostile host would send.
    Raw(&'static [u8]),
}

/// What the host of a test does.
pub struct Host {
    /// Whether `HELLO` is answered at all.
    pub answers: bool,
    pub hostname: &'static str,
    pub env: &'static [(&'static str, &'static str)],
    /// Seconds since the epoch the guest is told it is.
    pub time: u64,
    /// What to say when a console line contains the text.
    pub steps: &'static [(&'static str, Say)],
    /// What the kernel must have said, in order: each a piece of a
    /// message as `{:?}` prints it.
    pub heard: &'static [&'static str],
}

/// The host of a VM whose test says nothing about the channel but needs
/// what it configures.
pub const PLAIN: Host = Host {
    answers: true,
    hostname: "",
    env: &[],
    time: 1_750_000_000,
    steps: &[],
    heard: &[],
};

/// A channel being served.
pub struct Session {
    path: PathBuf,
    stream: Arc<Mutex<Option<UnixStream>>>,
    heard: Arc<Mutex<Vec<ToHost>>>,
    done: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    steps: Vec<(&'static str, Say)>,
}

impl Session {
    /// Listens on `path` and serves whoever connects as `host` says.
    pub fn listen(
        path: &Path,
        host: &Host,
        card: Option<&crate::netpeer::Card>,
        mounts: Vec<jk_core::control::Mount>,
    ) -> Result<Session, String> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let stream = Arc::new(Mutex::new(None));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let config = ToGuest::Config(Config {
            version: VERSION,
            features: 1,
            boot_time_ns: host.time * 1_000_000_000,
            hostname: host.hostname.into(),
            env: host
                .env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            nets: card
                .iter()
                .map(|card| jk_core::control::Net {
                    mac: card.mac,
                    prefix: card.prefix,
                    addr: card.ip,
                    gateway: card.gateway,
                    mtu: card.mtu,
                })
                .collect(),
            dns: card
                .and_then(|card| card.dns())
                .map(|dns| vec![dns.to_string()])
                .unwrap_or_default(),
            mounts,
            ..Config::default()
        })
        .encode();
        let answers = host.answers;
        let thread = {
            let (stream, heard, done) = (stream.clone(), heard.clone(), done.clone());
            std::thread::spawn(move || {
                // The VMM connects when it starts, or never if it could
                // not start.
                let mut connection = loop {
                    match listener.accept() {
                        Ok((connection, _)) => break connection,
                        Err(_) if done.load(Ordering::Acquire) => return,
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                };
                let _ = connection.set_nonblocking(false);
                *stream.lock().unwrap() = connection.try_clone().ok();
                let mut frames = Frames::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = match connection.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    let mut input = &buf[..n];
                    loop {
                        match frames.next(&mut input) {
                            Ok(Some((kind, body))) => {
                                let Ok(Some(message)) = ToHost::decode(kind, &body) else {
                                    continue;
                                };
                                let hello = matches!(message, ToHost::Hello { .. });
                                heard.lock().unwrap().push(message);
                                if hello && answers {
                                    let _ = connection.write_all(&config);
                                }
                            }
                            Ok(None) => break,
                            Err(_) => return,
                        }
                    }
                }
            })
        };
        Ok(Session {
            path: path.to_path_buf(),
            stream,
            heard,
            done,
            thread: Some(thread),
            steps: host.steps.to_vec(),
        })
    }

    /// A line appeared on the console: says what the test wants said
    /// then.
    pub fn line(&mut self, line: &str) {
        let Some(at) = self.steps.iter().position(|(text, _)| line.contains(text)) else {
            return;
        };
        let (_, say) = self.steps.remove(at);
        let bytes = match say {
            Say::Shutdown {
                id,
                grace_ms,
                signal,
            } => ToGuest::Shutdown {
                id,
                grace_ms,
                signal,
            }
            .encode(),
            Say::Signal(signal) => ToGuest::Signal(signal).encode(),
            Say::Raw(bytes) => bytes.to_vec(),
        };
        if let Some(stream) = self.stream.lock().unwrap().as_mut() {
            let _ = stream.write_all(&bytes);
        }
    }

    /// Ends the session, the VMM being gone: what the kernel said.
    pub fn finish(mut self) -> Vec<ToHost> {
        self.done.store(true, Ordering::Release);
        if let Some(stream) = self.stream.lock().unwrap().take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
        std::mem::take(&mut *self.heard.lock().unwrap())
    }
}

/// The first of `expect` that `heard` does not have, in order.
pub fn missing(heard: &[ToHost], expect: &[&'static str]) -> Option<&'static str> {
    let mut said = heard.iter().map(|m| format!("{m:?}"));
    expect
        .iter()
        .find(|want| !said.any(|m| m.contains(**want)))
        .copied()
}
