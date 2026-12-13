use crate::system::System;
use super::Peripheral;
use std::sync::{Mutex, OnceLock};
use std::collections::HashMap;

/// QSPI @ 0x40029000 (IRQ 41, external flash). Absent from the nRF52833 SVD
/// revision we ship (nRF52833 has no QSPI peripheral; this models the
/// nRF52840/5340 QSPI IP): TASKS_ACTIVATE 0x000, READSTART 0x004,
/// WRITESTART 0x008, ERASESTART 0x00C, DEACTIVATE 0x010, EVENTS_READY
/// 0x104, STATUS 0x400 (READY bit0), READ.SRC 0x514 / DST 0x518 /
/// CNT 0x51C, WRITE.SRC 0x520 / DST 0x524 / CNT 0x528, ERASE.PTR 0x52C /
/// ERASE.LEN 0x530 (0 = 4KB sector, 1 = 64KB block), ENABLE 0x500.
/// CINSTRCONF/DAT use the PS offsets (0x634/0x638/0x63C) with the legacy
/// engine offsets (0x560/0x564/0x568) aliased. CINSTRCONF layout per PS
/// (nRF52840/5340): OPCODE bits[7:0], LENGTH bits[11:8] (total bytes
/// incl. opcode: 1B=opcode only .. 9B=opcode+BYTE0..BYTE7), LIO2 bit12,
/// LIO3 bit13, WIPWAIT bit14, WREN bit15, LFEN bit16, LFSTOP bit17.
/// Data path is driver-owned (no RAM handle in the model): transfers stage
/// take_*() and complete when the driver moves bytes. The registered flash
/// image backs native tests (and documents the JS contract): complete_write
/// programs it with AND semantics (flash clears 1->0 only), erase fills 0xFF.
pub struct QspiNrf {
    enabled: bool,
    ev_ready: bool,
    intenset: u32,
    read_src: u32,
    read_dst: u32,
    read_cnt: u32,
    read_pending: bool,
    write_src: u32,
    write_dst: u32,
    write_cnt: u32,
    write_pending: bool,
    erase_ptr: u32,
    erase_len: u32,
    erase_pending: bool,
    ifconfig0: u32,
    cinstrconf: u32,
    cinstrdatacnt: u32,
    cinstrdat0: u32,
    cinstrdat1: u32,
}

/// PS CINSTRCONF long-frame bits (nRF52840/5340 QSPI IP).
const CINSTRCONF_LFEN: u32 = 1 << 16;
const CINSTRCONF_LFSTOP: u32 = 1 << 17;

impl Default for QspiNrf {
    fn default() -> Self {
        Self { enabled: false, ev_ready: false, intenset: 0,
               read_src: 0, read_dst: 0, read_cnt: 0, read_pending: false,
               write_src: 0, write_dst: 0, write_cnt: 0, write_pending: false,
               erase_ptr: 0, erase_len: 0, erase_pending: false,
               ifconfig0: 0, cinstrconf: 0, cinstrdatacnt: 0, cinstrdat0: 0, cinstrdat1: 0 }
    }
}

