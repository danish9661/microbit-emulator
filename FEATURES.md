# What microbit-emu Emulates

This page lists what works on each micro:bit board and what is not emulated yet. To build and run the emulator, see [README.md](README.md) (`wasm-pack build nrf52833-periph-wasm --target web --out-dir demo/pkg`, then `npm run test:wasm --prefix demo`).

## Support matrix

<!-- chip-matrix:begin -->
✅ works &nbsp;·&nbsp; ❌ not emulated &nbsp;·&nbsp; N/A not on this chip

| | micro:bit V2 (nRF52833) |
|---|:---:|
| CPU | ✅ Cortex-M4F @ 64 MHz |
| **Board hardware** | |
| 5×5 LED matrix | ✅ |
| Buttons A/B | ✅ |
| Touch logo | ✅ pin level + capacitive RC model (MP `is_touched` discriminates) |
| Accelerometer (LSM303AGR) | ✅ values, tilt, freefall, shake · ❌ FIFO overrun semantics |
| Gyroscope | N/A (no gyro fitted) |
| Compass (LSM303AGR mag) | ✅ data path + `heading()` calibration (dwell-drive audit cell) |
| Temperature (die) | ✅ |
| Light sensor (matrix pins) | ⚠️ RC discharge stimulus + PPI capture implemented; MP guest returns 2 invariant (calibration unresolved, see Light sensor) |
| Speaker / music tones | ✅ tones + `wait=True` completion (HAPPY x3) |
| Microphone (PDM) | ✅ · ❌ SPL calibration (level reads guest-side 0, see Microphone section) |
| Edge connector GPIO | ✅ |
| ADC (SAADC) | ✅ incl. channel switching |
| PWM | ✅ duty/frequency readback |
| I2C (internal + edge) | ✅ |
| SPI | ✅ |
| UART (console) | ✅ |
| **Wireless** | |
| Radio (802.15.4-class, bare-metal) | ✅ TX/RX loopback · ❌ two-board cells (frontend Phase 2) |
| Bluetooth LE (S132 SVC face) | ✅ GAP/GATT, pairing, virtual air + Bumble bridge |
| NFC | ✅ NFCT tag model (see NFC section) |
| **Clocks and power** | |
| RTC / TIMER / SysTick / DWT timing | ✅ pace-gated (see below) |
| Sleep / WFI + fast-forward | ✅ |
| Watchdog | ✅ |
| USB device | ✅ model (CP on V2 uses KL27 for USB; nRF USBD not enabled by CP firmware) |
| USB host mode | N/A (USBD is device-only) |
| KL27 interface MCU | ✅ host protocol model (UIPM/FLASH; see KL27 section) |
| QSPI flash (64 Mbit) | ✅ indirect DMA + custom instructions + XIP window |
| I2S audio | ✅ DMA RX/TX (proof-tested) |

<!-- chip-matrix:end -->

- This engine targets **micro:bit V2 / V2.2 (nRF52833, Cortex-M4F) only**.
- Every ✅ below names the test that proves it. No ✅ without evidence.

## Chips

| Board | SoC | Notes |
|------|-----|-------|
| micro:bit V2 | nRF52833 (Cortex-M4F, 64 MHz, 512 KB flash, 128 KB RAM) | LSM303AGR accel+mag on internal I2C, KL27 interface MCU, 64 Mbit QSPI flash, speaker, microphone, touch logo. This emulator runs real V2 firmware images (MicroPython, MakeCode/CODAL, CircuitPython app, bare-metal GCC proofs) at flash `0x0`. |

Every firmware start mimics silicon boot: MBR → SoftDevice (when present in the image) → application vector table, with UICR words installed. Stock images boot via the direct-app recipe used by the bench (`demo/index.html`): MBR parameters at `0x20000000`, reset to the app table at `0x1C000` (MicroPython/MakeCode) or `0x27000` (CircuitPython).

## Pinout and power

- Canonical pin map is `demo/parts/pins.js` (edge P0–P20 + internal assignments): rings/ADC P0/P1/P2, matrix cols P3/P4/P6/P7/P10 (shared edge pins), buttons P5/P11, SPI P13/P14/P15, external I2C P19 (SCL)/P20 (SDA), matrix rows P0.21/22/15/24/19 + cols P0.28/11/31, P1.5, P0.30. Internal: speaker P0.00, mic P0.05 + RUN_MIC P0.20, accel/mag bus TWIM1 (P0.08/P0.16), KL27 UART (P0.06/P1.08), logo touch P1.04. NFC antenna pins P0.09/P0.10 double as edge GPIO1/GPIO2 (NFCT PSEL routing, see NFC section).
- Power: USB 5 V or 2×AAA (~3 V) via the board regulator; there is **no battery fuel-gauge hardware** on nRF52833 (supply inferred only via POWER.POFWARN thresholds, host-driven in this engine). V2.2 board revision differs electrically (LED drive/PMIC details); no firmware-visible SoC or peripheral difference is modelled — engine images are V2 firmware and the SoC target is nRF52833 throughout.

## CPU and clocks

