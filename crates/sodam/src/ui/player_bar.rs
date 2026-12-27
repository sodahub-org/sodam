//! 底部播放条 + 右侧队列抽屉。
//!
//! 布局（频域修订版）：单行播放条——左「封面 + 标题/歌手/收藏」、中「上一首 / 播放 /
//! 下一首 + 水平进度条」、右「音质胶囊 / 音效 / 播放模式 / 静音 + 音量 / 队列开关与计数」。
//! 队列抽屉按「接下来」呈现真实播放顺序，保留已播放历史、右键移除与中键拖动滚动。

use gpui::prelude::*;
use gpui::{
    canvas, div, px, svg, uniform_list, ClickEvent, Context, IntoElement, MouseButton,
    MouseDownEvent,
};

use crate::app::{Nav, Root, SettingsTab};
use crate::ui::artwork::{cover, icon_button};
use crate::ui::{icons, theme};
use sodam_core::queue::PlayMode;

/// 队列抽屉宽度（主界面与歌词页共用）。歌词页按它计算剩余可用宽度。
pub(crate) const QUEUE_DRAWER_W: f32 = 300.0;
/// 内联音量条宽度。测试要按实际宽度造 bounds，所以对外可见。
pub(crate) const VOLUME_TRACK_W: f32 = 80.0;
/// 滑块直径。动作层算「指针 x → 音量」时也要用它扣掉半个滑块，所以对外可见。
pub(crate) const VOLUME_THUMB: f32 = 11.0;
/// 音量条轨道粗细。
const VOLUME_TRACK_H: f32 = 3.0;
/// 音量条命中带高度：按下去好按的那段可点范围。
/// 直接取主题小控件尺寸（和旁边的音量图标按钮齐平）；要单独调命中带就改这一处。
pub(crate) const VOLUME_HIT_H: f32 = theme::size::CONTROL_SM;
/// 档位菜单宽度：最宽的一项是「自动」加它的说明，200 足够且不挤压播放条。
const QUALITY_MENU_W: f32 = 200.0;

/// 滑块左端离轨道左边的偏移：音量 0 时是 0，音量 1 时是「轨道宽 − 滑块直径」。
/// 画滑块和测试算中心都用它，保证两边是同一套几何。
pub(crate) fn volume_thumb_left(volume: f32) -> f32 {
    (VOLUME_TRACK_W - VOLUME_THUMB) * volume
}

fn transport_button(
    id: &'static str,
    icon: &'static str,
    size: f32,
    cx: &mut Context<Root>,
    action: fn(&mut Root, &mut Context<Root>),
) -> impl IntoElement {
    icon_button(id, icon, size, theme::text_muted())
        .flex_none()
        .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
            action(root, cx);
            cx.notify();
        }))
}

/// 内联音量滑条：细轨道 + 强调色已播段 + 圆形滑块，点或拖都能调。
///
/// 拖动会话的开与收都在根元素上：`on_mouse_down` 只负责「这次按压从滑条开始」，
/// 之后的移动由根元素按窗口坐标续跟，松手（含落在滑条外）也在根上收尾（#379）。
///
/// 外层高度是命中带 [`VOLUME_HIT_H`]，轨道和滑块按它居中，
/// 视觉位置与改前一致；只是上下多出来的留白也算可点区，按下去更好按。
fn volume_slider(root: &Root, cx: &mut Context<Root>) -> impl IntoElement {
    let volume = root.settings.volume;
    let hit = VOLUME_HIT_H;
    let filled = volume_thumb_left(volume);
    let slot_for_canvas = root.volume_track_bounds.clone();

    div()
        .relative()
        .flex()
        .items_center()
        .h(px(hit))
        .w(px(VOLUME_TRACK_W))
        .flex_none()
        .child(
            div()
                .absolute()
                .top(px((hit - VOLUME_TRACK_H) / 2.0))
                .left(px(0.0))
                .w(px(VOLUME_TRACK_W))
                .h(px(VOLUME_TRACK_H))
                .rounded(px(2.0))
                .bg(theme::surface_hover()),
        )
        .child(
            div()
                .absolute()
                .top(px((hit - VOLUME_TRACK_H) / 2.0))
                .left(px(0.0))
                .w(px(filled + VOLUME_THUMB / 2.0))
                .h(px(VOLUME_TRACK_H))
                .rounded(px(2.0))
                .bg(theme::accent()),
        )
        .child(
            div()
                .absolute()
                .top(px((hit - VOLUME_THUMB) / 2.0))
                .left(px(filled))
                .size(px(VOLUME_THUMB))
                .rounded_full()
                .bg(theme::text()),
        )
        .child(
            // 用 canvas 记录轨道在窗口里的位置，鼠标 x 才能换算成比例
            canvas(
                move |bounds: gpui::Bounds<gpui::Pixels>, _window, _cx| {
                    if let Ok(mut guard) = slot_for_canvas.lock() {
                        *guard = Some(bounds);
                    }
                },
                |_bounds, _state, _window, _cx| {},
            )
            .absolute()
            .size_full(),
        )
        .child(
            div()
                .id("volume-track")
                .absolute()
                .size_full()
                .cursor_pointer()
                // 只有从滑条上按下才算「这次拖动从我这开始」；之后的续跟和收尾都在根元素上做，
                // 这样指针移出滑条（甚至移出窗口）也能继续跟、松手也能收敛（#379）。
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |root, event: &MouseDownEvent, _window, cx| {
                        // 拖动期间外部配置重载不得把滑条值弹回去（#185），落盘等停手再说。
                        root.begin_volume_drag(f32::from(event.position.x));
                        cx.notify();
                    }),
                ),
        )
}

