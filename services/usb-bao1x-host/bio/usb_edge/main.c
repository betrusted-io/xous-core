// BIO USB polled edge core (core 1): one record per line-state change on the
// two adjacent data pins.  Replaces the two external-clock edge cores, so
// cores 1 and 2 can be reduced to one core (core 2 stays free for other BIO
// users).
//
// Core 1 runs from fclk (fixed divider 0) and polls the two data pins with a
// two-instruction loop.  It waits for event bit 22 (set by core 0 after
// OP_PINS) and builds the data-pin mask from event bits 4:0, the lower pin
// index.  Event bit 17 (host transmitting) suppresses host-driven edges.
// D+/D- skew intermediates are filtered: SE1 is ignored, and SE0 is treated
// as EOP only if it persists across several samples; a transient SE0 during
// a skewed K->J transition emits one normal transition using the falling-edge
// timestamp.  Records keep the standard FIFO2 format for core 3:
//   bit 31      SE0 (both pins low after i_inv)
//   bit 30      host driving (always 0: host edges are suppressed)
//   bits 29:0   fclk cycle timestamp
#include <stdint.h>
#include "bio.h"

void main(void) {
    __asm__ volatile (
        "mv x27, zero\n\t"
        "li t0, 0x400000\n\t"     // event bit 22: pin map ready
        "mv x27, t0\n\t"
        "mv a1, x30\n\t"          // halt until OP_PINS has run
        "mv x27, zero\n\t"
        "andi t0, a1, 31\n\t"     // lower data-pin index (bits 4:0)
        "li t1, 3\n\t"
        "sll a3, t1, t0\n\t"      // a3 = mask of both data pins
        "and a2, x21, a3\n\t"     // prev = masked line state
        "lui a4, 0x80000\n\t"     // 0x80000000: SE0 marker
        "li a5, 0x3fffffff\n\t"   // clear the core-id bits from x31
        ".Ledge_poll:\n\t"
        "and t0, x21, a3\n\t"
        "beq t0, a2, .Ledge_poll\n\t"
        "beqz t0, .Ledge_poll\n\t" // SE1 is a D+/D- skew intermediate: ignore
        "mv a2, t0\n\t"           // prev = current state
        "slli a1, x30, 14\n\t"    // event bit 17 (host driving) -> sign
        "bltz a1, .Ledge_poll\n\t"// suppress host-transmitted edges
        "and t1, x31, a5\n\t"     // low 30-bit timestamp (core 1 id cleared)
        "beq t0, a3, .Ledge_se0\n\t"
        "mv x18, t1\n\t"          // normal J/K transition record
        "j .Ledge_poll\n\t"
        ".Ledge_se0:\n\t"
        // SE0 can be a skew intermediate (K->J via both low) or a real EOP.
        // Check a few times: a transient resolves within the D+/D- skew,
        // while EOP lasts at least one bit.
        "and t0, x21, a3\n\t"
        "bne t0, a3, .Ledge_se0_gone\n\t"
        "and t0, x21, a3\n\t"
        "bne t0, a3, .Ledge_se0_gone\n\t"
        "and t0, x21, a3\n\t"
        "bne t0, a3, .Ledge_se0_gone\n\t"
        "or t1, t1, a4\n\t"       // persistent SE0: real EOP record
        "mv x18, t1\n\t"
        "j .Ledge_poll\n\t"
        ".Ledge_se0_gone:\n\t"
        // Transient SE0: the state is now J/K (or SE1).  Emit one record
        // with the SE0-entry timestamp (the falling-pin edge time).
        "beqz t0, .Ledge_poll\n\t"
        "mv a2, t0\n\t"
        "mv x18, t1\n\t"
        "j .Ledge_poll\n\t"
    );
}
