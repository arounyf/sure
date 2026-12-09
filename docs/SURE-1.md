# SURE-1 单槽监督升级标准

- **名称**：SURE = Supervised Update & Recovery
- **版本**：1.0（2026-12-07）
- **定位**：面向 Arm64 嵌入式 Linux（Rockchip / Amlogic / …）、保留厂商 bootloader 的
  单槽在线升级标准

> 一句话：**不换 bootloader、不做 A/B、不设 recovery 分区**，用 p1 里的启动监督器
> 把"整盘镜像在线升级 + 断电自恢复"做成可复用的标准。

## 1. 原则

1. 单槽：只有一个 rootfs（p2），没有 A/B
2. 监督：p1 常驻 supervisor initramfs，每次启动先运行
3. 整盘：升级包是整盘镜像，OTA 时按分区路由写入
4. 可恢复：任何写入阶段断电，下次启动回到更新模式，不砖
5. 干净升级：不回灌任何配置；升级后是全新系统，MAC 按 eMMC CID 重新派生
6. 两套包：boot 引导镜像（线刷地址 0，空系统进 SURE）+ 整盘镜像（线刷/OTA）
7. 语言：运行时输出（CLI / 控制台 / 日志 / 错误信息）用英文；Web UI 可用中文

## 2. 术语

| 术语 | 含义 |
|---|---|
| p1 | boot 分区：extlinux、Image、DTB、initrd、`/updater/initrd.img` |
| p2 | rootfs 分区 |
| supervisor | p1 里的 updater initramfs，负责启动监督与网页更新 |
| update mode | supervisor 提供的 Web 更新页，`http://<设备IP>:8087/` |
| bootcount | 连续启动失败计数（`/boot/updater/bootcount`） |
| update.request | 请求进入更新模式的标记 |
| update.inprogress | 升级进行中的标记（断电恢复依据） |
| boot 镜像 | 整盘前缀（GPT + loader + p1），从地址 0 线刷；空 p2 自动进 SURE |
| 整包 | 整盘镜像，线刷与 OTA 共用 |

## 3. 分区布局

```
p1  boot    511MiB   内核/DTB/initrd/extlinux + updater initramfs
p2  rootfs  1GiB（镜像内）→ 首启 growroot 扩到整块 eMMC
```

约束：

- p1 起始与大小固定，整包内的 p1 必须与设备完全一致
- p2 起始固定；整包内 p2 不得大于设备 p2
- 布局不一致时 updater **必须拒绝**，不得部分写入

## 4. 两套包

| 包 | 内容 | 用途 |
|---|---|---|
| `<model>-<krel>-<stamp>-boot.img.xz` | 整盘前缀：GPT + loader + p1 | 从地址 **0** 线刷；p2 为空时自动进 SURE，再在线 OTA |
| `<model>-<krel>-<stamp>.img.xz` | 整盘镜像 | 线刷整盘（出厂/救砖）；网页 OTA |

- 压缩：xz；上传时边收边算 sha256
- manifest 字段：`standard: "sure-1"`、`image`、`boot_image`、
  `updater_initrd` 及各自 sha256/大小
- `-boot` 会重写 GPT（p2=1GiB）；p1 内含 `update.inprogress`，supervisor 启动即进 SURE，与旧 rootfs 类型无关（OTA 成功后清除）；另清 p2 前 1MiB 作第二层保险。只用于空盘/救砖，不保留原 p2
- boot 镜像按 profile 的 `BOOT_PART`/`ROOT_PART` 截取（不写死 p1/p2）：
  从地址 0 复制到 rootfs 分区起点，再把 rootfs 前 1MiB 清零；
  其他机型（RK3588 等）只要 boot/rootfs 分区号在 profile 里配对即可复用
- 内核与 `/lib/modules` 永远在同一个整包里，不单独发 rootfs-only 包

### 4.1 包元数据（SURE-1 必做）

整包 p1 内必须带 `/updater/package.json`：

