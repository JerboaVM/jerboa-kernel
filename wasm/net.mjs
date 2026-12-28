// The network of a machine, without help from the host's: this is the
// router at the other end of its cable. It speaks enough Ethernet, ARP,
// IPv4, UDP and TCP to carry connections between the machine and streams of
// JavaScript. Nothing is lost or reordered on that cable, except what the
// machine has no room for, so TCP here sends again only when progress stops.

const GATEWAY_MAC = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
const FIN = 1, SYN = 2, RST = 4, PSH = 8, ACK = 16;
const MSS = 1460;
const WINDOW = 512 << 10;
const SCALE = 5;
const RETRY = 250;

const ip = (text) => text.split(".").map(Number);
const dotted = (b) => Array.from(b).join(".");
const before = (a, b) => ((a - b) | 0) < 0;

function checksum(bytes, start, end, sum = 0) {
  for (let i = start; i + 1 < end; i += 2) sum += (bytes[i] << 8) | bytes[i + 1];
  if ((end - start) & 1) sum += bytes[end - 1] << 8;
  while (sum > 0xffff) sum = (sum & 0xffff) + Math.floor(sum / 65536);
  return ~sum & 0xffff;
}

/**
 * One TCP connection with a program in the machine. The owner sets
 *   onopen(), ondata(bytes), onend(), ondrain(), onclose(error?)
 * and calls consumed(n) for data it is done with, which makes room for more.
 */
export class Connection {
  constructor(router, local, port) {
    this.router = router;
    this.local = local; // { addr: [4], port }: our end
    this.port = port; // the machine's
    this.iss = crypto.getRandomValues(new Uint32Array(1))[0];
    this.una = this.nxt = this.iss;
    this.rcv = 0;
    this.window = 0;
    this.scale = 0;
    this.mss = 536;
    this.state = "opening";
    this.queue = []; // bytes from `una` on
    this.queued = 0;
    this.held = 0; // received and not consumed
    this.ended = false; // no more to send
    this.peerEnded = false;
    this.tries = 0;
  }

  get writable() {
    return this.queued < WINDOW;
  }

  /** Queues bytes; false when the owner should wait for ondrain. */
  write(bytes) {
    if (this.ended || this.state === "closed") return true;
    if (bytes.length) {
      this.queue.push(bytes);
      this.queued += bytes.length;
      this.pump();
    }
    return this.writable;
  }

  end() {
    if (this.ended || this.state === "closed") return;
    this.ended = true;
    this.pump();
  }

  abort() {
    if (this.state === "closed") return;
    if (this.state === "open" || this.passive) this.segment(RST | ACK, this.nxt);
    this.close();
  }

  consumed(n) {
    const small = WINDOW - this.held < WINDOW / 2;
    this.held -= n;
    if (small && WINDOW - this.held >= WINDOW / 2 && this.state === "open") this.segment(ACK, this.nxt);
  }

  segment(flags, seq, payload, options) {
    this.router.tcp(this.local, this.port, flags, seq, flags & ACK ? this.rcv : 0, this.space(flags), payload, options);
  }
  space(flags) {
    const room = Math.max(0, WINDOW - this.held);
    return Math.min(0xffff, flags & SYN ? room : room >> SCALE);
  }

  hello() {
    const options = [2, 4, MSS >> 8, MSS & 0xff, 1, 3, 3, SCALE];
    this.segment(this.passive ? SYN | ACK : SYN, this.iss, undefined, options);
    this.nxt = (this.iss + 1) >>> 0;
    this.arm();
  }

  arm() {
    clearTimeout(this.timer);
    this.timer = undefined;
    const waiting = this.una !== this.nxt || this.queued > 0 || (this.ended && !this.finished);
    if (this.state === "closed" || !waiting) return;
    this.timer = setTimeout(() => this.again(), RETRY * 2 ** Math.min(this.tries, 5));
  }

