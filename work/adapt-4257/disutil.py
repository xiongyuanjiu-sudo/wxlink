from capstone import Cs, CS_ARCH_X86, CS_MODE_64

def make_md():
    md = Cs(CS_ARCH_X86, CS_MODE_64)
    md.detail = True
    return md

def disasm(pe, rva, n, md=None):
    if md is None:
        md = make_md()
    code = pe.read(rva, n)
    return list(md.disasm(code, pe.image_base + rva))

X86_OP_MEM = 3
X86_REG_RIP = 41

def rip_target(ins, image_base=0x180000000):
    """If instruction has a RIP-relative memory operand, return its RVA."""
    for op in ins.operands:
        if op.type == X86_OP_MEM and op.mem.base == X86_REG_RIP:
            t = ins.address + ins.size + op.mem.disp
            return t - image_base
    return None
