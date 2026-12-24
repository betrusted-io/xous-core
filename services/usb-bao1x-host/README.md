up# usb-bao1x-host

Low-speed (1.5 Mbps) and full-speed (12 Mbps) USB host stack for the Baochip-1x
BIO block, with a Xous service and a `bio-sim` harness. The USB protocol engine
runs on three BIO cores (core 2 is left free); the Rust crate bridges those cores to
`cotton-usb-host`, `cotton-usb-host-hid`, `cotton-usb-host-msc` and
`cotton-scsi` for the class drivers.

The crate is both:

* a Xous service (`usb-bao1x-host`) that owns the BIO resources, runs the
  power-on bus check, reads MBR block 0 from a mass-storage device, and polls a
  HID boot keyboard and injects keys into the Xous console; and
* a simulation host library (`bio-sim-host`, `--features sim`) that exposes the
  same controller and Cotton integration over bio-sim's driven socket.

## Software Architecture

```
                 Xous service / dabao-console
                     usb-bao1x-host (host CPU side)
                    /                           \
     cotton-usb-host / HID / MSC          Xous BioTransport
        (HostController impl)             (Bao1xHost + BioTransport)
                 |                                |
                 +-------- FIFO0/FIFO1 -----------+
                                  |
                       Baochip-1x BIO (3 cores used; core 2 free)
   core 0 usb_host +----------------+---------------- core 3 usb_rx
     bus timeline, TX bit engine,   |  edge records          packet/CRC decoder,
     command/reply FIFO0/FIFO1,     |  FIFO2                 verdicts + FIFO3 records,
     SOF/frame guard, XFER verdict  |                        STATS / drop records
                                    |
                       core 1 usb_edge (polled D+/D- sampler, fclk)
                                    |
                              USB D+/D-, DIR
                              (PWR is out-of-band on Xous IOX GPIO)
```

## Hardware Architecture

The USB host requires an external transceiver chip, connected in a fashion similar to below:

![reference schematic](./reference-hw.png)

The external transceiver chip is required because any time the BIO is active, weak pull-ups are applied to the BIO pins. On some chips, these are strong enough to impact LS/FS device identification. The bus transceiver ensures reliable operation across all chips. If you plan to go to mass production, do not omit this chip. It may work without it on a one-off bench test, but the allowable process variation means there are chips that require this transceiver.

An additional benefit of the transceiver is it allows operation with a 1.8V VDDIO.

The 51-ohm series resistors are required on the transceiver because the driver is fairly "hot" and exceeds the USB spec limit, and may introduce signal integrity problems without them. The 15k pull-down resistors are a spec requirement for USB host ports, and not optional.

Please note the following banking rules:

- D-/D+ (PC1/PC2) must be on adjacent BIO pins.
- They may be at any location in the BIO bank.
- DIR (PC7 in this example) may be on any pin that is not already used.
- The VBUS power switch (PC3) is optional.

The pins in the reference diagram were used for the bench test; if you re-assign pins, it's recommended to prototype before going to production and verify that the conditions specified above are valid.

The VBUS power switch is provisioned as a signal for system integrators if they want to add a USB multiplexer and toggle between host/device off of a common port. This can also be used to drive a boost regulator for 5V supply. However, it is not required for dedicated host port implementations.

Handling USB type C upstream/downstream negotiation is outside the scope of this implementation.

### BIO firmware

The firmware is in `bio/` and is built by `bio/build.py` into both checked-in
Rust `bio_code!` image macros (`*.rs`) and raw binaries (`*.bin`) for the
simulator. The converter is the canonical copy in
`../../libs/bio-lib/src/c`; it applies the BIO erratum repairs and emits the
post-link checks.

* **`bio/usb_edge/main.c` (core 1, 120 bytes)**
  A single fixed-clock (fclk) polled edge sampler for both data pins, leaving
  core 2 free. It waits for event bit 22 (set by core 0 after `OP_PINS`),
  builds its two-pin mask from event bits 4:0, and polls with a tight
  two-instruction loop so full-speed back-to-back transitions are not missed.
  For every line-state change it pushes a 30-bit timestamp plus status flags
  into FIFO2: bit 31 says the sampled line is SE0, bit 30 is always 0
  (host-transmitted edges are suppressed using event bit 17), bits 29:0 are
  the low 30 bits of the 700 MHz cycle counter (core-id bits cleared).
  D+/D- skew intermediates are filtered: SE1 is ignored, and SE0 is only
  recorded as EOP if it persists across several samples (a transient SE0 during
  a skewed K->J transition emits the K->J record with the falling-edge timestamp).
  The host CPU still claims only cores 0, 1 and 3.

