use crate::system::{System, instruction_count};
use super::Peripheral;

/// TIMER0-4, stride 0x1000 from 0x40008000 (IRQ 8+i).
/// Offsets: TASKS_START 0x000, TASKS_STOP 0x004, TASKS_COUNT 0x008
/// (counter mode increment), TASKS_CLEAR 0x00C, TASKS_SHUTDOWN 0x010
/// (deprecated: behaves as STOP), TASKS_CAPTURE[n] 0x040+n*4,
/// EVENTS_COMPARE[n] 0x140+n*4, SHORTS 0x200 (COMPAREn_CLEAR bits 0-5,
/// COMPAREn_STOP bits 8-13), INTENSET 0x304 / CLR 0x308 (COMPAREn bits
/// 16-21), MODE 0x504 (0 Timer, 1 Counter, 2 LowPowerCounter),
/// BITMODE 0x508 (0=16b,1=8b,2=24b,3=32b), PRESCALER 0x510,
/// CC[n] 0x540+n*4. Counter driven by INSTRUCTION_COUNT in Timer mode
/// (16 MHz from the 64 MHz core: 4 core ticks per timer tick at
/// prescaler 0); in Counter mode only TASKS_COUNT advances it (silicon
/// counts an external pin — the host owns that edge, the task latch is
/// modeled). LowPowerCounter runs the same time base (documented: the
/// LFCLK-vs-HFCLK source difference is below this clock granularity).
pub struct TimerNrf {
    irq: i32,
    /// Slot base address (PPI synchronous pulse dispatch endpoint decode).
    base: u32,
    running: bool,
    counter: u32,
    cc: [u32; 6],
    ev_compare: [bool; 6],
    prescaler: u32,
    bitmode: u32,
    mode: u32,
    intenset: u32,
    shorts: u32,
    last_tick: u64,
    /// Per-CC compare-match pulse counter. Silicon PPI is triggered by
    /// the event *signal* (one pulse per match), independent of the
    /// EVENTS_COMPARE latch staying set until SW clears it; PPI reads
    /// this counter (compare_pulses_at) instead of the register level
    /// for TIMER COMPARE endpoints. Polling guests still see the latch.
    cmp_pulses: [u64; 6],
    /// Sub-step remainder in core ticks (< divider). The old advance
    /// truncated `elapsed >> shift` and updated last_tick first, so the
    /// remainder was discarded on EVERY call (pace drift that grew with
    /// host slice count). Carried here so the long-term rate is exact.
    frac: u64,
}

