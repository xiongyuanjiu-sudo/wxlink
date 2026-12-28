import sys
sys.path.insert(0, r'C:\Users\demo\Projects\ds plugin\wechat-mcp\work\adapt-4257')
from pe import PE
from disutil import disasm, make_md

E8 = 0xE8

def find_callers(pe, target_rvas, funcs=None, text_va=None, text_size=None):
    """Scan .text for E8 rel32 calls into target_rvas. Returns dict target -> sorted caller function start list."""
    if funcs is None:
        funcs = pe.pdata_functions()
    starts = [b for b,_ in funcs]
    import bisect
    data = pe.data
    sec = pe.by_name['.text']
    tva, tsz, raw = sec[1], sec[2], sec[3]
    tset = set(target_rvas)
    out = {t: [] for t in target_rvas}
    for off in range(raw + 1, raw + tsz - 4):
        if data[off] != E8:
            continue
        rel = int.from_bytes(data[off+1:off+5], 'little', signed=True)
        rva = tva + (off - raw)
        tgt = rva + 5 + rel
        if tgt in tset:
            i = bisect.bisect_right(starts, rva) - 1
            if i >= 0 and funcs[i][0] <= rva < funcs[i][1]:
                out[tgt].append((rva, funcs[i][0]))
    for t in out:
        out[t].sort()
    return out
