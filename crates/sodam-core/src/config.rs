//! 应用配置（`~/.config/sodam/config.json`）。

use crate::log_outlet::{log_event, LogLevel, LogTopic};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub(crate) static SETTINGS_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 最近一次应用自己写出的配置内容（确切字节）。
///
/// 热重载轮询拿它和盘上内容逐字节比对：一样就是应用自己的写盘，认领、不提示、
/// 不回滚；不一样就按外部改动处理。存内容而不是只存指纹，是因为 mtime 粒度粗的
/// 盘上，外部写出等长内容可能和自写指纹撞车，只比指纹会把它误认成自己的写盘。
static LAST_SELF_WRITE: Mutex<Option<Vec<u8>>> = Mutex::new(None);

/// 登录设备身份的环境变量名：启动期补全、公共合并与单测共用一份名字。
const ENV_LOGIN_DEVICE_ID: &str = "SODA_LOGIN_DEVICE_ID";
const ENV_LOGIN_INSTALL_ID: &str = "SODA_LOGIN_INSTALL_ID";

/// 登录 Cookie 的环境变量名：补全与「环境里有没有 Cookie」的判断共用。
pub(crate) const ENV_COOKIE_KEY: &str = "SODA_COOKIE";

/// 补环境变量时要不要用 `SODA_COOKIE` 补回登录身份（#192）。
///
/// 用户在界面上显式登出后，本次运行里只跳过 Cookie，其余字段照常补；
/// 启动路径不受影响，重启仍按环境变量走。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvCookieFill {
    /// 与启动时一致：空 Cookie 用环境变量补。
    Allow,
    /// 显式登出后的进程内记号生效：跳过 Cookie。
    Skip,
}

/// 进程环境里是否有非空的 `SODA_COOKIE`：登出提示用，判空口径与补全一致。
pub fn env_cookie_present() -> bool {
    std::env::var(ENV_COOKIE_KEY)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

/// 记下这次写出的配置字节。写盘失败时不要调它——保留上一次成功写出的内容做认领依据。
fn note_self_write(bytes: Vec<u8>) {
    let mut slot = LAST_SELF_WRITE
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    *slot = Some(bytes);
}

/// 最近一次应用自己写出的配置字节；本次运行还没成功写过盘时返回 `None`。
pub fn recent_self_write() -> Option<Vec<u8>> {
    let slot = LAST_SELF_WRITE
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    slot.clone()
}

/// 盘上出现外部内容时，若自写记录还停在 `expected` 这份就清掉，避免以后被误认领。
pub(crate) fn retire_self_write(expected: &[u8]) {
    let mut slot = LAST_SELF_WRITE
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if slot.as_deref() == Some(expected) {
        *slot = None;
    }
}

/// 配置文件加载结果：启动与热重载共用，能区分「不存在」「正常」「存在但坏了」。
///
/// 「坏了」时内存保持当前设置、文件绝不覆盖；上层据此提示并尝试备份恢复。
#[derive(Debug, Clone)]
pub enum LoadOutcome {
    /// 文件不存在（携带内置默认值）。
    NotFound(Settings),
    /// 解析成功（已做旧格式迁移、数值钳制与字段容错）。
    ///
    /// `needs_write_back` 表示内存里的修正需要写回文件：旧格式迁移、签名服务
    /// 列表归一化、「env 绑定目的地不明」标记翻转，或写出了绑定地址
    /// （`signer_env_url`）——这些都是落盘的字段，改了盘上就得跟着变。
    Loaded {
        settings: Settings,
        needs_write_back: bool,
    },
    /// 文件存在但读不出或解析失败。`error` 带大致出错位置，供界面提示。
    Corrupt { error: String },
}

/// 一条签名服务（#321）：地址 + 可选 token。
///
/// 展示名由地址推导（`signers::signer_display_name`），不单独落盘；
/// token 是敏感信息，只存本地配置文件，界面一律掩码显示。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignerService {
    /// 签名端点地址（libmssdk 的 `/sign`）。
    pub url: String,
    /// 该服务的 token（`Authorization: Bearer`），服务端没开鉴权时留空。
    #[serde(default)]
    pub token: String,
}

/// 与 libresoda / libmssdk 对接需要的全部设置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 签名服务地址（libmssdk 的 `/sign`，VIP 整曲必需）。
    ///
    /// #321 起它不再是独立配置项，而是 [`Self::signers`] 激活项的**镜像**：
    /// 会话与界面读这里，切换服务由 [`Self::normalize_signers`] 同步。
    pub signer_url: String,
    /// 签名服务 token（`Authorization: Bearer`），服务端没开鉴权时留空。同上，镜像激活项。
    pub signer_token: String,
    /// 签名服务列表（#321）：可在设置页选择 / 切换 / 增删。
    /// 空列表按旧配置迁移（见 [`Self::normalize_signers`]）；内置公共项始终在场。
    #[serde(default)]
    pub signers: Vec<SignerService>,
    /// 激活服务在 [`Self::signers`] 里的下标，越界时由归一化钳回 0。
    #[serde(default)]
    pub active_signer: usize,
    /// 文件是**旧扁平签名配置**（加载时没有服务列表，只有 `signer_url/token`）。
    /// 仅运行期标记，不落盘：`QISHUI_SIGNER_URL/TOKEN` 环境变量只对这类配置
    /// 生效（PR #348 二轮审查：已保存服务列表的配置绝不能拿到指向别的服务的
    /// 环境变量凭据，详见 [`Self::apply_signer_env`]）。
    #[serde(skip)]
    pub flat_signer_config: bool,
    /// 原来激活的那条服务被丢掉了（地址非法）：镜像随之落到兜底的内置服务上，
    /// 「用户本来用哪台」这件事要单独记着，否则 env 的 token 会绑到兜底服务上。
    /// 仅运行期标记，不落盘。
    #[serde(skip)]
    pub signer_active_dropped: bool,
    /// 加载时文件里的 `signer_token` 是否**显式为空**（PR #348 三轮审查）：
    /// 归一化会先给缺 token 的默认条目补上出厂值，env token 的「补空」判定
    /// 要看加载时的原始状态，否则用户「URL 用默认、token 用 env」的用法失效。
    #[serde(skip)]
    pub flat_signer_token_was_empty: bool,
    /// 加载时文件里的 `signer_url` 非空但校验不过：归一化会把这条丢掉，丢掉之后
    /// 「用户本来指着哪台服务」就无从得知。只给 token 的环境变量不能因为地址没了
    /// 就顺手绑到镜像上（镜像此时是内置公共服务）。仅运行期标记，不落盘。
    #[serde(skip)]
    pub flat_signer_url_rejected: bool,
    /// 环境变量选定过签名服务（PR #348 三轮审查）：只记**资格**，不记任何
    /// 凭据。旧扁平配置 + env URL 首次启动时置位并随迁移落盘——迁移把列表
    /// 写进文件后配置不再是扁平的，靠这个标志保留 env 覆盖资格（token 轮换
    /// 继续生效）；面板里的显式选择会清掉它（显式选择优先于 env）。
    #[serde(default)]
    pub signer_env_selected: bool,
    /// 落盘时记不住 env token 的目的地：env 指向的是没保存过的外部服务，或用户
    /// 配置里的地址被拒 / 被丢（镜像落到兜底的内置服务上）。目的地不明就不能把
    /// 凭据发出去——绑定地址留空本身挡不住（落盘后就没有可比的东西了）。
    #[serde(default)]
    pub signer_env_destination_unknown: bool,
    /// 环境变量 token 只给 token、没给 URL 时，它绑定的那个服务地址
    /// （PR #348 四审审查）：只记**目的地**，不记凭据。`QISHUI_SIGNER_TOKEN`
    /// 单独存在时无法从环境里看出它是给哪台服务配的，只能按首次生效时的
    /// 镜像地址记住；之后加载只在激活地址仍是它时补 token，绝不把 token
    /// 配到别的服务上。显式选择服务时清空。
    #[serde(default)]
    pub signer_env_url: String,
    /// 这枚 Cookie 是 `SODA_COOKIE` 补进来的：落盘前会被清掉，不写进配置文件。
    ///
    /// 仅运行期标记，不落盘（`serde(skip)`）。扫码登录写入真 Cookie 时由
    /// [`Self::apply_login_cookie_to`] 清掉，那枚该存。
    #[serde(skip)]
    pub cookie_from_env: bool,
    /// 登录 Cookie（扫码登录成功后写入）。
    pub cookie: String,
    /// 设备指纹：必须与签名器一致（签名器 `/config` 可查）。
    pub device_id: String,
    pub iid: String,
    pub fp: String,
    /// 扫码登录用的设备身份（passport），与上面的签名设备 `device_id/iid/fp` 是两套东西。
    ///
    /// 汽水服务端按 `device_id` 做风控；同一个身份持续使用后才补发 `odin_tt`。
    /// 首次生成后写入 config.json，退出登录不清除，只有显式重置登录设备才轮换。
    pub login_device_id: String,
    pub login_install_id: String,
    /// 音质偏好：只存**意图**——`auto` 或一个具体档位
    ///（`hires` / `lossless` / `dolby` / `highest` / `medium` / `low`）。
    ///
    /// 空串是历史写法，按 `auto` 读；新写入一律写 `auto`。实际拿到哪一档由服务端按
    /// 账号权益与曲目可用性决定，不落盘（见 [`crate::quality`]）。
    pub quality: String,
    /// 音质偏好来源：记录是用户选择（`user`）、程序推导（`derived`）还是旧配置未知（`unknown`）。
    #[serde(default)]
    pub quality_source: crate::quality::QualitySource,
    /// Linux 音频输出方式：`auto`（默认，优先 PipeWire 失败回退 ALSA）/ `pipewire` / `alsa`。
    /// 非 Linux 平台保留字段但不生效。
    #[serde(default = "crate::audio_config::default_backend")]
    pub audio_backend: String,
    /// 输出采样率：`44100` / `48000` / `96000` / `192000`。
    /// 默认 48000；开流时应用，改动会重建输出并从原位置续播。
    #[serde(default = "crate::audio_config::default_sample_rate")]
    pub audio_sample_rate: u32,
    /// 当前音量与静音前音量（0..=1）。旧配置缺字段时沿用 100%。
    pub volume: f32,
    pub volume_before_mute: f32,
    /// 播放模式：列表循环 / 单曲循环 / 随机播放。旧配置缺字段时用列表循环。
    #[serde(default)]
    pub play_mode: crate::queue::PlayMode,
    /// 音频磁盘缓存上限（MiB），默认 10 GiB，设置页可调整。
    pub audio_cache_limit_mb: u64,
    /// 是否保存搜索框历史；关闭时同时清空已有记录。
    pub search_history_enabled: bool,
    /// 最近搜索词（最近在前，最多 10 条，仅保存在本机）。
    pub search_history: Vec<String>,
    /// 仅保存在本机，用稳定的模式标识统计主动点击，不进入会话输入。
    pub mode_clicks: std::collections::BTreeMap<String, u64>,
    /// 界面主题：`dark` / `light`；空 = 第一次启动跟随系统偏好。
    pub theme: String,
    /// 深浅主题都可跟随当前封面的色相。
    pub cover_tint: bool,
    /// 界面语言：`zh` / `en`；空或 `auto` = 跟随系统语言。
    pub language: String,
    /// Linux 下是否自绘窗口控制按钮：`auto`（默认，按桌面装饰能力）/ `always` / `never`。
    /// Windows 与 macOS 由系统负责，此项不生效。
    pub titlebar: String,
    /// 关闭主窗口时的行为：`ask` / `hide` / `quit`。
    /// 空串 = 没选过，按平台默认：有托盘就收进托盘，没托盘就退出（见 [`CloseAction::decide`]）。
    pub close_action: String,
    /// 播放/暂停快捷键（gpui 的 keystroke 写法，如 `space`、`ctrl-left`）。
    /// 空串 = 用内置默认值 `DEFAULT_SHORTCUT_*`。
    pub shortcut_toggle: String,
    /// 上一首。
    pub shortcut_previous: String,
    /// 下一首。
    pub shortcut_next: String,
    /// 音量加。
    pub shortcut_volume_up: String,
    /// 音量减。
    pub shortcut_volume_down: String,
    /// 详细日志：打开后把六个话题都提到 DEBUG，即时生效、重启保持。
    ///
    /// 与环境变量是并集关系——两边都只能「记更多」，不存在谁覆盖谁。
    #[serde(default)]
    pub detailed_logs: bool,
    /// 均衡器设置：默认关闭且平直；归一化见 [`Self::normalize_eq`]。
    #[serde(default)]
    pub eq: crate::eq::EqSettings,
}

/// 会话初始化要用的那几样东西：登录凭据、签名与设备身份、音质意图。
///
/// 会话只认这一份，别的设置（音量、缓存上限、播放模式、主题、语言、标题栏、
/// 快捷键、搜索历史、详细日志）改了就当场生效，不用重建会话。
///
/// 哪些字段算会话输入，边界只在 [`Settings::session_inputs`] 那一张表里；
/// 那边解构 `Settings` 不写 `..`，加了字段不表态算不算，就编译不过。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionInputs {
    /// 登录 Cookie。
    pub cookie: String,
    /// 签名服务地址（libmssdk 的 `/sign`，VIP 整曲必需）。
    pub signer_url: String,
    /// 签名服务 token。
    pub signer_token: String,
    /// 签名设备指纹三件套，必须与签名器一致。
    pub device_id: String,
    pub iid: String,
    pub fp: String,
    /// 扫码登录用的设备身份（passport），与上面的签名设备是两套东西。
    pub login_device_id: String,
    pub login_install_id: String,
    /// 音质**意图**（`auto` 或某个具体档位）。
    pub quality: String,
    /// 意图的来源。会话自己不读它，但它和档位是一对：只改来源同样算换了会话输入。
    pub quality_source: crate::quality::QualitySource,
}

impl SessionInputs {
    /// 当前音质**意图**。
    pub fn quality_intent(&self) -> crate::quality::QualityIntent {
        crate::quality::QualityIntent::parse(&self.quality)
    }

    /// 扫码登录设备身份。转进来的这份可能是空的：补身份是 [`Settings::ensure_login_device`]
    /// 的活，在抄成 `SessionInputs` 之前就该补好。
    pub fn login_device(&self) -> libresoda::soda::qr_login::QrDevice {
        qr_device(&self.login_device_id, &self.login_install_id)
    }

    /// 有没有登录凭据。
    pub fn has_cookie(&self) -> bool {
        !self.cookie.trim().is_empty()
    }
}

impl From<&Settings> for SessionInputs {
    fn from(settings: &Settings) -> Self {
        settings.session_inputs()
    }
}

impl From<Settings> for SessionInputs {
    /// 已经拿到所有权，字段直接搬走：会话是每个后台请求都新建一份的，
    /// 没必要为了这一步再把每个 `String` 拷一遍。
    fn from(settings: Settings) -> Self {
        let Settings {
            signer_url,
            signer_token,
            cookie,
            device_id,
            iid,
            fp,
            login_device_id,
            login_install_id,
            quality,
            quality_source,
            ..
        } = settings;
        Self {
            cookie,
            signer_url,
            signer_token,
            device_id,
            iid,
            fp,
            login_device_id,
            login_install_id,
            quality,
            quality_source,
        }
    }
}

fn qr_device(device_id: &str, install_id: &str) -> libresoda::soda::qr_login::QrDevice {
    libresoda::soda::qr_login::QrDevice {
        device_id: device_id.to_string(),
        install_id: install_id.to_string(),
    }
}

/// 播放与音量快捷键的内置默认值。
///
/// 播放/暂停三平台都用 `Space`；上一首/下一首按平台分开：
/// * macOS 用 `⌘←` / `⌘→`（Apple Music 就是这两个键）。**不能用 `⌃←`/`⌃→`**：
///   那是系统「切换桌面（Move left/right a space）」的默认快捷键，真键盘按下去
///   会被系统先吃掉，应用根本收不到（`com.apple.symbolichotkeys` 里的 key 79/81）。
/// * Windows / Linux 用 `Ctrl+←` / `Ctrl+→`（浏览器与播放器的通行做法，系统没占用）。
///
/// 播放操作绑在 `!input` 上下文上，所以在文本框里 `⌘←` 仍是「行首」，不受影响。
///
/// 音量加/减与上一首/下一首成套，用同一套主修饰键。
pub const DEFAULT_SHORTCUT_TOGGLE: &str = "space";
#[cfg(target_os = "macos")]
pub const DEFAULT_SHORTCUT_PREVIOUS: &str = "cmd-left";
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_SHORTCUT_PREVIOUS: &str = "ctrl-left";
#[cfg(target_os = "macos")]
pub const DEFAULT_SHORTCUT_NEXT: &str = "cmd-right";
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_SHORTCUT_NEXT: &str = "ctrl-right";
#[cfg(target_os = "macos")]
pub const DEFAULT_SHORTCUT_VOLUME_UP: &str = "cmd-up";
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_SHORTCUT_VOLUME_UP: &str = "ctrl-up";
#[cfg(target_os = "macos")]
pub const DEFAULT_SHORTCUT_VOLUME_DOWN: &str = "cmd-down";
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_SHORTCUT_VOLUME_DOWN: &str = "ctrl-down";

/// 配置为空（或只有空白）时回退到内置默认值。
fn effective_shortcut<'a>(value: &'a str, default: &'a str) -> &'a str {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        default
    } else {
        trimmed
    }
}

/// 把旧版本录制时写下的**显示形式**改回可解析的规范存储串。
///
/// 只认三类无歧义的本应用产物，其余一律返回 `None`（保持原样）：
/// * 符号修饰键：`^`→`ctrl`、`⌥`→`alt`、`⇧`→`shift`、`⌘`/`⊞`/`❖`→本平台主修饰键；
/// * 符号键名：`←↑→↓`→`left/right/up/down`；
/// * 被大写化的单字符键：`ctrl-A`→`ctrl-a`（旧 Display 把 `Ctrl+K` 写成大写，
///   而 parse 把大写读成「带 shift」，所以小写化是还原用户本意）。
///
/// 已经是合法 ASCII 写法的（`ctrl-left`、`cmd-left`、`secondary-a`）**一概不改**：
/// 改写用户自己写进配置文件的值，会让他找不到原来写的是什么。认不出的值留给设置页
/// 标成「未生效」，不在这里猜。
fn normalize_legacy_keystroke(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let looks_like_our_output = !value.is_ascii()
        || value.split('-').any(|part| {
            let mut chars = part.chars();
            matches!(chars.next(), Some(ch) if ch.is_ascii_uppercase()) && chars.next().is_none()
        });
    if !looks_like_our_output {
        return None;
    }

    let mut function = false;
    let mut control = false;
    let mut alt = false;
    let mut platform = false;
    let mut shift = false;
    let mut key = String::new();
    for component in value.split('-') {
        match component {
            "" => {}
            "ctrl" | "control" => control = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "fn" | "function" => function = true,
            "secondary" | "cmd" | "command" | "super" | "win" => platform = true,
            "left" | "right" | "up" | "down" => key = component.to_string(),
            other => {
                for ch in other.chars() {
                    match ch {
                        '^' => control = true,
                        '⌥' => alt = true,
                        '⇧' => shift = true,
                        '⌘' | '⊞' | '❖' => platform = true,
                        '←' => key = "left".into(),
                        '→' => key = "right".into(),
                        '↑' => key = "up".into(),
                        '↓' => key = "down".into(),
                        ch if ch.is_ascii_uppercase() => key.push(ch.to_ascii_lowercase()),
                        ch if ch.is_ascii() => key.push(ch),
                        _ => return None,
                    }
                }
            }
        }
    }
    if key.is_empty() {
        return None;
    }

    let mut parts: Vec<&str> = Vec::with_capacity(6);
    if function {
        parts.push("fn");
    }
    if control {
        parts.push("ctrl");
    }
    if alt {
        parts.push("alt");
    }
    if platform {
        // 与 gpui `Keystroke::unparse` 的写法一致，免得同一个修饰键在配置里有两种拼法
        // （`secondary` 在非 macOS 上会被 parse 成 ctrl，绝不能拿来表示徽标键）。
        parts.push(if cfg!(target_os = "macos") {
            "cmd"
        } else if cfg!(target_os = "windows") {
            "win"
        } else {
            "super"
        });
    }
    if shift {
        parts.push("shift");
    }
    parts.push(key.as_str());
    let normalized = parts.join("-");
    (normalized != value).then_some(normalized)
}

/// 项目自建的签名服务（sodahub-org 部署）：开箱即用，可在设置里改成别的实例。
/// 2026-11 起默认走 Cloudflare Tunnel + HTTPS，源站不再直接暴露公网。
pub const DEFAULT_SIGNER_URL: &str = "https://signer.lingchuanbio.com/sign";
/// 上面那台服务的 token（等同取流能力，别外传；换服务时在设置里替换）。
pub const DEFAULT_SIGNER_TOKEN: &str = "b356ad402bc31ee9e5a99cfdbf41eaa39961a562251c3359";

/// 内置社区公共签名服务（issue #321 楼主提供）：与默认签名服务同等待遇——
/// 始终在场、置顶展示、不可删除、可一键恢复；token 随内置常量携带。
pub const BUILTIN_COMMUNITY_SIGNER_URL: &str = "https://signer.xxx91n.com/sign";

/// 内置社区公共签名服务的 token（随代码常量分发，不在日志 / 状态行 / 界面出现）。
pub const BUILTIN_COMMUNITY_SIGNER_TOKEN: &str = "79a91f8685c343e2cc6ade18ada6ccaadcd17578cf1cea59";

/// 换服务前的那台内置实例，2026-10 起已下线。
/// 老版本的默认值会落进 config.json，所以读取时要把它们迁到当前默认值，
/// 否则老用户会一直指着一台死掉的服务。
const LEGACY_SIGNER_URL: &str = "http://222.186.10.201:8921/sign";
const LEGACY_SIGNER_TOKEN: &str = "05f8089b8c5f60c63f2a6dcfe1028d28ee2725a504f3e59b";

/// 上一版的内置实例（明文 HTTP，transition 期仍对老客户端开放）。
/// 读取到它时只把地址换成当前默认值，token 不变。
const PREVIOUS_SIGNER_URL: &str = "http://103.236.75.83:8899/sign";

/// Linux 下自绘窗口控制按钮（标题栏）的策略。
///
/// 不同桌面对 xdg-decoration 的回答差别很大：
/// * GNOME 等：协商成客户端装饰，告诉应用「你自己画」——必须自绘，否则没有按钮；
/// * Hyprland / sway 等 wlroots 平铺桌面：协商成服务端装饰，但自己同样不画标题栏，
///   这类桌面上窗口本来就由键盘/手势管理，通常不需要应用再画一套。
///
/// 所以默认 `Auto` 直接跟随协商结果，需要时可在设置里强制开或关。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TitlebarMode {
    /// 按桌面协商结果决定（默认）。
    #[default]
    Auto,
    /// 始终自绘。
    Always,
    /// 始终不自绘。
    Never,
}

impl TitlebarMode {
    pub fn from_key(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "always" | "on" | "show" => Self::Always,
            "never" | "off" | "hide" => Self::Never,
            _ => Self::Auto,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    /// `client_decorated` 来自 gpui 的 `Decorations::Client`：桌面是否要求应用自绘。
    pub fn draws_titlebar(self, client_decorated: bool) -> bool {
        match self {
            Self::Auto => client_decorated,
            Self::Always => true,
            Self::Never => false,
        }
    }
}

/// 关闭主窗口时的行为。
///
/// 「收进托盘」成立的前提是桌面真有托盘可收：GNOME 3.26 起默认不提供
/// StatusNotifier 宿主，收进去就成了一个看不见也退不掉的进程。
/// 所以没有托盘时一律降级成退出，而不是把用户关在门外。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// 每次关窗都问一句。
    Ask,
    /// 收进托盘，后台继续播放。
    Hide,
    /// 直接退出应用。
    Quit,
}

impl CloseAction {
    /// 配置里的写法；空串或不认识的写法都算「没选过」。
    pub fn from_key(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "hide" | "tray" => Some(Self::Hide),
            "quit" | "exit" => Some(Self::Quit),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Hide => "hide",
            Self::Quit => "quit",
        }
    }

    /// 这次关窗实际该怎么做。规则只在这一处，别处别再解析一遍配置。
    pub fn decide(stored: &str, tray_available: bool) -> Self {
        Self::decide_from(Self::from_key(stored), tray_available)
    }

    /// 同 [`Self::decide`]，只是配置已经解析过：调用方还要用 `stored` 做别的判断时用它。
    ///
    /// * 用户选过就照办，只有「收进托盘」在没有托盘时降级成退出。
    /// * 没选过：有托盘就沿用原来的「收进托盘」，没托盘就直接退出。
    pub fn decide_from(stored: Option<Self>, tray_available: bool) -> Self {
        match stored {
            Some(Self::Hide) if !tray_available => Self::Quit,
            Some(action) => action,
            None if tray_available => Self::Hide,
            None => Self::Quit,
        }
    }
}

/// 解析配置文本：先按整份解析；失败时做字段级容错（类型不对的字段丢掉补默认值，
/// 其余照常生效），只有语法坏或结构对不上才报错。错误信息带大致行列位置
/// （`line X column Y`——领域层不知道界面语言，位置信息用语言无关的技术写法）。
fn parse_settings_text(text: &str) -> Result<Settings, String> {
    match serde_json::from_str::<Settings>(text) {
        Ok(settings) => Ok(settings),
        Err(first) => {
            let location = format!("line {} column {}", first.line(), first.column());
            let mut value: serde_json::Value = match serde_json::from_str(text) {
                Ok(value) => value,
                // 连 JSON 都不是（或写到一半被截断）：语法损坏，原样报出去。
                Err(_) => return Err(format!("{location}: {first}")),
            };
            let dropped = sanitize_config_value(&mut value);
            let settings = serde_json::from_value::<Settings>(value)
                .map_err(|err| format!("{location}: {err}"))?;
            if !dropped.is_empty() {
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "config_fields_dropped",
                    &[("fields", dropped.join(",").as_str())],
                );
            }
            Ok(settings)
        }
    }
}

/// 解析配置字节（写队列落盘前要读盘上那份 Cookie，走这里）：与文本路径共用字段级容错，
/// 单个字段坏了不连累整份读写。
pub(crate) fn parse_settings_bytes(bytes: &[u8]) -> Result<Settings, String> {
    let text = std::str::from_utf8(bytes).map_err(|err| format!("invalid utf-8: {err}"))?;
    parse_settings_text(text)
}