impl QspiNrf {
    pub fn new(name: &str) -> Option<Box<dyn Peripheral>> {
        if name == "QSPI" { Some(Box::new(Self::default())) } else { None }
    }
    fn fire(&self, sys: &System) {
        if self.intenset & 1 != 0 {
            sys.p.nvic.borrow_mut().set_intr_pending(41);
        }
    }
    /// Execute a short custom instruction (<=8 data bytes via
    /// CINSTRDAT0/1) against the registered flash image. Covers the
    /// W25Q command set CP's spi_flash driver issues at init/mount:
    /// JEDEC ID (0x9F), Read Status (0x05/0x35), Write Enable (0x06),
    /// Read Data (0x03, addr24 in DAT0.B0..B2), Page Program (0x02),
    /// Sector/Block/Chip Erase (0x20/0xD8/0xC7), power modes (0xB9/0xAB).
    /// Unknown opcodes complete READY without side effects (guest
    /// polls READY with timeout; a hung peripheral is worse).
    fn exec_cinstr_short(&mut self, sys: &System) {
        // PS CINSTRCONF: OPCODE bits[7:0]; LENGTH bits[11:8] = total
        // frame bytes incl. opcode (1..9), so data bytes = LENGTH-1
        // (1B: opcode only; 2B: +BYTE0; 4B: +BYTE0..2; 9B: +BYTE0..7).
        // nrfx: NRF_QSPI_CINSTR_LEN_4B (=4) for a 3-byte JEDEC read.
        let opcode = (self.cinstrconf & 0xFF) as u8;
        let length = ((self.cinstrconf >> 8) & 0xF) as usize;
        let dat0 = self.cinstrdat0;
        let dat1 = self.cinstrdat1;
        let tx: [u8; 8] = [
            dat0 as u8, (dat0 >> 8) as u8, (dat0 >> 16) as u8, (dat0 >> 24) as u8,
            dat1 as u8, (dat1 >> 8) as u8, (dat1 >> 16) as u8, (dat1 >> 24) as u8,
        ];
        let mut rx = [0u8; 8];
        let mut img_guard = None;
        if let Some(m) = QSPI_FLASH.get() {
            img_guard = Some(m.lock().unwrap());
        }
        let mut img: Option<&mut Vec<u8>> = img_guard.as_deref_mut().and_then(|m| m.get_mut("QSPI"));
        // Address bytes are wire-first in CINSTRDAT0 (BYTE0 = addr[23:16],
        // then [15:8], [7:0]); matches nrfx cinstrdata_set byte order.
        let addr24 = |tx: &[u8; 8]| ((tx[0] as u32) << 16) | ((tx[1] as u32) << 8) | tx[2] as u32;
        match opcode {
            0x9F => { rx[0] = 0xEF; rx[1] = 0x40; rx[2] = 0x17; } // W25Q64JV JEDEC
            0x05 | 0x35 => { rx[0] = 0x00; } // status: not busy, WEL=0
            0x03 => {
                let a = addr24(&tx) as usize;
                if let Some(im) = img.as_deref() {
                    for i in 0..8 { rx[i] = im.get(a + i).copied().unwrap_or(0xFF); }
                } else { rx = [0xFF; 8]; }
            }
            0x02 => {
                let a = addr24(&tx) as usize;
                // Data bytes follow the 3 address bytes in tx[3..8], so
                // at most 5 (valid LENGTH<=9 already implies <=5); the
                // clamp also keeps invalid LENGTH 10..15 in bounds.
                let n = length.saturating_sub(4).min(5);
                if let Some(im) = img.as_deref_mut() {
                    for i in 0..n {
                        if a + i < im.len() { im[a + i] &= tx[3 + i]; }
                    }
                }
            }
            0x20 | 0xD8 => {
                let a = addr24(&tx) as usize;
                let n = if opcode == 0x20 { 4096 } else { 65536 };
                if let Some(im) = img.as_deref_mut() {
                    for i in 0..n { if a + i < im.len() { im[a + i] = 0xFF; } }
                }
            }
            0xC7 => {
                if let Some(im) = img.as_deref_mut() { for b in im.iter_mut() { *b = 0xFF; } }
            }
            _ => { /* WREN/power/unknown: accept, no data */ }
        }
        drop(img);
        drop(img_guard);
        // Response occupies the first LENGTH-1 data bytes (BYTE0 first).
        let n = length.saturating_sub(1).min(8);
        let mut v0: u32 = 0;
        let mut v1: u32 = 0;
        for i in 0..n {
            if i < 4 { v0 |= (rx[i] as u32) << (8 * i); } else { v1 |= (rx[i] as u32) << (8 * (i - 4)); }
        }
        self.cinstrdat0 = v0;
        self.cinstrdat1 = v1;
        self.ev_ready = true;
        self.fire(sys);
    }
}

