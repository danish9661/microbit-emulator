use crate::system::System;
use super::Peripheral;

/// PPI @ 0x4001F000. Channel graph (CHEN/CHENSET/CHENCLR, CH[n].EEP/TEP,
/// FORK[n].TEP, CHG groups) + direct dispatch: every tick, each enabled
/// channel whose event fires its task register AND its FORK task
/// register (SVD FORK[%s] at 0x910+4n — the second task endpoint per
/// channel; the old "no FORK" note predates the SVD read and was wrong).
/// Non-TIMER endpoints are edge-triggered on the event register
/// (once per set; firmware clears the event as usual). TIMER COMPARE
/// endpoints dispatch on the per-match pulse counter instead: silicon
/// PPI sees one pulse per compare match even while EVENTS_COMPARE
/// stays latched set (PPI-only scan timers never clear it — the
/// register-edge model fired once and the scan halted; pin-switch
/// long-run wedge, audit AN1=0).
/// Without this, SDK examples routing TIMER->GPIOTE stall.
pub struct Ppi {
    chen: u32,
    eep: [u32; 20],
    tep: [u32; 20],
    fork: [u32; 32], // FORK[%s].TEP at 0x910+4n (SVD dim 32; only 0..19 can fire — 20 channels)
    chg: [u32; 6],
    last: [bool; 20],
    /// Last TIMER COMPARE pulse count seen per channel (pulse dispatch).
    last_pulse: [u64; 20],
}

impl Default for Ppi {
    fn default() -> Self {
        Self { chen: 0, eep: [0; 20], tep: [0; 20], fork: [0; 32], chg: [0; 6], last: [false; 20], last_pulse: [0; 20] }
    }
}

impl Ppi {
    pub fn new(name: &str) -> Option<Box<dyn Peripheral>> {
        if name == "PPI" { Some(Box::new(Self::default())) } else { None }
    }
}

/// Inside the PPI window? EEP/TEP pointing here are skipped (tick already
/// holds PPI's borrow; re-entering it would panic).
fn in_ppi(addr: u32) -> bool {
    (0x4001_F000..0x4002_0000).contains(&addr)
}

