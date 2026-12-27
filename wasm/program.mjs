// The host's side of programs that are WebAssembly themselves: it
// compiles the module, links its imports to the kernel's functions
// (wasm to wasm, with no JavaScript in between: a call may suspend) and
// gives the kernel the entry and a bridge between the two memories.

const PAGE = 65536;

/** The names of wasi_snapshot_preview1 are the kernel's exports after this. */
const WASI = "jk_wasi_";

const uleb = (n) => {
  const out = [];
  do {
    out.push((n & 0x7f) | (n > 0x7f ? 0x80 : 0));
    n = Math.floor(n / 128);
  } while (n);
  return out;
};
const section = (id, ...bytes) => [id, ...uleb(bytes.length), ...bytes];
const text = (s) => [s.length, ...new TextEncoder().encode(s)];

/**
 * A module over the kernel's memory (0, 64-bit) and the program's (1,
 * 32-bit). Every function takes a program address, checks it and answers
 * 1 if it is not all there:
 *   copyIn(kernel, program, length), copyOut(program, kernel, length),
 *   load32(program, kernel), cas32(program, kernel, value)
 */
function bridge() {
  const [I32, I64] = [0x7f, 0x7e];
  const get = (n) => [0x20, n];
  const get32 = (n) => [...get(n), 0xa7]; // i32.wrap_i64
  // if (address + length > memory.size(1) * 64 KiB) return 1
  const check = (address, length) => [
    ...get(address), ...length, 0x7c, 0x3f, 1, 0xad, 0x42, 16, 0x86, 0x56, 0x04, 0x40, 0x41, 1, 0x0f, 0x0b,
  ];
  const four = [0x42, 4];
  const done = [0x41, 0, 0x0b];
  const load = (memory) => (memory ? [0x28, 0x42, 1, 0] : [0x28, 2, 0]);
  const store = (memory) => (memory ? [0x36, 0x42, 1, 0] : [0x36, 2, 0]);
  const body = (locals, ...code) => [...uleb(code.length + locals.length), ...locals, ...code];
  const bodies = [
    body([0], ...check(1, get(2)), ...get(0), ...get32(1), ...get32(2), 0xfc, 10, 0, 1, ...done),
    body([0], ...check(0, get(2)), ...get32(0), ...get(1), ...get32(2), 0xfc, 10, 1, 0, ...done),
    body([0], ...check(0, four), ...get(1), ...get32(0), ...load(1), ...store(0), ...done),
    // seen = program; if (seen == *kernel) program = value; *kernel = seen
    body(
      [1, 1, I32], ...check(0, four),
      ...get32(0), ...load(1), 0x22, 3, ...get(1), ...load(0), 0x46, 0x04, 0x40,
      ...get32(0), ...get(2), ...store(1), 0x0b,
      ...get(1), ...get(3), ...store(0), ...done,
    ),
  ];
  return new WebAssembly.Module(
    Uint8Array.from([
      0, 97, 115, 109, 1, 0, 0, 0,
      ...section(1, 3, 0x60, 3, I64, I64, I64, 1, I32, 0x60, 2, I64, I64, 1, I32, 0x60, 3, I64, I64, I32, 1, I32),
      ...section(2, 2, ...text("k"), ...text("m"), 2, 4, 0, ...text("p"), ...text("m"), 2, 0, 0),
      ...section(3, 4, 0, 0, 1, 2),
      ...section(7, 4, ...text("copyIn"), 0, 0, ...text("copyOut"), 0, 1, ...text("load32"), 0, 2, ...text("cas32"), 0, 3),
      ...section(10, 4, ...bodies.flat()),
    ]),
  );
}

/**
 * The module with the most memory it may grow to set to `pages`: an
 * engine takes the limit from the module, and has no other.
 */
