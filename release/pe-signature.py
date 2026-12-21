#!/usr/bin/env python3
"""Fails unless each Windows executable named has an Authenticode
signature (a non-empty certificate table in its PE header)."""

import struct
import sys


def signed(path):
    with open(path, "rb") as f:
        data = f.read()
    if data[:2] != b"MZ":
        return False
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    if data[pe : pe + 4] != b"PE\0\0":
        return False
    opt = pe + 24
    magic = struct.unpack_from("<H", data, opt)[0]
    # The data directories start at 96 (PE32) or 112 (PE32+) in the
    # optional header; the certificate table is the fifth.
    dirs = opt + (112 if magic == 0x20B else 96)
    offset, size = struct.unpack_from("<II", data, dirs + 4 * 8)
    return size > 0 and offset + size <= len(data)


bad = [p for p in sys.argv[1:] if not signed(p)]
for p in sys.argv[1:]:
    print(f"{p}: {'not signed' if p in bad else 'signed'}")
sys.exit(1 if bad else 0)
