#!/usr/bin/env python3
"""Generate the PDF fixtures for melt-inference's PDF text tests (tests/pdf_text.rs).

Standard library only. Every fixture is written by hand from the PDF 1.4 structure, so its bytes are reproducible
and contain no third-party content. Run from anywhere:

    python3 -I melt/crates/melt-inference/tests/fixtures/pdf/generate.py

It rewrites the four files next to it:

    text.pdf        two pages of Helvetica text; the tests ground quotes from it
    encrypted.pdf   one page of text under the standard security handler (RC4 40-bit, revision 2), with an empty
                    user password, so a reader can open it without asking; Melt refuses it all the same
    image-only.pdf  one page that draws a 2x2 grey image and carries no text
    malformed.pdf   a PDF header followed by bytes that are not a PDF body
"""

import hashlib
import os
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))

PAGE_ONE = [
    "Evaluation of the supplier contract.",
    "The supplier shall deliver the goods within 30 days of the order.",
    "Late delivery incurs a penalty of 2 percent per week.",
]
PAGE_TWO = [
    "Either party may terminate the agreement with 60 days written notice.",
]


def escape(s):
    return s.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")


def text_content(lines):
    ops = ["BT", "/F1 12 Tf", "14 TL", "72 720 Td"]
    for line in lines:
        ops.append(f"({escape(line)}) Tj T*")
    ops.append("ET")
    return ("\n".join(ops) + "\n").encode("latin-1")


def build(objects, trailer_extra=b""):
    """objects: list of bytes bodies, object n is objects[n-1]. Returns the whole file."""
    out = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
    offsets = []
    for i, body in enumerate(objects, start=1):
        offsets.append(len(out))
        out += f"{i} 0 obj\n".encode() + body + b"\nendobj\n"
    xref = len(out)
    out += f"xref\n0 {len(objects) + 1}\n".encode()
    out += b"0000000000 65535 f \n"
    for off in offsets:
        out += f"{off:010d} 00000 n \n".encode()
    out += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R ".encode() + trailer_extra + b">>\n"
    out += f"startxref\n{xref}\n%%EOF\n".encode()
    return bytes(out)


def stream(data, extra=b""):
    return b"<< /Length " + str(len(data)).encode() + extra + b" >>\nstream\n" + data + b"\nendstream"


def text_pdf():
    font = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
    c1 = zlib.compress(text_content(PAGE_ONE))
    c2 = zlib.compress(text_content(PAGE_TWO))
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >>",
        font,
        stream(c1, b" /Filter /FlateDecode"),
        stream(c2, b" /Filter /FlateDecode"),
    ]
    return build(objects)


def image_only_pdf():
    pixels = bytes([0x40, 0x80, 0xC0, 0xFF])
    draw = b"q 144 0 0 144 72 576 cm /Im1 Do Q\n"
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Im1 4 0 R >> >> /Contents 5 0 R >>",
        stream(pixels, b" /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8"),
        stream(draw),
    ]
    return build(objects)


# The standard security handler, revision 2 (PDF 1.4 reference, section 3.5, algorithms 3.1 to 3.4).
PAD = bytes.fromhex("28BF4E5E4E758A4164004E56FFFA01082E2E00B6D0683E802F0CA9FE6453697A")


def rc4(key, data):
    s = list(range(256))
    j = 0
    for i in range(256):
        j = (j + s[i] + key[i % len(key)]) % 256
        s[i], s[j] = s[j], s[i]
    i = j = 0
    out = bytearray()
    for b in data:
        i = (i + 1) % 256
        j = (j + s[i]) % 256
        s[i], s[j] = s[j], s[i]
        out.append(b ^ s[(s[i] + s[j]) % 256])
    return bytes(out)


def encrypted_pdf():
    file_id = hashlib.md5(b"melt-inference encrypted fixture").digest()
    permissions = -4  # every permission bit set
    owner_key = hashlib.md5(PAD).digest()[:5]  # owner password empty, so it pads to PAD too
    o_value = rc4(owner_key, PAD)
    key = hashlib.md5(PAD + o_value + (permissions & 0xFFFFFFFF).to_bytes(4, "little") + file_id).digest()[:5]
    u_value = rc4(key, PAD)

    def obj_key(num):
        return hashlib.md5(key + num.to_bytes(3, "little") + (0).to_bytes(2, "little")).digest()[:10]

    content = rc4(obj_key(5), text_content(["This page is encrypted."]))
    font = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
    encrypt = (
        b"<< /Filter /Standard /V 1 /R 2 /O <" + o_value.hex().encode() + b"> /U <"
        + u_value.hex().encode() + b"> /P " + str(permissions).encode() + b" >>"
    )
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
        font,
        stream(content),
        encrypt,
    ]
    fid = file_id.hex().encode()
    return build(objects, b"/Encrypt 6 0 R /ID [<" + fid + b"> <" + fid + b">] ")


def malformed_pdf():
    return b"%PDF-1.4\nthis is not a PDF body: no objects, no xref, no trailer\n%%EOF\n"


def main():
    for name, data in [
        ("text.pdf", text_pdf()),
        ("encrypted.pdf", encrypted_pdf()),
        ("image-only.pdf", image_only_pdf()),
        ("malformed.pdf", malformed_pdf()),
    ]:
        with open(os.path.join(HERE, name), "wb") as f:
            f.write(data)
        print(f"{name}: {len(data)} bytes")


if __name__ == "__main__":
    main()
