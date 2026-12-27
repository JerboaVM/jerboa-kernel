// The host's side of the translator: the emulator turns the program's hot
// ARM64 code into WebAssembly modules, and the host compiles each one and
// puts its function in the kernel's table. The contract is kwemu's
// (include/kw_emu.h).

const CAP = {
  AVAILABLE: 1,
  TABLE: 16,
  SIMD: 32,
  FMA: 64,
  TAIL: 128,
  CHAIN: 512,
  WIDE_MUL: 1024,
};
/** `flags` bit 0: calling the function with cpu = 0 returns at once. */
const WARM = 1;
const MAX_MODULE = 1 << 20;
/**
 * Modules let go of but not collected yet: from the first number on, the
 * engine is told of an allocation at each compile, which brings its next
 * collection closer; from the second on, compiles are refused.
 */
const UNCOLLECTED_NUDGE = 256;
const UNCOLLECTED_LIMIT = 2048;

const header = [0, 97, 115, 109, 1, 0, 0, 0];
const valid = (...bytes) => {
  try {
    return WebAssembly.validate(Uint8Array.from([...header, ...bytes]));
  } catch {
    return false;
  }
};
/** i8x16.popcnt(i8x16.splat(0)) */
const simd = () => valid(1, 5, 1, 96, 0, 1, 123, 3, 2, 1, 0, 10, 10, 1, 8, 0, 65, 0, 253, 15, 253, 98, 11);
/** return_call 0 */
const tail = () => valid(1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 10, 6, 1, 4, 0, 18, 0, 11);
/** i64.mul_wide_s and i64.mul_wide_u */
const wideMul = () =>
  valid(1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 10, 20, 1, 18, 0, 66, 0, 66, 0, 0xfc, 0x15, 26, 26, 66, 0, 66, 0, 0xfc, 0x16, 26, 26, 11);

/**
 * Whether relaxed_madd and relaxed_nmadd are fused here, for f64x2 and
 * f32x4: the engine may round twice, and an ARM64 fmadd must not. The
 * operands give another result when it does.
 */
function fma() {
  const body = (splat, op, lane) => [
    20, 0, 0x20, 0, 0xfd, splat, 0x20, 1, 0xfd, splat, 0x20, 2, 0xfd, splat, 0xfd, op, 2, 0xfd, lane, 0, 0x0b,
  ];
  const bytes = Uint8Array.from([
    ...header,
    1, 15, 2, 0x60, 3, 0x7c, 0x7c, 0x7c, 1, 0x7c, 0x60, 3, 0x7d, 0x7d, 0x7d, 1, 0x7d,
    3, 5, 4, 0, 0, 1, 1,
    7, 17, 4, 1, 97, 0, 0, 1, 98, 0, 1, 1, 99, 0, 2, 1, 100, 0, 3,
    10, 85, 4, ...body(0x14, 0x87, 0x21), ...body(0x14, 0x88, 0x21), ...body(0x13, 0x85, 0x1f), ...body(0x13, 0x86, 0x1f),
  ]);
  try {
    const { a, b, c, d } = new WebAssembly.Instance(new WebAssembly.Module(bytes)).exports;
    const [x, y, fx, fy] = [1 + 2 ** -27, 1 + 2 ** -26, 1 + 2 ** -12, 1 + 2 ** -11];
    return (
      a(x, x, -y) === 2 ** -54 && b(x, x, y) === -(2 ** -54) && c(fx, fx, -fy) === 2 ** -24 && d(fx, fx, fy) === -(2 ** -24)
    );
  } catch {
    return false;
  }
}

export class Jit {
  stats = { compiled: 0, freed: 0, collected: 0, failed: 0, refused: 0, bytes: 0, ms: 0 };
  #exports;
  #log;
  /** What each slot held before: kwemu's stub, put back when it is freed. */
  #stubs = new Map();
  #collected;

  /** exports: the kernel's, asked for at each use. enabled: false leaves the interpreter alone. */
  constructor({ exports, enabled = true, log = () => {} }) {
    this.#exports = exports;
    this.enabled = enabled;
    this.#log = log;
    this.#collected = new FinalizationRegistry(() => this.stats.collected++);
  }

  get imports() {
    return {
      kw_host_jit_caps: () => (this.enabled ? this.#caps() : 0),
      kw_host_jit_compile: (at, length, slot, flags) => this.#compile(Number(at), Number(length), slot, flags),
      kw_host_jit_free: (slot) => this.#free(slot),
    };
  }

  #caps() {
    let caps = CAP.AVAILABLE | CAP.TABLE;
    if (simd()) caps |= CAP.SIMD | (fma() ? CAP.FMA : 0);
    if (tail()) caps |= CAP.TAIL | CAP.CHAIN;
    if (wideMul()) caps |= CAP.WIDE_MUL;
    return caps;
  }

  /** 0: installed. -1: not, and the interpreter runs that code. */
  #compile(at, length, slot, flags) {
    const { stats } = this;
    const { memory, __indirect_function_table: table } = this.#exports();
    const uncollected = stats.freed - stats.collected;
    if (uncollected >= UNCOLLECTED_NUDGE) new ArrayBuffer(64 << 20).transfer?.(0);
    if (uncollected >= UNCOLLECTED_LIMIT) {
      stats.refused++;
      return -1;
    }
    const began = performance.now();
    try {
      if (!(length > 0 && length <= MAX_MODULE)) throw new Error(`a module of ${length} bytes`);
      const module = new WebAssembly.Module(new Uint8Array(memory.buffer, at, length));
      const instance = new WebAssembly.Instance(module, { env: { memory, table } });
      const { f } = instance.exports;
      // The engine compiles the function at its first call: have it now.
      if (flags & WARM) f(0n, 0n, 0n, 0n);
      const index = BigInt(slot);
      if (this.#stubs.has(slot)) stats.freed++;
      else this.#stubs.set(slot, table.get(index));
      table.set(index, f);
      this.#collected.register(instance, 0);
      stats.compiled++;
      stats.bytes += length;
      return 0;
    } catch (error) {
      if (stats.failed++ < 5) this.#log(`translator: slot ${slot}: ${error.message}`);
      return -1;
    } finally {
      stats.ms += performance.now() - began;
    }
  }

  #free(slot) {
    const stub = this.#stubs.get(slot);
    if (!stub) return;
    this.#exports().__indirect_function_table.set(BigInt(slot), stub);
    this.#stubs.delete(slot);
    this.stats.freed++;
  }
}
