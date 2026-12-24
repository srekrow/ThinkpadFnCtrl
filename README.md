# ThinkpadFnCtrl — ThinkPad X12 Detachable 的 Fn / Ctrl 互换

驱动级、无主界面、低占用：在 Windows 上把 **ThinkPad X12 Detachable Gen 1（20UV）** 可拆卸键盘的 Fn 键与左下角 Ctrl 键功能互换。内核驱动 `ThinkpadFnCtrl.sys` 负责下发键盘厂商 HID 报告并在键盘重连 / 重启 / 休眠恢复后自动重放，托盘程序 `ThinkpadFnCtrlTray.exe` 只提供任务栏图标与右键开关。

- 目标机型：ThinkPad X12 Detachable Gen 1（20UV），键盘 `USB\VID_17EF&PID_60FE`
- 驱动：C / WDK，WDM 非 PnP 内核服务（不需要 INF / CAT，只签 `.sys` 即可）
- 托盘：Rust，**零第三方 crate**，手写 Win32 FFI，静态 CRT，LTO，无后台线程 / 无轮询
- 构建：全部通过 GitHub Actions（`windows-2022` 自带 WDK + MSBuild + Rust）
- 签名：**构建产物未签名**，由你完成；见 [SIGNING.md](SIGNING.md)

> 说明：本 README 中涉及的协议细节来自社区已公开的抓包与实现（见文末“参考来源”），并已标注为“社区逆向结论”；硬件行为以你自己的 X12 实测为准。

---

## 1. 为什么不是“键盘过滤驱动”

很多人第一反应是写 `kbfiltr` 这类键盘类过滤驱动，在 `KEYBOARD_INPUT_DATA` 里交换 `0x1D`（左 Ctrl）和 Fn 的扫描码。但这台机器上**做不到**：

- ThinkPad 的 Fn 键由键盘控制器 / EC 固件消费，**不以标准扫描码进入 Windows 键盘栈**；`kbdclass` / `i8042prt` 过滤驱动看不到“Fn 按下”这个事件。Linux 侧也有相同结论：Fn 只在“单独按下且不组合其他键”时才会以 `E0 63` 之类的伪键码出现，Fn+字母组合不会把裸 Fn 送给系统（见参考来源 4、5）。
- X12 Detachable 的键盘本身是一个 **USB HID 设备**（`17EF:60FE`）；它在固件里处理 Fn 逻辑。联想的官方切换方式（Vantage / Keyboard Manager）是向该键盘发送一条**厂商自定义 HID 输出报告**，键盘固件收到后自己交换 Fn / Ctrl 的物理行为（见参考来源 1、2、3）。
- 因此本项目的“驱动级”实现是：**内核驱动直接与键盘的 HID 集合通信，发送这条输出报告**，而不是挂在键盘输入栈上改扫描码。这样既符合 X12 的实际机制，也能在键盘重连后自动重新下发（该设置在社区记录中会在拔插 / 重启后复位，见参考来源 1）。

## 2. 协议（ThinkPad X12 Detachable Gen 1，20UV）

社区逆向得到的结论（参考来源 1、2、3）：

| 项目 | 值 |
| --- | --- |
| USB VID / PID | `0x17EF` / `0x60FE`（Lenovo ThinkPad X12 Detachable Keyboard） |
| 目标 HID 集合 | 优先 `MI_01&Col06`，其次其它 `MI_01` 集合，输出报告长度 ≥ 3 的集合 |
| 输出报告 | Report ID `0x09`，第 2 字节命令 `0xB4`，第 3 字节：`0x01` = 正常，`0x02` = 互换 |
| 线缆上的实际请求 | `URB_FUNCTION_CLASS_INTERFACE`，setup `21 09 09 02 01 00 03 00`（HID SET_REPORT / Output），数据 `09 B4 01` 或 `09 B4 02` |

- 普通模式报告：`09 B4 01`（`eliezerlp` 脚本中 `normal -> 0x01`；`usb.pdml` 抓包中出现 `09b401`）
- 互换模式报告：`09 B4 02`（`manueljaeckle` 的 C 代码数据 `{0x09, 0xB4, 0x02}`；`usb.pdml` 抓包中出现 `09b402`）
- 该协议目前**只确认适用于 X12 Detachable Gen 1 键盘**；驱动通过 VID/PID 严格限定 `17EF:60FE`，不会影响其它键盘。

