// The devices of the wasm kernel's machine: the contract's virtio devices
// on a PCI bus, served by the host. The kernel's drivers are the ones it
// uses on a hypervisor; here a register access is a call into this file,
// and guest memory is the module's linear memory.

// Where the bus is, as crates/hal/src/arch/wasm/mod.rs says.
const ECAM = 2 ** 40;
const ECAM_SIZE = 1 << 20;
const HIGH = ECAM + 0x2000_0000;

// One memory range per device holds everything.
const BAR_SIZE = 0x8000;
const COMMON = 0x0000;
const ISR = 0x1000;
const DEVICE = 0x2000;
const NOTIFY = 0x3000;
const MSIX = 0x4000;
const NOTIFY_MULTIPLIER = 4;

const F_VERSION_1 = 1n << 32n;
const QUEUE_MAX = 256;
const NO_VECTOR = 0xffff;

const ones = (size) => (size >= 4 ? 0xffff_ffff : 2 ** (8 * size) - 1);

function load(bytes, at, size) {
  let value = 0;
  for (let i = size - 1; i >= 0; i--) value = value * 256 + (bytes[at + i] ?? 0);
  return value;
}

function store(bytes, at, size, value) {
  for (let i = 0; i < size; i++) {
    if (at + i < bytes.length) bytes[at + i] = value % 256;
    value = Math.floor(value / 256);
  }
}

/** The bus: finds the device a register belongs to. */
export class Bus {
  /** memory: () => the module's WebAssembly.Memory; raise: (irq) => void */
  constructor({ memory, raise }) {
    this.memory = memory;
    this.raise = raise;
    this.slots = new Map();
  }

  attach(slot, device) {
    device.bus = this;
    device.slot = slot;
    device.bar = HIGH + slot * 0x10000;
    device.setUp();
    this.slots.set(slot, device);
    return device;
  }

  bytes() {
    const buffer = this.memory().buffer;
    if (this.cached?.buffer !== buffer) this.cached = new Uint8Array(buffer);
    return this.cached;
  }

  view() {
    const buffer = this.memory().buffer;
    if (this.cachedView?.buffer !== buffer) this.cachedView = new DataView(buffer);
    return this.cachedView;
  }

  find(addr) {
    for (const device of this.slots.values()) {
      if (addr >= device.bar && addr < device.bar + BAR_SIZE) return device;
    }
    return null;
  }

  read(addr, size) {
    if (addr >= ECAM && addr < ECAM + ECAM_SIZE) {
      const off = addr - ECAM;
      const device = (off >> 12) & 7 ? null : this.slots.get(off >> 15);
      return device ? device.configRead(off & 0xfff, size) : ones(size);
    }
    const device = this.find(addr);
    return device ? device.read(addr - device.bar, size) : ones(size);
  }

  write(addr, size, value) {
    if (addr >= ECAM && addr < ECAM + ECAM_SIZE) {
      const off = addr - ECAM;
      const device = (off >> 12) & 7 ? null : this.slots.get(off >> 15);
      device?.configWrite(off & 0xfff, size, value);
      return;
    }
    const device = this.find(addr);
    device?.write(addr - device.bar, size, value);
  }
}

/** One queue of a device: the split ring of VIRTIO 1.2, section 2.7. */
class Queue {
  constructor(device, index) {
    this.device = device;
    this.index = index;
    this.reset();
  }

  reset() {
    this.size = QUEUE_MAX;
    this.vector = NO_VECTOR;
    this.enabled = false;
    this.desc = 0;
    this.avail = 0;
    this.used = 0;
    this.next = 0; // the next entry of the available ring to take
    this.usedIndex = 0;
  }

