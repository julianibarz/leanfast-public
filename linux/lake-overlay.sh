#!/bin/bash
# Makes a sysroot overlay through which `lake build` compiles modules with leanfast: DIR/bin/lean runs
# the leanfast client; everything else (lib, include, the other programs) is the toolchain's.
#   linux/lake-overlay.sh TOOLCHAIN CLIENT DIR
# Then, for lake: LAKE_OVERRIDE_LEAN=true LEAN_SYSROOT=DIR LEAN=DIR/bin/lean lake build ...
# (with the client's LEANFAST_SOCKET or LEANFAST_CONFIG). Lake's trace keeps the toolchain's githash, so
# what stock built stays up to date and the reverse. Rollback: run lake without those variables.
set -euo pipefail
T=$(cd "$1" && pwd) C=$2 O=$3
[ -x "$T/bin/lean" ] && [ -x "$C" ] || { echo "usage: $0 TOOLCHAIN CLIENT DIR" >&2; exit 2; }
G=$("$T/bin/lean" --githash)
mkdir -p "$O/bin.new"
for d in "$T"/*; do [ "$(basename "$d")" = bin ] || ln -sfn "$d" "$O/"; done
for b in "$T"/bin/*; do [ "$(basename "$b")" = lean ] || ln -sfn "$b" "$O/bin.new/"; done
cat > "$O/bin.new/lean" <<EOS
#!/bin/sh
# lake's lean (linux/lake-overlay.sh): Lake's toolchain queries are answered here, everything else is
# the leanfast client's, with the toolchain's own LEAN_SYSROOT (the server declines any other)
case "\$1" in
  --githash) echo $G; exit 0;;
  --print-prefix) echo $O; exit 0;;
esac
LEAN_SYSROOT=$T exec $C "\$@"
EOS
chmod 755 "$O/bin.new/lean"
rm -rf "$O/bin" && mv "$O/bin.new" "$O/bin"
echo "overlay $O: lean -> $C (toolchain $T, githash $G)"
