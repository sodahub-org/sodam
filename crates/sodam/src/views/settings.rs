//! 右侧内容区路由与共享列表组件。

use super::*;
use crate::app::{SettingsSelect, SettingsTab};
use crate::ui::i18n::Language;
use crate::ui::text_field::TextField;
use sodam_core::cache::{CacheUsageSummary, MaintenanceMark};
use sodam_core::config::CloseAction;
#[cfg(target_os = "linux")]
use sodam_core::config::TitlebarMode;
use std::sync::Arc;

/// 字节 → 人类可读（KB / MB / GB）。
fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if value >= KB * KB * KB {
        format!("{:.2} GB", value / (KB * KB * KB))
    } else if value >= KB * KB {
        format!("{:.1} MB", value / (KB * KB))
    } else if value >= KB {
        format!("{:.0} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 缓存用量那一行：读全了写「共」，读不全写「至少」，整棵树读不到的那段写「读不到」。
///
/// 只有一棵读不到、另一棵是空的时候没有总数可写，只报读得到的那棵。
fn cache_usage_line(language: Language, usage: CacheUsageSummary) -> String {
    let total = usage.total_bytes();
    let incomplete = usage.incomplete();
    let audio_hidden = usage.audio.unreadable();
    let covers_hidden = usage.covers.unreadable();
    if audio_hidden && covers_hidden {
        return language
            .text("暂时读不到缓存占用，稍后会自动重试")
            .to_string();
    }
    if audio_hidden {
        return if total == 0 {
            language.textf(
                "歌曲读不到（封面 {} 张 {}）",
                &[
                    usage.covers.files.to_string(),
                    human_bytes(usage.covers.bytes),
                ],
            )
        } else {
            language.textf(
                "至少 {}（歌曲读不到 / 封面 {} 张 {}）",
                &[
                    human_bytes(total),
                    usage.covers.files.to_string(),
                    human_bytes(usage.covers.bytes),
                ],
            )
        };
    }
    if covers_hidden {
        return if total == 0 {
            language.textf(
                "歌曲 {} 首 {}（封面读不到）",
                &[
                    usage.audio.songs.to_string(),
                    human_bytes(usage.audio.bytes),
                ],
            )
        } else {
            language.textf(
                "至少 {}（歌曲 {} 首 {} / 封面读不到）",
                &[
                    human_bytes(total),
                    usage.audio.songs.to_string(),
                    human_bytes(usage.audio.bytes),
                ],
            )
        };
    }
    let args = [
        human_bytes(total),
        usage.audio.songs.to_string(),
        human_bytes(usage.audio.bytes),
        usage.covers.files.to_string(),
        human_bytes(usage.covers.bytes),
    ];
    // key 用字面量：i18n 守卫只扫调用点上的字面量。
    if incomplete {
        language.textf("至少 {}（歌曲 {} 首 {} / 封面 {} 张 {}）", &args)
    } else {
        language.textf("共 {}（歌曲 {} 首 {} / 封面 {} 张 {}）", &args)
    }
}

/// 读不全时的解释：数字可能偏小、稍后会自动重试。
///
/// 整棵树读不到时数字行已经写了「读不到」，这里不再重复；不写具体原因，代码只知道
/// 有地方没读到，分不清是被别的程序占着还是没权限。
fn cache_usage_hint(language: Language, usage: CacheUsageSummary) -> Option<&'static str> {
    usage_hint_shown(usage)
        .then(|| language.text("有缓存文件暂时读不到，数字可能偏小；稍后会自动重试"))
}

/// 数字行下面那句会不会出现：读不全，但两棵树都读到了数。
fn usage_hint_shown(usage: CacheUsageSummary) -> bool {
    usage.incomplete() && !usage.audio.unreadable() && !usage.covers.unreadable()
}

/// 上限旁边那句「没删干净」：音频树读不全就提醒上限可能没生效，否则看是不是真删不动。
///
/// 两种提示都只在现在真超限时才出现，读不全只看音频这棵树，封面读不全不影响音频上限。
/// 读不全这条不等维护结论：数字最可疑的时候，恰好可能是维护正在跑、旧结论被收起的时候。
/// 删不动那条要上一轮和现在都超着才说，用户刚清过缓存时旧结论已经不作数。
/// 「稍后会自动重试」交给数字行下面那句；那句不出现时，这条自己补上。
fn cache_blocked_hint(
    language: Language,
    mark: Option<&MaintenanceMark>,
    usage: CacheUsageSummary,
    audio_limit_bytes: u64,
) -> Option<&'static str> {
    let over = usage.audio.bytes > audio_limit_bytes;
    if usage.audio.incomplete {
        if !over {
            return None;
        }
        // 数字行下面那句没出现时，重试承诺由这里补上。
        return Some(if usage_hint_shown(usage) {
            language.text("上限可能暂时没生效")
        } else {
            language.text("上限可能暂时没生效；稍后会自动重试")
        });
    }
    let mark = mark?;
    if mark.audio_bytes <= audio_limit_bytes || !over {
        return None;
    }
    Some(if usage_hint_shown(usage) {
        language.text("上次清理没能删到上限以下：有文件正在使用或暂时删不掉")
    } else {
        language.text("上次清理没能删到上限以下：有文件正在使用或暂时删不掉，稍后会自动重试")
    })
}

/// 设置页的浅色小字提示。
pub(crate) fn hint_line(text: impl IntoElement) -> impl IntoElement {
    div()
        .text_size(theme::Text::Tiny.size())
        .text_color(theme::text_faint())
        .child(text)
}

/// 秒 → 「小时:分:秒 / 分:秒」。
pub(crate) fn duration_of(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (hours, minutes, secs) = (seconds / 3600, (seconds % 3600) / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// 设置页：音质偏好选择 + 账号信息 + 其他。
/// 设置页 → 账户板块：头像 + 昵称/ID/VIP；未登录给「去登录」并弹二维码 modal。
fn account_section(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let logged_in = !root.settings.cookie.trim().is_empty();
    let avatar_path = root
        .account
        .as_ref()
        .filter(|_| logged_in)
        .map(|info| info.avatar_url.clone())
        .filter(|url| !url.trim().is_empty())
        .and_then(|url| root.cover_of(&url));

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(theme::space::LG))
        .p(px(theme::space::SM))
        .child(cover(
            avatar_path,
            theme::size::PLAYER_THUMB,
            theme::radius::PILL,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(theme::space::XS))
                .child(
                    div()
                        .text_size(theme::Text::Large.size())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child(if logged_in {
                            match &root.account {
                                Some(info) if !info.nickname.is_empty() => info.nickname.clone(),
                                _ => root.tr("已登录").to_string(),
                            }
                        } else {
                            root.tr("未登录").to_string()
                        }),
                )
                .child(
                    div()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(if logged_in {
                            match &root.account {
                                Some(info) => {
                                    let vip = if info.vip {
                                        root.tr("VIP")
                                    } else {
                                        root.tr("非 VIP")
                                    };
                                    root.localized(
                                        "用户 {} · {}",
                                        &[info.user_id.to_string(), vip.to_string()],
                                    )
                                }
                                None => root.tr("正在读取账号信息…").to_string(),
                            }
                        } else {
                            root.tr("登录后才能使用搜索、歌单与播放").to_string()
                        }),
                )
                .when(!logged_in, |this| {
                    this.child(
                        div()
                            .id("go-login")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(theme::space::SM))
                            .h(px(theme::size::CONTROL))
                            .px(px(theme::space::LG))
                            .mt(px(theme::space::SM))
                            .rounded(px(theme::radius::PILL))
                            .bg(theme::accent())
                            .cursor_pointer()
                            .hover(|style| style.opacity(0.9))
                            .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                                root.login_modal_open = true;
                                root.restart_login(cx);
                            }))
                            .child(
                                svg()
                                    .path(icons::path("log-in"))
                                    .size(px(theme::ICON))
                                    .text_color(theme::accent_foreground()),
                            )
                            .child(
                                div()
                                    .text_size(theme::Text::Small.size())
                                    .text_color(theme::accent_foreground())
                                    .child(root.tr("去登录")),
                            ),
                    )
                }),
        )
        .when(logged_in, |this| {
            this.child(
                div()
                    .id("logout")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(theme::space::SM))
                    .flex_none()
                    .h(px(theme::size::CONTROL))
                    .px(px(theme::space::LG))
                    .rounded(px(theme::radius::PILL))
                    .bg(theme::surface_hover())
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface_selected()))
                    .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                        root.logout(cx);
                    }))
                    .child(
                        svg()
                            .path(icons::path("x"))
                            .size(px(theme::ICON))
                            .text_color(theme::text_muted()),
                    )
                    .child(
                        div()
                            .text_size(theme::Text::Small.size())
                            .text_color(theme::text_muted())
                            .child(root.tr("退出登录")),
                    ),
            )
        })
        .into_any_element()
}

/// 设置页扁平列表一行的最小高度：控件高 + 一点上下呼吸。
const SETTINGS_ROW_H: f32 = theme::size::CONTROL + theme::space::SM;

/// 设置页内容区的一个分区标题。
pub(crate) fn section_caption(title: impl Into<String>) -> impl IntoElement {
    div()
        .pt(px(theme::space::SM))
        .pb(px(theme::space::SM))
        .text_size(theme::Text::Body.size())
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::text_muted())
        .child(title.into())
}

pub(crate) fn section_surface() -> Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .w_full()
        .min_w(px(0.))
        .px(px(theme::space::SM))
        .py(px(theme::space::XS))
        .rounded(px(theme::radius::CARD))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
}

/// 同组共用一层表面，分隔线只画在子项之间。
pub(crate) fn settings_section(title: impl Into<String>, children: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .child(section_caption(title))
        .child(
            section_surface().children(children.into_iter().enumerate().map(|(i, child)| {
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .when(i > 0, |row| row.border_t_1().border_color(theme::border()))
                    .child(child)
            })),
        )
        .into_any_element()
}

/// 与行左缘对齐的浅色小字提示。
fn inset_hint(text: impl IntoElement) -> AnyElement {
    div()
        .px(px(theme::space::SM))
        .pb(px(theme::space::XS))
        .child(hint_line(text))
        .into_any_element()
}

/// 扁平列表的一行：左侧标签、右侧控件；分隔线统一由外层 `settings_section` 绘制。
fn flat_row(id: &'static str, label: impl IntoElement, control: impl IntoElement) -> AnyElement {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(theme::space::LG))
        .min_h(px(SETTINGS_ROW_H))
        .px(px(theme::space::SM))
        .child(div().flex_1().min_w(px(0.0)).child(label))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(theme::space::SM))
                .flex_none()
                .child(control),
        )
        .into_any_element()
}

/// 内联选择行的值文案：次级小字，超宽截断。
fn select_value(text: String) -> AnyElement {
    div()
        .min_w(px(0.0))
        .truncate()
        .text_size(theme::Text::Small.size())
        .text_color(theme::text_muted())
        .child(text)
        .into_any_element()
}

/// 内联选择行的标题：点一下展开/收起选项列表，右侧显示当前值和箭头。
fn select_header(
    root: &Root,
    cx: &mut Context<Root>,
    id: &'static str,
    select: SettingsSelect,
    label: &'static str,
    value: impl IntoElement,
) -> AnyElement {
    let open = root.settings_select == Some(select);
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(theme::space::LG))
        .min_h(px(SETTINGS_ROW_H))
        .px(px(theme::space::SM))
        .rounded(px(theme::radius::ROW))
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_hover()))
        .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
            root.settings_select = if root.settings_select == Some(select) {
                None
            } else {
                Some(select)
            };
            cx.notify();
        }))
        .child(
            div()
                .flex_none()
                .text_size(theme::Text::Body.size())
                .text_color(theme::text())
                .child(root.tr(label)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(theme::space::SM))
                .min_w(px(0.0))
                .child(value)
                .child(
                    svg()
                        .path(icons::path("chevron-right"))
                        .size(px(theme::ICON_SM))
                        .flex_none()
                        .text_color(theme::text_faint())
                        .with_transformation(gpui::Transformation::rotate(gpui::turns(if open {
                            0.25
                        } else {
                            0.0
                        }))),
                ),
        )
        .into_any_element()
}

