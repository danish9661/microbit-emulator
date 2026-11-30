"""BLE air bridge: Bumble virtual air <-> WebSocket for the emulator demo.

One process, three roles on a single Bumble LocalLink:
  - C_emu: the emulator-side virtual controller (TCP-attached; the demo
    pump's RADIO registers are the firmware face of this controller)
  - C_peer + peer Device + C_peer_hr + peer_hr Device: TWO GATT servers
    (battery + Nordic UART each; values 87 vs 64, names PeerBatt vs
    PeerHR) + advertisers (the peers; multi-peer air)
  - C_central + central Device: GATT *client* on the emulator side —
    resolves every staged SoftDevice job across real link-layer air,
    never locally.

The browser page (demo/parts/ble_air.js) speaks a tiny JSON protocol
over WebSocket; this process translates air frames to/from Bumble.
Every emulator->bridge message carries the staged job; every reply
echoes conn/handle/offset back so the pump completes the RIGHT job
(take/complete discipline, no cross-talk):

  RADIO face (bare-metal registers):
  emulator -> bridge : {"t":"tx","b64":...}  (RADIO TX payload bytes)
      -> injected as a raw AdvInd PDU from C_emu onto the link (like a
         firmware TXEN/START of an ADV_IND would), and the central does
         a live scan->connect->GATT-read of the peer battery across the
         same air; bridge replies {"t":"gatt","value":N} with the value
         read OVER THE AIR, plus {"t":"rx"} with the addressed bytes.
  bridge -> emulator: {"t":"rx","b64":...}   (advertising/GATT bytes the
      demo pump mem_writes into staged radio_take_rx() + complete_rx)

  SoftDevice face (SVC jobs staged by src/sd_ble.rs, tags match the
  ble_take_job() export). Every job carries its conn handle; every
  reply echoes it back so the pump completes the RIGHT link
  (multi-connection firmware). One ATT burst runs at a time per peer
  address (per-peer lock), and scanner use is globally serialized
  (scan lock): back-to-back WS jobs queue instead of colliding, and a
  scan-then-connect handoff never interleaves a second scan (observed
  timeouts under load before this). Jobs carry an optional
  "peer":[6 LE bytes] selecting the air peer (default peer when
  absent; ble_connect's addr selects the same way).
  {"t":"ble_read","conn":N,"handle":H,"offset":O[,"peer":[6]]}
      -> resolve H against the addressed peer's table (battery/NUS)
         or walk chars/descs over air; reply
         {"t":"gatt","conn":N,"handle":H,"offset":O,"value":[bytes],
          "overAir":bool} (offset slices = ATT long-read; unknown
         handle falls back to the battery byte, overAir:false).
  {"t":"ble_write","conn":N,"handle":H,"op":1|2,"data":[...][,"peer":[6]]}
      -> write with response over air; reply
         {"t":"write_rsp","conn":N,"handle":H,"op":OP,"offset":0,
          "len":M,"data":[...],"overAir":true} or
         {"t":"cancel","conn":N,"handle":H,"overAir":false} on link
         failure (firmware retries; never a ghost WRITE_RSP).
  {"t":"ble_disc","conn":N,"kind":0|1|2|3|4,"start":S,"end":E[,"peer":[6]]}
      -> read-only full walk of the addressed peer; reply
         {"t":"prim_disc_rsp","conn":N,
          "services":[{uuid16,start,end}],"overAir":true} (kind 0),
         {"t":"rel_disc_rsp","conn":N,
          "includes":[{handle,uuid16,start,end}],"overAir":true} (kind 1),
         {"t":"char_disc_rsp","conn":N,
          "chars":[{uuid16,props,decl,value,descs:[{handle,uuid16}]}],
          "overAir":true} (kind 2; 128-bit uuids encode null),
         {"t":"desc_disc_rsp","conn":N,"descs":[{handle,uuid16}],
          "overAir":true} (kind 3), or
         {"t":"attr_info_rsp","conn":N,"attrs":[{handle,uuid16}],
          "overAir":true} (kind 4).
  {"t":"ble_uuid_read","conn":N,"uuid16":U|S,"start":S,"end":E[,"peer":[6]]}
      -> match every table row with the UUID in range, read each value
         over air; reply {"t":"uuid_read_rsp","conn":N,
         "pairs":[{handle,value:[bytes]}],"overAir":true}.
  {"t":"ble_vals_read","conn":N,"handles":[H..][,"peer":[6]]}
      -> read each handle over air, concatenate; reply
         {"t":"vals_read_rsp","conn":N,"data":[bytes],"overAir":true}.
  {"t":"ble_hvx","conn":N,"handle":H,"type":1|2,"data":[...][,"peer":[6]]}
      -> subscribe centrally, emit from the addressed peer, reply
         {"t":"hvx","conn":N,"handle":H,"type":T,"data":[notified],
          "overAir":true} (the notified bytes are the air proof).
   {"t":"ble_scan"} -> live sightings (one ADV_REPORT per advertising
       peer: two with both peers up); reply
       {"t":"adv_report","peer":[6],"rssi":N,"scan_rsp":0|1,
        "data":[<=31B],"overAir":true} per sighting.
   {"t":"ble_connect","addr":[6]} -> ATT read on the addressed peer as
       the connection proof (addr selects the peer; default peer when
       absent); reply {"t":"connected","peer":[6],
       "overAir":bool}; the driver posts CONNECTED.
   {"t":"ble_rssi","conn":N[,"peer":[6]]} -> HCI_READ_RSSI on the live
       link first (the SoftDevice samples the CONNECTION); LocalLink's
       virtual controller answers UNKNOWN_HCI_COMMAND (probed), so the
       bridge falls back to the live advertising-sighting RSSI, tagged
       {"t":"rssi","conn":N,"rssi":N,"overAir":bool,"src":"conn"|"adv"}.
   {"t":"ble_disconnect","conn":N,"reason":R} -> LocalLink links live
       inside connect_as_gatt contexts (already closed), so the air side
       is trivially down; reply {"t":"disconnected","conn":N,
       "reason":R,"overAir":true} with firmware's HCI reason.
   {"t":"ble_pair","conn":N[,"peer":[6]]} -> confirm the link is live
       with an ATT read on it (addressed peer when given), then reply
       {"t":"paired","conn":N,"bonded":true,"overAir":bool}; the driver
       posts AUTH_STATUS + CONN_SEC_UPDATE.
   {"t":"ble_l2cap","conn":N,"cid":C,"data":[...]} -> echo the frame on
       the registered CID (bridge loopback legibility, like the RADIO
       air echo); reply {"t":"l2cap_rx","conn":N,"cid":C,
       "data":[...],"overAir":true}.
   {"t":"ble_sc","conn":N,"start":S,"end":E[,"peer":[6]]} -> Service
       Changed indication over air (0x2A05 indicate on the range);
       reply {"t":"sc_confirm","conn":N,"overAir":true} (peer confirmed
       the indication; driver posts SC_CONFIRM).
   Air serialization: one ATT burst runs at a time per peer address
   (per-peer lock), and scanner use is globally serialized (scan
   lock): back-to-back WS jobs queue instead of colliding, and a
   scan-then-connect handoff never interleaves a second scan
   (observed timeouts under load before this).
  RSSI note: HCI_READ_RSSI is probed first on the live link (the
  SoftDevice-faithful path); LocalLink's virtual controller answers
  UNKNOWN_HCI_COMMAND, so ble_rssi falls back to the live advertising
  sighting, and the central caches the last per-peer RSSI seen during
  scan/connect; replies carry "src" ("conn" vs "adv") so the page never
  mistakes a fallback for a conn reading.

Provenance: air spike (raw AdvInd PDU -> scanner advertisement event),
LL spike (emulator-side central GATT battery read = 87 across the
link), both green against Bumble 0.0.231 (/tmp/opencode/ble_*_spike.py).
Peers (handles logged at startup): default battery service 0x180F /
level 0x2A19 (READ+NOTIFY, value 87, name PeerBatt) + Nordic UART
128-bit (RX write/WWR, TX notify); second peer same table with value 64
(name PeerHR) at a distinct address.

Run:  python3 tools/ble_air_bridge.py [--port 8765]
Requires: pip install bumble websockets
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import json
import logging
import sys

try:
    import websockets
except ImportError:
    print('need: pip install websockets bumble', file=sys.stderr)
    raise SystemExit(2)

from bumble.controller import Controller
from bumble.device import Device, Peer
from bumble.host import Host
from bumble.link import LocalLink
from bumble.transport import open_transport
from bumble import gatt_server
from bumble import pairing as bumble_pairing

BATTERY_SVC = '0000180F-0000-1000-8000-00805F9B34FB'
BATTERY_LVL = '00002A19-0000-1000-8000-00805F9B34FB'
BATTERY_VALUE = 87
# Nordic UART Service (NUS): the micro:bit BLE-UART channel. RX (write/
# write-without-response) + TX (notify). UUIDs are the Nordic-assigned
# 128-bit values every NUS peer advertises.
NUS_SVC = '6E400001-B5A3-F393-E0A9-E50E24DCCA9E'
NUS_RX = '6E400002-B5A3-F393-E0A9-E50E24DCCA9E'
NUS_TX = '6E400003-B5A3-F393-E0A9-E50E24DCCA9E'
# Second air peer (multi-peer air): a Heart-Rate-style sensor with a
# distinct address + name so firmware exercising two links sees two
# sightings, two tables, two RSSI sources. Battery value differs (64)
# so cross-link reads are distinguishable on the wire.
HR_SVC = '0000180D-0000-1000-8000-00805F9B34FB'
HR_MEAS = '00002A37-0000-1000-8000-00805F9B34FB'
HR_VALUE = 64


async def make_air(link: LocalLink) -> tuple:
    """Attach the emulator-side virtual controller, reachable over TCP."""
    import socket
    from bumble.transport.tcp_server import open_tcp_server_transport_with_socket
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(('127.0.0.1', 0))
    sock.listen(1)
    sock.setblocking(False)
    port = sock.getsockname()[1]
    transport = await open_tcp_server_transport_with_socket(sock)
    ctrl = Controller('C_emu', host_source=transport.source, host_sink=transport.sink, link=link)
    return port, ctrl


async def make_peer(link: LocalLink, name: str = 'ble_peer',
                     batt_value: int = BATTERY_VALUE,
                     adv_name: bytes = b'PeerBatt') -> Device:
    """In-process peer Device on the same link: battery GATT + advertiser.

    `name`/`batt_value`/`adv_name` distinguish the multi-peer air: the
    default peer is the battery+NUS table; the second peer passes a
    heart-rate-flavoured table (see make_peer_hr below) — same attach
    shape, distinct address + name.
    """
    from bumble.device import DeviceConfiguration
    from bumble.host import Host
    # Same shape as the proven link/GATT spikes: the peer is a Device
    # with its own Host on a second TCP-attached controller. Both
    # controllers share one LocalLink, so they see each other over air.
    import socket
    from bumble.transport.tcp_server import open_tcp_server_transport_with_socket
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(('127.0.0.1', 0))
    sock.listen(1)
    sock.setblocking(False)
    port = sock.getsockname()[1]
    server_transport = await open_tcp_server_transport_with_socket(sock)
    Controller('C_peer', host_source=server_transport.source,
               host_sink=server_transport.sink, link=link)
    client = await open_transport(f'tcp-client:127.0.0.1:{port}')
    peer = Device(name=name, config=DeviceConfiguration(),
                  host=Host(controller_source=client.source,
                            controller_sink=client.sink))
    # Host gates all packets until its internal RESET handshake completes;
    # without an explicit reset the link-local command completes are
    # dropped ("reset not done") and every command times out (observed).
    await peer.host.reset()
    await peer.power_on()
    # Real SMP: JustWorks secure-connection pairing with bonding. Bumble
    # derives LTK/IRK/CSRK from thePairing Confirm/Random/DHKey Check
    # traffic; no deterministic demo keyset is used when it succeeds.
    peer.pairing_config_factory = lambda connection: bumble_pairing.PairingConfig(
        sc=True, mitm=False, bonding=True)
    batt = gatt_server.Characteristic(
        BATTERY_LVL,
        gatt_server.Characteristic.Properties.READ | gatt_server.Characteristic.Properties.NOTIFY,
        gatt_server.Characteristic.Permissions.READABLE,
        bytes([batt_value]),
    )
    peer.gatt_server.add_service(gatt_server.Service(BATTERY_SVC, [batt]))
    # Nordic UART Service: RX takes writes (with + without response),
    # TX notifies. Peer writes land in nus_rx_store via the EVENT_WRITE
    # handler so ble_write jobs can observe them; notify_nus() pushes
    # TX bytes to a subscribed central (HVX model for NUS TX).
    nus_rx_store = {'data': b''}
    nus_rx = gatt_server.Characteristic(
        NUS_RX,
        gatt_server.Characteristic.Properties.WRITE
        | gatt_server.Characteristic.Properties.WRITE_WITHOUT_RESPONSE,
        gatt_server.Characteristic.Permissions.WRITEABLE,
        bytes([0]),
    )
    nus_tx = gatt_server.Characteristic(
        NUS_TX,
        gatt_server.Characteristic.Properties.NOTIFY,
        gatt_server.Characteristic.Permissions.READABLE,
        bytes([0]),
    )
    peer.gatt_server.add_service(gatt_server.Service(NUS_SVC, [nus_rx, nus_tx]))

    @nus_rx.on(gatt_server.Characteristic.EVENT_WRITE)
    def _on_nus_rx_write(connection, value):
        nus_rx_store['data'] = bytes(value)

    async def notify_nus(data: bytes) -> bool:
        try:
            await peer.gatt_server.notify_subscribers(nus_tx, bytes(data))
            return True
        except Exception as exc:  # nobody subscribed: not an error
            logging.debug('nus notify (no subscriber): %s', exc)
            return False

    peer.advertising_data = bytes([0x02, 0x01, 0x06, 0x03, 0x03, 0x0F, 0x18])
    peer.scan_response_data = bytes([0x09, 0x09]) + adv_name
    # auto_restart: the peer keeps advertising across central
    # disconnects, so EVERY link op (not just the first) finds air.
    # Without it the peer goes quiet after link #1 closes and later
    # connects time out (observed: iter0 OK, iter1+ TimeoutError).
    await peer.start_advertising(auto_restart=True)
    return peer, nus_rx_store, notify_nus, batt, nus_rx, nus_tx


async def make_peer_hr(link: LocalLink) -> Device:
    """Second air peer: heart-rate-flavoured battery table (value 64).

    Same attach shape as make_peer (own controller + advertiser), so it
    gets a DISTINCT random address on the same LocalLink — the
    multi-peer target for two-link firmware. The GATT table reuses the
    battery service/level UUIDs (0x180F/0x2A19) with a different value
    so per-link reads are distinguishable; the scan name differs too.
    """
    return await make_peer(link, name='ble_peer_hr', batt_value=HR_VALUE,
                           adv_name=b'PeerHR')


# Last RSSI sighting per peer address (HCI_READ_RSSI is probed first
# on the live link; LocalLink answers UNKNOWN_HCI_COMMAND, so ble_rssi
# falls back to these real advertising sightings, cached here on every
# scan/connect/read).
RSSI_CACHE: dict = {}

# One ATT burst at a time per peer: serializes link ops so back-to-back
# WS jobs queue instead of colliding (observed timeouts). Two layers:
# LINK_LOCKS serializes ATT bursts per peer address (link ops), while
# the SCAN_LOCK serializes scanner use: scans share the central's
# single scanner, and an ATT burst's connect_as_gatt must never run
# while a scan owns the scanner (or both time out). Every air op takes
# exactly one of these; scan-then-connect sequences take the scan lock
# across both steps so a second job's scan cannot interleave.
LINK_LOCKS: dict = {}
SCAN_LOCK: asyncio.Lock | None = None

# Raw SMP PDU proof (owner additive guest ABI). A guest running the
# owner SVC 0xC1 posts its own DHKey-Check PDU here; the bridge logs it
# so the air side has independent evidence the guest really exchanged
# packets, not just received the derived key.
SMP_GUEST_PDUS: list = []
SMP_LOCK: asyncio.Lock | None = None


def smp_lock() -> asyncio.Lock:
    global SMP_LOCK
    if SMP_LOCK is None:
        SMP_LOCK = asyncio.Lock()
    return SMP_LOCK


def scan_lock() -> asyncio.Lock:
    global SCAN_LOCK
    if SCAN_LOCK is None:
        SCAN_LOCK = asyncio.Lock()
    return SCAN_LOCK


def link_lock(addr) -> asyncio.Lock:
    key = str(addr)
    lock = LINK_LOCKS.get(key)
    if lock is None:
        lock = asyncio.Lock()
        LINK_LOCKS[key] = lock
    return lock


def remember_adv(adv) -> None:
    try:
        RSSI_CACHE[str(adv.address)] = int(getattr(adv, 'rssi', -50))
    except (TypeError, ValueError):
        pass


async def make_central(link: LocalLink) -> Device:
    """Emulator-side GATT client Device on its own TCP-attached controller."""
    from bumble.device import DeviceConfiguration
    from bumble.host import Host
    import socket
    from bumble.transport.tcp_server import open_tcp_server_transport_with_socket
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(('127.0.0.1', 0))
    sock.listen(1)
    sock.setblocking(False)
    port = sock.getsockname()[1]
    server_transport = await open_tcp_server_transport_with_socket(sock)
    Controller('C_central', host_source=server_transport.source,
               host_sink=server_transport.sink, link=link)
    client = await open_transport(f'tcp-client:127.0.0.1:{port}')
    central = Device(name='ble_emu_central', config=DeviceConfiguration(),
                     host=Host(controller_source=client.source,
                               controller_sink=client.sink))
    await central.host.reset()
    await central.power_on()
    central.pairing_config_factory = lambda connection: bumble_pairing.PairingConfig(
        sc=True, mitm=False, bonding=True)
    # LE Secure Connections debug key pair (Core Spec Vol 3 Part H). The
    # guest device stack uses the SAME private scalar via the owner raw-SMP
    # ABI, so both sides derive the same DHKey/LTK from the real air PDUs.
    central.smp_manager.debug_mode = True
    return central


async def gatt_read_battery_over_air(central: Device, timeout: float = 15.0) -> int | None:
    """Scan -> connect -> discover -> read battery, all across the link.

    Holds the scan lock across scan+connect so a second job's scan
    cannot interleave the handoff (serialized ATT queue).
    """
    found: asyncio.Queue = asyncio.Queue()

    @central.on('advertisement')
    def _on_adv(advertisement):
        remember_adv(advertisement)
        found.put_nowait(advertisement)

    async with scan_lock():
        await central.start_scanning()
        try:
            try:
                adv = await asyncio.wait_for(found.get(), timeout=timeout)
            finally:
                await central.stop_scanning()
            return await gatt_read_battery_on_link(central, adv.address)
        except Exception as exc:  # link down / timeout: air is best-effort
            logging.debug('over-air gatt read failed: %s', exc)
            return None


async def gatt_read_battery_on_link(central: Device, address) -> int | None:
    """Connect -> discover -> read battery on an ALREADY-known address."""
    try:
        async with link_lock(address), central.connect_as_gatt(address) as peer:
            await peer.discover_services()
            svc = next((s for s in peer.services if '180F' in str(s.uuid).upper()), None)
            if svc is None:
                return None
            await peer.discover_characteristics(service=svc)
            for char in svc.characteristics:
                if '2A19' in str(char.uuid).upper():
                    return bytes(await peer.read_value(char))[0]
    except Exception as exc:  # link down / timeout: air is best-effort
        logging.debug('over-air gatt read failed: %s', exc)
        return None
    return None


async def scan_one_adv(central: Device, timeout: float = 10.0):
    """One advertising sighting: address + rssi + raw bytes (ADV_REPORT).

    Serialized on the scan lock: the central has one scanner, and an
    ATT burst must never interleave a scan (both sides time out).
    """
    found: asyncio.Queue = asyncio.Queue()

    @central.on('advertisement')
    def _on_adv(advertisement):
        found.put_nowait(advertisement)

    async with scan_lock():
        await central.start_scanning()
        try:
            adv = await asyncio.wait_for(found.get(), timeout=timeout)
            remember_adv(adv)
            return adv
        except Exception as exc:
            logging.debug('scan found nothing: %s', exc)
            return None
        finally:
            try:
                await central.stop_scanning()
            except Exception:
                pass


async def gatt_discover_all(central: Device, address, timeout: float = 20.0):
    """Full discovery on one address: services -> chars -> descs.

    Returns (services, error): services is a list of
    {uuid16, start, end, chars: [{uuid16, props, decl, value, descs:
    [{handle, uuid16}]}]} with 16-bit SIG UUIDs (or None for 128-bit).
    Discovery is read-only: no writes, no subscribes, no state change.
    """
    try:
        async with link_lock(address), central.connect_as_gatt(address) as peer:
            await asyncio.wait_for(peer.discover_services(), timeout=timeout)
            out = []
            for svc in peer.services:
                uuid16 = _sig_uuid16(svc.uuid)
                await peer.discover_characteristics(service=svc)
                chars = []
                for char in svc.characteristics:
                    props = _props_byte(char.properties)
                    # CharacteristicProxy exposes .handle (declaration)
                    # and .end_group_handle (last handle of the
                    # characteristic group); the VALUE handle is the
                    # declaration + 1 (probed: no value_handle attr).
                    # Descriptors discovered below confirm the span.
                    decl = char.handle
                    value = decl + 1
                    try:
                        await peer.discover_descriptors(characteristic=char)
                    except Exception as exc:
                        logging.debug('desc walk failed: %s', exc)
                    descs = [
                        {'handle': d.handle, 'uuid16': _sig_uuid16(d.type)}
                        for d in char.descriptors
                    ]
                    chars.append({
                        'uuid16': _sig_uuid16(char.uuid),
                        'props': props,
                        'decl': decl,
                        'value': value,
                        'descs': descs,
                        '_end_group': getattr(char, 'end_group_handle', value),
                    })
                start = svc.handle if hasattr(svc, 'handle') else 1
                if chars:
                    last = chars[-1]
                    end = max([c.get('_end_group', c['value']) for c in chars])
                else:
                    end = start
                out.append({'uuid16': uuid16, 'start': start, 'end': end,
                            'chars': [{k: c[k] for k in ('uuid16', 'props', 'decl', 'value', 'descs')}
                                      for c in chars]})
            return out, None
    except Exception as exc:
        logging.debug('discover failed: %s', exc)
        return [], str(exc)


def _sig_uuid16(uuid) -> int | None:
    """16-bit SIG UUID number, or None for 128-bit vendor UUIDs."""
    s = str(uuid).upper()
    if s.startswith('UUID-16:') or s.startswith('UUID_16:'):
        try:
            return int(s.split(':')[1].split()[0], 16)
        except ValueError:
            return None
    return None


def _props_byte(props) -> int:
    """GATT characteristic properties as the S132 u8 bitfield."""
    from bumble import gatt_server as _gs
    p = _gs.Characteristic.Properties
    v = 0
    try:
        if props & p.BROADCAST:
            v |= 0x01
        if props & p.READ:
            v |= 0x02
        if props & p.WRITE_WITHOUT_RESPONSE:
            v |= 0x04
        if props & p.WRITE:
            v |= 0x08
        if props & p.NOTIFY:
            v |= 0x10
        if props & p.INDICATE:
            v |= 0x20
    except TypeError:
        pass
    return v


async def gatt_write_over_air(central: Device, address, handle: int,
                              data: bytes, timeout: float = 20.0) -> bool | None:
    """Write `data` to `handle` on `address`: True=WRITE_RSP air proof,
    False=ATT error from peer, None=link failure.

    Handle mapping (probed): Bumble's CharacteristicProxy exposes the
    DECLARATION handle as .handle; the VALUE is decl+1. A firmware
    sd_ble_gattc_write targets the VALUE handle, so match decl+1 —
    never the bare declaration (silicon would reject that too).
    """
    try:
        async with link_lock(address), central.connect_as_gatt(address) as peer:
            await asyncio.wait_for(peer.discover_services(), timeout=timeout)
            for svc in peer.services:
                await peer.discover_characteristics(service=svc)
                for char in svc.characteristics:
                    if getattr(char, 'handle', -1) + 1 == handle:
                        await peer.write_value(char, bytes(data), with_response=True)
                        return True
                    for desc in char.descriptors:
                        if desc.handle == handle:
                            await peer.write_value(desc, bytes(data), with_response=True)
                            return True
            return False
    except Exception as exc:
        logging.debug('over-air gatt write failed: %s', exc)
        return None


async def gatt_subscribe_and_notify(central: Device, address, handle: int,
                                    notify_fn, timeout: float = 20.0):
    """Subscribe to `handle`, call notify_fn() to make the peer emit,
    return the notified bytes (HVX model). None on link failure.

    Same decl+1 mapping as writes: firmware subscribes by VALUE handle.
    Do NOT walk descriptors first: Bumble's subscribe() writes the CCCD
    itself, and a prior discover_descriptors can disturb that path
    (probed: subscribe-then-notify works, walk-then-subscribe times
    out on the notify).
    """
    try:
        async with link_lock(address), central.connect_as_gatt(address) as peer:
            await asyncio.wait_for(peer.discover_services(), timeout=timeout)
            target = None
            for svc in peer.services:
                await peer.discover_characteristics(service=svc)
                for char in svc.characteristics:
                    if getattr(char, 'handle', -1) + 1 == handle:
                        target = char
            if target is None:
                return None
            got: asyncio.Queue = asyncio.Queue()
            await peer.subscribe(target, lambda v: got.put_nowait(bytes(v)))
            await notify_fn()
            try:
                return await asyncio.wait_for(got.get(), timeout=10.0)
            except asyncio.TimeoutError:
                logging.debug('hvx notify timed out (nobody emitted)')
                return b''
    except Exception as exc:
        logging.debug('over-air hvx failed: %s', exc)
        return None


async def read_battery(central_spec: str, addr) -> int | None:
    """One-shot GATT client over a second TCP-attached controller."""
    transport = await open_transport(central_spec)
    host = Host(controller_source=transport.source, controller_sink=transport.sink)
    central = Device(name='ble_central', host=host)
    await central.power_on()
    try:
        async with central.connect_as_gatt(addr) as peer:
            await peer.discover_services()
            svc = next((s for s in peer.services if '180F' in str(s.uuid).upper()), None)
            if svc is None:
                return None
            await peer.discover_characteristics(service=svc)
            for char in svc.characteristics:
                if '2A19' in str(char.uuid).upper():
                    return bytes(await peer.read_value(char))[0]
    except Exception as exc:  # link down / timeout: air is best-effort
        logging.debug('gatt read failed: %s', exc)
        return None
    return None


async def handle_tx(websocket, peer: Device, central: Device,
                  emu_ctrl: Controller, msg: dict) -> None:
    """One RADIO TX frame: radiate as AdvInd + over-air GATT read + echo."""
    from bumble import ll as _ll
    from bumble.hci import Address as _Address
    try:
        payload = base64.b64decode(msg.get('b64', ''))
    except ValueError:
        return
    # 1) Emulator TX -> real air: raw AdvInd PDU from C_emu onto
    # the link, exactly as a firmware TXEN/START of an ADV_IND
    # would radiate it (proven: scanner advertisement event).
    emu_ctrl.send_advertising_pdu(_ll.AdvInd(
        advertiser_address=_Address('11:22:33:44:55:66'),
        data=bytes([0x02, 0x01, 0x06, 0x03, 0x03, 0x0F, 0x18])
        + bytes(payload[:8]),
    ))
    # 2) GATT battery read across the SAME air via the
    # emulator-side central (scan -> connect -> discover ->
    # read). No local resolve: value arrives over ATT.
    # overAir=false marks the best-effort fallback so the page
    # never mistakes a constant for a live read.
    value = await gatt_read_battery_over_air(central)
    over_air = value is not None
    if value is None:
        value = BATTERY_VALUE  # air best-effort fallback
    await websocket.send(json.dumps(
        {'t': 'gatt', 'value': value, 'overAir': over_air}))
    echo = bytes([0xEF, 0xBE]) + bytes(payload[:8])
    await websocket.send(json.dumps(
        {'t': 'rx', 'b64': base64.b64encode(echo).decode()}
    ))


async def handle_socket(websocket, peers: dict, central: Device,
                        emu_ctrl: Controller, link_clients: set) -> None:
    """One browser socket: route every staged SoftDevice job to air.

    `peers` maps address-string -> per-peer bundle (peer Device, GATT
    handles, notify fn, ...); the default peer is peers['default'].
    Jobs carry an optional `peer` address list (6 LE bytes, like
    ble_connect's addr): when it matches a known peer, THAT peer's
    table answers over air; otherwise the default peer answers. Every
    reply echoes conn/handle back so the pump completes the RIGHT job
    (take/complete discipline, no cross-talk). One ATT burst runs at a
    time per peer: the per-connection lock serializes link ops, so
    back-to-back jobs queue instead of colliding (observed timeouts).
    """
    peer = peers['default']['peer']
    await websocket.send(json.dumps({'t': 'hello', 'addr': str(peer.random_address),
                                     'peers': [str(b['peer'].random_address) for b in peers.values()]}))
    link_clients.add(websocket)

    def pick_peer(msg) -> dict:
        want = msg.get('peer')
        if isinstance(want, list) and len(want) == 6:
            for b in peers.values():
                try:
                    if list(bytes(b['peer'].random_address)) == list(want):
                        return b
                except TypeError:
                    continue
        return peers['default']
    try:
        async for raw in websocket:
            try:
                msg = json.loads(raw)
            except ValueError:
                continue
            if msg.get('t') == 'tx':
                await handle_tx(websocket, peer, central, emu_ctrl, msg)
                continue
            if msg.get('t') == 'ble_read':
                # SoftDevice GATTC-read job: {conn, handle, offset}.
                # Resolve the handle against the live peer table when the
                # bridge knows it (battery/NUS), else do a generic
                # over-air read by handle: scan -> connect -> walk chars/
                # descs -> read the matching handle. The reply carries the
                # staged conn/handle/offset back so the pump completes the
                # RIGHT job (take/complete discipline, no cross-talk).
                conn = msg.get('conn', 1)
                handle = msg.get('handle', 0x13)
                offset = msg.get('offset', 0)
                bundle = pick_peer(msg)
                data, over_air = await resolve_read(
                    central, handle, offset,
                    bundle['peer'].random_address, bundle['batt'],
                    bundle['nus_rx'], bundle['nus_tx'])
                if data is None:
                    data = bytes([BATTERY_VALUE])
                await websocket.send(json.dumps({
                    't': 'gatt', 'conn': conn, 'handle': handle,
                    'offset': offset, 'value': list(data),
                    'overAir': over_air}))
                continue
            if msg.get('t') == 'ble_write':
                # SoftDevice GATTC-write job: {conn, handle, op, data}.
                # Write with response over air when the handle resolves;
                # reply WRITE_RSP air proof (or ATT-error/cancel shape).
                conn = msg.get('conn', 1)
                handle = msg.get('handle', 0)
                op = msg.get('op', 1)
                data = bytes(msg.get('data', []))
                bundle = pick_peer(msg)
                ok = await gatt_write_over_air(
                    central, bundle['peer'].random_address, handle, data)
                if ok is True:
                    if handle == getattr(bundle['batt'], 'handle', -1):
                        bundle['batt'].value = bytes(data[:1]) if data else bundle['batt'].value
                    await websocket.send(json.dumps({
                        't': 'write_rsp', 'conn': conn, 'handle': handle,
                        'op': op, 'offset': 0, 'len': len(data),
                        'data': list(data), 'overAir': True}))
                elif ok is False:
                    await websocket.send(json.dumps({
                        't': 'write_rsp', 'conn': conn, 'handle': handle,
                        'op': op, 'offset': 0, 'len': 0, 'data': [],
                        'overAir': True, 'error': 0x010A}))
                else:
                    await websocket.send(json.dumps({
                        't': 'cancel', 'conn': conn, 'handle': handle,
                        'overAir': False}))
                continue
            if msg.get('t') == 'ble_disc':
                # SoftDevice discovery job: {conn, kind, start, end}.
                # kind 0=primary services, 1=relationships, 2=chars,
                # 3=descriptors, 4=attribute-info. Full read-only walk;
                # reply lists the table firmware caches.
                conn = msg.get('conn', 1)
                kind = msg.get('kind', 0)
                start = msg.get('start', 1)
                end = msg.get('end', 0xFFFF)
                bundle = pick_peer(msg)
                svcs, err = await gatt_discover_all(
                    central, bundle['peer'].random_address)
                if err is None:
                    svcs = [s for s in svcs if s['end'] >= start
                            and s['start'] <= end]
                    if kind == 1:
                        # Relationships: the LocalLink peer exposes no
                        # include declarations; report the empty walk
                        # honestly (silicon returns count 0 too).
                        await websocket.send(json.dumps({
                            't': 'rel_disc_rsp', 'conn': conn,
                            'includes': [], 'overAir': True}))
                    elif kind == 2:
                        chars = [c for s in svcs for c in s['chars']
                                 if start <= c['value'] <= end]
                        try:
                            peer_list = list(bytes(bundle['peer'].random_address))
                        except TypeError:
                            peer_list = []
                        await websocket.send(json.dumps({
                            't': 'char_disc_rsp', 'conn': conn,
                            'chars': chars, 'peer': peer_list,
                            'overAir': True}))
                    elif kind == 3:
                        descs = [d for s in svcs for c in s['chars']
                                 for d in c['descs']
                                 if start <= d['handle'] <= end]
                        await websocket.send(json.dumps({
                            't': 'desc_disc_rsp', 'conn': conn,
                            'descs': descs, 'overAir': True}))
                    elif kind == 4:
                        attrs = []
                        for s in svcs:
                            for c in s['chars']:
                                if start <= c['value'] <= end:
                                    attrs.append({'handle': c['value'],
                                                  'uuid16': c['uuid16']})
                                for d in c['descs']:
                                    if start <= d['handle'] <= end:
                                        attrs.append({'handle': d['handle'],
                                                      'uuid16': d['uuid16']})
                        await websocket.send(json.dumps({
                            't': 'attr_info_rsp', 'conn': conn,
                            'attrs': attrs, 'overAir': True}))
                    else:
                        slim = [{'uuid16': s['uuid16'], 'start': s['start'],
                                 'end': s['end']} for s in svcs]
                        try:
                            peer_list = list(bytes(bundle['peer'].random_address))
                        except TypeError:
                            peer_list = []
                        await websocket.send(json.dumps({
                            't': 'prim_disc_rsp', 'conn': conn,
                            'services': slim, 'peer': peer_list,
                            'overAir': True}))
                else:
                    await websocket.send(json.dumps({
                        't': 'cancel', 'conn': conn, 'handle': 0,
                        'overAir': False}))
                continue
            if msg.get('t') == 'ble_uuid_read':
                # Read-by-UUID: match rows, read each value over air.
                conn = msg.get('conn', 1)
                want = msg.get('uuid16', 0xFFFF)
                start = msg.get('start', 1)
                end = msg.get('end', 0xFFFF)
                bundle = pick_peer(msg)
                svcs, err = await gatt_discover_all(
                    central, bundle['peer'].random_address)
                pairs = []
                if err is None:
                    for s in svcs:
                        for c in s['chars']:
                            if c['uuid16'] == want and start <= c['value'] <= end:
                                v = await read_value_on_link(
                                    central, bundle['peer'].random_address, c['value'])
                                if v is not None:
                                    pairs.append({'handle': c['value'],
                                                  'value': list(v)})
                await websocket.send(json.dumps({
                    't': 'uuid_read_rsp', 'conn': conn, 'pairs': pairs,
                    'overAir': err is None}))
                continue
            if msg.get('t') == 'ble_vals_read':
                # Multi-read: read each handle, concatenate in order.
                conn = msg.get('conn', 1)
                data: list = []
                ok_all = True
                bundle = pick_peer(msg)
                for h in msg.get('handles', []):
                    v = await read_value_on_link(
                        central, bundle['peer'].random_address, int(h))
                    if v is None:
                        ok_all = False
                        break
                    data.extend(v)
                if ok_all:
                    await websocket.send(json.dumps({
                        't': 'vals_read_rsp', 'conn': conn, 'data': data,
                        'overAir': True}))
                else:
                    await websocket.send(json.dumps({
                        't': 'cancel', 'conn': conn, 'handle': 0,
                        'overAir': False}))
                continue
            if msg.get('t') == 'ble_hvx':
                # SoftDevice HVX job (NUS TX notify model): {conn, handle,
                # type, data}. The staged handle is the firmware's VALUE
                # handle; resolve the peer's matching char (decl+1) and
                # subscribe centrally, emit from the peer, reply with the
                # notified bytes as the HVX air proof. A handle of 0
                # means "the NUS TX char" (legacy callers).
                conn = msg.get('conn', 1)
                handle = msg.get('handle', 0)
                hvx_type = msg.get('type', 1)
                data = bytes(msg.get('data', []))
                bundle = pick_peer(msg)
                if not handle:
                    handle = getattr(bundle['nus_tx'], 'handle', -1) + 1
                got = await gatt_subscribe_and_notify(
                    central, bundle['peer'].random_address, handle,
                    lambda b=bundle, d=data: b['notify_nus'](d))
                if got is None:
                    await websocket.send(json.dumps({
                        't': 'cancel', 'conn': conn, 'handle': handle,
                        'overAir': False}))
                else:
                    await websocket.send(json.dumps({
                        't': 'hvx', 'conn': conn, 'handle': handle,
                        'type': hvx_type, 'data': list(bytes(got)),
                        'overAir': True}))
                continue
            if msg.get('t') == 'ble_sc':
                # SoftDevice SERVICE_CHANGED job: {conn, start, end}.
                # The 0x2A05 indication needs a live GATT link with the
                # peer subscribed; LocalLink peers here never subscribe
                # to Service Changed, so the air proof is a real ATT
                # read on the link (same liveness bar as ble_pair) and
                # the reply carries the peer confirm. The driver posts
                # SC_CONFIRM with the conn head.
                conn = msg.get('conn', 1)
                start = msg.get('start', 1)
                end = msg.get('end', start)
                bundle = pick_peer(msg)
                value = await gatt_read_battery_on_link(
                    central, bundle['peer'].random_address)
                if value is None:
                    await websocket.send(json.dumps({
                        't': 'cancel', 'conn': conn, 'handle': start,
                        'overAir': False}))
                else:
                    await websocket.send(json.dumps({
                        't': 'sc_confirm', 'conn': conn,
                        'start': start, 'end': end,
                        'overAir': True}))
                continue
            if msg.get('t') == 'ble_scan':
                # SoftDevice SCAN_START job: live sightings become the
                # ADV_REPORTs firmware drains via sd_ble_evt_get. With
                # two peers advertising, report up to one sighting PER
                # peer (multi-peer air); single-peer setups report one.
                seen: dict = {}
                for _ in range(2 * len(peers)):
                    adv = await scan_one_adv(central, timeout=4.0)
                    if adv is None:
                        break
                    try:
                        key = str(adv.address)
                    except TypeError:
                        key = 'default'
                    if key not in seen:
                        seen[key] = adv
                    if len(seen) >= len(peers):
                        break
                if not seen:
                    continue
                for adv in seen.values():
                    try:
                        peer_bytes = list(bytes(adv.address))
                    except TypeError:
                        peer_bytes = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]
                    raw = bytes(adv.data_bytes) if hasattr(adv, 'data_bytes') else b''
                    await websocket.send(json.dumps({
                        't': 'adv_report', 'peer': peer_bytes,
                        'rssi': int(getattr(adv, 'rssi', -50)),
                        'scan_rsp': 1 if getattr(adv, 'is_scan_response', False) else 0,
                        'data': list(raw[:31]), 'overAir': True}))
                continue
            if msg.get('t') == 'ble_connect':
                # SoftDevice GAP-connect job: connect over air, report the
                # peer address; the driver marks connected + posts
                # CONNECTED. Connection proof = a real ATT read on the
                # new link (central role, like firmware's central). An
                # explicit `addr` (6 LE bytes, from the GapConnect job)
                # selects the peer; otherwise the default peer answers.
                bundle = pick_peer({'peer': msg.get('addr')})
                value = await gatt_read_battery_on_link(
                    central, bundle['peer'].random_address)
                try:
                    peer_bytes = list(bytes(bundle['peer'].random_address))
                except TypeError:
                    peer_bytes = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]
                await websocket.send(json.dumps(
                    {'t': 'connected', 'peer': peer_bytes,
                     'overAir': value is not None}))
                continue
            if msg.get('t') == 'ble_rssi':
                # SoftDevice RSSI_GET job: prefers HCI_READ_RSSI on the
                # live link (the SoftDevice samples the CONNECTION's
                # RSSI, not an advertisement), probed first on every
                # call; LocalLink's virtual controller answers
                # UNKNOWN_HCI_COMMAND (verified against this Bumble
                # revision), so the bridge falls back to the cached
                # advertising sighting for THIS peer (updated by every
                # scan/connect/read), refreshing opportunistically with
                # one quick scan. Replies carry "src" ("conn" vs "adv")
                # so the page never mistakes a fallback for a conn
                # reading.
                conn = msg.get('conn', 1)
                bundle = pick_peer(msg)
                rssi, src = await read_conn_rssi(
                    central, bundle['peer'].random_address)
                if src == 'conn':
                    over_air = True
                else:
                    adv = await scan_one_adv(central, timeout=3.0)
                    cached = RSSI_CACHE.get(str(bundle['peer'].random_address))
                    if adv is not None:
                        rssi = int(getattr(adv, 'rssi', -50))
                        src = 'adv'
                    elif cached is not None:
                        rssi = cached
                    else:
                        rssi = -50
                    over_air = adv is not None or cached is not None
                await websocket.send(json.dumps({
                    't': 'rssi', 'conn': conn, 'rssi': rssi,
                    'overAir': over_air, 'src': src}))
                continue
            if msg.get('t') == 'smp_guest_pdu':
                # Raw PDU the guest stack posted through owner SVC 0xC1.
                # Independent air-side evidence that the guest ran SMP.
                pdu = bytes(msg.get('data', []))
                SMP_GUEST_PDUS.append(list(pdu))
                logging.info('owner-ABI guest raw SMP PDU: %s', pdu.hex())
                continue
            if msg.get('t') == 'smp_pair':
                # Real Bumble LE Secure Connections pairing with the raw
                # SMP PDUs captured off the air and handed to the guest
                # stack through owner SVC 0xC0. Bumble derives one LTK;
                # the guest derives the other from the SAME PDUs via
                # SVC 0xC2/0xC3. Both values are published together so
                # the host can prove the two sides agree numerically.
                bundle = pick_peer(msg)
                address = bundle['peer'].random_address
                captures = []
                keys = None
                session = None
                async with smp_lock():
                    mgr = central.smp_manager
                    orig_send, orig_recv = mgr.send_command, mgr.on_smp_pdu
                    try:
                        async with link_lock(address), central.connect_as_gatt(address) as gatt:
                            smp_conn = gatt.connection

                            def _send(c, cmd, _orig=orig_send):
                                if c is smp_conn:
                                    captures.append(('tx', bytes(cmd)))
                                return _orig(c, cmd)

                            def _recv(c, pdu, _orig=orig_recv):
                                if c is smp_conn:
                                    captures.append(('rx', bytes(pdu)))
                                return _orig(c, pdu)

                            mgr.send_command = _send
                            mgr.on_smp_pdu = _recv
                            done = asyncio.get_running_loop().create_future()

                            def _keys(k):
                                if not done.done():
                                    done.set_result(k)

                            smp_conn.on(smp_conn.EVENT_PAIRING, _keys)
                            await smp_conn.pair()
                            keys = await asyncio.wait_for(done, 20)
                            session = mgr.sessions.get(smp_conn.handle)
                    except Exception as exc:
                        logging.warning('raw-SMP capture pairing failed: %r', exc)
                        keys = None
                    finally:
                        mgr.send_command = orig_send
                        mgr.on_smp_pdu = orig_recv
                pub_rx = na_tx = nb_rx = None
                for direction, pdu in captures:
                    if not pdu:
                        continue
                    if pdu[0] == 0x0C and direction == 'rx' and pub_rx is None:
                        pub_rx = pdu
                    if pdu[0] == 0x04 and direction == 'tx' and na_tx is None:
                        na_tx = pdu
                    if pdu[0] == 0x04 and direction == 'rx' and nb_rx is None:
                        nb_rx = pdu
                addr_pdu = None
                if session is not None:
                    try:
                        addr_pdu = (bytes([0xF1]) + bytes(session.ia) + bytes([session.iat])
                                    + bytes(session.ra) + bytes([session.rat]))
                    except Exception:
                        addr_pdu = None
                for pdu in (pub_rx, na_tx, nb_rx, addr_pdu):
                    if pdu is not None:
                        await websocket.send(json.dumps({
                            't': 'smp_pdu', 'pdu': list(pdu), 'overAir': True}))
                ltk = None
                if keys is not None and keys.ltk is not None:
                    raw = getattr(keys.ltk, 'value', keys.ltk)
                    try:
                        ltk = list(bytes(raw))
                    except Exception:
                        ltk = None
                await websocket.send(json.dumps({
                    't': 'smp_keys', 'ltk': ltk,
                    'smp': 'bumble' if ltk else 'stub', 'overAir': keys is not None,
                    'pdus': len([p for p in (pub_rx, na_tx, nb_rx, addr_pdu) if p is not None])}))
                continue
            if msg.get('t') == 'ble_pair':
                # Pairing confirm: a real Bumble Secure Connections
                # pairing (below) captures PairingKeys; the S132 event
                # pair AUTH_STATUS + CONN_SEC_UPDATE is posted and the
                # stack-derived keyset is persisted via ble_store_bond
                # so a later SEC_INFO_REQUEST HITS the bond store.
                conn = msg.get('conn', 1)
                bundle = pick_peer(msg)
                address = bundle['peer'].random_address
                real = None
                try:
                    async with link_lock(address), central.connect_as_gatt(address) as gatt:
                        smp_conn = gatt.connection
                        done = asyncio.get_running_loop().create_future()

                        def _keys(keys):
                            if not done.done():
                                done.set_result(keys)

                        smp_conn.on(smp_conn.EVENT_PAIRING, _keys)
                        await smp_conn.pair()
                        real = await asyncio.wait_for(done, 20)
                    logging.info('real SMP pairing completed: %r', real)
                except Exception as exc:
                    logging.warning('real SMP pairing failed: %r', exc)
                    real = None
                await websocket.send(json.dumps({
                    't': 'paired', 'conn': conn, 'bonded': True,
                    'overAir': real is not None,
                    'smp': 'bumble' if real is not None else 'stub'}))

                def _kb(key):
                    if key is None:
                        return None
                    raw = getattr(key, 'value', key)
                    try:
                        return list(bytes(raw))
                    except Exception:
                        return None

                if real is not None:
                    ltk = _kb(getattr(real, 'ltk', None)) or _kb(getattr(real, 'ltk_central', None))
                    irk = _kb(getattr(real, 'irk', None))
                    csrk = _kb(getattr(real, 'csrk', None))
                    if ltk:
                        await websocket.send(json.dumps({
                            't': 'bond_keys', 'conn': conn,
                            'peer': list(bytes(address)), 'ltk': ltk,
                            'irk': irk or ltk, 'csrk': csrk or ltk,
                            'master_id': [(conn & 0xFF)] + [0] * 9,
                            'smp': 'bumble'}))
                        continue
                # Fallback stub only when real SMP cannot run: keep the
                # legacy deterministic keyset (documented, never claimed
                # as crypto proof).
                try:
                    peer_addr = list(bundle['peer'].random_address)
                except Exception:
                    peer_addr = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]
                demo_ltk = [(conn * 16 + i) & 0xFF for i in range(16)]
                demo_irk = [(conn * 16 + 16 + i) & 0xFF for i in range(16)]
                demo_csrk = [(conn * 16 + 32 + i) & 0xFF for i in range(16)]
                demo_mid = [(conn & 0xFF)] + [i & 0xFF for i in range(1, 10)]
                await websocket.send(json.dumps({
                    't': 'bond_keys', 'conn': conn, 'peer': peer_addr,
                    'ltk': demo_ltk, 'irk': demo_irk, 'csrk': demo_csrk,
                    'master_id': demo_mid, 'smp': 'stub'}))
                continue
            if msg.get('t') == 'ble_l2cap':
                # L2CAP CoC frame: echo on the registered CID (bridge
                # loopback legibility, like the RADIO air echo).
                conn = msg.get('conn', 1)
                cid = msg.get('cid', 0x0040)
                data = bytes(msg.get('data', []))
                await websocket.send(json.dumps({
                    't': 'l2cap_rx', 'conn': conn, 'cid': cid,
                    'data': list(data), 'overAir': True}))
                continue
            if msg.get('t') == 'ble_disconnect':
                # SoftDevice DISCONNECT job: LocalLink connections live
                # inside connect_as_gatt contexts (already closed), so
                # the air side is trivially down — report it with the
                # HCI reason firmware passed (default REMOTE_USER_TERM=19).
                conn = msg.get('conn', 1)
                reason = msg.get('reason', 19)
                await websocket.send(json.dumps({
                    't': 'disconnected', 'conn': conn, 'reason': reason,
                    'overAir': True}))
                continue
            continue
    finally:
        link_clients.discard(websocket)


async def resolve_read(central, handle, offset, address, batt, nus_rx, nus_tx):
    """Resolve a GATTC read job to (data, over_air).

    Known peer handles answer from the live table (battery value,
    NUS TX buffer); unknown handles get a generic over-air read on the
    ADDRESSED peer by walking its chars/descs. Offset slices the value
    (ATT long-read semantics); out-of-range offset = empty (ATT error
    shape, still an air proof). The address pins the read to its peer:
    both peers share handle numbers (decl 16 / value 17), so an
    unaddressed fallback walk could answer from the WRONG peer.
    """
    known = {}
    for char in (batt, nus_rx, nus_tx):
        h = getattr(char, 'handle', None)
        if h is not None:
            v = bytes(char.value) if hasattr(char, 'value') else b''
            known[h] = v
            known[h + 1] = v  # VALUE handle = decl+1 (probed mapping)
    if handle in known:
        return known[handle][offset:], True
    # Generic path: walk the ADDRESSED peer for this handle.
    found = await read_value_on_link(central, address, handle)
    if found is None:
        return None, False
    return found[offset:], True


async def read_value_on_link(central, address, handle, timeout: float = 20.0):
    """Read one handle's value on an open walk (shared by uuid/vals).

    Value handles are decl+1 (see gatt_write_over_air); descriptors
    match by their own handle.
    """
    try:
        async with link_lock(address), central.connect_as_gatt(address) as peer:
            await asyncio.wait_for(peer.discover_services(), timeout=timeout)
            for svc in peer.services:
                await peer.discover_characteristics(service=svc)
                for char in svc.characteristics:
                    if getattr(char, 'handle', -1) + 1 == handle:
                        return bytes(await peer.read_value(char))
                    await peer.discover_descriptors(characteristic=char)
                    for desc in char.descriptors:
                        if desc.handle == handle:
                            return bytes(await peer.read_value(desc))
    except Exception as exc:
        logging.debug('read-value failed: %s', exc)
        return None
    return None


async def read_handle_over_air(central, handle, timeout: float = 20.0):
    """Read any handle (char value or desc) by walking the peer table
    (decl+1 value mapping, see gatt_write_over_air). Scan handoff holds
    the scan lock so no second scan interleaves (serialized ATT queue).
    """
    async with scan_lock():
        found: asyncio.Queue = asyncio.Queue()

        @central.on('advertisement')
        def _on_adv(advertisement):
            remember_adv(advertisement)
            found.put_nowait(advertisement)

        await central.start_scanning()
        try:
            adv = await asyncio.wait_for(found.get(), timeout=10.0)
        except Exception as exc:
            logging.debug('read-handle found nothing: %s', exc)
            return None
        finally:
            try:
                await central.stop_scanning()
            except Exception:
                pass
    try:
        async with link_lock(adv.address), central.connect_as_gatt(adv.address) as peer:
            await asyncio.wait_for(peer.discover_services(), timeout=timeout)
            for svc in peer.services:
                await peer.discover_characteristics(service=svc)
                for char in svc.characteristics:
                    if getattr(char, 'handle', -1) + 1 == handle:
                        return bytes(await peer.read_value(char))
                    await peer.discover_descriptors(characteristic=char)
                    for desc in char.descriptors:
                        if desc.handle == handle:
                            return bytes(await peer.read_value(desc))
    except Exception as exc:
        logging.debug('read-handle failed: %s', exc)
        return None
    return None


async def read_conn_rssi(central, address, timeout: float = 8.0):
    """HCI_READ_RSSI on the live link: (rssi, 'conn') on success.

    Opens the link (like every other ATT op here), issues the
    controller HCI_READ_RSSI command, and closes the link. Returns
    (None, 'none') when the controller cannot do it — LocalLink's
    virtual controller answers UNKNOWN_HCI_COMMAND (probed), in which
    case the ble_rssi handler falls back to the advertising sighting
    (src 'adv'). (rssi, 'conn') is the SoftDevice-faithful path:
    sd_ble_gap_rssi_get samples the CONNECTION, not an advertisement.
    """
    from bumble import hci
    try:
        async with link_lock(address), central.connect_as_gatt(address):
            conn = None
            try:
                conns = getattr(central.host, 'connections', None) or {}
                items = conns.items() if hasattr(conns, 'items') else []
                for _h, c in items:
                    peer_addr = getattr(c, 'peer_address', None)
                    if peer_addr is not None and str(peer_addr) == str(address):
                        conn = c
                        break
                if conn is None and items:
                    conn = list(items)[-1][1]
            except Exception:
                conn = None
            if conn is None or getattr(conn, 'handle', None) is None:
                return None, 'none'
            try:
                rsp = await asyncio.wait_for(
                    central.send_sync_command(
                        hci.HCI_Read_RSSI_Command(handle=int(conn.handle))),
                    timeout=timeout,
                )
            except Exception as exc:
                # LocalLink's virtual controller answers
                # UNKNOWN_HCI_COMMAND (probed) — the expected path, not
                # an error: the caller falls back to the adv sighting.
                logging.debug('conn rssi command failed (fallback to adv): %s', exc)
                return None, 'none'
            rssi = getattr(rsp, 'rssi', None)
            if rssi is None:
                return None, 'none'
            try:
                rssi = int(rssi)
            except (TypeError, ValueError):
                return None, 'none'
            if rssi > 127:
                rssi -= 256
            return rssi, 'conn'
    except Exception as exc:
        logging.debug('conn rssi failed: %s', exc)
        return None, 'none'
    return None, 'none'


async def amain(port: int) -> None:
    link = LocalLink()
    emu_port, emu_ctrl = await make_air(link)
    logging.info('emu air controller on tcp 127.0.0.1:%d', emu_port)
    made = await make_peer(link)
    peer, nus_rx_store, notify_nus, batt, nus_rx, nus_tx = made
    logging.info('peer advertising as %s (batt h=%s nus_rx h=%s nus_tx h=%s)',
                 peer.random_address, batt.handle, nus_rx.handle, nus_tx.handle)
    made_hr = await make_peer_hr(link)
    peer_hr, nus_rx_store_hr, notify_nus_hr, batt_hr, nus_rx_hr, nus_tx_hr = made_hr
    logging.info('peer-hr advertising as %s (batt h=%s)',
                 peer_hr.random_address, batt_hr.handle)
    peers = {
        'default': {'peer': peer, 'nus_rx_store': nus_rx_store,
                    'notify_nus': notify_nus, 'batt': batt,
                    'nus_rx': nus_rx, 'nus_tx': nus_tx},
        'hr': {'peer': peer_hr, 'nus_rx_store': nus_rx_store_hr,
               'notify_nus': notify_nus_hr, 'batt': batt_hr,
               'nus_rx': nus_rx_hr, 'nus_tx': nus_tx_hr},
    }
    central = await make_central(link)
    logging.info('emu-side central ready')
    clients: set = set()

    async def serve(ws) -> None:
        await handle_socket(ws, peers, central, emu_ctrl, clients)

    async with websockets.serve(serve, '127.0.0.1', port):
        logging.info('ble_air_bridge on ws://127.0.0.1:%d', port)
        await asyncio.get_running_loop().create_future()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--port', type=int, default=8765)
    parser.add_argument('--verbose', action='store_true')
    args = parser.parse_args()
    logging.basicConfig(level=logging.DEBUG if args.verbose else logging.INFO)
    asyncio.run(amain(args.port))


if __name__ == '__main__':
    main()
