// BIO USB host core 0: bus timeline, transmit, host command interface.
// Speaks the OP_* protocol documented below.
//
// Reviewer's map of the three-core USB firmware (core 2 is left free):
//   core 0 (this file)  owns the bus timeline and host-issued packets.  The
//                       host CPU talks to it with commands in FIFO0 and reads
//                       replies from FIFO1.  It also schedules SOF/keep-alive
//                       frames and, for an OP_XFER, waits for core 3's verdict
//                       and emits the ACK itself when device DATA is good.
//   core 1 (usb_edge)   polls both data pins and pushes edge records into
//                       FIFO2 (host-transmitted edges are suppressed).
//   core 3 (usb_rx)     turns FIFO2 edge records into FIFO3 packet records,
//                       validates PIDs/CRCs, and raises the shared verdict
//                       events that wake core 0's XFER loop.
//
// Shared event bits used by this file and core 3:
//   bits 4:0   lower data-pin index for the polled edge core (set by OP_PINS)
//   bit 22     pin map ready, set by OP_PINS to release the polled edge core
//   bit 17     host transmitting (held by tx_emit_raw; the polled edge core
//              suppresses host-driven edge records)
//   bit 23     full-speed mode (set/cleared by OP_SPEED; legacy edge flag)
//   bits 11..15: RX_ECHO, STATS request, XFER active, verdict ANY/ACK.
//
// Host command protocol (FIFO0 commands -> FIFO1 replies)
// =======================================================
// The host CPU sends 32-bit words to FIFO0. A command word is
//   [31:24] opcode, [23:0] payload.
// Simple commands are one word. OP_SEND/OP_XFER are a burst: a packet header
// word followed by ceil(length/4) little-endian packet bytes (raw wire bytes:
// PID + payload + CRC), then the next header word, and so on. Core 0 encodes
// those bytes into cells; it does not generate PIDs or CRCs.
//
// Replies on FIFO1 have top byte 0x80|op on success, with a 24-bit payload;
// errors have top byte 0xFF, [15:8] op and [7:0] error code:
//   1  unknown opcode / bad burst opcode
//   2  bad pins (D+ and D- not adjacent; see OP_PINS)
//   3  not configured (PINS and SPEED must be set; RESET and bursts check)
//   4  packet too long (more than 67 bytes, including PID and CRC16)
//   6  zero-length packet (a burst packet needs at least 1 byte)
//   (5 was removed with the old OP_POWER command)
//
// OP_PINS = 1   payload: [4:0] D+ BIO pin, [9:5] D- BIO pin,
//                         [14:10] DIR BIO pin, [15] DIR drive-high level,
//                         [16] invert data inputs.
//   D+ and D- must be adjacent pins (difference 1), either order; otherwise
//   error 2. DIR must be a distinct pin. Pins are 5-bit BIO pin numbers
//   0..31. Device power is out-of-band (there is no PWR pin in this command).
//   Success payload: 4 (protocol version). Also releases the polled edge core
//   (event bit 22) once the pin map is valid.
// OP_SPEED = 2  payload bit0: 1 = full speed (12 Mbps), 0 = low speed
//               (1.5 Mbps). Success payload: measured QPER (core-0 quantum
//               period in fclk cycles per 256 quantum ticks).
// OP_SOF = 4    payload bit0 enables/disables SOF (full speed) or keep-alive
//               (low speed) frame markers. Success payload: 0.
// OP_RESET = 5  payload: SE0 duration in quantum periods (0 is treated as 1).
//               Requires PINS and SPEED (otherwise error 3). Clears the frame
//               number. Success payload: 0.
// OP_SEND = 6   burst command (see below); no answer is awaited. Success
//               payload: [10:0] frame number in which the burst was sent.
// OP_STATUS = 7 payload 0. Reply payload:
//                 [10:0]  frame number
//                 [11]    D+ sample (1 = high)
//                 [12]    D- sample (1 = high)
//                 [18:13] flags: bit0 PINS_OK, bit1 SPEED_OK, bit2 FULL,
//                         bit3 unused, bit4 SOF, bit5 RESETTING
//               D+/D- samples are physical bus levels (input inversion is
//               corrected before reporting).
// OP_RX = 8     payload bit0 = echo (also report host-transmitted packets with
//               PF_OWN), bit1 = request a core-3 STATS record. Success
//               payload: current shared event bits [23:0].
// OP_XFER = 9   burst command that waits for and ACKs the device's answer
//               (see below).
//
// Burst format for OP_SEND / OP_XFER:
//   header: [31:24] OP_SEND (the last header may be OP_SEND or OP_XFER),
//           [23:12] reserve bits (last header only; answer window in bit
//                   times), [11] SEND_MORE (another packet follows),
//           [10:0]  packet length in bytes (1..67).
//   Then ceil(length/4) little-endian payload words (unused high bytes zero).
//   Every header except the last has OP_SEND and SEND_MORE=1; the last has
//   SEND_MORE=0 and opcode OP_SEND or OP_XFER. Each packet is raw wire bytes:
//   PID + up to 64 payload bytes + CRC16, at most 67 bytes.
//
// Packet timing and OP_XFER:
//   Core 0 inserts 3 active-J gap cells between packets in a burst. If SOF is
//   enabled, a burst that would collide with the next frame marker is deferred
//   until after the SOF/keep-alive. OP_SEND reserves reserve+2 bit times
//   before the next burst starts and replies with the frame number.
//   OP_XFER sets EV_XFER before transmitting, then waits for core 3's verdict
//   until en + reserve + 4 bit times (reserve should cover the maximum
//   expected answer, including bit stuffing and decoding). If core 3 reports
//   a clean DATA0/DATA1 packet (EV_V_ACK), core 0 immediately emits the
//   pre-encoded ACK and reports outcome 0. Any other answer reports outcome
//   1; no answer reports outcome 2. XFER reply payload:
//     [13:11] outcome: 0 ACK, 1 answer, 2 timeout (3 is reserved as no-end
//                      in the Python client), [10:0] frame number.
//   The device answer is also placed on FIFO3 by core 3 with PF_RESP set;
//   read it from FIFO3 after the XFER reply.
//
// Device power is not handled by this core: drive the board VBUS switch from
// the host CPU/Xous side.
//
// This core is deliberately small and allocation-free: all state is static
// (`s_g`), and the hot paths are hand-written assembly because a full-speed
// bit is only 58 fclk cycles at 700 MHz.  Keep changes within the 4 KiB core-0
// instruction RAM and run bio/build.py to check post-link errata and size.
#include <stdint.h>
#include "bio.h"

