//! Generic block-device interface used to separate storage transports (USB MSC,
//! SPI flash, SD, ...) from filesystem services (FAT, ...).
//!
//! A provider exposes a small request/reply IPC server (by default the USB host
//! service at [`crate::USB_HOST_SERVER_NAME`]) that implements [`OP_BLOCK`].
//! The [`BlockDevice`] trait is the synchronous interface filesystem code uses;
//! [`RemoteBlockDevice`] is the Xous client implementation.  Keeping this layer
//! device-agnostic means a filesystem service never links against USB classes
//! and new block transports can be added without touching filesystem logic.

use core::fmt;

pub use rkyv;

pub const BLOCK_SIZE: usize = 512;
pub const OP_BLOCK: u32 = 2;

/// Default block provider: the USB host service's mass-storage backend.
pub const USB_HOST_SERVER_NAME: &str = "_USB host_";

pub const BLOCK_OP_MOUNT: u32 = 0;
pub const BLOCK_OP_UNMOUNT: u32 = 1;
pub const BLOCK_OP_READ: u32 = 2;
pub const BLOCK_OP_WRITE: u32 = 3;
pub const BLOCK_OP_INFO: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockInfo {
    pub block_size: u32,
    pub block_count: u64,
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockError {
    NotMounted,
    NotFound,
    ReadOnly,
    OutOfRange,
    Unsupported,
    Io(String),
}

impl fmt::Display for BlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockError::NotMounted => write!(f, "block device is not mounted"),
            BlockError::NotFound => write!(f, "block device not found"),
            BlockError::ReadOnly => write!(f, "block device is read-only"),
            BlockError::OutOfRange => write!(f, "block address out of range"),
            BlockError::Unsupported => write!(f, "operation unsupported by block device"),
            BlockError::Io(msg) => write!(f, "block device I/O error: {msg}"),
        }
    }
}

impl std::error::Error for BlockError {}

/// Synchronous block interface used by filesystem implementations.
///
/// `block_size` is fixed by the provider after mount.  Implementations must
/// accept buffers of exactly `block_size` bytes.
pub trait BlockDevice {
    fn block_size(&self) -> usize;
    fn block_count(&self) -> u64;
    fn is_writable(&self) -> bool {
        false
    }
    fn read_block(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError>;
    fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError>;
}

/// Request/reply wire format for providers implementing the block RPC.
#[derive(Debug, Clone, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct BlockRequest {
    pub op: u32,
    pub lba: u64,
    pub writable: bool,
    pub data: [u8; BLOCK_SIZE],
}

impl BlockRequest {
    pub fn new(op: u32, lba: u64, writable: bool) -> Self {
        Self { op, lba, writable, data: [0u8; BLOCK_SIZE] }
    }
}

#[derive(Debug, Clone, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct BlockReply {
    pub ok: bool,
    pub op: u32,
    pub block_size: u32,
    pub block_count: u64,
    pub writable: bool,
    pub data: [u8; BLOCK_SIZE],
    pub error: String,
}

impl BlockReply {
    pub fn err(op: u32, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            op,
            block_size: 0,
            block_count: 0,
            writable: false,
            data: [0u8; BLOCK_SIZE],
            error: error.into(),
        }
    }

    pub fn info(&self) -> BlockInfo {
        BlockInfo { block_size: self.block_size, block_count: self.block_count, writable: self.writable }
    }
}

#[cfg(target_os = "xous")]
pub use client::RemoteBlockDevice;

#[cfg(target_os = "xous")]
mod client {
    use super::*;
    use core::cell::Cell;
    use xous_names::XousNames;

    /// Xous IPC client for a block provider server.
    ///
    /// The provider connection is cached until an IPC failure; providers are
    /// identified only by a server name, keeping this crate independent of the
    /// USB stack or any specific storage transport.
    pub struct RemoteBlockDevice {
        server_name: String,
        xns: XousNames,
        cid: Cell<u32>,
        block_size: u32,
        block_count: u64,
        writable: bool,
    }

    impl RemoteBlockDevice {
        pub fn new(server_name: &str) -> Result<Self, BlockError> {
            let xns = XousNames::new().map_err(|e| BlockError::Io(format!("xous names: {e:?}")))?;
            Ok(Self {
                server_name: server_name.to_string(),
                xns,
                cid: Cell::new(0),
                block_size: 0,
                block_count: 0,
                writable: false,
            })
        }

