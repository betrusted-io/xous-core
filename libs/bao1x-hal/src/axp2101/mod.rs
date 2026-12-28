//! Driver for the AXP2101 / TG28 PMIC used on the Dabao/baosec/baosor
//! boards.
//!
//! Voltage handling is done in integer millivolts internally; the public
//! API keeps `f32` volts for source compatibility with existing callers.
//!
//! Volts are rounded to the nearest millivolt and then floored onto the
//! regulator step grid. This matches the previous floating-point division
//! behavior exactly, except where the old code's `f32` truncation landed a
//! whole step low (e.g. encoding 0.7V onto a 100mV LDO produced code 1 =
//! 0.6V, and 1.8V on DCDC2/3's 20mV grid produced code 69 = 1.18V).

mod regs;

use arbitrary_int::{u4, u5};
use bao1x_api::*;
pub use regs::*;

/// Legacy names for the VBUS IRQ bits (status/en register bit 7 / 6).
pub const VBUS_INSERT_MASK: u8 = 1 << 7;
pub const VBUS_REMOVE_MASK: u8 = 1 << 6;

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum VbusIrq {
    None,
    Insert,
    Remove,
    InsertAndRemove,
}

/// From the raw u8 read back from the status register
impl From<u8> for VbusIrq {
    fn from(value: u8) -> Self {
        let status = IrqStatus1::new_with_raw_value(value);
        match (status.vinsert(), status.vremove()) {
            (false, false) => VbusIrq::None,
            (true, false) => VbusIrq::Insert,
            (false, true) => VbusIrq::Remove,
            (true, true) => VbusIrq::InsertAndRemove,
        }
    }
}

impl From<VbusIrq> for usize {
    fn from(v: VbusIrq) -> usize {
        match v {
            VbusIrq::None => 0,
            VbusIrq::Insert => 1,
            VbusIrq::Remove => 2,
            VbusIrq::InsertAndRemove => 3,
        }
    }
}

impl From<usize> for VbusIrq {
    fn from(v: usize) -> VbusIrq {
        match v {
            1 => VbusIrq::Insert,
            2 => VbusIrq::Remove,
            3 => VbusIrq::InsertAndRemove,
            _ => VbusIrq::None, // infallible: unknown values collapse to None
        }
    }
}

// Deriving this causes floating point converters to be included in the output
// which is +40k of code
// #[derive(Debug)]
pub struct Axp2101 {
    pub dcdc_ena: [bool; 5],
    pub fast_ramp: bool,
    pub force_ccm: bool,
    pub dcdc_v_dvm: [(f32, bool); 5],
    pub ldo_ena: [bool; 9],
    pub ldo_v: [f32; 9],
}

impl Axp2101 {
    pub fn new(i2c: &mut dyn I2cApi) -> Result<Axp2101, xous::Error> {
        let mut s = Axp2101 {
            dcdc_ena: [false; 5],
            fast_ramp: false,
            force_ccm: false,
            dcdc_v_dvm: [(0.0, false); 5],
            ldo_ena: [false; 9],
            ldo_v: [0.0; 9],
        };
        s.update(i2c)?;
        Ok(s)
    }