  /** The next chain the driver made available: its number and its pieces. */
  pop() {
    if (!this.enabled) return null;
    const view = this.device.bus.view();
    if (this.next === view.getUint16(this.avail + 2, true)) return null;
    const head = view.getUint16(this.avail + 4 + 2 * (this.next % this.size), true);
    this.next = (this.next + 1) & 0xffff;
    const chain = { head, read: [], write: [] };
    let at = head;
    for (let n = 0; n < this.size; n++) {
      if (at >= this.size) throw new Error("virtio: descriptor out of range");
      const entry = this.desc + 16 * at;
      const addr = Number(view.getBigUint64(entry, true));
      const len = view.getUint32(entry + 8, true);
      const flags = view.getUint16(entry + 12, true);
      if (flags & 4) throw new Error("virtio: indirect descriptors were not offered");
      if (addr + len > view.byteLength) throw new Error("virtio: buffer outside memory");
      (flags & 2 ? chain.write : chain.read).push({ addr, len });
      if (!(flags & 1)) return chain;
      at = view.getUint16(entry + 14, true);
    }
    throw new Error("virtio: descriptor chain with a loop");
  }

  /** Gives a chain back, with `written` bytes in its writable pieces. */
  push(head, written) {
    const view = this.device.bus.view();
    const entry = this.used + 4 + 8 * (this.usedIndex % this.size);
    view.setUint32(entry, head, true);
    view.setUint32(entry + 4, written, true);
    this.usedIndex = (this.usedIndex + 1) & 0xffff;
    view.setUint16(this.used + 2, this.usedIndex, true);
  }

  /** Tells the driver, unless it asked not to be told. */
  interrupt() {
    const view = this.device.bus.view();
    if (view.getUint16(this.avail, true) & 1) return;
    this.device.interrupt(this.vector);
  }
}

/** The bytes of a chain's readable pieces, as one array. */
function gather(bus, pieces) {
  const memory = bus.bytes();
  const total = pieces.reduce((n, p) => n + p.len, 0);
  const out = new Uint8Array(total);
  let at = 0;
  for (const p of pieces) {
    out.set(memory.subarray(p.addr, p.addr + p.len), at);
    at += p.len;
  }
  return out;
}

/** Writes `data` into a chain's writable pieces. Returns what fitted. */
function scatter(bus, pieces, data) {
  const memory = bus.bytes();
  let at = 0;
  for (const p of pieces) {
    if (at >= data.length) break;
    const n = Math.min(p.len, data.length - at);
    memory.set(data.subarray(at, at + n), p.addr);
    at += n;
  }
  return at;
}

/** A virtio device on the bus: the transport, the same for every kind. */
export class Device {
  /** type: the virtio device number; features: a BigInt; queues: how many. */
  constructor(type, features, queues, config = new Uint8Array(0)) {
    this.type = type;
    this.offered = features | F_VERSION_1;
    this.config = config;
    this.queues = Array.from({ length: queues }, (_, i) => new Queue(this, i));
    this.msix = new Uint8Array(16 * (queues + 1));
    for (let i = 0; i <= queues; i++) this.msix[16 * i + 12] = 1; // masked
    this.resetTransport();
  }

  resetTransport() {
    this.status = 0;
    this.featureSelect = 0;
    this.driverSelect = 0;
    this.driver = 0n;
    this.configVector = NO_VECTOR;
    this.queueSelect = 0;
    for (const q of this.queues) q.reset();
  }

  /** The configuration space: identity, one memory range, capabilities. */
  setUp() {
    const c = (this.pci = new Uint8Array(256));
    store(c, 0x00, 2, 0x1af4);
    store(c, 0x02, 2, 0x1040 + this.type);
    store(c, 0x04, 2, 0x0002); // answers memory accesses
    store(c, 0x06, 2, 0x0010); // has a list of capabilities
    c[0x08] = 1;
    c[0x0a] = 0x80;
    c[0x0b] = { 1: 0x02, 2: 0x01 }[this.type] ?? 0x07;
    store(c, 0x2c, 2, 0x1af4);
    store(c, 0x2e, 2, this.type);
    c[0x34] = 0x40;
    c[0x3d] = 1;
    this.setBar(this.bar);
    const cap = (at, next, kind, offset, length, extra) => {
      c.set([0x09, next, extra === undefined ? 16 : 20, kind, 0], at);
      store(c, at + 8, 4, offset);
      store(c, at + 12, 4, length);
      if (extra !== undefined) store(c, at + 16, 4, extra);
    };
    cap(0x40, 0x50, 1, COMMON, 56);
    cap(0x50, 0x64, 2, NOTIFY, 0x1000, NOTIFY_MULTIPLIER);
    cap(0x64, 0x74, 3, ISR, 1);
    cap(0x74, 0x84, 4, DEVICE, 0x100);
    c.set([0x11, 0x00], 0x84);
    store(c, 0x86, 2, this.queues.length); // entries - 1
    store(c, 0x88, 4, MSIX);
    store(c, 0x8c, 4, MSIX + 0x800);
  }

