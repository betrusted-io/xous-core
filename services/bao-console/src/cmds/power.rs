use bao1x_hal::i2c::I2c;

use crate::{CommonEnv, ShellCmdApi};

pub struct Power {
    i2c: I2c,
}
impl Power {
    pub fn new() -> Self {
        let i2c = I2c::new();
        Power { i2c }
    }
}

impl<'a> ShellCmdApi<'a> for Power {
    cmd_api!(power);

    fn process(&mut self, args: String, _env: &mut CommonEnv) -> Result<Option<String>, xous::Error> {
        use core::fmt::Write;
        let mut ret = String::new();
        let helpstring = "power [stat]";

        let mut tokens = args.split(' ');

        if let Some(sub_cmd) = tokens.next() {
            match sub_cmd {
                "stat" => {
                    use bao1x_hal::axp2101::WhichDcDc;
                    let mut pmic = bao1x_hal::axp2101::Axp2101::new(&mut self.i2c).unwrap();
                    let dcdcs = [
                        (WhichDcDc::Dcdc1, "main"),
                        (WhichDcDc::Dcdc2, "vcore"),
                        (WhichDcDc::Dcdc4, "vddio"),
                        (WhichDcDc::Dcdc5, "vcamd"),
                    ];
                    pmic.update(&mut self.i2c).unwrap();
                    for (i, dcdc) in dcdcs.iter().enumerate() {
                        log::info!("DCDC{} ({}): {:.2}v", i + 1, dcdc.1, pmic.get_dcdc(dcdc.0).unwrap().0);
                    }
                    log::info!(
                        "ALDO1 (sram_bak): {:.2}v",
                        pmic.get_ldo(bao1x_hal::axp2101::WhichLdo::Aldo1).0
                    );
                    log::info!("BLDO1 (keep): {:.2}v", pmic.get_ldo(bao1x_hal::axp2101::WhichLdo::Bldo1).0);
                    log::info!("BLDO2 (vcam_a): {:.2}v", pmic.get_ldo(bao1x_hal::axp2101::WhichLdo::Bldo2).0);
                    log::info!("VBUS IRQ: {:?}", pmic.get_vbus_irq_status(&mut self.i2c).unwrap());
                }
                _ => {
                    write!(ret, "{}", helpstring).unwrap();
                }
            }
        } else {
            write!(ret, "{}", helpstring).unwrap();
        }
        Ok(Some(ret))
    }
}
