use crate::system::{instruction_count, System};
use super::Peripheral;

/// PWM0 0x4001C000 / PWM1 0x40021000 / PWM2 0x40022000 / PWM3 0x4002D000
/// (IRQs 28/33/34/45 per nrf52833.svd). Full SVD face:
///   TASKS_STOP 0x004, TASKS_SEQSTART[n] 0x008+n*4, TASKS_NEXTSTEP 0x010
///   (completes one more period on the active sequence),
///   EVENTS_STOPPED 0x104, EVENTS_SEQSTARTED[n] 0x108+n*4,
///   EVENTS_SEQEND[n] 0x110+n*4, EVENTS_PWMPERIODEND 0x118,
///   EVENTS_LOOPSDONE 0x11C, SHORTS 0x200 (SEQEND0_STOP 0, SEQEND1_STOP 1,
///   LOOPSDONE_SEQSTART0 2, LOOPSDONE_SEQSTART1 3, LOOPSDONE_STOP 4),
///   INTEN 0x300 / SET 0x304 / CLR 0x308 (STOPPED 1, SEQSTARTED0 2,
///   SEQSTARTED1 3, SEQEND0 4, SEQEND1 5, PWMPERIODEND 6, LOOPSDONE 7),
///   ENABLE 0x500, MODE 0x504 (UPDOWN bit0), COUNTERTOP 0x508 (15-bit),
///   PRESCALER 0x50C (3-bit), DECODER 0x510 (LOAD 1:0, MODE bit8),
///   LOOP 0x514 (CNT 15:0), SEQ[n].PTR 0x520+0x20n / CNT +4 /
///   REFRESH +8 / ENDDELAY +0xC (SVD SEQ cluster dimIncrement 0x20;
///   CODAL fillBuffer @0x2861a computes base+slot<<5+0x520, its
///   constructor @0x284e4 clears SEQ1 REFRESH/ENDDELAY at 0x548/0x54C),
///   PSEL.OUT[4] 0x560+4n.
/// Playback completion models differ per instance (no waveform RAM
/// handle in either; durations come from SEQ.CNT x the PWM period):
/// - PWM1 (CODAL speaker): TIMED, latched. TASKS_SEQSTART[n] latches
///   SEQSTARTED now and snapshots SEQ[n].CNT into an anchored deadline
///   (start + CNT periods); SEQEND[n] latches only when that deadline
///   passes (pumped from tick() and EVENT-register reads, one sequence
///   completion per advance so the guest refill IRQ always runs
///   between completions). SEQ0->SEQ1 pair chaining snapshots SEQ1's
///   registers at SEQ0's end; LOOP repetitions / LOOPSDONE and its
///   SEQSTARTn short snapshot SEQ0 at the pair end — exactly the
///   windows in which CODAL's handler (@0x53222: SEQEND0 -> fillBuffer
///   slot0 @0x285b4, then clear; SEQEND1 -> fillBuffer slot1, then
///   clear) rewrites the *other* slot's SEQ.PTR/CNT while a sequence
///   plays. The previous instant/fire-on-clear restarts (and the
///   recorded-only stall) all desynced its ManagedBuffer pool or
///   tail-chained the handler, because SEQEND relatch raced the
///   thread still returning from tryPull's TASKS_SEQSTART0 write
///   (@0x531d8) instead of arriving one buffer later (measured:
///   256-sample buffers at TOP=363/PSC=0 = 371712 core ticks).
/// - PWM0/2/3 (display brightness etc.): instant task-quantum
///   completion (SEQSTARTx latches SEQEND immediately; pair/SEQ0-only
///   completions count LOOP repetitions; repetitions remaining and
///   LOOPSDONE_SEQSTARTn shorts arm a pending_restart fired when the
///   guest clears the matching SEQEND event — their drivers require
///   fire-on-clear for continuous SEQ playback, MakeCode matrix
///   measured all-dark recorded-only 2026-12-13).
/// SHORTS: SEQENDn_STOP and LOOPSDONE_STOP halt with STOPPED
/// immediately; LOOPSDONE_SEQSTARTn restarts deferred as above. NEXTSTEP on the active (or most
/// recent) sequence latches another SEQEND+PWMPERIODEND; on idle it
/// is a no-op. SEQ/PSEL registers store for readback (waveform bytes
/// stay driver-side, like every DMA pump; duty readback is the
/// host-fed observe_seq_word path).
pub struct PwmNrf {
    irq: i32,
    enabled: bool,
    ev_stopped: bool,
    ev_seqstarted: [bool; 2],
    ev_seqend: [bool; 2],
    ev_periodend: bool,
    ev_loopsdone: bool,
    intenset: u32,
    shorts: u32,
    mode: u32,
    countertop: u32,
    prescaler: u32,
    decoder: u32,
    loopcnt: u32,
    loop_remaining: u32,
    active_seq: Option<usize>,
    /// Most recently started sequence (NEXTSTEP steps it even after an
    /// instant completion, per the blinky/periph2_nrf firmware contract).
    last_seq: Option<usize>,
    /// Deferred pair/SEQ0 restart (instant instances only; armed by
    /// loop accounting, fired on the guest's SEQEND-clear refill).
    pending_restart: Option<usize>,
    /// Speaker instance (PWM1): timed latched playback (see model doc).
    /// Other instances keep instant completion + fire-on-clear.
    timed: bool,
    /// Timed playback deadlines (core ticks, anchored at the previous
    /// sequence's scheduled end so host slice latency cannot drift or
    /// collapse the guest's refill window). u64::MAX while idle.
    seq_end_at: u64,
    next_period_at: u64,
    seq_ptr: [u32; 2],
    seq_cnt: [u32; 2],
    seq_refresh: [u32; 2],
    seq_enddelay: [u32; 2],
    pselout: [u32; 4],
    /// Host-observed SEQ compare word for OUT channel 0, as basis points
    /// (0..10000). The waveform bytes stay driver-side (see the model
    /// comment above — sys() has no guest-RAM handle), so the host pump
    /// feeds each SEQ word via observe_seq_word() after mem_read(SEQ.PTR).
    /// Sticky: TASKS_STOP / new SEQSTART do not clear it.
    duty_bp: u32,
}

