//! Register map for the AXP2101 / TG28 PMIC (the same die, marketed under two
//! names). Bit layouts follow the TG28 datasheet (TG28_Datasheet_V1.0); where
//! the datasheet leaves a voltage scale undefined or contradicts field widths
//! (DCDC1 code map, ALDO/DLDO maximum codes) the map follows the ranges that
//! have been verified on the Dabao/baosec hardware.
//!
//! All register structs are `bitbybit` bitfields over `u8`, are `Copy`, and
//! work in const contexts. They are zero-cost views over the raw bytes:
//! use `X::new_with_raw_value(byte)` to decode and `.raw_value()` to encode.
//!
//! Extracted by qwen3.8-flash-next-unsloth-ud-q5_xl in omp from the datasheet
//! and Linux reference code

use arbitrary_int::{u2, u3, u4, u5, u6, u7};
use bitbybit::{bitenum, bitfield};

/// I2C slave address of the PMIC.
pub const AXP2101_DEV: u8 = 0x34;

/// Size of the register file; also the maximum burst-read extent that is
/// guaranteed not to wrap the register pointer.
pub const REGMAP_END: usize = 0xb0;

// ---------------------------------------------------------------------------
// Register addresses
// ---------------------------------------------------------------------------

pub const REG_PMU_STATUS1: u8 = 0x00;
pub const REG_PMU_STATUS2: u8 = 0x01;
/// 0x04..=0x07 DATA_BUFFER0..3
pub const REG_DATA_BUFFER: u8 = 0x04;
pub const REG_PMU_COMMON: u8 = 0x10;
pub const REG_BATFET: u8 = 0x12;
pub const REG_DIE_TEMP: u8 = 0x13;
pub const REG_VSYS_MIN: u8 = 0x14;
pub const REG_VINDPM: u8 = 0x15;
pub const REG_IIN_LIM: u8 = 0x16;
pub const REG_GAUGE_RESET: u8 = 0x17;
pub const REG_GAUGE_ON: u8 = 0x18;
pub const REG_WATCHDOG: u8 = 0x19;
pub const REG_LBAT_THRESH: u8 = 0x1A;
pub const REG_PWRON: u8 = 0x20;
pub const REG_PWROFF: u8 = 0x21;
pub const REG_PWROFF_EN: u8 = 0x22;
pub const REG_DCDC_PWROFF_EN: u8 = 0x23;
pub const REG_VOFF_THRESH: u8 = 0x24;
pub const REG_PWROK_SEQ: u8 = 0x25;
pub const REG_SLEEP_WAKE: u8 = 0x26;
pub const REG_LEVELTIMES: u8 = 0x27;
pub const REG_FASTPWRON0: u8 = 0x28;
pub const REG_FASTPWRON1: u8 = 0x29;
pub const REG_FASTPWRON2: u8 = 0x2A;
pub const REG_FASTPWRON3: u8 = 0x2B;
pub const REG_ADC_ENA: u8 = 0x30;
/// high/low byte pairs follow this base: +0/+1 vbat, +2/+3 ts, +4/+5 vbus,
/// +6/+7 vsys, +8/+9 tdie
pub const REG_VBAT_H: u8 = 0x34;
pub const REG_TS_H: u8 = 0x36;
pub const REG_VBUS_H: u8 = 0x38;
pub const REG_VSYS_H: u8 = 0x3A;
pub const REG_TDIE_H: u8 = 0x3C;
pub const REG_IRQ_ENABLE0: u8 = 0x40;
pub const REG_IRQ_ENABLE1: u8 = 0x41;
pub const REG_IRQ_ENABLE2: u8 = 0x42;
pub const REG_IRQ_STATUS0: u8 = 0x48;
pub const REG_IRQ_STATUS1: u8 = 0x49;
pub const REG_IRQ_STATUS2: u8 = 0x4A;
pub const REG_TS_CTL: u8 = 0x50;
pub const REG_TS_HYSL2H: u8 = 0x52;
pub const REG_TS_HYSH2L: u8 = 0x53;
pub const REG_VLTF_CHG: u8 = 0x54;
pub const REG_VHTF_CHG: u8 = 0x55;
pub const REG_VLTF_WORK: u8 = 0x56;
pub const REG_VHTF_WORK: u8 = 0x57;
pub const REG_JEITA_EN: u8 = 0x58;
pub const REG_JEITA_CV: u8 = 0x59;
pub const REG_JEITA_COOL: u8 = 0x5A;
pub const REG_JEITA_WARM: u8 = 0x5B;
pub const REG_IPRECHG: u8 = 0x61;
pub const REG_ICC: u8 = 0x62;
pub const REG_ITERM: u8 = 0x63;
pub const REG_CV: u8 = 0x64;
pub const REG_TREG: u8 = 0x65;
pub const REG_CHGSAFE: u8 = 0x67;
pub const REG_BAT_DETECT: u8 = 0x68;
pub const REG_CHGLED: u8 = 0x69;
pub const REG_BTN_CV: u8 = 0x6A;
pub const REG_DCDC_ENA: u8 = 0x80;
pub const REG_DCDC_PWM: u8 = 0x81;
pub const REG_DCDC1_V: u8 = 0x82;
pub const REG_DCDC2_V: u8 = 0x83;
pub const REG_DCDC3_V: u8 = 0x84;
pub const REG_DCDC4_V: u8 = 0x85;
pub const REG_DCDC5_V: u8 = 0x86;
pub const REG_LDO1_ENA: u8 = 0x90;
pub const REG_LDO2_ENA: u8 = 0x91;
pub const REG_ALDO1_V: u8 = 0x92;
pub const REG_ALDO2_V: u8 = 0x93;
pub const REG_ALDO3_V: u8 = 0x94;
pub const REG_ALDO4_V: u8 = 0x95;
pub const REG_BLDO1_V: u8 = 0x96;
pub const REG_BLDO2_V: u8 = 0x97;
pub const REG_CPUSLDO_V: u8 = 0x98;
pub const REG_DLDO1_V: u8 = 0x99;
pub const REG_DLDO2_V: u8 = 0x9A;
pub const REG_BAT_PARAM: u8 = 0xA1;
pub const REG_GAUGE_CTL: u8 = 0xA2;
pub const REG_SOC: u8 = 0xA4;