* **`bio/usb_rx/main.c` (core 3)**
  Consumes FIFO2 edge records, recovers the bit period from the SYNC pattern,
  destuffs and deserializes bytes, and validates PID/CRC5/CRC16. It writes
  packet records and STATS records to FIFO3 for the host side (the host parser
  also recognizes a DROP record kind). The
  decoder is also the fast path for host-issued transactions: a clean device
  DATA packet is acknowledged by a verdict event (`EV_V_ACK`, bit 15) before
  the bookkeeping record is stored, so core 0 can transmit the ACK within the
  7.5-bit USB limit. `EV_V_ANY` (bit 14) is used for bad packets/answers.
  Because the polled edge core samples both pins continuously, it also emits a
  non-SE0 release record after each SE0 EOP; core 3 skips that one word so the
  stream matches the old external-clock edge cores. Host-transmitted edges are
  suppressed at the source, so echo mode is device-only. Records are finalized
  promptly when an XFER is not active (or a STATS request is pending), avoiding
  stale FIFO3 records.

* **`bio/usb_host/main.c` (core 0)**
  Implements the host timeline and transmit bit engine at a 700 MHz fclk:
  * a 12 MHz quantum for full speed and 1.5 MHz for low speed;
  * `tx_emit_raw`, a hand-written RISC-V bit-bang loop that must fit inside one
    bit period (58 fclk cycles at full speed);
  * packet encoding (SYNC, bit stuffing, CRC, EOP) and a frame scheduler that
    emits SOF tokens at full speed or keep-alives/low-speed EOPs at 1.5 Mbps;
  * the FIFO0 command / FIFO1 reply interface (opcodes `PINS`, `SPEED`,
    `SOF`, `RESET`, `SEND`, `STATUS`, `RX`, `XFER`);
  * the XFER verdict loop: after transmitting a transaction burst it waits for
    core 3's verdict, sends ACK automatically for good DATA, and reports
    ACK/answer/timeout/no-end;
  * runtime pin configuration: PINS accepts arbitrary adjacent D+/D- pins in
    either order plus an arbitrary DIR pin and polarity/inversion flags. If
    D+ and D- are not adjacent the command returns error 2.  Device VBUS
    power is deliberately out-of-band (Xous IOX GPIO / board policy), not a
    BIO command.  PINS sets event bit 22 to release the polled edge core once
    the pin map is valid.

  Two board-level timing quirks are intentional and should be preserved:
  * after EOP SE0, `tx_emit_raw` actively drives J for one bit before releasing
    the bus; passive rise on the real board was too slow for devices to see a
    valid EOP;
  * inter-packet gap cells use an active J level rather than high-Z.

  Core 0 is a 4 KiB instruction-RAM image.  `bio/build.py` passes an explicit
  `--stack-size 250` for core 0 (image limit `0xF06`), leaving room for
  measured stack use while keeping the stack/image split visible in the build
  script; changes still need size checking via `bio/build.py --listing`.

### Host-side crate

`src/` contains:

