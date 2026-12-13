use crate::system::System;
use super::Peripheral;


/// nRF GPIO: P0 @ 0x50000000 (32 pins) + P1 @ 0x50000300 (10 pins on 52833).
/// Nordic layout per port (offsets from port base):
///   0x504 OUT, 0x508 OUTSET, 0x50C OUTCLR, 0x510 IN, 0x514 DIR, 0x518 DIRSET,
///   0x51C DIRCLR, 0x51F? + 0x700+ PIN_CNF[32].
/// Plus shared GpioPorts state for JS/test input + output observation
/// (matrix renderer + buttons read these).
pub struct GpioPorts {
    pub out: [u32; 2],
    pub dir: [u32; 2],
    /// Raw pin levels. Idle HIGH: nRF GPIO reset state + micro:bit buttons
    /// (A/B) are active-low with pull-ups, so untouched = released = 1.
    /// Drive `false` for a button press (CODAL ACTIVE_LOW `isPressed`).
    pub input_state: [u32; 2],
    pub cnf: [[u32; 32]; 2],
    /// SENSE latch (LATCH register, per port): bit set when the pin meets
    /// its PIN_CNF SENSE criteria (High 1 / Low 2); sticky until the
    /// firmware clears it (write 1). GPIOTE PORT-event routing stays in
    /// the GPIOTE model; this is the pin-level latch silicon exposes.
    pub latch: [u32; 2],
    /// DETECTMODE per port (0 = LDETECT low-power default, 1 = HDETECT
    /// high-accuracy): stored — the accuracy/power tradeoff is below
    /// this clock granularity, the latch behavior is identical.
    pub detectmode: [u32; 2],
    /// RC-decay stimulus for discharge-timing sensors (LED-matrix
    /// light sensor, capacitive touch logo): per-pin time constant in
    /// core ticks (0 = inactive → legacy static input behavior). Set
    /// by the host APIs (set_light_level / gpio_set_touch). While the
    /// guest drives the pin as an output the charge anchor tracks the
    /// driven level; floated to input, IN reads report the decaying
    /// level instead of the static host input latch.
    pub rc_tau: [[u64; 32]; 2],
    pub rc_anchor_level: [[bool; 32]; 2],
    pub rc_anchor_at: [[u64; 32]; 2],
    pub rc_valid: [[bool; 32]; 2],
    /// Rail the floated pin decays toward (set at float time to the
    /// opposite of the driven level: discharge to ground for a
    /// charged-high col/touch pin, rise toward the driven cols for a
    /// floated row sense pin).
    pub rc_target: [[bool; 32]; 2],
    /// Pin currently floated by a GPIOTE event-mode channel binding
    /// (pad is an input supervised by GPIOTE even if GPIO DIR says
    /// output — the CODAL light-sense row configuration).
    pub rc_floated: [[bool; 32]; 2],
}

impl Default for GpioPorts {
    fn default() -> Self {
        Self { out: [0; 2], dir: [0; 2], input_state: [u32::MAX; 2], cnf: [[0; 32]; 2],
               latch: [0; 2], detectmode: [0; 2],
               rc_tau: [[0; 32]; 2], rc_anchor_level: [[false; 32]; 2],
               rc_anchor_at: [[0; 32]; 2], rc_valid: [[false; 32]; 2],
               rc_target: [[false; 32]; 2], rc_floated: [[false; 32]; 2] }
    }
}