// ---------------------------------------------------------------------------
// Common enums
// ---------------------------------------------------------------------------

/// Charge termination voltage selector (REG 64h[2:0]).
#[bitenum(u3, exhaustive = false)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChargeVoltage {
    V5000 = 0b000,
    V4000 = 0b001,
    V4100 = 0b010,
    V4200 = 0b011,
    V4350 = 0b100,
    V4400 = 0b101,
}

/// Which buck regulator. Discriminant is the bit index used by the enable,
/// force-PWM and OVP/UVP masks; DCDC1..4 are programmed at REG 82h + idx,
/// DCDC5 at REG 86h.
#[repr(usize)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
pub enum WhichDcDc {
    Dcdc1 = 0,
    Dcdc2 = 1,
    Dcdc3 = 2,
    Dcdc4 = 3,
    Dcdc5 = 4,
}

impl WhichDcDc {
    pub const ALL: [WhichDcDc; 5] =
        [WhichDcDc::Dcdc1, WhichDcDc::Dcdc2, WhichDcDc::Dcdc3, WhichDcDc::Dcdc4, WhichDcDc::Dcdc5];
}

impl From<usize> for WhichDcDc {
    fn from(value: usize) -> Self {
        match value {
            0 => Self::Dcdc1,
            1 => Self::Dcdc2,
            2 => Self::Dcdc3,
            3 => Self::Dcdc4,
            4 => Self::Dcdc5,
            _ => panic!("bad WhichDcDc"),
        }
    }
}

/// Which LDO. Discriminant is the index into the voltage registers (REG 92h +
/// idx) and the enable bit index (REG 90h bits 0..=7, REG 91h bit 0 for
/// Dldo2).
#[repr(usize)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
pub enum WhichLdo {
    Aldo1 = 0,
    Aldo2 = 1,
    Aldo3 = 2,
    Aldo4 = 3,
    Bldo1 = 4,
    Bldo2 = 5,
    Cpusldo1 = 6,
    Dldo1 = 7,
    Dldo2 = 8,
}

impl WhichLdo {
    pub const ALL: [WhichLdo; 9] = [
        WhichLdo::Aldo1,
        WhichLdo::Aldo2,
        WhichLdo::Aldo3,
        WhichLdo::Aldo4,
        WhichLdo::Bldo1,
        WhichLdo::Bldo2,
        WhichLdo::Cpusldo1,
        WhichLdo::Dldo1,
        WhichLdo::Dldo2,
    ];
}

impl From<usize> for WhichLdo {
    fn from(value: usize) -> Self {
        match value {
            0 => Self::Aldo1,
            1 => Self::Aldo2,
            2 => Self::Aldo3,
            3 => Self::Aldo4,
            4 => Self::Bldo1,
            5 => Self::Bldo2,
            6 => Self::Cpusldo1,
            7 => Self::Dldo1,
            8 => Self::Dldo2,
            _ => panic!("bad WhichLdo"),
        }
    }
}

// ---------------------------------------------------------------------------
// 0x00, 0x01: status
// ---------------------------------------------------------------------------

/// REG 00h: PMU status1
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct PmuStatus1 {
    /// VBUS is present and good
    #[bit(5, r)]
    pub vbus_good: bool,
    /// BATFET state: true = open (system connected to battery)
    #[bit(4, r)]
    pub batfet: bool,
    /// battery present
    #[bit(3, r)]
    pub battery_present: bool,
    /// battery is in Active Mode (false = Normal)
    #[bit(2, r)]
    pub battery_active: bool,
    /// charger is in thermal regulation
    #[bit(1, r)]
    pub thermal_reg: bool,
    /// input is in current limit state
    #[bit(0, r)]
    pub current_limit: bool,
}

/// Battery current direction (REG 01h[6:5])
#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
pub enum CurrentDirection {
    Standby = 0b00,
    Charging = 0b01,
    Discharging = 0b10,
    Reserved = 0b11,
}

/// Charger state machine (REG 01h[2:0])
#[bitenum(u3, exhaustive = false)]
#[derive(Debug, PartialEq, Eq)]
pub enum ChargeStatus {
    Trickle = 0b000,
    Precharge = 0b001,
    ConstantCurrent = 0b010,
    ConstantVoltage = 0b011,
    Done = 0b100,
    NotCharging = 0b101,
}

/// REG 01h: PMU status2
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct PmuStatus2 {
    /// battery current direction
    #[bits(5..=6, r)]
    pub current_dir: CurrentDirection,
    /// system power-on indication
    #[bit(4, r)]
    pub system_on: bool,
    /// input is in VINDPM (voltage limiting)
    #[bit(3, r)]
    pub vindpm: bool,
    /// charging state machine
    #[bits(0..=2, r)]
    pub charge_status: Option<ChargeStatus>,
}

