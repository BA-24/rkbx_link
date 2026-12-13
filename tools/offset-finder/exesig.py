"""Find rkbx_link's static base addresses in a new rekordbox.exe from the code
that uses them, without running Rekordbox.

Every offset chain starts at a static address in rekordbox.exe (e.g. 05EDD060).
The program reads it with RIP-relative instructions such as
`mov rax, [rip+disp32]`. Between releases the code around those instructions
mostly stays the same, but the addresses move. A signature is that code with
every address-dependent byte (RIP-relative displacements, relative call/jmp
targets) masked out. Searching the new exe for it gives the instruction's new
location, and its displacement then gives the new static address.

Needs numpy and capstone (python -m pip install --target tools/pylib numpy capstone).
"""
import os
import re
import struct
import sys
from collections import Counter

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "pylib"))
import numpy as np  # noqa: E402

import capstone
from capstone import x86_const

ADDR_BYTES = 4
# instructions kept (before, after) the referencing one; longer windows are
# tried when a short one isn't unique
WINDOWS = ((6, 8), (12, 16), (24, 32))
MIN_FIXED = 16  # signatures with fewer unmasked bytes are too vague to use
MAX_REFS = 40   # signatures tried per base address


class Exe:
    def __init__(self, path):
        self.path = path
        data = open(path, "rb").read()
        pe = struct.unpack_from("<I", data, 0x3C)[0]
        nsec = struct.unpack_from("<H", data, pe + 6)[0]
        opt = struct.unpack_from("<H", data, pe + 20)[0]
        for i in range(nsec):
            o = pe + 24 + opt + 40 * i
            if data[o:o + 8].rstrip(b"\0") == b".text":
                vsize, va, rsize, raw = struct.unpack_from("<IIII", data, o + 8)
                self.text = data[raw:raw + min(vsize, rsize)]
                self.text_va = va
                break
        else:
            raise ValueError(f"{path}: no .text section")
        self.md = capstone.Cs(capstone.CS_ARCH_X86, capstone.CS_MODE_64)
        self.md.detail = True

    def insn_at(self, off):
        for i in self.md.disasm(self.text[off:off + 16], self.text_va + off, 1):
            return i
        return None

    def code_refs(self, target):
        """Text offsets of instructions whose RIP-relative operand is target."""
        t = np.frombuffer(self.text, dtype=np.uint8)
        n = len(t) - 3
        d = (t[:n].astype(np.int64) | t[1:n + 1].astype(np.int64) << 8
             | t[2:n + 2].astype(np.int64) << 16 | t[3:n + 3].astype(np.int64) << 24)
        d = np.where(d >= 1 << 31, d - (1 << 32), d)
        end = self.text_va + np.arange(n, dtype=np.int64) + 4
        refs = set()
        for imm in (0, 1, 2, 4):  # an immediate operand can follow the displacement
            for p in np.nonzero(d + end + imm == target)[0]:
                for back in range(1, 11):  # where the instruction starts
                    i = self.insn_at(int(p) - back)
                    if i and rip_target(i) == target and i.disp_offset == back:
                        refs.add(int(p) - back)
                        break
        return sorted(refs)

    def window(self, off, before_n, after_n):
        """Instructions around the one at off: (list, index of that one).
        Earlier instructions come from the start that decodes into off."""
        for start in range(off - 8 * before_n, off):
            insns, pos = [], start
            for i in self.md.disasm(self.text[start:off], self.text_va + start):
                insns.append(i)
                pos += i.size
            if pos == off and insns:
                before = insns[-before_n:]
                break
        else:
            before = []
        after = list(self.md.disasm(self.text[off:off + 15 * (after_n + 1)], self.text_va + off, after_n + 1))
        return before + after, len(before)


def rip_target(i):
    for op in i.operands:
        if op.type == x86_const.X86_OP_MEM and op.mem.base == x86_const.X86_REG_RIP:
            return i.address + i.size + op.mem.disp
    return None


def masked(i):
    """Instruction bytes with address-dependent bytes as None."""
    b = list(i.bytes)
    if rip_target(i) is not None:
        b[i.disp_offset:i.disp_offset + ADDR_BYTES] = [None] * ADDR_BYTES
    elif i.group(capstone.CS_GRP_BRANCH_RELATIVE) and i.imm_size == 4:
        b[i.imm_offset:i.imm_offset + 4] = [None] * 4
    return b


def make_signature(exe, off, before_n, after_n):
    """{"bytes": hex with ?? for masked, "disp": offset of the base's disp32,
    "end": immediate bytes after the disp32}"""
    insns, k = exe.window(off, before_n, after_n)
    out, disp_at = [], None
    for j, i in enumerate(insns):
        if j == k:
            disp_at = len(out) + i.disp_offset
            imm_after = i.size - i.disp_offset - 4
        out += masked(i)
    fixed = sum(x is not None for x in out)
    if fixed < MIN_FIXED:
        return None
    return {"bytes": " ".join("??" if x is None else f"{x:02X}" for x in out),
            "disp": disp_at, "end": imm_after}


def _regex(sig):
    return re.compile(b"".join(b"." if h == "??" else re.escape(bytes([int(h, 16)]))
                               for h in sig["bytes"].split()), re.DOTALL)


def find(exe, sig):
    """Static addresses this signature points at in exe (one per match)."""
    out = []
    for m in _regex(sig).finditer(exe.text):
        p = m.start() + sig["disp"]
        disp = struct.unpack_from("<i", exe.text, p)[0]
        out.append(exe.text_va + p + 4 + sig["end"] + disp)
    return out


def signatures_for(exe, target, log=print):
    """Signatures that match exactly once in exe and point back at target."""
    refs = exe.code_refs(target)
    if len(refs) > MAX_REFS:  # spread the ones we try over the whole program
        refs = [refs[i * len(refs) // MAX_REFS] for i in range(MAX_REFS)]
    sigs = []
    for off in refs:
        for w in WINDOWS:
            s = make_signature(exe, off, *w)
            if s and find(exe, s) == [target]:
                sigs.append(s)
                break
    log(f"  {target:08X}: {len(refs)} code refs used, {len(sigs)} unique signatures")
    return sigs


def locate(exe, sigs):
    """(best address, votes, total matched signatures, Counter of all) for one base."""
    c = Counter()
    for s in sigs:
        hits = find(exe, s)
        if len(hits) == 1:
            c[hits[0]] += 1
    if not c:
        return None, 0, 0, c
    addr, votes = c.most_common(1)[0]
    return addr, votes, sum(c.values()), c
