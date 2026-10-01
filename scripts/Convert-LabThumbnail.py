"""Convert a preserved Hyper-V lab thumbnail for diagnostic viewing only."""
import argparse
from pathlib import Path
import struct
import zlib

p = argparse.ArgumentParser()
p.add_argument("source", type=Path)
p.add_argument("destination", type=Path)
p.add_argument("--width", type=int, default=1024)
p.add_argument("--height", type=int, default=768)
p.add_argument("--offset", type=int, default=0)
a = p.parse_args()
b = a.source.read_bytes()
if len(b) != a.width * a.height * 2 + a.offset:
    raise ValueError("Unexpected thumbnail size")
pixels = memoryview(b)[a.offset:]
scanlines = bytearray()
for y in range(a.height):
    scanlines.append(0)
    for x in range(a.width):
        i = (y * a.width + x) * 2
        v = pixels[i] | (pixels[i + 1] << 8)
        scanlines.extend(((v >> 11) * 255 // 31, ((v >> 5) & 63) * 255 // 63, (v & 31) * 255 // 31))

def chunk(kind, payload):
    return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", zlib.crc32(kind + payload))

png = b"\x89PNG\r\n\x1a\n"
png += chunk(b"IHDR", struct.pack(">IIBBBBB", a.width, a.height, 8, 2, 0, 0, 0))
png += chunk(b"IDAT", zlib.compress(scanlines))
png += chunk(b"IEND", b"")
with a.destination.open("xb") as f:
    f.write(png)
print(a.destination.resolve())