impl GpioPorts {
    pub fn read_output_pin(&self, port: u8, pin: u8) -> bool {
        if (port as usize) < 2 && pin < 32 {
            (self.out[port as usize] >> pin) & 1 == 1
        } else { false }
    }
    pub fn set_input_pin(&mut self, port: u8, pin: u8, value: bool) {
        if (port as usize) < 2 && pin < 32 {
            if value { self.input_state[port as usize] |= 1 << pin; }
            else { self.input_state[port as usize] &= !(1 << pin); }
            // Host digital drive wins over RC decay for this pin until
            // the guest next drives it as an output (charge cycle).
            self.rc_valid[port as usize][pin as usize] = false;
            self.sense_eval(port as usize, pin as usize);
        }
    }
    /// SENSE evaluation for one pin: latch the bit when the pin meets its
    /// PIN_CNF SENSE criteria (High/Low) against the IN-read level
    /// (output latch for outputs, input line for inputs — same mix the
    /// IN register reports).
    pub fn sense_eval(&mut self, port: usize, pin: usize) {
        if port >= 2 || pin >= 32 {
            return;
        }
        let sense = (self.cnf[port][pin] >> 16) & 3;
        if sense == 0 {
            return;
        }
        let level = self.effective_level(port, pin, crate::system::instruction_count());
        if (sense == 1 && level) || (sense == 2 && !level) {
            self.latch[port] |= 1 << pin;
        }
    }
    /// NFC-guarded input drive: with antenna pins reserved the level is
    /// inert (returns false = ignored). Threaded through lib.rs so the
    /// UICR read happens outside the bank borrow.
    pub fn set_input_pin_gated(&mut self, port: u8, pin: u8, value: bool, nfc: bool) -> bool {
        if nfc && GpioPorts::nfc_reserved(port as usize, pin as usize) {
            return false;
        }
        self.set_input_pin(port, pin, value);
        true
    }
    pub fn read_input_pin(&self, port: u8, pin: u8) -> bool {
        if (port as usize) < 2 && pin < 32 {
            (self.input_state[port as usize] >> pin) & 1 == 1
        } else { false }
    }
    /// Stamp the charge anchor: pin driven to `level` at `now`.
    pub fn rc_drive(&mut self, port: usize, pin: usize, level: bool, now: u64) {
        if port < 2 && pin < 32 {
            self.rc_anchor_level[port][pin] = level;
            self.rc_anchor_at[port][pin] = now;
            self.rc_valid[port][pin] = true;
        }
    }
    /// Stamp every RC-active output pin with its current OUT level
    /// (called after OUT/OUTSET/OUTCLR writes: the pin being charged
    /// by the guest's discharge-timing sequence re-anchors here).
    pub fn rc_stamp_driven(&mut self, port: usize, now: u64) {
        if port >= 2 { return; }
        for pin in 0..32 {
            if (self.dir[port] >> pin) & 1 == 1 && self.rc_tau[port][pin] > 0 {
                let level = (self.out[port] >> pin) & 1 == 1;
                self.rc_drive(port, pin, level, now);
            }
        }
    }
    /// Direction transitions for RC pins: input->output re-anchors at
    /// the OUT latch level; output->input starts decay from that level.
    pub fn rc_transitions(&mut self, port: usize, old_dir: u32, now: u64) {
        if port >= 2 { return; }
        let new_dir = self.dir[port];
        for pin in 0..32 {
            if self.rc_tau[port][pin] == 0 { continue; }
            let was = (old_dir >> pin) & 1 == 1;
            let is = (new_dir >> pin) & 1 == 1;
            if is && !was {
                let level = (self.out[port] >> pin) & 1 == 1;
                self.rc_drive(port, pin, level, now);
            } else if was && !is {
                self.rc_anchor_at[port][pin] = now;
                self.rc_valid[port][pin] = true;
                self.rc_target[port][pin] = !self.rc_anchor_level[port][pin];
            }
        }
    }
    /// Float the pin for RC decay starting now: anchor at the current
    /// pad level, decay toward the opposite rail (see rc_target).
    /// GPIOTE event-mode binding calls this (pad becomes a supervised
    /// input even if GPIO DIR still says output).
    pub fn rc_float(&mut self, port: usize, pin: usize, now: u64, floated_by_gpiote: bool) {
        if port >= 2 || pin >= 32 {
            return;
        }
        let anchor = self.effective_level(port, pin, now);
        self.rc_anchor_level[port][pin] = anchor;
        self.rc_anchor_at[port][pin] = now;
        // GPIOTE-event float (CODAL sense flows): the drained-low pin
        // rises toward the sense rail (pull-up / driven columns
        // through the LED) — equilibrium 1 regardless of anchor.
        // GPIO float equilibrium follows the pin pull instead.
        self.rc_target[port][pin] = if floated_by_gpiote {
            true
        } else {
            ((self.cnf[port][pin] >> 2) & 3) == 2
        };
        self.rc_valid[port][pin] = true;
        if floated_by_gpiote {
            self.rc_floated[port][pin] = true;
        }

    }
    /// End GPIOTE-event float: pin returns to plain GPIO direction
    /// semantics (decayed level persists only while floated/inputs).
    pub fn rc_unfloat(&mut self, port: usize, pin: usize) {
        if port < 2 && pin < 32 {
            self.rc_floated[port][pin] = false;
        }
    }
    /// Physical pin level at `now` (IN-register semantics): output
    /// latch for outputs (unless GPIOTE-floated); decaying RC level
    /// for floated RC pins; host-driven input_state otherwise.
    pub fn effective_level(&self, port: usize, pin: usize, now: u64) -> bool {
        if port >= 2 || pin >= 32 {
            return false;
        }
        let is_out = (self.dir[port] >> pin) & 1 == 1;
        let tau = self.rc_tau[port][pin];
        let rc_active = tau > 0 && self.rc_valid[port][pin];
        if is_out && !(rc_active && self.rc_floated[port][pin]) {
            return (self.out[port] >> pin) & 1 == 1;
        }
        if !rc_active {
            return (self.input_state[port] >> pin) & 1 == 1;
        }
        let target: f64 = if self.rc_target[port][pin] { 1.0 } else { 0.0 };
        let anchor_v: f64 = if self.rc_anchor_level[port][pin] { 1.0 } else { 0.0 };
        let dt = now.wrapping_sub(self.rc_anchor_at[port][pin]) as f64;
        let v = target + (anchor_v - target) * (-dt / tau as f64).exp();
        v > 0.5
    }
    /// IN-register value with RC overrides applied for floated pins.
    pub fn in_register(&self, port: usize, now: u64) -> u32 {
        let out = self.out[port];
        let dir = self.dir[port];
        let inp = self.input_state[port];
        let mut v = (out & dir) | (inp & !dir);
        for pin in 0..32 {
            if ((dir >> pin) & 1 == 0 || self.rc_floated[port][pin])
                && self.rc_tau[port][pin] > 0
                && self.rc_valid[port][pin]
            {
                if self.effective_level(port, pin, now) {
                    v |= 1 << pin;
                } else {
                    v &= !(1 << pin);
                }
            }
        }
        v
    }
    /// NFC antenna reservation: with UICR.NFCPINS PROTECT=1 (reset), P0.09
    /// and P0.10 are antenna pins — GPIO reads/writes there are inert on
    /// silicon. The flag is threaded in (the bank has no System handle);
    /// `Peripherals::read/write` compute it from the UICR slot.
    pub fn nfc_reserved(port: usize, pin: usize) -> bool {
        port == 0 && (pin == 9 || pin == 10)
    }
    /// Full 32-bit port level for tap helpers (DC pin sampling): output
    /// latch (JS matrix/DC reads drive outputs).
    pub fn read_port(&self, _sys: &System, port: u8) -> u32 {
        if (port as usize) < 2 { self.out[port as usize] } else { 0 }
    }
    fn port_out(&self, port: usize) -> u32 { self.out[port] }
}

