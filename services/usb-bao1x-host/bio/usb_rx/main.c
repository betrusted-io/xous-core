// BIO USB decoder core 3: turns edge records from FIFO2 into packet records
// on FIFO3 (protocol documented below).
//
// Reviewer's path through the receive side:
//   1. Core 1 (usb_edge, polled) pushes one word per data-line state change
//      into FIFO2: bit31 = SE0 sample, bit30 = host driving (host edges are
//      suppressed), bits29:0 = time stamp.
//   2. This core sees FIFO2_NE (event bit 28), pops one edge word, and calls
//      rx_pkt_asm().  The assembly routine measures the bit period from the
//      SYNC edges, consumes edges until the EOP event (bit31), reconstructs
//      the bit stream (a transition after one bit is a zero; a longer gap is
//      a run of ones), removes stuffed bits, and computes CRC5/CRC16 on the
//      fly.  It also asserts the verdict event for core 0 as soon as a clean
//      DATA packet is known, before the record is finalized, so core 0 can
//      answer within the USB ACK deadline.
//   3. The decoded packet is held in a small 4-entry queue (q_out/pktbufs) so
//      validation/copying to the FIFO3 ring does not stall the hot edge loop.
//      finalize_one() validates the packet, records timing stats, and emits a
//      FIFO3 record (format below).
//   4. main() drains the pending record queue, copies records to FIFO3 when
//      it has room (FIFO3_NF bit30), and generates STATS records on request.
//
// Shared event bits used here: EV_ECHO (11) reports host-transmitted packets
// too; EV_STATS_REQ (12) asks for a STATS record; EV_XFER (13) marks the
// device answer to a host transaction with PF_RESP; EV_V_ACK/EV_V_ANY
// (15/14) wake core 0's XFER verdict loop.
//
// The decoder is deliberately hand-written assembly in the inner path: bit
// periods at full speed are 58 fclk cycles, and working from edge timestamps
// lets this core decode even while core 0 is still transmitting the burst.
// FIFO2 input edge records (from core 1, usb_edge):
//   one word per data-line state change:
//     [31]    SE0 sample
//     [30]    host driving (own packet)
//     [29:0]  fclk timestamp
//   The polled edge core also emits a non-SE0 release word after each SE0;
//   this core skips one non-SE0 word after every SE0 marker.
//
// FIFO3 output record protocol:
//   Core 3 writes records only when FIFO3 is not full (event bit 30). Every
//   record starts with a 32-bit header whose [31:28] field selects the kind:
//
//   kind 0xA PACKET (2 header words + payload words):
//     word 0: [31:28] 0xA | [27:18] flags | [17:8] length | [7:0] PID byte
//             flags are PF_* bits (see below); length is the decoded wire
//             byte count, including PID and CRC (at most 68 bytes are kept).
//     word 1: SOP timestamp, low 29 bits of the core clock.
//     words 2..: decoded bytes, little-endian packed, ceil(length/4) words
//                capped at 17 words (68 bytes). If length > 68, the header
//                still reports the full length and PF_LONG is set.
//
//     PF_* flags (word 0 bits 27:18):
//       bit 0  PF_RESP   device answer to an OP_XFER on core 0
//       bit 1  PF_OWN    host-transmitted packet (reported only if echo is on)
//       bit 2  PF_CRC    CRC5 or CRC16 error
//       bit 3  PF_STUFF  bit-stuffing error
//       bit 4  PF_ALIGN  leftover bits at the end of the packet
//       bit 5  PF_PID    invalid PID complement or unsupported PID
//       bit 6  PF_LEN    length inconsistent with PID, or zero length
//       bit 7  PF_LONG   more than 68 bytes; payload truncated
//       bit 8  PF_NO_EOP no EOP seen (defined; not currently emitted)
//       bit 9  PF_SYNC   early EOP / missing SYNC
//     Host-transmitted packets (own) are dropped unless OP_RX echo is set.
//     A device answer while core 0 is running OP_XFER gets PF_RESP; the
//     record stays on FIFO3 for the host to read after the XFER reply.
//
//   kind 0xC STATS (5 words total):
//     word 0: 0xC0000004 (kind 0xC, four payload words)
//     word 1: packets decoded since the previous STATS record
//     word 2: worst SOP-to-decoder lag in fclk cycles
//     word 3: worst SE0-to-CRC-verdict time in fclk cycles
//     word 4: cumulative dropped packet count
//     The per-interval maxima reset after each STATS record; dropped is
//     monotonic. Requested by OP_RX bit 1 (EV_STATS_REQ).
//
//   kind 0xE DROP (recognized by host parsers, not emitted by this firmware):
//     word 0: [31:28] 0xE | [27:0] dropped count.
//     This decoder reports its dropped count inside the STATS record instead.
//
// Decoded packets are queued in a 4-entry queue so edge decoding does not
// stall; FIFO3 records are staged through a 32-word ring and dropped (counted
// in STATS) if the ring is full.
#include <stdint.h>
#include "bio.h"

#define ERRATA_ALIGN __attribute__((aligned(8)))

#define STAMP_MASK 0x3FFFFFFFu
#define OUT_STAMP_MASK 0x1FFFFFFFu

#define FIFO2_NE (1u << 28)
#define FIFO3_NF (1u << 30)

#define EV_ECHO      (1u << 11)
#define EV_STATS_REQ (1u << 12)
#define EV_XFER      (1u << 13)
#define EV_V_ANY     (1u << 14)
#define EV_V_ACK     (1u << 15)