| File                | Role                                                                                                                                                                                                                                                                                                                                  |
| ------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `proto.rs`          | Shared host/BIO wire definitions: FIFO0 command opcodes, PINS bits, STATUS flags, XFER outcomes, FIFO3 record format and packet flags, USB PID/CRC helpers, token/data/handshake packet builders, `PinsConfig`, `Status`, `RxPacket`, `RxStats`, `parse_records`, and HID boot-report-to-ASCII mapping including numeric keypad keys. |
| `transport.rs`      | `BioTransport` trait abstracting the BIO FIFOs, clock, timed waits and optional simulation model commands.                                                                                                                                                                                                                            |
| `controller.rs`     | `Bao1xHost<T>`: command/reply transport, FIFO3 parsing, and the `cotton_usb_host::HostController` implementation (`control_transfer`, `bulk_in_transfer`, `bulk_out_transfer`, interrupt pipes, device detect).                                                                                                                       |
| `buscheck.rs`       | Five-step power-on bus check run at service startup and by `usb check`.                                                                                                                                                                                                                                                               |
| `sim_transport.rs`  | `SimTransport`: driven TCP socket implementation used by `bin/bio-sim-host.rs`.                                                                                                                                                                                                                                                       |
| `demo.rs`           | Simulation demonstration used by `bio-sim-host` (Cotton MSC READ(10) block 0 or HID keyboard typing).                                                                                                                                                                                                                                 |
| `xous_transport.rs` | Real hardware `XousBioTransport`: claims BIO cores/FIFOs/pins, loads the embedded firmware images, configures clocks/FIFO events/IOX pads, and accesses the mapped FIFO/SFR registers.                                                                                                                                                |
| `xous_service.rs`   | Xous service: startup bus check, IPC command dispatch, `usb check/msc/kbd/stop/status`, Cotton enumeration/drivers, console keyboard injection, and the persistent MSC block-device backend implementing the generic `block-device` `OP_BLOCK` RPC.                                                                                   |
| `api.rs`            | Xous IPC `HostCommand` request/reply and `client_command` helper.                                                                                                                                                                                                                                                                     |
| `main.rs`           | Xous service entry point (spawns the service thread with a 256 KiB stack).                                                                                                                                                                                                                                                            |

The same `Bao1xHost<T>` is used for hardware and simulation; only the
`BioTransport` implementation changes. `Bao1xHost` is `Clone` via an `Rc` and
is intentionally single-threaded (Xous cooperative scheduling). Cotton's async
`HostController` methods are satisfied with immediately-ready futures, with
synchronous polling inside the BIO transport.

### Xous service

`xous_service::run()` registers `SERVER_NAME` (`_USB host_`), claims the BIO
resources, loads the three firmware programs, runs the five-step bus check
quietly (so early boot logs cannot stall the console), cleans up the bus, then
loops handling IPC commands. When a keyboard session is active the service
polls the interrupt endpoint every 2 ms and injects decoded boot-report
characters with `baochip_api::keyboard::Keyboard::inject_key`; otherwise it
blocks on IPC receive.

Commands accepted over `OP_COMMAND` (`HostCommand { cmd, ok, text }`):

| Command                           | Behavior                                                                                                                                                                                                                                       |
| --------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `usb help`                        | List supported commands.                                                                                                                                                                                                                       |
| `usb check`                       | Run the verbose 5-step bus check (pin/FIFO/decoder, out-of-band power/DIR/input polarity, attach/speed handoff, reset, D+/D- polarity and GET_DESCRIPTOR).                                                                                     |
| `usb msc`                         | Power/enumerate, identify mass storage with Cotton, clear power-on UNIT ATTENTION with TEST UNIT READY/REQUEST SENSE, issue SCSI READ(10) for block 0, print MBR signature/partition info and first 32 bytes, clean up.                        |
| `usb kbd` / `usb kbd_start`       | Power/enumerate, identify a HID keyboard, configure the interface, request boot protocol + infinite idle, and start polled keyboard injection. On a non-keyboard HID device it reports `ERROR: attached device has no HID keyboard interface`. |
| `usb stop` / `usb kbd_stop`       | Stop keyboard polling, unmount any active block session, and clean up the USB port.                                                                                                                                                            |
| `usb power on` / `usb power off`  | Drive the out-of-band device power switch (policy/BMS hook) without involving the BIO.                                                                                                                                                         |
| `usb status`                      | Report current speed, bus idle line, configured pins, keyboard active flag, block-session state, and BIO debug state.                                                                                                                          |
| `usb rawbench [sectors] [rounds]` | Diagnostic raw multi-block MSC benchmark: backs up a scratch region, times READ(10)/WRITE(10), verifies the written data, restores the scratch sectors, and reports KiB/s. Defaults to 64 sectors × 3 rounds (max 2048 sectors total).         |

Default BIO hardware pins are in `xous_transport.rs`: `D+ = 18 (PC2)`,
`D- = 17 (PC1)`, `DIR = 23 (PC7)`.  The board fixture's VBUS switch is
`PWR = 19` (IOX `PC3`, active low), driven by Xous through `IoxHal` as an
out-of-band power policy, not by the BIO; set `HAS_PWR_SWITCH = false` for
boards with always-on VBUS.  The IOX pad pull-ups are disabled, slow slew is
disabled, and the BIO pins use 12 mA drive strength.

## API

### `BioTransport`