/// 可点开整行展开/收起的链接行（签名服务等「点开详情」入口）。
fn link_row(
    id: &'static str,
    label: impl IntoElement,
    value: impl IntoElement,
    open: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(theme::space::LG))
        .min_h(px(SETTINGS_ROW_H))
        .px(px(theme::space::SM))
        .rounded(px(theme::radius::ROW))
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_hover()))
        .on_click(on_click)
        .child(div().flex_none().child(label))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(theme::space::SM))
                .min_w(px(0.0))
                .child(value)
                .child(
                    svg()
                        .path(icons::path("chevron-right"))
                        .size(px(theme::ICON_SM))
                        .flex_none()
                        .text_color(theme::text_faint())
                        .with_transformation(gpui::Transformation::rotate(gpui::turns(if open {
                            0.25
                        } else {
                            0.0
                        }))),
                ),
        )
        .into_any_element()
}

/// 展开后的内联选项列表：缩进一层，选项彼此留小间距。
fn option_group(options: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(theme::space::XS))
        .px(px(theme::space::SM))
        .pb(px(theme::space::SM))
        .children(options)
        .into_any_element()
}

/// 内联选项行：标题 + 可选说明 + 可选徽章 + 选中勾；`enabled = false` 时置灰不可点。
#[allow(clippy::too_many_arguments)]
fn option_row(
    id: String,
    title: String,
    hint: Option<String>,
    badge: Option<String>,
    chosen: bool,
    enabled: bool,
    leading: Option<AnyElement>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let mut row = div()
        .id(gpui::ElementId::Name(id.into()))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(theme::space::MD))
        .min_h(px(theme::size::CONTROL))
        .px(px(theme::space::MD))
        .py(px(theme::space::XS))
        .rounded(px(theme::radius::ROW))
        .when(chosen, |this| this.bg(theme::surface_selected()))
        .when(!enabled, |this| this.opacity(0.45));
    if let Some(leading) = leading {
        row = row.child(leading);
    }
    row = row.child(
        div()
            .flex()
            .flex_col()
            .min_w(px(0.0))
            .flex_1()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(theme::space::SM))
                    .min_w(px(0.0))
                    .child(
                        div()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(theme::Text::Body.size())
                            .text_color(if chosen {
                                theme::text()
                            } else {
                                theme::text_muted()
                            })
                            .child(title),
                    )
                    .when_some(badge, |this, badge| this.child(badge_pill(badge))),
            )
            .when_some(hint, |this, hint| {
                this.child(
                    div()
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_faint())
                        .child(hint),
                )
            }),
    );
    if chosen {
        row = row.child(
            svg()
                .path(icons::path("check"))
                .size(px(theme::ICON))
                .flex_none()
                .text_color(theme::accent()),
        );
    }
    if enabled {
        row.cursor_pointer()
            .hover(|style| style.bg(theme::surface_hover()))
            .on_click(on_click)
            .into_any_element()
    } else {
        row.into_any_element()
    }
}

/// 音频选项的可见文案：由 `root.tr(title)` / `root.tr(hint)` 动态传入，
/// 静态扫描器看不到，i18n 测试用这份清单守住英文词典。
#[cfg(target_os = "linux")]
pub(crate) const AUDIO_BACKEND_LABEL_KEYS: [&str; 6] = [
    "自动（推荐）",
    "优先原生 PipeWire，失败后回退 ALSA",
    "PipeWire",
    "强制尝试原生 PipeWire；失败后仍回退 ALSA",
    "ALSA",
    "跳过 PipeWire，直接使用系统默认 ALSA 设备",
];

pub(crate) const AUDIO_RATE_LABEL_KEYS: [&str; 8] = [
    "44.1 kHz",
    "CD 音源；需要音频设备支持",
    "48 kHz（默认）",
    "兼容性与稳定性最好",
    "96 kHz",
    "适合 24/96 无损；需要设备支持",
    "192 kHz",
    "成本更高，需音频设备也支持",
];

/// 设置页选项与 `audio_config::SUPPORTED_RATES` 共用同一份值。
const AUDIO_RATE_OPTIONS: [(u32, &str, &str); 4] = [
    (
        sodam_core::audio_config::SUPPORTED_RATES[0],
        AUDIO_RATE_LABEL_KEYS[0],
        AUDIO_RATE_LABEL_KEYS[1],
    ),
    (
        sodam_core::audio_config::SUPPORTED_RATES[1],
        AUDIO_RATE_LABEL_KEYS[2],
        AUDIO_RATE_LABEL_KEYS[3],
    ),
    (
        sodam_core::audio_config::SUPPORTED_RATES[2],
        AUDIO_RATE_LABEL_KEYS[4],
        AUDIO_RATE_LABEL_KEYS[5],
    ),
    (
        sodam_core::audio_config::SUPPORTED_RATES[3],
        AUDIO_RATE_LABEL_KEYS[6],
        AUDIO_RATE_LABEL_KEYS[7],
    ),
];

/// 音频输出设置：采样率全平台可用，输出方式仅 Linux 有意义。
///
/// 改动立即落盘，并向音频线程发重建命令；新流打开后再停旧流并从原位置续播。
fn audio_output_settings(root: &Root, cx: &mut Context<Root>) -> Vec<AnyElement> {
    let mut rows = Vec::new();
    #[cfg(target_os = "linux")]
    rows.push(audio_backend_setting(root, cx));
    rows.push(audio_rate_setting(root, cx));
    let rate_env = sodam_core::audio_config::env_rate_override().is_some();
    let env_override = rate_env
        || (cfg!(target_os = "linux")
            && sodam_core::audio_config::env_backend_override().is_some());
    if env_override {
        rows.push(inset_hint(
            root.tr("环境变量已设置，对应音频选择置灰且不生效")
                .to_string(),
        ));
    }
    rows
}

#[cfg(target_os = "linux")]
fn audio_backend_setting(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    use sodam_core::audio_config::BackendChoice;

    let backend_env = sodam_core::audio_config::env_backend_override().is_some();
    let backend = sodam_core::audio_config::backend();
    let choices = [
        (
            BackendChoice::Auto,
            root.tr(AUDIO_BACKEND_LABEL_KEYS[0]),
            root.tr(AUDIO_BACKEND_LABEL_KEYS[1]),
        ),
        (
            BackendChoice::PipeWire,
            root.tr(AUDIO_BACKEND_LABEL_KEYS[2]),
            root.tr(AUDIO_BACKEND_LABEL_KEYS[3]),
        ),
        (
            BackendChoice::Alsa,
            root.tr(AUDIO_BACKEND_LABEL_KEYS[4]),
            root.tr(AUDIO_BACKEND_LABEL_KEYS[5]),
        ),
    ];
    let selected = match choices.iter().find(|(value, _, _)| *value == backend) {
        Some((_, title, _)) => *title,
        None => root.tr(AUDIO_BACKEND_LABEL_KEYS[0]),
    };
    let mut children = vec![
        select_header(
            root,
            cx,
            "settings-backend-select",
            SettingsSelect::AudioBackend,
            "音频输出",
            select_value(selected.to_string()),
        ),
        inset_hint(
            root.tr("选择播放输出方式；切换后会从原位置续播")
                .to_string(),
        ),
    ];
    if root.settings_select == Some(SettingsSelect::AudioBackend) {
        let rows = choices
            .into_iter()
            .map(|(value, title, hint)| {
                let key = value.as_key();
                option_row(
                    format!("audio-backend-{key}"),
                    title.to_string(),
                    Some(hint.to_string()),
                    None,
                    value == backend,
                    !backend_env,
                    None,
                    cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                        root.settings_select = None;
                        root.set_audio_backend(key, cx);
                    }),
                )
            })
            .collect();
        children.push(option_group(rows));
    }
    div()
        .flex()
        .flex_col()
        .children(children)
        .into_any_element()
}

fn audio_rate_setting(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let rate_env = sodam_core::audio_config::env_rate_override().is_some();
    let current_rate = sodam_core::audio_config::sample_rate();
    let current_label = AUDIO_RATE_OPTIONS
        .iter()
        .find(|(value, _, _)| *value == current_rate)
        .map(|(_, title, _)| root.tr(title).to_string())
        .unwrap_or_else(|| format!("{current_rate} Hz"));
    let mut children = vec![
        select_header(
            root,
            cx,
            "settings-rate-select",
            SettingsSelect::AudioRate,
            "输出采样率",
            select_value(current_label),
        ),
        inset_hint(
            root.tr("默认 48 kHz；更高采样率需要音频设备支持")
                .to_string(),
        ),
    ];
    if root.settings_select == Some(SettingsSelect::AudioRate) {
        let rows = AUDIO_RATE_OPTIONS
            .into_iter()
            .map(|(value, title, hint)| {
                option_row(
                    format!("audio-rate-{value}"),
                    root.tr(title).to_string(),
                    Some(root.tr(hint).to_string()),
                    None,
                    value == current_rate,
                    !rate_env,
                    None,
                    cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                        root.settings_select = None;
                        root.set_audio_sample_rate(value, cx);
                    }),
                )
            })
            .collect();
        children.push(option_group(rows));
    }
    div()
        .flex()
        .flex_col()
        .children(children)
        .into_any_element()
}

/// Linux 专属：窗口控制按钮的显示策略。
///
/// 只有 Linux 需要这个开关：Windows 一定会去掉系统标题栏、macOS 用系统红绿灯，
/// 其它平台直接返回空，不占布局。
#[cfg(target_os = "linux")]
fn window_controls_setting(root: &Root, cx: &mut Context<Root>) -> Option<AnyElement> {
    let current = TitlebarMode::from_key(&root.settings.titlebar);
    let choices = [
        (
            TitlebarMode::Auto,
            root.tr("自动（跟随桌面）"),
            root.tr("由桌面是否要求客户端自绘决定：GNOME 等显示，Hyprland 等平铺桌面不显示"),
        ),
        (
            TitlebarMode::Always,
            root.tr("总是显示"),
            root.tr("即使桌面自己不管窗口，也显示最小化 / 最大化 / 关闭按钮"),
        ),
        (
            TitlebarMode::Never,
            root.tr("不显示"),
            root.tr("完全交给桌面管理窗口，不画任何按钮"),
        ),
    ];
    let selected = match choices.iter().find(|(mode, _, _)| *mode == current) {
        Some((_, title, _)) => *title,
        None => root.tr("自动（跟随桌面）"),
    };
    let mut children = vec![
        select_header(
            root,
            cx,
            "settings-window-controls-select",
            SettingsSelect::WindowControls,
            "窗口按钮",
            select_value(selected.to_string()),
        ),
        inset_hint(
            root.tr("Linux 下是否自绘最小化 / 最大化 / 关闭按钮")
                .to_string(),
        ),
    ];
    if root.settings_select == Some(SettingsSelect::WindowControls) {
        let rows = choices
            .into_iter()
            .map(|(mode, title, hint)| {
                option_row(
                    format!("titlebar-set-{}", mode.key()),
                    title.to_string(),
                    Some(hint.to_string()),
                    None,
                    mode == current,
                    true,
                    None,
                    cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                        root.settings_select = None;
                        root.settings.titlebar = mode.key().to_string();
                        root.save_settings();
                        let status = match mode {
                            TitlebarMode::Auto => root.tr("窗口按钮：自动（跟随桌面）").to_string(),
                            TitlebarMode::Always => root.tr("窗口按钮：总是显示").to_string(),
                            TitlebarMode::Never => root.tr("窗口按钮：不显示").to_string(),
                        };
                        root.set_status_text(status);
                        cx.notify();
                    }),
                )
            })
            .collect();
        children.push(option_group(rows));
    }
    Some(
        div()
            .flex()
            .flex_col()
            .children(children)
            .into_any_element(),
    )
}

