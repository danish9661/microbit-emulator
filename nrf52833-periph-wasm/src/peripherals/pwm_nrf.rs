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
/// Playback is TIMED: SEQSTART[n] latches SEQSTARTED immediately and
/// schedules PWMPERIODEND per PWM period and SEQEND after SEQ[n].CNT
/// periods (zero-length sequences complete instantly); no waveform
/// RAM handle in the model. Hardware chaining is modelled at the points the
/// guest can observe: SEQ0 completion auto-starts SEQ1 when
/// SEQ1.CNT>0 (pair playback); pair / SEQ0-only-streaming completions
/// count LOOP repetitions; LOOP.CNT==0 is play-once (done after the
/// final sequence). Completions are pumped only from tick paths and
/// EVENT-register reads, never from writes: completions cascading
/// inside a guest write sequence (e.g. mid-tryPull SEQ.PTR
/// programming in the speaker refill IRQ) desync streaming drivers'
/// buffer pools (observed HardFaults), while anchored future
/// deadlines give the guest its refill window between buffers. SHORTS: SEQENDn_STOP and
/// LOOPSDONE_STOP halt with STOPPED immediately; LOOPSDONE_SEQSTARTn
/// restarts are deferred as above. NEXTSTEP on the active (or most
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
    /// Core-tick deadlines for timed playback: next PWMPERIODEND edge
    /// and sequence end (anchored chaining). u64::MAX while idle.
    next_period_at: u64,
    seq_end_at: u64,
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
            next_period_at: u64::MAX, seq_end_at: u64::MAX,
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
    /// One PWM period in core ticks: COUNTERTOP PWM ticks (x2 in
    /// UpAndDown), PWM tick = 4<<(PRESCALER) core ticks (16MHz from the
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
    fn seqstart(&mut self, sys: &System, n: usize) {
        self.seqstart_at(sys, n, instruction_count());
    }
    /// Start sequence n anchored at a scheduled core-tick time:
    /// SEQSTARTED now, PERIODEND per period, SEQEND at the deadline
    /// (instant when duration is 0). Hardware chaining anchors to the
    /// previous sequence's scheduled end, not processing time, so
    /// coarse host ticks cannot accumulate drift in looped playback.
    fn seqstart_at(&mut self, sys: &System, n: usize, at: u64) {
        self.active_seq = Some(n);
        self.last_seq = Some(n);
        self.ev_seqstarted[n] = true;
        self.fire(sys, 1 << (2 + n));
        let dur = self.seq_duration(n);
        if dur == 0 {
            self.complete_seq(sys, n, at);
        } else {
            self.seq_end_at = at.wrapping_add(dur);
            self.next_period_at = at.wrapping_add(self.period_core_ticks());
        }
    }
    /// LOOPSDONE at exhaustion: fire the event, then consume SHORTS —
    /// STOP halts now; SEQSTARTn restarts anchored at the completed
    /// sequence's scheduled end (true hardware chaining: the guest's
    /// SEQEND refill IRQ runs in the virtual-time window that follows,
    /// in its own execution context between host slices).
    fn loopsdone_fire(&mut self, sys: &System, anchor: u64) {
        self.ev_loopsdone = true;
        self.fire(sys, 1 << 7);
        if self.shorts & (1 << 4) != 0 {
            self.active_seq = None;
            self.next_period_at = u64::MAX;
            self.seq_end_at = u64::MAX;
            self.ev_stopped = true;
            self.fire(sys, 1 << 1);
        } else if self.shorts & (1 << 2) != 0 {
            self.seqstart_at(sys, 0, anchor);
        } else if self.shorts & (1 << 3) != 0 {
            self.seqstart_at(sys, 1, anchor);
        }
    }
    /// Sequence n reached its end: SEQEND events (+SEQEND_STOP short),
    /// pair auto-chain (SEQ0 -> SEQ1 when SEQ1.CNT>0), loop accounting
    /// and LOOPSDONE at exhaustion. SEQ0-only counting applies only
    /// with the streaming signature (SEQ1 unused + LOOP.CNT>0 +
    /// LOOPSDONE_SEQSTART0 short — CODAL speaker); otherwise manual
    /// pair semantics hold (blinky/periph2_nrf contract: SEQSTARTx
    /// loads/drains the count). LOOP.CNT==0 is play-once: done after
    /// the final sequence of the pair (or SEQ0).
    fn complete_seq(&mut self, sys: &System, n: usize, anchor: u64) {
        self.active_seq = None;
        self.next_period_at = u64::MAX;
        self.seq_end_at = u64::MAX;
        self.seq_end(sys, n);
        if self.shorts & (1 << n) != 0 {
            return; // SEQENDn_STOP halted with STOPPED (seq_end set it)
        }
        if n == 0 && self.seq_cnt[1] > 0 {
            self.seqstart_at(sys, 1, anchor);
            return;
        }
        let streaming_seq0 = n == 0 && self.seq_cnt[1] == 0 && self.loopcnt > 0 && (self.shorts & (1 << 2)) != 0;
        let done = if self.loopcnt == 0 {
            true
        } else if streaming_seq0 || n == 1 {
            if self.loop_remaining == 0 {
                self.loop_remaining = self.loopcnt;
            }
            self.loop_remaining -= 1;
            self.loop_remaining == 0
        } else {
            self.loop_remaining = self.loopcnt;
            false
        };
        if done {
            self.loopsdone_fire(sys, anchor);
        } else if streaming_seq0 || n == 1 {
            // repetitions remain: hardware replays (streaming SEQ0, or
            // next pair at SEQ0), anchored at the scheduled end
            self.seqstart_at(sys, 0, anchor);
        }
    }
    /// Timed playback pump: fire due PWMPERIODEND edges and complete
    /// due sequences. Called from tick() (host slice cadence), the
    /// intra-step tick_pwm hook, and EVENT-register reads (native
    /// harnesses poll events without host ticks) — never from writes:
    /// completions cascading inside a guest register-write sequence
    /// (e.g. mid-tryPull SEQ.PTR programming in the speaker refill
    /// IRQ) desync streaming drivers' buffer pools. Reads are safe:
    /// the guest is blocked on the read instruction while completions
    /// process, and IRQ delivery remains sequential.
    fn advance(&mut self, sys: &System) {
        let mut guard = 0u32;
        while let Some(n) = self.active_seq {
            let now = instruction_count();
            let due_end = now.wrapping_sub(self.seq_end_at) < (1u64 << 63);
            let due_period = now.wrapping_sub(self.next_period_at) < (1u64 << 63);
            if !due_period && !due_end { break; }
            self.ev_periodend = true;
            self.fire(sys, 1 << 6);
            if due_end {
                let anchor = self.seq_end_at;
                self.complete_seq(sys, n, anchor);
                guard += 1;
                if guard > 100000 { break; }
                continue;
            }
            let p = self.period_core_ticks();
            if p == 0 { break; }
            guard += 1;
            if guard > 1000 {
                let skipped = (now.wrapping_sub(self.next_period_at) / p + 1).wrapping_mul(p);
                self.next_period_at = self.next_period_at.wrapping_add(skipped);
                break;
            }
            self.next_period_at = self.next_period_at.wrapping_add(p);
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
                self.next_period_at = u64::MAX;
                self.seq_end_at = u64::MAX;
                self.ev_stopped = true;
                self.fire(sys, 1 << 1);
            }
            0x008 | 0x00C => {
                let n = ((offset - 0x008) >> 2) as usize;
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
            0x110 | 0x114 => if value == 0 { self.ev_seqend[((offset - 0x110) >> 2) as usize] = false; }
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
        // SEQSTART0 (play-once): timed completion (SEQ0.CNT=4, UpDown
        // TOP=1000 PSC=3: period 64000 core ticks, duration 256000).
        sys.p.write(&sys, 0x40021008, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x40021118, 4), 0, "timed: no PERIODEND before deadline");
        // NEXTSTEP on the active sequence: ends one period early.
        sys.p.write(&sys, 0x40021010, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x40021110, 4), 1, "NEXTSTEP ends a period");
        crate::system::INSTRUCTION_COUNT.fetch_add(400_000, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x40021118, 4), 1, "PWMPERIODEND at deadline");
        assert_eq!(sys.p.read(&sys, 0x4002111C, 4), 1, "LOOPSDONE play-once");
        // LOOP.CNT=2 with SEQ1 in use: SEQ0 auto-chains to SEQ1 (pair
        // mode); two timed pairs (512000 core ticks each) drain to
        // LOOPSDONE autonomously.
        sys.p.write(&sys, 0x40021534, 4, 4); // SEQ1.CNT
        sys.p.write(&sys, 0x40021514, 4, 2); // LOOP.CNT
        sys.p.write(&sys, 0x4002111C, 4, 0);
        sys.p.write(&sys, 0x40021008, 4, 1); // SEQSTART0
        assert_eq!(sys.p.read(&sys, 0x4002111C, 4), 0, "loops pending");
        crate::system::INSTRUCTION_COUNT.fetch_add(400_000, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x4002111C, 4), 0, "one pair still to play");
        crate::system::INSTRUCTION_COUNT.fetch_add(800_000, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x4002111C, 4), 1, "LOOPSDONE after pairs");
        // SEQEND0_STOP short halts with STOPPED.
        sys.p.write(&sys, 0x40021200, 4, 1 << 0); // SHORTS SEQEND0_STOP
        sys.p.write(&sys, 0x40021104, 4, 0);
        sys.p.write(&sys, 0x40021008, 4, 1);
        crate::system::INSTRUCTION_COUNT.fetch_add(400_000, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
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
        let _g = crate::system::lock_boot();
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x4001C500, 4, 1); // PWM0 ENABLE
        sys.p.write(&sys, 0x4001C508, 4, 100); // COUNTERTOP
        sys.p.write(&sys, 0x4001C524, 4, 4); // SEQ0.CNT
        sys.p.write(&sys, 0x4001C534, 4, 0); // SEQ1.CNT=0 (unused)
        sys.p.write(&sys, 0x4001C514, 4, 3); // LOOP.CNT=3
        sys.p.write(&sys, 0x4001C200, 4, 1 << 2); // SHORTS LOOPSDONE_SEQSTART0
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 0, "rep 0 running: no LOOPSDONE");
        crate::system::INSTRUCTION_COUNT.fetch_add(1700, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 0, "after rep 1/3: no LOOPSDONE");
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 1, "SEQEND0 at rep 1 deadline");
        crate::system::INSTRUCTION_COUNT.fetch_add(1700, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 0, "after rep 2/3: no LOOPSDONE");
        crate::system::INSTRUCTION_COUNT.fetch_add(1700, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 1, "after rep 3/3: LOOPSDONE latched");
        // Deferred restart: exhaustion with the streaming short armed
        // restarts the pair when the guest clears SEQEND1 (its refill
        // IRQ point) — the instant-model stand-in for hardware time
        // between buffer plays (CODAL speaker completion path).
        sys.p.write(&sys, 0x4001C524, 4, 4); // SEQ0.CNT
        sys.p.write(&sys, 0x4001C534, 4, 4); // SEQ1.CNT (pair mode)
        sys.p.write(&sys, 0x4001C514, 4, 1); // LOOP.CNT=1
        sys.p.write(&sys, 0x4001C11C, 4, 0); // clear LOOPSDONE
        sys.p.write(&sys, 0x4001C110, 4, 0); // clear SEQEND0
        sys.p.write(&sys, 0x4001C114, 4, 0); // clear SEQEND1 (no pending yet)
        sys.p.write(&sys, 0x4001C008, 4, 1); // SEQSTART0: pair completes (timed), LOOPSDONE
        crate::system::INSTRUCTION_COUNT.fetch_add(4000, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x4001C11C, 4), 1, "pair done: LOOPSDONE");
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 1, "pair done: SEQEND0 latched");
        // Timed restart: the LOOPSDONE short restarted SEQ0 anchored at
        // the pair end; its SEQEND0 latches only at its own deadline
        // (pair duration 8 periods * 400 = 3200; SEQ0 deadline +1600).
        crate::system::INSTRUCTION_COUNT.fetch_add(4000, std::sync::atomic::Ordering::Relaxed);
        sys.p.write(&sys, 0x4001C110, 4, 0); // guest irq clears SEQEND0 (refill slot 0)
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 0, "no restart on SEQEND0 clear in pair mode");
        sys.p.write(&sys, 0x4001C114, 4, 0); // guest irq clears SEQEND1 (refill slot 1)
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 0, "restart SEQ0 not yet due");
        crate::system::INSTRUCTION_COUNT.fetch_add(2000, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert_eq!(sys.p.read(&sys, 0x4001C110, 4), 1, "anchored restart relatches SEQEND0 at deadline");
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
        let _g = crate::system::lock_boot();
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
