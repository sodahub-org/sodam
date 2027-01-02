# 参与 SodaM 开发

SodaM 是**汽水音乐的第三方桌面客户端**（与官方无关），基于 GPUI + Rust。
欢迎 issue、代码、文档和平台适配。动手前先读这份文档，能省掉来回沟通。

- 官网 / 安装说明：<https://sodahub-org.github.io/sodam/>
- 开发者文档：<https://sodahub-org.github.io/sodam/developers.html>
- 反馈问题：用 [issue 模板](https://github.com/sodahub-org/sodam/issues/new/choose)

## 环境要求

| 项目 | 要求 |
| --- | --- |
| Rust | 1.100+（workspace `rust-version`） |
| Arch Linux | 构建和运行依赖见 [PKGBUILD](packaging/arch/PKGBUILD) 的 `makedepends` 和 `depends` |
| Debian / Ubuntu | 安装下方开发包。运行依赖见 [Debian 打包说明](packaging/deb/README.md#依赖对照) |
| Linux 可选运行依赖 | PipeWire 路由需要 `wireplumber` 或 `pipewire-media-session`，纯 ALSA 环境可不装 |
| macOS | macOS 12 及以上，Apple Silicon，完整版 Xcode（编译 Metal shader 需要） |
| Windows | Windows 10/11 x64，VS 2022 Build Tools 的 C++ 工作负载，Git Bash |

在 Debian / Ubuntu 上安装与 [Linux CI](.github/workflows/ci.yml) 一致的构建依赖：

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  build-essential pkg-config git clang \
  libasound2-dev libdbus-1-dev libfontconfig1-dev \
  libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libxcb1-dev libpipewire-0.3-dev
```

## 构建与运行

```bash
git clone https://github.com/sodahub-org/sodam
cd sodam

cargo fetch --locked  # 首次构建先预热依赖；scripts/* 使用 --offline --locked
scripts/check.sh   # cargo check + fmt --check + clippy -D warnings + test
scripts/build.sh   # 构建（--release 出正式包）
scripts/run.sh     # 启动 GUI（带 MemoryMax 护栏）
```

**资源护栏**（这台开发机 15GB 内存、曾因 GPUI 编译触发 OOM）：

- 一律用上面三个脚本，不要裸跑 `cargo build` 做全量 release；
- 编译时不跑 GUI，跑 GUI 时不编译；
- 卡顿时先看 `journalctl -k | grep -iE "drm|flip_done|oom"`。
- Linux 原生 PipeWire 真机用例：`cargo test -p sodam-core --features pipewire pipewire_ -- --ignored`（`sodam-core` 默认不启用 `pipewire` feature，不带 `--features pipewire` 时这两个 `#[ignore]` 用例会被整个 cfg 掉）。
- `sodam-core` 的 `test-support` feature 只给 `sodam` 测试读回 EQ 控制块，不是对外契约；默认构建不启用。

## 代码结构

| 路径 | 职责 |
| --- | --- |
| `crates/sodam-core/` | 领域层：配置、会话、队列、音乐库、播放引擎（**不依赖 GPUI**） |
| `crates/sodam/` | GPUI 应用：入口、Root 状态、动作、托盘、`ui/`、`views/` |
| `packaging/arch/` | PKGBUILD、desktop 文件、`mkrepo.sh`（生成 pacman 源） |
| `packaging/deb/` | `make-deb.sh`（从 release 二进制打 `.deb`） |
| `packaging/homebrew/` | Homebrew Cask |
| `website/` | 官网静态页面（CI 部署到 GitHub Pages） |
| `docs/` | 安装、配置、均衡器、架构、路线图与界面规范 |

各平台的本地打包步骤见[打包指南](packaging/README.md)。

### 本地联调 libresoda（可选）

将 `libresoda` 克隆到与 `sodam` 同级的目录，在 `sodam` 根目录的 `Cargo.toml` 末尾临时添加：

```toml
[patch."https://github.com/sodahub-org/libresoda.git"]
libresoda = { path = "../libresoda" }
```

切换依赖来源后，先在 `sodam` 根目录运行一次 `cargo fetch`（不加 `--locked`）更新本地 `Cargo.lock`，再运行 `scripts/check.sh` 或 `scripts/build.sh`。这两个脚本使用 `--locked`，无法自行更新锁文件。

联调结束后，移除临时 `[patch]` 并还原本次联调产生的 `Cargo.lock` 变更。请勿提交这两处临时改动。

## 开发约定

1. **领域层不依赖 GPUI**：`sodam-core` 保持纯 Rust，可单独测试。
2. **不阻塞渲染线程**：libresoda 的 HTTP/下载是阻塞操作，必须放在 `cx.background_spawn`
   或专用线程，结果回 UI 后 `cx.notify()`。
3. **状态只有一处**：播放、队列、导航、设置都由 `Root` 或 core 模型持有；UI 只读状态、
   生成元素、派发动作。
4. **错误不 panic**：网络/配置错误写进状态行（`Root::status_line`，见 `set_status_text`）
   或页面提示；只有启动期不可恢复错误才允许 panic。
5. **凭据不入库、不入日志**：Cookie、签名 Token、抓包签名头、真实设备指纹禁止提交或打印。
6. **界面文案走 i18n**：新增用户可见文案用 `root.tr` / `root.localized`，中文原文作为
   稳定 key，并同步英文词典。拿不到 `Root` 的纯函数可直接用 `Language::text` / `textf`：
   同一份词典，字面量 key 同样被 i18n 守卫扫描。运行时才拼出来的串用
   `Language::localized_or_raw`：命中词典就翻，没命中原样返回。
7. **接口能力先在 libresoda 打通**：SodaM 只做调用与展示，不绕过 libresoda 直接请求汽水接口。
8. **UI 改动必须真机验证**：用 `scripts/run.sh` 启动确认，不能只过 `cargo check`。
9. **提交前必须跑** `scripts/check.sh`。

## 提交 Pull Request

1. 从 `main` 切分支：`feat/…`、`fix/…`、`docs/…`、`chore/…`。
2. commit message 用类型前缀 + 中文祈使句，例如：
   ```
   fix(media): 修 Linux 托盘「未在播放」与 MPRIS 注册失败不重试
   feat(ui): 播放栏加入播放模式切换
   ```
   正文写清「问题 / 原因 / 修复 / 验证」，比一句「fix bug」有用得多。
3. PR 描述按模板填写（问题、原因、修复、验证、检查清单）。
4. CI 会跑四平台：Linux x86_64 / aarch64、macOS arm64、Windows x64。
5. Review 通过后 squash 合并。

**小改动也要有验证**：能附一条复现命令、一段日志或一张真机截图，review 会快很多。

## 发布流程（维护者）

1. 更新 `Cargo.toml` 的 `[workspace.package] version`、`Cargo.lock` 中的工作区包版本和 `packaging/arch/PKGBUILD` 的 `pkgver`。
2. 先把发布说明写进 `changelog.txt`，直接打**附注 tag**（tag message 就是发布说明），
   随 `main` 一起推：
   ```bash
   git tag -a v0.3.2 -F changelog.txt
   git push origin main && git push origin v0.3.2
   ```
3. tag 触发的 CI 构建四平台产物、创建 GitHub Release，并自动重建 pacman 源与官网。
   ⚠️ macOS zip 不是确定性构建（打包时间戳、ad-hoc 签名等会让两次构建字节不同），
   **cask 的 sha256 一律以 Release 里 `SHA256SUMS` 的值为准**，不要用本地或预构建的值。
4. Release 建好后，从 Release 的 `SHA256SUMS` 取 macOS zip 的真实 sha256，更新
   `packaging/homebrew/sodam.rb`（`version` + `sha256`）后提交推送 `main`。
5. 在 macOS 上运行 `packaging/homebrew/sync-tap.sh`，脚本会使用 BSD `sed`，从 Release 的 `SHA256SUMS` 再次核对校验值并推送到 [homebrew-tap](https://github.com/sodahub-org/homebrew-tap)。

> 手动触发 `release.yml` 也会发布 GitHub Release 和 Pages，可能覆盖已有版本的安装包。仅验证构建时请使用 `scripts/build.sh --release`。

## 行为准则

- 对事不对人，技术分歧用数据说话（日志、复现、基准）。
- 不讨论、不索取任何账号凭据；不发布绕过官方限制的教程。
- 提 issue 前先搜一下，重复的会被合并。
