use String;

use crate::{CommonEnv, ShellCmdApi};

pub struct UsbHost;

impl UsbHost {
    pub fn new() -> Self { UsbHost }
}

impl<'a> ShellCmdApi<'a> for UsbHost {
    cmd_api!(usb);

    fn process(&mut self, args: String, _env: &mut CommonEnv) -> Result<Option<String>, xous::Error> {
        let sub: Vec<&str> = args.split_whitespace().collect();
        let cmd = if sub.is_empty() { "help".to_string() } else { sub.join(" ") };
        let xns = xous_names::XousNames::new().unwrap();
        match usb_bao1x_host::api::client_command(&xns, &cmd) {
            Ok(reply) => {
                if reply.ok {
                    Ok(Some(reply.text))
                } else {
                    Ok(Some(format!("ERROR: {}", reply.text)))
                }
            }
            Err(e) => Ok(Some(format!("ERROR: {e}"))),
        }
    }
}