    pub fn update(&mut self, i2c: &mut dyn I2cApi) -> Result<(), xous::Error> {
        let mut buf = [0u8; REGMAP_END];
        i2c.i2c_read(AXP2101_DEV, 0x0, &mut buf, false)?;

        let dcdc_ena = DcdcEnable::new_with_raw_value(buf[REG_DCDC_ENA as usize]);
        for (i, ena) in self.dcdc_ena.iter_mut().enumerate() {
            *ena = dcdc_ena.en(i);
        }
        self.fast_ramp = dcdc_ena.fast_ramp();
        self.force_ccm = dcdc_ena.force_ccm();

        for (i, which) in WhichDcDc::ALL.iter().enumerate() {
            let (mv, dvm) = decode_dcdc(buf[(REG_DCDC1_V + *which as u8) as usize], *which);
            self.dcdc_v_dvm[i] = (mv as f32 / 1000.0, dvm);
        }

        let ldo_ena = LdoEnable::new_with_raw_value(buf[REG_LDO1_ENA as usize]);
        let dldo2_ena = Dldo2Enable::new_with_raw_value(buf[REG_LDO2_ENA as usize]);
        for (i, ldo) in WhichLdo::ALL.iter().enumerate() {
            self.ldo_ena[i] = if i < 8 { ldo_ena.en(i) } else { dldo2_ena.en() };
            let code = AldobldoVolt::new_with_raw_value(buf[(REG_ALDO1_V + i as u8) as usize]).code();
            self.ldo_v[i] = decode_ldo(code.value(), *ldo) as f32 / 1000.0;
        }
        Ok(())
    }

    pub fn set_dcdc(
        &mut self,
        i2c: &mut dyn I2cApi,
        setting: Option<(f32, bool)>,
        which: WhichDcDc,
    ) -> Result<(), xous::Error> {
        if let Some((voltage, dvm)) = setting {
            match encode_dcdc(voltage, dvm, which) {
                Some(raw) => {
                    self.dcdc_v_dvm[which as usize] = (voltage, dvm);
                    self.dcdc_ena[which as usize] = true;
                    i2c.i2c_write(AXP2101_DEV, REG_DCDC1_V + which as u8, &[raw]).map(|_| ())?;
                    i2c.i2c_write(AXP2101_DEV, REG_DCDC_ENA, &[self.encode_dcdc_ena()]).map(|_| ())
                }
                None => Err(xous::Error::InvalidLimit),
            }
        } else {
            self.dcdc_ena[which as usize] = false;
            i2c.i2c_write(AXP2101_DEV, REG_DCDC_ENA, &[self.encode_dcdc_ena()]).map(|_| ())
        }
    }

    pub fn get_dcdc(&mut self, which: WhichDcDc) -> Option<(f32, bool)> {
        if self.dcdc_ena[which as usize] { Some(self.dcdc_v_dvm[which as usize]) } else { None }
    }

    pub fn set_ldo(
        &mut self,
        i2c: &mut dyn I2cApi,
        setting: Option<f32>,
        which: WhichLdo,
    ) -> Result<(), xous::Error> {
        if let Some(voltage) = setting {
            match encode_ldo(voltage, which) {
                Some(raw) => {
                    self.ldo_v[which as usize] = voltage;
                    self.ldo_ena[which as usize] = true;
                    let ctl = self.encode_ldo_ena();
                    i2c.i2c_write(AXP2101_DEV, REG_ALDO1_V + which as u8, &[raw]).map(|_| ())?;
                    i2c.i2c_write(AXP2101_DEV, REG_LDO1_ENA, &ctl).map(|_| ())
                }
                None => Err(xous::Error::InvalidLimit),
            }
        } else {
            self.ldo_ena[which as usize] = false;
            let ctl = self.encode_ldo_ena();
            i2c.i2c_write(AXP2101_DEV, REG_LDO1_ENA, &ctl).map(|_| ())
        }
    }

    pub fn get_ldo(&mut self, which: WhichLdo) -> (f32, bool) {
        (self.ldo_v[which as usize], self.ldo_ena[which as usize])
    }

    fn encode_dcdc_ena(&self) -> u8 {
        DcdcEnable::builder()
            .with_en([
                self.dcdc_ena[0],
                self.dcdc_ena[1],
                self.dcdc_ena[2],
                self.dcdc_ena[3],
                self.dcdc_ena[4],
            ])
            .with_fast_ramp(self.fast_ramp)
            .with_force_ccm(self.force_ccm)
            .build()
            .raw_value()
    }

    fn encode_ldo_ena(&self) -> [u8; 2] {
        let mut ena = [false; 8];
        ena.copy_from_slice(&self.ldo_ena[0..8]);
        let lo = LdoEnable::builder().with_en(ena).build().raw_value();
        let hi = Dldo2Enable::builder().with_en(self.ldo_ena[8]).build().raw_value();
        [lo, hi]
    }

