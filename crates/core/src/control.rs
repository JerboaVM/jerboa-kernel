//! The control channel between the VMM and the kernel (contract v1).
//!
//! One stream of bytes in each direction carries the environment, the
//! network and the mounts to the guest, and the shutdown, the signals and
//! the exit status both ways. This module is the format: frames out of a
//! stream, messages out of frames, and the reverse. Both directions are
//! here, the VMM's included, so that the tests and the test harness speak
//! to the kernel with the same code the kernel is checked against.
//!
//! Everything that arrives is input from the other side: every length is
//! checked against what is there before anything is allocated for it.

use alloc::string::String;
use alloc::vec::Vec;

/// The version of the contract this implements.
pub const VERSION: u16 = 1;

/// Most bytes a frame may announce (type and body).
pub const FRAME_MAX: usize = 1 << 20;

/// The guest accepts `SIGNAL`.
pub const FEATURE_SIGNAL: u32 = 1 << 0;
/// The kernel has restricted processes; informative.
pub const FEATURE_FORK: u32 = 1 << 1;

const HELLO: u8 = 0x01;
const READY: u8 = 0x02;
const EXIT: u8 = 0x03;
const SHUTDOWN_ACK: u8 = 0x04;
const LOG: u8 = 0x81;
const CONFIG: u8 = 0x10;
const SHUTDOWN: u8 = 0x11;
const SIGNAL: u8 = 0x12;
const PING: u8 = 0x90;

/// A type with this bit may be ignored by who does not know it.
const OPTIONAL: u8 = 0x80;

/// Why what arrived is not the protocol. The channel is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A frame of no bytes, or of more than [`FRAME_MAX`].
    Length(u32),
    /// A type that is not known and is not optional.
    Type(u8),
    /// A body that is not what its type says.
    Body(u8),
}

/// An interface of the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Net {
    pub mac: [u8; 6],
    pub prefix: u8,
    pub addr: [u8; 4],
    /// `0.0.0.0` for none.
    pub gateway: [u8; 4],
    pub mtu: u16,
}

/// A `Mount` of a volume on a virtio-blk disk.
pub const MOUNT_VOLUME: u8 = 0;
/// A `Mount` of a folder shared over virtio-9p.
pub const MOUNT_SHARE: u8 = 1;

/// Something to mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// [`MOUNT_VOLUME`] or [`MOUNT_SHARE`].
    pub class: u8,
    pub read_only: bool,
    /// The PCI slot of the device; 0 names a volume by its label alone.
    pub slot: u8,
    /// The file system's label, or the 9p mount tag.
    pub label: String,
    /// Where in the guest.
    pub path: String,
}

/// What the guest is to run with.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Config {
    /// The version of the contract the host implements.
    pub version: u16,
    /// The features of `HELLO` the host accepted.
    pub features: u32,
    /// Wall-clock time, UTC, in nanoseconds, when the message was sent.
    pub boot_time_ns: u64,
    /// Empty: the image's own.
    pub hostname: String,
    pub env: Vec<(String, String)>,
    pub nets: Vec<Net>,
    pub mounts: Vec<Mount>,
    pub dns: Vec<String>,
}

/// A message from the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToGuest {
    Config(Config),
    Shutdown {
        id: u64,
        grace_ms: u32,
        /// The signal to send the program.
        signal: u8,
    },
    Signal(u8),
    /// Keeps the channel alive; not answered.
    Ping(u64),
}

/// A message from the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToHost {
    Hello {
        version: u16,
        features: u32,
        /// The kernel's name and version.
        kernel: String,
    },
    /// The program has been started.
    Ready,
    /// The program's exit status, or 128 + signal.
    Exit(i32),
    ShutdownAck(u64),
    Log {
        level: u8,
        message: String,
    },
}