#[cfg(not(target_os = "linux"))]
fn window_controls_setting(_root: &Root, _cx: &mut Context<Root>) -> Option<AnyElement> {
    None
}

/// 关闭主窗口时的行为：退出 / 收进托盘 / 每次询问。
///
/// 三端共用。没有托盘宿主时「隐藏到托盘」置灰：藏起来就找不回来了。
fn close_action_setting(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let tray_available = root.tray_available_now();
    let stored = CloseAction::from_key(&root.settings.close_action);
    let effective = CloseAction::decide_from(stored, tray_available);
    // 选中态画用户存下来的那个；只有没选过时才画这次实际会怎么走。
    // 存了「隐藏」但桌面没托盘时，那一行仍然带勾并置灰——说明它还在，只是暂时不可用。
    let chosen = stored.unwrap_or(effective);
    let choices = [
        (
            CloseAction::Quit,
            root.tr("退出应用"),
            root.tr("直接结束进程，不再后台播放"),
            true,
        ),
        (
            CloseAction::Hide,
            root.tr("隐藏到托盘继续播放"),
            if tray_available {
                root.tr("收进系统托盘，音乐继续播放")
            } else {
                root.tr("当前桌面没有系统托盘，这项暂时用不了")
            },
            tray_available,
        ),
        (
            CloseAction::Ask,
            root.tr("每次询问"),
            root.tr("每次关闭都弹窗让你选"),
            true,
        ),
    ];
    let selected = match choices.iter().find(|(action, _, _, _)| *action == chosen) {
        Some((_, title, _, _)) => *title,
        None => root.tr("每次询问"),
    };
    let mut children = vec![
        select_header(
            root,
            cx,
            "settings-close-select",
            SettingsSelect::CloseAction,
            "点击关闭按钮时",
            select_value(selected.to_string()),
        ),
        inset_hint(
            match (tray_available, effective) {
                (true, _) => root.tr("点关闭按钮时怎么处理；托盘菜单里也能退出应用"),
                (false, CloseAction::Ask) => {
                    root.tr("当前桌面没有系统托盘，弹窗里只会给「退出应用」")
                }
                (false, _) => root.tr("当前桌面没有系统托盘，关闭窗口会直接退出应用"),
            }
            .to_string(),
        ),
    ];
    if root.settings_select == Some(SettingsSelect::CloseAction) {
        let rows = choices
            .into_iter()
            .map(|(action, title, hint, enabled)| {
                option_row(
                    format!("close-action-{}", action.key()),
                    title.to_string(),
                    Some(hint.to_string()),
                    None,
                    chosen == action,
                    enabled,
                    None,
                    cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                        root.settings_select = None;
                        root.settings.close_action = action.key().to_string();
                        root.save_settings();
                        let status = match action {
                            CloseAction::Quit => root.tr("关闭按钮：退出应用").to_string(),
                            CloseAction::Hide => root.tr("关闭按钮：隐藏到托盘").to_string(),
                            CloseAction::Ask => root.tr("关闭按钮：每次询问").to_string(),
                        };
                        root.set_status_text(status);
                        cx.notify();
                    }),
                )
            })
            .collect();
        children.push(option_group(rows));
    }
    div()
        .flex()
        .flex_col()
        .children(children)
        .into_any_element()
}

fn search_history_setting(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let enabled = root.settings.search_history_is_enabled();
    let count = root.settings.search_history.len();
    let switch = crate::ui::switch::render(
        "search-history-toggle",
        enabled,
        |root, _window, cx| root.toggle_search_history(cx),
        cx,
    );
    let mut children = vec![
        flat_row(
            "settings-search-history-row",
            div()
                .text_size(theme::Text::Body.size())
                .text_color(theme::text())
                .child(root.tr("保存搜索历史")),
            switch,
        ),
        inset_hint(
            root.tr("仅保存在本机，最多保留 10 条；关闭后会清空记录")
                .to_string(),
        ),
    ];
    if count > 0 {
        children.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(theme::space::MD))
                .min_h(px(theme::size::CONTROL))
                .px(px(theme::space::SM))
                .child(
                    div()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(root.localized("已保存 {} 条搜索历史", &[count.to_string()])),
                )
                .child(
                    div()
                        .id("settings-search-history-clear")
                        .flex_none()
                        .cursor_pointer()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::accent())
                        .hover(|style| style.text_color(theme::text()))
                        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                            root.clear_search_history(cx);
                        }))
                        .child(root.tr("清空")),
                )
                .into_any_element(),
        );
    }
    div()
        .flex()
        .flex_col()
        .children(children)
        .into_any_element()
}

/// 设置页 → 诊断区块的一行开关：左侧标题与说明，右侧是既有的 switch 组件。
fn log_toggle_row(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(theme::space::LG))
        .px(px(theme::space::MD))
        .py(px(theme::space::SM))
        .rounded(px(theme::radius::ROW))
        .bg(theme::surface())
        .child(
            div()
                .flex()
                .flex_col()
                .min_w(px(0.0))
                .flex_1()
                .child(
                    div()
                        .text_size(theme::Text::Body.size())
                        .text_color(theme::text())
                        .child(root.tr("详细日志")),
                )
                .child(
                    div()
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_muted())
                        .child(
                            root.tr(
                                "多记播放、预取与界面耗时等调试信息；仍不含 Cookie、签名与查询串",
                            ),
                        ),
                ),
        )
        .child(crate::ui::switch::render(
            "detailed-logs-toggle",
            root.settings.detailed_logs,
            |root, _window, cx| {
                let enabled = !root.settings.detailed_logs;
                root.set_detailed_logs(enabled, cx);
            },
            cx,
        ))
        .into_any_element()
}

/// 与「缓存」刻意分开：日志在数据目录，`清空缓存` 不碰它（见 #53）。
fn diagnostic_log_section(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let log_dir = sodam_core::log_outlet::log_dir();
    div()
        .flex()
        .flex_col()
        .gap(px(theme::space::XS))
        .child(section_caption(root.tr("诊断日志")))
        .child(inset_hint(
            root.tr("默认记录在本机，用于排查播放问题；「清空缓存」不会删除它们")
                .to_string(),
        ))
        .child(
            div()
                .truncate()
                .text_size(theme::Text::Small.size())
                .text_color(theme::text_muted())
                .child(root.localized("日志目录：{}", &[log_dir.display().to_string()])),
        )
        .child(
            div()
                .text_size(theme::Text::Small.size())
                .text_color(theme::text_faint())
                .child(root.tr("日志可能含接口地址（查询串已移除），请勿公开上传")),
        )
        .child(log_toggle_row(root, cx))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(theme::space::SM))
                .children([
                    div()
                        .id("open-log-directory")
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(theme::size::CONTROL))
                        .w(px(140.0))
                        .rounded(px(theme::radius::ROW))
                        .bg(theme::surface_elevated())
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::surface_hover()))
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text())
                        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                            root.open_log_directory(cx);
                        }))
                        .child(root.tr("打开日志目录"))
                        .into_any_element(),
                    div()
                        .id("clear-diagnostic-logs")
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(theme::size::CONTROL))
                        .w(px(140.0))
                        .rounded(px(theme::radius::ROW))
                        .bg(theme::surface_elevated())
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::surface_hover()))
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text())
                        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                            root.clear_diagnostic_logs(cx);
                        }))
                        .child(if root.log_clearing {
                            root.tr("正在清除…")
                        } else {
                            root.tr("清除诊断日志")
                        })
                        .into_any_element(),
                ]),
        )
        .into_any_element()
}

fn general_tab(root: &Root, cx: &mut Context<Root>) -> Vec<AnyElement> {
    let mut window_rows = Vec::new();
    window_rows.extend(window_controls_setting(root, cx));
    window_rows.push(close_action_setting(root, cx));
    window_rows.push(search_history_setting(root, cx));
    vec![
        settings_section(root.tr("账号"), vec![account_section(root, cx)]),
        settings_section(
            root.tr("外观与语言"),
            vec![
                theme_setting(root, cx),
                flat_row(
                    "settings-cover-tint",
                    div()
                        .text_size(theme::Text::Body.size())
                        .text_color(theme::text())
                        .child(root.tr("跟随封面取色")),
                    crate::ui::switch::render(
                        "cover-tint",
                        root.settings.cover_tint,
                        |root, _, cx| {
                            root.settings.cover_tint = !root.settings.cover_tint;
                            root.save_settings();
                            cx.notify();
                        },
                        cx,
                    ),
                ),
                language_setting(root, cx),
            ],
        ),
        settings_section(root.tr("窗口与搜索"), window_rows),
    ]
}

/// 常规 → 外观与语言 → 主题：展开后是三条紧凑选项。
fn theme_setting(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let choices = [
        (None, root.tr("跟随系统")),
        (Some(ThemeKind::Dark), root.tr("深色")),
        (Some(ThemeKind::Light), root.tr("浅色")),
    ];
    let selected = match choices.iter().find(|(value, _)| match value {
        None => root.theme_follows_system,
        Some(kind) => !root.theme_follows_system && root.theme == *kind,
    }) {
        Some((_, title)) => *title,
        None => root.tr("跟随系统"),
    };
    let mut children = vec![select_header(
        root,
        cx,
        "settings-theme-select",
        SettingsSelect::Theme,
        "主题",
        select_value(selected.to_string()),
    )];
    if root.settings_select == Some(SettingsSelect::Theme) {
        let rows = choices
            .into_iter()
            .map(|(value, title)| {
                let chosen = match value {
                    None => root.theme_follows_system,
                    Some(kind) => !root.theme_follows_system && root.theme == kind,
                };
                let id = match value {
                    None => "theme-set-system".to_string(),
                    Some(kind) => format!("theme-set-{}", kind.key()),
                };
                // 跟随系统的色块用黑白对角渐变，直观表示「深色/浅色都由系统定」。
                let swatch: gpui::Background = match value {
                    None => gpui::linear_gradient(
                        135.0,
                        gpui::linear_color_stop(theme::hex(0x0A0A0A), 0.0),
                        gpui::linear_color_stop(theme::hex(0xFFFFFF), 1.0),
                    ),
                    Some(ThemeKind::Light) => theme::hex(0xFFFFFF).into(),
                    Some(ThemeKind::Dark) => theme::hex(0x0A0A0A).into(),
                };
                let leading = div()
                    .flex_none()
                    .size(px(14.0))
                    .rounded(px(theme::radius::PILL))
                    .border_1()
                    .border_color(theme::border())
                    .bg(swatch)
                    .into_any_element();
                option_row(
                    id,
                    title.to_string(),
                    None,
                    None,
                    chosen,
                    true,
                    Some(leading),
                    cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                        root.settings_select = None;
                        match value {
                            None => root.set_ui_theme_system(cx),
                            Some(kind) => root.set_ui_theme(kind, cx),
                        }
                    }),
                )
            })
            .collect();
        children.push(option_group(rows));
    }
    div()
        .flex()
        .flex_col()
        .children(children)
        .into_any_element()
}

/// 常规 → 外观与语言 → 语言。
fn language_setting(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let choices = [
        (Language::System, root.tr("跟随系统")),
        (Language::Chinese, "中文"),
        (Language::English, "English"),
    ];
    let chosen_for = |value: Language| {
        if root.language_follows_system {
            matches!(value, Language::System)
        } else {
            !matches!(value, Language::System) && root.language == value
        }
    };
    let selected = match choices.iter().find(|(value, _)| chosen_for(*value)) {
        Some((_, title)) => *title,
        None => root.tr("跟随系统"),
    };
    let mut children = vec![select_header(
        root,
        cx,
        "settings-language-select",
        SettingsSelect::Language,
        "语言",
        select_value(selected.to_string()),
    )];
    if root.settings_select == Some(SettingsSelect::Language) {
        let rows = choices
            .into_iter()
            .map(|(value, title)| {
                let chosen = chosen_for(value);
                option_row(
                    format!("language-set-{value:?}"),
                    title.to_string(),
                    None,
                    None,
                    chosen,
                    true,
                    None,
                    cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                        root.settings_select = None;
                        match value {
                            Language::System => {
                                // 与 set_language 共用同一套语言状态应用（含 macOS 菜单刷新），
                                // 只额外把配置回写成 auto。
                                root.apply_language_state("auto", cx);
                                root.settings.language = "auto".to_string();
                                root.save_settings();
                                root.set_status_text(root.localized("语言已恢复为跟随系统", &[]));
                            }
                            language => root.set_language(language, cx),
                        }
                        cx.notify();
                    }),
                )
            })
            .collect();
        children.push(option_group(rows));
    }
    div()
        .flex()
        .flex_col()
        .children(children)
        .into_any_element()
}