/// 进度条：拖动过程中只更新预览（不 seek），**松手才真正跳转**。
///
/// 之前是「每移动一次就 try_seek 一次」，解码器被反复打断，
/// 听起来像变速/鬼畜；sonora 的做法也是拖动预览、松手提交。
///
/// 拖动会话照样只在「从进度条上按下」时开启（`begin_progress_drag`），续跟和松手提交
/// 放在根元素上，这样松手落在进度条外也能按最后位置提交一次、并清掉预览（#379）。
fn progress_bar(
    root: &Root,
    progress: f32,
    loading: bool,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    let shown = root.progress_preview.unwrap_or(progress).clamp(0.0, 1.0);
    let slot_for_canvas = root.progress_track_bounds.clone();

    div()
        .relative()
        .flex()
        .items_center()
        .h(px(14.0))
        .flex_1()
        .min_w(px(40.0))
        .when(loading, |this| this.opacity(0.4))
        .child(
            div()
                .absolute()
                .top(px(5.5))
                .left(px(0.0))
                .right(px(0.0))
                .h(px(3.0))
                .rounded(px(2.0))
                .bg(theme::surface_hover()),
        )
        .child(
            div()
                .absolute()
                .top(px(5.5))
                .left(px(0.0))
                .h(px(3.0))
                .rounded(px(2.0))
                .bg(theme::accent())
                .w(gpui::relative(shown)),
        )
        .child(
            // 9px 圆形滑块：中心压在已播段右端；两端多出的半个滑块落在时间标签间隙里。
            div()
                .absolute()
                .top(px(2.5))
                .left(gpui::relative(shown))
                .ml(px(-4.5))
                .size(px(9.0))
                .rounded_full()
                .bg(theme::text()),
        )
        .child(
            canvas(
                move |bounds: gpui::Bounds<gpui::Pixels>, _window, _cx| {
                    if let Ok(mut guard) = slot_for_canvas.lock() {
                        *guard = Some(bounds);
                    }
                },
                |_bounds, _state, _window, _cx| {},
            )
            .absolute()
            .size_full(),
        )
        .child(
            div()
                .id("progress-track")
                .absolute()
                .size_full()
                .when(!loading, |this| this.cursor_pointer())
                // 只有从进度条上按下才开始拖动会话；续跟、松手提交都在根元素上做（#379）。
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |root, event: &MouseDownEvent, _window, cx| {
                        root.begin_progress_drag(f32::from(event.position.x));
                        cx.notify();
                    }),
                ),
        )
}

/// 档位 key（`auto` / `lossless` …）的显示名。设置页与播放条共用同一套说法。
pub(crate) fn quality_label(value: &str, language: crate::ui::i18n::Language) -> String {
    let intent = sodam_core::quality::QualityIntent::parse(value);
    match intent.label_key() {
        Some(key) => language.text(key).to_string(),
        // 认不出的档位原样显示，不硬翻成某一档
        None => intent.as_setting().to_string(),
    }
}

/// 引擎里的音质标签由核心层生成；这里按当前语言显示。
/// 档位名翻译。试听标注不在这里——它由 `PlaybackSnapshot::preview` 驱动，
/// 见 [`render`] 里那句 `quality.push_str(...)`。
pub(crate) fn localized_quality(raw: String, language: crate::ui::i18n::Language) -> String {
    if language.resolved().is_zh() {
        return raw;
    }
    // 档位名由核心层 `tier_label` 产出，新增档位时只要同步 `TIER_LABELS` 与词典，
    // 这里不用再维护一串手写 replace（漏一个就会在英文界面露出中文）。
    let mut text = raw;
    for label in sodam_core::quality::TIER_LABELS {
        let translated = language.text(label);
        if translated != label {
            text = text.replace(label, translated);
        }
    }
    // 旧缓存 sidecar 里 50 分档曾写作「标准」；按现行刻度它就是「流畅」：
    // 英文名 Standard 归 50 分档，70 分档（较高）是 High，两者不会撞名（#93 §5.3）。
    text.replace("标准", language.text("流畅"))
}

