#!/usr/bin/env bash
# Builds the Alpine images (with mc, htop, git, vim, zsh, ...) that ship inside the apps.
# Usage: scripts/build-rootfs.sh [ios] [android]
#   ios      riscv64, provisioned in the built-in emulator (about 10 minutes)
#   android  arm64, provisioned natively with proot on a connected device or emulator
#            (run scripts/build-proot.sh first)
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:$PATH"
adb="${ANDROID_HOME:-/opt/homebrew/share/android-commandlinetools}/platform-tools/adb"
work="$PWD/target/rootfs"
mkdir -p "$work/mnt"
targets=("$@")
[[ ${#targets[@]} -gt 0 ]] || targets=(ios android)

# Linux file names may differ only in case, which macOS would merge.
if [[ "$(uname)" == Darwin ]]; then
  rm -rf "$work/disk.sparseimage"
  hdiutil create -quiet -size 8g -type SPARSE -fs "Case-sensitive APFS" -volname mterm "$work/disk"
  hdiutil attach -quiet -nobrowse -mountpoint "$work/mnt" "$work/disk.sparseimage"
  trap 'hdiutil detach -quiet -force "$work/mnt"; rm -f "$work/disk.sparseimage"' EXIT
fi
build() { cargo run --release -q -p mterm-runtime --example build_rootfs -- "$work/mnt/$1" "$1" "$2"; }

for target in "${targets[@]}"; do
  case "$target" in
    ios)
      mkdir -p ios/MobileTerm/Resources
      build riscv64 "$PWD/ios/MobileTerm/Resources/rootfs-riscv64.tar.xz"
      ;;
    android)
      build arm64 "$work/base-arm64.tar"
      dir=/data/local/tmp/mterm-image
      "$adb" shell "rm -rf $dir && mkdir -p $dir/root $dir/tmp"
      "$adb" push -q "$work/base-arm64.tar" android/app/src/main/jniLibs/arm64-v8a/libproot*.so "$dir/"
      "$adb" shell "cd $dir && tar -xf base-arm64.tar -C root"
      "$adb" push -q crates/mterm-runtime/assets/provision.sh "$dir/root/tmp/provision.sh"
      proot="PROOT_TMP_DIR=$dir/tmp PROOT_LOADER=$dir/libproot-loader.so $dir/libproot.so \
        -0 --link2symlink --kill-on-exit -r $dir/root -b /dev -b /proc -b /sys -b $dir:/mnt -w /root \
        /usr/bin/env -i HOME=/root PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
      "$adb" shell "$proot sh /tmp/provision.sh"
      # Packed from inside, where proot shows its stand-ins for hard links as files.
      "$adb" shell "$proot tar -C / -cf /mnt/image.tar --hard-dereference --one-file-system \
        --exclude='./proc/*' --exclude='./sys/*' --exclude='./dev/*' --exclude='./mnt/*' \
        --exclude='./tmp/*' --exclude='.l2s.*' ."
      "$adb" pull -q "$dir/image.tar" "$work/image-arm64.tar"
      "$adb" shell "rm -rf $dir"
      mkdir -p android/app/src/main/assets
      xz -6 -T0 -c "$work/image-arm64.tar" > android/app/src/main/assets/rootfs-arm64.tar.xz
      ;;
    *)
      echo "unknown target: $target" >&2
      exit 1
      ;;
  esac
done
ls -lh ios/MobileTerm/Resources/*.tar.xz android/app/src/main/assets/*.tar.xz 2>/dev/null || true
