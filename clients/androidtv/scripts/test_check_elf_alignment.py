import io
import struct
import unittest
from zipfile import ZipFile

from check_elf_alignment import check_archive, check_elf


def elf(machine=183, align=16384, addr=16384):
    header = bytearray(64)
    header[:7] = b'\x7fELF\x02\x01\x01'
    struct.pack_into('<HH', header, 16, 3, machine)
    struct.pack_into('<Q', header, 32, 64)
    struct.pack_into('<HH', header, 54, 56, 1)
    return header + struct.pack('<II6Q', 1, 0, 0, addr, 0, 0, 0, align)


class AlignmentTests(unittest.TestCase):
    def test_program_header_checks(self):
        check_elf(elf(), 183)
        for data in (elf(align=4096), elf(addr=4096), elf(machine=62), elf()[:-1]):
            with self.subTest(data=data), self.assertRaises(ValueError):
                check_elf(data, 183)

    def test_apk_and_bundle_require_both_64_bit_abis(self):
        for prefix in ('', 'base/'):
            archive = io.BytesIO()
            with ZipFile(archive, 'w') as writer:
                writer.writestr(prefix + 'lib/arm64-v8a/libone.so', bytes(elf()))
                writer.writestr(prefix + 'lib/armeabi-v7a/libone.so', b'outside 64-bit scope')
            with self.assertRaisesRegex(ValueError, 'missing.*x86_64'):
                check_archive(archive)
            with ZipFile(archive, 'a') as writer:
                writer.writestr(prefix + 'lib/x86_64/libone.so', bytes(elf(machine=62)))
            check_archive(archive)
