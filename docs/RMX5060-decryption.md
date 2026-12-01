# Realme Neo7（RMX5060）解密修复方案

> 目标：在没有 recovery 分区、recovery 是 vendor_boot 片段的前提下，让 Skyward 能打开
> ColorOS 的 `/data`，从而支持解锁、备份、格式化、读取用户文件。
>
> 本文记录从「完全打不开」到「能解锁」的完整排查过程、每个阶段的现象与根因、对应代码改动，
> 以及以后遇到同类问题时的诊断方法。

---

## 1. 背景

| 项 | 值 |
|---|---|
| 机型 | Realme Neo7（RMX5060，vendor 分区里叫 `ossi`） |
| 平台 | MediaTek MT6989（天玑 9300+），系统版本 `ro.build.version.release=17` |
| recovery 载体 | `vendor_boot` v4 的 recovery 片段（无 recovery 分区） |
| 加密 | FBE v2 + **整盘加密（metadata encryption）**，`ro.crypto.metadata.enabled=true` |
| 密钥服务 | Trustonic KeyMint 3.0（`android.hardware.security.keymint@3.0-service.trustonic`） |
| 数据分区 | `/dev/block/by-name/userdata` → `/dev/block/sdc92`，约 458 GiB，f2fs |

Skyward 打开 `/data` 的链路：

```
servicemanager 起来
  → 发布手机 vintf 描述（184 个服务）
  → 启动 keymint / gatekeeper / bootcontrol（从挂载的 /vendor、/odm 读脚本与描述）
  → 用 keymint 解开 /metadata/vold/metadata_encryption/key 里的密钥
  → 建 dm-default-key 设备 "userdata"
  → 在 dm 设备上挂 f2fs
  → 再用 gatekeeper/weaver 解开每个用户的文件密钥
```

这条链上任何一环断掉，界面都只显示一句 `the data partition stays closed: ...`，
所以必须靠日志逐段定位。

---

## 2. 排查过程

整个过程修了 **4 个不同的 bug**，一个挡住下一个。下面按发生顺序记录。

### 阶段一：`ro.build.version.release=17` 被拒绝

**现象**

```
devices not brought up: init refused ro.build.version.release=17
```

**根因**

recovery 会采用「装好的系统」的版本号（否则 keymint / vold 相关代码会按错误的
SDK 版本走）。但 ramdisk 里自带的 `system/build.prop`、`vendor/build.prop`
仍写着被打包时那套系统的版本号，而 `ro.build.version.release` 是「一次设定、
终身不变」的属性，先被设为 17 之后就无法再改。

**修复**（`crates/skyward-pack/src/assemble.rs`）

打包时把属性表里的 build 版本键整段剥掉，只留装好的系统来说：

```rust
// ro.build.version.release / ro.build.version.security_patch /
// ro.vendor.build.security_patch 从 system/build.prop、vendor/build.prop
// 与 prop.default 中都删掉
```

**日志确认**

```
ro.build.version.release is the installed system's 17
ro.build.version.security_patch is the installed system's 2026-10-01
```

---

### 阶段二：一个 `/* */` 注释横幅搞挂了整台手机的脚本解析

**现象**

```
devices not brought up: make out from the phone's partitions how its keys are used:
  read /odm/etc/init/occe_create.rc: line 1: /****... begins no section, and no section has begun
```

**根因**

OPPO 的 `/odm/etc/init/occe_create.rc` 第一行起是 C 风格注释横幅
（`/* ... */`）。Skyward 的 init 脚本取词器只认 `#` 注释，读到第一行就判语法错误，
而这个错误被一路向上抛，**整个 `Phone::read` 失败**，`bring_up()` 在
`publish_descriptions` 之前就中止——于是 servicemanager 没被告知、
mcDriverDaemon 和 keymint 全都没启动。

**修复**（两处）

1. `crates/skyward-programs/src/script.rs`
   - 取词时跳过 `/* ... */`（跨行、行尾、未闭合都处理），和跳过 `#` 一样。
   - 补了单元测试：C 横幅、行中注释、未闭合注释。

2. `crates/skyward-programs/src/phone.rs`
   - 单个脚本读不动**不再中止整机**：像 init 那样跳过该文件继续读后面的，
     并把原因记进 `Phone::unread`。
   - `crates/skyward/src/keys.rs` 把这个列表打进内核日志：

     ```
     a script of the phone's is passed over, as its init passes it over: <路径>: <原因>
     ```

