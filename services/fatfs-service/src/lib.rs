//! FAT filesystem service for Xous.
//!
//! This crate owns two related jobs:
//! * a library/volume layer ([`fat`]) built on `fatfs` and a generic
//!   [`block_device::BlockDevice`]; and
//! * a Xous service that presents a FAT volume through the same `std::fs`
//!   server protocol PDDB implements, so ordinary `std::fs` client code can
//!   read (and when mounted writable, modify) files on a FAT disk.
//!
//! The USB transport lives in `usb-bao1x-host`; this service only sees a
//! generic block-device provider.

pub mod api;
pub mod fat;

#[cfg(target_os = "xous")]
pub mod senres;
#[cfg(target_os = "xous")]
pub mod service;
