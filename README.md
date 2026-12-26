<div align="center">
  <img src="crates/sodam/assets/brand/sodam-logo.svg" width="96" alt="SodaM logo">
  <h1>SodaM</h1>
  <p>基于 GPUI + Rust 的原生汽水音乐桌面客户端</p>
  <p>
    <a href="https://github.com/sodahub-org/sodam/blob/main/LICENSE"><img src="https://img.shields.io/badge/License-AGPL%203.0%20or%20later-blue.svg" alt="License: AGPL-3.0-or-later"></a>
    <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-1.100%2B-orange.svg" alt="Rust 1.100+"></a>
    <a href="https://github.com/sodahub-org/gpui"><img src="https://img.shields.io/badge/UI-GPUI%200.3.0-8B5CF6.svg" alt="GPUI 0.3.0"></a>
    <a href="https://omarchy.org/"><img src="https://img.shields.io/badge/Linux%20%7C%20Omarchy-tested-success.svg" alt="Linux / Omarchy tested"></a>
    <a href="https://github.com/sodahub-org/sodam/releases"><img src="https://img.shields.io/badge/macOS%20arm64%20%7C%20Apple%20Silicon-tested-success.svg" alt="macOS arm64 tested"></a>
    <img src="https://img.shields.io/badge/Windows%20x64-tested-success.svg" alt="Windows x64 tested">
  </p>
  <p>音乐能力由 <a href="https://github.com/sodahub-org/libresoda">libresoda</a> 提供；应用签名服务可对接
    <a href="https://github.com/sodahub-org/libmssdk">libmssdk</a>。</p>
  <p><a href="https://sodahub-org.github.io/sodam/"><strong>官网</strong></a> ·
    <a href="https://sodahub-org.github.io/sodam/install.html">安装说明</a> ·
    <a href="https://sodahub-org.github.io/sodam/llm.html">让 AI 帮我装</a> ·
    <a href="https://sodahub-org.github.io/sodam/changelog.html">更新日志</a> ·
    <a href="https://sodahub-org.github.io/sodam/developers.html">开发者文档</a> ·
    <a href="PRIVACY.md">隐私政策</a></p>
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

SodaM 是**汽水音乐的第三方桌面客户端**，面向 Linux / macOS / Windows，用 GPUI 原生渲染，
强调**高性能、低占用、高颜值**。重点做四件事：**接近官方客户端的操作手感、稳定的本地播放体验、
会员账号的无损音质播放，以及干净自适应的主题系统**。

> 非官方项目：由社区开发维护，与汽水音乐官方无关；账号登录与曲库仍来自汽水音乐官方服务。

<div align="center">
  <img src="docs/img/main/1.jpg" width="880" alt="SodaM 主界面预览 1">
</div>

<div align="center">
  <img src="docs/img/main/2.jpg" width="880" alt="SodaM 主界面预览 2">
</div>

<div align="center">

### 维护者与贡献者