```json
{
  "standard": "sure-1",
  "supervisor": "0.5.7",
  "model": "EXAMPLE-BOARD",
  "model_id": "example-board",
  "kernel": "6.1.x-example",
  "build_id": "20261207.0906.example-board",
  "built_at": "2026-12-07T09:06:54+08:00"
}
```

updater 在 p1 暂存完成后、**写 p2 之前**读取并校验：

- `standard` 必须以 `sure-1` 开头，否则拒绝
- `model_id` 必须与设备旧 rootfs 的 `/usr/lib/sure/device.json` 一致；
  旧 rootfs 读不到时跳过机型校验（保恢复通道），但要记录日志
- `supervisor` 是包内 supervisor 版本，更新页显示"当前 / 包内"；SURE-1 不强制最低版本
- 校验失败时 p2 一个字节都不写，设备留在更新模式

`package.json` 同时打进 boot 镜像（线刷时也带着）；构建 manifest 记录
`standard: "sure-1"` 与 `supervisor_version`。

## 5. 启动流程

```
SoC ROM → 厂商 U-Boot → p1 extlinux → /Image + /updater/initrd.img
        → supervisor:
            1. bootcount++
            2. update.inprogress 存在   → update mode（不启动系统）
            3. update.request 存在      → update mode
            4. bootcount > 3            → update mode
            5. 否则 chroot 进 p2 → /sbin/init
            6. 系统启动成功后 boot-ok.service 清零 bootcount
```

extlinux 的 `INITRD` **必须**指向 `/updater/initrd.img`；`APPEND` 保持厂商/部署参数。

## 6. 整包 OTA 流程

1. 浏览器上传 `.img.xz` 到 tmpfs，计算 sha256
2. 解压前 1MiB，解析 GPT，校验 p1 起始/大小、p2 起始
3. 在 p1 置 `update.inprogress` 并 `sync`
4. 流式解压：p1 区暂存（511MiB）；暂存完成立即挂载校验
   `/updater/package.json`（standard / model_id）
5. 校验通过后才开始 p2 流式裸写 `/dev/mmcblk0p2`
6. loop 只读挂载 p1 暂存镜像，按文件原子替换（`.new` + rename），
   `/updater/initrd.img` 最后替换；保留部署时切换的 FDT
7. 清标记、bootcount 归零、`sync`、重启；首启 growroot 扩 p2

**不回灌任何配置**：`/etc/example-product`、`/etc/sure-mac-address` 等一律不保留，
升级后是全新系统。

**禁止**：OTA 过程中裸写 p1、GPT、bootloader 区域。

## 7. 断电 / 失败矩阵

| 场景 | 结果 |
|---|---|
| 上传中断 | eMMC 未写入，留在更新模式 |
| 布局校验失败 | 拒绝升级，eMMC 未写入 |
| 写 p2 中断 | p1 完好 + 标记 → 重启回更新模式重传 |
| 写 p1 文件中断 | `.new` 未 rename，旧文件完好；标记仍在 → 更新模式 |
| 标记存在 | supervisor 不启动系统，直接进更新模式 |
| 系统连续 3 次起不来 | bootcount > 3 → 自动进更新模式 |
| p1 整分区损坏 | 线刷 boot 镜像/整包（USB 兜底） |

### 7.1 回滚定义

SURE-1 **不做自动回滚**：p2 被覆盖后，旧系统不在设备上。

- 升级失败 → 停在更新模式，重传同一包或上一版整包
- 回滚 = 重新上传上一版整包；发布方必须保留上一版镜像 + sha256
- p1 里保留旧内核 / 旧 initrd 文件，但不自动切换；需要时由工程人员
  通过串口改 extlinux 或线刷 boot 镜像，这不属于 SURE-1 的标准行为

## 8. 兼容性与平台 Profile

### 8.1 Profile A（SURE-1）

适用于 **extlinux + p1/p2 + initramfs supervisor** 的平台（Rockchip 厂商
U-Boot，RK3566/RK3588 等能加载 extlinux 的同类 bootloader）。

要求：

