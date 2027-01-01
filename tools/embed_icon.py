# -*- coding: utf-8 -*-
"""给 rust-lld 产出的 exe 追加 .rsrc 资源段，嵌入 RT_ICON / RT_GROUP_ICON。

用法: python embed_icon.py <exe> <ico>
纯 Python 实现（不依赖 rc.exe / windres）。重复运行会原地替换已有 .rsrc。
"""
import struct
import sys


def _build(ico_path, rva):
    data = open(ico_path, "rb").read()
    reserved, typ, count = struct.unpack_from("<HHH", data, 0)
    assert reserved == 0 and typ == 1, "不是 ICO 文件"
    icons = []
    entries = []
    for i in range(count):
        off = 6 + 16 * i
        w, h, cc, r, planes, bpp, size, img_off = struct.unpack_from("<BBBBHHII", data, off)
        icons.append(data[img_off:img_off + size])
        entries.append((w, h, cc, r, planes, bpp, size, i + 1))
    grp = struct.pack("<HHH", 0, 1, count)
    for (w, h, cc, r, planes, bpp, size, nid) in entries:
        grp += struct.pack("<BBBBHHIH", w, h, cc, r, planes, bpp, size, nid)
    buf = bytearray()

    def emit_dir(ents):
        while len(buf) % 4:
            buf.append(0)
        pos = len(buf)
        ents = sorted(ents, key=lambda x: x[0])
        buf.extend(b"\0" * (16 + 8 * len(ents)))
        struct.pack_into("<IIHHHH", buf, pos, 0, 0, 0, 0, 0, len(ents))
        for i, (eid, child) in enumerate(ents):
            if isinstance(child, list):
                co = emit_dir(child)
                ent = 0x80000000 | co
            else:
                while len(buf) % 4:
                    buf.append(0)
                doff = len(buf)
                buf.extend(b"\0" * 16)
                while len(buf) % 4:
                    buf.append(0)
                payoff = len(buf)
                buf.extend(child)
                struct.pack_into("<IIII", buf, doff, rva + payoff, len(child), 0, 0)
                ent = doff
            struct.pack_into("<II", buf, pos + 16 + 8 * i, eid, ent)
        return pos

    icon_dir = [(idx + 1, [(0x0409, img)]) for idx, img in enumerate(icons)]
    group_dir = [(1, [(0x0409, grp)])]
    emit_dir([(3, icon_dir), (14, group_dir)])
    return bytes(buf), len(icons)


def patch_pe(exe_path, ico_path):
    b = bytearray(open(exe_path, "rb").read())
    pe = struct.unpack_from("<I", b, 0x3c)[0]
    assert b[pe:pe + 4] == b"PE\0\0"
    nsec = struct.unpack_from("<H", b, pe + 6)[0]
    optsz = struct.unpack_from("<H", b, pe + 20)[0]
    opt = pe + 24
    assert struct.unpack_from("<H", b, opt)[0] == 0x20b, "只支持 PE32+"
    sec_align, file_align = struct.unpack_from("<II", b, opt + 32)
    size_img, size_hdr = struct.unpack_from("<II", b, opt + 56)
    sec_off = opt + optsz
    rsrc_idx = None
    va_max = 0
    for i in range(nsec):
        o = sec_off + 40 * i
        name = bytes(b[o:o + 8]).rstrip(b"\0")
        vs, va, rs, rp = struct.unpack_from("<IIII", b, o + 8)
        va_max = max(va_max, va + vs)
        if name == b".rsrc":
            rsrc_idx = i

    if rsrc_idx is None:
        new_rva = (va_max + sec_align - 1) // sec_align * sec_align
        blob, n_icons = _build(ico_path, new_rva)
        vsize = len(blob)
        rsize = (vsize + file_align - 1) // file_align * file_align
        assert sec_off + 40 * (nsec + 1) <= size_hdr, "PE 头空间不够放新节表"
        hdr = sec_off + 40 * nsec
        rawptr = (len(b) + file_align - 1) // file_align * file_align
        while len(b) < rawptr:
            b.append(0)
        b[hdr:hdr + 8] = b".rsrc\0\0\0"
        struct.pack_into("<IIII", b, hdr + 8, vsize, new_rva, rsize, rawptr)
        struct.pack_into("<IIHHI", b, hdr + 24, 0, 0, 0, 0, 0x40000040)
        struct.pack_into("<H", b, pe + 6, nsec + 1)
        b.extend(blob)
        b.extend(b"\0" * (rsize - len(blob)))
    else:
        o = sec_off + 40 * rsrc_idx
        vs_, va_, rs_, rp_ = struct.unpack_from("<IIII", b, o + 8)
        new_rva = va_
        blob, n_icons = _build(ico_path, va_)
        vsize = len(blob)
        if len(blob) > rs_:
            raise SystemExit("旧 .rsrc 空间不够，需要重新链接后再嵌入")
        b[rp_:rp_ + len(blob)] = blob
        for k in range(rp_ + len(blob), rp_ + rs_):
            b[k] = 0
        struct.pack_into("<I", b, o + 8, vsize)

    end_va = max(va_max, new_rva + vsize)
    new_size_img = (end_va + sec_align - 1) // sec_align * sec_align
    struct.pack_into("<I", b, opt + 56, new_size_img)
    struct.pack_into("<II", b, opt + 112 + 2 * 8, new_rva, vsize)
    open(exe_path, "wb").write(bytes(b))
    print("embedded %d icons into %s: rva=0x%x vsize=%d size_img=0x%x" % (n_icons, exe_path, new_rva, vsize, new_size_img))


if __name__ == "__main__":
    patch_pe(sys.argv[1], sys.argv[2])