/// 播放条的档位菜单：勾选的是**意图**，徽章上显示的是**实际**档位。
pub(crate) fn quality_menu(
    root: &Root,
    cx: &mut Context<Root>,
    position: gpui::Point<gpui::Pixels>,
) -> impl IntoElement {
    let current = root.settings.quality_intent();
    let language = root.language;
    // 常驻的「所选 vs 实际」（#97）：状态行只有一个槽、只停 5 秒，又会被歌词加载、
    // 切档确认这些写入顶掉，方向说完就没了。菜单是意图的唯一入口，每次打开都现算，
    // 5 秒后、被顶掉后都还读得到。判定与两侧名字都来自核心层，这里只负责排版。
    // 只认当前这首自己的档位：切歌装载期间引擎快照可能还是上一首，拿它写「本曲」
    // 会把上一首的结论安到新曲目头上；下载失败后旧快照同理。
    let (snapshot_track_id, actual_rank) = root.engine.quality_state();
    let snapshot_is_current = root.pending_track.is_none()
        && root
            .queue
            .current()
            .is_some_and(|track| track.id == snapshot_track_id);
    let comparison = if snapshot_is_current {
        sodam_core::quality::visible_tier_comparison(&current, actual_rank)
    } else {
        None
    };
    let mismatch_notice = comparison.map(|mismatch| {
        // 与状态行同一句模板，参数用菜单里的短档名：读到的就是「所选 X，实际 Y」。
        root.localized(
            mismatch.direction.notice_key(),
            &[
                language.text(mismatch.selected).to_string(),
                language.text(mismatch.actual).to_string(),
            ],
        )
    });
    let rows = std::iter::once(sodam_core::quality::AUTO)
        .chain(sodam_core::quality::TIERS)
        .map(|value| {
            let chosen = sodam_core::quality::QualityIntent::parse(value) == current;
            let hint = if value == sodam_core::quality::AUTO {
                root.tr("自动选择账号可用的最高音质")
            } else {
                ""
            };
            div()
                .id(gpui::ElementId::Name(
                    format!("quality-menu-{value}").into(),
                ))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(theme::space::LG))
                .px(px(theme::space::SM))
                .py(px(theme::space::XS))
                .rounded(px(theme::radius::ROW))
                .cursor_pointer()
                .when(chosen, |this| this.bg(theme::surface_selected()))
                .hover(|style| style.bg(theme::surface_hover()))
                .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                    root.set_quality(value, cx);
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w(px(0.0))
                        .child(
                            div()
                                .text_size(theme::Text::Small.size())
                                .text_color(if chosen {
                                    theme::text()
                                } else {
                                    theme::text_muted()
                                })
                                .child(quality_label(value, language)),
                        )
                        .when(!hint.is_empty(), |this| {
                            this.child(
                                div()
                                    .text_size(theme::Text::Tiny.size())
                                    .text_color(theme::text_faint())
                                    .child(hint),
                            )
                        }),
                )
                .when(chosen, |this| {
                    this.child(
                        svg()
                            .path(icons::path("check"))
                            .size(px(theme::ICON_SM))
                            .text_color(theme::accent()),
                    )
                })
                .into_any_element()
        })
        .collect::<Vec<_>>();

    gpui::deferred(
        gpui::anchored().snap_to_window().position(position).child(
            div()
                .id("quality-menu")
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    // 菜单内的点击不要穿透到下层（否则会误触播放条其他按钮）
                    cx.stop_propagation();
                })
                .flex()
                .flex_col()
                .w(px(QUALITY_MENU_W))
                .p(px(theme::space::XS))
                .rounded(px(theme::radius::CARD))
                .bg(theme::surface_elevated())
                .border_1()
                .border_color(theme::border())
                .shadow_lg()
                .child(
                    div()
                        .px(px(theme::space::SM))
                        .py(px(theme::space::XS))
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_faint())
                        .child(root.tr("音质：从下一首生效")),
                )
                // 常驻的「所选 vs 实际」：不可点，只读当前这首的事实。放在表头下、选项上：
                // 表头讲意图与生效时机，这一行讲当前这首的实际情况；没有不符
                // （自动 / 未知 / 同名）时整行不出现。
                .when_some(mismatch_notice, |this, notice| {
                    this.child(
                        div()
                            .id("quality-menu-mismatch")
                            .px(px(theme::space::SM))
                            .pt(px(theme::space::XS))
                            .pb(px(theme::space::SM))
                            .border_b_1()
                            .border_color(theme::border())
                            .text_size(theme::Text::Tiny.size())
                            .text_color(theme::text_muted())
                            .child(notice),
                    )
                })
                .children(rows)
                // 回退规则只说一次（#93 §2.2）：档位是上限，曲库没有更低候选时由服务端回退。
                // 菜单是档位意图的唯一入口，播放条与设置页共用，说明放这里不会重复。
                .child(
                    div()
                        .px(px(theme::space::SM))
                        .pt(px(theme::space::XS))
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_faint())
                        .child(root.tr("没有可用档位时自动回退可用档位")),
                ),
        ),
    )
    .with_priority(2)
}

/// 已播放历史在队列里的下标（去掉当前曲目）。
fn played_history_indices(root: &Root) -> Vec<usize> {
    let tracks = root.queue.tracks();
    let current = root.queue.index();
    root.played_history
        .iter()
        .filter_map(|id| tracks.iter().position(|track| &track.id == id))
        .filter(|index| *index != current)
        .collect()
}

/// 抽屉「接下来」的真实顺序：列表循环在末尾回绕到开头，已出现在
/// 「已播放」里的曲目不再重复；随机播放沿用预先算好的轮次。
fn queue_upcoming(queue: &sodam_core::queue::Queue, history: &[usize]) -> Vec<usize> {
    let len = queue.len();
    let current = queue.index();
    let mut upcoming: Vec<usize> = queue
        .upcoming()
        .into_iter()
        .filter(|index| *index < len && *index != current)
        .collect();
    if queue.mode == PlayMode::ListLoop {
        for index in 0..len.min(current) {
            if !history.contains(&index) && !upcoming.contains(&index) {
                upcoming.push(index);
            }
        }
    }
    upcoming
}

/// 与队列抽屉「接下来」一致的数量；列表循环把尚未展示的回绕前缀也算上。
fn upcoming_count(root: &Root) -> usize {
    match root.queue.mode {
        PlayMode::RepeatOne => 0,
        PlayMode::ListLoop => {
            let current = root.queue.index();
            let len = root.queue.len();
            let direct = len.saturating_sub(current.saturating_add(1));
            if current == 0 {
                return direct;
            }
            let history = played_history_indices(root);
            let wrap = (0..len.min(current))
                .filter(|index| !history.contains(index))
                .count();
            direct + wrap
        }
        PlayMode::Shuffle => root.queue.upcoming().len(),
    }
}

/// 强调色描边（约 40% 不透明），用于音质胶囊。
fn accent_border() -> gpui::Rgba {
    let mut color = theme::accent();
    color.a = 0.4;
    color
}

/// 播放条右侧的音质胶囊：显示实际拉到的档位，点开选意图（沿用 `quality_menu`）。
fn quality_chip(label: String, mismatch: bool, cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .id("player-quality")
        .flex()
        .flex_none()
        .items_center()
        .min_w(px(0.0))
        .max_w(px(112.0))
        .overflow_hidden()
        .px(px(theme::space::SM))
        .py(px(1.0))
        .rounded(px(theme::radius::ART))
        .bg(theme::surface_elevated())
        .border_1()
        .border_color(if mismatch {
            theme::warning()
        } else {
            accent_border()
        })
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_hover()))
        .text_size(theme::Text::Tiny.size())
        .text_color(if mismatch {
            theme::warning()
        } else {
            theme::accent()
        })
        .on_click(cx.listener(|root, event: &ClickEvent, _window, cx| {
            root.quality_menu = Some(event.position());
            cx.notify();
        }))
        .child(div().min_w(px(0.0)).truncate().child(label))
}