/// 字段级容错：类型不符合的字段直接删掉，让 `serde(default)` 补默认值，
/// 不连累同一份文件里的其它字段（尤其 Cookie 与设备身份）。
/// 类型对但值不认识（未知播放模式、未知音质来源）由字段自己的反序列化回退默认。
fn sanitize_config_value(value: &mut serde_json::Value) -> Vec<String> {
    let Some(object) = value.as_object_mut() else {
        return Vec::new();
    };
    let mut dropped = Vec::new();
    let mut drop_unless = |key: &str, keep: &dyn Fn(&serde_json::Value) -> bool| {
        if let Some(field) = object.get(key) {
            if !keep(field) {
                object.remove(key);
                dropped.push(key.to_string());
            }
        }
    };
    let is_string = |value: &serde_json::Value| value.is_string();
    let is_bool = |value: &serde_json::Value| value.is_boolean();
    // 数字字段按目标类型校验：`-1` 是合法 JSON number 但进不了 u64，
    // 放过去会让整份配置解析失败（#185）。
    let is_f32 = |value: &serde_json::Value| serde_json::from_value::<f32>(value.clone()).is_ok();
    let is_u64 = |value: &serde_json::Value| serde_json::from_value::<u64>(value.clone()).is_ok();
    let is_supported_rate = |value: &serde_json::Value| {
        serde_json::from_value::<u32>(value.clone())
            .is_ok_and(|rate| crate::audio_config::SUPPORTED_RATES.contains(&rate))
    };
    let is_known_backend = |value: &serde_json::Value| {
        value
            .as_str()
            .is_some_and(crate::audio_config::is_known_backend)
    };
    let is_usize =
        |value: &serde_json::Value| serde_json::from_value::<usize>(value.clone()).is_ok();
    // 字符串数组：元素类型也要对得上。
    let is_string_array = |value: &serde_json::Value| {
        value
            .as_array()
            .is_some_and(|items| items.iter().all(serde_json::Value::is_string))
    };
    // 签名服务列表（#321）：整体按目标类型校验，条目里的坏字段交给
    // `SignerService` 自己的 `serde(default)`；整表类型不对就丢掉整表，
    // 让默认值（含内置项保障）兜底，不连累其它字段（PR #348 审查意见）。
    let is_signer_list = |value: &serde_json::Value| {
        serde_json::from_value::<Vec<SignerService>>(value.clone()).is_ok()
    };
    for key in [
        "signer_url",
        "signer_token",
        "cookie",
        "device_id",
        "iid",
        "fp",
        "login_device_id",
        "login_install_id",
        "quality",
        "theme",
        "language",
        "titlebar",
        "close_action",
        "shortcut_toggle",
        "shortcut_previous",
        "shortcut_next",
        "shortcut_volume_up",
        "shortcut_volume_down",
        "play_mode",
        "quality_source",
        // 环境变量 token 绑定的服务地址（PR #348 四审）：不是凭据，但类型
        // 不对时同样要丢掉，否则整份文件都读不出来（丢 Cookie 与设备身份）。
        "signer_env_url",
    ] {
        drop_unless(key, &is_string);
    }
    for key in ["volume", "volume_before_mute"] {
        drop_unless(key, &is_f32);
    }
    drop_unless("audio_cache_limit_mb", &is_u64);
    drop_unless("audio_backend", &is_known_backend);
    drop_unless("audio_sample_rate", &is_supported_rate);
    drop_unless("active_signer", &is_usize);
    drop_unless("signers", &is_signer_list);
    // 布尔字段（PR #348 四审）：`signer_env_selected` 从 config.json 读，
    // 非布尔值（如字符串 "true"）会让严格解析与容错重试一起失败，
    // 整份配置退默认值、连 Cookie 一起丢——类型不对就丢这个字段。
    for key in [
        "search_history_enabled",
        "cover_tint",
        "detailed_logs",
        "signer_env_selected",
        "signer_env_destination_unknown",
    ] {
        drop_unless(key, &is_bool);
    }
    drop_unless("search_history", &is_string_array);
    drop_unless("mode_clicks", &|v| {
        v.as_object()
            .is_some_and(|m| m.values().all(serde_json::Value::is_u64))
    });
    // 均衡器设置：只接受 JSON 对象；非对象整段丢掉，对象内的坏字段
    // 由 `EqSettings` 自己的宽松反序列化修复，好自定义预设保留。
    let is_eq = |value: &serde_json::Value| {
        serde_json::from_value::<crate::eq::EqSettings>(value.clone()).is_ok()
    };
    drop_unless("eq", &is_eq);
    dropped
}

/// 最近可用备份的路径：与主文件同目录（`config.json` → `config.json.bak`）。
pub fn settings_backup_path(path: &Path) -> PathBuf {
    path.with_extension("json.bak")
}

/// 把一份可用配置原子写入备份文件（与主文件同目录）。每次成功加载后调用一次，
/// 主文件损坏时靠它恢复。与保存共用同一把写锁，避免与并发保存互相踩（#185）。
pub fn write_settings_backup(path: &Path, settings: &Settings) -> std::io::Result<()> {
    let _guard = SETTINGS_WRITE_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    write_settings_backup_locked(path, settings)
}

fn write_settings_backup_locked(path: &Path, settings: &Settings) -> std::io::Result<()> {
    let backup = settings_backup_path(path);
    let parent = backup
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    // 备份与主文件同一套规则：env 覆盖的镜像凭据不进备份（PR #348 三轮审查）。
    let snapshot = settings.persisted_snapshot();
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&serde_json::to_vec_pretty(&snapshot).map_err(std::io::Error::other)?)?;
    file.persist(&backup).map_err(|err| err.error)?;
    Ok(())
}

/// 读取主文件的备份（同样做字段级容错）。备份也读不出时返回 `None`。
/// 与保存共用同一把写锁，读到一半不会被并发的隔离改名/保存打断。
pub fn load_settings_backup(path: &Path) -> Option<Settings> {
    let _guard = SETTINGS_WRITE_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let text = std::fs::read_to_string(settings_backup_path(path)).ok()?;
    let mut settings = parse_settings_text(&text).ok()?;
    settings.normalize_eq();
    Some(settings)
}

/// 把坏掉的主文件改名保留（`config.json` → `config.json.bad-<毫秒时间戳>`），
/// 返回保留路径；改名失败（目录只读等）返回 `None`。
/// 与保存共用同一把写锁：并发保存可能正要覆盖这份坏文件，先到先得。
pub fn quarantine_corrupt_file(path: &Path) -> Option<PathBuf> {
    let _guard = SETTINGS_WRITE_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    quarantine_corrupt_file_locked(path)
}

/// [`Self::save_to_locked`] 持锁期间用的隔离变体（锁不可重入，勿混用）。
fn quarantine_corrupt_file_locked(path: &Path) -> Option<PathBuf> {
    let bad_path = quarantine_target(path)?;
    std::fs::rename(path, &bad_path).ok()?;
    Some(bad_path)
}

/// 坏文件隔离的目标名：`config.json` → `config.json.bad-<毫秒时间戳>`。
///
/// 只算名字、不动文件：读盘阶段先定好目标，真正改名留给写队列在后台做（#191）。
fn quarantine_target(path: &Path) -> Option<PathBuf> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let stamp = now.as_millis();
    Some(path.with_extension(format!("json.bad-{stamp}")))
}

/// 把坏文件改名到预先算好的目标。调用方必须持有 `SETTINGS_WRITE_LOCK`（锁不可重入）。
fn quarantine_corrupt_file_to_locked(path: &Path, bad_path: &Path) -> std::io::Result<()> {
    std::fs::rename(path, bad_path)
}

/// 启动期加载的恢复结果：主文件损坏时用了哪条路，界面据此提示（#185）。
#[derive(Debug, Clone)]
pub enum StartupRecovery {
    /// 已从备份恢复；坏文件改名保留在 `bad_path`。
    RecoveredFromBackup { bad_path: PathBuf },
    /// 无备份可用：默认值启动，坏文件原样保留；`error` 是损坏详情。
    FellBackToDefaults { error: String },
}

/// 启动加载的内存结果：设置、恢复提示，以及需要在后台补做的落盘修正。
pub struct StartupLoad {
    pub settings: Settings,
    pub recovery: Option<StartupRecovery>,
    /// 启动前主文件不存在（首启）：旧行为会在启动时创建配置文件。
    pub first_run: bool,
    /// 读盘前记下的文件指纹：热重载基线与后台回写的并发保护都用这一份。
    pub baseline: Option<crate::config_watch::Fingerprint>,
    /// 落盘修正（备份刷新 / 迁移回存 / 损坏隔离与恢复写回）。默认值启动时为 `None`。
    pub write_back: Option<StartupWriteBack>,
}

/// 开发后门：把启动回存故意拖慢，用来验证退出前会等它写完（#198）。
///
/// 只在 debug 构建生效，取值上限 10 秒，防止误设把应用拖死。
/// 用法：设 `SODAM_DEBUG_SLOW_CONFIG_PERSIST_MS=1500` 启动，开窗后立刻从托盘退出，
/// 重启确认 `config.json` 已经按合并后的内容写出来。
#[cfg(debug_assertions)]
fn debug_delay_persist() {
    let Ok(ms) = std::env::var("SODAM_DEBUG_SLOW_CONFIG_PERSIST_MS") else {
        return;
    };
    if let Ok(ms) = ms.trim().parse::<u64>() {
        std::thread::sleep(Duration::from_millis(ms.min(10_000)));
    }
}

#[cfg(not(debug_assertions))]
fn debug_delay_persist() {}

/// 启动期欠下的落盘修正：读盘阶段只收集，交给写队列的线程执行（#191）。
///
/// 这几步都是有副作用的小文件操作，不能放在 UI 线程；失败只上报，不影响本次运行。
pub struct StartupWriteBack {
    path: PathBuf,
    settings: Settings,
    /// 损坏路径：坏文件改名到这个目标，再做恢复写回。
    quarantine_to: Option<PathBuf>,
    /// 迁移 / 补身份后是否需要回存主文件。
    save_main: bool,
    /// 读盘前的文件指纹：回写前对不上就说明外部改过，放弃覆盖。
    expected: Option<crate::config_watch::Fingerprint>,
}

impl StartupWriteBack {
    /// 首启时把合并过环境变量的这份内存设置登记为落盘内容。
    ///
    /// 里面带着 env 来源的 Cookie 与签名 token——落盘前 [`Settings::persisted_snapshot`]
    /// 会把它们剥掉，写进文件的只有设备身份、音量这些该留的字段。
    pub fn adopt_settings(&mut self, settings: Settings) {
        self.settings = settings;
    }

    /// 执行落盘修正。阻塞调用，必须在后台线程跑；返回第一处失败。
    ///
    /// 主文件保存与备份刷新在同一把写锁内完成：要么一起刷新到同一份内容，要么都不动。
    /// 回写前指纹对不上（外部已改过文件）就整体跳过，交给热重载应用新内容。
    pub fn persist(self) -> Result<(), String> {
        debug_delay_persist();
        let _guard = SETTINGS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if crate::config_watch::fingerprint(&self.path) != self.expected {
            log_event(
                LogLevel::Warn,
                LogTopic::App,
                "startup_config_write_back_skipped",
                &[],
            );
            return Ok(());
        }
        let mut first_error: Option<String> = None;
        if let Some(bad_path) = self.quarantine_to.as_deref() {
            match quarantine_corrupt_file_to_locked(&self.path, bad_path) {
                Ok(()) => {}
                // 等待期间坏文件已被删掉：没有要保留的原件，按成功继续恢复写回。
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    first_error.get_or_insert_with(|| format!("隔离坏配置失败：{err}"));
                }
            }
        }
        if self.save_main {
            // 取快照，不写内存那份：首启这里登记的正是合并过环境变量的设置，
            // 直接写会把 `SODA_COOKIE` 的 Cookie 落进配置文件。
            if let Err(err) = self
                .settings
                .persisted_snapshot()
                .save_to_locked(&self.path)
            {
                first_error.get_or_insert_with(|| format!("回存配置失败：{err}"));
            }
        }
        // `save_to_locked` 内部会吞掉备份写错误，所以这里总是单独刷新一次并报告失败，
        // 避免主文件保存成功、备份没更新却没人知道。
        if let Err(err) = write_settings_backup_locked(&self.path, &self.settings) {
            first_error.get_or_insert_with(|| format!("写配置备份失败：{err}"));
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// 启动加载：只读 + 内存修正，不写盘（#191）。
///
/// 正常路径读主文件、补环境变量、生成登录设备身份并做旧格式迁移，全部只在内存里；
/// 该落盘的修正放进 [`StartupWriteBack`]，由调用方交给写队列在后台线程执行。
/// 主文件损坏时先试备份——备份可用就用备份继续、坏文件改名保留；无备份则默认值
/// 启动且绝不碰坏文件。
pub fn load_for_startup(path: &Path) -> StartupLoad {
    // 读盘前先记指纹：热重载基线和后台回写的并发保护都用这一份。
    let baseline = crate::config_watch::fingerprint(path);
    match Settings::try_load_from(path) {
        LoadOutcome::Corrupt { error } => {
            // 备份走与主文件完全相同的加载管线（try_load_from：字段容错 + 迁移 +
            // 数值钳制 + 搜索历史清理），备份里存了什么形态都不能绕过归一化。
            let backup = match Settings::try_load_from(&settings_backup_path(path)) {
                LoadOutcome::Loaded { settings, .. } => Some(settings),
                _ => None,
            };
            match backup {
                Some(backup) => {
                    // 备份里没带登录身份时，环境变量仍然要先生效（#186）；
                    // 备份自带的身份优先。
                    let (backup, _) = Settings::prepare_loaded(backup, false);
                    // 读盘阶段只算隔离目标名，不改名；坏文件等后台回存那一步再动。
                    let bad_path = quarantine_target(path).unwrap_or_else(|| path.to_path_buf());
                    StartupLoad {
                        write_back: Some(StartupWriteBack {
                            path: path.to_path_buf(),
                            settings: backup.clone(),
                            quarantine_to: Some(bad_path.clone()),
                            save_main: true,
                            expected: baseline,
                        }),
                        settings: backup,
                        recovery: Some(StartupRecovery::RecoveredFromBackup { bad_path }),
                        first_run: false,
                        baseline,
                    }
                }
                None => {
                    // 不生成设备身份、不回存：坏文件在磁盘上原样保留。
                    // 签名服务列表同样要归一化（PR #348 二轮审查）：面板拿到
                    // 可用列表，两台内置项在场，用户还能选服务、测延时。
                    let mut defaults = Settings::default();
                    defaults.normalize_playback();
                    defaults.normalize_signers();
                    defaults.normalize_eq();
                    StartupLoad {
                        settings: defaults,
                        recovery: Some(StartupRecovery::FellBackToDefaults { error }),
                        first_run: false,
                        baseline,
                        write_back: None,
                    }
                }
            }
        }
        LoadOutcome::NotFound(settings) => startup_load_from(path, settings, false, true, baseline),
        LoadOutcome::Loaded {
            settings,
            needs_write_back,
        } => startup_load_from(path, settings, needs_write_back, false, baseline),
    }
}

/// 正常读盘结果 → 内存设置 + 落盘修正（备份必刷；迁移 / 首启要回存主文件）。
fn startup_load_from(
    path: &Path,
    settings: Settings,
    needs_write_back: bool,
    first_run: bool,
    baseline: Option<crate::config_watch::Fingerprint>,
) -> StartupLoad {
    let (settings, changed) = Settings::prepare_loaded(settings, needs_write_back);
    StartupLoad {
        write_back: Some(StartupWriteBack {
            path: path.to_path_buf(),
            settings: settings.clone(),
            quarantine_to: None,
            // 首启即使身份全部来自环境变量（ensure 不生成）也要创建配置文件。
            save_main: changed || first_run,
            expected: baseline,
        }),
        settings,
        recovery: None,
        first_run,
        baseline,
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            signer_url: DEFAULT_SIGNER_URL.to_string(),
            signer_token: DEFAULT_SIGNER_TOKEN.to_string(),
            signers: Vec::new(),
            active_signer: 0,
            flat_signer_config: false,
            flat_signer_token_was_empty: false,
            signer_active_dropped: false,
            flat_signer_url_rejected: false,
            signer_env_url: String::new(),
            signer_env_selected: false,
            signer_env_destination_unknown: false,
            cookie_from_env: false,
            cookie: String::new(),
            device_id: String::new(),
            iid: String::new(),
            fp: String::new(),
            login_device_id: String::new(),
            login_install_id: String::new(),
            // 只存意图，不存实际档位：新写入一律 auto，空串只作历史写法来读
            //（见 crate::quality）。不再按会员等级推导一个具体档位写回。
            quality: crate::quality::AUTO.to_string(),
            quality_source: crate::quality::QualitySource::Unknown,
            audio_backend: crate::audio_config::DEFAULT_BACKEND.to_string(),
            audio_sample_rate: crate::audio_config::DEFAULT_SAMPLE_RATE,
            volume: 1.0,
            volume_before_mute: 1.0,
            play_mode: crate::queue::PlayMode::default(),
            audio_cache_limit_mb: crate::cache::DEFAULT_AUDIO_LIMIT_MB,
            search_history_enabled: true,
            search_history: Vec::new(),
            mode_clicks: Default::default(),
            theme: String::new(),
            cover_tint: true,
            language: String::new(),
            titlebar: String::new(),
            close_action: String::new(),
            shortcut_toggle: String::new(),
            shortcut_previous: String::new(),
            shortcut_next: String::new(),
            shortcut_volume_up: String::new(),
            shortcut_volume_down: String::new(),
            detailed_logs: false,
            eq: crate::eq::EqSettings::default(),
        }
    }
}

impl Settings {
    pub fn config_path() -> PathBuf {
        if let Some(path) = std::env::var_os("SODAM_CONFIG_PATH").filter(|path| !path.is_empty()) {
            return path.into();
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("sodam")
            .join("config.json")
    }

    /// 读配置；文件不存在时返回默认值（不报错）。
    ///
    /// 同步读写的便捷入口（示例 / 工具用）。应用启动请走 [`load_for_startup`]：
    /// 那条路径只读，落盘修正交给写队列在后台做（#191）。
    pub fn load() -> Self {
        Self::load_from(&Self::config_path())
    }

    /// 同步加载：读 + 内存修正 + 立即回存 / 备份（阻塞调用）。
    pub fn load_from(path: &Path) -> Self {
        let (settings, changed) = match Self::try_load_from(path) {
            LoadOutcome::Corrupt { error } => {
                // 坏文件绝不覆盖：用默认值继续，不生成设备身份、不回写。
                // 备份恢复由调用方（应用启动流程）负责。
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "config_corrupt",
                    &[("error", error.as_str())],
                );
                // 默认值同样过一遍签名服务列表归一化（#321）：设置页面板拿到的
                // 永远是可用列表，坏文件路径也不例外。（`Default` 自带内置默认
                // 地址，无需环境变量补全。）
                let mut settings = Self::default();
                settings.normalize_signers();
                settings.normalize_eq();
                return settings;
            }
            LoadOutcome::NotFound(settings) => Self::prepare_loaded(settings, false),
            LoadOutcome::Loaded {
                settings,
                needs_write_back,
            } => Self::prepare_loaded(settings, needs_write_back),
        };
        // 迁移/初始化后立刻落盘：用户下次打开配置文件看到的、以及设置页显示的，
        // 都是真正生效的那份。写失败不影响启动，内存里的值已经是迁移后的。
        if changed {
            let _ = settings.save_to(path);
        }
        // 每次成功加载都留一份最近可用备份（与主文件同目录、原子写）：主文件之后
        // 被改坏时靠它恢复（#185）。写失败不影响本次加载。
        let _ = write_settings_backup(path, &settings);
        settings
    }

    /// 读盘结果的内存修正：补环境变量、生成登录设备身份，返回 `(设置, 是否需要回存)`。
    ///
    /// 不写盘：启动路径把「要不要回存」交给 [`StartupWriteBack`] 在后台处理（#191）。
    fn prepare_loaded(mut settings: Self, changed: bool) -> (Self, bool) {
        // 环境变量补在身份生成之前：首启时 `SODA_LOGIN_DEVICE_ID` / `SODA_LOGIN_INSTALL_ID`
        // 才能决定这份身份，否则身份先生成落盘，环境变量永远补不进去（#186）。
        // 已存的身份非空，照旧优先于环境变量。
        settings.fill_login_device_from_env();
        // 老版本把登录设备身份存在 libresoda 自己的文件里；首次升级时搬进 config.json，
        // 保住已经积累的服务端设备信誉。之后二维码只使用配置里的这份身份。
        let changed = if settings.ensure_login_device() {
            // 只记「初始化过」这件事，不记 device_id/install_id 本身。
            log_event(
                LogLevel::Info,
                LogTopic::App,
                "login_device_initialized",
                &[],
            );
            true
        } else {
            changed
        };
        (settings, changed)
    }