  setBar(addr) {
    this.bar = addr;
    store(this.pci, 0x10, 4, (addr % 2 ** 32) + 0x4); // memory, 64 bits wide
    store(this.pci, 0x14, 4, Math.floor(addr / 2 ** 32));
  }

  configRead(off, size) {
    return off + size <= 256 ? load(this.pci, off, size) : 0;
  }

  configWrite(off, size, value) {
    if (off === 0x04) store(this.pci, 0x04, 2, value & 0x0407);
    else if (off === 0x10 || off === 0x14) {
      // Writing a range's address: only the bits above its size are kept,
      // which is how the driver learns the size.
      let low = load(this.pci, 0x10, 4) - 0x4;
      let high = load(this.pci, 0x14, 4);
      if (off === 0x10) low = (value - (value % BAR_SIZE)) >>> 0;
      else high = value >>> 0;
      this.setBar(high * 2 ** 32 + low);
    } else if (off === 0x86) store(this.pci, 0x86, 2, (value & 0xc000) | this.queues.length);
  }

  read(off, size) {
    if (off >= MSIX) return load(this.msix, off - MSIX, size);
    if (off >= NOTIFY) return 0;
    if (off >= DEVICE) return load(this.config, off - DEVICE, size);
    if (off >= ISR) return 0;
    const q = this.queues[this.queueSelect];
    const half = (addr, at) => (at ? Math.floor(addr / 2 ** 32) : addr % 2 ** 32);
    switch (off) {
      case 0: return this.featureSelect;
      case 4: return Number((this.offered >> BigInt(32 * this.featureSelect)) & 0xffff_ffffn);
      case 8: return this.driverSelect;
      case 12: return Number((this.driver >> BigInt(32 * this.driverSelect)) & 0xffff_ffffn);
      case 16: return this.configVector;
      case 18: return this.queues.length;
      case 20: return this.status;
      case 21: return 0;
      case 22: return this.queueSelect;
      case 24: return q ? q.size : 0;
      case 26: return q ? q.vector : NO_VECTOR;
      case 28: return q?.enabled ? 1 : 0;
      case 30: return this.queueSelect;
      case 32: case 36: return q ? half(q.desc, off - 32) : 0;
      case 40: case 44: return q ? half(q.avail, off - 40) : 0;
      case 48: case 52: return q ? half(q.used, off - 48) : 0;
      default: return 0;
    }
  }

  write(off, size, value) {
    if (off >= MSIX) return store(this.msix, off - MSIX, size, value);
    if (off >= NOTIFY) {
      const q = this.queues[(off - NOTIFY) / NOTIFY_MULTIPLIER];
      if (q?.enabled && this.status & 4) this.guard(() => this.notify(q.index));
      return;
    }
    if (off >= ISR) return;
    const q = this.queues[this.queueSelect];
    const setHalf = (addr, at, v) =>
      at ? v * 2 ** 32 + (addr % 2 ** 32) : Math.floor(addr / 2 ** 32) * 2 ** 32 + v;
    switch (off) {
      case 0: this.featureSelect = value & 1; break;
      case 8: this.driverSelect = value & 1; break;
      case 12: {
        const shift = BigInt(32 * this.driverSelect);
        this.driver = (this.driver & ~(0xffff_ffffn << shift)) | (BigInt(value >>> 0) << shift);
        break;
      }
      case 16: this.configVector = value; break;
      case 20:
        if (value === 0) {
          this.resetTransport();
          this.reset?.();
        } else {
          // Features the device did not offer are refused: the driver
          // reads the status back without FEATURES_OK.
          if (value & 8 && this.driver & ~this.offered) value &= ~8;
          this.status = value;
          if (value & 4) this.guard(() => this.started?.());
        }
        break;
      case 22: this.queueSelect = value; break;
      case 24: if (q && value && value <= QUEUE_MAX) q.size = value; break;
      case 26: if (q) q.vector = value < this.msix.length / 16 ? value : NO_VECTOR; break;
      case 28: if (q && value === 1) q.enabled = true; break;
      case 32: case 36: if (q) q.desc = setHalf(q.desc, off - 32, value >>> 0); break;
      case 40: case 44: if (q) q.avail = setHalf(q.avail, off - 40, value >>> 0); break;
      case 48: case 52: if (q) q.used = setHalf(q.used, off - 48, value >>> 0); break;
    }
  }