impl TimerNrf {
    pub fn new(name: &str) -> Option<Box<dyn Peripheral>> {
        let (irq, base) = match name {
            "TIMER0" => (8, 0x4000_8000),
            "TIMER1" => (9, 0x4000_9000),
            "TIMER2" => (10, 0x4000_A000),
            "TIMER3" => (26, 0x4001_A000),
            "TIMER4" => (27, 0x4001_B000),
            _ => return None,
        };
        Some(Box::new(Self {
            irq, base, running: false, counter: 0, cc: [0; 6],
            ev_compare: [false; 6], prescaler: 0, bitmode: 3, mode: 0,
            intenset: 0, shorts: 0, last_tick: instruction_count(), frac: 0,
            cmp_pulses: [0; 6],
        }))
    }
    fn mask(&self) -> u32 {
        match self.bitmode & 3 { 0 => 0xFFFF, 1 => 0xFF, 2 => 0xFF_FFFF, _ => 0xFFFF_FFFF }
    }
    /// Masked CC snapshot for one advance() call (Lane H: hoisted out
    /// of the per-segment loop; cc/bitmode cannot change mid-advance).
    fn masked_ccs(&self) -> [u32; 6] {
        let mask = self.mask();
        std::array::from_fn(|i| self.cc[i] & mask)
    }
    /// Compare-match handling shared by the time pump and TASKS_COUNT:
    /// latch the event, pend the IRQ when INTENabled, then consume the
    /// SHORTS (CLEAR restarts the count, STOP halts the timer).
    fn check_compare(&mut self, sys: &System) {
        self.check_compare_m(sys, &self.masked_ccs());
    }
    fn check_compare_m(&mut self, sys: &System, mccs: &[u32; 6]) {
        // Snapshot the counter: a COMPARE_CLEAR short resets it to 0
        // mid-loop, and channels with CC==0 must not spuriously match
        // against the reset value (silicon reaches CC==0 only on wrap).
        let counter = self.counter;
        for i in 0..6 {
            if counter == mccs[i] {
                self.ev_compare[i] = true;
                self.cmp_pulses[i] += 1;
                if self.intenset & (1 << (16 + i)) != 0 {
                    sys.p.nvic.borrow_mut().set_intr_pending(self.irq);
                }
                if self.shorts & (1 << i) != 0 { self.counter = 0; } // CLEAR shortcut
                if self.shorts & (1 << (8 + i)) != 0 { self.running = false; } // STOP shortcut
                // NOTE: no synchronous PPI dispatch here (reverted —
                // per-match PPI task fires wedge CODAL display boot in
                // this engine; see ppi_nrf module doc).
            }
        }
    }
    fn advance(&mut self, sys: &System) {
        let now = instruction_count();
        let elapsed = now.wrapping_sub(self.last_tick);
        self.last_tick = now;
        // Counter mode: time does not advance the count (TASKS_COUNT owns it).
        if !self.running || elapsed == 0 || self.mode == 1 { return; }
        // 16 MHz timer from 64 MHz core: 4 core ticks per timer tick at
        // prescaler 0. Remainder carries in `frac` (see field doc).
        let shift = self.prescaler.min(9) as u64 + 2;
        let total = self.frac + elapsed;
        let mut remaining = total >> shift;
        self.frac = total & ((1u64 << shift) - 1);
        if remaining == 0 { return; }
        let mask = self.mask() as u64;
        let m = mask + 1; // counts per wrap (2^32 fits u64)
        let mccs = self.masked_ccs();
        // Segment advance (pace gate): the old per-tick loop capped at
        // 1M steps/call and dropped the excess on coarse host ticks.
        // Jump to the next COMPARE match segment-by-segment; identical
        // event/SHORTS semantics via check_compare at each match.
        // Distance math (Lane H): (c - counter) mod m for power-of-two
        // m is `(c.wrapping_sub(counter)) & mask` — no u64 modulo per
        // CC per segment (periodic CLEAR-short timers segment every
        // match, e.g. ~54x per 20k host slice at CC0=91).
        while remaining > 0 {
            let counter = self.counter as u64;
            let mut dmin = m;
            for i in 0..6 {
                let c = mccs[i] as u64;
                let mut d = c.wrapping_sub(counter) & mask;
                if d == 0 { d = m; } // counter increments before compare
                if d < dmin { dmin = d; }
            }
            if remaining < dmin {
                self.counter = ((counter + remaining) & mask) as u32;
                break;
            }
            self.counter = ((counter + dmin) & mask) as u32;
            remaining -= dmin;
            self.check_compare_m(sys, &mccs);
            if !self.running { break; } // STOP shortcut halted mid-pump
        }
    }
}

/// Compare-match pulse count for a TIMER EVENTS_COMPARE[n] address
/// (PPI endpoint decode): Some(count) when `eep` is a TIMER COMPARE
/// event register, None otherwise. try_borrow_mut (P108 family: PPI
/// tick holds the PPI borrow while probing timers; drop on contention).
pub fn compare_pulses_at(sys: &System, eep: u32) -> Option<u64> {
    let base = eep & !0xFFF;
    let offset = eep - base;
    if !(0x140..=0x154).contains(&offset) || (offset - 0x140) % 4 != 0 {
        return None;
    }
    let idx = ((offset - 0x140) >> 2) as usize;
    for slot in &sys.p.peripherals {
        if slot.start == base {
            let mut b = slot.peripheral.try_borrow_mut().ok()?;
            return b.as_any_mut().downcast_mut::<TimerNrf>().map(|t| t.cmp_pulses[idx]);
        }
    }
    None
}