## 3. 架构

```
┌─────────────────────────────┐        IOCTL (\\.\ThinkpadFnCtrl)        ┌──────────────────────────────┐
│ ThinkpadFnCtrlTray.exe      │ ───────────────────────────────────────▶ │ ThinkpadFnCtrl.sys (kernel)  │
│ Rust 托盘程序（仅 UI/开关） │ ◀─────────────────────────────────────── │ 状态机 / 持久化 / 重试       │
└─────────────────────────────┘        FNC_STATUS (32 字节)              └──────────────┬───────────────┘
                                                                                          │ HID IOCTL
                                                                                          │ (SET_OUTPUT_REPORT 09 B4 01/02)
                                                                                          ▼
                                                                            ┌──────────────────────────────┐
                                                                            │ X12 键盘 HID 集合 (Col06)    │
                                                                            │ VID 17EF / PID 60FE          │
                                                                            └──────────────────────────────┘
```

### 3.1 内核驱动 `ThinkpadFnCtrl.sys`

- 非 PnP（legacy）内核服务，`DriverEntry` 直接创建设备 `\Device\ThinkpadFnCtrl` 与符号链接 `\DosDevices\ThinkpadFnCtrl`（用户态路径 `\\.\ThinkpadFnCtrl`）；设备安全描述符使用 WDK 预定义 SDDL（SYSTEM / 管理员完全控制，普通用户可读写，托盘无需提权即可切换）。
- 持久化：期望状态保存在 `HKLM\SYSTEM\CurrentControlSet\Services\ThinkpadFnCtrl\Parameters\SwapEnabled`（`REG_DWORD`，0/1）。
- 设备监听：`IoRegisterPlugPlayNotification(EventCategoryDeviceInterfaceChange, …GUID_DEVINTERFACE_HID…)` 监听 HID 接口到达/移除；只对名称含 `VID_17EF` 且 `PID_60FE` 的接口信号唤醒工作线程。
- 下发流程（全部在 PASSIVE_LEVEL）：
  1. `IoGetDeviceInterfaces(&GUID_DEVINTERFACE_HID)` 枚举当前 HID 接口，按名称筛选目标键盘；
  2. 按优先级（`MI_01&Col06` → 其它 `MI_01` → 其它）逐个尝试；
  3. `ZwCreateFile` 打开集合（先 `GENERIC_READ|GENERIC_WRITE`，失败再 `GENERIC_WRITE`，共享读写）；
  4. `IOCTL_HID_GET_COLLECTION_INFORMATION` 校验 `VendorID=0x17EF / ProductID=0x60FE`；
  5. `IOCTL_HID_GET_COLLECTION_DESCRIPTOR` 取预解析数据（非分页池），`HidP_GetCaps` 取 `OutputReportByteLength`（要求 3..4096）；
  6. 构造 `[0x09, 0xB4, 0x01 或 0x02, 0…]`，`IOCTL_HID_SET_OUTPUT_REPORT` 下发；
  7. 成功即记录 `AppliedState = 当前期望状态`；关闭句柄，释放缓冲。
- 自动重放：键盘到达/移除回调 → 唤醒工作线程 → 带重试地下发（最多 8 次，每次间隔 200 ms），覆盖“刚插入时设备尚未就绪”的瞬时失败；`IOCTL_FNC_REAPPLY` 也可由托盘在休眠恢复时触发；服务 `start= auto` 开机即加载并应用已保存状态。
- 状态查询（`GET_STATUS`）会即时枚举接口刷新 `KeyboardPresent`；键盘不在时 `AppliedOk=0`、`AppliedState=UNKNOWN`、`LastStatus=STATUS_DEVICE_NOT_CONNECTED`，但不改变期望状态——插上后自动生效。
- 资源占用：驱动仅 1 个空闲工作线程（`KeWaitForSingleObject` 等待事件，无轮询）+ 每次操作时的临时非分页缓冲；空闲时无定时器、无 DPC。