- 厂商 U-Boot 支持 extlinux，且 `INITRD` 行能加载 initramfs
- 内核内建：ext4、loop、tmpfs、网络驱动、IPv4
- 设备有 p1（ext4，可写）与 p2 两个分区
- 固定 MAC：默认由 eMMC CID 派生；SURE-1 **不回灌** `/etc/sure-mac-address`，
  升级后按 CID 重新派生（定制 MAC 需重新写入）
- 首启扩容：分区已全尺寸时也必须执行 `resize2fs`

### 8.2 Profile B（SURE-2 讨论）

其他 boot chain（Amlogic `aml_autoscript`、依赖 U-Boot 环境变量/bootcount、
没有 extlinux 的平台）。SURE-1 不覆盖，留给 SURE-2 profile 定义。

### 8.3 安全边界（SURE-1）

SURE-1 不做升级包签名和更新页鉴权，假定设备处于受信网络（局域网/维护口）。
签名、PIN、防降级留 SURE-2。

### 8.4 版本与自更新

- 包元数据 `standard` 形如 `sure-1` / `sure-1.1`；SURE-1 supervisor 接受 `sure-1` 前缀
- 小版本（`sure-1.x`）必须保持 marker、bootcount、分区布局、包格式向后兼容
- 大版本（`sure-2`）不能由 SURE-1 supervisor 直接应用，需要迁移包（仍标
  sure-1 兼容）或线刷
- supervisor 随整包一起更新：p1 文件替换，运行中的实例在 RAM，重启后生效
- 更新前保留旧 `updater/initrd.img.prev`；需要时手动切回
- `package.json` 带 `supervisor` 版本；更新页显示"当前 / 包内"

SURE-2 的定位：其它 boot chain / 平台（Profile B），以及签名、PIN、防降级、
大版本迁移等 SURE-1 不做的内容。

### 8.5 `sure` 命令工具箱

底包安装 `/usr/sbin/sure`：

- `sure status`：设备/包/supervisor 版本、bootcount、update 状态、最近更新日志
- `sure enter [--no-reboot]`：置 `update.request`（默认 2 秒后重启进更新模式）
- `sure check`：/boot 挂载、supervisor、package.json、extlinux INITRD、bootcount、
  growroot 自检
- `sure log`：最近一次更新日志（`/boot/updater/update.log`，supervisor 0.3.0+ 写入）
- `sure upgrade <sure-*.tar.gz>`：**系统内升级 SURE 程序**（CLI + supervisor +
  页面），校验 manifest/sha256，原子替换 `/usr/sbin/sure` 与
  `/boot/updater/initrd.img`（保留 `.prev`），写 `sure.json`；supervisor 重启后生效
- `sure prev`：把 `initrd.img.prev` 恢复为当前 supervisor
- `sure version`：SURE 版本与 supervisor 版本
- `sure port`：查看更新页端口；`sure port <端口>` 设置
  （写 `/boot/updater/web.port`，默认 8087，下次进入更新模式生效）
- `sure dtb`：显示当前 FDT + 可用变体；`sure dtb <name> [--yes]` 切换
  （只改 extlinux 的 FDT 行，重启生效）

### 8.6 DTB 变体清单

不同机型的 DTB 命名/数量不同，不能写死。机型钩子在构建时写入
`/boot/updater/dtb-variants.json`：

```json
{
  "method": "extlinux",
  "default": "standard",
  "variants": [
    {"name": "standard", "label": "标准 DTB（串口可用）",
     "path": "/dtb/rockchip/xxx.dtb", "serial": true},
    {"name": "peripheral", "label": "外设 DTB（OTG+i2c，串口不可用）",
     "path": "/dtb/rockchip/xxx-peripheral.dtb", "serial": false}
  ]
}
```

**生成与位置**：清单由机型构建钩子在打包 p1 时写入
`/boot/updater/dtb-variants.json`；supervisor、`sure` CLI、OTA 都不生成也不重建它。
整盘镜像和 boot 镜像都包含该文件；OTA 只保留当前 FDT 行。没有清单的机型可以不提供，
更新页退回"只显示当前 FDT"。