3. 顺带加了「钥匙相关程序」诊断（只在 `secure::steps` 失败时输出）：

   ```
   the phone names /odm/bin/... for its keys, which the phone carries: android.hardware.security.keymint.IKeyMintDevice/default
   the phone describes NN services of the newer kind
   ```

---

### 阶段三：servicemanager 比 binder 先起，秒挂

**现象**

```
devices not brought up: ask the service directory whether it knows
  android.hardware.security.keymint.IKeyMintDevice/default described:
  ask whether ... is described: the other side is gone
```

内核日志：

```
[ 7.469] init: starting service 'servicemanager'...
[ 7.470] init: ... started service 'servicemanager' has pid 389
[ 7.476] init: Service 'servicemanager' (pid 389) received signal 6
[ 8.807] skyward: devices not brought up ...
```

**根因**

`init.rc` 把 `start servicemanager` 写在 `on early-init`，而 `/dev/binderfs`
的挂载在 `on init`。`on init` 实际比 `early-init` 晚了约 0.9 秒
（日志时间戳 7.468 → 8.373），所以 servicemanager 启动时 `/dev/binder`
根本不存在，一启动就 abort（SIGABRT），一个字都没来得及输出。
Skyward 随后去问它，得到的是死掉的 binder 对端。

**修复**（`crates/skyward-pack/recovery/init.rc`）

1. 顺序改成和厂商 recovery 完全一致：`on init` 里先
   `mkdir /dev/binderfs` → `mount binder` → 建三个 symlink → chmod，
   **最后**才 `start servicemanager`。
2. servicemanager 的运行身份对齐厂商：
   `user root`、`group system readproc`、`seclabel u:r:recovery:s0`
   （原来写的 `u:r:servicemanager:s0` 这个域在 recovery 策略里根本不存在）。
3. 加 `stdio_to_kmsg`：以后它再崩，原因直接进 kernel log。
4. 去掉两处 `setenforce 0`：这台机器的 init 没有这个内建命令
   （日志里 `Invalid keyword 'setenforce'`），改成
   `write /sys/fs/selinux/enforce 0`。
5. 去掉 `import /system/etc/init/skyward-*.rc` 两行：`/system/etc/init/`
   目录本来就会被整体解析，重复导入导致每条规则跑两遍
   （`mount configfs ... Device or resource busy` 就是这么来的）。

**日志确认**

```
[ 8.376] the service directory is told of 184 of the phone's own services
[ 8.580] for the phone's keys: start /vendor/bin/hw/android.hardware.security.keymint@3.0-service.trustonic ...
[ 8.580] for the phone's keys: start /vendor/bin/hw/android.hardware.gatekeeper-service.trustonic ...
[ 8.580] for the phone's keys: start /vendor/bin/hw/android.hardware.boot-service.mtk ...
[ 8.883] 1 of the secure world agreed on the key it signs its notes with
```

到这一步，钥匙链已经完整跑通。

---

### 阶段四：裸分区读不出 f2fs —— 整盘加密没有声明

**现象**

```
the data partition stays closed: mount /dev/block/by-name/userdata on /data as f2fs
  with noatime,nosuid,nodev,discard,noflush_merge,fsync_mode=nobarrier,
       reserve_root=134217,resgid=1065,inlinecrypt:
  Invalid argument (os error 22)
```

内核日志：

```
F2FS-fs (sdc92): Magic Mismatch, valid(0xf2f52010) - read(0xe4cbbcd7)
F2FS-fs (sdc92): Can't find valid F2FS filesystem in 1th superblock
F2FS-fs (sdc92): Can't find valid F2FS filesystem in 2th superblock
```

**在真机上取证**（Termux，root）

```sh
cat /proc/mounts | grep -E ' /data '
# /dev/block/dm-38 /data f2fs rw,...            ← /data 是 dm 设备
cat /sys/block/dm-38/dm/name
# userdata                                      ← 名字就是 userdata
getprop | grep -i crypto
# [ro.crypto.metadata.enabled]: [true]
# [ro.crypto.support_metadata_encrypt]: [true]
# [init.svc.hal_cryptoeng_oplus]: [running]
readlink -f /dev/block/by-name/userdata
# /dev/block/sdc92                              ← 设备找对了
grep sdc /proc/partitions | tail -4
# 259 76 480780256 sdc92                        ← 458 GiB，尺寸也对
xxd -s 1024 -l 16 /dev/block/by-name/userdata
# 00000400: d7bc cbe4 7894 4540 ...            ← 随机值，不是 f2fs
xxd -s 1080 -l 8 /dev/block/by-name/userdata
# 00000438: 35db 6cda 19c3 32c6                ← 也不是 ext4
```