### 3.2 托盘程序 `ThinkpadFnCtrlTray.exe`

- 单个隐藏顶层窗口（不显示界面、不在任务栏占位）+ `Shell_NotifyIconW` 托盘图标，标准消息循环；无子进程、无后台线程、无网络。
- **右键菜单**：`互换 Fn 与 Ctrl`（带勾选 / 灰显）、状态行（驱动/键盘/生效状态）、`退出`。
- 图标：自绘 16×16 像素风键帽（按系统小图标尺寸缩放）——灰色 `F` = 未开启 / 驱动未运行，蓝色 `C` = 互换已开启。
- 低开销：默认**零轮询**；仅在鼠标悬停图标（节流 1.5 s）、打开右键菜单、切换、以及系统休眠恢复时查询状态并刷新图标/提示。
- 自动恢复：收到 `WM_POWERBROADCAST`（`PBT_APMRESUMEAUTOMATIC` / `PBT_APMRESUMESUSPEND`）时发送 `IOCTL_FNC_REAPPLY`；Explorer 重启（`TaskbarCreated`）时自动重新添加图标。
- 单实例：命名互斥量 `Local\ThinkpadFnCtrlTrayMutex`。
- 命令行模式（供脚本 / 自检，不显示托盘窗口）：
  - `--status`、`--on`、`--off`、`--toggle`、`--reapply`、`--version`、`--help`
  - 退出码：`0` 成功；`2` 无法打开驱动设备；`3` 驱动 IOCTL 失败；`64` 未知参数。

### 3.3 用户态 / 内核态接口

定义在 [`shared/thinkpad_fnctrl_ioctl.h`](shared/thinkpad_fnctrl_ioctl.h)，Rust 侧在 `app/src/lib.rs` 中镜像并用单元测试锁定数值：

| IOCTL | 值 | 输入 | 输出 |
| --- | --- | --- | --- |
| `IOCTL_FNC_GET_STATUS` | `0x00222000` | 无 | `FNC_STATUS` (32 B) |
| `IOCTL_FNC_SET_SWAP` | `0x00222004` | `ULONG` 0/1 (4 B) | `FNC_STATUS` (32 B) |
| `IOCTL_FNC_REAPPLY` | `0x00222008` | 无 | `FNC_STATUS` (32 B) |

`FNC_STATUS`（8 × `ULONG`，共 32 字节）：`Size`、`Version`、`SwapEnabled`（期望状态）、`KeyboardPresent`、`AppliedOk`、`AppliedState`（`0xFFFFFFFF` = 未知）、`LastStatus`（NTSTATUS 原始位）、`Flags`。

## 4. 仓库结构

```
thinkpad-fnctrl/
├─ .github/workflows/build.yml         # GitHub Actions：WDK 驱动 + Rust 托盘 + 测试 + 打包/Release
├─ driver/
│  ├─ ThinkpadFnCtrl.vcxproj           # WDK 工程（WDM，x64，SignMode=Off）
│  └─ driver.c                         # 内核驱动全部源码
├─ shared/thinkpad_fnctrl_ioctl.h      # 内核/用户态共享协议定义
├─ app/
│  ├─ Cargo.toml / Cargo.lock
│  ├─ .cargo/config.toml               # 静态 CRT
│  └─ src/{main.rs, lib.rs}            # 托盘 + CLI + 自绘图标 + 单元测试（无第三方依赖）
├─ scripts/{install.ps1, uninstall.ps1} # 管理员安装 / 卸载脚本
├─ docs/                               # （无）说明见 README.md / SIGNING.md
├─ README.md / SIGNING.md / LICENSE
```

## 5. 构建（GitHub Actions）

推送到 `main`、提交 PR、推送 `v*` 标签或手动 `workflow_dispatch` 都会触发 `.github/workflows/build.yml`：