export function limitMemory(bytes, pages) {
  let at = 8;
  const number = () => {
    let [value, scale, byte] = [0, 1, 0];
    do {
      byte = bytes[at++];
      value += (byte & 0x7f) * scale;
      scale *= 128;
    } while (byte & 0x80);
    return value;
  };
  while (at < bytes.length) {
    const start = at;
    const id = bytes[at++];
    const size = number();
    const end = at + size;
    if (id !== 5) {
      at = end;
      continue;
    }
    if (number() !== 1) throw new Error("not one memory");
    const flags = bytes[at++];
    if (flags > 1) throw new Error("a shared or 64-bit memory");
    const least = number();
    const most = flags & 1 ? Math.min(number(), pages) : pages;
    if (least > most) throw new Error(`it needs ${(least * PAGE) >> 20} MiB and may have ${(pages * PAGE) >> 20}`);
    const limited = section(5, 1, 1, ...uleb(least), ...uleb(most));
    const out = new Uint8Array(start + limited.length + bytes.length - end);
    out.set(bytes.subarray(0, start));
    out.set(limited, start);
    out.set(bytes.subarray(end), start + limited.length);
    return out;
  }
  throw new Error("it has no memory");
}

export class Program {
  #exports;
  #log;
  #pages;
  #compile;
  #bytes = new Uint8Array(0);
  #at = 0;
  loaded = false;

  /** exports: the kernel's, asked for at each use. memMiB: the most memory a program may have. */
  constructor({ exports, memMiB, compile = (bytes) => WebAssembly.compile(bytes), log = () => {} }) {
    this.#exports = exports;
    this.#pages = Math.min(65536, memMiB * 16);
    this.#compile = compile;
    this.#log = log;
  }

  get imports() {
    return {
      jk_host_program_begin: (length) => {
        this.#bytes = new Uint8Array(Number(length));
        this.#at = 0;
      },
      jk_host_program_push: (at, length) => {
        const { memory } = this.#exports();
        this.#bytes.set(new Uint8Array(memory.buffer, Number(at), Number(length)), this.#at);
        this.#at += Number(length);
      },
      jk_host_program_load: new WebAssembly.Suspending(async () => {
        try {
          return await this.#load();
        } catch (error) {
          this.#log(`the program cannot run: ${error.message}`);
          return 0n;
        } finally {
          this.#bytes = new Uint8Array(0);
        }
      }),
    };
  }

  /** Links the module; the first of the table's slots with what the kernel calls. */
  async #load() {
    const kernel = this.#exports();
    const module = await this.#compile(limitMemory(this.#bytes, this.#pages));
    const imports = {};
    for (const { module: from, name, kind } of WebAssembly.Module.imports(module)) {
      const target =
        kind !== "function" ? undefined
        : from === "wasi_snapshot_preview1" ? kernel[WASI + name]
        : from === "jerboa" && name === "syscall" ? kernel.jk_program_syscall
        : undefined;
      if (!target) throw new Error(`it needs ${from}.${name}, which the kernel does not have`);
      (imports[from] ??= {})[name] = target;
    }
    const { exports } = await WebAssembly.instantiate(module, imports);
    if (typeof exports._start !== "function") throw new Error("it has no _start: a library, not a program");
    if (!exports.memory) throw new Error("it does not export its memory");
    const { copyIn, copyOut, load32, cas32 } = new WebAssembly.Instance(bridge(), {
      k: { m: kernel.memory },
      p: { m: exports.memory },
    }).exports;
    const table = kernel.__indirect_function_table;
    const first = table.grow(5n);
    [exports._start, copyIn, copyOut, load32, cas32].forEach((f, i) => table.set(first + BigInt(i), f));
    this.loaded = true;
    return first;
  }

  /** What `error` is if the program caused it (see jk_wasm_program_trapped); undefined if it did not. */
  trap(error) {
    if (!this.loaded) return undefined;
    if (error instanceof RangeError) return 0; // the stack
    if (!(error instanceof WebAssembly.RuntimeError)) return undefined;
    if (/out of bounds/.test(error.message)) return 0;
    if (/divide|remainder|overflow|unrepresentable/.test(error.message)) return 1;
    return 2;
  }
}
