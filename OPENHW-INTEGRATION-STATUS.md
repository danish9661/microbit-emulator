# OpenHW Integration Status — micro:bit V2 engine

Status at stop (2026-12-12, main-session STOP ALL WORK). This file is the
handoff record: what is integrated where, what is proven, what is missing,
and the exact resume steps. Detail lives in `FEATURES.md` (support matrix +
per-subsystem evidence) and `STATUS.md` (owner build log, upstream).

## HEAD commits per repo

| Repo | Worktree | Branch | HEAD |
|---|---|---|---|
| Engine (this repo) | `wt-microbit-eng` | `test/microbit-engine` | `895ef9c` docs+pkg ee10d9ea (after Lane B/C merges `7484245`/`6f1cd0a`) |
| Frontend | `wt-microbit` | `test/microbit-integrate` | `4cb612de` mirror pkg ee10d9ea (on integrated md merges incl. `5358ccd5`) |
| Engine owner main clone | `~/Documents/microbit-v2` | `master` | **dirty, untouched by this work** (pre-existing owner WIP: BLE/boot-chain fixes in `cpu/`, `clock_nrf`, `lib.rs`, demo files — see Blockers) |

Engine branch history (2026-12-12 multi-lane session, newest first):
`895ef9c` docs+pkg ee10d9ea · `6f1cd0a` merge Lane C (CP boot) ·
`794092b` INTENCLR readbacks · `a2fbb5b`/`ddd543c` SD fall-through ·
`04e1267` CP S113 aliases · `e9b5616` SVC0x12 fall-through ·
`8611635` USER_MEM_REPLY handles · `904748b` sub-word MMIO lanes ·
`7484245` merge Lane B (compass+pin-switch) · `3c88fe4` FEATURES update ·
`0ca904b` PPI TIMER pulse dispatch · `9208e8a` SAADC BUSY window ·
`4baa114` LSM303 DRDY burst-clear + compass dwell cell ·
`970815b` OPENHW handoff (stop-all-work) · `7e2ceba` FEATURES final ·
`27a963f` QSPI LFEN long custom staging ·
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
`15c2f6c` … `895ef9c` (local only, **not pushed** — main merges).
Lane worktrees (both merged, clean): `wt-microbit-eng-b`
(`test/microbit-compass-pinsw`, tip `2a8948f` duplicate PPI fix superseded
by `0ca904b`) and `wt-microbit-eng-c` (`test/microbit-cpboot`, tip
`794092b`, merged via `6f1cd0a`).

## Integrated status

- **Frontend md** (`068a345a`, pushed by main): contains FE mirror of pkg
  `fc7e2f79…` (pace fixes) via `22b2f9a2`, ff-merged by main. Engine pkg
  **`667816d8…`** (2026-12-13: Lane G merge — PPI fixed channels 20–31
  (CP/S113 on-air `_bleio` measured), tick_n slicing, CPU nested-return
  fix; hot-loop micro-opts; bounded stuck-latch PPI pulse (MP audit
  35/35 incl. pin1); GPIO RC-decay stimulus + GPIOTE-edge synchronous
  PPI dispatch (touch logo discriminates; light capture verified,
  guest level calibration outstanding); cargo 320/320) supersedes
  `51ec4eae…` — mirror to `wt-microbit` next (wasm ×2 + glue ×2 + unit
  pin), **not yet merged to md**; md merge is main's step.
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
- Frontend mirrors (in `wt-microbit` @`4cb612de`, sha256 `ee10d9ea…` wasm ×2,
  glue `9a50c29f…` ×2 unchanged): `src/worker/engines/microbit/` (glue),
  `public/wasm/`, `public/vendor/board-engines/microbit/`.
  Unit pin in `tests/unit/worker/microbit-engine-pair.test.mjs` updated (4/4 PASS).
- Firmware in FE: `public/firmware/microbit/micropython-microbit-v2.1.2.hex`
  (pre-existing) + `circuitpython-microbit_v2-10.3.2.combined.hex` (added,
  sha256 `8608d187…44c`).

## Working & proven

