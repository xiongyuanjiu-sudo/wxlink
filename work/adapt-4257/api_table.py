import sys, struct
sys.path.insert(0, r'C:\Users\demo\Projects\ds plugin\wechat-mcp\work\adapt-4257')
from pe import PE

def find_api_table(new, old, old_table_rva, nslots=241, pro_len=24):
    of = old.pdata_functions()
    starts = set(b for b,_ in of)
    slots = [old.read_u64(old_table_rva + i*8) for i in range(nslots)]
    nt = new.by_name['.text']
    ntva, ntsz, nraw = nt[1], nt[2], nt[3]
    ntext = new.data[nraw:nraw+ntsz]
    # for each old slot that is a func start, take prologue bytes and search new text
    newaddrs = {}
    for i, p in enumerate(slots):
        if not p: continue
        rva = p - old.image_base
        if rva not in starts: continue
        f = old.func_at(rva, of)
        if not f: continue
        ln = min(pro_len, f[1]-f[0])
        if ln < 12: continue
        sig = old.read(rva, ln)
        # count occurrences in new text (allow immediate/RIP-rel differences? no — plain bytes first)
        cnt = ntext.count(sig)
        if cnt == 1:
            pos = ntext.find(sig)
            newaddrs[i] = ntva + pos
    print('unique prologue hits:', len(newaddrs))
    return newaddrs

def locate_table(new, newaddrs, nslots=241):
    # find a run of 241 qwords in .rdata where pointers = image_base + newaddr for >= 90% of matched slots
    rd = new.by_name['.rdata']
    rva, vsz, raw = rd[1], rd[2], rd[3]
    data = new.data
    # candidate: scan for the first matched slot's pointer then verify neighborhood
    best = None
    # build target values
    targets = {i: new.image_base + a for i, a in newaddrs.items()}
    # Use the most distinctive slot to seed
    seed_i = next(iter(targets))
    seed_val = targets[seed_i]
    seed_bytes = struct.pack('<Q', seed_val)
    pos = raw
    cands = []
    while True:
        pos = data.find(seed_bytes, pos, raw + vsz)
        if pos < 0: break
        base = pos - seed_i * 8
        if base < raw: pos += 1; continue
        hits = 0
        for i, v in targets.items():
            off = base + i*8
            if off + 8 <= len(data) and struct.unpack_from('<Q', data, off)[0] == v:
                hits += 1
        if hits >= len(targets) * 0.9:
            cands.append((rva + (base - raw), hits))
        pos += 1
    return cands, len(targets)