/// Reads fields off the front of a body.
struct Reader<'a> {
    body: &'a [u8],
    kind: u8,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, len: usize) -> Result<&'a [u8], Error> {
        if self.body.len() < len {
            return Err(Error::Body(self.kind));
        }
        let (head, rest) = self.body.split_at(len);
        self.body = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.bytes(N)?);
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, Error> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Result<u32, Error> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, Error> {
        self.array().map(u64::from_le_bytes)
    }

    fn str(&mut self) -> Result<String, Error> {
        let len = self.u16()? as usize;
        let bytes = self.bytes(len)?;
        core::str::from_utf8(bytes)
            .map(String::from)
            .map_err(|_| Error::Body(self.kind))
    }

    /// A list: its count, then `item` for each. Nothing is reserved for a
    /// count the body cannot hold: every element takes at least `least`
    /// bytes.
    fn list<T>(
        &mut self,
        least: usize,
        mut item: impl FnMut(&mut Self) -> Result<T, Error>,
    ) -> Result<Vec<T>, Error> {
        let count = self.u16()? as usize;
        if count.saturating_mul(least) > self.body.len() {
            return Err(Error::Body(self.kind));
        }
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(item(self)?);
        }
        Ok(out)
    }

    /// The body must end here.
    fn end(self) -> Result<(), Error> {
        if self.body.is_empty() {
            Ok(())
        } else {
            Err(Error::Body(self.kind))
        }
    }
}

/// A frame being written: the length is filled in at the end.
struct Writer(Vec<u8>);

impl Writer {
    fn new(kind: u8) -> Writer {
        Writer(alloc::vec![0, 0, 0, 0, kind])
    }

    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    /// A string, cut at a character boundary if it is longer than a
    /// length field can say.
    fn str(&mut self, value: &str) {
        let mut len = value.len().min(u16::MAX as usize);
        while !value.is_char_boundary(len) {
            len -= 1;
        }
        self.u16(len as u16);
        self.0.extend_from_slice(&value.as_bytes()[..len]);
    }

    fn count(&mut self, count: usize) {
        self.u16(count.min(u16::MAX as usize) as u16);
    }

    fn finish(mut self) -> Vec<u8> {
        let len = (self.0.len() - 4) as u32;
        self.0[..4].copy_from_slice(&len.to_le_bytes());
        self.0
    }
}

impl ToGuest {
    /// The message in a frame of type `kind` with `body`. `None` for a
    /// type that is not known and may be ignored.
    pub fn decode(kind: u8, body: &[u8]) -> Result<Option<ToGuest>, Error> {
        let mut r = Reader { body, kind };
        let message = match kind {
            CONFIG => {
                let config = Config {
                    version: r.u16()?,
                    features: r.u32()?,
                    boot_time_ns: r.u64()?,
                    hostname: r.str()?,
                    env: r.list(4, |r| Ok((r.str()?, r.str()?)))?,
                    nets: r.list(17, |r| {
                        Ok(Net {
                            mac: r.array()?,
                            prefix: r.u8()?,
                            addr: r.array()?,
                            gateway: r.array()?,
                            mtu: r.u16()?,
                        })
                    })?,
                    mounts: r.list(7, |r| {
                        Ok(Mount {
                            class: r.u8()?,
                            read_only: r.u8()? & 1 != 0,
                            slot: r.u8()?,
                            label: r.str()?,
                            path: r.str()?,
                        })
                    })?,
                    dns: r.list(2, |r| r.str())?,
                };
                ToGuest::Config(config)
            }
            SHUTDOWN => ToGuest::Shutdown {
                id: r.u64()?,
                grace_ms: r.u32()?,
                signal: r.u8()?,
            },
            SIGNAL => ToGuest::Signal(r.u8()?),
            PING => ToGuest::Ping(r.u64()?),
            other if other & OPTIONAL != 0 => return Ok(None),
            other => return Err(Error::Type(other)),
        };
        r.end()?;
        Ok(Some(message))
    }

