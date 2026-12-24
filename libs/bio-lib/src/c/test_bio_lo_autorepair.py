import unittest

from clang2rustasm import (
    DataObject,
    _lo_reloc_indices,
    _lo_target,
    extract_rodata,
    format_asm_output,
    format_output,
)


MERGED = """
    .section .bss.globals,"aw",@nobits
    .p2align 3
.L_MergedGlobals:
    .zero 24
    .size .L_MergedGlobals, 24

.set first, .L_MergedGlobals
.set second, .L_MergedGlobals+8
.set third, .L_MergedGlobals+16
"""


class LoAutorepairTests(unittest.TestCase):

    def test_lo_users(self):
        lines = [(s, None) for s in (
            "lui a5, %hi(112f)",
            "lw a0, %lo(113f)(a5)",
            "addi s1, a5, %lo(112f)",
            "sw a0, %lo(113f)(a5)",
            "lw a0, 20(a5)",
            "112:",
        )] + [(None, "// comment")]
        self.assertEqual(_lo_reloc_indices(lines), [1, 2, 3])

    def test_lo_target(self):
        obj = DataObject("x", 4, [(4, 0)], ".bss")
        table = {112: obj}

        self.assertIs(_lo_target("lw a0, %lo(112f)(a5)", table), obj)
        self.assertIs(_lo_target("addi a0, a0, %lo(112b)", table), obj)
        # A code label, or no %lo() at all: nothing to move.
        self.assertIsNone(_lo_target("addi a0, a0, %lo(30b)", table))
        self.assertIsNone(_lo_target("lw a0, 20(a5)", table))
        self.assertIsNone(_lo_target(None, table))

    def test_pieces_keep_their_group(self):
        objects, _ = extract_rodata(MERGED.splitlines(True))

        self.assertEqual(
            [obj.name for obj in objects],
            [".L_MergedGlobals", "second", "third"],
        )
        self.assertEqual(
            {obj.group for obj in objects}, {".L_MergedGlobals"}
        )
        self.assertTrue(all(obj.pad == 0 for obj in objects))

    def test_pad_in_assembly(self):
        objects, _ = extract_rodata(MERGED.splitlines(True))
        label_map = {".L_MergedGlobals": 40, "second": 41, "third": 42}
        objects[0].pad = 8

        asm = format_asm_output("test", [("nop", None)], objects, label_map)

        # After the alignment, so the label stays aligned; before the label,
        # so the whole group moves.
        self.assertLess(asm.index(".p2align 3"), asm.index(".zero 8"))
        self.assertLess(asm.index(".zero 8"), asm.index("40:"))
        self.assertEqual(asm.count(".zero"), 1)

    def test_pad_in_rust(self):
        objects, _ = extract_rodata(MERGED.splitlines(True))
        label_map = {".L_MergedGlobals": 40, "second": 41, "third": 42}
        objects[0].pad = 8

        rust = format_output(
            "test", "start", "end", [("nop", None)], objects, label_map
        )

        self.assertLess(rust.index('".p2align 3"'), rust.index('".zero 8"'))
        self.assertLess(rust.index('".zero 8"'), rust.index('"40:"'))


if __name__ == "__main__":
    unittest.main()
