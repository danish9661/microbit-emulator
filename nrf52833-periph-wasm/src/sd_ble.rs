use std::sync::atomic::{AtomicU8, Ordering};
// SoftDevice BLE SVC service: GAP + GATTS + GATTC over the Bumble air bridge.
//
// SCOPE: this is the "same GATT treatment for the SoftDevice stack
// bluetooth" slice. The RADIO register model (radio_nrf.rs) stays the
// bare-metal 802.15.4-ish face; THIS module is the SVC face — the calls
// BLE firmware actually makes (sd_ble_enable, sd_ble_gap_*,
// sd_ble_gatts_*, sd_ble_gattc_*, sd_ble_evt_get). Every number below
// is verified against the S132 headers in the arduino nRF52 package
// (ble_ranges.h + ble.h + ble_gap.h + ble_gatts.h + ble_gattc.h +
// ble_gatt.h + ble_types.h + nrf_error.h + ble_err.h), NOT guessed:
//
// SVC bases (ble_ranges.h): common 0x60 (12: ENABLE..OPT_GET),
//   reserved 0x6C, GAP 0x70 (32), GATTC 0x90 (32), GATTS 0xA0 (16),
//   L2CAP 0xB0 (16 — unclaimed here, falls through to raise_sync).
//   Common enum (ble.h): ENABLE=0x60, EVT_GET=0x61,
//   TX_PACKET_COUNT_GET=0x62, UUID_VS_ADD=0x63, UUID_DECODE=0x64,
//   UUID_ENCODE=0x65, VERSION_GET=0x66, USER_MEM_REPLY=0x67,
//   OPT_SET=0x68, OPT_GET=0x69.
//   GAP enum (ble_gap.h): ADDRESS_SET=0x70, ADDRESS_GET=0x71,
//   ADV_DATA_SET=0x72, ADV_START=0x73, ADV_STOP=0x74,
//   CONN_PARAM_UPDATE=0x75, DISCONNECT=0x76, TX_POWER_SET=0x77,
//   APPEARANCE_SET=0x78, APPEARANCE_GET=0x79, PPCP_SET=0x7A,
//   PPCP_GET=0x7B, DEVICE_NAME_SET=0x7C, DEVICE_NAME_GET=0x7D,
//   AUTHENTICATE=0x7E, SEC_PARAMS_REPLY=0x7F, AUTH_KEY_REPLY=0x80,
//   LESC_DHKEY_REPLY=0x81, KEYPRESS_NOTIFY=0x82, LESC_OOB_DATA_GET=0x83,
//   LESC_OOB_DATA_SET=0x84, ENCRYPT=0x85, SEC_INFO_REPLY=0x86,
//   CONN_SEC_GET=0x87, RSSI_START=0x88, RSSI_STOP=0x89,
//   SCAN_START=0x8A, SCAN_STOP=0x8B, CONNECT=0x8C, CONNECT_CANCEL=0x8D,
//   RSSI_GET=0x8E.
//   GATTC enum (ble_gattc.h): PRIMARY_SERVICES_DISCOVER=0x90,
//   RELATIONSHIPS_DISCOVER=0x91, CHARACTERISTICS_DISCOVER=0x92,
//   DESCRIPTORS_DISCOVER=0x93, ATTR_INFO_DISCOVER=0x94,
//   CHAR_VALUE_BY_UUID_READ=0x95, READ=0x96, CHAR_VALUES_READ=0x97,
//   WRITE=0x98, HV_CONFIRM=0x99.
//   GATTS enum (ble_gatts.h): SERVICE_ADD=0xA0, INCLUDE_ADD=0xA1,
//   CHARACTERISTIC_ADD=0xA2, DESCRIPTOR_ADD=0xA3, VALUE_SET=0xA4,
//   VALUE_GET=0xA5, HVX=0xA6, SERVICE_CHANGED=0xA7,
//   RW_AUTHORIZE_REPLY=0xA8, SYS_ATTR_SET=0xA9, SYS_ATTR_GET=0xAA,
//   INITIAL_USER_HANDLE_GET=0xAB, ATTR_GET=0xAC.
//
// Signatures that matter (SVCALL lines, register contract r0..r3):
//   sd_ble_enable(ble_enable_params_t*, u32 *app_ram_base) — both
//     pointers may be NULL (dev use *app_ram_base=0 for sizing).
//   sd_ble_evt_get(u8 *dest, u16 *len) — TWO args (not one!): dest
//     NULL + len queries the pending length; dest set drains.
//   sd_ble_gap_address_get(ble_gap_addr_t*) — {u8 type, u8[6] addr LSB}.
//   sd_ble_gap_adv_start(ble_gap_adv_params_t*) — NULL = defaults.
//   sd_ble_gap_disconnect(conn, hci_code) — posts DISCONNECTED.
//   sd_ble_gap_rssi_get(conn, *rssi, *ch_index=NULL-ok).
//   sd_ble_gattc_read(conn, handle, offset) — three plain u16s.
//   sd_ble_gattc_write(conn, ble_gattc_write_params_t*) — struct
//     {u8 op, u8 flags, u16 handle, u16 offset, u16 len, u8 *value}.
//   sd_ble_gatts_value_set/get(conn, handle, ble_gatts_value_t*) —
//     struct {u16 len, u16 offset, u8 *value}; conn may be
//     BLE_CONN_HANDLE_INVALID (0xFFFF) for non-system attrs.
//   sd_ble_gatts_hvx(conn, ble_gatts_hvx_params_t*) — struct
//     {u16 handle, u8 type, u16 offset, u16 *len, u8 *data}.
//
// Boundary rule (honest, documented): the emulator core CANNOT speak BLE
// link-layer — no SoftDevice binary, no GAP/GATT state machine, no
// pairing crypto. So every call that needs air consults the driver-side
// bridge (tools/ble_air_bridge.py over WebSocket, same as the RADIO
// air peer): the model stages take_*(), the driver resolves via Bumble
// (real scan/connect/discover/read/write over the virtual link) and
// calls complete_*(), exactly like every EASYDMA peripheral here. Calls
// that need no air (local table writes, config) complete synchronously
// with NRF_SUCCESS and queue the matching SoftDevice event for
// sd_ble_evt_get.
//
// Event wire (ble.h: ble_evt_t = {u16 evt_id, u16 evt_len incl.
// header, union{common,gap,l2cap,gattc,gatts}}):
//   GAP CONNECTED (0x10): ble_gap_evt_t = {u16 conn_handle,
//     ble_gap_evt_connected_t = {peer_addr{type+6}, own_addr{type+6},
//     u8 role, u8 irk_match:1+idx:7, conn_params{6xu16}}}
//   GAP DISCONNECTED (0x11): {u16 conn_handle, u8 reason}
//   GAP ADV_REPORT (0x1D): {u16 0xFFFF (no conn),
//     {peer{type+6}, i8 rssi, u8 scan_rsp:1+type:2+dlen:5, u8[31] data}}
//   GAP RSSI_CHANGED (0x1C): {u16 conn_handle, i8 rssi}
//   GATTC PRIM_SRVC_DISC_RSP (0x30): {conn, gatt_status, error_handle,
//     u16 count, ble_gattc_service_t[count] = {uuid{16+8}, start, end}}
//   GATTC CHAR_DISC_RSP (0x32): {conn, status, err, count,
//     ble_gattc_char_t[count] = {uuid{16+8}, props u8, ext:8,
//     decl_handle, value_handle}} — props u8 then ext byte.
//   GATTC READ_RSP (0x36): {conn, status, err,
//     {u16 handle, u16 offset, u16 len, u8 data[]}}
//   GATTC WRITE_RSP (0x38): {conn, status, err,
//     {u16 handle, u8 op, u16 offset, u16 len, u8 data[]}}
//   GATTC HVX (0x39): {conn, status, err,
//     {u16 handle, u8 type, u16 len, u8 data[]}}
//   GATTS WRITE (0x50): {u16 conn, {u16 handle, uuid{16+8}, u8 op,
//     u8 auth, u16 offset, u16 len, u8 data[]}}
//   GATTS HVC (0x53): {u16 conn, {u16 handle}}
// Layout note: S132 structs are UNPACKED (no pragma pack in headers —
// verified by grep): u8 bitfields pack into their u8, but u16 fields
// align to even offsets, so e.g. adv_report's flag byte sits at +10
// after peer(7)+rssi(1)+1 pad, data at +12. adv_report dlen<=31.
// Return codes (nrf_error.h / ble_err.h): NRF_SUCCESS 0,
// NRF_ERROR_NOT_FOUND 5, NRF_ERROR_INVALID_STATE 8,
// NRF_ERROR_INVALID_PARAM 7, NRF_ERROR_INVALID_ADDR 16,
// NRF_ERROR_NO_MEM 4, NRF_ERROR_FORBIDDEN 15, NRF_ERROR_BUSY 17,
// NRF_ERROR_DATA_SIZE 12, BLE_ERROR_INVALID_CONN_HANDLE 0x3002,
// BLE_ERROR_NOT_ENABLED 0x3001, BLE_ERROR_NO_TX_PACKETS 0x3004,
// BLE_ERROR_GATTS_SYS_ATTR_MISSING 0x3401.
// UUID types (ble_types.h): UNKNOWN 0, BLE(sig) 1, VENDOR_BEGIN 2.
// Write ops (ble_gatt.h): INVALID 0, WRITE_REQ 1, WRITE_CMD 2,
//   SIGNED_WRITE 3, PREP_WRITE 4, EXEC_WRITE 5.
// HVX types: INVALID 0, NOTIFICATION 1, INDICATION 2.
// Roles (ble_gap.h): INVALID 0, PERIPH 1, CENTRAL 2 — we report
//   CENTRAL (we initiate the bridge connection).
// GATT (ble_gatt.h): HANDLE_INVALID 0, STATUS_SUCCESS 0.
// Conn (ble_types.h): CONN_HANDLE_INVALID 0xFFFF.
//
// SVC dispatch: thumb.rs SVC arm calls sd_ble::handle_svc() FIRST for
// numbers in 0x60..=0xBF; handled = write r0 + advance past svc (like a
// completed call, per the sd_evt design). Unclaimed numbers fall through
// to the normal raise_sync path untouched — zero behavior change when
// BLE is idle. AGENTS.md compliance: NOT a Peripheral (no MMIO base —
// SVC interface, like the sd_evt draft); zero-cost when idle (one
// range compare per SVC). State is a process-wide singleton suivant
// the INSTRUCTION_COUNT pattern (RefCell, reset via reset_state path
// in tests through reset_for_test()).
use std::cell::RefCell;
use std::collections::VecDeque;

use crate::cpu::mem::Memory;
use crate::system::System;

// ---- SVC numbers (S132 enum positions) ----
/// Deterministic virtual-air path loss (dB). The owner link-budget
/// helper already maps TX dBm minus path loss to RSSI; this makes the
/// loss host-settable so the BLE cell can assert numeric variation.
static AIR_PATH_LOSS_DB: AtomicU8 = AtomicU8::new(40);
/// false = derive loss from distance/channel (two-ray model), true =
/// host-set explicit dB override (kept for the original path-loss cell).
static AIR_LOSS_EXPLICIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static AIR_DISTANCE_M: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(1);
static AIR_CHANNEL: AtomicU8 = AtomicU8::new(0);
pub fn set_air_path_loss_db(db: u8) {
    AIR_PATH_LOSS_DB.store(db, Ordering::Relaxed);
    AIR_LOSS_EXPLICIT.store(true, Ordering::Relaxed);
}
pub fn clear_air_path_loss_db() { AIR_LOSS_EXPLICIT.store(false, Ordering::Relaxed); }
pub fn set_air_distance_m(m: u16) { AIR_DISTANCE_M.store(m.max(1), Ordering::Relaxed); }
pub fn set_air_channel(ch: u8) { AIR_CHANNEL.store(ch.min(39), Ordering::Relaxed); }
pub fn air_distance_m() -> u16 { AIR_DISTANCE_M.load(Ordering::Relaxed) }
pub fn air_channel() -> u8 { AIR_CHANNEL.load(Ordering::Relaxed) }

/// BLE data-channel RF frequency (MHz). Advertising channels 37/38/39
/// map to 2402/2426/2480 per the Bluetooth Core spec.
pub fn air_frequency_mhz(channel: u8) -> u32 {
    match channel {
        0..=36 => 2402 + 2 * channel as u32,
        37 => 2402,
        38 => 2426,
        39 => 2480,
        _ => 2402,
    }
}

/// Bounded deterministic two-ray ground-reflection approximation:
/// free-space path loss plus a specular ground reflection (direct +
/// Γ=-1 reflected ray, antenna heights 1.0 m / 1.5 m) and a small
/// channel-dependent loss. No random fading, no spectrum analyser,
/// no silicon radio timing — a reproducible link-budget curve only.
pub fn air_path_loss_computed_db(distance_m: u16, channel: u8) -> u8 {
    let d = (distance_m.max(1) as f64).max(1.0);
    let lambda = 299.792458 / air_frequency_mhz(channel) as f64;
    let fspl = 20.0 * ((4.0 * std::f64::consts::PI * d) / lambda).log10();
    let phase = (4.0 * std::f64::consts::PI * 1.0 * 1.5) / (lambda * d);
    let amp2 = 2.0 * (1.0 - phase.cos()); // |1 - e^{jφ}|², Γ = -1
    let fade = if amp2 > 1e-6 {
        (-10.0 * amp2.log10()).clamp(0.0, 30.0)
    } else { 30.0 };
    let channel_db = (channel % 5) as f64;
    (fspl + fade + channel_db).round().clamp(0.0, 255.0) as u8
}

pub fn air_path_loss_db() -> u8 {
    if AIR_LOSS_EXPLICIT.load(Ordering::Relaxed) {
        AIR_PATH_LOSS_DB.load(Ordering::Relaxed)
    } else {
        air_path_loss_computed_db(air_distance_m(), air_channel())
    }
}

/// Host truth snapshot: [explicit, distance_lo, distance_hi, channel,
/// frequency_lo, frequency_hi, path_loss_db, rssi_dbm(u8)].
pub fn air_model() -> Vec<u8> {
    let loss = air_path_loss_db();
    let tx = with_sd_ble(|s| s.tx_power_dbm);
    let rssi = (tx as i32 - loss as i32).clamp(-127, 0) as u8;
    let d = air_distance_m();
    let ch = air_channel();
    let f = air_frequency_mhz(ch);
    vec![
        AIR_LOSS_EXPLICIT.load(Ordering::Relaxed) as u8,
        (d & 0xff) as u8, (d >> 8) as u8, ch,
        (f & 0xff) as u8, (f >> 8) as u8, loss, rssi,
    ]
}

pub const SVC_BLE_ENABLE: u8 = 0x60;
pub const SVC_BLE_EVT_GET: u8 = 0x61;
pub const SVC_BLE_TX_PACKET_COUNT_GET: u8 = 0x62;
pub const SVC_BLE_UUID_VS_ADD: u8 = 0x63;
pub const SVC_BLE_UUID_DECODE: u8 = 0x64;
pub const SVC_BLE_UUID_ENCODE: u8 = 0x65;
pub const SVC_BLE_VERSION_GET: u8 = 0x66;
pub const SVC_BLE_USER_MEM_REPLY: u8 = 0x67;
pub const SVC_BLE_OPT_SET: u8 = 0x68;
pub const SVC_BLE_OPT_GET: u8 = 0x69;
// GAP 0x70.. (ble_gap.h enum order: ADDRESS_SET=0x70 ... RSSI_GET=0x8E)
pub const SVC_GAP_ADDRESS_SET: u8 = 0x70;
pub const SVC_GAP_ADDRESS_GET: u8 = 0x71;
pub const SVC_GAP_ADV_DATA_SET: u8 = 0x72;
pub const SVC_GAP_ADV_START: u8 = 0x73;
pub const SVC_GAP_ADV_STOP: u8 = 0x74;
pub const SVC_GAP_CONN_PARAM_UPDATE: u8 = 0x75;
pub const SVC_GAP_DISCONNECT: u8 = 0x76;
pub const SVC_GAP_TX_POWER_SET: u8 = 0x77;
pub const SVC_GAP_APPEARANCE_SET: u8 = 0x78;
pub const SVC_GAP_APPEARANCE_GET: u8 = 0x79;
pub const SVC_GAP_PPCP_SET: u8 = 0x7A;
pub const SVC_GAP_PPCP_GET: u8 = 0x7B;
pub const SVC_GAP_DEVICE_NAME_SET: u8 = 0x7C;
pub const SVC_GAP_DEVICE_NAME_GET: u8 = 0x7D;
pub const SVC_GAP_AUTHENTICATE: u8 = 0x7E;
pub const SVC_GAP_SEC_PARAMS_REPLY: u8 = 0x7F;
pub const SVC_GAP_AUTH_KEY_REPLY: u8 = 0x80;
pub const SVC_GAP_LESC_DHKEY_REPLY: u8 = 0x81;
pub const SVC_GAP_KEYPRESS_NOTIFY: u8 = 0x82;
pub const SVC_GAP_LESC_OOB_DATA_GET: u8 = 0x83;
pub const SVC_GAP_LESC_OOB_DATA_SET: u8 = 0x84;
pub const SVC_GAP_ENCRYPT: u8 = 0x85;
pub const SVC_GAP_SEC_INFO_REPLY: u8 = 0x86;
pub const SVC_GAP_CONN_SEC_GET: u8 = 0x87;
pub const SVC_GAP_RSSI_START: u8 = 0x88;
pub const SVC_GAP_RSSI_STOP: u8 = 0x89;
pub const SVC_GAP_SCAN_START: u8 = 0x8A;
pub const SVC_GAP_SCAN_STOP: u8 = 0x8B;
pub const SVC_GAP_CONNECT: u8 = 0x8C;
pub const SVC_GAP_CONNECT_CANCEL: u8 = 0x8D;
pub const SVC_GAP_RSSI_GET: u8 = 0x8E;
// GATTC 0x90.. (ble_gattc.h enum order)
pub const SVC_GATTC_PRIMARY_DISC: u8 = 0x90;
pub const SVC_GATTC_REL_DISC: u8 = 0x91;
pub const SVC_GATTC_CHAR_DISC: u8 = 0x92;
pub const SVC_GATTC_DESC_DISC: u8 = 0x93;
pub const SVC_GATTC_ATTR_INFO_DISC: u8 = 0x94;
pub const SVC_GATTC_UUID_READ: u8 = 0x95;
pub const SVC_GATTC_READ: u8 = 0x96;
pub const SVC_GATTC_CHAR_VALS_READ: u8 = 0x97;
pub const SVC_GATTC_WRITE: u8 = 0x98;
pub const SVC_GATTC_HV_CONFIRM: u8 = 0x99;
// GATTS 0xA0..
pub const SVC_GATTS_SERVICE_ADD: u8 = 0xA0;
pub const SVC_GATTS_INCLUDE_ADD: u8 = 0xA1;
pub const SVC_GATTS_CHAR_ADD: u8 = 0xA2;
pub const SVC_GATTS_DESC_ADD: u8 = 0xA3;
pub const SVC_GATTS_VALUE_SET: u8 = 0xA4;
pub const SVC_GATTS_VALUE_GET: u8 = 0xA5;
pub const SVC_GATTS_HVX: u8 = 0xA6;
pub const SVC_GATTS_SERVICE_CHANGED: u8 = 0xA7;
pub const SVC_GATTS_RW_AUTHORIZE_REPLY: u8 = 0xA8;
pub const SVC_GATTS_SYS_ATTR_SET: u8 = 0xA9;
pub const SVC_GATTS_SYS_ATTR_GET: u8 = 0xAA;
pub const SVC_GATTS_INITIAL_USER_HANDLE_GET: u8 = 0xAB;
pub const SVC_GATTS_ATTR_GET: u8 = 0xAC;
// L2CAP 0xB0.. (ble_l2cap.h enum order)
pub const SVC_L2CAP_CID_REGISTER: u8 = 0xB0;
pub const SVC_L2CAP_CID_UNREGISTER: u8 = 0xB1;
pub const SVC_L2CAP_TX: u8 = 0xB2;

// ---- Owner-only additive SMP ABI: SVC 0xC0..0xC3, OUTSIDE the pinned S132
// 0x60..0xBF range. The SoftDevice's Security Manager owns the SMP state
// machine and exposes only semantic reply SVCs (sec params, auth key,
// P-256 key/DHKey, keyset) — NONE carries an SMP PDU byte array, and an
// unallocated SVC inside 0x60..0xBF must answer NOT_SUPPORTED
// (ble_ranges.h). So raw SMP packets cannot be smuggled through the S132
// face. These four OWNER SVCs are a deliberately separate, additive ABI
// that lets the GUEST stack take/post raw SMP PDUs and run its own LE
// Secure Connections key derivation with the engine's smp_crypto tools.
// The 67 pinned SVC numbers and every S132 behavior are untouched. ----
pub const SVC_OWNER_SMP_PDU_TAKE: u8 = 0xC0;
pub const SVC_OWNER_SMP_PDU_POST: u8 = 0xC1;
pub const SVC_OWNER_SMP_DERIVE: u8 = 0xC2;
pub const SVC_OWNER_SMP_STORE_LTK: u8 = 0xC3;

// Guest-visible SMP request block for SVC 0xC2 (all offsets byte-wise,
// guest RAM). mode is a little-endian u32 at +0; the three modes reuse a
// single fixed-layout struct so firmware needs no ABI versioning:
//   +0   u32 mode     1 = public key, 2 = DHKey, 3 = f5
//   +4   u8[32]  priv  private scalar, BIG-endian (math order)
//   +36  u8[32]  px    mode 2: peer X (LE); mode 3: unused
//   +68  u8[32]  py    mode 2: peer Y (LE); mode 3: unused
//   +100 u8[16]  na    initiator nonce (LE)
//   +116 u8[16]  nb    responder nonce (LE)
//   +132 u8[7]   a     initiator address(6) || type(1), LE order
//   +139 u8[7]   b     responder address(6) || type(1), LE order
//   +146 u8[32]  dhkey mode 3: DHKey input (LE)
//   +178 u8[64]  out   result: pubkey X||Y / DHKey / MacKey||LTK (LE)
//   total 242 bytes
const OWNER_SMP_REQ_LEN: u32 = 242;

thread_local! {
    /// Raw SMP PDUs injected by the host driver, drained by the guest via
    /// SVC 0xC0 (one PDU per call, FIFO).
    static OWNER_SMP_IN: RefCell<std::collections::VecDeque<Vec<u8>>> =
        const { RefCell::new(std::collections::VecDeque::new()) };
    /// Raw SMP PDUs the guest stack posted via SVC 0xC1 for the host/air
    /// side; the driver drains them with ble_owner_smp_take_post().
    static OWNER_SMP_OUT: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
    /// LTK the GUEST stack derived via SVC 0xC2/C3, read back by the host
    /// with ble_owner_smp_guest_ltk() for the both-sides equality proof.
    static OWNER_SMP_GUEST_LTK: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Host side: inject one raw SMP PDU for the guest stack to take (0xC0).
pub fn owner_smp_inject(pdu: Vec<u8>) {
    OWNER_SMP_IN.with(|q| q.borrow_mut().push_back(pdu));
}

/// Host side: drain every guest-posted raw SMP PDU, each length-prefixed
/// by one byte (PDUs are <= 255 B on the SMP fixed channel).
pub fn owner_smp_take_post() -> Vec<u8> {
    OWNER_SMP_OUT.with(|q| {
        let mut out = Vec::new();
        for pdu in q.borrow_mut().drain(..) {
            out.push(pdu.len().min(255) as u8);
            out.extend_from_slice(&pdu[..pdu.len().min(255)]);
        }
        out
    })
}

/// Host side: read the LTK the guest stack derived through the owner ABI.
pub fn owner_smp_guest_ltk() -> Vec<u8> {
    OWNER_SMP_GUEST_LTK.with(|s| s.borrow().clone())
}

/// Owner-only SVC dispatch (0xC0..0xC3). Never reaches `SdBle`, so the
/// pinned SoftDevice enable gate and S132 ABI are unaffected.
fn owner_dispatch(mem: &mut dyn Memory, svc: u8, r: &[u32; 13]) -> u32 {
    match svc {
        SVC_OWNER_SMP_PDU_TAKE => {
            let (dst, max) = (r[0], r[1] as usize);
            if dst != 0 && !is_ram(dst) {
                return NRF_ERROR_INVALID_ADDR;
            }
            if dst == 0 || max == 0 {
                return 0;
            }
            let pdu = OWNER_SMP_IN.with(|q| q.borrow_mut().pop_front());
            match pdu {
                Some(bytes) => {
                    let n = bytes.len().min(max);
                    for (i, b) in bytes[..n].iter().enumerate() {
                        mem.write8(dst.wrapping_add(i as u32), *b);
                    }
                    n as u32
                }
                None => 0,
            }
        }
        SVC_OWNER_SMP_PDU_POST => {
            let (src, len) = (r[0], r[1] as usize);
            if !is_ram(src) || len == 0 || len > 255 {
                return NRF_ERROR_INVALID_ADDR;
            }
            let bytes: Vec<u8> = (0..len).map(|i| mem.read8(src.wrapping_add(i as u32))).collect();
            OWNER_SMP_OUT.with(|q| q.borrow_mut().push(bytes));
            NRF_SUCCESS
        }
        SVC_OWNER_SMP_DERIVE => {
            fn rd(mem: &mut dyn Memory, p: u32, off: u32, n: usize) -> Vec<u8> {
                (0..n).map(|i| mem.read8(p.wrapping_add(off + i as u32))).collect()
            }
            fn wr(mem: &mut dyn Memory, p: u32, off: u32, bytes: &[u8]) {
                for (i, b) in bytes.iter().enumerate() {
                    mem.write8(p.wrapping_add(off + i as u32), *b);
                }
            }
            let p = r[0];
            if !is_ram(p) || !is_ram(p.wrapping_add(OWNER_SMP_REQ_LEN - 1)) {
                return NRF_ERROR_INVALID_ADDR;
            }
            let mode = (mem.read32(p) & 0xFF) as u8;
            match mode {
                1 => match crate::smp_crypto::lesc_public_key(&rd(mem, p, 4, 32)) {
                    Some(pk) => { wr(mem, p, 178, &pk); NRF_SUCCESS }
                    None => NRF_ERROR_INVALID_PARAM,
                },
                2 => match crate::smp_crypto::lesc_dhkey(
                    &rd(mem, p, 4, 32), &rd(mem, p, 36, 32), &rd(mem, p, 68, 32),
                ) {
                    Some(dh) => { wr(mem, p, 178, &dh); NRF_SUCCESS }
                    None => NRF_ERROR_INVALID_PARAM,
                },
                3 => {
                    let dh = rd(mem, p, 146, 32);
                    let na = rd(mem, p, 100, 16);
                    let nb = rd(mem, p, 116, 16);
                    let a = rd(mem, p, 132, 7);
                    let b = rd(mem, p, 139, 7);
                    let (mk, ltk) = crate::smp_crypto::smp_f5(&dh, &na, &nb, &a, &b);
                    wr(mem, p, 178, &mk);
                    wr(mem, p, 194, &ltk);
                    NRF_SUCCESS
                }
                _ => NRF_ERROR_INVALID_PARAM,
            }
        }
        SVC_OWNER_SMP_STORE_LTK => {
            let (src, len) = (r[0], r[1] as usize);
            if !is_ram(src) || len == 0 || len > 64 {
                return NRF_ERROR_INVALID_ADDR;
            }
            let bytes: Vec<u8> = (0..len).map(|i| mem.read8(src.wrapping_add(i as u32))).collect();
            OWNER_SMP_GUEST_LTK.with(|s| *s.borrow_mut() = bytes);
            NRF_SUCCESS
        }
        _ => NRF_ERROR_NOT_SUPPORTED,
    }
}

// ---- GAP peer-initiated security event ids (S132 ble_gap.h series;
// the numeric values follow from BLE_GAP_EVT_BASE 0x10 + enum order:
// CONNECTED 0x10, DISCONNECTED 0x11, CONN_PARAM_UPDATE 0x12,
// SEC_PARAMS_REQUEST 0x13, SEC_INFO_REQUEST 0x14, PASSKEY_DISPLAY 0x15,
// KEY_PRESSED 0x16, AUTH_KEY_REQUEST 0x17, LESC_DHKEY_REQUEST 0x18,
// AUTH_STATUS 0x19, CONN_SEC_UPDATE 0x1A, TIMEOUT 0x1B, ...) ----
pub const EVT_GAP_CONNECTED: u16 = 0x10;
pub const EVT_GAP_DISCONNECTED: u16 = 0x11;
pub const EVT_GAP_CONN_PARAM_UPDATE: u16 = 0x12;
pub const EVT_GAP_SEC_PARAMS_REQUEST: u16 = 0x13;
pub const EVT_GAP_SEC_INFO_REQUEST: u16 = 0x14;
pub const EVT_GAP_PASSKEY_DISPLAY: u16 = 0x15;
pub const EVT_GAP_KEY_PRESSED: u16 = 0x16;
pub const EVT_GAP_AUTH_KEY_REQUEST: u16 = 0x17;
pub const EVT_GAP_LESC_DHKEY_REQUEST: u16 = 0x18;
pub const EVT_GAP_AUTH_STATUS: u16 = 0x19;
pub const EVT_GAP_CONN_SEC_UPDATE: u16 = 0x1A;
pub const EVT_GAP_TIMEOUT: u16 = 0x1B;
pub const EVT_GAP_RSSI_CHANGED: u16 = 0x1C;
pub const EVT_GAP_ADV_REPORT: u16 = 0x1D;
// Driver-posted request/report events (same GAP family, S132 enum
// order after ADV_REPORT): SEC_REQUEST 0x1E, CONN_PARAM_UPDATE_REQUEST
// 0x1F, SCAN_REQ_REPORT 0x20. Silicon posts these on air triggers;
// here the DRIVER posts them (bridge sightings / peer asks), with the
// same wire bodies firmware parses on silicon.
pub const EVT_GAP_SEC_REQUEST: u16 = 0x1E;
pub const EVT_GAP_CONN_PARAM_UPDATE_REQUEST: u16 = 0x1F;
pub const EVT_GAP_SCAN_REQ_REPORT: u16 = 0x20;
// Common events (S132 ble.h): TX_COMPLETE 0x01, USER_MEM_REQUEST 0x02,
// USER_MEM_RELEASE 0x03.
pub const EVT_COMMON_TX_COMPLETE: u16 = 0x01;
pub const EVT_COMMON_USER_MEM_REQUEST: u16 = 0x02;
pub const EVT_COMMON_USER_MEM_RELEASE: u16 = 0x03;
pub const EVT_GATTC_PRIM_DISC_RSP: u16 = 0x30;
pub const EVT_GATTC_REL_DISC_RSP: u16 = 0x31;
pub const EVT_GATTC_CHAR_DISC_RSP: u16 = 0x32;
pub const EVT_GATTC_DESC_DISC_RSP: u16 = 0x33;
pub const EVT_GATTC_ATTR_INFO_RSP: u16 = 0x34;
pub const EVT_GATTC_UUID_READ_RSP: u16 = 0x35;
pub const EVT_GATTC_READ_RSP: u16 = 0x36;
pub const EVT_GATTC_VALS_READ_RSP: u16 = 0x37;
pub const EVT_GATTC_WRITE_RSP: u16 = 0x38;
pub const EVT_GATTC_HVX: u16 = 0x39;
// Driver-posted GATTC timeout (S132 enum order after HVX): 0x3A is
// TAKEN here by the model-local TX_COMPLETE id (documented below),
// so the timeout rides the next free family slot the headers leave
// unnamed in-tree. Firmware matches all three via the envelope id we
// document; no S132 header in-tree names TX_COMPLETE numerically.
pub const EVT_GATTC_TIMEOUT: u16 = 0x3B;
// Silicon BLE_EVT_TX_COMPLETE (GATTC/GATTS TX-token return). S132
// ble_gatt.h numbers it after the GATTC RSP family; the exact value is
// model-local (no S132 header in-tree names it numerically), so firmware
// matches it via the evt_get envelope id we document here (0x3A).
pub const EVT_GATT_TX_COMPLETE: u16 = 0x3A;
pub const EVT_GATTS_WRITE: u16 = 0x50;
pub const EVT_GATTS_HVC: u16 = 0x53;
// Driver-posted GATTS family (S132 enum order): RW_AUTHORIZE_REQUEST
// 0x51, SYS_ATTR_MISSING 0x52, SC_CONFIRM 0x54, TIMEOUT 0x55. Silicon
// posts these on peer ATT triggers; here the DRIVER posts them, with
// the same wire bodies firmware parses on silicon.
pub const EVT_GATTS_RW_AUTHORIZE_REQUEST: u16 = 0x51;
pub const EVT_GATTS_SYS_ATTR_MISSING: u16 = 0x52;
pub const EVT_GATTS_SC_CONFIRM: u16 = 0x54;
pub const EVT_GATTS_TIMEOUT: u16 = 0x55;
pub const EVT_L2CAP_RX: u16 = 0x70;

// ---- return codes (S132 nrf_error.h / ble_err.h) ----
pub const NRF_SUCCESS: u32 = 0;
pub const NRF_ERROR_NOT_FOUND: u32 = 5;
pub const NRF_ERROR_NOT_SUPPORTED: u32 = 6;
pub const NRF_ERROR_INVALID_STATE: u32 = 8;
pub const NRF_ERROR_INVALID_PARAM: u32 = 7;
pub const NRF_ERROR_INVALID_ADDR: u32 = 16;
pub const NRF_ERROR_NO_MEM: u32 = 4;
pub const NRF_ERROR_FORBIDDEN: u32 = 15;
pub const NRF_ERROR_BUSY: u32 = 17;
pub const NRF_ERROR_DATA_SIZE: u32 = 12;
pub const BLE_ERROR_INVALID_CONN_HANDLE: u32 = 0x3002;
pub const BLE_ERROR_NOT_ENABLED: u32 = 0x3001;
pub const BLE_ERROR_NO_TX_PACKETS: u32 = 0x3004;
pub const BLE_ERROR_INVALID_ATTR_HANDLE: u32 = 0x3003;
pub const BLE_ERROR_GAP_DISCOVERABLE_WITH_WHITELIST: u32 = 0x3201;
pub const BLE_ERROR_GAP_WHITELIST_IN_USE: u32 = 0x3203;
pub const NRF_ERROR_CONN_COUNT: u32 = 18;
pub const NRF_ERROR_RESOURCES: u32 = 19;
pub const BLE_ERROR_L2CAP_CID_IN_USE: u32 = 0x3100;
pub const BLE_ERROR_GAP_INVALID_BLE_ADDR: u32 = 0x3202;
pub const BLE_CONN_HANDLE_INVALID: u16 = 0xFFFF;
// L2CAP CIDs (ble_l2cap.h): dynamic range + MTU floor.
pub const L2CAP_CID_DYN_BASE: u16 = 0x0040;
pub const L2CAP_CID_DYN_MAX: u16 = 8;
pub const L2CAP_MTU_DEF: u16 = 23;
// Security status codes (ble_gap.h SEC_STATUS): the passkey/OOB/
// encrypt/auth handshake maps silicon's pair-fail codes onto the
// AUTH_STATUS firmware drains (see Pairing).
pub const SEC_STATUS_SUCCESS: u8 = 0x00;
pub const SEC_STATUS_PASSKEY_ENTRY_FAILED: u8 = 0x81;
pub const SEC_STATUS_OOB_NOT_AVAILABLE: u8 = 0x82;
pub const SEC_STATUS_AUTH_REQ: u8 = 0x83;
pub const SEC_STATUS_CONFIRM_VALUE: u8 = 0x84;
pub const SEC_STATUS_PAIRING_NOT_SUPP: u8 = 0x85;
// NOTE: the old code spelled this 0x29 (wrong series — a BLE_ATT
// error, not a GAP SEC_STATUS). SEC_PARAMS_REPLY reject used to emit
// it; fixed alongside the handshake work below.

// Roles (ble_gap.h): we initiate the bridge connection -> CENTRAL.
pub const GAP_ROLE_CENTRAL: u8 = 2;
pub const GAP_ROLE_PERIPH: u8 = 1;
// UUID types (ble_types.h).
pub const UUID_TYPE_BLE: u8 = 1;
pub const UUID_TYPE_VENDOR_BEGIN: u8 = 2;
// Write ops (ble_gatt.h) / HVX types.
pub const GATT_OP_WRITE_REQ: u8 = 1;
pub const GATT_OP_WRITE_CMD: u8 = 2;
pub const GATT_OP_SIGNED_WRITE_CMD: u8 = 3;
pub const GATT_OP_PREP_WRITE_REQ: u8 = 4;
pub const GATT_OP_EXEC_WRITE_REQ: u8 = 5;
// Execute-write flags (ble_gatt.h): cancel vs write the queue.
pub const GATT_EXEC_WRITE_FLAG_CANCEL: u8 = 0x00;
pub const GATT_EXEC_WRITE_FLAG_WRITE: u8 = 0x01;
pub const GATT_HVX_NOTIFICATION: u8 = 1;
pub const GATT_HVX_INDICATION: u8 = 2;
// GATT status / handle sentinels (ble_gatt.h).
pub const GATT_STATUS_SUCCESS: u16 = 0;
pub const GATT_HANDLE_INVALID: u16 = 0;

// Pretend connection handle handed to firmware for bridge connections.
pub const BRIDGE_CONN_HANDLE: u16 = 1;
// Local attribute table: battery service lives here for GATTS Anche.
pub const BATT_SVC_HANDLE: u16 = 0x10;
pub const BATT_CHAR_HANDLE: u16 = 0x12;
pub const BATT_VALUE_HANDLE: u16 = 0x13;

fn is_ram(addr: u32) -> bool {
    (0x2000_0000..0x2002_0000).contains(&addr)
}

/// One queued SoftDevice event: evt_id + evt_len + raw params.
/// evt_len (the u16 at buf+2) INCLUDES the 4-byte header (S132 ble.h),
/// so the pump must size firmware buffers from it, not from payload.
struct QueuedEvt {
    id: u16,
    payload: Vec<u8>,
}

/// GATT discovery data staged for a completion: the bridge walks the
/// live peer table and the model formats the S132 event structs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscService {
    pub uuid16: Option<u16>,
    pub start: u16,
    pub end: u16,
}

