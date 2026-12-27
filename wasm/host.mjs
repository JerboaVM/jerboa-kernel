// The host of the wasm kernel: what the kernel cannot have by itself. A
// console, a clock, random numbers, and stacks to switch between
// (JavaScript promise integration). The same code runs under Node and in
// a browser's page.

import { Bus, Control, Disk, Nic, Port } from "./devices.mjs";
import { Jit } from "./jit.mjs";
import { Program } from "./program.mjs";

const PAGE = 4096n;

class Exit {
  constructor(code) {
    this.code = code;
  }
}

// As soon as the host has had a turn: setTimeout(0) is not that in a
// browser, which makes repeated ones wait 4 ms.
const soon =
  typeof setImmediate === "function"
    ? (fn) => setImmediate(fn)
    : (() => {
        const channel = new MessageChannel();
        const queue = [];
        channel.port1.onmessage = () => queue.shift()();
        return (fn) => {
          queue.push(fn);
          channel.port2.postMessage(0);
        };
      })();

/** What the emulator keeps of the kernel's memory (KW_CPU_SIZE). */
const TRANSLATOR_MIB = 24;

/** What this engine lacks to run the kernel; empty when it can. */
export function missing() {
  const lacks = [];
  if (typeof WebAssembly?.Suspending !== "function") lacks.push("JavaScript promise integration (JSPI)");
  try {
    new WebAssembly.Memory({ initial: 1n, address: "i64" });
  } catch {
    lacks.push("64-bit memories (memory64)");
  }
  return lacks;
}

/**
 * Boots the kernel and resolves with the running machine:
 *
 *   exited      a promise of { code, error?, stats } for when it stops
 *   deliver     (frame) => void: an Ethernet frame for the guest's card
 *   shutdown    () => void: asks the program to stop
 *   say         (bytes) => void: bytes for the kernel, with `channel`
 *
 * kernel: the module's bytes or a compiled WebAssembly.Module.
 * program: a static ARM64 Linux executable, or a WebAssembly module for
 *   wasi_snapshot_preview1, to run from memory; without
 *   one the kernel runs what the first disk's image says.
 * cmdline: the kernel's command line (options, `--`, the program's arguments).
 * write: called with a Uint8Array of console output.
 * disks: storages (see devices.mjs), the first being the root disk.
 * net: { mac, addr, prefix, gateway, mtu, transmit(frame) } for a network card.
 * config: { hostname, env, mounts, dns } for the control channel.
 * events: { ready(), exit(code), log(level, text) } from the control channel,
 *   and serving(udp, port): a program takes connections, or datagrams, on a port.
 * channel: (bytes) => void: who answers the control channel instead, given
 *   what the kernel says as it is; `config` and `events` are not used then.
 * compile: compiles a WebAssembly program; WebAssembly.compile if not given.
 * jit: false interprets the program instead of translating it.
 */
export async function run(options) {
  return (await start(options)).exited;
}

