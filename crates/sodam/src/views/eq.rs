//! 设置页「音效」分区：均衡器开关、9 个内置预设 chips、180px 响应曲线与自动前级显示、
//! 保存按钮与自定义预设列表。

use super::settings::{badge_pill, hint_line, small_button};
use super::*;
use crate::ui::eq::{
    band_opacity, bypassed_bands, canvas_box, custom_save_blocked, format_gain_readout,
    preamp_display, preset_summary, visible_custom_presets, CUSTOM_PRESET_PREVIEW_LIMIT,
};
use sodam_core::eq::{
    CustomPreset, BAND_COUNT, BAND_LABELS, BUILTIN_PRESETS, CUSTOM_PRESET_LABEL_KEY,
};

fn chip_base(selected: bool) -> gpui::Div {
    div()
        .h(px(theme::size::CONTROL_SM))
        .px(px(theme::space::MD))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(theme::radius::ROW))
        .bg(if selected {
            theme::accent_soft()
        } else {
            theme::surface_elevated()
        })
        .text_color(if selected {
            theme::accent()
        } else {
            theme::text_muted()
        })
        .text_size(theme::Text::Small.size())
}

/// 保存按钮：20 条上限 / 编号耗尽时置灰、无 hover，但仍可点，点了只写状态行说明原因。
fn eq_save_button(label: &'static str, blocked: bool, cx: &mut Context<Root>) -> impl IntoElement {
    let mut button = div()
        .id("eq-save-custom")
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .h(px(theme::size::CONTROL_SM))
        .px(px(theme::space::MD))
        .rounded(px(theme::radius::ROW))
        .bg(theme::surface_elevated())
        .cursor_pointer()
        .text_size(theme::Text::Tiny.size())
        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
            root.save_eq_custom(cx);
        }));
    if blocked {
        button = button.text_color(theme::text_faint());
    } else {
        button = button
            .hover(|style| style.bg(theme::surface_hover()))
            .text_color(theme::text_muted());
    }
    button.child(label)
}

/// 自定义预设单行：名称 + 摘要 + 「设为当前」/「当前」徽章 + 「删除」。
fn custom_preset_row(
    root: &Root,
    preset: &CustomPreset,
    is_current: bool,
    cx: &mut Context<Root>,
) -> AnyElement {
    let name = match &preset.name {
        Some(name) => name.clone(),
        None => root.localized(CUSTOM_PRESET_LABEL_KEY, &[preset.id.to_string()]),
    };
    let summary = match preset_summary(&preset.bands) {
        None => root.tr("平直").to_string(),
        Some((max, min)) => root.localized("最大 {} dB · 最小 {} dB", &[max, min]),
    };
    let id = preset.id;
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(theme::space::SM))
        .px(px(theme::space::MD))
        .py(px(theme::space::SM))
        .rounded(px(theme::radius::ROW))
        .bg(theme::surface())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(theme::space::SM))
                .min_w(px(0.0))
                .flex_1()
                .child(
                    div()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(theme::Text::Body.size())
                        .text_color(if is_current {
                            theme::text()
                        } else {
                            theme::text_muted()
                        })
                        .child(name),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_faint())
                        .child(summary),
                ),
        );
    if is_current {
        row = row.child(badge_pill(root.tr("当前")));
    } else {
        row = row.child(
            small_button(
                ("eq-custom-activate", id as usize),
                root.tr("设为当前").to_string(),
            )
            .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                root.select_eq_custom(id, cx);
            })),
        );
    }
    row = row.child(
        small_button(
            ("eq-custom-remove", id as usize),
            root.tr("删除").to_string(),
        )
        .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
            root.delete_eq_custom(id, cx);
        })),
    );
    row.into_any_element()
}