#define PF_RESP   (1u << 0)
#define PF_OWN    (1u << 1)
#define PF_CRC    (1u << 2)
#define PF_STUFF  (1u << 3)
#define PF_ALIGN  (1u << 4)
#define PF_PID    (1u << 5)
#define PF_LEN    (1u << 6)
#define PF_LONG   (1u << 7)
#define PF_NO_EOP (1u << 8)
#define PF_SYNC   (1u << 9)

#define PID_OUT   0xE1u
#define PID_IN    0x69u
#define PID_SOF   0xA5u
#define PID_SETUP 0x2Du
#define PID_DATA0 0xC3u
#define PID_DATA1 0x4Bu
#define PID_ACK   0xD2u
#define PID_NAK   0x5Au
#define PID_STALL 0x1Eu
#define PID_PRE   0x3Cu

#define RING_WORDS 32u

static const uint16_t crc_tab[256] = {
    0x0000, 0xc0c1, 0xc181, 0x0140, 0xc301, 0x03c0, 0x0280, 0xc241,
    0xc601, 0x06c0, 0x0780, 0xc741, 0x0500, 0xc5c1, 0xc481, 0x0440,
    0xcc01, 0x0cc0, 0x0d80, 0xcd41, 0x0f00, 0xcfc1, 0xce81, 0x0e40,
    0x0a00, 0xcac1, 0xcb81, 0x0b40, 0xc901, 0x09c0, 0x0880, 0xc841,
    0xd801, 0x18c0, 0x1980, 0xd941, 0x1b00, 0xdbc1, 0xda81, 0x1a40,
    0x1e00, 0xdec1, 0xdf81, 0x1f40, 0xdd01, 0x1dc0, 0x1c80, 0xdc41,
    0x1400, 0xd4c1, 0xd581, 0x1540, 0xd701, 0x17c0, 0x1680, 0xd641,
    0xd201, 0x12c0, 0x1380, 0xd341, 0x1100, 0xd1c1, 0xd081, 0x1040,
    0xf001, 0x30c0, 0x3180, 0xf141, 0x3300, 0xf3c1, 0xf281, 0x3240,
    0x3600, 0xf6c1, 0xf781, 0x3740, 0xf501, 0x35c0, 0x3480, 0xf441,
    0x3c00, 0xfcc1, 0xfd81, 0x3d40, 0xff01, 0x3fc0, 0x3e80, 0xfe41,
    0xfa01, 0x3ac0, 0x3b80, 0xfb41, 0x3900, 0xf9c1, 0xf881, 0x3840,
    0x2800, 0xe8c1, 0xe981, 0x2940, 0xeb01, 0x2bc0, 0x2a80, 0xea41,
    0xee01, 0x2ec0, 0x2f80, 0xef41, 0x2d00, 0xedc1, 0xec81, 0x2c40,
    0xe401, 0x24c0, 0x2580, 0xe541, 0x2700, 0xe7c1, 0xe681, 0x2640,
    0x2200, 0xe2c1, 0xe381, 0x2340, 0xe101, 0x21c0, 0x2080, 0xe041,
    0xa001, 0x60c0, 0x6180, 0xa141, 0x6300, 0xa3c1, 0xa281, 0x6240,
    0x6600, 0xa6c1, 0xa781, 0x6740, 0xa501, 0x65c0, 0x6480, 0xa441,
    0x6c00, 0xacc1, 0xad81, 0x6d40, 0xaf01, 0x6fc0, 0x6e80, 0xae41,
    0xaa01, 0x6ac0, 0x6b80, 0xab41, 0x6900, 0xa9c1, 0xa881, 0x6840,
    0x7800, 0xb8c1, 0xb981, 0x7940, 0xbb01, 0x7bc0, 0x7a80, 0xba41,
    0xbe01, 0x7ec0, 0x7f80, 0xbf41, 0x7d00, 0xbdc1, 0xbc81, 0x7c40,
    0xb401, 0x74c0, 0x7580, 0xb541, 0x7700, 0xb7c1, 0xb681, 0x7640,
    0x7200, 0xb2c1, 0xb381, 0x7340, 0xb101, 0x71c0, 0x7080, 0xb041,
    0x5000, 0x90c1, 0x9181, 0x5140, 0x9301, 0x53c0, 0x5280, 0x9241,
    0x9601, 0x56c0, 0x5780, 0x9741, 0x5500, 0x95c1, 0x9481, 0x5440,
    0x9c01, 0x5cc0, 0x5d80, 0x9d41, 0x5f00, 0x9fc1, 0x9e81, 0x5e40,
    0x5a00, 0x9ac1, 0x9b81, 0x5b40, 0x9901, 0x59c0, 0x5880, 0x9841,
    0x8801, 0x48c0, 0x4980, 0x8941, 0x4b00, 0x8bc1, 0x8a81, 0x4a40,
    0x4e00, 0x8ec1, 0x8f81, 0x4f40, 0x8d01, 0x4dc0, 0x4c80, 0x8c41,
    0x4400, 0x84c1, 0x8581, 0x4540, 0x8701, 0x47c0, 0x4680, 0x8641,
    0x8201, 0x42c0, 0x4380, 0x8341, 0x4100, 0x81c1, 0x8081, 0x4040,
};

static const uint8_t crc5_tab[16] = {
    0x00, 0x16, 0x05, 0x13, 0x0a, 0x1c, 0x0f, 0x19,
    0x14, 0x02, 0x11, 0x07, 0x1e, 0x08, 0x1b, 0x0d
};

static ERRATA_ALIGN uint32_t pktbufs[4][17];
static ERRATA_ALIGN uint32_t ring[32];
static ERRATA_ALIGN uint32_t q_out[4][9];
static ERRATA_ALIGN uint32_t q_head, q_tail, q_count;

