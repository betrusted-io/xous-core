//! Shared IPC types between the usb-bao1x-host service and dabao-console.

pub const SERVER_NAME: &str = "_USB host_";
pub const OP_COMMAND: u32 = 1;

#[derive(Debug, Clone, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct HostCommand {
    pub cmd: String,
    pub ok: bool,
    pub text: String,
}

impl HostCommand {
    pub fn new(cmd: &str) -> Self {
        Self { cmd: cmd.to_string(), ok: false, text: String::new() }
    }
    pub fn reply(ok: bool, text: impl Into<String>) -> Self {
        Self { cmd: String::new(), ok, text: text.into() }
    }
}

/// Send a command over the Xous IPC buffer and wait for the service reply.
pub fn client_command(xns: &xous_names::XousNames, cmd: &str) -> Result<HostCommand, String> {
    let cid = xns
        .request_connection_blocking(SERVER_NAME)
        .map_err(|e| format!("usb-bao1x-host not reachable: {e:?}"))?;
    let req = HostCommand::new(cmd);
    let mut buf = xous_ipc::Buffer::into_buf(req).map_err(|e| format!("ipc buffer: {e:?}"))?;
    buf.lend_mut(cid, OP_COMMAND).map_err(|e| format!("ipc lend: {e:?}"))?;
    buf.to_original::<HostCommand, _>().map_err(|e| format!("ipc reply: {e:?}"))
}