/// 播放 → 音质与输出 / 音效；只有切到本栏时才构造选项与均衡器。
fn playback_tab(root: &mut Root, cx: &mut Context<Root>) -> Vec<AnyElement> {
    let mut output_rows = vec![quality_setting(root, cx)];
    output_rows.extend(audio_output_settings(root, cx));
    vec![
        settings_section(root.tr("音质与输出"), output_rows),
        super::eq::section(root, cx),
    ]
}

/// 音质偏好：收起时只有一行当前档位，点开才列出全部档位。
fn quality_setting(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let language = root.language;
    let current = root.settings.quality_intent().as_setting().to_string();
    let current_label = crate::ui::player_bar::quality_label(&current, language);
    // 来源提示与徽章：区分用户手动选择、程序推导与未知来源。
    // 在全新未配置的「自动」项上（Unknown + Auto）不展示徽章，避免新用户误解。
    let (source_badge, source_hint) =
        match (root.settings.quality_source, root.settings.quality_intent()) {
            (sodam_core::quality::QualitySource::Derived, _) => (
                Some(root.tr("程序推导")),
                Some(root.tr("当前档位由程序推导，点「自动」即可恢复跟随账号权益")),
            ),
            (
                sodam_core::quality::QualitySource::Unknown,
                sodam_core::quality::QualityIntent::Auto,
            ) => (None, None),
            (sodam_core::quality::QualitySource::Unknown, _) => (
                Some(root.tr("来源未知")),
                Some(root.tr("若不是你选的，点「自动」即可恢复跟随账号权益")),
            ),
            // 手动选择不再另写说明行（#93 §5.1）：徽章本身就说明了状态。
            (sodam_core::quality::QualitySource::User, _) => (Some(root.tr("手动选择")), None),
        };
    let value = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(theme::space::SM))
        .min_w(px(0.0))
        .child(
            div()
                .min_w(px(0.0))
                .truncate()
                .text_size(theme::Text::Small.size())
                .text_color(theme::text_muted())
                .child(current_label),
        )
        .when_some(source_badge, |this, badge| this.child(badge_pill(badge)))
        .into_any_element();
    let mut children = vec![
        select_header(
            root,
            cx,
            "settings-quality-select",
            SettingsSelect::Quality,
            "音质偏好",
            value,
        ),
        inset_hint(root.tr("没有可用档位时自动回退可用档位").to_string()),
    ];
    if let Some(hint) = source_hint {
        children.push(inset_hint(hint.to_string()));
    }
    children.push(inset_hint(
        root.tr("已缓存的歌曲会保持原来的档位；想按新权益重取，清空缓存或换一首")
            .to_string(),
    ));
    if root.settings_select == Some(SettingsSelect::Quality) {
        let options: Vec<(&str, String)> = std::iter::once(sodam_core::quality::AUTO)
            .chain(sodam_core::quality::TIERS)
            .map(|value| (value, crate::ui::player_bar::quality_label(value, language)))
            .collect();
        let rows = options
            .into_iter()
            .map(|(option, title)| {
                let chosen = option == current.as_str();
                let hint = (option == sodam_core::quality::AUTO).then(|| {
                    root.tr("不设上限，按账号权益和单曲可用档位取最高")
                        .to_string()
                });
                let badge = if chosen {
                    source_badge.map(str::to_string)
                } else {
                    None
                };
                let option_value = option.to_string();
                option_row(
                    format!("quality-set-{option_value}"),
                    title,
                    hint,
                    badge,
                    chosen,
                    true,
                    None,
                    cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                        root.settings_select = None;
                        root.set_quality(&option_value, cx);
                        cx.notify();
                    }),
                )
            })
            .collect();
        children.push(option_group(rows));
    }
    div()
        .flex()
        .flex_col()
        .children(children)
        .into_any_element()
}

/// 存储 → 缓存上限与占用。
fn storage_tab(root: &Root, cx: &mut Context<Root>) -> Vec<AnyElement> {
    vec![
        settings_section(
            root.tr("缓存"),
            vec![cache_limit_setting(root, cx), cache_usage_setting(root, cx)],
        ),
        batch_upgrade_section(root, cx),
    ]
}

fn cache_limit_setting(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let usage = root.cache_summary;
    let limit_bytes = root.settings.audio_cache_limit_mb * 1024 * 1024;
    // 维护正在跑、或强制请求还排着队时，旧结论已经不作数，别拿它报「上次没删动」。
    let mark = if root.cache_maintenance_running || root.cache_check.owed() {
        None
    } else {
        root.cache_mark.as_ref()
    };
    let blocked_hint = cache_blocked_hint(root.language, mark, usage, limit_bytes);
    let limit_buttons: Vec<AnyElement> = [
        (
            "−1 GiB".to_string(),
            root.settings.audio_cache_limit_mb.saturating_sub(1024),
        ),
        ("5 GiB".to_string(), 5 * 1024),
        ("10 GiB".to_string(), 10 * 1024),
        ("20 GiB".to_string(), 20 * 1024),
        ("50 GiB".to_string(), 50 * 1024),
        (
            "+1 GiB".to_string(),
            root.settings.audio_cache_limit_mb.saturating_add(1024),
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (label, limit))| {
        div()
            .id(("cache-limit", index))
            .h(px(theme::size::CONTROL_SM))
            .px(px(theme::space::MD))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(theme::radius::ROW))
            .bg(if root.settings.audio_cache_limit_mb == limit {
                theme::surface_selected()
            } else {
                theme::surface_elevated()
            })
            .hover(|style| style.bg(theme::surface_hover()))
            .cursor_pointer()
            .text_size(theme::Text::Small.size())
            .child(label)
            .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                root.set_cache_limit_mb(limit, cx);
            }))
            .into_any_element()
    })
    .collect();
    div()
        .flex()
        .flex_col()
        .gap(px(theme::space::XS))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(theme::space::LG))
                .min_h(px(SETTINGS_ROW_H))
                .px(px(theme::space::SM))
                .border_b_1()
                .border_color(theme::border())
                .child(
                    div()
                        .text_size(theme::Text::Body.size())
                        .text_color(theme::text())
                        .child(root.tr("缓存上限")),
                )
                .child(
                    div()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(human_bytes(limit_bytes)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(theme::space::SM))
                .px(px(theme::space::SM))
                .children(limit_buttons),
        )
        .child(inset_hint(root.localized(
            "音频缓存上限：{}（合计还含封面，封面另有 {} 上限）",
            &[
                human_bytes(limit_bytes),
                human_bytes(sodam_core::cache::COVER_LIMIT_MB * 1024 * 1024),
            ],
        )))
        .children(blocked_hint.map(|hint| inset_hint(hint.to_string())))
        .child(inset_hint(
            root.tr("自动清理较早使用的歌曲；占用偶尔会暂时超过上限")
                .to_string(),
        ))
        .into_any_element()
}

fn cache_usage_setting(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let usage = root.cache_summary;
    let usage_hint = cache_usage_hint(root.language, usage);
    // 灰态仍接收点击，让 clear_cache 说明为什么现在不能清。
    let mut clear_button = div()
        .id("clear-cache")
        .flex()
        .items_center()
        .justify_center()
        .h(px(theme::size::CONTROL))
        .w(px(140.0))
        .rounded(px(theme::radius::ROW))
        .text_size(theme::Text::Small.size())
        .bg(theme::surface_elevated())
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_hover()))
        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
            root.clear_cache(cx);
        }));
    if root.batch_upgrading && !root.batch_upgrade_cancel {
        clear_button = clear_button.text_color(theme::text_faint());
    } else {
        clear_button = clear_button.text_color(theme::text());
    }
    clear_button = clear_button.child(if root.cache_clearing {
        root.tr("正在清理…")
    } else {
        root.tr("清空缓存")
    });
    div()
        .flex()
        .flex_col()
        .gap(px(theme::space::XS))
        .pt(px(theme::space::XS))
        .px(px(theme::space::SM))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::XS))
                .pb(px(theme::space::SM))
                .border_b_1()
                .border_color(theme::border())
                .child(
                    div()
                        .text_size(theme::Text::Body.size())
                        .text_color(theme::text())
                        .child(root.tr("缓存占用")),
                )
                .child(
                    div()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(cache_usage_line(root.language, usage)),
                )
                .children(usage_hint.map(hint_line)),
        )
        .child(clear_button)
        .child(hint_line(
            root.tr("正在播放或下载的文件会保留，等它们停用后再清一次"),
        ))
        .into_any_element()
}

