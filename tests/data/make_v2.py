"""Writes the BitTorrent v2 and hybrid fixtures used by tests/v2.rs, from BEP 52 and Python's own hashlib,
so that the tests check the client against something other than itself. Run from the repository root:
    python tests/data/make_v2.py
"""
import hashlib

LEAF = 16384
PIECE = 32768
FILES = [("a.bin", 200_000), ("b/c.bin", 5), ("d.bin", PIECE), ("e.bin", 0), ("f.bin", 40_000)]


def content(index, length):
    return bytes(((i * 31) ^ (i >> 8) ^ (index * 101)) & 0xFF for i in range(length))


def bencode(v):
    if isinstance(v, int):
        return b"i%de" % v
    if isinstance(v, bytes):
        return b"%d:%s" % (len(v), v)
    if isinstance(v, str):
        return bencode(v.encode())
    if isinstance(v, list):
        return b"l" + b"".join(map(bencode, v)) + b"e"
    items = sorted((k.encode() if isinstance(k, str) else k, x) for k, x in v.items())
    return b"d" + b"".join(bencode(k) + bencode(x) for k, x in items) + b"e"


def sha(b):
    return hashlib.sha256(b).digest()


def merkle(layer, width, pad):
    while width > 1:
        if len(layer) % 2:
            layer = layer + [pad]
        layer = [sha(layer[i] + layer[i + 1]) for i in range(0, len(layer), 2)]
        pad = sha(pad + pad)
        width //= 2
    return layer[0]


def next_pow2(n):
    return 1 << (n - 1).bit_length()


def v2_parts():
    tree, layers = {}, {}
    for index, (path, length) in enumerate(FILES):
        leaf = {"length": length}
        if length:
            data = content(index, length)
            blocks = [sha(data[i : i + LEAF]) for i in range(0, length, LEAF)]
            if length <= PIECE:
                root = merkle(blocks, next_pow2(len(blocks)), bytes(32))
            else:
                per = PIECE // LEAF
                pieces = [merkle(blocks[i : i + per], per, bytes(32)) for i in range(0, len(blocks), per)]
                pad = merkle([bytes(32)], per, bytes(32))
                root = merkle(pieces, next_pow2(len(pieces)), pad)
                layers[root] = b"".join(pieces)
            leaf["pieces root"] = root
        node = tree
        for part in path.split("/"):
            node = node.setdefault(part, {})
        node[""] = leaf
    return tree, layers


def hybrid_v1():
    """The v1 view of the same files: tree order, with padding files up to each piece boundary."""
    files, data = [], b""
    order = sorted(enumerate(FILES), key=lambda f: f[1][0].split("/"))
    for n, (index, (path, length)) in enumerate(order):
        files.append({"length": length, "path": path.split("/")})
        data += content(index, length)
        pad = -len(data) % PIECE
        if pad and any(f[1][1] for f in order[n + 1 :]):
            files.append({"attr": "p", "length": pad, "path": [".pad", str(pad)]})
            data += bytes(pad)
    hashes = b"".join(hashlib.sha1(data[i : i + PIECE]).digest() for i in range(0, len(data), PIECE))
    return files, hashes


def write(name, info, layers):
    torrent = {"info": info}
    if layers:
        torrent["piece layers"] = layers
    with open("tests/data/" + name, "wb") as f:
        f.write(bencode(torrent))
    print(name, "v2", sha(bencode(info)).hex(), "v1", hashlib.sha1(bencode(info)).hexdigest())


tree, layers = v2_parts()
v2 = {"file tree": tree, "meta version": 2, "name": "v2", "piece length": PIECE}
write("v2.torrent", v2, layers)
files, hashes = hybrid_v1()
write("hybrid.torrent", dict(v2, files=files, pieces=hashes), layers)