#define ERRATA_ALIGN __attribute__((aligned(8)))

// Event bit layout shared with the edge and decoder cores.
#define EV_PINS_MASK   0x1Fu       // bits 0..4: lower data pin index
#define EV_ECHO        (1u << 11)
#define EV_STATS_REQ   (1u << 12)
#define EV_XFER        (1u << 13)
#define EV_V_ANY       (1u << 14)
#define EV_V_ACK       (1u << 15)
#define EV_VERDICTS    (EV_V_ANY | EV_V_ACK)

#define FIFO0_NE       (1u << 24)  // FIFO0 non-empty (level > 0)
#define FIFO1_NF       (1u << 26)  // FIFO1 not full (level < 8)

#define OP_PINS   1u
#define OP_SPEED  2u
#define OP_SOF    4u
#define OP_RESET  5u
#define OP_SEND   6u
#define OP_STATUS 7u
#define OP_RX     8u
#define OP_XFER   9u

// Cell bytes are also byte offsets into s_cellval (4 bytes per entry).
#define C_IDLE 0u
#define C_J    4u
#define C_K    8u
#define C_SE0  12u

#define CY_MASK 0x3FFFFFFFu
#define CY_HALF 0x20000000u

#define TXBUF_CELLS 676u

// Global state, shared by the command parser and the burst emitter.  This is
// a flat array (rather than a struct) so the hand-written asm can address
// fields by constant offsets and keep the code compact.
//
// Pin masks are 32-bit GPIO masks derived once from the runtime PINS command.
// G_J_MASK/G_K_MASK swap with speed because USB's J/K polarity depends on
// speed and on which pin is D+ vs. D-.
//
// G_QPER is the measured core-0 quantum period in fclk cycles per 256 ticks;
// G_BITC is the rounded cycles per bit.  G_SF_NEXT is the 30-bit cycle target
// for the next SOF/keep-alive frame; F_DIRTY asks for a frame packet rebuild
// when the speed/frame number changes.
//
// G_CMD_STATE is the FIFO0 command parser state:
//   0 idle, 1 reading the next packet header of a burst, 2 reading payload
//   words, 3 burst is ready to transmit.  G_LEFT/G_CELLS track payload words
//   and encoded cell-schedule length; G_RESERVE is the trailing answer window
//   in bit times on the last header of an XFER/SEND burst.
//
// G_BUS_READY is a 30-bit timestamp before which the host must not drive the
// bus (after EOP/answer/keep-alive); G_OUT_RECV/G_OUT_DRIVE are the GPIO
// values for receive and drive states.
//
// state word indices: avoid offsets 20 mod 32 (index % 8 == 5)
enum {
    G_DP_MASK = 0, G_DM_MASK, G_DATA_MASK, G_DIR_MASK,
    G_J_MASK = 6, G_K_MASK, G_OUT_RECV, G_OUT_DRIVE,
    G_QPER, G_BITC, G_SF_NEXT,
    G_FRAME_NUM = 14, G_BUS_READY, G_FLAGS,
    G_CMD_STATE, G_LAST_OP, G_B_ERR,
    G_CELLS = 20, G_RESERVE, G_PKT_MORE, G_LEFT,
    G_PKT_LEN = 25
};
static ERRATA_ALIGN uint32_t s_g[26];

#define F_PINS_OK   (1u << 0)
#define F_SPEED_OK  (1u << 1)
#define F_FULL      (1u << 2)
#define F_SOF       (1u << 4)
#define F_RESETTING (1u << 5)
#define F_DIR_HIGH  (1u << 6)
#define F_INV       (1u << 8)
#define F_DIRTY     (1u << 9)
#define F_SFN_SHIFT 16u
#define F_SFN_MASK  (0x3Fu << F_SFN_SHIFT)

// s_txbuf holds a cell schedule (one byte per quantum period, each byte a
// byte offset into s_cellval).  TXBUF_CELLS covers the largest burst this
// firmware accepts; the extra 18 bytes at s_txbuf + TXBUF_CELLS hold the
// pre-encoded ACK packet so the verdict path only has to call tx_emit().
// s_auxbuf caches the current SOF packet/keep-alive cell schedule, and s_pkt
// receives one packet's raw bytes from FIFO0 before it is encoded.
static ERRATA_ALIGN uint8_t s_txbuf[TXBUF_CELLS + 18u];
static ERRATA_ALIGN uint8_t s_auxbuf[36];
static ERRATA_ALIGN uint8_t s_pkt[67];
// Per-cell output values: index is C_IDLE, C_J, C_K, C_SE0.
// Cell values include the current DIR level so drive_cell() can simply
// write s_cellval[cell>>2] and choose data-pin input vs. output direction.
// C_IDLE releases the data pins (receive); J/K drive the bus differentially.
static ERRATA_ALIGN uint32_t s_cellval[4];

// Hardware register helpers without memory clobbers (single core owns s_g).
static inline void hw_mask(uint32_t v) { __asm__ volatile ("mv x26, %0" :: "r"(v)); }
static inline void hw_out(uint32_t v) { __asm__ volatile ("mv x21, %0" :: "r"(v)); }
static inline uint32_t hw_in(void) {
    uint32_t v;
    __asm__ volatile ("mv %0, x21" : "=r"(v));
    return v;
}
static inline void hw_setout(uint32_t v) { __asm__ volatile ("mv x24, %0" :: "r"(v)); }
static inline void hw_setin(uint32_t v) { __asm__ volatile ("mv x25, %0" :: "r"(v)); }
static inline void hw_txf1(uint32_t v) { __asm__ volatile ("mv x17, %0" :: "r"(v)); }
static inline uint32_t hw_rxf0(void) {
    uint32_t v;
    __asm__ volatile ("mv %0, x16" : "=r"(v));
    return v;
}
static inline void hw_evset(uint32_t v) { __asm__ volatile ("mv x28, %0" :: "r"(v)); }
static inline void hw_evclr(uint32_t v) { __asm__ volatile ("mv x29, %0" :: "r"(v)); }
static inline void hw_waitq(void) { __asm__ volatile ("mv x20, zero" ::: "memory"); }
static inline void hw_evmask(uint32_t v) { __asm__ volatile ("mv x27, %0" :: "r"(v)); }