fn batch_upgrade_section(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let language = root.language;
    let label_for = |value: &str| crate::ui::player_bar::quality_label(value, language);
    // 批量升级同样从 `TIERS` 派生，避免播放档位能选、批量升级却少几档。
    let batch_tiers: Vec<(&str, String)> = sodam_core::quality::TIERS
        .into_iter()
        .map(|tier| (tier, label_for(tier)))
        .collect();
    // 先建行再交给 `children`：在 `children(map(...))` 里直接展开会让 rustfmt 反复改缩进。
    let batch_tier_rows: Vec<AnyElement> = batch_tiers
        .into_iter()
        .enumerate()
        .map(|(index, (tier, label))| {
            let is_selected = root.batch_upgrade_target
                == sodam_core::quality::QualityIntent::Tier(tier.to_string());
            div()
                .id(("batch-upgrade-tier", index))
                .h(px(theme::size::CONTROL_SM))
                .px(px(theme::space::MD))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(theme::radius::ROW))
                .bg(if is_selected {
                    theme::surface_selected()
                } else {
                    theme::surface_elevated()
                })
                .hover(|style| style.bg(theme::surface_hover()))
                .cursor_pointer()
                .text_size(theme::Text::Small.size())
                .child(label)
                .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                    if !root.batch_upgrading {
                        root.set_batch_upgrade_target(
                            sodam_core::quality::QualityIntent::Tier(tier.to_string()),
                            cx,
                        );
                    }
                }))
                .into_any_element()
        })
        .collect();
    let batch_target = root.batch_upgrade_target.clone();
    let batch_target_label = label_for(batch_target.as_setting());
    // 需要会员的档位只在账号**确认**有权益时才放行；与 `start_batch_upgrade` 共用同一条
    // 判定，按钮状态和执行结果不会各说各话。
    let batch_upgrade_blocked_by_vip =
        sodam_core::quality::batch_upgrade_needs_confirmed_entitlement(
            &batch_target,
            root.account.as_ref().map(|account| account.vip),
        );
    div()
        .flex()
        .flex_col()
        .child(section_caption(root.tr("升级已缓存歌曲")))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::SM))
                .px(px(theme::space::SM))
                .pb(px(theme::space::XS))
                .child(
                    div()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(
                            root.tr("将已有低档位缓存重新拉取为更高音质，失败不会损坏旧缓存"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(theme::space::SM))
                        .children(batch_tier_rows),
                )
                .child({
                    // 档位未知的旧缓存另起一行：这几首不是「已知比目标低」，是旧版本
                    // 没记档位。被权益挡住、或这一轮全都抑制掉了，也要照样报出来——
                    // 「没有可升级的歌曲」在这种存量下就不是实话：这几首会被当成不存在。
                    // 只报事实、不写「需重下」：这一轮到底会不会重下已经由上一行的可升级数说过。
                    let legacy_note = if root.batch_upgrading {
                        None
                    } else {
                        root.batch_upgrade_estimate
                            .as_ref()
                            .filter(|estimate| estimate.unknown_rank_count > 0)
                            .map(|estimate| {
                                root.localized(
                                    "{} 首旧缓存未记录档位",
                                    &[estimate.unknown_rank_count.to_string()],
                                )
                            })
                    };
                    let estimate_text = if batch_upgrade_blocked_by_vip {
                        root.localized(
                            "「{}」音质需 VIP 会员权限，当前账号未确认该权益",
                            std::slice::from_ref(&batch_target_label),
                        )
                    } else if root.batch_upgrading {
                        root.localized(
                            "正在升级 ({} / {})…",
                            &[
                                root.batch_upgrade_progress.done.to_string(),
                                root.batch_upgrade_progress.total.to_string(),
                            ],
                        )
                    } else if let Some(estimate) = &root.batch_upgrade_estimate {
                        if estimate.upgradeable_count == 0 {
                            // 原因（已达目标 / 无更高档位 / 条件不支持）按需进「详情」，
                            // 不在这里铺三条并列条件（#93 §5.2）。
                            root.tr(
                                "没有可升级的歌曲：已达目标、30 天后会自动重探该档位，或当前缓存条件不支持升级",
                            )
                            .to_string()
                        } else {
                            let delta = estimate.net_disk_delta_bytes();
                            let delta_str = if delta >= 0 {
                                format!("+{}", human_bytes(delta as u64))
                            } else {
                                format!("-{}", human_bytes((-delta) as u64))
                            };
                            root.localized(
                                "{} 首歌曲可升级 · 预估流量 {} · 存储变化 {}",
                                &[
                                    estimate.upgradeable_count.to_string(),
                                    human_bytes(estimate.estimated_traffic_bytes),
                                    delta_str,
                                ],
                            )
                        }
                    } else {
                        root.tr("正在计算升级预估…").to_string()
                    };
                    div()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(estimate_text)
                        .children(legacy_note)
                })
                .child({
                    let upgradeable = root
                        .batch_upgrade_estimate
                        .as_ref()
                        .map_or(0, |e| e.upgradeable_count);
                    let can_upgrade =
                        !root.batch_upgrading && !batch_upgrade_blocked_by_vip && upgradeable > 0;
                    let mut btn = div()
                        .id("batch-upgrade")
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(theme::size::CONTROL))
                        .w(px(140.0))
                        .rounded(px(theme::radius::ROW))
                        .text_size(theme::Text::Small.size());

                    if root.batch_upgrading && root.batch_upgrade_cancel {
                        // 已经点过取消，等正在下的那一首跑完：按钮不再响应，
                        // 文案说清在等什么，别让第二下点了没反应。
                        btn = btn
                            .bg(theme::surface_elevated())
                            .text_color(theme::text_faint());
                    } else if root.batch_upgrading {
                        // 升级中变「取消」：只停在下一首之前，正在下的那一首不打断。
                        btn = btn
                            .bg(theme::surface_elevated())
                            .text_color(theme::text())
                            .cursor_pointer()
                            .hover(|style| style.bg(theme::surface_hover()))
                            .on_click(cx.listener(
                                |root, _event: &ClickEvent, _window, cx| {
                                    root.cancel_batch_upgrade(cx);
                                },
                            ));
                    } else if can_upgrade {
                        btn = btn
                            .bg(theme::accent())
                            .text_color(theme::accent_foreground())
                            .cursor_pointer()
                            .hover(|style| style.opacity(0.9))
                            .on_click(cx.listener(
                                |root, _event: &ClickEvent, _window, cx| {
                                    root.start_batch_upgrade(cx);
                                },
                            ));
                    } else {
                        btn = btn
                            .bg(theme::surface_elevated())
                            .text_color(theme::text_faint());
                    }

                    btn.child(if root.batch_upgrading {
                        if root.batch_upgrade_cancel {
                            root.tr("正在停止…")
                        } else {
                            root.tr("取消")
                        }
                    } else {
                        root.tr("批量升级")
                    })
                }),
        )
        .into_any_element()
}

fn advanced_tab(root: &mut Root, window: &Window, cx: &mut Context<Root>) -> Vec<AnyElement> {
    let diagnostic = diagnostic_log_section(root, cx);
    let signer = signer_setting(root, window, cx);
    let config = config_setting(root, cx);
    vec![
        diagnostic,
        settings_section(root.tr("高级"), vec![signer, config]),
    ]
}

/// 高级 → 签名服务：一行摘要，点开才构造服务列表与表单。
fn signer_setting(root: &mut Root, window: &Window, cx: &mut Context<Root>) -> AnyElement {
    let display = if root.settings.signer_url.trim().is_empty() {
        root.tr("未配置").to_string()
    } else {
        root.language
            .localized_or_raw(sodam_core::signers::signer_display_name(
                &root.settings.signer_url,
            ))
    };
    let value = div()
        .min_w(px(0.0))
        .truncate()
        .text_size(theme::Text::Small.size())
        .text_color(theme::text_muted())
        .child(display)
        .into_any_element();
    let row = link_row(
        "signer-row",
        div()
            .text_size(theme::Text::Body.size())
            .text_color(theme::text())
            .child(root.tr("签名服务")),
        value,
        root.settings_signers_open,
        cx.listener(|root, _event: &ClickEvent, window, cx| {
            window.focus(&root.workspace_focus, cx);
            root.settings_select = None;
            root.settings_signers_open = !root.settings_signers_open;
            cx.notify();
        }),
    );
    let mut block = div().flex().flex_col().child(row);
    if root.settings_signers_open {
        block = block.child(signers_panel(root, window, cx));
    }
    block.into_any_element()
}

fn config_setting(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let path = sodam_core::Settings::config_path().display().to_string();
    let edit = div()
        .id("edit-config")
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .h(px(theme::size::CONTROL_SM))
        .px(px(theme::space::MD))
        .rounded(px(theme::radius::ROW))
        .bg(theme::surface_elevated())
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_hover()))
        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
            root.open_config_file(cx);
        }))
        .child(
            div()
                .text_size(theme::Text::Tiny.size())
                .text_color(theme::text_muted())
                .child(root.tr("编辑")),
        );
    div()
        .id("settings-config-row")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(theme::space::LG))
        .min_h(px(SETTINGS_ROW_H))
        .px(px(theme::space::SM))
        .border_b_1()
        .border_color(theme::border())
        .child(
            div()
                .flex_none()
                .text_size(theme::Text::Body.size())
                .text_color(theme::text())
                .child(root.tr("配置路径")),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(theme::space::SM))
                .min_w(px(0.0))
                .flex_1()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_muted())
                        .child(path),
                )
                .child(edit),
        )
        .into_any_element()
}

fn about_tab(root: &mut Root, cx: &mut Context<Root>) -> Vec<AnyElement> {
    let repository = env!("CARGO_PKG_REPOSITORY");
    let contributors = root.contributors.image().cloned();
    // 渲染路径每帧问一次该不该拉：在飞不叠加，失败按表退避，三次用完停手。
    root.ensure_contributors(cx, false);
    let card = div()
        .id("about-footer")
        .flex()
        .flex_col()
        .gap(px(theme::space::MD))
        .p(px(theme::space::SM))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(theme::space::MD))
                .child(
                    img("icons/sodam-logo.svg")
                        .size(px(36.0))
                        .flex_none()
                        .rounded(px(theme::radius::ROW))
                        .object_fit(ObjectFit::Cover),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .min_w(px(0.0))
                        .gap(px(theme::space::XS))
                        .child(
                            div()
                                .text_size(theme::Text::Small.size())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(format!("SodaM v{}", env!("CARGO_PKG_VERSION"))),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(theme::Text::Tiny.size())
                                .text_color(theme::text_muted())
                                .child(format!("GitHub: {repository}")),
                        ),
                )
                .child(
                    div()
                        .id("open-repository")
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(theme::size::CONTROL_SM))
                        .px(px(theme::space::MD))
                        .rounded(px(theme::radius::ROW))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::surface_hover()))
                        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                            root.open_github_repository(cx);
                        }))
                        .child(
                            svg()
                                .path(icons::path("chevron-right"))
                                .size(px(theme::ICON_SM))
                                .text_color(theme::text_faint()),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::SM))
                .pt(px(theme::space::SM))
                .border_t_1()
                .border_color(theme::border())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(theme::Text::Small.size())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(root.tr("贡献者")),
                        )
                        .child(
                            div()
                                .text_size(theme::Text::Tiny.size())
                                .text_color(theme::text_faint())
                                .child("contrib.rocks"),
                        ),
                )
                .child(if let Some(image) = contributors {
                    div()
                        .flex()
                        .w_full()
                        .justify_center()
                        .child(
                            img(Arc::clone(&image))
                                .w_full()
                                .h(px(64.0))
                                .object_fit(ObjectFit::Contain),
                        )
                        .into_any_element()
                } else if root.contributors.shows_retry() {
                    div()
                        .id("retry-contributors")
                        .h(px(64.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(theme::radius::ROW))
                        .bg(theme::surface_hover())
                        .cursor_pointer()
                        .hover(|style| style.opacity(0.85))
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_muted())
                        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                            // 用户显式重试：force 越过停手与新鲜图，begin 重开一整轮；
                            // 在飞时 should_fetch 拦住，不叠请求。
                            root.ensure_contributors(cx, true);
                        }))
                        .child(root.tr("图没出来，点一下重试"))
                        .into_any_element()
                } else {
                    // 没图且这一轮没失败过：只留 64px 灰底，不写「正在加载」，不可点。
                    div()
                        .h(px(64.0))
                        .rounded(px(theme::radius::ROW))
                        .bg(theme::surface_hover())
                        .into_any_element()
                }),
        )
        .into_any_element();
    vec![settings_section(root.tr("关于"), vec![card])]
}

/// 设置页右上「更多」菜单：退出应用收在这里。
fn settings_more_menu(
    root: &Root,
    cx: &mut Context<Root>,
    position: gpui::Point<gpui::Pixels>,
) -> AnyElement {
    gpui::deferred(
        gpui::anchored().snap_to_window().position(position).child(
            div()
                .id("settings-more-menu")
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                })
                .flex()
                .flex_col()
                .w(px(180.0))
                .p(px(theme::space::XS))
                .rounded(px(theme::radius::CARD))
                .bg(theme::surface_elevated())
                .border_1()
                .border_color(theme::border())
                .shadow_lg()
                .child(
                    div()
                        .id("quit-app")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(theme::space::SM))
                        .px(px(theme::space::SM))
                        .py(px(theme::space::XS))
                        .rounded(px(theme::radius::ROW))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::surface_hover()))
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text())
                        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                            root.settings_more_menu = None;
                            // 走退出闸门：先等设置写队列刷完，再真正退出（#198）。
                            root.request_quit(cx);
                        }))
                        .child(
                            svg()
                                .path(icons::path("x"))
                                .size(px(theme::ICON_SM))
                                .text_color(theme::text_muted()),
                        )
                        .child(root.tr("退出应用")),
                ),
        ),
    )
    .with_priority(2)
    .into_any_element()
}