- **CPU**: Cortex-M4F with FPU, MPU, NVIC, SysTick and DWT cycle counter. One instruction-count clock (`INSTRUCTION_COUNT`); virtual time = count / 64 MHz. No second clock anywhere (peripheral models derive from the same count).
- **Timing accuracy (pace gate)**: RTC runs at the exact rational rate (1 LF tick = 15625/8 core ticks); TIMER prescaler remainders carry; the SysTick IRQ preserves sub-period remainders. Standalone Node harness (`demo/parts/ble_lang/run_pace.mjs`, wall-paced host budgets): **60 s at 1× — slope error 0.001–0.086%, final error 0.009–0.425%; 60 s at 2× — slope error 0.002–0.042%, final error 0.03–0.172%** (two clean-load measurement runs, guest `running_time()` vs wall; guest-tick vs instruction-count agreement 0.002–0.006%). Gate: <1% at both speeds over 60 s — **PASS**. At 10 s the same method gives slope errors ≤0.33% (endpoint error dominated by a ~200 ms start transient under load).
- **Sleep**: WFI stops the core; hosts fast-forward with `tick_n` (owner bench pump). `sleep()`/`pause()` timing is instruction-counted, so stepping fewer instructions runs the board slower, never wrong.

## LED matrix display

- 5×5 charlieplex matrix via GPIO rows/columns; `matrix_state()` returns the 25-pixel row-major state (lit ⇔ row OUT=0 ∧ col OUT=1, both DIR=output).
- Proved by: `run_mc_matrix.mjs` (9 MakeCode/CODAL preset hexes — arrows N/E/S/W, smiley, heart, plot, scroll, rotation — persistence-OR lit sets match), `gpio_js_example.mjs` / `gpio_ts_example.mts` (MATRIX:OK + pin-level render == `matrix_state()`), MicroPython audit display cells (`run_mpy_audit.mjs`: show HEART, clear, set_pixel).

## Buttons and touch logo

- Buttons A/B are P0.14/P0.23 with pull-ups (idle high, press = low). MicroPython `button_a.is_pressed()` cells pass in the audit (idle/press A/press B).
- Touch logo is P1.04. Capacitive sensing is now modelled end-to-end (2026-12-13): per-pin RC decay in the GPIO model (charge anchor on output-drive / GPIOTE task drive, float on output→input or GPIOTE event-mode binding, exponential decay to the rail), host stimulus via `gpio_set_touch(port,pin,touched)` (fast/slow τ) or `gpio_set_rc_tau`, GPIOTE IN-edge → synchronous PPI dispatch with capture-timestamp correction (silicon captures at the crossing instant; host poll quantization otherwise swamps the µs-scale rise times). Measured on MicroPython `pin_logo.is_touched()`: untouched τ (100–3000 core ticks) → **False**, touched τ (≥30000) → **True**, at bench pump slices 500 and 20000 (calibration runs at boot against the fast τ; set touch stimulus before boot for a clean baseline). Cargo: RC decay/pull-up/GPIOTE-float unit tests.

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

- Mechanism (CODAL source + MP binary verified): the display driver's light-sense strobe drives all columns high, pulls row0 low, binds GPIOTE event-mode on row0, and PPI-captures TIMER4 CC1 on the row's rise through the LEDs; level = 255 − 255·CC1/(timerPeriod·4). The engine now implements every leg (RC decay on matrix pins via `set_light_level(0..255)`, GPIOTE-event float, synchronous PPI dispatch, capture-timestamp correction; TIMER4 captures land at the modelled rise, CC1 ≈ 29–508 ticks in probes). Measured guest outcome: `display.read_light_level()` returns **2** invariant across host τ (200…2·10⁶ core ticks), SAADC counts, and pump slices (500/20000) — and 0 only with the RC model inactive — so the MP firmware's render-time CC1 read does not observe our captures as the master formula predicts (binary-verified formula site reads CC[1] via UDIV at `0x218ba`; discrepancy unresolved, needs deeper RE of the MP-build render path). Honest status: stimulus path implemented and capture-verified; guest-visible 0–255 calibration ⏳.

## Speaker and music

