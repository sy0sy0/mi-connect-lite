# Windows 客户端（Rust + GPUI）

Windows 11 的 MiConnectLite 是 `apps/desktop-gpui` 下的纯 Rust 托盘应用：使用 [GPUI 0.3](https://crates.io/crates/gpui) 建立窗口，直接进程内调用 `crates/*` 的共享协议栈，没有 WebView、XAML 或子进程。构建、测试与界面实现见 [Windows 壳 README](../apps/desktop-gpui/README.md)。

## 功能

**发现、账号与互传**

- mDNS 发现与 WinRT BLE `FC66` 被动辅助扫描并行；结合 `peers.json` 历史缓存并发单播回退，支持设备 Pin 与手动 `IP:端口` 直连。
- 面板内嵌入小米 Passport 扫码登录、云端设备证书签发与同账号互认；`mcl login` / `cert-enroll` 等 CLI 共用同一 Rust 核心。
- 手机 → Windows 自动接收；Windows → 手机主动发送多文件或文件夹（递归展开并跳过隐藏文件与系统元数据）。支持自定义接收目录、传输记录和资源管理器 `/select` 精确定位。
- 面板拖拽发送；面板隐藏时从资源管理器或桌面拖起文件会弹出托盘快传小窗。发送框是面板内的文件选择与拖放入口。

**剪贴板与通知**

- 接入共享 `mc-core::clipboard` 的自动连接、指数退避重试、手动连接/断开与投屏互斥策略；Windows 后端负责 Win32 剪贴板读写及敏感格式标记判断。
- 剪贴板页展示本次运行最近 50 条同步日志与文本预览。当前只同步短文本（≤ 3072 字节）。
- 手机锁屏通知经 WinRT Toast 显示：启动时注册 AppUserModelID，设置页检测系统通知权限并支持跳转；点击通知直接打开对应应用的独立窗口。支持自定义订阅名单、短信验证码自动复制（带剪贴板排除标记）与运行时重新加载名单。

**妙享桌面（投屏）与手机相机**

- 主屏投屏、独立应用窗口、最近应用查询与手输 Android 包名、应用接力、跨端文件拖拽，以及四档 16px 对齐的独立应用显示密度。
- H.264 使用系统自带 Media Foundation H.264 解码器；HEVC 使用已安装的 Media Foundation HEVC MFT。启动投屏、独立应用、接力或手机相机时自动检测 HEVC 能力，缺失时提供 Microsoft Store 一键安装入口。
- 正常投屏路径由 `ID3D11VideoProcessor` 将解码得到的 NV12 纹理缩放、转换后直接呈现到归属于投屏窗口的**穿透覆盖窗口** DXGI 交换链：不经过 CPU 回读、BGRA 转换或 GPUI 纹理上传。覆盖窗口不可用或颜色矩阵不支持时自动回退到 CPU 管线；手机相机预览走独立的 `RenderImage` 路径。
- 音频通过 Media Foundation 解码 AAC-LC / S16LE PCM 后由 Win32 `waveOut` 播放，只调本机音量；默认 100%，设置页可调 0–100%。
- 底部 54px dock 集中提供返回、主页、多任务、本机音量/静音、显示密度与置顶（`HWND_TOPMOST`），没有顶部工具栏。支持左键触控/右键返回/滚轮、键盘与 IME、`Ctrl+V` 粘贴、`Alt+方向键` 导航、`Ctrl+滚轮` 离散缩放、Precision Touchpad 连续滚动与双指捏合。
- 跨端文件拖入主屏或独立应用窗口走 `ProtoDrag` + `synergy` 传流；手机拖出文件保存到接收目录并可定位。跨端解锁使用 Windows Hello（`UserConsentVerifier`）与本机 CNG 持久化的 RSA-2048 身份。
- 手机相机支持前后镜头切换、水平镜像、自动 / 9:16 竖屏裁切 / 16:9 横屏、旋转 90° / 重置和置顶，并可开启 `127.0.0.1` 的本地 HTTP MPEG-TS 流供 OBS 媒体源拉取。

**系统集成与资源占用**

- Win32 托盘常驻、Win11 Fluent 风格自绘面板、浅/深主题、DPI 自适应，面板关闭收起到托盘；登录时自动启动写 `HKCU\...\Run\MiConnectLite`。
- 应用内编辑本机广播名称、手动直连地址、独立应用包名与音量；周期检查 GitHub Release；运行日志写入 `%LOCALAPPDATA%\MiConnectLite\miconnectlite.log`（2 MiB 轮转）。
- 投屏/相机窗口关闭时解码器释放 D3D11 缓存并请求 DXGI 回收驱动缓存；最后一个媒体窗口关闭、面板关闭或应用启动完成后，在没有可见面板/快传小窗且无活动媒体时回收空闲工作集。主投屏路径跳过每帧 CPU 转色，并在有新访问单元排队时跳过过期画面的昂贵转换。

## 设备身份

同账号连接成功后，当前地址会受到保护，避免后台扫描覆盖正在使用的连接。连接断开、连接失败或系统唤醒后会解除该保护；手机更换 Wi-Fi 地址或互传端口时，下一轮发现会更新连接目标并自动重连。地址变化会写入日志，无需退出客户端来清除旧地址。

Windows 与 macOS 都通过 `mc_proto::platform::lyra_device_type()` 上报 `14`（`TYPE_COMPUTER`）。Windows 的 hardware / model / OS 字段仍为 `Windows`、`Windows PC` 等平台信息，但手机「小米互传」卡片按 `device_type` 在本地选择标题与图标，因此仍会显示「我的 MacBook」及苹果电脑图标；无法通过广播名称自定义。只有通知同步使用的 Mesh 帧是例外，使用 `TYPE_PAD (2)` + `NotificationTrans`。投屏/相机打开前会暂停同账号 Mesh，关闭最后一个媒体窗口后自动重连并恢复通知订阅。详见 [小米互传设备卡片：名称、图标与设备类型](mishare-device-identity.md)。

壳启动默认保留已签发的稳定 DID；自动重签只在显式设置 `MCL_AUTO_MIGRATE_IDENTITY` 时执行。需要重新签发证书时，请重新登录或运行 `mcl cert-enroll --force`。

## 与 macOS 的平台差异

| 项目 | macOS | Windows |
| --- | --- | --- |
| 界面 | Rust + SwiftUI / AppKit 菜单栏应用 | Rust + GPUI / Win32 托盘应用，自绘 Win11 Fluent 控件 |
| 视频输出 | VideoToolbox 解码并显示 | Media Foundation 解码，主投屏走 D3D11 VideoProcessor 穿透覆盖窗口；异常时回退 CPU |
| HEVC | 系统 VideoToolbox 支持 | 需系统已安装的 Media Foundation HEVC MFT（OEM HEVC 视频扩展或显卡 MFT） |
| 音频 | Core Audio | Media Foundation 解码 + Win32 `waveOut` |
| OBS 相机桥接 | 可直推 OBS Virtual Camera，也可开本地 HTTP MPEG-TS | 只提供本地 HTTP MPEG-TS，供 OBS 媒体源拉流 |
| 触控板手势 | 支持触控板多指手势与全局三指接管（需辅助功能 / 输入监控权限） | Precision Touchpad 连续滚动、双指捏合与 `Alt+方向键`；无驱动时不能全局接管系统三指手势 |
| 全局快传 | 顶部悬浮拖拽发送框 | 托盘快传小窗仅在从资源管理器或桌面拖起文件时自动弹出；浏览器或第三方文件管理器不会自动触发 |

## 运行要求与数据位置

- Windows 11（x86_64），不需要 WebView2。H.264 由系统自带解码器处理；HEVC 场景需要可用的 Media Foundation HEVC 解码器。
- 首次运行可能触发 Windows 防火墙弹窗。需要放行 UDP 5353（mDNS）以及 KCP / Express / 二级通道使用的动态 UDP/TCP 端口；可在管理员终端运行 [防火墙放行脚本](../tools/windows/setup-firewall.ps1)。建议网络配置为「专用网络」。
- `%APPDATA%\MiConnectLite\settings.json`：界面设置。
- `%APPDATA%\mcl\peers.json`：历史设备缓存；`%APPDATA%\mcl\notification-apps.json`：通知订阅名单。
- `%APPDATA%\mcl\trust_rsa.key`：Windows Hello 跨端解锁的 CNG RSA-2048 私钥。
- `%APPDATA%\mcl\config.toml`、`account.json`、`identity.json`、`device.key`：CLI 配置、扫码登录凭据、设备证书身份和匿名设备密钥。这些路径固定解析到每用户 Roaming 目录，不依赖进程的当前工作目录；从资源管理器或登录自启启动时位置一致。
- 旧版曾把最后三项写到当前目录的 `.config\mcl\`（如便携目录 `MiConnectLite.exe` 旁）。新版首次启动会一次性导入同一账号的旧凭据到 `%APPDATA%\mcl\` 并写入 `.legacy-storage-migrated` 标记，旧文件保留作备份但不再读写；之后退出登录不会把旧凭据重新导入。
- `%LOCALAPPDATA%\MiConnectLite\miconnectlite.log`：运行日志（2 MiB 轮转）。
- 登录时自启只写 Run 键，没有守护进程式的自动重启；需要常驻时由托盘壳自身保持运行。

## 构建与验证

Release 构建由 GitHub Actions 的 `Release MiConnectLite` 工作流在 `windows-latest` 上完成：校验发布版本与两个 `Cargo.toml` 一致，执行 `apps/desktop-gpui/build.ps1 -Release`、产物校验与打包，并尝试离屏截图冒烟；标签发布不运行完整的 fmt / clippy / 测试套件，也不随普通推送自动触发。推送 `v*` tag 时，Windows x86_64 压缩包和 macOS arm64 / x86_64 压缩包一起发布到 GitHub Release，Release 说明取自根目录 [CHANGELOG.md](../CHANGELOG.md) 的对应版本章节；发布前会统一校验文件的换行并验证全部 SHA-256。手动触发只上传工作流 artifact。完整检查在本地通过 `gate.ps1` / `scripts/check-structure.sh` 执行，命令见 [Windows 壳 README](../apps/desktop-gpui/README.md)。
