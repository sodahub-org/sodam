# 安装与升级 SodaM

[Windows](#windows) · [macOS](#macos) · [Debian / Ubuntu](#debian--ubuntu) · [Arch Linux](#arch-linux) · [首次启动](#首次启动)

手动安装时，从[最新正式版](https://github.com/sodahub-org/sodam/releases/latest)下载对应平台的安装包和同一版本的 `SHA256SUMS`。将两者放在同一空目录，在该目录打开终端。下文的通配符假定目录里只有一个匹配的安装包。

校验值不一致时请停止安装。升级前请从托盘或设置页右上角的「更多」菜单退出 SodaM。

## Windows

支持 Windows 10 / 11 x64。安装程序按用户安装，默认路径为 `%LOCALAPPDATA%\Programs\SodaM`，无需管理员权限。

### 使用 WinGet

```powershell
winget install --id sodahub-org.SodaM -e
```

升级用 `winget upgrade --id sodahub-org.SodaM -e`，卸载用 `winget uninstall --id sodahub-org.SodaM -e`。用 `winget show --id sodahub-org.SodaM -e` 查看软件源中的版本。如果还未同步到最新发布，可手动安装。

### 使用安装程序

下载文件名以 `-windows-x64-setup.exe` 结尾的安装包和 `SHA256SUMS`，在 PowerShell 中校验：

```powershell
& {
    $ErrorActionPreference = 'Stop'
    $files = @(Get-ChildItem -File -Filter 'sodam-*-windows-x64-setup.exe')
    if ($files.Count -ne 1) { throw 'Expected one SodaM installer' }
    $installer = $files[0]
    $pattern = '^([0-9a-fA-F]{64})\s+\*?' + [regex]::Escape($installer.Name) + '$'
    $entry = @(Select-String -LiteralPath .\SHA256SUMS -Pattern $pattern)
    if ($entry.Count -ne 1) { throw 'Missing or ambiguous SHA-256 entry' }
    $actual = (Get-FileHash -LiteralPath $installer.FullName -Algorithm SHA256).Hash
    if ($actual -ne $entry[0].Matches[0].Groups[1].Value) { throw 'SHA-256 mismatch' }
    'SHA-256 OK'
}
```

确认来源和校验结果后，双击安装包并按向导完成安装。升级时会沿用上次选择的安装目录。可在 Windows「设置 → 应用」中卸载。

当前安装程序未做代码签名，SmartScreen 可能提示无法识别发布者。若收到安全警告，请先核对下载来源和文件；无法确认时请停止安装并[反馈问题](https://github.com/sodahub-org/sodam/issues/new/choose)。

## macOS

支持 macOS 12 及以上的 Apple Silicon 机型。当前未提供 Intel 版。

### 使用 Homebrew

```bash
brew install --cask sodahub-org/tap/sodam
```

[Homebrew Tap](https://github.com/sodahub-org/homebrew-tap) 使用 GitHub Release 的预编译应用。升级时依次执行 `brew update` 和 `brew upgrade --cask sodam`，卸载用 `brew uninstall --cask sodam`。

### 手动安装

下载 `sodam-*-macos-aarch64.zip` 和 `SHA256SUMS`，在终端中校验：

```bash
set -- sodam-*-macos-aarch64.zip
awk -v f="$1" '$2 == f' SHA256SUMS | shasum -a 256 -c -
```

确认对应文件显示 `OK` 后，在 Finder 中解压，将 `SodaM.app` 拖入「应用程序」。升级时替换旧应用即可。手动卸载时移除 `SodaM.app`。

发布包使用 ad-hoc 签名，未经 Apple 公证。若 Gatekeeper 提示无法验证开发者，请先核对来源和校验值，再查阅 [Apple 的应用安全说明](https://support.apple.com/zh-cn/102445)。

## Debian / Ubuntu

运行 `dpkg --print-architecture` 查看架构。`amd64` 对应 x86_64，`arm64` 对应 aarch64。下载对应的 `.deb` 包和 `SHA256SUMS`。

```bash
arch=$(dpkg --print-architecture)
set -- sodam_*_"$arch".deb
awk -v f="$1" '$2 == f' SHA256SUMS | sha256sum -c -
```

确认对应文件显示 `OK` 后执行：

```bash
sudo apt install ./sodam_*_"$(dpkg --print-architecture)".deb
```

`apt` 会解析依赖。项目暂未提供 APT 软件源，升级时下载新版本并重复上述操作。卸载用 `sudo apt remove sodam`，用户目录中的配置会保留。

## Arch Linux

运行 `uname -m` 查看架构。支持 `x86_64` 和 `aarch64`。

### 手动安装

下载对应架构的 `.pkg.tar.zst` 和 `SHA256SUMS`，校验下载文件：

```bash
set -- sodam-*-"$(uname -m)".pkg.tar.zst
awk -v f="$1" '$2 == f' SHA256SUMS | sha256sum -c -
```

确认对应文件显示 `OK` 后执行：

```bash
sudo pacman -U ./sodam-*-"$(uname -m)".pkg.tar.zst
```

升级时用新版安装包重复上述步骤。卸载用 `sudo pacman -R sodam`。

### 使用项目软件源

如果希望随系统升级，可以使用项目在 GitHub Pages 上维护的 pacman 软件源。该源的包和数据库未做 GPG 签名。下列设置只用于 `[sodam]`，会允许未签名的软件包；如需逐个核对文件，请使用手动安装方式。

在 `/etc/pacman.conf` 末尾添加：

```ini
[sodam]
SigLevel = Optional TrustAll
Server = https://sodahub-org.github.io/sodam/$arch
```

首次运行 `sudo pacman -Syu sodam` 会同步升级系统并安装 SodaM。之后使用 `sudo pacman -Syu` 即可。

## 首次启动

从应用菜单打开 SodaM。Linux 也可以在终端运行 `sodam`。在「设置 → 常规」扫码登录，需要二次验证时使用系统默认浏览器。

关闭窗口后仍在播放时，可从托盘退出，或在「设置 → 常规 → 窗口与搜索」修改关闭行为。配置文件、音频输出和缓存路径见[配置指南](CONFIGURATION.md)。

[返回项目首页](../README.md)
