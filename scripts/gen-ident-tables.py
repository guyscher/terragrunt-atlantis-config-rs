#!/usr/bin/env python3
"""Builds the identifier tables of src/hclident.rs from Unicode 9.0's
DerivedCoreProperties.txt, and (with --check <unicode_derived.rl>) checks
that expanding them the way hclsyntax's generator does gives the byte
patterns of hclsyntax's own scanner.

    gen_ident.py <DerivedCoreProperties.txt> [--check unicode_derived.rl] [--rust out.rs]
"""
import re
import sys


def line_ranges(path, prop):
    out = []
    for line in open(path, encoding="utf-8"):
        if line.startswith("#") or f"; {prop} #" not in line:
            continue
        rng = line.split(";")[0].strip()
        if ".." in rng:
            a, b = rng.split("..")
        else:
            a = b = rng
        out.append((int(a, 16), int(b, 16)))
    return out


def to_hex(n):
    r = "%X" % n
    return r if len(r) % 2 == 0 else "0" + r


def enc(n):
    if n <= 0x7F:
        r = n
    elif n <= 0x7FF:
        r = (0xC0 | (n >> 6)) << 8 | (0x80 | (n & 0x3F))
    elif n <= 0xFFFF:
        r = (0xE0 | (n >> 12)) << 16 | (0x80 | (n >> 6) & 0x3F) << 8 | (0x80 | n & 0x3F)
    else:
        r = (0xF0 | (n >> 18)) << 24 | (0x80 | (n >> 12) & 0x3F) << 16 | (0x80 | (n >> 6) & 0x3F) << 8 | (0x80 | n & 0x3F)
    return to_hex(r)


def utf8_ranges(a, b):
    out = []
    for mx in (0x7F, 0x7FF, 0xFFFF, 0x10FFFF):
        if a <= mx:
            if b <= mx:
                out.append((a, b))
                return out
            out.append((a, mx))
            a = mx + 1
    return out


def build(start, stop):
    size = len(start) // 2
    left = size - 1
    if size < 1:
        return [[]]
    a, b = start[:2], stop[:2]
    if a == b:
        return [[(a, a)] + rest for rest in build(start[2:], stop[2:])]
    if left == 0:
        return [[(a, b)]]
    ret = list(build(start, a + "FF" * left))
    if int(a, 16) + 1 != int(b, 16):
        mx = "FF" if b == "FF" else to_hex(int(b, 16) - 1)
        ret.append([(to_hex(int(a, 16) + 1), mx)] + [("00", "FF")] * left)
    if b != "FF":
        ret += build(b + "00" * left, stop)
    return ret


def patterns(ranges):
    out = []
    for a, b in ranges:
        for x, y in utf8_ranges(a, b):
            out += build(enc(x), enc(y))
    return [tuple((int(lo, 16), int(hi, 16)) for lo, hi in p) for p in out]


def rl_patterns(path, prop):
    out, inside = [], False
    for line in open(path, encoding="utf-8"):
        if re.match(rf"\s*{prop} = ", line):
            inside = True
            continue
        if inside:
            if line.strip().startswith(";"):
                break
            body = line.split("#")[0].replace("|", " ")
            seq = re.findall(r"0x([0-9A-F]{2})(?:\.\.0x([0-9A-F]{2}))?", body)
            if seq:
                out.append(tuple((int(lo, 16), int(hi or lo, 16)) for lo, hi in seq))
    return out


def main():
    ucd = sys.argv[1]
    tables = {p: line_ranges(ucd, p) for p in ("ID_Start", "ID_Continue")}
    if "--check" in sys.argv:
        rl = sys.argv[sys.argv.index("--check") + 1]
        for prop, ranges in tables.items():
            mine, theirs = patterns(ranges), rl_patterns(rl, prop)
            print(prop, len(ranges), "ranges,", len(mine), "patterns; hclsyntax has", len(theirs),
                  "-> identical" if mine == theirs else "-> DIFFERENT")
    if "--rust" in sys.argv:
        out = sys.argv[sys.argv.index("--rust") + 1]
        with open(out, "w") as f:
            for prop, ranges in tables.items():
                f.write(f"#[rustfmt::skip]\nconst {prop.upper()}: &[(u32, u32)] = &[\n")
                line = "   "
                for a, b in ranges:
                    item = f" (0x{a:X}, 0x{b:X}),"
                    if len(line) + len(item) > 98:
                        f.write(line + "\n")
                        line = "   "
                    line += item
                f.write(line + "\n];\n\n")


main()