    /// 安全读取：不写盘、无副作用，返回三态结果（不存在 / 正常 / 坏了）。
    ///
    /// - 单个字段类型不对：丢掉该字段补默认值，其余字段照常生效（尤其保住 Cookie
    ///   与设备身份）；无法识别的枚举值（播放模式等）由字段自己的反序列化回退默认。
    /// - 数值越界由 `normalize_playback` 钳制。
    /// - 只有语法层面的损坏（连 JSON 都不是、或结构对不上）才算 [`LoadOutcome::Corrupt`]。
    /// - 旧格式迁移只改内存值；是否回存由调用方决定：[`load_for_startup`] 把落盘
    ///   推迟到写队列，[`Self::load_from`] 同步落盘；热重载路径拿到
    ///   `needs_write_back` 也不回写，避免外部编辑被立刻覆盖。
    pub fn try_load_from(path: &Path) -> LoadOutcome {
        // 与保存共用同一把写锁：轮询读文件不会被并发保存的原子替换序列读到中间态。
        let _guard = SETTINGS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut settings = Self::default();
                settings.normalize_signers();
                settings.normalize_eq();
                return LoadOutcome::NotFound(settings);
            }
            Err(err) => {
                return LoadOutcome::Corrupt {
                    error: format!("读取失败：{err}"),
                };
            }
        };
        match parse_settings_text(&text) {
            Ok(settings) => {
                let (mut settings, migrated) = settings.migrated();
                // 旧扁平配置标记（PR #348 二轮审查）：文件里没有服务列表时才允许
                // `QISHUI_SIGNER_*` 环境变量补全签名服务（运行期，见
                // [`Self::apply_signer_env`]）；归一化只用文件里的值，绝不把
                // 环境变量凭据写进配置文件。token 的「显式留空」状态在归一化
                // 补出厂值之前记下（PR #348 三轮审查）；扁平配置 + env URL 在
                // 这里就置 env 选中资格，随迁移落盘，迁移后覆盖继续生效。
                settings.flat_signer_config = settings.signers.is_empty();
                settings.flat_signer_token_was_empty = settings.signer_token.trim().is_empty();
                // 文件里的地址本身就不合法：归一化会把它丢掉，先记下这件事，
                // 免得「只给 token」的环境变量把凭据绑到兜底的内置服务上。
                settings.flat_signer_url_rejected = !settings.signer_url.trim().is_empty()
                    && crate::signers::validate_signer_url(settings.signer_url.trim()).is_err();
                let (env_url, env_url_rejected) = env_signer_url();
                let env_url_present = env_url.is_some();
                let env_token_present = std::env::var("QISHUI_SIGNER_TOKEN")
                    .map(|value| !value.trim().is_empty())
                    .unwrap_or(false);
                // 只给 token 的资格（PR #348 四审）：首启时补上了，但当时没记资格，
                // 迁移把列表写进文件后配置不再扁平，下次启动就补不进去了。资格与
                // 「token 绑定的地址」一起在归一化后记下（token 本身绝不落盘）。
                let token_only_env = settings.flat_signer_config
                    && env_token_present
                    && !env_url_present
                    && !settings.flat_signer_url_rejected
                    && settings.flat_signer_token_was_empty;
                if settings.flat_signer_config
                    && !env_url_rejected
                    && (env_url_present || token_only_env)
                {
                    settings.signer_env_selected = true;
                }
                settings.normalize_playback();
                settings.normalize_search_history();
                let signers_migrated = settings.normalize_signers();
                settings.normalize_eq();
                // 绑定地址在归一化之后取（PR #348 四审）：旧默认地址会被迁移改写成
                // 新默认值，事先记下会与运行时镜像对不上、token 就补不进去了。
                // 存的是剥掉 userinfo/query 的端点，可能真的进盘，不带凭据。
                // 目的地 = env 的 token 是给哪台服务的。
                // · env 给了地址：目的地是那台服务。它在用户已保存的列表里（用户
                //   自己的服务）→ 目的地可落盘；不在（外部服务）→ 地址不落盘，
                //   目的地不明。
                // · env 只给 token：目的地是用户自己配的服务（当前镜像）。这条被
                //   拒或被丢过 → 目的地不明。上次就记下「目的地不明」的也仍然不明：
                //   镜像是不是内置服务说明不了 token 是给谁的——用户自己配的服务，
                //   也可能不是 env 那个 token 的对象。算不明时凭据不发。
                let env_service_saved = env_url.as_deref().is_some_and(|url| {
                    settings
                        .signers
                        .iter()
                        .any(|service| service.url.trim() == url.trim())
                });
                // 标记和绑定地址都只在**确实有 env**时才动：这两个字段讲的是
                // 「env 的 token 是给哪台服务的」，一个 env 都没设时写它们没有意义，
                // 写进去反而会卡住以后——用户把地址改对了、只给 token 也绑不上，
                // 只能去设置页手动选一次服务。
                let unknown_before = settings.signer_env_destination_unknown;
                let mut binding_changed = false;
                if env_url_present || env_token_present {
                    let destination_known = if env_url_rejected {
                        // env 指的地址没过校验：token 原本是给那台服务的，目的地不明。
                        false
                    } else if env_url_present {
                        env_service_saved
                    } else if settings.flat_signer_url_rejected || settings.signer_active_dropped {
                        false
                    } else {
                        !settings.signer_env_destination_unknown
                    };
                    settings.signer_env_destination_unknown = !destination_known;
                    // 绑定地址在「env 真的接管」「目的地已知」「还没记过」时才写：
                    // 写过的不覆盖，它记的是 token 当初绑定的服务，用户换服务时
                    // token 不能跟着走。env 没接管时写它只是没人配过的噪音。
                    if settings.signer_env_selected
                        && destination_known
                        && settings.signer_env_url.trim().is_empty()
                    {
                        let target = if env_url_present {
                            env_url.as_deref().unwrap_or_default()
                        } else {
                            settings.signer_url.as_str()
                        };
                        settings.signer_env_url = crate::signers::display_endpoint(target);
                        binding_changed = true;
                    }
                }
                // 标记变了也要落盘：它记的是「env 的 token 目的地不明」，只在
                // 内存里的话下次启动读盘又是 false，凭据就可能发给错的服务。
                let unknown_changed = settings.signer_env_destination_unknown != unknown_before;
                LoadOutcome::Loaded {
                    settings,
                    // 绑定地址也是落盘的字段：写了它，盘上就该跟着变。
                    needs_write_back: migrated
                        || signers_migrated
                        || unknown_changed
                        || binding_changed,
                }
            }
            Err(error) => LoadOutcome::Corrupt { error },
        }
    }

    /// 确保配置里有合法的扫码登录设备身份；返回是否发生了生成/迁移。
    ///
    /// 优先迁移 libresoda 旧文件里的身份，其次生成一份新的。生成结果由调用方
    /// 随配置落盘（`load_from` 会自动保存）。
    pub fn ensure_login_device(&mut self) -> bool {
        let current = self.login_device();
        if current.is_valid() {
            return false;
        }
        let device = libresoda::soda::qr_login::load_persisted_device()
            .unwrap_or_else(libresoda::soda::qr_login::QrDevice::generate);
        self.login_device_id = device.device_id;
        self.login_install_id = device.install_id;
        true
    }

    /// 当前扫码登录设备身份（可能无效，调用前先 [`Self::ensure_login_device`]）。
    pub fn login_device(&self) -> libresoda::soda::qr_login::QrDevice {
        qr_device(&self.login_device_id, &self.login_install_id)
    }

    /// 把老配置里已经失效的写法改到当前形式：内置签名端点、快捷键的显示形式。
    ///
    /// 端点只认「等于旧默认值」这一种情况，用户填过别的地址就原样保留；
    /// token 同理，避免覆盖用户自己给别的实例配的 token。
    /// 返回是否发生了改动（改动后由 `load_from` 回存）。
    fn migrated(mut self) -> (Self, bool) {
        let mut changed = false;

        if self.signer_url.trim() == LEGACY_SIGNER_URL {
            self.signer_url = DEFAULT_SIGNER_URL.to_string();
            if self.signer_token.trim() == LEGACY_SIGNER_TOKEN {
                self.signer_token = DEFAULT_SIGNER_TOKEN.to_string();
            }
            changed = true;
        } else if self.signer_url.trim() == PREVIOUS_SIGNER_URL {
            // 上一版默认地址：只换 URL，token 与当前默认一致，其它字段原样保留。
            self.signer_url = DEFAULT_SIGNER_URL.to_string();
            changed = true;
        }

        // 旧版本把按键的**显示形式**写进了配置（`⌘←`、`^←`、`ctrl-A`），这些串 parse 不回
        // 原本那个键，绑上就是永不触发的死键（#39）。这里只改写「认得出是本应用产物」的值；
        // 认不出的保持原样，交给设置页标成未生效。
        for field in [
            &mut self.shortcut_toggle,
            &mut self.shortcut_previous,
            &mut self.shortcut_next,
            &mut self.shortcut_volume_up,
            &mut self.shortcut_volume_down,
        ] {
            if let Some(normalized) = normalize_legacy_keystroke(field) {
                *field = normalized;
                changed = true;
            }
        }

        (self, changed)
    }

    /// 写配置（自动建目录）。
    pub fn save(&self) -> anyhow::Result<()> {
        self.save_to(&Self::config_path())
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        let _guard = SETTINGS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        Self::debug_delay_before_write();
        // 落盘前归一化（PR #348 三轮审查）：签名 env 覆盖只存在于内存镜像，
        // 序列化前把镜像同步回激活项——env 凭据绝不进 config.json（主题保存、
        // 热重载备份、启动回存都走这里，无需各自记挂）。
        let snapshot = self.persisted_snapshot();
        snapshot.save_to_locked(path)
    }

    /// 落盘用的副本：环境变量来的凭据在这里剥掉，六条写盘入口都从这里取内容。
    ///
    /// - `SODA_COOKIE` 补进来的 Cookie 置空；
    /// - 签名镜像同步回激活条目，env 覆盖因此回到文件里保存的那份 token。
    fn persisted_snapshot(&self) -> Settings {
        let mut snapshot = self.clone();
        if snapshot.cookie_from_env {
            snapshot.cookie.clear();
        }
        snapshot.normalize_signers();
        snapshot.normalize_eq();
        snapshot
    }

    /// 排队落盘用：整份快照照写，但 Cookie 一律沿用**盘上那份**（#259）。
    ///
    /// 排队的那份快照可能比盘上旧：它是在界面上改设置那一刻拍的，而登录、登出各有
    /// 自己的写盘路径。连着 Cookie 一起写下去，就会把慢一拍落盘的新身份换回旧的。
    ///
    /// 盘上读不出来（没有文件 / 坏了）就按快照自己的 Cookie 写：坏原件交给
    /// `save_to_locked` 的隔离流程处理。
    pub fn save_queued_to(&self, path: &Path) -> anyhow::Result<()> {
        let _guard = SETTINGS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        // 归一化后再写（PR #348 三轮审查）：签名 env 覆盖只存在于内存镜像，
        // 落盘前把镜像同步回激活项——env 凭据绝不进 config.json。
        let mut next = self.persisted_snapshot();
        if let Some(current) = Self::read_latest_locked(path) {
            next.cookie = current.cookie;
        }
        Self::debug_delay_before_write();
        next.save_to_locked(path)
    }

    /// 盘上最新那份配置；文件不在或读不出（含坏了）时 `None`。
    ///
    /// 调用方必须持有 [`SETTINGS_WRITE_LOCK`]（锁不可重入）。
    fn read_latest_locked(path: &Path) -> Option<Settings> {
        let bytes = std::fs::read(path).ok()?;
        parse_settings_bytes(&bytes).ok()
    }

    /// 登出落盘：把**盘上最新那份配置**摘掉 Cookie 再写回去（#197）。
    ///
    /// 读盘、比对、写入在同一把写锁里完成：
    /// - 盘上 Cookie 还是 `expected_cookie`：清掉 Cookie 写回，主文件和备份一起刷新；
    /// - 盘上本来就是空 Cookie（例如内存里的身份来自 `SODA_COOKIE`）：不用写，直接算成功；
    /// - 盘上已经是另一个身份：`Ok(false)`，文件和备份都不动，别拿旧快照盖人。
    ///
    /// `self` 只当兜底：文件读不出来或解析不了时，用它摘掉 Cookie 去写
    /// （坏原件由 `save_to_locked` 走隔离流程）。
    pub fn save_signed_out(&self, expected_cookie: &str) -> anyhow::Result<bool> {
        self.save_signed_out_to(&Self::config_path(), expected_cookie)
    }

    pub fn save_signed_out_to(&self, path: &Path, expected_cookie: &str) -> anyhow::Result<bool> {
        let _guard = SETTINGS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        Self::debug_delay_before_write();
        let latest = Self::read_latest_locked(path);
        let outcome = latest.map(|mut current| {
            // 盘上本来就没有 Cookie（内存身份来自环境变量补全）：主文件不用改，
            // 但备份也要刷成同样的内容——备份里留着旧 Cookie 的话，
            // 以后主文件损坏走恢复，会把已经退出的账号又登回来。
            if current.cookie.trim().is_empty() {
                if let Err(error) = write_settings_backup_locked(path, &current) {
                    log_event(
                        LogLevel::Warn,
                        LogTopic::App,
                        "backup_refresh_failed",
                        &[("detail", error.to_string().as_str())],
                    );
                    // 刷不动备份时，退而求其次把带 Cookie 的旧备份删掉：
                    // 留着它，主文件以后损坏走恢复会把账号找回来。
                    Self::drop_stale_backup_cookie(path);
                }
                return Ok(true);
            }
            // 盘上已经是另一个身份：旧结果不许覆盖新身份。
            if current.cookie != expected_cookie {
                return Ok(false);
            }
            // 用盘上最新配置写回，只摘 Cookie：保存期间改过的主题、音量等不会被旧快照盖掉。
            // 同样取快照：主文件写入只有这一个口径。
            current.cookie.clear();
            current.persisted_snapshot().save_to_locked(path)?;
            // 备份写入在 `save_to_locked` 里是尽力而为：没刷成的话，这里把带 Cookie 的旧备份清掉。
            Self::drop_stale_backup_cookie(path);
            Ok(true)
        });
        if let Some(result) = outcome {
            return result;
        }
        let mut fallback = self.clone();
        fallback.cookie.clear();
        // 兜底也是主文件写入，同样取快照。
        fallback.persisted_snapshot().save_to_locked(path)?;
        Self::drop_stale_backup_cookie(path);
        Ok(true)
    }

    /// 备份里还带着 Cookie 就说明刷新没成功：尽力删掉这份旧副本，
    /// 免得主文件以后损坏时从备份把已退出的账号恢复回来（#197）。
    ///
    /// 删不掉只记日志，不把登出判失败：主文件已经登出，判失败反而让用户一直登不出去。
    fn drop_stale_backup_cookie(path: &Path) {
        let backup = settings_backup_path(path);
        let stale = match std::fs::read(&backup) {
            Ok(bytes) => parse_settings_bytes(&bytes)
                .map(|settings| !settings.cookie.trim().is_empty())
                .unwrap_or(false),
            // 没有备份就没什么可清的。
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                // 备份存在却读不出来：没法确认里面有没有 Cookie，记一笔再尽量删掉。
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "backup_unreadable_after_refresh_failed",
                    &[("detail", error.to_string().as_str())],
                );
                true
            }
        };
        if !stale {
            return;
        }
        match std::fs::remove_file(&backup) {
            Ok(()) => log_event(
                LogLevel::Warn,
                LogTopic::App,
                "backup_removed_stale_cookie",
                &[],
            ),
            Err(error) => log_event(
                LogLevel::Warn,
                LogTopic::App,
                "backup_stale_cookie_remains",
                &[("detail", error.to_string().as_str())],
            ),
        }
    }

    /// 验收用：debug 构建里按 `SODAM_SLOW_SAVE_MS` 拖慢保存（#197）。
    fn debug_delay_before_write() {
        #[cfg(debug_assertions)]
        if let Some(delay) =
            Self::debug_slow_save_delay(std::env::var("SODAM_SLOW_SAVE_MS").ok().as_deref())
        {
            std::thread::sleep(delay);
        }
    }

    /// 调试开关：验收「慢盘 / 写锁被占时界面不冻结」时给每次保存加固定延迟（#197）。
    ///
    /// 写锁是进程内的 Mutex，外部进程占不住。真机验收用 `SODAM_SLOW_SAVE_MS=3000`
    /// 让保存持着锁睡一会儿，看界面是否还跟手。只在 debug 构建里生效。
    #[cfg(debug_assertions)]
    fn debug_slow_save_delay(raw: Option<&str>) -> Option<std::time::Duration> {
        let ms = raw?.trim().parse::<u64>().ok()?;
        if ms == 0 {
            return None;
        }
        Some(std::time::Duration::from_millis(ms))
    }

    /// 真正写主文件的函数：**不做任何归一化**，进来什么写什么。
    ///
    /// 收成私有只是把范围关在 `config` 模块里：别的模块想写配置，只能走
    /// [`Self::save_to`]、[`Self::save_queued_to`]、[`Self::save_signed_out_to`]、
    /// [`Self::apply_login_cookie_to`]、启动回存和 [`write_settings_backup`]，
    /// 这几条都先取 [`Self::persisted_snapshot`]。同模块内新写的函数仍然可以直接调它，
    /// 所以往这里传的必须是快照，不是内存里那份。
    ///
    /// 写成功后记下写出的内容，供热重载认领、不把它当外部改动。
    fn save_to_locked(&self, path: &Path) -> anyhow::Result<()> {
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        // 目标文件存在但已是坏配置：不直接覆盖。先把坏文件改名保留（上层据此告诉
        // 用户原件在哪），改不动就取消本次保存——用户内容比这次写入重要。
        // 判定与加载共用同一套容错解析：非 UTF-8、`null`、语法坏都算坏原件。
        match std::fs::read(path) {
            Ok(bytes) => {
                if parse_settings_bytes(&bytes).is_err() {
                    match quarantine_corrupt_file_locked(path) {
                        Some(bad_path) => log_event(
                            LogLevel::Warn,
                            LogTopic::App,
                            "config_corrupt_quarantined_on_save",
                            &[("bad_path", bad_path.display().to_string().as_str())],
                        ),
                        None => {
                            anyhow::bail!("配置文件损坏且无法保留原件，已取消本次保存");
                        }
                    }
                }
            }
            // 文件不存在是首次保存的正常情况。
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            // 读不出原件就无法确认它是好是坏：宁可取消本次保存，也不盲写。
            Err(err) => {
                anyhow::bail!("配置文件无法读取（{err}），已取消本次保存");
            }
        }
        let result = self.write_atomically(path, parent);
        // 写失败就保留上一次成功写出的内容：轮询仍能认领盘上那份旧文件、不回滚内存。
        if let Ok(bytes) = &result {
            note_self_write(bytes.clone());
        }
        result.map(|_| ())
    }

    /// 把主文件与备份原子写到同目录，返回写出的确切字节。
    fn write_atomically(&self, path: &Path, parent: &Path) -> anyhow::Result<Vec<u8>> {
        // 同目录原子替换，避免退出/并发保存留下半份 JSON（Windows 也支持替换旧文件）。
        let bytes = serde_json::to_vec_pretty(self)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(&bytes)?;
        file.persist(path).map_err(|err| err.error)?;
        // 备份跟着刷新到最新一份可用配置，免得主文件以后损坏时恢复回加载时的旧值。
        // 与主文件同一把写锁，走 locked 变体，不重复加锁。
        let _ = write_settings_backup_locked(path, self);
        Ok(bytes)
    }

    pub fn normalize_playback(&mut self) {
        self.volume = if self.volume.is_finite() {
            self.volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.volume_before_mute =
            if self.volume_before_mute.is_finite() && self.volume_before_mute > 0.0 {
                self.volume_before_mute.min(1.0)
            } else {
                1.0
            };
        self.audio_cache_limit_mb = self.audio_cache_limit_mb.clamp(1024, 1024 * 1024);
    }

    /// 均衡器设置归一化：幂等；改动不计入 `needs_write_back`。
    pub fn normalize_eq(&mut self) {
        crate::eq::normalize_eq(&mut self.eq);
    }
}