impl PwmNrf {
    pub fn new(name: &str) -> Option<Box<dyn Peripheral>> {
        let irq = match name {
            "PWM0" => 28,
            "PWM1" => 33,
            "PWM2" => 34,
            "PWM3" => 45,
            _ => return None,
        };
        Some(Box::new(Self {
            irq, enabled: false, ev_stopped: false,
            ev_seqstarted: [false; 2], ev_seqend: [false; 2],
            ev_periodend: false, ev_loopsdone: false, intenset: 0, shorts: 0,
            mode: 0, countertop: 0, prescaler: 0, decoder: 0, loopcnt: 0,
            loop_remaining: 0, active_seq: None, last_seq: None,
            pending_restart: None, timed: name == "PWM1",
            seq_end_at: u64::MAX, next_period_at: u64::MAX,
            seq_ptr: [0; 2], seq_cnt: [0; 2], seq_refresh: [0; 2],
            seq_enddelay: [0; 2], pselout: [0xFFFF_FFFF; 4],
            duty_bp: 0,
        }))
    }
    fn fire(&self, sys: &System, bit: u32) {
        if self.intenset & bit != 0 {
            sys.p.nvic.borrow_mut().set_intr_pending(self.irq);
        }
    }
    /// Latch one sequence completion: SEQEND[n] + PWMPERIODEND (+IRQs),
    /// then consume the SHORTS in order (SEQENDn_STOP halts with STOPPED;
    /// LOOP accounting happens at the pair level in seqstart()).
    fn seq_end(&mut self, sys: &System, n: usize) {
        self.ev_seqend[n] = true;
        self.fire(sys, 1 << (4 + n));
        self.ev_periodend = true;
        self.fire(sys, 1 << 6);
        if self.shorts & (1 << n) != 0 {
            // SEQENDn_STOP: halt with STOPPED.
            self.active_seq = None;
            self.ev_stopped = true;
            self.fire(sys, 1 << 1);
        }
    }
    /// Consume the LOOPSDONE SHORTS after LOOPSDONE latches. Single-pass
    /// via the chaining guard (silicon re-pulses per completion and would
    /// loop forever on LOOPSDONE_SEQSTARTn with CNT==0 — the emulator
    /// terminates instead; documented divergence, same as RADIO cascade).
    /// LOOPSDONE shorts at exhaustion: STOP halts now; SEQSTARTn
    /// restarts arm pending_restart here (instant instances; the
    /// timed instance uses loopsdone_timed instead).
    fn loopsdone_fire(&mut self, sys: &System, restart_seq: usize) {
        self.ev_loopsdone = true;
        self.fire(sys, 1 << 7);
        if self.shorts & (1 << 4) != 0 {
            self.active_seq = None;
            self.ev_stopped = true;
            self.fire(sys, 1 << 1);
        } else if self.shorts & (1 << (2 + restart_seq)) != 0 {
            // LOOPSDONE_SEQSTARTn short armed: restart armed; the cadence
            // timer starts at the guest's SEQEND clear (refill point).
            self.pending_restart = Some(restart_seq);
        }
    }
    /// Start sequence n: latch SEQSTARTED + instant SEQEND completion
    /// (task-quantum semantics), then loop accounting. Pair mode
    /// (SEQ1.CNT>0): SEQ0 completion auto-starts SEQ1 (hardware pair
    /// playback); SEQ1 completion counts one repetition. SEQ0-only
    /// streaming (SEQ1 unused + LOOP.CNT>0 + LOOPSDONE_SEQSTART0 short)
    /// counts SEQ0 completions. Manual
    /// pair semantics otherwise (SEQSTARTx loads/drains the count,
    /// blinky/periph2_nrf contract). Repetitions remaining (or a
    /// LOOPSDONE_SEQSTART short at exhaustion) arm pending_restart,
    /// fired from tick() one buffer duration after the guest clears
    /// the matching SEQEND event in its refill IRQ (see write()/tick()).
    fn seqstart(&mut self, sys: &System, n: usize) {
        self.active_seq = Some(n);
        self.last_seq = Some(n);
        self.ev_seqstarted[n] = true;
        self.fire(sys, 1 << (2 + n));
        self.seq_end(sys, n);
        if self.shorts & (1 << n) != 0 {
            return; // SEQENDn_STOP halted with STOPPED (seq_end set it)
        }
        if n == 0 && self.seq_cnt[1] > 0 {
            self.seqstart(sys, 1); // pair: SEQ1 follows SEQ0 automatically
            return;
        }
        let streaming_seq0 = n == 0 && self.seq_cnt[1] == 0 && (self.shorts & (1 << 2)) != 0;
        if self.loopcnt == 0 {
            // play-once: done after this (final) sequence
            if streaming_seq0 || n == 1 {
                self.loopsdone_fire(sys, 0);
            } else if n == 0 {
                // manual play-once SEQ0: LOOPSDONE at completion (legacy)
                self.ev_loopsdone = true;
                self.fire(sys, 1 << 7);
                if self.shorts & (1 << 4) != 0 {
                    self.active_seq = None;
                    self.ev_stopped = true;
                    self.fire(sys, 1 << 1);
                }
            }
            return;
        }
        if streaming_seq0 {
            if self.loop_remaining == 0 {
                self.loop_remaining = self.loopcnt;
            }
            self.loop_remaining -= 1;
            if self.loop_remaining == 0 {
                self.loopsdone_fire(sys, 0);
            } else {
                self.pending_restart = Some(0);
            }
        } else if n == 1 {
            if self.loop_remaining == 0 {
                self.loop_remaining = self.loopcnt;
            }
            self.loop_remaining -= 1;
            if self.loop_remaining == 0 {
                self.loopsdone_fire(sys, 0);
            } else {
                self.pending_restart = Some(0);
            }
        } else {
            // manual pair semantics: SEQ0 (re)loads the count
            self.loop_remaining = self.loopcnt;
        }
    }
    /// One PWM period in core ticks: COUNTERTOP PWM ticks (x2 in
    /// UpAndDown), PWM tick = 4<<PRESCALER core ticks (16 MHz HFCLK
    /// from the 64 MHz core). Matches freq_hz's period definition.
    fn period_core_ticks(&self) -> u64 {
        let top = (self.countertop & 0x7FFF) as u64;
        if top == 0 { return 0; }
        let ticks = if self.mode & 1 == 1 { top * 2 } else { top };
        ticks * (4u64 << (self.prescaler & 7))
    }
    /// Timed start of sequence n anchored at `anchor`: SEQSTARTED now,
    /// SEQ.PTR/CNT snapshot into the deadline (guest rewrites of the
    /// registers during playback — the CODAL refill of the *other*
    /// slot — take effect at the next start of that sequence, never
    /// mid-sequence). Zero-length sequences complete at once (bounded
    /// cascade; silicon would spin hardware on CNT==0 + LOOPSDONE
    /// short, the model terminates instead).
    fn seqstart_timed_at(&mut self, sys: &System, n: usize, anchor: u64, depth: u32) {
        self.active_seq = Some(n);
        self.last_seq = Some(n);
        self.ev_seqstarted[n] = true;
        self.fire(sys, 1 << (2 + n));
        let dur = self.seq_cnt[n] as u64 * self.period_core_ticks();
        if dur == 0 {
            if depth > 4 {
                self.active_seq = None;
                self.seq_end_at = u64::MAX;
                self.next_period_at = u64::MAX;
                return;
            }
            self.complete_timed(sys, n, anchor, depth + 1);
            return;
        }
        self.seq_end_at = anchor.wrapping_add(dur);
        let p = self.period_core_ticks();
        self.next_period_at = if p > 0 { anchor.wrapping_add(p) } else { u64::MAX };
    }
    /// Timed sequence n reached its anchored end: SEQEND[n] (+STOP
    /// short), then the hardware chain snapshot at this moment —
    /// SEQ1 if SEQ1.CNT>0 (pair), else LOOP accounting: repetitions
    /// remaining restart SEQ0 anchored at the end; exhaustion latches
    /// LOOPSDONE and its SEQSTARTn short restarts anchored there.
    /// The guest's SEQEND refill IRQ runs after this returns (IRQ
    /// delivery is sequential), inside the next sequence's window.
    fn complete_timed(&mut self, sys: &System, n: usize, anchor: u64, depth: u32) {
        self.active_seq = None;
        self.seq_end_at = u64::MAX;
        self.next_period_at = u64::MAX;
        self.seq_end(sys, n);
        if self.shorts & (1 << n) != 0 {
            return; // SEQENDn_STOP halted with STOPPED (seq_end set it)
        }
        if n == 0 && self.seq_cnt[1] > 0 {
            self.seqstart_timed_at(sys, 1, anchor, depth);
            return;
        }
        // LOOP accounting mirrors the instant path's manual-pair
        // contract (periph2_nrf firmware): a manual SEQ0 completion
        // (SEQ1 unused, no LOOPSDONE_SEQSTART0 streaming short) only
        // (re)loads the count — LOOPSDONE waits for the SEQ1 half;
        // SEQ0-only streaming (the CODAL speaker signature when SEQ1
        // is empty) and SEQ1 completions count repetitions.
        let streaming_seq0 = n == 0 && self.seq_cnt[1] == 0 && (self.shorts & (1 << 2)) != 0;
        if self.loopcnt == 0 {
            if streaming_seq0 || n == 1 {
                self.loopsdone_timed(sys, anchor, 0, depth);
            } else {
                // manual play-once SEQ0: LOOPSDONE latch only (legacy)
                self.ev_loopsdone = true;
                self.fire(sys, 1 << 7);
                if self.shorts & (1 << 4) != 0 {
                    self.ev_stopped = true;
                    self.fire(sys, 1 << 1);
                }
            }
            return;
        }
        if streaming_seq0 || n == 1 {
            if self.loop_remaining == 0 {
                self.loop_remaining = self.loopcnt;
            }
            self.loop_remaining -= 1;
            if self.loop_remaining == 0 {
                self.loopsdone_timed(sys, anchor, 0, depth);
            } else {
                self.seqstart_timed_at(sys, 0, anchor, depth);
            }
        } else {
            self.loop_remaining = self.loopcnt;
        }
    }
    /// LOOPSDONE at exhaustion (timed): latch the event, then consume
    /// SHORTS — STOP halts with STOPPED; SEQSTARTn restarts SEQn
    /// anchored at the completed sequence's scheduled end.
    fn loopsdone_timed(&mut self, sys: &System, anchor: u64, restart_seq: usize, depth: u32) {
        self.ev_loopsdone = true;
        self.fire(sys, 1 << 7);
        if self.shorts & (1 << 4) != 0 {
            self.active_seq = None;
            self.ev_stopped = true;
            self.fire(sys, 1 << 1);
        } else if self.shorts & (1 << (2 + restart_seq)) != 0 {
            self.seqstart_timed_at(sys, restart_seq, anchor, depth);
        }
    }
    /// Timed playback pump: latch due PWMPERIODEND edges (collapsed to
    /// the sticky latch, phase preserved) and complete at most ONE due
    /// sequence. Called from tick() and EVENT-register reads — never
    /// from writes: completions cascading inside a guest register
    /// sequence (mid-tryPull SEQ programming) desync streaming drivers.
    /// One completion per advance guarantees the guest refill IRQ for
    /// that SEQEND runs before the next completion is processed, so
    /// the next start snapshots the refilled registers.
    fn advance(&mut self, sys: &System) {
        if !self.timed { return; }
        let Some(n) = self.active_seq else { return; };
        let now = instruction_count();
        let p = self.period_core_ticks();
        if p > 0 && now.wrapping_sub(self.next_period_at) < (1u64 << 63) {
            self.ev_periodend = true;
            self.fire(sys, 1 << 6);
            let steps = now.wrapping_sub(self.next_period_at) / p + 1;
            self.next_period_at = self.next_period_at.wrapping_add(steps.wrapping_mul(p));
        }
        if now.wrapping_sub(self.seq_end_at) < (1u64 << 63) {
            let anchor = self.seq_end_at;
            self.complete_timed(sys, n, anchor, 0);
        }
    }
}

