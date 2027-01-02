<div align="center">
  <img src="crates/sodam/assets/brand/sodam-logo.svg" width="96" alt="SodaM logo">
  <h1>SodaM</h1>
  <p>用 Rust 和 GPUI 构建的汽水音乐第三方桌面客户端，支持 Windows、macOS 和 Linux。</p>
  <p>
    <a href="https://github.com/sodahub-org/sodam/releases/latest"><img src="https://img.shields.io/github/v/release/sodahub-org/sodam?label=Release" alt="最新正式版"></a>
    <a href="https://github.com/sodahub-org/sodam/actions/workflows/ci.yml"><img src="https://github.com/sodahub-org/sodam/actions/workflows/ci.yml/badge.svg?branch=main" alt="构建与测试"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-AGPL%203.0%20or%20later-blue.svg" alt="AGPL-3.0-or-later"></a>
  </p>
  <p>
    <a href="https://github.com/sodahub-org/sodam/releases/latest"><strong>下载最新版</strong></a> ·
    <a href="https://sodahub-org.github.io/sodam/">官网</a> ·
    <a href="https://sodahub-org.github.io/sodam/player.html">在线体验</a> ·
    <a href="docs/INSTALL.md">安装指南</a> ·
    <a href="https://sodahub-org.github.io/sodam/changelog.html">更新日志</a>
  </p>
  <p>友情链接：<a href="https://github.com/mytv-android/myMusic"><strong>myMusic</strong></a>
    —— Android 手机 / 平板 / TV 端的汽水音乐客户端，由
    <a href="https://github.com/mytv-android">mytv-android</a> 独立维护，不是 SodaM 项目的一部分。</p>
  <p>
    <a href="https://github.com/mytv-android/myMusic">
      <img src="https://raw.githubusercontent.com/mytv-android/myMusic/main/docs/images/banner.png" width="240" alt="myMusic：第三方 Android 手机 / 平板 / TV 端客户端，非 SodaM 组成部分">
    </a>
  </p>
  <p>
    <a href="https://linux.do/t/topic/2921819">
      <img src="docs/img/linux-do.svg" width="22" alt="LINUX DO">
      Linux.do 开源推广帖 · 问题反馈与交流
    </a>
  </p>
</div>

<p align="center">
  <a href="website/assets/app-discover.webp"><img src="website/assets/app-discover.webp" width="49%" alt="发现页 · 深色模式"></a>
  <a href="website/assets/app-discover-light.webp"><img src="website/assets/app-discover-light.webp" width="49%" alt="发现页 · 浅色模式"></a>
</p>

## 功能特性

- **发现**　浏览推荐和切换轮播图时，当前歌单继续播放。
- **听歌模式**　按心情、场景、曲风或语言选歌，常用模式按本机点击次数排列。
- **音乐库**　搜索歌曲、音乐人、专辑和歌单，管理收藏和自己的歌单。
- **同步歌词**　支持逐字高亮，点击歌词可跳到句首。窗口较窄时，歌词在封面下方居中显示。
- **播放队列**　看歌词时也能展开右侧队列。右键点击歌曲，选择「下一首播放」即可插歌。
- **音质与音效**　支持无损音质和 [10 段均衡器](docs/EQUALIZER.md)，可保存自定义预设。可用音质取决于账号权益和曲目资源。
- **桌面控制**　支持系统托盘、媒体键和自定义快捷键，关闭窗口后可在后台继续播放。
- **外观**　深浅色主题可跟随系统，界面可随专辑封面换色。支持简体中文和英文。

## 界面预览

点击截图查看原图。[网页版演示](https://sodahub-org.github.io/sodam/player.html)使用示例数据，无需登录，仅模拟播放。

| 深色模式 | 浅色模式 |
| :---: | :---: |
| <a href="website/assets/app-playing.webp"><img src="website/assets/app-playing.webp" alt="正在播放 · 深色模式"></a> | <a href="website/assets/app-playing-light.webp"><img src="website/assets/app-playing-light.webp" alt="正在播放 · 浅色模式"></a> |
| <a href="website/assets/app-modes.webp"><img src="website/assets/app-modes.webp" alt="听歌模式 · 深色模式"></a> | <a href="website/assets/app-modes-light.webp"><img src="website/assets/app-modes-light.webp" alt="听歌模式 · 浅色模式"></a> |
| <a href="website/assets/app-artist.webp"><img src="website/assets/app-artist.webp" alt="音乐人 · 深色模式"></a> | <a href="website/assets/app-artist-light.webp"><img src="website/assets/app-artist-light.webp" alt="音乐人 · 浅色模式"></a> |

## 下载安装

前往 [GitHub Releases](https://github.com/sodahub-org/sodam/releases/latest) 下载最新版，点击下表中的平台名称查看安装步骤。

| 平台 | 架构 | 安装方式 |
| --- | --- | --- |
| [Windows 10 / 11](docs/INSTALL.md#windows) | x64 | WinGet 或 `.exe` |
| [macOS 12+](docs/INSTALL.md#macos) | Apple Silicon | Homebrew 或 `.zip` |
| [Debian / Ubuntu](docs/INSTALL.md#debian--ubuntu) | amd64、arm64 | `.deb` |
| [Arch Linux / Omarchy](docs/INSTALL.md#arch-linux) | x86_64、aarch64 | pacman 源或 `.pkg.tar.zst` |

**Windows · WinGet**

```powershell
winget install --id sodahub-org.SodaM -e
```

**macOS · Homebrew**

```bash
brew install --cask sodahub-org/tap/sodam
```

首次启动时，在「设置 → 常规」扫码登录。之后打开 SodaM 会直接进入「发现」。

[安装、校验与卸载](docs/INSTALL.md) · [音频输出、缓存与配置](docs/CONFIGURATION.md) · [均衡器使用指南](docs/EQUALIZER.md)

## 开发与贡献

`crates/sodam` 负责 GPUI 窗口与交互，`crates/sodam-core` 负责会话、音乐库、队列和音频播放。

先按[贡献指南](CONTRIBUTING.md#环境要求)准备开发环境，退出正在运行的客户端，然后在 Bash 中运行：

```bash
git clone https://github.com/sodahub-org/sodam.git
cd sodam
cargo fetch --locked
scripts/build.sh
scripts/run.sh
```

[参与开发](CONTRIBUTING.md) · [架构](docs/ARCHITECTURE.md) · [界面规范](docs/UI-SPEC.md) · [路线图](docs/ROADMAP.md) · [打包](packaging/README.md)

## 相关项目

- [libresoda](https://github.com/sodahub-org/libresoda) 提供汽水音乐接口、扫码登录和音频取流。
- [libmssdk](https://github.com/sodahub-org/libmssdk) 提供可选的应用签名服务。

## 维护者与贡献者

欢迎[反馈问题或提出建议](https://github.com/sodahub-org/sodam/issues/new/choose)。

<a href="https://github.com/sodahub-org/sodam/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=sodahub-org/sodam" alt="SodaM 贡献者">
</a>

## 免责声明与许可

SodaM 由社区独立开发维护，与字节跳动、抖音及汽水音乐官方无关。登录和曲库使用汽水音乐官方服务。

本项目仅供个人播放自己有权访问的内容。不得用于公共代理、批量抓取、绕过付费限制或分发凭据。

[AGPL-3.0-or-later 许可证](LICENSE) · [第三方声明](NOTICE.md) · [隐私政策](PRIVACY.md) · [Privacy Policy](PRIVACY.en.md)