- **Pace gate PASS (MicroPython)**: 60 s windows at 1× (finalErr 0.009–0.017%,
  slopeErr ≤0.012%) and 2× (finalErr 0.03–0.052%, slopeErr ≤0.015%), guest-tick
  vs instruction-count ≤0.006%. Harness: `demo/parts/ble_lang/run_pace.mjs`.
  Frontend runner pacing fixed to match (was ~1/64×): 64 MHz budgets +
  MP 20k-slice bench loop; MP e2e cell passes at correct pace.
- **MicroPython matrix**: audit-minus-audio 33/34 gating cells
  (`run_mpy_audit.mjs`) — display, buttons, accel values/tilt/freefall/shake,
  temperature, pins digital + analog pin0 **and pin1**, compass `heading()`
  dwell calibration (HDG2 270→HDG3 360), radio TX, mic `sound_level`, sleep
  timing, module inventory (music/neopixel present, bluetooth absent proven).
  Full-audit order: 26/33 — cascades from a pre-existing audio-cell heap
  wedge at `audio.play(wait=False)` (reproduced identically on baseline pkg
  `ab35398c…`; heap free-list walk `0x50310`, pc in synth memset `0x57039`).
- **Pin-switch FIXED long-run (clean context)**: SAADC BUSY-after-TACQ window
  (`9208e8a`); PPI per-match pulse dispatch was implemented (`0ca904b`) then
  reverted — it wedges CODAL display boot (matrix all-dark, bisected).
  Audit-minus-
  audio 33/34 on the final pkg; full-audit pin1 is blocked guest-side by
  `music.play` never finishing (item 1 family; SAADC chain itself verified
  working in audit context, Lane E).
- **Compass FIXED**: calibration needs all 25 tilt-cursor cells (planar
  drive reaches 16 — probe flaw, not delivery); dwell drive completes,
  HDG Δ90° verified (`4baa114` audit gating cell).
- **CPU tail-chain rule fixed**: `exception_return` now chains only to a
  pending exception of priority ≥ the returning handler's (was: any
  pending, incl. PendSV onto a thread-return frame → fiber-frame unstack;
  regression `tail_chain_skips_lower_priority_pending`, cpu 125/125).
- **CircuitPython boots**: banner + idle in chain and direct modes, no
  resets after DFU pair (five measured SVC/MMIO blockers fixed,
  `904748b`–`794092b`); re-confirmed on merged pkg `ee10d9ea…` (banner by
  vt2500, IPR22 `0xc0` preserved). QSPI/USBD measured never touched by CP
  boot on this board (KL27 owns USB); `_bleio` blocked at workflow idle.
- **MakeCode engine presets**: 9/9 exact lit-sets (`run_mc_matrix.mjs`).
- **BLE**: engine S132 SVC face (67 SVCs) + virtual air + Bumble bridge +
  raw-SMP ABI — owner suites + pre-existing FE cells (not rerun this session).
- **Security fixes**: NVMC ERASEPAGE out-of-flash staging trap (MED, fixed +
  regression test); PC trace buffer cap. Cargo **302/302** (`-j2`, merged tree).
- **Pace (2026-12-12 evening reruns)**: host-throughput-bound under multi-lane
  load (slope ~1.2× at 2× setting, baseline pkg identical; guest-tick vs VT
  0.003–0.006% in all runs — clock model exact). Clean-load PASS above stands;
  re-run in a quiet window to refresh.
- **Frontend integration**: build green, engine-pair unit 4/4, one MP e2e
  cell PASS (serial READY+TICK×5, LED lit, matrixLitUnion=7).

## Missing features — NEXT (prioritized)

1. **Audio `wait=True` completion** — timed+gated PWM model implemented and
   unit-proven (cargo 8/8, periph2 PASS), then reverted: live fault is a CPU
   exception-return tail-chain→PendSV fiber-frame unstack at first SEQEND
   return (handler stack/LR intact at pop; unstack reads xPSR=0 fiber frame,
   PC=sample buffer). Needs owner-layer `src/cpu/` exception-model work
   (AGENTS.md-locked). Shipped: instant + pair auto-chain (`acd63cf`), stalls
   safely. Separate: full-audit audio heap wedge at `wait=False`
   (baseline-reproduced) needs heap-walk diagnosis.