/// Instance number (0-3) to slot base address. Unknown instances route to
/// None (callers return 0 — same bad-input convention as gpio_read_dir).
fn pwm_base(instance: u8) -> Option<u32> {
    match instance {
        0 => Some(0x4001_C000),
        1 => Some(0x4002_1000),
        2 => Some(0x4002_2000),
        3 => Some(0x4002_D000),
        _ => None,
    }
}

/// Driver-side observer for one PWM slot (base address): try_borrow_mut
/// (P108 family — take/complete paths re-enter via read/write while
/// borrowed; drop instead of panic) + downcast, mirroring with_twim.
fn with_pwm<R>(sys: &System, base: u32, f: impl FnOnce(&mut PwmNrf) -> R) -> Option<R> {
    for slot in &sys.p.peripherals {
        if slot.start == base {
            let mut b = match slot.peripheral.try_borrow_mut() {
                Ok(b) => b,
                Err(_) => return None,
            };
            if let Some(p) = b.as_any_mut().downcast_mut::<PwmNrf>() {
                return Some(f(p));
            }
            return None;
        }
    }
    None
}

/// Waveform frequency in Hz from the config registers: the 16 MHz HFCLK
/// divided by the prescaler (2^PRESCALER) and the period (COUNTERTOP, x2
/// in UpAndDown mode). 0 when disabled, COUNTERTOP == 0, or the instance
/// is unknown. Playback itself runs at the task quantum (no tick()), so
/// this is the programmed rate, same virtual class as matrix_state.
pub fn freq_hz(sys: &System, instance: u8) -> u32 {
    let Some(base) = pwm_base(instance) else { return 0 };
    with_pwm(sys, base, |p| {
        if !p.enabled {
            return 0;
        }
        let top = p.countertop & 0x7FFF;
        if top == 0 {
            return 0;
        }
        let hfclk = 16_000_000u32 >> (p.prescaler & 7);
        let period = if p.mode & 1 == 1 { top * 2 } else { top };
        hfclk / period
    })
    .unwrap_or(0)
}