pub(crate) fn settings_view(
    root: &mut Root,
    window: &Window,
    cx: &mut Context<Root>,
) -> AnyElement {
    let current_tab = root.settings_tab;
    let body: Vec<AnyElement> = match current_tab {
        SettingsTab::General => general_tab(root, cx),
        SettingsTab::Playback => playback_tab(root, cx),
        SettingsTab::Storage => storage_tab(root, cx),
        SettingsTab::Shortcuts => vec![super::shortcut_card::section(root, cx)],
        SettingsTab::Advanced => advanced_tab(root, window, cx),
        SettingsTab::About => about_tab(root, cx),
    };
    let more_open = root.settings_more_menu.is_some();
    let more_menu = root
        .settings_more_menu
        .map(|position| settings_more_menu(root, cx, position));
    let more_button = div()
        .id("settings-more")
        .flex()
        .items_center()
        .justify_center()
        .size(px(theme::size::CONTROL))
        .rounded(px(theme::radius::ROW))
        .cursor_pointer()
        .when(more_open, |this| this.bg(theme::surface_hover()))
        .hover(|style| style.bg(theme::surface_hover()))
        .on_click(cx.listener(|root, event: &ClickEvent, _window, cx| {
            root.settings_select = None;
            root.settings_more_menu = if root.settings_more_menu.is_some() {
                None
            } else {
                Some(event.position())
            };
            cx.notify();
        }))
        .child(
            div()
                .text_size(theme::Text::Large.size())
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme::text_muted())
                .child("···"),
        );
    let tab_buttons: Vec<AnyElement> = SettingsTab::ALL
        .into_iter()
        .map(|tab| {
            let active = tab == current_tab;
            div()
                .id(gpui::ElementId::Name(
                    format!("settings-tab-{}", tab.label_key()).into(),
                ))
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .flex_none()
                .h(px(SETTINGS_ROW_H))
                .px(px(theme::space::XS))
                .border_b_2()
                .border_color(if active {
                    theme::accent()
                } else {
                    gpui::transparent_black().into()
                })
                .cursor_pointer()
                .text_size(theme::Text::Body.size())
                .when(active, |this| {
                    this.text_color(theme::accent())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                })
                .when(!active, |this| {
                    this.text_color(theme::text_muted())
                        .hover(|style| style.text_color(theme::text()))
                })
                .on_click(cx.listener(move |root, _event: &ClickEvent, window, cx| {
                    window.focus(&root.workspace_focus, cx);
                    root.shortcut_capture = None;
                    root.clear_shortcut_note();
                    root.settings_tab = tab;
                    root.finish_middle_drag();
                    root.finish_eq_drag();
                    if let Ok(mut guard) = root.eq_bounds.lock() {
                        *guard = None;
                    }
                    root.settings_select = None;
                    root.settings_more_menu = None;
                    root.settings_scroll
                        .set_offset(gpui::point(px(0.0), px(0.0)));
                    cx.notify();
                }))
                .child(root.language.settings_tab_label(tab))
                .into_any_element()
        })
        .collect();

    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(theme::space::LG))
                .h(px(SETTINGS_ROW_H))
                .child(
                    div()
                        .text_size(theme::Text::Title.size())
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme::text())
                        .child(root.tr("设置")),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(theme::space::SM))
                        .child(super::theme_toggle(root, cx))
                        .child(more_button),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_none()
                .flex_wrap()
                .gap(px(if root.queue_open {
                    theme::space::XS
                } else {
                    theme::space::LG
                }))
                .px(px(theme::space::SM))
                .border_b_1()
                .border_color(theme::border())
                .children(tab_buttons),
        )
        .child(
            div()
                .id("settings-scroll")
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .gap(px(theme::space::SM))
                .overflow_y_scroll()
                .track_scroll(&root.settings_scroll)
                // 按下时上报自己是这次拖动的目标；之后移动、松开由根元素统一收。
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(|root, event: &MouseDownEvent, _window, _cx| {
                        root.begin_middle_drag(f32::from(event.position.y));
                    }),
                )
                .children(body),
        )
        .when_some(more_menu, |this, menu| this.child(menu))
        .into_any_element()
}
#[cfg(test)]
mod tests {
    use super::*;
    use sodam_core::cache::CacheUsage;

    #[test]
    fn audio_rate_options_match_supported_rates() {
        let shown: Vec<u32> = AUDIO_RATE_OPTIONS
            .iter()
            .map(|(rate, _, _)| *rate)
            .collect();
        assert_eq!(
            AUDIO_RATE_OPTIONS.len(),
            sodam_core::audio_config::SUPPORTED_RATES.len()
        );
        assert_eq!(shown, vec![44_100, 48_000, 96_000, 192_000]);
    }

    fn usage(bytes: u64, files: usize, songs: usize, incomplete: bool) -> CacheUsage {
        CacheUsage {
            bytes,
            files,
            songs,
            incomplete,
        }
    }

    fn both(audio: CacheUsage, covers: CacheUsage) -> CacheUsageSummary {
        CacheUsageSummary { audio, covers }
    }

    #[test]
    fn cache_usage_line_says_at_least_when_a_tree_could_not_be_read() {
        let totals = both(
            usage(2 * 1024 * 1024 * 1024, 10, 10, false),
            usage(1024 * 1024 * 1024, 20, 0, true),
        );

        let text = cache_usage_line(Language::Chinese, totals);
        assert!(
            text.starts_with("至少 3.00 GB"),
            "读不全时不能写成准确值：{text}"
        );
        assert!(text.contains("封面 20 张"), "{text}");

        let english = cache_usage_line(Language::English, totals);
        assert!(english.starts_with("At least "), "{english}");
    }

    #[test]
    fn cache_usage_line_is_exact_when_everything_was_read() {
        let totals = both(
            usage(2 * 1024 * 1024, 10, 3, false),
            usage(1024 * 1024, 2, 0, false),
        );

        let text = cache_usage_line(Language::Chinese, totals);
        assert!(text.starts_with("共 3.0 MB"), "{text}");
        assert!(text.contains("歌曲 3 首"), "{text}");
    }

    #[test]
    fn cache_usage_line_never_says_at_least_zero() {
        let nothing = usage(0, 0, 0, true);
        let text = cache_usage_line(Language::Chinese, both(nothing, nothing));
        assert_eq!(text, "暂时读不到缓存占用，稍后会自动重试");
        assert!(!text.contains("至少 0 B"));
    }

    #[test]
    fn cache_usage_line_says_unreadable_for_a_tree_that_read_nothing() {
        let audio_hidden = both(
            usage(0, 0, 0, true),
            usage(3 * 1024 * 1024 * 1024, 3, 0, false),
        );
        let text = cache_usage_line(Language::Chinese, audio_hidden);
        assert!(text.starts_with("至少 3.00 GB"), "{text}");
        assert!(text.contains("歌曲读不到"), "{text}");
        assert!(!text.contains("0 B"), "读不到的树不能写成 0 B：{text}");

        let covers_hidden = both(usage(2 * 1024 * 1024, 10, 3, false), usage(0, 0, 0, true));
        let text = cache_usage_line(Language::Chinese, covers_hidden);
        assert!(text.contains("封面读不到"), "{text}");
        assert!(!text.contains("0 B"), "读不到的树不能写成 0 B：{text}");

        // 另一棵是空的时候没有总数可写：报读得到的那棵，别整行说读不到。
        let audio_hidden_empty_covers = both(usage(0, 0, 0, true), usage(0, 0, 0, false));
        let text = cache_usage_line(Language::Chinese, audio_hidden_empty_covers);
        assert_eq!(text, "歌曲读不到（封面 0 张 0 B）", "{text}");
        assert!(!text.contains("至少"), "{text}");

        let covers_hidden_empty_audio = both(usage(0, 0, 0, false), usage(0, 0, 0, true));
        let text = cache_usage_line(Language::Chinese, covers_hidden_empty_audio);
        assert_eq!(text, "歌曲 0 首 0 B（封面读不到）", "{text}");
        assert!(!text.contains("至少"), "{text}");

        let english = cache_usage_line(Language::English, audio_hidden);
        assert!(english.contains("can't be read"), "{english}");
    }

    #[test]
    fn cache_usage_hint_only_explains_the_low_numbers() {
        let read = usage(1024, 1, 1, false);
        // 读到了数，但这一轮没读全。
        let partial = usage(2048, 2, 2, true);
        // 整棵树一个文件都没读到。
        let hidden = usage(0, 0, 0, true);

        let hint = cache_usage_hint(Language::Chinese, both(read, partial)).unwrap();
        assert!(hint.contains("数字可能偏小"), "{hint}");
        assert!(!hint.contains("上限"), "上限那句在上限旁边那一行：{hint}");

        assert!(
            cache_usage_hint(Language::Chinese, both(hidden, partial)).is_none(),
            "数字行已经写了「读不到」，别再说一遍"
        );
        assert!(cache_usage_hint(Language::Chinese, both(hidden, hidden)).is_none());
        assert!(cache_usage_hint(Language::Chinese, both(read, read)).is_none());
    }

    #[test]
    fn cache_blocked_hint_says_the_limit_may_not_apply_when_the_audio_tree_is_incomplete() {
        let mark = MaintenanceMark {
            completed_at: std::time::SystemTime::UNIX_EPOCH,
            audio_bytes: 0,
            cover_bytes: 0,
            incomplete: false,
        };

        let over_unreadable = both(usage(8192, 3, 3, true), usage(2048, 2, 2, true));
        assert_eq!(
            cache_blocked_hint(Language::Chinese, Some(&mark), over_unreadable, 4096),
            Some("上限可能暂时没生效"),
            "数字行下面那句会出现，重试承诺由它说"
        );

        let small_unreadable = both(usage(1024, 2, 2, true), usage(2048, 2, 2, true));
        assert!(
            cache_blocked_hint(Language::Chinese, Some(&mark), small_unreadable, 4096).is_none(),
            "读不全但没超限时，别凭一条 incomplete 就说上限没生效"
        );

        // 只有封面读不全：音频自己读全了，超限就该走「删不动」，不能说上限没生效。
        let over_with_cover_gap = both(usage(8192, 3, 3, false), usage(0, 0, 0, true));
        let over_mark = MaintenanceMark {
            audio_bytes: 8192,
            ..mark
        };
        assert!(
            cache_blocked_hint(
                Language::Chinese,
                Some(&over_mark),
                over_with_cover_gap,
                4096
            )
            .is_some_and(|hint| hint.contains("上次清理没能删到上限以下")),
            "音频读全了、上一轮也超着，就该说删不动"
        );
        assert!(
            cache_blocked_hint(Language::Chinese, Some(&mark), over_with_cover_gap, 4096).is_none(),
            "封面读不全不影响音频上限的判断"
        );

        let nothing = both(usage(0, 0, 0, true), usage(0, 0, 0, true));
        assert!(
            cache_blocked_hint(Language::Chinese, Some(&mark), nothing, 4096).is_none(),
            "一个字节都没读到时，数字那行已经说明读不到"
        );
        assert_eq!(
            cache_blocked_hint(Language::Chinese, None, over_unreadable, 4096),
            Some("上限可能暂时没生效"),
            "读不全这条不等维护结论：维护正在跑的时候也要提示"
        );

        // 封面整棵读不到时，数字行下面那句被收起：重试承诺由上限这条自己补上。
        let over_with_cover_hidden = both(usage(8192, 3, 3, true), usage(0, 0, 0, true));
        assert_eq!(
            cache_blocked_hint(Language::Chinese, Some(&mark), over_with_cover_hidden, 4096),
            Some("上限可能暂时没生效；稍后会自动重试")
        );
        assert!(cache_usage_hint(Language::Chinese, over_with_cover_hidden).is_none());
    }

    #[test]
    fn cache_blocked_hint_needs_both_the_last_round_and_now_over_limit() {
        let over = both(usage(2048, 1, 1, false), usage(0, 0, 0, false));
        let cleared = both(usage(0, 0, 0, false), usage(0, 0, 0, false));
        let mark = MaintenanceMark {
            completed_at: std::time::SystemTime::UNIX_EPOCH,
            audio_bytes: 2048,
            cover_bytes: 0,
            incomplete: false,
        };

        assert_eq!(
            cache_blocked_hint(Language::Chinese, Some(&mark), over, 1024),
            Some("上次清理没能删到上限以下：有文件正在使用或暂时删不掉，稍后会自动重试"),
            "数字行下面那句没出现，重试承诺由这条自己说"
        );

        // 封面读不全但读到了数：数字行下面那句会出现，这条不重复重试承诺。
        let over_with_cover_gap = both(usage(2048, 1, 1, false), usage(512, 2, 0, true));
        assert_eq!(
            cache_blocked_hint(Language::Chinese, Some(&mark), over_with_cover_gap, 1024),
            Some("上次清理没能删到上限以下：有文件正在使用或暂时删不掉")
        );
        assert!(
            cache_blocked_hint(Language::Chinese, Some(&mark), cleared, 1024).is_none(),
            "用户刚清过缓存，别再报上次删不动"
        );
        assert!(cache_blocked_hint(Language::Chinese, Some(&mark), over, 4096).is_none());
        assert!(cache_blocked_hint(Language::Chinese, None, over, 1024).is_none());
    }
}

