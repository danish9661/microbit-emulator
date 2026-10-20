# HANDOVER — micro:bit v2.2 (nRF52833) emulator → next agent

> **This file replaces the old P111/203-test handover.** The previous
> content was stale (it pointed at "start A1", a 203-test suite, and an
> un-pushed HEAD) and has been removed deliberately: everything below is
> current as of **2026-10-20**. `agent.md` (live) and `STATUS.md` /
> `plan.md` remain the detailed history; this file is the entry point.

## 0. Snapshot (trust this over memory)

- **HEAD**: `4a46800` "P164 OpenHW runner gear: PWM readback + injection
  recipes + fixtures + frozen bundle" — pushed to `origin/master`
  (`ec11572..4a46800`). Branch `master`, tree **clean** (only
  `.probe-tmp/` untracked, never commit it).
- **Gates green on this exact tree**:
  - `cargo test -- --test-threads=1` → **277 passed** (parallel default
    is NOT a gate; use `--test-threads=1`).
  - `npm run test:wasm --prefix demo` → **exit 0, 143 `ok:` lines**.
  - Live BLE E2E over the air bridge → 42/42 (`npm run test:live`).
  - Browser (`tools/browser_verify_16.py`) → 16/16, zero page errors.
  - `demo/pkg/nrf52833_periph_wasm_bg.wasm` sha256
    `b448542935b962475146a3bd348d58c0dfecdc88f9ad4b3df58e34a4053e8557`
    (rebuilds are bit-identical — see §6).
- **Bundle version**: crate `nrf52833-periph-wasm` = `demo/pkg` = **0.2.0**.
  npm shell package `microbit-emu` is versioned by the release workflow
  (published so far: **1.0.1**, which is broken — see §5 item 1).
- **Export surface**: 182 `#[wasm_bindgen]` free functions + 32
  `WasmCpu` methods (all present in `demo/pkg/nrf52833_periph_wasm.d.ts`;
  a script check for "Rust export missing from .d.ts" returns NONE).

## 1. What this repo is

A **WASM emulator of the BBC micro:bit v2 / v2.2** (Nordic **nRF52833**,
Cortex-M4F) that runs *real firmware*: bare-metal ARM, MakeCode builds,
and MicroPython. Rust core (`nrf52833-periph-wasm/`) compiled to
`demo/pkg/`, plus a browser bench (`demo/index.html`) with virtual
sensors/displays/BLE air, and an npm package.

Scope lock (AGENTS.md, non-negotiable): **nRF52833 only**; never edit
`src/cpu/` for board issues; one peripheral per commit; `cargo test`
green before every claim; one clock (`INSTRUCTION_COUNT` + `tick()` +
`tick_n`).

## 2. Where the last three phases landed (P162–P164)

