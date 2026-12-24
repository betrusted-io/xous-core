"""Register operands of the instructions implemented by the bio_bdma PicoRV32."""

# The BIO manual's high-bank register table. The other registers allow both
# directions. Keep these permissions separate from the phantom-register errata.
WRITE_ONLY = {
    20: "Quantum",
    22: "GPIO set",
    23: "GPIO clear",
    24: "GPIO output enable",
    25: "GPIO input enable",
    27: "Event mask",
    28: "Event set",
    29: "Event clear",
}
READ_ONLY = {30: "Event wait", 31: "Core ID / clock counter"}


def _rv32_operands(word):
    """Return (sources, rd) or None for an unknown encoding. x0 discards a result."""
    opcode = word & 0x7f
    rd = (word >> 7) & 31
    funct3 = (word >> 12) & 7
    rs1 = (word >> 15) & 31
    rs2 = (word >> 20) & 31
    funct7 = word >> 25

    if opcode in (0x17, 0x37, 0x6f):  # AUIPC, LUI, JAL
        return (), rd
    if opcode == 0x67 and funct3 == 0:  # JALR
        return (rs1,), rd
    if opcode == 0x03 and funct3 in (0, 1, 2, 4, 5):  # loads
        return (rs1,), rd
    if opcode == 0x23 and funct3 in (0, 1, 2):  # stores
        return (rs1, rs2), None
    if opcode == 0x63 and funct3 in (0, 1, 4, 5, 6, 7):  # branches
        return (rs1, rs2), None
    if opcode == 0x13:  # immediate ALU, including RV32 shifts
        if funct3 == 1 and funct7 != 0:
            return None
        if funct3 == 5 and funct7 not in (0, 0x20):
            return None
        return (rs1,), rd
    if opcode == 0x33:
        if funct7 == 0 or (funct7 == 0x20 and funct3 in (0, 5)):  # ALU
            return (rs1, rs2), rd
        if funct7 == 1 and funct3 < 4:  # Zmmul
            return (rs1, rs2), rd
    if opcode == 0x0f and funct3 == 0 and rs1 == rd == 0:
        if word >> 28 == 0 or word >> 20 == 0x833:  # FENCE, FENCE.TSO
            return (), None
    if word in (0x00000073, 0x00100073):  # ECALL, EBREAK (trap)
        return (), None
    return None


def _rvc_operands(insn):
    """Decode the integer RV32C quadrants in rtl/picorv32.v."""
    quadrant = insn & 3
    funct3 = insn >> 13
    high = (insn >> 12) & 1
    rd = (insn >> 7) & 31
    rs2 = (insn >> 2) & 31
    prime1 = 8 + (rd & 7)
    prime2 = 8 + (rs2 & 7)

    if quadrant == 0:
        if funct3 == 0 and insn & 0x1fe0:  # C.ADDI4SPN, nonzero immediate
            return (2,), prime2
        if funct3 == 2:  # C.LW
            return (prime1,), prime2
        if funct3 == 6:  # C.SW
            return (prime1, prime2), None
    elif quadrant == 1:
        if funct3 == 0:  # C.ADDI / C.NOP
            return (rd,), rd
        if funct3 == 1:  # C.JAL
            return (), 1
        if funct3 == 2:  # C.LI
            return (0,), rd
        if funct3 == 3 and (high or rs2):  # nonzero immediate
            if rd == 2:  # C.ADDI16SP
                return (2,), 2
            return (), rd  # C.LUI
        if funct3 == 4:
            op = (insn >> 10) & 3
            if op == 2 or (op in (0, 1) and not high):  # ANDI, SRLI, SRAI
                return (prime1,), prime1
            if op == 3 and not high:  # SUB, XOR, OR, AND
                return (prime1, prime2), prime1
        if funct3 == 5:  # C.J
            return (), 0
        if funct3 in (6, 7):  # C.BEQZ, C.BNEZ
            return (prime1, 0), None
    elif quadrant == 2:
        if funct3 == 0 and not high:  # C.SLLI
            return (rd,), rd
        if funct3 == 2 and rd:  # C.LWSP
            return (2,), rd
        if funct3 == 4:
            if rs2:
                if high:  # C.ADD
                    return (rd, rs2), rd
                return (0, rs2), rd  # C.MV
            if rd:  # C.JALR / C.JR
                return (rd,), 1 if high else 0
            if high:  # C.EBREAK
                return (), None
        if funct3 == 6:  # C.SWSP
            return (2, rs2), None
    return None


def register_access_warnings(word, size):
    operands = _rvc_operands(word) if size == 2 else _rv32_operands(word)
    if operands is None:
        yield "unsupported or invalid encoding (register access unchecked)"
        return
    sources, dest = operands
    for reg in dict.fromkeys(sources):
        if reg in WRITE_ONLY:
            yield f"instruction reads write-only BIO register x{reg} ({WRITE_ONLY[reg]})"
    if dest in READ_ONLY:
        yield f"instruction writes read-only BIO register x{dest} ({READ_ONLY[dest]})"