**字段**：

- `method`：目前只定义 `extlinux`；其它 boot chain（SURE-2）不解析此清单
- `default`：默认变体名，当前 supervisor 仅作说明，不会自动切换
- `variants[].name`：标识，`sure dtb <name>` 与 `POST /dtb?name=` 使用
- `variants[].label`：更新页下拉框显示文本
- `variants[].path`：相对 `/boot` 的路径，必须以 `/dtb/` 开头，目标文件必须存在
- `variants[].serial`：`true`/`false` 供更新页提示该变体是否保留串口控制台；
  省略则不提示

**运行时**：`GET /dtb` 返回 `current`（extlinux 当前 FDT，`FDT`/`fdt` 大小写不敏感）
与 `variants`；下拉框按 `path == current` 选中。清单缺失或为空时下拉框禁用、返回空
`variants`。`POST /dtb?name=` 与 `sure dtb <name>` 只改 extlinux 的 FDT 行
（保留原大小写与缩进），备份 `.bak` 后原子替换，重启生效；未知名字返回 400，
目标文件不存在时拒绝切换。

### 8.7 SURE 程序小包

只改 SURE 程序（CLI / 更新页 / supervisor）时，不需要重编整镜像：

```
sure-<version>.tar.gz
├── manifest.json            # standard=sure-1, version, built_at, files.sha256
├── usr/sbin/sure
└── boot/updater/initrd.img
```

- 构建：`tools/make-sure-package.sh`（用现成的 initrd + `cli/sure`，约 550KB）
- 系统内：`sure upgrade sure-<version>.tar.gz`；CLI 立即生效，supervisor 重启生效
- 旧 supervisor 自动保存为 `initrd.img.prev`，可用 `sure prev` 回退
- 整包 OTA 仍用于系统/内核/DTB 升级，两者互不替代

## 9. 合规检查（SURE-1）

- [ ] p1 常驻 supervisor，extlinux `INITRD /updater/initrd.img`
- [ ] bootcount + `boot-ok.service`
- [ ] `update.inprogress` / `update.request` 标记
- [ ] 整包 GPT 布局校验
- [ ] p1 内 `/updater/package.json`（standard / model_id），
      写 p2 前校验，失败不写 p2
- [ ] p2 裸写 + p1 文件级原子替换
- [ ] supervisor 随包更新，保留 `updater/initrd.img.prev`
- [ ] `package.json` 带 `supervisor`，页面显示"当前 / 包内"
- [ ] 安装 `sure` 命令工具箱（status/enter/upgrade/check/log/prev/version/port/dtb）
- [ ] SURE 小包 `sure-<version>.tar.gz` + `sure upgrade` 可用
- [ ] 机型提供 `dtb-variants.json`（可选；没有则只显示当前 FDT）
- [ ] **不回灌**任何配置（`/etc/example-product`、MAC 文件都不保留）
- [ ] 两套包 + manifest `standard: sure-1`
- [ ] 断电矩阵逐项实测
- [ ] 首启 growroot 自动扩容

## 10. 与其他方案对比

| 方案 | 与 SURE-1 的区别 |
|---|---|
| Breed | 替换 bootloader；SURE 保留厂商 U-Boot，只加 initramfs supervisor |
| A/B 双槽 | 双份 rootfs、需要切换逻辑；SURE 单槽，靠监督器兜底 |
| RAUC / SWUpdate | 多为 A/B 或 recovery 分区方案；SURE 不分区、不换 bootloader |
| kexec | SURE-1 不需要；固定 supervisor 内核 + kexec 留到 SURE-2 讨论 |

## 11. 实现参考

- `updater/`：Rust 静态 glibc 的 supervisor（xz 解压、GPT 校验、写盘、Web UI）
- `cli/sure`：设备内的 SURE 命令工具箱
- `tools/make-sure-package.sh`：生成 SURE 程序小包
- `examples/`：package.json、dtb-variants.json、sure manifest 示例
