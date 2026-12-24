//! Five-step power-on bus check for the Baochip-1x BIO USB host.

use cotton_usb_host::host_controller::{DataPhase, UsbSpeed};
use cotton_usb_host::wire::SetupPacket;

use crate::controller::{Bao1xHost, speed_hz};
use crate::proto::{PINS_VERSION, PinsConfig};
use crate::transport::BioTransport;

fn pass(verbose: bool, step: u32, title: &str) {
    if verbose {
        println!("bus check {step}/5: {title}: PASS");
    }
}

fn fail(verbose: bool, step: u32, title: &str, hint: &str) -> i32 {
    if verbose {
        println!("bus check {step}/5: {title}: FAIL");
        println!("  hint: [bus check] {hint}");
    }
    1
}

pub fn run_bus_check<T: BioTransport>(host: &Bao1xHost<T>, initial_speed: UsbSpeed) -> i32 {
    run_bus_check_inner(host, initial_speed, true)
}

pub fn run_bus_check_quiet<T: BioTransport>(host: &Bao1xHost<T>, initial_speed: UsbSpeed) -> i32 {
    run_bus_check_inner(host, initial_speed, false)
}

fn run_bus_check_inner<T: BioTransport>(host: &Bao1xHost<T>, initial_speed: UsbSpeed, verbose: bool) -> i32 {
    let mut cur_speed = initial_speed;
    let _pins: PinsConfig = host.pins();

    // -------- 1/5: pin map, speed clock, FIFO0/1/3 and decoder alive --------
    let title1 = "pin map, speed and FIFO3";
    host.transport().set_core0_clock_hz(speed_hz(cur_speed));
    host.transport().run_cycles(100);
    match host.configure_pins() {
        Ok(PINS_VERSION) => {}
        Ok(_) => return fail(verbose, 1, title1, "bad PINS version; pin map response unexpected"),
        Err(e) if e.code == 2 => {
            return fail(verbose, 1, title1, "the D+/D- pin map is not adjacent (PINS error 2)");
        }
        Err(_) => return fail(verbose, 1, title1, "core 0 did not answer PINS; pin map or firmware problem"),
    }
    if host.set_speed_command(cur_speed).is_err() {
        return fail(verbose, 1, title1, "core 0 did not answer SPEED; pin map/FIFO0/FIFO1 problem");
    }
    host.transport().run_cycles(200);
    if host.rx_config(false, true).is_err() {
        return fail(verbose, 1, title1, "OP_RX stats failed; FIFO3 or BIO event problem");
    }
    if host.wait_stats(50).is_err() {
        return fail(verbose, 1, title1, "FIFO3 records did not arrive (check FIFO3 level event and core 3)");
    }
    pass(verbose, 1, title1);

    // -------- 2/5: power switch, input inversion, DIR drive polarity --------
    let title2 = "power, input polarity and DIR";
    let line0 = match host.status_line() {
        Ok(l) => l,
        Err(_) => return fail(verbose, 2, title2, "STATUS failed; cannot check inputs_inverted / DIR"),
    };
    if host.power(true).is_err() {
        return fail(verbose, 2, title2, "out-of-band power control failed");
    }
    host.transport().run_cycles(1500);
    host.transport().wait_ns(10_000_000);
    if host.transport().sfr_extclock().is_some() {
        host.transport().wait_ns(2_600_000_000);
    }
    let mut line_pwr = host.status_line().unwrap_or("SE0");
    if line_pwr == "SE0" && host.transport().sfr_extclock().is_some() {
        let mut waited = 0;
        while line_pwr == "SE0" && waited < 3000 {
            host.transport().wait_ns(20_000_000);
            host.transport().run_cycles(500);
            waited += 20;
            line_pwr = host.status_line().unwrap_or("SE0");
        }
    }
    if line0 == "SE1" {
        if line_pwr == "SE1" {
            return fail(
                verbose,
                2,
                title2,
                "bus stays SE1 with power on: DIR drive polarity wrong (dir_drive_high)",
            );
        }
        return fail(
            verbose,
            2,
            title2,
            "powered-off bus reads SE1 but powered line changes: inputs_inverted flag wrong (inputs_inverted)",
        );
    }

    let ms_after_power = host.model_status();
    if let Some(ms) = &ms_after_power {
        if !ms.powered {
            return fail(
                verbose,
                2,
                title2,
                "out-of-band power control did not power the device (model reports unpowered)",
            );
        }
    }
    let need_dir_test = ms_after_power.as_ref().map_or(true, |m| m.attached);
    if need_dir_test {
        if host.reset_20us().is_err() {
            return fail(
                verbose,
                2,
                title2,
                "RESET failed while testing DIR drive polarity (dir_drive_high)",
            );
        }
        host.transport().run_cycles(1000);
        host.transport().wait_ns(10_000_000);
        if host.transport().sfr_extclock().is_some() {
            let mut waited = 0;
            while host.status_line().unwrap_or("SE0") == "SE0" && waited < 2000 {
                host.transport().wait_ns(20_000_000);
                host.transport().run_cycles(500);
                waited += 20;
            }
        }
        if let Some(ms) = host.model_status() {
            if ms.attached && !ms.reset_seen {
                return fail(
                    verbose,
                    2,
                    title2,
                    "device did not see bus reset: DIR drive polarity wrong (dir_drive_high)",
                );
            }
        }
    }
    pass(verbose, 2, title2);

    // -------- 3/5: device attach and speed hand-off --------
    let title3 = "device attach";
    let line = match host.status_line() {
        Ok(l) => l,
        Err(_) => return fail(verbose, 3, title3, "STATUS failed while checking attach"),
    };
    if line == "SE0" {
        return fail(verbose, 3, title3, "no device attached (bus stays SE0 after power on)");
    }
    let ms = host.model_status();
    let actual_speed = ms.as_ref().and_then(|m| m.speed_enum()).unwrap_or(if line == "D+" {
        UsbSpeed::Full12
    } else {
        UsbSpeed::Low1_5
    });
    if actual_speed != cur_speed {
        if host.set_speed_clock(actual_speed).is_err() {
            return fail(verbose, 3, title3, "failed to change core 0 speed for attached device");
        }
        host.transport().run_cycles(1500);
        cur_speed = actual_speed;
    }
    pass(verbose, 3, title3);

    // -------- 4/5: bus reset --------
    let title4 = "bus reset";
    if host.reset_20us().is_err() {
        return fail(verbose, 4, title4, "RESET command failed");
    }
    let _ = host.sof(true);
    host.transport().run_cycles(1500);
    host.transport().wait_ns(10_000_000);
    if let Some(ms) = host.model_status() {
        if !ms.reset_seen || ms.addr != 0 || ms.config != 0 {
            return fail(verbose, 4, title4, "device did not enter reset state (addr/config not cleared)");
        }
    }
    pass(verbose, 4, title4);

    // -------- 5/5: D+/D- polarity and skew/timing over an actual packet --------
    let title5 = "D+/D- polarity and timing";
    let line = match host.status_line() {
        Ok(l) => l,
        Err(_) => return fail(verbose, 5, title5, "STATUS failed during D+ and D- timing check"),
    };
    let expect_line = if matches!(cur_speed, UsbSpeed::Low1_5) { "D-" } else { "D+" };
    if line != expect_line {
        if line == "D+" || line == "D-" {
            return fail(
                verbose,
                5,
                title5,
                "idle D+ and D- are swapped relative to the configured pins (swapped)",
            );
        }
        return fail(verbose, 5, title5, "D+ and D- idle line invalid (skew or swapped)");
    }
    let mut desc = [0u8; 8];
    let setup = SetupPacket { bmRequestType: 0x80, bRequest: 6, wValue: 0x0100, wIndex: 0, wLength: 8 };
    host.rx_config(false, false).map_err(|_| ()).ok();
    let _ = host.sof(true);
    host.clear_rx();
    let res = host.control_sync(0, 8, setup, DataPhase::In(&mut desc));
    let _ = host.sof(false);
    match res {
        Ok(n) if n >= 8 && desc[0] >= 8 && desc[1] == 1 => {}
        Ok(_) => {
            return fail(
                verbose,
                5,
                title5,
                "GET_DESCRIPTOR response malformed: D+ and D- timing or swapping",
            );
        }
        Err(_) => {
            return fail(
                verbose,
                5,
                title5,
                "GET_DESCRIPTOR failed: D+ and D- timing skew (or swapped wires)",
            );
        }
    }
    pass(verbose, 5, title5);
    0
}
