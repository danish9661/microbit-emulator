// run_chain_boot.mjs — FULL-CHAIN boot proof: MBR -> bootloader -> SoftDevice
// (real binary in the hex) -> app, entered at the image's own reset vector
// (0x0) with NO MBR-param seeding and NO direct-app jump. Cases:
//   1. MicroPython hex: 105B banner + REPL print(1+2) -> 3, zero faults.
//   2. MakeCode arrow hex: North glyph lit, zero faults.
// Resets honor the entry vector like silicon (SYSRESETREQ -> MBR vector);
// the bench pump duties (NVMC erase apply, RADIO complete, RX drip) apply.
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const pkgDir = path.join(here, "..", "pkg-test-handshake");
const mod = await import(path.join(pkgDir, "nrf52833_periph_wasm.js"));
await mod.default({ module_or_path: readFileSync(path.join(pkgDir, "nrf52833_periph_wasm_bg.wasm")) });
const wasm = mod;
const { LSM303 } = await import("../lsm303.js");

function parseHex(text) {
  const img = new Uint8Array(512 * 1024).fill(0xff);
  const uicr = [];
  let base = 0;
  for (const line of text.split(/\r?\n/)) {
    if (!line.startsWith(":")) continue;
    const n = parseInt(line.slice(1, 3), 16);
    const addr = parseInt(line.slice(3, 7), 16);
    const type = parseInt(line.slice(7, 9), 16);
    if (type === 4) { base = parseInt(line.slice(9, 13), 16) << 16; continue; }
    if (type === 2) { base = parseInt(line.slice(9, 13), 16) << 4; continue; }
    if (type !== 0) continue;
    for (let i = 0; i < n; i++) {
      const a = base + addr + i;
      const b = parseInt(line.slice(9 + i * 2, 11 + i * 2), 16);
      if (a >= 0x10001000 && a < 0x10002000) uicr.push([a, b]);
      else if (a < 512 * 1024) img[a] = b;
    }
  }
  return { img, uicr };
}
const u32 = (img, a) => (img[a] | (img[a + 1] << 8) | (img[a + 2] << 16) | (img[a + 3] << 24)) >>> 0;

function bootChain(hexFn) {
  const { img, uicr } = parseHex(readFileSync(hexFn, "utf8"));
  const sp0 = u32(img, 0), pc0 = u32(img, 4);
  wasm.reset_state();
  wasm.qspi_register_flash("QSPI", new Array(65536).fill(0xff));
  const lsm = new LSM303(wasm, "TWIM1");
  lsm.register();
  wasm.init();
  lsm.auto = false; lsm.accel = { x: 0, y: 0, z: 1000 }; lsm.mag = { x: 200, y: 0, z: 400 };
  const cpu = new wasm.WasmCpu(sp0, pc0 | 1, 512 * 1024, 128 * 1024);
  cpu.load_firmware(img, 0);
  cpu.set_deliver_irqs(true);
  {
    const words = new Map();
    for (const [a, b] of uicr) {
      const w = a & ~3, i = a & 3;
      words.set(w, ((words.get(w) ?? 0xffffffff) & ~(0xff << (8 * i))) | (b << (8 * i)));
    }
    for (const [w, v] of words) wasm.periph_write(w, 4, v >>> 0);
  }
  // NO MBR-param seeding: the chain (MBR -> BL -> SD -> app) sets it all up.
  cpu.reset_cpu(sp0 >>> 0, pc0 >>> 0);
  let LOG = "";
  const uartOut = [];
  let done = false;
  const pump = () => {
    cpu.step(20000);
    wasm.tick_peripherals();
    if (wasm.is_watchdog_reset_requested()) cpu.reset_cpu(sp0 >>> 0, pc0 >>> 0);
    if (cpu.sleeping()) {
      wasm.power_notify_sleep_enter(); wasm.wdt_set_sleeping(true);
      wasm.tick_n(20000);
      if (wasm.has_pending_interrupt()) { cpu.wake(); wasm.power_notify_sleep_exit(); wasm.wdt_set_sleeping(false); }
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
    try { t = wasm.radio_take_tx(); if (t.length) wasm.radio_complete_tx(); } catch (e) {}
    try { t = wasm.radio_take_rx(); if (t.length) { wasm.radio_inject_rx([]); wasm.radio_complete_rx(); } } catch (e) {}
    if (uartOut.length && wasm.periph_read(0x40002108, 4) === 0) {
      const b = uartOut.shift();
      const ptr = wasm.periph_read(0x40002534, 4), amt = wasm.periph_read(0x4000253c, 4),
        max = wasm.periph_read(0x40002538, 4);
      if (ptr >= 0x20000000 && amt < max && amt < 4096) cpu.mem_write(ptr + amt, new Uint8Array([b]));
      wasm.uart_rx_byte(0x40002000, b);
    }
    LOG += wasm.get_uart_output();
    return cpu.get_ipsr() !== 3 && cpu.fault_pc() === 0xffffffff;
  };
  return { cpu, uartOut, pump, log: () => LOG, ok: () => !done };
}

let fails = 0;
// Case 1: MicroPython over the full chain.
{
  const h = bootChain(path.join(here, "..", "..", "firmware", "micropython-microbit-v2.1.2.hex"));
  let fine = true;
  for (let i = 0; i < 25000 && !h.log().includes(">>>"); i++) if (!h.pump()) { fine = false; break; }
  const bannerOk = fine && h.log().includes("MicroPython v1.18") && h.log().includes(">>>");
  console.log(`${bannerOk ? "ok: " : "FAIL: "}chain-boot MPY banner (${h.log().length}B)`);
  if (!bannerOk) { console.log(JSON.stringify(h.log().slice(0, 160))); fails++; }
  else {
    for (const b of new TextEncoder().encode("print(1+2)\r")) h.uartOut.push(b);
    fine = true;
    for (let i = 0; i < 6000; i++) if (!h.pump()) { fine = false; break; }
    const replOk = fine && h.log().includes("print(1+2)") && /\r\n3\r\n>>> /.test(h.log());
    console.log(`${replOk ? "ok: " : "FAIL: "}chain-boot MPY REPL print(1+2)->3`);
    if (!replOk) { console.log(JSON.stringify(h.log().slice(-80))); fails++; }
  }
}
// Case 2: MakeCode arrow over the full chain (North glyph, no fault).
{
  const h = bootChain(path.join(here, "..", "..", "firmware", "mbcodal-arrow.hex"));
  const sticky = new Array(25).fill(0);
  let fine = true;
  for (let i = 0; i < 4000; i++) {
    if (!h.pump()) { fine = false; break; }
    const m = Array.from(wasm.matrix_state());
    for (let j = 0; j < 25; j++) sticky[j] |= m[j];
  }
  const lit = sticky.map((v, j) => v !== 0 ? j : '').filter(x => x !== '').join(',');
  const ok = fine && lit === "2,6,7,8,10,12,14,17,22";
  console.log(`${ok ? "ok: " : "FAIL: "}chain-boot MC arrow lit=${lit || "dark"}`);
  if (!ok) fails++;
}
if (fails) { console.log(`${fails} FAILURES`); process.exit(1); }
console.log("chain boot OK (MBR->BL->SD->app, MPY REPL + MC matrix, zero faults)");
