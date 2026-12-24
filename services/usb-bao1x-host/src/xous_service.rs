//! Xous USB host service: owns the four BIO cores, runs the bus check at boot,
//! and exposes keyboard injection and mass-storage MBR read commands.

use bao1x_api::keyboard::Keyboard;
use block_device::{
    BLOCK_OP_INFO, BLOCK_OP_MOUNT, BLOCK_OP_READ, BLOCK_OP_UNMOUNT, BLOCK_OP_WRITE, BLOCK_SIZE, BlockReply,
    BlockRequest, OP_BLOCK,
};
use cotton_scsi::ScsiTransport;
use cotton_scsi::scsi_transport::DataPhase as ScsiDataPhase;
use cotton_usb_host::device::identify::IdentifyFromDescriptors;
use cotton_usb_host::host_controller::DataPhase;
use cotton_usb_host::usb_bus::{DeviceEvent, UsbBus};
use cotton_usb_host::wire::SetupPacket;
use cotton_usb_host_hid::IdentifyHid;
use cotton_usb_host_hid::hid::IdentifyHidType;
use cotton_usb_host_msc::{IdentifyMassStorage, MassStorage};
use futures::StreamExt;

use crate::UsbSpeed;
use crate::api::{HostCommand, OP_COMMAND, SERVER_NAME};
use crate::buscheck::{run_bus_check, run_bus_check_quiet};
use crate::controller::Bao1xHost;
use crate::proto::{PinsConfig, boot_report_to_char};
use crate::transport::BioTransport;
use crate::xous_transport::{PIN_DIR, PIN_DM, PIN_DP, PIN_PWR, XousBioTransport};

struct KbdSession {
    addr: u8,
    ep: u8,
    last_key: u8,
}

/// A persistent USB mass-storage session exposed through the generic
/// `block-device` RPC.  `MassStorage` borrows the `UsbBus`; the bus is leaked
/// once per mount so the session can be stored in the service loop without a
/// self-referential struct.  Mounts are infrequent and unbounded lifetime
/// leaks are bounded by the number of explicit mount cycles.
struct MscBlockSession {
    msc: MassStorage<'static, Bao1xHost<XousBioTransport>>,
    block_count: u64,
    writable: bool,
}

fn delay_ms(ms: usize) -> std::future::Ready<()> {
    if ms > 0 {
        if let Ok(tt) = ticktimer::Ticktimer::new() {
            let _ = tt.sleep_ms(ms);
        }
    }
    std::future::ready(())
}

fn host_pins() -> PinsConfig {
    PinsConfig { dp: PIN_DP, dm: PIN_DM, dir: PIN_DIR, dir_high: false, inverted: true }
}

fn cleanup(host: &Bao1xHost<XousBioTransport>) {
    let _ = host.sof(false);
    let _ = host.rx_config(false, false);
    let _ = host.power(false);
    host.transport().set_core0_clock_hz(12_000_000);
    host.transport().run_cycles(1000);
}

/// Wait for the bus to leave SE0 after applying power (real devices need
/// ms-to-seconds of VBUS settling before their pull-up appears).
fn wait_for_line(host: &Bao1xHost<XousBioTransport>, timeout_ms: u32) -> String {
    let mut line = host.status_line().unwrap_or("SE0").to_string();
    if line != "SE0" || host.transport().sfr_extclock().is_none() {
        return line;
    }
    let mut waited = 0u32;
    while line == "SE0" && waited < timeout_ms {
        host.transport().wait_ns(20_000_000);
        host.transport().run_cycles(500);
        waited += 20;
        line = host.status_line().unwrap_or("SE0").to_string();
    }
    line
}