/// 来源/状态小徽章：当前 / 内置。
pub(crate) fn badge_pill(label: impl Into<String>) -> AnyElement {
    div()
        .flex_none()
        .text_size(theme::Text::Tiny.size())
        .text_color(theme::text_muted())
        .px(px(6.0))
        .py(px(1.0))
        .rounded(px(theme::radius::PILL))
        .bg(theme::surface_hover())
        .child(label.into())
        .into_any_element()
}

/// 面板里的一句三级说明。
fn row_note(text: String) -> AnyElement {
    div()
        .px(px(theme::space::MD))
        .child(hint_line(text))
        .into_any_element()
}

/// 面板/列表行内小按钮（签名服务的测速 / 切换 / 删除 / 添加、EQ 恢复平直等）。
/// 样式跟随旧版式的小按钮语言（surface_elevated 底、Tiny 文本）。
pub(crate) fn small_button(
    id: impl Into<gpui::ElementId>,
    label: String,
) -> gpui::Stateful<gpui::Div> {
    small_button_inner(id, label, false)
}

/// 置灰但仍可点的小按钮：文字 `text_faint`、去掉 hover，光标仍保持手型，
/// 因为调用方仍绑 `on_click`，点击只写状态行说明为什么现在不能点。
pub(crate) fn small_button_blocked(
    id: impl Into<gpui::ElementId>,
    label: String,
) -> gpui::Stateful<gpui::Div> {
    small_button_inner(id, label, true)
}

fn small_button_inner(
    id: impl Into<gpui::ElementId>,
    label: String,
    blocked: bool,
) -> gpui::Stateful<gpui::Div> {
    let mut button = div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .h(px(theme::size::CONTROL_SM))
        .px(px(theme::space::MD))
        .rounded(px(theme::radius::ROW))
        .bg(theme::surface_elevated())
        .cursor_pointer()
        .text_size(theme::Text::Tiny.size());
    if blocked {
        button = button.text_color(theme::text_faint());
    } else {
        button = button
            .hover(|style| style.bg(theme::surface_hover()))
            .text_color(theme::text_muted());
    }
    button.child(label)
}

/// 签名服务面板（#321，旧版式视觉）：服务列表（展示名 / 完整地址 / 激活与内置徽章 /
/// token 掩码 / 延时，行操作测速 / 全部测速 / 切换 / 删除）、「添加服务」表单与
/// 「恢复内置」。红线：token 只以掩码出现，真实值不进任何文案。
fn signers_panel(root: &mut Root, window: &Window, cx: &mut Context<Root>) -> AnyElement {
    let mut panel = div()
        .flex()
        .flex_col()
        .gap(px(theme::space::XS))
        .px(px(theme::space::MD))
        .pb(px(theme::space::SM));

    // 标题行：「全部测速」靠右；进行中不可点（换「测速中…」态），避免整轮重复触发。
    panel = panel.child(
        div()
            .flex()
            .flex_row()
            .justify_end()
            .child(if root.signer_bulk_testing {
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(theme::size::CONTROL_SM))
                    .px(px(theme::space::MD))
                    .rounded(px(theme::radius::ROW))
                    .bg(theme::surface())
                    .text_size(theme::Text::Tiny.size())
                    .text_color(theme::text_faint())
                    .child(root.tr("测速中…"))
                    .into_any_element()
            } else {
                small_button("signer-test-all", root.tr("全部测速").to_string())
                    .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                        root.measure_all_signers(cx);
                    }))
                    .into_any_element()
            }),
    );

    for (index, service) in root.settings.signers.clone().into_iter().enumerate() {
        // 「当前」徽章按**运行时实际服务**（镜像字段）标注（PR #348 三轮审查）：
        // env 覆盖生效时 active_signer 指向的保存行并不是正在用的那台，按
        // 下标标会把「当前」标错行、还把「设为当前」按钮藏掉。
        let is_active = service.url.trim() == root.settings.signer_url.trim();
        // 行回调按地址解析（PR #348 二轮审查）：几个按钮各捕获一份 clone，
        // 点击时以当时列表里的地址重新定位，不捕获渲染时下标。
        let url_for_activate = service.url.clone();
        let url_for_remove = service.url.clone();
        let is_builtin = sodam_core::Settings::is_builtin_signer(&service.url);
        // 展示名可能是主机名，也可能是「无效地址」占位：占位要过一遍词典，
        // 主机名查不到就原样显示。
        let display = root
            .language
            .localized_or_raw(sodam_core::signers::signer_display_name(&service.url));
        // 第二行的完整地址：同样脱敏后上屏，解析不出主机时是「无效地址」。
        let endpoint = root
            .language
            .localized_or_raw(sodam_core::signers::display_endpoint(&service.url));
        // 「当前」行显示**生效** token 的掩码（PR #348 四审 L1593）：环境变量接管
        // 时正在用的凭据在镜像字段里，保存行里的是另一份（可能是空、也可能是
        // 被覆盖掉的旧值）。非当前行仍显示自己保存的那份。
        let masked = if is_active {
            sodam_core::signers::mask_token(&root.settings.signer_token)
        } else {
            sodam_core::signers::mask_token(&service.token)
        };
        let latency = match root.signer_latency.get(service.url.trim()) {
            Some(None) => root.tr("测速中…").to_string(),
            Some(Some(Ok(ms))) => root.localized("{} ms", &[ms.to_string()]),
            Some(Some(Err(reason))) => {
                // 地址校验失败与测速超时是我们自己的文案（词典 key），翻出来；
                // 其它网络类的错是 ureq 的原始消息，仍显示「失败」。
                if root.language.has_text(reason) {
                    root.language.localized_or_raw(reason.to_string())
                } else {
                    root.tr("失败").to_string()
                }
            }
            None => String::new(),
        };

        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(theme::space::SM))
            .px(px(theme::space::MD))
            .py(px(theme::space::SM))
            .rounded(px(theme::radius::ROW))
            .bg(theme::surface())
            // 左：展示名（激活项用主文本色）、徽章、token 掩码；第二行完整地址。
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w(px(0.0))
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(theme::space::SM))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(theme::Text::Body.size())
                                    .text_color(if is_active {
                                        theme::text()
                                    } else {
                                        theme::text_muted()
                                    })
                                    .child(display.clone()),
                            )
                            .when(is_active, |this| this.child(badge_pill(root.tr("当前"))))
                            .when(is_builtin, |this| this.child(badge_pill(root.tr("内置"))))
                            .when(!masked.is_empty(), |this| {
                                this.child(
                                    div()
                                        .flex_none()
                                        .text_size(theme::Text::Tiny.size())
                                        .text_color(theme::text_faint())
                                        .child(format!("Token {masked}")),
                                )
                            }),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(theme::Text::Tiny.size())
                            .text_color(theme::text_faint())
                            // 展示脱敏端点（PR #348 二轮审查，安全项）：去掉
                            // userinfo 与 query，这两段可能携带凭据，不上屏。
                            // 地址坏到解析不出主机时给「无效地址」，不回吐原文。
                            .child(endpoint),
                    ),
            );
        if !latency.is_empty() {
            row = row.child(
                div()
                    .flex_none()
                    .text_size(theme::Text::Small.size())
                    .text_color(theme::text_muted())
                    .child(latency),
            );
        }
        if !is_active {
            row = row.child(
                small_button(("signer-activate", index), root.tr("设为当前").to_string()).on_click(
                    cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                        // 点击时按地址解析（PR #348 二轮审查）：不捕获渲染时下标，
                        // 配置在两次绘制之间被外部重载也不会点错服务。
                        root.set_active_signer(url_for_activate.clone(), cx);
                    }),
                ),
            );
        }
        row = row.child(
            small_button(("signer-test", index), root.tr("测速").to_string()).on_click(
                cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                    root.measure_signer_latency(service.url.clone(), cx);
                }),
            ),
        );
        if !is_builtin {
            row = row.child(
                small_button(("signer-remove", index), root.tr("删除").to_string()).on_click(
                    cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                        root.remove_signer(url_for_remove.clone(), cx);
                    }),
                ),
            );
        }
        panel = panel.child(row);
    }

    panel = panel
        .child(row_note(root.tr("内置公共签名服务不可删除").to_string()))
        .child(signer_input_box(
            "signer-url-input",
            root.tr("服务地址").to_string(),
            &root.signer_url_field,
            &root.signer_url_focus,
            &root.signer_url_bounds,
            false,
            window,
            cx,
        ))
        .child(signer_input_box(
            "signer-token-input",
            root.tr("Token（可选，只存本机配置）").to_string(),
            &root.signer_token_field,
            &root.signer_token_focus,
            &root.signer_token_bounds,
            true,
            window,
            cx,
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(theme::space::SM))
                .child(
                    small_button("signer-add", root.tr("添加").to_string()).on_click(cx.listener(
                        |root, _event: &ClickEvent, _window, cx| {
                            root.submit_signer_form(cx);
                        },
                    )),
                )
                .child(
                    small_button(
                        "signer-restore-builtin",
                        root.tr("恢复内置公共签名").to_string(),
                    )
                    .on_click(cx.listener(
                        |root, _event: &ClickEvent, _window, cx| {
                            root.restore_builtin_signer(cx);
                        },
                    )),
                ),
        );

    panel.into_any_element()
}

