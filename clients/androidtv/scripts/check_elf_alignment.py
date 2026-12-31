"""Check 16 KiB LOAD alignment of the app's 64-bit Android libraries."""

import re
import struct
import sys
from zipfile import ZipFile

PAGE = 16 * 1024
LIBRARY = re.compile(r'(?:base/)?lib/(arm64-v8a|x86_64)/[^/]+\.so')
MACHINES = {'arm64-v8a': 183, 'x86_64': 62}


def check_elf(data, machine):
    if len(data) < 64 or data[:7] != b'\x7fELF\x02\x01\x01':
        raise ValueError('expected a little-endian ELF64 library')
    if struct.unpack_from('<HH', data, 16) != (3, machine):
        raise ValueError('unexpected ELF type or machine')
    offset, = struct.unpack_from('<Q', data, 32)
    size, count = struct.unpack_from('<HH', data, 54)
    if offset < 64 or size != 56 or not count or offset + size * count > len(data):
        raise ValueError('invalid program header table')
    loads = 0
    for i in range(count):
        kind, _, file_offset, addr, _, _, _, align = struct.unpack_from('<II6Q', data, offset + size * i)
        if kind == 1:
            loads += 1
            if align < PAGE or align & (align - 1) or (addr - file_offset) % align:
                raise ValueError(f'LOAD {i}: incompatible offset, address or alignment ({align:#x})')
    if not loads:
        raise ValueError('no LOAD segments')


def check_archive(path):
    seen = set()
    with ZipFile(path) as archive:
        for entry in archive.infolist():
            match = LIBRARY.fullmatch(entry.filename)
            if match is None:
                continue
            abi = match[1]
            try:
                check_elf(archive.read(entry), MACHINES[abi])
            except ValueError as exc:
                raise ValueError(f'{entry.filename}: {exc}') from exc
            seen.add(abi)
    if seen != MACHINES.keys():
        raise ValueError(f'missing expected 64-bit ABIs: {sorted(MACHINES.keys() - seen)}')


if __name__ == '__main__':
    for path in sys.argv[1:] or sys.exit('usage: check_elf_alignment.py APK_OR_AAB [...]'):
        try:
            check_archive(path)
        except ValueError as exc:
            sys.exit(f'{path}: {exc}')
        print(f'{path}: 64-bit ELF LOAD segments support 16 KiB alignment')