/// Capacitive-touch RC constants (core ticks): untouched falls fast
/// (below the guest touched threshold), a finger slows the fall.
pub const TOUCH_TAU_FAST: u64 = 3_000;
pub const TOUCH_TAU_SLOW: u64 = 300_000;

/// Host light level (0..255) → matrix-pin discharge tau (core ticks).
/// 0 = darkness: effectively never falls within the guest timeout.
/// Brighter = faster photodiode discharge (monotonic halving steps).
pub fn tau_for_light_level(level: u32) -> u64 {
    let l = level.min(255);
    if l == 0 {
        return u64::MAX / 4;
    }
    (400_000u64 >> (l >> 4)).max(1_200)
}

/// P0 model (port 0). P1 reuses same struct with port index 1.
pub struct GpioNrf {
    port: usize,
}

impl GpioNrf {
    pub fn new_p0(name: &str) -> Option<Box<dyn Peripheral>> {
        if name == "P0" || name == "GPIO" { Some(Box::new(Self { port: 0 })) } else { None }
    }
    pub fn new_p1(name: &str) -> Option<Box<dyn Peripheral>> {
        if name == "P1" { Some(Box::new(Self { port: 1 })) } else { None }
    }
    /// Combined GPIO block at 0x50000000: P0 regs at +0x500, P1 regs at +0x800
    /// (P1 base 0x50000300 + 0x500). Returns (port, reg_offset) or None.
    fn decode(offset: u32) -> Option<(usize, u32)> {
        if offset >= 0x500 && offset < 0x600 {
            Some((0, offset - 0x500))
        } else if offset >= 0x800 && offset < 0x900 {
            Some((1, offset - 0x800))
        } else if offset >= 0x700 && offset < 0x780 {
            return None; // legacy P0 CNF path below
        } else if offset >= 0xA00 && offset < 0xA80 {
            return None; // legacy P1 CNF path below
        } else {
            None
        }
    }
    fn cnf_idx(offset: u32) -> Option<(usize, usize)> {
        if offset >= 0x700 && offset < 0x780 && (offset & 3) == 0 {
            Some((0, ((offset - 0x700) >> 2) as usize))
        } else if offset >= 0xA00 && offset < 0xA80 && (offset & 3) == 0 {
            Some((1, ((offset - 0xA00) >> 2) as usize))
        } else {
            None
        }
    }
}