// ---------------------------------------------------------------------------
// 0x10..0x1A: system configuration
// ---------------------------------------------------------------------------

/// REG 10h: PMU common configuration
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct PmuCommon {
    /// soft PWROFF: writing 1 shuts the PMIC down (self-clearing)
    #[bit(0, rw)]
    pub soft_poweroff: bool,
    /// restart the SoC system: POWOFF/POWON and reset the related registers
    /// (self-clearing)
    #[bit(1, rw)]
    pub reset_system: bool,
    /// PWRON held 16s shuts the PMIC down
    #[bit(2, rw)]
    pub pwron_16s_shutdown: bool,
    /// pulling the PWROK pin low restarts the system
    #[bit(3, rw)]
    pub pwrok_restart: bool,
    /// undocumented bit, RW with reset default 1; keep it set on
    /// full-register writes to avoid changing behavior
    #[bit(4, rw)]
    pub reserved_4: bool,
    /// internal off-discharge enable for DCDC & LDO & SWITCH
    #[bit(5, rw)]
    pub off_discharge: bool,
}

/// REG 12h: BATFET control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct BatfetCtl {
    /// BATFET stays enabled during POWER-OFF while on battery only
    #[bit(3, rw)]
    pub batfet_on_poweroff: bool,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
pub enum DieOtpLevel {
    T115 = 0b00,
    T125 = 0b01,
    T135 = 0b10,
    Reserved = 0b11,
}

/// REG 13h: die temperature control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct DieTempCtl {
    /// die temperature detection enable
    #[bit(0, rw)]
    pub tdie_en: bool,
    /// over-temperature protection level 1
    #[bits(1..=2, rw)]
    pub otp_level: DieOtpLevel,
}

/// REG 14h: minimum system voltage control (linear charger Vsys DPM).
/// Vsys_min = 4.1V + code*0.1V
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct VsysMin {
    #[bits(4..=6, rw)]
    pub code: u3,
}

/// REG 15h: input voltage limit control.
/// VINDPM = 3.88V + code*0.08V
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct Vindpm {
    #[bits(0..=3, rw)]
    pub code: u4,
}

#[bitenum(u3, exhaustive = false)]
#[derive(Debug, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum IinCurrent {
    mA100 = 0b000,
    mA500 = 0b001,
    mA900 = 0b010,
    mA1000 = 0b011,
    mA1500 = 0b100,
    mA2000 = 0b101,
}

/// REG 16h: input current limit control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct IinLim {
    #[bits(0..=2, rw)]
    pub limit: Option<IinCurrent>,
}

/// REG 17h: reset the fuel gauge
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct GaugeReset {
    /// reset the gauge besides its registers
    #[bit(2, rw)]
    pub gauge_reset_regs: bool,
    /// reset the gauge (self-clearing)
    #[bit(3, rw)]
    pub gauge_reset: bool,
}

/// REG 18h: charger, fuel gauge, watchdog on/off control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct ModuleEn {
    /// watchdog module enable
    #[bit(0, rw)]
    pub watchdog_en: bool,
    /// cell battery charge enable
    #[bit(1, rw)]
    pub charge_en: bool,
    /// button-cell battery charge enable
    #[bit(2, rw)]
    pub btn_charge_en: bool,
    /// fuel gauge module enable
    #[bit(3, rw)]
    pub gauge_en: bool,
}

#[bitenum(u3, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum WatchdogPeriod {
    S1 = 0b000,
    S2 = 0b001,
    S4 = 0b010,
    S8 = 0b011,
    S16 = 0b100,
    S32 = 0b101,
    S64 = 0b110,
    S128 = 0b111,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
pub enum WatchdogAction {
    /// IRQ only
    Irq = 0b00,
    /// IRQ and system reset
    IrqReset = 0b01,
    /// IRQ, system reset, and PWROK pulled low for 1s
    IrqResetPwrok = 0b10,
    /// IRQ, system reset, DCDC/LDO powered off, and PWRON triggered
    IrqResetPwron = 0b11,
}

/// REG 19h: watchdog control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct WatchdogCtl {
    /// watchdog timer period
    #[bits(0..=2, rw)]
    pub period: WatchdogPeriod,
    /// write 1 to clear the watchdog (self-clearing)
    #[bit(3, rw)]
    pub clear: bool,
    /// what happens when the watchdog expires
    #[bits(4..=5, rw)]
    pub config: WatchdogAction,
}

/// REG 1Ah: low battery warning threshold
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct LowBattWarn {
    /// warning level 1: code 0 = 0%, +1%/step up to 15%
    #[bits(0..=3, rw)]
    pub level1_pct: u4,
    /// warning level 2: code 0 = 5%, +1%/step up to 20%
    #[bits(4..=7, rw)]
    pub level2_pct: u4,
}

// ---------------------------------------------------------------------------
// 0x20..0x27: power on/off sequencing
// ---------------------------------------------------------------------------

/// REG 20h: PWRON status / power-on source selection. The datasheet marks
/// these bits RO, but the hardware accepts writes and the bring-up sequence
/// uses this register to select which events may power the system on.
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct PwronStatus {
    /// POWERON low for on-level while in POWERON mode
    #[bit(0, rw)]
    pub pon_pin: bool,
    /// IRQ pin pulled down
    #[bit(1, rw)]
    pub pon_irq: bool,
    /// VBUS inserted and good
    #[bit(2, rw)]
    pub pon_vbus: bool,
    /// battery voltage > 3.3V when charged
    #[bit(3, rw)]
    pub pon_batv: bool,
    /// battery inserted and good
    #[bit(4, rw)]
    pub pon_battery: bool,
    /// POWERON always high while EN mode is the source
    #[bit(5, rw)]
    pub pon_en_mode: bool,
}

