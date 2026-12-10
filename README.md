# SURE — Supervised Update & Recovery

> Single-slot, no-A/B, power-loss-safe firmware update and recovery for Arm64 embedded Linux.

SURE-1 是一套面向 Arm64 嵌入式 Linux 的**单槽、无 A/B、断电可恢复**的在线升级/恢复标准。
它不替换厂商 bootloader，也不要求双分区：在 boot 分区（p1）放一个很小的启动监督器
（initramfs），每次启动先运行它，由它决定"启动系统"还是"进入更新模式"。

- 不换 bootloader：厂商 U-Boot 保持原样，只加一个 initramfs supervisor
- 不做 A/B：只有一个 rootfs（p2）
- 不设 recovery 分区：固件从浏览器/系统内直接进来
- 断电可恢复：写盘前打 `update.inprogress`，下次启动自动回到更新模式
- 干净升级：不回灌旧系统配置
- 两套包：boot 引导镜像（线刷地址 0，p1 带 update.inprogress 必定进 SURE）+ 整盘镜像（线刷/OTA）
- 系统内自更新：只改 SURE 程序本身时用 `sure upgrade` 小包，不重编整镜像

## 架构

```
SoC ROM → 厂商 U-Boot → p1 extlinux → /Image + /updater/initrd.img
        → supervisor（initramfs）
            ├─ 正常：chroot 进 p2 → /sbin/init
            └─ 更新：Web 页面（上传整盘镜像 → 校验 → 写 p2 → 更新 p1 文件 → 重启）
```

分区：

```
p1  boot    511MiB   内核 / DTB / initrd / extlinux / updater initramfs
p2  rootfs  1GiB（镜像内）→ 首启 growroot 扩到整块 eMMC
```

## 仓库结构

```
docs/SURE-1.md        SURE-1 标准（规范）
updater/              参考 supervisor（Rust，静态 glibc，交叉编译）
  src/main.rs         init、DHCP、Web、xz 解压、GPT 校验、写盘、更新 p1
  src/ui.html         更新页
  build-updater.sh    交叉编译 + 打包 initramfs
cli/sure              设备内的 SURE 命令工具箱
tools/make-sure-package.sh   SURE 程序小包（CLI + supervisor）
examples/             package.json / dtb-variants.json / device.json / manifest 示例
```

## 构建

依赖：Rust（`aarch64-unknown-linux-gnu` target）、aarch64-linux-gnu-gcc、cpio、gzip、xz。

```bash
cd updater
./build-updater.sh          # 产出 updater/out/initrd.img

cd ..
./tools/make-sure-package.sh  # 产出 out/sure-<version>.tar.gz
```

## 部署（参考）

1. 把 `updater/out/initrd.img` 放到 p1 的 `/boot/updater/initrd.img`
2. extlinux 的 `INITRD` 指向 `/updater/initrd.img`
3. 设备信息写入 `/usr/lib/sure/device.json`（`model_id` / `kernel` / `build_id`）
4. 可选：MAC 覆盖文件 `/etc/sure-mac-address`
5. DTB 变体清单 `/boot/updater/dtb-variants.json`（见 examples）
6. 安装 `cli/sure` 为 `/usr/sbin/sure`

示例文件在 `examples/`。

## DTB 变体清单（下拉框的数据来源）

更新页的 DTB 下拉框和 `sure dtb` 都**不扫描** DTB 目录，只读 p1 里的固定清单：

```
/boot/updater/dtb-variants.json
```

清单由**机型构建钩子**在打包 p1 时写入；supervisor、CLI、OTA 都不会生成或改写它。
整盘镜像和 boot 镜像都带着它。没有清单的机型不提供切换，页面只显示当前 FDT。

| 字段 | 说明 |
|---|---|
| `method` | 目前只定义 `extlinux`；其它 boot chain 留给 SURE-2 |
| `default` | 默认变体名（当前版本仅作说明，不会自动切换） |
| `variants[].name` | 标识，`sure dtb <name>` 与 `POST /dtb?name=` 使用 |
| `variants[].label` | 下拉框显示文本 |
| `variants[].path` | 相对 `/boot` 的路径，必须以 `/dtb/` 开头且文件存在 |
| `variants[].serial` | `true`/`false` 用于页面提示串口可用性；省略则不提示 |