impl Peripheral for GpioNrf {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any { self }
    fn read(&mut self, sys: &System, offset: u32) -> u32 {
        let gpio = sys.p.gpio.borrow();
        if let Some((port, i)) = Self::cnf_idx(offset) {
            return if i < 32 { gpio.cnf[port][i] } else { 0 };
        }
        // Combined block: decode port from absolute offset; single-port
        // slots (SVD path) fall back to self.port.
        let (port, reg) = Self::decode(offset).unwrap_or((self.port, offset));
        if let Some((_, i)) = Self::cnf_idx(offset) {
            let _ = i;
        }
        match reg {
            0x04 => gpio.port_out(port),
            0x10 => gpio.in_register(port, crate::system::instruction_count()),
            0x14 => gpio.dir[port],
            0x20 => gpio.latch[port],      // LATCH: sense-met pins
            0x24 => gpio.detectmode[port], // DETECTMODE
            _ => {
                // Legacy per-port offsets (0x504/0x510/0x514 from port base)
                match offset {
                    0x504 => gpio.port_out(port),
                    0x510 => gpio.in_register(port, crate::system::instruction_count()),
                    0x514 => gpio.dir[port],
                    0x520 => gpio.latch[port],
                    0x524 => gpio.detectmode[port],
                    _ => 0,
                }
            }
        }
    }
    fn write(&mut self, sys: &System, offset: u32, value: u32) {
        if let Some((port, i)) = Self::cnf_idx(offset) {
            if i < 32 {
                // NFC antenna pins ignore GPIO configuration while
                // reserved (UICR.NFCPINS PROTECT=1, reset state).
                if GpioPorts::nfc_reserved(port, i)
                    && crate::peripherals::nfct_nrf::nfct_pins_reserved(sys) {
                    return;
                }
                let mut gpio = sys.p.gpio.borrow_mut();
                gpio.cnf[port][i] = value;
                // PIN_CNF.DIR (bit 0) is the direction source of truth on
                // silicon (firmware configures pins via CNF, not DIRSET);
                // keep the cached dir[] in sync so DIR/IN reads agree.
                let was_out = (gpio.dir[port] >> i) & 1 == 1;
                if value & 1 != 0 {
                    gpio.dir[port] |= 1 << i;
                } else {
                    gpio.dir[port] &= !(1 << i);
                }
                // RC charge/release on PIN_CNF direction flips (the
                // light/touch guests drive pins via CNF, not DIRSET).
                let is_out = (gpio.dir[port] >> i) & 1 == 1;
                if gpio.rc_tau[port][i] > 0 && was_out != is_out {
                    let now = crate::system::instruction_count();
                    if is_out {
                        let level = (gpio.out[port] >> i) & 1 == 1;
                        gpio.rc_drive(port, i, level, now);
                    } else {
                        gpio.rc_anchor_at[port][i] = now;
                        gpio.rc_valid[port][i] = true;
                        gpio.rc_target[port][i] = !gpio.rc_anchor_level[port][i];
                    }
                }
                // A fresh SENSE field re-evaluates the pin at once.
                gpio.sense_eval(port, i);
            }
            return;
        }
        let (port, reg) = Self::decode(offset).unwrap_or((self.port, offset));
        let mut gpio = sys.p.gpio.borrow_mut();
        match reg {
            0x04 => {
                gpio.out[port] = value; gpio.rc_stamp_driven(port, crate::system::instruction_count());
                // SENSE monitors the physical pin level, which follows OUT
                // on outputs: re-evaluate every pin (silicon DETECT sees
                // firmware-driven toggles, not just external input edges).
                for pin in 0..32 {
                    gpio.sense_eval(port, pin);
                }
            }
            0x08 => {
                gpio.out[port] |= value; gpio.rc_stamp_driven(port, crate::system::instruction_count());
                for pin in 0..32 {
                    gpio.sense_eval(port, pin);
                }
            }
            0x0C => {
                gpio.out[port] &= !value; gpio.rc_stamp_driven(port, crate::system::instruction_count());
                for pin in 0..32 {
                    gpio.sense_eval(port, pin);
                }
            }
            0x14 => {
                { let old_dir = gpio.dir[port]; gpio.dir[port] = value; gpio.rc_transitions(port, old_dir, crate::system::instruction_count()); }
                // DIR switches the sensed source (latch vs line): re-evaluate.
                for pin in 0..32 {
                    gpio.sense_eval(port, pin);
                }
            }
            0x18 => {
                { let old_dir = gpio.dir[port]; gpio.dir[port] |= value; gpio.rc_transitions(port, old_dir, crate::system::instruction_count()); }
                for pin in 0..32 {
                    gpio.sense_eval(port, pin);
                }
            }
            0x1C => {
                { let old_dir = gpio.dir[port]; gpio.dir[port] &= !value; gpio.rc_transitions(port, old_dir, crate::system::instruction_count()); }
                for pin in 0..32 {
                    gpio.sense_eval(port, pin);
                }
            }
            0x20 => gpio.latch[port] &= !value, // LATCH write-1-clears
            0x24 => gpio.detectmode[port] = value & 1,
            _ => {
                match offset {
                    0x504 => {
                        gpio.out[port] = value; gpio.rc_stamp_driven(port, crate::system::instruction_count());
                        for pin in 0..32 {
                            gpio.sense_eval(port, pin);
                        }
                    }
                    0x508 => {
                        gpio.out[port] |= value; gpio.rc_stamp_driven(port, crate::system::instruction_count());
                        for pin in 0..32 {
                            gpio.sense_eval(port, pin);
                        }
                    }
                    0x50C => {
                        gpio.out[port] &= !value; gpio.rc_stamp_driven(port, crate::system::instruction_count());
                        for pin in 0..32 {
                            gpio.sense_eval(port, pin);
                        }
                    }
                    0x514 => {
                        { let old_dir = gpio.dir[port]; gpio.dir[port] = value; gpio.rc_transitions(port, old_dir, crate::system::instruction_count()); }
                        for pin in 0..32 {
                            gpio.sense_eval(port, pin);
                        }
                    }
                    0x518 => {
                        { let old_dir = gpio.dir[port]; gpio.dir[port] |= value; gpio.rc_transitions(port, old_dir, crate::system::instruction_count()); }
                        for pin in 0..32 {
                            gpio.sense_eval(port, pin);
                        }
                    }
                    0x51C => {
                        { let old_dir = gpio.dir[port]; gpio.dir[port] &= !value; gpio.rc_transitions(port, old_dir, crate::system::instruction_count()); }
                        for pin in 0..32 {
                            gpio.sense_eval(port, pin);
                        }
                    }
                    0x520 => gpio.latch[port] &= !value, // LATCH write-1-clears
                    0x524 => gpio.detectmode[port] = value & 1,
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::test_dummy_system;
    #[test]
    fn p0_outset_clr_and_in() {
        let sys = test_dummy_system();
        let mut p0 = GpioNrf { port: 0 };
        p0.write(&sys, 0x514, 0x1); // DIR = output pin0
        p0.write(&sys, 0x508, 0x1); // OUTSET
        assert_eq!(p0.read(&sys, 0x504), 0x1);
        assert_eq!(p0.read(&sys, 0x510) & 0x1, 0x1);
        p0.write(&sys, 0x50C, 0x1); // OUTCLR
        assert_eq!(p0.read(&sys, 0x504), 0x0);
        // inputs idle HIGH (pull-ups); driving pin1 low reads back low
        assert_eq!(p0.read(&sys, 0x510) & 0x2, 0x2, "pull-up default");
        sys.p.gpio.borrow_mut().set_input_pin(0, 1, false);
        assert_eq!(p0.read(&sys, 0x510) & 0x2, 0x0);
    }
    #[test]
    fn pin_cnf_dir_bit_drives_dir() {
        let sys = test_dummy_system();
        let mut p0 = GpioNrf { port: 0 };
        // P0.21 (matrix row) via PIN_CNF, the way NRF52Pin configures it.
        p0.write(&sys, 0x700 + 21 * 4, 0x1); // DIR=output
        assert_eq!(p0.read(&sys, 0x514) & (1 << 21), 1 << 21);
        p0.write(&sys, 0x508, 1 << 21); // OUTSET
        assert_eq!(p0.read(&sys, 0x510) & (1 << 21), 1 << 21, "driven high");
        p0.write(&sys, 0x700 + 21 * 4, 0x0); // DIR=input
        assert_eq!(p0.read(&sys, 0x514) & (1 << 21), 0, "back to input");
    }
    #[test]
    fn openhw_matrix_read_path_row_low_col_high() {        // OpenHW matrix contract: the lib.rs matrix_state() pixels light
        // exactly when row OUT==0 && col OUT==1 with both DIR=output.
        // Drive them through the same model writes firmware uses.
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        crate::init_for_test(crate::system::WasmSystem::new());
        let sys = crate::sys();
        // Row0 P0.21 low + Col0 P0.28 high, both output.
        sys.p.write(sys, 0x50000518, 4, (1 << 21) | (1 << 28)); // DIRSET
        sys.p.write(sys, 0x5000050C, 4, 1 << 21); // row low
        sys.p.write(sys, 0x50000508, 4, 1 << 28); // col high
        assert!(crate::gpio_read_dir(0, 21), "row dir");
        assert!(crate::gpio_read_dir(0, 28), "col dir");
        let px = crate::matrix_state();
        assert_eq!(px.len(), 25);
        assert_eq!(px[0], 1, "pixel (0,0) lit");
        assert_eq!(px[1], 0, "pixel (0,1) dark (col low)");
        // Row back high extinguishes the pixel (input-gated render).
        sys.p.write(sys, 0x50000508, 4, 1 << 21);
        assert_eq!(crate::matrix_state()[0], 0, "pixel dark when row high");
    }
    #[test]
    fn openhw_matrix_gpiote_task_col_lights() {
        // CODAL design: columns are GPIOTE-task-driven (DIR stays input);
        // rows are GPIO-selected HIGH; per-frame brightness lives in the
        // task channel's OUTINIT (clear = bright). Bit-bang rule above
        // must keep working (no task channels there).
        use crate::system::{lock_boot, test_dummy_system};
        let _g = lock_boot();
        crate::init_for_test(crate::system::WasmSystem::new());
        let sys = crate::sys();
        // Row0 P0.21 output HIGH (selected).
        sys.p.write(sys, 0x50000518, 4, 1 << 21); // DIRSET
        sys.p.write(sys, 0x50000508, 4, 1 << 21); // OUTSET
        // Col0 P0.28 on GPIOTE CH0 task mode, OUTINIT clear (bright).
        sys.p.write(sys, 0x40006510, 4, 3 | (28 << 8));
        // Col1 P0.11 on CH1 task mode, OUTINIT set (dark this frame).
        sys.p.write(sys, 0x40006514, 4, 3 | (11 << 8) | (1 << 20));
        let px = crate::matrix_state();
        assert_eq!(px.len(), 25);
        assert_eq!(px[0], 1, "task col bright + row high lights (0,0)");
        assert_eq!(px[1], 0, "task col OUTINIT-set stays dark (0,1)");
        // Row low deselects even a bright task column.
        sys.p.write(sys, 0x5000050C, 4, 1 << 21);
        assert_eq!(crate::matrix_state()[0], 0, "row low deselects");
    }
    #[test]
    fn sense_latch_and_detectmode() {        // PIN_CNF SENSE High/Low latches LATCH on meeting the level
        // (input changes + CNF programming both evaluate); LATCH is
        // write-1-clear; DETECTMODE stores.
        let sys = test_dummy_system();
        // P0.14 (BTN_A) SENSE Low (active-low button): starts released.
        sys.p.write(&sys, 0x50000700 + 14 * 4, 4, (2 << 16)); // SENSE=Low, DIR=input
        assert_eq!(sys.p.read(&sys, 0x50000520, 4) & (1 << 14), 0, "released: no latch");
        sys.p.gpio.borrow_mut().set_input_pin(0, 14, false); // press
        assert_eq!(sys.p.read(&sys, 0x50000520, 4) & (1 << 14), 1 << 14, "press latches");
        sys.p.gpio.borrow_mut().set_input_pin(0, 14, true); // release: sticky
        assert_eq!(sys.p.read(&sys, 0x50000520, 4) & (1 << 14), 1 << 14, "sticky until cleared");
        sys.p.write(&sys, 0x50000520, 4, 1 << 14); // write-1-clear
        assert_eq!(sys.p.read(&sys, 0x50000520, 4) & (1 << 14), 0, "cleared");
        // SENSE High on P0.15: idle-HIGH input latches at CNF time.
        sys.p.write(&sys, 0x50000700 + 15 * 4, 4, (1 << 16));
        assert_eq!(sys.p.read(&sys, 0x50000520, 4) & (1 << 15), 1 << 15, "CNF programs latch live level");
        // DETECTMODE stores.
        sys.p.write(&sys, 0x50000524, 4, 1);
        assert_eq!(sys.p.read(&sys, 0x50000524, 4), 1, "DETECTMODE");
        // 2nd run: fresh instance, no leak.
        assert_eq!(GpioPorts::default().latch, [0; 2]);
    }
    #[test]
    fn sense_sees_firmware_driven_out_toggles() {
        // SENSE monitors the physical pin level, which follows OUT on
        // outputs: firmware OUTSET/OUTCLR must latch like external edges
        // (silicon DETECT sees both). P0.16 output with SENSE High.
        let sys = test_dummy_system();
        sys.p.write(&sys, 0x50000700 + 16 * 4, 4, 0x1 | (1 << 16)); // DIR=out, SENSE=High
        assert_eq!(sys.p.read(&sys, 0x50000520, 4) & (1 << 16), 0, "starts low: no latch");
        sys.p.write(&sys, 0x50000508, 4, 1 << 16); // OUTSET: rising edge
        assert_eq!(sys.p.read(&sys, 0x50000520, 4) & (1 << 16), 1 << 16, "OUTSET latches");
        sys.p.write(&sys, 0x50000520, 4, 1 << 16); // write-1-clear
        sys.p.write(&sys, 0x5000050C, 4, 1 << 16); // OUTCLR
        assert_eq!(sys.p.read(&sys, 0x50000520, 4) & (1 << 16), 0, "low again: clear");
        // DIR switch re-evaluates the source too.
        sys.p.write(&sys, 0x50000514, 4, 0); // all input (idle HIGH pull-ups)
        assert_eq!(sys.p.read(&sys, 0x50000520, 4) & (1 << 16), 1 << 16, "input HIGH latches");
    }
    #[test]
    fn rc_decay_fall_after_charge_and_float() {
        use crate::system::lock_boot;
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut p0 = GpioNrf { port: 0 };
        sys.p.gpio.borrow_mut().rc_tau[0][5] = 10_000;
        // Charge: pin5 output high (DIR via CNF, OUTSET), then float.
        p0.write(&sys, 0x700 + 5 * 4, 0x3); // CNF: DIR=out, INPUT buf on
        p0.write(&sys, 0x508, 1 << 5); // OUTSET pin5
        p0.write(&sys, 0x700 + 5 * 4, 0x2); // CNF: DIR=input (float, PULL=none)
        assert_eq!(p0.read(&sys, 0x510) & (1 << 5), 1 << 5, "just floated: still high");
        crate::system::INSTRUCTION_COUNT.fetch_add(5_000, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(p0.read(&sys, 0x510) & (1 << 5), 1 << 5, "0.5 tau: e^-0.5=0.61 > 0.5");
        crate::system::INSTRUCTION_COUNT.fetch_add(15_000, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(p0.read(&sys, 0x510) & (1 << 5), 0, "2 tau: e^-2=0.14 < 0.5 fallen");
        // Host digital drive wins immediately over the decay.
        sys.p.gpio.borrow_mut().set_input_pin(0, 5, true);
        assert_eq!(p0.read(&sys, 0x510) & (1 << 5), 1 << 5, "host drive overrides RC");
        // Recharge cycle via DIRSET/DIRCLR also anchors.
        sys.p.gpio.borrow_mut().rc_tau[0][5] = 10_000;
        p0.write(&sys, 0x518, 1 << 5); // DIRSET output (OUT latch still 1)
        p0.write(&sys, 0x51C, 1 << 5); // DIRCLR input: release stamped
        assert_eq!(p0.read(&sys, 0x510) & (1 << 5), 1 << 5, "recharged high");
        crate::system::INSTRUCTION_COUNT.fetch_add(20_000, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(p0.read(&sys, 0x510) & (1 << 5), 0, "falls again after DIRCLR float");
        // 2nd run: fresh ports, RC inactive.
        assert_eq!(GpioPorts::default().rc_tau[0][5], 0, "fresh: RC inactive");
    }
    #[test]
    fn rc_pullup_rises_after_low_drive() {
        use crate::system::lock_boot;
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut p0 = GpioNrf { port: 0 };
        sys.p.gpio.borrow_mut().rc_tau[0][6] = 10_000;
        p0.write(&sys, 0x700 + 6 * 4, 0x3); // DIR=out
        p0.write(&sys, 0x50C, 1 << 6); // OUTCLR: driven low
        // Float with pull-up: CNF DIR=0, INPUT=1, PULL=2 (pull-up).
        p0.write(&sys, 0x700 + 6 * 4, 0x2 | (2 << 2));
        assert_eq!(p0.read(&sys, 0x510) & (1 << 6), 0, "just floated: still low");
        crate::system::INSTRUCTION_COUNT.fetch_add(20_000, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(p0.read(&sys, 0x510) & (1 << 6), 1 << 6, "pull-up charged it high");
    }
    #[test]
    fn rc_gpiote_event_float_rises_despite_dir_output() {
        // CODAL light-sense row: pin is GPIO-output driven low, then a
        // GPIOTE event-mode binding floats it; the pad rises toward
        // the driven columns through the LED (photodiode) — IN reads
        // must follow the decay even though DIR=output.
        use crate::system::lock_boot;
        let _g = lock_boot();
        let sys = test_dummy_system();
        sys.p.gpio.borrow_mut().rc_tau[0][21] = 10_000;
        sys.p.write(&sys, 0x50000700 + 21 * 4, 4, 0x1); // CNF DIR=out
        sys.p.write(&sys, 0x5000050C, 4, 1 << 21); // OUTCLR: driven low
        assert_eq!(sys.p.read(&sys, 0x50000510, 4) & (1 << 21), 0, "driven low");
        sys.p.write(&sys, 0x40006514, 4, 0x11501); // GPIOTE CH1 event P0.21
        assert_eq!(sys.p.read(&sys, 0x50000510, 4) & (1 << 21), 0, "just floated: still low");
        crate::system::INSTRUCTION_COUNT.fetch_add(20_000, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(sys.p.read(&sys, 0x50000510, 4) & (1 << 21), 1 << 21, "rose after 2 tau despite DIR=output");
        sys.p.write(&sys, 0x40006514, 4, 0); // disable channel: unfloat
        assert_eq!(sys.p.read(&sys, 0x50000510, 4) & (1 << 21), 0, "unfloat returns to driven latch");
        // 2nd run: fresh ports, nothing floated.
        assert!(!GpioPorts::default().rc_floated[0][21]);
    }
    #[test]
    fn light_tau_monotonic_and_dark_is_never() {
        assert_eq!(tau_for_light_level(0), u64::MAX / 4, "darkness: never falls");
        assert!(tau_for_light_level(16) > tau_for_light_level(128));
        assert!(tau_for_light_level(128) > tau_for_light_level(255));
        assert_eq!(tau_for_light_level(255), 1_200, "brightest clamps");
        assert_eq!(tau_for_light_level(999), 1_200, "input clamped to 255");
    }
}