/// REG 21h: PWROFF status (sources latched at power-off)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct PwroffStatus {
    /// POWERON pulled down for off-level
    #[bit(0, r)]
    pub off_pin: bool,
    /// software (soft PWROFF)
    #[bit(1, r)]
    pub off_sw: bool,
    /// POWERON always low while EN mode
    #[bit(2, r)]
    pub off_en_mode: bool,
    /// Vsys under voltage
    #[bit(3, r)]
    pub off_vsys_uv: bool,
    /// VBUS over voltage
    #[bit(4, r)]
    pub off_vbus_ov: bool,
    /// DCDC under voltage
    #[bit(5, r)]
    pub off_dcdc_uv: bool,
    /// DCDC over voltage
    #[bit(6, r)]
    pub off_dcdc_ov: bool,
    /// die over temperature
    #[bit(7, r)]
    pub off_die_ot: bool,
}

/// REG 22h: PWROFF enable
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct PwroffEn {
    /// on button power-off: 0 = power-off, 1 = restart
    #[bit(0, rw)]
    pub btn_pwroff_restart: bool,
    /// PWRON held longer than OFFLEVEL powers the system off
    #[bit(1, rw)]
    pub offlevel_pwroff: bool,
    /// die over-temperature (level 2) powers the system off
    #[bit(2, rw)]
    pub die_ot_pwroff: bool,
}

/// REG 23h: PWROFF on DCDC OVP/UVP
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct DcdcPwroffEn {
    /// DCDCn 85% low-voltage turns the PMIC off, indexed by WhichDcDc
    #[bit(0, rw, stride = 1)]
    pub uvp_off: [bool; 5],
    /// DCDC 120%(130%) high-voltage turns the PMIC off
    #[bit(5, rw)]
    pub ovp_off: bool,
}

#[bitenum(u3, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VbatOffLevel {
    V2600 = 0b000,
    V2700 = 0b001,
    V2800 = 0b010,
    V2900 = 0b011,
    V3000 = 0b100,
    V3100 = 0b101,
    V3200 = 0b110,
    V3300 = 0b111,
}

/// REG 24h: battery voltage POWEROFF threshold
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct VoffThresh {
    #[bits(0..=2, rw)]
    pub level: VbatOffLevel,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PwrokDelay {
    Ms8 = 0b00,
    Ms16 = 0b01,
    Ms32 = 0b10,
    Ms64 = 0b11,
}

#[bitenum(u1, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
pub enum PwroffSeq {
    /// all rails off at the same time
    Simultaneous = 0,
    /// rails off in reverse startup order
    Reverse = 1,
}

/// REG 25h: PWROK setting and PWROFF sequence control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct PwrokSeq {
    /// PWROK delay after all outputs are good
    #[bits(0..=1, rw)]
    pub pwrok_delay: PwrokDelay,
    /// power-off sequence order
    #[bit(2, rw)]
    pub pwroff_seq: PwroffSeq,
    /// 4ms power-off delay after PWROK is disabled
    #[bit(3, rw)]
    pub pwrok_off_delay: bool,
    /// check the PWROK pin (128ms) after all outputs are valid
    #[bit(4, rw)]
    pub pwrok_check: bool,
}

#[bitenum(u1, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
pub enum WakeVolt {
    /// outputs return to their default voltages on wake
    Defaults = 0,
    /// restore the voltages from before sleep
    PreWakeup = 1,
}

/// REG 26h: sleep and wakeup control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct SleepWake {
    /// SLEEP enable
    #[bit(0, rw)]
    pub sleep_en: bool,
    /// wake-up enable
    #[bit(1, rw)]
    pub wake_en: bool,
    /// DCDC/LDO voltage select on wake-up
    #[bit(2, rw)]
    pub wake_volt_sel: WakeVolt,
    /// PWROK goes low while waking up
    #[bit(3, rw)]
    pub pwrok_low_on_wake: bool,
    /// IRQ pin low wakes the PMIC
    #[bit(4, rw)]
    pub irq_wake: bool,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OnLevel {
    Ms128 = 0b00,
    Ms512 = 0b01,
    S1 = 0b10,
    S2 = 0b11,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OffLevel {
    S4 = 0b00,
    S6 = 0b01,
    S8 = 0b10,
    S10 = 0b11,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum IrqLevel {
    S1 = 0b00,
    S1500 = 0b01,
    S2 = 0b10,
    S2500 = 0b11,
}

/// REG 27h: IRQLEVEL/OFFLEVEL/ONLEVEL button timings
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct LevelTimes {
    /// on-level: POWERON must be held this long to turn on
    #[bits(0..=1, rw)]
    pub onlevel: OnLevel,
    /// off-level: POWERON must be held this long to force off
    #[bits(2..=3, rw)]
    pub offlevel: OffLevel,
    /// IRQ-level: POWERON must be held this long to trigger an IRQ
    #[bits(4..=5, rw)]
    pub irqlevel: IrqLevel,
}

// ---------------------------------------------------------------------------
// 0x28..0x2B: fast power-on startup sequences
// ---------------------------------------------------------------------------

/// The four nibble-pairs of start-sequence codes shared by REG 28h..2Ah and
/// the low byte of REG 2Bh. Code 0b11 means "rail not in the startup
/// sequence".
macro_rules! impl_fastpwron {
    ($t:ty) => {
        impl $t {
            /// start sequence code for element 0..=3 (rail order per the
            /// datasheet table); `None` = rail excluded from the sequence
            pub const fn sequence(&self, index: usize) -> Option<u3> {
                assert!(index < 4);
                let code = (self.raw_value >> (index * 2)) & 0x3;
                if code == 3 { None } else { Some(u3::new(code as u8)) }
            }

            /// set the start sequence code for element 0..=3; `None`
            /// excludes the rail from the sequence
            pub fn set_sequence(&mut self, index: usize, code: Option<u3>) {
                assert!(index < 4);
                let raw = code.map(|c| c.value()).unwrap_or(3) as u8;
                self.raw_value = (self.raw_value & !(0x3u8 << (index * 2))) | (raw << (index * 2));
            }
        }
    };
}

/// REG 28h: fast power-on setting 0 (elements: DCDC1, DCDC2, DCDC3, DCDC4)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct FastPwron0 {
    #[bits(0..=7, rw)]
    pub raw: u8,
}
impl_fastpwron!(FastPwron0);

/// REG 29h: fast power-on setting 1 (elements: DCDC5, ALDO1, ALDO2, ALDO3)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct FastPwron1 {
    #[bits(0..=7, rw)]
    pub raw: u8,
}
impl_fastpwron!(FastPwron1);

