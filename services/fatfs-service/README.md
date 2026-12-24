# fatfs-service

FAT filesystem service for Xous, plus the `fat` demo in the `dabao-console`
`usb-host` build.
It mounts a FAT12/16/32 volume from a generic block device and exposes it
through the same senres/opcode protocol that Xous's `std::fs` client uses for
PDDB.  That makes ordinary `std::fs::File`, `std::fs::read_dir`,
`std::fs::metadata`, `std::fs::create_dir`, etc. work against a FAT disk
without teaching the USB stack about filesystems.

## Why this layering

The implementation is split into three layers:

```
dabao-console (std::fs + management IPC)
             |
        fatfs-service
   (FAT operations + std::fs ABI)
             |
    block-device crate (BlockDevice trait + OP_BLOCK RPC)
             |
        usb-bao1x-host
   (USB enumeration + Cotton MSC/SCSI)
             |
     USB mass-storage device
```

* **`usb-bao1x-host` does not link FAT code** and does not know about files or
  directories.  It only gained a generic persistent mass-storage block endpoint
  (`block-device` `OP_BLOCK`: mount/unmount/read/write/info; capacity is
  reported by mount/info).  Its existing `usb check/msc/kbd/stop/status`
  commands are unchanged.  `usb check`, `usb msc`, `usb kbd`, `usb stop`, and
  `usb power off` unmount/clean up an active block session; `usb status`
  reports the session, and `usb rawbench` uses it for diagnostics.
* **`libs/block-device`** defines the synchronous `BlockDevice` trait, the
  small request/reply IPC wire format, and `RemoteBlockDevice`, an Xous client
  addressed only by a provider server name.  Future storage transports (SD,
  SPI flash, NVMe, ...) can implement the same trait/RPC without touching the
  filesystem service.
* **`services/fatfs-service`** is the filesystem layer.  It owns open-file
  descriptors, path normalization, partition-window selection, and the
  `std::fs` protocol translation.  The FAT parser/writer is the external
  `fatfs` crate used as a library inside this service, not as a USB-host
  feature.

## Library choice

Candidates evaluated for the embedded FAT implementation:

| Library                                                            | Assessment                                                                                                                                                                                                                                                                                                                                                                                                                         |
| ------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`fatfs`** (rafalh/rust-fatfs, pinned git rev `38b3a79`)          | **Chosen.** Pure Rust, `no_std` with `alloc`/`lfn`/`unicode`, FAT12/16/32, LFN, read/write/seek/create/remove/rename, pluggable `Read + Write + Seek` block storage. Mature and widely used in embedded Rust. The 0.4.0 tree is pinned because its `no_std` feature set (`alloc`, `lfn`, `unicode`, no `chrono`) is what Xous needs; crates.io 0.3.6 is older. Verified with host unit tests and on the Dabao/Lexar hardware path. |
| `simple-fatfs` (the `baosec` fork already present in `Cargo.lock`) | Rejected for this service: 0.1.0-alpha, its current revision fails host compilation under the pinned compiler's `deny(deprecated)`, its BPB signature check is inverted, and it has no write/create/remove API. It is a small read-only parser in the loader lineage, not a filesystem service foundation.                                                                                                                         |
| `embedded-sdmmc`                                                   | Good project, but its public API is shaped around an SD/MMC volume manager and time source. For an arbitrary USB MSC block device, `fatfs` is a better fit and has a smaller dependency surface here.                                                                                                                                                                                                                              |

`fatfs` is a separate crate dependency; no FAT source is copied into the
service.

## What works

* Partition discovery for:
  - MBR (FAT types `0x01/0x04/0x06/0x0b/0x0c/0x0e`),
  - GPT (protective MBR `type 0xEE`; scans GPT entries, probes the first
    sector of each partition for a valid FAT BPB, preferring EFI System /
    Microsoft Basic Data GUIDs), and
  - unpartitioned superfloppy BPB detection.
  The service presents the selected partition window to `fatfs`.  Both the
  Lexar MBR FAT16 disk and GPT-formatted Kingston drives have been verified on
  hardware.
* Full directory iteration with LFN names, file stat/size, byte-range reads
  across clusters, and seek/tell.
* Write path: `File::create`/`create_new`/`truncate`/`write`, `create_dir`,
  `remove_file`, `remove_dir`, with write-through sector updates through the
  block provider.  Mounts are **read-only by default** (`fat mount` /
  auto-mount); use `fat mount rw` for an explicit writable mount.  `fat bench`
  automatically issues `mount rw` when the volume is not already writable.
  The FAT write path is covered by host unit tests.
* `std::fs` ABI subset matching Xous's `library/std/src/sys/fs/xous.rs`:
  `OpenKeyStd`, `ReadKeyStd`, `WriteKeyStd`, `CloseKeyStd`, `SeekKeyStd`,
  `StatPathStd`, `ListPathStd`, `DeleteKeyStd`, `CreateDictStd`,
  `DeleteDictStd`, plus harmless empty responses for legacy basis/key-list
  opcodes.  `std::fs` has no cwd: paths are FAT-root-relative (`"dir/file"` or
  `"/dir/file"`).  The Xous std `read_dir` path validator rejects `"/"`;
  `fat ls` normalizes root to `""`, and std clients should use
  `read_dir("")` (or `"."`) for the FAT root.

