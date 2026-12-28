"""Minimal PE helpers: sections, .pdata runtime function table, byte reading."""
import struct

class PE:
    def __init__(self, path):
        self.path = path
        with open(path, 'rb') as f:
            self.data = f.read()
        d = self.data
        assert d[:2] == b'MZ'
        pe_off = struct.unpack_from('<I', d, 0x3c)[0]
        assert d[pe_off:pe_off+4] == b'PE\0\0'
        n_sec = struct.unpack_from('<H', d, pe_off+6)[0]
        opt_sz = struct.unpack_from('<H', d, pe_off+20)[0]
        opt = pe_off + 24
        magic = struct.unpack_from('<H', d, opt)[0]
        assert magic == 0x20b, hex(magic)
        self.image_base = struct.unpack_from('<Q', d, opt+24)[0]
        self.sections = []
        sec_off = opt + opt_sz
        for i in range(n_sec):
            name = d[sec_off:sec_off+8].rstrip(b'\0').decode('ascii', 'replace')
            vsz, va, rsz, raw = struct.unpack_from('<IIII', d, sec_off+8)
            self.sections.append((name, va, vsz, raw, rsz))
            sec_off += 40
        self.by_name = {s[0]: s for s in self.sections}

    def rva_to_off(self, rva):
        for name, va, vsz, raw, rsz in self.sections:
            if va <= rva < va + max(vsz, rsz):
                off = raw + (rva - va)
                if off < len(self.data):
                    return off
        return None

    def read(self, rva, n):
        off = self.rva_to_off(rva)
        if off is None: return None
        return self.data[off:off+n]

    def read_u32(self, rva):
        b = self.read(rva, 4)
        return struct.unpack('<I', b)[0] if b and len(b)==4 else None

    def read_u64(self, rva):
        b = self.read(rva, 8)
        return struct.unpack('<Q', b)[0] if b and len(b)==8 else None

    def pdata_functions(self):
        """Return sorted list of (begin_rva, end_rva) from .pdata."""
        sec = self.by_name['.pdata']
        va, vsz, raw = sec[1], sec[2], sec[3]
        out = []
        for off in range(raw, raw + vsz, 12):
            b, e, u = struct.unpack_from('<III', self.data, off)
            if b == 0 and e == 0:
                continue
            out.append((b, e))
        out.sort()
        return out

    def func_at(self, rva, funcs=None):
        """Bsearch the function containing rva."""
        if funcs is None:
            funcs = self.pdata_functions()
        lo, hi = 0, len(funcs)
        while lo < hi:
            mid = (lo + hi)//2
            if funcs[mid][0] <= rva:
                lo = mid + 1
            else:
                hi = mid
        if lo == 0: return None
        b, e = funcs[lo-1]
        if b <= rva < e:
            return (b, e)
        return None
