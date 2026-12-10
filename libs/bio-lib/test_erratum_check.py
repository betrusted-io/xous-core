import os
import tempfile
import unittest

import erratum_check
from erratum_check import (
    _check_auipc,
    _check_lui,
    _i_type_imm_has_bug2,
    _u_type_phantom_rs1,
    _u_type_phantom_rs2,
)

MASK = 0xFFFFFFFF


def run(instrs):
    """Evaluate the lui/auipc/addi/slli/add/sw/lw lines of a patch (pc 0).

    Returns the registers, and fails on an emitted immediate that would
    itself trigger a phantom-register erratum.
    """
    regs = {"zero": 0, "sp": 0x800, "t0": 0x5A5A5A5A}
    stack = {}
    for text in instrs:
        op, rest = text.split(None, 1)
        args = [a.strip() for a in rest.split(",")]
        if op in ("lui", "auipc"):
            imm = int(args[1], 0)
            assert not _u_type_phantom_rs1(imm), text
            assert not _u_type_phantom_rs2(imm), text
            regs[args[0]] = (imm << 12) & MASK
        elif op in ("addi", "slli"):
            imm = int(args[2], 0)
            assert not _i_type_imm_has_bug2(imm), text
            src = regs[args[1]]
            regs[args[0]] = (src + imm if op == "addi" else src << imm) & MASK
        elif op == "add":
            regs[args[0]] = (regs[args[1]] + regs[args[2]]) & MASK
        elif op in ("sw", "lw"):
            off, base = args[1].rstrip(")").split("(")
            addr = regs[base] + int(off)
            if op == "sw":
                stack[addr] = regs[args[0]]
            else:
                regs[args[0]] = stack[addr]
        else:
            raise AssertionError(f"unexpected instruction {text}")
    return regs


class UTypeFieldTests(unittest.TestCase):

    def test_quantum_and_event_fields_are_patched(self):
        # Every 20-bit immediate whose bits [7:3] (instruction [19:15])
        # are 20 or 30, through lui and auipc.
        for field in (20, 30):
            for high in range(1 << 12):
                for low in range(8):
                    imm = (high << 8) | (field << 3) | low
                    for check in (_check_lui, _check_auipc):
                        name = check.__name__[len("_check_"):]
                        text = f"{name} a1, 0x{imm:x}"
                        result = check(name, ["a1", f"0x{imm:x}"], text)
                        self.assertIsNotNone(result, text)
                        regs = run(result[1])
                        self.assertEqual(regs["a1"], imm << 12, text)
                        self.assertEqual(regs["t0"], 0x5A5A5A5A, text)

    def test_descriptions(self):
        self.assertEqual(_check_lui("lui", ["a1", "0xa0"], "")[0],
                         "phantom-rs1-quantum")
        self.assertEqual(_check_lui("lui", ["a1", "0xff0"], "")[0],
                         "phantom-rs1-event")
        self.assertEqual(_check_lui("lui", ["a1", "0x90"], "")[0],
                         "B1:phantom-rs1")
        self.assertEqual(_check_auipc("auipc", ["a1", "0x14a0"], "")[0],
                         "phantom-rs1-quantum+B2:bits24:20=20")

    def test_safe_immediates_unchanged(self):
        for imm in (0x0, 0x1, 0xF00, 0x12345 & ~(0x1F << 3)):
            self.assertIsNone(_check_lui("lui", ["a1", hex(imm)], "lui"))

    def test_check_file_reports_event_field(self):
        # `lui a1, 0xff0` loads 0x00ff0000 (for example a mask of pins
        # 16-23); its bits [19:15] are 30.
        source = (
            "bio_code!(demo, DEMO_START, DEMO_END,\n"
            '    "lui a1, 0xff0",\n'
            '    "mv x21, a1"\n'
            ");\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "demo.rs")
            with open(path, "w") as f:
                f.write(source)
            _, findings, _ = erratum_check.check_file(path)
        self.assertEqual([f.bug_desc for f in findings], ["phantom-rs1-event"])


if __name__ == "__main__":
    unittest.main()
