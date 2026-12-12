# OpenHW Integration Status — micro:bit V2 engine

Status at stop (2026-12-12, main-session STOP ALL WORK). This file is the
handoff record: what is integrated where, what is proven, what is missing,
and the exact resume steps. Detail lives in `FEATURES.md` (support matrix +
per-subsystem evidence) and `STATUS.md` (owner build log, upstream).

## HEAD commits per repo

| Repo | Worktree | Branch | HEAD |
|---|---|---|---|
| Engine (this repo) | `wt-microbit-eng` | `test/microbit-engine` | `7e2ceba` docs: FEATURES final verdicts |
| Frontend | `wt-microbit` | `test/microbit-integrate` | `ed47aa3b` mirror pkg ab35398c (on integrated md `068a345a`) |
| Engine owner main clone | `~/Documents/microbit-v2` | `master` | **dirty, untouched by this work** (pre-existing owner WIP: BLE/boot-chain fixes in `cpu/`, `clock_nrf`, `lib.rs`, demo files — see Blockers) |

Engine branch history (newest first, abridged):
`7e2ceba` FEATURES final · `27a963f` QSPI LFEN long custom staging ·
`e145f48` QSPI short custom (JEDEC) · `acd63cf` PWM revert to instant ·
`e2ced51` audit pin1 dump · `5c4c332` timed PWM (superseded by `acd63cf`) ·
`15c2f6c` FEATURES compass evidence · `0e9b837` FEATURES batch10 ·
`d091e86` LSM303 DRDY both-read · `87ac6a3` pkg fc7e2f79 ·
`9b4151b` GPREGRET POR=0 · `46f2270` audit reorder ·
`f1b4714` periph2 SAADC RESULT staging · `0627b5f` periph2 SAMPLE fix ·
`705cf7e` SAADC BUSY=converting · `b9024d9` pkg 259f0350 ·
`045e563` FEATURES security · `df51719` NVMC bounds + trace cap ·
`7536dbc`/`7642108` wipcheckpoints · `3cf02ba` DRDY per-sample ·
`691e491` MP audit + pace harness · `8a2db99` PWM SEQ0 counting ·
`bfc9a9a` LSM accel scaling · `b3515f4` pace-gate peripheral fixes ·
base `1ae38ff` (owner master at fork time).

Commits since the push to origin `test/microbit-engine` (@`0e9b837`):
`15c2f6c`, `5c4c332`, `e2ced51`, `acd63cf`, `e145f48`, `27a963f`, `7e2ceba`
(local only, **not pushed** — main merges).

## Integrated status

- **Frontend md** (`068a345a`, pushed by main): contains FE mirror of pkg
  `fc7e2f79…` (pace fixes) via `22b2f9a2`, ff-merged by main. The newer
  engine pkg **`ab35398c…`** (QSPI CINSTR short+long) is mirrored only in
  `wt-microbit` @`ed47aa3b` — **not yet merged to md**.
- **Engine branch** pushed to origin `test/microbit-engine` @`0e9b837`.
  **Master merge deferred**: the owner main clone
  (`~/Documents/microbit-v2`, branch `master`) carries uncommitted owner WIP
  (CPU thaw/boot-chain fixes in `src/cpu/{mod,thumb,tests}.rs`, `lib.rs`
  reset_cpu NVIC/VTOR/MWU reset + subword-write preserves, `clock_nrf`
  GPREGRET, demo BLE files, STATUS/plan/agent docs). Merging
  `test/microbit-engine` into that dirty tree was explicitly out of bounds
  this session ("NEVER touch that main worktree"). Merge needs owner WIP
  committed/stashed first; expected conflicts are small (our changes do not
  overlap the owner's CPU/boot files except `lib.rs` step wrapper (reverted,
  clean) and `clock_nrf.rs` GPREGRET line (same fix independently in owner
  WIP — take either, values identical 0x00)).
- Frontend mirrors (in `wt-microbit` @`ed47aa3b`, sha256 `ab35398c…` wasm ×3,
  glue `9a50c29f…` ×2): `src/worker/engines/microbit/`,
  `public/wasm/`, `public/vendor/board-engines/microbit/`.
  Unit pin in `tests/unit/worker/microbit-engine-pair.test.mjs` updated.
- Firmware in FE: `public/firmware/microbit/micropython-microbit-v2.1.2.hex`
  (pre-existing) + `circuitpython-microbit_v2-10.3.2.combined.hex` (added,
  sha256 `8608d187…44c`).

## Working & proven

- **Pace gate PASS (MicroPython)**: 60 s windows at 1× (finalErr 0.009–0.017%,
  slopeErr ≤0.012%) and 2× (finalErr 0.03–0.052%, slopeErr ≤0.015%), guest-tick
  vs instruction-count ≤0.006%. Harness: `demo/parts/ble_lang/run_pace.mjs`.
  Frontend runner pacing fixed to match (was ~1/64×): 64 MHz budgets +
  MP 20k-slice bench loop; MP e2e cell passes at correct pace.
- **MicroPython matrix**: audit 31/32 gating cells (`run_mpy_audit.mjs`) —
  display, buttons, accel values/tilt/freefall/shake, temperature, pins
  digital + analog pin0, radio TX, `audio/music wait=False`, mic
  `sound_level`, sleep timing, module inventory (music/neopixel present,
  bluetooth absent proven).
- **Pin-switch FIXED in isolation**: SAADC BUSY=converting + retrigger-ignore
  (`705cf7e`); `probe_pinsw` AN1 completes after pin0 (×2 runs).