#define set_gpio_mask hw_mask
#define write_gpio_pins hw_out
#define read_gpio_pins hw_in
#define set_output_pins hw_setout
#define set_input_pins hw_setin
#define push_fifo1 hw_txf1
#define pop_fifo0 hw_rxf0
#define set_event_bits hw_evset
#define clear_event_bits hw_evclr
#define set_event_mask hw_evmask
#define wait_quantum hw_waitq

static inline uint32_t raw_events(void) {
    uint32_t v;
    __asm__ volatile ("mv %0, x30" : "=r"(v));
    return v;
}

static inline uint32_t wait_q_clk(void) {
    uint32_t v;
    __asm__ volatile ("mv x20, zero\n\tmv %0, x31" : "=r"(v) :: "memory");
    return v;
}

static inline uint32_t hw_clk0(void) {
    uint32_t v;
    __asm__ volatile ("mv %0, x31" : "=r"(v));
    return v;
}

// x31 carries a 30-bit cycle counter (bits31:30 are the core id).  Shift the
// difference into the signed 32-bit range so comparisons stay correct across
// the 1.53 s wrap (at 700 MHz).
static inline int32_t cyc_diff(uint32_t a, uint32_t b) {
    return (int32_t)((a - b) << 2) >> 2;
}

static inline int cyc_due(uint32_t now, uint32_t target) {
    return cyc_diff(now, target) >= 0;
}

// True when G_BUS_READY is still in the near future.  Deadlines are always
// within a few ms, so older timestamps (more than half a 30-bit wrap ago) are
// treated as already due instead of looking far in the future.
static inline int bus_wait(uint32_t now, uint32_t ready) {
    return ((now - ready) & CY_MASK) > 0x3FC00000u;
}

static void ev_set(uint32_t mask, uint32_t value) {
    uint32_t ev = raw_events();
    uint32_t set = value & mask & ~ev;
    uint32_t clr = (~value) & mask & ev;
    if (clr) clear_event_bits(clr);
    if (set) set_event_bits(set);
}

// Rebuild the receive/drive GPIO words and the four cell levels from the
// current pin map and DIR polarity (F_DIR_HIGH).  DIR is input in receive
// state (x25) and output in drive state (x24).  Device power is controlled
// out-of-band by the host CPU, never by this core.  At the USB level, J is
// D+ high in full speed and D- high in low speed, so G_J_MASK/G_K_MASK are
// assigned by OP_SPEED (and refreshed by OP_PINS).
static void recompute_out(void) {
    uint32_t fl = s_g[G_FLAGS];
    uint32_t dir_mask = s_g[G_DIR_MASK];
    uint32_t dh = (fl & F_DIR_HIGH) ? 1u : 0u;
    uint32_t dir_recv = dh ? 0u : dir_mask;
    uint32_t dir_drive = dh ? dir_mask : 0u;
    s_g[G_OUT_RECV] = dir_recv;
    s_g[G_OUT_DRIVE] = dir_drive;
    s_cellval[0] = s_g[G_OUT_RECV];
    s_cellval[C_J >> 2] = s_g[G_OUT_DRIVE] | s_g[G_J_MASK];
    s_cellval[C_K >> 2] = s_g[G_OUT_DRIVE] | s_g[G_K_MASK];
    s_cellval[C_SE0 >> 2] = s_g[G_OUT_DRIVE];
}

static inline uint32_t toggle_lvl(uint32_t l) { return 12u - l; }

// Drive one cell of the cell schedule.  C_IDLE is the inter-packet idle
// state: release the data pins (input) so the device's pull-up/pull-down sets
// the J/K idle level.  Every other cell (J, K, SE0) drives the data pins.
// The DIR pin is controlled by the cell value itself (see recompute_out()).
static void drive_cell(uint32_t cell) {
    write_gpio_pins(s_cellval[cell >> 2]);
    if (cell == C_IDLE) set_input_pins(s_g[G_DATA_MASK]);
    else set_output_pins(s_g[G_DATA_MASK]);
}