/// REG 2Ah: fast power-on setting 2 (elements: ALDO4, BLDO1, BLDO2, CPUSLDO)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct FastPwron2 {
    #[bits(0..=7, rw)]
    pub raw: u8,
}
impl_fastpwron!(FastPwron2);

/// REG 2Bh: fast power-on setting 3 (elements 0..=1: DLDO1, DLDO2)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct FastPwron3 {
    #[bits(0..=3, rw)]
    pub raw: u4,
    /// fast wake-up enable
    #[bit(6, rw)]
    pub fast_wake: bool,
    /// fast power-on enable
    #[bit(7, rw)]
    pub fast_pwron: bool,
}
impl FastPwron3 {
    /// start sequence code for DLDO1 (0) / DLDO2 (1); `None` = excluded
    pub const fn sequence(&self, index: usize) -> Option<u3> {
        assert!(index < 2);
        let code = (self.raw_value >> (index * 2)) & 0x3;
        if code == 3 { None } else { Some(u3::new(code)) }
    }

    /// set the start sequence code for DLDO1 (0) / DLDO2 (1)
    pub fn set_sequence(&mut self, index: usize, code: Option<u3>) {
        assert!(index < 2);
        let raw = code.map(|c| c.value()).unwrap_or(3);
        self.raw_value = (self.raw_value & !(0x3u8 << (index * 2))) | (raw << (index * 2));
    }
}

// ---------------------------------------------------------------------------
// 0x30: ADC channel enables; 0x34..0x3D: ADC results
// ---------------------------------------------------------------------------

/// REG 30h: ADC channel enable control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct AdcEna {
    /// battery voltage channel
    #[bit(0, rw)]
    pub vbat_en: bool,
    /// TS pin channel
    #[bit(1, rw)]
    pub ts_en: bool,
    /// VBUS voltage channel
    #[bit(2, rw)]
    pub vbus_en: bool,
    /// VSYS voltage channel
    #[bit(3, rw)]
    pub vsys_en: bool,
    /// die temperature channel
    #[bit(4, rw)]
    pub tdie_en: bool,
    /// general purpose ADC channel
    #[bit(5, rw)]
    pub gpadc_en: bool,
}

/// REG 34h: vbat_h
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct VbatH {
    /// vbat[13:8]
    #[bits(0..=5, r)]
    pub data_hi: u6,
    /// debug channel routing ch_dbg[1:0] (see datasheet; only used for
    /// silicon characterization)
    #[bits(6..=7, rw)]
    pub ch_dbg_lo: u2,
}

/// REG 36h: ts_h
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct TsH {
    /// ts[13:8]
    #[bits(0..=5, r)]
    pub data_hi: u6,
    /// debug channel routing ch_dbg[2]
    #[bit(6, rw)]
    pub ch_dbg_hi: bool,
    /// TS sampling at 64s cadence during power-off on battery only
    #[bit(7, rw)]
    pub offsample_en: bool,
}

/// REG 38h/3Ah/3Ch: vbus_h, vsys_h, tdie_h share this layout
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct AdcHi {
    /// adc[13:8] of the respective channel
    #[bits(0..=5, r)]
    pub data_hi: u6,
}

// ---------------------------------------------------------------------------
// 0x40..0x42 IRQ enables, 0x48..0x4A IRQ status
// ---------------------------------------------------------------------------

/// REG 40h: IRQ enable 0
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct IrqEnable0 {
    /// battery under temperature in work mode
    #[bit(0, rw)]
    pub bwut: bool,
    /// battery over temperature in work mode
    #[bit(1, rw)]
    pub bwot: bool,
    /// battery under temperature in charge mode
    #[bit(2, rw)]
    pub bcut: bool,
    /// battery over temperature in charge mode
    #[bit(3, rw)]
    pub bcot: bool,
    /// new SOC value from the gauge
    #[bit(4, rw)]
    pub newsoc: bool,
    /// gauge watchdog timeout
    #[bit(5, rw)]
    pub gwdt: bool,
    /// SOC drop to warning level 1
    #[bit(6, rw)]
    pub socl1: bool,
    /// SOC drop to warning level 2
    #[bit(7, rw)]
    pub socl2: bool,
}

