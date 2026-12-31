import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class RegisterAliasTests(unittest.TestCase):
    def check(self, *instructions, autopatch=False):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'sample.rs'
            source = 'bio_code!(example, START, END,\n'
            source += ''.join(f'    "{insn}",\n' for insn in instructions) + ');\n'
            path.write_text(source)
            cmd = [sys.executable, str(Path(__file__).with_name('erratum_check.py')), str(path)]
            if autopatch:
                cmd.append('--autopatch')
            result = subprocess.run(cmd, capture_output=True, text=True)
            return result.returncode, result.stdout, path.read_text() != source

    def test_register_and_memory_operands(self):
        rc, output, _ = self.check('mv t3, a6', '2: lw s11, 0(a7)')
        self.assertEqual(rc, 1)
        for name, reg in [('t3', 'x28'), ('a6', 'x16'), ('s11', 'x27'), ('a7', 'x17')]:
            self.assertIn(f'{name} aliases BIO hardware register {reg}', output)

    def test_explicit_registers_scratch_and_comments(self):
        rc, _, _ = self.check('mv x16, x31', 'add t0, a0, s0', '// t3',
                              'mv a0, t0 // s2', 'nop # a7')
        self.assertEqual(rc, 0)

    def test_alias_alone_is_not_a_patch(self):
        rc, output, changed = self.check('mv t6, a0', autopatch=True)
        self.assertEqual(rc, 0)
        self.assertIn('WARNING', output)
        self.assertFalse(changed)

    def test_alias_does_not_hide_encoding_errata(self):
        rc, output, _ = self.check('lui t3, 0x80', 'addi a0, s2, 20')
        self.assertEqual(rc, 1)
        self.assertIn('B1:', output)
        self.assertIn('B2:', output)
        self.assertEqual(output.count('WARNING'), 2)
