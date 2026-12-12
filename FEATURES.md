# What microbit-emu Emulates

This page lists what works on each micro:bit board and what is not emulated yet. To build and run the emulator, see [README.md](README.md) (`wasm-pack build nrf52833-periph-wasm --target web --out-dir demo/pkg`, then `npm run test:wasm --prefix demo`).

## Support matrix

<!-- chip-matrix:begin -->
✅ works &nbsp;·&nbsp; ⏳ on the chip, not emulated yet &nbsp;·&nbsp; — not on this chip

| | micro:bit V1 (nRF51822) | micro:bit V2 (nRF52833) |
|---|:---:|:---:|
| CPU | — | ✅ Cortex-M4F @ 64 MHz |
| **Board hardware** | | |
| 5×5 LED matrix | — | ✅ |
| Buttons A/B | — | ✅ |
| Touch logo | — | ✅ pin level (capacitive sensing ⏳) |
| Accelerometer (LSM303AGR) | — | ✅ values, tilt, freefall, shake |
| Gyroscope | — | — (no gyro fitted) |
| Compass (LSM303AGR mag) | — | ✅ data path + `heading()` calibration (dwell-drive audit cell) |
| Temperature (die) | — | ✅ |
| Light sensor (matrix pins) | — | ⏳ API returns, accuracy unproven |
| Speaker / music tones | — | ✅ tones · ⏳ `wait=True` completion |
| Microphone (PDM) | — | ✅ |
| Edge connector GPIO | — | ✅ |
| ADC (SAADC) | — | ✅ incl. channel switching |
| PWM | — | ✅ duty/frequency readback |
| I2C (internal + edge) | — | ✅ |
| SPI | — | ✅ |
| UART (console) | — | ✅ |
| **Wireless** | | |
| Radio (802.15.4-class, bare-metal) | — | ✅ TX/RX loopback |
| Bluetooth LE (S132 SVC face) | — | ✅ GAP/GATT, pairing, virtual air + Bumble bridge |
| NFC | — | ✅ pin-route model |
| **Clocks and power** | | |
| RTC / TIMER / SysTick / DWT timing | — | ✅ pace-gated (see below) |
| Sleep / WFI + fast-forward | — | ✅ |
| Watchdog | — | ✅ |
| USB device | — | ✅ model (CP on V2 uses KL27 for USB; nRF USBD not enabled by CP firmware) |

<!-- chip-matrix:end -->

- This engine targets **micro:bit V2 / V2.2 (nRF52833, Cortex-M4F) only**. V1 (nRF51822) is out of scope: different SoC, no speaker/microphone, different SoftDevice.
- Every ✅ below names the test that proves it. No ✅ without evidence.

## Chips

| Board | SoC | Notes |
|------|-----|-------|
| micro:bit V2 | nRF52833 (Cortex-M4F, 64 MHz, 512 KB flash, 128 KB RAM) | LSM303AGR accel+mag on internal I2C, KL27 interface MCU, 64 Mbit QSPI flash, speaker, microphone, touch logo. This emulator runs real V2 firmware images (MicroPython, MakeCode/CODAL, CircuitPython app, bare-metal GCC proofs) at flash `0x0`. |
| micro:bit V1 | nRF51822 (Cortex-M0+) | Not targeted by this engine. |

Every firmware start mimics silicon boot: MBR → SoftDevice (when present in the image) → application vector table, with UICR words installed. Stock images boot via the direct-app recipe used by the bench (`demo/index.html`): MBR parameters at `0x20000000`, reset to the app table at `0x1C000` (MicroPython/MakeCode) or `0x27000` (CircuitPython).

## CPU and clocks

- **CPU**: Cortex-M4F with FPU, MPU, NVIC, SysTick and DWT cycle counter. One instruction-count clock (`INSTRUCTION_COUNT`); virtual time = count / 64 MHz. No second clock anywhere (peripheral models derive from the same count).
- **Timing accuracy (pace gate)**: RTC runs at the exact rational rate (1 LF tick = 15625/8 core ticks); TIMER prescaler remainders carry; the SysTick IRQ preserves sub-period remainders. Standalone Node harness (`demo/parts/ble_lang/run_pace.mjs`, wall-paced host budgets): **60 s at 1× — slope error 0.001–0.086%, final error 0.009–0.425%; 60 s at 2× — slope error 0.002–0.042%, final error 0.03–0.172%** (two clean-load measurement runs, guest `running_time()` vs wall; guest-tick vs instruction-count agreement 0.002–0.006%). Gate: <1% at both speeds over 60 s — **PASS**. At 10 s the same method gives slope errors ≤0.33% (endpoint error dominated by a ~200 ms start transient under load).
- **Sleep**: WFI stops the core; hosts fast-forward with `tick_n` (owner bench pump). `sleep()`/`pause()` timing is instruction-counted, so stepping fewer instructions runs the board slower, never wrong.