  /** What a guest writes cannot break the host: the device stops instead. */
  guard(fn) {
    try {
      fn();
    } catch (error) {
      this.status |= 0x40; // DEVICE_NEEDS_RESET
      console.error(`device in slot ${this.slot}: ${error.message}`);
    }
  }

  interrupt(vector) {
    if (vector === NO_VECTOR) return;
    const entry = vector * 16;
    if (this.msix[entry + 12] & 1) return;
    this.bus.raise(load(this.msix, entry + 8, 4));
  }
}

/**
 * A disk (virtio-blk). `storage` holds its bytes:
 *   { size, readOnly?, read(offset, into), write(offset, from), flush() }
 * Each may answer with a promise: the request ends when that does, and
 * others go on meanwhile.
 */
export class Disk extends Device {
  constructor(storage) {
    const config = new Uint8Array(64);
    new DataView(config.buffer).setBigUint64(0, BigInt(Math.floor(storage.size / 512)), true);
    store(config, 12, 4, 254); // seg_max
    // SEG_MAX, FLUSH and, for a disk that cannot be written, RO.
    super(2, (1n << 2n) | (1n << 9n) | (storage.readOnly ? 1n << 5n : 0n), 1, config);
    this.storage = storage;
    this.failed = false;
  }

  reset() {
    // Requests from before the reset have nowhere to answer.
    this.life = (this.life ?? 0) + 1;
  }

  notify() {
    const q = this.queues[0];
    let ended = false;
    for (let chain; (chain = q.pop()); ) {
      const { head, write } = chain;
      const out = gather(this.bus, chain.read);
      const room = write.reduce((n, p) => n + p.len, 0);
      if (out.length < 16 || room < 1) throw new Error("virtio-blk: request too short");
      const reply = new Uint8Array(room);
      const end = (status) => {
        reply[room - 1] = status;
        scatter(this.bus, write, reply);
        q.push(head, room);
      };
      const broken = (error) => {
        this.failed = true;
        console.error(`disk in slot ${this.slot}: ${error.message}`);
        return 1;
      };
      let status;
      try {
        status = this.request(out, reply.subarray(0, room - 1));
      } catch (error) {
        status = broken(error);
      }
      if (typeof status === "number") {
        end(status);
        ended = true;
      } else {
        const life = this.life;
        status.then(() => 0, broken).then((status) => {
          if (life !== this.life) return;
          this.guard(() => {
            end(status);
            q.interrupt();
          });
        });
      }
    }
    if (ended) q.interrupt();
  }

  /** Does one request: its status, or a promise when it takes longer. */
  request(out, into) {
    const header = new DataView(out.buffer);
    const type = header.getUint32(0, true);
    const offset = Number(header.getBigUint64(8, true)) * 512;
    const { storage } = this;
    if (type === 0) return offset + into.length > storage.size ? 1 : (storage.read(offset, into) ?? 0);
    if (type === 1) {
      const data = out.subarray(16);
      if (storage.readOnly || offset + data.length > storage.size) return 1;
      return storage.write(offset, data) ?? 0;
    }
    // After a failed write a flush must not say the data is safe.
    if (type === 4) return this.failed ? 1 : (storage.flush?.() ?? 0);
    if (type !== 8) return 2;
    into.set(new TextEncoder().encode("jerboa-wasm").subarray(0, into.length));
    return 0;
  }
}

/** A disk whose bytes are an array in memory. */
export function memoryStorage(bytes, readOnly = false) {
  return {
    size: bytes.length,
    readOnly,
    read: (offset, into) => void into.set(bytes.subarray(offset, offset + into.length)),
    write: (offset, from) => void bytes.set(from, offset),
  };
}