/// Bring the bus up at full speed, power the port, detect the attached
/// device's speed from the idle state (D+ = full, D- = low), and switch
/// core 0's clock if needed. Enables SOF and decoder before returning.
fn prepare_host(host: &Bao1xHost<XousBioTransport>) -> Result<UsbSpeed, String> {
    let _ = host.sof(false);
    let _ = host.rx_config(false, false);
    let _ = host.power(false);
    host.transport().set_core0_clock_hz(12_000_000);
    host.transport().run_cycles(500);
    host.configure_pins().map_err(|e| format!("PINS: {e}"))?;
    host.set_speed_command(UsbSpeed::Full12).map_err(|e| format!("SPEED: {e}"))?;
    host.power(true).map_err(|e| format!("POWER: {e}"))?;
    host.transport().run_cycles(2000);
    host.transport().wait_ns(10_000_000);
    let line = wait_for_line(host, 3000);
    if host.transport().sfr_extclock().is_some() && line != "SE0" {
        // Real devices (notably the Lexar stick) need a couple of seconds
        // after VBUS rises before they answer control transfers reliably.
        host.transport().wait_ns(2_600_000_000);
    }
    let line: &str = &line;
    let speed = match line {
        "SE0" => return Err("no USB device attached (bus reads SE0)".to_string()),
        "SE1" => return Err("USB bus reads SE1 (check pin mapping/input inversion)".to_string()),
        "D+" => UsbSpeed::Full12,
        "D-" => UsbSpeed::Low1_5,
        _ => return Err(format!("unknown idle line {line}")),
    };
    if matches!(speed, UsbSpeed::Low1_5) {
        host.set_speed_clock(UsbSpeed::Low1_5).map_err(|e| format!("switch low speed: {e}"))?;
        host.transport().run_cycles(2000);
        host.transport().wait_ns(1_000_000);
    }
    host.rx_config(false, false).map_err(|e| format!("RX: {e}"))?;
    host.sof(true).map_err(|e| format!("SOF: {e}"))?;
    Ok(speed)
}

fn enum_device(
    host: &Bao1xHost<XousBioTransport>,
) -> Result<(UsbBus<Bao1xHost<XousBioTransport>>, cotton_usb_host::usb_bus::UnconfiguredDevice), String> {
    let bus = UsbBus::new(host.clone());
    let ev = {
        let mut events = Box::pin(bus.device_events_no_hubs(delay_ms));
        futures::executor::block_on(events.next())
    };
    match ev {
        Some(DeviceEvent::Connect(dev, _info)) => Ok((bus, dev)),
        Some(DeviceEvent::EnumerationError(_, _, e)) => Err(format!("enumeration error: {e:?}")),
        Some(DeviceEvent::Disconnect(_)) => Err("device disconnected".to_string()),
        _ => Err("no device connect event".to_string()),
    }
}

/// Clear a power-on/medium-change UNIT ATTENTION before the first data
/// command. Some drives (Kingston) return CHECK CONDITION on the very first
/// READ(10); REQUEST SENSE acknowledges it and the retry succeeds.
fn msc_wait_ready(
    host: &Bao1xHost<XousBioTransport>,
    msc: &mut MassStorage<'_, Bao1xHost<XousBioTransport>>,
) -> Result<(), String> {
    let cmd = [0u8; 6]; // TEST UNIT READY
    for attempt in 0..4 {
        match futures::executor::block_on(msc.command(&cmd, ScsiDataPhase::None)) {
            Ok(_) => return Ok(()),
            Err(e) => {
                let sense = scsi_request_sense(msc).unwrap_or((0xff, 0xff, 0xff));
                if sense.0 == 6 && attempt < 3 {
                    host.transport().wait_ns(50_000_000);
                    continue;
                }
                return Err(format!(
                    "SCSI TEST UNIT READY: {e:?} sense key={:x} asc={:02x} ascq={:02x}",
                    sense.0, sense.1, sense.2
                ));
            }
        }
    }
    Err("SCSI TEST UNIT READY: retries exhausted".to_string())
}