想参与开发？先读 [CONTRIBUTING.md](CONTRIBUTING.md)（构建脚本、开发约定、提交与发布流程），
提 issue 请用[模板](https://github.com/sodahub-org/sodam/issues/new/choose)。

<a href="https://github.com/sodahub-org/sodam/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=sodahub-org/sodam" alt="SodaM contributors" loading="lazy">
</a>

</div>

### 平台支持

| 平台 | 状态 |
| --- | --- |
| Linux / Omarchy | 已实测 |
| Linux（Debian / Ubuntu） | 提供 `.deb` 包 |
| macOS（Apple Silicon） | 已实测，提供 Homebrew Cask 与 `.app` 下载 |
| Windows（x64） | 已实测，提供安装包 |

## 界面预览

| 推荐流 | 听歌模式 |
| --- | --- |
| <a href="docs/img/Discover.png"><img src="docs/img/Discover.png" width="880" alt="SodaM 推荐流页面"></a> | <a href="docs/img/Modes.png"><img src="docs/img/Modes.png" width="880" alt="SodaM 听歌模式页面"></a> |
| **搜索** | **我的歌单** |
| <a href="docs/img/Search.png"><img src="docs/img/Search.png" width="880" alt="SodaM 搜索页面"></a> | <a href="docs/img/Playlists.png"><img src="docs/img/Playlists.png" width="880" alt="SodaM 我的歌单页面"></a> |
| **我喜欢的音乐** | **设置** |
| <a href="docs/img/Liked.png"><img src="docs/img/Liked.png" width="880" alt="SodaM 我喜欢的音乐页面"></a> | <a href="docs/img/Settings.png"><img src="docs/img/Settings.png" width="880" alt="SodaM 设置页面"></a> |

### macOS（Apple Silicon）

| 听歌模式 | 推荐流 |
| --- | --- |
| <a href="docs/img/macos/Modes.png"><img src="docs/img/macos/Modes.png" width="880" alt="SodaM macOS 听歌模式页面"></a> | <a href="docs/img/macos/Discover.png"><img src="docs/img/macos/Discover.png" width="880" alt="SodaM macOS 播放页与歌词"></a> |
| **搜索** | **我的歌单** |
| <a href="docs/img/macos/Search.png"><img src="docs/img/macos/Search.png" width="880" alt="SodaM macOS 搜索页面"></a> | <a href="docs/img/macos/Playlists.png"><img src="docs/img/macos/Playlists.png" width="880" alt="SodaM macOS 我的歌单页面"></a> |
| **我喜欢的音乐** | **设置** |
| <a href="docs/img/macos/Liked.png"><img src="docs/img/macos/Liked.png" width="880" alt="SodaM macOS 我喜欢的音乐页面"></a> | <a href="docs/img/macos/Settings.png"><img src="docs/img/macos/Settings.png" width="880" alt="SodaM macOS 设置页面"></a> |

## 功能特性

### 播放与队列

- 本地播放引擎：播放 / 暂停、上一首 / 下一首、拖动进度、音量控制
- 内置 10 段 EQ DSP：设置页「音效」分区提供开关、9 个内置预设、可拖动竖条与响应曲线、自定义预设（保存 / 设为当前 / 删除，最多 20 条）；开启后实时生效，不重建播放器、不重开输出
- 列表循环、单曲循环、随机播放三种模式，随进度自动跟随并跨启动保留
- 正在播放曲目在歌单列表中保持高亮
- 播放队列分为「已播放 / 正在播放 / 接下来」
- 队列与歌单中的歌曲支持右键菜单、下一首播放、收藏切换
- 歌名可跳转专辑页，歌手名可跳转音乐人页

### 播放页与歌词

- 官方式播放页布局：封面宽度 `min(40vh, 30vw)`，歌词列 `300–500px`
- 按当前歌曲封面提取主色，全局背景、表面色、强调色动态渐变
- 歌词随播放进度滚动，当前句居中高亮
- 播放页可在歌词视图与队列视图之间切换
- 封面与歌词加载失败时提供重试，并校验资源与当前歌曲是否匹配

### 推荐、听歌模式与音乐库

- 首页推荐队列，启动后自动准备第一首歌曲
- 45+ 听歌模式入口，图标本地内置，浅色 / 深色主题自动适配
- 探索歌单虚拟网格与分页加载
- 我喜欢的音乐、我的歌单、歌单详情、歌手页、专辑页
- 收藏状态在播放页、播放栏、队列和列表间保持同步

### 搜索

- 综合搜索与歌曲、音乐人、专辑、歌单垂直搜索
- 搜索结果支持多类型分组与详情页跳转
- 艺人页包含头像、热门歌曲、专辑与加载更多
- 专辑页展示封面、发行信息与全碟歌曲
- 输入框支持中文输入法与光标 / 选区操作

### 桌面体验

- Dark / Light 双主题，首次启动跟随系统偏好
- 中文 / English 界面语言，首次启动跟随系统语言
- 系统托盘：播放控制、显示主窗口、真正退出（Linux 为 SNI 托盘，macOS 为菜单栏 NSStatusItem，Windows 为通知区域图标）
- 关闭主窗口的行为可配置：退出应用 / 隐藏到托盘继续播放 / 每次询问。默认有系统托盘就收进托盘、后台继续播放；没有托盘的桌面（如原生 GNOME）关窗直接退出，不会把窗口收进一个看不见的地方。设置页底部另有「退出应用」
- Linux 提供原生窗口与桌面入口；macOS 提供自绘标题栏的 `.app`；Windows 提供自绘标题栏（拖拽、双击最大化、Win11 贴靠布局）的安装包

### 性能与稳定性

- 网络请求、下载、解密、封面处理均放到后台线程，不阻塞渲染
- 长列表使用虚拟滚动，只渲染可见行
- 封面请求池有并发上限、去重和队列上限
- 播放请求带序号防竞态，过期结果不会覆盖当前歌曲
- 帧耗时与滚动压测开关可用于定位 UI 卡顿

## 架构与依赖

```text
SodaM
└── sodam-core        配置、会话、队列、播放引擎、音乐库封装；不依赖 GPUI
    └── libresoda     汽水接口、取流、解密、扫码登录、签名提供者
        └── libmssdk  可选应用签名服务，完整音质链路使用
```

分层细节见 [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)，
UI 规范见 [`docs/UI-SPEC.md`](docs/UI-SPEC.md)。

## 快速开始

### 环境要求

- Rust stable，最低 `1.100`
- Linux：Wayland 或 X11 运行时
- Linux 源码构建：`clang`、`pkg-config`、`libpipewire-0.3-dev`（PipeWire 默认后端需要；发布包不需要）
- Linux x86_64：CPU 只要 x86-64 baseline（2013 年以前的机器，比如 Ivy Bridge，也能跑）；
  发布包按这个基线构建，不依赖 AVX2 / BMI2
- macOS：Apple Silicon（M 系列），macOS 12+；构建需完整版 Xcode（Metal shader 编译，
  仅装 Command Line Tools 会报 `xcrun: unable to find utility "metal"`）
- Windows：Windows 10+ x64；源码构建需 VS 2022 Build Tools（C++ 工作负载）
- 系统默认浏览器用于扫码登录的二次验证页（无需安装 Chromium/Chrome）
- `libresoda` 与 `sodam` 同级 clone（可选）：本地联调时可用
  `[patch."https://github.com/sodahub-org/libresoda"]` 指向 `../libresoda`，
  改动 libresoda 即时生效，无需等新版本。

```text
Projects/sodahub-org/
├── libresoda/
├── libmssdk/
└── sodam/
```

### 启动

```bash
cd sodam
scripts/run.sh
```

首次启动进入设置页，扫码登录后配置会写入本地。已登录用户会直接进入播放页，
并自动准备推荐队列。

## 配置

配置文件（随平台不同）：

| 平台 | 路径 |
| --- | --- |
| Linux | `~/.config/sodam/config.json` |
| macOS | `~/Library/Application Support/sodam/config.json` |
| Windows | `%APPDATA%\sodam\config.json` |

环境变量只在配置字段为空时补全。常用配置：

| 变量 | 说明 |
| --- | --- |
| `SODA_COOKIE` | 登录 Cookie，扫码成功后自动写入配置 |
| `QISHUI_SIGNER_URL` | 签名服务 `/sign` 地址 |
| `QISHUI_SIGNER_TOKEN` | 签名服务 Bearer Token |
| `SODA_DEVICE_ID` / `SODA_IID` / `SODA_FP` | 设备身份；覆盖时必须与签名器一致 |
| `SODAM_QUALITY` | 音质意图：`auto` / `best` / `hires` / `lossless` / `dolby` / `highest` / `medium` / `low` |
| `SODAM_AUDIO_BACKEND` | 仅 Linux：`alsa` 强制 ALSA；`pipewire` 强制重试原生 PipeWire；默认先试 PipeWire，初始化失败后本次进程内回退 ALSA |
| `SODAM_AUDIO_RATE` | `auto`/`48000`（默认）、`44100`、`96000`、`192000`；Linux PipeWire 与 Windows/macOS 系统输出均生效，启动时固定，不随曲目切换 |
| `SODAM_PLAYER_LOG` / `SODAM_PREFETCH_LOG` / `SODAM_REPORT_LOG` | 把对应日志话题（`player` / `prefetch` / `report`）提到 `DEBUG` |
| `SODAM_SCENE_LOG` / `SODAM_THEME_LOG` / `SODAM_COVER_LOG` / `SODAM_FRAME_LOG` | 同上，这四个都归 `app` 话题 |

设置页「音频输出」提供输出采样率（44.1 / 48 / 96 / 192 kHz）选择，默认 48 kHz；
Linux 额外提供输出方式（自动 / PipeWire / ALSA），macOS / Windows 使用系统默认输出设备。
改动立即保存并重建音频输出；新流打开成功后才停旧流，并从原位置续播，避免爆音。
上面两个环境变量只有在合法明确时才会覆盖设置页并置灰对应选择。
采样率在开流时固定，不按曲目切换；24/96 FLAC 等可选 96 kHz，192 kHz 需要设备也支持，
否则驱动/PipeWire 会重采样或回退到设备支持的实际采样率。

音质偏好只表达**意图**：「自动」= 不设上限，由服务端按账号权益与单曲可用档位收敛，
实际拿到哪一档由播放条徽章如实显示。选具体档位时从**下一首**开始生效，当前曲目不重载。

### 均衡器（EQ）

配置字段 `eq` 保存均衡器设置，默认关闭且平直：

| 字段 | 说明 |
| --- | --- |
| `enabled` | 是否开启 EQ，默认 `false` |
| `preset` | 当前预设：`flat` / `pop` / `rock` / `classical` / `bass_boost` / `vocal_boost` / `jazz` / `electronic` / `treble_boost` / `custom` / `custom:<id>`，默认 `flat` |
| `bands` | 10 段增益数组（31.5 / 63 / 125 / 250 / 500 / 1k / 2k / 4k / 8k / 16k Hz），每段 ±12 dB、0.5 dB 步进 |
| `custom_presets` | 自定义预设列表，最多 20 条；每条 `{ id, name, bands }`，`name` 为 `null` 表示自动命名 |
| `next_custom_id` | 下一个自定义预设编号，只增不减 |

`preset` 是权威值：写成内置 id 或存在的 `custom:<id>` 时，`bands` 会按该预设曲线覆盖；
想保留手改曲线，把 `preset` 写成 `"custom"`。自定义预设重名按 `name.to_lowercase()`
去重（Unicode 小写，不是完整 casefold），保留第一条，后面的 `name` 清空。手改坏 `eq`
（非对象）只会丢掉 `eq`，不影响 Cookie 和设备身份；对象里的坏字段会被修复，好的自定义
预设保留。登出、登录和换号都会保留 EQ。

设置页「音效」分区（「音频输出」与「音质偏好」之间）提供「开启均衡器」开关、9 个内置预设
（平直 / 流行 / 摇滚 / 古典 / 低音增强 / 人声增强 / 爵士 / 电子 / 高音增强）、10 段增益竖条
（可拖动，0.5 dB 步进）与真实合成响应曲线、自动前级显示；点预设会自动开启均衡器，「恢复平直」
只把当前 10 段归零、保留开关状态和自定义预设。关闭或平直时 EQ 不改变样本；关闭态曲线置灰但
保留数值，预设仍可点。拖动竖条实时调节，松手 / 停手 / 切页 / 退出都会保存。

自定义预设：调好曲线后点「保存为自定义预设」新建一条；当前已经是已保存的自定义预设时，按钮
变成「另存为新预设」。每次保存都新建、不覆盖旧预设，平直曲线也能存，保存和删除都不改开关。
自动命名「自定义预设 N」，列表最新在前、默认显示前 5 条，超过 5 条可以「显示全部 N 条 / 收起」。
每行显示名称、摘要（最大 / 最小 dB，全零显示「平直」）、「设为当前」/「当前」徽章和「删除」。
点「设为当前」会自动开启均衡器；删除不弹窗、立即删并写状态行：删当前非全零保留曲线并回到
「自定义（未保存）」，删当前全零回到平直，删非当前不改当前预设。最多保存 20 条；满了或编号
用尽时保存按钮置灰但仍可点，点了只提示原因。旧版 SodaM 不认识 `eq` 字段，降级到旧版会丢 EQ
（含自定义预设）；旧版首次启动就覆盖 `config.json.bak`；升级回来不会自动恢复（除非旧版没保存过
主文件）。降级前先备份 `config.json`。

EQ DSP 开启后实时生效，不重建播放器、不重开输出；
DSP 只认 `enabled` 与 `bands`，`preset` 只用于界面与配置。处理按 **decoder 采样率**
（不是输出采样率）进行，`f0 >= 0.45·fs` 的频段
自动旁路（例如 8 kHz 下 4k/8k/16k 段不生效）。自动前级在 512 点对数网格上取最大合成增益 M，
衰减 `-(M + 1 dB)`；限幅 ceiling −1 dBFS（瞬时 attack、15 ms hold、100 ms release），
干湿混合后按 wet 缩放软削波量，没有 look-ahead。自动前级与 decoder 采样率通过 `EqSnapshot`
单独回读，不写进 `PlaybackSnapshot`；停止或播完后 decoder 采样率清零。性能基准：
`cargo run --release -p sodam-core --example eq_bench`（输出单核占比；目标 48k ≤ 0.5%、
192k ≤ 2%，未作为 CI 门禁）。

日志默认按 `INFO` 记录在本机。设置页「诊断 → 详细日志」可把六个话题全部提到 `DEBUG`，
即时生效、重启保持；环境变量与这个开关是并集——两边都只能记更多，不存在谁覆盖谁。
PipeWire 回退与输出设备日志属于 `audio` 话题；目前没有对应的 `SODAM_AUDIO_LOG` 环境变量，
需要用设置页的详细日志开关提升。

SodaM 默认内置一个公共签名服务，未部署 `libmssdk` 的用户也可以直接使用。
可以在设置页或环境变量中替换为自己的签名服务。

不要提交真实 Cookie、Token、签名头或设备指纹。

### 音量与磁盘缓存

- 音量、静音状态及静音前的音量会自动保存，重启后恢复；拖动音量条的写盘会防抖。
- 音频缓存默认上限 **10 GiB**。在「设置 → 缓存」中可选择常用大小，或以 1 GiB
  为步长调整（1–1024 GiB）。配置字段 `audio_cache_limit_mb` 的单位为 MiB。
- 启动、修改上限及运行期间会在后台按最近使用时间淘汰旧音频；封面不占用音频额度，
  单独受 512 MiB 上限约束，并按文件时间与最后显示时间中较晚者淘汰，避免常看的封面
  因旧 mtime 先被删。
  正在下载、等待装载或正在播放的文件受保护，可能暂时超过上限，释放后再清理。
- 「清空缓存」在后台递归清理音频、封面及封面原图，连同设置页的贡献者图
  （缓存根下的单个文件）；正在使用的音频和近期下载临时文件会保留。中断下载遗留的
  临时文件超过 24 小时后可被清理。
- 音频缓存按**音质意图**命名：选「自动」时同一首歌始终命中同一个文件，所以开通会员后
  旧歌仍播缓存里那一档，想按新权益重取需清空缓存或换一首。选具体档位时，切档后新曲目
  按新档位另存一份。

以下是显式覆盖项，不受上面“只补全空字段”的规则限制：

| 变量 | 说明 |
| --- | --- |
| `SODAM_VOLUME` | 启动音量覆盖，范围 0–1；开发测试可设为 `0` |
| `SODAM_CONFIG_PATH` | 使用独立配置文件，便于隔离测试实例 |
| `SODAM_CACHE_DIR` | 缓存根目录，其下使用 `audio/`、`covers/` 与贡献者图 `contributors.svg`；可放到其他磁盘 |
| `SODAM_SLOW_SAVE_MS` | 只用调试构建：每次保存配置前先睡这么多毫秒，用来验收慢盘/写锁占用时界面不冻结（#197） |

## 开发

本仓库为了避免 ARM64 开发机编译峰值导致 OOM，所有常规操作都使用带资源护栏的脚本：

```bash
scripts/check.sh   # cargo check + fmt + clippy + test
scripts/build.sh   # debug / release 构建
scripts/run.sh     # 启动 GUI，带 MemoryMax 护栏
```

不要在 GUI 运行时编译；不要绕过脚本反复执行全量 cargo 构建。

## Debian / Ubuntu 下载安装

从 `v0.4.0` 起，SodaM 的 GitHub Release 同时提供 Debian / Ubuntu 的 `.deb` 包。
`v0.3.8` 及更早的 Release **没有** `.deb`；下面用 GitHub API 取最新 Release 的版本号。

### 1. 确认系统架构

```bash
dpkg --print-architecture   # amd64 或 arm64
```

- `x86_64` 机器对应 `amd64`
- `aarch64` 机器对应 `arm64`

### 2. 下载并校验安装包

```bash
mkdir -p /tmp/sodam-install
cd /tmp/sodam-install

arch=$(dpkg --print-architecture)
# 最新 Release 的版本号（v0.4.0 起提供 deb；更早的没有）
version=$(curl -fsSL https://api.github.com/repos/sodahub-org/sodam/releases/latest \
  | grep -o '"tag_name": *"v[^"]*"' | head -1 | sed 's/.*"v//; s/"$//')
base_url=https://github.com/sodahub-org/sodam/releases/download/v${version}

curl -fLO ${base_url}/SHA256SUMS
curl -fLO ${base_url}/sodam_${version}_${arch}.deb
grep "sodam_${version}_${arch}\.deb$" SHA256SUMS | sha256sum -c -
```

校验输出必须包含 `OK`：

```text
sodam_${version}_amd64.deb: OK
```

### 3. 安装

```bash
sudo apt install ./sodam_${version}_${arch}.deb
```

`apt` 会自动处理 `libasound2`、`libpipewire-0.3-0`、`libdbus-1-3`、
`libfontconfig1`、`libfreetype6`、`libxkbcommon0`、`libxcb1`、`hicolor-icon-theme` 等依赖；
`wireplumber` / `pipewire-media-session` 是推荐依赖，ALSA-only 环境可不装；但二进制默认仍会先尝试
PipeWire，连接失败或 5 秒就绪超时后自动回退到 cpal 默认设备，设置
`SODAM_AUDIO_BACKEND=alsa` 可跳过尝试。包未做 GPG 签名、也没有
apt 源，所以用 `apt install ./包路径` 直接装本地文件，不要先 `apt update` 再按包名安装。

> Debian 12/13 与 Ubuntu 24.04+ 的 `t64` 包都带传统包名的 `Provides:`，上面这些依赖名都能满足。

### 4. 启动

命令行启动：

```bash
sodam
```

也可以从桌面环境的应用菜单中启动 **SodaM**。首次启动会进入设置页，按提示扫码登录后即可使用。

### 升级与卸载

```bash
# 升级：从 Releases 下载新版本 .deb 后覆盖安装
sudo apt install ./sodam_<新版本>_${arch}.deb

# 卸载；~/.config/sodam 里的配置和登录状态会保留
sudo apt remove sodam
```

## Arch Linux 下载安装

SodaM 的 GitHub Release 提供 Arch Linux `pacman` 安装包，当前版本为 [`v0.4.4`](https://github.com/sodahub-org/sodam/releases/tag/v0.4.4)。

### 1. 确认系统架构

```bash
uname -m
```

- `x86_64`：选择 `x86_64` 包
- `aarch64`：选择 `aarch64` 包，例如 ARM64 笔记本或 ARM 服务器

### 2. 下载并校验安装包

```bash
mkdir -p /tmp/sodam-install
cd /tmp/sodam-install

arch=$(uname -m)
version=0.4.4
base_url=https://github.com/sodahub-org/sodam/releases/download/v${version}

curl -fLO ${base_url}/SHA256SUMS
curl -fLO ${base_url}/sodam-${version}-1-${arch}.pkg.tar.zst
grep "sodam-${version}-1-${arch}\.pkg\.tar\.zst$" SHA256SUMS | sha256sum -c -
```

校验输出必须包含 `OK`：

```text
sodam-0.4.4-1-x86_64.pkg.tar.zst: OK
```

### 3. 安装

```bash
sudo pacman -U ./sodam-${version}-1-${arch}.pkg.tar.zst
```

`pacman` 会自动处理 `alsa-lib`、`pipewire`、`dbus`、`fontconfig`、
`freetype2`、`libxkbcommon` 等依赖；`wireplumber` / `pipewire-media-session`（提供 `pipewire-session-manager`）
为可选依赖，ALSA-only 环境可不装。
二进制默认仍会先尝试 PipeWire，失败后自动回退 ALSA；要跳过尝试可设置 `SODAM_AUDIO_BACKEND=alsa`。

### 4. 启动

命令行启动：

```bash
sodam
```

也可以从桌面环境的应用菜单中启动 **SodaM**。首次启动会进入设置页，按提示扫码登录后即可使用。

后续升级时，从 [Releases](https://github.com/sodahub-org/sodam/releases/latest) 下载新版本的对应架构包，并再次执行 `sudo pacman -U` 即可。

### 方式二：自建 pacman 源（推荐，可直接升级）

每个版本会把官方构建的包打成 pacman 仓库并发布到 GitHub Pages，
加上一行配置就能用 `pacman` 安装、随 `pacman -Syu` 升级：

```ini
# /etc/pacman.conf 末尾
[sodam]
SigLevel = Optional TrustAll
Server = https://sodahub-org.github.io/sodam/$arch
```

```bash
sudo pacman -Sy sodam          # 首次安装
sudo pacman -Syu               # 之后随系统一起升级
```

仓库地址：<https://sodahub-org.github.io/sodam/>（含 `x86_64` 与 `aarch64`）。

说明：包由 GitHub Actions 从源码构建，内容与 Release 里的 `.pkg.tar.zst` 一致，**未做 GPG 签名**，
所以配置的是 `Optional TrustAll`；如需更严格校验请用上面的 `pacman -U` + `SHA256SUMS` 方式。

## macOS 下载安装（Apple Silicon）

macOS 版已在 Apple Silicon（M 系列）真机实测。当前版本为
[`v0.4.4`](https://github.com/sodahub-org/sodam/releases/tag/v0.4.4)，两种安装方式任选。

### 方式一：Homebrew（推荐，预编译 `.app`）

```bash
brew install --cask sodahub-org/tap/sodam
```

升级：

```bash
brew update
brew upgrade --cask sodam
```

Cask 来自官方 tap [sodahub-org/homebrew-tap](https://github.com/sodahub-org/homebrew-tap)，
安装的就是 GitHub Release 里的 Apple Silicon（arm64）预编译包；Intel 机型会被
Homebrew 按架构要求拦下。安装后如仍被 Gatekeeper 拦截，用下面手动安装第 3 步的
`xattr` 命令放行即可。

### 方式二：手动下载安装包

#### 1. 下载并校验

```bash
mkdir -p /tmp/sodam-install
cd /tmp/sodam-install

version=0.4.4
base_url=https://github.com/sodahub-org/sodam/releases/download/v${version}

curl -fLO ${base_url}/SHA256SUMS
curl -fLO ${base_url}/sodam-${version}-macos-aarch64.zip
grep "sodam-${version}-macos-aarch64\.zip$" SHA256SUMS | shasum -a 256 -c -
```

校验输出必须包含 `OK`：

```text
sodam-0.4.4-macos-aarch64.zip: OK
```

#### 2. 安装

```bash
unzip sodam-${version}-macos-aarch64.zip
mv SodaM.app /Applications/
```

也可以在 Finder 里双击解压后，把 **SodaM.app** 拖进「应用程序」文件夹。

#### 3. 首次启动（绕过 Gatekeeper）

当前发行包为 ad-hoc 签名、未经 Apple 公证，首次打开会被 Gatekeeper 拦截，
任选一种方式放行：

```bash
# 去掉隔离属性（推荐）
xattr -cr /Applications/SodaM.app
open -a SodaM
```

或：双击 SodaM.app → 在弹窗中点「取消」→ 打开「系统设置 → 隐私与安全性」→
点「仍要打开」。

#### 4. 启动

从启动台或 Finder 打开 **SodaM**，首次启动会进入设置页，按提示扫码登录后即可使用。
后续升级时，从 [Releases](https://github.com/sodahub-org/sodam/releases/latest) 下载新版本，
重复步骤 2 覆盖到 `/Applications` 即可（配置在
`~/Library/Application Support/sodam/`，不会丢失）。

## Windows 下载安装（x64）

Windows 版已在 Windows 10/11 x64 真机实测，GitHub Release 提供 Inno Setup 安装包
（按用户安装，无需管理员权限），当前版本为
[`v0.4.4`](https://github.com/sodahub-org/sodam/releases/tag/v0.4.4)。

### 方式一：winget（推荐）

Windows 10/11 自带的 winget 会从官方包仓库安装同一个 Inno Setup 安装包：

```powershell
winget install --id sodahub-org.SodaM -e
winget upgrade --id sodahub-org.SodaM -e
```

- 包名是 `sodahub-org.SodaM`，收录在官方的
  [microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs)（社区提交、微软审核合并）。
- `winget show --id sodahub-org.SodaM -e` 可以核对版本、安装器类型与发行信息。
- 新版本通常由官方 `wingetbot` 自动跟进；如果它还没跟上最新 Release，用下面的方式二直接装最新版。

### 方式二：下载安装包

#### 1. 下载并校验

```powershell
mkdir C:\sodam-install; cd C:\sodam-install

$version = "0.4.4"
$base = "https://github.com/sodahub-org/sodam/releases/download/v$version"

Invoke-WebRequest "$base/SHA256SUMS" -OutFile SHA256SUMS
Invoke-WebRequest "$base/sodam-$version-windows-x64-setup.exe" -OutFile "sodam-$version-windows-x64-setup.exe"

$expected = (Select-String -Path SHA256SUMS -Pattern "sodam-$version-windows-x64-setup\.exe$").Line.Split(' ')[0]
$actual = (Get-FileHash "sodam-$version-windows-x64-setup.exe" -Algorithm SHA256).Hash.ToLower()
if ($expected -ne $actual) { throw "SHA256 mismatch!" } else { "SHA256 OK" }
```

输出 `SHA256 OK` 即校验通过。

#### 2. 安装

双击运行安装包，按向导完成安装：

- 默认安装目录 `%LOCALAPPDATA%\Programs\SodaM`
- 自动创建开始菜单快捷方式，可选创建桌面快捷方式

#### 3. 首次启动（SmartScreen 提示）

当前发行包未经代码签名，首次运行可能弹出
**「Windows 已保护你的电脑」**：点击「更多信息」→「仍要运行」即可。

首次启动会进入设置页，按提示扫码登录后即可使用。配置保存在
`%APPDATA%\sodam\config.json`，升级安装不会影响配置。

### 卸载

在「设置 → 应用」或「控制面板 → 程序和功能」中卸载 SodaM；用 winget 装的也可以：

```powershell
winget uninstall --id sodahub-org.SodaM -e
```

## 打包

### Arch Linux（pacman）

```bash
cd packaging/arch
PKGEXT='.pkg.tar.zst' makepkg -sf
sudo pacman -U ./sodam-<version>-<arch>.pkg.tar.zst
```

`scripts/build.sh` 使用 `--offline --locked`；首次构建前先在仓库根目录运行
`cargo fetch --locked` 预热依赖缓存，并用 `makepkg -s` 安装 `makedepends`。

### Debian / Ubuntu（deb）

从已构建的 release 二进制直接打包，不重新编译：

```bash
cargo build --release --locked --workspace
packaging/deb/make-deb.sh <x86_64|aarch64>
sudo apt install ./sodam_<version>_<amd64|arm64>.deb
```

细节见 [`packaging/deb/README.md`](packaging/deb/README.md)。两种包装完都会得到：

```text
/usr/bin/sodam
/usr/share/applications/sodam.desktop
/usr/share/icons/hicolor/256x256/apps/sodam.png
```

`.deb` 另外带 `/usr/share/doc/sodam/{copyright,LICENSE,NOTICE.md}`，pacman 包对应的是
`/usr/share/licenses/sodam/LICENSE`。

## 文档

- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)：分层、线程、播放与导航架构
- [`docs/UI-SPEC.md`](docs/UI-SPEC.md)：主题、布局、尺寸与性能约束
- [`docs/ROADMAP.md`](docs/ROADMAP.md)：已完成能力与后续优先级

## 友情链接

以下项目由第三方独立维护，**不是 SodaM 项目的一部分**，SodaM 不为它们的发布、质量与行为负责；
下面的描述只是帮助你对上号。

- [**myMusic**](https://github.com/mytv-android/myMusic)：Android 端（手机 / 平板 / 折叠屏 / Android TV）的
  同类开源客户端，由 [mytv-android](https://github.com/mytv-android) 维护；Jetpack Compose + Material 3，
  平台能力来自 [music-lib](https://github.com/guohuiyuan/music-lib)；按它的说明，汽水音乐会员整曲的
  签名服务由 SodaM 提供。

## 许可与合规

代码使用 AGPL-3.0-or-later。

SodaM 是独立项目，与字节跳动、抖音或汽水音乐无关。它只面向个人播放自己有权访问的
内容；不得用于公共代理、批量抓取、绕过付费限制或分发凭据。