        pub fn server_name(&self) -> &str { &self.server_name }

        fn connection(&self) -> Result<u32, BlockError> {
            let cid = self.cid.get();
            if cid != 0 {
                return Ok(cid);
            }
            let cid = self
                .xns
                .request_connection_blocking(&self.server_name)
                .map_err(|e| BlockError::Io(format!("connect {}: {e:?}", self.server_name)))?;
            self.cid.set(cid);
            Ok(cid)
        }

        fn request(&self, req: &BlockRequest) -> Result<BlockReply, BlockError> {
            let cid = self.connection()?;
            let req = req.clone();
            let mut buf = xous_ipc::Buffer::into_buf(req)
                .map_err(|e| BlockError::Io(format!("block request buffer: {e:?}")))?;
            if let Err(e) = buf.lend_mut(cid, OP_BLOCK) {
                self.cid.set(0);
                return Err(BlockError::Io(format!("block IPC: {e:?}")));
            }
            let reply = buf
                .to_original::<BlockReply, _>()
                .map_err(|e| BlockError::Io(format!("block reply: {e:?}")))?;
            if reply.ok {
                Ok(reply)
            } else {
                Err(map_provider_error(reply.error))
            }
        }

        /// Ask the provider to mount its default block device.  `writable`
        /// controls whether write operations will be accepted.
        pub fn mount(&mut self, writable: bool) -> Result<BlockInfo, BlockError> {
            let mut req = BlockRequest::new(BLOCK_OP_MOUNT, 0, writable);
            req.data[0] = writable as u8;
            let reply = self.request(&req)?;
            self.block_size = reply.block_size;
            self.block_count = reply.block_count;
            self.writable = reply.writable;
            Ok(reply.info())
        }

        pub fn unmount(&mut self) -> Result<(), BlockError> {
            let req = BlockRequest::new(BLOCK_OP_UNMOUNT, 0, false);
            let result = self.request(&req);
            self.block_size = 0;
            self.block_count = 0;
            self.writable = false;
            result.map(|_| ())
        }

        pub fn info(&self) -> Result<BlockInfo, BlockError> {
            let req = BlockRequest::new(BLOCK_OP_INFO, 0, false);
            self.request(&req).map(|r| r.info())
        }
    }

    impl BlockDevice for RemoteBlockDevice {
        fn block_size(&self) -> usize { self.block_size as usize }
        fn block_count(&self) -> u64 { self.block_count }
        fn is_writable(&self) -> bool { self.writable }

        fn read_block(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            if self.block_size as usize != BLOCK_SIZE || buf.len() != BLOCK_SIZE {
                return Err(BlockError::Io(format!("unsupported block size {}", self.block_size)));
            }
            if lba >= self.block_count {
                return Err(BlockError::OutOfRange);
            }
            let req = BlockRequest::new(BLOCK_OP_READ, lba, false);
            let reply = self.request(&req)?;
            if reply.data.len() != buf.len() {
                return Err(BlockError::Io("short block reply".to_string()));
            }
            buf.copy_from_slice(&reply.data);
            Ok(())
        }

        fn write_block(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
            if !self.writable {
                return Err(BlockError::ReadOnly);
            }
            if self.block_size as usize != BLOCK_SIZE || buf.len() != BLOCK_SIZE {
                return Err(BlockError::Io(format!("unsupported block size {}", self.block_size)));
            }
            if lba >= self.block_count {
                return Err(BlockError::OutOfRange);
            }
            let mut req = BlockRequest::new(BLOCK_OP_WRITE, lba, true);
            req.data.copy_from_slice(buf);
            self.request(&req).map(|_| ())
        }
    }

    fn map_provider_error(msg: String) -> BlockError {
        let lower = msg.to_ascii_lowercase();
        if lower.contains("not mounted") {
            BlockError::NotMounted
        } else if lower.contains("read-only") || lower.contains("read only") {
            BlockError::ReadOnly
        } else if lower.contains("no usb device") || lower.contains("not a mass storage") {
            BlockError::NotFound
        } else if lower.contains("out of range") {
            BlockError::OutOfRange
        } else if lower.contains("unsupported") {
            BlockError::Unsupported
        } else {
            BlockError::Io(msg)
        }
    }
}
