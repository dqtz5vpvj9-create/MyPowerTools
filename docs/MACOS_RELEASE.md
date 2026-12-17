# macOS 发布

## 发布模型

macOS 版本沿用完整的 Platform Pack 与模块体系：

- Avalonia Shell 继续承担跨平台界面框架。
- Web Surface 在 Windows 使用 WebView2，在 macOS 使用原生 WKWebView。
- MyPowerTools 是菜单栏常驻应用：外层 bundle 与三个 helper bundle 都声明 `LSUIElement`（ServiceManager 用 `LSBackgroundOnly`），不占 Dock 图标，入口是 NSStatusItem。
- 桌面通知使用 UserNotifications，凭据保存在当前用户的本地加密文件中，常驻菜单使用 NSStatusItem，用户级服务与自启动使用 launchd。NSStatusItem 会显示 Codex 七天额度圆环与重置倒计时，成功后每五分钟刷新，读取失败后一分钟重试。
- 图片剪贴板在 macOS 使用 NSPasteboard，Paste Image 通过系统 `/usr/bin/ssh` 上传。
- `android-tools-suite` 的三个模块及其清单均保留在应用包内。
- `adb-forwarder`、`doubao-agent`、`paste-image`、`screenease`、`smartbird-thermostat` 作为完整模块包一同发布。
- 新建 macOS 用户状态时，Runner 写入 allowlist，只启用 `android-tools.notifications`。用户后续启用或停用其他模块时，该选择会持久化。

## 环境

- macOS 12 或更高版本
- .NET SDK 10
- PowerShell 7
- Node.js 20 或更高版本
- Xcode Command Line Tools

从 Git 仓库首次检出后，先生成仓库内使用的本地 SDK 包：

```powershell
pwsh ./scripts/build-sdk.ps1 -Configuration Release
```

## 生成应用包

### 极致省内存开发包

在 8 GiB Mac 上，设置首页的「极致省内存」默认开启。关闭、隐藏或最小化窗口 20 秒后，Shell 释放可重建的绘图缓存，保留页面、编辑状态和后台任务。窗口在 20 秒内恢复会取消回收。设置会保存到用户数据目录，GPU 缓存预算在下次启动时生效。

需要共享运行时的测试包时，在已同步的源码树中执行以下命令。实机验收按 [macOS 功耗验收](MACOS_POWER_ACCEPTANCE.md) 执行。

```powershell
pwsh ./scripts/publish-macos.ps1 -Architecture arm64 -Configuration Release -MemoryMode Extreme -Channel local -AllowUnsigned
```

