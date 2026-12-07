#!/bin/bash
# 打包 SURE 程序小包（CLI + supervisor/页面），用于系统内 `sure upgrade`
#
#   ./tools/make-sure-package.sh
#
# 产物: $OUT_DIR/sure-<version>.tar.gz（约 550KB）
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
OUT_DIR=${OUT_DIR:-$ROOT/out}
INITRD=${INITRD:-$ROOT/updater/out/initrd.img}
SURE="$ROOT/cli/sure"
VERSION=$(awk -F'"' '/^version *=/{print $2; exit}' "$ROOT/updater/Cargo.toml")

[ -n "$VERSION" ] || { echo "无法读取 updater/Cargo.toml 版本"; exit 1; }
[ -f "$INITRD" ] || { echo "缺 initrd: $INITRD"; exit 1; }
[ -f "$SURE" ] || { echo "缺 sure 脚本: $SURE"; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

install -d "$work/usr/sbin" "$work/boot/updater"
install -m 755 "$SURE" "$work/usr/sbin/sure"
install -m 644 "$INITRD" "$work/boot/updater/initrd.img"

python3 - "$work" "$VERSION" <<'PY'
import datetime
import hashlib
import json
import os
import sys

root, version = sys.argv[1], sys.argv[2]


def digest(rel):
    with open(os.path.join(root, rel), "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


manifest = {
    "name": "sure",
    "standard": "sure-1",
    "version": version,
    "built_at": datetime.datetime.now().astimezone().isoformat(timespec="seconds"),
    "files": {
        "usr/sbin/sure": {"sha256": digest("usr/sbin/sure")},
        "boot/updater/initrd.img": {"sha256": digest("boot/updater/initrd.img")},
    },
}
with open(os.path.join(root, "manifest.json"), "w", encoding="utf-8") as f:
    json.dump(manifest, f, ensure_ascii=False, indent=2)
    f.write("\n")
PY

install -d "$OUT_DIR"
out="$OUT_DIR/sure-$VERSION.tar.gz"
tar -C "$work" -czf "$out" manifest.json usr boot
sha256sum "$out"
ls -lh "$out"
echo "SURE 包: $out（版本 $VERSION）"