/** A stream of bytes each way (virtio-console): the control channel runs on it. */
export class Port extends Device {
  /** receive: (bytes) => void, called with what the guest sends. */
  constructor(receive) {
    super(3, 0n, 2, new Uint8Array(12));
    this.receive = receive;
    this.outbox = [];
  }

  reset() {
    this.outbox = [];
  }

  /** Sends bytes to the guest, now or when it has room for them. */
  send(bytes) {
    this.outbox.push(bytes);
    this.guard(() => this.drain());
  }

  drain() {
    const q = this.queues[0];
    let told = false;
    while (this.outbox.length) {
      const chain = q.pop();
      if (!chain) break;
      const data = this.outbox[0];
      const n = scatter(this.bus, chain.write, data);
      if (n < data.length) this.outbox[0] = data.subarray(n);
      else this.outbox.shift();
      q.push(chain.head, n);
      told = true;
    }
    if (told) q.interrupt();
  }

  notify(index) {
    if (index === 0) return this.drain();
    const q = this.queues[1];
    for (let chain; (chain = q.pop()); ) {
      const data = gather(this.bus, chain.read);
      q.push(chain.head, 0);
      this.receive(data);
    }
    q.interrupt();
  }
}

/** VIRTIO_NET_F_MRG_RXBUF: a frame may take several of the guest's buffers. */
const MERGE = 1n << 15n;

/** Frames that wait for the guest: what many connections send at once. */
const INBOX = 8192;

/** A network card (virtio-net): Ethernet frames each way. */
export class Nic extends Device {
  /** mac: six bytes; transmit: (frame) => void, called with what the guest sends. */
  constructor(mac, transmit) {
    const config = new Uint8Array(12);
    config.set(mac, 0);
    store(config, 6, 2, 1); // the link is up
    store(config, 8, 2, 1);
    store(config, 10, 2, 1500);
    super(1, (1n << 5n) | MERGE, 2, config); // MAC
    this.transmit = transmit;
    this.inbox = [];
    this.taken = []; // buffers for the first frame of the inbox
    this.dropped = 0;
  }

  reset() {
    this.inbox = [];
    this.taken = [];
  }

  /** Hands the guest a frame, now or when it has a buffer for it. */
  deliver(frame) {
    if (this.inbox.length >= INBOX) {
      this.dropped++;
      return;
    }
    this.inbox.push(frame);
    this.guard(() => this.drain());
  }

  drain() {
    const q = this.queues[0];
    let told = false;
    while (this.inbox.length) {
      const { taken } = this;
      const merges = (this.driver & MERGE) !== 0n;
      const size = 12 + this.inbox[0].length;
      const room = () => taken.reduce((n, chain) => n + chain.room, 0);
      while (!taken.length || (merges && room() < size)) {
        const chain = q.pop();
        if (!chain) break;
        taken.push({ ...chain, room: chain.write.reduce((n, p) => n + p.len, 0) });
      }
      if (!taken.length || (merges && room() < size)) break;
      // The header: nothing to say but how many buffers this is in.
      const packet = new Uint8Array(size);
      new DataView(packet.buffer).setUint16(10, taken.length, true);
      packet.set(this.inbox.shift(), 12);
      let at = 0;
      for (const { head, write } of taken) {
        const n = scatter(this.bus, write, packet.subarray(at));
        q.push(head, n);
        at += n;
      }
      this.taken = [];
      told = true;
    }
    if (told) q.interrupt();
  }

  notify(index) {
    if (index === 0) return this.drain();
    const q = this.queues[1];
    let sent = false;
    for (let chain; (chain = q.pop()); ) {
      const packet = gather(this.bus, chain.read);
      q.push(chain.head, 0);
      sent = true;
      if (packet.length > 12) this.transmit(packet.subarray(12));
    }
    if (sent) q.interrupt();
  }
}

// ------------------------------------------------------- control channel

const HELLO = 0x01;
const READY = 0x02;
const EXIT = 0x03;
const SHUTDOWN_ACK = 0x04;
const LOG = 0x81;
const CONFIG = 0x10;
const SHUTDOWN = 0x11;