static ERRATA_ALIGN uint32_t r_head, r_tail, r_cnt;
static ERRATA_ALIGN uint32_t st_pkts, st_maxsop, st_maxdone, st_dropped;

static inline uint32_t hw_evs(void) {
    uint32_t v;
    __asm__ volatile ("mv %0, x30" : "=r"(v));
    return v;
}
static inline uint32_t hw_clk(void) {
    uint32_t v;
    __asm__ volatile ("mv %0, x31" : "=r"(v));
    return v;
}
static inline uint32_t hw_fifo2(void) {
    uint32_t v;
    __asm__ volatile ("mv %0, x18" : "=r"(v));
    return v;
}
static inline void hw_fifo3(uint32_t v) {
    __asm__ volatile ("mv x19, %0" :: "r"(v) : "memory");
}
static inline void hw_evclr(uint32_t v) {
    __asm__ volatile ("mv x29, %0" :: "r"(v));
}
static inline void hw_evmask(uint32_t v) {
    __asm__ volatile ("mv x27, %0" :: "r"(v));
}

static inline void ring_put(uint32_t w) {
    ring[r_head] = w;
    r_head = (r_head + 1u) & (RING_WORDS - 1u);
    r_cnt++;
}

// Validate a decoded packet and return its PF_* flag bits.  rx_pkt_asm works
// from timestamps and only buffers bytes/CRC fields; this slower pass checks
// PID complement, length vs. PID kind, CRC5 (tokens) and CRC16 residue
// (DATA packets).  Bit 31 of o[3] caches "already validated"; the flags are
// stored in bits 9:0 and the caller only calls this once per packet.  A
// special early-return path (bit31 set) exists for records validated before
// they enter the queue.
static uint32_t validate_pkt(uint32_t *o, uint32_t *bufw) {
    uint32_t len = o[0];
    uint32_t left = o[1];
    uint32_t crc = o[2];
    if (o[3] & 0x80000000u) return o[3] & 0x3FFu;
    uint32_t flags = o[3] & 0x3FFu;
    uint8_t *b = (uint8_t *)bufw;
    if (left != 0u) flags |= PF_ALIGN;
    if (len == 0u) flags |= PF_LEN;
    if (len > 68u) flags |= PF_LONG;

    uint32_t pid = 0u;
    if (len >= 1u) {
        pid = b[0];
        if (((pid >> 4) ^ 0x0Fu) != (pid & 0x0Fu)) flags |= PF_PID;
        if (pid == PID_OUT || pid == PID_IN || pid == PID_SETUP || pid == PID_SOF) {
            if (len != 3u) flags |= PF_LEN;
            else {
                uint32_t v = b[1] | ((uint32_t)b[2] << 8);
                uint32_t c = 0x1Fu;
                c = (c >> 4) ^ crc5_tab[(c ^ v) & 15u];
                c = (c >> 4) ^ crc5_tab[(c ^ (v >> 4)) & 15u];
                c = (c >> 4) ^ crc5_tab[(c ^ (v >> 8)) & 15u];
                c = (c >> 4) ^ crc5_tab[(c ^ (v >> 12)) & 15u];
                if (c != 6u) flags |= PF_CRC;
            }
        } else if (pid == PID_DATA0 || pid == PID_DATA1) {
            if (len < 3u) flags |= PF_LEN;
            else if (crc != 0xB001u) flags |= PF_CRC;
        } else if (pid == PID_ACK || pid == PID_NAK || pid == PID_STALL || pid == PID_PRE) {
            if (len != 1u) flags |= PF_LEN;
        } else {
            flags |= PF_PID;
        }
    }
    o[3] = flags | 0x80000000u;
    return flags;
}

// Pop one queued decoded packet (q_head), validate it, update worst-case
// timing stats, and append its FIFO3 record to the ring if there is room.
// Ring space is reserved for the two header words plus all payload words;
// if the ring is full the packet is counted in st_dropped instead of being
// written (reported in the next STATS record).  finalize_one() does
// not touch FIFO3 directly: main() drains the ring only when FIFO3 has room,
// so a slow host CPU never blocks the edge decoder.
static void finalize_one(void) {
    uint32_t slot = q_head;
    uint32_t *o = q_out[slot];
    uint32_t *bw = pktbufs[slot];
    uint32_t len = o[0];
    uint32_t flags = validate_pkt(o, bw);
    uint32_t done = ((hw_clk() & STAMP_MASK) - o[7]) & STAMP_MASK;
    if (done > st_maxdone) st_maxdone = done;
    uint32_t sop = o[5];
    uint8_t *b = (uint8_t *)bw;
    uint32_t pid = len ? b[0] : 0u;

    uint32_t orig_nw = (len + 3u) >> 2;
    if (orig_nw > 17u) orig_nw = 17u;
    uint32_t nw = orig_nw;
    uint32_t head = r_head;
    uint32_t cnt = r_cnt;
    if (cnt + 2u + nw <= RING_WORDS) {
        uint32_t hdr = (0xAu << 28) | ((flags & 0x3FFu) << 18) | ((len & 0x3FFu) << 8) | (pid & 0xFFu);
        ring[head] = hdr;
        head = (head + 1u) & (RING_WORDS - 1u);
        ring[head] = sop & OUT_STAMP_MASK;
        head = (head + 1u) & (RING_WORDS - 1u);
        uint32_t w = 0;
        while (nw >= 4u) {
            ring[head] = bw[w];
            head = (head + 1u) & (RING_WORDS - 1u);
            ring[head] = bw[w + 1u];
            head = (head + 1u) & (RING_WORDS - 1u);
            ring[head] = bw[w + 2u];
            head = (head + 1u) & (RING_WORDS - 1u);
            ring[head] = bw[w + 3u];
            head = (head + 1u) & (RING_WORDS - 1u);
            w += 4u;
            nw -= 4u;
        }
        while (nw) {
            ring[head] = bw[w];
            head = (head + 1u) & (RING_WORDS - 1u);
            w++;
            nw--;
        }
        r_head = head;
        r_cnt = cnt + 2u + orig_nw;
    } else {
        st_dropped++;
    }
    q_head = (q_head + 1u) & 3u;
    q_count--;
}

