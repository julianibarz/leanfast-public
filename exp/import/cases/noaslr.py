import ctypes, os, sys
ctypes.CDLL(None).personality(0x0040000)  # ADDR_NO_RANDOMIZE
os.execv(sys.argv[1], sys.argv[1:])