class Writer {
  constructor(type) {
    this.bytes = [0, 0, 0, 0, type];
  }
  u8(v) { this.bytes.push(v & 0xff); return this; }
  u16(v) { return this.u8(v).u8(v >> 8); }
  u32(v) { return this.u16(v & 0xffff).u16(v >>> 16); }
  u64(v) { v = BigInt(v); return this.u32(Number(v & 0xffff_ffffn)).u32(Number(v >> 32n)); }
  raw(bytes) { this.bytes.push(...bytes); return this; }
  str(s) { const b = new TextEncoder().encode(s); return this.u16(b.length).raw(b); }
  list(items, each) { this.u16(items.length); for (const item of items) each(item); return this; }
  finish() {
    const out = Uint8Array.from(this.bytes);
    new DataView(out.buffer).setUint32(0, out.length - 4, true);
    return out;
  }
}

const ipv4 = (text) => text.split(".").map(Number);

/**
 * The host's end of the control channel (contract/control.md): answers the
 * kernel's HELLO with the machine's configuration and reports what the
 * kernel says back.
 *
 * config: { hostname, env: {K: V}, nets: [{mac, addr, prefix, gateway, mtu}],
 *           mounts: [{slot, label, path, readOnly}], dns: [addr] }
 * events: { ready(), exit(code), log(level, text) }
 */
export class Control {
  constructor(config, events = {}) {
    this.config = config;
    this.events = events;
    this.buffer = new Uint8Array(0);
    this.port = new Port((bytes) => this.feed(bytes));
  }

  feed(bytes) {
    const joined = new Uint8Array(this.buffer.length + bytes.length);
    joined.set(this.buffer);
    joined.set(bytes, this.buffer.length);
    this.buffer = joined;
    for (;;) {
      if (this.buffer.length < 4) return;
      const length = new DataView(this.buffer.buffer, this.buffer.byteOffset).getUint32(0, true);
      if (length === 0 || length > 1 << 20) throw new Error("control: bad frame length");
      if (this.buffer.length < 4 + length) return;
      const frame = this.buffer.subarray(4, 4 + length);
      this.buffer = this.buffer.slice(4 + length);
      this.message(frame[0], new DataView(frame.buffer, frame.byteOffset + 1, length - 1));
    }
  }

  message(type, body) {
    const text = (at) => {
      const length = body.getUint16(at, true);
      return new TextDecoder().decode(new Uint8Array(body.buffer, body.byteOffset + at + 2, length));
    };
    if (type === HELLO) {
      const features = body.getUint32(2, true);
      this.kernel = text(6);
      this.port.send(this.encodeConfig(features));
    } else if (type === READY) this.events.ready?.();
    else if (type === EXIT) this.events.exit?.(body.getInt32(0, true));
    else if (type === LOG) this.events.log?.(body.getUint8(0), text(1));
    else if (type === SHUTDOWN_ACK) this.events.shutdownAck?.();
  }

  encodeConfig(features) {
    const c = this.config;
    const w = new Writer(CONFIG);
    w.u16(1).u32(features & 0b11);
    w.u64(BigInt(Date.now()) * 1_000_000n);
    w.str(c.hostname ?? "");
    w.list(Object.entries(c.env ?? {}), ([k, v]) => w.str(k).str(String(v)));
    w.list(c.nets ?? [], (n) =>
      w.raw(n.mac).u8(n.prefix).raw(ipv4(n.addr)).raw(ipv4(n.gateway ?? "0.0.0.0")).u16(n.mtu ?? 1500),
    );
    w.list(c.mounts ?? [], (m) => w.u8(0).u8(m.readOnly ? 1 : 0).u8(m.slot ?? 0).str(m.label ?? "").str(m.path));
    w.list(c.dns ?? [], (d) => w.str(d));
    return w.finish();
  }

  /** Asks the kernel to stop the program and power off. */
  shutdown(graceMs = 5000, signal = 15) {
    this.port.send(new Writer(SHUTDOWN).u64(1).u32(graceMs).u8(signal).finish());
  }
}