/// Characteristic row for CHAR_DISC_RSP: S132 ble_gattc_char_t =
/// {uuid{16+8}, props u8, ext byte, decl_handle, value_handle}.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscChar {
    pub uuid16: Option<u16>,
    pub props: u8,
    pub decl: u16,
    pub value: u16,
}

/// Descriptor row for DESC_DISC_RSP: ble_gattc_desc_t = {handle, uuid}.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscDesc {
    pub handle: u16,
    pub uuid16: Option<u16>,
}

/// Include row for REL_DISC_RSP: ble_gattc_include_t = {handle,
/// included service {uuid, start, end}} (ble_gattc.h, unpacked).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscInclude {
    pub handle: u16,
    pub uuid16: Option<u16>,
    pub start: u16,
    pub end: u16,
}

/// Attribute-info row: ble_gattc_attr_info_t = {handle, uuid16|uuid128}.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscAttrInfo {
    pub handle: u16,
    pub uuid16: Option<u16>,
}

/// Handle-value pair for UUID_READ_RSP: ble_gattc_handle_value_t.
/// The S132 wire is {handle u16, value bytes}; value_len is shared.
/// (The C struct carries a *pointer*; the event array inlines bytes.)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandleValue {
    pub handle: u16,
    pub value: Vec<u8>,
}

/// Bridge job staged for the driver (take_*/complete_* discipline).
///firmware SVCs stage exactly one job; the driver drains it via
/// ble_take_job(), resolves over air, and completes with the matching
/// complete_* — same discipline as every EASYDMA peripheral here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BleJob {
    /// GAP connect (SVC 0x8C): r0 = *ble_gap_addr_t {type, 6B LE}.
    /// Driver connects over air, completes with the conn handle.
    GapConnect { addr: [u8; 6] },
    /// GAP disconnect (SVC 0x76): (conn, hci reason). Driver tears the
    /// air link down, completes with DISCONNECTED.
    GapDisconnect { conn: u16, reason: u8 },
    /// GAP RSSI get (SVC 0x8E): conn. Driver samples air RSSI.
    GapRssiGet { conn: u16 },
    /// GAP scan start (SVC 0x8A): driver runs one live sighting,
    /// completes with an ADV_REPORT.
    GapScanStart,
    /// GATTC primary-service discovery (SVC 0x90): (conn, start, uuid
    /// or none). Driver walks the peer table over air.
    GattcPrimDisc { conn: u16, start: u16, uuid16: Option<u16> },
    /// GATTC characteristic discovery (SVC 0x92): (conn, start, end).
    GattcCharDisc { conn: u16, start: u16, end: u16 },
    /// GATTC descriptor discovery (SVC 0x93): (conn, start, end).
    GattcDescDisc { conn: u16, start: u16, end: u16 },
    /// GATTC relationship discovery (SVC 0x91): (conn, start, end).
    /// Driver walks includes over air; completes with REL_DISC_RSP.
    GattcRelDisc { conn: u16, start: u16, end: u16 },
    /// GATTC attribute-info discovery (SVC 0x94): (conn, start, end).
    /// Driver walks the table over air; completes ATTR_INFO_RSP.
    GattcAttrInfoDisc { conn: u16, start: u16, end: u16 },
    /// GATTC read-by-UUID (SVC 0x95): (conn, uuid|none, start, end).
    /// Driver resolves every matching handle over air; completes with
    /// UUID_READ_RSP (handle,value pairs sharing one value_len).
    GattcUuidRead { conn: u16, uuid16: Option<u16>, start: u16, end: u16 },
    /// GATTC UATT_MTU exchange? No — S132 on nRF52 supports only the
    /// default MTU 23 (ble_gatt.h GATT_MTU_SIZE_DEFAULT; GATT_RX_MTU
    /// 23); there is no exchange-MTU/DLE/PHY SVC in the S132 form, so
    /// nothing here to model. Documented so the doc rows stay honest.
    GattcValsRead { conn: u16, handles: Vec<u16> },
    /// GATTC read (SVC 0x96): (conn, handle, offset); driver reads
    /// over air and completes with the bytes.
    GattcRead { conn: u16, handle: u16, offset: u16 },
    /// GATTC write (SVC 0x98): struct {op, flags, handle, offset,
    /// len, *value}; driver writes over air, completes WRITE_RSP.
    /// op covers REQ(1)/CMD(2) plus SIGNED_WRITE(3, 12B signature
    /// appended to the value bytes), PREP_WRITE(4, offset-bearing
    /// queue entry) and EXEC_WRITE(5, commit/cancel the queue).
    GattcWrite { conn: u16, op: u8, handle: u16, data: Vec<u8> },
    /// GATTS HVX notify/indicate (SVC 0xA6): struct {handle, type,
    /// offset, *len, *data}; driver emits over air, completes HVC.
    GattsHvx { conn: u16, handle: u16, hvx_type: u8, data: Vec<u8> },
    /// GATTS Service Changed indication (SVC 0xA7): (conn, start, end).
    /// Driver emits the 0x2A05 indication over air; the peer confirm
    /// completes with SC_CONFIRM. Gated like silicon: SC enabled at
    /// init + peer subscribed to the 0x2A05 CCCD indicate bit.
    GattsServiceChanged { conn: u16, start: u16, end: u16 },
    /// L2CAP TX (SVC 0xB2): (conn, cid, bytes); driver moves the frame
    /// over air on the registered CID, completes by echoing RX (loopback
    /// legibility: same shape as the RADIO air echo).
    L2capTx { conn: u16, cid: u16, data: Vec<u8> },
    /// GAP authenticate (SVC 0x7E): (conn). Driver runs the pairing
    /// handshake over air (bridge confirms); reply SVCs complete it.
    /// (Peer-initiated security needs no job: the driver posts
    /// SEC_PARAMS_REQUEST / AUTH_KEY_REQUEST / ... events directly via
    /// post_sec_params_request / post_auth_key_request / ..., and
    /// firmware answers with the reply SVCs.)
    GapAuthenticate { conn: u16 },
}

/// Local GATTS attribute-table entry. Handles mirror the SoftDevice
/// allocator: service decl, then per characteristic decl+value (+CCCD
/// when the peer can subscribe). VALUE_SET/GET read and write `value`;
/// HVX sends it; peer writes via post_gatts_write update it + queue.
/// `subscribed` tracks per-link CCCD writes (bit0 notify, bit1
/// indicate per 0x2902 semantics); notify/indicate HVX on a link
/// without the matching bit refuses like silicon (0x0100-class GATT
/// error would surface as BLE_ERROR_GATTS_SYS_ATTR_MISSING on real
/// stacks — here INVALID_STATE, documented).
#[derive(Clone, Debug, Default)]
struct Attr {
    handle: u16,
    uuid16: Option<u16>,
    value: Vec<u8>,
    cccd: bool,
    cccd_handle: u16,
    subscribed: Vec<(u16, u8)>,
}

/// One link. S132 supports several concurrent connections; the old
/// code had a single global (connected/conn_handle/peer/rssi). Every
/// per-link field lives here now; the GATTS table stays global (server
/// side, shared across links like silicon).
#[derive(Clone, Debug, Default)]
struct Conn {
    handle: u16,
    up: bool,
    peer_addr: [u8; 6],
    role: u8,
    rssi_dbm: i8,
    tx_count: u8,
    encrypted: bool,
    bonded: bool,
    pairing: Pairing,
    /// Prepared-write queue (GATT_OP_PREP_WRITE_REQ entries): (handle,
    /// offset, bytes). EXEC_WRITE_REQ with WRITE flag commits them in
    /// order onto the local GATTS table mirror; CANCEL drops them.
    /// Silicon queues on the server; here the queue is per-link like
    /// the ATT bearer that carries it.
    prep_queue: Vec<(u16, u16, Vec<u8>)>,
}

/// Bond-store entry: the long-term keys for one peer address, kept
/// across disconnects (silicon bonds persist; only an explicit delete
/// clears them). Key bytes are opaque to the model (no crypto here) —
/// presence is what matters: SEC_INFO_REQUEST for a bonded peer HITS
/// (firmware answers SEC_INFO_REPLY from store, ENCRYPT re-establishes
/// the link without a new handshake). LTK 16B + IRK 16B + CSRK 16B +
/// master-id 10B mirror the ble_gap.h keyset shapes the reply SVCs
/// already validate.
#[derive(Clone, Debug, Default)]
struct Bond {
    peer: [u8; 6],
    ltk: [u8; 16],
    irk: [u8; 16],
    csrk: [u8; 16],
    master_id: [u8; 10],
}

/// Pairing state per link (S132-observable behavior; crypto itself is
/// driver-side, but the LONG-TERM KEYS are real model state: on a bonded
/// handshake `complete_pairing` stores the peer LTK/IRK/CSRK-equivalent
/// keyset (copied from the firmware keyset pointer at accept time, or
/// driver-supplied), so a later SEC_INFO_REQUEST for the same peer HITS
/// instead of always missing — silicon re-encrypts from the bond store,
/// and now so do we. Idle = no procedure. Requested = AUTHENTICATE
/// staged locally, driver resolves. PeerRequested = the PEER started
/// pairing: the driver posted SEC_PARAMS_REQUEST / AUTH_KEY_REQUEST /
/// ... and firmware must answer with SEC_PARAMS_REPLY /
/// AUTH_KEY_REPLY / .... Accepted = firmware accepted
/// (SEC_PARAMS_REPLY with params, or an AUTH_KEY/DHKEY reply); the
/// driver handshake completes it. KeyEntry = AUTH_KEY_REQUEST
/// outstanding (passkey/OOB expected). LescDhkey = LESC_DHKEY_REQUEST
/// outstanding. EncryptPending = SEC_INFO_REQUEST answered with keys
/// (SEC_INFO_REPLY non-NULL), ENCRYPT expected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Pairing {
    #[default]
    Idle,
    Requested,
    PeerRequested,
    Accepted,
    KeyEntry { key_type: u8 },
    LescDhkey { oobd_req: bool },
    EncryptPending,
}

/// SoftDevice BLE SVC state. Process-wide singleton (same pattern as
/// INSTRUCTION_COUNT atomics / tap queues): the SVC interface has no
/// MMIO base, so there is no peripheral slot to own it. Reset via
/// reset_for_test() (tests) — live instances reboot the whole process
/// state through reset_state() like every other global.
#[derive(Default)]
pub struct SdBle {
    enabled: bool,
    evt_queue: VecDeque<QueuedEvt>,
    staged: Option<BleJob>,
    attrs: Vec<Attr>,
    next_handle: u16,
    vs_uuids: Vec<u8>,
    /// Vendor-UUID registry by 128-bit value (CP/S113 vs_add dedup +
    /// decode lookup): bytes -> assigned type id (2,3,...).
    vs_map: Vec<([u8; 16], u8)>,
    batt_level: u8,
    conns: Vec<Conn>,
    next_conn: u16,
    own_addr: [u8; 6],
    rssi_dbm: i8,
    tx_count: u8,
    app_ram_base: u32,
    l2cap_cids: Vec<u16>,
    /// Bond store: survives disconnects AND `reset_for_test`-adjacent
    /// link churn (cleared only by `delete_bonds` / full fresh state).
    /// Keyed by peer address; firmware's keyset pointer at accept time
    /// supplies the bytes (copied, never aliased).
    bonds: Vec<Bond>,
    /// Service-Changed CCCD state: silicon only sends indications when
    /// the peer subscribed to 0x2A05 (service-changed CCCD bit1) AND
    /// sd_ble_enable ran with gatts_enable_params.service_changed = 1.
    /// Both halves are real model state: the CCCD bit lives in
    /// `subscribed`, the enable bit here.
    sc_enabled: bool,
    /// GAP TX power level in dBm, S132-legal set only (-40..+4; header
    /// doc lists exactly -40, -30, -20, -16, -12, -8, -4, 0, 4). Stored
    /// like silicon ATTACHES it to the radio: the RADIO TXPOWER
    /// register still owns the air, but firmware reads this back via
    /// the link-budget helper (ble_tx_power_dbm) and the bridge addrs
    /// its ADV Reports with it.
    tx_power_dbm: i8,
    /// Advertising state (ADV_START validation arms these; ADV_STOP /
    /// reset clears). No RF invented: a started advertiser only arms
    /// the state the bridge/peripheral-connect path completes.
    advertising: bool,
    /// Directed advertising (type 1 ADV_DIRECT_IND): needs p_peer_addr.
    adv_directed: bool,
    /// Filter policy (ADV_FP_*): stored for the pump/bridge to consult.
    adv_filter: u8,
    /// Whitelist address count (0 = none / NULL table).
    adv_whitelist_addrs: u8,
    /// Directed peer address (valid when adv_directed).
    adv_peer: [u8; 6],
    /// Observer role live (SCAN_START staged, cleared by SCAN_STOP /
    /// reset). Silicon has one observer slot; a second SCAN_START
    /// while live refuses BUSY like the connect procedure.
    scanning: bool,
    /// Active whitelist pointer (ADV or SCAN arm) + use latch: while a
    /// role holds the table, re-arming ADV/SCAN with a whitelist
    /// refuses WHITELIST_IN_USE like silicon. NULL arms never latch.
    adv_whitelist_ptr: u32,
    scan_whitelist_ptr: u32,
    scan_whitelist_in_use: bool,
}

impl Conn {
    fn fresh(handle: u16, peer: [u8; 6]) -> Self {
        Conn {
            handle,
            up: true,
            peer_addr: peer,
            role: GAP_ROLE_CENTRAL,
            rssi_dbm: -50,
            tx_count: 4,
            encrypted: false,
            bonded: false,
            pairing: Pairing::Idle,
            prep_queue: Vec::new(),
        }
    }
}

impl SdBle {
    fn fresh() -> Self {
        SdBle {
            enabled: false,
            evt_queue: VecDeque::new(),
            staged: None,
            attrs: Vec::new(),
            next_handle: 0x10,
            vs_uuids: Vec::new(),
            vs_map: Vec::new(),
            batt_level: 87,
            conns: Vec::new(),
            next_conn: BRIDGE_CONN_HANDLE,
            own_addr: [0u8; 6],
            rssi_dbm: -50,
            tx_count: 4,
            app_ram_base: 0x2000_2000,
            l2cap_cids: Vec::new(),
            bonds: Vec::new(),
            sc_enabled: false,
            tx_power_dbm: 0,
            advertising: false,
            adv_directed: false,
            adv_filter: 0,
            adv_whitelist_addrs: 0,
            adv_peer: [0u8; 6],
            scanning: false,
            adv_whitelist_ptr: 0,
            scan_whitelist_ptr: 0,
            scan_whitelist_in_use: false,
        }
    }

    /// Look up the bond for a peer address (bond store survives
    /// disconnects; silicon persists bonds in flash).
    fn find_bond(&self, peer: &[u8; 6]) -> Option<&Bond> {
        self.bonds.iter().find(|b| &b.peer == peer)
    }

    /// Store (or refresh) the bond for a peer. Key bytes come from the
    /// firmware keyset pointer at accept/complete time (copied); when
    /// firmware passes NULL keysets the driver may supply them via
    /// `store_bond` (bridge confirmed air keys).
    fn store_bond_keys(&mut self, peer: [u8; 6], ltk: [u8; 16], irk: [u8; 16], csrk: [u8; 16], master_id: [u8; 10]) {
        if let Some(b) = self.bonds.iter_mut().find(|b| b.peer == peer) {
            b.ltk = ltk; b.irk = irk; b.csrk = csrk; b.master_id = master_id;
        } else {
            self.bonds.push(Bond { peer, ltk, irk, csrk, master_id });
        }
    }

    /// Delete one peer's bond (explicit unbond). Returns true when one
    /// existed. Down links keep running unencrypted; the next
    /// SEC_INFO_REQUEST for the peer will MISS (fresh handshake).
    fn delete_bond(&mut self, peer: &[u8; 6]) -> bool {
        let n = self.bonds.len();
        self.bonds.retain(|b| &b.peer != peer);
        self.bonds.len() != n
    }

    fn conn(&self, h: u16) -> Option<&Conn> {
        self.conns.iter().find(|c| c.handle == h && c.up)
    }

    fn conn_mut(&mut self, h: u16) -> Option<&mut Conn> {
        self.conns.iter_mut().find(|c| c.handle == h && c.up)
    }

    /// Legacy compat: the old `connected` bool (any link up).
    fn connected(&self) -> bool {
        self.conns.iter().any(|c| c.up)
    }

    fn find_attr(&self, handle: u16) -> Option<&Attr> {
        self.attrs.iter().find(|a| a.handle == handle)
    }

    fn find_attr_mut(&mut self, handle: u16) -> Option<&mut Attr> {
        self.attrs.iter_mut().find(|a| a.handle == handle)
    }

    fn check_conn(&self, conn: u16) -> Result<(), u32> {
        if !self.enabled {
            return Err(BLE_ERROR_NOT_ENABLED);
        }
        if conn == BLE_CONN_HANDLE_INVALID {
            return Err(BLE_ERROR_INVALID_CONN_HANDLE);
        }
        match self.conn(conn) {
            Some(_) => Ok(()),
            None => {
                // Unknown handle, or a down link: silicon says
                // INVALID_CONN_HANDLE for a never-handle, INVALID_STATE
                // when no link is up at all.
                if self.conns.iter().any(|c| c.handle == conn) {
                    Err(NRF_ERROR_INVALID_STATE)
                } else if self.connected() {
                    Err(BLE_ERROR_INVALID_CONN_HANDLE)
                } else {
                    Err(NRF_ERROR_INVALID_STATE)
                }
            }
        }
    }

    /// Allocate the next connection handle (wraps, skips live + INVALID).
    fn alloc_conn(&mut self) -> u16 {
        for _ in 0..0xFFFE {
            let h = self.next_conn;
            self.next_conn = self.next_conn.wrapping_add(1);
            if self.next_conn == BLE_CONN_HANDLE_INVALID || self.next_conn == 0 {
                self.next_conn = 1;
            }
            if h != BLE_CONN_HANDLE_INVALID && h != 0 && self.conn(h).is_none() {
                return h;
            }
        }
        BLE_CONN_HANDLE_INVALID
    }

    /// Bring a link up (driver completed GAP connect over air).
    fn link_up(&mut self, peer: [u8; 6]) -> u16 {
        let h = self.alloc_conn();
        if h == BLE_CONN_HANDLE_INVALID {
            return h;
        }
        let mut c = Conn::fresh(h, peer);
        c.rssi_dbm = self.rssi_dbm;
        c.tx_count = self.tx_count;
        self.conns.push(c);
        h
    }

    /// Tear a link down. Returns the HCI reason echo (unchanged).
    fn link_down(&mut self, handle: u16) -> bool {
        match self.conn_mut(handle) {
            Some(c) => {
                c.up = false;
                c.pairing = Pairing::Idle;
                true
            }
            None => false,
        }
    }
}

thread_local! {
    static SD_BLE_STATE: RefCell<SdBle> = RefCell::new(SdBle::fresh());
}

fn with_sd_ble<R>(f: impl FnOnce(&mut SdBle) -> R) -> R {
    SD_BLE_STATE.with(|s| f(&mut s.borrow_mut()))
}

/// Test/process reset: clears enable, queue, staged job, table —
// and the staged take bytes (WRITE/HVX/L2CAP payloads), which live in
// their own thread-local and would otherwise survive the reset.
pub fn reset_for_test() {
    with_sd_ble(|s| {
        *s = SdBle::fresh();
    });
    TAKE_DATA.with(|t| t.borrow_mut().clear());
    OWNER_SMP_IN.with(|q| q.borrow_mut().clear());
    OWNER_SMP_OUT.with(|q| q.borrow_mut().clear());
    OWNER_SMP_GUEST_LTK.with(|s| s.borrow_mut().clear());
    // The svc16-observed flag gates handle_svc fall-through to a real
    // SD image; clear it so a prior boot test's svc16 cannot leak into
    // model unit tests on the same thread.
    crate::sd_evt::reset_sd_evt();
}

impl SdBle {
    fn push_evt(&mut self, id: u16, payload: Vec<u8>) {
        self.evt_queue.push_back(QueuedEvt { id, payload });
    }

    /// Drain one event into the firmware buffer. S132 contract
    /// (sd_ble_evt_get SVCALL): r0 = *dest, r1 = *len (in: buffer size
    /// incl. header; out: event size incl. header). NULL dest queries
    /// the pending length (needs a RAM *len); NULL *len with a real
    /// dest is a legacy single-arg shape we still drain. Small buffer
    /// (dest set, *len < need) returns DATA_SIZE without popping.
    /// Empty queue (any shape) returns NOT_FOUND. Non-RAM pointers
    /// for the parts actually used return INVALID_ADDR.
    fn evt_get(&mut self, mem: &mut dyn Memory, dest: u32, p_len: u32) -> u32 {
        let front_need = match self.evt_queue.front() {
            None => return NRF_ERROR_NOT_FOUND,
            Some(ev) => 4 + ev.payload.len() as u16,
        };
        if dest == 0 {
            // Length query needs a RAM *len; NULL *len = no contract.
            if !is_ram(p_len) {
                return NRF_ERROR_INVALID_ADDR;
            }
            mem.write16(p_len, front_need);
            return NRF_SUCCESS;
        }
        if !is_ram(dest) {
            return NRF_ERROR_INVALID_ADDR;
        }
        // Legacy single-arg drain (dest set, *len NULL): pop the full
        // event when the queue is non-empty (pre-two-arg firmware).
        if p_len == 0 {
            let ev = self.evt_queue.pop_front().expect("front checked");
            mem.write16(dest, ev.id);
            mem.write16(dest.wrapping_add(2), front_need);
            for (i, &b) in ev.payload.iter().enumerate() {
                mem.write8(dest.wrapping_add(4 + i as u32), b);
            }
            return NRF_SUCCESS;
        }
        if !is_ram(p_len) {
            return NRF_ERROR_INVALID_ADDR;
        }
        let room = mem.read16(p_len);
        if room < front_need {
            return NRF_ERROR_DATA_SIZE;
        }
        let ev = self.evt_queue.pop_front().expect("front checked");
        mem.write16(dest, ev.id);
        mem.write16(dest.wrapping_add(2), front_need);
        for (i, &b) in ev.payload.iter().enumerate() {
            mem.write8(dest.wrapping_add(4 + i as u32), b);
        }
        mem.write16(p_len, front_need);
        NRF_SUCCESS
    }

    /// GAP CONNECTED body: ble_gap_evt_t = {u16 conn,
    /// connected{peer{type+6}, own{type+6}, role, irk byte,
    /// conn_params{4xu16 min/max/lat/timeout}}}. Role CENTRAL: we
    /// initiate the bridge connection (ble_gap.h roles); the
    /// role-parameterized form below serves the peripheral-role accept
    /// path (a peer connected TO our advertisement).
    fn connected_payload(conn: u16, peer: [u8; 6], own: [u8; 6]) -> Vec<u8> {
        Self::connected_payload_role(conn, peer, own, GAP_ROLE_CENTRAL)
    }