  /** Nothing moved for a while: from the last thing the machine has, on. */
  again() {
    this.timer = undefined;
    if (++this.tries > 12) return this.close(new Error("the connection timed out"));
    if (this.state === "opening") return this.hello();
    this.nxt = this.una;
    this.pump(true);
    this.arm();
  }

  /** Sends what fits the machine's window; with `probe`, a byte at least. */
  pump(probe = false) {
    if (this.state !== "open") return;
    for (;;) {
      const sent = (this.nxt - this.una) >>> 0;
      const left = this.queued - sent;
      const n = Math.min(left, this.mss, Math.max(Math.min(this.window, WINDOW) - sent, probe && !sent ? 1 : 0));
      // A piece cut by the window waits for more room, or for the timer.
      if (n <= 0 || (n < Math.min(left, this.mss) && !probe)) break;
      const payload = this.slice(sent, n);
      this.segment(ACK | (n === left ? PSH : 0), this.nxt, payload);
      this.nxt = (this.nxt + n) >>> 0;
    }
    if (this.ended && !this.finished && (this.nxt - this.una) >>> 0 === this.queued) {
      this.segment(FIN | ACK, this.nxt);
      this.nxt = (this.nxt + 1) >>> 0;
    }
    if (!this.timer) this.arm();
  }

  slice(from, n) {
    const out = new Uint8Array(n);
    let done = 0;
    for (const part of this.queue) {
      if (from >= part.length) {
        from -= part.length;
        continue;
      }
      const piece = part.subarray(from, from + n - done);
      out.set(piece, done);
      done += piece.length;
      from = 0;
      if (done === n) break;
    }
    return out;
  }

  input({ flags, seq, ack, window, payload, options }) {
    if (flags & RST) {
      if (this.state === "opening" && !this.passive && !(flags & ACK && ack === this.nxt)) return;
      return this.close(new Error(this.state === "opening" ? "nothing listens on that port" : "the program reset the connection"));
    }
    if (this.state === "opening") {
      if (flags & SYN) {
        this.rcv = (seq + 1) >>> 0;
        this.mss = Math.min(MSS, options.mss ?? 536);
        this.scale = options.scale ?? 0;
        if (this.passive && !(flags & ACK)) return this.hello();
      }
      if (!(flags & ACK) || ack !== this.nxt) return;
      this.una = ack;
      this.window = flags & SYN ? window : window << this.scale;
      this.state = "open";
      this.tries = 0;
      this.arm();
      if (flags & SYN) this.segment(ACK, this.nxt);
      this.onopen?.();
      if (this.state !== "open") return;
      this.pump();
    } else if (flags & SYN) return this.segment(ACK, this.nxt);
    if (flags & ACK) this.acked(ack, window << this.scale);
    if (this.state !== "open") return;
    const length = payload.length;
    if (length || flags & FIN) {
      const old = (this.rcv - seq) >>> 0;
      const total = length + (flags & FIN ? 1 : 0);
      if (seq !== this.rcv && !(before(seq, this.rcv) && old < total)) return this.segment(ACK, this.nxt);
      const skip = seq === this.rcv ? 0 : old;
      const fresh = payload.subarray(Math.min(skip, length));
      if (fresh.length > WINDOW - this.held) return this.segment(ACK, this.nxt);
      this.rcv = (seq + length) >>> 0;
      this.held += fresh.length;
      if (flags & FIN) this.rcv = (this.rcv + 1) >>> 0;
      this.segment(ACK, this.nxt);
      if (fresh.length && !this.peerEnded) this.ondata?.(fresh.slice());
      if (flags & FIN && !this.peerEnded) {
        this.peerEnded = true;
        this.onend?.();
      }
      if (this.peerEnded && this.finished) this.close();
    }
  }