2. ~~Compass `heading()`~~ — **fixed** (25-cell dwell calibration, Δ90°).
3. ~~Pin-switch long-run wedge~~ — **fixed** (SAADC BUSY window + PPI pulse
   dispatch; AN1 128 audit-context).
4. ~~CircuitPython boot~~ — **boots to banner + idle** (chain+direct).
   Remaining: progress past workflow idle needs BLE-central/KL27 event
   (frontend/bridge); `_bleio` table + CP pace follow. QSPI CINSTRCONF
   LENGTH encoding guest-unverified (no QSPI consumer at CP boot; engine
   returns LENGTH−1 data bytes — re-verify vs PS/nrfx if a consumer appears).
   Watch item: svc16/VTOR SD fall-through — MP direct-app unaffected
   (verified); MakeCode BLE via engine virtual-air in chain-boot style
   firmware would now use in-flash SD instead — discriminator refinement
   (SD-version probe) is a follow-up if FE BLE cells regress.
5. **Phase 2 sweep leftovers**: MakeCode frontend compile cells (TS/Blocks
   → hex end-to-end, bluetooth + radio two-board), CP simulator cells
   (post-idle workflow), full microbit e2e suite rerun on final pkg `ee10d9ea…`.
6. **RAM percentiles**: Node boot+exec peak RSS 98 MB measured (7.3 s wall);
   browser worker per-cell percentiles still to measure (Phase 2).

## Deferred testing

Component re-test is **deferred until the engine matures** (user directive):
the full Playwright microbit suite (BLE multi-device, physics, SMP, NFC,
I2S, SPI/I2C host cells) has **not** been rerun on pkg `ee10d9ea…`. Only
`microbit-micropython` cell 1 ran (PASS, prior session) plus the engine-pair
unit test (4/4 on `ee10d9ea…`). Rerun the suite after items 1–4 land, one
spec at a time (`--workers=1`). Watch: svc16 SD fall-through (item 4) —
BLE multi-device cells are the regression surface to check first.

## Exact resume steps

1. RAM gate: `free -h` available ≥3GB before any heavy spawn (cargo -j2);
   heavy jobs via the OpenChamber ticket queue (wait→claim in one shell).
2. Re-apply/verify: `git -C wt-microbit-eng status` clean except untracked
   `demo/parts/pkg-test-handshake/`; HEAD should be ≥ `895ef9c`.
3. Audio: rerun `/tmp/opencode/probe_audio_fresh.mjs` (fault-cap) after any
   PWM model change; success = `AUDWAITOK` + AUD2OK x3 runs, zero BusFault.
   Timed-model fault is in CPU exception-return tail-chain (see FEATURES
   Speaker section) — owner `src/cpu/` work first.
4. Compass: audit dwell cell in `run_mpy_audit.mjs` (HDG Δ90°); PASS.
5. Pin-switch: audit-minus-audio AN1 128 PASS; full-audit cascade is the
   audio heap wedge (item 1) — diagnose heap walk `0x50310` next.
6. CP: `CP_VARIANT=chain node /tmp/opencode/probe_cp2_merged.mjs <hex> 20000`
   — banner by vt2500, idle PC `0x2ff9`, no reset#3 (USBD/QSPI untouched
   by design on this board/firmware).
7. Pace: `PACE_DUR_MS=60000 PACE_SPEED={1,2} node demo/parts/ble_lang/run_pace.mjs`
   in a quiet window (load <2); under multi-lane load slope saturates at
   host throughput while guest-tick/VT stays ≤0.006%.
8. Phase 2: merge md → `test/microbit-integrate`, mirror pkg (done
   `4cb612de`, sha proof ×2 wasm + glue ×2), `npm run build` (revert
   `public/version.json`), run e2e cells one file at a time on :5224
   (one page, workers=1, abort renderer >1GB).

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
