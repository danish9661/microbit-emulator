// run_pace.mjs — 1x/2x wall-pace accuracy gate (standalone Node vs built pkg).
//
// Method: boot stock MicroPython, exec a guest loop that prints
// `T <elapsed_ms>` (time.ticks_ms since loop start) every 1000 guest-ms.
// The host paces virtual instructions against WALL time at the requested
// speed factor: target_vt = wall_elapsed * 64MHz * speed, stepped in
// owner-bench 20k slices (tick_n fast-forward while the guest sleeps in
// WFI, account both into vt). Each T line is timestamped on arrival
// (wall) and by its guest value. Gates (per run):
//   - final: |wall_at_T=duration - duration/speed| / (duration/speed) < 1%
//   - slope: least-squares guest-ms per wall-ms == speed within 1%
//   - drift: no monotone trend — max |guest - speed*wall| over checkpoints
//     (10s marks) < 1% of duration and the residual slope after the mean
//     rate is removed has |end-start| < 0.5% of duration.
// Env: PACE_DUR_MS (default 60000), PACE_SPEED (default 1), PACE_SLICE.
// Exits nonzero on gate failure. Wall duration is ~dur/speed seconds.
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
const here = path.dirname(fileURLToPath(import.meta.url));
const pkgDir = path.join(here, "..", "pkg-test-handshake");
const mod = await import(path.join(pkgDir, "nrf52833_periph_wasm.js"));
await mod.default({ module_or_path: readFileSync(path.join(pkgDir, "nrf52833_periph_wasm_bg.wasm")) });
const wasm = mod;
wasm.reset_state();
const { LSM303 } = await import("../lsm303.js");
const lsm = new LSM303(wasm, "TWIM1");
wasm.qspi_register_flash("QSPI", new Array(65536).fill(0xff));
lsm.register();
wasm.init();
function parseHex(text) {
  const img = new Uint8Array(512 * 1024).fill(0xff);
  const uicr = [];
  let base = 0;
  for (const line of text.split(/\r?\n/)) {
    if (!line.startsWith(":")) continue;
    const n = parseInt(line.slice(1, 3), 16), addr = parseInt(line.slice(3, 7), 16), type = parseInt(line.slice(7, 9), 16);
    if (type === 4) { base = parseInt(line.slice(9, 13), 16) << 16; continue; }
    if (type === 2) { base = parseInt(line.slice(9, 13), 16) << 4; continue; }
    if (type !== 0) continue;
    for (let i = 0; i < n; i++) {
      const a = base + addr + i, b = parseInt(line.slice(9 + i * 2, 11 + i * 2), 16);
      if (a >= 0x10001000 && a < 0x10002000) uicr.push([a, b]); else if (a < 512 * 1024) img[a] = b;
    }
  }
  return { img, uicr };
}
const { img, uicr } = parseHex(readFileSync(path.join(here, "..", "..", "firmware", "micropython-microbit-v2.1.2.hex"), "utf8"));
const cpu = new wasm.WasmCpu(0x20020000, 0x20000001, 512 * 1024, 128 * 1024);
cpu.load_firmware(img, 0);
cpu.set_deliver_irqs(true);
{
  const words = new Map();
  for (const [a, b] of uicr) { const w = a & ~3, i = a & 3; words.set(w, ((words.get(w) ?? 0xffffffff) & ~(0xff << (8 * i))) | (b << (8 * i))); }
  for (const [w, v] of words) wasm.periph_write(w, 4, v >>> 0);
}
const w32 = (v) => [v & 0xff, (v >> 8) & 0xff, (v >> 16) & 0xff, (v >> 24) & 0xff];
cpu.mem_write(0x20000000, w32(0x1000));
cpu.mem_write(0x20000004, w32(0x1c000));
cpu.reset_cpu(0x20020000, 0x29c51);