    /// The message as a frame.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ToGuest::Config(c) => {
                let mut w = Writer::new(CONFIG);
                w.u16(c.version);
                w.u32(c.features);
                w.u64(c.boot_time_ns);
                w.str(&c.hostname);
                w.count(c.env.len());
                for (key, value) in c.env.iter().take(u16::MAX as usize) {
                    w.str(key);
                    w.str(value);
                }
                w.count(c.nets.len());
                for net in c.nets.iter().take(u16::MAX as usize) {
                    w.0.extend_from_slice(&net.mac);
                    w.u8(net.prefix);
                    w.0.extend_from_slice(&net.addr);
                    w.0.extend_from_slice(&net.gateway);
                    w.u16(net.mtu);
                }
                w.count(c.mounts.len());
                for mount in c.mounts.iter().take(u16::MAX as usize) {
                    w.u8(mount.class);
                    w.u8(u8::from(mount.read_only));
                    w.u8(mount.slot);
                    w.str(&mount.label);
                    w.str(&mount.path);
                }
                w.count(c.dns.len());
                for server in c.dns.iter().take(u16::MAX as usize) {
                    w.str(server);
                }
                w.finish()
            }
            ToGuest::Shutdown {
                id,
                grace_ms,
                signal,
            } => {
                let mut w = Writer::new(SHUTDOWN);
                w.u64(*id);
                w.u32(*grace_ms);
                w.u8(*signal);
                w.finish()
            }
            ToGuest::Signal(signal) => {
                let mut w = Writer::new(SIGNAL);
                w.u8(*signal);
                w.finish()
            }
            ToGuest::Ping(value) => {
                let mut w = Writer::new(PING);
                w.u64(*value);
                w.finish()
            }
        }
    }
}

impl ToHost {
    /// The message in a frame of type `kind` with `body`. `None` for a
    /// type that is not known and may be ignored.
    pub fn decode(kind: u8, body: &[u8]) -> Result<Option<ToHost>, Error> {
        let mut r = Reader { body, kind };
        let message = match kind {
            HELLO => ToHost::Hello {
                version: r.u16()?,
                features: r.u32()?,
                kernel: r.str()?,
            },
            READY => ToHost::Ready,
            EXIT => ToHost::Exit(r.u32()? as i32),
            SHUTDOWN_ACK => ToHost::ShutdownAck(r.u64()?),
            LOG => ToHost::Log {
                level: r.u8()?,
                message: r.str()?,
            },
            other if other & OPTIONAL != 0 => return Ok(None),
            other => return Err(Error::Type(other)),
        };
        r.end()?;
        Ok(Some(message))
    }

    /// The message as a frame.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ToHost::Hello {
                version,
                features,
                kernel,
            } => {
                let mut w = Writer::new(HELLO);
                w.u16(*version);
                w.u32(*features);
                w.str(kernel);
                w.finish()
            }
            ToHost::Ready => Writer::new(READY).finish(),
            ToHost::Exit(code) => {
                let mut w = Writer::new(EXIT);
                w.u32(*code as u32);
                w.finish()
            }
            ToHost::ShutdownAck(id) => {
                let mut w = Writer::new(SHUTDOWN_ACK);
                w.u64(*id);
                w.finish()
            }
            ToHost::Log { level, message } => {
                let mut w = Writer::new(LOG);
                w.u8(*level);
                w.str(message);
                w.finish()
            }
        }
    }
}

/// Frames out of a stream that arrives in pieces of any size.
#[derive(Default)]
pub struct Frames {
    /// What has arrived of the frame being put together.
    pending: Vec<u8>,
}

impl Frames {
    pub const fn new() -> Frames {
        Frames {
            pending: Vec::new(),
        }
    }

