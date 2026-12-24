//! BIO transport for the real Baochip-1x BIO (HAL service + mapped FIFOs/SFRs).

use crate::proto::PinsConfig;
use crate::transport::BioTransport;
use bao1x_api::bio::*;
use bao1x_api::bio_resources::*;
use bao1x_hal::bio::{Bio, CoreCsr};
use bao1x_api::iox::{IoxDir, IoxDriveStrength, IoxEnable, IoxFunction, IoxPort, IoxValue, IoSetup};

#[path = "../bio/usb_host/usb_host.rs"]
mod usb_host_fw;
#[path = "../bio/usb_edge/usb_edge.rs"]
mod usb_edge_fw;
#[path = "../bio/usb_rx/usb_rx.rs"]
mod usb_rx_fw;

pub const PIN_DP: u8 = 18;
pub const PIN_DM: u8 = 17;
pub const PIN_DIR: u8 = 23;
// Device VBUS switch on the Dabao fixture: BIO pin 19 corresponds to IOX
// PC3, active low.  This pin is deliberately NOT part of the BIO host
// firmware or PINS command; Xous drives it through IOX GPIO as a power-policy
// primitive.  Set HAS_PWR_SWITCH=false on boards with always-on VBUS.
pub const PIN_PWR: u8 = 19;
pub const HAS_PWR_SWITCH: bool = true;

use utralib::utra::bio_bdma::{
    SFR_EVENT_STATUS, SFR_FLEVEL, SFR_RXF0, SFR_RXF1, SFR_RXF2, SFR_RXF3,
    SFR_TXF0, SFR_TXF1, SFR_TXF2, SFR_TXF3,
};


fn reg_read(csr: &CoreCsr, reg: utralib::Register) -> u32 {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    unsafe { (csr.csr.base() as *mut u32).add(reg.offset()).read_volatile() }
}

