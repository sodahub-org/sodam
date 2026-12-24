//! 设置页「音效」分区：均衡器开关、9 个内置预设 chips、180px 响应曲线与自动前级显示。
//!
//! 本刀只做壳子与非拖动交互（开关 / 预设 / 恢复平直）；canvas 拖动与自定义预设
//! 分别在后续刀接入。

use super::settings::signer_button;
use super::*;
use crate::ui::eq::{band_opacity, bypassed_bands, canvas_box, preamp_display};
use sodam_core::eq::{BAND_COUNT, BAND_LABELS, BUILTIN_PRESETS};

fn hint_line(text: impl Into<String>) -> AnyElement {
    let text: String = text.into();
    div()
        .text_size(theme::Text::Tiny.size())
        .text_color(theme::text_faint())
        .child(text)
        .into_any_element()
}

pub(crate) fn section(root: &mut Root, cx: &mut Context<Root>) -> AnyElement {
    let bands = root.settings.eq.bands;
    let snapshot = root.engine.snapshot();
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
    let preamp = preamp_display(eq, &snapshot, eq_snapshot, root.pending_track.is_some());
    let disabled_hint = (!enabled).then(|| root.tr("均衡器已关闭；开启后可调节曲线").to_string());
    let bypass_hint = (!bypass_labels.is_empty())
        .then(|| root.localized("当前采样率下 {} 段不生效", &[bypass_labels.join(" / ")]));
    let reference_hint = curve
        .reference_rate
        .then(|| root.tr("曲线按 48 kHz 参考采样率示意").to_string());
    let clipped_hint = curve
        .clipped
        .then(|| root.tr("曲线超出 ±12 dB 显示范围").to_string());

    let reset_button = signer_button("eq-reset-flat", root.tr("恢复平直").to_string()).on_click(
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

    let chips = BUILTIN_PRESETS.into_iter().map(|preset| {
        let selected = eq.preset == preset.id;
        let label = root.tr(preset.label_key);
        div()
            .id(format!("eq-preset-{}", preset.id))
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
            .hover(|style| style.bg(theme::surface_hover()))
            .cursor_pointer()
            .text_size(theme::Text::Small.size())
            .child(label)
            .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                root.select_eq_builtin(preset.id, cx);
            }))
    });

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
                .child(
                    div()
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_faint())
                        .child(root.tr("只把当前 10 段归零，保留开关状态和自定义预设")),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(theme::space::SM))
                .children(chips)
                .when(eq.preset == "custom", |this| {
                    this.child(
                        div()
                            .h(px(theme::size::CONTROL_SM))
                            .px(px(theme::space::MD))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(theme::radius::ROW))
                            .bg(theme::accent_soft())
                            .text_color(theme::accent())
                            .text_size(theme::Text::Small.size())
                            .child(root.tr("自定义（未保存）")),
                    )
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
                        .child(root.localized("当前曲目自动前级 {}", &[preamp])),
                )
                .child(
                    div()
                        .text_size(theme::Text::Tiny.size())
                        .text_color(theme::text_faint())
                        .child(root.tr("自动前级按当前曲线峰值预留 1 dB 余量，降低削波风险")),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(theme::space::XS))
                .child(canvas_box(bands, curve, enabled, bypassed))
                .child(div().flex().flex_row().w_full().children(labels))
                .children(disabled_hint.map(hint_line))
                .children(bypass_hint.map(hint_line))
                .children(reference_hint.map(hint_line))
                .children(clipped_hint.map(hint_line))
                .child(hint_line(
                    root.tr("竖条是各段增益，曲线是合成频响；拖动竖条调节"),
                )),
        )
        .into_any_element()
}