// Hand-written bit engine: arguments in a0..a5 (buf, n, start_out, end_out,
// cellval, data_mask). Must fit in one bit period (58 fclk cycles at FS).
//
// `buf` is a cell schedule of n bytes (values C_IDLE/C_J/C_K/C_SE0, used as
// byte offsets into cellval).  Each call to the x20 quantum instruction waits
// for the next core-0 tick; the loop emits one cell per tick.  `start_out`
// and `end_out` receive the cycle timestamps of the first cell and the end
// of the packet so the caller can schedule bus_ready/frame times.
//
// Trailing EOP handling is deliberate:
//   - The last cell of encode_pkt() is SE0; the loop makes it last a full bit,
//     then drives J for one more bit, then releases the data pins and waits
//     one idle bit before returning.
//   - Driving J actively makes the EOP visible to real devices even though
//     the board's passive rise is slow; the final idle bit gives the device
//     time to see the released bus and is part of the measured `end_out`.
//   - Inter-packet gap cells are generated as active C_J (not C_IDLE) by
//     begin_encode_packet()/encode_pkt() for the same reason.
// Event bit 17 is held set for the whole call so the polled edge core
// suppresses host-transmitted records.
static __attribute__((naked)) void tx_emit_raw(const uint8_t *buf, uint32_t n,
                                               uint32_t *start_out, uint32_t *end_out,
                                               const uint32_t *cellval, uint32_t data_mask) {
    __asm__ volatile (
        "lui t0, 0x20\n\t"
        "mv x28, t0\n\t"          // assert event bit 17: host transmitting
        "add a1, a0, a1\n\t"      // end pointer
        "lbu t1, 0(a0)\n\t"
        "add t2, t1, a4\n\t"
        "lw t0, 0(t2)\n\t"
        "mv x20, zero\n\t"        // wait for first cell
        "beqz t1, .Ltx_fidle\n\t"
        "mv x21, t0\n\t"
        "mv x24, a5\n\t"
        "j .Ltx_fnext\n\t"
        ".Ltx_fidle:\n\t"
        "mv x25, a5\n\t"
        "mv x21, t0\n\t"
        ".Ltx_fnext:\n\t"
        "mv t1, x31\n\t"
        "sw t1, 0(a2)\n\t"
        "addi a0, a0, 1\n\t"
        "lbu t1, 0(a0)\n\t"
        "add t2, t1, a4\n\t"
        "lw t0, 0(t2)\n\t"
        // Main loop state: a0 points at the next scheduled cell, t1 holds
        // its cell byte, t0 its GPIO value, a1 is the end pointer.  C_IDLE
        // releases the data pins; J/K/SE0 drive them (the DIR pin is already
        // encoded in cellval by recompute_out()).
        ".Ltx_wloop:\n\t"
        "mv x20, zero\n\t"        // wait for next cell
        "beqz t1, .Ltx_loop_idle\n\t"
        "mv x21, t0\n\t"
        "mv x24, a5\n\t"
        ".Ltx_adv:\n\t"
        "addi a0, a0, 1\n\t"
        "beq a0, a1, .Ltx_lastwait\n\t"
        "lbu t1, 0(a0)\n\t"
        "add t2, t1, a4\n\t"
        "lw t0, 0(t2)\n\t"
        "j .Ltx_wloop\n\t"
        ".Ltx_loop_idle:\n\t"
        "mv x25, a5\n\t"
        "mv x21, t0\n\t"
        "j .Ltx_adv\n\t"
        ".Ltx_lastwait:\n\t"
        "mv x20, zero\n\t"        // let the last cell last a full bit
        "lw t1, 4(a4)\n\t"        // drive J for one bit so EOP returns to idle fast
        "mv x21, t1\n\t"
        "mv x20, zero\n\t"
        "mv x25, a5\n\t"          // release data pins: bus returns to J via pull-ups
        "lw t1, 0(a4)\n\t"
        "mv x21, t1\n\t"
        "mv x20, zero\n\t"        // idle after the packet
        "mv t1, x31\n\t"
        "sw t1, 0(a3)\n\t"
        "lui t0, 0x20\n\t"        // clear event bit 17: host no longer transmitting
        "mv x29, t0\n\t"
        "ret\n\t"
    );
}

static inline void tx_emit(const uint8_t *buf, uint32_t n, uint32_t *start_out, uint32_t *end_out) {
    tx_emit_raw(buf, n, start_out, end_out, s_cellval, s_g[G_DATA_MASK]);
}

static void emit_frame(void);
static void maybe_service_frame(void);

// Encode one packet (SYNC + bytes + bit stuffing + EOP) into buf at cnt.
// The caller guarantees the destination has room.
//
// The output is a cell schedule: one byte per bit time, and each byte is the
// cell value to drive (C_J/C_K/C_SE0; C_IDLE is the released-bus value).
// It starts from the idle J level and emits the 8 SYNC bit cells (a zero
// toggles the level; the final one repeats it), then data LSB-first.  A one
// bit repeats the current level and toggles after six consecutive ones to
// insert the stuff bit; a zero toggles the level.  The two trailing C_SE0
// cells are the two-bit EOP; tx_emit_raw appends the active-J release bit
// after them.
//
// `service` is true for burst packets: if a frame boundary is near during a
// long encode, poll maybe_service_frame() so the host does not miss a SOF.
// The ACK packet is encoded with service=0 into a separate tail buffer.
static uint32_t encode_pkt(uint8_t *buf, uint32_t cnt,
                           const uint8_t *bytes, uint32_t nbytes, uint32_t service) {
    uint32_t level = C_J, ones = 1;
    for (uint32_t k = 0; k < 7u; k++) {
        level = toggle_lvl(level);
        buf[cnt++] = (uint8_t)level;
    }
    buf[cnt++] = (uint8_t)level;
    if (service && (s_g[G_FLAGS] & F_SOF)) maybe_service_frame();
    for (uint32_t bi = 0; bi < nbytes; bi++) {
        uint32_t b = bytes[bi];
        for (uint32_t k = 0; k < 8u; k++) {
            if ((b >> k) & 1u) {
                buf[cnt++] = (uint8_t)level;
                if (++ones == 6u) {
                    level = toggle_lvl(level);
                    buf[cnt++] = (uint8_t)level;
                    ones = 0;
                }
            } else {
                level = toggle_lvl(level);
                buf[cnt++] = (uint8_t)level;
                ones = 0;
            }
        }
        if (service && (s_g[G_FLAGS] & F_SOF)) maybe_service_frame();
    }
    buf[cnt++] = C_SE0;
    buf[cnt++] = C_SE0;
    return cnt;
}

// Pre-encode the single-byte ACK handshake packet (PID 0xD2) into the tail
// of s_txbuf.  The XFER verdict path reuses this schedule every time without
// spending time encoding it after the device's EOP.
static void build_ack_cells(void) {
    uint8_t b = 0xD2u;
    encode_pkt(s_txbuf + TXBUF_CELLS, 0, &b, 1u, 0u);
}

static uint32_t crc5_11(uint32_t v) {
    uint32_t crc = 0x1Fu;
    for (uint32_t i = 0; i < 11u; i++) {
        uint32_t bit = (v >> i) & 1u;
        crc = (crc ^ bit) & 1u ? (crc >> 1) ^ 0x14u : crc >> 1;
    }
    return crc ^ 0x1Fu;
}