/// 播放条右侧的音效入口：用四根竖条画均衡器图标，点击展开设置页「播放 → 均衡器」。
fn eq_button(enabled: bool, cx: &mut Context<Root>) -> impl IntoElement {
    let color = if enabled {
        theme::accent()
    } else {
        theme::text_muted()
    };
    let bar = |height: f32| div().w(px(2.5)).h(px(height)).rounded_full().bg(color);
    div()
        .id("player-eq")
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(theme::size::CONTROL_SM))
        .rounded(px(theme::radius::ROW))
        .when(enabled, |this| this.bg(theme::accent_soft()))
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_hover()))
        .on_click(cx.listener(|root, _event: &ClickEvent, window, cx| {
            root.set_nav(Nav::Settings, cx);
            window.focus(&root.workspace_focus, cx);
            root.settings_select = None;
            root.shortcut_capture = None;
            root.clear_shortcut_note();
            root.settings_scroll
                .set_offset(gpui::point(px(0.0), px(0.0)));
            root.settings_tab = SettingsTab::Playback;
            root.settings_eq_expanded = true;
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_end()
                .gap(px(2.0))
                .h(px(14.0))
                .child(bar(7.0))
                .child(bar(14.0))
                .child(bar(10.0))
                .child(bar(12.0)),
        )
}

/// 队列开关：列表图标 + 「接下来」数量，展开时高亮。
fn queue_toggle(open: bool, count: usize, cx: &mut Context<Root>) -> impl IntoElement {
    let color = if open {
        theme::accent()
    } else {
        theme::text_muted()
    };
    div()
        .id("queue")
        .flex()
        .flex_none()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(2.0))
        .h(px(theme::size::CONTROL_SM))
        .min_w(px(44.0))
        .px(px(theme::space::XS))
        .rounded(px(theme::radius::ROW))
        .when(open, |this| this.bg(theme::accent_soft()))
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_hover()))
        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
            root.queue_open = !root.queue_open;
            if root.queue_open {
                // 打开时把滚动位置锚到「接下来」的开头
                root.anchor_queue_scroll();
            } else {
                root.queue_menu = None;
            }
            cx.notify();
        }))
        .child(
            svg()
                .path(icons::path("list-end"))
                .size(px(theme::ICON))
                .text_color(color),
        )
        .child(
            div()
                .flex_none()
                .text_size(theme::Text::Tiny.size())
                .text_color(color)
                .child(count.to_string()),
        )
}