**P162/P163 — npm packaging (slim, library-only).** `microbit-emu`
now ships 15 files / 1.1 MB: `emulator.js` (ESM entry: `bootEmulator`,
`parseHex`, `step/lit/fault`), `emulator.d.ts`, `pkg/`, `parts/lsm303.js`
+ `parts/kl27.js` (the entry's only runtime deps), the MicroPython hex,
`LICENSE` (MIT, was declared but missing), `README.md`, `API.md`,
`CHANGELOG.md`. Conventions copied from avr8js/rp2040js (lib-only
tarballs, user supplies firmware). Repo = the home of everything else
(presets, demo site, examples, Rust source).

**P161 — radio.receive() RX leg.** `radio_nrf.rs` no longer clears
`CRCSTATUS` when `EVENTS_END` is cleared (per-packet latch on silicon);
the MPY handler clears END first and reads CRCSTATUS after, so it had
always seen 0. Bench/test pumps now inject whitened + CRC-valid air.
Proof: `send('ping')` → `receive()` returns `ping`.

**P164 — OpenHW generic-runner gear (the last objective, all 4 items
delivered):**

| Item | Where | Proof |
|---|---|---|
| PWM readback | `pwm_nrf.rs` (`freq_hz`/`duty_bp`/`observe_seq_word`) + `lib.rs` exports `pwm_get_freq_hz` / `pwm_get_duty` / `pwm_observe_seq_word` | 3 unit tests (277 green) + node proof vs the P110 firmware: TOP=1000/PSC=0/Up → 16000 Hz, `PER:OK`; duty e2e through the shipped bundle (250→2500 bp, clamp, polarity) |
| I2C master-read recipe | `demo/API.md` "Master-read recipe" | executed before documenting: pointer-write → `twim_complete_txdma` → SHORTS chains STARTRX → `twim_take_rxdma` → **`mem_write` the answer** → `twim_complete_rxdma`; `oled_nrf.bin` served its 9-byte init stream and read `0xA5` back out of guest RAM |
| SAADC inject recipe | `demo/API.md` "SAADC injection" | `saadc_take_result` → `mem_write` LE samples → `saadc_complete_result`; injecting `[0xFF,0x03]` lands `0x03FF` in guest RESULT RAM, firmware prints `ADC:OK` |
| 4 fixed firmwares | `blinky/hello_nrf.s`, `blinky/oled_nrf.s` (new); `blinky_nrf.bin`, `spim23_nrf.bin` (existing) → `demo/firmware/` | all 4 proven in one node run: `HELLO`, `OLED:OK` (+init bytes + served byte), P0.21 toggles + `BOOT`/`BLINK`, SPIM2 TX `[01 02 03 04]` + `S2TX:OK`/`S3RX:OK` |
| Frozen bundle | `demo/CHANGELOG.md` (tap surface), `demo/README.md` (pinned toolchain), crate+pkg 0.2.0 | rebuilds bit-identical 3 ways; every export name in the changelog grep-verified |

## 3. Repo map (open these first)

```
nrf52833-periph-wasm/src/
  lib.rs              1536+ lines, 182 wasm exports (grep "pub fn")
  system.rs           WasmSystem, process-global state, reset_globals, locks
  cpu/{mod,mem,regs,thumb,tests}.rs   the CPU (AGENTS.md: do not edit for board issues)
  peripherals/*.rs    40 peripheral models (pwm_nrf.rs, twim_nrf.rs, saadc_nrf.rs, radio_nrf.rs, ...)
  ext_devices/{i2c_tap,spi_tap}.rs     host-tap protocol shims
  sd_ble.rs, sd_evt.rs, smp_crypto.rs  SoftDevice SVC faces
demo/
  index.html          bench UI (loader + matrix + serial + BLE panel) - pumpDma() is the reference pump
  pkg/                FROZEN bundle (glue + .d.ts + .wasm), committed, version 0.2.0
  emulator.js         npm ESM entry (bootEmulator/parseHex/step/lit/fault)
  parts/              virtual parts: lsm303.js, kl27.js, ssd1306.js, spidisplay.js,
                      ble_air.js, crypto.js, pins.js, mocks.js
  parts/ble_lang/     language proofs: run_mpy_*.mjs, run_js_face.mjs, run_mc_matrix.mjs,
                      arrow_{js,ts}_example, ts_lang_face.mts
  firmware/           vendored images: 11 mbcodal-*.hex, micropython-microbit-v2.1.2.hex,
                      hello/oled/blinky/spim23 .bin fixtures, BLE face .bin
  API.md              FROZEN v1 JS API contract (additive only!) - now also has the
                      master-read + SAADC recipes + fixed-firmware table
  CHANGELOG.md        bundle changelog (tap surface, pinned toolchain)
  parts/ble_lang/run_mpy_radio.mjs   TX+RX radio proof (whiten/CRC loopback)
blinky/               bare-metal firmware sources+binaries (hello_nrf, oled_nrf, blinky_nrf,
                      spim23_nrf, dma_nrf, periph2_nrf, matrix_nrf, sensors_nrf, ble_fw/*)
mc/                   MakeCode project (gitignored; `pxt build` -> mbcodal-*.hex)
tools/                ble_air_bridge.py (JSON-over-WebSocket air), browser_verify_16.py
docs/                 README.md (toolchain flags), COVERAGE.md, cpu_bug.md, itblock.s
STATUS.md             truth: coverage, LEFT list, verify block
plan.md               append-only build log (P1..P164)
agent.md              live handover banner (update every turn)
```

## 4. Gates (run in this order; stop on red)

```bash
# Rust (the gate; single-threaded)
cargo test --manifest-path nrf52833-periph-wasm/Cargo.toml -- --test-threads=1 2>&1 | tail -n 2
#   -> ok. 277 passed

# JS/TS suite (needs the handshake pkg built after Rust changes)
npm run build:handshake --prefix demo
npm run test:wasm --prefix demo            # -> exit 0, 143 "ok:" lines

# Live BLE E2E (air bridge)
python3 tools/ble_air_bridge.py --port 18771 & sleep 12
npm run test:live --prefix demo            # -> 42 ok, 0 FAIL
kill %1

# Browser
python3 -m http.server 8080 --directory demo & sleep 3
python3 tools/browser_verify_16.py         # -> 16/16 probes, zero page errors

# Rebuild the frozen bundle after ANY Rust change
npm run build:wasm --prefix demo           # writes demo/pkg/ (committed by policy)
```

## 5. Open items, in priority order

1. **npm publish is the only thing blocking a real release.** Published
   `microbit-emu@1.0.1` is **broken**: wasm-pack writes `pkg/.gitignore`
   containing `*`, and npm's hierarchical ignore-walk honours it, so the
   tarball shipped **without `pkg/`** (dead package). Fixed in-tree
   (the file is deleted; both build scripts `rm -f` it), but 1.0.1 is
   still live. Publishing 1.0.2+ needs a valid `NPM_TOKEN` secret or an
   interactive `npm login` — **user-only action**.
2. **Cut the release tag** (e.g. `v0.2.0`) so the vendored `demo/pkg`
   bytes match a tagged release (the downstream simulator vendors these
   exact bytes). Then re-dispatch "Publish to Registries" (Actions tab,
   manual trigger, version input).
3. `STATUS.md` §3 header still says "269 green" (`STATUS.md:70`) — it was
   not updated when the count went to 277. One-line doc fix, do it with
   any other doc touch.
4. `STATUS.md` §6 LEFT list is mostly CLOSED prose; the genuinely open
   simulator-side items are release/publish only. Re-read before
   starting new work; do not re-derive closed items.
5. Known faithful-emulation limitations (do NOT "fix" without a real
   bug report): MakeCode rotation/scroll fibers die in genuine firmware
   unwind faults (E-epilogue stale-pop, scroll queue-walk `ldrh
   [r5=0xAA500]`); South/West in-sequence rendering unreachable for that
   reason (per-direction renders are proven); BLE bond store / full SD
   event synthesis out of scope (`STATUS.md` §7).

## 6. Traps that already cost time (read before touching)

- **`pkg/.gitignore` is a landmine**: wasm-pack regenerates it (`*`) on
  every build and npm honours it → the engine vanishes from the tarball.
  The build scripts `rm -f` it; never re-add it, and never ship a tarball
  without checking `npm pack --dry-run` lists `pkg/` (5 files).
- **The DMA contract**: the host moves bytes, the model never touches
  guest RAM. Pattern is always `take_*` → `cpu.mem_read/mem_write` →
  `complete_*`. `i2c_push_rx` / `spi_push_miso` feed the **polling** path
  only; the DMA RX path is served exclusively by `mem_write` between take
  and complete. Pre-filling the push queue and then running take/complete
  strands the bytes.
- **`get_next_pending_interrupt()` is destructive** (consumes + sets
  ACTIVE); `fault_pc()` misses faults entered inside HardFaults (check
  `IPSR == 3` instead).
- **`matrix_state()` returns a TypedArray** — wrap with `Array.from`
  before `.filter`.
- **Virtual wall clock**: Node harnesses must override `Date.now()`
  (`floor(t/64000)`) or real-time P0.25 pulses cause phase flakes.
  `reset_state()` before `init()`; `take_rx` returns an array-like
  (handle number/Array/TypedArray).
- **Mid-spin pump is load-bearing**: firmware spins on events, so the
  driver must pump every ~500-instr slice, not once at the end.
- **`evt_buf[0]` is the u16 id LOW byte**; reset `evt_len` before each
  `evt_get`.
- **No Arduino core for micro:bit** — that is exactly why the 4 fixed
  firmwares exist; there is no way to compile "micro:bit code" here.
  Use the xpack GCC directly (recipe below) or `pxt build` for MakeCode.
- **xpack firmware recipe** (bit-identical rebuilds expected; the
  `RWX LOAD segment` ld warning is harmless):
  ```bash
  TC="$HOME/.arduino15/packages/STMicroelectronics/tools/xpack-arm-none-eabi-gcc/14.2.1-1.1/bin/arm-none-eabi-"
  ${TC}as -march=armv7e-m -o /tmp/x.o blinky/<name>_nrf.s
  ${TC}ld -T blinky/link_nrf.ld -o /tmp/x.elf /tmp/x.o
  ${TC}objcopy -O binary /tmp/x.elf blinky/<name>_nrf.bin
  ```
- **Toolchain pins** (bundle reproducibility): wasm-pack 0.14.0,
  `wasm-bindgen = "=0.2.126"` (exact pin in `Cargo.toml`), binaryen
  `version_132` wasm-opt (CI), node ≥ 22.6.0. A first rebuild can differ
  if wasm-pack installs a different wasm-bindgen mid-build — after the
  exact pin, rebuilds are bit-identical (verified: no-op, post-pin, and
  forced full-LTO recompile).
- **Never commit** `.probe-tmp/`, `tools/__pycache__/`,
  `demo/parts/pkg-test-handshake/` (gitignored build output), `mc/`
  (gitignored project), or ad-hoc probes in `/tmp`. Revert native probe
  edits (`git checkout --`) before committing; the Rust suite must stay
  file-free.
- **AGENTS.md scope lock**: never touch `src/cpu/` for board issues; one
  peripheral per commit; no second clock; no "limitations" hand-waving —
  model a minimal stub and log a TODO instead.

## 7. Docs to update per change (additive; never rewrite history)

- `plan.md` — append `## 165. P165 ...` style notes (numbered, with
  NEXT lines and the reverted-probe discipline).
- `STATUS.md` — counts (§3 header says 269, should be 277), §5 verdicts,
  §8 verify block.
- `demo/API.md` — **frozen v1**: additive only; every new export gets a
  tag + take/complete + a worked snippet (P164 set the precedent).
- `demo/CHANGELOG.md` — bundle changelog: bump the version, list the new
  tap surface, keep the pinned toolchain line.
- `demo/doc.html`, `demo/about.html`, `docs/COVERAGE.md` — matrices,
  counts, scope.
- `agent.md` — the live banner: update HEAD, tree state, gates, and the
  current phase **every working turn**.

## 8. Commit / release rules

- Small diffs, one peripheral (or one coherent gear item) per commit.
- `cargo test` green (277, single-threaded) before every commit claim.
- Push only when the user asks; the user has been asking per phase.
- Release = tag + "Publish to Registries" workflow dispatch (manual
  trigger, version input, `NPM_TOKEN` secret) — the user triggers it.

## 9. Quickstart (first 15 minutes)

```bash
git status -sb && git log --oneline -3      # expect 4a46800, clean vs origin/master
cargo test --manifest-path nrf52833-periph-wasm/Cargo.toml -- --test-threads=1 2>&1 | tail -n 2
npm run build:handshake --prefix demo && npm run test:wasm --prefix demo 2>&1 | tail -n 2
npm pack --dry-run --prefix demo 2>&1 | grep -E "pkg/|total files"   # expect 5 pkg files, 15 total
sha256sum demo/pkg/nrf52833_periph_wasm_bg.wasm   # expect b4485429...
```

If the gates are green, the tree is clean, and the tag/npm items in §5
are done, the project is **complete for its stated scope**; pick new work
from `STATUS.md` §6/§7 or from the user's next request, and keep the
evidence-first discipline (reproduce → root-cause → minimal fix → prove
with an executed test, not an intent).

(End of handover. Update this file when the state moves.)
