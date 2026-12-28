// What run.mjs gives a machine from this computer: disks from files and a
// network from ordinary sockets.

import dgram from "node:dgram";
import dns from "node:dns/promises";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import v8 from "node:v8";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));

export const KERNEL = path.join(here, "../target/wasm64-unknown-unknown/release/jkernel.wasm");

/**
 * Compiles a WebAssembly program with the engine's optimizing compiler
 * from the start. Left alone, the engine starts with its quick one and
 * replaces a function between calls, so a program that is one long loop
 * would stay in the slow code. The kernel and the translator's modules,
 * which are many short calls, keep the default.
 */
export function compileProgram(bytes) {
  v8.setFlagsFromString("--no-liftoff");
  v8.setFlagsFromString("--no-wasm-lazy-compilation");
  try {
    // Not the asynchronous one: compiling this way does not keep the
    // process alive, and Node would end.
    return new WebAssembly.Module(bytes);
  } finally {
    v8.setFlagsFromString("--wasm-lazy-compilation");
    v8.setFlagsFromString("--liftoff");
  }
}

/** A disk read from a file, with what the guest writes kept in memory. */
export function fileStorage(file) {
  const BLOCK = 4096;
  const fd = fs.openSync(file, "r");
  const size = fs.fstatSync(fd).size;
  const changed = new Map();
  const block = (index) => {
    const data = new Uint8Array(BLOCK);
    fs.readSync(fd, data, 0, BLOCK, index * BLOCK);
    return data;
  };
  const each = (offset, length, fn) => {
    for (let done = 0; done < length; ) {
      const index = Math.floor((offset + done) / BLOCK);
      const inside = (offset + done) % BLOCK;
      const n = Math.min(BLOCK - inside, length - done);
      fn(index, inside, done, n);
      done += n;
    }
  };
  return {
    size,
    read(offset, into) {
      if (!changed.size) return void fs.readSync(fd, into, 0, into.length, offset);
      each(offset, into.length, (index, inside, done, n) => {
        const data = changed.get(index);
        if (data) into.set(data.subarray(inside, inside + n), done);
        else fs.readSync(fd, into, done, n, index * BLOCK + inside);
      });
    },
    write(offset, from) {
      each(offset, from.length, (index, inside, done, n) => {
        let data = changed.get(index);
        if (!data) changed.set(index, (data = n === BLOCK ? new Uint8Array(BLOCK) : block(index)));
        data.set(from.subarray(done, done + n), inside);
      });
    },
  };
}

/** A disk that is a file of this computer: what the guest writes stays. */
export function diskFile(file) {
  const fd = fs.openSync(file, "r+");
  const all = (io, buffer, offset) => {
    for (let done = 0; done < buffer.length; ) {
      const n = io(fd, buffer, done, buffer.length - done, offset + done);
      if (!n) throw new Error("the file ended");
      done += n;
    }
  };
  return {
    size: fs.fstatSync(fd).size,
    read: (offset, into) => all(fs.readSync, into, offset),
    write: (offset, from) => all(fs.writeSync, from, offset),
    flush: () => fs.fsyncSync(fd),
  };
}

/**
 * A cable to a switch on a Unix socket: each frame travels after its
 * length, 32 bits, big end first, as in QEMU's `stream` network. Returns
 * { send(frame) }.
 */
export function switchCable(path, receive) {
  const socket = net.connect(path);
  socket.on("error", (error) => console.error(`switch: ${error.message}`));
  let buffered = Buffer.alloc(0);
  socket.on("data", (chunk) => {
    buffered = buffered.length ? Buffer.concat([buffered, chunk]) : chunk;
    while (buffered.length >= 4) {
      const length = buffered.readUInt32BE(0);
      if (buffered.length < 4 + length) break;
      receive(new Uint8Array(buffered.subarray(4, 4 + length)));
      buffered = buffered.subarray(4 + length);
    }
  });
  return {
    send(frame) {
      const packet = Buffer.alloc(4 + frame.length);
      packet.writeUInt32BE(frame.length);
      packet.set(frame, 4);
      socket.write(packet);
    },
  };
}

