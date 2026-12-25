# BIO Libraries

This is where various BIO applications live.

## User Notes

BIO applications are partially composable, with resource conflicts worked out at runtime.
Every BIO application declares its resource usage, and its constructor checks with the
BIO service to see if there are sufficient resources to run the application.

Resources are allocated on a first-come, first-serve basis. Generally speaking, there
should always be the resources to run one BIO application at a time. Some applications
may be able to run concurrently, but this would often be more the exception than
the rule.

## Library Author Notes

Conventions:

- All libraries should implement the `Resources` trait. This returns a `ResourceSpec` which
enables the runtime tracking of what resources are used by which application.
- All libraries should implement a `Drop` trait that frees up the resources when the object
goes out of scope.
- The `baosec` platform reserves `FIFO0` and one core (`Core0`) to process the output of the TRNG. Applications intending to be compatible with this platform should thus avoid using these resources.

### API references

Traits are documented in-line with their definition:

- See `libs/bao1x-api/src/bio_resources.rs` for the `BioResources` trait. These traits are concerned with communicating to the dynamic resource tracker to determine if the application can be run on the current system.
- See `libs/bao1x-api/src/bio.rs` for the `BioApi` trait. These traits are concerned with configuring the actual hardware itself.

BIO assembly code must be wrapped in the `bio_code` macro. Arguments are:

- a name for the function that returns the code as a `&[u8]`
- a unique name that identifies the start of the code. The name must be unique across the entire application image, and the only requirement is that the name is unique.
- a unique name that identifies the end of the code. The name must be unique across the entire application image, and the only requirement is that the name is unique.
- a comma-delimited list of strings that are the assembly instructions themselves

### Register map reference

FIFO - 8-deep fifo head/tail access. Cores halt on overflow/underflow.
- x16 r/w  fifo[0]
- x17 r/w  fifo[1]
- x18 r/w  fifo[2]
- x19 r/w  fifo[3]

Quantum - core will halt until host-configured clock divider pules occurs,
or an external event comes in on a host-specified GPIO pin.
- x20 -/w  halt to quantum

GPIO - note clear-on-0 semantics for bit-clear for data pins!
  This is done so we can do a shift-and-move without an invert to
  bitbang a data pin. Direction retains a more "conventional" meaning
  where a write of `1` to either clear or set will cause the action,
  as pin direction toggling is less likely to be in a tight inner loop.
- x21 r/w  write: (x26 & x21) -> gpio pins; read: gpio pins -> x21
- x22 -/w  (x26 & x22) -> `1` will set corresponding pin on gpio
- x23 -/w  (x26 & x23) -> `0` will clear corresponding pin on gpio
- x24 -/w  (x26 & x24) -> `1` will make corresponding gpio pin an output
- x25 -/w  (x26 & x25) -> `1` will make corresponding gpio pin an input
- x26 r/w  mask GPIO action outputs

Events - operate on a shared event register. Bits [31:24] are hard-wired to FIFO
level flags, configured by the host; writes to bits [31:24] are ignored.
- x27 -/w  mask event sensitivity bits
- x28 -/w  `1` will set the corresponding event bit. Only [23:0] are wired up.
- x29 -/w  `1` will clear the corresponding event bit Only [23:0] are wired up.
- x30 r/-  halt until ((x27 & events) != 0), and return unmasked `events` value

Core ID & debug:
- x31 r/-  [31:30] -> core ID; [29:0] -> cpu clocks since reset

### Building from C

The BIO now supports a C-to-BIO code flow. It relies on the Zig C toolchain,
installable via Python.

The intended flow is for developers to write their BIO modules in C, and translate
these into a Rust macro that is then incorporated into the `bio-lib` ecosystem.
Thus, we adopt the following policy assumptions:

- The resulting Rust macro is checked into `xous-core` as the buildable artifact by most users
- Only developers looking to modify or create C code need to install the Zig toolchain
- It's assumed that you have Python 3.8 or later and a system that can support Zig's prerequisites

#### Installing Zig

To install Zig, on most systems you will need to run a command similar to:

`python3 -m pip install ziglang`

The scripts were tested against zig version 0.15.2. It's noted that the API has been changing rapidly
on Zig, so if the script isn't working for you try installing the specific version referenced here.
The build script was tested on Linux and Windows, but with the significant caveat that it does
not seem to work under WSL1 due to some filesystem APIs it relies upon that are not supported
by WSL1.

#### Building Rust assembly from C

- `cd libs/bio-lib/src/c`
- `zig build -Dmodule=<program>` or `python3 -m ziglang build "-Dmodule=<program>"`, depending on your zig install method

The above script will automatically scan for the C source, compile it into a clang assembly intermediate,
then translate it into a Rust assembly macro file, along with applying any erratum patches as needed.

You can also run the clang-to-rust converter stand-alone with `python3 .\clang2rustasm.py <program>`

#### Conventions

- A collection of useful header files are kept in `include`
- Each BIO C-library is contained in a directory inside `src/c`
- The `mod.rs` file inside the `src/c/<program>` contains all the Rust code to make the BIO program callable
- `main.c` contains the C code
- `<program>.rs` is the Rust macro assembly - it is autogenerated
- Adding a new module requires adding the directory to the `mod.rs` inside `src/c`

### ERRATA

There are significant errata in the BIO block. Most are automatically mitigated by the C compiler toolchain. However, those writing hand-assembly for the BIO are strongly advise to review [BLEP-001](https://github.com/baochip/baochip-1x/blob/main/blep/blep-001-2026.md).