/// 渲染播放条。
pub fn render(root: &Root, cx: &mut Context<Root>) -> impl IntoElement {
    let language = root.language;
    let snapshot = root.engine.snapshot();
    let loading = root.pending_track.is_some();
    // 加载中显示「正在准备的这首」，而不是还在响的上一首 —— 否则会出现
    // 「界面显示 A、耳朵听到 B」的错位。
    let track = root.current_track();
    let title = track
        .as_ref()
        .map(|track| track.title.clone())
        .unwrap_or_else(|| language.text("未在播放").to_string());
    let artist = track
        .as_ref()
        .map(|track| track.artist.clone())
        .unwrap_or_else(|| language.text("选择一首歌开始播放吧").to_string());
    let detail = artist.clone();
    // 引擎错误（解码/设备）与一次播放尝试的失败都显示在这一行。
    // 一律过词典：引擎给的是运行时 String，`==` 梯子只覆盖写死的那两条，其余原样
    // 上屏——英文界面就会露出中文。查不到的（已经翻过的）原样返回。
    let error = if !snapshot.error.is_empty() {
        language.engine_error(&snapshot.error)
    } else {
        match root.playback_error.as_deref() {
            Some(text) => language.engine_error(text),
            None => String::new(),
        }
    };
    let progress = snapshot.progress_fraction();
    // 实际拉到的流音质（不是设置里的偏好档位）；是不是试听片段由布尔决定标注，
    // 不再从标签字符串里 `contains("试听")` —— 那样显示与状态就同一个事实两处真相。
    let mut quality = localized_quality(snapshot.quality.clone(), language);
    if snapshot.preview {
        quality.push_str(&format!(" · {}", root.tr("试听")));
    }
    // 与所选不符：实际档位低于或高于所选，两个方向共用同一个标记（#82）。
    // 每次现算——用户改了意图，旧结论就不该继续成立。实际档位未知（旧缓存没记分数、
    // 或分数算成 0）、意图为「自动」、两侧显示名相同时一律不标。
    // 方向与两侧由档位菜单顶部那行常驻说明给出（#97），状态行只在装载时播一次；
    // 徽章保持 #82 定下的单一「不符」标记，不再加方向。
    let intent = root.settings.quality_intent();
    let mismatch =
        sodam_core::quality::visible_tier_mismatch(&intent, snapshot.quality_rank).is_some();
    let quality_text = if mismatch {
        format!("{}·{}", root.tr("不符"), quality)
    } else {
        quality
    };
    let title_link_track = track.as_ref().cloned();
    let artist_link_track = track.as_ref().cloned();
    let volume = root.settings.volume;
    let liked = track
        .as_ref()
        .is_some_and(|track| root.liked_ids.contains(&track.id));
    let cover_path = track.as_ref().and_then(|track| root.cover_of(&track.cover));
    let mode_icon = root.queue.mode.icon();
    let queue_open = root.queue_open;
    let queue_count = upcoming_count(root);
    let eq_enabled = root.settings.eq.enabled;
    let quality_label = if quality_text.is_empty() {
        root.tr("音质偏好").to_string()
    } else {
        quality_text
    };

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(theme::space::LG))
        .h(px(theme::PLAYER_H))
        .w_full()
        .flex_none()
        .px(px(theme::space::XL))
        .bg(theme::deck_bg())
        .border_t_1()
        .border_color(theme::border())
        // 左：封面 + 标题/歌手/收藏
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(theme::space::MD))
                .w(px(240.0))
                .min_w(px(140.0))
                .flex_shrink(1.0)
                .child(
                    div()
                        .id("now-playing-cover")
                        .flex_none()
                        .cursor_pointer()
                        .hover(|style| style.opacity(0.82))
                        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                            root.open_playback(cx);
                        }))
                        .child(cover(
                            cover_path,
                            theme::size::PLAYER_THUMB,
                            theme::radius::ART,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .gap(px(theme::space::XS))
                        .child(
                            div()
                                .id("player-title-link")
                                .min_w(px(0.0))
                                .truncate()
                                .cursor_pointer()
                                .text_size(theme::Text::Body.size())
                                .text_color(theme::text())
                                .hover(|style| style.text_color(theme::accent()))
                                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener({
                                    move |root, _event: &ClickEvent, _window, cx| {
                                        if let Some(track) = title_link_track.as_ref() {
                                            root.open_track_album(track.clone(), cx);
                                        }
                                    }
                                }))
                                .child(title),
                        )
                        .child(
                            div()
                                .id("player-artist-link")
                                .min_w(px(0.0))
                                .truncate()
                                .cursor_pointer()
                                .text_size(theme::Text::Small.size())
                                .text_color(theme::text_muted())
                                .hover(|style| style.text_color(theme::accent()))
                                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener({
                                    move |root, _event: &ClickEvent, _window, cx| {
                                        if let Some(track) = artist_link_track.as_ref() {
                                            root.open_track_artist(track.clone(), cx);
                                        }
                                    }
                                }))
                                .child(detail),
                        )
                        .when(!error.is_empty(), |this| {
                            this.child(
                                div()
                                    .truncate()
                                    .text_size(theme::Text::Tiny.size())
                                    .text_color(theme::accent())
                                    .child(error),
                            )
                        }),
                )
                // 与封面、双行曲目信息同级，收藏按钮始终在播放栏中线上。
                .child(
                    div()
                        .id("player-like")
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(theme::size::CONTROL_SM))
                        .rounded(px(theme::radius::PILL))
                        .when(liked, |this| this.bg(theme::accent_soft()))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::surface_hover()))
                        .on_click(cx.listener({
                            let like_track = track.clone();
                            move |root, _event: &ClickEvent, _window, cx| {
                                if let Some(track) = like_track.clone() {
                                    root.toggle_like(track, cx);
                                }
                            }
                        }))
                        .child(
                            svg()
                                .path(icons::path(if liked { "heart-filled" } else { "heart" }))
                                .size(px(theme::ICON_SM))
                                .text_color(if liked {
                                    theme::accent()
                                } else {
                                    theme::text_muted()
                                }),
                        ),
                ),
        )
        // 中：传输控制
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(theme::space::MD))
                .flex_none()
                .child(transport_button(
                    "prev",
                    "skip-back",
                    theme::ICON_LG,
                    cx,
                    |root, cx| {
                        root.prev_track(cx);
                    },
                ))
                .child(
                    div()
                        .id("play-toggle")
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .size(px(42.0))
                        .rounded_full()
                        .bg(theme::accent())
                        .cursor_pointer()
                        .hover(|style| style.opacity(0.9))
                        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                            root.toggle_play(cx);
                            cx.notify();
                        }))
                        .child(if loading {
                            crate::ui::spinner::spinner(theme::ICON_LG, theme::accent_foreground())
                                .into_any_element()
                        } else {
                            svg()
                                .path(icons::path(if snapshot.playing { "pause" } else { "play" }))
                                .size(px(theme::ICON_LG))
                                .text_color(theme::accent_foreground())
                                .into_any_element()
                        }),
                )
                .child(transport_button(
                    "next",
                    "skip-forward",
                    theme::ICON_LG,
                    cx,
                    |root, cx| {
                        root.next_track(cx);
                    },
                )),
        )
        // 中右：水平进度
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(theme::space::SM))
                .flex_1()
                .min_w(px(120.0))
                .child(
                    div()
                        .flex_none()
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_faint())
                        .child(snapshot.position_label()),
                )
                .child(progress_bar(root, progress, loading, cx))
                .child(
                    div()
                        .flex_none()
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_faint())
                        .child(snapshot.duration_label()),
                ),
        )
        // 右：音质 / 音效 / 播放模式 / 静音 + 音量 / 队列开关与计数
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(theme::space::SM))
                .flex_none()
                .child(quality_chip(quality_label, mismatch, cx))
                .child(eq_button(eq_enabled, cx))
                .when(!root.queue_origin.is_feed_like(), |bar| {
                    bar.child(
                        // 播放模式：列表循环 / 单曲循环 / 随机播放，点击轮换。
                        // 推荐流与听歌模式不显示——那边的歌由服务端持续追加，
                        // 播放模式没有意义。
                        icon_button("play-mode", mode_icon, theme::ICON, theme::text_muted())
                            .flex_none()
                            .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                                root.cycle_play_mode(cx);
                            })),
                    )
                })
                .child(
                    icon_button(
                        "volume",
                        if volume <= 0.01 {
                            "volume-x"
                        } else {
                            "volume-2"
                        },
                        theme::ICON,
                        theme::text_muted(),
                    )
                    .flex_none()
                    .on_click(cx.listener(
                        |root, _event: &ClickEvent, _window, cx| {
                            root.toggle_mute();
                            cx.notify();
                        },
                    )),
                )
                .child(volume_slider(root, cx))
                .child(queue_toggle(queue_open, queue_count, cx)),
        )
}

// ---------------------------------------------------------------------------
// 右侧队列抽屉（「接下来」视图，虚拟列表）
// ---------------------------------------------------------------------------

