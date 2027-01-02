# Debian / Ubuntu 包

发布用的 `.deb` 由 `make-deb.sh` 从**已构建**的 release 二进制直接打包，
不额外编译（不走 `cargo-deb`，避免第二次全量构建）。

## 构建

先准备[构建依赖](../../CONTRIBUTING.md#环境要求)，在仓库根目录运行以下命令。构建脚本使用离线模式，首次构建或锁文件更新后需要执行第一步。

```bash
cargo fetch --locked
scripts/build.sh --release
packaging/deb/make-deb.sh "$(uname -m)"
```

- 版本默认取 `Cargo.toml` 的 `[workspace.package] version`，发布号默认 `1`；
- 架构映射：`x86_64` → `amd64`，`aarch64` → `arm64`；
- 输出 `sodam_<version>_<arch>.deb` 与 `sodam_<version>_<arch>.deb.sha256`；
- 运行依赖：`dpkg-deb`（`dpkg-dev`）、`sha256sum`、`install`，只需在 Linux 上执行。

## 包内容

```text
/usr/bin/sodam
/usr/share/applications/sodam.desktop
/usr/share/icons/hicolor/256x256/apps/sodam.png
/usr/share/doc/sodam/{copyright,LICENSE,NOTICE.md}
```

desktop 入口与图标和 pacman 包共用 `packaging/arch/sodam.desktop` 与
`crates/sodam/assets/brand/sodam-logo.png`。

## 依赖对照

控制文件里的运行依赖与 `packaging/arch/PKGBUILD` 的 `depends` 一一对应，
只把 Arch 包名换成 Debian/Ubuntu 包名：

| Arch | Debian / Ubuntu |
| --- | --- |
| `alsa-lib` | `libasound2` |
| `pipewire` | `libpipewire-0.3-0` |
| `pipewire-session-manager`（可选） | `wireplumber \| pipewire-media-session`（Recommends） |
| `dbus` | `libdbus-1-3` |
| `fontconfig` | `libfontconfig1` |
| `freetype2` | `libfreetype6` |
| `hicolor-icon-theme` | `hicolor-icon-theme` |
| `libxkbcommon` | `libxkbcommon0` |
| `libxcb` | `libxcb1` |

`wireplumber` 或 `pipewire-media-session` 只是 Recommends（替代 Arch 侧的 `pipewire-session-manager` 虚拟包名）：
没装 session manager 时二进制仍默认先尝试 PipeWire，
连接失败或 5 秒就绪超时后自动回退到 cpal 默认设备；设置 `SODAM_AUDIO_BACKEND=alsa`
可跳过尝试直接走 ALSA。

包版本是 `<upstream>-<release>`（例如 `0.3.9-1`），文件名按发布约定只带 upstream 版本。
Debian 与 Ubuntu 上都没有 GPG 签名的 apt 源，所以只提供单包下载 + `SHA256SUMS` 校验，
安装、升级与卸载步骤见[安装指南](../../docs/INSTALL.md#debian--ubuntu)。

## 本机验收

在 Debian/Ubuntu 上打包后可以先不安装，直接看元数据和文件清单：

```bash
dpkg-deb --info sodam_<version>_<arch>.deb
dpkg-deb --contents sodam_<version>_<arch>.deb
sudo apt install ./sodam_<version>_<arch>.deb   # 安装后从应用菜单启动 SodaM
sudo apt remove sodam                            # 卸载，保留 ~/.config/sodam
```

CI 的 Linux 矩阵会构建两个架构的 `.deb`，并校验 `Architecture` 与包内 `/usr/bin/sodam`。