/// Duty cycle of OUT channel 0 in basis points (0..10000: 0 = always low,
/// 10000 = always high, 5000 = 50.0%). 0 when disabled or when no SEQ
/// word has been observed yet. Single channel per instance: an LED cell
/// reads one pin, and OUT0 is the CODAL sound/LED channel.
pub fn duty_bp(sys: &System, instance: u8) -> u32 {
    let Some(base) = pwm_base(instance) else { return 0 };
    with_pwm(sys, base, |p| if p.enabled { p.duty_bp } else { 0 }).unwrap_or(0)
}

/// Feed one SEQ compare word (OUT channel 0) observed by the host pump
/// from guest RAM at SEQ.PTR. 15-bit compare against COUNTERTOP, clamped
/// to 0..10000; bit 15 inverts polarity (1 - duty). No-op on unknown
/// instances. Same driver-fed style as the EASYDMA take/complete pairs:
/// the model never touches guest RAM itself.
pub fn observe_seq_word(sys: &System, instance: u8, compare: u32) {
    let Some(base) = pwm_base(instance) else { return };
    with_pwm(sys, base, |p| {
        let top = p.countertop & 0x7FFF;
        if top == 0 {
            p.duty_bp = 0;
            return;
        }
        let cmp = compare & 0x7FFF;
        let bp = (cmp.min(top) * 10_000 / top).min(10_000);
        p.duty_bp = if compare & 0x8000 != 0 { 10_000 - bp } else { bp };
    });
}