```rust
pub trait BioTransport {
    fn flevel(&self) -> u32;                       // four 4-bit FIFO levels
    fn fifo_write(&self, bank: u8, words: &[u32]);
    fn fifo_read(&self, bank: u8, n: u32) -> Vec<u32>;
    fn run_cycles(&self, cycles: u32);             // advance/wait for firmware progress
    fn set_core0_clock_hz(&self, hz: u32);
    fn model_command(&self, cmd: &str) -> Option<String>; // sim only
    fn set_device_power(&self, on: bool) -> Result<(), String>; // out-of-band VBUS
    fn wait_ns(&self, ns: u64) {}                  // hardware timing wait
    fn sfr_extclock(&self) -> Option<u32> { None }
    fn is_hardware(&self) -> bool { false }
    fn now_ms(&self) -> u64 { 0 }
    fn debug_pcs(&self) -> String { String::new() }
}
```

Implementations: `SimTransport` (TCP driven socket) and `XousBioTransport`
(mapped BIO FIFO/SFR registers + HAL service).

### `Bao1xHost<T: BioTransport>`

Construct with `Bao1xHost::new(transport, PinsConfig, debug)`. Public methods
include:

* low-level commands: `configure_pins`, `set_speed_command`, `set_speed_clock`,
  `power`, `sof`, `rx_config`, `reset_bits`, `reset_20us`, `status`,
  `status_line`;
* FIFO/records: `push_words`, `wait_reply`, `simple`, `clear_rx`,
  `wait_stats`, `send_packet_sync`, `wait_own_packet`, `interrupt_poll_once`,
  `xfer_raw`;
* transaction helpers: `control_sync` (also used by Cotton's
  `control_transfer`); the Cotton `HostController` implementation wires
  `bulk_in_transfer`/`bulk_out_transfer` to internal `do_bulk_in`/`do_bulk_out`
  and exposes the `InterruptPipe`/`DeviceDetectStream` streams, plus
  `XferReply::outcome()`, `packet()`, `is_ack()`;
* diagnostics/sim hooks: `transport`, `pins`, `qper`, `speed`, `retries`,
  `debug`, `note_retry`, `log`, `model_command`, `model_status`.

`PinsConfig` carries the 5-bit BIO pin numbers (`dp`, `dm`, `dir`) plus
`dir_high` and `inverted` polarity flags. Device VBUS power is controlled by
`BioTransport::set_device_power` (IOX GPIO/BMS on Xous, model command in the
simulator) rather than by the BIO. `Status::line()` returns
the decoded idle line (`SE0`, `D+`, `D-`, `SE1`).

The Cotton integration (`impl HostController for Bao1xHost<T>`) supplies
control transfers, bulk IN/OUT with DATA0/DATA1 toggles and retries, interrupt
pipes, and a reset/detect stream. That is what lets the Xous service and
simulation runner use `UsbBus`, `IdentifyHid`, `Hid`, `IdentifyMassStorage`,
`MassStorage`, and Cotton SCSI without a second USB stack.

### IPC API for console clients

```rust
use usb_bao1x_host::api::client_command;

let reply = client_command(&xns, "usb msc")?;
if reply.ok {
    println!("{}", reply.text);
}
```

The service exports `SERVER_NAME = "_USB host_"` and listens for
`OP_COMMAND = 1` on a `HostCommand` memory message.  It also implements
`block_device::OP_BLOCK` (`libs/block-device`) for mounted mass-storage
devices: `MOUNT` powers/enumerates the MSC device and returns capacity,
`READ`/`WRITE` execute one 512-byte sector, `INFO` reports the session and
`UNMOUNT` releases it.  This keeps USB transport/class code separate from
filesystem services such as `services/fatfs-service`; any future block
transport can implement the same generic interface without modifying the USB
host stack.

The `dabao-console` `fat` command lives in the FAT service layer
(`fatfs-service` + `std::fs`), not in this crate; see
`../fatfs-service/README.md`.

* **SCSI UNIT ATTENTION handling.** Some drives (notably Kingston) report
  `CHECK CONDITION` with sense key 6 / ASC 0x28 on their first command after
  reset. The MSC path primes with TEST UNIT READY, acknowledges the sense via
  REQUEST SENSE, and retries READ CAPACITY/READ(10) on sense key 6; without
  this a drive that works on PCs fails its first READ(10) with status 1.