/// 单行输入框（#321 表单）：搜索框同款交互的简化版——点击聚焦并把光标放到末尾，
/// 键盘编辑按键与 IME 走全局统一分发（`app_text` / `InputHandler` 按焦点路由）。
/// `mask=true`（token）时显示用掩码串：真实值不上屏，光标与选区映射到**掩码串**
/// 下标测量绘制（见 `masked_display_index`）；文本超宽时带水平滚动偏移，尾部与
/// 光标保持可见；提交时才读出真实值写入本地配置。
#[allow(clippy::too_many_arguments)]
fn signer_input_box(
    id: &'static str,
    placeholder: String,
    field: &TextField,
    focus: &gpui::FocusHandle,
    bounds_cell: &std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    mask: bool,
    window: &Window,
    cx: &mut Context<Root>,
) -> AnyElement {
    let focused = focus.is_focused(window);
    let input_focus = focus.clone();
    let input_entity = cx.entity();
    let bounds_cell = bounds_cell.clone();
    let raw = field.text().to_string();
    let display = if mask {
        sodam_core::signers::mask_token(&raw)
    } else {
        raw.clone()
    };
    let empty = display.is_empty();
    let caret = field.caret();
    let selection = field.selection_range();
    // 测量与绘制用同一个坐标系（PR #348 审查意见）：token 掩码时光标/选区
    // 先映射到掩码串的下标再测量（掩码串只有 8 个字形，按原文测量会把光标
    // 画到圆点右边很远或被裁掉）；普通输入框直接按原文测量。
    let measure_line = if mask {
        None
    } else {
        shape_input_line(&raw, window, theme::text())
    };
    let paint_line = shape_input_line(&display, window, theme::text());
    let (caret_x, selection_edges) = if mask {
        let map = |raw_byte: usize| {
            let display_index = masked_display_index(&raw, &display, raw_byte);
            paint_line
                .as_ref()
                .map(|line| line.x_for_index(display_index))
                .unwrap_or_else(|| px(0.0))
        };
        let (lead_chars, hidden_chars, _trimmed) = mask_char_layout(&raw);
        // 选区两端映射到掩码串后收缩成同一个点、且整个选区都落在隐藏前缀里
        // （PR #348 三轮审查）：展开成整段圆点的高亮——零宽高亮看起来是
        // 「没选中」，Backspace 却仍会删字符。只高亮圆点段，绝不露出原文。
        let end_char = raw[..selection.end.min(raw.len())].chars().count();
        let collapsed_in_hidden = !selection.is_empty() && end_char <= lead_chars + hidden_chars;
        let selection_edges = if selection.is_empty() {
            None
        } else if collapsed_in_hidden {
            let dots_end_byte = masked_display_index(
                &raw,
                &display,
                raw.char_indices()
                    .nth(lead_chars + hidden_chars)
                    .map(|(byte, _)| byte)
                    .unwrap_or(raw.len()),
            );
            let dots_end_x = paint_line
                .as_ref()
                .map(|line| line.x_for_index(dots_end_byte))
                .unwrap_or_else(|| px(0.0));
            Some((px(0.0), dots_end_x))
        } else {
            Some((map(selection.start), map(selection.end)))
        };
        (map(caret.min(field.len())), selection_edges)
    } else {
        let measure = |raw_byte: usize| {
            measure_line
                .as_ref()
                .map(|line| line.x_for_index(raw_byte))
                .unwrap_or_else(|| px(0.0))
        };
        (
            measure(caret.min(field.len())),
            if selection.is_empty() {
                None
            } else {
                Some((measure(selection.start), measure(selection.end)))
            },
        )
    };
    // 文本宽度供绘制闭包算水平滚动偏移（超宽时把尾部滚进可视区）。
    let text_width = paint_line
        .as_ref()
        .map(|line| line.width())
        .unwrap_or(px(0.0));

    div()
        .id(id)
        .relative()
        .track_focus(focus)
        .key_context(crate::shortcuts::INPUT_CONTEXT)
        .flex()
        .flex_row()
        .items_center()
        .h(px(theme::size::CONTROL_SM))
        .px(px(theme::space::SM))
        .rounded(px(theme::radius::ROW))
        .bg(theme::surface())
        .border_1()
        .border_color(if focused {
            theme::accent()
        } else {
            theme::border()
        })
        .text_color(theme::text())
        .cursor_text()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |root, _event: &MouseDownEvent, window, cx| {
                let focus_handle = if mask {
                    &root.signer_token_focus
                } else {
                    &root.signer_url_focus
                };
                window.focus(focus_handle, cx);
                // 简化交互：点击聚焦并把光标放到末尾（URL / token 都是整段输入）。
                if mask {
                    root.signer_token_field
                        .set_caret(root.signer_token_field.len());
                } else {
                    root.signer_url_field.set_caret(root.signer_url_field.len());
                }
                cx.notify();
            }),
        )
        .on_action(cx.listener(Root::text_backspace))
        .on_action(cx.listener(Root::text_delete))
        .on_action(cx.listener(Root::text_delete_word_backward))
        .on_action(cx.listener(Root::text_left))
        .on_action(cx.listener(Root::text_right))
        .on_action(cx.listener(Root::text_word_left))
        .on_action(cx.listener(Root::text_word_right))
        .on_action(cx.listener(Root::text_select_left))
        .on_action(cx.listener(Root::text_select_right))
        .on_action(cx.listener(Root::text_select_home))
        .on_action(cx.listener(Root::text_select_end))
        .on_action(cx.listener(Root::text_select_word_left))
        .on_action(cx.listener(Root::text_select_word_right))
        .on_action(cx.listener(Root::text_select_all))
        .on_action(cx.listener(Root::text_home))
        .on_action(cx.listener(Root::text_end))
        // token 字段禁用复制/剪切（PR #348 二轮审查，安全项）：掩码只改显示，
        // 共享的 copy/cut 会把明文 token 写进系统剪贴板，其他应用与剪贴板
        // 历史都能读到。Paste / Delete 不受影响，URL 字段的剪贴板动作保留。
        .when(!mask, |this| {
            this.on_action(cx.listener(Root::text_copy))
                .on_action(cx.listener(Root::text_cut))
        })
        .on_action(cx.listener(Root::text_paste))
        .on_action(cx.listener(Root::text_undo))
        .on_action(cx.listener(Root::text_redo))
        .on_action(cx.listener(Root::text_submit))
        .on_action(cx.listener(Root::text_cancel))
        .child(
            div()
                .relative()
                .flex()
                .items_center()
                .flex_1()
                .min_w(px(0.0))
                // 显式定高：容器里只有 absolute 的 canvas（无行盒高度），不显式
                // 定高整盒会塌成 0，canvas 拿到的 bounds 高度为 0、文字画到
                // 错误的位置（对照搜索框同款处理）。
                .h(px(theme::size::CONTROL_SM))
                .overflow_hidden()
                .when(empty && !focused, |this| {
                    this.child(
                        div()
                            .text_size(theme::Text::Small.size())
                            .text_color(theme::text_faint())
                            .child(placeholder),
                    )
                })
                .child(
                    canvas(
                        {
                            let bounds_cell = bounds_cell.clone();
                            move |bounds, _window, _cx| {
                                bounds_cell.set(Some(bounds));
                                bounds
                            }
                        },
                        move |bounds, _state, window, cx| {
                            let line_height = window.line_height();
                            let top = bounds.origin.y
                                + px((f32::from(bounds.size.height) - f32::from(line_height))
                                    / 2.0);
                            // 水平滚动偏移（PR #348 审查意见）：文本比输入框宽时，
                            // 文本、选区、光标一起平移，光标始终可见。每帧由当前
                            // 光标位置现算，无需额外状态：光标滚出右边→贴右沿，
                            // 再钳到文本实际宽度内。可见性与上限都算上 CARET_WIDTH
                            // （PR #348 二轮审查）：否则滚到最右时光标正好压在裁剪
                            // 线上整个被裁掉，看起来「末尾没有光标」（同搜索框）。
                            let available = f32::from(bounds.size.width);
                            let text_w = f32::from(text_width);
                            let caret_f = f32::from(caret_x);
                            let caret_w = f32::from(crate::app::CARET_WIDTH);
                            let max_offset = (text_w + caret_w - available).max(0.0);
                            let mut offset = 0.0f32;
                            if caret_f + caret_w - offset > available {
                                offset = caret_f + caret_w - available;
                            }
                            offset = offset.clamp(0.0, max_offset);
                            let offset = px(offset);
                            if let Some((start, end)) = selection_edges {
                                let quad = gpui::fill(
                                    gpui::Bounds::from_corners(
                                        gpui::point(
                                            bounds.origin.x + start - offset,
                                            bounds.origin.y,
                                        ),
                                        gpui::point(
                                            bounds.origin.x + end - offset,
                                            bounds.origin.y + bounds.size.height,
                                        ),
                                    ),
                                    theme::surface_selected(),
                                );
                                window.paint_quad(quad);
                            }
                            if let Some(line) = &paint_line {
                                let _ = line.paint(
                                    gpui::point(bounds.origin.x - offset, bounds.origin.y),
                                    line_height,
                                    gpui::TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                            if focused {
                                let caret = gpui::fill(
                                    gpui::Bounds::new(
                                        gpui::point(bounds.origin.x + caret_x - offset, top),
                                        gpui::size(crate::app::CARET_WIDTH, line_height),
                                    ),
                                    theme::accent(),
                                );
                                window.paint_quad(caret);
                            }
                            window.handle_input(
                                &input_focus,
                                gpui::ElementInputHandler::new(bounds, input_entity.clone()),
                                cx,
                            );
                        },
                    )
                    .absolute()
                    .size_full(),
                ),
        )
        .into_any_element()
}

/// 按窗口当前 text style 把一行文本 shape 出来；空串返回 None（画占位即可）。
fn shape_input_line(text: &str, window: &Window, color: gpui::Rgba) -> Option<gpui::ShapedLine> {
    if text.is_empty() {
        return None;
    }
    let style = window.text_style();
    let run = gpui::TextRun {
        len: text.len(),
        font: style.font(),
        color: gpui::Hsla::from(color),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    Some(window.text_system().shape_line(
        text.into(),
        style.font_size.to_pixels(window.rem_size()),
        &[run],
        None,
    ))
}

/// 原文字节下标 → 掩码显示串字节下标（PR #348 审查意见）：token 输入框画的是
/// `mask_token` 的输出（圆点段 + 末四位），光标与选区必须落在画出来的字形上。
/// 映射在 **trim 后的原文**上做（PR #348 二轮审查：掩码串由 trim 后的 token
/// 生成，`abcde ` 的光标在 `e` 之后要画在 `e` 之后，不能落进 `d` 里）；落在
/// 首尾空白上的下标映射到对应的显示端。规则：下标 0 在圆点段之前；隐藏区间
/// 内的下标吸附到圆点段末尾（选区罩住隐藏部分时不会出现没有字形的空白高亮）；
/// 露出段按字符平移；越界钳到显示串末尾。
/// 掩码布局（PR #348 三轮审查）：`(前导空白字符数, 隐藏字符数, trim 段字符数)`。
/// 掩码串由 trim 后的 token 生成，光标/选区换算都要在这套坐标里做。
fn mask_char_layout(raw: &str) -> (usize, usize, usize) {
    let lead_chars = raw[..raw.len() - raw.trim_start().len()].chars().count();
    let trimmed_chars = raw.trim().chars().count();
    let hidden = trimmed_chars.min(4);
    (lead_chars, trimmed_chars - hidden, trimmed_chars)
}

fn masked_display_index(raw: &str, display: &str, raw_byte: usize) -> usize {
    let raw_byte = raw_byte.min(raw.len());
    let char_index = raw[..raw_byte].chars().count();
    let (lead_chars, _hidden, trimmed_chars) = mask_char_layout(raw);
    let rel = char_index.saturating_sub(lead_chars).min(trimmed_chars);
    let visible = trimmed_chars.min(4);
    let hidden = trimmed_chars - visible;
    let display_char_count = display.chars().count();
    let dots = display_char_count.saturating_sub(visible);
    let target = if rel == 0 {
        0
    } else if rel <= hidden {
        dots
    } else {
        dots + (rel - hidden)
    };
    if target >= display_char_count {
        return display.len();
    }
    display
        .char_indices()
        .nth(target)
        .map(|(byte, _)| byte)
        .unwrap_or_else(|| display.len())
}

#[cfg(test)]
mod masked_input_tests {
    use super::masked_display_index;

    /// 映射规则：0 在圆点前；隐藏区间吸附圆点末尾；露出段平移；越界钳尾。
    #[test]
    fn maps_caret_into_masked_glyphs() {
        // "abcde" → "••••bcde"：隐藏 1 字符、露出 4 字符（按字符计，不含字节）。
        let raw = "abcde";
        let display = "••••bcde";
        assert_eq!(masked_display_index(raw, display, 0), 0);
        // 光标在 a 之后（隐藏区间）：吸附到圆点段末尾。
        assert_eq!(masked_display_index(raw, display, 1), "••••".len());
        // 光标在 c 之后（露出段第一个字符后）。
        assert_eq!(masked_display_index(raw, display, 2), "••••b".len());
        // 光标在末尾：钳到显示串末尾。
        assert_eq!(masked_display_index(raw, display, 5), display.len());
        // 越界字节下标同样钳尾。
        assert_eq!(masked_display_index(raw, display, 99), display.len());
    }

    /// `abcde `（尾随空格）：掩码按 trim 后的 token 生成，光标在 `e` 之后
    /// （字节 5）要画在 `e` 之后，而不是落进 `d` 里（PR #348 二轮审查）。
    #[test]
    fn maps_caret_against_trimmed_token() {
        let raw = "abcde ";
        let display = "••••bcde";
        // 光标在 `e` 之后、空格之前：显示串末尾。
        assert_eq!(masked_display_index(raw, display, 5), display.len());
        // 光标在最末尾（空格之后）：同样钳到显示端。
        assert_eq!(masked_display_index(raw, display, 6), display.len());
        // 前导空格：` abcde` 的光标在 `a` 之前（字节 1）映射到显示串开头。
        let raw = " abcde";
        assert_eq!(masked_display_index(raw, display, 0), 0);
        assert_eq!(masked_display_index(raw, display, 1), 0);
        assert_eq!(masked_display_index(raw, display, 2), "••••".len());
    }
}
