//! Drive the BIO USB host firmware against bio-sim using cotton-usb-host.

use usb_bao1x_host::buscheck::run_bus_check;
use usb_bao1x_host::controller::{speed_hz, Bao1xHost};
use usb_bao1x_host::demo::run_demo;
use usb_bao1x_host::proto::PinsConfig;
use usb_bao1x_host::sim_transport::SimTransport;
use usb_bao1x_host::{BioTransport, UsbSpeed};

fn usage() -> ! {
    eprintln!(
        "usage: bio-sim-host --addr HOST:PORT --speed full|low [--check] [--pins dp,dm,dir]\n\
         \x20                 [--no-invert] [--dir-high] [--model CMD]...\n\
         \x20                 [--faults] [--debug]"
    );
    std::process::exit(2);
}

fn parse_pins(s: &str) -> PinsConfig {
    let p: Vec<u8> = s.split(',').filter_map(|x| x.trim().parse().ok()).collect();
    if p.len() != 3 {
        usage();
    }
    PinsConfig {
        dp: p[0],
        dm: p[1],
        dir: p[2],
        dir_high: false,
        inverted: true,
    }
}

fn main() {
    let mut addr: Option<String> = None;
    let mut speed = UsbSpeed::Full12;
    let mut check = false;
    let mut pins = PinsConfig {
        dp: 18,
        dm: 17,
        dir: 23,
        dir_high: false,
        inverted: true,
    };
    let mut dir_high = false;
    let mut no_invert = false;
    let mut models: Vec<String> = Vec::new();
    let mut faults = false;
    let mut debug = false;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--addr" => {
                i += 1;
                addr = args.get(i).cloned();
            }
            "--speed" => {
                i += 1;
                speed = match args.get(i).map(String::as_str) {
                    Some("low") => UsbSpeed::Low1_5,
                    Some("full") => UsbSpeed::Full12,
                    _ => usage(),
                };
            }
            "--check" => check = true,
            "--pins" => {
                i += 1;
                pins = args.get(i).map(|s| parse_pins(s)).unwrap_or_else(|| usage());
            }
            "--dir-high" => dir_high = true,
            "--no-invert" => no_invert = true,
            "--model" => {
                i += 1;
                models.push(args.get(i).cloned().unwrap_or_else(|| usage()));
            }
            "--faults" => faults = true,
            "--debug" => debug = true,
            "--help" | "-h" => usage(),
            _ => usage(),
        }
        i += 1;
    }
    let addr = addr.unwrap_or_else(|| usage());
    pins.dir_high = dir_high;
    pins.inverted = !no_invert;
    if faults {
        debug = true;
    }

    let transport = match SimTransport::connect(&addr) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let host = Bao1xHost::new(transport, pins, debug);
    if debug {
        eprintln!("[host] initial speed {} hz={}", if matches!(speed, UsbSpeed::Full12) { "full" } else { "low" }, speed_hz(speed));
    }
    for m in &models {
        let r = host.model_command(m);
        if debug {
            eprintln!("[host] model '{m}' -> {:?}", r);
        }
    }
    if check {
        let rc = run_bus_check(&host, speed);
        host.transport().run_cycles(1000);
        std::process::exit(rc);
    }
    match run_demo(&host, speed) {
        Ok(()) => {
            host.transport().run_cycles(500);
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("FAIL: {e}");
            host.transport().run_cycles(500);
            std::process::exit(1);
        }
    }
}