1. `windows-2022` + `microsoft/setup-msbuild@v2`：`msbuild driver\ThinkpadFnCtrl.vcxproj /p:Configuration=Release /p:Platform=x64`（使用 runner 自带 WDK，`SignMode=Off`，产出未签名 `.sys`）；
2. `dtolnay/rust-toolchain@stable`：`cargo test --locked --target x86_64-pc-windows-msvc`（7 项单元测试）；
3. `cargo build --release --locked --target x86_64-pc-windows-msvc`（`opt-level="z"` + LTO + `panic=abort` + `strip` + 静态 CRT）；
4. 组装 `dist/`（`ThinkpadFnCtrl.sys`、`ThinkpadFnCtrlTray.exe`、`install.ps1`、`uninstall.ps1`、`README.md`、`SIGNING.md`），上传 artifact `ThinkpadFnCtrl` 与 zip `ThinkpadFnCtrl-zip`；打 `v*` 标签时自动创建 GitHub Release 并附加这些文件。

本地构建（可选）：需要 Visual Studio + WDK（`WindowsKernelModeDriver10.0` 工具集）与 Rust stable：

```powershell
msbuild driver\ThinkpadFnCtrl.vcxproj /p:Configuration=Release /p:Platform=x64
cd app
cargo test
cargo build --release --target x86_64-pc-windows-msvc
```

## 6. 安装与使用

> 先完成签名，否则内核服务无法启动（`sc start` 报 577 / 拒绝访问类错误）。签名方法见 [SIGNING.md](SIGNING.md)。