impl Peripheral for Ppi {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any { self }
    fn tick(&mut self, sys: &System) {
        for ch in 0..20 {
            if self.chen & (1 << ch) == 0 {
                self.last[ch] = false;
                // Keep the pulse baseline current while disabled so
                // re-enabling a channel does not retro-fire on matches
                // that pulsed before it was enabled (silicon: the
                // pulse is gone once missed).
                if let Some(p) = crate::peripherals::timer_nrf::compare_pulses_at(sys, self.eep[ch]) {
                    self.last_pulse[ch] = p;
                }
                continue;
            }
            let (eep, tep) = (self.eep[ch], self.tep[ch]);
            if eep == 0 || tep == 0 || in_ppi(eep) || in_ppi(tep) {
                continue;
            }
            // TIMER COMPARE endpoint: dispatch per match pulse, even
            // while the EVENTS latch stays set (see module doc).
            if let Some(p) = crate::peripherals::timer_nrf::compare_pulses_at(sys, eep) {
                if p != self.last_pulse[ch] {
                    self.last_pulse[ch] = p;
                    sys.p.write(sys, tep, 4, 1);
                    let fork = self.fork[ch];
                    if fork != 0 && !in_ppi(fork) {
                        sys.p.write(sys, fork, 4, 1);
                    }
                }
                continue;
            }
            if sys.p.read(sys, eep, 4) != 0 {
                if !self.last[ch] {
                    self.last[ch] = true;
                    sys.p.write(sys, tep, 4, 1);
                    let fork = self.fork[ch];
                    if fork != 0 && !in_ppi(fork) {
                        sys.p.write(sys, fork, 4, 1);
                    }
                }
            } else {
                self.last[ch] = false;
            }
        }
    }
    fn read(&mut self, _sys: &System, offset: u32) -> u32 {
        match offset {
            0x500 => self.chen,
            0x510..=0x55C if ((offset - 0x510) % 8) == 0 => self.eep[((offset - 0x510) / 8) as usize],
            0x514..=0x560 if ((offset - 0x514) % 8) == 0 => self.tep[((offset - 0x514) / 8) as usize],
            0x800..=0x814 => self.chg[((offset - 0x800) >> 2) as usize],
            0x910..=0x98C if ((offset - 0x910) & 3) == 0 => {
                self.fork[((offset - 0x910) >> 2) as usize]
            }
            _ => 0,
        }
    }
    fn write(&mut self, _sys: &System, offset: u32, value: u32) {
        match offset {
            // TASKS_CHG[n].EN/DIS: enable/disable every channel in group n.
            0x000..=0x02C if offset % 8 == 0 => {
                self.chen |= self.chg[(offset >> 3) as usize];
            }
            0x004..=0x02C if offset % 8 == 4 => {
                self.chen &= !self.chg[(offset >> 3) as usize];
            }
            0x500 => self.chen = value & 0xF_FFFF,
            0x504 => self.chen |= value,
            0x508 => self.chen &= !value,
            0x510..=0x55C if ((offset - 0x510) % 8) == 0 => self.eep[((offset - 0x510) / 8) as usize] = value,
            0x514..=0x560 if ((offset - 0x514) % 8) == 0 => self.tep[((offset - 0x514) / 8) as usize] = value,
            0x800..=0x814 => self.chg[((offset - 0x800) >> 2) as usize] = value & 0xF_FFFF,
            0x910..=0x98C if ((offset - 0x910) & 3) == 0 => {
                self.fork[((offset - 0x910) >> 2) as usize] = value;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::test_dummy_system;
    #[test]
    fn chen_and_graph_recorded() {
        let sys = test_dummy_system();
        let mut p = Ppi::default();
        p.write(&sys, 0x510, 0x4000_8140); // CH0.EEP = TIMER0 COMPARE0
        p.write(&sys, 0x514, 0x4000_6000); // CH0.TEP = GPIOTE OUT0
        p.write(&sys, 0x504, 1); // CHENSET0
        assert_eq!(p.read(&sys, 0x500), 1);
        assert_eq!(p.read(&sys, 0x510), 0x4000_8140);
        assert_eq!(p.read(&sys, 0x514), 0x4000_6000, "TEP reads back");
        p.write(&sys, 0x508, 1);
        assert_eq!(p.read(&sys, 0x500), 0);
    }
    #[test]
    fn timer_compare_drives_gpiote_task() {
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        let sys = test_dummy_system();
        // GPIOTE CH0 = task mode on P0.21
        sys.p.write(&sys, 0x40006510, 4, (3) | (21 << 8));
        // TIMER0: CC0=2, START
        sys.p.write(&sys, 0x40008540, 4, 2);
        sys.p.write(&sys, 0x40008000, 4, 1);
        // PPI CH0: EEP=TIMER0 COMPARE0, TEP=GPIOTE OUT0, enable
        sys.p.write(&sys, 0x4001F510, 4, 0x40008140);
        sys.p.write(&sys, 0x4001F514, 4, 0x40006000);
        sys.p.write(&sys, 0x4001F504, 4, 1);
        assert!(!sys.p.gpio.borrow().read_output_pin(0, 21));
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert!(sys.p.gpio.borrow().read_output_pin(0, 21), "PPI dispatched COMPARE->OUT");
    }
    #[test]
    fn timer_compare_pulses_dispatch_while_event_latched() {
        // Regression (pin-switch AN1=0): CODAL's SAADC scan timer
        // (TIMER2, COMPARE0_CLEAR short, event never SW-cleared)
        // pulses PPI->SAADC SAMPLE per match. Register-edge dispatch
        // fired once and the scan halted; pulse dispatch fires per
        // match while EVENTS_COMPARE0 remains latched at 1.
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        let sys = test_dummy_system();
        // GPIOTE CH0 = task mode OUT on P0.21 (toggles per dispatch).
        sys.p.write(&sys, 0x40006510, 4, 3 | (21 << 8));
        // TIMER0: CC0=2, COMPARE0_CLEAR short (periodic), START.
        sys.p.write(&sys, 0x40008540, 4, 2);
        sys.p.write(&sys, 0x40008200, 4, 1 << 0);
        sys.p.write(&sys, 0x40008000, 4, 1);
        // PPI CH0: EEP=TIMER0 COMPARE0, TEP=GPIOTE OUT0, enable.
        sys.p.write(&sys, 0x4001F510, 4, 0x40008140);
        sys.p.write(&sys, 0x4001F514, 4, 0x40006000);
        sys.p.write(&sys, 0x4001F504, 4, 1);
        let pin = |sys: &crate::system::System| sys.p.gpio.borrow().read_output_pin(0, 21);
        assert!(!pin(&sys), "starts low");
        // Three match periods: pin toggles low->high->low->high.
        for want in [true, false, true] {
            crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
            sys.tick();
            assert_eq!(pin(&sys), want, "one toggle per compare pulse");
            assert_eq!(sys.p.read(&sys, 0x40008140, 4), 1, "event latch stays set throughout");
        }
        // Disable syncs the baseline: matches while disabled do not
        // retro-fire on re-enable.
        sys.p.write(&sys, 0x4001F508, 4, 1); // CHENCLR0
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        sys.p.write(&sys, 0x4001F504, 4, 1); // CHENSET0 again
        sys.tick();
        assert!(pin(&sys), "no retro-fire after re-enable");
    }
    #[test]
    fn group_enable_disable() {
        let sys = test_dummy_system();
        let mut p = Ppi::default();
        p.write(&sys, 0x800, 0b101); // CHG0 = CH0 + CH2
        assert_eq!(p.read(&sys, 0x800), 0b101);
        p.write(&sys, 0x000, 1); // TASKS_CHG0.EN
        assert_eq!(p.read(&sys, 0x500), 0b101, "group enabled");
        p.write(&sys, 0x004, 1); // TASKS_CHG0.DIS
        assert_eq!(p.read(&sys, 0x500), 0, "group disabled");
    }
    #[test]
    fn fork_fires_second_task() {
        // FORK[n].TEP (SVD 0x910+4n) fires alongside CH[n].TEP when the
        // channel triggers; FORK[20..31] never fire (only 20 channels).
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        let sys = test_dummy_system();
        // GPIOTE CH0 = task mode on P0.21, CH1 = task mode on P0.22.
        sys.p.write(&sys, 0x40006510, 4, (3) | (21 << 8));
        sys.p.write(&sys, 0x40006514, 4, (3) | (22 << 8));
        sys.p.write(&sys, 0x40008540, 4, 2); // TIMER0 CC0=2
        sys.p.write(&sys, 0x40008000, 4, 1); // START
        sys.p.write(&sys, 0x4001F510, 4, 0x40008140); // CH0.EEP
        sys.p.write(&sys, 0x4001F514, 4, 0x40006000); // CH0.TEP = OUT0
        sys.p.write(&sys, 0x4001F910, 4, 0x40006034); // FORK0.TEP = SET1
        assert_eq!(sys.p.read(&sys, 0x4001F910, 4), 0x40006034, "FORK0 reads back");
        sys.p.write(&sys, 0x4001F504, 4, 1); // CHENSET0
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        crate::system::INSTRUCTION_COUNT.fetch_add(64, std::sync::atomic::Ordering::Relaxed);
        sys.tick();
        assert!(sys.p.gpio.borrow().read_output_pin(0, 21), "TEP drove OUT0");
        assert!(sys.p.gpio.borrow().read_output_pin(0, 22), "FORK drove SET1");
        // Unprogrammed FORK reads 0.
        assert_eq!(sys.p.read(&sys, 0x4001F914, 4), 0, "FORK1 reset 0");
    }
}