// Event decoder. first = the first transition of the packet; loops on FIFO2
// until EOP, filling pktbuf/CRC.  The decoder works from the edge timestamps:
// each event is one transition, so consecutive event words give the time
// since the previous transition.  A zero bit is a transition one bit period
// after the previous one; a one bit produces no transition, so a longer gap
// represents a run of ones handled by the slow-transition paths (and a run of
// six ones is followed by a removed stuff bit).  The SYNC pattern calibrates
// the local bit period `a5` and half period `x1`; that lets the same code
// handle low speed (667 ns) and full speed (83 ns) without a speed argument.
//
// Register allocation:
//   s0  previous edge event word (bits29:0 timestamp, bit30 own, bit31 SE0)
//   s1  bit-flush threshold (8) while assembling; reloaded from the stack
//       as the output struct pointer at EOP
//   x1  half bit period (bp/2)
//   a5  measured bit period (fclk cycles per bit)
//   a0  pktbuf byte write pointer      a1  running CRC16
//   a2  bits currently buffered         a3  current byte bit buffer
//   a4  bytes decoded so far            gp  CRC lookup table pointer
//
// `out` (q_out[slot]) is filled with:
//   o[0]=byte length, o[1]=leftover bit count, o[2]=CRC residue,
//   o[3]=PF_* flags (low 10 bits), o[4]=first-edge bits31:30 (own/SE0),
//   o[5]=SOP timestamp, o[7]=EOP timestamp, o[8]=bit period.
// The packed packet bytes are written to `buf` (pktbufs[slot]); the caller
// reads them only after this routine returns.
//
// Fast verdict: on the EOP path the routine validates PID/CRC16 directly and
// writes the shared verdict event (EV_V_ACK+EV_V_ANY for good DATA,
// EV_V_ANY for a bad/other answer) *before* storing the bookkeeping fields,
// so core 0 can start the ACK transmission as early as possible.
static __attribute__((naked)) void rx_pkt_asm(uint32_t first, uint32_t *out,
                                              uint8_t *buf, const uint16_t *crc) {
    __asm__ volatile (
        "addi sp, sp, -32\n\t"
        "sw ra, 0(sp)\n\t"
        "sw s0, 4(sp)\n\t"
        "sw s1, 8(sp)\n\t"
        "sw a1, 12(sp)\n\t"      // out ptr
        "sw gp, 16(sp)\n\t"      // saved gp
        "mv gp, a3\n\t"         // crc table ptr
        "sw a0, 24(sp)\n\t"      // first event (raw)
        "sw a2, 28(sp)\n\t"      // pktbuf ptr
        "mv s0, a0\n\t"
        "sw zero, 12(a1)\n\t"    // flags
        "sw zero, 28(a1)\n\t"    // eop timestamp
        "slli t1, s0, 2\n\t"
        "srli t1, t1, 2\n\t"
        "sw t1, 20(a1)\n\t"      // sop timestamp (low 30)
        "srli t1, s0, 30\n\t"
        "sw t1, 16(a1)\n\t"      // own
        // Fast path: host-transmitted packets are discarded by main when echo
        // is off; skip decoding them so the decoder stays responsive to the
        // device's answer during XFER (and to SOFs interleaved in the burst).
        "slli t1, s0, 1\n\t"     // bit30 host driving -> sign
        "bgez t1, .Lrx_dec\n\t"
        "mv t1, x30\n\t"
        "slli t1, t1, 20\n\t"    // EV_ECHO (bit11) -> sign
        "bltz t1, .Lrx_dec\n\t"
        ".Lrx_skip_pkt:\n\t"
        "mv t0, x30\n\t"
        "slli t0, t0, 3\n\t"    // FIFO2_NE (bit28) -> sign
        "bgez t0, .Lrx_skip_pkt\n\t"
        "mv t0, x18\n\t"
        "bltz t0, .Lrx_skip_done\n\t"
        "j .Lrx_skip_pkt\n\t"
        ".Lrx_skip_done:\n\t"
        "sw zero, 0(a1)\n\t"
        "sw zero, 4(a1)\n\t"
        "sw zero, 8(a1)\n\t"
        "sw zero, 32(a1)\n\t"
        "j .Lrx_epilogue\n\t"
        ".Lrx_dec:\n\t"
        "li t1, 1\n\t"           // sync transition count
        ".Lrx_sync:\n\t"
        "mv t0, x18\n\t"
        "bltz t0, .Lrx_early_eop\n\t"
        "addi t1, t1, 1\n\t"
        "li t2, 7\n\t"
        "bne t1, t2, .Lrx_sync_next\n\t"
        "lw t2, 24(sp)\n\t"
        "sub t2, t0, t2\n\t"
        "addi t2, t2, 3\n\t"
        "li t1, 43691\n\t"
        "mul t2, t2, t1\n\t"
        "srli a5, t2, 18\n\t"    // bp
        "bnez a5, .Lrx_bp_ok\n\t"
        "li a5, 1\n\t"
        ".Lrx_bp_ok:\n\t"
        "srli x1, a5, 1\n\t"     // lo = bp/2
        "mv s0, t0\n\t"
        // init decoder state
        "lw a0, 28(sp)\n\t"
        "li a1, 0xffff\n\t"
        "li a2, 0\n\t"
        "li a3, 0\n\t"
        "li a4, 0\n\t"
        "li s1, 8\n\t"
        "j .Lrx_first\n\t"
        ".Lrx_sync_next:\n\t"
        "mv s0, t0\n\t"
        "j .Lrx_sync\n\t"
        // first data event after SYNC: skip the sync stop bit
        ".Lrx_first:\n\t"
        "mv t0, x18\n\t"
        "bltz t0, .Lrx_early_eop\n\t"
        "sub t1, t0, s0\n\t"
        "mv s0, t0\n\t"
        "bltu t1, x1, .Lrx_first\n\t"
        "sub t1, t1, x1\n\t"
        "li t2, 1\n\t"
        ".Lrx_f1:\n\t"
        "bltu t1, a5, .Lrx_f1d\n\t"
        "sub t1, t1, a5\n\t"
        "addi t2, t2, 1\n\t"
        "j .Lrx_f1\n\t"
        ".Lrx_f1d:\n\t"
        "sltiu t0, t2, 2\n\t"
        "bnez t0, .Lrx_err_stuff\n\t"
        "addi t1, t2, -2\n\t"    // m = data ones before trailing zero
        "li t0, 5\n\t"
        "bltu t0, t1, .Lrx_err_stuff\n\t"
        "beq t1, t0, .Lrx_first5\n\t"
        "li t2, 1\n\t"
        "sll t2, t2, t1\n\t"
        "addi t2, t2, -1\n\t"
        "addi t1, t1, 1\n\t"     // len = m+1
        "j .Lrx_append\n\t"
        ".Lrx_first5:\n\t"
        "li t2, 31\n\t"
        "li t1, 5\n\t"
        "j .Lrx_append\n\t"
        // main fast loop: n==1 transition (a zero bit)
        ".Lrx_fast:\n\t"
        "mv t0, x18\n\t"
        "bltz t0, .Lrx_eop\n\t"
        "sub t1, t0, s0\n\t"
        "mv s0, t0\n\t"
        "sub t2, t1, x1\n\t"
        "bgeu t2, a5, .Lrx_slow\n\t"
        "addi a2, a2, 1\n\t"
        "bne a2, s1, .Lrx_fast\n\t"
        // flush one byte from bit buffer
        ".Lrx_flush:\n\t"
        "beqz a4, .Lrx_no_crc\n\t"
        "xor t2, a1, a3\n\t"
        "andi t2, t2, 255\n\t"
        "slli t2, t2, 1\n\t"
        "add t2, t2, gp\n\t"
        "lhu t2, 0(t2)\n\t"
        "srli a1, a1, 8\n\t"
        "xor a1, a1, t2\n\t"
        ".Lrx_no_crc:\n\t"
        "sb a3, 0(a0)\n\t"
        "addi a0, a0, 1\n\t"
        "srli a3, a3, 8\n\t"
        "addi a2, a2, -8\n\t"
        "addi a4, a4, 1\n\t"
        "j .Lrx_fast\n\t"
        // slow transition: m=1..6 based on gap-lo over bp
        ".Lrx_slow:\n\t"
        "bltu t1, x1, .Lrx_fast\n\t"
        "sub t1, t1, x1\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_app1\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_app2\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_app3\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_app4\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_app5\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_app6\n\t"
        "j .Lrx_err_stuff\n\t"
        ".Lrx_app1:\n\t"
        "li t2, 1\n\t"
        "sll t2, t2, a2\n\t"
        "or a3, a3, t2\n\t"
        "addi a2, a2, 2\n\t"
        "bltu a2, s1, .Lrx_fast\n\t"
        "j .Lrx_flush\n\t"
        ".Lrx_app2:\n\t"
        "li t2, 3\n\t"
        "sll t2, t2, a2\n\t"
        "or a3, a3, t2\n\t"
        "addi a2, a2, 3\n\t"
        "bltu a2, s1, .Lrx_fast\n\t"
        "j .Lrx_flush\n\t"
        ".Lrx_app3:\n\t"
        "li t2, 7\n\t"
        "sll t2, t2, a2\n\t"
        "or a3, a3, t2\n\t"
        "addi a2, a2, 4\n\t"
        "bltu a2, s1, .Lrx_fast\n\t"
        "j .Lrx_flush\n\t"
        ".Lrx_app4:\n\t"
        "li t2, 15\n\t"
        "sll t2, t2, a2\n\t"
        "or a3, a3, t2\n\t"
        "addi a2, a2, 5\n\t"
        "bltu a2, s1, .Lrx_fast\n\t"
        "j .Lrx_flush\n\t"
        ".Lrx_app5:\n\t"
        "li t2, 31\n\t"
        "sll t2, t2, a2\n\t"
        "or a3, a3, t2\n\t"
        "addi a2, a2, 6\n\t"
        "bltu a2, s1, .Lrx_fast\n\t"
        "j .Lrx_flush\n\t"
        ".Lrx_app6:\n\t"
        "li t2, 63\n\t"
        "sll t2, t2, a2\n\t"
        "or a3, a3, t2\n\t"
        "addi a2, a2, 6\n\t"
        "bltu a2, s1, .Lrx_fast\n\t"
        "j .Lrx_flush\n\t"
        ".Lrx_append:\n\t"
        "sll t2, t2, a2\n\t"
        "or a3, a3, t2\n\t"
        "add a2, a2, t1\n\t"
        "bltu a2, s1, .Lrx_fast\n\t"
        "j .Lrx_flush\n\t"
        // EOP event: bit31 set, keep own bit30 for gap subtraction
        ".Lrx_eop:\n\t"
        "lw s1, 12(sp)\n\t"
        "slli t1, t0, 2\n\t"
        "srli t1, t1, 2\n\t"
        "sw t1, 28(s1)\n\t"      // eop timestamp low 30
        "sub t1, t0, s0\n\t"
        "slli t1, t1, 2\n\t"
        "srli t1, t1, 2\n\t"
        "bltu t1, x1, .Lrx_store_ok\n\t"
        "sub t1, t1, x1\n\t"
        "bltu t1, a5, .Lrx_store_ok\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_eapp1\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_eapp2\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_eapp3\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_eapp4\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_eapp5\n\t"
        "sub t1, t1, a5\n\t"
        "bltu t1, a5, .Lrx_eapp6\n\t"
        "j .Lrx_eop_stuff\n\t"
        ".Lrx_eapp1:\n\t"
        "li t1, 1\n\t"
        "sll t1, t1, a2\n\t"
        "or a3, a3, t1\n\t"
        "addi a2, a2, 1\n\t"
        "sltiu t0, a2, 8\n\t"
        "bnez t0, .Lrx_store_ok\n\t"
        "j .Lrx_eop_flush\n\t"
        ".Lrx_eapp2:\n\t"
        "li t1, 3\n\t"
        "sll t1, t1, a2\n\t"
        "or a3, a3, t1\n\t"
        "addi a2, a2, 2\n\t"
        "sltiu t0, a2, 8\n\t"
        "bnez t0, .Lrx_store_ok\n\t"
        "j .Lrx_eop_flush\n\t"
        ".Lrx_eapp3:\n\t"
        "li t1, 7\n\t"
        "sll t1, t1, a2\n\t"
        "or a3, a3, t1\n\t"
        "addi a2, a2, 3\n\t"
        "sltiu t0, a2, 8\n\t"
        "bnez t0, .Lrx_store_ok\n\t"
        "j .Lrx_eop_flush\n\t"
        ".Lrx_eapp4:\n\t"
        "li t1, 15\n\t"
        "sll t1, t1, a2\n\t"
        "or a3, a3, t1\n\t"
        "addi a2, a2, 4\n\t"
        "sltiu t0, a2, 8\n\t"
        "bnez t0, .Lrx_store_ok\n\t"
        "j .Lrx_eop_flush\n\t"
        ".Lrx_eapp5:\n\t"
        "li t1, 31\n\t"
        "sll t1, t1, a2\n\t"
        "or a3, a3, t1\n\t"
        "addi a2, a2, 5\n\t"
        "sltiu t0, a2, 8\n\t"
        "bnez t0, .Lrx_store_ok\n\t"
        "j .Lrx_eop_flush\n\t"
        ".Lrx_eapp6:\n\t"
        "li t1, 63\n\t"
        "sll t1, t1, a2\n\t"
        "or a3, a3, t1\n\t"
        "addi a2, a2, 6\n\t"
        "sltiu t0, a2, 8\n\t"
        "bnez t0, .Lrx_store_ok\n\t"
        "j .Lrx_eop_flush\n\t"
        ".Lrx_eop_flush:\n\t"
        "beqz a4, .Lrx_e_no_crc\n\t"
        "xor t2, a1, a3\n\t"
        "andi t2, t2, 255\n\t"
        "slli t2, t2, 1\n\t"
        "add t2, t2, gp\n\t"
        "lhu t2, 0(t2)\n\t"
        "srli a1, a1, 8\n\t"
        "xor a1, a1, t2\n\t"
        ".Lrx_e_no_crc:\n\t"
        "addi a2, a2, -8\n\t"
        "addi a4, a4, 1\n\t"
        // urgent verdict before the bookkeeping store
        "slli t1, s0, 1\n\t"
        "bltz t1, .Lrx_efinish\n\t"
        "bnez a2, .Lrx_e_fail\n\t"
        "addi t2, a4, -3\n\t"
        "bltz t2, .Lrx_e_fail\n\t"
        "lw t0, 28(sp)\n\t"
        "lbu t0, 0(t0)\n\t"
        "ori t0, t0, 0x88\n\t"
        "li t2, 0xCB\n\t"
        "bne t0, t2, .Lrx_e_fail\n\t"
        "li t0, 0xB001\n\t"
        "bne a1, t0, .Lrx_e_fail\n\t"
        "li t2, 200\n\t"
        "blt a5, t2, .Lrx_e_good\n\t"
        "mv t0, x31\n\t"
        "add t2, a5, a5\n\t"
        "add t2, t2, a5\n\t"
        "add t2, t2, a5\n\t"
        ".Lrx_e_delay:\n\t"
        "mv t1, x31\n\t"
        "sub t1, t1, t0\n\t"
        "blt t1, t2, .Lrx_e_delay\n\t"
        ".Lrx_e_good:\n\t"
        "lui t1, 12\n\t"
        "mv x28, t1\n\t"
        // after the ACK verdict, flag PF_RESP if this was an XFER answer
        "mv t0, x30\n\t"
        "slli t0, t0, 18\n\t"
        "bgez t0, .Lrx_efinish\n\t"
        "lw t0, 12(s1)\n\t"
        "ori t0, t0, 1\n\t"
        "sw t0, 12(s1)\n\t"
        ".Lrx_efinish:\n\t"
        "sb a3, 0(a0)\n\t"
        "addi a0, a0, 1\n\t"
        "srli a3, a3, 8\n\t"
        "sw a4, 0(s1)\n\t"
        "sw a2, 4(s1)\n\t"
        "sw a1, 8(s1)\n\t"
        "sw a5, 32(s1)\n\t"
        "j .Lrx_epilogue\n\t"
        ".Lrx_e_fail:\n\t"
        // A bad answer only needs a verdict if an XFER is waiting; set
        // PF_RESP before waking core 0 (which clears EV_XFER immediately).
        "mv t2, x30\n\t"
        "slli t2, t2, 18\n\t"
        "bgez t2, .Lrx_efinish\n\t"
        "lw t2, 12(s1)\n\t"
        "ori t2, t2, 1\n\t"
        "sw t2, 12(s1)\n\t"
        "lui t1, 4\n\t"
        "mv x28, t1\n\t"
        "j .Lrx_efinish\n\t"
        ".Lrx_err_stuff:\n\t"
        "lw s1, 12(sp)\n\t"
        "lw t2, 12(s1)\n\t"
        "ori t2, t2, 8\n\t"
        "sw t2, 12(s1)\n\t"
        ".Lrx_stop:\n\t"
        "mv t0, x18\n\t"
        "bltz t0, .Lrx_eop_ts_only\n\t"
        "j .Lrx_stop\n\t"
        ".Lrx_eop_stuff:\n\t"
        "lw t2, 12(s1)\n\t"
        "ori t2, t2, 8\n\t"
        "sw t2, 12(s1)\n\t"
        "j .Lrx_store_bad\n\t"
        ".Lrx_eop_ts_only:\n\t"
        "slli t2, t0, 2\n\t"
        "srli t2, t2, 2\n\t"
        "sw t2, 28(s1)\n\t"
        "j .Lrx_store_bad\n\t"
        ".Lrx_early_eop:\n\t"
        "lw s1, 12(sp)\n\t"
        "lw t2, 12(s1)\n\t"
        "ori t2, t2, 512\n\t"    // PF_SYNC
        "sw t2, 12(s1)\n\t"
        "slli t2, t0, 2\n\t"
        "srli t2, t2, 2\n\t"
        "sw t2, 28(s1)\n\t"
        "li a1, 0xffff\n\t"
        "li a2, 0\n\t"
        "li a3, 0\n\t"
        "li a4, 0\n\t"
        "j .Lrx_store_bad\n\t"
        ".Lrx_store_ok:\n\t"
        // fast verdict for a clean device answer during an XFER
        "slli t1, s0, 1\n\t"     // own bit30 -> sign
        "bltz t1, .Lrx_st_fields\n\t"
        "lui t1, 12\n\t"         // ANY | ACK (0xC000)
        "bnez a2, .Lrx_v_fail\n\t"
        "addi t2, a4, -3\n\t"
        "bltz t2, .Lrx_v_fail\n\t"
        "sub a0, a0, a4\n\t"
        "lbu a0, 0(a0)\n\t"
        "ori a0, a0, 0x88\n\t"
        "li t2, 0xCB\n\t"
        "bne a0, t2, .Lrx_v_fail\n\t"
        "li a0, 0xB001\n\t"
        "bne a1, a0, .Lrx_v_fail\n\t"
        // low-speed answer: hold the ACK verdict for 2 bit periods
        "li t2, 200\n\t"
        "blt a5, t2, .Lrx_v_good\n\t"
        "mv t0, x31\n\t"
        "add t2, a5, a5\n\t"
        "add t2, t2, a5\n\t"
        "add t2, t2, a5\n\t"
        ".Lrx_v_delay:\n\t"
        "mv a0, x31\n\t"
        "sub a0, a0, t0\n\t"
        "blt a0, t2, .Lrx_v_delay\n\t"
        ".Lrx_v_good:\n\t"
        "mv x28, t1\n\t"
        // post-verdict PF_RESP check (core 0 is busy transmitting the ACK)
        "mv t0, x30\n\t"
        "slli t0, t0, 18\n\t"
        "bgez t0, .Lrx_st_fields\n\t"
        "lw t0, 12(s1)\n\t"
        "ori t0, t0, 1\n\t"
        "sw t0, 12(s1)\n\t"
        "j .Lrx_st_fields\n\t"
        ".Lrx_v_fail:\n\t"
        "mv t2, x30\n\t"
        "slli t2, t2, 18\n\t"
        "bgez t2, .Lrx_st_fields\n\t"
        "lw t2, 12(s1)\n\t"
        "ori t2, t2, 1\n\t"
        "sw t2, 12(s1)\n\t"
        "lui t1, 4\n\t"          // ANY (0x4000)
        "mv x28, t1\n\t"
        ".Lrx_st_fields:\n\t"
        "sw a4, 0(s1)\n\t"       // len
        "sw a2, 4(s1)\n\t"       // leftover bits
        "sw a1, 8(s1)\n\t"       // crc
        "sw a5, 32(s1)\n\t"      // bit period estimate
        "j .Lrx_epilogue\n\t"
        ".Lrx_store_bad:\n\t"
        "slli t1, s0, 1\n\t"
        "bltz t1, .Lrx_bad_fields\n\t"
        "mv t1, x30\n\t"
        "slli t1, t1, 18\n\t"
        "bgez t1, .Lrx_bad_fields\n\t"
        "lui t1, 4\n\t"
        "mv x28, t1\n\t"
        ".Lrx_bad_fields:\n\t"
        "sw a4, 0(s1)\n\t"
        "sw a2, 4(s1)\n\t"
        "sw a1, 8(s1)\n\t"
        "sw a5, 32(s1)\n\t"
        ".Lrx_epilogue:\n\t"
        "lw ra, 0(sp)\n\t"
        "lw s0, 4(sp)\n\t"
        "lw s1, 8(sp)\n\t"
        "lw gp, 16(sp)\n\t"
        "addi sp, sp, 32\n\t"
        "ret\n\t"
    );
}