impl Peripheral for TimerNrf {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any { self }
    fn read(&mut self, sys: &System, offset: u32) -> u32 {
        self.advance(sys);
        match offset {
            0x140..=0x154 => self.ev_compare[((offset - 0x140) >> 2) as usize] as u32,
            0x200 => self.shorts,
            0x304 => self.intenset,
            0x308 => self.intenset, // INTENCLR reads back enable state
            0x504 => self.mode,
            0x508 => self.bitmode,
            0x510 => self.prescaler,
            0x540..=0x554 => self.cc[((offset - 0x540) >> 2) as usize],
            _ => 0,
        }
    }
    fn write(&mut self, sys: &System, offset: u32, value: u32) {
        self.advance(sys);
        match offset {
            0x000 => { self.running = true; self.last_tick = instruction_count(); self.frac = 0; } // START
            0x004 | 0x010 => self.running = false, // STOP (+deprecated SHUTDOWN)
            0x008 => {
                // TASKS_COUNT: counter-mode increment (one count per task).
                self.counter = self.counter.wrapping_add(1) & self.mask();
                self.check_compare(sys);
            }
            0x00C => { self.counter = 0; } // CLEAR
            0x040..=0x054 => {
                // TASKS_CAPTURE[n]: snapshot COUNTER into CC[n]. This is how
                // firmware READS a running timer (no COUNTER register exists);
                // MicroPython's tick hangs forever without it (found 2026-09-11).
                let n = ((offset - 0x040) >> 2) as usize;
                self.cc[n] = self.counter;
            }
            0x140..=0x154 => if value == 0 { self.ev_compare[((offset - 0x140) >> 2) as usize] = false; }
            0x200 => self.shorts = value & 0x3F3F, // CLEAR 0-5 + STOP 8-13
            0x304 => self.intenset |= value & 0x3F_0000, // COMPAREn 16-21
            0x308 => self.intenset &= !value,
            0x504 => self.mode = value & 7,
            0x508 => self.bitmode = value & 3,
            0x510 => self.prescaler = value & 0xF,
            0x540..=0x554 => self.cc[((offset - 0x540) >> 2) as usize] = value,
            _ => {}
        }
    }
    fn tick(&mut self, sys: &System) {
        // Fast path (Lane H): stopped or counter-mode timers cannot
        // advance with time. Skipping advance() here (no clock load,
        // no last_tick store) is safe: every read/write still enters
        // through advance() (which stamps last_tick before any mode
        // change takes effect), and TASKS_START re-stamps
        // last_tick/frac. Counter-mode elapsed is discarded by the
        // mode-switch write's entry advance(), exactly as before.
        if !self.running || self.mode == 1 {
            return;
        }
        self.advance(sys);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::{lock_boot, test_dummy_system};
    #[test]
    fn compare_fires_after_cc() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut t = TimerNrf::new("TIMER0").unwrap();
        t.write(&sys, 0x510, 0); // prescaler 0
        t.write(&sys, 0x508, 3); // 32-bit
        t.write(&sys, 0x540, 4); // CC0=4
        t.write(&sys, 0x000, 1); // START
        // pump the virtual clock directly (tick_n equivalent for unit test)
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        t.tick(&sys);
        assert_eq!(t.read(&sys, 0x140), 1, "COMPARE0 set");
        t.write(&sys, 0x140, 0);
        assert_eq!(t.read(&sys, 0x140), 0, "clear by write-0");
    }
    #[test]
    fn compare_pulses_count_matches_while_event_latched() {
        // Silicon PPI sees one pulse per match even though
        // EVENTS_COMPARE0 stays latched set (no SW clear); the pulse
        // counter increments per match while the register reads 1.
        let _g = lock_boot();
        let sys = test_dummy_system();
        // System-registered TIMER0 @0x40008000 (pulse helper reads slots).
        sys.p.write(&sys, 0x40008510, 4, 0); // prescaler 0
        sys.p.write(&sys, 0x40008508, 4, 3); // 32-bit
        sys.p.write(&sys, 0x40008540, 4, 2); // CC0=2
        sys.p.write(&sys, 0x40008200, 4, 1 << 0); // SHORTS COMPARE0_CLEAR (periodic)
        sys.p.write(&sys, 0x40008000, 4, 1); // START
        for _ in 0..3 {
            crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
            sys.tick();
        }
        assert_eq!(sys.p.read(&sys, 0x40008140, 4), 1, "event latch stays set (never cleared)");
        let p = compare_pulses_at(&sys, 0x40008140).expect("TIMER0 COMPARE0 endpoint");
        assert!(p >= 3, "one pulse per match, got {p}");
        assert_eq!(compare_pulses_at(&sys, 0x40007104), None, "SAADC END is not a timer endpoint");
    }
    #[test]
    fn clear_short_does_not_spuriously_pulse_zero_cc() {
        // Regression: with COMPARE0_CLEAR, counter resets to 0 at each
        // CC0 match; channels with CC==0 (CC1..CC5 untouched at reset)
        // must not pulse against the reset value.
        let _g = lock_boot();
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x40008540, 4, 2); // TIMER0 CC0=2
        sys.p.write(&sys, 0x40008544, 4, 0); // CC1=0
        sys.p.write(&sys, 0x40008200, 4, 1 << 0); // SHORTS COMPARE0_CLEAR
        sys.p.write(&sys, 0x40008000, 4, 1); // START
        for _ in 0..3 {
            crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
            sys.tick();
        }
        let p0 = compare_pulses_at(&sys, 0x40008140).expect("CMP0 endpoint");
        let p1 = compare_pulses_at(&sys, 0x40008144).expect("CMP1 endpoint");
        assert!(p0 >= 3, "CMP0 pulses per match, got {p0}");
        assert_eq!(p1, 0, "CC1==0 must not pulse on CLEAR-short reset");
    }
    #[test]
    fn capture_snapshots_counter() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut t = TimerNrf::new("TIMER0").unwrap();
        t.write(&sys, 0x510, 0);
        t.write(&sys, 0x508, 3);
        t.write(&sys, 0x000, 1); // START
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        t.write(&sys, 0x04C, 1); // CAPTURE[3]
        let c3 = t.read(&sys, 0x54C);
        assert!(c3 > 0, "captured running counter, got {c3}");
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        t.write(&sys, 0x04C, 1);
        assert!(t.read(&sys, 0x54C) > c3, "counter advances between captures");
    }
    #[test]
    fn prescaler_remainder_carries_and_coarse_advance_no_loss() {
        // Pace gate: prescaler 0 divides by 4. Two advances of 6 then 2
        // core ticks must total 2 timer steps (the old code dropped the
        // 2-tick remainder of the first call and stayed at 1), and one
        // coarse advance past the old 1M-step cap must lose nothing.
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut t = TimerNrf::new("TIMER0").unwrap();
        t.write(&sys, 0x510, 0);
        t.write(&sys, 0x508, 3);
        t.write(&sys, 0x540, 0xFFFF_FFFF); // CC0 far away (masked compare)
        t.write(&sys, 0x544, 0xFFFF_FFFE);
        t.write(&sys, 0x548, 0xFFFF_FFFD);
        t.write(&sys, 0x54C, 0xFFFF_FFFC);
        t.write(&sys, 0x550, 0xFFFF_FFFB);
        t.write(&sys, 0x554, 0xFFFF_FFFA);
        t.write(&sys, 0x000, 1); // START
        crate::system::INSTRUCTION_COUNT.fetch_add(6, std::sync::atomic::Ordering::Relaxed);
        t.write(&sys, 0x040, 1); // CAPTURE[0]
        assert_eq!(t.read(&sys, 0x540) & 0xFFFF_FFFF, 1, "6 core ticks == 1 timer step");
        crate::system::INSTRUCTION_COUNT.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        t.write(&sys, 0x040, 1);
        assert_eq!(t.read(&sys, 0x540), 2, "remainder carried: +2 core ticks == +1 step");
        // Coarse: 8M core ticks == 2M timer steps in ONE advance (old cap
        // silently stopped at 1M). Counter had 2, CCs are near 2^32 so no
        // compare segment intervenes.
        crate::system::INSTRUCTION_COUNT.fetch_add(8_000_000, std::sync::atomic::Ordering::Relaxed);
        t.write(&sys, 0x040, 1);
        assert_eq!(t.read(&sys, 0x540), 2_000_002, "coarse advance loses nothing");
    }
    #[test]
    fn count_task_counter_mode_and_stop_short() {
        // Counter mode (MODE=1): time does not advance the count;
        // TASKS_COUNT increments one per task through COMPARE0, whose
        // STOP short halts the timer. SHUTDOWN behaves as STOP.
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut t = TimerNrf::new("TIMER0").unwrap();
        t.write(&sys, 0x504, 1); // MODE Counter
        assert_eq!(t.read(&sys, 0x504), 1, "MODE reads back");
        t.write(&sys, 0x540, 3); // CC0=3
        t.write(&sys, 0x200, 1 << 8); // SHORTS COMPARE0_STOP
        t.write(&sys, 0x000, 1); // START
        crate::system::INSTRUCTION_COUNT.fetch_add(1_000_000, std::sync::atomic::Ordering::Relaxed);
        t.tick(&sys);
        t.write(&sys, 0x04C, 1); // CAPTURE[3]: still 0 in counter mode
        assert_eq!(t.read(&sys, 0x54C), 0, "time does not advance counter mode");
        t.write(&sys, 0x008, 1); // COUNT x3
        t.write(&sys, 0x008, 1);
        t.write(&sys, 0x008, 1);
        assert_eq!(t.read(&sys, 0x140), 1, "COMPARE0 on 3rd count");
        t.write(&sys, 0x04C, 1);
        assert_eq!(t.read(&sys, 0x54C), 3, "counted to 3");
        // STOP short fired: further COUNT tasks still count (silicon
        // keeps counting only while running — halted here), timer halted.
        t.write(&sys, 0x000, 1); // START again
        t.write(&sys, 0x010, 1); // SHUTDOWN = STOP
        crate::system::INSTRUCTION_COUNT.fetch_add(1_000_000, std::sync::atomic::Ordering::Relaxed);
        t.tick(&sys);
        t.write(&sys, 0x04C, 1);
        assert_eq!(t.read(&sys, 0x54C), 3, "halted after SHUTDOWN");
        // Timer mode still advances with time (no regression).
        t.write(&sys, 0x504, 0); // MODE Timer
        t.write(&sys, 0x000, 1);
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        t.tick(&sys);
        t.write(&sys, 0x04C, 1);
        assert!(t.read(&sys, 0x54C) > 3, "timer mode advances");
    }
}