**根因**

`/vendor/etc/fstab.mt6989` 里的 userdata 行**没有 `metadata_encryption=`**：

```
/dev/block/by-name/userdata /data f2fs noatime,...,inlinecrypt
  wait,check,formattable,quota,latemount,resize,reservedsize=128m,checkpoint=fs,
  fileencryption=aes-256-xts:aes-256-cts:v2+inlinecrypt_optimized,
  keydirectory=/metadata/vold/metadata_encryption,fsverity,fscompress,
  sysfs_path=/sys/devices/platform/soc/112b0000.ufshci
```

AOSP 靠 `metadata_encryption=` 决定要不要建 `dm-default-key`；OPPO 把这件事
放在别处（`ro.crypto.metadata.enabled` + 自家的 `hal_cryptoeng_oplus`），
fstab 里只留了 `keydirectory`。于是 Skyward `Encryption::of()` 返回 `None`，
直接把裸分区交给 mount，读到的是密文。

另一条关键证据：`/metadata/vold/metadata_encryption/key` 是个**目录**，
里面正是 AOSP `KeyUtil` 的密钥布局（`version` / `encrypted_key` /
`keymaster_key_blob`）——和 Skyward `StoredKey::load(key_dir(entry))`
期望的完全一致。也就是说**只差「知道它是整盘加密」这一步**。

**修复**

**（1）`crates/skyward-crypto/src/encryption.rs`：推断未声明的整盘加密**

```rust
/// 表里没写 metadata_encryption，但 keydirectory 指向的 key/ 里确实有密钥
/// → 认定整盘加密，按 aes-xts-plain64 给出两种给硬件密钥的方式。
pub fn unnamed(entries: &[Entry]) -> Vec<(&Entry, Encryption)> {
    // 要求 dir.join("version") 或 dir.join("encrypted_key") 真实存在；
    // 返回 [(entry, wrapped=true), (entry, wrapped=false)]
}
```

- **wrappedkey_v0**：keymint 的 `convertStorageKeyToEphemeral` 把密钥转成
  硬件可用的形式（对应这台机器的 `inlinecrypt_optimized` 与 ICE）。
- **裸 key**：把解出来的 64 字节 XTS key 直接交给 dm。

**（2）`crates/skyward-crypto/src/data.rs`：逐个尝试并验证**

```rust
let said = encryption::whole(entries)?;                 // 表里写了就照做
let tries = match &said {
    Some((entry, encryption)) => vec![(*entry, encryption.clone())],
    None => encryption::unnamed(entries),               // 没写就推断
};
```

每次尝试：

1. `storage_key()` 读 `/metadata/vold/metadata_encryption/key`，
   用 keymint 解开（`Unwrap::Hardware`），必要的话再 `ephemeral_storage_key()`。
2. `dm::create("userdata", [target(...)], false)` — 参数与 AOSP vold 一致：

   ```
   default-key aes-xts-plain64 <key> 0 /dev/block/sdc92 0
     <n> allow_discards sector_size:4096 iv_large_sectors [wrappedkey_v0]
   ```

   分区长度按 8 个 512 字节扇区（4096）向下取整。
3. **验证**：用 blkid 读一下新 dm 设备，只有读出来的文件系统是 fstab 为
   `/data` 声明过的（f2fs）才算成功；不对就 `dm::remove` 掉换下一种。
4. 两种都失败时，报错里带每种方式的失败原因。

**（3）`crates/skyward-block/src/probe.rs`：失败时给足信息**

```rust
/// 挂载失败时记下：路径指向哪里、多大、f2fs 魔数（偏移 1024）、
/// ext4 魔数（偏移 1080）。
pub fn describe(device: &Path, holds: Option<&str>) -> String
```

日志长这样：

```
the phone's table has /dev/block/by-name/userdata as f2fs for /data, mounted with ...,
and /dev/block/by-name/userdata leads to /dev/block/sdc92, 492318982144 bytes（480780256 KiB）,
which blkid says holds ..., the f2fs mark at 1024 reads 0x..., the ext4 mark at 1080 reads 0x...
```

