import io
import struct
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path

from bio_errata_check import check_linked_binary, scan_linked_code, scan_register_access
from bio_register_access import _rvc_operands


class BioRegisterAccessTests(unittest.TestCase):
    def test_permissions_in_both_directions(self):
        for reg in range(32):
            with self.subTest(reg=reg):
                read = struct.pack("<I", 0x393 | (reg << 15))  # addi x7,xN,0
                write = struct.pack("<I", 0x13 | (reg << 7))  # addi xN,x0,0
                messages = scan_register_access(read + write, 8)
                if reg in (20, 22, 23, 24, 25, 27, 28, 29):
                    self.assertEqual(len(messages), 1)
                    self.assertIn(f"reads write-only BIO register x{reg} ", messages[0])
                elif reg in (30, 31):
                    self.assertEqual(len(messages), 1)
                    self.assertIn(f"writes read-only BIO register x{reg} ", messages[0])
                else:
                    self.assertEqual(messages, [])

    def test_rv32_access_warnings(self):
        for word, bad_reads, bad_write in (
            (0x016a0fb3, (20, 22), 31),  # add x31,x20,x22
            (0x03cbbf33, (23, 28), 30),  # mulhu x30,x23,x28
            (0x014a2f83, (20,), 31),     # lw x31,20(x20)
            (0x016a2f23, (20, 22), None),  # sw x22,30(x20)
            (0x019c0063, (24, 25), None),  # beq x24,x25,.
            (0x00208f63, (), None),        # beq x1,x2,.+30
            (0x000f4fb7, (), 31),          # lui x31,0xf4
            (0x00014f17, (), 30),          # auipc x30,0x14
            (0x01400fef, (), 31),          # jal x31,.+20
            (0x014d8f67, (27,), 30),       # jalr x30,20(x27)
            (0x01409393, (), None),        # slli x7,x1,20
            (0x0ff0000f, (), None),        # fence iorw,iorw
            (0x00000073, (), None),        # ecall
            (0x00100073, (), None),        # ebreak
        ):
            with self.subTest(word=hex(word)):
                messages = scan_register_access(struct.pack("<I", word), 4)
                expected = [f"reads write-only BIO register x{reg}" for reg in bad_reads]
                if bad_write is not None:
                    expected.append(f"writes read-only BIO register x{bad_write}")
                self.assertEqual(len(messages), len(expected))
                for message, access in zip(messages, expected):
                    self.assertIn(f"instruction {access} (", message)

    def test_compressed_operand_roles(self):
        for halfword, sources, dest in (
            (0x1004, (2,), 9),        # c.addi4spn x9,sp,32
            (0x407c, (8,), 15),       # c.lw x15,68(x8)
            (0xc07c, (8, 15), None),  # c.sw x15,68(x8)
            (0x0a05, (20,), 20),      # c.addi x20,1
            (0x0a01, (20,), 20),      # zero-immediate hint decoded as C.ADDI by BIO
            (0x2839, (), 1),          # c.jal .+30
            (0x4a01, (0,), 20),       # c.li x20,0
            (0x717d, (2,), 2),        # c.addi16sp sp,-16
            (0x6f05, (), 30),         # c.lui x30,1
            (0x8051, (8,), 8),        # c.srli x8,20
            (0x87d1, (15,), 15),      # c.srai x15,20
            (0x9b51, (14,), 14),      # c.andi x14,-12
            (0x8e89, (13, 10), 13),   # c.sub x13,x10
            (0x8e2d, (12, 11), 12),   # c.xor x12,x11
            (0x8dd1, (11, 12), 11),   # c.or x11,x12
            (0x8d75, (10, 13), 10),   # c.and x10,x13
            (0xa811, (), 0),          # c.j .+20
            (0xc811, (8, 0), None),   # c.beqz x8,.+20
            (0xee99, (13, 0), None),  # c.bnez x13,.+30
            (0x0f52, (30,), 30),      # c.slli x30,20
            (0x4fc6, (2,), 31),       # c.lwsp x31,80(sp)
            (0xc8d2, (2, 20), None),  # c.swsp x20,80(sp)
            (0x8b02, (22,), 0),       # c.jr x22
            (0x9e82, (29,), 1),       # c.jalr x29
            (0x8fd2, (0, 20), 31),    # c.mv x31,x20
            (0x9a66, (20, 25), 20),   # c.add x20,x25
            (0x9002, (), None),       # c.ebreak
        ):
            with self.subTest(halfword=hex(halfword)):
                self.assertEqual(_rvc_operands(halfword), (sources, dest))

    def test_multiple_accesses_and_mixed_widths(self):
        # c.mv x31,x20 followed by add x30,x20,x20 (one warning per register).
        image = struct.pack("<HI", 0x8fd2, 0x014a0f33)
        self.assertEqual(scan_register_access(image, len(image)), [
            "0x0000: 0x8fd2 instruction reads write-only BIO register x20 (Quantum)",
            "0x0000: 0x8fd2 instruction writes read-only BIO register x31 (Core ID / clock counter)",
            "0x0002: 0x014a0f33 instruction reads write-only BIO register x20 (Quantum)",
            "0x0002: 0x014a0f33 instruction writes read-only BIO register x30 (Event wait)",
        ])

    def test_immediate_alias_is_only_an_erratum(self):
        image = struct.pack("<I", 0xff458713)  # addi x14,x11,-12
        self.assertEqual(scan_register_access(image, 4), [])
        self.assertEqual(scan_linked_code(image, 4), [(0, 0xff458713, "BUG2 phantom-rs2")])

    def test_quantum_probes(self):
        # The aligned A-E images differ only in the two access slots.
        nop, wait, read = 0x13, 0xa13, 0xa0393
        for case, first, second, pc in (
            ("A", nop, nop, None), ("B", wait, nop, None), ("C", wait, wait, None),
            ("D", read, nop, 0x0c), ("E", wait, read, 0x10),
        ):
            with self.subTest(case=case):
                image = struct.pack("<9I", 0x80293, 0x128813, 0x100413, first, second,
                                    0x228813, 0xfff40413, 0xfe0418e3, 0x6f)
                self.assertEqual(scan_linked_code(image, len(image)), [])
                expected = [] if pc is None else [
                    f"0x{pc:04x}: 0x000a0393 instruction reads write-only BIO register x20 (Quantum)"
                ]
                self.assertEqual(scan_register_access(image, len(image)), expected)

    def test_unknown_encodings_are_unchecked_and_scan_continues(self):
        for word, size in (
            (0x0000, 2), (0x6001, 2), (0x4002, 2), (0x8002, 2),  # reserved
            (0x1a06, 2), (0x9005, 2), (0x9c01, 2),  # non-RV32 shifts/ALU
            (0x2000, 2), (0x6002, 2),  # floating point
            (0x02004033, 4), (0x02006033, 4), (0xc0002ff3, 4),  # DIV, REM, RDCYCLE
            (0x00003003, 4), (0x00003023, 4), (0x00002063, 4),  # bad funct3
            (0x00001067, 4), (0x02001013, 4), (0x40001033, 4),  # JALR, shift, ALU
            (0x0000100f, 4), (0x0000000b, 4),  # FENCE.I, custom
        ):
            with self.subTest(word=hex(word)):
                image = word.to_bytes(size, "little") + struct.pack("<H", 0x0a05)
                unchecked, access = scan_register_access(image, len(image))
                self.assertIn("register access unchecked", unchecked)
                self.assertIn(f"0x{size:04x}: 0x0a05 instruction reads write-only", access)

    def test_final_link_warnings_are_optional_and_exclude_data(self):
        # C.NOP, then a read of x20. Alignment and a copy of the read follow.
        code = struct.pack("<HI", 1, 0xa0393)
        image = code + b"\0\0" + code
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "image.bin"
            for enabled in (False, True):
                path.write_bytes(image + struct.pack("<I", len(code)))
                output = io.StringIO()
                with redirect_stderr(output):
                    self.assertEqual(check_linked_binary(path, warn_register_access=enabled), len(code))
                self.assertEqual(path.read_bytes(), image)
                self.assertEqual(output.getvalue().splitlines(), [
                    "warning: 0x0002: 0x000a0393 instruction reads write-only BIO register x20 (Quantum)"
                ] if enabled else [])


if __name__ == "__main__":
    unittest.main()