运行时行为：

- 下拉框按 `path == current` 选中当前 DTB；`current` 读自 extlinux 的 `FDT`/`fdt` 行
- 清单缺失或为空：下拉框禁用，不能切换；提交未知名字返回 400
- 切换只改 extlinux 的 FDT 行（大小写不敏感，保留原大小写和缩进），备份
  `extlinux.conf.bak` 后原子替换，重启生效

构建时生成示例（写入 p1 根，即镜像里的 `/boot`）：

```python
import json, os

os.makedirs("/boot/updater", exist_ok=True)
manifest = {
    "method": "extlinux",
    "default": "standard",
    "variants": [
        {"name": "standard", "label": "Standard DTB (serial available)",
         "path": "/dtb/rockchip/example-board.dtb", "serial": True},
        {"name": "peripheral", "label": "Peripheral DTB (OTG+i2c, serial unavailable)",
         "path": "/dtb/rockchip/example-board-peripheral.dtb", "serial": False},
    ],
}
with open("/boot/updater/dtb-variants.json", "w", encoding="utf-8") as f:
    json.dump(manifest, f, ensure_ascii=False, indent=2)
```

完整示例见 `examples/dtb-variants.json`。

## 使用

```bash
sure status                  # 设备/包/supervisor 版本、bootcount、最近更新日志
sure enter                   # 进入更新模式（默认 2 秒后重启；--no-reboot 只置标记）
sure upgrade <sure-*.tar.gz> # 系统内升级 SURE 程序（CLI + supervisor + 页面）
sure check                   # 自检
sure log                     # 最近一次更新日志
sure prev                    # 恢复上一版 supervisor
sure version                 # SURE 版本
sure port                    # 查看更新页端口（默认 8087）
sure port 8099               # 修改端口（下次进入更新模式生效）
sure dtb                     # 查看 DTB 变体
sure dtb <name> [--yes]      # 切换 DTB（重启生效）
```

更新页地址：`http://<设备IP>:8087/`（更新模式下）。

## 断电 / 失败

| 场景 | 结果 |
|---|---|
| 上传中断 | eMMC 未写入，留在更新模式 |
| 布局校验失败 | 拒绝升级，eMMC 未写入 |
| 写 p2 中断 | p1 完好 + 标记 → 重启回更新模式重传 |
| 写 p1 文件中断 | `.new` 未 rename，旧文件完好；标记仍在 → 更新模式 |
| 系统连续 3 次起不来 | bootcount > 3 → 自动进更新模式 |
| p1 整分区损坏 | 线刷 boot 镜像/整包（USB 兜底） |

## 安全边界

SURE-1 不做升级包签名和更新页鉴权，假定设备处于受信网络（局域网/维护口）。
签名、PIN、防降级和各平台 boot chain（SURE-2）留到下一版。

## 参考集成

本实现最初用于 One-KVM 底包：

- 设备信息：`/usr/lib/sure/device.json`（键：`model_id` / `kernel` / `build_id`）
- MAC 覆盖：`/etc/sure-mac-address`（可选；默认按 eMMC CID 派生）
- 通过 `DEVICE_JSON` 环境变量可以改设备信息路径

其他产品可以按同样接口适配，不需要改 supervisor。

## 状态

- **SURE-1**：extlinux + p1/p2 + initramfs supervisor（本仓库）
- **SURE-2（计划）**：其它 boot chain / 平台、签名、PIN、防降级

## License

GNU General Public License v3.0（GPL-3.0-only）。

Copyright (c) 2026 arounyf

本仓库代码以 GPL-3.0 发布；分发二进制（如 `sure-*.tar.gz`、镜像）时需同时提供对应源代码。

对应源代码：https://github.com/arounyf/sure