// Append a STATS record (kind 0xC, four payload words) to the FIFO3 ring:
//   packets decoded since previous STATS, worst SOP-to-decoder lag (cycles),
//   worst SE0-to-CRC verdict time (cycles), cumulative dropped count.
// The per-interval maxima are reset after reporting; dropped is monotonic.
static void enqueue_stats(void) {
    ring_put(0xC0000004u);
    ring_put(st_pkts);
    ring_put(st_maxsop);
    ring_put(st_maxdone);
    ring_put(st_dropped);
    st_pkts = 0u;
    st_maxsop = 0u;
    st_maxdone = 0u;
}

// Decoder main loop.  Priority order:
//   1. Drain FIFO2 edge words.  A word with bit31 set is an EOP marker
//      (already consumed by rx_pkt_asm's loop for the current packet), so the
//      outer loop ignores a bare bit31 word.  Each non-EOP word starts a new
//      packet decode: save SOP/lag stats, run rx_pkt_asm, then classify:
//        - `own` (first-edge bits31:30 nonzero) is a host packet: keep it
//          only in echo mode, setting PF_OWN; otherwise drop it immediately.
//        - a device answer while EV_XFER is set gets PF_RESP and its done
//          timing measured for STATS.
//      The decoded packet is queued (4 slots) rather than validated here so
//      the next FIFO2 edge record is serviced promptly.
//   2. If a packet is queued, finalize it when it is safe: either a STATS
//      request is pending, or no XFER is active (no answer is being waited
//      on).  This immediate-finalize rule keeps packet records from sitting
//      stale while an XFER is not running; while EV_XFER is set the deferred
//      queue can complete into the verdict path without host-side reads.
//   3. Drain the FIFO3 ring whenever FIFO3_NF (not full) is set.
//   4. Service EV_STATS_REQ by appending a STATS record once the packet
//      queue is empty and five ring words are free, then clear the request.
//   5. When fully idle, set the event mask to FIFO2 non-empty / STATS request
//      and read x30 to wait for new work; clear the mask immediately after
//      waking so the loop can inspect all raw event bits.  While the ring has
//      pending words (r_cnt > 0) the loop stays runnable to drain FIFO3 as
//      soon as FIFO3 has room.
void main(void) {
    __asm__ volatile ("mv x27, zero" :: : "memory");
    // The polled edge core samples both pins continuously, so after an SE0
    // EOP it also sees the bus release to J.  The external-clock edge cores
    // only fired on falling edges and never emitted that record; skip one
    // non-SE0 word after every SE0 so the decoder sees the same stream.
    int skip_release = 1;
    for (;;) {
        uint32_t ev = hw_evs();
        if (ev & FIFO2_NE) {
            uint32_t w = hw_fifo2();
            if (w >> 31) {
                skip_release = 1;
                continue;
            }
            if (skip_release) {
                skip_release = 0;
                continue;
            }
            {
                if (q_count == 4u) finalize_one();
                uint32_t slot = q_tail;
                uint32_t *o = q_out[slot];
                uint32_t *bw = pktbufs[slot];
                uint32_t sop = w & STAMP_MASK;
                uint32_t now = hw_clk() & STAMP_MASK;
                uint32_t lag = (now - sop) & STAMP_MASK;
                if (lag > st_maxsop) st_maxsop = lag;
                rx_pkt_asm(w, o, (uint8_t *)bw, crc_tab);
                uint32_t own = o[4];
                uint32_t ev2 = hw_evs();
                int keep = 1;
                if (own) {
                    if (ev2 & EV_ECHO) o[3] |= PF_OWN;
                    else keep = 0;
                }
                int xfer = (!own && (ev2 & EV_XFER));
                if (xfer) {
                    o[3] |= PF_RESP;
                    uint32_t done = ((hw_clk() & STAMP_MASK) - o[7]) & STAMP_MASK;
                    if (done > st_maxdone) st_maxdone = done;
                }
                if (keep) {
                    q_tail = (q_tail + 1u) & 3u;
                    q_count++;
                }
                st_pkts++;
                skip_release = 1;
            }
            continue;
        }
        if (q_count) {
            uint32_t ev2 = hw_evs();
            if ((ev2 & EV_STATS_REQ) || !(ev2 & EV_XFER)) {
                finalize_one();
                continue;
            }
        }
        if (r_cnt && (ev & FIFO3_NF)) {
            uint32_t w = ring[r_tail];
            r_tail = (r_tail + 1u) & (RING_WORDS - 1u);
            r_cnt--;
            hw_fifo3(w);
            continue;
        }
        if ((ev & EV_STATS_REQ) && q_count == 0u && r_cnt + 5u <= RING_WORDS) {
            enqueue_stats();
            hw_evclr(EV_STATS_REQ);
            continue;
        }
        if (!q_count && !r_cnt && !(ev & EV_STATS_REQ)) {
            hw_evmask(FIFO2_NE | EV_STATS_REQ);
            (void)hw_evs();
            hw_evmask(0);
        }
    }
}