fn read_capacity(
    host: &Bao1xHost<XousBioTransport>,
    msc: &mut MassStorage<'_, Bao1xHost<XousBioTransport>>,
) -> Result<u64, String> {
    let cmd = [0x25u8, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut cap = [0u8; 8];
    let mut n = 0;
    for attempt in 0..4 {
        match futures::executor::block_on(msc.command(&cmd, ScsiDataPhase::In(&mut cap))) {
            Ok(got) => {
                n = got;
                break;
            }
            Err(e) => {
                let sense = scsi_request_sense(msc).unwrap_or((0xff, 0xff, 0xff));
                if sense.0 == 6 && attempt < 3 {
                    host.transport().wait_ns(50_000_000);
                    continue;
                }
                return Err(format!(
                    "SCSI READ CAPACITY(10): {e:?} sense key={:x} asc={:02x} ascq={:02x}",
                    sense.0, sense.1, sense.2
                ));
            }
        }
    }
    if n != 8 {
        return Err(format!("SCSI READ CAPACITY(10) returned {n} bytes (want 8)"));
    }
    let last_lba = u32::from_be_bytes([cap[0], cap[1], cap[2], cap[3]]);
    let block_size = u32::from_be_bytes([cap[4], cap[5], cap[6], cap[7]]);
    if block_size as usize != BLOCK_SIZE {
        return Err(format!("unsupported block size {block_size} (want {BLOCK_SIZE})"));
    }
    Ok(u64::from(last_lba) + 1)
}

fn mount_msc(host: &Bao1xHost<XousBioTransport>, writable: bool) -> Result<MscBlockSession, String> {
    let _speed = prepare_host(host)?;
    let (bus, device) = enum_device(host)?;
    let mut msc_id = IdentifyMassStorage::default();
    futures::executor::block_on(bus.get_configuration(&device, &mut msc_id))
        .map_err(|e| format!("get_configuration(msc): {e:?}"))?;
    let cfg = msc_id.identify().ok_or_else(|| "attached device is not a mass storage device".to_string())?;
    let usb_dev = futures::executor::block_on(bus.configure(device, cfg))
        .map_err(|e| format!("configure(msc): {e:?}"))?;
    let bus: &'static UsbBus<Bao1xHost<XousBioTransport>> = Box::leak(Box::new(bus));
    let mut msc = MassStorage::new(bus, usb_dev).map_err(|e| format!("MassStorage::new: {e:?}"))?;
    msc_wait_ready(host, &mut msc)?;
    let block_count = read_capacity(host, &mut msc)?;
    Ok(MscBlockSession { msc, block_count, writable })
}

fn scsi_request_sense(
    msc: &mut MassStorage<'_, Bao1xHost<XousBioTransport>>,
) -> Result<(u8, u8, u8), String> {
    let cmd = [0x03u8, 0, 0, 0, 18, 0];
    let mut sense = [0u8; 18];
    let n = futures::executor::block_on(msc.command(&cmd, ScsiDataPhase::In(&mut sense)))
        .map_err(|e| format!("REQUEST SENSE: {e:?}"))?;
    if n < 14 {
        return Err(format!("REQUEST SENSE returned {n} bytes"));
    }
    Ok((sense[2] & 0x0f, sense[12], sense[13]))
}

fn msc_read(
    host: &Bao1xHost<XousBioTransport>,
    msc: &mut MassStorage<'_, Bao1xHost<XousBioTransport>>,
    lba: u64,
) -> Result<[u8; BLOCK_SIZE], String> {
    if lba > u32::MAX as u64 {
        return Err("LBA out of range".to_string());
    }
    let lba = lba as u32;
    let cmd = [0x28u8, 0, (lba >> 24) as u8, (lba >> 16) as u8, (lba >> 8) as u8, lba as u8, 0, 0, 1, 0];
    let mut data = [0u8; BLOCK_SIZE];
    let mut n = 0;
    for attempt in 0..4 {
        match futures::executor::block_on(msc.command(&cmd, ScsiDataPhase::In(&mut data))) {
            Ok(got) => {
                n = got;
                break;
            }
            Err(e) => {
                let sense = scsi_request_sense(msc).unwrap_or((0xff, 0xff, 0xff));
                if sense.0 == 6 && attempt < 3 {
                    host.transport().wait_ns(50_000_000);
                    continue;
                }
                return Err(format!(
                    "SCSI READ(10) lba {lba}: {e:?} sense key={:x} asc={:02x} ascq={:02x}",
                    sense.0, sense.1, sense.2
                ));
            }
        }
    }
    if n != BLOCK_SIZE {
        return Err(format!("SCSI READ(10) returned {n} bytes (want {BLOCK_SIZE})"));
    }
    Ok(data)
}

fn msc_write(
    msc: &mut MassStorage<'_, Bao1xHost<XousBioTransport>>,
    lba: u64,
    data: &[u8; BLOCK_SIZE],
) -> Result<(), String> {
    if lba > u32::MAX as u64 {
        return Err("LBA out of range".to_string());
    }
    let lba = lba as u32;
    let cmd = [0x2Au8, 0, (lba >> 24) as u8, (lba >> 16) as u8, (lba >> 8) as u8, lba as u8, 0, 0, 1, 0];
    let n = futures::executor::block_on(msc.command(&cmd, ScsiDataPhase::Out(data)))
        .map_err(|e| format!("SCSI WRITE(10) lba {lba}: {e:?}"))?;
    if n != BLOCK_SIZE {
        return Err(format!("SCSI WRITE(10) returned {n} bytes (want {BLOCK_SIZE})"));
    }
    Ok(())
}

fn msc_read_blocks(
    host: &Bao1xHost<XousBioTransport>,
    msc: &mut MassStorage<'_, Bao1xHost<XousBioTransport>>,
    lba: u64,
    buf: &mut [u8],
) -> Result<(), String> {
    if buf.len() % BLOCK_SIZE != 0 || buf.is_empty() {
        return Err("bad block buffer length".to_string());
    }
    let count = buf.len() / BLOCK_SIZE;
    if count > u16::MAX as usize || lba.saturating_add(count as u64) > u32::MAX as u64 {
        return Err("LBA/count out of range".to_string());
    }
    let lba = lba as u32;
    let cmd = [
        0x28u8,
        0,
        (lba >> 24) as u8,
        (lba >> 16) as u8,
        (lba >> 8) as u8,
        lba as u8,
        0,
        (count >> 8) as u8,
        count as u8,
        0,
    ];
    let mut n = 0;
    for attempt in 0..4 {
        match futures::executor::block_on(msc.command(&cmd, ScsiDataPhase::In(buf))) {
            Ok(got) => {
                n = got;
                break;
            }
            Err(e) => {
                if attempt == 3 {
                    return Err(format!("SCSI READ(10) lba {lba} count {count}: {e:?}"));
                }
                host.transport().wait_ns(50_000_000);
            }
        }
    }
    if n != buf.len() {
        return Err(format!("SCSI READ(10) returned {n} bytes (want {})", buf.len()));
    }
    Ok(())
}

fn msc_write_blocks(
    host: &Bao1xHost<XousBioTransport>,
    msc: &mut MassStorage<'_, Bao1xHost<XousBioTransport>>,
    lba: u64,
    buf: &[u8],
) -> Result<(), String> {
    if buf.len() % BLOCK_SIZE != 0 || buf.is_empty() {
        return Err("bad block buffer length".to_string());
    }
    let count = buf.len() / BLOCK_SIZE;
    if count > u16::MAX as usize || lba.saturating_add(count as u64) > u32::MAX as u64 {
        return Err("LBA/count out of range".to_string());
    }
    let lba = lba as u32;
    let cmd = [
        0x2Au8,
        0,
        (lba >> 24) as u8,
        (lba >> 16) as u8,
        (lba >> 8) as u8,
        lba as u8,
        0,
        (count >> 8) as u8,
        count as u8,
        0,
    ];
    let mut n = 0;
    for attempt in 0..4 {
        match futures::executor::block_on(msc.command(&cmd, ScsiDataPhase::Out(buf))) {
            Ok(got) => {
                n = got;
                break;
            }
            Err(e) => {
                if attempt == 3 {
                    return Err(format!("SCSI WRITE(10) lba {lba} count {count}: {e:?}"));
                }
                host.transport().wait_ns(50_000_000);
            }
        }
    }
    if n != buf.len() {
        return Err(format!("SCSI WRITE(10) returned {n} bytes (want {})", buf.len()));
    }
    Ok(())
}

fn run_raw_bench(
    host: &Bao1xHost<XousBioTransport>,
    block: &mut Option<MscBlockSession>,
    sectors: usize,
    rounds: usize,
) -> Result<String, String> {
    if sectors == 0 || rounds == 0 {
        return Err("sectors and rounds must be > 0".to_string());
    }
    if block.is_none() {
        stop_block(host, block);
        cleanup(host);
        *block = Some(mount_msc(host, true)?);
    }
    let s = block.as_mut().ok_or_else(|| "block device is not mounted".to_string())?;
    if !s.writable {
        return Err("block device is read-only".to_string());
    }
    let total_sectors = sectors
        .checked_mul(rounds)
        .filter(|n| *n <= 2048)
        .ok_or_else(|| "sectors*rounds out of range (max 2048 sectors)".to_string())?;
    let lba = s
        .block_count
        .checked_sub(total_sectors as u64 + 8)
        .filter(|l| *l > 0)
        .ok_or_else(|| "disk too small for rawbench scratch region".to_string())?;
    let bytes = sectors * BLOCK_SIZE;
    let total_bytes = total_sectors * BLOCK_SIZE;
    let mut original = vec![0u8; total_bytes];
    msc_read_blocks(host, &mut s.msc, lba, &mut original)?;

    let mut buf = vec![0u8; bytes];
    let read_start = host.transport().now_ms();
    for r in 0..rounds {
        msc_read_blocks(host, &mut s.msc, lba + (r * sectors) as u64, &mut buf)?;
    }
    let read_ms = host.transport().now_ms().saturating_sub(read_start);

    let fill = |buf: &mut [u8], tag: u8| {
        for (i, chunk) in buf.chunks_mut(8).enumerate() {
            let v = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (tag as u64);
            chunk.copy_from_slice(&v.to_le_bytes()[..chunk.len()]);
        }
    };
    let write_start = host.transport().now_ms();
    for r in 0..rounds {
        fill(&mut buf, r as u8);
        msc_write_blocks(host, &mut s.msc, lba + (r * sectors) as u64, &buf)?;
    }
    let write_ms = host.transport().now_ms().saturating_sub(write_start);

    let mut check = vec![0u8; bytes];
    for r in 0..rounds {
        fill(&mut check, r as u8);
        if msc_read_blocks(host, &mut s.msc, lba + (r * sectors) as u64, &mut buf).is_err() || buf != check {
            let restore = msc_write_blocks(host, &mut s.msc, lba, &original);
            return Err(format!("rawbench write verification failed (restore: {restore:?})"));
        }
    }
    msc_write_blocks(host, &mut s.msc, lba, &original)?;

    let kib = (bytes as u64 * rounds as u64) / 1024;
    let r_kib_s = (kib * 1000) / (read_ms.max(1));
    let w_kib_s = (kib * 1000) / (write_ms.max(1));
    Ok(format!(
        "rawbench: lba={lba} sectors={sectors}x{rounds} ({} KiB/round)\nread:  {read_ms} ms ({r_kib_s} KiB/s)\nwrite: {write_ms} ms ({w_kib_s} KiB/s)",
        bytes / 1024
    ))
}

fn read_mbr(host: &Bao1xHost<XousBioTransport>) -> Result<String, String> {
    let speed = prepare_host(host)?;
    let (bus, device) = enum_device(host)?;
    let mut msc_id = IdentifyMassStorage::default();
    futures::executor::block_on(bus.get_configuration(&device, &mut msc_id))
        .map_err(|e| format!("get_configuration(msc): {e:?}"))?;
    let cfg = msc_id.identify().ok_or_else(|| "attached device is not a mass storage device".to_string())?;
    let usb_dev = futures::executor::block_on(bus.configure(device, cfg))
        .map_err(|e| format!("configure(msc): {e:?}"))?;
    let mut msc = MassStorage::new(&bus, usb_dev).map_err(|e| format!("MassStorage::new: {e:?}"))?;
    msc_wait_ready(host, &mut msc)?;
    let cmd = [0x28u8, 0, 0, 0, 0, 0, 0, 0, 1, 0];
    let mut sector = [0u8; 512];
    let mut n = 0;
    for attempt in 0..4 {
        match futures::executor::block_on(msc.command(&cmd, ScsiDataPhase::In(&mut sector))) {
            Ok(got) => {
                n = got;
                break;
            }
            Err(e) => {
                let sense = scsi_request_sense(&mut msc).unwrap_or((0xff, 0xff, 0xff));
                if sense.0 == 6 && attempt < 3 {
                    host.transport().wait_ns(50_000_000);
                    continue;
                }
                return Err(format!(
                    "SCSI READ(10) block 0: {e:?} sense key={:x} asc={:02x} ascq={:02x}",
                    sense.0, sense.1, sense.2
                ));
            }
        }
    }
    if n != 512 {
        return Err(format!("SCSI READ(10) returned {n} bytes (want 512)"));
    }
    let disk_sig = u32::from_le_bytes([sector[440], sector[441], sector[442], sector[443]]);
    let ptype = sector[450];
    let plba = u32::from_le_bytes([sector[454], sector[455], sector[456], sector[457]]);
    let psectors = u32::from_le_bytes([sector[458], sector[459], sector[460], sector[461]]);
    let mut head = String::new();
    for &b in &sector[0..32] {
        use core::fmt::Write;
        let _ = write!(head, "{b:02x}");
    }
    let sig_ok = sector[510] == 0x55 && sector[511] == 0xAA;
    let text = format!(
        "MSC READ(10) block 0 OK ({speed:?}, {n} bytes): MBR signature {:02x}{:02x} ({}), \
         disk signature {disk_sig:08x}, part1 type {ptype:02x} lba {plba} sectors {psectors}; \
         first 32 bytes {head}",
        sector[510],
        sector[511],
        if sig_ok { "valid" } else { "BAD" },
    );
    drop(msc);
    drop(bus);
    cleanup(host);
    if !sig_ok {
        return Err(text);
    }
    Ok(text)
}

fn start_keyboard(host: &Bao1xHost<XousBioTransport>) -> Result<(KbdSession, String), String> {
    let speed = prepare_host(host)?;
    let (bus, device) = enum_device(host)?;
    let mut hid_id = IdentifyHid::new(IdentifyHidType::Keyboard);
    futures::executor::block_on(bus.get_configuration(&device, &mut hid_id))
        .map_err(|e| format!("get_configuration(hid): {e:?}"))?;
    let cfg = hid_id.identify().ok_or_else(|| "attached device has no HID keyboard interface".to_string())?;
    let ep = hid_id.endpoint().ok_or_else(|| "HID keyboard has no interrupt IN endpoint".to_string())?;
    let usb_dev = futures::executor::block_on(bus.configure(device, cfg))
        .map_err(|e| format!("configure(hid): {e:?}"))?;
    let addr = usb_dev.address();
    // Request boot protocol (protocol 1) and infinite idle so the keypad
    // reports only on activity and uses the fixed 8-byte boot layout.
    let set_protocol = SetupPacket { bmRequestType: 0x21, bRequest: 0x0B, wValue: 1, wIndex: 0, wLength: 0 };
    let _ = host.control_sync(addr, 8, set_protocol, DataPhase::None);
    let set_idle = SetupPacket { bmRequestType: 0x21, bRequest: 0x0A, wValue: 0, wIndex: 0, wLength: 0 };
    let _ = host.control_sync(addr, 8, set_idle, DataPhase::None);
    drop(bus);
    let session = KbdSession { addr, ep, last_key: 0 };
    let text = format!(
        "HID keyboard ready ({speed:?}) at address {addr} endpoint {ep}; \
         physical keys are now injected into the console. Use 'usb stop' to end."
    );
    Ok((session, text))
}

fn poll_keyboard(host: &Bao1xHost<XousBioTransport>, kbd: &Option<Keyboard>, session: &mut KbdSession) {
    match host.interrupt_poll_once(session.addr, session.ep, 8) {
        Ok(Some(payload)) => {
            if payload.len() >= 8 {
                let mods = payload[0];
                let key = payload[2];
                if key != 0 && key != session.last_key {
                    if let Some(ch) = boot_report_to_char(mods, key) {
                        if let Some(k) = kbd {
                            k.inject_key(ch);
                        }
                    }
                }
                session.last_key = key;
            }
        }
        Ok(None) => {}
        Err(e) => log::debug!("keyboard poll: {e:?}"),
    }
}

fn stop_block(host: &Bao1xHost<XousBioTransport>, block: &mut Option<MscBlockSession>) {
    if block.take().is_some() {
        cleanup(host);
    }
}

fn process_command(
    cmd: &str,
    host: &mut Option<Bao1xHost<XousBioTransport>>,
    init_err: &str,
    session: &mut Option<KbdSession>,
    block: &mut Option<MscBlockSession>,
) -> HostCommand {
    let host = match host.as_ref() {
        Some(h) => h,
        None => return HostCommand::reply(false, format!("USB host BIO initialisation failed: {init_err}")),
    };
    match cmd.trim() {
        _ if cmd.trim().starts_with("rawbench") => {
            let parts: Vec<&str> = cmd.split_whitespace().collect();
            let sectors = parts.get(1).and_then(|s| s.parse::<usize>().ok()).unwrap_or(64);
            let rounds = parts.get(2).and_then(|s| s.parse::<usize>().ok()).unwrap_or(3);
            match run_raw_bench(host, block, sectors, rounds) {
                Ok(text) => HostCommand::reply(true, text),
                Err(e) => HostCommand::reply(false, format!("rawbench: {e}")),
            }
        }
        "" | "help" => HostCommand::reply(
            true,
            "usb commands: usb check | usb msc | usb kbd | usb stop | usb power on|off | usb status | usb rawbench [sectors] [rounds]",
        ),
        "check" => {
            stop_block(host, block);
            cleanup(host);
            let rc = run_bus_check(host, UsbSpeed::Full12);
            cleanup(host);
            HostCommand::reply(
                rc == 0,
                if rc == 0 {
                    "bus check PASS".to_string()
                } else {
                    "bus check FAIL (see service log)".to_string()
                },
            )
        }
        "msc" => {
            stop_block(host, block);
            if session.take().is_some() {
                let _ = host.sof(false);
            }
            cleanup(host);
            match read_mbr(host) {
                Ok(text) => HostCommand::reply(true, text),
                Err(e) => {
                    cleanup(host);
                    HostCommand::reply(false, e)
                }
            }
        }
        "kbd" | "kbd_start" => {
            stop_block(host, block);
            if session.take().is_some() {
                let _ = host.sof(false);
            }
            cleanup(host);
            match start_keyboard(host) {
                Ok((s, text)) => {
                    *session = Some(s);
                    HostCommand::reply(true, text)
                }
                Err(e) => {
                    cleanup(host);
                    HostCommand::reply(false, e)
                }
            }
        }
        "stop" | "kbd_stop" => {
            *session = None;
            stop_block(host, block);
            cleanup(host);
            HostCommand::reply(true, "USB keyboard polling stopped / block device unmounted")
        }
        "power on" => match host.power(true) {
            Ok(()) => HostCommand::reply(true, "USB port power on".to_string()),
            Err(e) => HostCommand::reply(false, format!("power on: {e}")),
        },
        "power off" => {
            *session = None;
            stop_block(host, block);
            cleanup(host);
            match host.power(false) {
                Ok(()) => HostCommand::reply(true, "USB port power off".to_string()),
                Err(e) => HostCommand::reply(false, format!("power off: {e}")),
            }
        }
        "status" => {
            let speed = host.speed();
            let line = host.status_line().unwrap_or("?");
            HostCommand::reply(
                true,
                format!(
                    "USB host: speed={speed:?} line={line} pins dp={PIN_DP} dm={PIN_DM} dir={PIN_DIR} pwr=out-of-band(IOX pin {PIN_PWR}) kbd_active={} block={} {}",
                    session.is_some(),
                    block.is_some(),
                    host.transport().debug_state()
                ),
            )
        }
        other => HostCommand::reply(false, format!("unknown usb command '{other}'")),
    }
}

fn process_block(
    req: &BlockRequest,
    host: &Bao1xHost<XousBioTransport>,
    session: &mut Option<KbdSession>,
    block: &mut Option<MscBlockSession>,
) -> BlockReply {
    match req.op {
        BLOCK_OP_MOUNT => {
            if let Some(existing) = block.as_ref() {
                return BlockReply {
                    ok: true,
                    op: req.op,
                    block_size: BLOCK_SIZE as u32,
                    block_count: existing.block_count,
                    writable: existing.writable,
                    data: [0u8; BLOCK_SIZE],
                    error: String::new(),
                };
            }
            *session = None;
            let _ = host.sof(false);
            cleanup(host);
            match mount_msc(host, req.writable) {
                Ok(s) => {
                    let reply = BlockReply {
                        ok: true,
                        op: req.op,
                        block_size: BLOCK_SIZE as u32,
                        block_count: s.block_count,
                        writable: s.writable,
                        data: [0u8; BLOCK_SIZE],
                        error: String::new(),
                    };
                    *block = Some(s);
                    reply
                }
                Err(e) => {
                    cleanup(host);
                    BlockReply::err(req.op, e)
                }
            }
        }
        BLOCK_OP_UNMOUNT => {
            stop_block(host, block);
            BlockReply {
                ok: true,
                op: req.op,
                block_size: BLOCK_SIZE as u32,
                block_count: 0,
                writable: false,
                data: [0u8; BLOCK_SIZE],
                error: String::new(),
            }
        }
        BLOCK_OP_INFO => match block.as_ref() {
            Some(s) => BlockReply {
                ok: true,
                op: req.op,
                block_size: BLOCK_SIZE as u32,
                block_count: s.block_count,
                writable: s.writable,
                data: [0u8; BLOCK_SIZE],
                error: String::new(),
            },
            None => BlockReply::err(req.op, "block device is not mounted"),
        },
        BLOCK_OP_READ => {
            let Some(s) = block.as_mut() else {
                return BlockReply::err(req.op, "block device is not mounted");
            };
            if req.lba >= s.block_count {
                return BlockReply::err(req.op, "LBA out of range");
            }
            match msc_read(host, &mut s.msc, req.lba) {
                Ok(data) => BlockReply {
                    ok: true,
                    op: req.op,
                    block_size: BLOCK_SIZE as u32,
                    block_count: s.block_count,
                    writable: s.writable,
                    data,
                    error: String::new(),
                },
                Err(e) => BlockReply::err(req.op, e),
            }
        }
        BLOCK_OP_WRITE => {
            let Some(s) = block.as_mut() else {
                return BlockReply::err(req.op, "block device is not mounted");
            };
            if !s.writable {
                return BlockReply::err(req.op, "block device is read-only");
            }
            if req.lba >= s.block_count {
                return BlockReply::err(req.op, "LBA out of range");
            }
            match msc_write(&mut s.msc, req.lba, &req.data) {
                Ok(()) => BlockReply {
                    ok: true,
                    op: req.op,
                    block_size: BLOCK_SIZE as u32,
                    block_count: s.block_count,
                    writable: s.writable,
                    data: [0u8; BLOCK_SIZE],
                    error: String::new(),
                },
                Err(e) => BlockReply::err(req.op, e),
            }
        }
        _ => BlockReply::err(req.op, "unsupported block operation"),
    }
}

fn handle_block_message(
    msg: xous::MessageEnvelope,
    host: &Bao1xHost<XousBioTransport>,
    session: &mut Option<KbdSession>,
    block: &mut Option<MscBlockSession>,
) {
    let mut msg = msg;
    let mem = match msg.body.memory_message_mut() {
        Some(m) => m,
        None => return,
    };
    let mut buf = unsafe { xous_ipc::Buffer::from_memory_message_mut(mem) };
    let req = match buf.to_original::<BlockRequest, _>() {
        Ok(r) => r,
        Err(e) => {
            log::error!("usb block IPC decode: {e:?}");
            return;
        }
    };
    let reply = process_block(&req, host, session, block);
    if let Err(e) = buf.replace(reply) {
        log::error!("usb block IPC reply: {e:?}");
    }
}

fn handle_message(
    msg: xous::MessageEnvelope,
    host: &mut Option<Bao1xHost<XousBioTransport>>,
    init_err: &str,
    session: &mut Option<KbdSession>,
    block: &mut Option<MscBlockSession>,
) {
    if msg.body.id() == OP_BLOCK as usize {
        if let Some(h) = host.as_ref() {
            handle_block_message(msg, h, session, block);
        }
        return;
    }
    if msg.body.id() != OP_COMMAND as usize {
        return;
    }
    let mut msg = msg;
    let mem = match msg.body.memory_message_mut() {
        Some(m) => m,
        None => return,
    };
    let mut buf = unsafe { xous_ipc::Buffer::from_memory_message_mut(mem) };
    let req = match buf.to_original::<HostCommand, _>() {
        Ok(r) => r,
        Err(e) => {
            log::error!("usb host IPC decode: {e:?}");
            return;
        }
    };
    let reply = process_command(&req.cmd, host, init_err, session, block);
    if let Err(e) = buf.replace(reply) {
        log::error!("usb host IPC reply: {e:?}");
    }
}

pub fn run() -> ! {
    log_server::init_wait().unwrap();
    log::set_max_level(log::LevelFilter::Info);
    log::info!("usb-bao1x-host PID {}", xous::process::id());

    let xns = xous_names::XousNames::new().unwrap();
    let sid = xns.register_name(SERVER_NAME, None).expect("can't register usb host server");
    let tt = ticktimer::Ticktimer::new().unwrap();
    let kbd_api = Keyboard::new(&xns).ok();

    let mut host: Option<Bao1xHost<XousBioTransport>> = None;
    let mut init_err = String::new();
    match XousBioTransport::new(host_pins()) {
        Ok(t) => {
            let h = Bao1xHost::new(t, host_pins(), false);
            log::info!("BIO USB host cores loaded");
            let rc = run_bus_check_quiet(&h, UsbSpeed::Full12);
            log::info!("BIO USB host bus check rc={rc}");
            cleanup(&h);
            host = Some(h);
        }
        Err(e) => {
            log::error!("BIO USB host init failed: {e}");
            init_err = e;
        }
    }

    let mut session: Option<KbdSession> = None;
    let mut block: Option<MscBlockSession> = None;
    loop {
        let msg = if session.is_some() {
            match xous::try_receive_message(sid) {
                Ok(m) => m,
                Err(_) => None,
            }
        } else {
            Some(xous::receive_message(sid).expect("USB host receive failed"))
        };
        let had_msg = msg.is_some();
        if let Some(msg) = msg {
            handle_message(msg, &mut host, &init_err, &mut session, &mut block);
        }
        if let (Some(h), Some(s)) = (host.as_ref(), session.as_mut()) {
            poll_keyboard(h, &kbd_api, s);
            tt.sleep_ms(2).ok();
        } else if !had_msg {
            tt.sleep_ms(5).ok();
        }
    }
}