/// REG 48h: IRQ status 0. Write a set bit back to clear (RW1C); reading
/// first then writing the read value back clears everything observed.
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct IrqStatus0 {
    /// battery under temperature in work mode
    #[bit(0, rw)]
    pub bwut: bool,
    /// battery over temperature in work mode
    #[bit(1, rw)]
    pub bwot: bool,
    /// battery under temperature in charge mode
    #[bit(2, rw)]
    pub bcut: bool,
    /// battery over temperature in charge mode
    #[bit(3, rw)]
    pub bcot: bool,
    /// new SOC value from the gauge
    #[bit(4, rw)]
    pub newsoc: bool,
    /// gauge watchdog timeout
    #[bit(5, rw)]
    pub gwdt: bool,
    /// SOC drop to warning level 1
    #[bit(6, rw)]
    pub socl1: bool,
    /// SOC drop to shutdown level
    #[bit(7, rw)]
    pub socl2: bool,
}

/// REG 41h: IRQ enable 1
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct IrqEnable1 {
    /// POWERON positive edge
    #[bit(0, rw)]
    pub ponpe: bool,
    /// POWERON negative edge
    #[bit(1, rw)]
    pub ponne: bool,
    /// POWERON long press
    #[bit(2, rw)]
    pub ponlp: bool,
    /// POWERON short press
    #[bit(3, rw)]
    pub ponsp: bool,
    /// battery removed
    #[bit(4, rw)]
    pub bremove: bool,
    /// battery inserted
    #[bit(5, rw)]
    pub binsert: bool,
    /// VBUS removed
    #[bit(6, rw)]
    pub vremove: bool,
    /// VBUS inserted
    #[bit(7, rw)]
    pub vinsert: bool,
}

/// REG 49h: IRQ status 1 (write-1-to-clear)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct IrqStatus1 {
    /// POWERON positive edge
    #[bit(0, rw)]
    pub ponpe: bool,
    /// POWERON negative edge
    #[bit(1, rw)]
    pub ponne: bool,
    /// POWERON long press
    #[bit(2, rw)]
    pub ponlp: bool,
    /// POWERON short press
    #[bit(3, rw)]
    pub ponsp: bool,
    /// battery removed
    #[bit(4, rw)]
    pub bremove: bool,
    /// battery inserted
    #[bit(5, rw)]
    pub binsert: bool,
    /// VBUS removed
    #[bit(6, rw)]
    pub vremove: bool,
    /// VBUS inserted
    #[bit(7, rw)]
    pub vinsert: bool,
}

/// REG 42h: IRQ enable 2
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct IrqEnable2 {
    /// battery over-voltage protection
    #[bit(0, rw)]
    pub bovp: bool,
    /// charger safety timer 1/2 expired
    #[bit(1, rw)]
    pub chgte: bool,
    /// die over temperature level 1
    #[bit(2, rw)]
    pub dotl1: bool,
    /// charger started
    #[bit(3, rw)]
    pub chgst: bool,
    /// charge done
    #[bit(4, rw)]
    pub chgdn: bool,
    /// LDO over current
    #[bit(6, rw)]
    pub ldooc: bool,
    /// watchdog expired
    #[bit(7, rw)]
    pub wdexp: bool,
}

/// REG 4Ah: IRQ status 2 (write-1-to-clear)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct IrqStatus2 {
    /// battery over-voltage protection
    #[bit(0, rw)]
    pub bovp: bool,
    /// charger safety timer 1/2 expired
    #[bit(1, rw)]
    pub chgte: bool,
    /// die over temperature level 1
    #[bit(2, rw)]
    pub dotl1: bool,
    /// charger started
    #[bit(3, rw)]
    pub chgst: bool,
    /// charge done
    #[bit(4, rw)]
    pub chgdn: bool,
    /// LDO over current
    #[bit(6, rw)]
    pub ldooc: bool,
    /// watchdog expired
    #[bit(7, rw)]
    pub wdexp: bool,
}

// ---------------------------------------------------------------------------
// 0x50..0x5B: temperature sensor / JEITA
// ---------------------------------------------------------------------------

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum TsCurrent {
    uA20 = 0b00,
    uA40 = 0b01,
    uA50 = 0b10,
    uA60 = 0b11,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
pub enum TsSource {
    /// current source off
    Off = 0b00,
    /// on while the TS ADC channel is enabled
    OnAdcEn = 0b01,
    /// on only while the TS channel is converting
    OnConv = 0b10,
    /// always on
    Always = 0b11,
}

/// REG 50h: TS pin control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct TsCtl {
    /// TS current source level
    #[bits(0..=1, rw)]
    pub current: TsCurrent,
    /// TS current source gating
    #[bits(2..=3, rw)]
    pub source: TsSource,
    /// 0 = battery temperature sensor that gates the charger,
    /// 1 = external input that does not affect the charger
    #[bit(4, rw)]
    pub ts_ext: bool,
}

/// REG 52h: TS hysteresis, low->normal, step 16mV
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct TsHysL2H {
    #[bits(0..=7, rw)]
    pub code: u8,
}

/// REG 53h: TS hysteresis, high->normal, step 4mV
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct TsHysH2L {
    #[bits(0..=7, rw)]
    pub code: u8,
}

/// REG 54h: VLTF charge threshold (JEITA T1), step 32mV
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct VltfChg {
    #[bits(0..=7, rw)]
    pub code: u8,
}