  acked(ack, window) {
    const n = (ack - this.una) >>> 0;
    const out = this.queued + (this.ended ? 1 : 0);
    const opened = window > this.window;
    this.window = window;
    if (n && n <= out) {
      let data = Math.min(n, this.queued);
      if (n > this.queued) this.finished = true;
      this.queued -= data;
      while (data) {
        const part = this.queue[0];
        if (part.length <= data) {
          data -= part.length;
          this.queue.shift();
        } else {
          this.queue[0] = part.subarray(data);
          data = 0;
        }
      }
      if (before(this.nxt, ack)) this.nxt = ack;
      this.una = ack;
      this.tries = 0;
      this.arm();
      if (this.writable) this.ondrain?.();
      if (this.finished && this.peerEnded) return this.close();
    }
    if (n || opened) this.pump();
  }

  close(error) {
    if (this.state === "closed") return;
    this.state = "closed";
    clearTimeout(this.timer);
    this.router.forget(this);
    this.onclose?.(error);
  }
}

export const macOf = (addr) => [0x52, 0x54, 0x00, ...ip(addr).slice(1)];

/**
 * The machine's router. network: { addr, mac?, gateway?, dns?, prefix?,
 * members, find(name) }, the machine's address, those of its router
 * (10.0.2.2 and 10.0.2.3 of a /24 if not given) and the others it reaches:
 * members is a map of address to { mac, deliver(frame) }. deliver(frame) hands it a frame. outside: how
 * it reaches the Internet, or nothing: { connect(connection, addr, port),
 * send(from, addr, port, bytes, reply), resolve(name) }. host: how it reaches this computer at the gateway's
 * address, or nothing: { connect(connection, port), send(from, port, bytes,
 * reply) }.
 */
export class Router {
  constructor({ network, deliver, outside, host }) {
    this.network = network;
    this.deliver = deliver;
    this.outside = outside;
    this.host = host;
    this.addr = network.addr;
    this.ip = ip(this.addr);
    this.mac = network.mac ?? macOf(this.addr);
    this.gateway = network.gateway ?? "10.0.2.2";
    this.dns = network.dns ?? "10.0.2.3";
    this.prefix = network.prefix ?? 24;
    this.connections = new Map();
    this.sockets = new Map();
    this.nextPort = 40000;
    this.ident = 0;
  }

  /** What the machine's card needs to know. */
  get card() {
    return { mac: this.mac, addr: this.addr, prefix: this.prefix, gateway: this.gateway, transmit: (frame) => this.receive(frame) };
  }

  stop() {
    for (const connection of [...this.connections.values()]) connection.close(new Error("the machine stopped"));
  }

