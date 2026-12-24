//! Shared API between the FAT service and console/app clients.
//!
//! Xous's Rust standard library hard-codes the filesystem RPC server name to
//! `_Plausibly Deniable Database_` and uses PDDB's opcodes/senres wire format.
//! This service registers that name when no PDDB service is present (the
//! dabao console image has no PDDB), making `std::fs` work against FAT.  The
//! management commands below use the same server connection with opcode
//! [`OP_COMMAND`].

use rkyv::{Archive, Deserialize, Serialize};

/// Server name expected by `std::fs` in the Xous Rust standard library.
pub const STD_FS_SERVER_NAME: &str = "_Plausibly Deniable Database_";

/// Management command opcode (outside PDDB's std::fs opcode range 0..56).
pub const OP_COMMAND: u32 = 100;

/// Generic management command/reply for the FAT service.
#[derive(Debug, Clone, Archive, Serialize, Deserialize)]
pub struct FatCommand {
    pub cmd: String,
    pub ok: bool,
    pub text: String,
}

impl FatCommand {
    pub fn new(cmd: &str) -> Self {
        Self { cmd: cmd.to_string(), ok: false, text: String::new() }
    }

    pub fn reply(ok: bool, text: impl Into<String>) -> Self {
        Self { cmd: String::new(), ok, text: text.into() }
    }
}

#[cfg(target_os = "xous")]
pub fn client_command(
    xns: &xous_names::XousNames,
    cmd: &str,
) -> Result<FatCommand, String> {
    let cid = xns
        .request_connection_blocking(STD_FS_SERVER_NAME)
        .map_err(|e| format!("fatfs-service not reachable: {e:?}"))?;
    let req = FatCommand::new(cmd);
    let mut buf = xous_ipc::Buffer::into_buf(req).map_err(|e| format!("ipc buffer: {e:?}"))?;
    buf.lend_mut(cid, OP_COMMAND).map_err(|e| format!("ipc lend: {e:?}"))?;
    buf.to_original::<FatCommand, _>().map_err(|e| format!("ipc reply: {e:?}"))
}
