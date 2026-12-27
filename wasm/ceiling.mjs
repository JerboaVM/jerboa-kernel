// Runs the kernels of user/cpubench compiled straight to WebAssembly: what
// the engine does with them when nothing is translated.
//   node wasm/ceiling.mjs MODULE.wasm
import fs from "node:fs";
const { instance } = await WebAssembly.instantiate(fs.readFileSync(process.argv[2]), {});
const names = ["integer loop", "calls (fib)", "sha256", "sieve", "pointer chase, 32 MiB", "matrix product, f64", "sort", "bytecode interpreter", "memcpy, 1 MiB"];
names.forEach((name, i) => {
  const run = () => {
    const t = performance.now();
    const r = instance.exports.run(i);
    return [performance.now() - t, r];
  };
  const [first, result] = run();
  const times = Array.from({ length: 7 }, () => run()[0]).sort((a, b) => a - b);
  console.log(`cpu: ${name.padEnd(24)} ${times[3].toFixed(2).padStart(9)} ms  (first ${first.toFixed(2)})  ${BigInt.asUintN(64, result).toString(16).padStart(16, "0")}`);
});