    /// This will clear all other IRQ sources except VBUS IRQ
    /// If we need to take more IRQ sources then this API will need to be refactored.
    pub fn setup_vbus_irq(&mut self, i2c: &mut dyn I2cApi, mode: VbusIrq) -> Result<(), xous::Error> {
        let enable1 = IrqEnable1::builder()
            .with_ponpe(false)
            .with_ponne(false)
            .with_ponlp(false)
            .with_ponsp(false)
            .with_bremove(false)
            .with_binsert(false)
            .with_vremove(matches!(mode, VbusIrq::Remove | VbusIrq::InsertAndRemove))
            .with_vinsert(matches!(mode, VbusIrq::Insert | VbusIrq::InsertAndRemove))
            .build();
        // ENABLE1 has the code we want to target, but the rest also needs to be cleared so
        // fill the values in with 0.
        i2c.i2c_write(AXP2101_DEV, REG_IRQ_ENABLE0, &[0, enable1.raw_value(), 0]).map(|_| ())?;

        // clear the status bits
        let mut status = [0u8; 3];
        i2c.i2c_read(AXP2101_DEV, REG_IRQ_STATUS0, &mut status, false)?;
        i2c.i2c_write(AXP2101_DEV, REG_IRQ_STATUS0, &status).map(|_| ())
    }

    pub fn get_vbus_irq_status(&self, i2c: &mut dyn I2cApi) -> Result<VbusIrq, xous::Error> {
        let mut buf = [0u8];
        i2c.i2c_read(AXP2101_DEV, REG_IRQ_STATUS1, &mut buf, false)?;
        Ok(VbusIrq::from(buf[0]))
    }

    /// This will clear all pending IRQs, regardless of the setup
    pub fn clear_vbus_irq_pending(&mut self, i2c: &mut dyn I2cApi) -> Result<(), xous::Error> {
        let data = VBUS_INSERT_MASK | VBUS_REMOVE_MASK;
        i2c.i2c_write(AXP2101_DEV, REG_IRQ_STATUS1, &[data]).map(|_| ())
    }

    pub fn set_pwm_mode(
        &mut self,
        i2c: &mut dyn I2cApi,
        which: WhichDcDc,
        always: bool,
    ) -> Result<(), xous::Error> {
        match which {
            WhichDcDc::Dcdc5 => Err(xous::Error::BadAddress),
            _ => {
                let mut buf = [0u8];
                i2c.i2c_read(AXP2101_DEV, REG_DCDC_PWM, &mut buf, false).map(|_| ())?;
                let mut pwm = DcdcPwm::new_with_raw_value(buf[0]);
                pwm.set_pwm(which as usize, always);
                i2c.i2c_write(AXP2101_DEV, REG_DCDC_PWM, &[pwm.raw_value()]).map(|_| ())
            }
        }
    }

    pub fn powerdown(&self, i2c: &mut dyn I2cApi) -> Result<(), xous::Error> {
        // soft-off + pwron-16s shutdown + off-discharge + reserved bit4
        // (0x35), same byte the previous driver wrote
        let comm = PmuCommon::builder()
            .with_soft_poweroff(true)
            .with_reset_system(false)
            .with_pwron_16s_shutdown(true)
            .with_pwrok_restart(false)
            .with_reserved_4(true)
            .with_off_discharge(true)
            .build();
        i2c.i2c_write(AXP2101_DEV, REG_PMU_COMMON, &[comm.raw_value()]).map(|_| ())
    }