export async function start({
  kernel,
  program = new Uint8Array(0),
  cmdline = "",
  memMiB = 256,
  write,
  disks = [],
  net,
  config = {},
  events = {},
  channel,
  jit = true,
  compile,
}) {
  const started = performance.now();
  const module = kernel instanceof WebAssembly.Module ? kernel : await WebAssembly.compile(kernel);
  const compiled = performance.now();

  let pending = [];
  const flush = () => {
    if (pending.length) {
      write(Uint8Array.from(pending));
      pending = [];
    }
  };

  // Stacks. A suspended one is a promise the engine waits on; resolving
  // it runs that stack again. The compiler's own stack (in linear memory)
  // is one global, saved and set here on every switch.
  const stacks = new Map();
  let nextId = 1;
  let switches = 0;
  let exports;
  let stopped = false;
  let finish;
  const done = new Promise((resolve) => (finish = resolve));
  let instantiated = 0;

  const fail = (error) => {
    if (stopped) return;
    stopped = true;
    flush();
    const stats = {
      compileMs: compiled - started,
      instantiateMs: instantiated - compiled,
      runMs: performance.now() - instantiated,
      switches,
      jit: translator.stats,
    };
    if (error instanceof Exit) finish({ code: error.code, stats });
    else finish({ code: 70, error, stats });
  };

  // Device interrupts the kernel has not taken yet, one bit each, and
  // the kernel's idle wait, which one of them ends early.
  let irqs = 0n;
  let wakeIdle = null;
  const raise = (irq) => {
    irqs |= 1n << BigInt(irq);
    if (wakeIdle) {
      const wake = wakeIdle;
      wakeIdle = null;
      wake();
    }
  };
  const bus = new Bus({ memory: () => exports.memory, raise });
  let nic = null;
  if (net) nic = bus.attach(2, new Nic(net.mac, net.transmit));
  const control = new Control({ ...config, nets: net ? [net] : [] }, events);
  const port = channel ? new Port(channel) : control.port;
  bus.attach(1, port);
  disks.forEach((storage, i) => bus.attach(8 + i, new Disk(storage)));

  const translator = new Jit({ exports: () => exports, enabled: jit, log: (text) => events.log?.("warn", text) });
  const native = new Program({
    exports: () => exports,
    memMiB,
    compile,
    log: (text) => events.log?.("error", text),
  });
  // A thread ended by an error: the program's fault is the kernel's to
  // deal with, on a new stack in the place of the one that is gone.
  const broken = (error) => {
    const kind = native.trap(error);
    if (stopped || kind === undefined) return fail(error);
    trapped(kind).then(() => fail(error), fail);
  };
  const imports = {
    unkernel: translator.imports,
    jk: {
      ...native.imports,
      jk_host_mmio_read: (addr, size) => BigInt(bus.read(Number(addr), size)),
      jk_host_mmio_write: (addr, size, value) => bus.write(Number(addr), size, Number(value)),
      jk_host_irqs() {
        const taken = irqs;
        irqs = 0n;
        return taken;
      },
      jk_host_putc(byte) {
        pending.push(byte);
        if (byte === 10 || pending.length >= 4096) flush();
      },
      jk_host_now: () => performance.now() - started,
      jk_host_wall: () => Date.now(),
      jk_host_serving: (udp, port) => events.serving?.(udp !== 0, port),
      jk_host_random: () => crypto.getRandomValues(new BigUint64Array(1))[0],
      jk_host_exit(code) {
        throw new Exit(code);
      },
      jk_host_wait: new WebAssembly.Suspending((ms) => {
        flush();
        // A machine that has stopped is not woken again. One with an
        // interrupt waiting does not sleep.
        return new Promise((resolve) => {
          let timer;
          const wake = () => {
            if (wakeIdle === wake) wakeIdle = null;
            clearTimeout(timer);
            if (!stopped) resolve();
          };
          if (ms < 1 || irqs) return soon(wake);
          wakeIdle = wake;
          timer = setTimeout(wake, ms);
        });
      }),
      jk_host_ctx_new(top, entry, arg) {
        const id = nextId++;
        stacks.set(id, { sp: top, entry, arg, resume: null });
        return BigInt(id);
      },
      jk_host_ctx_adopt() {
        const id = nextId++;
        stacks.set(id, { sp: 0n, resume: null });
        return BigInt(id);
      },
      jk_host_ctx_free(id) {
        stacks.delete(Number(id));
      },
      jk_host_ctx_switch: new WebAssembly.Suspending((prevId, nextId) => {
        switches++;
        const prev = stacks.get(Number(prevId));
        const next = stacks.get(Number(nextId));
        const sp = exports.__stack_pointer;
        prev.sp = sp.value;
        const suspended = new Promise((resolve) => (prev.resume = resolve));
        // Nothing of the kernel runs between here and the moment `next`
        // does: the caller is suspended as soon as this returns.
        sp.value = next.sp;
        if (next.resume) {
          const resume = next.resume;
          next.resume = null;
          resume();
        } else {
          queueMicrotask(() => threadEntry(next.entry, next.arg).catch(broken));
        }
        return suspended;
      }),
    },
  };

  const instance = await WebAssembly.instantiate(module, imports);
  exports = instance.exports;
  const threadEntry = WebAssembly.promising(exports.jk_hal_thread_entry);
  const boot = WebAssembly.promising(exports.jk_wasm_boot);
  const trapped = WebAssembly.promising(exports.jk_wasm_program_trapped);

  // Memory: what the module has (its data and the boot stack) and, above,
  // the RAM the kernel hands out. The program and the command line go at
  // the top of it.
  const memory = exports.memory;
  // The translator's cache is the host's cost, not the machine's memory.
  const want = BigInt(memMiB + TRANSLATOR_MIB) << 20n;
  const have = BigInt(memory.buffer.byteLength);
  if (want > have) memory.grow((want - have) >> 16n);
  const up = (v) => (v + PAGE - 1n) & ~(PAGE - 1n);
  const down = (v) => v & ~(PAGE - 1n);
  const ramStart = up(exports.__heap_base.value);
  const ramEnd = BigInt(memory.buffer.byteLength);
  const payloadAt = down(ramEnd - BigInt(program.length));
  const line = new TextEncoder().encode(cmdline);
  const lineAt = payloadAt - PAGE;
  const bytes = new Uint8Array(memory.buffer);
  bytes.set(program, Number(payloadAt));
  bytes.set(line, Number(lineAt));

  instantiated = performance.now();
  boot(ramStart, ramEnd, payloadAt, BigInt(program.length), lineAt, BigInt(line.length)).catch(fail);
  return {
    exited: done,
    deliver: (frame) => nic?.deliver(frame),
    shutdown: (graceMs) => control.shutdown(graceMs),
    say: (bytes) => port.send(bytes),
    /** Ends the machine at once, as cutting its power does. */
    kill: () => {
      fail(new Exit(137));
      wakeIdle = null;
    },
  };
}