pub(crate) fn section(root: &mut Root, cx: &mut Context<Root>) -> AnyElement {
    let bands = root.settings.eq.bands;
    let eq_snapshot = root.engine.eq_snapshot();
    let curve = root
        .eq_curve_cache
        .get_or_compute(&bands, eq_snapshot.decoder_sample_rate);
    let eq = &root.settings.eq;
    let enabled = eq.enabled;
    let bypassed = bypassed_bands(curve.effective_rate);
    let bypass_labels: Vec<&str> = bypassed
        .iter()
        .enumerate()
        .filter(|(_, dim)| **dim)
        .map(|(index, _)| BAND_LABELS[index])
        .collect();
    let preamp = preamp_display(
        eq,
        root.engine.has_track(),
        eq_snapshot,
        root.pending_track.is_some(),
    );
    let disabled_hint = (!enabled).then(|| root.tr("均衡器已关闭；开启后可调节曲线"));
    let bypass_hint = (!bypass_labels.is_empty())
        .then(|| root.localized("当前采样率下 {} 段不生效", &[bypass_labels.join(" / ")]));
    let reference_hint = curve
        .reference_rate
        .then(|| root.tr("曲线按 48 kHz 参考采样率示意"));
    let clipped_hint = curve.clipped.then(|| root.tr("曲线超出 ±12 dB 显示范围"));
    let drag_readout = root
        .eq_drag_band
        .filter(|_| root.eq_drag.scrubbing())
        .map(|band| {
            let label = BAND_LABELS[band].to_string();
            let gain = root.settings.eq.bands.0[band];
            root.localized("{} 段增益 {}", &[label, format_gain_readout(gain)])
        });
    let dragging_eq = drag_readout.is_some();
    let preamp_line =
        drag_readout.unwrap_or_else(|| root.localized("当前曲目自动前级 {}", &[preamp]));
    let preamp_hint = hint_line(root.tr("自动前级按当前曲线峰值预留 1 dB 余量，降低削波风险"));

    let reset_button = small_button("eq-reset-flat", root.tr("恢复平直").to_string()).on_click(
        cx.listener(|root, _event: &ClickEvent, _window, cx| {
            root.reset_eq_flat(cx);
        }),
    );
    let switch = crate::ui::switch::render(
        "eq-enabled-toggle",
        enabled,
        |root, _window, cx| {
            let next = !root.settings.eq.enabled;
            root.set_eq_enabled(next, cx);
        },
        cx,
    );

    let chips: Vec<_> = BUILTIN_PRESETS
        .into_iter()
        .map(|preset| {
            let selected = eq.preset == preset.id;
            let label = root.tr(preset.label_key);
            chip_base(selected)
                .id(format!("eq-preset-{}", preset.id))
                .hover(|style| style.bg(theme::surface_hover()))
                .cursor_pointer()
                .child(label)
                .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                    root.select_eq_builtin(preset.id, cx);
                }))
        })
        .collect();

    let labels = (0..BAND_COUNT).map(|index| {
        let dim = bypassed[index];
        div()
            .flex_1()
            .flex()
            .justify_center()
            .opacity(band_opacity(enabled, dim))
            .text_size(theme::Text::Tiny.size())
            .text_color(if dim {
                theme::text_faint()
            } else {
                theme::text_muted()
            })
            .child(BAND_LABELS[index])
    });

    let custom_total = eq.custom_presets.len();
    let save_label = if eq.preset_custom_id().is_some() {
        root.tr("另存为新预设")
    } else {
        root.tr("保存为自定义预设")
    };
    let save_button = eq_save_button(save_label, custom_save_blocked(eq), cx);
    let count_text = root.localized("已保存 {} / 20", &[custom_total.to_string()]);
    let custom_presets = visible_custom_presets(&eq.custom_presets, root.eq_custom_list_expanded);
    let empty_hint =
        (custom_total == 0).then(|| root.tr("还没有自定义预设；调好曲线后点「保存为自定义预设」"));
    let toggle_label = (custom_total > CUSTOM_PRESET_PREVIEW_LIMIT).then(|| {
        if root.eq_custom_list_expanded {
            root.tr("收起").to_string()
        } else {
            root.localized("显示全部 {} 条", &[custom_total.to_string()])
        }
    });

    div()
        .flex()
        .flex_col()
        .gap(px(theme::space::SM))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::XS))
                .child(
                    div()
                        .text_size(theme::Text::Large.size())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child(root.tr("音效")),
                )
                .child(
                    div()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(root.tr("调整播放时的声音风格，不改变音质档位")),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::XS))
                .child(
                    div()
                        .text_size(theme::Text::Body.size())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(root.tr("均衡器")),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(theme::space::LG))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(theme::space::XS))
                                .child(
                                    div()
                                        .text_size(theme::Text::Body.size())
                                        .text_color(theme::text())
                                        .child(root.tr("开启均衡器")),
                                )
                                .child(
                                    div()
                                        .text_size(theme::Text::Small.size())
                                        .text_color(theme::text_muted())
                                        .child(root.tr("关闭或平直时 EQ 不改变样本")),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(theme::space::SM))
                                .child(reset_button)
                                .child(switch),
                        ),
                )
                .child(hint_line(
                    root.tr("只把当前 10 段归零，保留开关状态和自定义预设"),
                )),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(theme::space::SM))
                .children(chips)
                .when(eq.preset == "custom", |this| {
                    this.child(chip_base(true).child(root.tr("自定义（未保存）")))
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::XS))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(preamp_line),
                )
                .child(
                    div()
                        .opacity(if dragging_eq { 0.0 } else { 1.0 })
                        .child(preamp_hint),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::XS))
                .child(canvas_box(
                    bands,
                    curve,
                    enabled,
                    bypassed,
                    root.eq_bounds.clone(),
                    cx,
                ))
                .child(div().flex().flex_row().w_full().children(labels))
                .children(disabled_hint.map(hint_line))
                .children(bypass_hint.map(hint_line))
                .children(reference_hint.map(hint_line))
                .children(clipped_hint.map(hint_line))
                .child(hint_line(
                    root.tr("竖条是各段增益，曲线是合成频响；拖动竖条调节"),
                )),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::XS))
                .child(div().flex().flex_row().child(save_button))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(theme::Text::Body.size())
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme::text())
                                .child(root.tr("自定义预设")),
                        )
                        .child(
                            div()
                                .text_size(theme::Text::Tiny.size())
                                .text_color(theme::text_muted())
                                .child(count_text),
                        ),
                )
                .children(custom_presets.into_iter().map(|preset| {
                    let is_current = eq.preset_custom_id() == Some(preset.id);
                    custom_preset_row(root, preset, is_current, cx)
                }))
                .children(toggle_label.map(|label| {
                    div()
                        .flex()
                        .flex_row()
                        .child(
                            small_button("eq-custom-toggle", label).on_click(cx.listener(
                                |root, _event: &ClickEvent, _window, cx| {
                                    root.toggle_eq_custom_list(cx);
                                },
                            )),
                        )
                }))
                .children(empty_hint.map(hint_line)),
        )
        .into_any_element()
}
