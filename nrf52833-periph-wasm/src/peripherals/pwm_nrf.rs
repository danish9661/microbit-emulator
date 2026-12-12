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
///   LOOP 0x514 (CNT 15:0), SEQ[n].PTR 0x520+8n / CNT 0x524+8n /
///   REFRESH 0x528+8n / ENDDELAY 0x52C+8n, PSEL.OUT[4] 0x560+4n.
/// Playback completion is at the task quantum: SEQSTART[n] latches
/// SEQSTARTED+SEQEND+PWMPERIODEND immediately (no waveform RAM handle
/// in the model). Hardware chaining is modelled at the points the
/// guest can observe: SEQ0 completion auto-starts SEQ1 when
/// SEQ1.CNT>0 (pair playback); pair / SEQ0-only-streaming completions
/// count LOOP repetitions; LOOP.CNT==0 is play-once (done after the
/// final sequence). Repetitions remaining — and LOOPSDONE_SEQSTARTn
/// shorts at exhaustion — arm a pending_restart that is RECORDED but
/// NOT fired on the guest's SEQEND-clear refill write: firing it there
/// re-latches SEQEND inside the refill IRQ and tail-chains the CODAL
/// speaker handler forever under instant completion (thread starved,
/// `audio.play(wait=False)` itself never returns — measured fresh-boot
/// and in-audit, 2026-12-12). Recorded-not-fired stalls streaming
/// (`wait=True` completion is the open timed-cadence item, blocked on
/// the CPU exception-return tail-chain path — see FEATURES) but keeps
/// the guest alive and REPL-responsive. (History: plain instant
/// completion stalled the speaker after its first buffer pair — SEQ1
/// never auto-played and no restart path existed; fully-timed
/// SEQEND/PERIODEND cadence faulted its ISR via completion cascades
/// inside SEQ.PTR programming writes.) SHORTS: SEQENDn_STOP and
/// LOOPSDONE_STOP halt with STOPPED immediately; LOOPSDONE_SEQSTARTn
/// restarts are recorded-not-fired as above. NEXTSTEP on the active (or most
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
    /// Deferred pair/SEQ0 restart. Armed by loop accounting; the guest's
    /// SEQEND-clear (its refill point) starts the cadence timer
    /// (`restart_at` = clear + one buffer duration), and tick() fires it
    /// when due — never inside the clear write itself (see model doc).
    pending_restart: Option<usize>,
    /// Core-tick deadline for the deferred restart; u64::MAX = disarmed
    /// (no SEQEND clear seen since the restart was armed).
    restart_at: u64,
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
            pending_restart: None, restart_at: u64::MAX,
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
    /// restarts are DEFERRED past the guest's SEQEND-clear refill point
    /// by one buffer duration, fired from tick() (see write()/tick()).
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
            self.restart_at = u64::MAX;
        }
    }
    /// Start sequence n: latch SEQSTARTED + instant SEQEND completion
    /// (task-quantum semantics), then loop accounting. Pair mode
    /// (SEQ1.CNT>0): SEQ0 completion auto-starts SEQ1 (hardware pair
    /// playback); SEQ1 completion counts one repetition. SEQ0-only
    /// streaming (SEQ1 unused + LOOP.CNT>0 + LOOPSDONE_SEQSTART0 short,
    /// the CODAL speaker signature) counts SEQ0 completions. Manual
    /// pair semantics otherwise (SEQSTARTx loads/drains the count,
    /// blinky/periph2_nrf contract). Repetitions remaining (or a
    /// LOOPSDONE_SEQSTART short at exhaustion) arm pending_restart,
    /// fired from tick() one buffer duration after the guest clears
    /// the matching SEQEND event in its refill IRQ (see write()/tick()).
    /// One PWM period in core ticks: COUNTERTOP PWM ticks (x2 in
    /// UpAndDown), PWM tick = 4<<PRESCALER core ticks (16MHz from the
    /// 64MHz core). Matches freq_hz's period definition.
    fn period_core_ticks(&self) -> u64 {
        let top = (self.countertop & 0x7FFF) as u64;
        if top == 0 { return 0; }
        let ticks = if self.mode & 1 == 1 { top * 2 } else { top };
        ticks * (4u64 << (self.prescaler & 7))
    }
    fn seq_duration(&self, n: usize) -> u64 {
        self.seq_cnt[n] as u64 * self.period_core_ticks()
    }
    /// Buffer duration gating a deferred restart of `seq`: the pair
    /// (SEQ0+SEQ1) in pair mode, else the single sequence.
    fn restart_duration(&self, seq: usize) -> u64 {
        if seq == 0 && self.seq_cnt[1] > 0 {
            self.seq_duration(0) + self.seq_duration(1)
        } else {
            self.seq_duration(seq)
        }
    }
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
                self.restart_at = u64::MAX;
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
                self.restart_at = u64::MAX;
            }
        } else {
            // manual pair semantics: SEQ0 (re)loads the count
            self.loop_remaining = self.loopcnt;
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
    fn read(&mut self, _sys: &System, offset: u32) -> u32 {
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
            0x520 | 0x530 => self.seq_ptr[((offset - 0x520) >> 4) as usize],
            0x524 | 0x534 => self.seq_cnt[((offset - 0x524) >> 4) as usize],
            0x528 | 0x538 => self.seq_refresh[((offset - 0x528) >> 4) as usize],
            0x52C | 0x53C => self.seq_enddelay[((offset - 0x52C) >> 4) as usize],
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
                self.restart_at = u64::MAX;
                self.ev_stopped = true;
                self.fire(sys, 1 << 1);
            }
            0x008 | 0x00C => {
                let n = ((offset - 0x008) >> 2) as usize;
                // Manual (re)start supersedes any deferred restart.
                self.pending_restart = None;
                self.restart_at = u64::MAX;
                self.seqstart(sys, n);
            }
            0x010 => {
                // TASKS_NEXTSTEP: one more period on the active sequence;
                // no-op on idle (silicon steps the sequencer, which only
                // exists while a sequence runs). The running sequence
                // continues: its completion reschedules one period out.
                if let Some(n) = self.active_seq.or(self.last_seq) {
                    self.seq_end(sys, n);
                }
            }
            0x104 => if value == 0 { self.ev_stopped = false; }
            0x108 | 0x10C => if value == 0 { self.ev_seqstarted[((offset - 0x108) >> 2) as usize] = false; }
            0x110 | 0x114 => {
                if value == 0 {
                    let n = ((offset - 0x110) >> 2) as usize;
                    self.ev_seqend[n] = false;
                    // Refill point: the guest cleared SEQEND after refilling
                    // its slot (CODAL handler order, measured). Arm the
                    // cadence timer — tick() fires the deferred restart one
                    // buffer duration from now. Never fire it HERE: firing
                    // on the clear re-latches SEQEND inside the refill IRQ
                    // and tail-chains the handler forever under instant
                    // completion (thread starved, audio.play(wait=False)
                    // never returns — measured fresh-boot + audit). The
                    // tick-delayed fire gives the guest a full buffer of
                    // thread time between handler entries, at cadence.
                    if self.pending_restart.is_some() && self.restart_at == u64::MAX {
                        let seq = self.pending_restart.unwrap();
                        self.restart_at = instruction_count()
                            .wrapping_add(self.restart_duration(seq));
                    }
                }
            }
            0x118 => if value == 0 { self.ev_periodend = false; }
            0x11C => if value == 0 { self.ev_loopsdone = false; }
            0x200 => self.shorts = value & 0x1F, // SEQENDn_STOP + LOOPSDONE_*
            0x300 => self.intenset = value & 0xFE, // INTEN absolute
            0x304 => self.intenset |= value & 0xFE, // STOPPED..LOOPSDONE
            0x308 => self.intenset &= !value,
            0x500 => self.enabled = value & 1 == 1,
            0x504 => self.mode = value & 1,
            0x508 => self.countertop = value & 0x7FFF,
            0x50C => self.prescaler = value & 7,
            0x510 => self.decoder = value & 0x101,
            0x514 => self.loopcnt = value & 0xFFFF,
            0x520 | 0x530 => self.seq_ptr[((offset - 0x520) >> 4) as usize] = value,
            0x524 | 0x534 => self.seq_cnt[((offset - 0x524) >> 4) as usize] = value & 0x7FFF,
            0x528 | 0x538 => self.seq_refresh[((offset - 0x528) >> 4) as usize] = value & 0xFF_FFFF,
            0x52C | 0x53C => self.seq_enddelay[((offset - 0x52C) >> 4) as usize] = value & 0xFF_FFFF,
            0x560 | 0x564 | 0x568 | 0x56C => {
                self.pselout[((offset - 0x560) >> 2) as usize] = value;
            }
            _ => {}
        }
    }
    fn tick(&mut self, sys: &System) {
        // Deferred cadence restart: fire once the buffer duration since
        // the guest's refill clear has elapsed (see write() SEQEND arm).
        if let Some(seq) = self.pending_restart {
            if self.restart_at != u64::MAX
                && instruction_count().wrapping_sub(self.restart_at) < (1u64 << 63)
            {
                self.pending_restart = None;
                self.restart_at = u64::MAX;
                self.seqstart(sys, seq);
            }
        }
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
        // NEXTSTEP steps the active sequence; LOOP.CNT counts SEQSTART1
        // pairs; SEQEND0_STOP / LOOPSDONE_STOP halt; config + SEQ + PSEL
        // store; INTEN absolute obeys the SVD mask. BOOT_LOCK: timed
        // completions read the shared INSTRUCTION_COUNT.
        let _g = crate::system::lock_boot();
        let sys = test_dummy_system();
        sys.p.write(&sys, 0xE000E104, 4, 1 << (33 - 32)); // NVIC ISER1: PWM1
        sys.p.write(&sys, 0x40021304, 4, 0xFE); // INTEN all
        sys.p.write(&sys, 0x40021500, 4, 1); // ENABLE
        // Config block.
        sys.p.write(&sys, 0x40021504, 4, 1); // MODE UPDOWN
        sys.p.write(&sys, 0x40021508, 4, 1000); // COUNTERTOP
        sys.p.write(&sys, 0x4002150C, 4, 3); // PRESCALER
        sys.p.write(&sys, 0x40021510, 4, 0x101); // DECODER
        sys.p.write(&sys, 0x40021520, 4, 0x20001000); // SEQ0.PTR
        sys.p.write(&sys, 0x40021524, 4, 4); // SEQ0.CNT
        sys.p.write(&sys, 0x40021530, 4, 0x20002000); // SEQ1.PTR
        sys.p.write(&sys, 0x40021560, 4, 0x05); // PSEL.OUT0
        assert_eq!(sys.p.read(&sys, 0x40021504, 4), 1, "MODE");
        assert_eq!(sys.p.read(&sys, 0x40021508, 4), 1000, "COUNTERTOP");
        assert_eq!(sys.p.read(&sys, 0x40021510, 4), 0x101, "DECODER");
        assert_eq!(sys.p.read(&sys, 0x40021520, 4), 0x20001000, "SEQ0.PTR");
        assert_eq!(sys.p.read(&sys, 0x40021524, 4), 4, "SEQ0.CNT");
        assert_eq!(sys.p.read(&sys, 0x40021530, 4), 0x20002000, "SEQ1.PTR");
        assert_eq!(sys.p.read(&sys, 0x40021560, 4), 0x05, "PSEL.OUT0");
        // NEXTSTEP on idle: no-op.
        sys.p.write(&sys, 0x40021010, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x40021110, 4), 0, "idle NEXTSTEP silent");
        // SEQSTART0 (play-once): STARTED+END+PERIODEND+LOOPSDONE
        // (instant completion, task quantum).
        sys.p.write(&sys, 0x40021008, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x40021118, 4), 1, "PWMPERIODEND");
        assert_eq!(sys.p.read(&sys, 0x4002111C, 4), 1, "LOOPSDONE play-once");
        // NEXTSTEP on the active sequence: another period completes.
        sys.p.write(&sys, 0x40021110, 4, 0);
        sys.p.write(&sys, 0x40021010, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x40021110, 4), 1, "NEXTSTEP ends a period");
        // LOOP.CNT=2 with SEQ1 in use: SEQSTART0 loads the count and
        // auto-chains SEQ1 (pair complete, one repetition consumed,
        // restart deferred to the guest's SEQEND1-clear refill point);
        // a manual SEQSTART1 drains the final pair to LOOPSDONE.
        sys.p.write(&sys, 0x40021534, 4, 4); // SEQ1.CNT
        sys.p.write(&sys, 0x40021514, 4, 2); // LOOP.CNT
        sys.p.write(&sys, 0x4002111C, 4, 0);
        sys.p.write(&sys, 0x40021008, 4, 1); // SEQSTART0
        assert_eq!(sys.p.read(&sys, 0x4002111C, 4), 0, "loops pending");
        sys.p.write(&sys, 0x4002100C, 4, 1); // SEQSTART1 (final pair)
        assert_eq!(sys.p.read(&sys, 0x4002111C, 4), 1, "LOOPSDONE after pairs");
        // SEQEND0_STOP short halts with STOPPED.
        sys.p.write(&sys, 0x40021200, 4, 1 << 0); // SHORTS SEQEND0_STOP
        sys.p.write(&sys, 0x40021104, 4, 0);
        sys.p.write(&sys, 0x40021008, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x40021104, 4), 1, "STOPPED via short");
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
        sys.p.write(&sys, 0x4001C534, 4, 0); // SEQ1.CNT=0 (unused)
        sys.p.write(&sys, 0x4001C514, 4, 3); // LOOP.CNT=3
        sys.p.write(&sys, 0x4001C200, 4, 1 << 2); // SHORTS LOOPSDONE_SEQSTART0
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0 #1
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 0, "1/3 reps: no LOOPSDONE yet");
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0 #2
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 0, "2/3 reps: no LOOPSDONE yet");
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0 #3
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 1, "3/3 reps: LOOPSDONE latched");
        // Deferred restart fires from tick() one buffer duration after
        // the refill clear — never on the clear itself (firing there
        // re-latches SEQEND inside the guest refill IRQ and tail-chains
        // the CODAL speaker handler forever: thread starved,
        // audio.play(wait=False) never returns — fresh-boot measured).
        let _g = crate::system::lock_boot();
        sys.p.write(&sys, 0x4001C524, 4, 4); // SEQ0.CNT
        sys.p.write(&sys, 0x4001C534, 4, 4); // SEQ1.CNT (pair mode)
        sys.p.write(&sys, 0x4001C514, 4, 1); // LOOP.CNT=1
        sys.p.write(&sys, 0x4001C11C, 4, 0); // clear LOOPSDONE
        sys.p.write(&sys, 0x4001C110, 4, 0); // clear SEQEND0
        sys.p.write(&sys, 0x4001C114, 4, 0); // clear SEQEND1 (no pending yet)
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0: pair completes, LOOPSDONE, restart recorded
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 1, "pair done: LOOPSDONE");
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 1, "pair done: SEQEND0 latched");
        sys.p.write(&sys, 0x4001C110, 4, 0); // guest irq clears SEQEND0 (refill slot 0)
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 0, "no restart on SEQEND0 clear");
        sys.p.write(&sys, 0x4001C114, 4, 0); // guest irq clears SEQEND1 (refill slot 1)
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 0, "no relatch on SEQEND clears (cadence timer armed)");
        assert_eq!(sys.p.read(&sys, 0x4001C114, 4), 0, "SEQEND1 stays cleared");
        // One pair duration (2 x CNT4 x TOP100 x 4cy = 3200) after the
        // clear, tick() fires the deferred restart: pair replays.
        crate::system::INSTRUCTION_COUNT.fetch_add(4000, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 1, "tick-fired restart relatches SEQEND0 after cadence");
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
