#!/usr/bin/env bash
# Builds proot (GPL-2.0-or-later, with talloc, LGPL-3.0-or-later, linked in) for Android from
# pinned upstream sources. It ships as a separate program next to the app, named lib*.so so
# that Android unpacks it to the only directory an app may execute from.
# Usage: scripts/build-proot.sh
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"

PROOT_REPO=https://github.com/termux/proot
PROOT_COMMIT=334e5204577288cb7c526be65b6668afde0aae95
TALLOC=talloc-2.4.3
TALLOC_SHA256=dc46c40b9f46bb34dd97fe41f548b0e8b247b77a918576733c528e83abd854dd

ndk="${ANDROID_NDK_HOME:-$(ls -1d "${ANDROID_HOME:-/opt/homebrew/share/android-commandlinetools}"/ndk/* | sort -V | tail -n 1)}"
tools="$(ls -1d "$ndk"/toolchains/llvm/prebuilt/* | head -n 1)/bin"
work="$root/target/proot"
rm -rf "$work"
mkdir -p "$work/src" "$work/shim"

git -C "$work/src" init -q proot
git -C "$work/src/proot" fetch -q --depth 1 "$PROOT_REPO" "$PROOT_COMMIT"
git -C "$work/src/proot" checkout -q FETCH_HEAD
curl -sSfL -o "$work/$TALLOC.tar.gz" "https://www.samba.org/ftp/talloc/$TALLOC.tar.gz"
echo "$TALLOC_SHA256  $work/$TALLOC.tar.gz" | shasum -a 256 -c - >/dev/null
tar -xzf "$work/$TALLOC.tar.gz" -C "$work/src"

# The only parts of Samba's libreplace that talloc.c needs on Android.
cat > "$work/shim/replace.h" <<'H'
#include <errno.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#define TALLOC_BUILD_VERSION_MAJOR 2
#define TALLOC_BUILD_VERSION_MINOR 4
#define TALLOC_BUILD_VERSION_RELEASE 3
#define HAVE_VA_COPY 1
#define HAVE_CONSTRUCTOR_ATTRIBUTE 1
#define HAVE_SYS_AUXV_H 1
#define HAVE_GETAUXVAL 1
#define MIN(a, b) ((a) < (b) ? (a) : (b))
#define _PUBLIC_ __attribute__((visibility("default")))
H

for pair in arm64-v8a:aarch64 x86_64:x86_64; do
  abi="${pair%:*}" arch="${pair#*:}"
  cc="$tools/$arch-linux-android35-clang"
  out="$work/build/$abi"
  mkdir -p "$out"
  "$cc" -O2 -I"$work/shim" -I"$work/src/$TALLOC" -c "$work/src/$TALLOC/talloc.c" -o "$out/talloc.o"
  "$tools/llvm-ar" rcs "$out/libtalloc.a" "$out/talloc.o"
  # PROOT_UNBUNDLE_LOADER: the loader must be a shipped file, since apps cannot execute files
  # they write. HAS_LOADER_32BIT is cleared: 32-bit guest programs are not supported.
  # The makefile only builds in its own source directory.
  cp -R "$work/src/proot/src/." "$out/"
  # Upstream omits this include, which current NDK compilers reject.
  sed -i.orig '1i\
#include <string.h>
' "$out/extension/ashmem_memfd/ashmem_memfd.c"
  make -C "$out" -f GNUmakefile proot loader/loader \
    CC="$cc" LD="$cc" STRIP="$tools/llvm-strip" OBJCOPY="$tools/llvm-objcopy" \
    OBJDUMP="$tools/llvm-objdump" PROOT_UNBUNDLE_LOADER=/nonexistent HAS_LOADER_32BIT= \
    CPPFLAGS="-D_FILE_OFFSET_BITS=64 -D_GNU_SOURCE -I. -I$out -I$work/src/$TALLOC" \
    LDFLAGS="-L$out -ltalloc -Wl,-z,noexecstack -Wl,-z,max-page-size=16384" >"$out/make.log" 2>&1 ||
    { tail -30 "$out/make.log" >&2; exit 1; }
  dest="$root/android/app/src/main/jniLibs/$abi"
  mkdir -p "$dest"
  "$tools/llvm-strip" -o "$dest/libproot.so" "$out/proot"
  "$tools/llvm-strip" -o "$dest/libproot-loader.so" "$out/loader/loader"
done
ls -l "$root"/android/app/src/main/jniLibs/*/libproot*
