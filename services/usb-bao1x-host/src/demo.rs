//! Keyboard and mass-storage demonstration using cotton-usb-host.

use crate::controller::{speed_hz, Bao1xHost};
use crate::proto::boot_report_to_char;
use crate::transport::BioTransport;
use cotton_scsi::scsi_transport::DataPhase as ScsiDataPhase;
use cotton_scsi::ScsiTransport;
use cotton_usb_host::device::identify::IdentifyFromDescriptors;
use cotton_usb_host::host_controller::UsbSpeed;
use cotton_usb_host::usb_bus::{DeviceEvent, UsbBus};
use cotton_usb_host_hid::{IdentifyHid, Hid};
use cotton_usb_host_hid::hid::IdentifyHidType;
use cotton_usb_host_msc::{IdentifyMassStorage, MassStorage};
use futures::StreamExt;

fn speed_name(s: UsbSpeed) -> &'static str {
    match s {
        UsbSpeed::Low1_5 => "low",
        UsbSpeed::Full12 => "full",
        UsbSpeed::High480 => "high",
    }
}

pub fn run_demo<T: BioTransport>(host: &Bao1xHost<T>, initial_speed: UsbSpeed) -> Result<(), String> {
    // -------- initial BIO setup --------
    host.transport().set_core0_clock_hz(speed_hz(initial_speed));
    host.transport().run_cycles(100);
    host.configure_pins().map_err(|e| format!("PINS: {e}"))?;
    let qper = host.set_speed_command(initial_speed).map_err(|e| format!("SPEED: {e}"))?;
    if host.debug() {
        eprintln!("[host] qper={qper} pins={:?}", host.pins());
    }
    host.rx_config(false, false).map_err(|e| format!("RX: {e}"))?;
    host.power(true).map_err(|e| format!("POWER: {e}"))?;
    host.transport().run_cycles(2000);

    // -------- detect attach and speed (switch core 0 clock if needed) --------
    let mut cur_speed = initial_speed;
    let line = host.status_line().map_err(|e| format!("STATUS: {e}"))?;
    if line == "SE0" {
        return Err("no device attached".to_string());
    }
    let actual_speed = host
        .model_status()
        .and_then(|m| m.speed_enum())
        .unwrap_or(if line == "D+" { UsbSpeed::Full12 } else { UsbSpeed::Low1_5 });
    if actual_speed != cur_speed {
        host.set_speed_clock(actual_speed).map_err(|e| format!("switch speed: {e}"))?;
        host.transport().run_cycles(1500);
        cur_speed = actual_speed;
    }
    host.sof(true).map_err(|e| format!("SOF: {e}"))?;

    // -------- enumerate with cotton-usb-host --------
    let bus = UsbBus::new(host.clone());
    let device_event = {
        let mut events = Box::pin(bus.device_events_no_hubs(|_| std::future::ready(())));
        futures::executor::block_on(events.next())
    };
    let (device, _info) = match device_event {
        Some(DeviceEvent::Connect(dev, info)) => (dev, info),
        Some(DeviceEvent::EnumerationError(_, _, e)) => return Err(format!("enumeration error: {e:?}")),
        Some(DeviceEvent::Disconnect(_)) => return Err("device disconnected during enumeration".to_string()),
        _ => return Err("no device connect event".to_string()),
    };

    // Identify from configuration descriptors.
    let mut msc_id = IdentifyMassStorage::default();
    futures::executor::block_on(bus.get_configuration(&device, &mut msc_id))
        .map_err(|e| format!("get_configuration(msc): {e:?}"))?;
    let msc_cfg = msc_id.identify();
    if let Some(cfg) = msc_cfg {
        let usb_dev = futures::executor::block_on(bus.configure(device, cfg))
            .map_err(|e| format!("configure msc: {e:?}"))?;
        let mut msc = MassStorage::new(&bus, usb_dev).map_err(|e| format!("msc new: {e:?}"))?;
        let cmd = [0x28u8, 0, 0, 0, 0, 0, 0, 0, 1, 0];
        let mut sector = [0u8; 512];
        let n = futures::executor::block_on(msc.command(&cmd, ScsiDataPhase::In(&mut sector)))
            .map_err(|e| format!("SCSI READ(10): {e:?}"))?;
        if n != 512 || sector[510] != 0x55 || sector[511] != 0xAA {
            return Err(format!(
                "MBR signature wrong: n={} sig={:02x}{:02x}",
                n, sector[510], sector[511]
            ));
        }
        let text = std::str::from_utf8(&sector[3..43]).unwrap_or("").trim_end_matches('\0');
        println!(
            "XFER: {} speed MSC READ(10) block 0: MBR signature 55aa '{}'; {} retries",
            speed_name(cur_speed),
            text,
            host.retries()
        );
        host.sof(false).ok();
        host.power(false).ok();
        return Ok(());
    }

    let mut hid_id = IdentifyHid::new(IdentifyHidType::Keyboard);
    futures::executor::block_on(bus.get_configuration(&device, &mut hid_id))
        .map_err(|e| format!("get_configuration(hid): {e:?}"))?;
    let hid_cfg = hid_id.identify().ok_or_else(|| "no HID keyboard or mass storage interface".to_string())?;
    let ep = hid_id.endpoint().ok_or_else(|| "HID keyboard has no interrupt endpoint".to_string())?;
    let usb_dev = futures::executor::block_on(bus.configure(device, hid_cfg))
        .map_err(|e| format!("configure hid: {e:?}"))?;
    let mut kbd = Hid::new(&bus, usb_dev, ep).map_err(|e| format!("HID new: {e:?}"))?;

    // Ask the simulation keyboard model to type a line (no-op on real hardware).
    let sim_typed = host.model_command("type Hi BIO").is_some();
    let expected = "Hi BIO";

    let mut typed = String::new();
    let mut reports = 0;
    {
        let mut stream = Box::pin(kbd.handle());
        while typed.len() < expected.len() && reports < 200 {
            match futures::executor::block_on(stream.next()) {
                Some(report) => {
                    reports += 1;
                    let key = report.bytes[2];
                    if key != 0 {
                        if let Some(ch) = boot_report_to_char(report.bytes[0], key) {
                            typed.push(ch);
                        }
                    }
                }
                None => break,
            }
        }
    }
    if sim_typed && typed != expected {
        return Err(format!("keyboard typed {typed:?}, want {expected:?}"));
    }
    println!(
        "XFER: {} speed HID keyboard typed {:?} ({} reports); {} retries",
        speed_name(cur_speed),
        typed,
        reports,
        host.retries()
    );
    host.sof(false).ok();
    host.power(false).ok();
    Ok(())
}