## Trade-offs and constraints

* **Three-core split vs. a firmware-only host.** One polled edge core
  timestamps both data pins with a tight two-instruction loop, core 3 decodes
  packets in parallel with core 0's transmit timeline, and core 0 can ACK a
  device answer without round-tripping through the host CPU. Core 2 is free
  for other BIO users (for example the TRNG). Trying to move the edge sampler
  into core 0's XFER wait loop saved another core but left no room for a
  deadline check in the tight sample loop; a per-sample timeout check broke
  full-speed decoding, so the dedicated polled core is the current design.
  The cost remains a fixed three-core/FIFO/event contract and tight
  instruction-RAM budgets (core 0 is the limiting image).
* **Hand-written bit engine.** Full-speed bit time is 58 cycles at 700 MHz;
  C code with normal function calls and branches could not reliably emit
  SYNC/data/stuffing/EOP in time. `tx_emit_raw` and the decoder's inner loop
  are naked assembly, and fixes are validated against the simulator and
  hardware rather than by ordinary refactoring.
* **Active J EOP/gap cells.** Passive bus rise on the real Dabao board was
  slow enough that devices did not accept SETUP/EOP reliably. Driving J for
  one bit after SE0 and using active J inter-packet gaps fixed hardware
  handshakes but consumes one bit of the timing budget; keep this behavior
  unless a board-level change is validated.
* **Polling and cooperative Xous.** The service does not currently use the
  BIO interrupt lines; it polls FIFO state/records and sleeps (2 ms while a
  keyboard session is active). `run_cycles` yields the Xous scheduler so
  console/log services stay live. Hardware NAK handling sleeps 1 ms with a
  1000-NAK budget because real mass-storage devices NAK for tens of
  milliseconds during flash access; simulation keeps a short cycle delay.
* **Out-of-band device power.** The BIO firmware has no PWR pin, PWR polarity,
  or `POWER` opcode; it only drives D+/D- and DIR. Xous owns the optional VBUS
  switch (Dabao fixture: IOX PC3 active low) so boards without a switch can
  no-op it and BMS/user policy can cut power independently.
* **Reset and SOF timing.** Hardware uses a >=10 ms bus reset and enables SOF
  during active transfers so devices do not suspend after 3 ms of idle.
  Simulation keeps the reference scripts' short reset. The boot/console check
  turns SOF back off and powers the port down on cleanup.
* **Debug logging off in Xous.** Per-transfer formatting is gated on
  `debug` and `Bao1xHost` is constructed with `debug=false` in the service;
  serial/log throughput otherwise distorts timing and can wedge the console.
* **Scope.** Low and full speed only, one external port, no hub support
  (`device_events_no_hubs`), and no high-speed chirp/host support. The stack
  implements control, bulk and interrupt IN polling needed by HID boot
  keyboards and the Cotton mass-storage class; isochronous transfers are not
  implemented.
* **Errata-safe converter.** C firmware is compiled for `riscv32-freestanding`
  with the reserved BIO registers (`x16..x31`) fixed; the canonical converter
  patches the BIO phantom-register errata and runs post-link errata checks.
  Changes to C or generated `.rs` files must go through `bio/build.py`.

## Firmware build

```bash
cd xous-core/services/usb-bao1x-host/bio
python3 build.py --listing
```

This emits `usb_{host,edge,rx}/{*.rs,*.bin}` (plus `*.dis` with `--listing`)
and prints post-link errata results and image sizes. `--listing` produces
disassembly listings for review; omit it for a faster build. Simulator tests
use the module copies under `bio-sim/sw/usb_*`; keep those copies in sync (or
symlink them during co-development) when this firmware changes. `STACK_BYTES`
in `bio/build.py` sets the per-image stack reservation passed to
`clang2rustasm.py --stack-size` (core 0 is explicitly 250 B, leaving the image
limit at `0xF06`).

## Simulation and regression documentation

See [`bio-sim/USB_HOST.md`](../../../bio-sim/USB_HOST.md) for:

* how the USB configs, device models, Python clients, trace checker, and
  `bio-sim-host` runner fit together;
* the full green regression commands for the Rust host suite and the raw
  bio-sim USB regression, including a portable Linux runner
  `bio-sim/usb-scripts/usb_host_regression.py`;
* descriptions of every test case and known simulator/hardware differences.