// Build the next frame marker into s_auxbuf and cache its cell count in
// F_SFN_MASK.  Full speed sends a real SOF token (PID 0xA5 + 11-bit frame
// number + CRC5).  Low speed has no SOF token; the host emits a keep-alive
// EOP (two SE0 bit cells) each 1.5 ms frame instead.  The caller sets F_DIRTY
// after each emitted frame so the next SOF token gets the incremented frame
// number.
static void prep_sof(void) {
    uint32_t fl = s_g[G_FLAGS];
    uint32_t n;
    if (fl & F_FULL) {
        uint8_t pkt[3];
        uint32_t f = s_g[G_FRAME_NUM] & 0x7FFu;
        uint32_t tok = f | (crc5_11(f) << 11);
        pkt[0] = 0xA5u;
        pkt[1] = (uint8_t)(tok & 0xFFu);
        pkt[2] = (uint8_t)(tok >> 8);
        n = encode_pkt(s_auxbuf, 0, pkt, 3u, 0u);
    } else {
        s_auxbuf[0] = C_SE0;
        s_auxbuf[1] = C_SE0;
        n = 2u;
    }
    s_g[G_FLAGS] = (fl & ~(F_DIRTY | F_SFN_MASK)) | (n << F_SFN_SHIFT);
}

// Send one already-prepared frame marker at the scheduled G_SF_NEXT target.
// Wait on quanta until within 1.5 bit times of the target, emit the cached
// s_auxbuf schedule, then schedule the next frame from the measured start
// timestamp (12000 bit times full speed, 1500 low speed).  Updating from the
// actual start timestamp keeps the average frame interval locked despite
// quantum quantization.
static void emit_frame(void) {
    uint32_t target = s_g[G_SF_NEXT];
    int32_t thr = (int32_t)(s_g[G_BITC] + (s_g[G_BITC] >> 1));
    wait_quantum();
    while (cyc_diff(target, hw_clk0()) > thr) wait_quantum();
    uint32_t start = 0, end = 0;
    tx_emit(s_auxbuf, (s_g[G_FLAGS] >> F_SFN_SHIFT) & 0x3Fu, &start, &end);
    s_g[G_FRAME_NUM] = (s_g[G_FRAME_NUM] + 1u) & 0x7FFu;
    uint32_t bits = (s_g[G_FLAGS] & F_FULL) ? 12000u : 1500u;
    uint32_t pcyc = (bits * s_g[G_QPER] + 128u) >> 8;
    s_g[G_SF_NEXT] = start + pcyc;
    s_g[G_FLAGS] |= F_DIRTY;
}

// Called from the main loop and at safe points while waiting/encoding.  If
// SOF is enabled and the next frame is within 16 bit times, emit it now so
// the fixed 1 ms/1.5 ms frame cadence is not disturbed by command handling.
static void maybe_service_frame(void) {
    uint32_t fl = s_g[G_FLAGS];
    if (!(fl & F_SOF) || (fl & F_RESETTING)) return;
    int32_t left = cyc_diff(s_g[G_SF_NEXT], hw_clk0());
    if (left <= (int32_t)(16u * s_g[G_BITC])) emit_frame();
}

// Push one reply word to FIFO1, waiting for room without losing frame
// timing.  FIFO1 is 8 words deep; replies are small but a full FIFO must
// still service SOF if enabled.
static void reply_word(uint32_t w) {
    while (!(raw_events() & FIFO1_NF)) {
        maybe_service_frame();
    }
    push_fifo1(w);
}

static void reply_error(uint32_t op, uint32_t code) {
    reply_word((0xFFu << 24) | ((op & 0xFFu) << 8) | (code & 0xFFu));
}

static void idle_pause(void) {
    wait_quantum();
}

static void handle_header(uint32_t w);
static void process_payload(uint32_t w);
static void service_burst(void);

// FIFO0 command framing (shared with proto.rs and usb_bio_host.py):
//
//   word: [31:24] opcode | [23:0] per-op payload
//   For OP_SEND/OP_XFER bursts a sequence of packet headers follows:
//     [31:24] OP_SEND (except the last header, which carries OP_XFER or
//             OP_SEND), [23:12] reserve bits (last header only),
//             [11] SEND_MORE (another packet follows), [10:0] byte length);
//     then ceil(length/4) little-endian payload words.
//   The last header's reserve sets how long the host keeps the bus reserved
//   for the device's answer; G_CELLS accumulates the encoded schedule.
//   Replies are 0x80|op in the top byte on FIFO1; errors use top byte 0xFF
//   with op in bits 15:8 and an error code in bits 7:0.
//
// begin_encode_packet() appends one packet's cell schedule to s_txbuf.  A
// burst packet is followed by three active C_J gap cells (not C_IDLE) because
// real devices need a visible inter-packet idle; then the next header drives
// another packet into the same schedule.  finish_packet() advances the parser
// to read another header (state 1) or marks the burst ready (state 3).
static void begin_encode_packet(void) {
    uint32_t len = s_g[G_PKT_LEN];
    uint32_t cnt = s_g[G_CELLS];
    cnt = encode_pkt(s_txbuf, cnt, s_pkt, len, 1u);
    if (s_g[G_PKT_MORE]) {
        for (uint32_t i = 0; i < 3u; i++) s_txbuf[cnt++] = C_J;
    }
    s_g[G_CELLS] = cnt;
}

static void finish_packet(void) {
    if (!s_g[G_B_ERR]) begin_encode_packet();
    s_g[G_CMD_STATE] = s_g[G_PKT_MORE] ? 1u : 3u;
}