/// REG 55h: VHTF charge threshold (JEITA T4), step 2mV
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct VhtfChg {
    #[bits(0..=7, rw)]
    pub code: u8,
}

/// REG 56h: VLTF work threshold, step 32mV
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct VltfWork {
    #[bits(0..=7, rw)]
    pub code: u8,
}

/// REG 57h: VHTF work threshold, step 2mV
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct VhtfWork {
    #[bits(0..=7, rw)]
    pub code: u8,
}

/// REG 58h: JEITA standard enable
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct JeitaEn {
    #[bit(0, rw)]
    pub jeita_en: bool,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
pub enum JeitaVFall {
    /// no reduction
    None = 0b00,
    /// one step below the programmed CV (of 4.1/4.2/4.35/4.4)
    Fall1 = 0b01,
    /// two steps below the programmed CV
    Fall2 = 0b10,
    Reserved = 0b11,
}

/// REG 59h: JEITA CV configuration
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct JeitaCv {
    /// charge voltage step down in the cool zone
    #[bits(0..=1, rw)]
    pub cool_vfall: JeitaVFall,
    /// charge voltage step down in the warm zone
    #[bits(2..=3, rw)]
    pub warm_vfall: JeitaVFall,
    /// charge current halved in the cool zone
    #[bit(4, rw)]
    pub cool_ifall: bool,
    /// charge current halved in the warm zone
    #[bit(6, rw)]
    pub warm_ifall: bool,
}

/// REG 5Ah: JEITA cool zone (T2) voltage threshold, step 16mV
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct JeitaCool {
    #[bits(0..=7, rw)]
    pub code: u8,
}

/// REG 5Bh: JEITA warm zone (T3) voltage threshold, step 8mV
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct JeitaWarm {
    #[bits(0..=7, rw)]
    pub code: u8,
}

// ---------------------------------------------------------------------------
// 0x61..0x6A: charger
// ---------------------------------------------------------------------------

/// REG 61h: precharge current, 25mA per step (codes > 8 reserved)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct Iprechg {
    #[bits(0..=3, rw)]
    pub code: u4,
}

/// REG 62h: constant charge current (ICC); 25mA/step up to code 8, then
/// 100mA/step (codes > 16 reserved)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct Icc {
    #[bits(0..=4, rw)]
    pub code: u5,
}

/// REG 63h: termination current and control; 25mA per step (codes > 8
/// reserved)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct Iterm {
    #[bits(0..=3, rw)]
    pub code: u4,
    /// termination-current based charge-done detection
    #[bit(4, rw)]
    pub iterm_en: bool,
}

/// REG 64h: charge voltage limit
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct ChargingVoltage {
    #[bits(0..=2, rw)]
    pub cv: Option<ChargeVoltage>,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThermalRegTemp {
    T60 = 0b00,
    T80 = 0b01,
    T100 = 0b10,
    T120 = 0b11,
}

/// REG 65h: thermal regulation threshold
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct ThermalReg {
    #[bits(0..=1, rw)]
    pub temp: ThermalRegTemp,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PrechgTimer {
    M40 = 0b00,
    M50 = 0b01,
    M60 = 0b10,
    M70 = 0b11,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DoneTimer {
    H5 = 0b00,
    H8 = 0b01,
    H12 = 0b10,
    H20 = 0b11,
}

/// REG 67h: charger timeout settings and control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct ChargeSafety {
    /// pre-charge safety timer period
    #[bits(0..=1, rw)]
    pub prechg_timer: PrechgTimer,
    /// pre-charge safety timer enable
    #[bit(2, rw)]
    pub prechg_timer_en: bool,
    /// charge-done safety timer period
    #[bits(4..=5, rw)]
    pub done_timer: DoneTimer,
    /// charge-done safety timer enable
    #[bit(6, rw)]
    pub done_timer_en: bool,
    /// safety timers slow down during input DPM / thermal regulation
    #[bit(7, rw)]
    pub timer_slow_dpm: bool,
}

/// REG 68h: battery detection control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct BatDetect {
    #[bit(0, rw)]
    pub detect_en: bool,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
pub enum ChgledFunc {
    /// charge-status display, type A
    TypeA = 0b00,
    /// charge-status display, type B
    TypeB = 0b01,
    /// driven from the out_ctrl field
    RegControlled = 0b10,
    Reserved = 0b11,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
pub enum ChgledOut {
    Hiz = 0b00,
    /// low/high-impedance 25%/75% duty at 1Hz
    Blink1Hz = 0b01,
    /// low/high-impedance 25%/75% duty at 4Hz
    Blink4Hz = 0b10,
    DriveLow = 0b11,
}

/// REG 69h: CHGLED pin setting and control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct ChgledCtl {
    /// CHGLED pin enable
    #[bit(0, rw)]
    pub chgled_en: bool,
    /// CHGLED behavior mode
    #[bits(1..=2, rw)]
    pub func: ChgledFunc,
    /// manual output when func = RegControlled
    #[bits(4..=5, rw)]
    pub out_ctrl: ChgledOut,
}

#[bitenum(u3, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ButtonChargeVoltage {
    V2600 = 0b000,
    V2700 = 0b001,
    V2800 = 0b010,
    V2900 = 0b011,
    V3000 = 0b100,
    V3100 = 0b101,
    V3200 = 0b110,
    V3300 = 0b111,
}

/// REG 6Ah: button battery charge termination voltage
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct BtnChargeVoltage {
    #[bits(0..=2, rw)]
    pub cv: ButtonChargeVoltage,
}

// ---------------------------------------------------------------------------
// 0x80..0x86: DCDC control
// ---------------------------------------------------------------------------

/// REG 80h: DCDCs on/off and DVM control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct DcdcEnable {
    /// DCDCn enable, indexed by WhichDcDc
    #[bit(0, rw, stride = 1)]
    pub en: [bool; 5],
    /// DVM voltage ramp rate: false = 15.625us/step, true = 31.25us/step
    #[bit(5, rw)]
    pub fast_ramp: bool,
    /// force DCDC operation in continuous-conduction mode
    #[bit(6, rw)]
    pub force_ccm: bool,
}

