# 签名指南（ThinkpadFnCtrl.sys）

CI 产出的 `ThinkpadFnCtrl.sys` **未签名**（WDK 工程里 `SignMode=Off`）。64 位 Windows 默认要求内核驱动具有受信任的签名才能加载；本项目只需要签 `ThinkpadFnCtrl.sys` 这一个文件（非 PnP 服务，无 INF / CAT 包）。托盘 exe 不需要签名（可选地做代码签名避免 SmartScreen 提示）。

下面按使用场景给出两种路线。命令中的证书路径、口令请替换为你自己的。

---

## 路线 A：个人测试机 — 测试签名（testsigning）

适合自己一台 X12 20UV 验证功能。要求：**关闭 Secure Boot**，然后开启测试模式并重启（桌面右下角会出现“测试模式”水印）。

1. 以管理员身份打开 PowerShell，创建自签名测试证书：

   ```powershell
   $cert = New-SelfSignedCertificate `
       -Type CodeSigningCert `
       -Subject "CN=ThinkpadFnCtrl Test Signing" `
       -CertStoreLocation "Cert:\CurrentUser\My" `
       -KeyUsage DigitalSignature `
       -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3","2.5.29.19={text}")
   $cert.Thumbprint
   ```

2. 把证书公钥安装到本机受信任存储（管理员 PowerShell）：

   ```powershell
   $cert = Get-ChildItem Cert:\CurrentUser\My | Where-Object Subject -eq "CN=ThinkpadFnCtrl Test Signing"
   Export-Certificate -Cert $cert -FilePath "$env:TEMP\fnctrl-test.cer" | Out-Null
   Import-Certificate -FilePath "$env:TEMP\fnctrl-test.cer" -CertStoreLocation Cert:\LocalMachine\Root | Out-Null
   Import-Certificate -FilePath "$env:TEMP\fnctrl-test.cer" -CertStoreLocation Cert:\LocalMachine\TrustedPublisher | Out-Null
   ```

3. 用 `signtool.exe`（Windows SDK 自带，通常在 `C:\Program Files (x86)\Windows Kits\10\bin\<ver>\x64\signtool.exe`）签名：

   ```powershell
   signtool sign /fd SHA256 /sha1 <上一步的 Thumbprint> /v ThinkpadFnCtrl.sys
   ```

   如需带时间戳：加 `/tr http://timestamp.digicert.com /td SHA256`（测试签名可省略）。

4. 开启测试模式并重启：

   ```powershell
   bcdedit /set testsigning on
   shutdown /r /t 0
   ```

5. 重启后管理员运行 `install.ps1`。验证：

   ```powershell
   sc query ThinkpadFnCtrl          # STATE 应为 RUNNING
   fltmc                            # 与本驱动无关，可忽略
   ```

   若失败，看 `sc start ThinkpadFnCtrl` 的错误码（577 = 签名不受信任；检查是否已重启、Secure Boot 是否关闭、证书是否在 LocalMachine 的 Root 与 TrustedPublisher 中）。

6. 结束测试后可关闭测试模式（管理员）：`bcdedit /set testsigning off` 并重启；`install.ps1` 卸载。

> 测试签名只适合本机验证。给别的机器使用，每台机器都要导入你的测试证书并开启 testsigning，或者走路线 B。

---

## 路线 B：长期使用 / Secure Boot 开启 — 正式内核签名

Windows 10/11 x64 在启用 Secure Boot 或 HVCI（内存完整性）时，内核驱动需要：

- **Microsoft 证明签名（Attestation Signing）**：在 Microsoft Partner Center / Hardware Dev Center 注册（需 EV 代码签名证书），对 `.sys` 做 WHQL/attestation 提交，微软会返回已签名的驱动（会生成 `.cat`，但本项目的非 PnP 服务只需要签过名的 `.sys` 本身；若用 `inf2cat` 生成 cat 也可只取 `.sys`）。
- 或者使用**交叉签名证书**（legacy cross-signed，较老的 EV/OV 证书链到 Microsoft cross-certificate），在未开启 Secure Boot 的机器上可用 `signtool sign /ac cross.cer ...` 直接加载；**开启 Secure Boot 的机器仍要求微软签名 / WHQL**。

一般流程（拿到 EV 证书 / Partner Center 之后）：

1. 用 EV 证书对 CI 产出的 `ThinkpadFnCtrl.sys` 做本地签名（仅提交前预处理，最终以微软返回的签名为准）：

   ```powershell
   signtool sign /fd SHA256 /f mycert.pfx /p <口令> /tr http://timestamp.digicert.com /td SHA256 /v ThinkpadFnCtrl.sys
   ```

2. 在 Partner Center 的 “Driver signing” 中创建 submission（attestation），上传由该 `.sys` 打包的 `.cab`（可用 `makecab` / `inf2cat` 方式，或按 Partner Center 的驱动提交要求），等待微软签名完成后下载签过名的 `ThinkpadFnCtrl.sys`。
3. 用微软返回的 `ThinkpadFnCtrl.sys` 替换 `dist\` 中的未签名文件，再运行 `install.ps1`。

验证内核签名：

```powershell
signtool verify /kp /v ThinkpadFnCtrl.sys
```

> 注意：微软签名流程、证书要求和 Secure Boot 策略会随时间变化，请以 Microsoft Learn 的 “Kernel mode code signing policy / Driver signing” 当前文档和 Partner Center 页面为准（检索关键词：Kernel mode code signing policy、Attestation signing、Hardware Dev Center）。本文只给出本项目侧的接入点。

---

## 关于托盘程序

`ThinkpadFnCtrlTray.exe` 是普通用户态程序，**无需**内核签名；不签名也可以运行（首次运行可能触发 SmartScreen 提示）。如需一并签名：

```powershell
signtool sign /fd SHA256 /f mycert.pfx /p <口令> /tr http://timestamp.digicert.com /td SHA256 /v ThinkpadFnCtrlTray.exe
```

## 常见错误

| 现象 | 原因 / 处理 |
| --- | --- |
| `sc start` 返回 577（Windows cannot verify the digital signature） | `.sys` 未签名、签名证书不在信任存储、或未开启 testsigning / 没有微软签名 |
| 开启 Secure Boot 后测试签名驱动不加载 | Secure Boot 会拒绝测试签名；改用路线 B 或关闭 Secure Boot |
| 更换签名后服务仍是旧驱动 | 先 `sc stop ThinkpadFnCtrl`，覆盖 `%SystemRoot%\System32\drivers\ThinkpadFnCtrl.sys`，再 `sc start`；必要时重启 |
| 卸载后重装报服务已存在 | 重新运行 `uninstall.ps1` 后再装，或 `sc delete ThinkpadFnCtrl` |