// Parse one burst header word.  Validates PIN/SPEED state and packet length
// up front and records the first error (error 1 bad burst opcode, 3 not
// configured, 4 too long, 6 zero length; 5 was removed with OP_POWER) so a
// malformed burst is rejected without partially driving the bus.  A
// zero-length packet is handled here (the protocol rejects len==0);
// otherwise payload words are collected in state 2.
static void handle_header(uint32_t w) {
    uint32_t op = w >> 24;
    uint32_t more = (w >> 11) & 1u;
    uint32_t len = w & 0x7FFu;
    uint32_t reserve = (w >> 12) & 0xFFFu;

    if (op != OP_SEND && op != OP_XFER) {
        if (!s_g[G_B_ERR]) s_g[G_B_ERR] = 1u;
        s_g[G_CMD_STATE] = 3u;
        return;
    }
    if (op == OP_XFER) s_g[G_LAST_OP] = OP_XFER;
    else if (!more) s_g[G_LAST_OP] = OP_SEND;
    if (!more) s_g[G_RESERVE] = reserve;
    s_g[G_PKT_MORE] = more;
    s_g[G_LEFT] = len;
    s_g[G_PKT_LEN] = len;

    if (!s_g[G_B_ERR]) {
        uint32_t fl = s_g[G_FLAGS];
        if (!(fl & F_PINS_OK) || !(fl & F_SPEED_OK)) s_g[G_B_ERR] = 3u;
        else if (len == 0u) s_g[G_B_ERR] = 6u;
        else if (len > 67u) s_g[G_B_ERR] = 4u;
    }
    if (len == 0u) {
        finish_packet();
    } else {
        s_g[G_CMD_STATE] = 2u;
    }
}

// Consume one 32-bit FIFO0 word of packet bytes (little-endian) into s_pkt
// for the current packet length.  When the last byte arrives, encode the
// packet and advance the command state.
static void process_payload(uint32_t w) {
    uint32_t rem = s_g[G_LEFT];
    uint32_t idx = s_g[G_PKT_LEN] - rem;
    for (uint32_t k = 0; k < 4u && rem > 0u; k++) {
        if (idx < 68u) s_pkt[idx] = (uint8_t)(w >> (8u * k));
        idx++;
        rem--;
    }
    s_g[G_LEFT] = rem;
    if (rem == 0u) finish_packet();
}

// Clear parser/error state after a burst has been transmitted (or rejected).
static void reset_burst(void) {
    s_g[G_CMD_STATE] = 0u;
    s_g[G_B_ERR] = 0u;
    s_g[G_CELLS] = 0u;
}

// Transmit one completed burst schedule and produce its FIFO1 reply.
//
// Scheduling: if the previous EOP/answer has not finished (G_BUS_READY), wait
// a quantum and service SOF if due.  When SOF is enabled, also defer a burst
// that would run into the next frame boundary: dur + res + 4 bit margin is a
// conservative reservation for the transmit schedule plus the device answer
// window, so a burst and its response never straddle an SOF.
//
// OP_SEND emits the schedule, reserves answer window res+2 bit times, and
// replies with the current frame number.
//
// OP_XFER additionally sets EV_XFER (bit 13) before transmitting so core 3
// tags the device answer with PF_RESP and raises EV_V_ACK/EV_V_ANY:
//   * EV_V_ACK means a clean DATA packet was decoded; core 0 immediately
//     emits the pre-encoded ACK schedule (18 cells at s_txbuf+TXBUF_CELLS;
//     tx_emit_raw appends the release bits), reserves 3 bit times of
//     turn-around, and reports outcome 0 (ACK).
//   * EV_V_ANY without EV_V_ACK (handshake/non-data/bad answer) reports
//     outcome 1 (answer); the record itself is read separately from FIFO3.
//   * no verdict before en+res+4 bit times reports outcome 2 (timeout).
// EV_XFER is cleared before replying; the reply carries the outcome in bits
// 13:11 and the frame number in bits 10:0.
static __attribute__((noinline)) void service_burst(void) {
    if (s_g[G_B_ERR]) {
        reply_error(s_g[G_LAST_OP], s_g[G_B_ERR]);
        reset_burst();
        return;
    }
    // Wait for the bus turnaround / previous response window to expire,
    // still letting the SOF scheduler run during the wait.
    uint32_t now = hw_clk0();
    uint32_t bus_ready = s_g[G_BUS_READY];
    if (bus_ready && bus_wait(now, bus_ready)) {
        maybe_service_frame();
        wait_quantum();
        return;
    }
    uint32_t qper = s_g[G_QPER];
    uint32_t bitc = s_g[G_BITC];
    uint32_t dur = (s_g[G_CELLS] * qper) >> 8;
    uint32_t res = (s_g[G_RESERVE] * qper) >> 8;
    uint32_t margin = bitc * 4u;
    if (s_g[G_FLAGS] & F_SOF) {
        int32_t left = cyc_diff(s_g[G_SF_NEXT], now);
        if (left <= (int32_t)(dur + res + margin)) {
            maybe_service_frame();
            wait_quantum();
            return;
        }
    }

    uint32_t st = 0, en = 0;
    if (s_g[G_LAST_OP] == OP_SEND) {
        tx_emit(s_txbuf, s_g[G_CELLS], &st, &en);
        s_g[G_BUS_READY] = en + res + 2u * bitc;
        uint32_t rep = ((0x80u | OP_SEND) << 24) | (s_g[G_FRAME_NUM] & 0x7FFu);
        reset_burst();
        reply_word(rep);
        return;
    }

    // Make sure no stale verdict can satisfy this XFER, then announce to
    // core 3 that a transaction is waiting before driving the burst.
    clear_event_bits(EV_VERDICTS);
    ev_set(1u << 13, 1u << 13);
    tx_emit(s_txbuf, s_g[G_CELLS], &st, &en);
    // Wait for core 3's verdict.  Poll twice per iteration (the event read is
    // cheap) and stop at the reserved deadline so a missing answer becomes a
    // timeout rather than wedging the command state machine.
    uint32_t deadline = en + res + 4u * bitc;
    uint32_t outcome = 2u;
    uint32_t ev;
    for (;;) {
        ev = raw_events();
        if (ev & EV_V_ANY) break;
        ev = raw_events();
        if (ev & EV_V_ANY) break;
        if (cyc_due(hw_clk0(), deadline)) break;
    }
    // Act on the verdict.  EV_V_ACK is the fast good-DATA path: send ACK with
    // the cached 18-cell schedule (the fixed length includes the trailing
    // active-J EOP and idle bit) and wait three bit times before another
    // host transmission.  Anything else is reported as an answer outcome; the
    // device's actual PID/CRC record remains queued on FIFO3 for the caller.
    if (ev & EV_V_ANY) {
        int good = (ev & EV_V_ACK) != 0u;
        if (good) {
            uint32_t aen;
            tx_emit(s_txbuf + TXBUF_CELLS, 18u, &aen, &aen);
            s_g[G_BUS_READY] = aen + 3u * bitc;
            outcome = 0u;
        } else {
            uint32_t t = hw_clk0();
            s_g[G_BUS_READY] = t + 3u * bitc;
            outcome = 1u;
        }
    }
    ev_set(1u << 13, 0u);
    {
        uint32_t rep = ((0x80u | OP_XFER) << 24) | ((outcome & 7u) << 11) | (s_g[G_FRAME_NUM] & 0x7FFu);
        reset_burst();
        reply_word(rep);
    }
}