/// 抽屉里的一行：分区标题、曲目或说明。用**同一个高度**排布，
/// 这样可以用 `uniform_list` 虚拟化（只渲染可见的十来行）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueSlot {
    /// 「已播放」分区标题（带该段数量）。
    History(usize),
    /// 有历史时用来分隔「接下来」的分区标题（带该段数量）。
    Upcoming(usize),
    Track {
        /// 真实队列下标（跳转、移除都用它，不做重编号）。
        index: usize,
        /// 是否属于「接下来」段；打开抽屉时锚定到第一行接下来曲目。
        upcoming: bool,
    },
    /// 没有下一首时的说明行（例如单曲循环）。
    Note,
}

/// 和「我喜欢的音乐」列表保持一致的行高（虚拟列表要求等高）。
const QUEUE_ROW_H: f32 = theme::size::LIST_ROW;

/// 队列抽屉的槽位：当前歌曲不重复出现在队列里，只呈现「已播放」与「接下来」。
///
/// * 「已播放」= 真实播过的歌（`root.played_history` 按播放顺序追加，最近在后），
///   过滤掉当前歌；保持时序：最老的在顶，刚播完的一首紧邻「接下来」。
/// * 「接下来」= `Queue::upcoming()` 的真实播放顺序：列表循环是列表顺序，
///   随机播放是预先算好的随机轮次，单曲循环为空。不按 `current + 1..len`
///   顺序伪造——随机模式下那样显示的和实际播放不符。
fn queue_slots(root: &Root) -> Vec<QueueSlot> {
    let mut slots = Vec::new();

    let history = played_history_indices(root);
    let upcoming = queue_upcoming(&root.queue, &history);

    if !history.is_empty() {
        slots.push(QueueSlot::History(history.len()));
        for index in history {
            slots.push(QueueSlot::Track {
                index,
                upcoming: false,
            });
        }
    }
    if !upcoming.is_empty() {
        if !slots.is_empty() {
            slots.push(QueueSlot::Upcoming(upcoming.len()));
        }
        for index in upcoming {
            slots.push(QueueSlot::Track {
                index,
                upcoming: true,
            });
        }
    } else if !slots.is_empty() {
        // 有历史、没有下一首（单曲循环或已播到末尾）：补一行说明，不伪造曲目。
        slots.push(QueueSlot::Note);
    }
    slots
}

/// 打开抽屉时锚定的行号：第一首「接下来」的曲目（有历史时是它的分区标题）。
pub fn now_playing_slot(root: &Root) -> usize {
    queue_slots(root)
        .iter()
        .position(|slot| match slot {
            QueueSlot::Upcoming(_) => true,
            QueueSlot::Track { upcoming, .. } => *upcoming,
            _ => false,
        })
        .unwrap_or(0)
}

/// 抽屉里的分区标题行（和曲目同高，方便虚拟列表统一排版）。
fn queue_section_row(title: &str) -> gpui::AnyElement {
    div()
        .w_full()
        .flex()
        .items_center()
        .h(px(QUEUE_ROW_H))
        .px(px(theme::space::SM))
        .text_size(theme::Text::Tiny.size())
        .text_color(theme::text_faint())
        .child(title.to_string())
        .into_any_element()
}

/// 没有下一首时的说明行：保留行高，让虚拟列表仍然等高。
fn queue_note_row(note: &str) -> gpui::AnyElement {
    div()
        .w_full()
        .flex()
        .items_center()
        .h(px(QUEUE_ROW_H))
        .px(px(theme::space::SM))
        .text_size(theme::Text::Tiny.size())
        .text_color(theme::text_faint())
        .child(note.to_string())
        .into_any_element()
}

/// 队列里没有可展示行时的空状态：空队列给「去发现音乐」，单曲循环说明原因。
fn queue_empty_state(root: &Root, cx: &mut Context<Root>) -> gpui::AnyElement {
    let language = root.language;
    let empty_queue = root.queue.is_empty();
    let repeat_one = root.queue.mode == PlayMode::RepeatOne;
    let message = if empty_queue {
        language.text("队列已空")
    } else if repeat_one {
        language.text("单曲循环中，暂无接下来的曲目")
    } else {
        language.text("没有接下来的曲目")
    };
    let icon = if repeat_one { "repeat-1" } else { "list-end" };
    let mut state = div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .gap(px(theme::space::MD))
        .px(px(theme::space::LG))
        .child(
            svg()
                .path(icons::path(icon))
                .size(px(theme::ICON_XL))
                .text_color(theme::text_faint()),
        )
        .child(
            div()
                .text_size(theme::Text::Small.size())
                .text_color(theme::text_muted())
                .child(message),
        );
    if empty_queue {
        state = state.child(
            div()
                .id("queue-empty-discover")
                .flex()
                .items_center()
                .justify_center()
                .h(px(theme::size::CONTROL_SM))
                .px(px(theme::space::MD))
                .rounded(px(theme::radius::ROW))
                .bg(theme::accent_soft())
                .text_size(theme::Text::Small.size())
                .text_color(theme::accent())
                .cursor_pointer()
                .hover(|style| style.bg(theme::surface_hover()))
                .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                    root.queue_open = false;
                    root.activate_recommendation(cx);
                    cx.notify();
                }))
                .child(root.tr("去发现音乐")),
        );
    }
    state.into_any_element()
}