impl Peripheral for PwmNrf {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any { self }
    fn read(&mut self, sys: &System, offset: u32) -> u32 {
        // Timed instances: pump due completions before answering an
        // EVENT read (polling drivers see deadlines without host ticks;
        // the speaker handler reads SEQEND at entry @0x53226/0x53244).
        if self.timed && (0x104..=0x11C).contains(&offset) {
            self.advance(sys);
        }
        match offset {
            0x104 => self.ev_stopped as u32,
            0x108 | 0x10C => self.ev_seqstarted[((offset - 0x108) >> 2) as usize] as u32,
            0x110 | 0x114 => self.ev_seqend[((offset - 0x110) >> 2) as usize] as u32,
            0x118 => self.ev_periodend as u32,
            0x11C => self.ev_loopsdone as u32,
            0x200 => self.shorts,
            0x300 => self.intenset, // INTEN reads the enable word
            0x304 => self.intenset,
            0x500 => self.enabled as u32,
            0x504 => self.mode & 1,          // UPDOWN
            0x508 => self.countertop & 0x7FFF,
            0x50C => self.prescaler & 7,
            0x510 => self.decoder & 0x101,    // LOAD + MODE
            0x514 => self.loopcnt & 0xFFFF,  // LOOP.CNT
            0x520 | 0x540 => self.seq_ptr[((offset - 0x520) >> 5) as usize],
            0x524 | 0x544 => self.seq_cnt[((offset - 0x520) >> 5) as usize],
            0x528 | 0x548 => self.seq_refresh[((offset - 0x520) >> 5) as usize],
            0x52C | 0x54C => self.seq_enddelay[((offset - 0x520) >> 5) as usize],
            0x560 | 0x564 | 0x568 | 0x56C => {
                self.pselout[((offset - 0x560) >> 2) as usize]
            }
            _ => 0,
        }
    }
    fn write(&mut self, sys: &System, offset: u32, value: u32) {
        match offset {
            0x004 => {
                self.active_seq = None;
                self.last_seq = None;
                self.pending_restart = None;
                self.seq_end_at = u64::MAX;
                self.next_period_at = u64::MAX;
                self.ev_stopped = true;
                self.fire(sys, 1 << 1);
            }
            0x008 | 0x00C => {
                let n = ((offset - 0x008) >> 2) as usize;
                if self.timed {
                    self.seqstart_timed_at(sys, n, instruction_count(), 0);
                } else {
                    self.seqstart(sys, n);
                }
            }
            0x010 => {
                // TASKS_NEXTSTEP: one more period on the active sequence;
                // no-op on idle (silicon steps the sequencer, which only
                // exists while a sequence runs). The running sequence
                // continues: its completion reschedules one period out.
                // Timed: an active sequence completes now (anchored at
                // the step); on idle the most recent sequence latches
                // another SEQEND (periph2_nrf contract). The CODAL
                // speaker driver never issues NEXTSTEP.
                if self.timed {
                    if let Some(n) = self.active_seq {
                        self.complete_timed(sys, n, instruction_count(), 0);
                    } else if let Some(n) = self.last_seq {
                        self.seq_end(sys, n);
                    }
                } else if let Some(n) = self.active_seq.or(self.last_seq) {
                    self.seq_end(sys, n);
                }
            }
            0x104 => if value == 0 { self.ev_stopped = false; }
            0x108 | 0x10C => if value == 0 { self.ev_seqstarted[((offset - 0x108) >> 2) as usize] = false; }
            0x110 | 0x114 => {
                if value == 0 {
                    let n = ((offset - 0x110) >> 2) as usize;
                    self.ev_seqend[n] = false;
                    // Fire-on-clear for instant instances; PWM1 is timed
                    // (hardware LOOPSDONE_SEQSTART0 restart is anchored
                    // at the pair deadline in complete_timed, not here).
                    let trigger = !self.timed && match self.pending_restart {
                        Some(0) => n == 1 || (self.seq_cnt[1] == 0 && n == 0),
                        _ => false,
                    };
                    if trigger {
                        self.pending_restart = None;
                        self.seqstart(sys, 0);
                    }
                }
            }
            0x118 => if value == 0 { self.ev_periodend = false; }
            0x11C => if value == 0 { self.ev_loopsdone = false; }
            0x200 => self.shorts = value & 0x1F, // SEQENDn_STOP + LOOPSDONE_*
            0x300 => self.intenset = value & 0xFE, // INTEN absolute
            0x304 => self.intenset |= value & 0xFE, // STOPPED..LOOPSDONE
            0x308 => self.intenset &= !value,
            0x500 => {
                self.enabled = value & 1 == 1;
                if self.timed && !self.enabled {
                    self.active_seq = None;
                    self.pending_restart = None;
                    self.seq_end_at = u64::MAX;
                    self.next_period_at = u64::MAX;
                }
            }
            0x504 => self.mode = value & 1,
            0x508 => self.countertop = value & 0x7FFF,
            0x50C => self.prescaler = value & 7,
            0x510 => self.decoder = value & 0x101,
            0x514 => self.loopcnt = value & 0xFFFF,
            0x520 | 0x540 => self.seq_ptr[((offset - 0x520) >> 5) as usize] = value,
            0x524 | 0x544 => self.seq_cnt[((offset - 0x520) >> 5) as usize] = value & 0x7FFF,
            0x528 | 0x548 => self.seq_refresh[((offset - 0x520) >> 5) as usize] = value & 0xFF_FFFF,
            0x52C | 0x54C => self.seq_enddelay[((offset - 0x520) >> 5) as usize] = value & 0xFF_FFFF,
            0x560 | 0x564 | 0x568 | 0x56C => {
                self.pselout[((offset - 0x560) >> 2) as usize] = value;
            }
            _ => {}
        }
    }
    fn tick(&mut self, sys: &System) {
        self.advance(sys);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::test_dummy_system;
    #[test]
    fn seqstart_chains_to_end() {
        let sys = test_dummy_system();
        let mut p = PwmNrf::new("PWM0").unwrap();
        p.write(&sys, 0x500, 1);
        p.write(&sys, 0x008, 1);
        assert_eq!(p.read(&sys, 0x108), 1);
        assert_eq!(p.read(&sys, 0x110), 1);
    }
    #[test]
    fn stop_fires_irq_gated_and_second_instance() {
        // STOP path: EVENTS_STOPPED + IRQ only when INTEN bit 1 set;
        // clear by write-0. Exercises PWM1 (IRQ 33) — the first test
        // only covers PWM0 events without the NVIC path.
        let sys = test_dummy_system();
        sys.p.write(&sys, 0xE000E104, 4, 1 << (33 - 32)); // NVIC ISER1: PWM1
        let mut p = PwmNrf::new("PWM1").unwrap();
        p.write(&sys, 0x500, 1);
        // No INTEN yet: STOP sets the event but must not pend the IRQ.
        p.write(&sys, 0x004, 1);
        assert_eq!(p.read(&sys, 0x104), 1, "STOPPED event");
        assert!(!sys.p.nvic.borrow().has_pending(), "no IRQ without INTEN");
        p.write(&sys, 0x104, 0);
        assert_eq!(p.read(&sys, 0x104), 0, "clear by write-0");
        // With INTEN STOPPED (bit 1): STOP pends IRQ 33.
        p.write(&sys, 0x304, 1 << 1);
        p.write(&sys, 0x004, 1);
        assert!(sys.p.nvic.borrow().has_pending(), "STOPPED IRQ 33 pends");
        // SEQSTART1 on the same instance chains its own pair.
        p.write(&sys, 0x00C, 1);
        assert_eq!(p.read(&sys, 0x10C), 1, "SEQSTARTED1");
        assert_eq!(p.read(&sys, 0x114), 1, "SEQEND1");
    }
    #[test]
    fn nextstep_loop_shorts_config_seq_psel() {
        // Instant instances (PWM0 here; PWM1 is timed, see
        // timed_speaker_pair_refill_window): NEXTSTEP steps the active
        // sequence; LOOP.CNT counts SEQSTART1 pairs; SEQEND0_STOP /
        // LOOPSDONE_STOP halt; config + SEQ + PSEL store; INTEN
        // absolute obeys the SVD mask. BOOT_LOCK: timed completions
        // read the shared INSTRUCTION_COUNT.
        let _g = crate::system::lock_boot();
        let sys = test_dummy_system();
        sys.p.write(&sys, 0xE000E100, 4, 1 << 28); // NVIC ISER0: PWM0 (instant path)
        sys.p.write(&sys, 0x4001C304, 4, 0xFE); // INTEN all
        sys.p.write(&sys, 0x4001C500, 4, 1); // ENABLE
        // Config block.
        sys.p.write(&sys, 0x4001C504, 4, 1); // MODE UPDOWN
        sys.p.write(&sys, 0x4001C508, 4, 1000); // COUNTERTOP
        sys.p.write(&sys, 0x4001C50C, 4, 3); // PRESCALER
        sys.p.write(&sys, 0x4001C510, 4, 0x101); // DECODER
        sys.p.write(&sys, 0x4001C520, 4, 0x20001000); // SEQ0.PTR
        sys.p.write(&sys, 0x4001C524, 4, 4); // SEQ0.CNT
        sys.p.write(&sys, 0x4001C540, 4, 0x20002000); // SEQ1.PTR
        sys.p.write(&sys, 0x4001C560, 4, 0x05); // PSEL.OUT0
        assert_eq!(sys.p.read(&sys, 0x4001C504, 4), 1, "MODE");
        assert_eq!(sys.p.read(&sys, 0x4001C508, 4), 1000, "COUNTERTOP");
        assert_eq!(sys.p.read(&sys, 0x4001C510, 4), 0x101, "DECODER");
        assert_eq!(sys.p.read(&sys, 0x4001C520, 4), 0x20001000, "SEQ0.PTR");
        assert_eq!(sys.p.read(&sys, 0x4001C524, 4), 4, "SEQ0.CNT");
        assert_eq!(sys.p.read(&sys, 0x4001C540, 4), 0x20002000, "SEQ1.PTR");
        assert_eq!(sys.p.read(&sys, 0x4001C560, 4), 0x05, "PSEL.OUT0");
        // NEXTSTEP on idle: no-op.
        sys.p.write(&sys, 0x4001C010, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 0, "idle NEXTSTEP silent");
        // SEQSTART0 (play-once): STARTED+END+PERIODEND+LOOPSDONE
        // (instant completion, task quantum).
        sys.p.write(&sys, 0x4001C008, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x4001C118, 4), 1, "PWMPERIODEND");
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 1, "LOOPSDONE play-once");
        // NEXTSTEP on the active sequence: another period completes.
        sys.p.write(&sys, 0x4001C110, 4, 0);
        sys.p.write(&sys, 0x4001C010, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 1, "NEXTSTEP ends a period");
        // LOOP.CNT=2 with SEQ1 in use: SEQSTART0 loads the count and
        // auto-chains SEQ1 (pair complete, one repetition consumed,
        // restart deferred to the guest's SEQEND1-clear refill point);
        // a manual SEQSTART1 drains the final pair to LOOPSDONE.
        sys.p.write(&sys, 0x4001C544, 4, 4); // SEQ1.CNT
        sys.p.write(&sys, 0x4001C514, 4, 2); // LOOP.CNT
        sys.p.write(&sys, 0x4001C11C, 4, 0);
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 0, "loops pending");
        sys.p.write(&sys, 0x4001C00C, 4, 1); // SEQSTART1 (final pair)
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 1, "LOOPSDONE after pairs");
        // SEQEND0_STOP short halts with STOPPED.
        sys.p.write(&sys, 0x4001C200, 4, 1 << 0); // SHORTS SEQEND0_STOP
        sys.p.write(&sys, 0x4001C104, 4, 0);
        sys.p.write(&sys, 0x4001C008, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x4001C104, 4), 1, "STOPPED via short");
        assert!(sys.p.nvic.borrow().has_pending(), "PWM IRQs pend");
        // 2nd run: fresh defaults.
        let p2 = PwmNrf::new("PWM0").unwrap();
        drop(p2);
    }
    #[test]
    fn seq0_only_loop_counts() {
        // CODAL speaker / nrfx simple playback: SEQ0 looping with
        // LOOP.CNT=3 and SEQ1 unused (streaming signature: SHORTS
        // LOOPSDONE_SEQSTART0) must latch LOOPSDONE on the third
        // completion (regression: SEQ0-only completions never counted,
        // so LOOPSDONE never fired for those drivers).
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x4001C500, 4, 1); // PWM0 ENABLE
        sys.p.write(&sys, 0x4001C508, 4, 100); // COUNTERTOP
        sys.p.write(&sys, 0x4001C524, 4, 4); // SEQ0.CNT
        sys.p.write(&sys, 0x4001C544, 4, 0); // SEQ1.CNT=0 (unused)
        sys.p.write(&sys, 0x4001C514, 4, 3); // LOOP.CNT=3
        sys.p.write(&sys, 0x4001C200, 4, 1 << 2); // SHORTS LOOPSDONE_SEQSTART0
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0 #1
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 0, "1/3 reps: no LOOPSDONE yet");
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0 #2
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 0, "2/3 reps: no LOOPSDONE yet");
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0 #3
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 1, "3/3 reps: LOOPSDONE latched");
        // Deferred restart (non-speaker instance): pair completion arms
        // it; the guest's SEQEND1 clear (refill point) fires it and
        // relatches SEQEND0. PWM1 (speaker) is timed instead; see
        // timed_speaker_pair_refill_window below.
        sys.p.write(&sys, 0x4001C524, 4, 4); // SEQ0.CNT
        sys.p.write(&sys, 0x4001C544, 4, 4); // SEQ1.CNT (pair mode)
        sys.p.write(&sys, 0x4001C514, 4, 1); // LOOP.CNT=1
        sys.p.write(&sys, 0x4001C11C, 4, 0); // clear LOOPSDONE
        sys.p.write(&sys, 0x4001C110, 4, 0); // clear SEQEND0
        sys.p.write(&sys, 0x4001C114, 4, 0); // clear SEQEND1 (no pending yet)
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0: pair completes, LOOPSDONE, restart armed
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 1, "pair done: LOOPSDONE");
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 1, "pair done: SEQEND0 latched");
        sys.p.write(&sys, 0x4001C110, 4, 0); // guest irq clears SEQEND0 (refill slot 0)
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 0, "no restart on SEQEND0 clear in pair mode");
        sys.p.write(&sys, 0x4001C114, 4, 0); // guest irq clears SEQEND1 (refill slot 1) -> restart
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 1, "deferred restart relatches SEQEND0");
    }
    #[test]
    fn timed_speaker_pair_refill_window() {
        // PWM1 (CODAL speaker): SEQEND latches only at the anchored
        // CNT x period deadline; the SEQEND0 refill (SEQ0.CNT rewrite
        // during SEQ1 playback) snapshots at the LOOPSDONE_SEQSTART0
        // restart; clearing SEQEND never fires a restart.
        let _g = crate::system::lock_boot();
        let sys = test_dummy_system();
        let dur = 256u64 * 1452; // CNT256 at TOP363 PSC0 Up = 371712 ticks
        sys.p.write(&sys, 0x40021500, 4, 1); // ENABLE
        sys.p.write(&sys, 0x40021508, 4, 363); // COUNTERTOP
        sys.p.write(&sys, 0x4002150C, 4, 0); // PRESCALER
        sys.p.write(&sys, 0x40021504, 4, 0); // MODE Up
        sys.p.write(&sys, 0x40021514, 4, 1); // LOOP.CNT=1
        sys.p.write(&sys, 0x40021200, 4, 1 << 2); // SHORTS LOOPSDONE_SEQSTART0
        sys.p.write(&sys, 0x40021304, 4, 0x30); // INTENSET SEQEND0/1
        sys.p.write(&sys, 0x40021520, 4, 0x20001000); // SEQ0.PTR
        sys.p.write(&sys, 0x40021524, 4, 256); // SEQ0.CNT
        sys.p.write(&sys, 0x40021540, 4, 0x20002000); // SEQ1.PTR
        sys.p.write(&sys, 0x40021544, 4, 256); // SEQ1.CNT
        sys.p.write(&sys, 0x40021008, 4, 1); // TASKS_SEQSTART0
        assert_eq!(sys.p.read(&sys, 0x40021108, 4), 1, "SEQSTARTED0");
        assert_eq!(sys.p.read(&sys, 0x40021110, 4), 0, "SEQEND0 not instant (timed)");
        crate::system::INSTRUCTION_COUNT.fetch_add(dur - 1, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x40021110, 4), 0, "SEQEND0 before deadline");
        crate::system::INSTRUCTION_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x40021110, 4), 1, "SEQEND0 at deadline");
        assert_eq!(sys.p.read(&sys, 0x40021114, 4), 0, "SEQ1 playing, not ended");
        assert_eq!(sys.p.read(&sys, 0x4002110C, 4), 1, "SEQSTARTED1 chained");
        // Guest refill during SEQ1: shorter next SEQ0 buffer, then clear.
        sys.p.write(&sys, 0x40021524, 4, 128); // SEQ0.CNT refill
        sys.p.write(&sys, 0x40021110, 4, 0); // clear SEQEND0: no fire (timed)
        assert_eq!(sys.p.read(&sys, 0x40021110, 4), 0, "clear does not restart");
        crate::system::INSTRUCTION_COUNT.fetch_add(dur, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x40021114, 4), 1, "SEQEND1 at pair end");
        assert_eq!(sys.p.read(&sys, 0x4002111C, 4), 1, "LOOPSDONE (LOOP=1)");
        assert_eq!(sys.p.read(&sys, 0x40021110, 4), 0, "SEQ0 restarted by short");
        // Restart snapshot the refilled CNT=128.
        crate::system::INSTRUCTION_COUNT.fetch_add(128 * 1452 - 1, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x40021110, 4), 0, "refilled SEQ0 not yet ended");
        crate::system::INSTRUCTION_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x40021110, 4), 1, "refilled SEQ0 ended on new CNT");
        // STOP cancels the chained SEQ1 deadline.
        sys.p.write(&sys, 0x40021004, 4, 1); // TASKS_STOP
        assert_eq!(sys.p.read(&sys, 0x40021104, 4), 1, "STOPPED");
        sys.p.write(&sys, 0x40021114, 4, 0);
        crate::system::INSTRUCTION_COUNT.fetch_add(dur * 2, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x40021114, 4), 0, "no SEQEND1 after STOP");
    }
    #[test]
    fn freq_hz_from_config_registers() {
        // 16 MHz HFCLK >> PRESCALER over COUNTERTOP (x2 in UpAndDown).
        // P110 periph2 firmware programs TOP=1000, PSC=0, Up -> 16000 Hz.
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x40021500, 4, 1); // PWM1 ENABLE
        sys.p.write(&sys, 0x40021508, 4, 1000); // COUNTERTOP
        assert_eq!(super::freq_hz(&sys, 1), 16_000, "16MHz/1000 Up");
        sys.p.write(&sys, 0x4002150C, 4, 3); // PRESCALER 3
        assert_eq!(super::freq_hz(&sys, 1), 2_000, "2MHz/1000");
        sys.p.write(&sys, 0x40021504, 4, 1); // MODE UPDOWN
        assert_eq!(super::freq_hz(&sys, 1), 1_000, "up-down doubles period");
        sys.p.write(&sys, 0x40021500, 4, 0); // ENABLE 0
        assert_eq!(super::freq_hz(&sys, 1), 0, "disabled reads 0");
        sys.p.write(&sys, 0x40021500, 4, 1);
        sys.p.write(&sys, 0x40021508, 4, 0); // COUNTERTOP 0
        assert_eq!(super::freq_hz(&sys, 1), 0, "TOP 0 reads 0");
        assert_eq!(super::freq_hz(&sys, 0), 0, "PWM0 disabled");
        assert_eq!(super::freq_hz(&sys, 4), 0, "unknown instance reads 0");
        assert_eq!(super::freq_hz(&sys, 255), 0, "unknown instance reads 0");
    }
    #[test]
    fn freq_hz_routes_all_four_instances() {
        // Same config on every slot base reads the same rate back.
        let sys = test_dummy_system();
        for (inst, base) in [(0u8, 0x4001_C000u32), (1, 0x4002_1000), (2, 0x4002_2000), (3, 0x4002_D000)] {
            sys.p.write(&sys, base + 0x500, 4, 1); // ENABLE
            sys.p.write(&sys, base + 0x508, 4, 500); // COUNTERTOP
            sys.p.write(&sys, base + 0x50C, 4, 1); // PRESCALER 1 -> 8 MHz
            assert_eq!(super::freq_hz(&sys, inst), 16_000, "instance routes");
        }
    }
    #[test]
    fn duty_bp_observe_clamp_polarity() {
        // Basis points on OUT0: compare/TOP, clamped; bit15 inverts.
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x4001C500, 4, 1); // PWM0 ENABLE
        sys.p.write(&sys, 0x4001C508, 4, 1000); // COUNTERTOP
        assert_eq!(super::duty_bp(&sys, 0), 0, "unobserved reads 0");
        super::observe_seq_word(&sys, 0, 500);
        assert_eq!(super::duty_bp(&sys, 0), 5000, "50.0%");
        super::observe_seq_word(&sys, 0, 0);
        assert_eq!(super::duty_bp(&sys, 0), 0, "always low");
        super::observe_seq_word(&sys, 0, 1000);
        assert_eq!(super::duty_bp(&sys, 0), 10_000, "always high");
        super::observe_seq_word(&sys, 0, 1500);
        assert_eq!(super::duty_bp(&sys, 0), 10_000, "clamped, never wraps");
        super::observe_seq_word(&sys, 0, 0x8000 | 250);
        assert_eq!(super::duty_bp(&sys, 0), 7500, "polarity inverts");
        super::observe_seq_word(&sys, 0, 0x8000);
        assert_eq!(super::duty_bp(&sys, 0), 10_000, "inverted zero is full");
        // Sticky across STOP; cleared view while disabled.
        sys.p.write(&sys, 0x4001C004, 4, 1); // TASKS_STOP
        assert_eq!(super::duty_bp(&sys, 0), 10_000, "STOP keeps latch");
        sys.p.write(&sys, 0x4001C500, 4, 0); // ENABLE 0
        assert_eq!(super::duty_bp(&sys, 0), 0, "disabled reads 0");
        // TOP 0 + unknown instances: no panic, read 0.
        sys.p.write(&sys, 0x4001C500, 4, 1);
        sys.p.write(&sys, 0x4001C508, 4, 0);
        super::observe_seq_word(&sys, 0, 500);
        assert_eq!(super::duty_bp(&sys, 0), 0, "TOP 0 reads 0");
        super::observe_seq_word(&sys, 9, 500);
        assert_eq!(super::duty_bp(&sys, 9), 0, "unknown instance reads 0");
    }
}