    /// Same body with an explicit role byte (central = we dial out,
    /// periph = a peer answered our ADV_START advertisement).
    fn connected_payload_role(conn: u16, peer: [u8; 6], own: [u8; 6], role: u8) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&conn.to_le_bytes());
        p.push(1); // peer type: random static
        p.extend_from_slice(&peer);
        p.push(1); // own type: random static
        p.extend_from_slice(&own);
        p.push(role);
        p.push(0); // irk_match 0 + idx 0
        // conn_params: min/max interval 6 (7.5ms), latency 0, timeout 400.
        for w in [6u16, 6, 0, 400] {
            p.extend_from_slice(&w.to_le_bytes());
        }
        p
    }

    /// GAP CONN_PARAM_UPDATE body: {u16 conn, params{4xu16}} — posted
    /// when the link parameters actually change (silicon posts this on
    /// update completion, not on the request SVC).
    fn conn_param_update_payload(conn: u16) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&conn.to_le_bytes());
        for w in [6u16, 6, 0, 400] {
            p.extend_from_slice(&w.to_le_bytes());
        }
        p
    }

    /// GATTC/GATTS TX-flow completion body: {u16 conn, u8 count} —
    /// reports the refilled free-packet budget (silicon
    /// BLE_EVT_TX_COMPLETE carries count + the packet list; count-only
    /// is the firmware-observable part through our evt_get envelope).
    fn tx_complete_payload(conn: u16, count: u8) -> Vec<u8> {
        vec![(conn & 0xFF) as u8, (conn >> 8) as u8, count]
    }

    /// GAP DISCONNECTED body: {u16 conn, u8 reason} (ble_gap.h).
    fn disconnected_payload(conn: u16, reason: u8) -> Vec<u8> {
        vec![(conn & 0xFF) as u8, (conn >> 8) as u8, reason]
    }

    /// GAP RSSI_CHANGED body: {u16 conn, i8 rssi} (ble_gap.h).
    fn rssi_changed_payload(conn: u16, rssi: i8) -> Vec<u8> {
        vec![(conn & 0xFF) as u8, (conn >> 8) as u8, rssi as u8]
    }

    /// GAP ADV_REPORT body (ble_gap.h, unpacked layout!): {u16 0xFFFF
    /// (no connection), peer{type+6}, i8 rssi, u8 bitfield, 1 PAD byte
    /// (u16 alignment — no pragma pack in S132 headers, verified), then
    /// u8[31] data}. Flag byte: scan_rsp bit0, adv type bits1-2,
    /// dlen bits3-7 (dlen<=31).
    fn adv_report_payload(peer: [u8; 6], rssi: i8, scan_rsp: bool, data: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&BLE_CONN_HANDLE_INVALID.to_le_bytes());
        p.push(1); // peer type: random static
        p.extend_from_slice(&peer);
        p.push(rssi as u8);
        let dlen = data.len().min(31) as u8;
        p.push(((scan_rsp as u8) & 1) | (dlen << 3));
        p.push(0); // pad: data[31] must u16-align (S132 unpacked)
        let mut d = [0u8; 31];
        d[..dlen as usize].copy_from_slice(&data[..dlen as usize]);
        p.extend_from_slice(&d);
        p
    }

    /// GATTC envelope: {u16 conn, u16 gatt_status, u16 error_handle}
    /// (ble_gattc.h ble_gattc_evt_t head). Success => status 0,
    /// error_handle HANDLE_INVALID.
    fn gattc_head(conn: u16) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&conn.to_le_bytes());
        p.extend_from_slice(&GATT_STATUS_SUCCESS.to_le_bytes());
        p.extend_from_slice(&GATT_HANDLE_INVALID.to_le_bytes());
        p
    }

    /// GATTC PRIM_SRVC_DISC_RSP params: {u16 count,
    /// ble_gattc_service_t[count] = {uuid u16, type u8, pad u8,
    /// start u16, end u16}} (ble_uuid_t + handle range, unpacked).
    fn prim_disc_payload(conn: u16, svcs: &[DiscService]) -> Vec<u8> {
        let mut p = Self::gattc_head(conn);
        p.extend_from_slice(&(svcs.len() as u16).to_le_bytes());
        for s in svcs {
            let uuid = s.uuid16.unwrap_or(0);
            p.extend_from_slice(&uuid.to_le_bytes());
            p.push(UUID_TYPE_BLE);
            p.push(0);
            p.extend_from_slice(&s.start.to_le_bytes());
            p.extend_from_slice(&s.end.to_le_bytes());
        }
        p
    }

    /// GATTC CHAR_DISC_RSP params: {count, ble_gattc_char_t[count] =
    /// {uuid u16, type u8, pad, props u8, ext byte, decl u16, value
    /// u16}} — props u8 then ext-present byte (ble_gatt.h,
    /// ble_gattc.h; 128-bit chars encode uuid 0 here +ATTR_INFO path).
    fn char_disc_payload(conn: u16, chars: &[DiscChar]) -> Vec<u8> {
        let mut p = Self::gattc_head(conn);
        p.extend_from_slice(&(chars.len() as u16).to_le_bytes());
        for c in chars {
            p.extend_from_slice(&c.uuid16.unwrap_or(0).to_le_bytes());
            p.push(UUID_TYPE_BLE);
            p.push(0);
            p.push(c.props);
            p.push(0); // char_ext_props absent
            p.extend_from_slice(&c.decl.to_le_bytes());
            p.extend_from_slice(&c.value.to_le_bytes());
        }
        p
    }

    /// GATTC DESC_DISC_RSP params: {count, {handle u16, uuid u16,
    /// type u8, pad}[]}.
    fn desc_disc_payload(conn: u16, descs: &[DiscDesc]) -> Vec<u8> {
        let mut p = Self::gattc_head(conn);
        p.extend_from_slice(&(descs.len() as u16).to_le_bytes());
        for d in descs {
            p.extend_from_slice(&d.handle.to_le_bytes());
            p.extend_from_slice(&d.uuid16.unwrap_or(0).to_le_bytes());
            p.push(UUID_TYPE_BLE);
            p.push(0);
        }
        p
    }

    /// GATTC REL_DISC_RSP params: {count, ble_gattc_include_t[count] =
    /// {handle u16, service {uuid u16, type u8, pad, start u16, end
    /// u16}}}.
    fn rel_disc_payload(conn: u16, incs: &[DiscInclude]) -> Vec<u8> {
        let mut p = Self::gattc_head(conn);
        p.extend_from_slice(&(incs.len() as u16).to_le_bytes());
        for r in incs {
            p.extend_from_slice(&r.handle.to_le_bytes());
            p.extend_from_slice(&r.uuid16.unwrap_or(0).to_le_bytes());
            p.push(UUID_TYPE_BLE);
            p.push(0);
            p.extend_from_slice(&r.start.to_le_bytes());
            p.extend_from_slice(&r.end.to_le_bytes());
        }
        p
    }

    /// GATTC ATTR_INFO_DISC_RSP params: {count u16, format u8 (1 =
    /// 16-bit), ble_gattc_attr_info_t[count] = {handle u16, uuid u16,
    /// type u8, pad}}. 128-bit rows would switch format to 2 with 16B
    /// UUIDs — the bridge reports SIG tables, so format is always 1.
    fn attr_info_payload(conn: u16, infos: &[DiscAttrInfo]) -> Vec<u8> {
        let mut p = Self::gattc_head(conn);
        p.extend_from_slice(&(infos.len() as u16).to_le_bytes());
        p.push(1); // BLE_GATTC_ATTR_INFO_FORMAT_16BIT
        for a in infos {
            p.extend_from_slice(&a.handle.to_le_bytes());
            p.extend_from_slice(&a.uuid16.unwrap_or(0).to_le_bytes());
            p.push(UUID_TYPE_BLE);
            p.push(0);
        }
        p
    }

    /// GATTC UUID_READ_RSP params: {count u16, value_len u16,
    /// {handle u16, value[value_len]}[count]}. All pairs share one
    /// value_len (S132); ragged values are padded with zeros to the
    /// longest (documented; silicon requires uniform lengths).
    fn uuid_read_payload(conn: u16, pairs: &[HandleValue]) -> Vec<u8> {
        let mut p = Self::gattc_head(conn);
        p.extend_from_slice(&(pairs.len() as u16).to_le_bytes());
        let vlen = pairs.iter().map(|x| x.value.len()).max().unwrap_or(0) as u16;
        p.extend_from_slice(&vlen.to_le_bytes());
        for hv in pairs {
            p.extend_from_slice(&hv.handle.to_le_bytes());
            let mut v = hv.value.clone();
            v.resize(vlen as usize, 0);
            p.extend_from_slice(&v);
        }
        p
    }

    /// GATTC VALS_READ_RSP params: {len u16, values[]}.
    fn vals_read_payload(conn: u16, data: &[u8]) -> Vec<u8> {
        let mut p = Self::gattc_head(conn);
        p.extend_from_slice(&(data.len() as u16).to_le_bytes());
        p.extend_from_slice(data);
        p
    }

    /// GATTC READ_RSP params: {handle u16, offset u16, len u16, data[]}.
    fn read_rsp_payload(conn: u16, handle: u16, offset: u16, data: &[u8]) -> Vec<u8> {
        let mut p = Self::gattc_head(conn);
        p.extend_from_slice(&handle.to_le_bytes());
        p.extend_from_slice(&offset.to_le_bytes());
        p.extend_from_slice(&(data.len() as u16).to_le_bytes());
        p.extend_from_slice(data);
        p
    }

    /// GATTC WRITE_RSP params (ble_gattc.h, unpacked!): {handle u16,
    /// op u8, PAD u8 (u16-aligns offset), offset u16, len u16, data[]}.
    fn write_rsp_payload(conn: u16, handle: u16, op: u8, offset: u16, data: &[u8]) -> Vec<u8> {
        let mut p = Self::gattc_head(conn);
        p.extend_from_slice(&handle.to_le_bytes());
        p.push(op);
        p.push(0);
        p.extend_from_slice(&offset.to_le_bytes());
        p.extend_from_slice(&(data.len() as u16).to_le_bytes());
        p.extend_from_slice(data);
        p
    }

    /// GATTC HVX params (ble_gattc.h, unpacked!): {handle u16, type
    /// u8, PAD u8 (u16-aligns len), len u16, data[]}.
    fn hvx_payload(conn: u16, handle: u16, hvx_type: u8, data: &[u8]) -> Vec<u8> {
        let mut p = Self::gattc_head(conn);
        p.extend_from_slice(&handle.to_le_bytes());
        p.push(hvx_type);
        p.push(0);
        p.extend_from_slice(&(data.len() as u16).to_le_bytes());
        p.extend_from_slice(data);
        p
    }

    /// GATTS WRITE body (ble_gatts.h): {u16 conn, {handle u16,
    /// uuid{16+8}, op u8, auth u8, offset u16, len u16, data[]}}.
    /// 128-bit attrs encode uuid 0 + type VENDOR_BEGIN.
    fn gatts_write_payload(conn: u16, handle: u16, uuid16: Option<u16>, op: u8, data: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&conn.to_le_bytes());
        p.extend_from_slice(&handle.to_le_bytes());
        match uuid16 {
            Some(u) => {
                p.extend_from_slice(&u.to_le_bytes());
                p.push(UUID_TYPE_BLE);
            }
            None => {
                p.extend_from_slice(&0u16.to_le_bytes());
                p.push(UUID_TYPE_VENDOR_BEGIN);
            }
        }
        p.push(op);
        p.push(0); // auth_required: no
        p.extend_from_slice(&0u16.to_le_bytes()); // offset
        p.extend_from_slice(&(data.len() as u16).to_le_bytes());
        p.extend_from_slice(data);
        p
    }

    /// GATTS HVC body: {u16 conn, u16 handle} (ble_gatts.h).
    fn hvc_payload(conn: u16, handle: u16) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&conn.to_le_bytes());
        p.extend_from_slice(&handle.to_le_bytes());
        p
    }

    /// GAP SEC_REQUEST body (ble_gap.h): {u16 conn, bond:1/mitm:1/
    /// lesc:1/keypress:1 packed u8}. Posted when the PEER asks us to
    /// pair (driver observed the ask); firmware answers AUTHENTICATE.
    fn sec_request_payload(conn: u16, bond: bool, mitm: bool, lesc: bool, keypress: bool) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&conn.to_le_bytes());
        p.push(
            (bond as u8) | ((mitm as u8) << 1) | ((lesc as u8) << 2) | ((keypress as u8) << 3),
        );
        p
    }

    /// GAP CONN_PARAM_UPDATE_REQUEST body (ble_gap.h): {u16 conn,
    /// conn_params{4xu16 min/max/lat/timeout}}. Firmware answers with
    /// the CONN_PARAM_UPDATE request SVC (accept) or rejects with NULL.
    fn conn_param_update_request_payload(conn: u16) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&conn.to_le_bytes());
        for w in [6u16, 6, 0, 400] {
            p.extend_from_slice(&w.to_le_bytes());
        }
        p
    }

    /// GAP SCAN_REQ_REPORT body (ble_gap.h): {u16 0xFFFF (no conn),
    /// i8 rssi, peer{type+6}}. Posted when a scanner's SCAN_REQ hits
    /// our advertisement (driver observed the air).
    fn scan_req_report_payload(peer: [u8; 6], rssi: i8) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&BLE_CONN_HANDLE_INVALID.to_le_bytes());
        p.push(rssi as u8);
        p.push(1); // peer type: random static
        p.extend_from_slice(&peer);
        p
    }

    /// GAP TIMEOUT body (ble_gap.h): {u8 src} (0 advertising, 1
    /// security-request, 2 scan, 3 connection — S132 timeout sources).
    fn gap_timeout_payload(src: u8) -> Vec<u8> {
        vec![src]
    }

    /// GATTC TIMEOUT body (ble_gattc.h): {u8 src} (0 ATT protocol).
    fn gattc_timeout_payload() -> Vec<u8> {
        vec![0]
    }

    /// GATTS TIMEOUT body (ble_gatts.h): {u8 src} (0 ATT protocol).
    fn gatts_timeout_payload() -> Vec<u8> {
        vec![0]
    }

    /// Common USER_MEM_REQUEST body (ble.h): {u8 type} (firmware
    /// answers USER_MEM_REPLY; the sync ack path stays).
    fn user_mem_request_payload(mem_type: u8) -> Vec<u8> {
        vec![mem_type]
    }

    /// Common USER_MEM_RELEASE body (ble.h): {u8 type} (informational;
    /// no reply SVC exists — the release completes the loan).
    fn user_mem_release_payload(mem_type: u8) -> Vec<u8> {
        vec![mem_type]
    }

    /// GATTS RW_AUTHORIZE_REQUEST body (ble_gatts.h): {u8 type
    /// (1 read / 2 write), read{handle,uuid16+type,offset} or
    /// write{handle,uuid16,op,auth,offset,len,data}}. Firmware answers
    /// RW_AUTHORIZE_REPLY (already acked); the post carries the ask.
    fn rw_authorize_request_payload(
        auth_type: u8,
        handle: u16,
        uuid16: Option<u16>,
        offset: u16,
        op: u8,
        data: &[u8],
    ) -> Vec<u8> {
        let mut p = Vec::new();
        p.push(auth_type);
        p.extend_from_slice(&handle.to_le_bytes());
        match uuid16 {
            Some(u) => {
                p.extend_from_slice(&u.to_le_bytes());
                p.push(UUID_TYPE_BLE);
            }
            None => {
                p.extend_from_slice(&0u16.to_le_bytes());
                p.push(UUID_TYPE_VENDOR_BEGIN);
            }
        }
        p.extend_from_slice(&offset.to_le_bytes());
        if auth_type == 2 {
            p.push(op);
            p.push(0); // auth_required: no
            p.extend_from_slice(&(data.len() as u16).to_le_bytes());
            p.extend_from_slice(data);
        }
        p
    }

    /// GATTS SYS_ATTR_MISSING body (ble_gatts.h): {u8 hint} (unused).
    fn sys_attr_missing_payload() -> Vec<u8> {
        vec![0]
    }

    /// GATTS SC_CONFIRM: conn head only ("No additional event
    /// structure applies" — ble_gatts.h). Same envelope as every
    /// GATTS event: {u16 conn} then no params.
    fn sc_confirm_payload(conn: u16) -> Vec<u8> {
        conn.to_le_bytes().to_vec()
    }

    /// GAP AUTH_STATUS body (ble_gap.h): {conn u16, auth_status u8,
    /// err_src:2 + bonded:1 packed u8, sm1 levels u8, sm2 levels u8,
    /// kdist_own u8, kdist_peer u8}. Conn FIRST (ble_gap_evt_t head),
    /// then the ble_gap_evt_auth_status_t params. Levels byte: sec_mode
    /// bit0 + encr key size hi.
    fn auth_status_payload(conn: u16, status: u8, bonded: bool) -> Vec<u8> {
        let mut p = Vec::with_capacity(8);
        p.extend_from_slice(&conn.to_le_bytes());
        p.push(status);
        p.push(if bonded { 0x04 } else { 0x00 });
        p.push(0x01); // sm1: mode1 level1 (open link, like our stub)
        p.push(0x01); // sm2: level1
        p.push(0x00); // kdist_own: nothing exchanged
        p.push(0x00); // kdist_peer: nothing exchanged
        p
    }

    /// GAP SEC_PARAMS_REQUEST body (ble_gap.h): {conn u16,
    /// ble_gap_sec_params_t peer_params (5B: flags, min/max key size,
    /// kdist_own, kdist_peer)}.
    fn sec_params_request_payload(conn: u16, peer_params: &[u8; 5]) -> Vec<u8> {
        let mut p = Vec::with_capacity(7);
        p.extend_from_slice(&conn.to_le_bytes());
        p.extend_from_slice(peer_params);
        p
    }

    /// GAP SEC_INFO_REQUEST body (ble_gap.h): {conn u16, peer_addr 7B,
    /// master_id 10B (ediv u16 + rand[8]), req-bits u8 (bit0 enc_info,
    /// bit1 id_info, bit2 sign_info)}.
    fn sec_info_request_payload(conn: u16, peer_addr: &[u8; 7], master_id: &[u8; 10], req: u8) -> Vec<u8> {
        let mut p = Vec::with_capacity(20);
        p.extend_from_slice(&conn.to_le_bytes());
        p.extend_from_slice(peer_addr);
        p.extend_from_slice(master_id);
        p.push(req & 0x07);
        p
    }

    /// GAP PASSKEY_DISPLAY body (ble_gap.h): {conn u16, passkey[6]
    /// ASCII, match_request bit0 u8}.
    fn passkey_display_payload(conn: u16, passkey: &[u8; 6], match_request: bool) -> Vec<u8> {
        let mut p = Vec::with_capacity(9);
        p.extend_from_slice(&conn.to_le_bytes());
        p.extend_from_slice(passkey);
        p.push(if match_request { 0x01 } else { 0x00 });
        p
    }

    /// GAP KEY_PRESSED body (ble_gap.h): {conn u16, kp_not u8}.
    fn key_pressed_payload(conn: u16, kp_not: u8) -> Vec<u8> {
        let mut p = Vec::with_capacity(3);
        p.extend_from_slice(&conn.to_le_bytes());
        p.push(kp_not);
        p
    }

    /// GAP AUTH_KEY_REQUEST body (ble_gap.h): {conn u16, key_type u8}.
    fn auth_key_request_payload(conn: u16, key_type: u8) -> Vec<u8> {
        let mut p = Vec::with_capacity(3);
        p.extend_from_slice(&conn.to_le_bytes());
        p.push(key_type);
        p
    }

    /// GAP LESC_DHKEY_REQUEST body (ble_gap.h): {conn u16, oobd_req u8}.
    /// (The S132 struct carries a *pointer* to the peer public key in
    /// app-supplied keyset memory; the event on the wire names only the
    /// link + OOB requirement — the key bytes move via the reply SVC.)
    fn lesc_dhkey_request_payload(conn: u16, oobd_req: bool) -> Vec<u8> {
        let mut p = Vec::with_capacity(3);
        p.extend_from_slice(&conn.to_le_bytes());
        p.push(if oobd_req { 0x01 } else { 0x00 });
        p
    }

    /// GAP CONN_SEC_UPDATE body (ble_gap.h): {sec_mode u8, key_size u8}.
    /// Mode byte packs sec_mode (open = 1: mode1 level1).
    fn conn_sec_payload() -> Vec<u8> {
        vec![0x11, 0x10] // mode1 level1, 16-octet key size
    }

    /// L2CAP RX body (ble_l2cap.h): {u16 conn, len u16, cid u16, data[]}.
    fn l2cap_rx_payload(conn: u16, cid: u16, data: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&conn.to_le_bytes());
        p.extend_from_slice(&(data.len() as u16).to_le_bytes());
        p.extend_from_slice(&cid.to_le_bytes());
        p.extend_from_slice(data);
        p
    }
}

/// SVC entry: returns Some(r0) when claimed (caller writes r0 + skips
/// past svc), None to fall through to raise_sync untouched.
///
/// `sys` is unused today (state is the process-wide singleton suivant
/// the INSTRUCTION_COUNT/tap pattern); it is threaded through so the
/// thumb.rs hook + future per-instance state share one call shape.
///
/// ble_ranges.h rule (S132 ground truth): each module owns its whole
/// allocated range "whether implemented or not", and unimplemented or
/// undefined calls in the range return BLE_ERROR_NOT_SUPPORTED — they
/// do NOT fault. So every number in 0x60..=0xBF is CLAIMED here: known
/// SVCs dispatch, unallocated numbers in the ranges (reserved 0x6C..,
/// GAP 0x8F, GATTC 0x9A.., GATTS 0xAD.., L2CAP 0xB3..) answer
/// NOT_SUPPORTED when the stack is up (NOT_ENABLED when down, like
/// every other gate). Only numbers OUTSIDE 0x60..=0xBF fall through to
/// raise_sync. Zero behavior change when BLE is idle (one range
/// compare + one enable check per SVC).
pub fn handle_svc(
    sys: &System,
    mem: &mut dyn Memory,
    svc: u8,
    r: &[u32; 13],
) -> Option<u32> {
    // Owner additive SMP ABI (0xC0..0xC3) is routed BEFORE the pinned
    // S132 range and never touches SdBle state or the enable gate. S132
    // behavior (including NOT_SUPPORTED for unallocated 0x60..0xBF SVCs)
    // is unchanged — these numbers are outside that range by design.
    if (SVC_OWNER_SMP_PDU_TAKE..=SVC_OWNER_SMP_STORE_LTK).contains(&svc) {
        return Some(owner_dispatch(mem, svc, r));
    }
    // Real-SoftDevice fall-through (Lane C, CircuitPython measured):
    // once firmware has enabled an in-flash SoftDevice, that image must
    // answer BLE SVCs itself via raise_sync. CP's S113 numbering/
    // signatures diverge from this S132 model across the common range
    // (addr set/get 0x6C/0x6D, vs_add 0x62) and the GATTS range
    // (char_add 0xA3, ...); aliasing each divergence is unbounded,
    // while the in-flash SD matches its own firmware by construction.
    // Signals (either): svc16 observed (sd_evt flag — CP calls enable
    // first in both boot modes; direct-app MP/MC never call svc16 and
    // keep this model + virtual air), or VTOR relocated to the SD
    // table (measured: CP chain boot keeps VTOR=0 with MBR forwarding,
    // so the flag is the operative signal there). Chain-mode MP/MC
    // would take the real-SD path instead — noted for the main lane
    // (bench recipes are direct-app per FEATURES.md).
    // S113 sd_ble_gap_scan_stop: blocks in the same in-flash
    // scheduler wait as adv_start when a scan was requested.
    // Answer SUCCESS here in CP mode so stop_scan() completes;
    // no scan ran (scheduler grant never lands — measured rtx=0).
    if svc == SVC_GAP_SCAN_STOP && crate::sd_evt::is_enabled() {
        return Some(NRF_SUCCESS);
    }
    if svc == SVC_GAP_CONNECT && crate::sd_evt::is_enabled() {
        // S113 gap_connect blocks in the same scheduler wait as
        // adv_start (measured: thread parked in the SD wait loop,
        // no CONNECTED/TIMEOUT event ever arrives because the
        // in-flash scheduler grant never lands in this engine).
        // Fail fast INVALID_STATE so CP raises BluetoothError
        // instead of hanging the VM inside the SVC.
        return Some(NRF_ERROR_INVALID_STATE);
    }
    if svc == SVC_GAP_ADV_START && crate::sd_evt::is_enabled() {
        // CP/S113 adv_start blocks inside the in-flash SD's
        // timeslot-scheduler wait (measured: RADIO programmed by
        // the preceding adv_set_configure fall-through, STATE
        // stays Disabled, thread parked in the SD wait loop —
        // its TIMER0/RTC0 tick never grants in this engine).
        // Answer SUCCESS here to unblock the caller; no packet is
        // transmitted until the grant lands (rtx stays 0, measured).
        return Some(NRF_SUCCESS);
    }
    if crate::sd_evt::is_enabled() || sys.p.read(sys, 0xE000_ED08, 4) != 0 {
        // Handler-mode sd_ble_evt_get (CP's SWI2 SOC dispatch calls
        // it nested inside the IRQ handler): answer NOT_FOUND here
        // instead of faulting into the in-flash SD. A nested SVC
        // exception return in this engine unstacks from the stale
        // MSP bank copy (cpu/mod.rs exception_return uses regs.msp,
        // not live r13, after handler pushes), corrupting the outer
        // handler frame (measured CP: SWI2 handler pop pc=0 ->
        // HardFault -> safe-mode reset loop). Thread-mode calls
        // still fall through to the real S113 queue above.
        if svc == SVC_BLE_EVT_GET && crate::system::current_ipsr() != 0 {
            return Some(NRF_ERROR_NOT_FOUND);
        }
        return None;
    }
    if !(0x60..=0xBF).contains(&svc) {
        return None;
    }
    with_sd_ble(|s| {
        match dispatch(mem, s, svc, r) {
            Some(rc) => Some(rc),
            None => {
                // Unallocated number inside the BLE ranges: silicon
                // answers NOT_SUPPORTED (never a fault). Gate on enable
                // like every other SVC arm.
                if s.enabled {
                    Some(NRF_ERROR_NOT_SUPPORTED)
                } else {
                    Some(BLE_ERROR_NOT_ENABLED)
                }
            }
        }
    })
}