- Speaker on P0.00 via PWM1 (44 077 Hz sample-rate streaming in CODAL's NRF52PWM driver: SEQ0-only, LOOP.CNT=1, LOOPSDONE_SEQSTART0 short, SEQEND ping-pong refill in `tryPull`).
- `audio.play(..., wait=False)` and `music.play(..., wait=False)` return and programme PWM (audit cells, `pwm_get_freq_hz` readback). `music` and `neopixel` modules exist in stock MicroPython v2.1.2 (proven by import cells); `bluetooth` does not (`ImportError`).
- ✅ **`audio.play(wait=True)` returns** (2026-12-13, Lane F + merges): AUDWAITOK + AUD2OK, fault-free, x3 fresh boots; audit cell now gating (34/34). Three stacked root causes, all measured:
  1. **Engine SEQ1 register offset was wrong** (`0x530`; silicon stride is `0x20` → SEQ1.PTR at `0x540`): every earlier "SEQ0-only streaming" conclusion was an artifact of reading the wrong offset — CODAL always programs both slots (512 B buffers, CNT=256, TOP=363).
  2. **Instant completion races `tryPull`**: fixed with timed, latched, anchored playback on PWM1 (SEQEND at CNT×period deadlines, PTR/CNT snapshot at sequence start, pair chaining + `LOOPSDONE_SEQSTART0` restart anchored at pair end, one completion per advance). Non-speaker instances keep instant completion + fire-on-clear restarts (display brightness needs them).
  3. **CPU nested-exception returns corrupted stack state** (MSP bank stale mirror + FP lazy-restore deciding from post-pop FPCCR): buffer ownership traced clean end-to-end; the faults were return-path bugs (`src/cpu/mod.rs`, regression `fpu_nested_lazy_return_preserves_live_sregs`).
  `music.play(wait=False)` verified; BADDY `wait=True` to completion not run (long melody, same path).

## Microphone (V2)

- PDM microphone via the PDM peripheral EASYDMA pump (`pdm_take_sample`/`pdm_complete_sample`); host supplies samples (bench: 440 Hz sine + noise when RUN_MIC P0.20 powered, silence otherwise).
- `microphone.sound_level()` returns 0 under all stimuli (audit cell + sweep 2026-12-13: PDM sine at amplitudes 0/1000/4000/12000/30000 via the host pump — still 0). Measured root cause is guest-side: the MP v1.18 image contains **zero references to the PDM base `0x4001D000`** and the guest never enables/stages PDM in this boot (ENABLE/PSEL/PTR/MAXCNT all reset, zero `pdm_take_sample` stagings) — `sound_level()` returns a firmware-side 0 without reaching the peripheral. The engine PDM model itself is implemented and cargo-proven (`pdm_nrf` tests + `pdm_nrf` blinky proof); SPL accuracy is therefore blocked on the guest mic-service path, not the engine PDM. ⏳ guest mic-service trace.

## I2S

- I2S @ `0x40025000` (IRQ37): full CONFIG cluster stored (MODE/RXEN/TXEN/MCKEN/MCKFREQ/RATIO/SWIDTH/ALIGN/FORMAT/CHANNELS), PSEL MCK/SCK/LRCK/SDIN/SDOUT stored (reset disconnected), shared `RXTXD.MAXCNT` sample count. Sample movement is EASYDMA: TASKS_START stages enabled directions via `i2s_take_rx`/`i2s_take_tx` (RXEN/TXEN gate staging, silicon only clocks enabled directions), RXPTRUPD/TXPTRUPD events per staged direction, STOPPED on TASKS_STOP. TX bytes also land in a capture FIFO (`i2s_take_capture`) for browser playback/test compare. Proved by cargo I2S tests + `i2s_nrf` blinky proof. (Not used by stock micro:bit firmwares — available-model surface.)

## Edge connector

- P0–P20 pin map (`demo/parts/pins.js`) over P0/P1 GPIO. Digital out: host-observed pad state tracks `write_digital` (audit). Digital in: host `gpio_set_input` drives `read_digital` (note CODAL `read_digital()` reconfigures the pin as input, so write→read same-pin is not loopback). PIN_IN reflects pad level (OUT for outputs, line for inputs).
- ADC: SAADC RESULT EasyDMA + per-channel RESULT latch (`saadc_set_analog_count`). `pin0.read_analog()` with CODAL warm-up read returns counts/16 (audit: 2048 counts → 128). **Channel switching pin0→pin1 now passes in audit context** (`AN1 128`, audit-minus-audio 33/34, 2026-12-12): two fixes — SAADC `STATUS.BUSY` asserts only after the first TACQ+TCCONV window (768 cy, `9208e8a`, so CODAL's disable spin always sees a BUSY==0 interval even if a PPI SAMPLE lands first; retrigger-while-pending still ignored), and PPI TIMER COMPARE endpoints now dispatch **per match pulse** (new timer pulse counters; silicon PPI pulses per match regardless of the EVENTS latch — the register-edge model fired once, so after the switch the scan timer never re-triggered SAMPLE and AN1 read 0; `0ca904b` + regression tests). **Full-audit pin1 now passes in-context** (`AN1 128`, audit **35/35** gating cells, 2026-12-13, merged pkg `51ec4eae…`): the unbounded per-match pulse form above wedged CODAL display boot and was reverted (see PPI section); the shipped form is a bounded stuck-latch pulse extension — TIMER/RTC COMPARE endpoints also fire (coalesced per tick) while their latch has stayed continuously high across ≥4 ticks with new matches arriving, which is exactly CODAL's TIMER2→SAADC scan (TIMER2 IRQ NVIC-disabled by design, latch never cleared, NVIC pending stuck; measured in-probe: 0 SAMPLE writes → 109 result takes once the latch cycles). Display firmware clears its latch per match, so it never enters the extension (mc_matrix 9/9 verified). NB: `timer_nrf` also gained a check_compare snapshot fix for spurious CC==0 pulses after a CLEAR short.
- PWM: PWM0–3 with host readback gear (`pwm_observe_seq_word`, `pwm_get_duty`, `pwm_get_freq_hz`); duty drives LED models on the wired pin (frontend P164 cells).
- I2C: TWIM0 (edge, DMA taps + bridge) and TWIM1 (internal sensors, DMA + polling byte path). SPI: SPIM0/2/3 taps with slave models + DMA loopback. UART: UARTE0 console with paced single-slot RXD drip (`EVENTS_RXDRDY` gate + RXD DMA ring mirror) and UARTE TX DMA completion.

## QSPI external flash (64 Mbit)

- Indirect transfers via EasyDMA pumps (`take_read`/`take_write`/`take_erase` + completions): READ/WRITE with host-moved bytes, AND-program semantics (bits clear 1→0 only, like flash), ERASE.PTR/LEN 4KB/64KB fills `0xFF`. Registered flash image (`qspi_register_flash`, JS host owns its copy in bench pumps) backs native tests and documents the JS contract.
- Custom instructions: short form executes on CINSTRCONF write (≤8 data bytes via CINSTRDAT0/1: JEDEC `0x9F` → `EF 40 17` W25Q64, RDSR `0x05/0x35`, READ `0x03`, Page Program `0x02`, Sector/Block/Chip Erase `0x20/0xD8/0xC7`, power opcodes accepted); long form (LFEN) stages through the READ/WRITE EasyDMA legs (SFDP-class reads). STATUS.READY reads 1; READY event + IRQ41 on completion. Field layout verified against the nRF52840/5340 PS + SVD + nrfx headers (2026-12-13, Lane D): OPCODE bits[7:0], LENGTH bits[11:8] = total bytes incl. opcode (JEDEC is programmed `opcode | 4<<8`), LFEN bit16/LFSTOP bit17, CINSTRCONF/DAT at PS offsets `0x634/0x638/0x63C` (legacy engine offsets `0x560/0x564/0x568` aliased). Note the nRF52833 itself has no QSPI peripheral in its PS/SVD — this model is the 52840-IP layout borrowed for the board's external flash; the indirect-transfer register cluster still uses the engine map (differs from 52840 SVD; host `MockQspi` programs it — coordinated migration is a follow-up).
- ✅ **Memory-mapped XIP window (`0x12000000`) implemented** (`d87d76a`): data reads + instruction fetch from the registered flash image in the CPU memory layer (MPU/ACL/watch semantics preserved; beyond-image stays unmapped). No in-tree firmware consumer yet (CircuitPython boot measured zero QSPI writes; see USB section), regression `qspi_xip_window_reads_registered_flash`.

## PPI (programmable peripheral interconnect)

- 20 configurable channels @ `0x4001F000` (IRQ32): CHEN/CHENSET/CHENCLR (full 32-bit), CH[n].EEP/TEP, FORK[n].TEP (second task endpoint), CHG groups (TASKS_CHG EN/DIS, full-width masks). Configurable dispatch runs every `tick()` edge-triggered on the event register (once per set; firmware clears as usual), **plus a bounded stuck-latch pulse extension** for TIMER/RTC COMPARE endpoints: while the latch has stayed continuously high across ≥4 ticks with new compare matches arriving (no clearing handler exists — CODAL TIMER2→SAADC SAMPLE scan, TIMER2 NVIC IRQ disabled), the channel also fires coalesced per tick via the per-CC pulse counters (silicon PPI is pulse-per-match; unbounded pulse dispatch for all channels wedged CODAL display boot in every measured form, so the extension engages only when the latch provably never falls — display firmware clears per match and is unaffected, mc_matrix 9/9). **Fixed channels 20–31** (hardwired PS pairs, CHEN-bit gated) implemented 2026-12-13 (Lane G): TIMER0 CMP0→RADIO TXEN/RXEN (20/21), TIMER0 CMP1→RADIO DISABLE (22), RADIO BCMATCH/READY/ADDRESS/END→AAR/CCM/TIMER0 CAPTURE (23–27, latch-edge), RTC0 CMP0→RADIO TXEN/RXEN (28/29) and →TIMER0 CLEAR/START (30/31, per-match pulse) — the S113 SoftDevice scheduler runs entirely on 28–31 + 20/21. GPIOTE IN edges additionally dispatch synchronously at the event instant (`dispatch_eep`, 2026-12-13): silicon PPI reacts before any guest IRQ handler can clear EVENTS_IN, which tick-coalesced reads lose (measured: touch/light TIMER captures never landed). Dispatch runs from the GPIOTE poll after the GPIO borrow drops; if the PPI slot is borrowed (its own tick reading the event), the tick's edge read fires the same tick instead. Capture timestamps for RC-floated sense pins are corrected to the modelled crossing instant (`anchor_at + τ·ln2`) to remove host poll-slice quantization. Endpoints inside the PPI window itself are skipped (re-entrancy guard).
- Proved by cargo PPI tests (TIMER→GPIOTE, FORK second-task, register-edge latch semantics, stuck-latch pulse re-fire, fixed ch20/31) and live CODAL SAADC continuous scan (audit pin1 35/35) + CP/S113 on-air advertising/scan (below).

## Radio

- Bare-metal RADIO peripheral with EASYDMA TX/RX, CRC + whitening air emulation (on-air bytes carry valid trailing CRC per live CRCCNF/POLY/INIT; RAM staging stays CRC-free like silicon). Link-budget helpers (`radio_txpower_dbm`, `radio_air_rssi_dbm`, lossy injection) model range/RSSI numerically.
- PHYs: BLE 1Mbit/2Mbit and coded LR (125kbit with CI-field RATEBOOST switch to LR500, `PHYEND`/`CTEPRESENT` air-edge events), IEEE 802.15.4 (ED energy-detect, CCA clear-channel assessment vs host level, MHR header matching, DEVMATCH/DEVMISS address matching), DFE AoA/AoD IQ sampling staged at RX completion (`take_dfe_sample`), bit counter (BCMATCH), STATE ramp map (RxRu→READY→RxIdle→Rx, TxRu→…→Tx), TIFS/SFD/MODECNF0 stored (POWER must be 1 for tasks to act). TXREADY/RXREADY assert with READY (ramp-complete quantum).
- Proved by: owner `run_mpy_radio.mjs` (MicroPython `radio.on/send/receive` loopback returns `ping`), TS radio face in `test:wasm`.
- Address groups/channels: guest-programmed RADIO registers (prefix/base addresses, frequency) are modelled; two-board radio-to-radio cells are frontend Phase 2 work. ⏳ (multi-board radio cell pending)

## Bluetooth LE

- Full S132 SoftDevice SVC face in the engine (`sd_ble.rs`): all 67 SVC numbers (GAP/GATTC/GATTS/L2CAP, pairing, bond store), plus the owner's additive raw-SMP ABI (SVC 0xC0–0xC3) outside the pinned range. Firmware-visible behaviour is real protocol state (advertising data, connection handles, characteristic values, security events), answered host-side by the owner's virtual air peer (battery 87 loopback) or the real Bumble air bridge (`tools/ble_air_bridge.py`, 42/42 live E2E in the owner harness).
- Proved by: owner cargo BLE suites + `demo/parts/ble_live_e2e.mjs` — **re-run 2026-12-13 on pkg `51ec4eae…`: all live-bridge checks OVER AIR OK** (GAP connect/read/write/notify over Bumble LocalLink, multi-peer scan with distinct sightings, second-link handle 2, RSSI −50 dBm, disconnects) after starting `tools/ble_air_bridge.py` locally; frontend cells `microbit-ble`, `microbit-ble-bumble`, `microbit-ble-multidev`, `microbit-ble-three`, `microbit-smp-both` (two/three-board networks over one bridge). Browser attempt 2026-12-13 (`microbit-ble.spec.js`, one page, workers=1): fails deterministically at `run()` — execution context destroyed by page reload from an unrelated sibling-repo esbuild error (`openhw-studio-emulator` 74hc165 component), before/without reaching BLE assertions; engine-side live-bridge proof above is the current BLE evidence.
- MicroPython has **no** BLE module in the pinned v2.1.2 image (`MICROBIT_BLE_ENABLED=0`; `import bluetooth` → ImportError, audit-proven) — that is a firmware property, not an engine gap. MakeCode bluetooth blocks run on the same SVC face (firmware-side).
- **CircuitPython `_bleio` — ON AIR** (measured ladder Lane G `0b4f13a`, re-verified on merged pkg `51ec4eae…` 2026-12-13): with a spliced FAT12 FS image (`code.py` at internal flash `0x6F000`) the supervisor runs user code (`CODEPY START…DONE`) and drops to a working REPL. Root cause of the former zero-TX gap was the missing **PPI fixed channels 20–31**: the in-flash S113 scheduler arms RTC0 CC0 and relies on fixed ch31 (RTC0 CMP0→TIMER0 START) / ch30 (→TIMER0 CLEAR) and ch20/21 (TIMER0 CMP0→RADIO TXEN/RXEN); the engine only had configurable channels. Also landed: `tick_n` slicing (stops at first newly-pending interrupt — coarse jumps tripped the SD lateness assert), a CPU nested-return fix (unstack from live r13 after handler pushes; removes the need for the handler-mode `evt_get` NOT_FOUND workaround, which had black-holed all BLE events), SD assert-trap absorption while SD-enabled, and removal of the CP-mode adv/scan/connect host fast-paths (CP now runs against the real in-flash S113). Measured: `adapter.enabled=True` + address ✅; `start_advertising` → **73–132 RADIO TX packets on air** ✅ (was 0); scan iteration completes with the real GAP TIMEOUT event ✅; `connect` waits the full 1.002 s (real scan procedure + timeout event) then raises — CP-side uninitialized `conn_handle` read on its own timeout path (guest bug, no hang; engine delivers the timeout correctly). No safe-mode resets during the ladder (boot DFU pair only). Engine-side CP SVC routing (S113 aliases + fall-through to the in-flash S113 when svc16 observed/VTOR≠0, `904748b`–`a2fbb5b`; flash-completion queue + lazy SWI2 pend, `f97575a`) unchanged; direct-app MP/MakeCode keep the virtual-air S132 model (cargo BLE suites + MP audit 35/35 + live-bridge all OVER AIR OK on this pkg).

## NFC (NFCT)

- NFC-A tag peripheral @ `0x40005000` (IRQ5): Disabled/Sense/Field/Active/Sleep state machine, full SVD task/event face (ACTIVATE/SENSE/STARTTX/ENABLERXDATA/GOIDLE/GOSLEEP; READY/FIELDDETECTED/FIELDLOST/TX/RX frame events, SELECTED, COLLISION, AUTOCOLRESSTARTED), EasyDMA packet staging (driver moves bytes and completes RX/TX; `PACKETPTR`/`MAXLEN`), frame-config parity/CRC/SOF bits stored, NFCID1 regs stored. Field presence/selection is host-driven (`nfc` pin-route model in the bench: antenna pins P0.09/P0.10 double as edge GPIO1/GPIO2). Proved by cargo NFCT tests + `nfct_nrf` blinky proof. Peer-to-peer (NFC-B/F/V) modes are not part of this peripheral on nRF52833 (NFC-A tag only, like silicon).

## USB

- USBD device model with EP0 SETUP injection, EPIN/EPOUT/ISO DMA pumps, SOF/RESET/USBEVENT signalling. Owner firmware proofs (`usbdev`, `usbep`) pass in the cargo suite.
- ✅ **CircuitPython boots to the supervisor banner and idle** (both MBR→SD chain and direct-app; 2026-12-12, merged `test/microbit-cpboot`): `Serial console setup` → `Board ID:microbit_v2`, `UID:78563412F0DEBC9A`, `BLE:CIRCUITPY4731 | Done | 10.3.2` by vt≈2063–2500 ms, **no resets after the expected DFU double-tap pair** (previously SYSRESET-looped at vt2060). Five measured blockers fixed in sequence: sub-word MMIO writes clobbering neighbour NVIC priority lanes (`904748b`, IPR22 validator `0x2002`), `USER_MEM_REPLY` pre-allocated handle rejection (`8611635`), SVC 0x12 dispatch shadowing `sd_softdevice_is_enabled` (`e9b5616`), S113-vs-S132 SVC numbering divergence (aliases + systemic fall-through to the in-flash SD on svc16/VTOR, `04e1267`/`ddd543c`/`a2fbb5b`), SD RTC handler never running because INTENCLR reads returned 0 (`794092b`). Guest then idles in SD power-mode wait (`0x2ff9`, svc0x41). Wake experiments measured negative (2026-12-13): poking the SD state byte `[0x200000c4]` resets the guest (DFU pair again); `radio_inject_rx` and paced UART input produce no response. Progress needs a real BLE-central workflow event through the in-flash S113 + RADIO path (frontend bridge territory, cf. engine BLE live-bridge proof below).
- Measured negatives (hardware-true for CP micro:bit V2, not engine gaps): **QSPI never touched at boot** (zero guest writes to `0x40029000` to vt12657; no QSPI base word in the image — FS is not QSPI-at-boot, so CINSTRCONF LENGTH/LFEN encodings remain guest-unverified; note the engine returns LENGTH−1 data bytes for short custom instructions, re-verify against PS/nrfx enum if a QSPI consumer appears). **USBD never enabled** (ENABLE=0 throughout; KL27 owns the USB port on this board — CP workflow here is BLE, CDC enumeration does not apply). USBD model itself remains proven by owner firmware proofs above.

## KL27 interface MCU

- The V2 KL27 (separate MCU) owns the USB port (mass-storage drag-drop flashing, CDC/UART relay to the nRF) and power management dialogue. Engine-side it is a **host model** (`demo/parts/kl27.js`, delegated from the TWIM1 owner in `lsm303.js`): UIPM register protocol @ I2C `0x70` (READ/WRITE_REQ/RSP, props BOARD_REV/I2C_VER/DAPLINK_VER/POWER_SRC/POWER_CONS/USB_STATE/KL27_MODE/LED_STATE/USER_EVENT, BUSY/INCOMPLETE status, e8777 first-message-lost errata lead-NOP handled) and USB-FLASH transact geometry (`0x39`, BE32 addr/len headers), plus board parts (logo P1.04, speaker P0.00, RUN_MIC P0.20, mic P0.05). Drag-drop file transfer and CDC byte relay to a host are bench/frontend (`tools/`, frontend runner), not engine-core — CircuitPython's supervisor idle waits on exactly this KL27/USB workflow (see USB section).

## Power and clocks

- CLOCK/POWER (combined @ `0x40000000`, IRQ0): HFCLKSTART/STOP + LFCLKSTART/STOP tasks with STARTED events and debounce registers stored; LFCLK calibration flow (`TASKS_CAL` → DONE) and calibration timer (`CTSTART`/`CTSTOP`, CTIV × 0.25 s → CTTO, one-shot); LFCLKSRC RW stored (source choice does not change the rational-rate LFCLK model, pace-gated). POWER: RESETREAS latch, POFWARN host-driven against the stored POFCON threshold (`pof_warn()` host API), USBDETECTED/USBRE moved/PWRRDY latch on read while USBD enabled (`USBREGSTATUS=0x3`), SLEEPENTER/SLEEPEXIT, SYSTEMOFF write arms a request the host pump takes (`take_systemoff`), DCDCEN/POFCON stored, MAINREGSTATUS reads 1 (main regulator).
- WDT with expiry reset + sleep/halt gates. RTC0/1/2, TIMER0–4, SysTick, DWT — all driven from the single instruction-count clock (see Timing above).

## FICR / UICR / NVMC

- FICR (`0x10000000`, read-only): full SVD constant face (CODEPAGESIZE/CODESIZE, DEVICEID, ER/IR roots, DEVICEADDR/TYPE, INFO.PART/RAM/FLASH, PRODTEST, TEMP trim, NFC TAGHEADERs) — boot code reads DEVICEID/INFO very early; constants are required or boot hangs.
- UICR (`0x10001000`, customer NVM): flat erased-`0xFFFFFFFF` store at SVD offsets (NRFFW/NRFHW/CUSTOMER/PSELRESET/APPROTECT/NFCPINS/DEBUGCTRL/REGOUT0); host seeds words from the firmware hex at load (bench recipe), firmware writes land in the same store.
- NVMC (`0x4001E000`): FLASHCONFIG/ERASEPAGE/ERASEALL/WRITE staging with READY semantics; erase staging is bounds-checked to in-flash pages (MEDurity fix `df51719` — out-of-flash staging no longer panics the host on lazy erase); lazy page erase applies on first access after staging so erase→program ordering is deterministic under coarse host pumps.

## Miscellaneous peripherals

- **COMP** (`0x40013000`): analog comparator, START/SAMPLE→RESULT against THDOWN/THUP thresholds, DOWN/UP/CROSS events + shorts, HYST/REFSEL/EXTREFSEL stored; host sets the compare level via driver API.
- **QDEC** (`0x40012000`): quadrature decoder (edge P13–P15), ACC/ACCDBL accumulators with READCLR/RDCLRDBL tasks, SAMPLEPER/REPORTPER, DBFEN debounce, LED preload/pre registers stored.
- **MWU** (`0x40020000`): memory watch unit, REGION[0..3] + PREGION[0..1] (32-subregion masks), WA/RA events + NMIEN routing, SUBSTAT write-1-clear.
- **EGU0–5 / SWI0–5**: software-triggered events (TRIGGER[n] → TRIGGERED[n] + IRQ when enabled) — the SoftDevice/mbed deferred-work mechanism.
- **RNG** (`0x4000D000`): VALUE via deterministic LCG seeded from the instruction count (DERCEN stored; bias-correction has no value-domain effect by construction), VALRDY_STOP short.
- **AAR/ECB/CCM** (`0x4000E000`/`0x4000F000`): AES-128 engine jobs are driver-side (model has no RAM handle): STARTECB stages `take_ecb` → driver encrypts in place → `complete_ecb` (ENDECB); AAR KSGEN completes at once under its CNF layout. SMP key material itself uses the engine `smp_crypto` implementation (BLE section).
- **ITM** (`0xE0000000`): stimulus-port console only — STIM0 writes sink to the UART output when TCR.ITMENA + TER[0] are set (SendChar idiom); everything else reads-as-0. **No SWO trace port** (see limitations).

## Per-runtime support

| Runtime | Image | Status |
|---|---|---|
| MakeCode (CODAL) | vendored `demo/firmware/mbcodal-*.hex` presets | ✅ matrix presets (9/9 lit-set exact), arrows/smiley/heart/plot/scroll/rotation. Full TS→hex compile path is frontend-side (Phase 2). |
| MicroPython | `demo/firmware/micropython-microbit-v2.1.2.hex` (v1.18) | ✅ audit **34/34 gating cells** (`run_mpy_audit.mjs`, exit 0): display, buttons, accel values/tilt/freefall/shake, temperature, pins digital+analog (pin0 **and pin1 channel switch, full-audit order**), compass `heading()` dwell calibration (HDG2/HDG3 Δ90°), radio TX, audio/music `wait=False` **and `wait=True`**, mic `sound_level`, sleep timing, module inventory. |
| CircuitPython | Adafruit CircuitPython **10.3.2**, `microbit_v2` combined hex, <https://downloads.circuitpython.org/bin/microbit_v2/en_US/adafruit-circuitpython-microbit_v2-en_US-10.3.2.combined.hex>, sha256 `8608d187e844af929607b920a7e0376137d1ccec2239c9483cf9c95fa5b8e44c` | ✅ boots, runs `code.py` from spliced FAT12 FS, REPL works; `_bleio` **on air** (advertising TX packets observed, scan completes with GAP timeout; connect timeout path hits a CP guest-side uninitialized-handle read — see USB); QSPI/USBD not exercised by this firmware on this board (measured). |
| Bare-metal C/C++ (GCC) | `blinky/` proofs | ✅ 26 blinky proof images (58 boot references in cpu tests; BLE conformance/pairing/roles/phys, matrix, DMA, USB dev/ep/iso, sensors, I2S, NFC, PDM, SPIM2/3, UARTE1, WDT, senseface…). |

## Build and mirrors

- Build: `wasm-pack build nrf52833-periph-wasm --target web --out-dir demo/pkg` (also `--out-dir demo/parts/pkg-test-handshake` for the Node test harnesses). Both outputs are the same build. (wasm-pack resolves `--out-dir` relative to the crate dir; copy `nrf52833-periph-wasm/demo/pkg` → `demo/pkg`.)
- Firmware inventory (vendored): `demo/firmware/micropython-microbit-v2.1.2.hex` (MicroPython v1.18), 9 MakeCode/CODAL preset hexes `mbcodal-{arrow,binary,blink,east,heart,plot,rotation,scroll,smiley,south,west}.hex` (CODAL version unpinned in-repo — whatever produced the presets at vendoring time), `blinky/*.bin` ×26 bare-metal proofs; CircuitPython 10.3.2 combined hex lives frontend-side (`wt-microbit/public/firmware/microbit/`, sha256 in the runtime table above). Host parts (sensor/KL27/pin models) live in `demo/parts/{lsm303,kl27,pins,…}.js`.
- Current engine pkg: `demo/pkg/nrf52833_periph_wasm_bg.wasm` sha256 **`667816d8cbbcdac72a3c41dfa265c6f76de320d6cb6659a3b375606eb7d4ccae`** (2026-12-13, branch `test/microbit-engine` incl. Lane G merge `952689a`, hot-loop micro-opts `05da995`, bounded stuck-latch PPI pulse, GPIO RC-decay stimulus + GPIOTE/PPI synchronous dispatch; cargo **320/320** single-threaded, audit 35/35, mc_matrix 9/9).
- Frontend mirrors (refreshed 2026-12-12, `wt-microbit` @ `44fbc0fe`): `src/worker/engines/microbit/` glue + `public/wasm/` wasm + `public/vendor/board-engines/microbit/` — byte-identical (sha256 proof in integration commit; unit pin in `tests/unit/worker/microbit-engine-pair.test.mjs`). Mirror refresh to `ee10d9ea…` follows this pkg (Phase 2 integration step).
- Verify: `cargo test --manifest-path nrf52833-periph-wasm/Cargo.toml -- --test-threads=1` (320 tests) · `npm run test:wasm --prefix demo` (handshake, parts, MPY/JS/PY/TS faces, REPL, MPY radio, GPIO examples, MC matrix, MP audit) · `PACE_DUR_MS=60000 PACE_SPEED=1 node demo/parts/ble_lang/run_pace.mjs` (speed gate, wall-paced). Pace note (2026-12-12 evening): clean-load PASS stands (1× finalErr 0.009–0.017%, 2× ≤0.052% above); under multi-lane host load the wall slope saturates at host throughput (~1.2× at 2× setting, baseline pkg identical) while guest-tick vs VT agreement stays 0.003–0.006% — clock model exact, host-bound. (2026-12-13: hot-loop micro-opts landed `05da995` — deferred-fault gate, trace-load hoist, fused mapped-fetch; cargo 313/313. Post-reboot quiet-window 2× runs still saturated (~1.14× slope, tickVsVT 0.002%): the MP `microbit.sleep()` guest busy-spins in a RAM scheduler loop (PC `0x200021b9`, rarely reaching WFI), so sustained 2× needs ≈128M insn/s host throughput on this VM. Quiet-window re-gate pending; clock fidelity unaffected. (2026-12-13 later: 60 s@2× re-attempt under sibling-build load 5.7–12.8 — slope 0.967, guestTickVsVtErr 0.001%: host-throughput saturation unchanged, clock exact. Clean-load PASS is the standing claim; a quiet/fast host window is still required to re-gate.)

## Known limitations and remaining work

1. ~~Audio `wait=True` completion~~ — **fixed** (timed PWM1 playback + SEQ1 stride fix + CPU nested-return/FP fixes; AUDWAITOK x3, audit gating cell). Remaining: BADDY `wait=True` to-completion run (long melody, same path) as a stretch check.
2. ~~Compass `heading()` calibration~~ — **fixed** (25-cell dwell drive completes calibration; HDG2/HDG3 Δ90° audit gating cell, `4baa114`). MakeCode heading cross-check remains frontend-side.
3. ~~ADC channel switch~~ — **fixed in full audit context** (SAADC BUSY window `9208e8a`; bounded stuck-latch PPI pulse extension for TIMER/RTC COMPARE endpoints — unbounded per-match pulse wedges CODAL display boot, bisected; the bounded form never engages for latch-clearing firmware). MP audit **35/35** gating cells incl. pin1 + `audio.play(wait=True)` (2026-12-13, pkg `51ec4eae…`).
4. ~~CircuitPython boot~~ — **boots, runs `code.py`, REPL + `_bleio` ON AIR** (Lane G: flash-completion queue + S113 scheduler-wait intercepts `f97575a`; PPI fixed channels 20–31 + tick_n slicing + CPU nested-return fix `0b4f13a`, merged `952689a`). Advertising TX packets observed on air, scan completes with real GAP TIMEOUT; `connect` timeout is delivered correctly by the engine (the subsequent raise is a CP guest-side uninitialized-handle read). CP formal pace gate not run (scheduler tick now runs via the same fixed-channel path). QSPI CINSTRCONF encodings verified vs PS/SVD/nrfx (Lane D) though no QSPI consumer at CP boot.
5. **Light-level accuracy** — RC discharge stimulus + PPI capture implemented and capture-verified (CC1 ≈ modelled rise); MP guest still returns 2 invariant across τ/slices — its render-time CC1 read does not observe captures as the CODAL-master formula predicts (binary-verified formula at `0x218ba` reads CC[1]; discrepancy needs deeper RE). Touch logo capacitive sensing works (MP `is_touched` False/True by host τ).
6. **RAM percentiles** — measured points so far: Node boot+exec probe peak RSS 98 MB (`/usr/bin/time -v`, MP boot + 10 REPL execs, 7.3 s wall); engine target idle ≤256 MB holds for headless cells. Browser worker percentiles per cell type still to measure (Phase 2, one chromium page, >1 GB renderer abort).
7. **Frontend integration (Phase 2)** — MakeCode compile path (browser pack vs backend), bluetooth/radio two-board cells, CircuitPython env packaging (`code.py` via the MicroPython packaging path), catalog/runner wiring for `circuitpython` env.
8. **Explicitly not emulated** — SWD/J-Link debug access; USB host mode (USBD is device-only, as silicon); QSPI memory-mapped XIP window `@0x12000000` (indirect DMA/custom paths only, see QSPI section); ITM/SWO trace export (stimulus console only); KL27 USB mass-storage drag-drop + CDC relay (host/frontend model in `kl27.js`, not engine core); battery fuel gauge (no such hardware on nRF52833 — supply is POFWARN-threshold only).

## Security notes

- Firmware images are parsed host-side (Intel HEX → flash image + UICR words): addresses are bounds-checked against the 512 KB flash window in the reference harnesses and in the frontend runner (`a < img.length` guard; UICR bytes routed to a map, never flash). Hex-record declared lengths drive bounded loops over the input text; malformed records degrade to skipped/zero bytes, not out-of-bounds writes. No checksum validation (integrity is only as good as the source file — treat firmware files as trusted code, they run as guest code in the sandbox).
- CircuitPython firmware provenance: downloaded 2026-12-11 from `downloads.circuitpython.org` (Adafruit CDN, S3/CloudFront), sha256 above. No signature is published for the combined hex (Adafruit publishes MD5/SHA256 checksums per release directory; treat the recorded sha256 as the pin). Supply-chain risk: a compromised CDN object would execute as guest firmware inside the WASM sandbox only — the engine core never touches host DOM/network/files (frozen v1 contract, `demo/API.md`), so blast radius is the emulator instance.
- BLE/GATT/SMP host functions validate lengths/ranges (passkey digits, P-256 on-curve check, keyset sizes) per `demo/API.md`; malformed guest writes return `NRF_ERROR_*` codes, not panics (cargo BLE suites exercise malformed-input paths). Event-payload writes to guest RAM are bounded by the FlatMemory model (unmapped accesses latch a BusFault, never panic the host).
- **Fixed (MED): NVMC erase staging bounds.** Guest-controlled ERASEPAGE values outside the 512 KB flash previously staged unchecked; the lazy-erase slice in the memory layer would then panic (wasm trap = instance denial of service) on the next flash access. Staging now requires the page inside flash, and the lazy erase is bounds-checked defense-in-depth (`erasepage_out_of_flash_refused` regression test, commit `df51719`).
- **Fixed (LOW, RAM): PC trace buffer bound.** `TRACE_BUF` grew unbounded while tracing was enabled (~256 MB/s at full speed). Capped at 2²⁰ entries with oldest-half drop (commit `df51719`). The MMIO trace is already a bounded 4096-entry ring.
- **LOW (documented contract): UART output accumulation.** Guest TX bytes accumulate in a host-side string until the host drains it (`get_uart_output` take semantics). Bounded in practice by per-slice production (hosts drain every tick); a host that steps without draining grows memory linearly with guest output. No engine-side cap (dropping mid-stream would corrupt serial consumers worse than the memory cost).
- **LOW (frontend, Phase 2 hardening):** the runner fetches fixed-firmware URLs from board attributes without scheme restriction. Board files are user-owned project content (same trust domain), but Phase 2 should restrict `firmware`/`bleBridge` URLs to same-origin paths / explicit ws schemes.