  #free() {
    for (let i = 0; i < 25000; i++) {
      const port = this.nextPort;
      this.nextPort = port === 64999 ? 40000 : port + 1;
      if (!this.sockets.has(port) && ![...this.connections.keys()].some((k) => k.startsWith(`${this.gateway}:${port}:`))) return port;
    }
    throw new Error("no port left");
  }

  /** Opens a connection to a port of the machine. */
  connect(port) {
    const local = { addr: ip(this.gateway), port: this.#free() };
    const connection = new Connection(this, local, port);
    this.connections.set(this.#key(local.addr, local.port, port), connection);
    queueMicrotask(() => connection.state === "opening" && connection.hello());
    return connection;
  }

  /** A socket of ours for datagrams with a port of the machine. */
  datagrams(port, onmessage) {
    const local = this.#free();
    this.sockets.set(local, { port, onmessage });
    return {
      send: (bytes) => bytes.length <= 1472 && this.udp(ip(this.gateway), local, port, bytes),
      close: () => this.sockets.delete(local),
    };
  }

  forget(connection) {
    const key = this.#key(connection.local.addr, connection.local.port, connection.port);
    if (this.connections.get(key) === connection) this.connections.delete(key);
  }
  #key(addr, port, guest) {
    return `${dotted(addr)}:${port}:${guest}`;
  }

  // ----------------------------------------------------------- frames out

  packet(protocol, from, length) {
    const frame = new Uint8Array(34 + length);
    frame.set(this.mac, 0);
    frame.set(GATEWAY_MAC, 6);
    frame[12] = 0x08;
    const v = new DataView(frame.buffer);
    frame[14] = 0x45;
    v.setUint16(16, 20 + length);
    v.setUint16(18, (this.ident = (this.ident + 1) & 0xffff));
    v.setUint16(20, 0x4000);
    frame[22] = 64;
    frame[23] = protocol;
    frame.set(from, 26);
    frame.set(this.ip, 30);
    v.setUint16(24, checksum(frame, 14, 34));
    return { frame, v };
  }
  seal(frame, v, at, protocol) {
    const pseudo = protocol + (frame.length - 34);
    let sum = checksum(frame, 26, 34, pseudo) ^ 0xffff;
    sum = checksum(frame, 34, frame.length, sum);
    v.setUint16(at, protocol === 17 && sum === 0 ? 0xffff : sum);
    this.deliver(frame);
  }
  tcp(local, port, flags, seq, ack, window, payload, options = []) {
    const size = payload?.length ?? 0;
    const { frame, v } = this.packet(6, local.addr, 20 + options.length + size);
    v.setUint16(34, local.port);
    v.setUint16(36, port);
    v.setUint32(38, seq);
    v.setUint32(42, ack);
    frame[46] = (5 + options.length / 4) << 4;
    frame[47] = flags;
    v.setUint16(48, window);
    frame.set(options, 54);
    if (size) frame.set(payload, 54 + options.length);
    this.seal(frame, v, 50, 6);
  }
  udp(from, fromPort, port, payload) {
    const { frame, v } = this.packet(17, from, 8 + payload.length);
    v.setUint16(34, fromPort);
    v.setUint16(36, port);
    v.setUint16(38, 8 + payload.length);
    frame.set(payload, 42);
    this.seal(frame, v, 40, 17);
  }

  // ------------------------------------------------------------ frames in

  receive(frame) {
    if (frame.length < 34) return;
    const v = new DataView(frame.buffer, frame.byteOffset, frame.length);
    const kind = v.getUint16(12);
    if (kind === 0x0806) return this.arp(frame, v);
    if (kind !== 0x0800 || frame[14] >> 4 !== 4) return;
    const to = dotted(frame.subarray(30, 34));
    const peer = to !== this.addr && this.network.members.get(to);
    if (peer) {
      const copy = frame.slice();
      copy.set(peer.mac, 0);
      return void queueMicrotask(() => peer.deliver(copy));
    }
    const start = 14 + (frame[14] & 15) * 4;
    const end = Math.min(frame.length, 14 + v.getUint16(16));
    if (v.getUint16(20) & 0x3fff || end < start + 8) return; // a fragment, or cut short
    if (frame[23] === 17) this.datagram(frame, v, start, end, to);
    else if (frame[23] === 6 && end >= start + 20) this.stream(frame, v, start, end, to);
  }

  arp(frame, v) {
    if (v.getUint16(20) !== 1 || frame.length < 42) return;
    const wanted = frame.slice(38, 42);
    const name = dotted(wanted);
    if (name === this.addr) return;
    const mac = this.network.members.get(name)?.mac ?? (name === this.gateway || name === this.dns ? GATEWAY_MAC : null);
    if (!mac) return;
    const reply = new Uint8Array(42);
    reply.set(frame.subarray(6, 12), 0);
    reply.set(mac, 6);
    reply.set([8, 6, 0, 1, 8, 0, 6, 4, 0, 2], 12);
    reply.set(mac, 22);
    reply.set(wanted, 28);
    reply.set(frame.subarray(22, 32), 32);
    this.deliver(reply);
  }

  datagram(frame, v, at, end, to) {
    const [from, port] = [v.getUint16(at), v.getUint16(at + 2)];
    const payload = frame.slice(at + 8, Math.min(end, at + v.getUint16(at + 4)));
    if (to === this.gateway) {
      const socket = this.sockets.get(port);
      if (socket?.port === from) socket.onmessage(payload);
      else this.host?.send(from, port, payload, (reply) => this.udp(ip(this.gateway), port, from, reply));
    } else if (to === this.dns) {
      if (port === 53) this.question(payload, from);
    } else this.outside?.send(from, to, port, payload, (addr, port, reply) => this.udp(ip(addr), port, from, reply));
  }

  async question(query, from) {
    // One question: its name, type and class.
    const labels = [];
    let at = 12;
    if (query.length < 17) return;
    while (query[at]) {
      if (query[at] > 63 || at + 1 + query[at] >= query.length) return;
      labels.push(new TextDecoder().decode(query.subarray(at + 1, at + 1 + query[at])));
      at += 1 + query[at];
    }
    const type = (query[at + 1] << 8) | query[at + 2];
    at += 5;
    if (at > query.length) return;
    const name = labels.join(".").toLowerCase();
    let found = [];
    let code = 0;
    const peer = this.network.find(name);
    if (peer) found = [peer];
    else if (!this.outside) code = 3;
    else if (type === 1) {
      try {
        found = await this.outside.resolve(name);
      } catch (error) {
        code = error.code === "ENOTFOUND" ? 3 : error.code === "ENODATA" ? 0 : 2;
      }
    }
    if (type !== 1) found = [];
    found = found.slice(0, 16);
    const reply = new Uint8Array(at + 16 * found.length);
    reply.set(query.subarray(0, at));
    reply.set([0x81, 0x80 | code, 0, 1, 0, found.length, 0, 0, 0, 0], 2);
    found.forEach((addr, i) => reply.set([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, ...ip(addr)], at + 16 * i));
    this.udp(ip(this.dns), 53, from, reply);
  }

  stream(frame, v, at, end, to) {
    const flags = frame[at + 13];
    const head = (frame[at + 12] >> 4) * 4;
    if (at + head > end) return;
    const segment = {
      flags,
      seq: v.getUint32(at + 4),
      ack: v.getUint32(at + 8),
      window: v.getUint16(at + 14),
      payload: frame.subarray(at + head, end),
      options: {},
    };
    if (flags & SYN)
      for (let i = at + 20; i < at + head && frame[i]; ) {
        if (frame[i] === 1) {
          i++;
          continue;
        }
        const size = { 2: 4, 3: 3 }[frame[i]] ?? 2;
        if (i + Math.max(size, frame[i + 1] ?? 0) > at + head) break; // cut short
        if (frame[i] === 2) segment.options.mss = v.getUint16(i + 2);
        if (frame[i] === 3) segment.options.scale = Math.min(14, frame[i + 2]);
        i += Math.max(2, frame[i + 1]);
      }
    const local = { addr: ip(to), port: v.getUint16(at + 2) };
    const port = v.getUint16(at);
    const key = this.#key(local.addr, local.port, port);
    const held = this.connections.get(key);
    if (held) return held.input(segment);
    if (flags & RST) return;
    const toHost = to === this.gateway;
    if (flags === SYN && to !== this.dns && (toHost ? this.host : this.outside)) {
      const connection = new Connection(this, local, port);
      connection.passive = true;
      connection.waiting = segment;
      this.connections.set(key, connection);
      // Answered once the other side answers: accept() or abort().
      connection.accept = () => connection.input(segment);
      connection.refuse = () => {
        connection.rcv = (segment.seq + 1) >>> 0;
        connection.segment(RST | ACK, 0);
        connection.close();
      };
      connection.input = (again) => {
        if (again === segment) delete connection.input;
        if (again === segment || !(again.flags & SYN)) Connection.prototype.input.call(connection, again);
      };
      return toHost ? this.host.connect(connection, local.port) : this.outside.connect(connection, to, local.port);
    }
    const next = (segment.seq + segment.payload.length + (flags & SYN ? 1 : 0) + (flags & FIN ? 1 : 0)) >>> 0;
    if (flags & ACK) this.tcp(local, port, RST, segment.ack, 0, 0);
    else this.tcp(local, port, RST | ACK, 0, next, 0);
  }
}