// Measure the core-0 quantum period.  wait_q_clk() halts for one quantum
// tick and returns the 30-bit cycle counter.  Waiting 256 ticks gives a
// stable QPER word in fclk cycles per 256 quantum ticks; G_BITC is then
// (QPER + 128) >> 8 cycles per bit for service_burst and the frame scheduler.
// This adapts automatically to the 12 MHz full-speed clock and the 1.5 MHz
// low-speed clock selected by the host HAL/sim.
static uint32_t measure_qper(void) {
    uint32_t t0 = wait_q_clk();
    uint32_t t = t0;
    for (uint32_t i = 0; i < 256u; i++) t = wait_q_clk();
    return t - t0;
}

// OP_PINS(config) payload layout (matches PinsConfig::payload() in proto.rs):
//   [4:0] D+ pin, [9:5] D- pin, [14:10] DIR pin,
//   [15] DIR drives high, [16] inputs inverted.
// Device power is out-of-band: there is no PWR pin or PWR polarity here.
// The two data pins must be adjacent GPIOs (difference 1); either D+<D- or
// D+>D- is allowed.  Adjacency is required by the polled edge core, which
// samples every edge on the two-pin mask and uses the lower index event bit
// 4:0 to build it; bit 22 releases it once the map is valid.  Pins are 5 bits
// wide (0..31).
// After validating, update the masks, apply polarity bits to G_FLAGS, swap
// J/K for the current speed, reconfigure the BIO GPIO directions (data pins
// input, DIR output), and reply with version 4.
static void do_pins(uint32_t w) {
    uint32_t dp = w & 0x1Fu;
    uint32_t dm = (w >> 5) & 0x1Fu;
    uint32_t dir = (w >> 10) & 0x1Fu;
    uint32_t dh = (w >> 15) & 1u;
    uint32_t inv = (w >> 16) & 1u;
    uint32_t lo = dp < dm ? dp : dm;
    uint32_t diff = dp > dm ? dp - dm : dm - dp;
    if (diff != 1u) {
        reply_error(OP_PINS, 2u);
        return;
    }
    uint32_t dpm = 1u << dp, dmm = 1u << dm;
    s_g[G_DP_MASK] = dpm;
    s_g[G_DM_MASK] = dmm;
    s_g[G_DATA_MASK] = dpm | dmm;
    s_g[G_DIR_MASK] = 1u << dir;
    uint32_t fl = s_g[G_FLAGS];
    fl &= ~(F_DIR_HIGH | F_INV);
    if (dh) fl |= F_DIR_HIGH;
    if (inv) fl |= F_INV;
    fl |= F_PINS_OK;
    s_g[G_FLAGS] = fl;
    uint32_t full = (fl & F_FULL) ? 1u : 0u;
    s_g[G_J_MASK] = full ? dpm : dmm;
    s_g[G_K_MASK] = full ? dmm : dpm;
    recompute_out();

    set_gpio_mask(s_g[G_DATA_MASK] | s_g[G_DIR_MASK]);
    write_gpio_pins(s_g[G_OUT_RECV]);
    set_input_pins(s_g[G_DATA_MASK]);
    set_output_pins(s_g[G_DIR_MASK]);

    ev_set(EV_PINS_MASK, lo);
    // Tell the polled edge core (core 1) that the lower data-pin index is
    // valid so it can build its two-pin mask and start sampling.
    set_event_bits(1u << 22);
    reply_word(((0x80u | OP_PINS) << 24) | 4u);
}

// OP_SPEED(full) selects 12 Mbps (1) or 1.5 Mbps (0), swaps J/K masks
// (full: J=D+, K=D-; low: J=D-, K=D+), updates event bit 23 for the polled
// edge core, and measures G_QPER/G_BITC from the currently configured quantum
// clock.  If SOF is active, mark the frame
// packet dirty so the next frame uses the new speed/polarity.  The reply
// payload returns the measured QPER word.
static void do_speed(uint32_t w) {
    uint32_t fl = s_g[G_FLAGS];
    uint32_t full = w & 1u;
    fl = full ? (fl | F_FULL) : (fl & ~F_FULL);
    fl |= F_SPEED_OK;
    s_g[G_FLAGS] = fl;
    uint32_t dpm = s_g[G_DP_MASK], dmm = s_g[G_DM_MASK];
    s_g[G_J_MASK] = full ? dpm : dmm;
    s_g[G_K_MASK] = full ? dmm : dpm;
    recompute_out();
    if (fl & F_SOF) s_g[G_FLAGS] |= F_DIRTY;
    clear_event_bits(1u << 23);
    if (full) set_event_bits(1u << 23);
    uint32_t q = measure_qper();
    s_g[G_QPER] = q;
    uint32_t bc = (q + 128u) >> 8;
    if (!bc) bc = 1u;
    s_g[G_BITC] = bc;
    uint32_t rep = ((0x80u | OP_SPEED) << 24) | (q & 0xFFFFFFu);
    reply_word(rep);
}

// OP_SOF(on): enable/disable periodic frame markers.  Enabling starts the
// next marker immediately (G_SF_NEXT = now) and sets F_DIRTY so the main loop
// rebuilds the SOF/keep-alive cell schedule before emit_frame() runs.
static void do_sof(uint32_t w) {
    uint32_t fl = s_g[G_FLAGS];
    uint32_t on = w & 1u;
    fl = on ? (fl | F_SOF) : (fl & ~F_SOF);
    s_g[G_FLAGS] = fl;
    if (on) {
        s_g[G_SF_NEXT] = hw_clk0();
        s_g[G_FLAGS] |= F_DIRTY;
    }
    reply_word((0x80u | OP_SOF) << 24);
}