## LED matrix display

- 5×5 charlieplex matrix via GPIO rows/columns; `matrix_state()` returns the 25-pixel row-major state (lit ⇔ row OUT=0 ∧ col OUT=1, both DIR=output).
- Proved by: `run_mc_matrix.mjs` (9 MakeCode/CODAL preset hexes — arrows N/E/S/W, smiley, heart, plot, scroll, rotation — persistence-OR lit sets match), `gpio_js_example.mjs` / `gpio_ts_example.mts` (MATRIX:OK + pin-level render == `matrix_state()`), MicroPython audit display cells (`run_mpy_audit.mjs`: show HEART, clear, set_pixel).

## Buttons and touch logo

- Buttons A/B are P0.14/P0.23 with pull-ups (idle high, press = low). MicroPython `button_a.is_pressed()` cells pass in the audit (idle/press A/press B).
- Touch logo is P1.04 as a GPIO input. Capacitive sensing itself (charge-time measurement) is not modelled: ⏳.

## Accelerometer

- LSM303AGR over TWIM1 EASYDMA (host part `demo/parts/lsm303.js`): WHO_AM_I, STATUS, CTRL echo, OUT registers. Host sets values with `setAccel({x,y,z})` in milli-g; registers carry raw counts (mg ÷ 0.0625, CODAL's empirical raw/16 conversion) — returning mg as counts previously made a flat board read ~61 mg (spurious freefall).
- DRDY (P0.25) is per-sample like silicon: asserted at the ODR parsed from CTRL_REG1_A, cleared when the guest reads accel OUT data. (Window pulsing previously let the guest re-read one sample ~1000× per window, starving CODAL's gesture timers.)
- Proved by audit cells: `get_x/y/z` track host sets (guest Y is board-remap-flipped), tilt `right`, `freefall`, and `shake` (zero-crossing detector: >400 mg crossings, threshold 4, decay after 10 samples — driven at ~100 ms segments at 50 Hz ODR).
- FIFO/sample-rate: single-sample DRDY model at the programmed ODR; no hardware FIFO behaviour beyond data-ready. ⏳ FIFO overrun semantics not modelled.

## Compass

- Magnetometer data path works (registers, raw samples). `compass.heading()` enters the CODAL calibration game (`MicroBitCompassCalibrator`). **Calibration completes** under a dwell drive (2026-12-12, audit gating cell): disassembly shows the calibrator buckets accel `getX/getY` at ±200/±680 mg and exits only after the tilt cursor visits **all 25** display cells (`r7>24`) — a planar constant-tilt rotation reaches only the 16 ring cells and can never finish (the old probe's flaw, not delivery: 34 mag reads at entry after the both-read DRDY fix, then zero further reads while accel flowed). Dwell-driving all 25 bucket centres with a sphere-spread mag field: `HDG` returns at vtMs 19342 (27 real mag reads = 25 hits + entry), `HDG2 270 -> HDG3 360` on x/y field swap (Δ90°), fault-free. Host-model fix alongside (`lsm303.js`): actual STATUS+OUT burst reads now clear DRDY after generation (silicon clear-on-data-read; STATUS byte still reports pre-read ready), byte-path anticipation keeps legacy semantics. MakeCode `input.compassHeading()` remains an open cross-check (frontend cell).

## Temperature

- Die temperature via the TEMP peripheral; host drives it with `temp_set_celsius()`. Audit cells: 37.5 °C and 21 °C tracked after guest settling time (the guest caches readings). Resolution/lag are firmware-side.

## Light sensor

- `display.read_light_level()` (MicroPython) returns 0 under every SAADC stimulus swept (2026-12-12: each SAADC channel 0–7 alone at 3500 counts, uniform 2048, uniform 0 — all read `LIGHT 0`, fault-free). The value therefore does not come from the SAADC RESULT latch path; it is matrix-pin stimulus timing (firmware-side discharge/ADC sequence on the LED pins), so accuracy needs a host pin-stimulus (RC) model in the bench pump, not SAADC counts. Engine GPIO/TIMER/SAADC paths it could use are all functional (audit cells above); calibration claim remains ⏳ host-stimulus work.

## Speaker and music

- Speaker on P0.00 via PWM1 (44 077 Hz sample-rate streaming in CODAL's NRF52PWM driver: SEQ0-only, LOOP.CNT=1, LOOPSDONE_SEQSTART0 short, SEQEND ping-pong refill in `tryPull`).
- `audio.play(..., wait=False)` and `music.play(..., wait=False)` return and programme PWM (audit cells, `pwm_get_freq_hz` readback). `music` and `neopixel` modules exist in stock MicroPython v2.1.2 (proven by import cells); `bluetooth` does not (`ImportError`).
- ⏳ **`audio.play(wait=True)` never returns** (30k pumps / 9.4 s virtual; melody is ~2 s). Root cause: expression completion requires the synthesizer to be drained by SEQEND refills at hardware cadence. Instant completion stalls the driver after its first pair (measured: handler tail-chains ~197 fills/1000 pumps, thread starved, synth timer never advances). A cadence-faithful timed model (PWM deadlines + SEQEND-clear refill gate + advance-on-event-read) was implemented and unit-proven (cargo PWM 8/8, periph2 firmware PASS) but reverted: live MicroPython still HardFaults on the **first** handler return — single-step captures show the handler frame/LR intact at `pop {pc}` (saved LR `0xFFFFFFE9`, stacked PC in the SD idle stub), yet exception-return unstacks a PendSV fiber frame (xPSR=0, PC = sample-buffer address) after tail-chaining to PendSV. That interaction lives in the CPU exception-return/tail-chain model (`src/cpu/`, owner-locked per AGENTS.md), not the PWM model. Shipped model remains instant+pair auto-chain (stalls safely, `wait=False` unaffected in isolation). Related pre-existing wedge: in full-audit order `audio.play(wait=False)` can wedge the guest heap free-list walk (`0x50310`, pc in synth memset) — reproduced identically on the baseline pkg, so the full audit currently cascades (26/33) while audit-minus-audio is 33/34; heap-walk diagnosis is open follow-up evidence.

## Microphone (V2)

- PDM microphone via the PDM peripheral EASYDMA pump (`pdm_take_sample`/`pdm_complete_sample`); host supplies samples (bench: 440 Hz sine + noise when RUN_MIC P0.20 powered, silence otherwise).
- `microphone.sound_level()` returns 0 with silence fill (audit cell). Stimulus path: host fills PDM buffers; level accuracy vs SPL is uncalibrated. ⏳ SPL accuracy.

## Edge connector

- P0–P20 pin map (`demo/parts/pins.js`) over P0/P1 GPIO. Digital out: host-observed pad state tracks `write_digital` (audit). Digital in: host `gpio_set_input` drives `read_digital` (note CODAL `read_digital()` reconfigures the pin as input, so write→read same-pin is not loopback). PIN_IN reflects pad level (OUT for outputs, line for inputs).
- ADC: SAADC RESULT EasyDMA + per-channel RESULT latch (`saadc_set_analog_count`). `pin0.read_analog()` with CODAL warm-up read returns counts/16 (audit: 2048 counts → 128). **Channel switching pin0→pin1 now passes in audit context** (`AN1 128`, audit-minus-audio 33/34, 2026-12-12): two fixes — SAADC `STATUS.BUSY` asserts only after the first TACQ+TCCONV window (768 cy, `9208e8a`, so CODAL's disable spin always sees a BUSY==0 interval even if a PPI SAMPLE lands first; retrigger-while-pending still ignored), and PPI TIMER COMPARE endpoints now dispatch **per match pulse** (new timer pulse counters; silicon PPI pulses per match regardless of the EVENTS latch — the register-edge model fired once, so after the switch the scan timer never re-triggered SAMPLE and AN1 read 0; `0ca904b` + regression tests). Full-audit order still cascades from the separate audio heap wedge above (pin1 cell evidence is from audit-minus-audio).
- PWM: PWM0–3 with host readback gear (`pwm_observe_seq_word`, `pwm_get_duty`, `pwm_get_freq_hz`); duty drives LED models on the wired pin (frontend P164 cells).
- I2C: TWIM0 (edge, DMA taps + bridge) and TWIM1 (internal sensors, DMA + polling byte path). SPI: SPIM0/2/3 taps with slave models + DMA loopback. UART: UARTE0 console with paced single-slot RXD drip (`EVENTS_RXDRDY` gate + RXD DMA ring mirror) and UARTE TX DMA completion.

## Radio

- Bare-metal RADIO peripheral with EASYDMA TX/RX, CRC + whitening air emulation (on-air bytes carry valid trailing CRC per live CRCCNF/POLY/INIT; RAM staging stays CRC-free like silicon). Link-budget helpers (`radio_txpower_dbm`, `radio_air_rssi_dbm`, lossy injection) model range/RSSI numerically.
- Proved by: owner `run_mpy_radio.mjs` (MicroPython `radio.on/send/receive` loopback returns `ping`), TS radio face in `test:wasm`.
- Address groups/channels: guest-programmed RADIO registers (prefix/base addresses, frequency) are modelled; two-board radio-to-radio cells are frontend Phase 2 work. ⏳ (multi-board radio cell pending)

## Bluetooth LE

- Full S132 SoftDevice SVC face in the engine (`sd_ble.rs`): all 67 SVC numbers (GAP/GATTC/GATTS/L2CAP, pairing, bond store), plus the owner's additive raw-SMP ABI (SVC 0xC0–0xC3) outside the pinned range. Firmware-visible behaviour is real protocol state (advertising data, connection handles, characteristic values, security events), answered host-side by the owner's virtual air peer (battery 87 loopback) or the real Bumble air bridge (`tools/ble_air_bridge.py`, 42/42 live E2E in the owner harness).
- Proved by: owner cargo BLE suites + `demo/parts/ble_live_e2e.mjs`; frontend cells `microbit-ble`, `microbit-ble-bumble`, `microbit-ble-multidev`, `microbit-ble-three`, `microbit-smp-both` (two/three-board networks over one bridge).
- MicroPython has **no** BLE module in the pinned v2.1.2 image (`MICROBIT_BLE_ENABLED=0`; `import bluetooth` → ImportError, audit-proven) — that is a firmware property, not an engine gap. MakeCode bluetooth blocks run on the same SVC face (firmware-side).
- **CircuitPython `_bleio`**: CP boots to its supervisor banner (below) and idles in SD power-mode wait — no REPL/workflow connection exists in the probe (UART injection after banner: no echo/`42`/`>>>` to vt12657; RADIO unconfigured), so the `_bleio` reality table is measured-blocked, not passed: Adapter/scan/advertising/connect all *not reachable* (advertisement data: none seen, RADIO FREQ/TXPOWER=0 at idle). Engine-side CP SVC routing is fixed (S113 aliases + fall-through to the in-flash S113 when svc16 observed/VTOR≠0, `904748b`–`a2fbb5b`); direct-app MP/MakeCode (no svc16 through the engine in bench recipes) keep the virtual-air S132 model — cargo BLE suites + MP audit radio cell verified green post-merge (302/302).

## USB

- USBD device model with EP0 SETUP injection, EPIN/EPOUT/ISO DMA pumps, SOF/RESET/USBEVENT signalling. Owner firmware proofs (`usbdev`, `usbep`) pass in the cargo suite.
- ✅ **CircuitPython boots to the supervisor banner and idle** (both MBR→SD chain and direct-app; 2026-12-12, merged `test/microbit-cpboot`): `Serial console setup` → `Board ID:microbit_v2`, `UID:78563412F0DEBC9A`, `BLE:CIRCUITPY4731 | Done | 10.3.2` by vt≈2063–2500 ms, **no resets after the expected DFU double-tap pair** (previously SYSRESET-looped at vt2060). Five measured blockers fixed in sequence: sub-word MMIO writes clobbering neighbour NVIC priority lanes (`904748b`, IPR22 validator `0x2002`), `USER_MEM_REPLY` pre-allocated handle rejection (`8611635`), SVC 0x12 dispatch shadowing `sd_softdevice_is_enabled` (`e9b5616`), S113-vs-S132 SVC numbering divergence (aliases + systemic fall-through to the in-flash SD on svc16/VTOR, `04e1267`/`ddd543c`/`a2fbb5b`), SD RTC handler never running because INTENCLR reads returned 0 (`794092b`). Guest then idles in SD power-mode wait (`0x2ff9`, svc0x41) — progress needs an external workflow event (BLE central / KL27 stimulus), frontend territory.
- Measured negatives (hardware-true for CP micro:bit V2, not engine gaps): **QSPI never touched at boot** (zero guest writes to `0x40029000` to vt12657; no QSPI base word in the image — FS is not QSPI-at-boot, so CINSTRCONF LENGTH/LFEN encodings remain guest-unverified; note the engine returns LENGTH−1 data bytes for short custom instructions, re-verify against PS/nrfx enum if a QSPI consumer appears). **USBD never enabled** (ENABLE=0 throughout; KL27 owns the USB port on this board — CP workflow here is BLE, CDC enumeration does not apply). USBD model itself remains proven by owner firmware proofs above.

## Power and clocks

- CLOCK/POWER: HFCLK/LFCLK start events, System OFF request pump, POF warn. WDT with expiry reset + sleep/halt gates. RTC0/1/2, TIMER0–4, SysTick, DWT — all driven from the single instruction-count clock (see Timing above).

## Per-runtime support

| Runtime | Image | Status |
|---|---|---|
| MakeCode (CODAL) | vendored `demo/firmware/mbcodal-*.hex` presets | ✅ matrix presets (9/9 lit-set exact), arrows/smiley/heart/plot/scroll/rotation. Full TS→hex compile path is frontend-side (Phase 2). |
| MicroPython | `demo/firmware/micropython-microbit-v2.1.2.hex` (v1.18) | ✅ audit-minus-audio 33/34 gating cells (`run_mpy_audit.mjs`): display, buttons, accel values/tilt/freefall/shake, temperature, pins digital+analog (pin0 **and pin1 channel switch**), compass `heading()` dwell calibration (HDG2/HDG3 Δ90°), radio TX, mic `sound_level`, sleep timing, module inventory. XFAIL: `audio.play(wait=True)` only. Full-audit order currently cascades from a pre-existing audio-cell heap wedge (baseline-reproduced, see Speaker section); audio/music `wait=False` pass in isolation. |
| CircuitPython | Adafruit CircuitPython **10.3.2**, `microbit_v2` combined hex, <https://downloads.circuitpython.org/bin/microbit_v2/en_US/adafruit-circuitpython-microbit_v2-en_US-10.3.2.combined.hex>, sha256 `8608d187e844af929607b920a7e0376137d1ccec2239c9483cf9c95fa5b8e44c` | ✅ boots to supervisor banner + idle in chain and direct modes (see USB); QSPI/USBD not exercised by this firmware on this board (measured); `_bleio` table + CP pace blocked at workflow idle (no REPL path in probe). |
| Bare-metal C/C++ (GCC) | `blinky/` proofs | ✅ 21 firmware proofs in cargo suite (BLE conformance/pairing/roles, matrix, DMA, USB, sensors, I2S, NFC…). |

## Build and mirrors

- Build: `wasm-pack build nrf52833-periph-wasm --target web --out-dir demo/pkg` (also `--out-dir demo/parts/pkg-test-handshake` for the Node test harnesses). Both outputs are the same build.
- Current engine pkg: `demo/pkg/nrf52833_periph_wasm_bg.wasm` sha256 **`ee10d9ea2df2472a87b1a01d3b50e7e36ffea236e48509b8259cfdedb1516ce9`** (2026-12-12, branch `test/microbit-engine` @ `6f1cd0a` incl. Lane B compass/pin-switch + Lane C CP boot merges; cargo **302/302**).
- Frontend mirrors (refreshed 2026-12-12, `wt-microbit` @ `44fbc0fe`): `src/worker/engines/microbit/` glue + `public/wasm/` wasm + `public/vendor/board-engines/microbit/` — byte-identical (sha256 proof in integration commit; unit pin in `tests/unit/worker/microbit-engine-pair.test.mjs`). Mirror refresh to `ee10d9ea…` follows this pkg (Phase 2 integration step).
- Verify: `cargo test --manifest-path nrf52833-periph-wasm/Cargo.toml -- --test-threads=1` (302 tests) · `npm run test:wasm --prefix demo` (handshake, parts, MPY/JS/PY/TS faces, REPL, MPY radio, GPIO examples, MC matrix, MP audit) · `PACE_DUR_MS=60000 PACE_SPEED=1 node demo/parts/ble_lang/run_pace.mjs` (speed gate, wall-paced). Pace note (2026-12-12 evening): clean-load PASS stands (1× finalErr 0.009–0.017%, 2× ≤0.052% above); under multi-lane host load the wall slope saturates at host throughput (~1.2× at 2× setting, baseline pkg identical) while guest-tick vs VT agreement stays 0.003–0.006% — clock model exact, host-bound.

## Known limitations and remaining work

1. **Audio `wait=True` completion** — timed cadence model implemented + unit-proven, then reverted: first-return fault is a CPU exception-return/tail-chain→PendSV interaction (stack evidence above), not the PWM model. Needs owner-layer `src/cpu/` exception-model work (AGENTS.md-locked for board lanes). Separate pre-existing full-audit heap wedge at `audio.play(wait=False)` (baseline-reproduced) needs heap-walk diagnosis.
2. ~~Compass `heading()` calibration~~ — **fixed** (25-cell dwell drive completes calibration; HDG2/HDG3 Δ90° audit gating cell, `4baa114`). MakeCode heading cross-check remains frontend-side.
3. ~~ADC channel switch~~ — **fixed long-run** (SAADC BUSY window `9208e8a` + PPI per-match pulse dispatch `0ca904b`; audit-context `AN1 128`).
4. ~~CircuitPython boot~~ — **boots to banner + idle in both variants** (five measured SVC/MMIO blockers fixed, `904748b`–`794092b`). Remaining: progress past supervisor workflow idle needs a BLE-central/KL27 workflow event (frontend/bridge); `_bleio` table + CP pace follow from there. QSPI CINSTRCONF encodings remain guest-unverified (no QSPI consumer at CP boot).
5. **Light-level accuracy** — returns 0 under all SAADC stimuli (swept ch0–7); needs a host matrix-pin RC stimulus model in the bench pump for a calibrated claim.
6. **RAM percentiles** — measured points so far: Node boot+exec probe peak RSS 98 MB (`/usr/bin/time -v`, MP boot + 10 REPL execs, 7.3 s wall); engine target idle ≤256 MB holds for headless cells. Browser worker percentiles per cell type still to measure (Phase 2, one chromium page, >1 GB renderer abort).
7. **Frontend integration (Phase 2)** — MakeCode compile path (browser pack vs backend), bluetooth/radio two-board cells, CircuitPython env packaging (`code.py` via the MicroPython packaging path), catalog/runner wiring for `circuitpython` env.

## Security notes

- Firmware images are parsed host-side (Intel HEX → flash image + UICR words): addresses are bounds-checked against the 512 KB flash window in the reference harnesses and in the frontend runner (`a < img.length` guard; UICR bytes routed to a map, never flash). Hex-record declared lengths drive bounded loops over the input text; malformed records degrade to skipped/zero bytes, not out-of-bounds writes. No checksum validation (integrity is only as good as the source file — treat firmware files as trusted code, they run as guest code in the sandbox).
- CircuitPython firmware provenance: downloaded 2026-12-11 from `downloads.circuitpython.org` (Adafruit CDN, S3/CloudFront), sha256 above. No signature is published for the combined hex (Adafruit publishes MD5/SHA256 checksums per release directory; treat the recorded sha256 as the pin). Supply-chain risk: a compromised CDN object would execute as guest firmware inside the WASM sandbox only — the engine core never touches host DOM/network/files (frozen v1 contract, `demo/API.md`), so blast radius is the emulator instance.
- BLE/GATT/SMP host functions validate lengths/ranges (passkey digits, P-256 on-curve check, keyset sizes) per `demo/API.md`; malformed guest writes return `NRF_ERROR_*` codes, not panics (cargo BLE suites exercise malformed-input paths). Event-payload writes to guest RAM are bounded by the FlatMemory model (unmapped accesses latch a BusFault, never panic the host).
- **Fixed (MED): NVMC erase staging bounds.** Guest-controlled ERASEPAGE values outside the 512 KB flash previously staged unchecked; the lazy-erase slice in the memory layer would then panic (wasm trap = instance denial of service) on the next flash access. Staging now requires the page inside flash, and the lazy erase is bounds-checked defense-in-depth (`erasepage_out_of_flash_refused` regression test, commit `df51719`).
- **Fixed (LOW, RAM): PC trace buffer bound.** `TRACE_BUF` grew unbounded while tracing was enabled (~256 MB/s at full speed). Capped at 2²⁰ entries with oldest-half drop (commit `df51719`). The MMIO trace is already a bounded 4096-entry ring.
- **LOW (documented contract): UART output accumulation.** Guest TX bytes accumulate in a host-side string until the host drains it (`get_uart_output` take semantics). Bounded in practice by per-slice production (hosts drain every tick); a host that steps without draining grows memory linearly with guest output. No engine-side cap (dropping mid-stream would corrupt serial consumers worse than the memory cost).
- **LOW (frontend, Phase 2 hardening):** the runner fetches fixed-firmware URLs from board attributes without scheme restriction. Board files are user-owned project content (same trust domain), but Phase 2 should restrict `firmware`/`bleBridge` URLs to same-origin paths / explicit ws schemes.