fn reg_write(csr: &CoreCsr, reg: utralib::Register, val: u32) {
    unsafe { (csr.csr.base() as *mut u32).add(reg.offset()).write_volatile(val) };
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

struct PowerGpio {
    port: IoxPort,
    pin: u8,
    active_high: bool,
    iox: bao1x_api::IoxHal,
}

impl PowerGpio {
    fn from_bio_pin(bio_pin: u8, active_high: bool) -> Self {
        let (port, pin) = if bio_pin >= 16 {
            (IoxPort::PC, bio_pin - 16)
        } else {
            (IoxPort::PB, bio_pin)
        };
        let iox = bao1x_api::IoxHal::new();
        // Latch the off level before enabling the output so an active-low
        // switch does not glitch on at boot.
        let off = if active_high { IoxValue::Low } else { IoxValue::High };
        iox.set_gpio_pin_value(port, pin, off);
        iox.setup_pin(
            port,
            pin,
            Some(IoxDir::Output),
            Some(IoxFunction::Gpio),
            None,
            Some(IoxEnable::Disable),
            Some(IoxEnable::Disable),
            Some(IoxDriveStrength::Drive12mA),
        );
        Self { port, pin, active_high, iox }
    }

    fn set(&self, on: bool) {
        let level = if on == self.active_high { IoxValue::High } else { IoxValue::Low };
        self.iox.set_gpio_pin_value(self.port, self.pin, level);
    }
}

pub struct XousBioTransport {
    tt: ticktimer::Ticktimer,
    bio: Bio,
    _grant: ResourceGrant,
    _handles: Vec<CoreHandle>,
    csrs: Vec<CoreCsr>,
    power: Option<PowerGpio>,
}

impl XousBioTransport {
    pub fn new(pins: PinsConfig) -> Result<Self, String> {
        let mut bio = Bio::new();
        let spec = ResourceSpec::new("usb-bao1x-host")
            .specific_core(BioCore::Core0)
            .specific_core(BioCore::Core1)
            .specific_core(BioCore::Core3)
            .fifo(Fifo::Fifo0)
            .fifo(Fifo::Fifo1)
            .fifo(Fifo::Fifo2)
            .fifo(Fifo::Fifo3)
            .pin(pins.dp)
            .pin(pins.dm)
            .pin(pins.dir);
        let grant = bio
            .claim_resources(&spec)
            .map_err(|e| format!("claim BIO resources: {e:?}"))?;

        // Three-core USB host: core 0 owns the bus timeline and TX, core 1
        // polls both data pins and emits FIFO2 edge records, and core 3
        // decodes them into packets/verdicts.  Core 2 stays free for other
        // BIO users.
        let host_code = usb_host_fw::usb_host_bio_code();
        let edge_code = usb_edge_fw::usb_edge_bio_code();
        let rx_code = usb_rx_fw::usb_rx_bio_code();

        bio.init_core(
            BioCore::Core0,
            host_code,
            CoreConfig { clock_mode: ClockMode::TargetFreqFrac(12_000_000) },
        )
        .map_err(|e| format!("init core0: {e:?}"))?;
        bio.init_core(
            BioCore::Core3,
            rx_code,
            CoreConfig { clock_mode: ClockMode::FixedDivider(0, 0) },
        )
        .map_err(|e| format!("init core3: {e:?}"))?;
        bio.init_core(
            BioCore::Core1,
            edge_code,
            CoreConfig { clock_mode: ClockMode::FixedDivider(0, 0) },
        )
        .map_err(|e| format!("init core1: {e:?}"))?;

        let pin_mask = (1u32 << pins.dp) | (1u32 << pins.dm) | (1u32 << pins.dir);
        let mut io = IoConfig::default();
        io.mapped = pin_mask;
        io.i_inv = (1u32 << pins.dp) | (1u32 << pins.dm);
        io.sync_bypass = 0;
        io.o_inv = 0;
        io.oe_inv = 0;
        io.snap_inputs = None;
        io.snap_outputs = None;
        bio.setup_io_config(io).map_err(|e| format!("setup_io_config: {e:?}"))?;

        // Disable the IOX pad pull-ups (they corrupt the USB bus), slow slew,
        // and use a stronger output driver for the full-speed edge rate.
        let iox = bao1x_api::IoxHal::new();
        for pin in [pins.dp, pins.dm, pins.dir] {
            let (port, p) = if pin >= 16 { (IoxPort::PC, pin - 16) } else { (IoxPort::PB, pin) };
            iox.setup_pin(
                port,
                p,
                None,
                Some(IoxFunction::AF1),
                None,
                Some(IoxEnable::Disable),
                Some(IoxEnable::Disable),
                Some(IoxDriveStrength::Drive12mA),
            );
        }
        let power = if HAS_PWR_SWITCH {
            Some(PowerGpio::from_bio_pin(PIN_PWR, false))
        } else {
            None
        };

        // FIFO triggers, matching the bios-sim setup:
        //  fifo0 level>0, fifo1 level<8, fifo2 level>0, fifo3 level<8.
        let trig = |fifo: Fifo, level: u8, less: bool, greater: bool| FifoEventConfig {
            which: fifo,
            trigger_slot: TriggerSlot::new_with_raw_value(0),
            level: FifoLevel::new_with_raw_value(level),
            trigger_less_than: less,
            trigger_greater_than: greater,
            trigger_equal_to: false,
        };
        bio.setup_fifo_event_triggers(trig(Fifo::Fifo0, 0, false, true))
            .map_err(|e| format!("fifo0 trigger: {e:?}"))?;
        bio.setup_fifo_event_triggers(trig(Fifo::Fifo1, 8, true, false))
            .map_err(|e| format!("fifo1 trigger: {e:?}"))?;
        bio.setup_fifo_event_triggers(trig(Fifo::Fifo2, 0, false, true))
            .map_err(|e| format!("fifo2 trigger: {e:?}"))?;
        bio.setup_fifo_event_triggers(trig(Fifo::Fifo3, 8, true, false))
            .map_err(|e| format!("fifo3 trigger: {e:?}"))?;

        let mut handles = Vec::new();
        let mut csrs = Vec::new();
        for fifo in [Fifo::Fifo0, Fifo::Fifo1, Fifo::Fifo2, Fifo::Fifo3] {
            let h = unsafe { bio.get_core_handle(fifo) }
                .map_err(|e| format!("get_core_handle: {e:?}"))?
                .ok_or_else(|| "BIO FIFO handle unavailable".to_string())?;
            csrs.push(CoreCsr::from_handle(&h));
            handles.push(h);
        }

        bio.set_core_state([
            CoreRunSetting::Start,
            CoreRunSetting::Start,
            CoreRunSetting::Unchanged,
            CoreRunSetting::Start,
        ])
        .map_err(|e| format!("start BIO cores: {e:?}"))?;

        Ok(Self { tt: ticktimer::Ticktimer::new().unwrap(), bio, _grant: grant, _handles: handles, csrs, power })
    }

    pub fn debug_state(&self) -> String {
        format!(
            "flevel={:#06x} extclock={:#08x} ctrl={:#05x} event={:#08x} dbg={:x},{:x},{:x},{:x} qdiv0={:#010x} elevel={:#x} etype={:#x} config={:#x} padout={:#010x} padoe={:#010x} pc={:#06x}",
            reg_read(&self.csrs[0], SFR_FLEVEL) & 0xffff,
            self.bio.extclock() & 0xffffff,
            self.bio.ctrl() & 0xfff,
            self.bio.event_status(),
            self.bio.debug_word(BioCore::Core0),
            self.bio.debug_word(BioCore::Core1),
            self.bio.debug_word(BioCore::Core2),
            self.bio.debug_word(BioCore::Core3),
            self.bio.peek_sfr(20),
            self.bio.peek_sfr(12),
            self.bio.peek_sfr(13),
            self.bio.peek_sfr(2),
            self.bio.peek_sfr(0x84 / 4),
            self.bio.peek_sfr(0x88 / 4),
            0,
        )
    }
}

impl BioTransport for XousBioTransport {
    fn set_device_power(&self, on: bool) -> Result<(), String> {
        if let Some(p) = &self.power {
            p.set(on);
        }
        Ok(())
    }
    fn flevel(&self) -> u32 { reg_read(&self.csrs[0], SFR_FLEVEL) & 0xFFFF }

    fn fifo_write(&self, bank: u8, words: &[u32]) {
        let b = bank as usize;
        if b >= self.csrs.len() {
            return;
        }
        let reg = match b {
            0 => SFR_TXF0,
            1 => SFR_TXF1,
            2 => SFR_TXF2,
            _ => SFR_TXF3,
        };
        for &w in words {
            reg_write(&self.csrs[b], reg, w);
        }
    }

    fn fifo_read(&self, bank: u8, n: u32) -> Vec<u32> {
        let b = bank as usize;
        if b >= self.csrs.len() {
            return Vec::new();
        }
        let reg = match b {
            0 => SFR_RXF0,
            1 => SFR_RXF1,
            2 => SFR_RXF2,
            _ => SFR_RXF3,
        };
        let mut out = Vec::with_capacity(n as usize);
        for _ in 0..n {
            out.push(reg_read(&self.csrs[b], reg));
        }
        out
    }

    fn run_cycles(&self, cycles: u32) {
        // Yield so the cooperative Xous scheduler also runs the console/log
        // services while the BIO cores finish their work in hardware.
        xous::yield_slice();
        let n = (cycles / 64).max(1);
        let mut sink = 0u32;
        for _ in 0..n {
            sink ^= reg_read(&self.csrs[0], SFR_EVENT_STATUS);
        }
        core::hint::black_box(sink);
    }

    fn set_core0_clock_hz(&self, hz: u32) {
        // Only core 0's divider changes; the HAL op preserves EXTCLOCK
        // (edge cores 1/2) for all other cores.
        self.bio.set_core_clock_hz(BioCore::Core0, hz);
    }

    fn model_command(&self, _cmd: &str) -> Option<String> { None }

    fn wait_ns(&self, ns: u64) {
        if ns >= 1_000_000 {
            let _ = self.tt.sleep_ms(((ns + 999_999) / 1_000_000) as usize);
        } else {
            self.run_cycles(((ns * 7) / 10).max(1) as u32);
        }
    }

    fn sfr_extclock(&self) -> Option<u32> { Some(self.bio.extclock() & 0xFFFFFF) }
    fn is_hardware(&self) -> bool { true }
    fn now_ms(&self) -> u64 { self.tt.elapsed_ms() }
    fn debug_pcs(&self) -> String {
        format!("{:x},{:x},{:x},{:x}",
            self.bio.debug_word(BioCore::Core0), self.bio.debug_word(BioCore::Core1),
            self.bio.debug_word(BioCore::Core2), self.bio.debug_word(BioCore::Core3))
    }
}