    /// Bring-up / characterization sequence for the baosec-fused TG28.
    /// Each typed encoding is annotated with the raw byte it must produce;
    /// those bytes are the values validated on hardware, so edits to the
    /// builder fields must keep the annotated byte intact.
    pub fn debug(&mut self, i2c: &mut dyn I2cApi) {
        crate::println!("setting up for baosec fused");
        // set battery insert, vbus insert, and poweron pin as power on sources
        let pwron = PwronStatus::builder()
            .with_pon_pin(true) // 0x15
            .with_pon_irq(false)
            .with_pon_vbus(true)
            .with_pon_batv(false)
            .with_pon_battery(true)
            .with_pon_en_mode(false)
            .build();
        i2c.i2c_write(AXP2101_DEV, REG_PWRON, &[pwron.raw_value()]).unwrap();
        // set batfet to disable on pwroff
        let batfet = BatfetCtl::builder()
            .with_batfet_on_poweroff(false) // 0x00
            .build();
        i2c.i2c_write(AXP2101_DEV, REG_BATFET, &[batfet.raw_value()]).unwrap();
        // pwron 16s to shut the PMIC; pwrok-pull-low restarts; off-discharge on
        let comm = PmuCommon::builder()
            .with_soft_poweroff(false)
            .with_reset_system(false)
            .with_pwron_16s_shutdown(true)
            .with_pwrok_restart(false)
            .with_reserved_4(true) // 0x34
            .with_off_discharge(true)
            .build();
        i2c.i2c_write(AXP2101_DEV, REG_PMU_COMMON, &[comm.raw_value()]).unwrap();
        // level timings: irq 1.5s, offlevel 6s, onlevel 1s
        let levels = LevelTimes::builder()
            .with_onlevel(OnLevel::S1) // 0x16
            .with_offlevel(OffLevel::S6)
            .with_irqlevel(IrqLevel::S1500)
            .build();
        i2c.i2c_write(AXP2101_DEV, REG_LEVELTIMES, &[levels.raw_value()]).unwrap();
        crate::println!("misc regs set");

        crate::println!("Setting up charger");
        // general purpose off; die temp, sys v, vbus, ts, batt v on
        let adc = AdcEna::builder()
            .with_vbat_en(true) // 0x1F
            .with_ts_en(true)
            .with_vbus_en(true)
            .with_vsys_en(true)
            .with_tdie_en(true)
            .with_gpadc_en(false)
            .build();
        i2c.i2c_write(AXP2101_DEV, REG_ADC_ENA, &[adc.raw_value()]).unwrap();
        // gauge on, battery charge on, no watchdog, no button charger
        let modules = ModuleEn::builder()
            .with_watchdog_en(false) // 0x0A
            .with_charge_en(true)
            .with_btn_charge_en(false)
            .with_gauge_en(true)
            .build();
        i2c.i2c_write(AXP2101_DEV, REG_GAUGE_ON, &[modules.raw_value()]).unwrap();
        // ts affects charger, current source on with ADC, 50uA
        let ts = TsCtl::builder()
            .with_current(TsCurrent::uA50) // 0x06
            .with_source(TsSource::OnAdcEn)
            .with_ts_ext(false)
            .build();
        i2c.i2c_write(AXP2101_DEV, REG_TS_CTL, &[ts.raw_value()]).unwrap();
        // jeita enable
        let jeita = JeitaEn::builder().with_jeita_en(true).build(); // 0x01
        i2c.i2c_write(AXP2101_DEV, REG_JEITA_EN, &[jeita.raw_value()]).unwrap();
        // precharge - 25mA
        let iprechg = Iprechg::builder().with_code(u4::new(1)).build(); // 0x01
        i2c.i2c_write(AXP2101_DEV, REG_IPRECHG, &[iprechg.raw_value()]).unwrap();
        // charge - 75mA
        let icc = Icc::builder().with_code(u5::new(3)).build(); // 0x03
        i2c.i2c_write(AXP2101_DEV, REG_ICC, &[icc.raw_value()]).unwrap();
        // iterm - 25mA, termination detection on
        let iterm = Iterm::builder()
            .with_code(u4::new(1)) // 0x11
            .with_iterm_en(true)
            .build();
        i2c.i2c_write(AXP2101_DEV, REG_ITERM, &[iterm.raw_value()]).unwrap();
        // vterm - 4.2V
        let cv = ChargingVoltage::builder().with_cv(ChargeVoltage::V4200).build(); // 0x03
        i2c.i2c_write(AXP2101_DEV, REG_CV, &[cv.raw_value()]).unwrap();
        // charger safety - timers slowed down with DPM, 8 hour charge-done
        // safety enabled, 60 minute precharge safety enabled
        let chgsafe = ChargeSafety::builder()
            .with_prechg_timer(PrechgTimer::M60) // 0xD6
            .with_prechg_timer_en(true)
            .with_done_timer(DoneTimer::H8)
            .with_done_timer_en(true)
            .with_timer_slow_dpm(true)
            .build();
        i2c.i2c_write(AXP2101_DEV, REG_CHGSAFE, &[chgsafe.raw_value()]).unwrap();
        crate::println!("Charger setup done");

        let mut buf = [0u8, 0u8];
        let measurements = [("VBAT", REG_VBAT_H), ("VBUS", REG_VBUS_H), ("VSYS", REG_VSYS_H)];
        for (name, offset) in measurements {
            i2c.i2c_read(AXP2101_DEV, offset, &mut buf, false).unwrap();
            let v: u32 = (((buf[0] as u32) & 0x3F) << 8) | buf[1] as u32;
            crate::println!("{}: {}.{}V", name, v / 1000, v % 1000);
        }
        i2c.i2c_read(AXP2101_DEV, REG_TS_H, &mut buf, false).unwrap();
        let v: u32 = (((buf[0] as u32) & 0x3F) << 8) | buf[1] as u32;
        crate::println!("TS code: {:x} units", v);

        i2c.i2c_read(AXP2101_DEV, REG_TDIE_H, &mut buf, false).unwrap();
        let v: u32 = (((buf[0] as u32) & 0x3F) << 8) | buf[1] as u32;
        crate::println!("Die temp: {}C", 22 + (7274 - v) / 20);

        i2c.i2c_read(AXP2101_DEV, REG_SOC, &mut buf[0..1], false).unwrap();
        crate::println!("SOC: {}%", buf[0]);

        crate::println!("rbk confirmation");
        let mut confirmation = [0u8; REGMAP_END];
        i2c.i2c_read(AXP2101_DEV, 0, &mut confirmation, false).unwrap();
        for (i, &val) in confirmation.iter().enumerate() {
            if i % 16 == 0 {
                crate::println!("");
            }
            crate::print!("{:02x} ", val);
        }
        crate::println!("");
    }
}

