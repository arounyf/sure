#!/bin/bash
# 交叉编译 okvm-updater（静态 glibc，aarch64）并打包 initramfs
# 在构建机 test-612 上运行：./build-updater.sh
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
OUT_DIR=${OUT_DIR:-/root/Repositories/local/kvm-products/build-host/updater-out}
export PATH="$PATH:/root/.cargo/bin"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
export RUSTFLAGS="-C target-feature=+crt-static"

cd "$HERE"
cargo build --release --target aarch64-unknown-linux-gnu

BIN="target/aarch64-unknown-linux-gnu/release/okvm-updater"
[ -f "$BIN" ] || { echo "缺少 $BIN"; exit 1; }
file "$BIN"

rm -rf "$OUT_DIR/initrd"
mkdir -p "$OUT_DIR/initrd"/{dev,proc,sys,tmp,boot,newroot}
cp "$BIN" "$OUT_DIR/initrd/init"
chmod 755 "$OUT_DIR/initrd/init"

( cd "$OUT_DIR/initrd" && find . -print0 | cpio --null -o -H newc 2>/dev/null | gzip -9 > "$OUT_DIR/initrd.img" )
ls -lh "$OUT_DIR/initrd.img"
echo "BIN: $BIN"
echo "INITRD: $OUT_DIR/initrd.img"