/// 全局右侧队列抽屉；歌词页与其他页面共用同一实例。
pub fn queue_drawer(root: &Root, cx: &mut Context<Root>, own_titlebar: bool) -> impl IntoElement {
    use std::sync::Arc;

    let language = root.language;
    let slots_vec = queue_slots(root);
    let upcoming: Vec<usize> = slots_vec
        .iter()
        .filter_map(|slot| match slot {
            QueueSlot::Track {
                index,
                upcoming: true,
            } => Some(*index),
            _ => None,
        })
        .collect();
    let upcoming_count = upcoming.len();
    let list_tracks = root.queue_cache.1.clone();
    let total_seconds: i64 = upcoming
        .iter()
        .filter_map(|index| list_tracks.get(*index))
        .map(|track| track.duration_seconds.max(0))
        .sum();
    let minutes = (total_seconds / 60).max(0);
    let note_text = if root.queue.mode == PlayMode::RepeatOne {
        language.text("单曲循环中，暂无接下来的曲目").to_string()
    } else if root.queue.mode == PlayMode::ListLoop {
        language.text("列表循环将从头继续").to_string()
    } else {
        language.text("没有接下来的曲目").to_string()
    };

    let list: gpui::AnyElement = if slots_vec.is_empty() {
        queue_empty_state(root, cx)
    } else {
        let slots = Arc::new(slots_vec);
        let count = slots.len();
        let tracks = list_tracks;
        let covers = root.cover_store.paths_handle();
        let cover_mailbox = root.cover_mailbox.clone();
        let liked_ids = root.liked_ids.clone();
        // 渲染只读快照：只含已确认结论，见 UnplayableTracks::snapshot。
        let unplayable = root.unplayable.snapshot();
        let entity = cx.entity();
        let note = note_text;
        uniform_list("queue-drawer-list", count, move |range, _window, _cx| {
            range
                .map(|slot_index| {
                    let slot = slots[slot_index];
                    match slot {
                        QueueSlot::History(count) => {
                            queue_section_row(&language.textf("已播放 · {} 首", &[count.to_string()]))
                        }
                        QueueSlot::Upcoming(count) => {
                            queue_section_row(&language.textf("接下来 · {} 首", &[count.to_string()]))
                        }
                        QueueSlot::Note => queue_note_row(&note),
                        QueueSlot::Track { index, upcoming: _ } => {
                            let Some(track) = tracks.get(index) else {
                                return div().h(px(QUEUE_ROW_H)).into_any_element();
                            };
                            let url = &track.cover;
                            let lookup = covers.lookup(url);
                            // 只有渲染出来的行才排队取封面（虚拟列表只渲染可见行）
                            if lookup.should_request {
                                cover_mailbox.request(url);
                            }
                            let title = track.title.clone();
                            let artist = track.artist.clone();
                            let duration = track.duration_label();
                            // 标记只说「是哪一首」，不禁用、不隐藏：点击行为保持不变。
                            let marked = unplayable.contains(&track.id);
                            let entity = entity.clone();
                            div()
                                .id(("queue-slot", slot_index))
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(theme::space::MD))
                                .h(px(QUEUE_ROW_H))
                                .px(px(theme::space::SM))
                                .rounded(px(theme::radius::ROW))
                                .cursor_pointer()
                                .hover(|style| style.bg(theme::surface_hover()))
                                .on_click({
                                    let entity = entity.clone();
                                    move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                                        entity.update(cx, |root, cx| {
                                            root.queue_menu = None;
                                            root.jump_in_queue(index, cx);
                                            cx.notify();
                                        });
                                    }
                                })
                                .on_mouse_down(MouseButton::Right, {
                                    let entity = entity.clone();
                                    let track_id = track.id.clone();
                                    move |event: &MouseDownEvent, _window, cx: &mut gpui::App| {
                                        let position = event.position;
                                        entity.update(cx, |root, cx| {
                                            // 正在播放的曲目不弹菜单：它不能从队列移除
                                            // （还挂在引擎上）。除了当前下标，还要拦「引擎仍在播
                                            // 但下标已跳走」的 pending 窗口（收尾瞬间切歌）。
                                            let engine_id = root.engine.snapshot().track_id;
                                            if track_id == engine_id {
                                                return;
                                            }
                                            root.queue_menu = Some((index, position));
                                            cx.notify();
                                        });
                                    }
                                })
                                .child(cover(
                                    lookup.path,
                                    theme::size::ROW_ART,
                                    theme::radius::ART,
                                ))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(theme::space::XS))
                                                // 与列表行一致：标记前置，歌名再长也不会
                                                // 把图标推到行尾、读成挂在时长上。
                                                .when(marked, |this| {
                                                    this.child(super::unplayable_mark())
                                                })
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w(px(0.0))
                                                        .truncate()
                                                        .text_size(theme::Text::Body.size())
                                                        .text_color(theme::text())
                                                        .child(title),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(theme::Text::Small.size())
                                                .text_color(theme::text_muted())
                                                .child(artist),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(40.0))
                                        .text_right()
                                        .text_size(theme::Text::Small.size())
                                        .text_color(theme::text_faint())
                                        .child(duration),
                                )
                                .child(
                                    div()
                                        .id(("queue-like", slot_index))
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(theme::size::CONTROL_SM))
                                        .rounded(px(theme::radius::PILL))
                                        .cursor_pointer()
                                        .hover(|style| style.bg(theme::surface_hover()))
                                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click({
                                            let entity = entity.clone();
                                            let like_track = track.clone();
                                            move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                                                entity.update(cx, |root, cx| {
                                                    root.toggle_like(like_track.clone(), cx);
                                                });
                                            }
                                        })
                                        .child(
                                            svg()
                                                .path(icons::path(if liked_ids.contains(&track.id) {
                                                    "heart-filled"
                                                } else {
                                                    "heart"
                                                }))
                                                .size(px(theme::ICON_SM))
                                                .text_color(if liked_ids.contains(&track.id) {
                                                    theme::accent()
                                                } else {
                                                    theme::text_faint()
                                                }),
                                        ),
                                )
                                .into_any_element()
                        }
                    }
                })
                .collect::<Vec<_>>()
        })
        .flex_1()
        .min_h(px(0.0))
        .track_scroll(&root.queue_scroll)
        // 按下时上报自己是这次拖动的目标；移动、松开由根元素统一收，
        // 这样鼠标拖出抽屉也还滚这一个列表，不误滚后面的页面。
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(|root, event: &MouseDownEvent, _window, _cx| {
                root.begin_middle_drag_queue(f32::from(event.position.y));
            }),
        )
        .into_any_element()
    };

    let menu_tracks = root.queue_cache.1.clone();
    let menu = root.queue_menu.and_then(|(index, position)| {
        let track = menu_tracks.get(index)?.clone();
        Some((index, position, track))
    });

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(theme::space::SM))
        .h(px(theme::TOOLBAR_H))
        .flex_none()
        .px(px(theme::space::LG))
        .border_b_1()
        .border_color(theme::border())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(theme::space::SM))
                .min_w(px(0.0))
                .child(
                    div()
                        .text_size(theme::Text::Large.size())
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme::text())
                        .child(root.tr("接下来")),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_faint())
                        .child(language.textf("{} 首", &[upcoming_count.to_string()])),
                ),
        )
        .child(
            icon_button("drawer-close", "x", theme::ICON_SM, theme::text_muted())
                .flex_none()
                .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                    root.queue_open = false;
                    root.queue_menu = None;
                    cx.notify();
                })),
        );

    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(theme::space::SM))
        .h(px(theme::TOOLBAR_H))
        .flex_none()
        .px(px(theme::space::LG))
        .border_t_1()
        .border_color(theme::border())
        .text_size(theme::Text::Tiny.size())
        .text_color(theme::text_muted())
        .child(language.textf("共 {} 分钟", &[minutes.to_string()]))
        .when(!root.queue_origin.is_feed_like(), |this| {
            this.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(theme::space::XS))
                    .child(
                        svg()
                            .path(icons::path(root.queue.mode.icon()))
                            .size(px(theme::ICON_SM))
                            .text_color(theme::text_faint()),
                    )
                    .child(
                        div()
                            .text_color(theme::text_faint())
                            .child(language.text(root.queue.mode.label())),
                    ),
            )
        });

    div()
        .relative()
        .flex()
        .flex_col()
        .h_full()
        .w(px(QUEUE_DRAWER_W))
        .flex_none()
        .min_h(px(0.0))
        .bg(theme::sidebar_bg())
        .border_l_1()
        .border_color(theme::border())
        // 独立队列面板也铺到顶部，列表头避开自绘标题栏的窗口按钮。
        .when(own_titlebar, |this| {
            this.pt(px(super::titlebar::STRIP_HEIGHT))
        })
        .child(header)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .px(px(theme::space::SM))
                .pb(px(theme::space::SM))
                .child(list),
        )
        .child(footer)
        .when_some(menu, |this, (index, position, track)| {
            this.child(
                gpui::deferred(
                    gpui::anchored()
                        .snap_to_window()
                        .position(gpui::point(position.x, position.y))
                        .child(
                            div()
                                .id("queue-menu")
                                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                                    // 菜单内的点击不要穿透到下层行（否则会触发切歌）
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
                                        .px(px(theme::space::SM))
                                        .py(px(theme::space::XS))
                                        .truncate()
                                        .text_size(theme::Text::Tiny.size())
                                        .text_color(theme::text_faint())
                                        .child(track.title.clone()),
                                )
                                .child(
                                    div()
                                        .id("queue-remove")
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
                                        .on_click(cx.listener(
                                            move |root, _event: &ClickEvent, _window, cx| {
                                                root.remove_from_queue(index, cx);
                                            },
                                        ))
                                        .child(
                                            svg()
                                                .path(icons::path("x"))
                                                .size(px(theme::ICON_SM))
                                                .text_color(theme::text_muted()),
                                        )
                                        .child(root.tr("从队列移除")),
                                ),
                        ),
                )
                .with_priority(2),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::{localized_quality, queue_upcoming};
    use crate::ui::i18n::Language;

    #[test]
    fn list_loop_upcoming_wraps_without_repeating_played_history() {
        let tracks: Vec<sodam_core::models::TrackItem> = (0..3)
            .map(|index| sodam_core::models::TrackItem {
                id: index.to_string(),
                ..Default::default()
            })
            .collect();
        let mut queue = sodam_core::queue::Queue::new(tracks);
        queue.jump(2);
        assert_eq!(queue_upcoming(&queue, &[]), vec![0, 1]);
        assert_eq!(queue_upcoming(&queue, &[1]), vec![0]);
        queue.jump(1);
        assert_eq!(queue_upcoming(&queue, &[]), vec![2, 0]);
        assert_eq!(queue_upcoming(&queue, &[0]), vec![2]);
    }

    /// 徽章文本是“档位名 + 码率”的拼接，翻译必须只换档位名、保留码率。
    #[test]
    fn localized_quality_translates_every_tier_and_keeps_bitrate() {
        let cases = [
            ("无损 871k", "Lossless 871k"),
            ("Hi-Res 无损 871k", "Hi-Res Lossless 871k"),
            ("Hi-Res 320k", "Hi-Res 320k"),
            ("杜比全景声 768k", "Dolby Atmos 768k"),
            ("极高 320k", "Very High 320k"),
            ("较高 256k", "High 256k"),
            // 旧缓存 sidecar 里 50 分档曾写作「标准」；按现行刻度就是「流畅」（Standard）。
            ("标准 128k", "Standard 128k"),
            ("省流 96k", "Data saver 96k"),
            ("未知", "Unknown"),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                localized_quality(raw.to_string(), Language::English),
                expected,
                "{raw}"
            );
        }
    }

    #[test]
    fn localized_quality_passes_chinese_through_unchanged() {
        for raw in [
            "无损 871k",
            "Hi-Res 无损 871k",
            "Hi-Res 320k",
            "杜比全景声 768k",
            "省流 96k",
            "未知",
        ] {
            assert_eq!(
                localized_quality(raw.to_string(), Language::Chinese),
                raw,
                "{raw}"
            );
        }
    }
}