- **MakeCode engine presets**: 9/9 exact lit-sets (`run_mc_matrix.mjs`).
- **BLE**: engine S132 SVC face (67 SVCs) + virtual air + Bumble bridge +
  raw-SMP ABI — owner suites + pre-existing FE cells (not rerun this session).
- **Security fixes**: NVMC ERASEPAGE out-of-flash staging trap (MED, fixed +
  regression test); PC trace buffer cap. Cargo **292/292** (`-j2`).
- **Frontend integration**: build green, engine-pair unit 4/4, one MP e2e
  cell PASS (serial READY+TICK×5, LED lit, matrixLitUnion=7).

## Missing features — NEXT (prioritized)

1. **Audio `wait=True` completion** — CODAL speaker streaming stalls after
   first buffer pair under instant completion; timed/deferred-restart
   variants deterministically HardFault the synth pull at restart refill
   (FAULTCAP: stackedPC in RAM sample buffer, BFAR=sample data as pointer).
   Needs a cadence-faithful SEQEND/LOOPSDONE model whose restart refill
   interleaves with the guest's ManagedBuffer pool lifecycle.
   Current shipped model: instant + pair auto-chain (`acd63cf`), stalls safely.
2. **Compass `heading()` calibration entry wait** — mag delivery fixed
   (both-read DRDY, `d091e86`; 34 reads at entry), then zero mag reads while
   accel flows (2442) and guest cycles `wait_ms` in calibration loop
   (stacked return `0x2473b`). Next probe: register dump (r6/r7/r5/r10/r11)
   at timeout + MakeCode `input.compassHeading()` cross-check.
3. **Pin-switch long-run wedge** — back-to-back switch PASS (probe ×2);
   audit long-run sequence (continuous PPI scan + mic/audio cells between)
   still deadlocks in ADC disable spin. Hypothesis: END-handler immediate
   re-SAMPLE closes the BUSY==0 window the spin must observe. Audit-context
   register dump added (`PIN1DUMP`), rerun pending.
4. **CircuitPython boot** — guest SYSRESET-loops before USBD enable in both
   direct and MBR→SD chain boots (DFU-entry sequences at `0x28e40`/
   `0x4524a`/`0x436e6`: NVMC→UICR PSELRESET→SYSRESET; then supervisor halt
   loop `0x43702` after ~2 s). GPREGRET POR fix + host GPREGRET-clear +
   QSPI short/long custom instructions implemented — insufficient. Next:
   stacked-return trace at reset#3 (the post-Serial-setup fatal), SD-enable
   SVC routing audit, SFDP content for long-mode reads.
5. **Phase 2 sweep leftovers**: MakeCode frontend compile cells (TS/Blocks
   → hex end-to-end, bluetooth + radio two-board), CP simulator cells
   (blocked on #4), full microbit e2e suite rerun on final pkg.
6. **RAM percentiles**: worker RSS baselines per cell type not yet measured
   (direction: engine idle ≤256 MB, full sim page + run ≤1.5 GB peak).

## Deferred testing

Component re-test is **deferred until the engine matures** (user directive):
the full Playwright microbit suite (BLE multi-device, physics, SMP, NFC,
I2S, SPI/I2C host cells) has **not** been rerun on pkg `ab35398c`. Only
`microbit-micropython` cell 1 ran (PASS) plus the engine-pair unit test.
Rerun the suite after items 1–4 land, one spec at a time (`--workers=1`).

## Exact resume steps

1. RAM gate: `free -h` available ≥3GB before any heavy spawn (cargo -j2).
2. Re-apply/verify: `git -C wt-microbit-eng status` clean except untracked
   `demo/parts/pkg-test-handshake/`; HEAD should be ≥ `7e2ceba`.
3. Audio: rerun `/tmp/opencode/probe_audio_fresh.mjs` (fault-cap) after any
   PWM model change; success = `AUDWAITOK` + AUD2OK x3 runs, zero BusFault.
4. Compass: rerun `/tmp/opencode/probe_compass.mjs` (HDGREGS dump added);
   success = `HDG <0..359>` returns + HDG2/HDG3 differ by ~90° on field rotate.
5. Pin-switch: `node demo/parts/ble_lang/run_mpy_audit.mjs` — pin1 cell PASS
   (register dump on failure); keep `probe_pinsw` PASS as regression guard.
6. CP: `CP_VARIANT=chain node /tmp/opencode/probe_cp2.mjs <hex> 40000` —
   success = USBD EN=1 + USBHOST enumeration lines + CDC REPL `42`.
7. Pace: `PACE_DUR_MS=60000 PACE_SPEED={1,2} node demo/parts/ble_lang/run_pace.mjs`
   (already PASS; rerun only if clock models change).
8. Phase 2: merge md → `test/microbit-integrate`, mirror pkg (sha proof ×5),
   `npm run build` (revert `public/version.json`), run e2e cells one file at
   a time on :5224 (one page, workers=1, abort renderer >1GB).

## Blockers

- **Owner main clone dirty** (`~/Documents/microbit-v2`): engine master merge
  deferred until owner commits/stashes their CPU/boot WIP. Do not touch that
  worktree from this session.
- **Audio pool desync** under every restart variant tried (timed cadence,
  deferred-on-clear, deferred-on-tick) — completion needs a refill-interleave
  model not yet found; safe-stall shipped meanwhile.
- **CP DFU-entry reset loop** before USBD enable (mechanism candidates:
  SD-enable SVC return path, FS mount via long-mode QSPI/SFDP content).
- **Host RAM pressure** (other lanes): all heavy work gated on `free` ≥3GB;
  several session interruptions were crash-related (GPU driver, not load
  from this work — no chromium launched by this session except one e2e cell).