static QSPI_FLASH: OnceLock<Mutex<HashMap<String, Vec<u8>>>> = OnceLock::new();
fn flash_images() -> &'static Mutex<HashMap<String, Vec<u8>>> {
    QSPI_FLASH.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register an external flash image for the demo/tests (JS provides its own
/// copy; this registry exists so native tests can run without a driver).
pub fn qspi_register_flash(name: &str, data: &[u8]) {
    flash_images().lock().unwrap().insert(name.to_string(), data.to_vec());
}

/// QSPI memory-mapped (XIP) window base: external flash byte at
/// `option::xip addr - XIP_BASE` (52840-IP layout; the 52833 has no QSPI
/// peripheral in its PS, this borrowed model follows the IP window).
pub const XIP_BASE: u32 = 0x1200_0000;
/// XIP window span (128 MiB address decode; image length bounds reads).
pub const XIP_WINDOW: u32 = 0x0800_0000;

/// Byte at an XIP address from the registered "QSPI" flash image, if the
/// address falls in the window and inside the image. Called from the CPU
/// memory layer (data reads + instruction fetch).
pub fn xip_byte(addr: u32) -> Option<u8> {
    let off = addr.checked_sub(XIP_BASE)? as usize;
    if off as u32 >= XIP_WINDOW {
        return None;
    }
    let m = QSPI_FLASH.get()?;
    let img = m.lock().ok()?;
    img.get("QSPI")?.get(off).copied()
}

/// True when `addr` is a readable XIP byte (window + registered image).
pub fn xip_mapped(addr: u32) -> bool {
    xip_byte(addr).is_some()
}

/// Forget all registered images (test isolation; called by reset_globals).
pub fn qspi_clear() {
    if let Some(m) = QSPI_FLASH.get() {
        m.lock().unwrap().clear();
    }
}

fn with_qspi<R>(sys: &System, f: impl FnOnce(&mut QspiNrf) -> R) -> Option<R> {
    for slot in &sys.p.peripherals {
        if slot.start == 0x4002_9000 {
            // try_borrow_mut (P108 family): take/complete paths re-enter
            // via read/write/tick while borrowed; drop instead of panic.
            let mut b = match slot.peripheral.try_borrow_mut() {
                Ok(b) => b,
                Err(_) => return None,
            };
            if let Some(q) = b.as_any_mut().downcast_mut::<QspiNrf>() {
                return Some(f(q));
            }
            return None;
        }
    }
    None
}

/// Take a staged indirect read (src, dst, len); None when idle.
pub fn take_read(sys: &System) -> Option<(u32, u32, u32)> {
    with_qspi(sys, |q| {
        if q.read_pending {
            q.read_pending = false;
            Some((q.read_src, q.read_dst, q.read_cnt))
        } else {
            None
        }
    })
    .flatten()
}

/// Complete a read: driver moved the bytes; READY set (+ IRQ bit 0).
pub fn complete_read(sys: &System) {
    let fire = with_qspi(sys, |q| {
        q.ev_ready = true;
        q.intenset & 1 != 0
    });
    if fire == Some(true) {
        sys.p.nvic.borrow_mut().set_intr_pending(41);
    }
}

/// Take a staged indirect write (src, dst, len); None when idle.
pub fn take_write(sys: &System) -> Option<(u32, u32, u32)> {
    with_qspi(sys, |q| {
        if q.write_pending {
            q.write_pending = false;
            Some((q.write_src, q.write_dst, q.write_cnt))
        } else {
            None
        }
    })
    .flatten()
}

/// Complete a write: program `data` at flash offset `dst` with AND semantics
/// (bits clear 1->0 only), then READY.
pub fn complete_write(sys: &System, dst: u32, data: &[u8]) {
    if let Some(m) = QSPI_FLASH.get() {
        if let Some(img) = m.lock().unwrap().get_mut("QSPI") {
            for (i, &b) in data.iter().enumerate() {
                let idx = dst as usize + i;
                if idx < img.len() {
                    img[idx] &= b;
                }
            }
        }
    }
    let fire = with_qspi(sys, |q| {
        q.ev_ready = true;
        q.intenset & 1 != 0
    });
    if fire == Some(true) {
        sys.p.nvic.borrow_mut().set_intr_pending(41);
    }
}

/// Take a staged erase (ptr, len-code); None when idle.
pub fn take_erase(sys: &System) -> Option<(u32, u32)> {
    with_qspi(sys, |q| {
        if q.erase_pending {
            q.erase_pending = false;
            Some((q.erase_ptr, q.erase_len))
        } else {
            None
        }
    })
    .flatten()
}

/// Complete an erase: 0xFF the backend range, then READY.
pub fn complete_erase(sys: &System, ptr: u32, len_code: u32) {
    let len = if len_code == 1 { 64 * 1024 } else { 4 * 1024 };
    if let Some(m) = QSPI_FLASH.get() {
        if let Some(img) = m.lock().unwrap().get_mut("QSPI") {
            for i in 0..len {
                let idx = ptr as usize + i;
                if idx < img.len() {
                    img[idx] = 0xFF;
                }
            }
        }
    }
    let fire = with_qspi(sys, |q| {
        q.ev_ready = true;
        q.intenset & 1 != 0
    });
    if fire == Some(true) {
        sys.p.nvic.borrow_mut().set_intr_pending(41);
    }
}

/// Read back backend bytes (driver/test helper).
pub fn backend_read(ptr: u32, len: usize) -> Vec<u8> {
    if let Some(m) = QSPI_FLASH.get() {
        if let Some(img) = m.lock().unwrap().get("QSPI") {
            return (0..len).map(|i| img.get(ptr as usize + i).copied().unwrap_or(0xFF)).collect();
        }
    }
    vec![0xFF; len]
}

impl Peripheral for QspiNrf {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any { self }
    fn read(&mut self, _sys: &System, offset: u32) -> u32 {
        match offset {
            0x104 => self.ev_ready as u32,
            0x304 => self.intenset,
            0x400 => 1, // STATUS.READY
            0x500 => self.enabled as u32,
            0x514 => self.read_src,
            0x518 => self.read_dst,
            0x51C => self.read_cnt,
            0x520 => self.write_src,
            0x524 => self.write_dst,
            0x528 => self.write_cnt,
            0x52C => self.erase_ptr,
            0x530 => self.erase_len,
            0x504 => self.ifconfig0,
            0x634 | 0x560 => self.cinstrconf,
            0x638 | 0x564 => self.cinstrdat0,
            0x63C | 0x568 => self.cinstrdat1,
            0x578 => self.cinstrdatacnt,
            _ => 0,
        }
    }
    fn write(&mut self, sys: &System, offset: u32, value: u32) {
        match offset {
            0x000 => self.ev_ready = false, // ACTIVATE
            0x004 => {
                // READSTART: stage unless nothing to move. Long custom
                // instructions (CINSTRCONF.LFEN, from nrfx_qspi_lfm xfers
                // e.g. SFDP reads): flash address from CINSTRDAT0[0..2],
                // length from CINSTRDATACNT, data via READ.DST EasyDMA —
                // staged through the same take_read host pump.
                self.ev_ready = false;
                if self.cinstrconf & CINSTRCONF_LFEN != 0 {
                    self.read_src = ((self.cinstrdat0 & 0xFF) << 16)
                        | (((self.cinstrdat0 >> 8) & 0xFF) << 8)
                        | ((self.cinstrdat0 >> 16) & 0xFF);
                    self.read_cnt = self.cinstrdatacnt & 0x1FF;
                    self.read_pending = self.read_cnt > 0;
                    if !self.read_pending {
                        self.ev_ready = true;
                        self.fire(sys);
                    }
                    return;
                }
                self.read_pending = self.read_cnt > 0;
                if !self.read_pending {
                    self.ev_ready = true;
                    self.fire(sys);
                }
            }
            0x008 => {
                self.ev_ready = false;
                if self.cinstrconf & CINSTRCONF_LFEN != 0 {
                    self.write_dst = ((self.cinstrdat0 & 0xFF) << 16)
                        | (((self.cinstrdat0 >> 8) & 0xFF) << 8)
                        | ((self.cinstrdat0 >> 16) & 0xFF);
                    self.write_cnt = self.cinstrdatacnt & 0x1FF;
                    self.write_pending = self.write_cnt > 0;
                    if !self.write_pending {
                        self.ev_ready = true;
                        self.fire(sys);
                    }
                    return;
                }
                self.write_pending = self.write_cnt > 0;
                if !self.write_pending {
                    self.ev_ready = true;
                    self.fire(sys);
                }
            }
            0x00C => {
                self.ev_ready = false;
                self.erase_pending = true;
            }
            0x010 => { // DEACTIVATE
                self.ev_ready = false;
                self.read_pending = false;
                self.write_pending = false;
                self.erase_pending = false;
            }
            0x104 => if value == 0 { self.ev_ready = false; }
            0x304 => self.intenset |= value & 1,
            0x308 => self.intenset &= !value,
            0x500 => self.enabled = value & 1 == 1,
            0x514 => self.read_src = value,
            0x518 => self.read_dst = value,
            0x51C => self.read_cnt = value & 0xFFFF_FF,
            0x520 => self.write_src = value,
            0x524 => self.write_dst = value,
            0x528 => self.write_cnt = value & 0xFFFF_FF,
            0x52C => self.erase_ptr = value,
            0x530 => self.erase_len = value & 1,
            0x504 => self.ifconfig0 = value,
            0x638 | 0x564 => self.cinstrdat0 = value,
            0x63C | 0x568 => self.cinstrdat1 = value,
            0x578 => self.cinstrdatacnt = value & 0x1FF,
            0x634 | 0x560 => {
                let was_long = self.cinstrconf & CINSTRCONF_LFEN != 0;
                self.cinstrconf = value;
                // Long-transfer finalize (LFEN|LFSTOP): the EasyDMA leg
                // already staged/completed via READSTART/WRITESTART;
                // signal READY for the guest's continue() poll.
                if was_long && value & CINSTRCONF_LFSTOP != 0 {
                    self.ev_ready = true;
                    self.fire(sys);
                    return;
                }
                // Short custom instruction (LFEN=0): executes on CINSTRCONF
                // write (nrfx_qspi_cinstr_xfer: set DAT, clear READY, write
                // CONF, poll READY). Data <=8 bytes via CINSTRDAT0/1.
                // PS layout: OPCODE bits[7:0], LENGTH bits[11:8] (total
                // incl. opcode, 1..9), LFEN bit16, LFSTOP bit17.
                // Long-mode (LFEN) transfers go through EasyDMA paths and
                // are not executed synchronously here.
                if value & CINSTRCONF_LFEN == 0 {
                    self.exec_cinstr_short(sys);
                }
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
    fn cinstr_short_jedec_and_status() {
        // Short custom instruction executes on CINSTRCONF write (PS
        // offsets 0x634/0x638). nrfx word: opcode<<0 | LENGTH<<8, where
        // LENGTH is total frame bytes incl. opcode (PS 1B..9B), so a
        // 3-byte JEDEC read programs LENGTH_4B (=4), RDSR LENGTH_2B (=2).
        // JEDEC ID (0x9F) returns W25Q64 id in CINSTRDAT0 + READY;
        // RDSR (0x05) returns 0x00. (CircuitPython spi_flash init path.)
        let _g = crate::system::lock_boot();
        let sys = test_dummy_system();
        qspi_clear();
        qspi_register_flash("QSPI", &[0xFF; 64]);
        let mut q = QspiNrf::default();
        let conf = |opcode: u32, length: u32| opcode | (length << 8);
        q.write(&sys, 0x634, conf(0x9F, 4)); // JEDEC: opcode+3 data bytes
        assert_eq!(q.read(&sys, 0x638) & 0xFF, 0xEF, "JEDEC manufacturer");
        assert_eq!((q.read(&sys, 0x638) >> 8) & 0xFF, 0x40, "JEDEC mem type");
        assert_eq!((q.read(&sys, 0x638) >> 16) & 0xFF, 0x17, "JEDEC capacity (64Mbit)");
        assert_eq!(q.read(&sys, 0x104), 1, "READY after short instr");
        // LENGTH=3 yields only 2 data bytes (total incl. opcode): the
        // Lane-C raw-3 probe was under-programmed, not an engine bug.
        q.write(&sys, 0x104, 0);
        q.write(&sys, 0x634, conf(0x9F, 3));
        assert_eq!(q.read(&sys, 0x638) & 0xFF, 0xEF, "JEDEC[0] at LENGTH_3B");
        assert_eq!((q.read(&sys, 0x638) >> 16) & 0xFF, 0x00, "no 3rd byte at LENGTH_3B");
        // Legacy engine offsets alias the PS CINSTRCONF/DAT0 block.
        q.write(&sys, 0x104, 0);
        q.write(&sys, 0x560, conf(0x9F, 4));
        assert_eq!(q.read(&sys, 0x564) & 0xFFFFFF, 0x1740EF, "JEDEC via legacy offset");
        q.write(&sys, 0x104, 0);
        q.write(&sys, 0x634, conf(0x05, 2)); // RDSR: opcode+1 data byte
        assert_eq!(q.read(&sys, 0x638) & 0xFF, 0x00, "status not busy");
        assert_eq!(q.read(&sys, 0x104), 1, "READY after RDSR");
        qspi_clear();
    }
    #[test]
    fn cinstr_short_read_pp_roundtrip() {
        // READ (0x03): address wire-first in CINSTRDAT0 BYTE0..2
        // (MSB first), response at BYTE0. LENGTH=7 (opcode+3 addr+3 data).
        // PP (0x02): data follows the address at BYTE3.., LENGTH=6 for
        // addr+2 data; AND semantics. Invalid LENGTH=15 clamps to the
        // 5 data bytes present in DAT0/DAT1 (no out-of-bounds panic).
        let _g = crate::system::lock_boot();
        let sys = test_dummy_system();
        qspi_clear();
        let mut img = vec![0xFFu8; 256];
        img[0x10..0x14].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        qspi_register_flash("QSPI", &img);
        let mut q = QspiNrf::default();
        let conf = |opcode: u32, length: u32| opcode | (length << 8);
        // READ @0x10, 3 bytes.
        q.write(&sys, 0x638, 0x0010_0000); // BYTE2=0x10 (addr[7:0])
        q.write(&sys, 0x63C, 0);
        q.write(&sys, 0x634, conf(0x03, 7));
        assert_eq!(q.read(&sys, 0x638) & 0xFF, 0x11, "READ byte0");
        assert_eq!((q.read(&sys, 0x638) >> 8) & 0xFF, 0x22, "READ byte1");
        assert_eq!((q.read(&sys, 0x638) >> 16) & 0xFF, 0x33, "READ byte2");
        assert_eq!(q.read(&sys, 0x104), 1, "READY after READ");
        // PP @0x20 <- [0x0F, 0xF0] (BYTE3=first data byte, DAT1.BYTE0 next).
        q.write(&sys, 0x104, 0);
        q.write(&sys, 0x638, 0x0F20_0000);
        q.write(&sys, 0x63C, 0xF0);
        q.write(&sys, 0x634, conf(0x02, 6));
        assert_eq!(backend_read(0x20, 2), vec![0x0F, 0xF0], "PP programmed");
        // PP again with AND-clearing bytes, then READ back.
        q.write(&sys, 0x104, 0);
        q.write(&sys, 0x638, 0xFF20_0000);
        q.write(&sys, 0x63C, 0x00);
        q.write(&sys, 0x634, conf(0x02, 6));
        assert_eq!(backend_read(0x20, 2), vec![0x0F, 0x00], "PP AND semantics");
        q.write(&sys, 0x104, 0);
        q.write(&sys, 0x638, 0x0020_0000);
        q.write(&sys, 0x634, conf(0x03, 6)); // opcode+3 addr+2 data
        assert_eq!(q.read(&sys, 0x638) & 0xFF, 0x0F, "READ-back byte0");
        assert_eq!((q.read(&sys, 0x638) >> 8) & 0xFF, 0x00, "READ-back byte1");
        // Invalid LENGTH=15 PP: clamp to 5 data bytes, never panic.
        q.write(&sys, 0x104, 0);
        q.write(&sys, 0x638, 0x0130_0000);
        q.write(&sys, 0x63C, 0x0504_0302);
        q.write(&sys, 0x634, conf(0x02, 15));
        assert_eq!(backend_read(0x30, 5), vec![0x01, 0x02, 0x03, 0x04, 0x05], "PP LENGTH 15 clamped");
        qspi_clear();
    }
    #[test]
    fn cinstr_lfen_bit16_stages_read() {
        // LFEN is PS bit16 (LFSTOP bit17): a CINSTRCONF write with LFEN
        // must not execute a short instruction; READSTART then stages
        // the LFEN long-mode leg (addr from CINSTRDAT0, len from the
        // engine CINSTRDATACNT staging register), and LFEN|LFSTOP
        // finalizes with READY.
        let _g = crate::system::lock_boot();
        let sys = test_dummy_system();
        qspi_clear();
        qspi_register_flash("QSPI", &vec![0xFF; 65536]);
        let w = |off: u32, v: u32| sys.p.write(&sys, 0x4002_9000 + off, 4, v);
        let r = |off: u32| sys.p.read(&sys, 0x4002_9000 + off, 4);
        w(0x500, 1); // ENABLE
        w(0x518, 0x2000_1000); // READ.DST (engine indirect map)
        w(0x578, 4); // CINSTRDATACNT staging len (engine LFEN staging)
        w(0x638, 0x0000_1000); // DAT0 BYTE1=0x10 -> read_src 0x1000
        w(0x634, 0x03 | (1 << 8) | (1 << 16)); // opcode, LENGTH_1B, LFEN
        assert_eq!(r(0x104), 0, "LFEN write does not exec short");
        w(0x004, 1); // READSTART stages the long leg
        assert_eq!(take_read(&sys), Some((0x1000, 0x2000_1000, 4)), "LFEN read staged");
        assert_eq!(r(0x104), 0, "no READY before finalize");
        complete_read(&sys);
        w(0x104, 0); // driver consumed the leg; finalize re-raises READY
        w(0x634, (1 << 16) | (1 << 17)); // LFEN|LFSTOP finalize
        assert_eq!(r(0x104), 1, "READY after LFSTOP");
        qspi_clear();
    }
    #[test]
    fn activate_sets_ready_event() {
        let sys = test_dummy_system();
        let mut q = QspiNrf::default();
        assert_eq!(q.read(&sys, 0x400), 1);
        q.write(&sys, 0x500, 1);
        q.write(&sys, 0x000, 1);
        // ACTIVATE alone stages nothing; READY only after a transfer.
        assert_eq!(q.read(&sys, 0x104), 0);
    }
    #[test]
    fn write_read_erase_roundtrip() {
        use crate::system::{lock_boot, test_dummy_system};
        // QSPI_FLASH is a process-global registry: hold BOOT_LOCK so a
        // parallel test's qspi_clear/reset cannot pull the image mid-test
        // (same discipline as the sd_ble BOOT_LOCK join, P108).
        let _g = lock_boot();
        let sys = test_dummy_system();
        qspi_register_flash("QSPI", &vec![0xFF; 65536]);
        sys.p.write(&sys, 0x40029500, 4, 1); // ENABLE
        sys.p.write(&sys, 0x40029524, 4, 0x1000); // WRITE.DST
        sys.p.write(&sys, 0x40029528, 4, 4); // WRITE.CNT
        sys.p.write(&sys, 0x40029008, 4, 1); // WRITESTART
        let t = take_write(&sys).expect("write staged");
        assert_eq!(t, (0, 0x1000, 4));
        complete_write(&sys, t.1, &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(backend_read(0x1000, 4), vec![0xDE, 0xAD, 0xBE, 0xEF]);
        // Programmed bits only clear: AND semantics.
        sys.p.write(&sys, 0x40029008, 4, 1);
        let _ = take_write(&sys);
        complete_write(&sys, 0x1000, &[0xFF, 0xFF, 0x00, 0xFF]);
        assert_eq!(backend_read(0x1000, 4), vec![0xDE, 0xAD, 0x00, 0xEF]);
        // Indirect read stages (driver would mem_write from backend).
        sys.p.write(&sys, 0x40029514, 4, 0x1000); // READ.SRC
        sys.p.write(&sys, 0x40029518, 4, 0x20001000); // READ.DST
        sys.p.write(&sys, 0x4002951C, 4, 4); // READ.CNT
        sys.p.write(&sys, 0x40029004, 4, 1); // READSTART
        assert_eq!(take_read(&sys), Some((0x1000, 0x20001000, 4)));
        complete_read(&sys);
        assert_eq!(sys.p.read(&sys, 0x40029104, 4), 1, "READY set");
        // Erase the sector back to 0xFF.
        sys.p.write(&sys, 0x4002952C, 4, 0x1000); // ERASE.PTR
        sys.p.write(&sys, 0x40029530, 4, 0); // 4KB
        sys.p.write(&sys, 0x4002900C, 4, 1); // ERASESTART
        let e = take_erase(&sys).expect("erase staged");
        complete_erase(&sys, e.0, e.1);
        assert_eq!(backend_read(0x1000, 4), vec![0xFF; 4]);
        qspi_clear();
    }
}
