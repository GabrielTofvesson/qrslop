"""
Frame layout (big-endian):
  Header frame (frame id 0), always sent first:
      MAGIC(4) | name_len(2) | name | file_size(8) | n_frames(4) | crc32(data)(4)
      where MAGIC = b"QRXD\x01", name is the original file name (utf-8).
  Data frame i (i >= 1):
      chunk_id(4) | data[(i-1)*CHUNK_SIZE : i*CHUNK_SIZE]
"""

from __future__ import annotations

import base64
import struct
import zlib

MAGIC = b"QRXD\x01"
CHUNK_SIZE = 504
HEADER_LEN = len(MAGIC) + 2 + 8 + 4 + 4  # magic + name_len + size + n_frames + crc


def _pack_header(name: str, file_size: int, n_frames: int, crc: int) -> bytes:
    name_b = name.encode("utf-8")[:65535]
    return (MAGIC + struct.pack(">H", len(name_b)) + name_b
            + struct.pack(">QII", file_size, n_frames, crc & 0xFFFFFFFF))


def parse_header(frame: bytes):
    if not frame.startswith(MAGIC):
        raise ValueError("bad magic")
    off = len(MAGIC)
    (name_len,) = struct.unpack(">H", frame[off:off + 2])
    name = frame[off + 2:off + 2 + name_len].decode("utf-8")
    file_size, n_frames, crc = struct.unpack(
        ">QII", frame[off + 2 + name_len:off + 2 + name_len + 16])
    return name, file_size, n_frames, crc


def split_file(data: bytes, name: str):
    crc = zlib.crc32(data) & 0xFFFFFFFF
    chunks = [data[i:i + CHUNK_SIZE] for i in range(0, len(data), CHUNK_SIZE)]
    header = _pack_header(name, len(data), len(chunks), crc)
    return header, chunks


def frames_for_file(data: bytes, name: str):
    header, chunks = split_file(data, name)
    yield 0, header
    for i, ch in enumerate(chunks, start=1):
        yield i, struct.pack(">I", i) + ch


def qr_strings_for_file(data: bytes, name: str):
    return [base64.b64encode(f).decode("ascii") for _, f in frames_for_file(data, name)]