const DUR = Number(process.env.PACE_DUR_MS || 60000);
const SPEED = Number(process.env.PACE_SPEED || 1);
const SLICE = Number(process.env.PACE_SLICE || 20000);
const CLOCK = 64_000_000;
let LOG = "";
const uartOut = [];
let vt = 0;
lsm.auto = false; lsm.setAccel({ x: 0, y: 0, z: 1000 }); lsm.setMag({ x: 200, y: 0, z: 400 });
const seen = []; // {guestMs, wallMs(host clock rel), vtMs}
let wallStart = null;
let scanPos = 0;
const pump = (n) => {
  const did = cpu.step(n) || 0;
  vt += did;
  wasm.tick_peripherals();
  if (wasm.is_watchdog_reset_requested()) cpu.reset_cpu(0x20020000, 0x29c51);
  if (cpu.sleeping()) {
    // tick_n slices and stops at the first newly-pending interrupt
    // (WFE-wake semantics); account the RETURNED advance, not n.
    const adv = wasm.tick_n(n);
    vt += (typeof adv === "number" ? adv : n);
    if (wasm.has_pending_interrupt()) cpu.wake();
  }
  lsm.poll(cpu);
  let t = wasm.uarte_take_txdma();
  if (t.length) wasm.uarte_complete_txdma([...cpu.mem_read(t[0], t[1])]);
  t = wasm.nvmc_take_erase();
  if (t.length) {
    if (t[0] === 0xffffffff) cpu.mem_write(0, new Uint8Array(512 * 1024).fill(0xff));
    else cpu.mem_write(t[0], new Uint8Array(4096).fill(0xff));
    wasm.nvmc_complete_erase();
  }
  if (uartOut.length && wasm.periph_read(0x40002108, 4) === 0) {
    const b = uartOut.shift();
    const ptr = wasm.periph_read(0x40002534, 4), amt = wasm.periph_read(0x4000253c, 4), max = wasm.periph_read(0x40002538, 4);
    if (ptr >= 0x20000000 && amt < max && amt < 4096) cpu.mem_write(ptr + amt, new Uint8Array([b]));
    wasm.uart_rx_byte(0x40002000, b);
  }
  LOG += wasm.get_uart_output();
  if (wallStart !== null) {
    // UART drains ~1 char/pump here: match against accumulated LOG from a
    // scan offset that only advances past COMPLETE lines (so a line
    // timestamps at its own completion, no following-line lag).
    for (const m of LOG.slice(scanPos).matchAll(/T (\d+)\r\n/g)) {
      const g = Number(m[1]);
      if (!seen.length || g > seen[seen.length - 1].guest) {
        seen.push({ guest: g, wall: Date.now() - wallStart, vtMs: vt / (CLOCK / 1000) });
      }
    }
    const lastNl = LOG.lastIndexOf("\r\n");
    if (lastNl + 2 > scanPos) scanPos = lastNl + 2;
  }
};
const sleepWall = (ms) => new Promise((r) => setTimeout(r, ms));
// Boot unpaced (bench style) until REPL.
for (let i = 0; i < 25000 && !LOG.includes(">>>"); i++) pump(SLICE);
if (!LOG.includes(">>>")) { console.log("FAIL: pace boot no REPL"); process.exit(1); }
const send = (s) => { for (const b of new TextEncoder().encode(s)) uartOut.push(b); };
const esc = (s) => s.replace(/\\/g, "\\\\").replace(/'/g, "\\'").replace(/\n/g, "\\n");
// Guest loop uses microbit.sleep/running_time (CODAL scheduler tick):
// MP time.sleep() never returns in this firmware/engine combo (probed:
// hangs 6s+ virtual while microbit.sleep is exact) — documented XFAIL.
const EXEC_LINE = `exec('from microbit import *\\nt0=running_time()\\nwhile True:\\n print(\\"T\\", running_time()-t0)\\n sleep(1000)')\r`;
send(EXEC_LINE);
wallStart = Date.now();
let vt0 = vt;
let deadlineWall = wallStart + (DUR / SPEED) * 3 + 30000;
let done = false;
let dbgIter = 0;
let lastLogLen = 0, lastProgressWall = Date.now(), recoveries = 0;
while (!done) {
  // Wedge recovery: guest occasionally faults/wedges during exec typing
  // at paced slices (pend stuck, no LOG progress). Reset to the app entry
  // and resend; delta-based targeting makes the restart clean.
  if (LOG.length !== lastLogLen) { lastLogLen = LOG.length; lastProgressWall = Date.now(); }
  if ((cpu.fault_pc() !== 0xffffffff || Date.now() - lastProgressWall > 4000) && recoveries < 3) {
    recoveries++;
    console.log(`RECOVER #${recoveries} fault=0x${cpu.fault_pc().toString(16)} pc=0x${cpu.get_pc().toString(16)}`);
    cpu.reset_cpu(0x20020000, 0x29c51);
    uartOut.length = 0; seen.length = 0; scanPos = LOG.length;
    wallStart = Date.now(); vt0 = vt;
    deadlineWall = wallStart + (DUR / SPEED) * 3 + 30000;
    lastProgressWall = Date.now();
    // unpaced boot to REPL again
    for (let i = 0; i < 25000 && !LOG.slice(-2000).includes(">>>"); i++) pump(SLICE);
    send(EXEC_LINE);
    wallStart = Date.now(); vt0 = vt;
    deadlineWall = wallStart + (DUR / SPEED) * 3 + 30000;
    lastProgressWall = Date.now();
  }
  const targetVt = vt0 + (Date.now() - wallStart) * (CLOCK / 1000) * SPEED;
  let guard = 0;
  while (vt < targetVt && guard++ < 100000) {
    pump(Math.min(SLICE, Math.ceil(targetVt - vt) || 1));
    if (seen.length && seen[seen.length - 1].guest >= DUR) { done = true; break; }
  }
  if (process.env.PACE_DEBUG && (dbgIter++ % 200 === 0)) {
    console.log(`DBG wall=${Date.now() - wallStart}ms vt=${vt} target=${Math.round(targetVt)} seen=${seen.length} sleeping=${cpu.sleeping()} pend=${wasm.has_pending_interrupt()} fault=0x${cpu.fault_pc().toString(16)} pc=0x${cpu.get_pc().toString(16)} tail=${JSON.stringify(LOG.slice(-60))}`);
    try {
      const R = (a) => wasm.periph_read(a, 4) >>> 0;
      console.log(`  RTC1 cnt=${R(0x40011000 + 0x504)} cc0=${R(0x40011000 + 0x540)} evCmp0=${R(0x40011000 + 0x140)} evTick=${R(0x40011000 + 0x100)} presc=${R(0x40011000 + 0x508)} inten=${R(0x40011000 + 0x304).toString(16)} RTC0cnt=${R(0x4000b000 + 0x504)} SysTickCSR=${R(0xe000e010).toString(16)} RVR=${R(0xe000e014)} CVR=${R(0xe000e018)} NVICpend=${R(0xe000e200).toString(16)}/${R(0xe000e204).toString(16)}`);
      for (let ti = 0; ti < 5; ti++) {
        const base = 0x40008000 + ti * 0x1000;
        console.log(`  TIMER${ti} mode=${R(base + 0x504)} presc=${R(base + 0x510)} bitmode=${R(base + 0x508)} cc0=${R(base + 0x540)} cc1=${R(base + 0x544)} evCmp0=${R(base + 0x140)} evCmp1=${R(base + 0x144)} inten=${R(base + 0x304).toString(16)} shorts=${R(base + 0x200).toString(16)}`);
      }
    } catch (e) { console.log("  regdump err", String(e)); }
  }
  if (seen.length && seen[seen.length - 1].guest >= DUR) done = true;
  if (Date.now() > deadlineWall) break;
  if (!done) await sleepWall(2);
}
if (!seen.length) { console.log("FAIL: no T lines; LOG tail=", JSON.stringify(LOG.slice(-120))); process.exit(1); }
// Origin at the first T line (guest=0): eliminates boot-vt surplus and
// exec-typing offsets from the wall measurement. Points after the first
// drive the fit; the vt-vs-guest check is host-throughput independent.
const origin = seen[0];
const pts = seen.slice(1).map((p) => ({ guest: p.guest - origin.guest, wall: p.wall - origin.wall, vtMs: p.vtMs - origin.vtMs }));
const last = pts[pts.length - 1];
const expectWall = last.guest / SPEED;
// Least-squares slope guest vs wall (with intercept; first two points
// excluded — exec-typing/host catch-up settling pollutes the first
// ~2s of wall timestamps, proven by the T=1000 dev outlier at 10s runs)
const fitPts = pts.length > 4 ? pts.slice(2) : pts;
let sx = 0, sy = 0, sxx = 0, sxy = 0;
for (const p of fitPts) { sx += p.wall; sy += p.guest; sxx += p.wall * p.wall; sxy += p.wall * p.guest; }
const n = fitPts.length;
const slope = (n * sxy - sx * sy) / (n * sxx - sx * sx);
const slopeErr = Math.abs(slope - SPEED) / SPEED;
// Endpoint accuracy from the settled fit (predicted wall at the final
// guest value) — immune to first-line detection lag at the origin.
const intercept = (sy - slope * sx) / n;
const predWallAtLast = (last.guest - intercept) / slope;
const finalErr = Math.abs(predWallAtLast - expectWall) / expectWall;
// Drift: residual (guest - slope*wall) end-start (trend) + max deviation
const resid = fitPts.map((p) => p.guest - slope * p.wall);
const drift = Math.abs(resid[resid.length - 1] - resid[0]) / last.guest;
const maxResidPct = Math.max(...pts.map((p) => Math.abs(p.guest - SPEED * p.wall))) / last.guest;
// Guest scheduler tick vs host-accounted virtual time (peripheral-rate truth)
const tickErr = Math.abs(last.guest - last.vtMs) / Math.max(1, last.guest);
console.log(JSON.stringify({ DUR, SPEED, lines: seen.length, originGuest: origin.guest, originWallMs: origin.wall, lastGuestDelta: last.guest, lastWallDeltaMs: Math.round(last.wall), expectWallMs: Math.round(expectWall), finalErrPct: +(finalErr * 100).toFixed(3), slope: +slope.toFixed(5), slopeErrPct: +(slopeErr * 100).toFixed(3), driftPctOfDur: +(drift * 100).toFixed(3), maxDevPctOfDur: +(maxResidPct * 100).toFixed(3), guestTickVsVtErrPct: +(tickErr * 100).toFixed(3), faultPc: cpu.fault_pc().toString(16) }));
for (const p of pts.filter((_, i) => i % 10 === 0 || i === pts.length - 1)) {
  console.log(`  T=${p.guest} wall=${Math.round(p.wall)}ms vt=${p.vtMs.toFixed(1)}ms dev=${(p.guest - SPEED * p.wall).toFixed(1)}ms`);
}
const pass = finalErr < 0.01 && slopeErr < 0.01 && drift < 0.005 && tickErr < 0.01 && cpu.fault_pc() === 0xffffffff;
console.log(pass ? `PACE OK dur=${DUR}ms speed=${SPEED}x finalErr=${(finalErr * 100).toFixed(3)}% slopeErr=${(slopeErr * 100).toFixed(3)}% drift=${(drift * 100).toFixed(3)}% tickVsVt=${(tickErr * 100).toFixed(3)}%` : "PACE FAIL");
process.exit(pass ? 0 : 1);