/** Joins a connection of the machine (net.mjs) and a socket of this computer. */
export function join(connection, socket) {
  socket.setNoDelay(true);
  connection.ondata = (bytes) => {
    socket.write(bytes, () => connection.consumed(bytes.length));
  };
  connection.onend = () => socket.end();
  connection.ondrain = () => socket.resume();
  connection.onclose = (error) => (error ? socket.destroy() : socket.end());
  socket.on("data", (bytes) => {
    if (!connection.write(bytes)) socket.pause();
  });
  socket.on("end", () => connection.end());
  socket.on("error", () => connection.abort());
  socket.on("close", (failed) => failed && connection.abort());
}

/** Listens on a TCP port of this computer for port `guest` of the machine. */
export function publish(router, guest, host, addr) {
  const server = net.createServer({ allowHalfOpen: true }, (socket) => join(router.connect(guest), socket));
  server.on("error", (error) => {
    console.error(`port ${addr}:${host}: ${error.message}`);
    process.exit(2);
  });
  server.listen(host, addr);
}

/** Answers a connection of the machine with one from this computer. */
function dial(connection, addr, port) {
  const socket = net.connect({ host: addr, port, allowHalfOpen: true });
  let up = false;
  connection.onclose = () => socket.destroy();
  socket.once("connect", () => {
    up = true;
    join(connection, socket);
    connection.accept();
  });
  socket.once("error", () => up || connection.refuse());
}

// This computer, its networks, and addresses that are nobody's.
const PRIVATE = new net.BlockList();
for (const [addr, bits] of [
  ["0.0.0.0", 8], ["10.0.0.0", 8], ["100.64.0.0", 10], ["127.0.0.0", 8], ["169.254.0.0", 16], ["172.16.0.0", 12],
  ["192.0.0.0", 24], ["192.0.2.0", 24], ["192.168.0.0", 16], ["198.18.0.0", 15], ["198.51.100.0", 24],
  ["203.0.113.0", 24], ["224.0.0.0", 3],
])
  PRIVATE.addSubnet(addr, bits);

const DATAGRAM_MAX = 1472;
const QUIET_MS = 120_000;

/** Datagrams of one machine to public addresses: a socket for each port of its. */
function datagrams() {
  const sockets = new Map();
  const sweep = () => {
    for (const [from, one] of sockets)
      if (Date.now() - one.used > QUIET_MS) {
        sockets.delete(from);
        one.socket.close();
      }
  };
  return {
    send(from, addr, port, bytes, reply) {
      if (PRIVATE.check(addr) || !port) return;
      let one = sockets.get(from);
      if (!one) {
        sweep();
        if (sockets.size >= 1024) return;
        const socket = dgram.createSocket("udp4");
        one = { socket, asked: new Set() };
        // Only those the machine wrote to may write to it. What does not
        // fit its network's packets is lost.
        socket.on("message", (bytes, { address, port }) => {
          if (one.asked.has(`${address}:${port}`) && bytes.length <= DATAGRAM_MAX) reply(address, port, bytes);
        });
        socket.on("error", () => {});
        socket.unref();
        sockets.set(from, one);
      }
      one.used = Date.now();
      if (one.asked.size >= 4096) one.asked.clear();
      one.asked.add(`${addr}:${port}`);
      one.socket.send(bytes, port, addr);
    },
    close() {
      for (const { socket } of sockets.values()) socket.close();
      sockets.clear();
    },
  };
}

/** The Internet, for a machine that may reach it: only public addresses. */
export const internet = () => ({
  ...datagrams(),
  resolve: async (name) => (await dns.resolve4(name)).filter((addr) => !PRIVATE.check(addr)),
  connect: (connection, addr, port) => (PRIVATE.check(addr) ? connection.refuse() : dial(connection, addr, port)),
});

/** This computer's loopback, for a machine that may reach it. */
export function loopback() {
  const sockets = new Map(); // the machine's port and ours: a socket each
  return {
    connect: (connection, port) => dial(connection, "127.0.0.1", port),
    send(from, port, bytes, reply) {
      const key = `${from}:${port}`;
      let socket = sockets.get(key);
      if (!socket) {
        if (sockets.size >= 1024) return;
        socket = dgram.createSocket("udp4");
        socket.on("message", reply);
        socket.on("error", () => {});
        sockets.set(key, socket);
      }
      socket.send(bytes, port, "127.0.0.1");
    },
  };
}