## std::fs server-name caveat

Xous's Rust standard library hard-codes the filesystem server name to
`_Plausibly Deniable Database_` and the PDDB senres opcodes.  There is no
per-service name parameter in this `std` version.  Therefore this service
registers `STD_FS_SERVER_NAME = "_Plausibly Deniable Database_"` and implements
that protocol.  The minimal `dabao` image does not include PDDB, so there is
no conflict and `std::fs` works out of the box.  In a fuller image that also
runs PDDB, a small VFS dispatcher (or a future `std` patch allowing a
configurable FS server/mount table) is required to multiplex PDDB and FAT;
starting both servers directly is not supported: `fatfs-service` logs the
name conflict and exits if the name is already owned, while PDDB treats the
same registration failure as fatal.  This is a limitation of the fixed std
ABI, not of the FAT/block-device layering.

## Console demo

`dabao-console` adds a top-level `fat` command (menu now
`echo, ver, usb, fat`):

| Command                                       | Implementation                                                                                                                                                                                                                                                                                                                                   |
| --------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `fat info`                                    | Management IPC to `fatfs-service`; auto-mounts read-only if needed and prints FAT type, cluster size, label, partition window, and mount mode.                                                                                                                                                                                                   |
| `fat mount` / `fat mount ro` / `fat mount rw` | Mount the USB mass-storage block device through the generic block API (read-only by default).                                                                                                                                                                                                                                                    |
| `fat unmount`                                 | Drop the FAT volume and tell USB host to unmount/clean up the block session.                                                                                                                                                                                                                                                                     |
| `fat ls [path]`                               | Uses **`std::fs::read_dir`** and `std::fs::metadata` through the std::fs service layer; lists files/directories.                                                                                                                                                                                                                                 |
| `fat stat <path>`                             | Uses `std::fs::metadata`.                                                                                                                                                                                                                                                                                                                        |
| `fat read <path> [limit]`                     | Uses **`std::fs::File::open` + `Read`**; prints size, read byte count, and UTF-8 text or hex bytes.                                                                                                                                                                                                                                              |
| `fat bench [size [seed]]`                     | Creates/truncates `test.txt` (default 100 KiB) with deterministic SplitMix64 data, writes it through `std::fs`, then reads it back and verifies every byte against the same seed without keeping a full-file buffer. Without `seed` the 64-bit seed comes from the TRNG and is printed with the timings. Size accepts bytes or `k`/`m` suffixes. |

Example on the bench Lexar (FAT16 partition):

```
[xous-console] fat info
FAT FAT16 volume (ro, cluster 16384 bytes, label "NO NAME", partition lba 32 blocks 1957856, table MBR, block size 512)

[xous-console] fat ls
   1048576 $TXRAJNL.DAT
<DIR>        .Spotlight-V100/
...
     1070 Readme.txt
...

[xous-console] fat read Readme.txt 512
FAT read Readme.txt: size=1070, read=512 bytes
This USB Flash Drives has been created with the Memtest86+ USB Installer...

[xous-console] fat bench
fat bench: test.txt 102400 bytes seed=0x47c5e858f38feafe
write: 3362 ms (29 KiB/s)
read+verify: 739 ms (135 KiB/s)
PASS
```

The benchmark stays in 4 KiB chunks: the write phase generates data from the seed and streams it; the read phase regenerates the sequence and compares each chunk, then checks the reported FAT size and EOF. Each run prints a fresh seed so a failed write cannot be mistaken for old file data.

## Code map

| File                | Role                                                                                                                                                                                             |
| ------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `src/fat.rs`        | `BlockStorage` adapter (`fatfs` IO traits over `BlockDevice`, partition window, write-through cache), `FatVolume` path API, MBR/GPT/BPB probing, host unit tests with an in-memory FAT16 volume. |
| `src/service.rs`    | Xous service loop; `std::fs` senres request parsing/response writing, per-PID fd table, mount/auto-mount/unmount, management commands.                                                           |
| `src/senres.rs`     | Server-side Senres serializer/deserializer matching PDDB's `libstd` wire format.                                                                                                                 |
| `src/api.rs`        | `FatCommand` management IPC and `STD_FS_SERVER_NAME`; client helper `client_command`.                                                                                                            |
| `src/main.rs`       | Spawns the service thread (512 KiB stack) on Xous.                                                                                                                                               |
| `libs/block-device` | Generic trait/RPC + `RemoteBlockDevice` client.                                                                                                                                                  |

## Build and tests

```bash
cd xous-core
cargo test -p fatfs-service --lib        # host tests: FAT read/list/write/read-only
cargo check -p block-device
cargo xtask dabao-usb-host --offline
```

The `dabao-usb-host` Xous image build compiles `fatfs-service` into the
service set and builds `dabao-console` with the `usb-host` feature, which
links the `usb` and `fat` commands (and omits the default console commands).
The plain `cargo xtask dabao dabao-console` target keeps the original default
`dabao-console` command set. `fatfs-service` has no board-specific features.