#[bitenum(u2, exhaustive = true)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UvpDeglitch {
    Us60 = 0b00,
    Us120 = 0b01,
    Us180 = 0b10,
    Us240 = 0b11,
}

#[bitenum(u1, exhaustive = true)]
#[derive(Debug, PartialEq, Eq)]
pub enum SpreadRange {
    Khz50 = 0,
    Khz100 = 1,
}

/// REG 81h: DCDCs force PWM control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct DcdcPwm {
    /// DCDC under-voltage detection debounce
    #[bits(0..=1, rw)]
    pub uvp_deglitch: UvpDeglitch,
    /// DCDCn always-PWM (vs auto PFM), indexed 0..=3 for DCDC1..4;
    /// DCDC5 has no control bit
    #[bit(2, rw, stride = 1)]
    pub pwm: [bool; 4],
    /// frequency spread range
    #[bit(6, rw)]
    pub spread_range: SpreadRange,
    /// frequency spread (EMI jitter) enable
    #[bit(7, rw)]
    pub spread_en: bool,
}

/// REG 82h: DCDC1 voltage (1.5..3.4V, 100mV/step, 20 steps).
/// This is the only buck whose datasheet code table is unreliable; the range
/// implemented here is the one verified on hardware.
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct Dcdc1Volt {
    /// 100mV per step above 1.5V
    #[bits(0..=4, rw)]
    pub code: u5,
}

/// REG 83h/84h: DCDC2/DCDC3 voltage (0.5..1.2V 10mV/step; 1.22..1.54V
/// 20mV/step) with DVM control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct Dcdc23Volt {
    #[bits(0..=6, rw)]
    pub code: u7,
    /// dynamic voltage mode enable for this rail
    #[bit(7, rw)]
    pub dvm: bool,
}

/// REG 85h: DCDC4 voltage (0.5..1.2V 10mV/step; 1.22..1.84V 20mV/step),
/// no DVM control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct Dcdc4Volt {
    #[bits(0..=6, rw)]
    pub code: u7,
}

/// REG 86h: DCDC5 voltage (1.4..3.7V, 100mV/step)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct Dcdc5Volt {
    /// 100mV per step above 1.4V
    #[bits(0..=4, rw)]
    pub code: u5,
    /// slow down the DCDC5 frequency compensation
    #[bit(5, rw)]
    pub freq_comp_slow: bool,
}

// ---------------------------------------------------------------------------
// 0x90..0x9A: LDO control
// ---------------------------------------------------------------------------

/// REG 90h: LDOs on/off control 0 (aldo1..4, bldo1..2, cpusldo, dldo1)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct LdoEnable {
    /// enable bit, indexed by WhichLdo index 0..=7
    #[bit(0, rw, stride = 1)]
    pub en: [bool; 8],
}

/// REG 91h: LDOs on/off control 1 (dldo2)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct Dldo2Enable {
    #[bit(0, rw)]
    pub en: bool,
}

/// REG 92h..97h: ALDO1..4, BLDO1..2 voltage (500..3500mV, 100mV/step).
/// Codes above the documented maximum are accepted to keep the driver
/// feature-identical to the previous implementation; bounds are checked by
/// the encode function, not the field width.
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct AldobldoVolt {
    /// 100mV per step above 0.5V
    #[bits(0..=4, rw)]
    pub code: u5,
}

/// REG 98h/9Ah: CPUSLDO, DLDO2 voltage (500..1400mV, 50mV/step)
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct CpusldoVolt {
    /// 50mV per step above 0.5V
    #[bits(0..=4, rw)]
    pub code: u5,
}

/// REG 99h: DLDO1 voltage. The datasheet table is ambiguous (it shows a
/// 50mV step header but lists 100mV-grid values); the interpretation in use
/// on hardware is 100mV/step above 0.5V, maximum code 29 (3.4V).
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct Dldo1Volt {
    /// 100mV per step above 0.5V; maximum programmed code is 29
    #[bits(0..=4, rw)]
    pub code: u5,
}

// ---------------------------------------------------------------------------
// 0xA1..0xA4: fuel gauge
// ---------------------------------------------------------------------------

/// REG A1h: battery parameter ROM byte
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct BatteryParam {
    /// battery parameter ROM byte; writing requires the brom writer bit in
    /// REG A2h first
    #[bits(0..=7, rw)]
    pub data: u8,
}

/// REG A2h: fuel gauge control
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct GaugeCtl {
    /// battery ROM writer enable
    #[bit(0, rw)]
    pub brom_writer: bool,
    /// 0 = use ROM battery parameters, 1 = use SRAM
    #[bit(4, rw)]
    pub sram_select: bool,
}

/// REG A4h: state of charge
#[bitfield(u8, default = 0)]
#[derive(PartialEq, Eq)]
pub struct StateOfCharge {
    /// battery percentage, 0..=100
    #[bits(0..=7, r)]
    pub percent: u8,
}