    /// Takes the next frame off the front of `input`, which is advanced
    /// past what was used: its type and its body. `None` when `input` ran
    /// out first; what there was of the frame is kept for the next call.
    ///
    /// After an error the stream has no frames any more: the caller stops.
    pub fn next(&mut self, input: &mut &[u8]) -> Result<Option<(u8, Vec<u8>)>, Error> {
        // The length first: nothing is kept for a frame before it is
        // known to be one of a size that is allowed.
        let header = 4usize.saturating_sub(self.pending.len()).min(input.len());
        self.pending.extend_from_slice(&input[..header]);
        *input = &input[header..];
        if self.pending.len() < 4 {
            return Ok(None);
        }
        let announced = u32::from_le_bytes([
            self.pending[0],
            self.pending[1],
            self.pending[2],
            self.pending[3],
        ]);
        let len = announced as usize;
        if len == 0 || len > FRAME_MAX {
            return Err(Error::Length(announced));
        }
        let missing = (4 + len - self.pending.len()).min(input.len());
        self.pending.extend_from_slice(&input[..missing]);
        *input = &input[missing..];
        if self.pending.len() < 4 + len {
            return Ok(None);
        }
        let frame = core::mem::take(&mut self.pending);
        Ok(Some((frame[4], frame[5..].to_vec())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    fn sample() -> Config {
        Config {
            version: 1,
            features: FEATURE_SIGNAL,
            boot_time_ns: 1_796_000_000_123_456_789,
            hostname: "burrow".to_string(),
            env: vec![
                ("PATH".to_string(), "/bin".to_string()),
                ("EMPTY".to_string(), String::new()),
                ("ñ".to_string(), "¿qué?".to_string()),
            ],
            nets: vec![Net {
                mac: [2, 0, 0, 0, 0, 1],
                prefix: 24,
                addr: [10, 0, 0, 2],
                gateway: [10, 0, 0, 1],
                mtu: 1500,
            }],
            mounts: vec![
                Mount {
                    class: MOUNT_VOLUME,
                    read_only: false,
                    slot: 0,
                    label: "data".to_string(),
                    path: "/var/lib/data".to_string(),
                },
                Mount {
                    class: MOUNT_SHARE,
                    read_only: true,
                    slot: 9,
                    label: "share0".to_string(),
                    path: "/mnt".to_string(),
                },
            ],
            dns: vec!["10.0.0.1".to_string(), "1.1.1.1".to_string()],
        }
    }

    /// Every frame of `stream`, fed `piece` bytes at a time.
    fn frames(stream: &[u8], piece: usize) -> Result<Vec<(u8, Vec<u8>)>, Error> {
        let mut assembler = Frames::new();
        let mut out = Vec::new();
        for mut chunk in stream.chunks(piece) {
            while let Some(frame) = assembler.next(&mut chunk)? {
                out.push(frame);
            }
            assert!(chunk.is_empty(), "input is used up before `None`");
        }
        Ok(out)
    }

    #[test]
    fn every_message_comes_back_as_it_was_sent() {
        let to_guest = [
            ToGuest::Config(sample()),
            ToGuest::Config(Config::default()),
            ToGuest::Shutdown {
                id: u64::MAX,
                grace_ms: 10_000,
                signal: 15,
            },
            ToGuest::Signal(2),
            ToGuest::Ping(7),
        ];
        let to_host = [
            ToHost::Hello {
                version: VERSION,
                features: FEATURE_SIGNAL | FEATURE_FORK,
                kernel: "Jerboa kernel 0.1.0".to_string(),
            },
            ToHost::Ready,
            ToHost::Exit(0),
            ToHost::Exit(-1),
            ToHost::Exit(137),
            ToHost::ShutdownAck(42),
            ToHost::Log {
                level: 3,
                message: "disk 0: slot 8".to_string(),
            },
        ];
        let mut stream = Vec::new();
        for m in &to_guest {
            stream.extend(m.encode());
        }
        // In one piece, byte by byte, and in pieces that cut frames
        // anywhere.
        for piece in [stream.len(), 1, 3, 7, 64] {
            let got: Vec<ToGuest> = frames(&stream, piece)
                .unwrap()
                .into_iter()
                .map(|(kind, body)| ToGuest::decode(kind, &body).unwrap().unwrap())
                .collect();
            assert_eq!(got, to_guest, "in pieces of {piece}");
        }
        let mut stream = Vec::new();
        for m in &to_host {
            stream.extend(m.encode());
        }
        for piece in [stream.len(), 1, 5] {
            let got: Vec<ToHost> = frames(&stream, piece)
                .unwrap()
                .into_iter()
                .map(|(kind, body)| ToHost::decode(kind, &body).unwrap().unwrap())
                .collect();
            assert_eq!(got, to_host, "in pieces of {piece}");
        }
    }

    #[test]
    fn the_bytes_are_the_ones_the_contract_draws() {
        // SHUTDOWN: length 14 (type + u64 + u32 + u8), type 0x11.
        let frame = ToGuest::Shutdown {
            id: 0x0102_0304_0506_0708,
            grace_ms: 0x0a0b_0c0d,
            signal: 15,
        }
        .encode();
        assert_eq!(
            frame,
            [
                14, 0, 0, 0, 0x11, 8, 7, 6, 5, 4, 3, 2, 1, 0x0d, 0x0c, 0x0b, 0x0a, 15
            ]
        );
        // HELLO: u16 version, u32 features, str.
        let frame = ToHost::Hello {
            version: 1,
            features: 3,
            kernel: "jk".to_string(),
        }
        .encode();
        assert_eq!(
            frame,
            [11, 0, 0, 0, 0x01, 1, 0, 3, 0, 0, 0, 2, 0, b'j', b'k']
        );
        assert_eq!(ToHost::Ready.encode(), [1, 0, 0, 0, 0x02]);
        assert_eq!(
            ToHost::Exit(-2).encode(),
            [5, 0, 0, 0, 0x03, 0xfe, 0xff, 0xff, 0xff]
        );
    }

    #[test]
    fn a_frame_of_no_length_or_too_long_ends_the_stream() {
        assert_eq!(frames(&[0, 0, 0, 0, 0x90], 8), Err(Error::Length(0)));
        let too_long = (FRAME_MAX as u32 + 1).to_le_bytes();
        assert_eq!(
            frames(&too_long, 8),
            Err(Error::Length(FRAME_MAX as u32 + 1))
        );
        assert_eq!(
            frames(&[0xff, 0xff, 0xff, 0xff], 1),
            Err(Error::Length(u32::MAX))
        );
        // The longest that is allowed is taken whole.
        let mut longest = (FRAME_MAX as u32).to_le_bytes().to_vec();
        longest.push(0x90);
        longest.resize(4 + FRAME_MAX, 0);
        let got = frames(&longest, 4096).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1.len(), FRAME_MAX - 1);
    }

    #[test]
    fn nothing_is_kept_for_a_length_that_is_refused() {
        let mut assembler = Frames::new();
        let mut input: &[u8] = &[0xff, 0xff, 0xff, 0x7f, 1, 2, 3];
        assert!(assembler.next(&mut input).is_err());
        assert!(assembler.pending.capacity() < 64);
    }

    #[test]
    fn an_unknown_type_is_ignored_only_if_it_is_optional() {
        assert_eq!(ToGuest::decode(0xa7, &[1, 2, 3]), Ok(None));
        assert_eq!(ToGuest::decode(0x13, &[]), Err(Error::Type(0x13)));
        // The guest's own messages are not messages to the guest.
        assert_eq!(ToGuest::decode(0x01, &[]), Err(Error::Type(0x01)));
        assert_eq!(ToHost::decode(0xa7, &[]), Ok(None));
        assert_eq!(ToHost::decode(0x10, &[]), Err(Error::Type(0x10)));
    }

    #[test]
    fn a_body_that_is_short_long_or_not_text_is_refused() {
        let frame = ToGuest::Config(sample()).encode();
        let body = &frame[5..];
        // Cut anywhere, it is not a CONFIG.
        for cut in 0..body.len() {
            assert_eq!(
                ToGuest::decode(0x10, &body[..cut]),
                Err(Error::Body(0x10)),
                "cut at {cut}"
            );
        }
        // Nor with something after it.
        let mut longer = body.to_vec();
        longer.push(0);
        assert_eq!(ToGuest::decode(0x10, &longer), Err(Error::Body(0x10)));
        // A host name that is not UTF-8.
        let mut bad = body.to_vec();
        bad[16] = 0xff;
        assert_eq!(ToGuest::decode(0x10, &bad), Err(Error::Body(0x10)));
        assert_eq!(ToGuest::decode(0x12, &[]), Err(Error::Body(0x12)));
        assert_eq!(ToGuest::decode(0x12, &[1, 2]), Err(Error::Body(0x12)));
        assert_eq!(ToHost::decode(0x02, &[0]), Err(Error::Body(0x02)));
    }

    #[test]
    fn a_count_the_body_cannot_hold_reserves_nothing() {
        // version, features, time, an empty host name, and then 65535
        // variables in a body that ends there.
        let mut body = vec![1, 0, 0, 0, 0, 0];
        body.extend([0u8; 8]);
        body.extend([0, 0]);
        body.extend([0xff, 0xff]);
        assert_eq!(ToGuest::decode(0x10, &body), Err(Error::Body(0x10)));
    }

    #[test]
    fn a_string_too_long_for_its_length_is_cut_at_a_character() {
        let long = "é".repeat(40_000);
        let frame = ToHost::Log {
            level: 1,
            message: long,
        }
        .encode();
        let Some(ToHost::Log { message, .. }) = ToHost::decode(0x81, &frame[5..]).unwrap() else {
            panic!("not a LOG");
        };
        assert_eq!(message.len(), 65_534);
        assert!(message.chars().all(|c| c == 'é'));
    }
}