/// Encode a DCDC target voltage (and DVM flag) to the register byte for
/// that rail. Returns `None` if the voltage is outside the programmable
/// range of the rail.
pub fn encode_dcdc(v: f32, dvm: bool, which: WhichDcDc) -> Option<u8> {
    let mv = volts_to_mv(v);
    let code: u8 = match which {
        WhichDcDc::Dcdc1 => {
            if !(1500..=3400).contains(&mv) {
                return None;
            }
            ((mv - 1500) / 100) as u8
        }
        WhichDcDc::Dcdc2 | WhichDcDc::Dcdc3 => mid_rail_code(mv, 1540)?,
        WhichDcDc::Dcdc4 => mid_rail_code(mv, 1840)?,
        WhichDcDc::Dcdc5 => {
            if !(1400..=3700).contains(&mv) {
                return None;
            }
            ((mv - 1400) / 100) as u8
        }
    };
    // Byte-for-byte parity with the previous driver on purpose: it OR'd
    // `dvm` into bit 7 for DCDC1 only (a reserved, read-as-zero bit there)
    // and silently dropped the flag for DCDC2/DCDC3 where the DVM control
    // actually lives (REG 83h/84h bit 7). The factory-readback dump in the
    // legacy source confirms DVM was never enabled in shipping images
    // (REG83 = 0x28 with dvm=true), so turning DVM on now would alter the
    // DVFS ramp behavior of the core rail without hardware validation.
    // decode_dcdc still reports bit 7 so callers see true register state.
    let dvm_bit = if matches!(which, WhichDcDc::Dcdc1) && dvm { 0x80 } else { 0 };
    Some(code | dvm_bit)
}