/// 读 `QISHUI_SIGNER_URL`：返回（可用的地址, 是否给了地址但没过校验）。
///
/// 加载和热重载两处都要这份判断，抽出来只维护一处：校验口径一改，两边同时生效。
/// 「给了地址却被拒」要单独报出来：地址被拒后退回「只给 token」那条路，token 会
/// 绑到当前镜像上（旧扁平配置的镜像是内置公共服务），等于把凭据发给了用户没有
/// 指定的服务。
fn env_signer_url() -> (Option<String>, bool) {
    let raw = std::env::var("QISHUI_SIGNER_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let mut rejected = false;
    // 一次校验出两个结果：过了就是可用地址，没过就是「给了地址却被拒」。
    let url = match raw.as_deref() {
        Some(url) => match crate::signers::validate_signer_url(url) {
            Ok(()) => Some(url.to_string()),
            Err(_) => {
                rejected = true;
                None
            }
        },
        None => None,
    };
    (url, rejected)
}

impl Settings {
    /// 签名服务的环境变量补全（`QISHUI_SIGNER_URL` / `QISHUI_SIGNER_TOKEN`）。
    ///
    /// **只在内存生效，绝不落盘**：调用点是启动合并（[`Self::merged_with_env`]）
    /// 与热重载（config_watch），两条路都不写配置文件；自动迁移/回存用的设置
    /// 里没有这些值（PR #348 二轮审查：token 轮换后不能被存盘的旧值压住）。
    ///
    /// 凭据只流向环境变量**指向的那个服务**，绝不写进别的服务条目：
    /// - 环境变量给了 URL：列表里同地址条目的 token 运行期改用 env 值；列表里
    ///   没有这个地址且文件是旧扁平配置（或 env 选中资格仍保留）时，镜像字段
    ///   整体指向 env 服务（env 没给 token 就留空——绝不把别的服务的 token 带过去）。
    /// - 只给了 TOKEN：仅在激活地址仍是 token 当初绑定的那台时补上
    ///   （见 [`Self::signer_env_url`]），文件里的非空 token 始终优先。
    /// - **显式选择优先**（PR #348 四审）：面板里选过服务会清掉 env 选中资格，
    ///   之后即使 env URL 与某个保存条目同址，也不再拿 env token 顶掉保存的 token。
    /// - 已保存服务列表、也没留下资格的配置，镜像不做任何 env 改写（列表未含
    ///   env 服务时环境变量凭据无处可去，宁可不用也不能发给别的服务）。
    pub(crate) fn apply_signer_env(&mut self) {
        let env_token = std::env::var("QISHUI_SIGNER_TOKEN").ok();
        // 非法地址不进镜像：放进来会被当成「当前在用的服务」抄进 `signer_env_url`，
        // 那份要落盘。
        let (env_url, env_url_rejected) = env_signer_url();
        let env_token = env_token
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        // 资格门禁（PR #348 四审）：显式选择清掉 `signer_env_selected` 之后，
        // 只有旧扁平配置还能被环境变量接管；否则整段跳过。
        let eligible = self.flat_signer_config || self.signer_env_selected;
        if !eligible {
            return;
        }

        if let Some(url) = env_url {
            // 同地址条目（PR #348 三轮审查）：**env 给了 token 才改**——
            // env 只给了 URL 时保留文件里已存的 token，绝不拿空串抹掉它。
            // env token 只进运行镜像（落盘前归一化会剥掉），不留在可序列化
            // 的服务条目里。
            if let Some(index) = self
                .signers
                .iter()
                .position(|service| service.url.trim() == url)
            {
                if self.active_signer == index {
                    self.signer_url = url;
                    if let Some(token) = &env_token {
                        self.signer_token = token.clone();
                    }
                    self.signer_env_selected = true;
                    self.signer_env_url =
                        crate::signers::display_endpoint(self.signer_url.as_str());
                }
                // env 服务不是激活项：镜像不动（凭据不能发给环境变量没指名
                // 的服务）；用户可在面板里自己切过去。
                return;
            }
            // 列表里没有这个地址：旧扁平配置、或 env 选中过（迁移后资格保留）
            // 时镜像指向 env 服务。env 没给 token 就留空——绝不继承别的服务
            // 的 token（PR #348 二轮审查）。
            self.signer_url = url;
            self.signer_token = env_token.unwrap_or_default();
            self.signer_env_selected = true;
            // 绑定地址不记这台服务：它是 env 指的外部服务，地址不该进配置文件
            // （落盘后就是用户的环境变量配置被写进了文件）。
        } else if let Some(token) = env_token {
            // 没有可信的落点就不发：env 地址被拒、文件里的地址被归一化丢掉、
            // 或当前地址不合法，三种情况都可能是「发错人」，凭据宁可不用。
            if env_url_rejected
                || self.flat_signer_url_rejected
                || crate::signers::validate_signer_url(self.signer_url.as_str()).is_err()
            {
                return;
            }
            // 只有 token：旧扁平配置且加载时文件 token 显式为空（文件里的
            // 非空值优先），或 env 选中过（迁移后资格保留，轮换即时生效）。
            let eligible_flat = self.flat_signer_config
                && (self.signer_token.trim().is_empty() || self.flat_signer_token_was_empty);
            if !eligible_flat && !self.signer_env_selected {
                return;
            }
            // 目的地核对（PR #348 四审）：token 只属于它当初绑定的那台服务。
            // 用户切到别的保存条目后，环境里的 token 绝不能跟着配过去。
            let destination = self.signer_env_url.trim();
            if self.signer_env_destination_unknown {
                // 目的地不明：地址被拒 / 被丢 / env 指向没保存过的服务。token 是给
                // 某台服务配的，发到别处就是泄露。
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "env_signer_token_unbound",
                    &[("reason", "destination_unknown")],
                );
                return;
            }
            if destination.is_empty() {
                // 目的地还没记下来（配置刚迁移、绑定地址没写过）：没有可比的东西，
                // 凭据不能发。
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "env_signer_token_unbound",
                    &[("reason", "destination_empty")],
                );
                return;
            }
            let current = crate::signers::display_endpoint(self.signer_url.as_str());
            if current != destination {
                // 记录的绑定目的地和当前服务对不上：用户可能切过服务。token 是给
                // 原来那台的，不发。两个端点都是脱敏后的，可以进日志。
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "env_signer_token_unbound",
                    &[
                        ("reason", "destination_mismatch"),
                        ("destination", destination),
                        ("current", current.as_str()),
                    ],
                );
                return;
            }
            self.signer_token = token;
            self.signer_env_selected = true;
        }
    }

    /// 地址是否是内置公共签名服务（#321）：默认签名服务与社区公共服务两台。
    /// 内置项在服务列表里不可删除。
    pub fn is_builtin_signer(url: &str) -> bool {
        let url = url.trim();
        url == DEFAULT_SIGNER_URL || url == BUILTIN_COMMUNITY_SIGNER_URL
    }

    /// 两台内置公共签名服务的出厂值（顺序即置顶顺序：默认 → 社区公共）。
    fn builtin_signer_pairs() -> [(&'static str, &'static str); 2] {
        [
            (DEFAULT_SIGNER_URL, DEFAULT_SIGNER_TOKEN),
            (BUILTIN_COMMUNITY_SIGNER_URL, BUILTIN_COMMUNITY_SIGNER_TOKEN),
        ]
    }

    /// 签名服务列表归一化（#321），返回是否发生了改动：
    ///
    /// 1. **迁移**：列表为空时，把旧配置的 `signer_url` / `signer_token` 收进来当第一项
    ///    （它就是用户当前在用的服务）；`signer_url` 为空（用户手动清空过）则不收。
    /// 2. **内置项保障**：两台内置公共签名服务始终在场——被手改删掉时按默认值补回。
    /// 3. **去重**：同地址只留第一条，空地址条目丢弃。
    /// 4. **非法地址丢弃**：和表单同一条校验（https 任意主机、http 仅环回、
    ///    拒 userinfo、主机必填）。手改配置塞进来的内网地址、明文远程 http、
    ///    带凭据的地址在这里就掉出列表，不再「留着但谁也用不了」。
    /// 5. **下标钳位**：`active_signer` 越界时回到 0。
    /// 6. **镜像同步**：`signer_url` / `signer_token` 始终等于激活项——会话与界面
    ///    读这两个字段，切换服务只要改下标再归一化，下游（session、环境变量补全、
    ///    会话输入比对）一处不用动。
    pub fn normalize_signers(&mut self) -> bool {
        let mut changed = false;

        // 旧配置迁移（#321）：收进列表的条目就是用户当前在用的服务，记住它的
        // 地址，重排后仍激活它（列表原本为空，收进来的这条就是唯一那条）。
        // 盘上的列表里本来有没有激活条目（扁平迁移之前算）：迁移进来的那条不算。
        let active_was_on_disk = self.active_signer < self.signers.len();
        let mut migrated_active_url: Option<String> = None;
        if self.signers.is_empty() && !self.signer_url.trim().is_empty() {
            let url = self.signer_url.trim().to_string();
            migrated_active_url = Some(url.clone());
            self.signers.push(SignerService {
                url,
                token: self.signer_token.trim().to_string(),
            });
            changed = true;
        }

        // 条目级旧默认地址迁移（PR #348 三轮审查）：列表条目里也可能存着
        // 旧默认地址——比如「旧扁平配置先落了列表再升级」的文件，落盘前
        // 归一化会把扁平值收进列表。规则与 `migrated()` 的扁平迁移一致：
        // 只认「等于旧默认值」的地址，用户自己填的别的地址原样保留。
        for service in self.signers.iter_mut() {
            if service.url.trim() == LEGACY_SIGNER_URL {
                service.url = DEFAULT_SIGNER_URL.to_string();
                if service.token.trim() == LEGACY_SIGNER_TOKEN {
                    service.token = DEFAULT_SIGNER_TOKEN.to_string();
                }
                changed = true;
            } else if service.url.trim() == PREVIOUS_SIGNER_URL {
                service.url = DEFAULT_SIGNER_URL.to_string();
                changed = true;
            }
        }

        // 激活服务按地址捕获：旧配置迁移插入、去重 retain、内置置顶重排都会移动
        // 下标，事后按旧下标取会把别的服务当成激活项（如 [默认, 社区, 空, A, B]、
        // active=3，retain 删掉空条目后下标 3 指向的是 B 而不是真正的激活项 A）。
        //
        // 捕获放在**条目级地址迁移之后**：迁移会把旧默认地址改写成当前默认值，
        // 按旧地址去列表里找就找不到，会把「迁移过、还在的服务」误判成
        // 「被丢掉的服务」（那会让只给 token 的环境变量绑定被拒）。
        let original_active = if self.active_signer < self.signers.len() {
            Some(self.signers[self.active_signer].url.trim().to_string())
        } else {
            None
        };
        let before = self.signers.len();
        let mut seen: Vec<String> = Vec::with_capacity(before);
        let mut dropped: Vec<String> = Vec::new();
        self.signers.retain(|service| {
            let url = service.url.trim();
            if url.is_empty() || seen.iter().any(|item| item == url) {
                return false;
            }
            // 非法地址不留在列表里：留着也发不出去，还让「这条到底能不能用」
            // 悬着。丢掉的同时记一条日志，用户回头看得见哪条没了、为什么。
            if let Err(key) = crate::signers::validate_signer_url(url) {
                // 日志用机器可读的标签：界面文案（中文占位串）进日志既 grep 不到，
                // 英文环境也对不上。
                let display = crate::signers::signer_display_name(url);
                let label = if display == crate::signers::INVALID_SIGNER_DISPLAY {
                    "invalid"
                } else {
                    display.as_str()
                };
                dropped.push(format!("{label} -> {key}"));
                return false;
            }
            seen.push(url.to_string());
            true
        });
        // 丢条目等于连它的 token 一起丢，用户得能查到原因；日志里只放脱敏后的
        // 展示名（主机 + 端口），不带 userinfo / query。
        if !dropped.is_empty() {
            log_event(
                LogLevel::Warn,
                LogTopic::App,
                "signer_entry_dropped",
                &[("entries", dropped.join(", ").as_str())],
            );
        }
        if self.signers.len() != before {
            changed = true;
        }

        // 内置项保障：两台内置公共签名服务始终在场——被手改删掉时按默认值补回
        //（默认服务在前，社区公共服务在后，各自携带内置 token 常量）。
        for (url, token) in Self::builtin_signer_pairs() {
            if !self.signers.iter().any(|service| service.url.trim() == url) {
                self.signers.push(SignerService {
                    url: url.to_string(),
                    token: token.to_string(),
                });
                changed = true;
            }
        }

        // 内置项置顶（#321）：两台内置服务固定按「默认 → 社区公共」排在最前，
        // 与「内置」标签一起把它们和用户自添服务区分开。
        // 重排会移动下标：激活项由最前面按地址捕获的 URL 在最终列表里重新定位。
        let previous = self.signers.clone();
        let (mut builtins, rest): (Vec<SignerService>, Vec<SignerService>) = self
            .signers
            .drain(..)
            .partition(|service| Self::is_builtin_signer(&service.url));
        let mut reordered = Vec::with_capacity(builtins.len() + rest.len());
        for (url, _) in Self::builtin_signer_pairs() {
            if let Some(position) = builtins.iter().position(|s| s.url.trim() == url) {
                reordered.push(builtins.remove(position));
            }
        }
        reordered.extend(rest);
        self.signers = reordered;
        if self.signers != previous {
            changed = true;
        }

        // 迁移兼容（#321）：用户配置里已有的内置服务条目（如预设流程时代 token 留空
        // 的 xxx91n）与内置项同址合并后，token 为空就补上内置值——「内置 token 生效」；
        // 用户自己填过非空 token 的条目原样保留（那是明确的用户意图，恢复内置可重置）。
        for (url, token) in Self::builtin_signer_pairs() {
            if let Some(service) = self
                .signers
                .iter_mut()
                .find(|service| service.url.trim() == url)
            {
                if service.token.trim().is_empty() {
                    service.token = token.to_string();
                    changed = true;
                }
            }
        }

        // 激活项定位（PR #348 审查意见）：最初捕获的地址在最终列表里找到就用
        // 那个位置（同址去重时落到保留的第一条，激活的还是同一个服务）；
        // 找不到（激活条目地址为空被丢弃）回 0；旧格式迁移收进的条目按迁移
        // 地址定位（重排后内置项在前，迁移条目不在 0）。
        let lookup_url = original_active
            .filter(|url| !url.is_empty())
            .or(migrated_active_url);
        let resolved = lookup_url.as_deref().and_then(|url| {
            self.signers
                .iter()
                .position(|service| service.url.trim() == url)
        });
        // 盘上真有激活条目、而归一化时它被丢掉（地址非法）：镜像是兜底的内置服务，
        // 「用户本来用哪台」要单独记着。迁移进来的扁平地址不算——它本来就还不是
        // 列表条目，被拒是另一回事（`flat_signer_url_rejected` 管那条）。
        if active_was_on_disk && resolved.is_none() {
            self.signer_active_dropped = true;
        }
        let target = resolved.unwrap_or(0);
        if self.active_signer != target {
            self.active_signer = target;
            changed = true;
        }

        let active = &self.signers[self.active_signer];
        if self.signer_url != active.url || self.signer_token != active.token {
            self.signer_url = active.url.clone();
            self.signer_token = active.token.clone();
            changed = true;
        }

        changed
    }

    /// 撤销环境变量覆盖资格（面板里显式选择了服务）：清掉资格与 token 的
    /// 绑定地址，之后的启动/热重载不再拿环境变量改写镜像（PR #348 四审）。
    pub fn clear_signer_env_selection(&mut self) {
        self.signer_env_selected = false;
        self.signer_env_url.clear();
        self.signer_env_destination_unknown = false;
        // 用户自己挑了一台服务：「原来那条被丢掉」的判断也就作废了——留着它会让
        // 目的地一直算不明，用户换了服务却怎么都不生效。
        self.signer_active_dropped = false;
        // 本次运行里也不再让环境变量接管：`flat_signer_config` 是加载时的
        // 「文件没有服务列表」标记，留着它会让下一次热重载又把 env 覆盖装回去。
        self.flat_signer_config = false;
    }

    /// 一键恢复内置公共签名服务（#321）：两台内置项重置为出厂地址与内置 token，
    /// 缺失的补回。返回是否发生了改动。
    ///
    /// 恢复动作会替换内置条目的保存 token。**先用改前状态判定 env override 是否
    /// 真在生效**（PR #348 五轮 L652）：若事后再对比镜像与激活条目，会把本动作刚
    /// 替换掉的旧镜像 token 误判成 env override 还原回去，界面报成功、会话却一直
    /// 用旧 token 直到重启。只有真的 override 且其端点**未被本动作改动**（自定义
    /// 服务，非内置端点）才保留镜像；内置端点被本动作重置，不保留。
    pub fn restore_builtin_signers(&mut self) -> bool {
        let effective = (self.signer_url.clone(), self.signer_token.clone());
        let overridden_before = self
            .signers
            .get(self.active_signer)
            .map(|active| active.url.trim() != effective.0.trim() || active.token != effective.1)
            .unwrap_or(false);

        let mut changed = false;
        for (url, token) in Self::builtin_signer_pairs() {
            match self
                .signers
                .iter_mut()
                .find(|service| service.url.trim() == url)
            {
                Some(builtin) => {
                    if builtin.url != url || builtin.token != token {
                        builtin.url = url.to_string();
                        builtin.token = token.to_string();
                        changed = true;
                    }
                }
                None => {
                    self.signers.push(SignerService {
                        url: url.to_string(),
                        token: token.to_string(),
                    });
                    changed = true;
                }
            }
        }
        changed |= self.normalize_signers();

        // 真 override 且端点未被本动作改动（自定义服务）：保留镜像，别把正在用的
        // 那台换掉。内置端点被本动作重置，不保留，跟随恢复后的激活条目。
        if overridden_before
            && !Self::is_builtin_signer(&effective.0)
            && (self.signer_url != effective.0 || self.signer_token != effective.1)
        {
            self.signer_url = effective.0.clone();
            self.signer_token = effective.1.clone();
            changed = true;
        }
        changed
    }

    /// 列表编辑（增删服务 / 恢复内置）后的归一化（PR #348 四审）：归一化只负责
    /// **保存的列表**，不替用户换掉正在使用的服务。
    ///
    /// 环境变量接管期间镜像与激活条目本来就不同：删掉一条无关的服务再归一化，
    /// 镜像会被改成激活条目，等于把正在用的那台换掉（资格还在，重启又换回来，
    /// 用户看到的是「切来切去」）。这里在编辑前记下镜像，编辑没有动到正在使用
    /// 的服务时把镜像放回去；真的删掉了正在用的那台就交给归一化落回激活项。
    ///
    /// `effective` 是编辑前的镜像（地址, token），`removed_url` 是本次删掉的地址。
    pub fn normalize_signers_after_edit(
        &mut self,
        effective: (&str, &str),
        removed_url: Option<&str>,
    ) -> bool {
        let (effective_url, effective_token) = effective;
        // 覆盖是否生效：镜像与激活条目不一致（归一化之后会被抹平）。
        let overridden = self
            .signers
            .get(self.active_signer)
            .map(|active| {
                active.url.trim() != effective_url.trim() || active.token != effective_token
            })
            .unwrap_or(false);
        let removed_effective = removed_url
            .map(|url| url.trim() == effective_url.trim())
            .unwrap_or(false);
        let changed = self.normalize_signers();
        // 删掉正在生效的那台服务：撤销 env 覆盖资格（PR #348 五轮 L436）。否则
        // 重启后 apply_signer_env 会把已删地址当成列表外的外部终点又激活回来。
        // 删无关行（removed_effective=false）保留资格，落到下面继续。
        if removed_effective {
            let had_env = self.signer_env_selected
                || !self.signer_env_url.trim().is_empty()
                || self.flat_signer_config;
            self.clear_signer_env_selection();
            return changed || had_env;
        }
        if !overridden {
            return changed;
        }
        // 编辑没有动到正在使用的服务：保留覆盖，只把列表归一化掉。
        if self.signer_url != effective_url || self.signer_token != effective_token {
            self.signer_url = effective_url.to_string();
            self.signer_token = effective_token.to_string();
            return true;
        }
        changed
    }

    pub const SEARCH_HISTORY_LIMIT: usize = 10;

    pub fn search_history_is_enabled(&self) -> bool {
        self.search_history_enabled
    }

    pub fn record_search(&mut self, query: &str) -> bool {
        if !self.search_history_enabled {
            return false;
        }
        let query = query.trim();
        if query.is_empty() {
            return false;
        }
        let before = self.search_history.clone();
        self.search_history.retain(|item| item != query);
        self.search_history.insert(0, query.to_string());
        self.search_history.truncate(Self::SEARCH_HISTORY_LIMIT);
        self.search_history != before
    }

    pub fn clear_search_history(&mut self) {
        self.search_history.clear();
    }

    pub fn remove_search_history(&mut self, index: usize) -> bool {
        if index >= self.search_history.len() {
            return false;
        }
        self.search_history.remove(index);
        true
    }

    pub fn set_search_history_enabled(&mut self, enabled: bool) -> bool {
        if self.search_history_enabled == enabled {
            return false;
        }
        self.search_history_enabled = enabled;
        if !enabled {
            self.search_history.clear();
        }
        true
    }

    fn normalize_search_history(&mut self) {
        if !self.search_history_enabled {
            self.search_history.clear();
            return;
        }
        let mut seen = std::collections::HashSet::new();
        self.search_history = self
            .search_history
            .drain(..)
            .filter_map(|item| {
                let item = item.trim().to_string();
                if item.is_empty() || !seen.insert(item.clone()) {
                    None
                } else {
                    Some(item)
                }
            })
            .take(Self::SEARCH_HISTORY_LIMIT)
            .collect();
    }

    pub fn set_volume(&mut self, volume: f32) {
        if !volume.is_finite() {
            return;
        }
        self.volume = volume.clamp(0.0, 1.0);
        if self.volume > 0.0 {
            self.volume_before_mute = self.volume;
        }
    }

    pub fn toggle_mute(&mut self) {
        if self.volume > 0.0 {
            self.volume_before_mute = self.volume;
            self.volume = 0.0;
        } else {
            self.set_volume(self.volume_before_mute);
        }
    }

    /// 是否已经具备"能放 VIP 整曲"的条件（cookie + 签名服务）。
    pub fn is_ready_for_vip(&self) -> bool {
        !self.cookie.trim().is_empty() && !self.signer_url.trim().is_empty()
    }

    /// 音质意图（空串按「自动」读）。
    pub fn quality_intent(&self) -> crate::quality::QualityIntent {
        crate::quality::QualityIntent::parse(&self.quality)
    }

    /// 音质偏好来源。
    pub fn quality_source(&self) -> crate::quality::QualitySource {
        self.quality_source
    }

    /// 用户在界面上手动写入音质意图，显式标记来源为 `QualitySource::User`。
    pub fn set_quality_intent_by_user(&mut self, intent: &crate::quality::QualityIntent) {
        self.set_quality_intent_with_source(intent, crate::quality::QualitySource::User);
    }

    /// 写入音质意图并显式记录其来源（用户手动选择或程序推导）。
    pub fn set_quality_intent_with_source(
        &mut self,
        intent: &crate::quality::QualityIntent,
        source: crate::quality::QualitySource,
    ) {
        self.quality = intent.as_setting().to_string();
        self.quality_source = source;
    }

    /// 生效的播放/暂停快捷键（配置为空时用内置默认值）。
    pub fn shortcut_toggle(&self) -> &str {
        effective_shortcut(&self.shortcut_toggle, DEFAULT_SHORTCUT_TOGGLE)
    }

    /// 生效的上一首快捷键。
    pub fn shortcut_previous(&self) -> &str {
        effective_shortcut(&self.shortcut_previous, DEFAULT_SHORTCUT_PREVIOUS)
    }

    /// 生效的下一首快捷键。
    pub fn shortcut_next(&self) -> &str {
        effective_shortcut(&self.shortcut_next, DEFAULT_SHORTCUT_NEXT)
    }

    /// 生效的音量加快捷键。
    pub fn shortcut_volume_up(&self) -> &str {
        effective_shortcut(&self.shortcut_volume_up, DEFAULT_SHORTCUT_VOLUME_UP)
    }

    /// 生效的音量减快捷键。
    pub fn shortcut_volume_down(&self) -> &str {
        effective_shortcut(&self.shortcut_volume_down, DEFAULT_SHORTCUT_VOLUME_DOWN)
    }

    /// 用环境变量补全空字段（`SODA_COOKIE` / `QISHUI_SIGNER_URL` / `QISHUI_SIGNER_TOKEN`…），
    /// 便于先用 shell 跑起来，再逐步落到配置文件。
    ///
    /// `SODAM_QUALITY` 是唯一例外：音质的「自动」现在写成 `auto` 而不是空串，按「补空字段」
    /// 的规则它会永远填不进去。所以它按**意图**与**来源**判断——只有当前未被用户显式
    /// 选择且意图是自动时才让环境变量覆盖（标记为 `Derived`），用户手选的具体档位或明确选的「自动」不会被开发变量悄悄改掉。
    ///
    /// 补完环境变量后再生成缺失的登录设备身份（见 [`Self::ensure_login_device`]）。
    /// 热重载路径请用 [`Self::fill_empty_from_env`]——轮询里不能现生成设备身份，
    /// 否则外部文件没带身份时会在后台悄悄轮换一份。
    pub fn merged_with_env(self) -> Self {
        let mut settings = self.fill_empty_from_env(EnvCookieFill::Allow);
        settings.apply_signer_env();
        settings.ensure_login_device();
        settings
    }

    /// 只补环境变量，不生成设备身份：热重载轮询与启动共用同一套补全逻辑
    /// （优先级一致），设备身份交给调用方决定要不要生成。
    ///
    /// [`EnvCookieFill::Skip`] 时跳过 `SODA_COOKIE`，其余字段照常补：
    /// 用户在界面上显式登出后，本次运行里环境变量不能再把身份补回来（#192）。
    /// 重启后仍按环境变量启动，启动期契约不变。
    pub(crate) fn fill_empty_from_env(mut self, cookie_fill: EnvCookieFill) -> Self {
        self.fill_login_device_from_env();
        if cookie_fill == EnvCookieFill::Allow
            && Self::fill_slot_from_env(&mut self.cookie, ENV_COOKIE_KEY)
        {
            // 这枚 Cookie 是环境变量补的：只在内存里当身份用，落盘前归一化会清掉
            // 真登录写回时由 `apply_login_cookie_to` 摘掉标记。
            self.cookie_from_env = true;
        }
        // 签名服务的环境变量补全单独走 [`Self::apply_signer_env`]：凭据只能
        // 流向环境变量指向的那个服务，且只在内存生效（见该函数注释）。
        let pairs = [
            ("SODA_DEVICE_ID", &mut self.device_id),
            ("SODA_IID", &mut self.iid),
            ("SODA_FP", &mut self.fp),
        ];
        for (key, slot) in pairs {
            Self::fill_slot_from_env(slot, key);
        }
        if self.quality_source != crate::quality::QualitySource::User
            && self.quality_intent() == crate::quality::QualityIntent::Auto
        {
            if let Ok(value) = std::env::var("SODAM_QUALITY") {
                if !value.trim().is_empty() {
                    self.quality = value.trim().to_string();
                    self.quality_source = crate::quality::QualitySource::Derived;
                }
            }
        }
        self
    }

    /// 字段为空时用同名环境变量补上；文件里已有的值优先。
    ///
    /// 返回是否真的补了（调用方据此区分「这枚值来自环境变量」和「本来就有」）。
    fn fill_slot_from_env(slot: &mut String, key: &str) -> bool {
        if slot.trim().is_empty() {
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    *slot = value.trim().to_string();
                    return true;
                }
            }
        }
        false
    }

    /// 启动期只补登录设备身份的两个环境变量，且必须跑在
    /// [`Self::ensure_login_device`] 之前：首启时它们要能决定生成什么身份，
    /// 否则身份先生成并落盘，环境变量永远补不进去（#186）。
    fn fill_login_device_from_env(&mut self) {
        Self::fill_slot_from_env(&mut self.login_device_id, ENV_LOGIN_DEVICE_ID);
        Self::fill_slot_from_env(&mut self.login_install_id, ENV_LOGIN_INSTALL_ID);
    }

    /// 会话输入的唯一分类表：抄进会话的字段，就是「变了要重建会话」的字段。
    ///
    /// 解构故意不写 `..`：`Settings` 加了字段而这里没表态算不算会话输入，就编译不过。
    pub fn session_inputs(&self) -> SessionInputs {
        let Settings {
            // —— 会话输入：会话持下面这几个，变了要重建会话 ——
            signer_url,
            signer_token,
            cookie,
            // —— 非会话输入：会话只持激活那一对地址/Token；服务列表、下标与 env 资格
            //    只影响配置本身（换服务改的是上面两个镜像字段）。 ——
            signers: _,
            active_signer: _,
            flat_signer_config: _,
            flat_signer_token_was_empty: _,
            signer_active_dropped: _,
            flat_signer_url_rejected: _,
            signer_env_selected: _,
            signer_env_url: _,
            signer_env_destination_unknown: _,
            // Cookie 是不是环境变量补的，只影响「能不能落盘」；会话拿到的还是那枚 Cookie。
            cookie_from_env: _,
            device_id,
            iid,
            fp,
            login_device_id,
            login_install_id,
            quality,
            quality_source,
            // 音频输出配置：不在 SessionInputs 里；改动重建输出并从原位置续播，不重建会话。
            audio_backend: _,
            audio_sample_rate: _,
            // EQ 只作用于解码后 PCM，不重建会话。
            eq: _,
            // —— 即时生效：会话不持，改了当场就能用 ——
            volume: _,
            volume_before_mute: _,
            play_mode: _,
            audio_cache_limit_mb: _,
            search_history_enabled: _,
            search_history: _,
            mode_clicks: _,
            theme: _,
            cover_tint: _,
            language: _,
            titlebar: _,
            close_action: _,
            shortcut_toggle: _,
            shortcut_previous: _,
            shortcut_next: _,
            shortcut_volume_up: _,
            shortcut_volume_down: _,
            detailed_logs: _,
        } = self;
        SessionInputs {
            cookie: cookie.clone(),
            signer_url: signer_url.clone(),
            signer_token: signer_token.clone(),
            device_id: device_id.clone(),
            iid: iid.clone(),
            fp: fp.clone(),
            login_device_id: login_device_id.clone(),
            login_install_id: login_install_id.clone(),
            quality: quality.clone(),
            quality_source: *quality_source,
        }
    }

    /// 会话输入是否有变化：变了才需要重建会话（`Session::adopt`），其余字段即时读取。
    pub fn session_inputs_differ(&self, other: &Settings) -> bool {
        self.session_inputs() != other.session_inputs()
    }

    /// 登录成功后写入 Cookie：**先落盘，写成功了才算登录**。
    ///
    /// 写盘失败时内存一点不动，Cookie 不进去，会话也不会被当成已登录。
    ///
    /// 这次写是整份覆盖：内存这份把文件整个盖掉，盘上这段时间被外部手改的内容会丢。
    /// 登出那条路（[`Self::save_signed_out`]）是先读盘、只改 Cookie，两条口径不一致。
    ///
    /// 同步写：调用方是界面线程。登录成功后用户可能三秒内就退出应用，
    /// 丢给后台队列会把这枚 Cookie 一起丢掉。
    pub fn apply_login_cookie(&mut self, cookie: &str) -> anyhow::Result<()> {
        self.apply_login_cookie_to(&Self::config_path(), cookie)
    }

    /// [`Self::apply_login_cookie`] 的指定路径版本（测试用）。
    pub fn apply_login_cookie_to(&mut self, path: &Path, cookie: &str) -> anyhow::Result<()> {
        let mut next = self.clone();
        next.cookie = cookie.trim().to_string();
        // 这枚是真登录来的，不是环境变量补的：摘掉标记，否则落盘前归一化会把它
        // 当成 env 凭据清掉，用户下次开程序又得重新登录。
        next.cookie_from_env = false;
        // 内存里的 next 也要归一（save_to 落盘时会经 persisted_snapshot 再归一一次）。
        next.normalize_eq();
        next.save_to(path).context("保存登录 Cookie 失败")?;
        *self = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一对合法的登录设备身份（16 位 + 15 位数字，见 libresoda `QrDevice::is_valid`）。
    const DEVICE_ID: &str = "1234567890123456";
    const INSTALL_ID: &str = "123456789012345";

    /// 设置登录身份环境变量，离开作用域时还原原值（照 [`crate::EnvGuard`]）。
    fn set_login_device_env(device: &str, install: &str) -> (crate::EnvGuard, crate::EnvGuard) {
        (
            crate::EnvGuard::set(ENV_LOGIN_DEVICE_ID, device),
            crate::EnvGuard::set(ENV_LOGIN_INSTALL_ID, install),
        )
    }

    /// 设置环境变量并在离开作用域时还原到设值前的状态（本机原本设过也不丢）。
    struct RestoredEnv {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }
    impl RestoredEnv {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        /// 显式移除一个环境变量（离开作用域时还原到移除前的状态）。
        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }
    }
    impl Drop for RestoredEnv {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn legacy_config_has_ten_gib_limit_and_audio_defaults() {
        let mut settings: Settings = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(settings.volume, 1.0);
        assert_eq!(settings.audio_cache_limit_mb, 10 * 1024);
        assert!(settings.search_history_is_enabled());
        assert!(settings.search_history.is_empty());
        settings.set_volume(0.31);
        settings.toggle_mute();
        settings.toggle_mute();
        assert_eq!(settings.volume, 0.31);
        settings.set_volume(f32::NAN);
        assert_eq!(settings.volume, 0.31);
        settings.volume = -5.0;
        settings.volume_before_mute = 0.0;
        settings.audio_cache_limit_mb = u64::MAX;
        settings.normalize_playback();
        assert_eq!(settings.volume, 0.0);
        assert_eq!(settings.volume_before_mute, 1.0);
        assert_eq!(settings.audio_cache_limit_mb, 1024 * 1024);
    }

    #[test]
    fn search_history_deduplicates_and_keeps_ten_recent_entries() {
        let mut settings = Settings::default();
        for index in 0..12 {
            assert!(settings.record_search(&format!(" query-{index} ")));
        }
        assert_eq!(settings.search_history.len(), 10);
        assert_eq!(settings.search_history[0], "query-11");
        assert_eq!(settings.search_history[9], "query-2");

        assert!(settings.record_search("query-5"));
        assert_eq!(settings.search_history[0], "query-5");
        assert_eq!(
            settings
                .search_history
                .iter()
                .filter(|item| item.as_str() == "query-5")
                .count(),
            1
        );
        assert!(!settings.record_search("   "));
    }

    #[test]
    fn disabling_search_history_clears_and_stops_recording() {
        let mut settings = Settings::default();
        settings.record_search("first");
        assert!(settings.set_search_history_enabled(false));
        assert!(settings.search_history.is_empty());
        assert!(!settings.record_search("second"));
        assert!(!settings.set_search_history_enabled(false));
        assert!(settings.set_search_history_enabled(true));
        assert!(settings.record_search("third"));
        assert_eq!(settings.search_history, vec!["third"]);
    }

    #[test]
    fn login_device_identity_is_generated_and_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let mut settings = Settings::default();
        assert!(settings.ensure_login_device(), "空配置应生成登录设备身份");
        let device = settings.login_device();
        assert!(device.is_valid(), "生成的设备身份形态必须合法");
        assert!(!settings.ensure_login_device(), "已有合法身份时不应再轮换");

        settings.save_to(&path).expect("save");
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.login_device(), device, "重载后设备身份必须保持稳定");
    }

    /// 首启（没有 config.json）时，登录身份必须由 `SODA_LOGIN_*` 决定，
    /// 不能先生成一份再让环境变量补不进去（#186）。
    #[test]
    fn login_device_env_wins_on_first_start() {
        let _lock = crate::env_test_lock();
        let _env = set_login_device_env(DEVICE_ID, INSTALL_ID);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.login_device_id, DEVICE_ID);
        assert_eq!(loaded.login_install_id, INSTALL_ID);
        assert!(
            !path.exists(),
            "环境变量已经给全身份，load_from 不该再生成并落盘另一份"
        );
    }

    /// 已有配置里的身份优先于环境变量：环境变量只补空字段（#186）。
    #[test]
    fn existing_login_device_beats_env() {
        let _lock = crate::env_test_lock();
        let _env = set_login_device_env("9999999999999999", "999999999999999");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            format!(r#"{{"login_device_id":"{DEVICE_ID}","login_install_id":"{INSTALL_ID}"}}"#),
        )
        .unwrap();

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.login_device_id, DEVICE_ID);
        assert_eq!(loaded.login_install_id, INSTALL_ID);
    }

    #[test]
    fn mode_clicks_round_trip_and_invalid_counts_do_not_break_settings() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(settings.mode_clicks.is_empty());
        settings.mode_clicks.insert("fresh".into(), 7);
        let saved = serde_json::to_value(settings.persisted_snapshot()).unwrap();
        assert_eq!(
            serde_json::from_value::<Settings>(saved)
                .unwrap()
                .mode_clicks["fresh"],
            7
        );
        let mut bad = serde_json::json!({"mode_clicks":{"fresh":-2},"language":"en"});
        super::sanitize_config_value(&mut bad);
        let recovered: Settings = serde_json::from_value(bad).unwrap();
        assert!(recovered.mode_clicks.is_empty());
        assert_eq!(recovered.language, "en");
    }

    #[test]
    fn round_trip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("sodam-cfg-{}", std::process::id()));
        let path = dir.join("config.json");
        let settings = Settings {
            signer_url: "http://127.0.0.1:8899/sign".into(),
            cookie: "sessionid_ss=x".into(),
            ..Default::default()
        };
        settings.save_to(&path).expect("save");

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.signer_url, settings.signer_url);
        assert_eq!(loaded.cookie, settings.cookie);
        assert!(loaded.theme.is_empty());
        assert!(loaded.language.is_empty());
        assert!(loaded.is_ready_for_vip());
        assert!(!Settings::default().is_ready_for_vip());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 旧配置只有 signer_url/token：读取时迁移为列表第一项并保持激活（#321）。
    #[test]
    fn migrates_flat_signer_into_list() {
        let mut settings = Settings {
            signer_url: "https://signer.example.com:8899/sign".into(),
            signer_token: "my-own-token".into(),
            ..Default::default()
        };
        assert!(settings.normalize_signers());

        // 两台内置项置顶（默认服务 → 社区公共服务），用户迁移来的服务排其后且仍激活。
        assert_eq!(settings.signers.len(), 3);
        assert_eq!(settings.signers[0].url, DEFAULT_SIGNER_URL);
        assert_eq!(settings.signers[1].url, BUILTIN_COMMUNITY_SIGNER_URL);
        assert_eq!(
            settings.signers[2].url,
            "https://signer.example.com:8899/sign"
        );
        assert_eq!(settings.signers[2].token, "my-own-token");
        assert_eq!(settings.active_signer, 2);
        // 镜像字段与激活项一致。
        assert_eq!(settings.signer_url, settings.signers[2].url);
        assert_eq!(settings.signer_token, settings.signers[2].token);
    }

    /// 内置公共签名服务被手改删掉时自动补回默认值（不可删除，可一键恢复）。
    #[test]
    fn builtin_signer_always_stays_in_list() {
        let mut settings = Settings {
            signers: vec![SignerService {
                url: "https://signer.example.com/sign".into(),
                token: String::new(),
            }],
            active_signer: 0,
            ..Default::default()
        };
        assert!(settings.normalize_signers());
        // 两台内置项都被补回，且带各自的内置 token 常量。
        assert_eq!(settings.signers.len(), 3);
        assert_eq!(settings.signers[0].url, DEFAULT_SIGNER_URL);
        assert_eq!(settings.signers[0].token, DEFAULT_SIGNER_TOKEN);
        assert_eq!(settings.signers[1].url, BUILTIN_COMMUNITY_SIGNER_URL);
        assert_eq!(settings.signers[1].token, BUILTIN_COMMUNITY_SIGNER_TOKEN);
    }

    /// 同地址去重取第一条、空地址丢弃、越界下标钳回 0（#321）。
    #[test]
    fn signers_dedupe_clamp_and_mirror_active() {
        let mut settings = Settings {
            signers: vec![
                SignerService {
                    url: "  ".into(),
                    token: String::new(),
                },
                SignerService {
                    url: "https://a.example.com/sign".into(),
                    token: "a".into(),
                },
                SignerService {
                    url: "https://a.example.com/sign".into(),
                    token: "b".into(),
                },
            ],
            active_signer: 9,
            ..Default::default()
        };
        assert!(settings.normalize_signers());
        assert_eq!(settings.signers.len(), 3); // 空地址丢弃 + 同址去重 + 两台内置项
                                               // 内置项置顶后，越界下标钳回 0 落在默认服务上，镜像同步。
        assert!(Settings::is_builtin_signer(&settings.signers[0].url));
        assert_eq!(settings.signers[2].url, "https://a.example.com/sign");
        assert_eq!(settings.signers[2].token, "a");
        assert_eq!(settings.active_signer, 0);
        assert_eq!(settings.signer_url, settings.signers[0].url);
        assert_eq!(settings.signer_token, settings.signers[0].token);
    }

    /// 配置文件里直接写的非法地址在归一化时掉出列表：内网明文 http、
    /// 带 userinfo、没有主机名这三种都不留；合法 https 与本机环回 http 不受影响。
    /// 修之前只有设置页表单会校验，直接改 config.json 就能把内网地址存进去。
    #[test]
    fn normalize_signers_drops_invalid_addresses() {
        let mut settings = Settings {
            signers: vec![
                SignerService {
                    url: "http://192.168.1.10:8899/sign".into(),
                    token: "lan".into(),
                },
                SignerService {
                    url: "https://user:pass@signer.example.com/sign".into(),
                    token: "pw".into(),
                },
                SignerService {
                    url: "https:///sign".into(),
                    token: String::new(),
                },
                SignerService {
                    url: "https://good.example.com/sign".into(),
                    token: "ok".into(),
                },
                SignerService {
                    url: "http://127.0.0.1:8899/sign".into(),
                    token: String::new(),
                },
            ],
            active_signer: 0,
            ..Default::default()
        };
        assert!(settings.normalize_signers());

        // 两台内置项 + 合法 https + 本机环回，非法那三条都不在列表里了。
        let urls: Vec<&str> = settings
            .signers
            .iter()
            .map(|service| service.url.as_str())
            .collect();
        assert_eq!(
            urls,
            vec![
                DEFAULT_SIGNER_URL,
                BUILTIN_COMMUNITY_SIGNER_URL,
                "https://good.example.com/sign",
                "http://127.0.0.1:8899/sign"
            ]
        );
        // 原激活项（内网那台）被丢掉：落回内置默认服务，镜像跟着对齐。
        assert_eq!(settings.active_signer, 0);
        assert_eq!(settings.signer_url, DEFAULT_SIGNER_URL);
        // 再归一化一次没有新改动：丢弃是幂等的。
        assert!(!settings.normalize_signers());
    }

    /// 迁移兼容（#321）：用户配置里已有社区公共服务条目（预设流程时代 token 留空）
    /// ——同址归并后内置 token 生效，激活项指向保持不变。
    #[test]
    fn existing_community_entry_gets_builtin_token() {
        let mut settings = Settings {
            signers: vec![
                SignerService {
                    url: DEFAULT_SIGNER_URL.into(),
                    token: DEFAULT_SIGNER_TOKEN.into(),
                },
                SignerService {
                    url: BUILTIN_COMMUNITY_SIGNER_URL.into(),
                    token: String::new(),
                },
            ],
            active_signer: 1,
            signer_url: BUILTIN_COMMUNITY_SIGNER_URL.into(),
            signer_token: String::new(),
            ..Default::default()
        };
        assert!(settings.normalize_signers());
        assert_eq!(settings.signers.len(), 2);
        // 内置 token 生效。
        assert_eq!(settings.signers[1].token, BUILTIN_COMMUNITY_SIGNER_TOKEN);
        // 激活指向保持（仍指向社区公共服务）。
        assert_eq!(settings.active_signer, 1);
        assert_eq!(settings.signer_url, BUILTIN_COMMUNITY_SIGNER_URL);
        assert_eq!(settings.signer_token, BUILTIN_COMMUNITY_SIGNER_TOKEN);
    }

    /// 用户自己给内置地址填了非空 token：那是明确的用户意图，原样保留
    /// （「恢复内置」可随时重置为出厂值）。
    #[test]
    fn user_supplied_builtin_token_is_kept() {
        let mut settings = Settings {
            signers: vec![SignerService {
                url: BUILTIN_COMMUNITY_SIGNER_URL.into(),
                token: "my-instance-token".into(),
            }],
            active_signer: 0,
            ..Default::default()
        };
        assert!(settings.normalize_signers());
        assert_eq!(settings.signers[1].token, "my-instance-token");
        assert_eq!(settings.signers[0].token, DEFAULT_SIGNER_TOKEN);
    }

    /// 已归一化的列表再跑一遍应当无事发生（幂等），热重载反复走不会抖动。
    #[test]
    fn normalize_signers_is_idempotent() {
        let mut settings = Settings::default();
        settings.normalize_signers();
        let snapshot = settings.clone();
        assert!(!settings.normalize_signers());
        assert_eq!(settings, snapshot);
    }

    /// 激活项在任何列表改动之前按地址捕获（PR #348 审查意见）：去重删掉
    /// 激活项之前的条目后旧下标会移位，事后按下标取会把别的服务当成激活项。
    #[test]
    fn normalize_signers_tracks_active_service_by_url() {
        let signers = |active: usize| Settings {
            signers: vec![
                SignerService {
                    url: DEFAULT_SIGNER_URL.into(),
                    token: DEFAULT_SIGNER_TOKEN.into(),
                },
                SignerService {
                    url: BUILTIN_COMMUNITY_SIGNER_URL.into(),
                    token: BUILTIN_COMMUNITY_SIGNER_TOKEN.into(),
                },
                SignerService {
                    url: "  ".into(),
                    token: String::new(),
                },
                SignerService {
                    url: "https://a.example.com/sign".into(),
                    token: "a".into(),
                },
                SignerService {
                    url: "https://b.example.com/sign".into(),
                    token: "b".into(),
                },
            ],
            active_signer: active,
            ..Default::default()
        };

        // active=3（A）：空地址条目（下标 2）删掉后 A、B 各前移一位，A 落在下标 2，
        // 归一化按地址定位后激活的仍是 A，而不是移位后下标 3 指到的 B。
        let mut settings = signers(3);
        settings.signer_url = settings.signers[3].url.clone();
        settings.signer_token = "a".into();
        assert!(settings.normalize_signers());
        assert_eq!(settings.signers.len(), 4);
        assert_eq!(settings.signers[2].url, "https://a.example.com/sign");
        assert_eq!(settings.active_signer, 2);
        assert_eq!(settings.signer_url, "https://a.example.com/sign");
        assert_eq!(settings.signer_token, "a");

        // active=4（B）：去掉空条目后 B 从 4 移到 3，激活的仍是 B（旧逻辑会把
        // 越界下标钳回 0，悄悄切到默认服务）。
        let mut settings = signers(4);
        settings.signer_url = settings.signers[4].url.clone();
        settings.signer_token = "b".into();
        assert!(settings.normalize_signers());
        assert_eq!(settings.signers.len(), 4);
        assert_eq!(settings.signers[3].url, "https://b.example.com/sign");
        assert_eq!(settings.active_signer, 3);
        assert_eq!(settings.signer_url, "https://b.example.com/sign");
        assert_eq!(settings.signer_token, "b");
    }

    /// 字段容错（PR #348 审查意见）：`active_signer` / `signers` 类型不对时
    /// 丢字段补默认值，不连累同一份文件里的其它字段（尤其 Cookie）。
    #[test]
    fn sanitizer_drops_wrong_typed_signer_fields() {
        let mut value: serde_json::Value = serde_json::from_str(
            r#"{"cookie":"sessionid_ss=x","theme":"dark","active_signer":-1,"signers":"oops"}"#,
        )
        .unwrap();
        let dropped = sanitize_config_value(&mut value);
        assert!(dropped.contains(&"active_signer".to_string()));
        assert!(dropped.contains(&"signers".to_string()));
        let settings: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(settings.cookie, "sessionid_ss=x");
        assert_eq!(settings.theme, "dark");
        assert_eq!(settings.active_signer, 0);
        assert!(settings.signers.is_empty());

        // 类型正确时照常保留；列表条目缺 token 由 SignerService 的默认值兜底。
        let mut ok: serde_json::Value = serde_json::from_str(
            r#"{"signers":[{"url":"https://a.example.com/sign"}],"active_signer":0}"#,
        )
        .unwrap();
        assert!(sanitize_config_value(&mut ok).is_empty());
        let settings: Settings = serde_json::from_value(ok).unwrap();
        assert_eq!(settings.signers.len(), 1);
        assert_eq!(settings.signers[0].url, "https://a.example.com/sign");
        assert_eq!(settings.active_signer, 0);
    }

    #[test]
    fn sanitizer_drops_unsupported_audio_values() {
        let mut value: serde_json::Value = serde_json::from_str(
            r#"{"cookie":"sessionid_ss=x","audio_backend":"bogus","audio_sample_rate":12345}"#,
        )
        .unwrap();
        let dropped = sanitize_config_value(&mut value);
        assert!(dropped.contains(&"audio_backend".to_string()));
        assert!(dropped.contains(&"audio_sample_rate".to_string()));
        let settings: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(settings.cookie, "sessionid_ss=x");
        assert_eq!(settings.audio_backend, "auto");
        assert_eq!(settings.audio_sample_rate, 48_000);

        let mut ok: serde_json::Value =
            serde_json::from_str(r#"{"audio_backend":"pipewire","audio_sample_rate":96000}"#)
                .unwrap();
        assert!(sanitize_config_value(&mut ok).is_empty());
        let settings: Settings = serde_json::from_value(ok).unwrap();
        assert_eq!(settings.audio_backend, "pipewire");
        assert_eq!(settings.audio_sample_rate, 96_000);
    }

    /// 环境变量里的签名地址也要过校验：非法地址不进镜像，也就不会被
    /// 当成「当前在用的服务」抄进 `signer_env_url`（那份要落盘）。
    #[test]
    fn env_signer_url_must_pass_validation() {
        let _lock = crate::env_test_lock();
        let _url = RestoredEnv::set("QISHUI_SIGNER_URL", "http://192.168.1.10:8899/sign");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "env-token");

        // 旧扁平配置（文件里没有服务列表）：本来会被 env 接管。
        let mut settings = Settings {
            flat_signer_config: true,
            signer_url: String::new(),
            signer_token: String::new(),
            ..Default::default()
        };
        settings.apply_signer_env();

        // 内网明文 http 不进镜像，也没记下 env 绑定地址。
        assert_ne!(settings.signer_url, "http://192.168.1.10:8899/sign");
        assert!(
            !settings.signer_env_url.contains("192.168"),
            "非法地址不该写进要落盘的绑定地址：{}",
            settings.signer_env_url
        );
        assert!(
            !settings.signer_env_selected,
            "地址被拒就不算 env 接管，资格不该置位"
        );
    }

    /// env 地址被拒时，env 里的 token 也不能转手发出去：用户显然是指着
    /// 自己那台服务配的凭据，退回「只给 token」那条路会把它发给镜像——
    /// 旧扁平配置下镜像就是内置公共服务，等于把私钥交给第三方。
    #[test]
    fn rejected_env_url_never_redirects_env_token() {
        let _lock = crate::env_test_lock();
        let _url = RestoredEnv::set("QISHUI_SIGNER_URL", "http://192.168.1.10:8899/sign");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "my-private-token");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"signer_url":"","signer_token":""}"#).expect("write");
        let merged = Settings::load_from(&path).merged_with_env();

        // 地址被拒：镜像落回内置默认服务，但凭据一个都不许过去。
        assert_eq!(merged.signer_url, DEFAULT_SIGNER_URL);
        assert_ne!(merged.signer_token, "my-private-token");
        assert!(
            !merged.signer_env_selected,
            "地址被拒就不算 env 接管，资格不该置位"
        );
    }

    /// 文件里的地址非法、env 只给 token 时，token 不能落到兜底的内置服务上：
    /// 归一化会把那条非法地址丢掉，地址一丢就无从知道 token 是给哪台服务配的。
    #[test]
    fn rejected_file_signer_url_never_takes_env_token() {
        let _lock = crate::env_test_lock();
        let _url = RestoredEnv::remove("QISHUI_SIGNER_URL");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "my-private-token");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"signer_url":"http://192.168.1.10:8899/sign","signer_token":""}"#,
        )
        .expect("write");
        let merged = Settings::load_from(&path).merged_with_env();

        // 非法条目被丢掉，镜像落回内置默认服务；env token 不许跟过去。
        assert_eq!(merged.signer_url, DEFAULT_SIGNER_URL);
        assert_ne!(merged.signer_token, "my-private-token");
        assert!(
            merged.flat_signer_url_rejected,
            "文件里那条非法地址要被记下来"
        );
        assert!(
            !merged.signer_active_dropped,
            "迁移进来的扁平地址被拒，不算「激活项被丢」"
        );
        assert!(!merged.signer_env_selected, "地址不合法的配置不算 env 接管");
    }

    /// 跨启动也不能把 env token 绑到兜底的内置服务上：第一次启动时配置文件里的
    /// 地址非法、env 给了合法地址，env 指向的是没保存过的服务，目的地记不下，
    /// 落盘的是「目的地不明」；第二次启动只给 token 时凭据就不发。
    #[test]
    fn env_token_not_redirected_to_fallback_after_restart() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"signer_url":"http://192.168.1.10:8899/sign","signer_token":""}"#,
        )
        .expect("write");

        // 第一次启动：env 地址接管，镜像指向 env 服务。
        let _url = RestoredEnv::set("QISHUI_SIGNER_URL", "https://env-signer.example/sign");
        let _token = RestoredEnv::remove("QISHUI_SIGNER_TOKEN");
        let first = Settings::load_from(&path).merged_with_env();
        assert_eq!(first.signer_url, "https://env-signer.example/sign");

        // 落盘记不下目的地（env 指向的是没保存过的服务），也不能拿兜底的内置
        // 服务当目的地：留空 + 记「目的地不明」。
        let text = std::fs::read_to_string(&path).expect("read back");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(
            value
                .get("signer_env_url")
                .and_then(|item| item.as_str())
                .unwrap_or_default(),
            "",
            "{text}"
        );
        assert!(
            value
                .get("signer_env_destination_unknown")
                .and_then(|item| item.as_bool())
                .unwrap_or(false),
            "{text}"
        );

        // 第二次启动：只给 token。目的地对不上，token 不落到内置服务上。
        let _url = RestoredEnv::remove("QISHUI_SIGNER_URL");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "my-private-token");
        let second = Settings::load_from(&path).merged_with_env();
        assert_ne!(second.signer_token, "my-private-token");
    }

    /// 用户配置里的地址没有主机（`https://user:pass@`）时，落盘的绑定目的地不能
    /// 是给用户看的占位串：那是文案，不是地址。记不下地址就记「目的地不明」，
    /// 凭据只给 token 时靠这个标记挡住。
    #[test]
    fn env_binding_never_stores_a_display_placeholder() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"signer_url":"https://user:pass@","signer_token":""}"#,
        )
        .expect("write");

        let _url = RestoredEnv::set("QISHUI_SIGNER_URL", "https://env-signer.example/sign");
        let _token = RestoredEnv::remove("QISHUI_SIGNER_TOKEN");
        let first = Settings::load_from(&path).merged_with_env();
        assert_eq!(first.signer_url, "https://env-signer.example/sign");

        // 配置文件里不能出现界面文案。
        let text = std::fs::read_to_string(&path).expect("read back");
        assert!(
            !text.contains("无效地址"),
            "配置文件里不能出现界面文案：{text}"
        );
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(
            value
                .get("signer_env_url")
                .and_then(|item| item.as_str())
                .unwrap_or_default(),
            "",
            "{text}"
        );
        assert!(
            value
                .get("signer_env_destination_unknown")
                .and_then(|item| item.as_bool())
                .unwrap_or(false),
            "{text}"
        );

        // 下次只给 token：目的地不明，凭据不发。
        let _url = RestoredEnv::remove("QISHUI_SIGNER_URL");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "my-private-token");
        let second = Settings::load_from(&path).merged_with_env();
        assert_ne!(second.signer_token, "my-private-token");
    }

    /// 写出绑定地址（`signer_env_url`）也算一次「要回存」：这个字段是落盘的，
    /// 盘上有了它，文件就得跟着更新。
    #[test]
    fn writing_env_binding_counts_as_write_back() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // 盘上已经迁移好（列表齐全、地址合法），env 资格也在，只有绑定地址为空。
        let json = format!(
            r#"{{"signers":[{{"url":"{DEFAULT_SIGNER_URL}","token":"{DEFAULT_SIGNER_TOKEN}"}},{{"url":"{BUILTIN_COMMUNITY_SIGNER_URL}","token":"{BUILTIN_COMMUNITY_SIGNER_TOKEN}"}},{{"url":"https://a.example/sign","token":""}}],"active_signer":2,"signer_env_selected":true,"signer_url":"https://a.example/sign","signer_token":""}}"#
        );
        std::fs::write(&path, json).expect("write");

        // 对照：没有 env 时这次加载不该有要回存的改动（迁移与列表归一化都是假）。
        // 没有这一行，上面那个 true 就可能来自别的原因，断言守不住自己声称的范围。
        let _url_clear = RestoredEnv::remove("QISHUI_SIGNER_URL");
        let _token_clear = RestoredEnv::remove("QISHUI_SIGNER_TOKEN");
        let LoadOutcome::Loaded {
            needs_write_back, ..
        } = Settings::try_load_from(&path)
        else {
            panic!("合法 JSON 应为 Loaded");
        };
        assert!(!needs_write_back, "没有 env 时不该有要回存的改动");

        // 只给 token：这次加载唯一的改动就是写出绑定地址。
        let _token_set = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "env-token");
        let LoadOutcome::Loaded {
            settings,
            needs_write_back,
        } = Settings::try_load_from(&path)
        else {
            panic!("合法 JSON 应为 Loaded");
        };
        assert!(needs_write_back, "写出绑定地址要算一次回存");
        assert_eq!(settings.signer_env_url, "https://a.example/sign");

        // 真回存一次：文件里应能看到绑定地址。
        Settings::load_from(&path);
        let text = std::fs::read_to_string(&path).expect("read back");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(
            value.get("signer_env_url").and_then(|item| item.as_str()),
            Some("https://a.example/sign"),
            "{text}"
        );
    }

    /// 用户删掉正在生效的那条服务后：「原来那条被丢掉」的判断就作废了——留着它
    /// 会让目的地一直算不明，用户换了服务却怎么都不生效。
    ///
    /// 按地址从列表里删掉那台服务，再交给 `normalize_signers_after_edit` 收口。
    #[test]
    fn removing_the_effective_service_clears_the_dropped_marker() {
        let mut settings = Settings {
            signers: vec![
                SignerService {
                    url: DEFAULT_SIGNER_URL.into(),
                    token: DEFAULT_SIGNER_TOKEN.into(),
                },
                SignerService {
                    url: "http://192.168.1.10:8899/sign".into(),
                    token: String::new(),
                },
                SignerService {
                    url: "https://a.example/sign".into(),
                    token: "a-token".into(),
                },
            ],
            active_signer: 1,
            ..Default::default()
        };
        // 激活的那条地址非法：归一化把它丢掉，标记置位。
        settings.normalize_signers();
        assert!(settings.signer_active_dropped, "激活项被丢掉时标记要置位");

        // 生效的那条是列表里另一台可删的合法服务。
        let effective_url = "https://a.example/sign".to_string();
        let effective_token = "a-token".to_string();
        settings.signer_url = effective_url.clone();
        settings.signer_token = effective_token.clone();
        let index = settings
            .signers
            .iter()
            .position(|service| service.url.trim() == effective_url)
            .expect("那台服务在列表里");
        let (signers, active) = crate::signers::remove_signer_entry(
            settings.signers.clone(),
            settings.active_signer,
            index,
        );
        settings.signers = signers;
        settings.active_signer = active;
        settings.normalize_signers_after_edit(
            (&effective_url, &effective_token),
            Some(effective_url.as_str()),
        );
        assert!(
            !settings.signer_active_dropped,
            "删掉生效的那条后标记要清掉"
        );
    }

    /// 一个 env 都没设时，「目的地不明」这个标记不该被写进配置文件：它讲的是 env
    /// 的 token 是给哪台服务的，没有 env 就没这回事。写了会卡住以后的用户——地址改
    /// 对了、只给 token 也绑不上，只能去设置页手动选一次服务。
    #[test]
    fn no_env_means_no_unknown_destination_flag() {
        let _lock = crate::env_test_lock();
        let _url = RestoredEnv::remove("QISHUI_SIGNER_URL");
        let _token = RestoredEnv::remove("QISHUI_SIGNER_TOKEN");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"signer_url":"http://192.168.1.10:8899/sign","signer_token":""}"#,
        )
        .expect("write");
        let loaded = Settings::load_from(&path);
        assert!(!loaded.signer_env_destination_unknown);
        let text = std::fs::read_to_string(&path).expect("read back");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert!(
            !value
                .get("signer_env_destination_unknown")
                .and_then(|item| item.as_bool())
                .unwrap_or(false),
            "{text}"
        );
    }

    /// env 指向一台没保存过的服务、之后只给 token 时，token 不能落到用户自己
    /// 配置的服务上：env 的 token 是给那台外部服务的，镜像是不是用户自己填的
    /// 服务说明不了 token 是给谁的。
    #[test]
    fn env_token_never_follows_to_a_custom_service() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"signer_url":"https://a.example/sign","signer_token":""}"#,
        )
        .expect("write");

        // 第一次启动：env 指向一台没保存过的外部服务，token 是给它的。
        let _url = RestoredEnv::set("QISHUI_SIGNER_URL", "https://external.example/sign");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "external-token");
        let first = Settings::load_from(&path).merged_with_env();
        assert_eq!(first.signer_url, "https://external.example/sign");
        assert_eq!(first.signer_token, "external-token");

        // 第二次启动：只给 token。目的地不明，token 不发到用户自己配置的 A 上。
        let _url = RestoredEnv::remove("QISHUI_SIGNER_URL");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "external-token");
        let second = Settings::load_from(&path).merged_with_env();
        assert_ne!(second.signer_token, "external-token");
    }

    /// 签名 env 补全（PR #348 二轮/三轮审查）的安全规则：
    /// ① 只在内存生效——落盘（主文件与备份）前归一化剥掉镜像里的 env 凭据；
    /// ② 凭据只流向 env 指向的服务——已保存列表里别的服务拿不到 env token；
    /// ③ env 只给 URL 不给 token 时保留文件里已存的 token（不拿空串抹掉）；
    /// ④ 迁移后靠 `signer_env_selected` 资格标志保留 env 覆盖（token 轮换
    ///    继续生效），面板显式选择清掉该标志。
    #[test]
    fn env_signer_completion_is_runtime_only_and_scoped() {
        let _lock = crate::env_test_lock();
        let _url = RestoredEnv::set("QISHUI_SIGNER_URL", "https://env-signer.example/sign");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "env-token");

        // ① 旧扁平配置（显式空串）：镜像运行期指向 env 服务，落盘文件里
        //    绝不出现 env 凭据（迁移只写文件里的值 + 内置项保障）。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"cookie":"sessionid_ss=x","signer_url":"","signer_token":""}"#,
        )
        .expect("write");
        let loaded = Settings::load_from(&path).merged_with_env();
        assert_eq!(loaded.signer_url, "https://env-signer.example/sign");
        assert_eq!(loaded.signer_token, "env-token");
        assert!(loaded.flat_signer_config);
        assert!(loaded.signer_env_selected, "env 选中资格置位");
        assert!(!loaded
            .signers
            .iter()
            .any(|service| service.url == "https://env-signer.example/sign"));
        // 落盘内容没有 env 凭据（资格标志在，凭据不在）。
        let text = std::fs::read_to_string(&path).expect("read back");
        assert!(!text.contains("env-signer.example"), "{text}");
        assert!(!text.contains("env-token"), "{text}");
        assert!(text.contains("\"signer_env_selected\": true"), "{text}");

        // ② 迁移后（文件已有列表）env 覆盖继续生效（PR #348 三轮审查）：
        //    二次启动读同一份文件，env URL 不在列表里，凭资格标志覆盖镜像。
        let second = Settings::load_from(&path).merged_with_env();
        assert_eq!(second.signer_url, "https://env-signer.example/sign");
        assert_eq!(second.signer_token, "env-token");

        // ③ env 服务在列表里且是激活项：env 给了 token 才改镜像；只给 URL
        //    时保留文件里已存的 token（不拿空串抹掉）。
        let mut saved = Settings {
            signers: vec![
                SignerService {
                    url: DEFAULT_SIGNER_URL.into(),
                    token: DEFAULT_SIGNER_TOKEN.into(),
                },
                SignerService {
                    url: "https://env-signer.example/sign".into(),
                    token: "saved-token".into(),
                },
            ],
            active_signer: 1,
            ..Default::default()
        };
        saved.flat_signer_config = false;
        // env 选中资格（四审 L1218）：已保存列表的配置只有保留资格时才允许
        // 环境变量接管；资格被面板里的显式选择清掉后一律不接管（见 ⑤）。
        saved.signer_env_selected = true;
        saved.signer_env_url = "https://env-signer.example/sign".into();
        saved.normalize_signers();
        let merged = saved.clone().merged_with_env();
        assert_eq!(merged.signer_token, "env-token");
        let env_entry = &merged.signers[merged
            .signers
            .iter()
            .position(|service| service.url == "https://env-signer.example/sign")
            .expect("env 条目应在列表里")];
        assert_eq!(env_entry.token, "saved-token", "可序列化条目不收 env token");
        // 落盘：env token 不进文件（条目 token 与镜像都归位）。
        let path2 = dir.path().join("theme-save.json");
        merged.save_to(&path2).expect("save");
        let text2 = std::fs::read_to_string(&path2).expect("read back");
        assert!(!text2.contains("env-token"), "{text2}");
        assert!(text2.contains("saved-token"), "{text2}");

        // ④ env URL 不在列表里、也没有 env 资格：凭据无处可去，宁可不用——
        //    镜像与列表原样（绝不能把 A 的 token 发给激活的 B）。
        let _url = RestoredEnv::set("QISHUI_SIGNER_URL", "https://other-env.example/sign");
        let saved_without_env = Settings {
            signers: vec![
                SignerService {
                    url: DEFAULT_SIGNER_URL.into(),
                    token: DEFAULT_SIGNER_TOKEN.into(),
                },
                SignerService {
                    url: "https://plain-https.example/sign".into(),
                    token: String::new(),
                },
            ],
            active_signer: 1,
            signer_url: "https://plain-https.example/sign".into(),
            ..Default::default()
        };
        let merged = saved_without_env.merged_with_env();
        assert_eq!(merged.signer_url, "https://plain-https.example/sign");
        assert!(merged
            .signers
            .iter()
            .find(|service| service.url == "https://plain-https.example/sign")
            .unwrap()
            .token
            .is_empty());

        // ⑤ 面板里显式选过服务（资格被清）：即使 env URL 与某个保存条目同址，
        //    也不再拿 env token 顶掉保存的 token（四审 L1218）。
        let mut explicit = Settings {
            signers: vec![
                SignerService {
                    url: DEFAULT_SIGNER_URL.into(),
                    token: DEFAULT_SIGNER_TOKEN.into(),
                },
                SignerService {
                    url: "https://env-signer.example/sign".into(),
                    token: "saved-token".into(),
                },
            ],
            active_signer: 1,
            ..Default::default()
        };
        explicit.flat_signer_config = true;
        explicit.clear_signer_env_selection();
        assert!(
            !explicit.flat_signer_config,
            "显式选择后本次运行也不再让 env 接管"
        );
        explicit.normalize_signers();
        let merged = explicit.merged_with_env();
        assert_eq!(merged.signer_token, "saved-token", "显式选择优先于环境变量");
        assert!(!merged.signer_env_selected, "显式选择后不回填资格");
    }

    /// 字段容错补两处（PR #348 四审 L122）：`signer_env_selected` 非布尔、
    /// `signer_env_url` 非字符串时丢字段，整份配置照常读出来（Cookie 不丢）。
    #[test]
    fn sanitizer_drops_wrong_typed_signer_env_fields() {
        let mut value: serde_json::Value = serde_json::from_str(
            r#"{"cookie":"keep-cookie","theme":"dark","signer_env_selected":"yes","signer_env_url":7,"signer_env_destination_unknown":"yes"}"#,
        )
        .unwrap();
        let dropped = sanitize_config_value(&mut value);
        assert!(dropped.contains(&"signer_env_selected".to_string()));
        assert!(dropped.contains(&"signer_env_url".to_string()));
        assert!(dropped.contains(&"signer_env_destination_unknown".to_string()));
        let settings: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(settings.cookie, "keep-cookie");
        assert_eq!(settings.theme, "dark");
        assert!(!settings.signer_env_selected);
        assert!(settings.signer_env_url.is_empty());
        assert!(!settings.signer_env_destination_unknown);
    }

    /// 排队落盘不会复活 Cookie（PR #348 四审 L233/L234，并入 main 的
    /// settings_writer 后的语义）：`save_queued_to` 的 Cookie 一律取盘上那份，
    /// 排队快照里带的旧 Cookie 写不进去；快照的其余字段照写（写队列同批只留
    /// 最后一份，所以写下去的就是用户最新意图）。
    #[test]
    fn queued_save_keeps_disk_cookie_and_writes_latest_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // 盘上：已登出（空 Cookie）。
        std::fs::write(&path, r#"{"cookie":"","volume":0.3,"theme":"light"}"#).expect("write");

        // 内存：登出前排的那份快照（带旧 Cookie）+ 新服务列表切到 B。
        let mut submitted = Settings {
            signers: vec![
                SignerService {
                    url: "https://a.example.com/sign".into(),
                    token: "a-token".into(),
                },
                SignerService {
                    url: "https://b.example.com/sign".into(),
                    token: "b-token".into(),
                },
            ],
            active_signer: 1,
            volume: 0.1,
            theme: "dark".into(),
            ..Default::default()
        };
        submitted.cookie = "stale-cookie".into();
        submitted.normalize_signers();
        submitted.save_queued_to(&path).expect("save");

        let stored: Settings =
            parse_settings_text(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored.cookie, "", "排队写入不得复活已清的 Cookie");
        assert_eq!(stored.volume, 0.1, "快照里的最新值照写");
        assert_eq!(stored.theme, "dark");
        assert!(
            stored
                .signers
                .iter()
                .any(|service| service.url == "https://b.example.com/sign"),
            "签名列表写完"
        );
        assert_eq!(
            stored.signer_token, stored.signers[stored.active_signer].token,
            "镜像与激活项一致"
        );
    }

    /// 登出与排队签名保存的先后顺序（PR #348 四审 L234）：两种顺序都不能让
    /// 已清掉的 Cookie 回到盘上。
    #[test]
    fn queued_signer_save_never_revives_cookie_after_logout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // 盘上：登录中（cookie=c1），激活服务 A。
        let mut initial = Settings {
            signers: vec![
                SignerService {
                    url: "https://a.example.com/sign".into(),
                    token: "a-token".into(),
                },
                SignerService {
                    url: "https://b.example.com/sign".into(),
                    token: "b-token".into(),
                },
            ],
            active_signer: 0,
            ..Default::default()
        };
        initial.cookie = "c1".into();
        initial.normalize_signers();
        initial.save_to(&path).expect("save");

        // 用户点了切换 B：签名保存排队（快照里带 cookie=c1）。
        let mut queued = initial.clone();
        // 归一化会补内置项并置顶，按下标写死会切到内置服务上——按地址定位。
        queued.active_signer = queued
            .signers
            .iter()
            .position(|service| service.url == "https://b.example.com/sign")
            .expect("B 在列表里");
        queued.normalize_signers();

        // 登出先落盘：盘上 Cookie 清空。
        let logged_out = initial.save_signed_out_to(&path, "c1").expect("logout");
        assert!(logged_out);
        let after_logout: Settings =
            parse_settings_text(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after_logout.cookie, "");

        // 排队中的签名保存随后落盘：Cookie 仍然为空，签名改动本身可以写进去。
        queued.save_queued_to(&path).expect("save");
        let stored: Settings =
            parse_settings_text(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored.cookie, "", "排队写入不得复活已清的 Cookie");
        assert_eq!(
            stored.signers[stored.active_signer].url,
            "https://b.example.com/sign"
        );

        // 反过来的顺序（签名先写、登出后写）同样安全。
        let dir2 = tempfile::tempdir().unwrap();
        let path2 = dir2.path().join("config.json");
        initial.save_to(&path2).expect("save");
        queued.save_queued_to(&path2).expect("save");
        initial.save_signed_out_to(&path2, "c1").expect("logout");
        let stored2: Settings =
            parse_settings_text(&std::fs::read_to_string(&path2).unwrap()).unwrap();
        assert_eq!(stored2.cookie, "");
    }

    /// 只给 token 的环境变量跨重启保留资格，且 token 只补给它绑定的那台
    /// （PR #348 四审 L895 / L1240）。
    #[test]
    fn env_token_only_eligibility_survives_restart_and_stays_bound() {
        let _lock = crate::env_test_lock();
        let _url = RestoredEnv::remove("QISHUI_SIGNER_URL");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "env-token");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // 首启：旧扁平配置 + token 显式留空，只有 env token。
        std::fs::write(&path, r#"{"signer_token":""}"#).expect("write");
        let first = Settings::load_from(&path).merged_with_env();
        assert_eq!(first.signer_token, "env-token");
        assert!(first.signer_env_selected, "token-only 资格要记下来");
        assert_eq!(
            first.signer_env_url, DEFAULT_SIGNER_URL,
            "token 绑定到它实际配给的服务地址"
        );

        // 重启：文件已经是带列表的非扁平配置，资格与目的地都在文件里，
        // 只有 token 不在（凭据绝不落盘）。
        let text = std::fs::read_to_string(&path).expect("read back");
        assert!(!text.contains("env-token"), "{text}");
        let second = Settings::load_from(&path).merged_with_env();
        assert_eq!(second.signer_token, "env-token", "跨重启继续补上");
        assert!(
            !second.flat_signer_config,
            "列表已迁移，第二次加载不再是扁平配置"
        );

        // 用户切到另一台保存的服务：env token 不能跟着配过去（四审 L1240）。
        let mut switched = second.clone();
        let other = switched
            .signers
            .iter()
            .position(|service| service.url.trim() != switched.signer_env_url.trim())
            .expect("列表里要有另一台服务");
        switched.active_signer = other;
        switched.clear_signer_env_selection();
        switched.normalize_signers();
        let switched_url = switched.signer_url.clone();
        let effective = switched.merged_with_env();
        let expected = effective
            .signers
            .iter()
            .find(|service| service.url == switched_url)
            .map(|service| service.token.clone())
            .expect("切过去的服务仍在列表里");
        assert_eq!(
            effective.signer_token, expected,
            "换服务后 env token 不得发给别的地址"
        );
        assert_ne!(effective.signer_token, "env-token");
    }

    /// 列表编辑（删无关项 / 加项 / 恢复内置）不得把环境变量选中的生效服务
    /// 换掉；删掉正在用的那台才落回激活项（PR #348 四审 L335）。
    #[test]
    fn list_edits_keep_environment_override() {
        let mut settings = Settings {
            signers: vec![
                SignerService {
                    url: DEFAULT_SIGNER_URL.into(),
                    token: DEFAULT_SIGNER_TOKEN.into(),
                },
                SignerService {
                    url: "https://a.example.com/sign".into(),
                    token: "a".into(),
                },
                SignerService {
                    url: "https://b.example.com/sign".into(),
                    token: "b".into(),
                },
            ],
            active_signer: 0,
            ..Default::default()
        };
        settings.normalize_signers();
        // 模拟 env 接管：镜像指向列表外的一台，资格与绑定地址置位。
        settings.signer_url = "https://env.example/sign".into();
        settings.signer_token = "env-token".into();
        settings.signer_env_selected = true;
        settings.signer_env_url = "https://env.example/sign".into();

        // 删 A（无关项）：镜像仍是 env 那台。
        let mut removed = settings.clone();
        let (signers, active) =
            crate::signers::remove_signer_entry(removed.signers.clone(), removed.active_signer, 1);
        removed.signers = signers;
        removed.active_signer = active;
        removed.normalize_signers_after_edit(
            ("https://env.example/sign", "env-token"),
            Some("https://a.example.com/sign"),
        );
        assert_eq!(removed.signer_url, "https://env.example/sign");
        assert_eq!(removed.signer_token, "env-token");
        assert!(removed.signer_env_selected);

        // 删 env 正在用的那台（列表里有同址条目）：落回激活项。
        let mut same = settings.clone();
        same.signers.push(SignerService {
            url: "https://env.example/sign".into(),
            token: "saved".into(),
        });
        let index = same.signers.len() - 1;
        let (signers, active) =
            crate::signers::remove_signer_entry(same.signers.clone(), same.active_signer, index);
        same.signers = signers;
        same.active_signer = active;
        same.normalize_signers_after_edit(
            ("https://env.example/sign", "env-token"),
            Some("https://env.example/sign"),
        );
        assert_ne!(same.signer_url, "https://env.example/sign");
    }

    /// 删掉正在生效、又跟环境变量同址的服务后，要把环境变量资格一起撤掉；
    /// 不撤的话重启时 `apply_signer_env` 会把这个已删地址重新激活。
    #[test]
    fn deleting_effective_signer_clears_env_eligibility() {
        let _lock = crate::env_test_lock();
        let _url = RestoredEnv::set("QISHUI_SIGNER_URL", "https://env.example/sign");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "env-token");

        // 列表里有一台与 env 同址的保存服务，且它是激活项（env 接管其 token）。
        let mut settings = Settings {
            signers: vec![
                SignerService {
                    url: DEFAULT_SIGNER_URL.into(),
                    token: DEFAULT_SIGNER_TOKEN.into(),
                },
                SignerService {
                    url: "https://env.example/sign".into(),
                    token: "saved".into(),
                },
            ],
            active_signer: 1,
            ..Default::default()
        };
        settings.normalize_signers();
        // 模拟加载期 env 资格（try_load_from 在扁平 + env URL 时置位），
        // apply_signer_env 只有在已具资格时才改写镜像。
        settings.signer_env_selected = true;
        settings.apply_signer_env();
        assert!(settings.signer_env_selected, "env 接管资格应在位");
        assert_eq!(settings.signer_token, "env-token");

        let env_index = settings
            .signers
            .iter()
            .position(|service| service.url.trim() == "https://env.example/sign")
            .expect("列表里要有 env 同址条目");
        let effective = (settings.signer_url.clone(), settings.signer_token.clone());
        let (signers, active) = crate::signers::remove_signer_entry(
            settings.signers.clone(),
            settings.active_signer,
            env_index,
        );
        settings.signers = signers;
        settings.active_signer = active;
        settings.normalize_signers_after_edit(
            (&effective.0, &effective.1),
            Some("https://env.example/sign"),
        );
        assert!(
            !settings.signer_env_selected,
            "删掉生效服务后必须撤销 env 资格"
        );
        assert!(
            settings.signer_env_url.is_empty(),
            "绑定地址也要清空，不能留着一条指向已删服务的记录"
        );

        // 重启：重新补 env，绝不能把已删地址又激活。
        let mut restarted = settings.clone();
        restarted.apply_signer_env();
        assert_ne!(restarted.signer_url, "https://env.example/sign");
        assert!(
            !restarted
                .signers
                .iter()
                .any(|service| service.url.trim() == "https://env.example/sign"),
            "已删服务不应因 env 又出现"
        );
    }

    /// env 生效但不在列表时保存它的 token（PR #348 五轮 L491 的内核语义）：先追加并
    /// 选中该条、再撤销资格归一化，会话与选择落到带新 token 的那台，而不是切回旧服务。
    #[test]
    fn saving_env_signer_token_selects_the_new_entry() {
        let _lock = crate::env_test_lock();
        let _url = RestoredEnv::set("QISHUI_SIGNER_URL", "https://env.example/sign");
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "env-token");

        let mut settings = Settings {
            signers: vec![SignerService {
                url: DEFAULT_SIGNER_URL.into(),
                token: DEFAULT_SIGNER_TOKEN.into(),
            }],
            active_signer: 0,
            ..Default::default()
        };
        settings.normalize_signers();
        settings.signer_env_selected = true;
        settings.apply_signer_env();
        assert_eq!(settings.signer_url, "https://env.example/sign");
        assert!(
            !settings
                .signers
                .iter()
                .any(|service| service.url.trim() == "https://env.example/sign"),
            "env 服务一开始不在列表里"
        );

        // app add_signer 的 edits_effective 分支：追加 → 选中 → 撤资格 → 归一化。
        let token = "new-token".to_string();
        assert_eq!(
            crate::signers::upsert_signer_entry(
                &mut settings.signers,
                "https://env.example/sign",
                &token
            ),
            Ok(crate::signers::UpsertOutcome::Appended)
        );
        let index = settings
            .signers
            .iter()
            .position(|service| service.url.trim() == "https://env.example/sign")
            .expect("刚追加的条目要在列表里");
        settings.active_signer = index;
        settings.clear_signer_env_selection();
        settings.normalize_signers();
        assert_eq!(settings.signer_url, "https://env.example/sign");
        assert_eq!(settings.signer_token, "new-token");
        assert!(!settings.signer_env_selected);
    }

    /// 恢复内置不会再用旧镜像 token 顶回去（PR #348 五轮 L652）：当前生效的内置项
    /// 存过自定义 token（无 env override）时，恢复要把镜像换成出厂 token，而不是把
    /// 刚替换掉的旧 token 当成 override 还原。
    #[test]
    fn restore_builtin_applies_factory_token_over_custom_saved() {
        let mut settings = Settings {
            signers: vec![
                SignerService {
                    url: DEFAULT_SIGNER_URL.into(),
                    token: "custom-token".into(),
                },
                SignerService {
                    url: BUILTIN_COMMUNITY_SIGNER_URL.into(),
                    token: BUILTIN_COMMUNITY_SIGNER_TOKEN.into(),
                },
            ],
            active_signer: 0,
            signer_url: DEFAULT_SIGNER_URL.into(),
            signer_token: "custom-token".into(),
            ..Default::default()
        };
        assert!(settings.restore_builtin_signers());
        assert_eq!(
            settings.signer_token, DEFAULT_SIGNER_TOKEN,
            "恢复后镜像要用出厂 token"
        );
        assert_eq!(settings.signers[0].token, DEFAULT_SIGNER_TOKEN);
    }

    /// 恢复内置保留自定义（非内置）端点上的 env override——该端点不受本动作影响。
    #[test]
    fn restore_builtin_preserves_env_override_on_custom_endpoint() {
        let mut settings = Settings {
            signers: vec![
                SignerService {
                    url: DEFAULT_SIGNER_URL.into(),
                    token: DEFAULT_SIGNER_TOKEN.into(),
                },
                SignerService {
                    url: BUILTIN_COMMUNITY_SIGNER_URL.into(),
                    token: BUILTIN_COMMUNITY_SIGNER_TOKEN.into(),
                },
            ],
            active_signer: 0,
            ..Default::default()
        };
        settings.normalize_signers();
        settings.signer_url = "https://env.example/sign".into();
        settings.signer_token = "env-token".into();
        settings.signer_env_selected = true;
        settings.signer_env_url = "https://env.example/sign".into();

        settings.restore_builtin_signers();
        assert_eq!(settings.signer_url, "https://env.example/sign");
        assert_eq!(settings.signer_token, "env-token");
    }

    /// 旧扁平配置「URL 用默认服务、token 显式留空 + 只给 QISHUI_SIGNER_TOKEN」
    /// （PR #348 三轮审查）：归一化会先给默认条目补出厂 token，env token 的
    /// 补空判定必须看**加载时的原始状态**，否则这个用法第一次启动就失效。
    #[test]
    fn env_token_only_applies_when_file_token_was_empty() {
        let _lock = crate::env_test_lock();
        let _token = RestoredEnv::set("QISHUI_SIGNER_TOKEN", "env-token");
        let _url = RestoredEnv::remove("QISHUI_SIGNER_URL");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"signer_token":""}"#).expect("write");
        let merged = Settings::load_from(&path).merged_with_env();
        assert_eq!(merged.signer_token, "env-token");
        // 文件里显式给过 token：env 不覆盖（文件值优先）。
        let path2 = dir.path().join("explicit.json");
        std::fs::write(&path2, r#"{"signer_token":"saved-token"}"#).expect("write");
        let merged = Settings::load_from(&path2).merged_with_env();
        assert_eq!(merged.signer_token, "saved-token");
    }

    /// 老版本把旧默认地址写进了 config.json，读取时要自动换成当前默认值并落盘。
    #[test]
    fn migrates_legacy_default_signer() {
        let dir = std::env::temp_dir().join(format!("sodam-cfg-legacy-{}", std::process::id()));
        let path = dir.join("config.json");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            &path,
            format!(
                r#"{{"signer_url":"{LEGACY_SIGNER_URL}","signer_token":"{LEGACY_SIGNER_TOKEN}","cookie":"sessionid_ss=x","quality":"lossless"}}"#
            ),
        )
        .expect("write");

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.signer_url, DEFAULT_SIGNER_URL);
        assert_eq!(loaded.signer_token, DEFAULT_SIGNER_TOKEN);
        // 迁移不碰其它字段
        assert_eq!(loaded.cookie, "sessionid_ss=x");
        assert_eq!(loaded.quality, "lossless");

        // 迁移结果要落盘，否则用户看到的配置文件仍是死地址
        let text = std::fs::read_to_string(&path).expect("read back");
        assert!(text.contains(DEFAULT_SIGNER_URL));
        assert!(!text.contains("222.186.10.201"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 用户自己填的实例原样保留；旧地址配自定义 token 时只换地址，不动 token。
    #[test]
    fn keeps_user_supplied_signer() {
        let dir = std::env::temp_dir().join(format!("sodam-cfg-custom-{}", std::process::id()));
        let path = dir.join("config.json");

        let custom = Settings {
            signer_url: "https://signer.example.com:8899/sign".into(),
            signer_token: "my-own-token".into(),
            ..Default::default()
        };
        custom.save_to(&path).expect("save");
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.signer_url, custom.signer_url);
        assert_eq!(loaded.signer_token, custom.signer_token);

        // 旧地址 + 自定义 token：地址迁移，token 保留
        let mixed = Settings {
            signer_url: LEGACY_SIGNER_URL.into(),
            signer_token: "my-own-token".into(),
            ..Default::default()
        };
        mixed.save_to(&path).expect("save");
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.signer_url, DEFAULT_SIGNER_URL);
        assert_eq!(loaded.signer_token, "my-own-token");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 上一版默认地址（明文 HTTP）迁到新的 HTTPS 默认值，token 保持不变并落盘。
    #[test]
    fn migrates_previous_default_signer_to_https() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            format!(
                r#"{{"signer_url":"{PREVIOUS_SIGNER_URL}","signer_token":"{DEFAULT_SIGNER_TOKEN}","cookie":"sessionid_ss=x"}}"#
            ),
        )
        .expect("write");

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.signer_url, DEFAULT_SIGNER_URL);
        assert_eq!(loaded.signer_token, DEFAULT_SIGNER_TOKEN);
        assert_eq!(loaded.cookie, "sessionid_ss=x");

        let text = std::fs::read_to_string(&path).expect("read back");
        assert!(text.contains(DEFAULT_SIGNER_URL));
        assert!(!text.contains(PREVIOUS_SIGNER_URL));
    }

    /// 窗口按钮策略：默认 auto，未知值也回退 auto，老配置缺字段不影响。
    #[test]
    fn titlebar_mode_parses_and_resolves() {
        assert_eq!(TitlebarMode::default(), TitlebarMode::Auto);
        assert_eq!(TitlebarMode::from_key(""), TitlebarMode::Auto);
        assert_eq!(TitlebarMode::from_key("auto"), TitlebarMode::Auto);
        assert_eq!(TitlebarMode::from_key(" ALWAYS "), TitlebarMode::Always);
        assert_eq!(TitlebarMode::from_key("never"), TitlebarMode::Never);
        assert_eq!(TitlebarMode::from_key("nonsense"), TitlebarMode::Auto);

        // auto 跟随桌面：GNOME 这类要求客户端自绘 → 画；Hyprland 这类 → 不画
        assert!(TitlebarMode::Auto.draws_titlebar(true));
        assert!(!TitlebarMode::Auto.draws_titlebar(false));
        // 强制开关覆盖协商结果
        assert!(TitlebarMode::Always.draws_titlebar(false));
        assert!(!TitlebarMode::Never.draws_titlebar(true));

        // 旧配置没有 titlebar 字段时按默认值读出来
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"theme":"dark","language":"zh"}"#).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.titlebar, "");
        assert_eq!(TitlebarMode::from_key(&loaded.titlebar), TitlebarMode::Auto);
    }

    /// 关闭按钮行为：没选过按平台默认，没托盘时绝不收进托盘。
    #[test]
    fn close_action_parses_and_degrades_without_tray() {
        assert_eq!(CloseAction::from_key(""), None);
        assert_eq!(CloseAction::from_key("nonsense"), None);
        assert_eq!(CloseAction::from_key(" ASK "), Some(CloseAction::Ask));
        assert_eq!(CloseAction::from_key("hide"), Some(CloseAction::Hide));
        assert_eq!(CloseAction::from_key("tray"), Some(CloseAction::Hide));
        assert_eq!(CloseAction::from_key("quit"), Some(CloseAction::Quit));
        assert_eq!(CloseAction::from_key("exit"), Some(CloseAction::Quit));

        // 没选过：有托盘沿用「收进托盘」，没托盘直接退出
        assert_eq!(CloseAction::decide("", true), CloseAction::Hide);
        assert_eq!(CloseAction::decide("", false), CloseAction::Quit);

        // 选过就照办；只有「收进托盘」在没有托盘时降级成退出
        assert_eq!(CloseAction::decide("ask", false), CloseAction::Ask);
        assert_eq!(CloseAction::decide("quit", true), CloseAction::Quit);
        assert_eq!(CloseAction::decide("hide", true), CloseAction::Hide);
        assert_eq!(CloseAction::decide("hide", false), CloseAction::Quit);

        // 旧配置没有 close_action 字段时读成空串，走平台默认
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"theme":"dark","language":"zh"}"#).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.close_action, "");
        assert_eq!(
            CloseAction::decide(&loaded.close_action, true),
            CloseAction::Hide
        );
    }

    /// 快捷键：默认值、空串回退、老配置缺字段也能读。
    #[test]
    fn shortcut_defaults_and_fallback() {
        let settings = Settings::default();
        assert_eq!(settings.shortcut_toggle(), DEFAULT_SHORTCUT_TOGGLE);
        assert_eq!(settings.shortcut_previous(), DEFAULT_SHORTCUT_PREVIOUS);
        assert_eq!(settings.shortcut_next(), DEFAULT_SHORTCUT_NEXT);
        assert_eq!(settings.shortcut_volume_up(), DEFAULT_SHORTCUT_VOLUME_UP);
        assert_eq!(
            settings.shortcut_volume_down(),
            DEFAULT_SHORTCUT_VOLUME_DOWN
        );

        let custom = Settings {
            shortcut_toggle: "alt-k".into(),
            // 只有空白也算未设置
            shortcut_previous: "   ".into(),
            ..Default::default()
        };
        assert_eq!(custom.shortcut_toggle(), "alt-k");
        assert_eq!(custom.shortcut_previous(), DEFAULT_SHORTCUT_PREVIOUS);

        // 老配置文件里没有这几个字段
        let parsed: Settings = serde_json::from_str(r#"{"cookie":"x"}"#).expect("老配置应能解析");
        assert_eq!(parsed.shortcut_next(), DEFAULT_SHORTCUT_NEXT);
        assert_eq!(parsed.shortcut_volume_up(), DEFAULT_SHORTCUT_VOLUME_UP);
        assert_eq!(parsed.shortcut_volume_down(), DEFAULT_SHORTCUT_VOLUME_DOWN);
        assert!(parsed.shortcut_toggle.is_empty());
    }

    /// gpui `unparse` 在本机给主修饰键用的拼法（macOS = cmd，Windows = win，其余 = super）。
    fn platform_key() -> &'static str {
        if cfg!(target_os = "macos") {
            "cmd"
        } else if cfg!(target_os = "windows") {
            "win"
        } else {
            "super"
        }
    }

    /// 旧 Display 写下来的符号形式被认出来并改写成规范串；合法写法与认不出的值一概不动。
    #[test]
    fn legacy_display_forms_migrate_and_legal_values_stay() {
        let expected = format!("{}-left", platform_key());
        assert_eq!(
            normalize_legacy_keystroke("⌘←").as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            normalize_legacy_keystroke("^←").as_deref(),
            Some("ctrl-left"),
            "macOS 的 control 曾被写成不带连字符的 ^"
        );
        assert_eq!(
            normalize_legacy_keystroke("ctrl-A").as_deref(),
            Some("ctrl-a"),
            "大写单字符是旧 Display 的产物，本意是 Ctrl+A"
        );
        let expected = format!("{}-shift-i", platform_key());
        assert_eq!(
            normalize_legacy_keystroke("⇧⌘I").as_deref(),
            Some(expected.as_str())
        );

        // 已经是合法写法：不改，用户在配置文件里看到的仍是他写的东西。
        assert_eq!(normalize_legacy_keystroke("ctrl-left"), None);
        assert_eq!(normalize_legacy_keystroke("cmd-left"), None);
        assert_eq!(normalize_legacy_keystroke(""), None);
        // 认不出的符号不猜。
        assert_eq!(normalize_legacy_keystroke("☃"), None);
    }

    /// 启动读到旧格式：改写并回存，用户下次打开配置文件看到的就是真正生效的值。
    #[test]
    fn load_from_migrates_legacy_shortcut_in_place() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"cookie":"x","shortcut_previous":"⌘←"}"#).expect("写入临时配置");
        let expected = format!("{}-left", platform_key());

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.shortcut_previous, expected);
        assert_eq!(loaded.cookie, "x", "迁移不该动别的字段");

        let reread = std::fs::read_to_string(&path).expect("迁移后应回存");
        assert!(
            reread.contains(expected.as_str()),
            "配置文件里应已是规范串：{reread}"
        );
    }

    /// 音质只存意图并记录来源：用户选择落 `user`，推导落 `derived`，缺字段的旧配置读成未知。
    #[test]
    fn quality_setting_records_source_and_preserves_legacy_configs() {
        use crate::quality::{QualityIntent, QualitySource};

        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("config.json");

        let mut settings = Settings::default();
        assert_eq!(settings.quality_source(), QualitySource::Unknown);

        // 用户手动设置音质后记为 User
        settings.set_quality_intent_by_user(&QualityIntent::Tier("lossless".into()));
        assert_eq!(settings.quality_source(), QualitySource::User);
        settings.save_to(&path).expect("save");

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.quality, "lossless");
        assert_eq!(loaded.quality_source(), QualitySource::User);

        // 程序推导设定音质后记为 Derived
        settings.set_quality_intent_with_source(
            &QualityIntent::Tier("highest".into()),
            QualitySource::Derived,
        );
        assert_eq!(settings.quality_source(), QualitySource::Derived);
        settings.save_to(&path).expect("save");

        let loaded_derived = Settings::load_from(&path);
        assert_eq!(loaded_derived.quality, "highest");
        assert_eq!(loaded_derived.quality_source(), QualitySource::Derived);

        // 旧配置里的空串：读成自动，来源为未知，且文件不被无故改写
        std::fs::write(
            &path,
            r#"{"quality":"","login_device_id":"1234567890123456","login_install_id":"123456789012345"}"#,
        )
        .expect("写入旧配置");
        let legacy = Settings::load_from(&path);
        assert_eq!(legacy.quality, "");
        assert_eq!(legacy.quality_intent(), QualityIntent::Auto);
        assert_eq!(legacy.quality_source(), QualitySource::Unknown);
        // #321：签名服务列表的迁移（扁平字段 → 列表 + 内置项）属于「别的迁移」，
        // 会改写文件；但音质相关的旧写法必须原样保留。
        // 落盘内容要按 JSON 看具体值（四审 L2390）：只查 key 在不在，
        // 把 `"quality":"lossless"` 写回去也能过——那就丢了「旧写法原样保留」。
        let rewritten = std::fs::read_to_string(&path).expect("读回");
        let persisted: serde_json::Value =
            serde_json::from_str(&rewritten).expect("落盘是合法 JSON");
        assert_eq!(
            persisted.get("quality").and_then(|value| value.as_str()),
            Some(""),
            "旧写法（空串）原样落盘"
        );
        assert!(
            persisted
                .get("signers")
                .is_some_and(|value| value.is_array()),
            "签名服务列表已迁移落盘"
        );

        // 缺来源字段的具体档位旧配置：正常读取，来源为未知
        std::fs::write(&path, r#"{"quality":"lossless"}"#).expect("写入旧配置");
        let kept = Settings::load_from(&path);
        assert_eq!(kept.quality, "lossless");
        assert_eq!(
            kept.quality_intent(),
            QualityIntent::Tier("lossless".into())
        );
        assert_eq!(kept.quality_source(), QualitySource::Unknown);

        // 包含未知来源字符串的旧配置：容错回退为未知，不破坏整份配置解析
        std::fs::write(
            &path,
            r#"{"quality":"medium","quality_source":"unrecognized"}"#,
        )
        .expect("写入配置");
        let fallback = Settings::load_from(&path);
        assert_eq!(fallback.quality, "medium");
        assert_eq!(fallback.quality_source(), QualitySource::Unknown);
    }

    /// 环境变量注入音质偏好：未手选时覆盖并标记为 Derived；用户手选后不再被覆盖。
    #[test]
    fn env_quality_override_records_derived_source_and_respects_user_choice() {
        use crate::quality::{QualityIntent, QualitySource};

        let _lock = crate::env_test_lock();
        let _guard = crate::EnvGuard::set("SODAM_QUALITY", "lossless");
        let merged = Settings::default().merged_with_env();
        assert_eq!(merged.quality, "lossless");
        assert_eq!(merged.quality_source(), QualitySource::Derived);

        // 用户手选了档位（包括手选「自动」）时，环境变量不能覆盖用户的选择
        let mut user_picked = Settings::default();
        user_picked.set_quality_intent_by_user(&QualityIntent::Auto);
        assert_eq!(user_picked.quality_source(), QualitySource::User);
        let user_merged = user_picked.merged_with_env();
        assert_eq!(user_merged.quality, "auto");
        assert_eq!(user_merged.quality_source(), QualitySource::User);
    }

    /// 显式登出后只停用 Cookie 的环境变量补全，签名地址等其余字段照常补（#192）。
    #[test]
    fn env_fill_can_skip_cookie_only() {
        let _lock = crate::env_test_lock();
        let _cookie_guard = crate::EnvGuard::set(ENV_COOKIE_KEY, "cookie-from-env");
        let _signer_guard = crate::EnvGuard::set("QISHUI_SIGNER_URL", "https://signer.example");
        let _fp_guard = crate::EnvGuard::set("SODA_FP", "fp-from-env");

        // 设备指纹有内置默认值？没有——默认是空串，正好验证「Skip 只跳过
        // Cookie、其余字段照补」。签名服务的 env 补全走 apply_signer_env（另测）。
        let base = Settings::default();

        let skipped = base.clone().fill_empty_from_env(EnvCookieFill::Skip);
        assert!(
            skipped.cookie.is_empty(),
            "登出记号置位时不能用环境变量补 Cookie"
        );
        assert_eq!(skipped.fp, "fp-from-env");

        // 对照：没有记号时照旧补 Cookie，证明跳过不是「环境变量没设」造成的。
        let allowed = base.fill_empty_from_env(EnvCookieFill::Allow);
        assert_eq!(allowed.cookie, "cookie-from-env");
    }

    /// 详细日志：新配置默认关闭，旧配置缺字段也能读。
    #[test]
    fn cover_tint_is_on_for_existing_configs_and_can_be_disabled() {
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert!(old.cover_tint);
        let off: Settings = serde_json::from_str(r#"{"cover_tint":false}"#).unwrap();
        assert!(!off.cover_tint);
    }

    #[test]
    fn detailed_logs_defaults_off_and_reads_old_configs() {
        assert!(!Settings::default().detailed_logs);
        let parsed: Settings = serde_json::from_str(r#"{"cookie":"x"}"#).expect("老配置应能解析");
        assert!(!parsed.detailed_logs);
        let enabled: Settings = serde_json::from_str(r#"{"detailed_logs":true}"#).expect("解析");
        assert!(enabled.detailed_logs);
    }

    /// 三态加载：不存在 / 正常 / 损坏要能区分开，损坏时报错带大致行列（#185）。
    #[test]
    fn try_load_distinguishes_missing_parsed_and_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        assert!(
            matches!(Settings::try_load_from(&path), LoadOutcome::NotFound(_)),
            "文件不存在应为 NotFound"
        );

        std::fs::write(&path, r#"{"cookie":"sessionid_ss=x"}"#).unwrap();
        match Settings::try_load_from(&path) {
            LoadOutcome::Loaded {
                settings,
                needs_write_back,
            } => {
                assert_eq!(settings.cookie, "sessionid_ss=x");
                // 扁平的 signer_url/token 首载会迁移成服务列表，算一次回存。
                assert!(needs_write_back, "签名服务列表迁移后需要回存");
                assert!(!settings.signers.is_empty());
            }
            _ => panic!("合法 JSON 应为 Loaded"),
        }

        std::fs::write(&path, "{oops").unwrap();
        match Settings::try_load_from(&path) {
            LoadOutcome::Corrupt { error } => {
                assert!(error.contains("line"), "损坏提示应带行列位置：{error}");
            }
            _ => panic!("非法 JSON 应为 Corrupt"),
        }
    }

    /// 坏文件：load_from 用默认值继续，磁盘上的坏内容原样保留（绝不覆盖）。
    #[test]
    fn corrupt_file_falls_back_to_defaults_without_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let bad = r#"{"cookie":"sessionid_ss=x""#;
        std::fs::write(&path, bad).unwrap();

        let loaded = Settings::load_from(&path);
        // 坏文件回退默认值继续；默认值经签名服务列表归一化后与加载结果一致（#321）。
        let mut expected = Settings::default();
        expected.normalize_signers();
        expected.normalize_eq();
        assert_eq!(loaded, expected);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            bad,
            "坏文件必须原样保留"
        );
        assert!(
            !settings_backup_path(&path).exists(),
            "没有成功加载就不该产生备份"
        );
    }

    /// 字段级容错：类型不对的字段丢掉补默认值，其它字段（尤其 Cookie 与设备身份）照常生效。
    #[test]
    fn bad_field_type_dropped_without_losing_other_fields() {
        let text = r#"{"cookie":"sessionid_ss=x","device_id":"dev","volume":"loud","detailed_logs":"yes","search_history":"nope","audio_cache_limit_mb":"x"}"#;
        let settings = parse_settings_text(text).expect("字段容错后应能解析");
        assert_eq!(settings.cookie, "sessionid_ss=x");
        assert_eq!(settings.device_id, "dev");
        assert_eq!(settings.volume, 1.0, "类型坏的字段回默认值");
        assert!(!settings.detailed_logs);
        assert!(settings.search_history.is_empty());
        assert_eq!(
            settings.audio_cache_limit_mb,
            crate::cache::DEFAULT_AUDIO_LIMIT_MB
        );

        // 目标类型校验：负数/小数进不了 u64，混型数组进不了 Vec<String>；
        // 两者都不该把整份配置打成损坏，丢掉该字段继续加载。
        let text = r#"{"cookie":"sessionid_ss=x","device_id":"dev","audio_cache_limit_mb":-1}"#;
        let settings = parse_settings_text(text).expect("负数缓存上限应被丢弃而不是整份失败");
        assert_eq!(settings.cookie, "sessionid_ss=x");
        assert_eq!(settings.device_id, "dev");
        assert_eq!(
            settings.audio_cache_limit_mb,
            crate::cache::DEFAULT_AUDIO_LIMIT_MB
        );
        let text = r#"{"cookie":"sessionid_ss=x","search_history":["有效记录",42]}"#;
        let settings = parse_settings_text(text).expect("混型搜索历史应被丢弃而不是整份失败");
        assert_eq!(settings.cookie, "sessionid_ss=x");
        assert!(settings.search_history.is_empty());
    }

    /// 无法识别的播放模式回退列表循环，不连累整份配置解析。
    #[test]
    fn unknown_play_mode_falls_back_to_list_loop() {
        let settings: Settings = serde_json::from_str(r#"{"play_mode":"Ultra"}"#).unwrap();
        assert_eq!(settings.play_mode, crate::queue::PlayMode::ListLoop);
        let shuffle: Settings = serde_json::from_str(r#"{"play_mode":"Shuffle"}"#).unwrap();
        assert_eq!(shuffle.play_mode, crate::queue::PlayMode::Shuffle);
    }

    /// 数值越界：加载路径上就钳制（音量 / 静音前音量 / 缓存上限）。
    #[test]
    fn load_clamps_out_of_range_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"volume":5.0,"volume_before_mute":-1.0,"audio_cache_limit_mb":1}"#,
        )
        .unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.volume, 1.0);
        assert_eq!(loaded.volume_before_mute, 1.0);
        assert_eq!(loaded.audio_cache_limit_mb, 1024);
    }

    /// 备份恢复：主文件坏了、备份可用 → 备份内容可用；坏文件改名保留、原件内容不丢。
    #[test]
    fn corrupt_main_recovers_from_backup_and_quarantines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        std::fs::write(&path, r#"{"cookie":"sessionid_ss=x","theme":"dark"}"#).unwrap();
        let good = parse_settings_text(&std::fs::read_to_string(&path).unwrap()).unwrap();
        write_settings_backup(&path, &good).expect("写备份");

        std::fs::write(&path, "not json at all").unwrap();
        let recovered = load_settings_backup(&path).expect("备份应可读");
        assert_eq!(recovered.cookie, "sessionid_ss=x");
        assert_eq!(recovered.theme, "dark");

        let bad = quarantine_corrupt_file(&path).expect("坏文件应能改名保留");
        assert!(bad.exists(), "坏文件应保留在 {}", bad.display());
        assert!(!path.exists(), "原路径应腾空给恢复内容");
        recovered.save_to(&path).expect("恢复内容写回主文件");
        assert_eq!(Settings::load_from(&path).cookie, "sessionid_ss=x");
        assert_eq!(
            std::fs::read_to_string(&bad).unwrap(),
            "not json at all",
            "坏文件内容应原样保留"
        );
    }

    /// 备份恢复走同一套加载管线：备份里的越界数值同样钳制，
    /// 关闭搜索历史后残留的记录同样清理，不会被原样启用（#185 审计）。
    #[test]
    fn load_for_startup_normalizes_backup_before_recovering() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            settings_backup_path(&path),
            r#"{"cookie":"sessionid_ss=x","volume":5.0,"audio_cache_limit_mb":1,"search_history_enabled":false,"search_history":["stale"],"eq":{"preset":" ROCK ","bands":[0,0,0,0,0,0,0,0,0,0]}}"#,
        )
        .unwrap();
        std::fs::write(&path, "corrupt!").unwrap();

        let load = load_for_startup(&path);
        assert!(
            matches!(
                load.recovery,
                Some(StartupRecovery::RecoveredFromBackup { .. })
            ),
            "备份可用应走恢复分支"
        );
        assert_eq!(load.settings.cookie, "sessionid_ss=x");
        assert_eq!(load.settings.volume, 1.0, "备份里的越界音量要钳制");
        assert_eq!(load.settings.audio_cache_limit_mb, 1024);
        assert!(
            load.settings.search_history.is_empty(),
            "关闭搜索历史后不得残留旧记录"
        );
        assert_eq!(load.settings.eq.preset, "rock", "备份里的 eq 也要归一化");
        assert_eq!(
            load.settings.eq.bands,
            crate::eq::builtin_preset("rock").unwrap().bands
        );
        // 恢复的落盘修正由写队列在后台做（#191）。
        load.write_back
            .expect("备份恢复应欠落盘修正")
            .persist()
            .expect("后台修正应成功");
    }

    /// 读盘阶段不写盘：正常路径只在内存里补身份 / 迁移，备份与回存都等 persist（#191）。
    #[test]
    fn load_for_startup_defers_disk_writes_until_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"cookie":"sessionid_ss=x","theme":"dark"}"#).unwrap();
        let original = std::fs::read(&path).unwrap();

        let load = load_for_startup(&path);
        assert!(load.recovery.is_none());
        assert_eq!(load.settings.cookie, "sessionid_ss=x");
        assert!(!settings_backup_path(&path).exists(), "读盘阶段不得写备份");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "读盘阶段不得改主文件"
        );

        load.write_back
            .expect("正常路径应欠一次备份刷新")
            .persist()
            .expect("后台修正应成功");
        assert!(settings_backup_path(&path).exists(), "回存后应补上备份");
    }

    /// 损坏路径：读盘阶段只算隔离目标，坏文件不动；persist 之后才改名保留并恢复主文件。
    #[test]
    fn load_for_startup_defers_corrupt_quarantine_until_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let backup = Settings {
            cookie: "sessionid_ss=x".into(),
            ..Default::default()
        };
        write_settings_backup(&path, &backup).unwrap();
        std::fs::write(&path, "corrupt!").unwrap();

        let load = load_for_startup(&path);
        let bad_path = match &load.recovery {
            Some(StartupRecovery::RecoveredFromBackup { bad_path }) => bad_path.clone(),
            other => panic!("应走备份恢复分支：{other:?}"),
        };
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "corrupt!",
            "读盘阶段不得动坏文件"
        );
        assert!(!bad_path.exists(), "读盘阶段不得改名");

        load.write_back
            .expect("损坏恢复应欠落盘修正")
            .persist()
            .expect("后台修正应成功");
        assert!(
            bad_path.exists(),
            "persist 后坏文件应保留在 {}",
            bad_path.display()
        );
        assert_eq!(std::fs::read_to_string(&bad_path).unwrap(), "corrupt!");
        assert_eq!(Settings::load_from(&path).cookie, "sessionid_ss=x");
    }

    /// 无备份的损坏：默认值启动，不欠任何写操作，坏文件原样保留。
    #[test]
    fn load_for_startup_defaults_without_scheduling_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "corrupt!").unwrap();

        let load = load_for_startup(&path);
        assert!(
            matches!(
                load.recovery,
                Some(StartupRecovery::FellBackToDefaults { .. })
            ),
            "无备份应回默认值"
        );
        assert!(load.write_back.is_none(), "默认值启动不应安排落盘修正");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "corrupt!",
            "坏文件必须原样保留"
        );
    }

    /// 首启（主文件不存在）必须安排创建配置文件：身份全由环境变量给齐时也要建。
    #[test]
    fn first_run_always_schedules_config_file_creation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let load = load_for_startup(&path);
        assert!(load.first_run, "主文件不存在应标记首启");
        let write_back = load.write_back.expect("首启应安排落盘修正");
        assert!(write_back.save_main, "首启必须创建配置文件");
        write_back.persist().expect("首启落盘应成功");
        assert!(path.exists(), "首启 persist 后应生成配置文件");
    }

    /// 落盘失败只回报错误，不 panic；状态行提示由 UI 侧负责。
    #[test]
    fn startup_write_back_reports_first_error() {
        let dir = tempfile::tempdir().unwrap();
        // 父路径是普通文件：创建目录与写文件都会失败。
        let blocker = dir.path().join("blocked");
        std::fs::write(&blocker, "file").unwrap();
        let write_back = StartupWriteBack {
            path: blocker.join("config.json"),
            settings: Settings::default(),
            quarantine_to: None,
            save_main: false,
            expected: None,
        };
        assert!(
            write_back.persist().is_err(),
            "写不进去应返回错误而不是 panic"
        );
    }

    /// 读盘后、回写前文件被外部改过：放弃覆盖，磁盘上的新内容保持不动。
    #[test]
    fn startup_write_back_skips_when_file_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"cookie":"sessionid_ss=old"}"#).unwrap();

        let load = load_for_startup(&path);
        let write_back = load.write_back.expect("正常路径应欠备份刷新");
        // 模拟外部在首帧后改写了配置（长度不同，指纹必然变化）。
        std::fs::write(&path, r#"{"cookie":"sessionid_ss=definitely-new"}"#).unwrap();
        write_back.persist().expect("指纹不符应安静跳过");

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"cookie":"sessionid_ss=definitely-new"}"#,
            "外部新内容不能被启动快照覆盖"
        );
        assert!(!settings_backup_path(&path).exists(), "跳过时不应刷新备份");
    }

    /// 保存时目标文件已是坏配置：先改名保留原件，再写新内容，用户能找回原文件。
    /// 非 UTF-8 字节与 `null` 这类「读得出但解析不了」的原件同样要被隔离。
    #[test]
    fn save_quarantines_corrupt_target_before_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let settings = Settings {
            cookie: "sessionid_ss=x".into(),
            ..Default::default()
        };

        // 非法字节序列：read_to_string 会失败，但保存前仍要保留原件。
        let bad_bytes = [0xFF, 0xFE, b'{'];
        std::fs::write(&path, bad_bytes).unwrap();
        settings.save_to(&path).expect("保存应成功");
        assert_eq!(Settings::load_from(&path).cookie, "sessionid_ss=x");
        let quarantined: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".json.bad-"))
            .collect();
        assert_eq!(quarantined.len(), 1, "非 UTF-8 原件应被保留一份");
        assert_eq!(
            std::fs::read(quarantined[0].path()).unwrap(),
            bad_bytes,
            "坏原件内容应原样保留"
        );
        std::fs::remove_file(quarantined[0].path()).unwrap();

        // `null`：语法合法但解析不了配置，同样不许盲覆盖。
        std::fs::write(&path, "null").unwrap();
        settings.save_to(&path).expect("保存应成功");
        let quarantined: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".json.bad-"))
            .collect();
        assert_eq!(quarantined.len(), 1, "null 原件应被保留一份");
        assert_eq!(
            std::fs::read_to_string(quarantined[0].path()).unwrap(),
            "null"
        );
    }

    /// 慢盘调试开关只认正整数毫秒，其它写法一律当没设（#197）。
    #[cfg(debug_assertions)]
    #[test]
    fn slow_save_delay_parsing() {
        assert_eq!(Settings::debug_slow_save_delay(None), None);
        assert_eq!(Settings::debug_slow_save_delay(Some("")), None);
        assert_eq!(Settings::debug_slow_save_delay(Some("0")), None);
        assert_eq!(Settings::debug_slow_save_delay(Some("-5")), None);
        assert_eq!(Settings::debug_slow_save_delay(Some("abc")), None);
        assert_eq!(
            Settings::debug_slow_save_delay(Some(" 250 ")),
            Some(std::time::Duration::from_millis(250))
        );
    }

    /// 登出写盘：盘上身份没变才清 Cookie；换了人不许覆盖，别的字段要留住（#197）。
    #[test]
    fn logout_save_clears_cookie_only_for_the_same_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let signed_in = Settings {
            cookie: "sessionid_ss=a".into(),
            theme: "dark".into(),
            ..Settings::default()
        };
        signed_in.save_to(&path).expect("保存应成功");

        let snapshot = signed_in.clone();

        // 盘上还是 A：清掉 Cookie 写回，主题这类别的字段原样留住。
        assert!(snapshot
            .save_signed_out_to(&path, "sessionid_ss=a")
            .unwrap());
        let disk = settings_on_disk(&path);
        assert_eq!(disk.cookie, "");
        assert_eq!(disk.theme, "dark");

        // 盘上换成 B：旧结果不许把新身份盖回去。
        let other = Settings {
            cookie: "sessionid_ss=b".into(),
            ..Settings::default()
        };
        other.save_to(&path).expect("保存应成功");
        assert!(!snapshot
            .save_signed_out_to(&path, "sessionid_ss=a")
            .unwrap());
        assert_eq!(settings_on_disk(&path).cookie, "sessionid_ss=b");

        // 盘上没有 Cookie（内存身份来自环境变量补全）：主文件不用改，
        // 但备份里留着的旧 Cookie 必须一起刷掉，免得以后从备份恢复出账号。
        std::fs::write(
            settings_backup_path(&path),
            serde_json::to_vec_pretty(&signed_in).unwrap(),
        )
        .unwrap();
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&Settings::default()).unwrap(),
        )
        .unwrap();
        assert!(snapshot
            .save_signed_out_to(&path, "sessionid_ss=a")
            .unwrap());
        assert_eq!(settings_on_disk(&path).cookie, "");
        assert_eq!(settings_on_disk(&settings_backup_path(&path)).cookie, "");
    }

    /// 备份刷新失败时的兜底：带 Cookie 的旧备份删掉，空 Cookie 的备份留着（#197）。
    #[test]
    fn stale_backup_with_cookie_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let backup = settings_backup_path(&path);
        let signed_in = Settings {
            cookie: "sessionid_ss=a".into(),
            ..Settings::default()
        };
        std::fs::write(&backup, serde_json::to_vec_pretty(&signed_in).unwrap()).unwrap();
        Settings::drop_stale_backup_cookie(&path);
        assert!(!backup.exists(), "带 Cookie 的旧备份应被删掉");

        std::fs::write(
            &backup,
            serde_json::to_vec_pretty(&Settings::default()).unwrap(),
        )
        .unwrap();
        Settings::drop_stale_backup_cookie(&path);
        assert!(backup.exists(), "空 Cookie 的备份不用删");

        // 备份被占成目录、读不出来：不 panic，删不掉就留着。
        let unreadable = dir.path().join("unreadable-config.json");
        let unreadable_backup = settings_backup_path(&unreadable);
        std::fs::create_dir_all(&unreadable_backup).unwrap();
        Settings::drop_stale_backup_cookie(&unreadable);
        assert!(unreadable_backup.exists(), "读不出又删不掉的备份保持原样");
    }

    /// 会话输入之外的字段，改了都不重建会话。
    ///
    /// 解构不写 `..`：`Settings` 加字段而这里不表态，这个用例编译不过；
    /// 每个绑定又必须在下面某一个「改一下」里用上，漏一条 `-D warnings` 就拦下了。
    #[test]
    fn only_session_inputs_force_a_rebuild() {
        let base = Settings::default();
        let Settings {
            signer_url,
            signer_token,
            cookie,
            device_id,
            iid,
            fp,
            login_device_id,
            login_install_id,
            quality,
            quality_source,
            // 音频输出配置重建输出并从原位置续播，不重建会话。
            audio_backend: _,
            audio_sample_rate: _,
            volume,
            volume_before_mute,
            play_mode,
            audio_cache_limit_mb,
            search_history_enabled,
            search_history,
            mode_clicks,
            theme,
            cover_tint,
            language,
            titlebar,
            close_action,
            shortcut_toggle,
            shortcut_previous,
            shortcut_next,
            shortcut_volume_up,
            shortcut_volume_down,
            detailed_logs,
            eq,
            // 签名服务列表/下标/环境变量资格都不算会话输入（会话只持激活那一对）。
            signers: _,
            active_signer: _,
            flat_signer_config: _,
            flat_signer_token_was_empty: _,
            signer_active_dropped: _,
            flat_signer_url_rejected: _,
            signer_env_selected: _,
            signer_env_url: _,
            signer_env_destination_unknown: _,
            cookie_from_env,
        } = &base;

        // 拿默认设置、只改一处；另外确认「这个字段改完设置真的变了」，
        // 免得某天把某个闭包改成空操作、用例还照样绿。
        fn changed(
            name: &'static str,
            apply: impl FnOnce(&mut Settings),
        ) -> (&'static str, Settings) {
            let mut settings = Settings::default();
            apply(&mut settings);
            assert_ne!(settings, Settings::default(), "{name}：这个改法没改到东西");
            (name, settings)
        }

        let cases = vec![
            changed("signer_url", |s| s.signer_url = format!("{signer_url}x")),
            changed("signer_token", |s| {
                s.signer_token = format!("{signer_token}x")
            }),
            changed("cookie", |s| s.cookie = format!("{cookie}x")),
            changed("device_id", |s| s.device_id = format!("{device_id}x")),
            changed("iid", |s| s.iid = format!("{iid}x")),
            changed("fp", |s| s.fp = format!("{fp}x")),
            changed("login_device_id", |s| {
                s.login_device_id = format!("{login_device_id}x")
            }),
            changed("login_install_id", |s| {
                s.login_install_id = format!("{login_install_id}x")
            }),
            changed("quality", |s| s.quality = format!("{quality}x")),
            changed("quality_source", |s| {
                s.quality_source = match quality_source {
                    crate::quality::QualitySource::User => crate::quality::QualitySource::Derived,
                    _ => crate::quality::QualitySource::User,
                };
            }),
            changed("volume", |s| s.volume = volume + 0.25),
            changed("volume_before_mute", |s| {
                s.volume_before_mute = volume_before_mute + 0.25
            }),
            changed("play_mode", |s| {
                s.play_mode = match play_mode {
                    crate::queue::PlayMode::ListLoop => crate::queue::PlayMode::Shuffle,
                    _ => crate::queue::PlayMode::ListLoop,
                };
            }),
            changed("audio_cache_limit_mb", |s| {
                s.audio_cache_limit_mb = audio_cache_limit_mb + 1
            }),
            changed("search_history_enabled", |s| {
                s.search_history_enabled = !search_history_enabled
            }),
            changed("search_history", |s| {
                s.search_history = vec![format!("{}x", search_history.len())]
            }),
            changed("mode_clicks", |s| {
                s.mode_clicks
                    .insert("fresh".into(), mode_clicks.len() as u64 + 1);
            }),
            changed("theme", |s| s.theme = format!("{theme}light")),
            changed("cover_tint", |s| s.cover_tint = !cover_tint),
            changed("language", |s| s.language = format!("{language}en")),
            changed("titlebar", |s| s.titlebar = format!("{titlebar}always")),
            changed("close_action", |s| {
                s.close_action = format!("{close_action}quit")
            }),
            changed("shortcut_toggle", |s| {
                s.shortcut_toggle = format!("{shortcut_toggle}space")
            }),
            changed("shortcut_previous", |s| {
                s.shortcut_previous = format!("{shortcut_previous}left")
            }),
            changed("shortcut_next", |s| {
                s.shortcut_next = format!("{shortcut_next}right")
            }),
            changed("shortcut_volume_up", |s| {
                s.shortcut_volume_up = format!("{shortcut_volume_up}up")
            }),
            changed("shortcut_volume_down", |s| {
                s.shortcut_volume_down = format!("{shortcut_volume_down}down")
            }),
            changed("detailed_logs", |s| {
                s.detailed_logs = !*detailed_logs;
            }),
            changed("eq", |s| s.eq.enabled = !eq.enabled),
            changed("cookie_from_env", |s| {
                s.cookie_from_env = !*cookie_from_env;
            }),
        ];

        let session_fields = [
            "signer_url",
            "signer_token",
            "cookie",
            "device_id",
            "iid",
            "fp",
            "login_device_id",
            "login_install_id",
            "quality",
            "quality_source",
        ];
        for (name, settings) in &cases {
            let differs = settings.session_inputs_differ(&base);
            assert_eq!(
                differs,
                session_fields.contains(name),
                "{name} 算不算会话输入，与分类表对不上"
            );
        }
        // 只改即时生效的字段：会话输入一个都不变。
        let live_only = Settings {
            volume: 0.1,
            theme: "light".into(),
            search_history: vec!["周杰伦".into()],
            detailed_logs: true,
            eq: crate::eq::EqSettings {
                enabled: true,
                ..Default::default()
            },
            ..Settings::default()
        };
        assert_eq!(
            live_only.session_inputs(),
            base.session_inputs(),
            "音量/主题/搜索历史/详细日志/EQ 都进不了会话输入"
        );
    }

    /// 写盘失败时 Cookie 不进内存：会话不能半登录。
    #[test]
    fn failed_login_write_keeps_cookie_out_of_memory() {
        let dir = tempfile::tempdir().unwrap();
        // 父路径被占成普通文件：建不了目录，落盘必失败。
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let path = blocker.join("config.json");

        let mut settings = Settings::default();
        let before = settings.clone();
        assert!(
            settings
                .apply_login_cookie_to(&path, "sessionid_ss=new")
                .is_err(),
            "写不进去就得报错"
        );
        assert_eq!(settings, before, "写盘失败时内存里的设置一点都不动");
        assert!(!settings.session_inputs().has_cookie(), "Cookie 不许进内存");
        assert!(!crate::session::Session::new(&settings).has_cookie());
    }

    /// 登录轮询期间改过主题：登录写回之后主题还是新值。
    ///
    /// 写回的是内存里当前那份设置，不是登录开始那一刻的旧快照，所以这期间改的
    /// 主题、详细日志不会被盖掉。
    #[test]
    fn login_write_back_keeps_theme_changed_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut settings = Settings::default();
        settings.save_to(&path).unwrap();

        // 登录轮询开始时的那份设置，留作对照
        let login_start = settings.clone();

        // 轮询期间，内存里把主题、详细日志改了
        settings.theme = "light".into();
        settings.detailed_logs = true;

        settings
            .apply_login_cookie_to(&path, "sessionid_ss=x")
            .unwrap();

        let reloaded = settings_on_disk(&path);
        assert_eq!(reloaded.cookie, "sessionid_ss=x");
        assert_ne!(
            reloaded.theme, login_start.theme,
            "写回的是当前设置，不是登录开始时那份旧快照"
        );
        assert_eq!(reloaded.theme, "light");
        assert!(reloaded.detailed_logs);
    }

    /// 排队落盘不写回旧 Cookie：盘上刚登出（Cookie 空），队列里还攒着登出前的快照。
    #[test]
    fn queued_save_never_writes_a_stale_cookie_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let on_disk = Settings {
            cookie: "sessionid_ss=old".into(),
            ..Settings::default()
        };
        on_disk.save_to(&path).unwrap();

        // 登出：盘上 Cookie 清掉。
        let mut signed_out = on_disk.clone();
        signed_out.cookie.clear();
        assert!(
            signed_out
                .save_signed_out_to(&path, "sessionid_ss=old")
                .unwrap(),
            "盘上还是旧身份，登出该真的摘掉 Cookie"
        );

        // 界面在登出前拍的快照：Cookie 还是旧的，音量也改了。
        let mut stale = on_disk.clone();
        stale.set_volume(0.3);
        stale.save_queued_to(&path).unwrap();

        let reloaded = settings_on_disk(&path);
        assert_eq!(reloaded.cookie, "", "旧 Cookie 不许写回盘");
        assert!((reloaded.volume - 0.3).abs() < f32::EPSILON, "别的字段照写");
    }

    /// 排队落盘不盖掉刚写进去的新 Cookie（登录那次是界面线程当场写盘的）。
    #[test]
    fn queued_save_keeps_the_cookie_that_login_just_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let before_login = Settings::default();
        before_login.save_to(&path).unwrap();

        let mut login = before_login.clone();
        login
            .apply_login_cookie_to(&path, "sessionid_ss=new")
            .unwrap();

        let mut stale = before_login.clone();
        stale.set_volume(0.25);
        stale.save_queued_to(&path).unwrap();

        let reloaded = settings_on_disk(&path);
        assert_eq!(reloaded.cookie, "sessionid_ss=new");
        assert!((reloaded.volume - 0.25).abs() < f32::EPSILON);
    }

    /// 环境变量来的 Cookie 与签名密码（用例常量）。
    const ENV_COOKIE_VALUE: &str = "sessionid_ss=from-env-file";
    const ENV_SIGNER_TOKEN_VALUE: &str = "token-from-env-file";
    /// 扫码登录真拿到的 Cookie：这个该存。
    const LOGIN_COOKIE: &str = "sessionid_ss=real-login";

    /// 一份「凭据全来自环境变量」的设置：Cookie 由 `SODA_COOKIE` 补，签名 token 由
    /// `QISHUI_SIGNER_TOKEN` 补。
    ///
    /// 先用一份旧扁平配置喂 `try_load_from`：只有这种文件才认 `QISHUI_SIGNER_TOKEN`
    /// （见 [`Settings::apply_signer_env`] 的资格门禁），跟真机上的老配置一样。
    fn settings_with_credentials_from_env(dir: &Path) -> Settings {
        let sample = dir.join("config.sample.json");
        std::fs::write(
            &sample,
            r#"{
                "signer_url": "https://signer.example/sign",
                "signer_token": "",
                "device_id": "dev",
                "iid": "iid",
                "fp": "fp"
            }"#,
        )
        .unwrap();
        let settings = match Settings::try_load_from(&sample) {
            LoadOutcome::Loaded { settings, .. } => settings,
            other => panic!("样例配置应当能正常读出来，实际是 {other:?}"),
        };
        let mut settings = settings.fill_empty_from_env(EnvCookieFill::Allow);
        settings.apply_signer_env();
        assert_eq!(
            settings.cookie, ENV_COOKIE_VALUE,
            "前提：Cookie 确实是从环境变量补进来的"
        );
        assert!(
            settings.cookie_from_env,
            "前提：补进来的 Cookie 要带上「来自环境变量」的标记"
        );
        assert_eq!(
            settings.signer_token, ENV_SIGNER_TOKEN_VALUE,
            "前提：签名 token 确实是从环境变量补进来的"
        );
        settings
    }

    /// 存配置文件的六个入口：每个写一次临时文件，读回来断言三件事。
    ///
    /// 数的是「内容进配置文件」的路，不是函数个数：排队写、登出、首启回存、
    /// 备份、登录写回各算一条，`save_to` 自己一条。
    #[derive(Clone, Copy)]
    enum SaveEntry {
        SaveTo,
        SaveQueued,
        /// 登出：先往盘上放一份再摘 Cookie。
        ///
        /// 已登录那份走「盘上有身份」的主路（真去清 Cookie、重写主文件）；
        /// 凭据来自环境变量那份的盘上本来就没 Cookie，走早退分支，只刷备份。
        SignedOut,
        StartupWriteBack,
        SettingsBackup,
        LoginCookie,
    }

    impl SaveEntry {
        const ALL: [Self; 6] = [
            Self::SaveTo,
            Self::SaveQueued,
            Self::SignedOut,
            Self::StartupWriteBack,
            Self::SettingsBackup,
            Self::LoginCookie,
        ];

        fn label(self) -> &'static str {
            match self {
                Self::SaveTo => "save_to",
                Self::SaveQueued => "save_queued_to",
                Self::SignedOut => "save_signed_out_to",
                Self::StartupWriteBack => "启动回存 persist",
                Self::SettingsBackup => "write_settings_backup",
                Self::LoginCookie => "apply_login_cookie_to",
            }
        }

        /// 走这个入口写一次。
        fn write(self, settings: &Settings, path: &Path) {
            match self {
                Self::SaveTo => settings.save_to(path).unwrap(),
                Self::SaveQueued => settings.save_queued_to(path).unwrap(),
                Self::SignedOut => {
                    // 登出按「盘上那份」摘 Cookie，先让盘上有份配置。
                    settings.save_to(path).unwrap();
                    settings.save_signed_out_to(path, &settings.cookie).unwrap();
                }
                Self::StartupWriteBack => StartupWriteBack {
                    path: path.to_path_buf(),
                    settings: settings.clone(),
                    quarantine_to: None,
                    save_main: true,
                    expected: crate::config_watch::fingerprint(path),
                }
                .persist()
                .unwrap(),
                Self::SettingsBackup => write_settings_backup(path, settings).unwrap(),
                Self::LoginCookie => {
                    let mut copy = settings.clone();
                    copy.apply_login_cookie_to(path, LOGIN_COOKIE).unwrap();
                }
            }
        }

        /// 这个入口往哪个文件里写（备份入口写的是 `.json.bak`）。
        fn written(self, path: &Path) -> PathBuf {
            match self {
                Self::SettingsBackup => settings_backup_path(path),
                _ => path.to_path_buf(),
            }
        }

        /// 这个入口写完之后，正常登录的那枚 Cookie 还在不在。
        ///
        /// 登出那条就是来摘 Cookie 的，它清掉才是对的。
        fn keeps_login_cookie(self) -> bool {
            !matches!(self, Self::SignedOut)
        }
    }

    /// 六个存文件入口各写一次临时文件，读回来断言三件事：
    /// 没有环境变量来的 Cookie、没有环境变量来的签名密码、正常登录的 Cookie 还在。
    #[test]
    fn every_save_entry_keeps_env_credentials_off_disk() {
        let _lock = crate::env_test_lock();
        let _cookie_guard = crate::EnvGuard::set(ENV_COOKIE_KEY, ENV_COOKIE_VALUE);
        let _token_guard = crate::EnvGuard::set("QISHUI_SIGNER_TOKEN", ENV_SIGNER_TOKEN_VALUE);

        let seed = tempfile::tempdir().unwrap();
        let from_env = settings_with_credentials_from_env(seed.path());
        let logged_in = Settings {
            cookie: LOGIN_COOKIE.to_string(),
            ..Settings::default()
        };

        for entry in SaveEntry::ALL {
            // ① 凭据来自环境变量：一个都不许落盘。
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            entry.write(&from_env, &path);
            let raw = std::fs::read_to_string(entry.written(&path)).unwrap();
            assert!(
                !raw.contains(ENV_COOKIE_VALUE),
                "{}：环境变量来的 Cookie 写进文件了",
                entry.label()
            );
            assert!(
                !raw.contains(ENV_SIGNER_TOKEN_VALUE),
                "{}：环境变量来的签名密码写进文件了",
                entry.label()
            );
            // 标记本身也不落盘：下次启动重新按环境变量补。
            assert!(
                !raw.contains("cookie_from_env"),
                "{}：「Cookie 来自环境变量」这个标记不该进文件",
                entry.label()
            );

            // ② 扫码登录真拿到的 Cookie：该存的要存下来。
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            entry.write(&logged_in, &path);
            let on_disk = settings_on_disk(&entry.written(&path));
            if entry.keeps_login_cookie() {
                assert_eq!(
                    on_disk.cookie,
                    LOGIN_COOKIE,
                    "{}：正常登录的 Cookie 被误清了",
                    entry.label()
                );
            } else {
                assert!(
                    on_disk.cookie.is_empty(),
                    "{}：登出这条路本来就该把 Cookie 摘掉",
                    entry.label()
                );
            }
        }
    }

    /// 首启现场：`SODA_COOKIE=... sodam` 启动、配置文件还不存在，第一次运行
    /// 就要回存——回存的内容不能带上这枚 Cookie。
    #[test]
    fn first_run_write_back_keeps_env_cookie_out_of_the_file() {
        let _lock = crate::env_test_lock();
        let _guard = crate::EnvGuard::set(ENV_COOKIE_KEY, ENV_COOKIE_VALUE);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let startup = load_for_startup(&path);
        assert!(startup.first_run, "配置文件不存在就是首次运行");
        // 界面线程这一步：`Root::new` 拿合并过环境变量的这份设置。
        let merged = startup.settings.clone().merged_with_env();
        assert_eq!(
            merged.cookie, ENV_COOKIE_VALUE,
            "内存里的身份确实来自环境变量"
        );

        let mut write_back = startup.write_back.expect("首启要回存主文件");
        // 旧行为就是把合并后的这份设置原样写出去。
        write_back.adopt_settings(merged);
        write_back.persist().unwrap();

        let on_disk = settings_on_disk(&path);
        assert!(
            on_disk.cookie.is_empty(),
            "首启回存不许把环境变量来的 Cookie 写进配置文件"
        );
    }

    /// 非对象 `eq`（null / 字符串 / 数组 / 数字 / 布尔）整段丢掉，Cookie 与设备身份保留。
    #[test]
    fn non_object_eq_is_dropped_without_losing_identity() {
        for bad in [
            serde_json::json!(null),
            serde_json::json!("flat"),
            serde_json::json!([]),
            serde_json::json!(1),
            serde_json::json!(true),
        ] {
            let mut value = serde_json::json!({
                "cookie": "sessionid_ss=x",
                "device_id": "dev",
                "eq": bad,
            });
            let dropped = sanitize_config_value(&mut value);
            assert_eq!(dropped, vec!["eq".to_string()]);
            assert!(value.get("eq").is_none());
            assert_eq!(value["cookie"].as_str(), Some("sessionid_ss=x"));
            assert_eq!(value["device_id"].as_str(), Some("dev"));
        }

        let text = r#"{"cookie":"sessionid_ss=x","device_id":"dev","eq":null}"#;
        let settings = parse_settings_text(text).expect("非对象 eq 应被丢弃而不是整份失败");
        assert_eq!(settings.cookie, "sessionid_ss=x");
        assert_eq!(settings.device_id, "dev");
        assert_eq!(settings.eq, crate::eq::EqSettings::default());
    }

    /// `eq` 对象里的坏字段宽松修复，好的自定义预设保留。
    #[test]
    fn eq_object_bad_fields_are_repaired_and_good_presets_kept() {
        let text = r#"{
            "cookie": "sessionid_ss=x",
            "device_id": "dev",
            "eq": {
                "enabled": "yes",
                "preset": 123,
                "bands": "oops",
                "custom_presets": [
                    {"id": 7, "name": "  Good  ", "bands": [1, 2.25, "x", null, 99, -99]},
                    {"id": "bad", "name": "skip"},
                    {"id": 8, "name": 42, "bands": [0.5]},
                    "not-an-object"
                ],
                "next_custom_id": -1,
                "unknown": true
            }
        }"#;
        let settings = parse_settings_text(text).expect("对象内坏字段应宽松修复");
        assert_eq!(settings.cookie, "sessionid_ss=x");
        assert_eq!(settings.device_id, "dev");
        assert!(!settings.eq.enabled);
        assert_eq!(settings.eq.preset, "custom");
        assert_eq!(settings.eq.bands, crate::eq::BandGains::default());
        assert_eq!(settings.eq.custom_presets.len(), 2);
        assert_eq!(settings.eq.custom_presets[0].id, 7);
        assert_eq!(
            settings.eq.custom_presets[0].name.as_deref(),
            Some("  Good  ")
        );
        assert_eq!(
            settings.eq.custom_presets[0].bands,
            crate::eq::BandGains([1.0, 2.5, 0.0, 0.0, 12.0, -12.0, 0.0, 0.0, 0.0, 0.0])
        );
        assert_eq!(settings.eq.custom_presets[1].id, 8);
        assert_eq!(settings.eq.custom_presets[1].name, None);
        assert_eq!(
            settings.eq.custom_presets[1].bands,
            crate::eq::BandGains([0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])
        );
        assert_eq!(settings.eq.next_custom_id, 1);
    }

    /// 缺 `eq`、`eq: {}`、未知字段都回默认关闭且平直。
    #[test]
    fn eq_defaults_and_empty_object() {
        let missing: Settings = serde_json::from_str(r#"{"cookie":"sessionid_ss=x"}"#).unwrap();
        assert_eq!(missing.eq, crate::eq::EqSettings::default());
        let empty: Settings = serde_json::from_str(r#"{"eq":{}}"#).unwrap();
        assert_eq!(empty.eq, crate::eq::EqSettings::default());
        let unknown: Settings = serde_json::from_str(r#"{"eq":{"unknown":true}}"#).unwrap();
        assert_eq!(unknown.eq, crate::eq::EqSettings::default());
    }

    #[test]
    fn try_load_from_not_found_returns_default_eq() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        match Settings::try_load_from(&path) {
            LoadOutcome::NotFound(settings) => {
                assert_eq!(settings.eq, crate::eq::EqSettings::default());
            }
            other => panic!("不存在的文件应为 NotFound：{other:?}"),
        }
    }

    /// 六个写盘入口都要把未归一化的 `eq` 归一后再写。
    #[test]
    fn every_save_entry_normalizes_eq() {
        let mut settings = Settings::default();
        settings.eq.enabled = true;
        settings.eq.preset = " ROCK ".into();
        settings.eq.bands = crate::eq::BandGains::default();
        settings.eq.custom_presets = vec![crate::eq::CustomPreset {
            id: 3,
            name: Some("  My Preset  ".into()),
            bands: crate::eq::BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
        }];
        settings.eq.next_custom_id = 0;

        let mut expected = settings.eq.clone();
        crate::eq::normalize_eq(&mut expected);
        assert_eq!(expected.preset, "rock");
        assert_eq!(expected.next_custom_id, 4);

        for entry in SaveEntry::ALL {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            entry.write(&settings, &path);
            let on_disk = settings_on_disk(&entry.written(&path));
            assert_eq!(
                on_disk.eq,
                expected,
                "{}：写盘入口没有归一化 eq",
                entry.label()
            );
        }
    }

    /// `normalize_eq` 的改动不计入 `needs_write_back`，避免热重载写盘循环。
    #[test]
    fn normalize_eq_does_not_count_as_write_back() {
        let _lock = crate::env_test_lock();
        let _url = RestoredEnv::remove("QISHUI_SIGNER_URL");
        let _token = RestoredEnv::remove("QISHUI_SIGNER_TOKEN");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let mut settings = Settings::default();
        settings.normalize_signers();
        settings.eq.preset = " ROCK ".into();
        settings.eq.bands = crate::eq::BandGains::default();
        std::fs::write(&path, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

        match Settings::try_load_from(&path) {
            LoadOutcome::Loaded {
                settings,
                needs_write_back,
            } => {
                assert_eq!(settings.eq.preset, "rock");
                assert_eq!(
                    settings.eq.bands,
                    crate::eq::builtin_preset("rock").unwrap().bands
                );
                assert!(!needs_write_back, "eq 归一化不应触发写回");
            }
            other => panic!("应为 Loaded：{other:?}"),
        }
    }

    #[test]
    fn load_from_normalizes_eq() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut settings = Settings::default();
        settings.normalize_signers();
        settings.eq.preset = " ROCK ".into();
        std::fs::write(&path, serde_json::to_string_pretty(&settings).unwrap()).unwrap();

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.eq.preset, "rock");
        assert_eq!(
            loaded.eq.bands,
            crate::eq::builtin_preset("rock").unwrap().bands
        );
    }

    #[test]
    fn load_settings_backup_normalizes_eq() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut settings = Settings::default();
        settings.normalize_signers();
        settings.eq.preset = " ROCK ".into();
        std::fs::write(
            settings_backup_path(&path),
            serde_json::to_string_pretty(&settings).unwrap(),
        )
        .unwrap();

        let backup = load_settings_backup(&path).expect("备份应可读");
        assert_eq!(backup.eq.preset, "rock");
        assert_eq!(
            backup.eq.bands,
            crate::eq::builtin_preset("rock").unwrap().bands
        );
    }

    #[test]
    fn login_write_back_normalizes_eq_in_memory_and_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut settings = Settings::default();
        settings.eq.preset = " ROCK ".into();
        settings.eq.bands = crate::eq::BandGains::default();
        settings
            .apply_login_cookie_to(&path, "sessionid_ss=x")
            .unwrap();
        assert_eq!(settings.eq.preset, "rock");
        assert_eq!(
            settings.eq.bands,
            crate::eq::builtin_preset("rock").unwrap().bands
        );
        let on_disk = settings_on_disk(&path);
        assert_eq!(on_disk.eq, settings.eq);
    }

    #[test]
    fn persisted_snapshot_normalizes_eq() {
        let mut settings = Settings::default();
        settings.eq.preset = " ROCK ".into();
        let snapshot = settings.persisted_snapshot();
        assert_eq!(snapshot.eq.preset, "rock");
        assert_eq!(
            snapshot.eq.bands,
            crate::eq::builtin_preset("rock").unwrap().bands
        );
    }

    #[test]
    fn logout_and_login_write_back_preserve_eq() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut settings = Settings {
            cookie: "sessionid_ss=old".into(),
            ..Settings::default()
        };
        settings.eq.enabled = true;
        settings.eq.preset = "rock".into();
        settings.eq.bands = crate::eq::builtin_preset("rock").unwrap().bands;
        settings.eq.custom_presets.push(crate::eq::CustomPreset {
            id: 1,
            name: Some("My Curve".into()),
            bands: crate::eq::BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
        });
        settings.eq.next_custom_id = 2;
        settings.save_to(&path).unwrap();

        assert!(settings
            .save_signed_out_to(&path, "sessionid_ss=old")
            .unwrap());
        let signed_out = settings_on_disk(&path);
        assert_eq!(signed_out.cookie, "");
        assert_eq!(signed_out.eq, settings.eq);

        settings
            .apply_login_cookie_to(&path, "sessionid_ss=new")
            .unwrap();
        let signed_in = settings_on_disk(&path);
        assert_eq!(signed_in.cookie, "sessionid_ss=new");
        assert_eq!(signed_in.eq, settings.eq);
    }

    /// 直接读盘上 JSON，绕开环境变量补全，免得用例受外部影响。
    fn settings_on_disk(path: &std::path::Path) -> Settings {
        let raw = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&raw).unwrap()
    }
}