一眼就能区分三种情况：**分区找错**（指向整个 LUN / 尺寸不对）、
**文件系统不是表里写的那个**（ext4 魔数命中）、**整块加密**（两个魔数都随机）。

---

## 3. 代码改动清单

| 提交 | 文件 | 作用 |
|---|---|---|
| `4ef74cf` | `crates/skyward-pack/src/assemble.rs` | 剥掉自带属性表里的 build 版本，让装好的系统说了算 |
| `0863bc2` | `crates/skyward-programs/src/script.rs`、`phone.rs`、`crates/skyward/src/keys.rs` | 支持 `/* */`；单个 rc 读不动不再中止整机；记录被跳过的脚本与钥匙程序 |
| `b5ef67d` | `crates/skyward-pack/recovery/init.rc` | binder 先挂再起 servicemanager；身份对齐厂商；`stdio_to_kmsg`；`write /sys/fs/selinux/enforce 0`；去掉重复 import |
| `e6ec303` | `crates/skyward-crypto/src/encryption.rs`、`data.rs`、`crates/skyward-block/src/probe.rs` | 推断未声明的整盘加密；wrapped/裸 key 两种尝试 + 读验证；失败时输出取证信息 |

---

## 4. 验证方法

1. 刷入镜像后进入 recovery，解锁一次；
2. 日志（`/metadata/skyward` 或界面导出）中应出现：

   ```
   the service directory is told of 184 of the phone's own services
   for the phone's keys: start ...keymint... / ...gatekeeper... / ...boot-service...
   1 of the secure world agreed on the key it signs its notes with
   ```

3. 解锁成功后 `/data` 可读，`/sdcard` 能显示，备份/文件传输可用；
4. 若失败，日志会明确给出卡在哪一步（见附录）。

**结论**：四个 bug 修完后，本机解密通过，界面可正常解锁并访问 `/data`。

---

## 5. 经验与后续风险

**做对的几件事**

- 每一层失败都先读**内核日志**而不是只看界面提示：`init:` 开头是 init 的，
  `avc:` 是 SELinux 的，`F2FS-fs` 是文件系统的，`udc/UDC core` 是 USB gadget 的。
- 用「能不能自证」的方式写修复：能读到期望的文件系统才算成功，
  而不是相信某个属性说成功。
- 失败信息里带上**取证数据**（符号链接指向、大小、魔数），
  让下一次只需一次刷机就能定位。

**遗留风险 / 未覆盖**

1. 整盘加密的 cipher 目前**硬编码为 `aes-256-xts`**（`Encryption::unnamed`）。
   如果遇到用 `adiantum` 的机器，需要扩一张表；两种方式都失败时日志会写明。
2. wrappedkey_v0 依赖 keymint 的 `CONVERT_STORAGE_KEY_TO_EPHEMERAL`。
   Trustonic 这台机器支持；不支持的机器会自动退到裸 key 方式。
3. `/metadata` 必须是**只读挂载**就够（密钥只读），
   写设置/日志时才临时 remount rw。
4. 只支持「表里声明」或「keydirectory 里确有密钥」两种来源；
   若某厂商两者都不满足（例如密钥放在别处），仍需单独适配。

---

## 附录：日志关键字对照表

| 日志 | 含义 | 下一步 |
|---|---|---|
| `init refused ro.build.version.release=...` | 属性被自带 prop 抢先设定 | 检查打包时是否剥掉 build 版本键 |
| `... begins no section, and no section has begun` | init 脚本语法解析失败 | 看该 rc 是否有 `/* */`、特殊指令 |
| `a script of the phone's is passed over` | 有脚本被跳过 | 确认被跳过的是否含 keymint/gatekeeper |
| `the other side is gone` | binder 对端已死 | 看 `init: Service 'servicemanager' ... signal 6` |
| `IKeyMintDevice/default is not running` | 钥匙服务没起 | 看 bring_up 是否在发布描述前中止 |
| `F2FS-fs (sdcXX): Magic Mismatch` | 读到的不是 f2fs | 用 `probe::describe` 的三个数据判断：分区错/文件系统错/整盘加密 |
| `mount ...: Invalid argument (os error 22)` | mount 参数或内容不对 | 结合上一条看 |
| `the phone keeps a key ... in either way it is given` | 两种 dm 方式都失败 | 按报错里的两种原因分别处理（key 解不开 / dm 表加载失败） |