/// Convert volts to integer millivolts, rounded to the nearest mV.
/// Uses the add-then-truncate trick instead of `f32::round` because the
/// float-intrinsic routines are not linked in the loader/boot targets;
/// all voltages here are positive and far smaller than 2^24 mV, so the
/// result is exact for any value a caller can construct.
fn volts_to_mv(v: f32) -> i32 { (v * 1000.0 + 0.5) as i32 }
/// 0.5..1.2V @ 10mV steps (codes 0..=70), 1.22V..hi_mv @ 20mV steps
/// (codes 71..). Voltages inside the (1.20, 1.22) gap snap to the closer
/// grid point.
fn mid_rail_code(mv: i32, hi_mv: i32) -> Option<u8> {
    if mv < 500 || mv > hi_mv {
        return None;
    }
    let code = if mv <= 1200 {
        (mv - 500) / 10
    } else if mv >= 1220 {
        71 + (mv - 1220) / 20
    } else if (mv - 1200) > (1220 - mv) {
        71
    } else {
        70
    };
    Some(code as u8)
}

/// Decode a DCDC register byte into (millivolts, bit-7/"dvm" flag).
///
/// The millivolt scale follows the datasheet for every rail. (The previous
/// parser applied the mid-rail scale `0.5V + code*step` to the 20mV range
/// without the 1.22V table offset, and used it for DCDC5 entirely, so any
/// rail above ~1.2V was decoded up to a volt wrong.) `dvm` is bit 7 for
/// all rails, mirroring the legacy parser; the bit is only functional on
/// DCDC2/DCDC3.
pub fn decode_dcdc(d: u8, which: WhichDcDc) -> (i32, bool) {
    let dvm = (d & 0x80) != 0;
    match which {
        WhichDcDc::Dcdc1 => (1500 + 100 * (d & 0x3F) as i32, dvm),
        WhichDcDc::Dcdc2 | WhichDcDc::Dcdc3 | WhichDcDc::Dcdc4 => (mid_rail_mv(d & 0x7F), dvm),
        WhichDcDc::Dcdc5 => (1400 + 100 * (d & 0x3F) as i32, dvm),
    }
}

fn mid_rail_mv(code: u8) -> i32 {
    if code <= 70 { 500 + 10 * code as i32 } else { 1220 + 20 * (code as i32 - 71) }
}

/// Encode an LDO target voltage to the register byte. Returns `None` when
/// the voltage is outside the rail's programmable range.
pub fn encode_ldo(v: f32, which: WhichLdo) -> Option<u8> {
    let mv = volts_to_mv(v);
    let (max_mv, step_mv) = match which {
        // CPUSLDO and DLDO2: 500..1400mV @ 50mV (max code 18 = 1.40V)
        WhichLdo::Cpusldo1 | WhichLdo::Dldo2 => (1400, 50),
        // DLDO1: datasheet marks code 29 reserved, but the range validated
        // on hardware (and accepted by the previous driver) is up to 3.4V
        WhichLdo::Dldo1 => (3400, 100),
        // ALDO1..4, BLDO1..2: 500..3500mV @ 100mV (max code 30 = 3.5V)
        _ => (3500, 100),
    };
    if mv < 500 || mv > max_mv {
        return None;
    }
    Some(((mv - 500) / step_mv) as u8)
}

/// Decode an LDO code into millivolts.
pub fn decode_ldo(code: u8, which: WhichLdo) -> i32 {
    let step_mv = match which {
        WhichLdo::Cpusldo1 | WhichLdo::Dldo2 => 50,
        _ => 100,
    };
    500 + step_mv * code as i32
}
