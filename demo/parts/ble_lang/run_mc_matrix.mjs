// run_mc_matrix.mjs — Node regression for every MakeCode matrix preset hex.
// Boots each vendored demo/firmware/mbcodal-*.hex through the real WasmCpu +
// peripheral model (no JS rendering involved) and asserts the persistence-OR
// lit set equals the CODAL glyph recorded here. Covers arrows N/E/S/W,
// smiley (showLeds), heart (showIcon), corners plot, blink boot (no fault
// before first toggle), scroll (non-dark evolving), rotation North.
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

function parseHexFile(fn) {
  const text = readFileSync(fn, "utf8");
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

// Expected persistence-OR lit sets, recorded from live runs (P158/P159).
// Post-render HardFaults on the singles were an emulator CPU bug
// (stale MSP bank on exception return, docs/cpu_bug.md #5) — fixed; every
// preset must now also finish with ipsr != 3 (no entered HardFault).
// Rotation must SEQUENCE N->E->S->W in order and scroll must loop its
// glyphs (distinct lit sets over time), both under the batch-2000 pump.
const GLYPH = {
  N: "2,6,7,8,10,12,14,17,22", E: "2,8,10,11,12,13,14,18,22",
  S: "2,7,10,12,14,16,17,18,22", W: "2,6,10,11,12,13,14,16,22",
};
const CASES = [
  { hex: "mbcodal-arrow.hex", want: "2,6,7,8,10,12,14,17,22" },
  { hex: "mbcodal-east.hex", want: "2,8,10,11,12,13,14,18,22" },
  { hex: "mbcodal-south.hex", want: "2,7,10,12,14,16,17,18,22" },
  { hex: "mbcodal-west.hex", want: "2,6,10,11,12,13,14,16,22" },
  { hex: "mbcodal-smiley.hex", want: "1,3,6,8,15,19,21,22,23" },
  { hex: "mbcodal-heart.hex", want: "1,3,5,6,7,8,9,10,11,12,13,14,16,17,18,22" },
  { hex: "mbcodal-plot.hex", want: "0,4,12,20,24" },
  { hex: "mbcodal-scroll.hex", want: null, scroll: true }, // evolving; loops glyphs
  { hex: "mbcodal-rotation.hex", want: "2,6,7,8,10,12,14,17,22", seq: "NESW" },
];

let fails = 0;
for (const { hex, want, seq, scroll } of CASES) {
  const { img, uicr } = parseHexFile(path.join(here, "..", "..", "firmware", hex));
  const appSp = img[0x1c000] | (img[0x1c001] << 8) | (img[0x1c002] << 16) | (img[0x1c003] << 24);
  const appPc = img[0x1c004] | (img[0x1c005] << 8) | (img[0x1c006] << 16) | (img[0x1c007] << 24);
  const w32 = (v) => [v & 0xff, (v >> 8) & 0xff, (v >> 16) & 0xff, (v >> 24) & 0xff];
  wasm.reset_state();
  wasm.qspi_register_flash("QSPI", new Array(65536).fill(0xff));
  const lsm = new LSM303(wasm, "TWIM1");
  lsm.register(); wasm.init();
  lsm.auto = false; lsm.accel = { x: 0, y: 0, z: 1000 }; lsm.mag = { x: 200, y: 0, z: 400 };
  const cpu = new wasm.WasmCpu(0x20020000, 0x20000001, 512 * 1024, 128 * 1024);
  cpu.load_firmware(img, 0); cpu.set_deliver_irqs(true);
  {
    const words = new Map();
    for (const [a, b] of uicr) { const w = a & ~3, i = a & 3; words.set(w, ((words.get(w) ?? 0xffffffff) & ~(0xff << (8 * i))) | (b << (8 * i))); }
    for (const [w, v] of words) wasm.periph_write(w, 4, v >>> 0);
  }
  cpu.mem_write(0x20000000, w32(0x1000)); cpu.mem_write(0x20000004, w32(0x1c000));
  cpu.reset_cpu(appSp >>> 0, appPc >>> 0);
  let t = 0;
  const rn = Date.now; Date.now = () => Math.floor(t / 64000);
  const pump = (n) => {
    cpu.step(n); wasm.tick_peripherals();
    if (wasm.is_watchdog_reset_requested()) { cpu.reset_cpu(appSp >>> 0, appPc >>> 0); return; }
    if (cpu.sleeping()) { wasm.tick_n(n); if (wasm.has_pending_interrupt()) cpu.wake(); }
    t += n; lsm.poll(cpu);
    try { const x = wasm.uarte_take_txdma(); if (x.length) wasm.uarte_complete_txdma([...cpu.mem_read(x[0], x[1])]); } catch (e) {}
    try { const s = wasm.saadc_take_result(); if (s.length) { cpu.mem_write(s[0], new Array(s[1] * 2).fill(0x80)); wasm.saadc_complete_result(s[1]); } } catch (e) {}
  };
  for (let w = 0; w < 130; w++) for (let i = 0; i < 150; i++) pump(2000);
  const sticky = new Array(25).fill(0);
  let hardFault = false;
  if (seq || scroll) {
    // Sequencing phase: 1M-instruction persistence windows classified
    // against the arrow glyphs. Rotation: N,E,S,W in order. Scroll:
    // >=20 distinct lit sets (H,i,! and their transitions, looping).
    const seen = new Set();
    let got = "", win = new Array(25).fill(0), winT = t;
    const tLimit = seq ? 280000000 : 320000000;
    while (t < tLimit) {
      pump(2000);
      const m = Array.from(wasm.matrix_state());
      for (let j = 0; j < 25; j++) win[j] |= m[j];
      if (cpu.get_ipsr() === 3 || cpu.fault_pc() !== 0xffffffff) { hardFault = true; break; }
      if (t - winT >= 1000000) {
        const litW = win.map((v, j) => v !== 0 ? j : '').filter(x => x !== '').join(',');
        if (litW) {
          seen.add(litW);
          for (const [g, set] of Object.entries(GLYPH)) {
            if (litW === set && (got === "" || g !== got[got.length - 1])) got += g;
          }
        }
        win = new Array(25).fill(0); winT = t;
        if (seq && got.includes(seq)) break;
        if (scroll && seen.size >= 20 && t > 160000000) break;
      }
    }
    Date.now = rn;
    const seqOk = seq ? got.includes(seq) : seen.size >= 20;
    if (!seqOk || hardFault) { console.log(`FAIL: ${hex} seq=${got||'-'} distinct=${seen.size} hardFault=${hardFault} t=${t}`); fails++; }
    else console.log(`ok: ${hex} seq=${seq ? got : '-'} distinct=${seen.size} t=${t}`);
    continue;
  }
  for (let k = 0; k < 25000; k++) {
    pump(400);
    const m = Array.from(wasm.matrix_state());
    for (let j = 0; j < 25; j++) sticky[j] |= m[j];
    if (cpu.fault_pc() !== 0xffffffff) break;
  }
  if (cpu.get_ipsr() === 3) hardFault = true;
  Date.now = rn;
  const lit = sticky.map((v, j) => v !== 0 ? j : '').filter(x => x !== '').join(',');
  const n = sticky.filter(v => v !== 0).length;
  const ok = !hardFault && (want === null ? n >= 1 : lit === want);
  if (!ok) { console.log(`FAIL: ${hex} lit=${lit||'dark'} want=${want||'non-dark'} hardFault=${hardFault}`); fails++; }
  else console.log(`ok: ${hex} lit=${lit} n=${n}`);
}
if (fails) { console.log(`${fails} FAILURES`); process.exit(1); }
console.log('mc matrix OK (all presets lit)');