`Standard` 保留常规独立运行时布局。`Extreme` 将 .NET 和 ASP.NET Core 10 的私有运行时各保留一份，位于 `Contents/Resources/dotnet-runtime`。发布脚本对原生库单独签名，包内程序通过相对路径定位这份运行时。使用 [微软支持的 macOS 版本](https://github.com/dotnet/core/blob/main/release-notes/10.0/supported-os.md) 做正式验收。安装前执行签名和布局验证，发布脚本自动调用 `scripts/verify-macos-memory-profile.ps1`。

极致版的工作站 GC、节省内存级别 9、关闭虚拟内存保留和共享运行时随包生效。界面开关只控制窗口缓存与隐藏后的回收。需要恢复标准运行时布局时，通过仓库脚本构建并安装 `-MemoryMode Standard` 包。请保留原有数据目录和用户启用的任务。

在 Mac 上完整构建极致版时，使用微软官方 .NET 10 SDK（验证版本 10.0.405）和 Xcode Command Line Tools。独立的 ServiceManager、Android 工具宿主和通知服务使用 .NET 10 NativeAOT，其余七个入口共享一份私有运行时。构建过程会检查原生程序的库路径，避免依赖构建机上的 Homebrew。托管交叉检查使用十个托管入口。构建机与目标架构相同时，签名后的完整包会自动执行 `scripts/verify-remote-notifications-macos-production.ps1`，使用隔离数据验证拉取、手动刷新、消息去重、服务接管和故障恢复。交叉构建要在目标 Mac 上补跑该脚本，传入 `-AppBundle <完整路径>`。隔离进程的占用单独记录，安装版仍需实测。

极致版的菜单栏由 Runner 托管。打开「内存占用」子菜单时才会读取本次安装及子进程的物理内存，按占用降序显示进程号。选择「退出界面，保留后台…」并确认后会丢弃未保存的输入，工具、快捷键和通知继续运行。需要保留输入时用 ⌘H 隐藏或最小化。设置中的「关闭窗口时退出界面进程」默认关闭。

Runner 对包内 Android gRPC 宿主使用所有者管道。正常空闲时子进程等待读取事件，Runner 异常退出时写端关闭，所属宿主随之退出。独立通知服务继续由 ServiceManager 管理。构建机通过 `python3 tests/macos/private-runtime-smoke.py artifacts/publish/macos-arm64/MyPowerTools.app` 检查 CLI 和隔离的空 gRPC 服务。

极致版在 Runner、Android 宿主和独立通知服务启动 35 秒后观察 6 秒的分配量。托管内存达到 8 MiB、期间分配少于 1 MiB、线程池无排队任务且 GC 处于普通模式时，执行一次压缩回收。繁忙时跳过，后续没有定时回收。

### 标准包

Apple Silicon：

```powershell
pwsh ./scripts/publish-macos.ps1 -Architecture arm64 -Configuration Release
```

Intel Mac：

```powershell
pwsh ./scripts/publish-macos.ps1 -Architecture x64 -Configuration Release
```

默认产物路径为：

```text
artifacts/publish/macos-arm64/MyPowerTools.app
artifacts/publish/macos-x64/MyPowerTools.app
```

脚本会发布 App、Shell、Runner、ServiceManager、RemoteNotifications.Service、`MyPowerTools.Cli`（`Contents/MacOS/Cli`）（图形在线安装器单独发布，见 [macOS 安装器](MACOS_INSTALLER.md)），把 Shell、Runner、ServiceManager 装配成嵌套 helper bundle，构建并签名 6 个生产模块包，构建 `libMptMacNative.dylib`，生成 `.icns`，刷新本地包签名，并按「先签 helper bundle、再签外层应用包」的顺序执行签名与校验。`-CodeSignIdentity` 可传入 Developer ID Application 身份；默认 `-` 使用 ad-hoc 签名。

Windows 主机可执行托管交叉发布检查：

```powershell
pwsh ./scripts/publish-macos.ps1 -Architecture arm64 -Configuration Release -SkipNativeBuild -SkipCodeSign
```

该模式用于 arm64/x64 托管包、模块目录和 Service Unit 清单验证；macOS 原生 dylib、`.icns` 与 codesign 结果需要 Mac 主机生成。

## Bundle layout

只有位于 `<bundle>.app/Contents/MacOS/<可执行文件>` 的进程才会被 `NSBundle.mainBundle` 解析成 bundle。拿不到 bundle identifier 时 `UNUserNotificationCenter` 不可用、Dock 与激活身份也是错的，所以 Shell、Runner、ServiceManager 各自打成嵌套 helper bundle：

```text
MyPowerTools.app
└── Contents
    ├── Info.plist                                   com.mypowertools.desktop / LSUIElement / CFBundleURLTypes
    ├── PkgInfo
    ├── Resources/MyPowerTools.icns
    └── MacOS                                        应用根目录
        ├── MyPowerTools                             启动器，外层 bundle 的 CFBundleExecutable
        ├── RemoteNotifications.Service              直接位于 MacOS 下，沿用外层 bundle 身份
        ├── libMptMacNative.dylib
        ├── modules/  schemas/  ServiceUnits/
        ├── Helpers
        │   ├── MyPowerTools Shell.app
        │   │   └── Contents
        │   │       ├── Info.plist  PkgInfo  Resources/MyPowerTools.icns
        │   │       └── MacOS/{MyPowerTools.Shell.Avalonia, libMptMacNative.dylib, 运行时文件}
        │   ├── MyPowerTools Runner.app
        │   │   └── Contents
        │   │       ├── Info.plist  PkgInfo  Resources/MyPowerTools.icns
        │   │       └── MacOS/{MyPowerTools.Runner, libMptMacNative.dylib, 运行时文件}
        │   └── MyPowerTools ServiceManager.app
        │       └── Contents
        │           ├── Info.plist  PkgInfo  Resources/MyPowerTools.icns
        │           └── MacOS/{MyPowerTools.ServiceManager, 运行时文件}
        ├── Shell/MyPowerTools.Shell.Avalonia         → 指向 helper 的相对符号链接
        ├── Runner/MyPowerTools.Runner                → 指向 helper 的相对符号链接
        └── ServiceManager/MyPowerTools.ServiceManager → 指向 helper 的相对符号链接
```

| bundle | identifier | 前台属性 | 可执行文件 |
|---|---|---|---|
| `MyPowerTools.app` | `com.mypowertools.desktop` | `LSUIElement` | `Contents/MacOS/MyPowerTools` |
| `MyPowerTools Shell.app` | `com.mypowertools.shell` | `LSUIElement` | `…/Contents/MacOS/MyPowerTools.Shell.Avalonia` |
| `MyPowerTools Runner.app` | `com.mypowertools.runner` | `LSUIElement` | `…/Contents/MacOS/MyPowerTools.Runner` |
| `MyPowerTools ServiceManager.app` | `com.mypowertools.servicemanager` | `LSBackgroundOnly` | `…/Contents/MacOS/MyPowerTools.ServiceManager` |

契约（OTA、安装脚本与任何改写应用包的流程都依赖这几条）：

- 应用根目录仍然是 `Contents/MacOS`。`modules`、`schemas`、`ServiceUnits`、启动器和 RemoteNotifications.Service 都在这一层，各进程也是从自己的目录向上走到这里。helper 因此嵌套在 `Contents/MacOS/Helpers` 而不是 `Contents/Helpers`。
- helper 可执行文件的相对路径固定为 `Contents/MacOS/Helpers/<Bundle>/Contents/MacOS/<可执行文件>`，bundle 名称带空格。
- `Contents/MacOS/<Host>/<可执行文件>` 是指向 helper 的相对符号链接，给仍按 Windows 扁平布局解析同级进程的调用方兜底。替换文件时要保留符号链接，不要覆盖成普通文件。
- 四个 `Info.plist` 的 `CFBundleShortVersionString` 与 `CFBundleVersion` 由 `publish-macos.ps1` 从 `version.json` 写入，值相同。
- `CFBundleURLTypes`（`mypowertools://`）只在外层 bundle 上声明。通知点击由 Runner 内的原生 delegate 调 `NSWorkspace openURL` 触发，经 Launch Services 回到启动器，再由启动器唤起 Shell。
- `libMptMacNative.dylib` 在 `Contents/MacOS`、Shell helper 和 Runner helper 中各放一份。`DllImport("MptMacNative")` 按加载它的可执行文件所在目录查找，复制一份比配 rpath 更稳：launchd 启动的进程会被 SIP 清掉 `DYLD_*` 环境变量。
- launchd plist 的 `ProgramArguments[0]` 指向 helper 里的真实可执行文件，不走符号链接；launchd label 与 helper 的 bundle identifier 同名。

## 安装

普通用户使用图形安装器：下载 Release 中的 `MyPowerTools-Installer-macos-arm64.zip`（Apple 芯片）或 `MyPowerTools-Installer-macos-x64.zip`（Intel），解压后双击「MyPowerTools Installer」，点击「安装 MyPowerTools」。不需要终端、.NET 或 PowerShell。首次打开的放行步骤、更新方式和开发者说明见 [macOS 安装器](MACOS_INSTALLER.md)。

开发者也可以在 Mac 上执行脚本安装：

```powershell
pwsh ./scripts/install-macos.ps1
```

安装脚本会按 Mac 机器架构选择 arm64 或 x64 产物。默认安装到 `~/Applications/MyPowerTools.app`，数据保存到 `~/Library/Application Support/MyPowerTools`。安装脚本注册 ServiceManager 与 Runner 的用户级 LaunchAgent，两个 plist 的 `ProgramArguments[0]` 指向 helper bundle 内的可执行文件。已有应用包会移动为带时间戳的备份。

覆盖安装前，脚本会先把两个 LaunchAgent 从 GUI domain 中 bootout，再用 `ditto` 复制应用包，避免正在运行的 Runner 覆盖到一半的目录上（`ditto` 也是符号链接与签名能原样保留的原因）。复制完成后对外层 bundle 和三个 helper bundle 分别执行 `lsregister -f`：`mypowertools://` scheme 需要外层记录，Runner 的 `UNUserNotificationCenter` 需要 `com.mypowertools.runner` 的 Launch Services 记录。

## 卸载

```powershell
pwsh ./scripts/uninstall-macos.ps1
```

卸载脚本会 bootout 并删除 `com.mypowertools.runner`、`com.mypowertools.servicemanager` 以及 `com.mypowertools.autostart.*` 的 plist，对三个 helper bundle 和外层 bundle 执行 `lsregister -u` 注销 Launch Services 记录，再删除 `~/Applications/MyPowerTools.app` 和残留的 UDS 目录。用户数据默认保留，`-RemoveData` 会一并删除 `~/Library/Application Support/MyPowerTools` 与 `~/Library/Logs/MyPowerTools`，`-RemoveBackups` 会删除历次安装留下的 `MyPowerTools.backup.*.app`。`-DryRun` 只打印将要执行的操作。

## 首次运行验收

1. 打开 MyPowerTools，允许系统通知权限。
2. 检查菜单栏 MyPowerTools Status Item 显示 Codex 剩余额度圆环与百分比，悬停提示包含七天/五小时额度和重置倒计时，并能打开 Shell 与退出后台进程。
3. 确认首页只显示 Remote Notifications 为启用状态。
4. 打开 Remote Notifications，确认其 Surface 正常渲染。
5. 触发测试通知，点击通知后确认 Shell 打开通知收件箱。
6. 手动启用 Paste Image，确认 NSPasteboard 图片读取、`/usr/bin/ssh` 上传和远端路径回写。
7. 注销并重新登录，确认 Runner 与 ServiceManager 由 launchd 恢复。
8. 从菜单栏选择 Exit MyPowerTools，确认 Shell、Runner、ServiceManager 三个进程都已退出，且 launchd 没有把它们拉起来。

打包与 bundle 身份的校验（在 Mac 上执行，`$APP` 指向安装后的 `~/Applications/MyPowerTools.app`）：

```bash
codesign --verify --deep --strict "$APP"
codesign -dv "$APP/Contents/MacOS/Helpers/MyPowerTools Runner.app" 2>&1 | grep Identifier
mdls -name kMDItemVersion "$APP"
launchctl print "gui/$(id -u)/com.mypowertools.runner" | grep -A2 'arguments'
```

`codesign -dv` 应报出 `com.mypowertools.runner`，`launchctl print` 的第一个参数应是 helper bundle 内的 `MyPowerTools.Runner`，`mdls` 的版本应与 `version.json` 一致。第 5 步的通知点击走的是 `UNUserNotificationCenter`；如果 `~/Library/Logs/MyPowerTools/com.mypowertools.runner.error.log` 里出现回退到 `osascript` 的横幅（点击无反应），说明 Runner 仍没拿到 bundle identifier。

## 当前边界

以下能力在 macOS 上尚未实现，Capability Registry 会把它们报告为不支持，依赖它们的模块会进入 degraded 或 unsupported：

- 全局热键（`hotkey.global`）与快捷键注入（`keyboard.shortcut`）已实现：热键走 Carbon `RegisterEventHotKey`（独立 CFRunLoop 线程），快捷键注入走 CoreGraphics `CGEvent`。注入需要在「系统设置 › 隐私与安全性 › 辅助功能」中授权 MyPowerTools；未授权时命令返回 `permission-required` 并附中文提示，热键注册本身不受影响。手势按字面映射（Ctrl = Control，Alt = Option，Win/Meta = ⌘），尚未在真机验证非主线程的热键投递。
- 显示配置（`display.profile`）已通过 CoreGraphics gamma 表实现（`ScreenEaseMacGammaDisplayService`），screenease 在 macOS 上可用；Apple Silicon 内置屏幕可能被系统限制 gamma 写入，且不含 DDC/CI 硬件亮度。`adb.devices` 通过 PATH 与常见 SDK 路径解析 adb。
- 截图（`screenshot`）随 macOS 应用包发布，调用用户已安装的 Snow Shot（Apple 芯片版）。「立即截图」通过 `keyboard.shortcut` 发送 Snow Shot 配置的截图快捷键（默认 Control+1，读取 `~/Library/Application Support/SnowShot/snow_shot/config.json`），需要辅助功能授权。
- 仍未实现：特权代理（`privilege.elevated`）、系统级服务（`service.system`）、端口转发（`network.portForwarding`）。

以下两项已不再是限制，保留说明以免沿用旧结论：

- OTA 已支持 macOS。`MacNativeInstaller`（`src/MyPowerTools.Packaging`）原生完成检查、下载、验签、替换应用包、重启 launchd 服务、健康检查与失败回滚，不依赖 pwsh；发布端为每个架构生成 `MyPowerTools-osx-<arch>.zip`、文件清单与签名 feed `channel-<channel>-osx-<arch>.json`（只发布完整包，没有 delta）。`scripts/ota-update-macos.ps1` 仍保留给开发者。
- 命令行已随应用包发布：`publish-macos.ps1` 把自包含的 `MyPowerTools.Cli` 发布到 `Contents/MacOS/Cli`。

从 `git` 工作区直接跑（`dotnet run`、`artifacts/build/bin/...`）的 Shell 与 Runner 不在任何 bundle 里，`NSBundle.mainBundle` 没有 identifier，`UNUserNotificationCenter` 不可用，通知会回退到 `osascript` 横幅且不带点击跳转。安装后的应用包不走这条路径：三个 host 都从 helper bundle 启动，通知走 `UNUserNotificationCenter`，点击由原生 delegate 通过 `mypowertools://` 唤起 Shell。

发布产物为 ad-hoc 签名且 `--timestamp=none`，未做 notarization；首次打开需要在「系统设置 → 隐私与安全性」中放行。独立安装器 `MyPowerTools-Installer-macos-<arch>.zip` 由 `scripts/publish-macos-installer.ps1` 生成，配置 Developer ID 身份与 `MPT_NOTARY_*` 后可以公证。

## 运行时路径

| 内容 | 路径 |
|---|---|
| 应用 | `~/Applications/MyPowerTools.app` |
| 状态与设置 | `~/Library/Application Support/MyPowerTools` |
| LaunchAgents | `~/Library/LaunchAgents/com.mypowertools.*.plist` |
| 日志 | `~/Library/Logs/MyPowerTools` |
| Remote Notifications UDS | `$TMPDIR/mypowertools/remote-notifications.core.sock` |

## 文件互传的本地凭据

Runner 和独立运行的工具按各自的数据目录保存设备身份和配对凭据。默认路径为
`~/Library/Application Support/MyPowerTools/secrets/`，使用自定义数据目录时为该目录下的 `secrets/`。
目录权限为 0700，文件权限为 0600。每条凭据使用 AES-256-GCM 加密，密钥与密文存放在同一个私有目录。
能读取整个目录的程序也能解密内容。不要把这个目录放入诊断包或共享文件夹。

升级后应用不会查询或迁移系统钥匙串。旧条目原样保留。首次使用本地存储会建立新的设备凭据。
如有已配对设备，在文件互传中重新交换连接码。已保存的云账户如需登录，请重新填写凭据。
