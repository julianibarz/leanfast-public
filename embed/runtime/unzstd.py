import ctypes, sys
z = ctypes.CDLL("libzstd.so.1")
class Buf(ctypes.Structure):
    _fields_ = [("p", ctypes.c_void_p), ("size", ctypes.c_size_t), ("pos", ctypes.c_size_t)]
z.ZSTD_createDStream.restype = ctypes.c_void_p
z.ZSTD_decompressStream.restype = ctypes.c_size_t
z.ZSTD_decompressStream.argtypes = [ctypes.c_void_p, ctypes.POINTER(Buf), ctypes.POINTER(Buf)]
z.ZSTD_isError.argtypes = [ctypes.c_size_t]
z.ZSTD_DStreamOutSize.restype = ctypes.c_size_t
z.ZSTD_DCtx_setParameter.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int]
ds = z.ZSTD_createDStream()
z.ZSTD_DCtx_setParameter(ds, 100, 31)  # ZSTD_d_windowLogMax
osz = z.ZSTD_DStreamOutSize()
obuf = ctypes.create_string_buffer(osz)
with open(sys.argv[1], "rb") as f, open(sys.argv[2], "wb") as g:
    while True:
        chunk = f.read(1 << 20)
        if not chunk: break
        ib = ctypes.create_string_buffer(chunk, len(chunk))
        inp = Buf(ctypes.cast(ib, ctypes.c_void_p), len(chunk), 0)
        while inp.pos < inp.size:
            out = Buf(ctypes.cast(obuf, ctypes.c_void_p), osz, 0)
            r = z.ZSTD_decompressStream(ds, ctypes.byref(out), ctypes.byref(inp))
            if z.ZSTD_isError(r): sys.exit("zstd error")
            g.write(obuf.raw[:out.pos])
        # flush remaining output
    while True:
        inp = Buf(None, 0, 0); out = Buf(ctypes.cast(obuf, ctypes.c_void_p), osz, 0)
        r = z.ZSTD_decompressStream(ds, ctypes.byref(out), ctypes.byref(inp))
        g.write(obuf.raw[:out.pos])
        if out.pos == 0: break
