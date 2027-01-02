# SodaM 打包

如果只想安装客户端，请看[安装指南](../docs/INSTALL.md)。本文供本地打包和维护发行包时使用。正式发布流程见[贡献指南](../CONTRIBUTING.md#发布流程维护者)，各平台构建步骤见 [Release 工作流](../.github/workflows/release.yml)。

在目标系统上准备好[构建环境](../CONTRIBUTING.md#环境要求)。以下命令从仓库根目录执行，编译前先退出 SodaM。初次构建或锁文件更新后先运行 `cargo fetch --locked`。

## Linux

### Arch Linux

在 Arch Linux 上可直接用 [PKGBUILD](arch/PKGBUILD) 构建并打包：

```bash
cd packaging/arch
PKGEXT='.pkg.tar.zst' makepkg -sf
```

`makepkg` 会调用项目的构建脚本。如果已有与本机架构匹配的 `target/release/sodam`，也可以从仓库根目录直接运行 `packaging/make-linux-package.sh "$(uname -m)"` 打包。

### Debian / Ubuntu

```bash
scripts/build.sh --release
packaging/deb/make-deb.sh "$(uname -m)"
```

脚本直接使用已有的 release 二进制。`x86_64` 对应 `amd64`，`aarch64` 对应 `arm64`。依赖及包内容见 [Debian 打包说明](deb/README.md)。

两个 Linux 打包脚本都会输出安装包和 `.sha256` 校验文件。安装后可执行文件位于 `/usr/bin/sodam`，桌面入口位于 `/usr/share/applications/sodam.desktop`，图标位于 `/usr/share/icons/hicolor/256x256/apps/sodam.png`。

## macOS

在 Apple Silicon 设备上安装完整版 Xcode 后运行：

```bash
scripts/build.sh --release
packaging/macos/make-macos-app.sh
```

脚本生成 ad-hoc 签名的 `SodaM.app`，并打包成 `.zip`。同步 [Homebrew Cask](homebrew/sodam.rb) 时，使用正式 Release 随附的 `SHA256SUMS`，本地重打的 ZIP 可能因时间戳和签名产生不同的摘要。

## Windows

使用 MSVC 工具链，在 Git Bash 中运行 `scripts/build.sh --release`，然后用 Inno Setup 6 编译 [`sodam.iss`](windows/sodam.iss)。版本参数、安装行为和验收步骤见 [Windows 打包说明](windows/README.md)。

[返回项目首页](../README.md)