// OP_RESET(bits): drive SE0 for `bits` quantum periods, then release the bus
// to idle and let it settle for one quantum.  Hardware callers pass ~10 ms
// worth of bits; simulation uses a short count.  PINS and SPEED must have
// been configured.  Reset clears the frame number and, if SOF is active,
// schedules the next frame 20 bit times from the end of reset; G_BUS_READY
// prevents an immediate command burst during the release bit.
static void do_reset(uint32_t w) {
    uint32_t fl = s_g[G_FLAGS];
    if ((fl & (F_PINS_OK | F_SPEED_OK)) != (F_PINS_OK | F_SPEED_OK)) {
        reply_error(OP_RESET, 3u);
        return;
    }
    uint32_t bits = w & 0xFFFFFFu;
    if (!bits) bits = 1u;
    s_g[G_FLAGS] = fl | F_RESETTING;
    wait_quantum();
    drive_cell(C_SE0);
    wait_quantum();
    for (uint32_t i = 1u; i < bits; i++) {
        wait_quantum();
        (void)hw_clk0();
    }
    drive_cell(C_IDLE);
    wait_quantum();
    fl = s_g[G_FLAGS] & ~F_RESETTING;
    s_g[G_FLAGS] = fl;
    s_g[G_FRAME_NUM] = 0u;
    uint32_t now = hw_clk0();
    if (fl & F_SOF) {
        s_g[G_SF_NEXT] = now + 20u * s_g[G_BITC];
        s_g[G_FLAGS] |= F_DIRTY;
    }
    s_g[G_BUS_READY] = now + s_g[G_BITC];
    reply_word((0x80u | OP_RESET) << 24);
}

// OP_STATUS reply payload (24 bits used):
//   [10:0] frame number, [11] D+ sample, [12] D- sample, [18:13] flags
//   F_PINS_OK/F_SPEED_OK/F_FULL/F_SOF/F_RESETTING.  Input samples
//   are read from the GPIO input register and, when F_INV is set, XORed with
//   the data-pin mask so callers see the physical bus line (D+ or D- high)
//   rather than the inverted BIO input level.
static void do_status(void) {
    uint32_t fl = s_g[G_FLAGS];
    uint32_t flags = fl & 63u;
    uint32_t raw = read_gpio_pins();
    if (fl & F_INV) raw ^= s_g[G_DATA_MASK];
    uint32_t dpv = (raw & s_g[G_DP_MASK]) ? 1u : 0u;
    uint32_t dmv = (raw & s_g[G_DM_MASK]) ? 1u : 0u;
    uint32_t payload = (s_g[G_FRAME_NUM] & 0x7FFu) | (dpv << 11) | (dmv << 12) | (flags << 13);
    reply_word(((0x80u | OP_STATUS) << 24) | (payload & 0xFFFFFFu));
}

// OP_RX(flags): bit 0 enables echo (core 3 also reports host-transmitted
// packets with PF_OWN); bit 1 requests a core-3 STATS record (its request is
// latched as EV_STATS_REQ).  Reply carries the current shared event bits.
static void do_rx(uint32_t w) {
    uint32_t echo = w & 1u;
    ev_set(EV_ECHO, echo ? EV_ECHO : 0u);
    if (w & 2u) set_event_bits(EV_STATS_REQ);
    uint32_t ev = raw_events() & 0xFFFFFFu;
    reply_word(((0x80u | OP_RX) << 24) | ev);
}

// Dispatch single-word commands; OP_SEND/OP_XFER are handled as burst state
// machines by main()/service_burst().
static void handle_simple(uint32_t op, uint32_t w) {
    if (op == OP_PINS) do_pins(w & 0xFFFFFFu);
    else if (op == OP_SPEED) do_speed(w & 0xFFFFFFu);
    else if (op == OP_SOF) do_sof(w & 0xFFFFFFu);
    else if (op == OP_RESET) do_reset(w & 0xFFFFFFu);
    else if (op == OP_STATUS) do_status();
    else if (op == OP_RX) do_rx(w & 0xFFFFFFu);
    else reply_error(op, 1u);
}

// Main loop.  Every iteration first maintains the SOF/frame timeline, then
// advances the FIFO0 command state machine:
//   state 0: idle; wait for a command word.  SEND/XFER starts a burst parser
//            and reads its first packet header; simple ops reply immediately.
//   state 1: reading subsequent packet headers of a burst.
//   state 2: reading packet payload words (little-endian).
//   state 3: complete burst ready; service_burst() waits for bus_ready/frame
//            guard, transmits, waits for verdicts/replies, and resets to 0.
// When there is no work, wait one quantum so the BIO's time base advances and
// events (FIFO non-empty, edge records, verdicts) can arrive.  The event mask
// is left clear so reading the event register (x30) never blocks; the main
// loop polls it explicitly instead of using masked event waits.
void main(void) {
    set_event_mask(0);
    build_ack_cells();
    for (;;) {
        if (s_g[G_FLAGS] & F_DIRTY) prep_sof();
        maybe_service_frame();
        uint32_t stt = s_g[G_CMD_STATE];
        uint32_t work = 0u;
        if (stt == 0u) {
            if (raw_events() & FIFO0_NE) {
                work = 1u;
                uint32_t w = pop_fifo0();
                uint32_t op = w >> 24;
                if (op == OP_SEND || op == OP_XFER) {
                    s_g[G_LAST_OP] = OP_SEND;
                    s_g[G_B_ERR] = 0u;
                    s_g[G_CELLS] = 0u;
                    s_g[G_RESERVE] = 0u;
                    handle_header(w);
                } else {
                    handle_simple(op, w);
                }
            }
        } else if (stt == 1u) {
            if (raw_events() & FIFO0_NE) {
                work = 1u;
                handle_header(pop_fifo0());
            }
        } else if (stt == 2u) {
            if (raw_events() & FIFO0_NE) {
                work = 1u;
                process_payload(pop_fifo0());
            }
        } else {
            service_burst();
            work = 1u;
        }
        if (!work) idle_pause();
    }
}
