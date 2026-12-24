#!/bin/bash
# Build the JM reference MVC decoder (ldecod) for Linux (native) and Windows (mingw-w64 cross).
# Run from Windows:  wsl -d Debian -- bash /path/to/repo/vendor/build_mvc_decoder.sh
set -x
# Repo root = the parent of this script's directory (works wherever the repo is cloned).
REPO="$(cd "$(dirname "$0")/.." && pwd)"
SRC=$HOME/jm-src
rm -rf "$SRC" "$HOME/jm-build"
mkdir -p "$SRC" "$HOME/jm-build"
unzip -q "$REPO/vendor/jm-src.zip" -d "$HOME/jm-build" || exit 1
JM=$(find "$HOME/jm-build" -maxdepth 2 -type d -name ldecod | head -1)
JM=${JM%/*}
[[ -z "$JM" ]] && { echo "NO_LDECOD_SRC"; exit 1; }
echo "JM dir: $JM"
cd "$JM/ldecod" || exit 1
# JM predates GCC 10's -fno-common default: two objects define ColorComponent, so link with -fcommon.
BASE="-std=gnu99 -pedantic -ffloat-store -fno-strict-aliasing -fsigned-char -fcommon -Ishim"
# mingw-w64 does not define _MSC_VER, so win32.h takes the MSVC<1400 branch and typedefs
# intptr_t as int, clashing with <stdint.h>. Exclude the mingw targets from that branch.
sed -i 's/#if (_MSC_VER < 1400)$/#if (_MSC_VER < 1400) \&\& !defined(__MINGW32__) \&\& !defined(__MINGW64__)/' ../lcommon/inc/win32.h
grep -n "MSC_VER < 1400" ../lcommon/inc/win32.h | head -3
# rtp.c includes <Winsock2.h> with a capital W; mingw-w64 ships winsock2.h (lowercase).
mkdir -p shim && printf '#include <winsock2.h>\n' > shim/Winsock2.h

# --- Linux native build ---
make clean >/dev/null 2>&1
make -j4 CC=gcc CFLAGS="$BASE" > /tmp/ldecod_linux.log 2>&1
rc=$?
echo "LINUX_BUILD_RC=$rc"
tail -5 /tmp/ldecod_linux.log
[[ $rc -ne 0 ]] && exit 1
cp -f ../bin/ldecod.exe "$REPO/vendor/ldecod" || exit 1   # Makefile always appends .exe

# --- Windows cross build (mingw-w64) ---
make clean >/dev/null 2>&1
make -j4 CC=x86_64-w64-mingw32-gcc CFLAGS="$BASE -DWIN32 -D_CRT_SECURE_NO_WARNINGS" \
     LIBS="-lm -lwinmm -lws2_32" > /tmp/ldecod_win.log 2>&1
rc=$?
echo "WIN_BUILD_RC=$rc"
tail -15 /tmp/ldecod_win.log
if [[ $rc -ne 0 ]]; then
  # Fall back to a direct single-shot compile of all sources.
  x86_64-w64-mingw32-gcc $BASE -DWIN32 -Iinc -I../lcommon/inc -o ldecod.exe src/*.c ../lcommon/src/*.c -lwinmm -lws2_32 > /tmp/ldecod_win2.log 2>&1
  rc=$?
  echo "WIN_BUILD2_RC=$rc"
  tail -15 /tmp/ldecod_win2.log
  [[ $rc -ne 0 ]] && exit 1
  cp -f ldecod.exe "$REPO/vendor/ldecod.exe" || exit 1
else
  cp -f ../bin/ldecod.exe "$REPO/vendor/ldecod.exe" || exit 1
fi
echo BUILD_ALL_OK