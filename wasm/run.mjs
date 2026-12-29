// Runs the wasm kernel under Node (experimental).
//
//   node wasm/run.mjs [options] [PROGRAM] [-- kernel command line]
//
//   --disk FILE     a disk image; the first is the root disk. Writes stay
//                   in memory: the file is only read.
//   --write         writes go to the disks' files
//   --mem MiB       memory of the machine (default 256)
//   --kernel FILE   the kernel module
//   --env K=V       a variable of the program's environment
//   -p [ADDR:]HOST:GUEST
//                   a network card, with TCP port HOST of this computer
//                   (on ADDR, default 127.0.0.1) forwarded to port GUEST
//   --net           a network card without forwards
//   --egress        let the guest reach the Internet (not this computer
//                   or its networks)
//   --loopback      let the guest reach this computer's loopback, at the
//                   gateway's address, 10.0.2.2
//   --switch SOCKET a network card on a switch (`cargo xtask switch`); who
//                   answers --control says its address
//   --mac MAC       the card's address
//   --control SOCKET
//                   who answers the control channel, in place of this
//                   program: --env and the network are then its to say
//   --no-jit        interpret the program instead of translating it
//   --stats         print the host's timings at the end
//
// PROGRAM is a static ARM64 Linux executable to run from memory; without
// one the kernel runs what the root disk's image says. The kernel's
// command line is its options, `--`, and the program's arguments.

import fs from "node:fs";
import { connect } from "node:net";

import { missing, start } from "./host.mjs";
import { Router } from "./net.mjs";
import { KERNEL, compileProgram, diskFile, fileStorage, internet, loopback, publish, switchCable } from "./node.mjs";

const options = {
  mem: 256,
  kernel: KERNEL,
  stats: false,
  jit: true,
  disks: [],
  env: {},
  net: false,
  egress: false,
  forwards: [],
};
const argv = process.argv.slice(2);
let program;
let cmdline = "";
while (argv.length) {
  const arg = argv.shift();
  if (arg === "--mem") options.mem = Number(argv.shift());
  else if (arg === "--kernel") options.kernel = argv.shift();
  else if (arg === "--disk") options.disks.push(argv.shift());
  else if (arg === "--env") {
    const [key, ...value] = argv.shift().split("=");
    options.env[key] = value.join("=");
  } else if (arg === "--no-jit") options.jit = false;
  else if (arg === "--stats") options.stats = true;
  else if (arg === "--net") options.net = true;
  else if (arg === "--egress") options.net = options.egress = true;
  else if (arg === "--loopback") options.net = options.loopback = true;
  else if (arg === "--write") options.write = true;
  else if (arg === "--switch") options.switch = argv.shift();
  else if (arg === "--mac") options.mac = argv.shift().split(":").map((b) => parseInt(b, 16));
  else if (arg === "--control") options.control = argv.shift();
  else if (arg === "-p") {
    const parts = argv.shift().split(":");
    const guest = Number(parts.pop());
    const host = Number(parts.pop());
    options.forwards.push({ addr: parts.pop() ?? "127.0.0.1", host, guest });
    options.net = true;
  }
  else if (arg === "--") cmdline = argv.splice(0).join(" ");
  else program = arg;
}
if (!program && !options.disks.length) {
  console.error("usage: node wasm/run.mjs [--disk IMAGE]... [--mem MiB] [--env K=V] [--stats] [PROGRAM] [-- COMMAND LINE]");
  process.exit(2);
}
const lacks = missing();
if (lacks.length) {
  console.error(`this Node lacks ${lacks.join(" and ")}`);
  process.exit(2);
}

// Its card: on a switch, or on a router of its own (net.mjs).
let machine;
let net;
const deliver = (frame) => machine?.deliver(frame);
if (options.switch) {
  const cable = switchCable(options.switch, deliver);
  net = { mac: options.mac, transmit: (frame) => cable.send(frame) };
} else if (options.net) {
  const network = { addr: "10.0.2.15", mac: options.mac, members: new Map(), find: () => undefined };
  const router = new Router({
    network,
    deliver,
    outside: options.egress ? internet() : undefined,
    host: options.loopback ? loopback() : undefined,
  });
  net = router.card;
  for (const { addr, host, guest } of options.forwards) publish(router, guest, host, addr);
}

const channel = options.control && connect(options.control);
channel?.on("data", (bytes) => machine.say(bytes));

machine = await start({
  kernel: fs.readFileSync(options.kernel),
  program: program ? fs.readFileSync(program) : undefined,
  cmdline,
  compile: compileProgram,
  memMiB: options.mem,
  jit: options.jit,
  write: (bytes) => fs.writeSync(1, bytes),
  disks: options.disks.map(options.write ? diskFile : fileStorage),
  net,
  channel: channel ? (bytes) => channel.write(bytes) : undefined,
  config: { env: options.env, dns: options.net ? ["10.0.2.3"] : [] },
  events: { log: (level, text) => console.error(`guest: ${text}`) },
});
process.on("SIGINT", () => machine.shutdown());
const { code, error, stats } = await machine.exited;
if (error) console.error("kernel trap:", error);
if (options.stats) {
  console.error(
    `host: compile ${stats.compileMs.toFixed(0)} ms, instantiate ${stats.instantiateMs.toFixed(0)} ms, ` +
      `run ${stats.runMs.toFixed(0)} ms, ${stats.switches} switches`,
  );
  const { jit } = stats;
  console.error(
    `translator: ${jit.compiled} modules, ${(jit.bytes / 1024).toFixed(0)} KiB in ${jit.ms.toFixed(0)} ms, ` +
      `${jit.freed} freed, ${jit.failed} failed, ${jit.refused} refused`,
  );
}
// What the kernel said last reaches the other end first.
if (channel) await new Promise((resolve) => channel.destroyed ? resolve() : channel.end(resolve).once("error", resolve));
process.exit(code);