1. 从 Actions 的 `ThinkpadFnCtrl` artifact（或 Release 的 `ThinkpadFnCtrl.zip`）解压得到 `dist/` 下的文件；
2. 用**管理员身份**打开 PowerShell，在解压目录执行：
   ```powershell
   powershell -ExecutionPolicy Bypass -File .\install.ps1
   ```
   脚本会：复制 `ThinkpadFnCtrl.sys` 到 `%SystemRoot%\System32\drivers\`；创建内核服务 `ThinkpadFnCtrl`（`start= auto`）；在 `Parameters` 写入默认 `SwapEnabled=0`（升级时保留原值）；启动服务；复制托盘程序到 `%ProgramFiles%\ThinkpadFnCtrl\` 并注册到 `HKLM\...\Run` 后启动；最后启动托盘图标。
3. 使用：任务栏出现键帽图标后，**右键 → “互换 Fn 与 Ctrl”** 勾选/取消即可。勾选后：
   - 键盘已连接：立即生效（发送 `09 B4 02`）；取消则立即恢复正常（`09 B4 01`）。
   - 键盘未连接：状态保存，下次连接自动下发。
   - 重启 / 重新吸附键盘 / 休眠恢复：驱动 / 托盘自动重放当前状态。
4. 卸载（管理员 PowerShell）：
   ```powershell
   powershell -ExecutionPolicy Bypass -File "$env:ProgramFiles\ThinkpadFnCtrl\uninstall.ps1"
   ```
   或直接使用解压目录中的 `uninstall.ps1`。会停止并删除服务、删除驱动文件、托盘程序和自启项。

命令行（可选）：

```powershell
& "$env:ProgramFiles\ThinkpadFnCtrl\ThinkpadFnCtrlTray.exe" --status
& "$env:ProgramFiles\ThinkpadFnCtrl\ThinkpadFnCtrlTray.exe" --toggle
```

## 7. 状态字段说明

| 字段 | 含义 |
| --- | --- |
| `SwapEnabled` | 期望并持久化的开关（0 关 / 1 开）；来自注册表 `Parameters\SwapEnabled`，由 `SET_SWAP` 更新 |
| `KeyboardPresent` | 当前枚举到的 HID 接口中是否存在 `VID_17EF&PID_60FE` |
| `AppliedOk` | 最近一次下发是否成功（`IOCTL_HID_SET_OUTPUT_REPORT` 返回成功） |
| `AppliedState` | 最近一次成功下发的状态（0/1），或 `0xFFFFFFFF`（未知/未下发） |
| `LastStatus` | 最近一次下发的 NTSTATUS 原始位（成功为 0；键盘不在为 `STATUS_DEVICE_NOT_CONNECTED`） |

## 8. 测试与验证情况

> 本节区分“已在当前环境验证”与“尚未在真机验证”的内容，避免把推断当事实。

**已验证：**

- GitHub Actions（`windows-2022`，运行 `51600528026`，提交 `0fea352`）构建通过：
  - MSBuild+WDK 产出 `ThinkpadFnCtrl.sys`：24,064 字节，PE32+（machine `0x8664`），subsystem Native，**无签名证书表**（`SignMode=Off`），导入表仅 `HIDPARSE.SYS`（`HidP_GetCaps`）与 `ntoskrnl.exe`；
  - Rust MSVC 产出 `ThinkpadFnCtrlTray.exe`：221,184 字节，PE32+ GUI，静态 CRT（导入表只有 `KERNEL32/USER32/SHELL32/GDI32/ntdll` 等系统 DLL）；artifact `ThinkpadFnCtrl` 与 `ThinkpadFnCtrl-zip` 均可下载。
  - 修复记录（均由 CI 日志暴露并已修正）：`hidpi.h` 需要先包含 `hidusage.h`；vcxproj 需 `DriverTargetPlatform=Windows Driver` 才会加载 WDK `km` 头文件路径；`FncInterfaceNotification` 中 `SymbolicLinkName` 是 `PUNICODE_STRING` 需用 `->`；共享头补充 `PFNC_STATUS`。
- `cargo test`：7 项单元测试在 CI 与本机均通过（IOCTL 数值与头文件一致、`FNC_STATUS`/`NOTIFYICONDATAW`/`WNDCLASSEXW`/`MSG`/`ICONINFO` 结构尺寸、状态解析校验、提示文本与状态行、图标缓冲生成、宽字符串转换）。
- 本机 Windows Server 2022 Datacenter（用于开发验证的虚拟机，非 X12 硬件）：
  - 托盘程序启动成功，任务栏出现灰色 `F` 键帽图标（见 `shots/tray1.png`、`shots/tray1_zoom.png`）；
  - 模拟鼠标右键点击图标，弹出菜单：`互换 Fn 与 Ctrl`（因驱动未安装而灰显）、`驱动未运行（请先安装驱动）`、`退出`（见 `shots/menu1.png`）；
  - 点击“退出”后进程退出干净；
  - CLI `--status` 在驱动未安装时返回退出码 2 并输出可读错误；`--version` 返回 0；
  - 进程内存（本地 MinGW/GCC release 构建，无驱动连接时）：私有内存约 2.1 MB，工作集约 8.8 MB；空闲 CPU 占用约 0%。CI 的 MSVC 构建体积为 221 KB（静态 CRT），未单独记录其运行时内存；
  - `install.ps1` / `uninstall.ps1` 已通过 PowerShell 5.1 语法解析。本机尝试实际执行 `install.ps1` 时，脚本完成了驱动/托盘文件复制，但在调用 `sc.exe` 注册服务一步被当前测试环境的程序黑名单拦截，因此**服务注册与启动分支未在本机实际执行**；测试产生的文件已手动清理（`System32\drivers\ThinkpadFnCtrl.sys` 与 `%ProgramFiles%\ThinkpadFnCtrl` 均已删除，未留下服务或 Run 项）。脚本中 `sc.exe` 命令行按标准语法编写，首次真机安装时请留意该步骤输出。
- 代码审查点：驱动所有阻塞调用（`Zw*`、`HidP_GetCaps`、`IoGetDeviceInterfaces`、注册表）均在 PASSIVE_LEVEL，使用 `KMUTEX` 串行化；缓冲区使用非分页池；卸载时先反注册通知、再停止并等待工作线程退出；托盘不持有句柄跨请求，驱动重启后自动恢复。另已修正 `FncBuildObjectPath` 对 `\\?\` / `\??\` 前缀的规范化（原实现会拼出重复前缀）。

**尚未验证（需要你的 X12 20UV 真机）：**

- 在真机上向 `MI_01&Col06` 发送 `09 B4 02` / `09 B4 01` 是否如社区资料所述立即交换 / 恢复 Fn 与 Ctrl；
- 在真机上（开启 testsigning 或正式签名后）驱动加载、`IoRegisterPlugPlayNotification` 收到到达/移除回调、以及重新吸附键盘 / 重启 / 休眠恢复后自动重放是否生效；
- 与 Lenovo Vantage / Keyboard Manager 同时使用时的相互影响（建议二选一，不要同时切换）。

## 9. 已知限制与注意事项

- **仅支持 `17EF:60FE`**（ThinkPad X12 Detachable Gen 1 键盘）。其它 ThinkPad 机型（尤其是内置键盘的 T/X 系列）的 Fn 机制不同，不适用本驱动；它们的 BIOS 通常自带 `Fn and Ctrl Key swap`，可直接在 BIOS / Lenovo Vantage / Lenovo Keyboard Manager 中设置，无需本工具（参考来源 4、6）。
- 协议是社区逆向结果，没有厂商文档；若键盘固件更新改变报告语义，可能需要调整 `shared/thinkpad_fnctrl_ioctl.h` 中的常量。
- 驱动不读取键盘当前真实交换状态（协议中未发现查询命令），只维护“期望状态”并在每次连接 / 手动切换时显式下发，因此请避免再用 Vantage 单独切换同一功能。
- 未签名驱动无法在默认策略的 64 位 Windows 上加载：要么用测试签名（`testsigning on`，桌面有水印，Secure Boot 需关闭），要么用受信任的正式/证明签名（见 [SIGNING.md](SIGNING.md)）。CI 产物刻意不签名。
- 安装脚本会修改 `%SystemRoot%\System32\drivers\`、内核服务、`HKLM\...\Run` 与 `%ProgramFiles%\ThinkpadFnCtrl\`；卸载脚本只删除上述自有内容。
- 托盘界面文字为简体中文；在非中文系统上只要字体回退正常即可显示，否则可自行修改 `app/src/lib.rs` 中的字符串后重新构建。

## 10. 参考来源

1. `manueljaeckle/thinkpad_x12_fn_switcher` — <https://github.com/manueljaeckle/thinkpad_x12_fn_switcher>（README 说明 X12 无 BIOS 切换选项、通过 Wireshark 抓取 Vantage 发送的包；`x12_fn_switcher.c` 给出 VID `0x17ef` / PID `0x60fe`、`wIndex=1`、数据 `{0x09, 0xB4, 0x02}`；并记录“默认在拔插键盘或重启后重置”）
2. `eliezerlp/thinkpad-x12-fn-switcher-windows` — <https://github.com/eliezerlp/thinkpad-x12-fn-switcher-windows>（PowerShell 脚本：`ReportId = 0x09`、`Command = 0xB4`、`swap -> 0x02` / `normal -> 0x01`；候选集合优先级 `MI_01&Col06` → `MI_01` → 其它；`HidD_SetOutputReport`）
3. `alexpdp7/lenovo-thinkpad-x12-detachable-gen1-swap-ctrl-fn-linux` — <https://github.com/alexpdp7/lenovo-thinkpad-x12-detachable-gen1-swap-ctrl-fn-linux>（`usb.pdml` 抓包：`URB_FUNCTION_CLASS_INTERFACE`，setup `21 09 09 02 01 00 03 00`，数据 `09 b4 01` 与 `09 b4 02`）
4. `superuser` 讨论 “Swapping the Fn and Ctrl Keys on a Lenovo ThinkPad Keyboard” — <https://superuser.com/questions/990561/swapping-the-fn-and-ctrl-keys-on-a-lenovo-thinkpad-keyboard>（Fn 在硬件 / 固件层被截获，BIOS 设置是传统方式）
5. Ubuntu bug #36601 / Debian `hotkey-setup` `ibm.hk` — <https://bugs.edge.launchpad.net/bugs/36601>、<https://sources.debian.org/src/hotkey-setup/0.1-17/ibm.hk>（ThinkPad 的 Fn 仅在单独按下时出现 `e05d` / `e063` 伪键码，不参与组合键）
6. Lenovo 支持文档 HT074187 “How to swap the function of the Fn and Ctrl keyboard keys” — <https://support.lenovo.com/au/en/solutions/ht074187-how-to-swap-the-fn-function-and-ctrl-control-keyboard-keys-in-bios>（官方 BIOS / Lenovo Keyboard Manager / Vantage 三种方式）