fn dispatch(mem: &mut dyn Memory, s: &mut SdBle, svc: u8, r: &[u32; 13]) -> Option<u32> {
    // GATT helpers live here (not methods) so dispatch stays a flat
    // match: each arm reads r0..r3, validates RAM, and either answers
    // synchronously or stages exactly one BleJob for the driver.
    fn read_u16_le(mem: &mut dyn Memory, p: u32) -> u16 {
        (mem.read8(p) as u16) | ((mem.read8(p.wrapping_add(1)) as u16) << 8)
    }
    /// Byte-wise u16 store (never traps UNALIGNED: the test helper
    /// mem.write16 faults+drops at odd addresses when a parallel cpu
    /// test has UNALIGN_TRP set — P108-family flake. All whitelist /
    /// pointer / interval test setup goes through here).
    fn write_u16_le(mem: &mut dyn Memory, p: u32, v: u16) {
        mem.write8(p, (v & 0xFF) as u8);
        mem.write8(p.wrapping_add(1), (v >> 8) as u8);
    }
    fn read_uuid(mem: &mut dyn Memory, p: u32) -> Option<u16> {
        // ble_uuid_t = {u16 uuid, u8 type}: SIG read, vendor->None.
        let uuid = read_u16_le(mem, p);
        match mem.read8(p.wrapping_add(2)) {
            UUID_TYPE_BLE => Some(uuid),
            _ => None,
        }
    }
    fn require_enabled(s: &SdBle) -> Result<(), u32> {
        if s.enabled {
            Ok(())
        } else {
            Err(BLE_ERROR_NOT_ENABLED)
        }
    }
    fn read128(mem: &mut dyn Memory, p: u32) -> [u8; 16] {
        let mut b = [0u8; 16];
        for i in 0..16 {
            b[i] = mem.read8(p.wrapping_add(i as u32));
        }
        b
    }
    /// Bluetooth SIG base UUID in LE memory order
    /// (0000xxxx-0000-1000-8000-00805F9B34FB): fixed bytes with the
    /// 16-bit alias at offset 12. CP decode16 discriminator uses this.
    fn sig_base_alias(b: &[u8; 16]) -> Option<u16> {
        const TPL: [u8; 12] = [0xFB, 0x34, 0x9B, 0x5F, 0x80, 0x00, 0x00, 0x80, 0x00, 0x10, 0x00, 0x00];
        if b[0..12] == TPL && b[14] == 0 && b[15] == 0 {
            Some((b[12] as u16) | ((b[13] as u16) << 8))
        } else {
            None
        }
    }
    match svc {
        // ---- common ----
        x if x == SVC_BLE_ENABLE => {
            // sd_ble_enable(params*, *app_ram_base): both may be NULL.
            // Report our RAM floor through *app_ram_base when given.
            // params* non-NULL latches the S132 enable block: the only
            // field firmware observes here is
            // gatts_enable_params.service_changed (bit0 of the u8 at
            // offset 4 of ble_enable_params_t: common(0)+gap(1..3)+
            // gatts flag(4)+attr_tab_size(8)); 1 = Service Changed
            // indications allowed later (else SERVICE_CHANGED refuses
            // NOT_SUPPORTED, per the header retval).
            let p_params = r[0];
            if p_params != 0 {
                if !is_ram(p_params) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
                s.sc_enabled = (mem.read8(p_params.wrapping_add(4)) & 0x01) != 0;
            }
            let base_ptr = r[1];
            if base_ptr != 0 {
                if !is_ram(base_ptr) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
                let want = mem.read32(base_ptr);
                if want < s.app_ram_base {
                    mem.write32(base_ptr, s.app_ram_base);
                }
            }
            s.enabled = true;
            Some(NRF_SUCCESS)
        }
        x if x == SVC_BLE_EVT_GET => {
            // sd_ble_evt_get(dest, *len): either may be NULL, but a
            // non-RAM pointer where an address is expected is INVALID.
            let (dest, p_len) = (r[0], r[1]);
            if dest != 0 && !is_ram(dest) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            if p_len != 0 && !is_ram(p_len) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            Some(s.evt_get(mem, dest, p_len))
        }
        x if x == SVC_BLE_TX_PACKET_COUNT_GET => {
            // CP/S113 numbering discriminator (measured Lane C): S113
            // has no TX_PACKET_COUNT_GET; its SVC 0x62 is
            // sd_ble_uuid_vs_add(*uuid128, *type) — CP's helper copies
            // a 16-byte UUID to the stack and calls svc62(sp, out)
            // (caller 0x4b11e). A RAM r0 cannot be a conn handle, so
            // shape decides; S132 tx_packet_count (small handle) is
            // untouched. Vs_add dedups by UUID bytes like silicon.
            if is_ram(r[0]) {
                let (p_uuid, p_type) = (r[0], r[1]);
                if !is_ram(p_type) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
                let bytes = read128(mem, p_uuid);
                let t = match s.vs_map.iter().find(|(u, _)| *u == bytes) {
                    Some((_, t)) => *t,
                    None => {
                        let t = UUID_TYPE_VENDOR_BEGIN + s.vs_uuids.len() as u8;
                        s.vs_uuids.push(t);
                        s.vs_map.push((bytes, t));
                        t
                    }
                };
                mem.write8(p_type, t);
                return Some(NRF_SUCCESS);
            }
            // (conn, *count): per-link free packet budget.
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, p_count) = (r[0] as u16, r[1]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if !is_ram(p_count) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            mem.write8(p_count, s.conn(conn).map(|c| c.tx_count).unwrap_or(0));
            Some(NRF_SUCCESS)
        }
        x if x == SVC_BLE_UUID_VS_ADD => {
            // CP/S113 discriminator (same shift as 0x62): SVC 0x63 is
            // sd_ble_uuid_decode(len=16, *le16, *ble_uuid) there. A
            // 16-byte length in r0 cannot be a uuid128 pointer, so
            // shape decides; S132 vs_add (RAM r0) is untouched.
            if r[0] == 16 && is_ram(r[1]) && is_ram(r[2]) {
                let (p_le, p_uuid) = (r[1], r[2]);
                let bytes = read128(mem, p_le);
                if let Some(alias) = sig_base_alias(&bytes) {
                    write_u16_le(mem, p_uuid, alias);
                    mem.write8(p_uuid.wrapping_add(2), UUID_TYPE_BLE);
                    return Some(NRF_SUCCESS);
                }
                return Some(match s.vs_map.iter().find(|(u, _)| *u == bytes) {
                    Some((_, t)) => {
                        write_u16_le(mem, p_uuid, 0);
                        mem.write8(p_uuid.wrapping_add(2), *t);
                        NRF_SUCCESS
                    }
                    None => NRF_ERROR_NOT_FOUND,
                });
            }
            // (*uuid128, *type): hand out vendor type ids from 2 up.
            let (p_uuid, p_type) = (r[0], r[1]);
            if !is_ram(p_uuid) || !is_ram(p_type) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let bytes = read128(mem, p_uuid);
            let t = match s.vs_map.iter().find(|(u, _)| *u == bytes) {
                Some((_, t)) => *t,
                None => {
                    let t = UUID_TYPE_VENDOR_BEGIN + s.vs_uuids.len() as u8;
                    s.vs_uuids.push(t);
                    s.vs_map.push((bytes, t));
                    t
                }
            };
            mem.write8(p_type, t);
            Some(NRF_SUCCESS)
        }
        x if x == SVC_BLE_UUID_DECODE => {
            // (len, *le_bytes, *ble_uuid): 2-byte LE -> SIG uuid.
            let (len, p_le, p_uuid) = (r[0], r[1], r[2]);
            if (len != 0 && !is_ram(p_le)) || !is_ram(p_uuid) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            if len == 2 {
                let v = read_u16_le(mem, p_le);
                write_u16_le(mem, p_uuid, v);
                mem.write8(p_uuid.wrapping_add(2), UUID_TYPE_BLE);
                Some(NRF_SUCCESS)
            } else {
                // 16-byte vendor decode needs a registered base: look
                // the 12/13 octets up against nothing here -> NOT_FOUND
                // unless a VS base exists (then VENDOR_BEGIN).
                if s.vs_uuids.is_empty() {
                    Some(NRF_ERROR_NOT_FOUND)
                } else {
                    write_u16_le(mem, p_uuid, 0);
                    mem.write8(p_uuid.wrapping_add(2), s.vs_uuids[0]);
                    Some(NRF_SUCCESS)
                }
            }
        }
        x if x == SVC_BLE_UUID_ENCODE => {
            // (*ble_uuid, *len, *le_bytes): SIG -> 2 LE bytes.
            let (p_uuid, p_len, p_le) = (r[0], r[1], r[2]);
            if !is_ram(p_uuid) || !is_ram(p_len) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let uuid = read_u16_le(mem, p_uuid);
            mem.write16(p_len, 2);
            if p_le != 0 {
                if !is_ram(p_le) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
                write_u16_le(mem, p_le, uuid);
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_BLE_VERSION_GET => {
            // (*ble_version_t = {ver u8, company u16, subver u16}).
            let p = r[0];
            if !is_ram(p) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            mem.write8(p, 7); // LL version 7 (BT 4.1, like S132)
            mem.write16(p.wrapping_add(1), 0x0059); // Nordic company id
            mem.write16(p.wrapping_add(3), 0x0100); // FWID-ish subversion
            Some(NRF_SUCCESS)
        }
        x if x == SVC_BLE_USER_MEM_REPLY => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // Reply pointer (r1) must be RAM when present (silicon
            // dereferences it); NULL keeps the legacy ack behaviour.
            let p_reply = r[1];
            if p_reply != 0 && !is_ram(p_reply) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let conn = r[0] as u16;
            // Silicon validates the handle against its allocated range
            // (handles are pre-allocated at sd_ble_enable), not against
            // live links: CircuitPython's ble_stack_init replies with
            // handle 2 immediately after enable, before any connection
            // exists, and real S113 accepts it (measured Lane C: engine
            // check_conn returned 0x3002 there -> CP gc_alloc reset).
            // Accept live/down-allocated handles, the common-pool
            // INVALID handle, and the low allocated range; refuse only
            // never-allocated large handles.
            let allocated = conn == BLE_CONN_HANDLE_INVALID
                || s.conn(conn).is_some()
                || s.conns.iter().any(|c| c.handle == conn)
                || conn < 32;
            if !allocated {
                return Some(BLE_ERROR_INVALID_CONN_HANDLE);
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_BLE_OPT_SET || x == SVC_BLE_OPT_GET => Some(NRF_SUCCESS),
        // CircuitPython's SoftDevice (S113 v7 numbering, measured in the
        // CP image): sd_ble_gap_address_set/get live at SVC 0x6C/0x6D
        // with a single pointer argument (the S132 v6 pair at
        // 0x70/0x71 takes (cycle_mode, *addr) / (*addr)). CP's wrappers
        // pack/unpack a 7-byte ble_gap_addr_t at sp and pass r0=sp
        // (callers 0x2cdc6 / 0x2fce4); engine returned NOT_SUPPORTED
        // for reserved 0x6D -> CP ble init reset. Alias both numbers;
        // S132-numbered firmware never calls 0x6C/0x6D.
        x if x == 0x6C => {
            // (*addr as r0): store our address for CONNECTED.
            let p = r[0];
            if !is_ram(p) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            for i in 0..6u32 {
                s.own_addr[i as usize] = mem.read8(p.wrapping_add(1 + i));
            }
            Some(NRF_SUCCESS)
        }
        x if x == 0x6D => {
            // (*addr as r0): type byte + 6 address bytes.
            let p = r[0];
            if !is_ram(p) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            mem.write8(p, 1); // type: random static
            for i in 0..6u32 {
                mem.write8(p.wrapping_add(1 + i), s.own_addr[i as usize]);
            }
            Some(NRF_SUCCESS)
        }
        // ---- GAP ----
        x if x == SVC_GAP_ADDRESS_SET => {
            // (cycle_mode r0, *addr r1): store our address for CONNECTED.
            let (mode, p) = (r[0], r[1]);
            if mode > 2 {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            if !is_ram(p) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            for i in 0..6u32 {
                s.own_addr[i as usize] = mem.read8(p.wrapping_add(1 + i));
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_ADDRESS_GET => {
            let p = r[0];
            if !is_ram(p) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            mem.write8(p, 1); // type: random static
            for i in 0..6u32 {
                mem.write8(p.wrapping_add(1 + i), s.own_addr[i as usize]);
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_ADV_DATA_SET => {
            // (data, dlen, sr_data, srdlen): regs r0..r3, both <= 31.
            if r[1] > 31 || r[3] > 31 {
                return Some(NRF_ERROR_DATA_SIZE);
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_ADV_START => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // r0 = *adv_params or NULL (defaults). Validated like
            // silicon (S132 ble_gap.h ranges + enum sets), addressed —
            // no RF is invented: a started advertiser only arms the
            // state the bridge/peripheral-connect path completes.
            // NULL params = defaults (ADV_IND, any, 20ms+, no timeout).
            let p = r[0];
            if p == 0 {
                s.advertising = true;
                s.adv_directed = false;
                return Some(NRF_SUCCESS);
            }
            if !is_ram(p) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            // ble_gap_adv_params_t (unpacked): type@0 u8, p_peer@1 u32,
            // fp@5 u8, p_wl@6 u32, interval@10 u16, timeout@12 u16,
            // channel_mask@14 u8 (u16-aligned tail — the S132 struct
            // has no pragma pack; u16 fields align even). Pointer
            // fields read as two u16 halves (the model traps odd
            // read32 — see the ADV test note). Byte-wise halves: plain
            // read16 faults UNALIGNED at odd addresses when a parallel
            // cpu test has UNALIGN_TRP set (P108-family flake) — the
            // interval/timeout lines below already use read_u16_le.
            let adv_type = mem.read8(p);
            if adv_type > 3 {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            let p_peer = read_u16_le(mem, p.wrapping_add(1)) as u32
                | ((read_u16_le(mem, p.wrapping_add(3)) as u32) << 16);
            let fp = mem.read8(p.wrapping_add(5));
            if fp > 3 {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            let p_wl = read_u16_le(mem, p.wrapping_add(6)) as u32
                | ((read_u16_le(mem, p.wrapping_add(8)) as u32) << 16);
            let interval = read_u16_le(mem, p.wrapping_add(10));
            let timeout = read_u16_le(mem, p.wrapping_add(12));
            // Whitelist present (non-NULL): validate the table shape
            // (addr_count <= 8, irk_count <= 8 — S132 WHITELIST maxima;
            // deeper pointer walks stay driver-side). While any role is
            // live (links up, scanning, or already advertising) the
            // table is IN USE like silicon (WHITELIST_IN_USE); only a
            // fresh arm with the same pointer re-validates. Filter
            // policy + counts are stored for the pump/bridge to consult
            // (the bridge is the addressed-air consumer).
            let wl_addrs: u8 = if p_wl != 0 {
                if !is_ram(p_wl) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
                // Header retval order: shape (INVALID_PARAM) before
                // IN_USE — silicon validates the table it would install
                // before checking who holds the current one.
                // ble_gap_whitelist_t: pp_addrs@0, addr_count@4,
                // pp_irks@8, irk_count@12 (pointer-sized slots).
                let addr_count = mem.read8(p_wl.wrapping_add(4));
                let irk_count = mem.read8(p_wl.wrapping_add(12));
                if addr_count > 8 || irk_count > 8 {
                    return Some(NRF_ERROR_INVALID_PARAM);
                }
                // IN_USE while a procedure holds the table (advertising
                // or scanning live, or the latch from a previous arm).
                // Live LINKS do not hold it: silicon keeps whitelist use
                // to the ADV/SCAN procedures, and connections complete
                // independently (central links stay up across re-arms).
                if s.advertising || s.scanning || s.scan_whitelist_in_use {
                    return Some(BLE_ERROR_GAP_WHITELIST_IN_USE);
                }
                addr_count
            } else {
                0
            };
            // Directed (type 1) needs a peer address; high-duty needs
            // interval 0, low-duty the 0x20..0x4000 window.
            let directed = adv_type == 1;
            if directed {
                if p_peer == 0 || !is_ram(p_peer) {
                    return Some(BLE_ERROR_GAP_INVALID_BLE_ADDR);
                }
                if interval != 0 && !(0x0020..=0x4000).contains(&interval) {
                    return Some(NRF_ERROR_INVALID_PARAM);
                }
            } else if interval != 0 && !(0x0020..=0x4000).contains(&interval) {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            if timeout > 0x3FFF {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            // Connectable directed/undirected advertising needs a free
            // role slot like silicon: with a connect procedure already
            // staged (BUSY sibling) the advertiser cannot start either.
            // (Live LINKS do not consume the slot: multi-link stays up
            // across re-arms — proven by multi_conn_handles_isolated_state
            // + the two-link E2E. Only the staged procedure blocks.)
            if (adv_type == 0 || adv_type == 1)
                && matches!(s.staged, Some(BleJob::GapConnect { .. }))
            {
                return Some(NRF_ERROR_CONN_COUNT);
            }
            s.advertising = true;
            s.adv_directed = directed;
            s.adv_filter = fp;
            s.adv_whitelist_addrs = wl_addrs;
            s.adv_whitelist_ptr = p_wl;
            if p_wl != 0 {
                s.scan_whitelist_in_use = true;
            }
            if directed {
                for i in 0..6u32 {
                    s.adv_peer[i as usize] = mem.read8(p_peer.wrapping_add(1 + i));
                }
            }
            // No event on start; connections arrive via CONNECTED like
            // silicon (bridge/peripheral-connect completion posts it).
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_ADV_STOP => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            if !s.advertising {
                return Some(NRF_ERROR_INVALID_STATE);
            }
            s.advertising = false;
            s.adv_directed = false;
            s.adv_whitelist_ptr = 0;
            s.scan_whitelist_in_use = false;
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_CONN_PARAM_UPDATE => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let conn = r[0] as u16;
            if s.check_conn(conn).is_err() {
                return Some(BLE_ERROR_INVALID_CONN_HANDLE);
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_DISCONNECT => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, reason) = (r[0] as u16, r[1] as u8);
            if s.check_conn(conn).is_err() {
                return Some(BLE_ERROR_INVALID_CONN_HANDLE);
            }
            s.staged = Some(BleJob::GapDisconnect { conn, reason });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_TX_POWER_SET => {
            // sd_ble_gap_tx_power_set(i8 dBm): S132-legal set only
            // (-40, -30, -20, -16, -12, -8, -4, 0, 4 — header doc; the
            // -30 level is nRF51-only but still ACCEPTED here, matching
            // the header's accept list). Anything else INVALID_PARAM.
            // Stored on the stack state (firmware-observable via the
            // link-budget readback); the RADIO TXPOWER register still
            // owns the actual air — same split as silicon.
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let dbm = r[0] as u8 as i8;
            match dbm {
                -40 | -30 | -20 | -16 | -12 | -8 | -4 | 0 | 4 => {
                    s.tx_power_dbm = dbm;
                    Some(NRF_SUCCESS)
                }
                _ => Some(NRF_ERROR_INVALID_PARAM),
            }
        }
        x if x == SVC_GAP_APPEARANCE_SET || x == SVC_GAP_APPEARANCE_GET => {
            let p = r[0];
            if x == SVC_GAP_APPEARANCE_GET {
                if !is_ram(p) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
                mem.write16(p, 0); // UNKNOWN appearance
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_PPCP_SET || x == SVC_GAP_PPCP_GET => Some(NRF_SUCCESS),
        x if x == SVC_GAP_DEVICE_NAME_SET => {
            if r[2] > 248 {
                return Some(NRF_ERROR_DATA_SIZE);
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_DEVICE_NAME_GET => {
            // (*buf, *len): report empty name, len 0 out.
            let (p_buf, p_len) = (r[0], r[1]);
            if !is_ram(p_len) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            if p_buf != 0 && !is_ram(p_buf) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            mem.write16(p_len, 0);
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_AUTHENTICATE => {
            // Initiate pairing: stage the handshake; the driver runs it
            // over air (bridge confirms) and completes via
            // complete_pairing / fail_pairing (AUTH_STATUS + SEC_UPDATE).
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let conn = r[0] as u16;
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if let Some(c) = s.conn_mut(conn) {
                if c.pairing != Pairing::Idle {
                    return Some(NRF_ERROR_BUSY);
                }
                c.pairing = Pairing::Requested;
            }
            s.staged = Some(BleJob::GapAuthenticate { conn });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_SEC_PARAMS_REPLY => {
            // Reply to SEC_PARAMS_REQUEST (peer-initiated pairing): NULL
            // params (or nonzero sec_status) = reject, AUTH_STATUS
            // pair-fail, link stays up. Non-NULL params = accept: with
            // an outstanding peer request the link moves to Accepted and
            // the driver handshake completes it (AUTH_STATUS success +
            // CONN_SEC_UPDATE via complete_pairing). With NO request
            // outstanding there is nothing to reply to (silicon
            // INVALID_STATE). p_sec_keyset (r3) names the firmware key
            // memory: when it points at a 58-byte keyset block
            // (LTK[16] + IRK[16] + CSRK[16] + master_id[10]) the bytes
            // are COPIED into the bond store (presence = re-encrypt
            // hits later); short/NULL keysets bond presence-only.
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, status, p_params) = (r[0] as u16, r[1] as u8, r[2]);
            let p_keyset = r[3];
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if p_params != 0 && !is_ram(p_params) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let outstanding = matches!(
                s.conn(conn).map(|c| &c.pairing),
                Some(Pairing::PeerRequested) | Some(Pairing::Accepted)
            );
            if status != 0 || p_params == 0 {
                // Reject: AUTH_STATUS pair-fail, link stays up. A reject
                // answers a peer request when one is outstanding; with
                // none outstanding silicon still accepts the call as a
                // no-op reject (only the accept path needs a request).
                s.push_evt(
                    EVT_GAP_AUTH_STATUS,
                    SdBle::auth_status_payload(conn, SEC_STATUS_PAIRING_NOT_SUPP, false),
                );
                if let Some(c) = s.conn_mut(conn) {
                    c.pairing = Pairing::Idle;
                }
                return Some(NRF_SUCCESS);
            }
            if !outstanding {
                return Some(NRF_ERROR_INVALID_STATE);
            }
            // Accept: mark accepted; snapshot any firmware keyset bytes
            // into the bond store (peer address from the live link).
            // Layout: LTK[16] IRK[16] CSRK[16] master_id[10] = 58 bytes.
            if p_keyset != 0 && is_ram(p_keyset) {
                let peer = s.conn(conn).map(|c| c.peer_addr).unwrap_or([0u8; 6]);
                if is_ram(p_keyset.wrapping_add(57)) {
                    let mut ltk = [0u8; 16];
                    let mut irk = [0u8; 16];
                    let mut csrk = [0u8; 16];
                    let mut mid = [0u8; 10];
                    for (i, b) in ltk.iter_mut().enumerate() {
                        *b = mem.read8(p_keyset.wrapping_add(i as u32));
                    }
                    for (i, b) in irk.iter_mut().enumerate() {
                        *b = mem.read8(p_keyset.wrapping_add(16 + i as u32));
                    }
                    for (i, b) in csrk.iter_mut().enumerate() {
                        *b = mem.read8(p_keyset.wrapping_add(32 + i as u32));
                    }
                    for (i, b) in mid.iter_mut().enumerate() {
                        *b = mem.read8(p_keyset.wrapping_add(48 + i as u32));
                    }
                    s.store_bond_keys(peer, ltk, irk, csrk, mid);
                }
            }
            // Accept: mark accepted; the driver handshake completes it.
            if let Some(c) = s.conn_mut(conn) {
                c.pairing = Pairing::Accepted;
            }
            s.staged = Some(BleJob::GapAuthenticate { conn });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_AUTH_KEY_REPLY => {
            // Reply to AUTH_KEY_REQUEST (passkey / OOB entry): (conn,
            // key_type, *key). NONE(0)+NULL accepts a no-key request;
            // PASSKEY(1) needs 6 ASCII digits; OOB(2) needs 16 bytes.
            // Completes an outstanding KeyEntry (or an Accepted legacy
            // handshake the driver is resolving); with nothing
            // outstanding there is nothing to reply to (silicon
            // INVALID_STATE).
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, key_type, p_key) = (r[0] as u16, r[1] as u8, r[2]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if key_type > 2 {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            let need = match key_type {
                0 => 0,
                1 => 6,
                _ => 16,
            };
            if need != 0 {
                if !is_ram(p_key) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
                if key_type == 1 {
                    for i in 0..6u32 {
                        let b = mem.read8(p_key.wrapping_add(i));
                        if !(b as char).is_ascii_digit() {
                            return Some(NRF_ERROR_INVALID_PARAM);
                        }
                    }
                }
            }
            match s.conn(conn) {
                Some(c)
                    if matches!(c.pairing, Pairing::KeyEntry { .. } | Pairing::Accepted) =>
                {
                    Some(NRF_SUCCESS)
                }
                _ => Some(NRF_ERROR_INVALID_STATE),
            }
        }
        x if x == SVC_GAP_LESC_DHKEY_REPLY => {
            // Reply to LESC_DHKEY_REQUEST: (conn, *dhkey32). Validates
            // the peer point through real P-256 ECDH when the firmware
            // leaves its public key in the reply buffer: [pk_x LE 32B
            // ++ pk_y LE 32B ++ own_priv BE 32B] (96B, the only layout
            // that carries everything the DHKey needs). Shorter
            // buffers keep the legacy accept path (driver ran ECDH
            // over air and only posted presence); a 96B buffer with an
            // off-curve point refuses INVALID_PARAM like silicon,
            // which fails the procedure instead of faulting the host.
            // Completes an outstanding LescDhkey; otherwise
            // INVALID_STATE.
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, p_key) = (r[0] as u16, r[1]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if !is_ram(p_key) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            match s.conn(conn) {
                Some(c) if matches!(c.pairing, Pairing::LescDhkey { .. }) => {}
                _ => return Some(NRF_ERROR_INVALID_STATE),
            }
            if is_ram(p_key.wrapping_add(95)) {
                let mut pk_x = [0u8; 32];
                let mut pk_y = [0u8; 32];
                let mut priv_be = [0u8; 32];
                for (i, b) in pk_x.iter_mut().enumerate() {
                    *b = mem.read8(p_key.wrapping_add(i as u32));
                }
                for (i, b) in pk_y.iter_mut().enumerate() {
                    *b = mem.read8(p_key.wrapping_add(32 + i as u32));
                }
                for (i, b) in priv_be.iter_mut().enumerate() {
                    *b = mem.read8(p_key.wrapping_add(64 + i as u32));
                }
                // All-zero private scalar = no key material posted
                // (driver-signed flow); skip ECDH, keep legacy accept.
                if priv_be.iter().any(|&b| b != 0)
                    && crate::smp_crypto::lesc_dhkey(&priv_be, &pk_x, &pk_y).is_none()
                {
                    return Some(NRF_ERROR_INVALID_PARAM);
                }
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_KEYPRESS_NOTIFY => {
            // Keypress notification during passkey entry: (conn,
            // kp_not). Needs an outstanding KeyEntry (silicon
            // INVALID_STATE otherwise); posts KEY_PRESSED so the peer
            // side can drain it. Types 0..=4 (ble_gap.h KP_NOT_TYPES).
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, kp_not) = (r[0] as u16, r[1] as u8);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if kp_not > 4 {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            match s.conn(conn) {
                Some(c) if matches!(c.pairing, Pairing::KeyEntry { .. }) => {
                    s.push_evt(EVT_GAP_KEY_PRESSED, SdBle::key_pressed_payload(conn, kp_not));
                    Some(NRF_SUCCESS)
                }
                _ => Some(NRF_ERROR_INVALID_STATE),
            }
        }
        x if x == SVC_GAP_ENCRYPT => {
            // Master re-encrypt with stored keys: (conn, *master_id{ediv
            // u16, rand[8]}, *enc_info{ltk[16], lesc/auth/keylen u8}).
            // Completes an EncryptPending (SEC_INFO_REPLY answered with
            // keys) or an Accepted handshake; otherwise INVALID_STATE.
            // NULL master_id = use local keys (peripheral role).
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, p_mid, p_enc) = (r[0] as u16, r[1], r[2]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if p_mid != 0 && !is_ram(p_mid) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            if !is_ram(p_enc) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            match s.conn(conn) {
                Some(c)
                    if matches!(
                        c.pairing,
                        Pairing::EncryptPending | Pairing::Accepted
                    ) =>
                {
                    Some(NRF_SUCCESS)
                }
                _ => Some(NRF_ERROR_INVALID_STATE),
            }
        }
        x if x == SVC_GAP_SEC_INFO_REPLY => {
            // Reply to SEC_INFO_REQUEST: all-NULL = no keys (bond not
            // found — AUTH_STATUS pair-fail AUTH_REQ, link stays up);
            // non-NULL enc (16B LTK block) = keys found, ENCRYPT
            // expected next (EncryptPending). Needs an outstanding
            // peer request; otherwise INVALID_STATE.
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, p_enc, p_id, p_sign) = (r[0] as u16, r[1], r[2], r[3]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            for p in [p_enc, p_id, p_sign] {
                if p != 0 && !is_ram(p) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
            }
            if !matches!(
                s.conn(conn).map(|c| &c.pairing),
                Some(Pairing::PeerRequested)
            ) {
                return Some(NRF_ERROR_INVALID_STATE);
            }
            if p_enc == 0 {
                s.push_evt(
                    EVT_GAP_AUTH_STATUS,
                    SdBle::auth_status_payload(conn, SEC_STATUS_AUTH_REQ, false),
                );
                if let Some(c) = s.conn_mut(conn) {
                    c.pairing = Pairing::Idle;
                }
                return Some(NRF_SUCCESS);
            }
            if let Some(c) = s.conn_mut(conn) {
                c.pairing = Pairing::EncryptPending;
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_LESC_OOB_DATA_GET => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, p_own) = (r[0] as u16, r[2]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            // OOB data is 16B confirm + 16B random, derived from the
            // local public key via f4 when a SEPARATE scratch area
            // carries the key material ([pk_x LE 32B ++ pk_y LE 32B
            // ++ rand LE 16B] at p_own+32, 80B total, so the 32B
            // confirm+random output at p_own never overlaps its own
            // inputs). Shorter/NULL buffers keep the legacy zeroed
            // stub (no key material posted — documented; handshake
            // completes).
            if p_own != 0 {
                if !is_ram(p_own) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
                let mut oob = [0u8; 32];
                // Key-material present = the 80B scratch holds a
                // non-default public key (all-zero X = nothing posted;
                // silicon has no key to confirm with). The length gate
                // alone can't tell garbage RAM from real keys, so the
                // zero-key check is the presence signal.
                if is_ram(p_own.wrapping_add(111)) {
                    let mut pk_x = [0u8; 32];
                    let mut pk_y = [0u8; 32];
                    let mut rand = [0u8; 16];
                    for (i, b) in pk_x.iter_mut().enumerate() {
                        *b = mem.read8(p_own.wrapping_add(32 + i as u32));
                    }
                    for (i, b) in pk_y.iter_mut().enumerate() {
                        *b = mem.read8(p_own.wrapping_add(64 + i as u32));
                    }
                    for (i, b) in rand.iter_mut().enumerate() {
                        *b = mem.read8(p_own.wrapping_add(96 + i as u32));
                    }
                    // Local X doubles as both U and V (self-confirm);
                    // Z = 0x00 per Core Spec 2.2.6. Random stays LE.
                    // All-zero keys = nothing posted: keep the zeroed
                    // stub (test garbage / untouched RAM is not a key).
                    if pk_x.iter().any(|&b| b != 0) {
                        let confirm = crate::smp_crypto::smp_f4(&pk_x, &pk_x, &rand, 0x00);
                        oob[..16].copy_from_slice(&confirm);
                        oob[16..].copy_from_slice(&rand);
                    }
                    let _ = pk_y;
                }
                for (i, &b) in oob.iter().enumerate() {
                    mem.write8(p_own.wrapping_add(i as u32), b);
                }
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_LESC_OOB_DATA_SET => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let conn = r[0] as u16;
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_CONN_SEC_GET => {
            // (conn, *conn_sec{sec_mode, key_size}): report open link
            // (mode1 level1) or encrypted-after-pairing per link.
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, p_sec) = (r[0] as u16, r[1]);
            if !is_ram(p_sec) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let (mode, size) = match s.conn(conn) {
                None => return Some(BLE_ERROR_INVALID_CONN_HANDLE),
                Some(c) if c.encrypted => (0x21u8, 16u8),
                Some(_) => (0x11u8, 16u8),
            };
            mem.write8(p_sec, mode);
            mem.write8(p_sec.wrapping_add(1), size);
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_RSSI_START || x == SVC_GAP_RSSI_STOP => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let conn = r[0] as u16;
            if s.check_conn(conn).is_err() {
                return Some(BLE_ERROR_INVALID_CONN_HANDLE);
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_RSSI_GET => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // (conn, *rssi, *ch_index=NULL-ok): driver samples air.
            let (conn, p_rssi) = (r[0] as u16, r[1]);
            if s.check_conn(conn).is_err() {
                return Some(BLE_ERROR_INVALID_CONN_HANDLE);
            }
            if !is_ram(p_rssi) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            s.staged = Some(BleJob::GapRssiGet { conn });
            // Synchronous legibility: report the link's last air RSSI
            // now; the completion posts RSSI_CHANGED for the drain.
            let level = s.conn(conn).map(|c| c.rssi_dbm).unwrap_or(s.rssi_dbm);
            mem.write8(p_rssi, level as u8);
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_SCAN_START => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // r0 = *scan_params or NULL (defaults). One live sighting
            // becomes the ADV_REPORT the driver completes. Observer slot
            // is single like silicon: a second SCAN_START while live
            // refuses BUSY. Non-NULL params validate S132 ranges
            // (interval/window 0x4..0x4000, window <= interval) and walk
            // the whitelist shape (counts <= 8); with selective=1 the
            // table must be present (else INVALID_PARAM), and while a
            // role holds the table a new whitelist refuses IN_USE.
            let p = r[0];
            if p == 0 {
                if s.scanning {
                    return Some(NRF_ERROR_BUSY);
                }
                s.scanning = true;
                s.staged = Some(BleJob::GapScanStart);
                return Some(NRF_SUCCESS);
            }
            if !is_ram(p) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            // ble_gap_scan_params_t (unpacked, bitfields in b0):
            // active:1/selective:1 @0, p_whitelist@1 u32 (two u16
            // halves — the model traps odd read32), interval@6 u16,
            // window@8 u16, timeout@10 u16.
            let b0 = mem.read8(p);
            if b0 & 0xFC != 0 {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            let selective = (b0 & 0x02) != 0;
            // p_whitelist is a u32 pointer: read it byte-wise, not as
            // two u16 halves. The halves form is a stale odd-address
            // trap (mem.read16 faults UNALIGNED when UNALIGN_TRP is set
            // by a parallel cpu test; byte reads never trap — the same
            // read_u16_le the interval/window lines below already use).
            let p_wl = read_u16_le(mem, p.wrapping_add(1)) as u32
                | ((read_u16_le(mem, p.wrapping_add(3)) as u32) << 16);
            let interval = read_u16_le(mem, p.wrapping_add(6));
            let window = read_u16_le(mem, p.wrapping_add(8));
            if !(0x0004..=0x4000).contains(&interval)
                || !(0x0004..=0x4000).contains(&window)
                || window > interval
            {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            if p_wl != 0 {
                if !is_ram(p_wl) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
                // Header retval order: shape (INVALID_PARAM) before
                // IN_USE — silicon validates the table it would install
                // before checking who holds the current one.
                let addr_count = mem.read8(p_wl.wrapping_add(4));
                let irk_count = mem.read8(p_wl.wrapping_add(12));
                if addr_count > 8 || irk_count > 8 {
                    return Some(NRF_ERROR_INVALID_PARAM);
                }
                // Same IN_USE rule as ADV (procedures hold the table,
                // live links do not).
                if s.advertising || s.scanning || s.scan_whitelist_in_use {
                    return Some(BLE_ERROR_GAP_WHITELIST_IN_USE);
                }
                s.scan_whitelist_ptr = p_wl;
                s.scan_whitelist_in_use = true;
            } else if selective {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            if s.scanning {
                return Some(NRF_ERROR_BUSY);
            }
            s.scanning = true;
            s.staged = Some(BleJob::GapScanStart);
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_SCAN_STOP => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            if !s.scanning {
                return Some(NRF_ERROR_INVALID_STATE);
            }
            s.scanning = false;
            s.scan_whitelist_ptr = 0;
            s.scan_whitelist_in_use = false;
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_CONNECT => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // sd_ble_gap_connect(peer*, scan*, conn*): only the peer
            // address matters here; NULL scan/conn = defaults.
            let p = r[0];
            if !is_ram(p) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let mut addr = [0u8; 6];
            for i in 0..6u32 {
                addr[i as usize] = mem.read8(p.wrapping_add(1 + i));
            }
            // Silicon allows several concurrent links; BUSY only when
            // a connect procedure is already staged (one at a time).
            if matches!(s.staged, Some(BleJob::GapConnect { .. })) {
                return Some(NRF_ERROR_BUSY);
            }
            s.staged = Some(BleJob::GapConnect { addr });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GAP_CONNECT_CANCEL => {
            s.staged = None;
            Some(NRF_SUCCESS)
        }
        // ---- GATTC: discovery + read + write stage driver jobs ----
        x if x == SVC_GATTC_PRIMARY_DISC => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // (conn, start_handle, *uuid|NULL): NULL = all services.
            let (conn, start, p_uuid) = (r[0] as u16, r[1] as u16, r[2]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if p_uuid != 0 && !is_ram(p_uuid) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let uuid16 = if p_uuid == 0 { None } else { read_uuid(mem, p_uuid) };
            s.staged = Some(BleJob::GattcPrimDisc { conn, start, uuid16 });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTC_REL_DISC => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // (conn, *handle_range{start,end}): include walk over air.
            let (conn, p_range) = (r[0] as u16, r[1]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if !is_ram(p_range) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let (start, end) = (read_u16_le(mem, p_range), read_u16_le(mem, p_range.wrapping_add(2)));
            if start == 0 || start > end {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            s.staged = Some(BleJob::GattcRelDisc { conn, start, end });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTC_DESC_DISC
            || x == SVC_GATTC_ATTR_INFO_DISC =>
        {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // (conn, *handle_range{start,end}): range walk over air.
            let (conn, p_range) = (r[0] as u16, r[1]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if !is_ram(p_range) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let (start, end) = (read_u16_le(mem, p_range), read_u16_le(mem, p_range.wrapping_add(2)));
            if start == 0 || start > end {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            if svc == SVC_GATTC_ATTR_INFO_DISC {
                s.staged = Some(BleJob::GattcAttrInfoDisc { conn, start, end });
            } else {
                s.staged = Some(BleJob::GattcDescDisc { conn, start, end });
            }
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTC_CHAR_DISC => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, p_range) = (r[0] as u16, r[1]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if !is_ram(p_range) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let (start, end) = (read_u16_le(mem, p_range), read_u16_le(mem, p_range.wrapping_add(2)));
            if start == 0 || start > end {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            s.staged = Some(BleJob::GattcCharDisc { conn, start, end });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTC_UUID_READ => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // (conn, *uuid, *handle_range): match every attr with the
            // UUID in range; driver reads each value over air.
            let (conn, p_uuid, p_range) = (r[0] as u16, r[1], r[2]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if !is_ram(p_uuid) || !is_ram(p_range) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let uuid16 = read_uuid(mem, p_uuid);
            let (start, end) = (read_u16_le(mem, p_range), read_u16_le(mem, p_range.wrapping_add(2)));
            if start == 0 || start > end {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            s.staged = Some(BleJob::GattcUuidRead { conn, uuid16, start, end });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTC_CHAR_VALS_READ => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // (conn, *handles u16[count], count): copy the handle list
            // NOW (firmware may reuse it); driver reads each over air.
            let (conn, p_handles, count) = (r[0] as u16, r[1], r[2] as usize);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if count == 0 || count > 32 {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            if !is_ram(p_handles) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let mut handles = Vec::with_capacity(count);
            for i in 0..count {
                let h = read_u16_le(mem, p_handles.wrapping_add(2 * i as u32));
                if h == GATT_HANDLE_INVALID {
                    return Some(NRF_ERROR_INVALID_PARAM);
                }
                handles.push(h);
            }
            s.staged = Some(BleJob::GattcValsRead { conn, handles });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTC_READ => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, handle, offset) = (r[0] as u16, r[1] as u16, r[2] as u16);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if handle == GATT_HANDLE_INVALID {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            s.staged = Some(BleJob::GattcRead { conn, handle, offset });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTC_WRITE => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // (conn, *write_params{op u8, flags u8, handle u16,
            // offset u16, len u16, *value}): copy bytes NOW (firmware
            // may reuse the buffer before the driver drains the job).
            let (conn, p_wp) = (r[0] as u16, r[1]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if !is_ram(p_wp) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let op = mem.read8(p_wp);
            let flags = mem.read8(p_wp.wrapping_add(1));
            if op != GATT_OP_WRITE_REQ
                && op != GATT_OP_WRITE_CMD
                && op != GATT_OP_SIGNED_WRITE_CMD
                && op != GATT_OP_PREP_WRITE_REQ
                && op != GATT_OP_EXEC_WRITE_REQ
            {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            let handle = read_u16_le(mem, p_wp.wrapping_add(2));
            let offset = read_u16_le(mem, p_wp.wrapping_add(4));
            let len = read_u16_le(mem, p_wp.wrapping_add(6)) as usize;
            let p_val = mem.read32(p_wp.wrapping_add(8));
            if handle == GATT_HANDLE_INVALID && op != GATT_OP_EXEC_WRITE_REQ {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            if len != 0 && !is_ram(p_val) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let mut data = vec![0u8; len];
            for (i, b) in data.iter_mut().enumerate() {
                *b = mem.read8(p_val.wrapping_add(i as u32));
            }
            // SIGNED_WRITE (op 3): ATT appends a 12-byte signature to
            // the value on air. The model verifies shape only (crypto
            // is driver-side like all SMP math): len < 12 refuses
            // INVALID_PARAM; the 12 signature bytes ride in `data`
            // and the bridge echoes them back in WRITE_RSP for the
            // firmware to MAC-verify.
            if op == GATT_OP_SIGNED_WRITE_CMD && data.len() < 12 {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            // PREP_WRITE (op 4): offset-bearing queue entry on THIS
            // link (silicon queues server-side per bearer). EXEC_WRITE
            // (op 5): commit (flags 1) or cancel (flags 0) the queue.
            if op == GATT_OP_PREP_WRITE_REQ {
                match s.conn_mut(conn) {
                    Some(c) => c.prep_queue.push((handle, offset, data)),
                    None => return Some(BLE_ERROR_INVALID_CONN_HANDLE),
                }
                // Queued entries still complete over air (WRITE_RSP per
                // prep, like silicon's per-prepare response).
                let staged = s
                    .conn(conn)
                    .and_then(|c| c.prep_queue.last().cloned())
                    .unwrap_or((handle, offset, Vec::new()));
                s.staged = Some(BleJob::GattcWrite {
                    conn,
                    op,
                    handle: staged.0,
                    data: staged.2,
                });
                return Some(NRF_SUCCESS);
            }
            if op == GATT_OP_EXEC_WRITE_REQ {
                let queue_len = s.conn(conn).map(|c| c.prep_queue.len()).unwrap_or(0);
                if queue_len == 0 {
                    return Some(NRF_ERROR_INVALID_STATE);
                }
                if flags != GATT_EXEC_WRITE_FLAG_CANCEL && flags != GATT_EXEC_WRITE_FLAG_WRITE {
                    return Some(NRF_ERROR_INVALID_PARAM);
                }
                if flags == GATT_EXEC_WRITE_FLAG_WRITE {
                    // Commit in order onto the local GATTS table mirror
                    // (server-side queue, like silicon): offset writes
                    // resize + fill, battery level tracks 0x2A19.
                    let queued = s.conn_mut(conn).map(|c| std::mem::take(&mut c.prep_queue)).unwrap_or_default();
                    for (h, off, bytes) in queued {
                        if let Some(a) = s.find_attr_mut(h) {
                            let off = off as usize;
                            if a.value.len() < off + bytes.len() {
                                a.value.resize(off + bytes.len(), 0);
                            }
                            a.value[off..off + bytes.len()].copy_from_slice(&bytes);
                            if a.uuid16 == Some(0x2A19) {
                                if let Some(&b) = a.value.first() {
                                    s.batt_level = b;
                                }
                            }
                        }
                    }
                } else if let Some(c) = s.conn_mut(conn) {
                    c.prep_queue.clear();
                }
                s.staged = Some(BleJob::GattcWrite { conn, op, handle, data });
                return Some(NRF_SUCCESS);
            }
            s.staged = Some(BleJob::GattcWrite { conn, op, handle, data });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTC_HV_CONFIRM => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let conn = r[0] as u16;
            if s.check_conn(conn).is_err() {
                return Some(BLE_ERROR_INVALID_CONN_HANDLE);
            }
            // Indication confirm: posts HVC server-side; nothing air.
            s.push_evt(EVT_GATTS_HVC, SdBle::hvc_payload(conn, r[1] as u16));
            Some(NRF_SUCCESS)
        }
        // ---- GATTS: local attribute table ----
        x if x == SVC_GATTS_SERVICE_ADD => {
            // (type r0, *uuid r1, *handle r2): alloc decl handle.
            let (uuid_ptr, h_ptr) = (r[1], r[2]);
            if !is_ram(uuid_ptr) || !is_ram(h_ptr) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let uuid16 = read_uuid(mem, uuid_ptr);
            let h = s.next_handle;
            s.next_handle = s.next_handle.wrapping_add(1);
            s.attrs.push(Attr { handle: h, uuid16, value: Vec::new(), cccd: false, cccd_handle: 0, subscribed: Vec::new() });
            mem.write16(h_ptr, h);
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTS_INCLUDE_ADD => {
            let h_ptr = r[2];
            if !is_ram(h_ptr) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let h = s.next_handle;
            s.next_handle = s.next_handle.wrapping_add(1);
            mem.write16(h_ptr, h);
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTS_CHAR_ADD => {
            // sd_ble_gatts_characteristic_add(service, *char_md,
            // *attr_value, *handles{value,...}): r1 = char_md (may be
            // NULL), r2 = attr, r3 = handles. Alloc decl + value
            // (+CCCD when peer-subscribable). Initial bytes copied NOW.
            let (p_attr, p_handles) = (r[2], r[3]);
            if p_attr != 0 && !is_ram(p_attr) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            if !is_ram(p_handles) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let (uuid16, init) = if p_attr == 0 {
                (None, Vec::new())
            } else {
                let p_uuid = mem.read32(p_attr);
                let uuid16 = if p_uuid != 0 && is_ram(p_uuid) {
                    read_uuid(mem, p_uuid)
                } else {
                    None
                };
                let init_len = read_u16_le(mem, p_attr.wrapping_add(8)) as usize;
                let p_val = mem.read32(p_attr.wrapping_add(16));
                let mut init = vec![0u8; init_len.min(64)];
                if init_len != 0 {
                    if !is_ram(p_val) {
                        return Some(NRF_ERROR_INVALID_ADDR);
                    }
                    for (i, b) in init.iter_mut().enumerate() {
                        *b = mem.read8(p_val.wrapping_add(i as u32));
                    }
                }
                (uuid16, init)
            };
            let decl = s.next_handle;
            s.next_handle = s.next_handle.wrapping_add(1);
            let value_h = s.next_handle;
            s.next_handle = s.next_handle.wrapping_add(1);
            // CCCD when the uuid is the battery level (notifiable in
            // our peer table) — else plain value.
            let cccd = uuid16 == Some(0x2A19);
            let cccd_h = if cccd {
                let h = s.next_handle;
                s.next_handle = s.next_handle.wrapping_add(1);
                h
            } else {
                0
            };
            s.attrs.push(Attr { handle: value_h, uuid16, value: init.clone(), cccd, cccd_handle: cccd_h, subscribed: Vec::new() });
            if uuid16 == Some(0x2A19) {
                if let Some(&b) = init.first() {
                    s.batt_level = b;
                }
            }
            mem.write16(p_handles, value_h);
            mem.write16(p_handles.wrapping_add(4), cccd_h);
            let _ = decl;
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTS_DESC_ADD => {
            let (p_attr, h_ptr) = (r[1], r[2]);
            if p_attr != 0 && !is_ram(p_attr) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            if !is_ram(h_ptr) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let h = s.next_handle;
            s.next_handle = s.next_handle.wrapping_add(1);
            s.attrs.push(Attr { handle: h, uuid16: Some(0x2902), value: vec![0, 0], cccd: true, cccd_handle: 0, subscribed: Vec::new() });
            mem.write16(h_ptr, h);
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTS_VALUE_SET => {
            // (conn, handle, *ble_gatts_value_t{len, offset, *value}).
            // conn 0xFFFF ok for non-system attrs (S132).
            let (conn, handle, p_val) = (r[0] as u16, r[1] as u16, r[2]);
            if conn != BLE_CONN_HANDLE_INVALID && s.check_conn(conn).is_err() {
                return Some(BLE_ERROR_INVALID_CONN_HANDLE);
            }
            if !is_ram(p_val) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let (len, off) = (
                read_u16_le(mem, p_val) as usize,
                read_u16_le(mem, p_val.wrapping_add(2)) as usize,
            );
            let p_bytes = mem.read32(p_val.wrapping_add(4));
            if len != 0 && !is_ram(p_bytes) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            match s.find_attr_mut(handle) {
                None => Some(NRF_ERROR_NOT_FOUND),
                Some(a) => {
                    if off > a.value.len() && !(off == 0 && a.value.is_empty()) {
                        return Some(NRF_ERROR_INVALID_PARAM);
                    }
                    if a.value.len() < off + len {
                        a.value.resize(off + len, 0);
                    }
                    for i in 0..len {
                        a.value[off + i] = mem.read8(p_bytes.wrapping_add(i as u32));
                    }
                    if a.uuid16 == Some(0x2A19) {
                        if let Some(&b) = a.value.first() {
                            s.batt_level = b;
                        }
                    }
                    Some(NRF_SUCCESS)
                }
            }
        }
        x if x == SVC_GATTS_VALUE_GET => {
            let (conn, handle, p_val) = (r[0] as u16, r[1] as u16, r[2]);
            if conn != BLE_CONN_HANDLE_INVALID && s.check_conn(conn).is_err() {
                return Some(BLE_ERROR_INVALID_CONN_HANDLE);
            }
            if !is_ram(p_val) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let (mut len, off) = (
                read_u16_le(mem, p_val) as usize,
                read_u16_le(mem, p_val.wrapping_add(2)) as usize,
            );
            let p_bytes = mem.read32(p_val.wrapping_add(4));
            match s.find_attr(handle) {
                None => Some(NRF_ERROR_NOT_FOUND),
                Some(a) => {
                    if off > a.value.len() {
                        return Some(NRF_ERROR_INVALID_PARAM);
                    }
                    let avail = a.value.len() - off;
                    if p_bytes == 0 {
                        // Length query: report full length, copy nothing.
                        write_u16_le(mem, p_val, avail as u16);
                        return Some(NRF_SUCCESS);
                    }
                    if !is_ram(p_bytes) {
                        return Some(NRF_ERROR_INVALID_ADDR);
                    }
                    if len > avail {
                        len = avail;
                    }
                    for i in 0..len {
                        mem.write8(p_bytes.wrapping_add(i as u32), a.value[off + i]);
                    }
                    write_u16_le(mem, p_val, len as u16);
                    Some(NRF_SUCCESS)
                }
            }
        }
        x if x == SVC_GATTS_HVX => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // (conn, *hvx_params{handle@0, type@2, offset@4, *len@8,
            // *data@12}): copy bytes NOW; driver emits over air.
            let (conn, p_hp) = (r[0] as u16, r[1]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if !is_ram(p_hp) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let handle = read_u16_le(mem, p_hp);
            let hvx_type = mem.read8(p_hp.wrapping_add(2));
            if hvx_type != GATT_HVX_NOTIFICATION && hvx_type != GATT_HVX_INDICATION {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            let p_len = mem.read32(p_hp.wrapping_add(8));
            if !is_ram(p_len) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let len = mem.read16(p_len) as usize;
            let p_data = mem.read32(p_hp.wrapping_add(12));
            // NULL data = current attribute value (S132).
            let data = if p_data == 0 {
                match s.find_attr(handle) {
                    None => return Some(NRF_ERROR_NOT_FOUND),
                    Some(a) => a.value.clone(),
                }
            } else {
                if !is_ram(p_data) {
                    return Some(NRF_ERROR_INVALID_ADDR);
                }
                let mut d = vec![0u8; len];
                for (i, b) in d.iter_mut().enumerate() {
                    *b = mem.read8(p_data.wrapping_add(i as u32));
                }
                d
            };
            // Notifications need TX packets on THIS link (silicon
            // NO_TX_PACKETS); indications ride the ATT confirm path.
            let budget = s.conn(conn).map(|c| c.tx_count).unwrap_or(0);
            if hvx_type == GATT_HVX_NOTIFICATION && budget == 0 {
                return Some(BLE_ERROR_NO_TX_PACKETS);
            }
            // CCCD gate (silicon refuses notify/indicate on a link that
            // never subscribed): bit0 = notify, bit1 = indicate. The
            // battery char allocates a CCCD; other chars only if the
            // peer wrote one via DESC_ADD. Unsubscribed -> INVALID_STATE.
            let want = if hvx_type == GATT_HVX_NOTIFICATION { 0x01 } else { 0x02 };
            let subbed = s
                .find_attr(handle)
                .map(|a| a.subscribed.iter().any(|(c, b)| *c == conn && (*b & want) != 0))
                .unwrap_or(false);
            if !subbed {
                return Some(NRF_ERROR_INVALID_STATE);
            }
            if let Some(c) = s.conn_mut(conn) {
                if hvx_type == GATT_HVX_NOTIFICATION && c.tx_count > 0 {
                    c.tx_count -= 1;
                }
            }
            s.staged = Some(BleJob::GattsHvx { conn, handle, hvx_type, data });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTS_SERVICE_CHANGED => {
            // sd_ble_gatts_service_changed(conn, start, end): queued
            // Service Changed indication -> driver resolves over air,
            // posts SC_CONFIRM when the peer confirms (header MSC).
            // Silicon retval ladder, in header order: bad conn first,
            // then NOT_SUPPORTED when SC was not enabled at init, then
            // state/CCCD/range checks.
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let (conn, start, end) = (r[0] as u16, r[1] as u16, r[2] as u16);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if !s.sc_enabled {
                return Some(NRF_ERROR_NOT_SUPPORTED);
            }
            if start == 0 || end == 0 || start > end {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            if start < BATT_SVC_HANDLE || end >= s.next_handle {
                return Some(BLE_ERROR_INVALID_ATTR_HANDLE);
            }
            // CCCD gate: the peer must have subscribed to 0x2A05
            // (service-changed indicate bit1 on the auto CCCD).
            let want = GATT_HVX_INDICATION;
            let subbed = s
                .find_attr(start)
                .map(|a| a.subscribed.iter().any(|(c, b)| *c == conn && (*b & want) != 0))
                .unwrap_or(false);
            if !subbed {
                return Some(NRF_ERROR_INVALID_STATE);
            }
            s.staged = Some(BleJob::GattsServiceChanged { conn, start, end });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTS_RW_AUTHORIZE_REPLY
            || x == SVC_GATTS_SYS_ATTR_SET
            || x == SVC_GATTS_SYS_ATTR_GET =>
        {
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTS_INITIAL_USER_HANDLE_GET => {
            let p = r[0];
            if !is_ram(p) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            mem.write16(p, s.next_handle);
            Some(NRF_SUCCESS)
        }
        // ---- L2CAP (SVC 0xB0..): CoC CID register + TX stage ----
        x if x == SVC_L2CAP_CID_REGISTER => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let cid = r[0] as u16;
            // Dynamic range only (silicon INVALID_PARAM below it).
            if cid < L2CAP_CID_DYN_BASE || cid >= L2CAP_CID_DYN_BASE + L2CAP_CID_DYN_MAX {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            if s.l2cap_cids.contains(&cid) {
                return Some(BLE_ERROR_L2CAP_CID_IN_USE);
            }
            if s.l2cap_cids.len() >= L2CAP_CID_DYN_MAX as usize {
                return Some(NRF_ERROR_NO_MEM);
            }
            s.l2cap_cids.push(cid);
            Some(NRF_SUCCESS)
        }
        x if x == SVC_L2CAP_CID_UNREGISTER => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            let cid = r[0] as u16;
            match s.l2cap_cids.iter().position(|c| *c == cid) {
                Some(i) => {
                    s.l2cap_cids.remove(i);
                    Some(NRF_SUCCESS)
                }
                None => Some(NRF_ERROR_NOT_FOUND),
            }
        }
        x if x == SVC_L2CAP_TX => {
            if require_enabled(s).is_err() {
                return Some(BLE_ERROR_NOT_ENABLED);
            }
            // (conn, *header{len u16, cid u16}, *data): copy NOW.
            let (conn, p_hdr, p_data) = (r[0] as u16, r[1], r[2]);
            if let Err(e) = s.check_conn(conn) {
                return Some(e);
            }
            if !is_ram(p_hdr) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let (len, cid) = (
                read_u16_le(mem, p_hdr) as usize,
                read_u16_le(mem, p_hdr.wrapping_add(2)),
            );
            if !s.l2cap_cids.contains(&cid) {
                return Some(NRF_ERROR_INVALID_PARAM);
            }
            if len != 0 && !is_ram(p_data) {
                return Some(NRF_ERROR_INVALID_ADDR);
            }
            let mut data = vec![0u8; len.min(512)];
            for (i, b) in data.iter_mut().enumerate() {
                *b = mem.read8(p_data.wrapping_add(i as u32));
            }
            s.staged = Some(BleJob::L2capTx { conn, cid, data });
            Some(NRF_SUCCESS)
        }
        x if x == SVC_GATTS_ATTR_GET => {
            // (handle, *uuid, *md): report table uuid, no metadata.
            let (handle, p_uuid) = (r[0] as u16, r[1]);
            match s.find_attr(handle) {
                None => Some(NRF_ERROR_NOT_FOUND),
                Some(a) => {
                    if p_uuid != 0 {
                        if !is_ram(p_uuid) {
                            return Some(NRF_ERROR_INVALID_ADDR);
                        }
                        match a.uuid16 {
                            Some(u) => {
                                write_u16_le(mem, p_uuid, u);
                                mem.write8(p_uuid.wrapping_add(2), UUID_TYPE_BLE);
                            }
                            None => {
                                write_u16_le(mem, p_uuid, 0);
                                mem.write8(p_uuid.wrapping_add(2), UUID_TYPE_VENDOR_BEGIN);
                            }
                        }
                    }
                    Some(NRF_SUCCESS)
                }
            }
        }
        _ => None,
    }
}

// ---- driver-side take/complete (take_* -> air -> complete_*) ----

/// Take a staged BLE job; None when idle.
pub fn take_job() -> Option<BleJob> {
    with_sd_ble(|s| s.staged.take())
}

thread_local! {
    /// Bytes staged alongside the last WRITE/HVX take_job: the SVC
    /// copies firmware bytes at call time (stable for the driver).
    static TAKE_DATA: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Stage take_data (called by the take_job export path).
pub fn stage_take_data(data: Vec<u8>) {
    TAKE_DATA.with(|t| *t.borrow_mut() = data);
}

/// Drain the staged take bytes (once per job; empty otherwise).
pub fn take_staged_data() -> Vec<u8> {
    TAKE_DATA.with(|t| std::mem::take(&mut *t.borrow_mut()))
}

/// Complete a GATTC primary-service discovery: driver walked the peer
/// table over air; posts PRIM_DISC_RSP firmware drains via evt_get.
pub fn complete_prim_disc(conn: u16, svcs: &[DiscService]) {
    with_sd_ble(|s| {
        s.push_evt(EVT_GATTC_PRIM_DISC_RSP, SdBle::prim_disc_payload(conn, svcs));
    });
}

/// Complete a GATTC characteristic discovery: posts CHAR_DISC_RSP.
pub fn complete_char_disc(conn: u16, chars: &[DiscChar]) {
    with_sd_ble(|s| {
        s.push_evt(EVT_GATTC_CHAR_DISC_RSP, SdBle::char_disc_payload(conn, chars));
    });
}

/// Complete a GATTC relationship discovery: posts REL_DISC_RSP.
pub fn complete_rel_disc(conn: u16, incs: &[DiscInclude]) {
    with_sd_ble(|s| {
        s.push_evt(EVT_GATTC_REL_DISC_RSP, SdBle::rel_disc_payload(conn, incs));
    });
}

/// Complete a GATTC attribute-info discovery: posts ATTR_INFO_RSP.
pub fn complete_attr_info_disc(conn: u16, infos: &[DiscAttrInfo]) {
    with_sd_ble(|s| {
        s.push_evt(EVT_GATTC_ATTR_INFO_RSP, SdBle::attr_info_payload(conn, infos));
    });
}

/// Complete a GATTC read-by-UUID: posts UUID_READ_RSP.
pub fn complete_uuid_read(conn: u16, pairs: &[HandleValue]) {
    with_sd_ble(|s| {
        s.push_evt(EVT_GATTC_UUID_READ_RSP, SdBle::uuid_read_payload(conn, pairs));
    });
}

/// Complete a GATTC multi-read: posts VALS_READ_RSP (concatenated).
pub fn complete_vals_read(conn: u16, data: &[u8]) {
    with_sd_ble(|s| {
        s.push_evt(EVT_GATTC_VALS_READ_RSP, SdBle::vals_read_payload(conn, data));
    });
}

/// Complete a GATTC descriptor discovery: posts DESC_DISC_RSP.
pub fn complete_desc_disc(conn: u16, descs: &[DiscDesc]) {
    with_sd_ble(|s| {
        s.push_evt(EVT_GATTC_DESC_DISC_RSP, SdBle::desc_disc_payload(conn, descs));
    });
}

/// Complete a GATTC read: driver resolved `data` over air; posts the
/// READ_RSP event firmware drains via sd_ble_evt_get.
pub fn complete_gattc_read(conn: u16, handle: u16, offset: u16, data: &[u8]) {
    with_sd_ble(|s| {
        s.push_evt(
            EVT_GATTC_READ_RSP,
            SdBle::read_rsp_payload(conn, handle, offset, data),
        );
    });
}

/// Complete a GATTC write: driver wrote over air (WRITE_RSP proof);
/// posts WRITE_RSP with the echoed op/bytes.
pub fn complete_gattc_write(conn: u16, handle: u16, op: u8, data: &[u8]) {
    with_sd_ble(|s| {
        s.push_evt(
            EVT_GATTC_WRITE_RSP,
            SdBle::write_rsp_payload(conn, handle, op, 0, data),
        );
    });
}

/// Complete a GATTC notification/indication from the peer: posts HVX.
pub fn complete_gattc_hvx(conn: u16, handle: u16, hvx_type: u8, data: &[u8]) {
    with_sd_ble(|s| {
        s.push_evt(EVT_GATTC_HVX, SdBle::hvx_payload(conn, handle, hvx_type, data));
    });
}

/// Complete a GAP connect: driver connected over air; brings a new
/// link up (fresh handle) and posts CONNECTED so sd_ble_evt_get
/// reports the new link. Returns the assigned handle (bridge echoes
/// it back; INVALID when the table is full, which never happens with
/// 64K handles).
pub fn complete_gap_connect(peer: [u8; 6]) -> u16 {
    with_sd_ble(|s| {
        let h = s.link_up(peer);
        if h == BLE_CONN_HANDLE_INVALID {
            return h;
        }
        let own = s.own_addr;
        s.push_evt(EVT_GAP_CONNECTED, SdBle::connected_payload(h, peer, own));
        h
    })
}

/// Complete a GAP disconnect: tears the link down, posts DISCONNECTED
/// with firmware's HCI reason.
pub fn complete_gap_disconnect(conn: u16, reason: u8) {
    with_sd_ble(|s| {
        s.link_down(conn);
        s.push_evt(EVT_GAP_DISCONNECTED, SdBle::disconnected_payload(conn, reason));
    });
}

/// Complete an RSSI sample: updates the link + cached level, posts
/// RSSI_CHANGED.
pub fn complete_rssi(conn: u16, rssi: i8) {
    with_sd_ble(|s| {
        if let Some(c) = s.conn_mut(conn) {
            c.rssi_dbm = rssi;
        }
        s.rssi_dbm = rssi;
        s.push_evt(EVT_GAP_RSSI_CHANGED, SdBle::rssi_changed_payload(conn, rssi));
    });
}

/// Complete a GAP RSSI sample from the deterministic link budget:
/// programmed TX power (S132-legal dBm set) minus host-set path loss,
/// clamped to [-127, 0] by the owner's shared `radio_air_rssi_dbm`
/// formula. This is an approximation of free-space path loss — not
/// spectrum, multipath or silicon radio timing.
pub fn complete_rssi_with_path_loss(conn: u16) -> i8 {
    let tx = with_sd_ble(|s| s.tx_power_dbm);
    let loss = air_path_loss_db() as i32;
    let rssi = (tx as i32 - loss).clamp(-127, 0) as i8;
    complete_rssi(conn, rssi);
    rssi
}

/// Complete a pairing handshake the driver ran over air: marks the
/// link bonded+encrypted and posts AUTH_STATUS (success) plus
/// CONN_SEC_UPDATE, like silicon after SMP completes. The handshake
/// stays open for the key exchange: an Accepted link keeps accepting
/// AUTH_KEY_REQUEST / LESC_DHKEY_REQUEST legs (silicon runs passkey /
/// OOB / numeric-comparison INSIDE the same SMP procedure), and only
/// returns to Idle after AUTH_STATUS is drained... in practice the
/// driver completes each leg explicitly, so complete_pairing leaves an
/// Accepted link Accepted (firmware answers the posted key requests),
/// while a locally-Requested handshake (AUTHENTICATE initiator) goes
/// Idle like silicon's completed procedure.
pub fn complete_pairing(conn: u16, bonded: bool) {
    with_sd_ble(|s| {
        if let Some(c) = s.conn_mut(conn) {
            if c.pairing == Pairing::Requested {
                c.pairing = Pairing::Idle;
            }
            c.bonded = bonded;
            c.encrypted = true;
        }
        s.push_evt(
            EVT_GAP_AUTH_STATUS,
            SdBle::auth_status_payload(conn, SEC_STATUS_SUCCESS, bonded),
        );
        // CONN_SEC_UPDATE envelope: {conn, sec_mode, key_size}.
        let mut p = conn.to_le_bytes().to_vec();
        p.extend_from_slice(&SdBle::conn_sec_payload());
        s.push_evt(EVT_GAP_CONN_SEC_UPDATE, p);
    });
}

/// Fail a pairing handshake: posts AUTH_STATUS with the S132 status
/// (e.g. PAIRING_NOT_SUPP) and leaves the link open, unencrypted —
/// silicon keeps the connection on pairing failure.
pub fn fail_pairing(conn: u16, status: u8) {
    with_sd_ble(|s| {
        if let Some(c) = s.conn_mut(conn) {
            c.pairing = Pairing::Idle;
        }
        s.push_evt(EVT_GAP_AUTH_STATUS, SdBle::auth_status_payload(conn, status, false));
    });
}

/// Post a peer-initiated SEC_PARAMS_REQUEST: the bridge observed the
/// peer start SMP with these params; firmware must answer with
/// SEC_PARAMS_REPLY (accept or reject). The link must be up and idle;
/// posts the event and marks PeerRequested (silicon INVALID_STATE on
/// the reply SVCs without this). Returns false when the link cannot
/// take a request (down, busy, or stack disabled).
pub fn post_sec_params_request(conn: u16, peer_params: [u8; 5]) -> bool {
    with_sd_ble(|s| {
        if !s.enabled {
            return false;
        }
        match s.conn_mut(conn) {
            Some(c) if c.pairing == Pairing::Idle => {
                c.pairing = Pairing::PeerRequested;
            }
            _ => return false,
        }
        s.push_evt(
            EVT_GAP_SEC_PARAMS_REQUEST,
            SdBle::sec_params_request_payload(conn, &peer_params),
        );
        true
    })
}

/// Post a peer-initiated SEC_INFO_REQUEST: the peer asks to re-encrypt
/// with stored keys (firmware answers SEC_INFO_REPLY, then ENCRYPT).
/// Same link rules as SEC_PARAMS_REQUEST.
pub fn post_sec_info_request(
    conn: u16,
    peer_addr: [u8; 7],
    master_id: [u8; 10],
    req: u8,
) -> bool {
    with_sd_ble(|s| {
        if !s.enabled {
            return false;
        }
        match s.conn_mut(conn) {
            Some(c) if c.pairing == Pairing::Idle => {
                c.pairing = Pairing::PeerRequested;
            }
            _ => return false,
        }
        // Bond-store fast path (silicon behavior): when the peer has a
        // bond AND the presented master_id matches the stored one, note
        // the hit in the request's reserved top bit is NOT possible
        // (wire format fixed) — instead the firmware-visible effect is
        // that SEC_INFO_REPLY with the stored keys succeeds and ENCRYPT
        // re-establishes the link. The hit itself is observable via
        // `bond_has_keys` (driver/bridge consults it before answering).
        s.push_evt(
            EVT_GAP_SEC_INFO_REQUEST,
            SdBle::sec_info_request_payload(conn, &peer_addr, &master_id, req),
        );
        true
    })
}

/// True when the bond store holds keys for this peer address AND the
/// presented master_id matches (silicon re-encrypt gate). The driver
/// (bridge) consults this before answering SEC_INFO_REPLY: hit =
/// reply with stored keys + ENCRYPT; miss = all-NULL reply.
pub fn bond_has_keys(peer: &[u8; 6], master_id: &[u8; 10]) -> bool {
    with_sd_ble(|s| match s.find_bond(peer) {
        Some(b) => &b.master_id == master_id,
        None => false,
    })
}

/// Copy the bonded keys for a peer into caller buffers (LTK/IRK/CSRK +
/// master_id). Returns false when no bond exists. The bridge uses this
/// to answer SEC_INFO_REPLY from store instead of failing.
pub fn bond_read_keys(peer: &[u8; 6]) -> Option<([u8; 16], [u8; 16], [u8; 16], [u8; 10])> {
    with_sd_ble(|s| {
        s.find_bond(peer)
            .map(|b| (b.ltk, b.irk, b.csrk, b.master_id))
    })
}

/// Driver-side bond insert (bridge confirmed air keys when firmware
/// passed NULL keysets): store under the peer address.
pub fn store_bond(peer: [u8; 6], ltk: [u8; 16], irk: [u8; 16], csrk: [u8; 16], master_id: [u8; 10]) {
    with_sd_ble(|s| s.store_bond_keys(peer, ltk, irk, csrk, master_id));
}

/// Explicit unbond (peer forgotten): SEC_INFO_REQUEST will MISS again.
pub fn delete_bond(peer: [u8; 6]) -> bool {
    with_sd_ble(|s| s.delete_bond(&peer))
}

/// Post an AUTH_KEY_REQUEST: the driver needs a passkey/OOB key of
/// `key_type` (ble_gap.h AUTH_KEY_TYPES) from firmware, which answers
/// with AUTH_KEY_REPLY. Needs an Accepted (or already key-entering)
/// handshake; otherwise returns false and posts nothing.
pub fn post_auth_key_request(conn: u16, key_type: u8) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || key_type > 2 {
            return false;
        }
        match s.conn_mut(conn) {
            Some(c)
                if matches!(
                    c.pairing,
                    Pairing::Accepted | Pairing::KeyEntry { .. }
                ) =>
            {
                c.pairing = Pairing::KeyEntry { key_type };
            }
            _ => return false,
        }
        s.push_evt(EVT_GAP_AUTH_KEY_REQUEST, SdBle::auth_key_request_payload(conn, key_type));
        true
    })
}

/// Post a PASSKEY_DISPLAY: the driver shows this 6-digit ASCII passkey
/// to the user (firmware answers AUTH_KEY_REPLY when match_request).
pub fn post_passkey_display(conn: u16, passkey: [u8; 6], match_request: bool) -> bool {
    with_sd_ble(|s| {
        if !s.enabled {
            return false;
        }
        if s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(
            EVT_GAP_PASSKEY_DISPLAY,
            SdBle::passkey_display_payload(conn, &passkey, match_request),
        );
        true
    })
}

/// Post a KEYPRESS_NOTIFY from the peer (keypress notification type
/// 0..=4, ble_gap.h KP_NOT_TYPES). Needs a live link; returns false
/// without one.
pub fn post_keypress(conn: u16, kp_not: u8) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || kp_not > 4 {
            return false;
        }
        if s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(EVT_GAP_KEY_PRESSED, SdBle::key_pressed_payload(conn, kp_not));
        true
    })
}

/// Post an LESC_DHKEY_REQUEST: the driver needs the DHKey (firmware
/// answers LESC_DHKEY_REPLY; OOB data via LESC_OOB_DATA_SET when
/// oobd_req). Needs an Accepted handshake; otherwise false.
pub fn post_lesc_dhkey_request(conn: u16, oobd_req: bool) -> bool {
    with_sd_ble(|s| {
        if !s.enabled {
            return false;
        }
        match s.conn_mut(conn) {
            Some(c) if c.pairing == Pairing::Accepted => {
                c.pairing = Pairing::LescDhkey { oobd_req };
            }
            _ => return false,
        }
        s.push_evt(
            EVT_GAP_LESC_DHKEY_REQUEST,
            SdBle::lesc_dhkey_request_payload(conn, oobd_req),
        );
        true
    })
}

/// SMP toolbox re-exports for the driver/bridge (Core Spec Vol 3,
/// Part H, 2.2.5–2.2.9): the handshake legs the SoftDevice leaves to
/// firmware/host. All inputs/outputs are SMP protocol order
/// (little-endian); see `smp_crypto` for the wire rule.
///
/// - `lesc_dhkey`: P-256 ECDH shared secret — our BE private scalar +
///   peer LE point (X ++ Y) -> DHKey LE, or None off-curve.
/// - `lesc_public_key`: our BE private scalar -> our LE point
///   (X ++ Y) for the DHKEY_REQUEST peer-key / OOB fields.
/// - `smp_f4`: confirm value (peer/local X LE, random LE, Z byte).
/// - `smp_f5`: (MacKey, LTK) from DHKey LE, nonces LE, addrs LE.
/// - `smp_f6`: DHKey-check from MacKey LE, nonces/r/IOcap/addrs LE.
/// - `smp_g2`: numeric-compare u32 from public X coords + nonces LE.
pub fn lesc_dhkey(own_priv_be: &[u8], peer_x_le: &[u8], peer_y_le: &[u8]) -> Option<[u8; 32]> {
    crate::smp_crypto::lesc_dhkey(own_priv_be, peer_x_le, peer_y_le)
}

/// Our P-256 public key (SMP LE order X ++ Y) from our BE scalar.
pub fn lesc_public_key(own_priv_be: &[u8]) -> Option<[u8; 64]> {
    crate::smp_crypto::lesc_public_key(own_priv_be)
}

/// f4 confirm (LE in/out): U/V public X coords, X random, Z byte.
pub fn smp_f4(u_le: &[u8], v_le: &[u8], x_le: &[u8], z: u8) -> [u8; 16] {
    crate::smp_crypto::smp_f4(u_le, v_le, x_le, z)
}

/// f5 key generation (LE in/out): W DHKey, N1/N2 nonces, A1/A2 addrs.
/// Returns (MacKey, LTK).
pub fn smp_f5(
    w_le: &[u8],
    n1_le: &[u8],
    n2_le: &[u8],
    a1_le: &[u8],
    a2_le: &[u8],
) -> ([u8; 16], [u8; 16]) {
    crate::smp_crypto::smp_f5(w_le, n1_le, n2_le, a1_le, a2_le)
}

/// f6 DHKey-check (LE in/out): W MacKey, N1/N2, R, IOcap, A1/A2.
pub fn smp_f6(
    w_le: &[u8],
    n1_le: &[u8],
    n2_le: &[u8],
    r_le: &[u8],
    iocap: &[u8],
    a1_le: &[u8],
    a2_le: &[u8],
) -> [u8; 16] {
    crate::smp_crypto::smp_f6(w_le, n1_le, n2_le, r_le, iocap, a1_le, a2_le)
}

/// g2 numeric comparison (LE in): U/V public X coords, X/Y nonces.
pub fn smp_g2(u_le: &[u8], v_le: &[u8], x_le: &[u8], y_le: &[u8]) -> u32 {
    crate::smp_crypto::smp_g2(u_le, v_le, x_le, y_le)
}

/// Complete an L2CAP TX: driver moved the frame over air on the
/// registered CID; posts RX echo (loopback legibility, same shape as
/// the RADIO air echo: bridge peers echo CoC frames in tests).
pub fn complete_l2cap_rx(conn: u16, cid: u16, data: &[u8]) {
    with_sd_ble(|s| {
        s.push_evt(EVT_L2CAP_RX, SdBle::l2cap_rx_payload(conn, cid, data));
    });
}

/// Complete a GATTS HVX: driver emitted over air; posts HVC confirm.
pub fn complete_hvx(conn: u16, handle: u16) {
    with_sd_ble(|s| {
        s.push_evt(EVT_GATTS_HVC, SdBle::hvc_payload(conn, handle));
    });
}

/// Complete a Service Changed indication: the peer confirmed the
/// 0x2A05 indication over air; posts SC_CONFIRM (header MSC) on the
/// link like silicon after the ATT handle-value confirmation.
pub fn complete_service_changed(conn: u16) {
    with_sd_ble(|s| {
        if s.conn(conn).is_none() {
            return;
        }
        s.push_evt(EVT_GATTS_SC_CONFIRM, SdBle::sc_confirm_payload(conn));
    });
}

/// TX-flow refill: the driver moved one notify/indicate/data packet over
/// air, freeing a TX token. Refills one budget token on the link
/// (saturating at the per-link ceiling) and posts TX_COMPLETE with the
/// new free count — silicon returns tokens as the radio drains, which
/// is what unblocks firmware waiting on NO_TX_PACKETS.
pub fn complete_tx_flow(conn: u16) {
    with_sd_ble(|s| {
        let count = match s.conn_mut(conn) {
            Some(c) => {
                c.tx_count = c.tx_count.saturating_add(1).min(4);
                c.tx_count
            }
            None => return,
        };
        s.push_evt(EVT_GATT_TX_COMPLETE, SdBle::tx_complete_payload(conn, count));
    });
}

/// Peripheral-role accept: a peer answered OUR advertisement (ADV_START
/// path). Brings the link up with PERIPH role and posts CONNECTED with
/// the role byte set — the same envelope as the central path, so
/// firmware reads role to tell dial-out from dial-in apart.
pub fn complete_peripheral_connect(peer: [u8; 6]) -> u16 {
    with_sd_ble(|s| {
        let h = s.alloc_conn();
        if h == BLE_CONN_HANDLE_INVALID {
            return h;
        }
        let mut c = Conn::fresh(h, peer);
        c.role = GAP_ROLE_PERIPH;
        c.rssi_dbm = s.rssi_dbm;
        c.tx_count = s.tx_count;
        s.conns.push(c);
        let own = s.own_addr;
        s.push_evt(
            EVT_GAP_CONNECTED,
            SdBle::connected_payload_role(h, peer, own, GAP_ROLE_PERIPH),
        );
        h
    })
}

/// Connection-parameter update completion: posts CONN_PARAM_UPDATE with
/// the (model-constant) params. The request SVC only validates;
/// completion is driver-side (air negotiation), like every take/complete.
pub fn complete_conn_param_update(conn: u16) {
    with_sd_ble(|s| {
        if s.conn(conn).is_none() {
            return;
        }
        s.push_evt(
            EVT_GAP_CONN_PARAM_UPDATE,
            SdBle::conn_param_update_payload(conn),
        );
    });
}

/// Post an advertising report (bridge scanner sighting) for evt_get.
pub fn post_adv_report(peer: [u8; 6], rssi: i8, scan_rsp: bool, data: &[u8]) {
    with_sd_ble(|s| {
        s.push_evt(EVT_GAP_ADV_REPORT, SdBle::adv_report_payload(peer, rssi, scan_rsp, data));
    });
}

/// Post a peer SEC_REQUEST (the peer asks US to pair; firmware answers
/// AUTHENTICATE). Needs a live, non-pairing link; returns false without
/// one. Wire: {conn, bond/mitm/lesc/keypress} (ble_gap.h).
pub fn post_sec_request(conn: u16, bond: bool, mitm: bool, lesc: bool, keypress: bool) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(
            EVT_GAP_SEC_REQUEST,
            SdBle::sec_request_payload(conn, bond, mitm, lesc, keypress),
        );
        true
    })
}

/// Post a peer CONN_PARAM_UPDATE_REQUEST (firmware answers with the
/// CONN_PARAM_UPDATE request SVC, or rejects with NULL params).
/// Needs a live link; returns false without one.
pub fn post_conn_param_update_request(conn: u16) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(
            EVT_GAP_CONN_PARAM_UPDATE_REQUEST,
            SdBle::conn_param_update_request_payload(conn),
        );
        true
    })
}

/// Post a SCAN_REQ_REPORT (a scanner's SCAN_REQ hit our advertisement).
/// No link needed (observer role); always true when enabled.
pub fn post_scan_req_report(peer: [u8; 6], rssi: i8) -> bool {
    with_sd_ble(|s| {
        if !s.enabled {
            return false;
        }
        s.push_evt(EVT_GAP_SCAN_REQ_REPORT, SdBle::scan_req_report_payload(peer, rssi));
        true
    })
}

/// Post a GAP TIMEOUT (src: 0 advertising, 1 security-request, 2 scan,
/// 3 connection — S132 timeout sources). Needs a live link except for
/// advertising/scan timeouts (conn = INVALID then); returns false when
/// the stack is down. Firmware needs no reply (informational).
pub fn post_gap_timeout(conn: u16, src: u8) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || src > 3 {
            return false;
        }
        if (conn != BLE_CONN_HANDLE_INVALID) && s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(EVT_GAP_TIMEOUT, SdBle::gap_timeout_payload(src));
        true
    })
}

/// Post a GATTC TIMEOUT (ATT protocol, src 0). Needs a live link.
pub fn post_gattc_timeout(conn: u16) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(EVT_GATTC_TIMEOUT, SdBle::gattc_timeout_payload());
        true
    })
}

/// Post a GATTS TIMEOUT (ATT protocol, src 0). Needs a live link.
pub fn post_gatts_timeout(conn: u16) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(EVT_GATTS_TIMEOUT, SdBle::gatts_timeout_payload());
        true
    })
}

/// Post a USER_MEM_REQUEST (stack needs a user-memory block of `type`;
/// firmware answers USER_MEM_REPLY — the sync ack path stays valid).
pub fn post_user_mem_request(conn: u16, mem_type: u8) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(
            EVT_COMMON_USER_MEM_REQUEST,
            SdBle::user_mem_request_payload(mem_type),
        );
        true
    })
}

/// Post a USER_MEM_RELEASE (the loan completed; informational, no reply
/// SVC exists).
pub fn post_user_mem_release(conn: u16, mem_type: u8) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(
            EVT_COMMON_USER_MEM_RELEASE,
            SdBle::user_mem_release_payload(mem_type),
        );
        true
    })
}

/// Post a GATTS RW_AUTHORIZE_REQUEST (peer read/write on an attr that
/// needs app authorization; firmware answers RW_AUTHORIZE_REPLY —
/// already acked SUCCESS, now the ask is posted too). Needs a live
/// link + known handle; type 1 = read, 2 = write.
pub fn post_rw_authorize_request(
    conn: u16,
    auth_type: u8,
    handle: u16,
    offset: u16,
    op: u8,
    data: &[u8],
) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || s.conn(conn).is_none() {
            return false;
        }
        if auth_type != 1 && auth_type != 2 {
            return false;
        }
        let uuid16 = s.find_attr(handle).and_then(|a| a.uuid16);
        if s.find_attr(handle).is_none() {
            return false;
        }
        s.push_evt(
            EVT_GATTS_RW_AUTHORIZE_REQUEST,
            SdBle::rw_authorize_request_payload(auth_type, handle, uuid16, offset, op, data),
        );
        true
    })
}

/// Post a GATTS SYS_ATTR_MISSING (persistent system attributes needed;
/// firmware answers SYS_ATTR_SET — already acked, now the ask posts).
/// Needs a live link.
pub fn post_sys_attr_missing(conn: u16) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(EVT_GATTS_SYS_ATTR_MISSING, SdBle::sys_attr_missing_payload());
        true
    })
}

/// Post a GATTS SC_CONFIRM (driver-forced confirm, e.g. loopback
/// tests). Needs a live link. The air path is complete_service_changed
/// (peer confirmed the 0x2A05 indication over air).
pub fn post_sc_confirm(conn: u16) -> bool {
    with_sd_ble(|s| {
        if !s.enabled || s.conn(conn).is_none() {
            return false;
        }
        s.push_evt(EVT_GATTS_SC_CONFIRM, SdBle::sc_confirm_payload(conn));
        true
    })
}

/// Post a GATTS write (peer wrote our characteristic) for evt_get.
/// Updates the local table value when the handle is known. A write to
/// a CCCD handle (uuid 0x2902, or the auto CCCD of a notifiable char)
/// records the subscription bits for that link (bit0 notify, bit1
/// indicate) instead of attribute bytes — this is what gates HVX.
pub fn post_gatts_write(conn: u16, handle: u16, uuid16: Option<u16>, op: u8, data: &[u8]) {
    with_sd_ble(|s| {
        // CCCD write? Find the owning characteristic by cccd_handle.
        let mut cccd_owner: Option<u16> = None;
        for a in s.attrs.iter() {
            if a.cccd && a.cccd_handle == handle {
                cccd_owner = Some(a.handle);
                break;
            }
        }
        if cccd_owner.is_none() {
            // Direct write to a 0x2902 descriptor attr itself.
            if let Some(a) = s.find_attr_mut(handle) {
                if a.uuid16 == Some(0x2902) {
                    cccd_owner = Some(handle);
                }
            }
        }
        if let Some(owner) = cccd_owner {
            let bits = data.first().copied().unwrap_or(0) & 0x03;
            if let Some(a) = s.find_attr_mut(owner) {
                match a.subscribed.iter_mut().find(|(c, _)| *c == conn) {
                    Some(slot) => slot.1 = bits,
                    None => a.subscribed.push((conn, bits)),
                }
            }
            // CCCD value itself is readable: store the two bytes.
            if let Some(a) = s.find_attr_mut(handle) {
                a.value.clear();
                a.value.extend_from_slice(&[bits, 0]);
            }
        } else if let Some(a) = s.find_attr_mut(handle) {
            a.value.clear();
            a.value.extend_from_slice(data);
            if a.uuid16 == Some(0x2A19) {
                if let Some(&b) = data.first() {
                    s.batt_level = b;
                }
            }
        }
        s.push_evt(
            EVT_GATTS_WRITE,
            SdBle::gatts_write_payload(conn, handle, uuid16, op, data),
        );
    });
}

/// Is the BLE stack enabled (SD face up)?
pub fn is_enabled() -> bool {
    with_sd_ble(|s| s.enabled)
}

/// Queued SoftDevice event count (debug/export).
pub fn queue_len() -> usize {
    with_sd_ble(|s| s.evt_queue.len())
}

/// Current battery level in the local GATTS table (debug/export).
pub fn batt_level() -> u8 {
    with_sd_ble(|s| s.batt_level)
}

/// Live connection handles, ascending (debug/export/pump routing).
pub fn conn_handles() -> Vec<u16> {
    with_sd_ble(|s| {
        let mut v: Vec<u16> = s.conns.iter().filter(|c| c.up).map(|c| c.handle).collect();
        v.sort_unstable();
        v
    })
}

/// Connection security [sec_mode, key_size] (debug/export).
pub fn conn_sec(conn: u16) -> Vec<u8> {
    with_sd_ble(|s| match s.conn(conn) {
        None => Vec::new(),
        Some(c) if c.encrypted => vec![0x21, 16],
        Some(_) => vec![0x11, 16],
    })
}

/// GAP TX power level in dBm, as stored by TX_POWER_SET (debug/export).
/// Default 0 (silicon reset); only the S132-legal set is ever stored.
pub fn tx_power_dbm() -> i8 {
    with_sd_ble(|s| s.tx_power_dbm)
}

/// Advertising state (debug/export): (active, directed, filter policy,
/// whitelist addr count). Armed by ADV_START validation, cleared by
/// ADV_STOP / reset. No RF invented — the bridge/peripheral-connect
/// path completes what this arms.
pub fn adv_state() -> (bool, bool, u8, u8) {
    with_sd_ble(|s| (s.advertising, s.adv_directed, s.adv_filter, s.adv_whitelist_addrs))
}

/// Directed-advertising peer address (valid when adv_state directed).
pub fn adv_peer_addr() -> [u8; 6] {
    with_sd_ble(|s| s.adv_peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::mem::{FlatMemory, Memory};
    use crate::system::test_dummy_system;

    /// sd_ble tests share two process-global channels with every other
    /// test thread: the SD_BLE_STATE/TAKE_DATA thread-locals are
    /// per-thread (safe), but FlatMemory::watch consults the INSTALLED
    /// process-global SYS + MWU_ARMED, and a parallel cpu/mwu test can
    /// swap SYS mid-test (the mod.rs:457 / mwu_nrf.rs:237
    /// `RefCell already borrowed` flake). Hold BOOT_LOCK across the
    /// whole body (same discipline as cpu/tests + mwu tests) so no SYS
    /// swap can interleave.
    fn lock_boot() -> std::sync::MutexGuard<'static, ()> {
        crate::system::lock_boot()
    }
    /// Byte-wise u16 store for test setup (never traps UNALIGNED).
    /// (Dispatch has its own same-shaped helper; nested fn items do not
    /// import via super::*, so tests carry this copy.)
    fn write_u16_le(mem: &mut dyn Memory, p: u32, v: u16) {
        mem.write8(p, (v & 0xFF) as u8);
        mem.write8(p.wrapping_add(1), (v >> 8) as u8);
    }

    fn regs(r0: u32, r1: u32, r2: u32, r3: u32) -> [u32; 13] {
        let mut r = [0u32; 13];
        r[0] = r0;
        r[1] = r1;
        r[2] = r2;
        r[3] = r3;
        r
    }

    /// Drain one event with the REAL two-arg contract: r0 = dest RAM,
    /// r1 = *len RAM (in: room incl. header). Returns (r0, id, len).
    fn drain(sys: &System, mem: &mut FlatMemory, dest: u32, room: u16) -> (u32, u16, u16) {
        mem.write16(0x20003FF0, room);
        let r = regs(dest, 0x20003FF0, 0, 0);
        let rc = handle_svc(sys, mem, SVC_BLE_EVT_GET, &r).expect("evt_get claims");
        (rc, mem.read16(dest), mem.read16(dest.wrapping_add(2)))
    }

    /// Build a battery service in the table via real SVCs; returns the
    /// characteristic VALUE handle firmware would cache.
    fn build_battery(sys: &System, mem: &mut FlatMemory) -> u16 {
        // SERVICE_ADD(type=1 primary, *uuid{0x180F,BLE}, *handle).
        mem.write16(0x20001000, 0x180F);
        mem.write8(0x20001002, UUID_TYPE_BLE);
        mem.write16(0x20001010, 0);
        let r = regs(1, 0x20001000, 0x20001010, 0);
        assert_eq!(handle_svc(sys, mem, SVC_GATTS_SERVICE_ADD, &r), Some(NRF_SUCCESS));
        let svc = mem.read16(0x20001010);
        assert!(svc >= 0x10, "service handle {svc:#x}");
        // CHAR_ADD(service, *md, *attr, *handles): attr =
        // {*uuid@0, *md@4, init_len@8, init_offs@10, max_len@12,
        //  *value@16}. S132 ble_gatts_attr_t is 20B (4B-aligned).
        mem.write16(0x20001100, 0x2A19);
        mem.write8(0x20001102, UUID_TYPE_BLE);
        mem.write32(0x20001110, 0x20001100); // p_uuid
        mem.write32(0x20001114, 0); // p_attr_md
        mem.write16(0x20001118, 1); // init_len
        mem.write16(0x2000111A, 0); // init_offs
        mem.write16(0x2000111C, 1); // max_len
        mem.write8(0x20001128, 87);
        mem.write32(0x20001120, 0x20001128); // p_value -> 87
        mem.write16(0x20001130, 0);
        mem.write16(0x20001134, 0);
        let r = regs(svc as u32, 0x20001140, 0x20001110, 0x20001130);
        assert_eq!(handle_svc(sys, mem, SVC_GATTS_CHAR_ADD, &r), Some(NRF_SUCCESS));
        let value = mem.read16(0x20001130);
        assert!(value > svc, "value {value:#x} after service {svc:#x}");
        value
    }

    /// Connect over air (staged job + completion); drains CONNECTED.
    fn connect(sys: &System, mem: &mut FlatMemory) {
        mem.write8(0x20001200, 1);
        for (i, b) in [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66].iter().enumerate() {
            mem.write8(0x20001200 + 1 + i as u32, *b);
        }
        let r = regs(0x20001200, 0, 0, 0);
        assert_eq!(handle_svc(sys, mem, SVC_GAP_CONNECT, &r), Some(NRF_SUCCESS));
        assert!(matches!(take_job(), Some(BleJob::GapConnect { .. })));
        complete_gap_connect([0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        let (rc, id, _) = drain(sys, mem, 0x20003000, 128);
        assert_eq!(rc, NRF_SUCCESS);
        assert_eq!(id, EVT_GAP_CONNECTED);
    }

    #[test]
    fn enable_reports_ram_base_and_evt_get_two_arg_contract() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        assert_eq!(handle_svc(&sys, &mut mem, 0x59, &[0u32; 13]), None, "outside BLE range");
        // ble_ranges.h rule: unallocated numbers INSIDE the ranges are
        // claimed, not faulted — NOT_ENABLED while down, NOT_SUPPORTED
        // once up (GAP tail 0x8F, GATTC tail 0x9A, GATTS tail 0xAD,
        // L2CAP tail 0xB3). 0x6C left this list when it became the
        // v7-numbering address-set alias (gap_address_v7_numbers_alias).
        for svc in [0x8Fu8, 0x9A, 0xAD, 0xB3] {
            assert_eq!(
                handle_svc(&sys, &mut mem, svc, &[0u32; 13]),
                Some(BLE_ERROR_NOT_ENABLED),
                "unallocated {svc:#x} gated while down"
            );
        }
        // Empty queue, one-arg legacy shape: still NOT_FOUND (p_len NULL
        // is not an address error — there is no contract to violate).
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_EVT_GET, &regs(0x20001000, 0, 0, 0)),
            Some(NRF_ERROR_NOT_FOUND),
            "empty queue reads NOT_FOUND"
        );
        // *len not RAM -> INVALID_ADDR.
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_EVT_GET, &regs(0x20001000, 0x1000, 0, 0)),
            Some(NRF_ERROR_INVALID_ADDR)
        );
        // ENABLE with *app_ram_base: floor reported, stack up.
        mem.write32(0x20001000, 0);
        let r = regs(0, 0x20001000, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &r), Some(NRF_SUCCESS));
        assert!(is_enabled());
        assert_eq!(mem.read32(0x20001000), 0x2000_2000, "app RAM floor");
        // Same unallocated numbers now answer NOT_SUPPORTED (up).
        for svc in [0x8Fu8, 0x9A, 0xAD, 0xB3] {
            assert_eq!(
                handle_svc(&sys, &mut mem, svc, &[0u32; 13]),
                Some(NRF_ERROR_NOT_SUPPORTED),
                "unallocated {svc:#x} supported-never"
            );
        }
        // Queue one event, query length with dest NULL (no pop)...
        post_adv_report([1, 2, 3, 4, 5, 6], -50, false, &[1, 2, 3]);
        mem.write16(0x20003FF0, 0);
        let r = regs(0, 0x20003FF0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_BLE_EVT_GET, &r), Some(NRF_SUCCESS));
        let need = mem.read16(0x20003FF0);
        assert_eq!(need, 4 + 2 + 7 + 1 + 1 + 1 + 31, "adv_report wire size");
        // ...small room -> DATA_SIZE without popping...
        let (rc, _, _) = drain(&sys, &mut mem, 0x20003000, need - 1);
        assert_eq!(rc, NRF_ERROR_DATA_SIZE);
        assert_eq!(queue_len(), 1, "short read must not pop");
        // ...exact room drains ADV_REPORT with the unpacked layout.
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, need);
        assert_eq!((rc, id, len), (NRF_SUCCESS, EVT_GAP_ADV_REPORT, need));
        assert_eq!(mem.read16(0x20003004), 0xFFFF, "no-conn handle");
        assert_eq!(mem.read8(0x20003006), 1, "peer type");
        assert_eq!(mem.read8(0x2000300D), 206, "rssi -50");
        assert_eq!(mem.read8(0x2000300E) >> 3, 3, "dlen 3 in bits3-7");
        assert_eq!(mem.read8(0x2000300F), 0, "pad byte (unpacked)");
        assert_eq!(mem.read8(0x20003010), 1, "data[0]");
        // Drained -> NOT_FOUND again.
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_EVT_GET, &regs(0x20003000, 0x20003FF0, 0, 0)),
            Some(NRF_ERROR_NOT_FOUND)
        );
    }

    #[test]
    fn gatts_table_service_char_value_roundtrip() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        mem.write32(0x20001000, 0);
        let r = regs(0, 0x20001000, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &r), Some(NRF_SUCCESS));
        let value = build_battery(&sys, &mut mem);
        // VALUE_SET via the struct contract (conn=INVALID ok): 87 -> 63.
        mem.write8(0x20002000, 63);
        mem.write16(0x20002010, 1); // len
        mem.write16(0x20002012, 0); // offset
        mem.write32(0x20002014, 0x20002000); // *value
        let r = regs(0xFFFF, value as u32, 0x20002010, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTS_VALUE_SET, &r), Some(NRF_SUCCESS));
        assert_eq!(batt_level(), 63);
        // VALUE_GET copies back + reports len; NULL data = length query.
        mem.write16(0x20002020, 4); // room
        mem.write16(0x20002022, 0);
        mem.write32(0x20002024, 0x20002008);
        let r = regs(0xFFFF, value as u32, 0x20002020, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTS_VALUE_GET, &r), Some(NRF_SUCCESS));
        assert_eq!(mem.read16(0x20002020), 1, "len out");
        assert_eq!(mem.read8(0x20002008), 63);
        // Unknown handle -> NOT_FOUND (not INVALID_ADDR).
        let r = regs(0xFFFF, 0x9999, 0x20002020, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTS_VALUE_GET, &r), Some(NRF_ERROR_NOT_FOUND));
        // ATTR_GET reports the table uuid back.
        mem.write16(0x20002030, 0);
        mem.write8(0x20002032, 0);
        let r = regs(value as u32, 0x20002030, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTS_ATTR_GET, &r), Some(NRF_SUCCESS));
        assert_eq!(mem.read16(0x20002030), 0x2A19);
    }

    #[test]
    fn gattc_read_write_discovery_hvx_stage_take_complete() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        // Not connected -> INVALID_STATE (silicon rule).
        let r = regs(1, 0x10, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTC_READ, &r),
            Some(NRF_ERROR_INVALID_STATE)
        );
        connect(&sys, &mut mem);
        // PRIM_DISC stages (conn, start, NULL uuid = all).
        let r = regs(1, 1, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_PRIMARY_DISC, &r), Some(NRF_SUCCESS));
        assert_eq!(
            take_job(),
            Some(BleJob::GattcPrimDisc { conn: 1, start: 1, uuid16: None })
        );
        complete_prim_disc(1, &[DiscService { uuid16: Some(0x180F), start: 0x10, end: 0x16 }]);
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!(rc, NRF_SUCCESS);
        assert_eq!(id, EVT_GATTC_PRIM_DISC_RSP);
        assert_eq!(len, 4 + 6 + 2 + 8, "gattc head + count + 1 service");
        assert_eq!(mem.read16(0x20003004), 1, "conn");
        assert_eq!(mem.read16(0x20003006), 0, "status SUCCESS");
        assert_eq!(mem.read16(0x2000300A), 1, "count");
        assert_eq!(mem.read16(0x2000300C), 0x180F, "service uuid");
        // CHAR_DISC stages a range job; completion posts CHAR_DISC_RSP.
        mem.write16(0x20001300, 0x10);
        mem.write16(0x20001302, 0x16);
        let r = regs(1, 0x20001300, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_CHAR_DISC, &r), Some(NRF_SUCCESS));
        assert_eq!(take_job(), Some(BleJob::GattcCharDisc { conn: 1, start: 0x10, end: 0x16 }));
        complete_char_disc(1, &[DiscChar { uuid16: Some(0x2A19), props: 0x12, decl: 0x12, value: 0x13 }]);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTC_CHAR_DISC_RSP));
        assert_eq!(mem.read8(0x20003010), 0x12, "props byte");
        assert_eq!(mem.read16(0x20003014), 0x13, "value handle");
        // READ stages; completion posts READ_RSP with the gattc head.
        let r = regs(1, 0x13, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_READ, &r), Some(NRF_SUCCESS));
        assert_eq!(take_job(), Some(BleJob::GattcRead { conn: 1, handle: 0x13, offset: 0 }));
        complete_gattc_read(1, 0x13, 0, &[87]);
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTC_READ_RSP));
        assert_eq!(len, 4 + 6 + 6 + 1, "head + hdl/off/len + 1B");
        assert_eq!(mem.read8(0x20003010), 87, "battery byte");
        // WRITE stages with bytes COPIED at SVC time (not at take).
        mem.write8(0x20001400, GATT_OP_WRITE_REQ);
        mem.write8(0x20001401, 0);
        mem.write16(0x20001402, 0x13);
        mem.write16(0x20001404, 0);
        mem.write16(0x20001406, 2);
        mem.write8(0x20001410, 0xAA);
        mem.write8(0x20001411, 0xBB);
        mem.write32(0x20001408, 0x20001410);
        let r = regs(1, 0x20001400, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_WRITE, &r), Some(NRF_SUCCESS));
        // Corrupt the source: the staged job must keep the SVC-time copy.
        mem.write8(0x20001410, 0);
        assert_eq!(
            take_job(),
            Some(BleJob::GattcWrite { conn: 1, op: 1, handle: 0x13, data: vec![0xAA, 0xBB] })
        );
        complete_gattc_write(1, 0x13, 1, &[0xAA, 0xBB]);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTC_WRITE_RSP));
        assert_eq!(mem.read8(0x2000300C), 1, "op echo");
        assert_eq!(mem.read8(0x2000300D), 0, "pad after op");
        // SIGNED_WRITE (op 3): short (< 12B signature) refuses; a
        // 12B-signed value stages with the signature bytes in tow.
        mem.write8(0x20001400, GATT_OP_SIGNED_WRITE_CMD);
        mem.write16(0x20001406, 2);
        let r = regs(1, 0x20001400, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTC_WRITE, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "signed short refuses"
        );
        mem.write16(0x20001406, 14);
        mem.write32(0x20001408, 0x20001410);
        for i in 0..14u32 {
            mem.write8(0x20001410 + i, i as u8);
        }
        let r = regs(1, 0x20001400, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_WRITE, &r), Some(NRF_SUCCESS));
        assert_eq!(
            take_job(),
            Some(BleJob::GattcWrite {
                conn: 1,
                op: 3,
                handle: 0x13,
                data: (0..14).collect(),
            }),
            "signed bytes ride along for the MAC check"
        );
        complete_gattc_write(1, 0x13, 3, &(0..14).collect::<Vec<u8>>());
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTC_WRITE_RSP));
        assert_eq!(mem.read8(0x2000300C), 3, "signed op echo");
        // PREP/EXEC queue: two offset chunks, then commit lands them
        // on the local table mirror in order.
        let value = build_battery(&sys, &mut mem);
        for (off, byte) in [(0u16, 0xAAu8), (1, 0xBB)] {
            mem.write8(0x20001400, GATT_OP_PREP_WRITE_REQ);
            mem.write16(0x20001402, value);
            mem.write16(0x20001404, off);
            mem.write16(0x20001406, 1);
            mem.write8(0x20001410, byte);
            mem.write32(0x20001408, 0x20001410);
            let r = regs(1, 0x20001400, 0, 0);
            assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_WRITE, &r), Some(NRF_SUCCESS));
            let _ = take_job();
        }
        mem.write8(0x20001400, GATT_OP_EXEC_WRITE_REQ);
        mem.write8(0x20001401, GATT_EXEC_WRITE_FLAG_WRITE);
        mem.write16(0x20001402, 0);
        mem.write16(0x20001406, 0);
        mem.write32(0x20001408, 0);
        let r = regs(1, 0x20001400, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_WRITE, &r), Some(NRF_SUCCESS));
        let _ = take_job();
        assert_eq!(batt_level(), 0xAA, "exec-write commit lands chunk 0");
        // Cancel path: queue one more chunk, cancel, table unchanged.
        // (Re-point the value pointer: the signed-write block above
        // left *value at 0x20001410+14 bytes of 0..13, so rewrite it.)
        mem.write8(0x20001400, GATT_OP_PREP_WRITE_REQ);
        mem.write16(0x20001402, value);
        mem.write16(0x20001404, 0);
        mem.write16(0x20001406, 1);
        mem.write8(0x20001410, 0xCC);
        mem.write32(0x20001408, 0x20001410);
        let r = regs(1, 0x20001400, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_WRITE, &r), Some(NRF_SUCCESS));
        let _ = take_job();
        mem.write8(0x20001400, GATT_OP_EXEC_WRITE_REQ);
        mem.write8(0x20001401, GATT_EXEC_WRITE_FLAG_CANCEL);
        let r = regs(1, 0x20001400, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_WRITE, &r), Some(NRF_SUCCESS));
        let _ = take_job();
        assert_eq!(batt_level(), 0xAA, "cancel drops the queued chunk");
        // HVX from the peer posts HVX with pad-correct layout.
        complete_gattc_hvx(1, 0x13, GATT_HVX_NOTIFICATION, &[0x55]);
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTC_HVX));
        assert_eq!(len, 4 + 6 + 2 + 1 + 1 + 2 + 1);
        assert_eq!(mem.read8(0x20003010), 0x55, "hvx data");
        // Queue drained -> NOT_FOUND again.
        mem.write16(0x20003FF0, 128);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_EVT_GET, &regs(0x20003000, 0x20003FF0, 0, 0)),
            Some(NRF_ERROR_NOT_FOUND)
        );
    }

    /// SVC number under test for the read arm (kept beside the test so
    /// a renumber breaks loudly here, not deep in dispatch).
    fn svc_ble_read_wrap() -> u8 {
        SVC_GATTC_READ
    }

    #[test]
    fn gap_disconnect_rssi_scan_hvx_lifecycle() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        connect(&sys, &mut mem);
        // SCAN_START stages (NULL = defaults); a second SCAN_START
        // while the observer slot is live refuses BUSY like silicon.
        let r = regs(0, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_SCAN_START, &r), Some(NRF_SUCCESS));
        assert_eq!(take_job(), Some(BleJob::GapScanStart));
        let r = regs(0, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SCAN_START, &r),
            Some(NRF_ERROR_BUSY),
            "double scan refuses"
        );
        // SCAN_STOP needs a live scan, then clears (double stop refuses).
        // (The first staged GapScanStart job was taken above; the stop
        // only clears the observer slot.)
        let r = regs(0, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_SCAN_STOP, &r), Some(NRF_SUCCESS));
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SCAN_STOP, &r),
            Some(NRF_ERROR_INVALID_STATE),
            "double scan-stop refuses"
        );
        // Scan params validate S132 ranges: window > interval refuses,
        // selective without a table refuses, bad whitelist shape refuses.
        // (ble_gap_scan_params_t: b0 bitfield @0, p_wl@1 u32, interval@6,
        // window@8, timeout@10; even addresses only.)
        mem.write8(0x20003300, 0);
        mem.write16(0x20003306, 0x10);
        mem.write16(0x20003308, 0x20); // window > interval
        mem.write16(0x2000330A, 0);
        let r = regs(0x20003300, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SCAN_START, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "window > interval refuses"
        );
        mem.write8(0x20003300, 0x02); // selective, no table
        mem.write16(0x20003306, 0x10);
        mem.write16(0x20003308, 0x10);
        let r = regs(0x20003300, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SCAN_START, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "selective without table refuses"
        );
        mem.write8(0x20003300, 0x00);
        write_u16_le(&mut mem, 0x20003301, 0x3400);
        write_u16_le(&mut mem, 0x20003303, 0x2000);
        mem.write8(0x20003404, 9); // 9 whitelist addrs
        mem.write8(0x2000340C, 0);
        let r = regs(0x20003300, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SCAN_START, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "9 scan whitelist addrs refuse"
        );
        mem.write8(0x20003404, 2);
        // The observer slot is idle here (the NULL-defaults scan was
        // taken + stopped above), so the table arm stages directly.
        let r = regs(0x20003300, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_SCAN_START, &r), Some(NRF_SUCCESS));
        assert_eq!(take_job(), Some(BleJob::GapScanStart));
        // While the scan whitelist arm is live, an ADV whitelist arm
        // refuses IN_USE; SCAN_STOP clears the latch.
        mem.write16(0x20005006, 0x5100);
        mem.write16(0x20005008, 0x2000);
        mem.write8(0x20005104, 1);
        mem.write8(0x2000510C, 0);
        mem.write16(0x2000500A, 0x20);
        mem.write16(0x2000500C, 0);
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r),
            Some(BLE_ERROR_GAP_WHITELIST_IN_USE),
            "adv whitelist while scan holds it refuses"
        );
        let r = regs(0, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_SCAN_STOP, &r), Some(NRF_SUCCESS));
        post_adv_report([9, 9, 9, 9, 9, 9], -60, true, &[0x02, 0x01, 0x06]);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_ADV_REPORT));
        assert_eq!(mem.read8(0x2000300E) & 1, 1, "scan_rsp bit");
        // RSSI_GET answers synchronously AND stages air sampling.
        mem.write8(0x20003100, 0);
        let r = regs(1, 0x20003100, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_RSSI_GET, &r), Some(NRF_SUCCESS));
        assert_eq!(take_job(), Some(BleJob::GapRssiGet { conn: 1 }));
        assert_eq!(mem.read8(0x20003100), 206, "cached -50dBm now");
        complete_rssi(1, -60);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_RSSI_CHANGED));
        assert_eq!(mem.read8(0x20003006), 196, "rssi -60");
        // GATTS HVX needs a table handle: build battery, subscribe the
        // link via a CCCD write (silicon gates notify on subscription),
        // then stage. Unsubscribed HVX must refuse INVALID_STATE first.
        let value = build_battery(&sys, &mut mem);
        mem.write16(0x20003200, value);
        mem.write8(0x20003202, GATT_HVX_NOTIFICATION);
        mem.write16(0x20003204, 0);
        mem.write16(0x20003210, 1);
        mem.write8(0x20003220, 0x42);
        mem.write32(0x20003208, 0x20003210);
        mem.write32(0x2000320C, 0x20003220);
        let r = regs(1, 0x20003200, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTS_HVX, &r),
            Some(NRF_ERROR_INVALID_STATE),
            "notify without CCCD subscription refuses"
        );
        // Subscribe: the battery char auto-allocated a CCCD at value+1.
        post_gatts_write(1, value + 1, Some(0x2902), GATT_OP_WRITE_REQ, &[0x01, 0x00]);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_WRITE));
        let r = regs(1, 0x20003200, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTS_HVX, &r), Some(NRF_SUCCESS));
        assert_eq!(
            take_job(),
            Some(BleJob::GattsHvx { conn: 1, handle: value, hvx_type: 1, data: vec![0x42] })
        );
        complete_hvx(1, value);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_HVC));
        // Indication needs bit1 instead: re-subscribe indicate-only
        // (first drain the HVC the notify completion just posted),
        // stage an indication, peer confirms via HV_CONFIRM -> HVC.
        post_gatts_write(1, value + 1, Some(0x2902), GATT_OP_WRITE_REQ, &[0x02, 0x00]);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_WRITE));
        // Notify now refuses (only indicate subscribed)...
        mem.write8(0x20003202, GATT_HVX_NOTIFICATION);
        let r = regs(1, 0x20003200, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTS_HVX, &r),
            Some(NRF_ERROR_INVALID_STATE),
            "notify without notify-bit refuses"
        );
        // ...but indication stages, and HV_CONFIRM posts HVC server-side.
        mem.write8(0x20003202, GATT_HVX_INDICATION);
        let r = regs(1, 0x20003200, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTS_HVX, &r), Some(NRF_SUCCESS));
        assert_eq!(
            take_job(),
            Some(BleJob::GattsHvx { conn: 1, handle: value, hvx_type: 2, data: vec![0x42] })
        );
        complete_hvx(1, value);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_HVC));
        let r = regs(1, value as u32, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_HV_CONFIRM, &r), Some(NRF_SUCCESS));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_HVC));
        // DISCONNECT stages; completion clears the link + posts reason.
        let r = regs(1, 19, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_DISCONNECT, &r), Some(NRF_SUCCESS));
        assert_eq!(take_job(), Some(BleJob::GapDisconnect { conn: 1, reason: 19 }));
        complete_gap_disconnect(1, 19);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_DISCONNECTED));
        assert_eq!(mem.read8(0x20003006), 19, "HCI reason");
        // Link down: reads go INVALID_STATE again (silicon rule).
        let r = regs(1, value as u32, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTC_READ, &r),
            Some(NRF_ERROR_INVALID_STATE)
        );
    }

    #[test]
    fn gap_connect_stages_and_posts_connected() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        // Peer addr struct at RAM: type + 6 bytes.
        mem.write8(0x20001000, 1);
        for (i, b) in [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66].iter().enumerate() {
            mem.write8(0x20001000 + 1 + i as u32, *b);
        }
        let r = regs(0x20001000, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_CONNECT, &r), Some(NRF_SUCCESS));
        assert_eq!(
            take_job(),
            Some(BleJob::GapConnect { addr: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66] })
        );
        complete_gap_connect([0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        // CONNECTED envelope: conn + addrs + CENTRAL role + params.
        let (rc, id, len) = drain(&sys, &mut mem, 0x20004000, 128);
        assert_eq!(rc, NRF_SUCCESS);
        assert_eq!(id, EVT_GAP_CONNECTED);
        assert_eq!(len, 4 + 2 + 7 + 7 + 1 + 1 + 8, "connected wire size");
        assert_eq!(mem.read16(0x20004004), BRIDGE_CONN_HANDLE);
        assert_eq!(mem.read8(0x20004014), GAP_ROLE_CENTRAL, "we dial out");
    }

    #[test]
    fn tx_flow_refills_and_posts_complete_periph_conn_and_param_update() {
        // TX-flow: spend the whole budget on notifies, refill one token
        // per air packet, drain TX_COMPLETE with the free count.
        // Peripheral-role: a peer answers our ADV_START; CONNECTED
        // carries PERIPH role. Param update: request validates, driver
        // completion posts CONN_PARAM_UPDATE.
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        // Peripheral-role link up (no GapConnect job staged: dial-in,
        // not dial-out).
        let hp = complete_peripheral_connect([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        assert_ne!(hp, BLE_CONN_HANDLE_INVALID, "periph link up");
        let (rc, id, len) = drain(&sys, &mut mem, 0x20004000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_CONNECTED));
        assert_eq!(len, 4 + 2 + 7 + 7 + 1 + 1 + 8, "connected wire size");
        assert_eq!(mem.read16(0x20004004), hp, "conn head");
        assert_eq!(mem.read8(0x20004014), GAP_ROLE_PERIPH, "peer dialed in");
        // Conn-param update: request SVC validates only...
        let r = regs(hp as u32, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_CONN_PARAM_UPDATE, &r), Some(NRF_SUCCESS));
        // ...driver completion posts the event.
        complete_conn_param_update(hp);
        let (rc, id, len) = drain(&sys, &mut mem, 0x20004000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_CONN_PARAM_UPDATE));
        assert_eq!(len, 4 + 2 + 8, "hdr + conn + params");
        assert_eq!(mem.read16(0x20004004), hp, "update carries its conn");
        // Spend TX budget via HVX staging on a subscribed char, then
        // refill one token per air packet with TX_COMPLETE drained.
        // (Build the battery table like the HVX lifecycle test: the
        // value handle auto-allocates a CCCD at value+1; the CCCD write
        // subscribes this link. HVX params struct: handle@0 u16,
        // type@2 u8, offset@4 u16, *len@8 u32, *data@12.)
        let value = build_battery(&sys, &mut mem);
        post_gatts_write(hp, value + 1, Some(0x2902), 1, &[0x01, 0x00]);
        mem.write16(0x20005000, 1); // *len = 1
        mem.write8(0x20005010, 0x55); // data byte
        // hvx_params @0x20005020: handle=value, type NOTIFY, len/data ptrs
        mem.write16(0x20005020, value);
        mem.write8(0x20005022, 1);
        mem.write16(0x20005024, 0);
        mem.write32(0x20005028, 0x20005000);
        mem.write32(0x2000502C, 0x20005010);
        for _ in 0..4 {
            let r = regs(hp as u32, 0x20005020, 0, 0);
            assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTS_HVX, &r), Some(NRF_SUCCESS));
            let _ = take_job();
        }
        // Budget spent: next notify refuses with NO_TX_PACKETS.
        let r = regs(hp as u32, 0x20005020, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTS_HVX, &r),
            Some(BLE_ERROR_NO_TX_PACKETS),
            "budget exhausted"
        );
        complete_tx_flow(hp);
        // Drain order: HVX-staged jobs from the loop above queue no
        // events, but the earlier peripheral CONNECTED + CONN_PARAM_UPDATE
        // are already drained... except the CCCD post_gatts_write, which
        // pushes GATTS_WRITE. Drain it first if still queued: loop until
        // the TX_COMPLETE id appears (bounded).
        let mut id = 0u16;
        for _ in 0..4 {
            let (rc, got, _) = drain(&sys, &mut mem, 0x20004000, 128);
            assert_eq!(rc, NRF_SUCCESS);
            id = got;
            if id == EVT_GATT_TX_COMPLETE {
                break;
            }
        }
        assert_eq!(id, EVT_GATT_TX_COMPLETE, "TX_COMPLETE drained");
        // ...and notify stages again.
        let r = regs(hp as u32, 0x20005020, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTS_HVX, &r), Some(NRF_SUCCESS));
        let _ = take_job();
        // Unknown link: refill is a silent no-op (no event, no panic).
        complete_tx_flow(0x77);
    }

    #[test]
    fn gattc_rel_attrinfo_uuid_vals_stage_take_complete() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        connect(&sys, &mut mem);
        // REL_DISC stages its own job (not the DESC funnel).
        mem.write16(0x20001300, 0x10);
        mem.write16(0x20001302, 0x16);
        let r = regs(1, 0x20001300, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_REL_DISC, &r), Some(NRF_SUCCESS));
        assert_eq!(take_job(), Some(BleJob::GattcRelDisc { conn: 1, start: 0x10, end: 0x16 }));
        complete_rel_disc(1, &[DiscInclude { handle: 0x10, uuid16: Some(0x180F), start: 0x10, end: 0x16 }]);
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTC_REL_DISC_RSP));
        assert_eq!(len, 4 + 6 + 2 + 10, "head + count + 1 include");
        assert_eq!(mem.read16(0x2000300C), 0x10, "include handle");
        assert_eq!(mem.read16(0x2000300E), 0x180F, "included uuid");
        // ATTR_INFO_DISC stages its own job with 16-bit format rows.
        let r = regs(1, 0x20001300, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_ATTR_INFO_DISC, &r), Some(NRF_SUCCESS));
        assert_eq!(take_job(), Some(BleJob::GattcAttrInfoDisc { conn: 1, start: 0x10, end: 0x16 }));
        complete_attr_info_disc(1, &[DiscAttrInfo { handle: 0x13, uuid16: Some(0x2A19) }]);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTC_ATTR_INFO_RSP));
        assert_eq!(mem.read8(0x2000300C), 1, "16-bit format");
        assert_eq!(mem.read8(0x2000300D) as u16 | ((mem.read8(0x2000300E) as u16) << 8), 0x13, "attr handle");
        assert_eq!(mem.read8(0x2000300F) as u16 | ((mem.read8(0x20003010) as u16) << 8), 0x2A19, "attr uuid");
        // UUID_READ stages (uuid, range); completion posts pairs.
        mem.write16(0x20001310, 0x2A19);
        mem.write8(0x20001312, UUID_TYPE_BLE);
        let r = regs(1, 0x20001310, 0x20001300, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_UUID_READ, &r), Some(NRF_SUCCESS));
        assert_eq!(
            take_job(),
            Some(BleJob::GattcUuidRead { conn: 1, uuid16: Some(0x2A19), start: 0x10, end: 0x16 })
        );
        complete_uuid_read(1, &[HandleValue { handle: 0x13, value: vec![87] }]);
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTC_UUID_READ_RSP));
        assert_eq!(len, 4 + 6 + 2 + 2 + 2 + 1, "head + count/vlen + hdl + 1B");
        // UUID_READ wire: head(6: conn,status,err) + count@+10 +
        // vlen@+12 + pairs {handle@+14, value@+16}.
        assert_eq!(mem.read8(0x20003010), 87, "uuid-read value byte");
        // VALS_READ copies the handle list at SVC time; completion
        // concatenates.
        mem.write16(0x20001320, 0x13);
        mem.write16(0x20001322, 0x14);
        let r = regs(1, 0x20001320, 2, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_CHAR_VALS_READ, &r), Some(NRF_SUCCESS));
        mem.write16(0x20001320, 0); // corrupt source: staged keeps copy
        assert_eq!(take_job(), Some(BleJob::GattcValsRead { conn: 1, handles: vec![0x13, 0x14] }));
        complete_vals_read(1, &[87, 0x42]);
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTC_VALS_READ_RSP));
        assert_eq!(len, 4 + 6 + 2 + 2, "head + len + 2B");
        assert_eq!(mem.read8(0x2000300C), 87);
        assert_eq!(mem.read8(0x2000300D), 0x42);
    }

    #[test]
    fn l2cap_register_tx_unregister_roundtrip() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        // Static CID below the dynamic base: silicon INVALID_PARAM.
        let r = regs(0x0004, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_L2CAP_CID_REGISTER, &r),
            Some(NRF_ERROR_INVALID_PARAM)
        );
        // Register a dynamic CID; double-register = CID_IN_USE.
        let r = regs(0x0040, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_L2CAP_CID_REGISTER, &r),
            Some(NRF_SUCCESS)
        );
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_L2CAP_CID_REGISTER, &r),
            Some(BLE_ERROR_L2CAP_CID_IN_USE)
        );
        // TX stages with bytes copied at SVC time (header {len, cid}).
        mem.write16(0x20001000, 3); // len
        mem.write16(0x20001002, 0x0040); // cid
        mem.write8(0x20001010, 0xAA);
        mem.write8(0x20001011, 0xBB);
        mem.write8(0x20001012, 0xCC);
        let r = regs(1, 0x20001000, 0x20001010, 0);
        // Not connected yet: INVALID_STATE (silicon rule, no link).
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_L2CAP_TX, &r),
            Some(NRF_ERROR_INVALID_STATE)
        );
        connect(&sys, &mut mem);
        let r = regs(1, 0x20001000, 0x20001010, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_L2CAP_TX, &r), Some(NRF_SUCCESS));
        mem.write8(0x20001010, 0); // corrupt source: staged keeps copy
        assert_eq!(
            take_job(),
            Some(BleJob::L2capTx { conn: 1, cid: 0x0040, data: vec![0xAA, 0xBB, 0xCC] })
        );
        complete_l2cap_rx(1, 0x0040, &[0xAA, 0xBB, 0xCC]);
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_L2CAP_RX));
        assert_eq!(len, 4 + 2 + 2 + 2 + 3, "hdr + conn/len/cid + 3B");
        assert_eq!(mem.read16(0x20003004), 1, "conn");
        assert_eq!(mem.read16(0x20003008), 0x0040, "cid echo");
        assert_eq!(mem.read8(0x2000300A), 0xAA, "frame byte 0");
        // Unregistered CID: TX refuses INVALID_PARAM, nothing staged.
        let r = regs(0x0041, 0, 0, 0);
        let _ = handle_svc(&sys, &mut mem, SVC_L2CAP_CID_UNREGISTER, &r);
        mem.write16(0x20001002, 0x0041);
        let r = regs(1, 0x20001000, 0x20001010, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_L2CAP_TX, &r),
            Some(NRF_ERROR_INVALID_PARAM)
        );
        assert_eq!(take_job(), None, "refused TX stages nothing");
        // Unregister twice: second is NOT_FOUND.
        let r = regs(0x0040, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_L2CAP_CID_UNREGISTER, &r),
            Some(NRF_SUCCESS)
        );
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_L2CAP_CID_UNREGISTER, &r),
            Some(NRF_ERROR_NOT_FOUND)
        );
    }

    #[test]
    fn pairing_request_reply_complete_lifecycle() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        connect(&sys, &mut mem);
        // AUTHENTICATE stages the handshake (BUSY while outstanding).
        let r = regs(1, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_AUTHENTICATE, &r), Some(NRF_SUCCESS));
        assert_eq!(take_job(), Some(BleJob::GapAuthenticate { conn: 1 }));
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_AUTHENTICATE, &r),
            Some(NRF_ERROR_BUSY)
        );
        // Key replies with a locally-initiated request outstanding are
        // NOT for the driver to consume — the driver owns the handshake
        // (silicon INVALID_STATE: no AUTH_KEY_REQUEST was ever posted).
        let r = regs(1, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_AUTH_KEY_REPLY, &r),
            Some(NRF_ERROR_INVALID_STATE)
        );
        // Driver completes over air: AUTH_STATUS success + SEC_UPDATE.
        complete_pairing(1, true);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_AUTH_STATUS));
        assert_eq!(mem.read8(0x20003006), SEC_STATUS_SUCCESS);
        assert_eq!(mem.read8(0x20003007) & 0x04, 0x04, "bonded bit");
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_CONN_SEC_UPDATE));
        // Link now encrypted: CONN_SEC_GET reports mode1 + 16-octet key.
        mem.write8(0x20003100, 0);
        mem.write8(0x20003101, 0);
        let r = regs(1, 0x20003100, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_CONN_SEC_GET, &r), Some(NRF_SUCCESS));
        assert_eq!(mem.read8(0x20003100), 0x21, "encrypted mode");
        assert_eq!(mem.read8(0x20003101), 16);
        // SEC_PARAMS_REPLY reject path: NULL params -> pair-fail event,
        // link stays up unencrypted (fresh link to show it).
        connect(&sys, &mut mem);
        let h2 = conn_handles().into_iter().max().unwrap();
        let r = regs(h2 as u32, 1, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SEC_PARAMS_REPLY, &r),
            Some(NRF_SUCCESS)
        );
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_AUTH_STATUS));
        assert_eq!(mem.read8(0x20003006), SEC_STATUS_PAIRING_NOT_SUPP);
        // Rejected link still connected: reads stage fine.
        let r = regs(h2 as u32, 0x13, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_READ, &r), Some(NRF_SUCCESS));
        let _ = take_job();
    }

    #[test]
    fn pairing_peer_request_accept_passkey_oob_encrypt_flow() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        connect(&sys, &mut mem);
        // Peer starts pairing: driver posts SEC_PARAMS_REQUEST (2B
        // conn + 5B peer params). Firmware drains it before replying.
        assert!(post_sec_params_request(1, [0x0D, 7, 16, 0x01, 0x00]));
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_SEC_PARAMS_REQUEST));
        assert_eq!(len, 4 + 2 + 5, "hdr + conn + peer_params");
        assert_eq!(mem.read16(0x20003004), 1, "conn head");
        assert_eq!(mem.read8(0x20003006), 0x0D, "peer flags echo");
        // Accept needs key memory named; NULL keyset is fine (never
        // dereferenced). Accept stages the air handshake.
        mem.write8(0x20004000, 0x0D);
        mem.write8(0x20004001, 7);
        mem.write8(0x20004002, 16);
        mem.write8(0x20004003, 0x01);
        mem.write8(0x20004004, 0x00);
        let r = regs(1, 0, 0x20004000, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SEC_PARAMS_REPLY, &r),
            Some(NRF_SUCCESS)
        );
        assert_eq!(take_job(), Some(BleJob::GapAuthenticate { conn: 1 }));
        // Passkey entry: driver posts AUTH_KEY_REQUEST(PASSKEY);
        // bad digits refuse, good digits complete the reply.
        assert!(post_auth_key_request(1, 1));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_AUTH_KEY_REQUEST));
        assert_eq!(mem.read8(0x20003006), 1, "key_type PASSKEY");
        mem.write8(0x20004100, b'1');
        mem.write8(0x20004101, b'2');
        mem.write8(0x20004102, b'X'); // not a digit
        mem.write8(0x20004103, b'4');
        mem.write8(0x20004104, b'5');
        mem.write8(0x20004105, b'6');
        let r = regs(1, 1, 0x20004100, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_AUTH_KEY_REPLY, &r),
            Some(NRF_ERROR_INVALID_PARAM)
        );
        mem.write8(0x20004102, b'3');
        let r = regs(1, 1, 0x20004100, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_AUTH_KEY_REPLY, &r),
            Some(NRF_SUCCESS)
        );
        // Keypress notify needs the key-entry state: posts KEY_PRESSED.
        let r = regs(1, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_KEYPRESS_NOTIFY, &r),
            Some(NRF_SUCCESS)
        );
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_KEY_PRESSED));
        // Driver handshake completes: AUTH_STATUS success + SEC_UPDATE.
        complete_pairing(1, true);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_AUTH_STATUS));
        assert_eq!(mem.read8(0x20003006), SEC_STATUS_SUCCESS);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_CONN_SEC_UPDATE));
        // Bond store: driver-recorded keys for the link peer survive
        // disconnects; SEC_INFO_REQUEST for the same peer+master_id
        // HITS (bond_has_keys), a wrong master_id MISSES, and delete
        // returns to MISS. The link peer here is the loopback test
        // peer (connect() uses the fixed [11,22,...] address).
        let peer6 = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
        let mid = [0x01u8, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        store_bond(peer6, [0xAA; 16], [0xBB; 16], [0xCC; 16], mid);
        assert!(bond_has_keys(&peer6, &mid), "bond hit, same master_id");
        assert!(!bond_has_keys(&peer6, &[0x09; 10]), "miss, other master_id");
        assert!(!bond_has_keys(&[9u8; 6], &mid), "miss, other peer");
        let (ltk, irk, csrk, got_mid) = bond_read_keys(&peer6).expect("bond bytes");
        assert_eq!((ltk[0], irk[0], csrk[0]), (0xAA, 0xBB, 0xCC));
        assert_eq!(got_mid, mid);
        assert!(delete_bond(peer6), "delete hits");
        assert!(!bond_has_keys(&peer6, &mid), "miss after delete");
        assert!(!delete_bond(peer6), "second delete misses");
        // Re-encrypt path on a fresh link: SEC_INFO_REQUEST, no keys ->
        // AUTH_REQ pair-fail, link stays up.
        connect(&sys, &mut mem);
        let h2 = conn_handles().into_iter().max().unwrap();
        let peer_addr = [1u8, 2, 3, 4, 5, 6, 7];
        let master_id = [0x34u8, 0x12, 1, 2, 3, 4, 5, 6, 7, 8];
        assert!(post_sec_info_request(h2, peer_addr, master_id, 0x01));
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_SEC_INFO_REQUEST));
        assert_eq!(len, 4 + 2 + 7 + 10 + 1, "hdr + conn + addr + mid + req");
        let r = regs(h2 as u32, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SEC_INFO_REPLY, &r),
            Some(NRF_SUCCESS)
        );
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_AUTH_STATUS));
        assert_eq!(mem.read8(0x20003006), SEC_STATUS_AUTH_REQ);
        // Keys found -> EncryptPending; ENCRYPT then answers SUCCESS.
        connect(&sys, &mut mem);
        let h3 = conn_handles().into_iter().max().unwrap();
        assert!(post_sec_info_request(h3, peer_addr, master_id, 0x01));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_SEC_INFO_REQUEST));
        // 16B LTK block + 8B master id + 18B enc info at RAM.
        for i in 0..16u32 {
            mem.write8(0x20004200 + i, i as u8);
        }
        mem.write8(0x20004210, 1);
        let r = regs(h3 as u32, 0x20004200, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SEC_INFO_REPLY, &r),
            Some(NRF_SUCCESS)
        );
        for i in 0..16u32 {
            mem.write8(0x20004300 + i, 0xA0 + i as u8);
        }
        mem.write8(0x20004310, 0);
        let r = regs(h3 as u32, 0x20004300, 0x20004310, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_ENCRYPT, &r), Some(NRF_SUCCESS));
        // LESC paths: DHKEY request needs Accepted; OOB confirm is real
        // f4 crypto when the reply buffer carries key material.
        connect(&sys, &mut mem);
        let h4 = conn_handles().into_iter().max().unwrap();
        assert!(!post_lesc_dhkey_request(h4, false), "no handshake yet");
        assert!(post_sec_params_request(h4, [0x09, 7, 16, 0x00, 0x00]));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_SEC_PARAMS_REQUEST));
        let r = regs(h4 as u32, 0, 0x20004000, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SEC_PARAMS_REPLY, &r),
            Some(NRF_SUCCESS)
        );
        let _ = take_job();
        assert!(post_lesc_dhkey_request(h4, true));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_LESC_DHKEY_REQUEST));
        assert_eq!(mem.read8(0x20003006), 1, "oobd_req set");
        // Short reply buffer (32B, no key material) keeps the legacy
        // accept path — the driver ran ECDH over air.
        for i in 0..32u32 {
            mem.write8(0x20004400 + i, 0x55);
        }
        let r = regs(h4 as u32, 0x20004400, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_LESC_DHKEY_REPLY, &r),
            Some(NRF_SUCCESS)
        );
        // 96B reply buffer [pk_x LE 32B ++ pk_y LE 32B ++ priv BE 32B]
        // runs real P-256 ECDH: the frozen bumble vector's peer point
        // + scalar accept; an off-curve point refuses INVALID_PARAM.
        let a_priv_be = [
            0x60u8, 0xC4, 0xB5, 0x5B, 0x4D, 0xEB, 0x27, 0x4D, 0xBA, 0x4E, 0xA7, 0xD3, 0x2E,
            0x07, 0x47, 0x23, 0x9D, 0x9F, 0xE0, 0xEA, 0x6A, 0xF5, 0x43, 0x2E, 0x3C, 0x8E,
            0xC9, 0x67, 0x33, 0x06, 0x87, 0x31,
        ];
        // Peer point (bumble EccKey, BE) reversed to SMP LE order.
        let b_x_be = [
            0xA7u8, 0xD3, 0xF3, 0x35, 0x84, 0x3C, 0x46, 0x78, 0x27, 0x4E, 0xA1, 0x3B,
            0x9F, 0xE1, 0x74, 0xCB, 0xD1, 0xB9, 0x70, 0x08, 0x6E, 0x7C, 0x17, 0x1D,
            0x45, 0xB3, 0xC1, 0x04, 0x80, 0x5A, 0xEF, 0x8F,
        ];
        let b_y_be = [
            0x65u8, 0xE4, 0x86, 0x2A, 0x2E, 0xEB, 0x7D, 0x0A, 0x58, 0xC0, 0xA5, 0x1E,
            0x17, 0x99, 0xA3, 0x38, 0xA6, 0x0E, 0x41, 0x4A, 0xE8, 0x72, 0x74, 0x16,
            0xF4, 0xA0, 0xE4, 0xD0, 0x93, 0xCA, 0xA4, 0xC0,
        ];
        for (i, &b) in b_x_be.iter().rev().enumerate() {
            mem.write8(0x20004400 + i as u32, b);
        }
        for (i, &b) in b_y_be.iter().rev().enumerate() {
            mem.write8(0x20004420 + i as u32, b);
        }
        for (i, &b) in a_priv_be.iter().enumerate() {
            mem.write8(0x20004440 + i as u32, b);
        }
        let r = regs(h4 as u32, 0x20004400, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_LESC_DHKEY_REPLY, &r),
            Some(NRF_SUCCESS),
            "real ECDH accept"
        );
        // Same buffer, corrupted X (off-curve) -> INVALID_PARAM.
        mem.write8(0x20004400, mem.read8(0x20004400).wrapping_add(1));
        let r = regs(h4 as u32, 0x20004400, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_LESC_DHKEY_REPLY, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "off-curve point refused"
        );
        // OOB_DATA_GET with key material derives a real f4 confirm
        // (LE) + echoes the random; the short/NULL path below still
        // zeroes. Key material lives in a scratch area AFTER the 32B
        // output ([pk_x LE 32B ++ pk_y LE 32B ++ rand LE 16B] at
        // p_own+32, 80B total) so the read inputs and the confirm+
        // random write at p_own never overlap.
        let pk_x = [
            0x5Cu8, 0xEF, 0x2D, 0x5B, 0xC2, 0x12, 0xC6, 0x78, 0xE9, 0x48, 0xF0, 0xB4,
            0x60, 0x9E, 0x3C, 0xA3, 0x5C, 0xEF, 0x2D, 0x5B, 0xC2, 0x12, 0xC6, 0x78,
            0xE9, 0x48, 0xF0, 0xB4, 0x60, 0x9E, 0x3C, 0xA3,
        ];
        let rand = [
            0xBDu8, 0xA2, 0x78, 0xDA, 0xF0, 0x90, 0xF4, 0x02, 0x81, 0x4A, 0x63, 0x10,
            0xC8, 0x32, 0x6C, 0x38,
        ];
        for (i, &b) in pk_x.iter().enumerate() {
            mem.write8(0x20004520 + i as u32, b);
        }
        for (i, &b) in pk_x.iter().enumerate() {
            mem.write8(0x20004540 + i as u32, b);
        }
        for (i, &b) in rand.iter().enumerate() {
            mem.write8(0x20004560 + i as u32, b);
        }
        let r = regs(h4 as u32, 0, 0x20004500, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_LESC_OOB_DATA_GET, &r),
            Some(NRF_SUCCESS)
        );
        // OOB writes the 32B confirm+random block at p_own.
        let want_confirm = crate::smp_crypto::smp_f4(&pk_x, &pk_x, &rand, 0x00);
        for (i, &b) in want_confirm.iter().enumerate() {
            assert_eq!(mem.read8(0x20004500 + i as u32), b, "f4 confirm byte {i}");
        }
        for (i, &b) in rand.iter().enumerate() {
            assert_eq!(mem.read8(0x20004510 + i as u32), b, "random byte {i}");
        }
        // Short/NULL OOB buffer keeps the legacy zeroed stub (fresh
        // area — the key-material scratch above ends at 0x20004570).
        for i in 0..32u32 {
            mem.write8(0x20004600 + i, 0x00);
        }
        let r = regs(h4 as u32, 0, 0x20004600, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_LESC_OOB_DATA_GET, &r),
            Some(NRF_SUCCESS)
        );
        for i in 0..32u32 {
            assert_eq!(mem.read8(0x20004600 + i), 0, "stub zero {i}");
        }
        // Passkey display + peer keypress post without a handshake.
        assert!(post_passkey_display(h4, *b"123456", true));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_PASSKEY_DISPLAY));
        assert_eq!(mem.read8(0x20003006), b'1', "passkey ASCII");
        assert!(post_keypress(h4, 1));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_KEY_PRESSED));
    }

    #[test]
    fn tx_power_store_and_driver_event_posts() {
        // TX_POWER_SET stores the S132-legal dBm set and refuses the
        // rest; the driver-posted request/report/timeout/user-mem/
        // authorize events drain with the S132 wire bodies.
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        // Disabled stack: TX_POWER_SET refuses NOT_ENABLED.
        let r = regs(0xFFFFFFFC, 0, 0, 0); // -4 dBm
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_TX_POWER_SET, &r),
            Some(BLE_ERROR_NOT_ENABLED)
        );
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        for (dbm_u8, ok) in [
            (0xFCu32, true),  // -4
            (0x00, true),     // 0
            (0x04, true),     // +4
            (0xD8, true),     // -40
            (0x05, false),    // +5: no such level
            (0xFF, false),    // -1: no such level
        ] {
            let r = regs(dbm_u8, 0, 0, 0);
            assert_eq!(
                handle_svc(&sys, &mut mem, SVC_GAP_TX_POWER_SET, &r),
                Some(if ok { NRF_SUCCESS } else { NRF_ERROR_INVALID_PARAM }),
                "tx_power {dbm_u8:#x}"
            );
        }
        assert_eq!(tx_power_dbm(), -40, "last accepted level sticks");
        connect(&sys, &mut mem);
        // SEC_REQUEST: peer asks us to pair (bond+mitm bits).
        assert!(post_sec_request(1, true, true, false, false));
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_SEC_REQUEST));
        assert_eq!(len, 4 + 2 + 1, "hdr + conn + flags");
        assert_eq!(mem.read8(0x20003006), 0x03, "bond+mitm bits");
        assert!(!post_sec_request(0x77, true, false, false, false), "no link: refused");
        // CONN_PARAM_UPDATE_REQUEST: firmware answers via the request SVC.
        assert!(post_conn_param_update_request(1));
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_CONN_PARAM_UPDATE_REQUEST));
        assert_eq!(len, 4 + 2 + 8, "hdr + conn + params");
        // SCAN_REQ_REPORT: observer role, no link needed.
        assert!(post_scan_req_report([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF], -61));
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_SCAN_REQ_REPORT));
        assert_eq!(len, 4 + 2 + 1 + 7, "hdr + INVALID + rssi + peer");
        assert_eq!(mem.read8(0x20003006) as i8, -61, "report rssi");
        // TIMEOUTs: advertising (no link), scan, connection.
        assert!(post_gap_timeout(BLE_CONN_HANDLE_INVALID, 0));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_TIMEOUT));
        assert_eq!(mem.read8(0x20003004), 0, "adv timeout src");
        assert!(post_gap_timeout(1, 3));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_TIMEOUT));
        assert_eq!(mem.read8(0x20003004), 3, "conn timeout src");
        assert!(!post_gap_timeout(1, 9), "bad src refused");
        assert!(post_gattc_timeout(1));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTC_TIMEOUT));
        assert!(post_gatts_timeout(1));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_TIMEOUT));
        // USER_MEM loan pair: request (reply SVC stays valid) + release.
        assert!(post_user_mem_request(1, 1));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_COMMON_USER_MEM_REQUEST));
        assert_eq!(mem.read8(0x20003004), 1, "mem type");
        let r = regs(1, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_USER_MEM_REPLY, &r),
            Some(NRF_SUCCESS),
            "reply SVC still acks beside the post"
        );
        assert!(post_user_mem_release(1, 1));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_COMMON_USER_MEM_RELEASE));
        // RW_AUTHORIZE_REQUEST (write leg on the battery value) +
        // SYS_ATTR_MISSING + SC_CONFIRM drain with their bodies.
        let value = build_battery(&sys, &mut mem);
        assert!(post_rw_authorize_request(1, 2, value, 0, 1, &[0x42]));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_RW_AUTHORIZE_REQUEST));
        assert_eq!(mem.read8(0x20003004), 2, "write authorize type");
        assert!(!post_rw_authorize_request(1, 9, value, 0, 1, &[]), "bad type refused");
        assert!(!post_rw_authorize_request(1, 1, 0x9999, 0, 1, &[]), "unknown handle refused");
        assert!(post_sys_attr_missing(1));
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_SYS_ATTR_MISSING));
        assert!(post_sc_confirm(1));
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_SC_CONFIRM));
        assert_eq!(len, 4 + 2, "hdr + conn head");
        assert_eq!(mem.read16(0x20003004), 1, "confirm carries its conn");
        // Queue drained -> NOT_FOUND again.
        mem.write16(0x20003FF0, 128);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_EVT_GET, &regs(0x20003000, 0x20003FF0, 0, 0)),
            Some(NRF_ERROR_NOT_FOUND)
        );
    }

    #[test]
    fn user_mem_reply_accepts_prestaged_handle() {
        // CircuitPython ble_stack_init (measured Lane C): sd_ble_enable
        // then sd_ble_user_mem_reply(2, reply) before any link exists;
        // real S113 accepts (allocated-range handle). Engine used to
        // require a live link -> 0x3002 -> CP reset loop at boot.
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_USER_MEM_REPLY, &regs(2, 0x20001000, 0, 0)),
            Some(BLE_ERROR_NOT_ENABLED),
            "reply before enable refused"
        );
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &regs(0, 0, 0, 0)),
            Some(NRF_SUCCESS)
        );
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_USER_MEM_REPLY, &regs(2, 0x20001000, 0, 0)),
            Some(NRF_SUCCESS),
            "pre-staged handle 2 accepted at init (CP ble_stack_init)"
        );
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_USER_MEM_REPLY, &regs(0x1234, 0x20001000, 0, 0)),
            Some(BLE_ERROR_INVALID_CONN_HANDLE),
            "never-allocated large handle refused"
        );
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_USER_MEM_REPLY, &regs(2, 0x1000, 0, 0)),
            Some(NRF_ERROR_INVALID_ADDR),
            "non-RAM reply pointer refused"
        );
    }

    #[test]
    fn gap_address_v7_numbers_alias() {
        // CP (S113 v7 numbering): address set/get at SVC 0x6C/0x6D with
        // a single pointer arg (measured: CP wrappers pack/unpack a
        // 7-byte ble_gap_addr_t at sp, callers 0x2cdc6/0x2fce4).
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        // Pack {type=1, addr=11 22 33 44 55 66} at 0x20001000, set via 0x6C.
        mem.write8(0x20001000, 1);
        for (i, b) in [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66].iter().enumerate() {
            mem.write8(0x20001001 + i as u32, *b);
        }
        assert_eq!(
            handle_svc(&sys, &mut mem, 0x6C, &regs(0x20001000, 0, 0, 0)),
            Some(NRF_SUCCESS),
            "v7 address_set (0x6C, single ptr arg)"
        );
        // Get via 0x6D into a cleared buffer; bytes round-trip.
        for i in 0..7u32 {
            mem.write8(0x20002000 + i, 0);
        }
        assert_eq!(
            handle_svc(&sys, &mut mem, 0x6D, &regs(0x20002000, 0, 0, 0)),
            Some(NRF_SUCCESS),
            "v7 address_get (0x6D, single ptr arg)"
        );
        assert_eq!(mem.read8(0x20002000), 1, "type: random static");
        for (i, b) in [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66].iter().enumerate() {
            assert_eq!(mem.read8(0x20002001 + i as u32), *b, "addr[{i}] round-trips");
        }
        assert_eq!(
            handle_svc(&sys, &mut mem, 0x6D, &regs(0x1000, 0, 0, 0)),
            Some(NRF_ERROR_INVALID_ADDR),
            "non-RAM out pointer refused"
        );
    }

    #[test]
    fn cp_s113_common_numbering_discriminators() {
        // Measured Lane C (CP boot): svc0x62 with RAM r0 is vs_add
        // (16B UUID in, type byte out; same UUID dedups to same type),
        // svc0x63 with r0==16 is decode16. S132 shapes (small conn
        // handle at 0x62) keep their original meaning.
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &regs(0, 0, 0, 0)),
            Some(NRF_SUCCESS)
        );
        // Vendor UUID128 bytes at 0x20001000.
        let vendor: [u8; 16] = [0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D, 0x1E, 0x1F];
        for (i, b) in vendor.iter().enumerate() {
            mem.write8(0x20001000 + i as u32, *b);
        }
        assert_eq!(
            handle_svc(&sys, &mut mem, 0x62, &regs(0x20001000, 0x20002000, 0, 0)),
            Some(NRF_SUCCESS),
            "svc62 RAM-ptr form = vs_add"
        );
        assert_eq!(mem.read8(0x20002000), UUID_TYPE_VENDOR_BEGIN, "first vendor type");
        assert_eq!(
            handle_svc(&sys, &mut mem, 0x62, &regs(0x20001000, 0x20002001, 0, 0)),
            Some(NRF_SUCCESS)
        );
        assert_eq!(mem.read8(0x20002001), UUID_TYPE_VENDOR_BEGIN, "same UUID dedups to same type");
        // decode16 of the vendor UUID via svc0x63 len form.
        assert_eq!(
            handle_svc(&sys, &mut mem, 0x63, &regs(16, 0x20001000, 0x20003000, 0)),
            Some(NRF_SUCCESS),
            "svc63 len16 form = decode16"
        );
        assert_eq!(mem.read8(0x20003002), UUID_TYPE_VENDOR_BEGIN, "decode finds vs type");
        // SIG-base alias decodes as BLE type with the 16-bit alias.
        let sig: [u8; 16] = [0xFB, 0x34, 0x9B, 0x5F, 0x80, 0x00, 0x00, 0x80, 0x00, 0x10, 0x00, 0x00, 0x0D, 0x18, 0x00, 0x00];
        for (i, b) in sig.iter().enumerate() {
            mem.write8(0x20001000 + i as u32, *b);
        }
        assert_eq!(
            handle_svc(&sys, &mut mem, 0x63, &regs(16, 0x20001000, 0x20003000, 0)),
            Some(NRF_SUCCESS)
        );
        assert_eq!(mem.read16(0x20003000), 0x180D, "SIG alias at +12");
        assert_eq!(mem.read8(0x20003002), UUID_TYPE_BLE, "SIG type");
        // S132 tx_packet_count form (small handle) unaffected: no link
        // up -> INVALID_STATE from check_conn, not vs_add.
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_TX_PACKET_COUNT_GET, &regs(7, 0x20002000, 0, 0)),
            Some(NRF_ERROR_INVALID_STATE),
            "small-handle 0x62 keeps tx_packet_count semantics"
        );
    }

    #[test]
    fn real_sd_vtor_falls_through() {
        // VTOR=0 (direct-app): model answers. VTOR!=0 (in-flash SD
        // enabled, CP chain/direct-after-enable): fall through to the
        // real SD image via raise_sync (None here).
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &regs(0, 0, 0, 0)),
            Some(NRF_SUCCESS),
            "VTOR=0: model answers ble_enable"
        );
        reset_for_test();
        sys.p.write(&sys, 0xE000_ED08, 4, 0x1000); // SCB->VTOR = SD base
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &regs(0, 0, 0, 0)),
            None,
            "VTOR!=0: real SD image handles ble_enable"
        );
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTS_SERVICE_ADD, &regs(0x20001000, 0x20002000, 0, 0)),
            None,
            "VTOR!=0: real SD handles GATTS too"
        );
        // Operative CP signal (measured: chain boot keeps VTOR=0, MBR
        // forwards): observed svc16 arms the fall-through.
        reset_for_test();
        crate::sd_evt::note_sd_enable();
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &regs(0, 0, 0, 0)),
            None,
            "svc16 observed: real SD handles ble_enable"
        );
        crate::sd_evt::reset_sd_evt();
        sys.p.write(&sys, 0xE000_ED08, 4, 0); // clear VTOR from above too
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &regs(0, 0, 0, 0)),
            Some(NRF_SUCCESS),
            "flag+VTOR cleared: model answers again"
        );
    }

    #[test]
    fn handler_mode_ble_evt_get_answers_not_found_in_cp_mode() {
        // CP's SWI2 SOC handler calls sd_ble_evt_get nested (IPSR
        // nonzero). In CP mode that must answer NOT_FOUND host-side
        // instead of faulting into the in-flash SD: the nested SVC
        // exception return unstacks from the stale MSP bank and
        // corrupts the outer handler frame (measured: pop pc=0 ->
        // HardFault safe-mode loop at CP's first flash completion).
        // Thread-mode calls still fall through to the real S113.
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        crate::sd_evt::note_sd_enable();
        crate::system::set_current_ipsr(38); // SWI2 handler context
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_EVT_GET, &regs(0x20001000, 0x20002000, 0, 0)),
            Some(NRF_ERROR_NOT_FOUND),
            "handler-mode evt_get in CP mode: NOT_FOUND, no nested SVC"
        );
        crate::system::set_current_ipsr(0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_BLE_EVT_GET, &regs(0x20001000, 0x20002000, 0, 0)),
            None,
            "thread-mode evt_get still falls through to in-flash SD"
        );
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &regs(0, 0x2000, 0, 0)),
            Some(NRF_SUCCESS),
            "CP-mode adv_start answered host-side (S113 timeslot wait never grants)"
        );
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_SCAN_STOP, &regs(0, 0, 0, 0)),
            Some(NRF_SUCCESS),
            "CP-mode scan_stop answered host-side (S113 scheduler wait)"
        );
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_CONNECT, &regs(0x20001000, 0x20002000, 0x20003000, 0)),
            Some(NRF_ERROR_INVALID_STATE),
            "CP-mode connect fails fast (S113 scheduler wait never grants)"
        );
        crate::sd_evt::reset_sd_evt();
        reset_for_test();
    }

    #[test]
    fn adv_start_validates_whitelist_and_directed() {
        // ADV_START: NULL = defaults; struct validated like silicon
        // (type/fp/interval/timeout ranges, whitelist shape, directed
        // peer); state arms for the bridge/peripheral-connect path.
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        // Disabled stack refuses.
        let r = regs(0, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r),
            Some(BLE_ERROR_NOT_ENABLED)
        );
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        // NULL params = defaults, advertising on, undirected.
        let r = regs(0, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r), Some(NRF_SUCCESS));
        assert_eq!(adv_state(), (true, false, 0, 0), "defaults arm");
        // Bad pointer refuses INVALID_ADDR.
        let r = regs(0x1000, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r),
            Some(NRF_ERROR_INVALID_ADDR)
        );
        // Struct @0x20005000: type ADV_IND(0), no peer, fp ANY(0),
        // no whitelist, interval 0x20, timeout 0. (write16 pairs:
        // use even addresses — the model traps odd write32.)
        mem.write8(0x20005000, 0);
        mem.write8(0x20005001, 0);
        mem.write8(0x20005002, 0);
        mem.write8(0x20005003, 0);
        mem.write8(0x20005004, 0);
        mem.write8(0x20005005, 0);
        mem.write8(0x20005006, 0);
        mem.write8(0x20005007, 0);
        mem.write8(0x20005008, 0);
        mem.write8(0x20005009, 0);
        mem.write16(0x2000500A, 0x20);
        mem.write16(0x2000500C, 0);
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r), Some(NRF_SUCCESS));
        assert_eq!(adv_state(), (true, false, 0, 0), "undirected arms");
        // Bad type / bad fp / bad interval / bad timeout refuse.
        mem.write8(0x20005000, 9);
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "type 9 refuses"
        );
        mem.write8(0x20005000, 0);
        mem.write8(0x20005005, 9);
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "fp 9 refuses"
        );
        mem.write8(0x20005005, 0);
        mem.write16(0x2000500A, 0x10);
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "interval 0x10 refuses"
        );
        mem.write16(0x2000500A, 0x20);
        mem.write16(0x2000500C, 0x4000);
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "timeout 0x4000 refuses"
        );
        mem.write16(0x2000500C, 0);
        // Whitelist with 9 addrs refuses (max 8); 2 addrs arms + stores.
        // (Even addresses only — the model traps odd write32. Stop the
        // defaults arm first: with the advertiser live the table is
        // IN_USE like silicon, so shape checks come second.)
        let r = regs(0, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_ADV_STOP, &r), Some(NRF_SUCCESS));
        mem.write16(0x20005006, 0x5100);
        mem.write16(0x20005008, 0x2000);
        mem.write8(0x20005104, 9);
        mem.write8(0x2000510C, 0);
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "9 whitelist addrs refuse"
        );
        mem.write8(0x20005104, 2);
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r), Some(NRF_SUCCESS));
        assert_eq!(adv_state(), (true, false, 0, 2), "whitelist count stored");
        // While the whitelist arm is live, re-arming with a whitelist
        // refuses IN_USE (silicon retval); STOP clears the latch.
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r),
            Some(BLE_ERROR_GAP_WHITELIST_IN_USE),
            "whitelist in use refuses"
        );
        let r = regs(0, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_ADV_STOP, &r), Some(NRF_SUCCESS));
        // Directed without a peer refuses INVALID_BLE_ADDR; with a peer
        // arms + stores the address.
        mem.write16(0x20005006, 0);
        mem.write16(0x20005008, 0);
        mem.write8(0x20005000, 1);
        mem.write16(0x20005000 + 1, 0);
        mem.write16(0x20005000 + 3, 0);
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r),
            Some(BLE_ERROR_GAP_INVALID_BLE_ADDR),
            "directed needs a peer"
        );
        mem.write8(0x20005200, 1);
        for (i, b) in [0xAAu8, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF].iter().enumerate() {
            mem.write8(0x20005200 + 1 + i as u32, *b);
        }
        // p_peer = 0x20005200 via two u16 halves (even addresses only).
        write_u16_le(&mut mem, 0x20005001, 0x5200);
        write_u16_le(&mut mem, 0x20005003, 0x2000);
        mem.write16(0x2000500A, 0); // high-duty directed: interval 0
        let r = regs(0x20005000, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_ADV_START, &r), Some(NRF_SUCCESS));
        assert_eq!(adv_state().1, true, "directed arms");
        assert_eq!(adv_peer_addr(), [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        // ADV_STOP needs an active advertiser, then clears.
        let r = regs(0, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_ADV_STOP, &r), Some(NRF_SUCCESS));
        assert_eq!(adv_state().0, false, "stop clears");
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GAP_ADV_STOP, &r),
            Some(NRF_ERROR_INVALID_STATE),
            "double stop refuses"
        );
    }

    #[test]
    fn service_changed_gated_indication_and_confirm() {
        // SERVICE_CHANGED (0xA7): SC-enable bit latched at ENABLE +
        // peer subscribed to the 0x2A05 CCCD indicate bit. Refusal
        // ladder (header retval order): conn -> NOT_SUPPORTED ->
        // param -> handle-range -> CCCD. Staged job completes over air
        // with SC_CONFIRM carrying the conn head.
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        connect(&sys, &mut mem);
        let h0 = conn_handles()[0];
        let value = build_battery(&sys, &mut mem);
        let svc_end = value + 1; // auto CCCD lives at value+1
        // Bad conn first (link 1 up, so unknown handle -> INVALID_CONN_HANDLE).
        let r = regs(0x9999, 0x10, svc_end as u32, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTS_SERVICE_CHANGED, &r),
            Some(BLE_ERROR_INVALID_CONN_HANDLE),
            "bad conn refuses first"
        );
        // Not enabled at init -> NOT_SUPPORTED (silicon retval).
        // (Use the native periph role on the auto CCCD's owning value
        // handle: build_battery's value handle is the 0x2A19 char.)
        let r = regs(h0 as u32, 0x10, svc_end as u32, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTS_SERVICE_CHANGED, &r),
            Some(NRF_ERROR_NOT_SUPPORTED),
            "SC not enabled refuses"
        );
        // Enable SC at init (bit0 of the gatts byte in the params block),
        // then re-enable + reconnect (ENABLE latches the bit).
        mem.write8(0x20006004, 1);
        let r = regs(0x20006000, 0, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &r), Some(NRF_SUCCESS));
        connect(&sys, &mut mem);
        let h = conn_handles()[0];
        // Param ladder: zero handles / inverted range refuse.
        let r = regs(h as u32, 0, svc_end as u32, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTS_SERVICE_CHANGED, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "start 0 refuses"
        );
        let r = regs(h as u32, svc_end as u32, 0x10, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTS_SERVICE_CHANGED, &r),
            Some(NRF_ERROR_INVALID_PARAM),
            "inverted range refuses"
        );
        // Out-of-table range refuses INVALID_ATTR_HANDLE.
        let r = regs(h as u32, 0x10, 0x7FFF, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTS_SERVICE_CHANGED, &r),
            Some(BLE_ERROR_INVALID_ATTR_HANDLE),
            "out-of-table refuses"
        );
        // Unsubscribed peer refuses INVALID_STATE (CCCD gate).
        let r = regs(h as u32, value as u32, svc_end as u32, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTS_SERVICE_CHANGED, &r),
            Some(NRF_ERROR_INVALID_STATE),
            "unsubscribed refuses"
        );
        // Subscribe indicate (bit1) on the VALUE handle's CCCD, then stage.
        // NOTE: the CCCD gate reads subscribed[] on find_attr(start) —
        // start IS the value handle (owner), not the CCCD handle.
        post_gatts_write(h, value + 1, Some(0x2902), GATT_OP_WRITE_REQ, &[0x02, 0x00]);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_WRITE));
        let r = regs(h as u32, value as u32, svc_end as u32, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTS_SERVICE_CHANGED, &r), Some(NRF_SUCCESS));
        assert_eq!(take_job(), Some(BleJob::GattsServiceChanged { conn: h, start: value, end: svc_end }));
        // Air confirm posts SC_CONFIRM with the conn head.
        complete_service_changed(h);
        let (rc, id, len) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GATTS_SC_CONFIRM));
        assert_eq!(len, 4 + 2, "hdr + conn head");
        assert_eq!(mem.read16(0x20003004), h, "confirm carries its conn");
    }

    #[test]
    fn multi_conn_handles_isolated_state() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);
        reset_for_test();
        let _ = handle_svc(&sys, &mut mem, SVC_BLE_ENABLE, &[0u32; 13]);
        // Two links up: handles differ, both live.
        connect(&sys, &mut mem);
        connect(&sys, &mut mem);
        let hs = conn_handles();
        assert_eq!(hs.len(), 2, "two live links, got {hs:?}");
        assert_ne!(hs[0], hs[1]);
        // Per-link RSSI: sample each, each sync answer is its own.
        for &h in &hs {
            mem.write8(0x20003100, 0);
            let r = regs(h as u32, 0x20003100, 0, 0);
            assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_RSSI_GET, &r), Some(NRF_SUCCESS));
            assert_eq!(take_job(), Some(BleJob::GapRssiGet { conn: h }));
            complete_rssi(h, -60 - h as i8);
            // Drain the RSSI_CHANGED now: completions queue in order,
            // so the later DISCONNECTED assert sees its own event.
            let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
            assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_RSSI_CHANGED));
            assert_eq!(mem.read16(0x20003004), h, "rssi carries its conn");
        }
        // Reads on each handle stage with THAT conn attached.
        for &h in &hs {
            let r = regs(h as u32, 0x13, 0, 0);
            assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_READ, &r), Some(NRF_SUCCESS));
            assert_eq!(take_job(), Some(BleJob::GattcRead { conn: h, handle: 0x13, offset: 0 }));
        }
        // Unknown handle with links up: INVALID_CONN_HANDLE.
        let r = regs(0x77, 0x13, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTC_READ, &r),
            Some(BLE_ERROR_INVALID_CONN_HANDLE)
        );
        // Disconnect the first: second stays live, events carry handles.
        let r = regs(hs[0] as u32, 19, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GAP_DISCONNECT, &r), Some(NRF_SUCCESS));
        complete_gap_disconnect(hs[0], 19);
        let (rc, id, _) = drain(&sys, &mut mem, 0x20003000, 128);
        assert_eq!((rc, id), (NRF_SUCCESS, EVT_GAP_DISCONNECTED));
        assert_eq!(mem.read16(0x20003004), hs[0], "event carries its conn");
        assert_eq!(conn_handles(), vec![hs[1]], "one link left");
        // Down handle now: INVALID_STATE (was live, now torn down).
        let r = regs(hs[0] as u32, 0x13, 0, 0);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_GATTC_READ, &r),
            Some(NRF_ERROR_INVALID_STATE)
        );
        // Survivor still stages.
        let r = regs(hs[1] as u32, 0x13, 0, 0);
        assert_eq!(handle_svc(&sys, &mut mem, SVC_GATTC_READ, &r), Some(NRF_SUCCESS));
        let _ = take_job();
    }
    #[test]
    fn air_path_loss_and_bond_store_numeric() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        reset_for_test();
        // Default two-ray model at 1 m / channel 0 is bounded and >= FSPL.
        clear_air_path_loss_db();
        set_air_distance_m(1);
        set_air_channel(0);
        assert!(air_path_loss_db() >= 40, "two-ray default >= free space");
        set_air_path_loss_db(57);
        assert_eq!(air_path_loss_db(), 57);
        let rssi = complete_rssi_with_path_loss(0x1234);
        assert_eq!(rssi, -57, "0 dBm - 57 dB path loss");
        set_air_path_loss_db(8);
        assert_eq!(complete_rssi_with_path_loss(0x1234), -8, "host changes path loss");
        set_air_path_loss_db(200);
        assert_eq!(complete_rssi_with_path_loss(0x1234), -127, "clamped floor");
        set_air_path_loss_db(40);
        clear_air_path_loss_db();
        // Deterministic bond keys: store -> has -> read (58 bytes total).
        let peer = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
        let master = [0xA5u8; 10];
        let ltk = [0x5Au8; 16];
        let irk = [0x3Cu8; 16];
        let csrk = [0xC3u8; 16];
        store_bond(peer, ltk, irk, csrk, master);
        assert!(bond_has_keys(&peer, &master));
        let (l, i, c, m) = bond_read_keys(&peer).expect("stored bond");
        assert_eq!(l, ltk);
        assert_eq!(i, irk);
        assert_eq!(c, csrk);
        assert_eq!(m, master);
    }

    #[test]
    fn two_ray_air_model_distance_channel() {
        let _g = lock_boot();
        let sys = test_dummy_system();
        reset_for_test();
        clear_air_path_loss_db();
        set_air_distance_m(1);
        set_air_channel(0);
        let l1 = air_path_loss_db();
        let m1 = air_model();
        assert_eq!(m1[4], (2402u32 & 0xff) as u8, "channel 0 = 2402 MHz low byte");
        assert_eq!(m1[5], (2402u32 >> 8) as u8, "frequency high byte");
        assert_eq!(m1[3], 0);
        assert_eq!(m1[6], l1);
        // Longer distance must increase deterministic loss (bounded).
        set_air_distance_m(40);
        let l40 = air_path_loss_db();
        assert!(l40 > l1, "distance raises path loss: {l1} -> {l40}");
        assert!(l40 <= 255);
        // Channel changes frequency and loss; deterministic and repeatable.
        set_air_distance_m(10);
        set_air_channel(0);
        let c0 = air_path_loss_db();
        set_air_channel(39);
        let c39 = air_path_loss_db();
        assert_eq!(air_frequency_mhz(39), 2480);
        assert_ne!(c0, c39, "channel-dependent loss");
        set_air_channel(39);
        assert_eq!(air_path_loss_db(), c39, "deterministic repeat");
        // RSSI event still follows tx - loss with the clamped formula.
        let r = complete_rssi_with_path_loss(0x1234);
        assert_eq!(r, (0i32 - c39 as i32).clamp(-127, 0) as i8);
        // Explicit override still wins, and clearing restores the model.
        set_air_path_loss_db(57);
        assert_eq!(air_path_loss_db(), 57);
        assert_eq!(complete_rssi_with_path_loss(0x1234), -57);
        clear_air_path_loss_db();
        assert_eq!(air_path_loss_db(), c39);
        set_air_path_loss_db(40);
        clear_air_path_loss_db();
        set_air_distance_m(1);
        set_air_channel(0);
    }

    /// Owner additive raw-SMP ABI: a guest stack takes the real Bumble
    /// PublicKey/Random PDUs through SVC 0xC0, derives DHKey + LTK through
    /// SVC 0xC2, stores the LTK through 0xC3, and posts a PDU through 0xC1;
    /// the host reads it back with the three ble_owner_smp_* exports. The
    /// guest-derived LTK must equal the direct smp_crypto reference (the
    /// same value the air-side stack computes).
    #[test]
    fn owner_smp_abi_guest_derives_ltk_from_raw_pdus() {
        let _lk = lock_boot();
        reset_for_test();
        let sys = test_dummy_system();
        let mut mem = FlatMemory::new(512 * 1024, 128 * 1024);

        // Bumble's SMP debug-mode private scalar (Core Spec Vol 3 H):
        // the guest acts as the central side with this key; the peer uses
        // a different random key, whose public point arrives in the PDU.
        let priv_be: [u8; 32] = [
            0x3f,0x49,0xf6,0xd4,0xa3,0xc5,0x5f,0x38,0x74,0xc9,0xb3,0xe3,0xd2,0x10,0x3f,0x50,
            0x4a,0xff,0x60,0x7b,0xeb,0x40,0xb7,0x99,0x58,0x99,0xb8,0xa6,0xcd,0x3c,0x1a,0xbd,
        ];
        let peer_priv: [u8; 32] = [0x42u8; 32];
        let peer_pk = crate::smp_crypto::lesc_public_key(&peer_priv).expect("peer pubkey");
        let (px, py) = (&peer_pk[..32], &peer_pk[32..]);
        let na: [u8; 16] = [0x11; 16];
        let nb: [u8; 16] = [0x22; 16];
        let a: [u8; 7] = [0xAA, 1, 2, 3, 4, 5, 0];
        let b: [u8; 7] = [0xBB, 6, 7, 8, 9, 10, 1];

        // The host injects the same raw PDUs the bridge captures: opcode
        // 0x0C PublicKey + X||Y, 0x04 Random + nonce, 0xF1 address block.
        let mut pk_pdu = vec![0x0Cu8];
        pk_pdu.extend_from_slice(px);
        pk_pdu.extend_from_slice(py);
        let mut na_pdu = vec![0x04u8];
        na_pdu.extend_from_slice(&na);
        let mut nb_pdu = vec![0x04u8];
        nb_pdu.extend_from_slice(&nb);
        let mut addr_pdu = vec![0xF1u8];
        addr_pdu.extend_from_slice(&a);
        addr_pdu.extend_from_slice(&b);
        owner_smp_inject(pk_pdu.clone());
        owner_smp_inject(na_pdu.clone());
        owner_smp_inject(nb_pdu.clone());
        owner_smp_inject(addr_pdu.clone());

        // Guest takes each PDU via SVC 0xC0 into its RAM buffer.
        let pdu_buf = 0x20003000u32;
        let mut taken = Vec::new();
        for expected in [&pk_pdu, &na_pdu, &nb_pdu, &addr_pdu] {
            let r = regs(pdu_buf, 255, 0, 0);
            let n = handle_svc(&sys, &mut mem, SVC_OWNER_SMP_PDU_TAKE, &r).expect("take claims");
            assert_eq!(n as usize, expected.len());
            let got: Vec<u8> = (0..n).map(|i| mem.read8(pdu_buf + i)).collect();
            assert_eq!(got, *expected);
            taken.push(got);
        }
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_OWNER_SMP_PDU_TAKE, &regs(pdu_buf, 255, 0, 0)),
            Some(0), "empty queue drains zero"
        );

        // Guest builds the 242-byte request block: mode 2 (DHKey), the
        // debug private scalar and the peer public point from the PDU.
        let req = 0x20004000u32;
        mem.write8(req, 2);
        for (i, v) in priv_be.iter().enumerate() { mem.write8(req + 4 + i as u32, *v); }
        for (i, v) in taken[0][1..33].iter().enumerate() { mem.write8(req + 36 + i as u32, *v); }
        for (i, v) in taken[0][33..65].iter().enumerate() { mem.write8(req + 68 + i as u32, *v); }
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_OWNER_SMP_DERIVE, &regs(req, 0, 0, 0)),
            Some(NRF_SUCCESS)
        );
        let dh: Vec<u8> = (0..32).map(|i| mem.read8(req + 178 + i as u32)).collect();
        let reference_dh = crate::smp_crypto::lesc_dhkey(&priv_be, px, py).expect("reference dh");
        assert_eq!(dh, reference_dh.to_vec(), "guest SVC DHKey == crypto reference");

        // Mode 3 (f5): same DHKey + both random nonces + both addresses.
        for (i, v) in dh.iter().enumerate() { mem.write8(req + 146 + i as u32, *v); }
        for (i, v) in taken[1][1..17].iter().enumerate() { mem.write8(req + 100 + i as u32, *v); }
        for (i, v) in taken[2][1..17].iter().enumerate() { mem.write8(req + 116 + i as u32, *v); }
        for (i, v) in taken[3][1..8].iter().enumerate() { mem.write8(req + 132 + i as u32, *v); }
        for (i, v) in taken[3][8..15].iter().enumerate() { mem.write8(req + 139 + i as u32, *v); }
        mem.write8(req, 3);
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_OWNER_SMP_DERIVE, &regs(req, 0, 0, 0)),
            Some(NRF_SUCCESS)
        );
        let ltk: Vec<u8> = (0..16).map(|i| mem.read8(req + 194 + i as u32)).collect();
        let (_, reference_ltk) = crate::smp_crypto::smp_f5(&reference_dh, &na, &nb, &a, &b);
        assert_eq!(ltk, reference_ltk.to_vec(), "guest SVC LTK == air-side f5");

        // Guest stores the LTK and posts a raw PDU; the host reads both.
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_OWNER_SMP_STORE_LTK, &regs(req + 194, 16, 0, 0)),
            Some(NRF_SUCCESS)
        );
        assert_eq!(owner_smp_guest_ltk(), ltk);
        let out = 0x20005000u32;
        for (i, v) in [0x0Du8, 0xAA, 0xBB].iter().enumerate() { mem.write8(out + i as u32, *v); }
        assert_eq!(
            handle_svc(&sys, &mut mem, SVC_OWNER_SMP_PDU_POST, &regs(out, 3, 0, 0)),
            Some(NRF_SUCCESS)
        );
        assert_eq!(owner_smp_take_post(), vec![3u8, 0x0D, 0xAA, 0xBB]);

        // Reset clears every owner-ABI queue and the guest LTK.
        reset_for_test();
        assert!(owner_smp_guest_ltk().is_empty());
        assert!(owner_smp_take_post().is_empty());
    }

}
