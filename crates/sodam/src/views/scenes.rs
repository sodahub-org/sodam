//! 听歌模式页。

use super::*;
use crate::ui::middle_drag::DragTarget;
use sodam_core::models::SceneItem;

const COLLAPSED_COUNT: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Filter {
    All,
    Mood,
    Activity,
    Genre,
    Language,
}

impl Filter {
    fn includes(self, id: &str) -> bool {
        let kind = match id.strip_prefix("scene_mode_").unwrap_or(id) {
            "emo" | "happy" | "breakup" | "drunk" | "sweet_girl" | "calm" | "lucky" | "chill"
            | "lying_flat" | "heal" | "nostalgic" | "love_song" => Self::Mood,
            "car_mode" | "commute" | "bath" | "bedtime" | "beach" | "clean_up" | "fish"
            | "focus" | "game" | "get_up" | "library" | "night_time" | "rain" | "sport"
            | "travel" | "child" | "ktv" => Self::Activity,
            "rap" | "rnb" | "folk" | "dj" | "rock" | "electronic" | "classic" | "chinese_style"
            | "country" | "slow_motion" | "non_vocal" => Self::Genre,
            "english" | "jpop" | "kpop" | "cantonese" => Self::Language,
            _ => Self::All,
        };
        self == Self::All || self == kind
    }
}

pub(crate) fn can_expand(root: &Root) -> bool {
    root.scene_filter == Filter::All && root.scenes.len() > COLLAPSED_COUNT
}

pub(crate) fn visible_modes(root: &Root) -> impl Iterator<Item = &SceneItem> {
    let limit = if can_expand(root) && !root.scene_modes_expanded {
        COLLAPSED_COUNT
    } else {
        root.scenes.len()
    };
    root.scenes
        .iter()
        .filter(|s| root.scene_filter.includes(&s.sub_queue_type))
        .take(limit)
}

fn filters(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let choices = [
        (Filter::All, root.tr("全部")),
        (Filter::Mood, root.tr("心情")),
        (Filter::Activity, root.tr("场景")),
        (Filter::Genre, root.tr("曲风")),
        (Filter::Language, root.tr("语言")),
    ];
    div()
        .flex()
        .flex_none()
        .flex_wrap()
        .gap(px(theme::space::SM))
        .children(
            choices
                .into_iter()
                .enumerate()
                .filter(|(_, (filter, _))| {
                    *filter == Filter::All
                        || root
                            .scenes
                            .iter()
                            .any(|s| filter.includes(&s.sub_queue_type))
                })
                .map(|(idx, (filter, label))| {
                    let active = root.scene_filter == filter;
                    div()
                        .id(("scene-filter", idx))
                        .flex()
                        .items_center()
                        .h(px(theme::size::CONTROL_SM))
                        .px(px(theme::space::MD))
                        .rounded_full()
                        .cursor_pointer()
                        .text_size(theme::Text::Small.size())
                        .text_color(if active {
                            theme::accent()
                        } else {
                            theme::text_muted()
                        })
                        .bg(if active {
                            theme::accent_soft()
                        } else {
                            theme::surface()
                        })
                        .hover(|s| s.text_color(theme::accent()))
                        .on_click(cx.listener(move |root, _, _, cx| {
                            root.scene_filter = filter;
                            root.scene_modes_expanded = false;
                            root.finish_middle_drag_for(DragTarget::Scenes);
                            root.scenes_list.scroll_to_reveal_item(0);
                            cx.notify();
                        }))
                        .child(label)
                }),
        )
        .into_any_element()
}

/// 探索卡封面边长，初版就定的尺寸，没有设计依据；歌单 / 收藏卡片走 theme::size::CARD_COVER，别顺手改成一致。
const EXPLORE_COVER: f32 = 148.0;

/// 两行文字（标题 Body、副标题 Small）的合计高度，含一点行高余量。
/// 字体度量没有暴露成常量，这一段只能单独给数；改字号时记得回来对一眼。
const CARD_TEXT_H: f32 = 52.0;

/// 探索卡网格行高：封面 + 上下内边距 + 两处行间距 + 两行文字；
/// 前三项都跟着模板常量走，改封面或间距时行高会同步，不会把卡片切掉。
const CARD_ROW_H: f32 = EXPLORE_COVER + theme::space::SM * 4.0 + CARD_TEXT_H;

/// 听歌模式页：常用模式 + 探索歌单，使用变高虚拟列表只渲染可视行。
pub(crate) fn scenes_view(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let scenes: Vec<_> = visible_modes(root).cloned().collect();
    let expand = can_expand(root);
    let expanded = root.scene_modes_expanded;
    let total = root.scenes.len();
    let language = root.language;
    let scene_texts: std::sync::Arc<Vec<String>> = std::sync::Arc::new(
        scenes
            .iter()
            .map(|scene| root.scene_display_text(&scene.sub_queue_type, &scene.text))
            .collect(),
    );
    let cards = root.scene_cards.clone();
    let covers = root.cover_store.paths_handle();
    let cover_mailbox = root.cover_mailbox.clone();
    let selected_scene = root
        .recommendation
        .as_ref()
        .and_then(|source| source.scene.as_ref())
        .map(|scene| scene.sub_queue_type.clone());
    let selected_label = root
        .recommendation
        .as_ref()
        .and_then(|source| source.scene.as_ref())
        .map(|scene| root.scene_display_text(&scene.sub_queue_type, &scene.text));
    let refresh_failed = root.scene_modes_refresh_failed;
    let loading_cards = root.loading_scene_cards;
    let cards_failed = root.scene_cards_failed;
    let card_count = cards.len();
    let entity = cx.entity();
    let common_columns = root.scenes_common_columns.max(1);
    let card_columns = root.scenes_card_columns.max(1);
    let common_rows = scenes.len().div_ceil(common_columns);
    let card_rows = cards.len().div_ceil(card_columns).max(1);
    let width_slot = root.scenes_width.clone();

    // 页面不再有整页加载态：进页时本地两格或快照已经亮着，加载态只剩各区块自己那一行。
    let list = gpui::list(root.scenes_list.clone(), move |index, _window, _cx| {
        // Header: 常用模式
        if index == 0 {
            let status_text = match selected_label.clone() {
                Some(label) => language.textf("当前 · {}", &[label]),
                None => language.text("选择模式，切换推荐队列").to_string(),
            };
            let mut header = div()
                .w_full()
                .h(px(theme::size::CONTROL_SM + theme::space::MD))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(theme::space::SM))
                .pb(px(theme::space::MD))
                .child(section_title(language.text("常用模式")));
            let mut side = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(theme::space::SM))
                .min_w(px(0.0))
                .child(
                    div()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(status_text),
                );
            if refresh_failed {
                side = side.child(scene_modes_retry_pill(
                    "retry-scene-modes-stale",
                    language,
                    entity.clone(),
                ));
            }
            header = header.child(side);
            header.into_any_element()
        }
        // 常用模式虚拟网格行
        else if index <= common_rows {
            let row = index - 1;
            // 显式等宽列让末行和完整行共享列宽，不依赖空占位的内边距。
            let mut row_element = div()
                .id(("scene-mode-row", row))
                .w_full()
                .grid()
                .grid_cols(common_columns as u16)
                .gap(px(theme::space::MD))
                .h(px(theme::size::MODE_ROW + theme::space::SM))
                .pb(px(theme::space::SM));

            for column in 0..common_columns {
                let Some(scene) = scenes.get(row * common_columns + column) else {
                    break;
                };
                let selected = selected_scene
                    .as_ref()
                    .is_some_and(|selected| selected == &scene.sub_queue_type);
                let click_scene = scene.clone();
                let label = scene_texts
                    .get(row * common_columns + column)
                    .cloned()
                    .unwrap_or_else(|| scene.text.clone());
                let hover_bg = if selected {
                    theme::accent_soft()
                } else {
                    theme::surface_hover()
                };
                row_element = row_element.child(
                    div()
                        .id(gpui::ElementId::Name(
                            format!("scene-{}", scene.sub_queue_type).into(),
                        ))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(theme::space::MD))
                        .w_full()
                        .min_w(px(0.0))
                        .h(px(theme::size::MODE_ROW))
                        .px(px(theme::space::MD))
                        .rounded(px(theme::radius::CARD))
                        .bg(if selected {
                            theme::accent_soft()
                        } else {
                            theme::surface_elevated()
                        })
                        .border_1()
                        .border_color(if selected {
                            theme::accent()
                        } else {
                            theme::border()
                        })
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover_bg))
                        .on_click({
                            let entity = entity.clone();
                            move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                                entity.update(cx, |root, cx| {
                                    root.start_scene_queue(click_scene.clone(), cx);
                                });
                            }
                        })
                        .child(scene_image(&scene.sub_queue_type, theme::ICON_XL))
                        .child(
                            div()
                                .min_w(px(0.0))
                                .flex_1()
                                .truncate()
                                .text_size(theme::Text::Body.size())
                                .font_weight(if selected {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(if selected {
                                    theme::accent()
                                } else {
                                    theme::text()
                                })
                                .child(label),
                        )
                        .when(selected, |this| {
                            this.child(
                                div()
                                    .flex_none()
                                    .size(px(6.0))
                                    .rounded_full()
                                    .bg(theme::accent()),
                            )
                        }),
                );
            }
            row_element.into_any_element()
        } else {
            let mut index = index - common_rows - 1;
            if expand {
                if index == 0 {
                    let label = if expanded {
                        language.text("收起模式").to_owned()
                    } else {
                        language.textf("展开全部 {} 个模式", &[total.to_string()])
                    };
                    let entity = entity.clone();
                    return div()
                        .w_full()
                        .flex()
                        .justify_center()
                        .pb(px(theme::space::MD))
                        .child(compact_retry_pill("expand-scene-modes", label).on_click(
                            move |_, _, cx| {
                                entity.update(cx, |root, cx| {
                                    root.scene_modes_expanded = !expanded;
                                    root.finish_middle_drag_for(DragTarget::Scenes);
                                    if expanded {
                                        root.scenes_list.scroll_to_reveal_item(0);
                                    }
                                    cx.notify();
                                });
                            },
                        ))
                        .into_any_element();
                }
                index -= 1;
            }

            // Header: 探索更多新模式
            if index == 0 {
                return div()
                    .w_full()
                    .h(px(theme::size::CONTROL_SM + theme::space::MD))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(theme::space::SM))
                    .pb(px(theme::space::MD))
                    .child(section_title(language.text("探索更多新模式")))
                    .child(
                        div()
                            .text_size(theme::Text::Small.size())
                            .text_color(theme::text_muted())
                            .child(language.text("精选歌单")),
                    )
                    .into_any_element();
            }
            index -= 1;

            // 探索卡虚拟网格行
            if index < card_rows {
                let row = index;
                if cards.is_empty() {
                    // 零张卡时不能先补列占位：那会把下面这段挤到行尾最后一格（#397）。
                    // 整行只放一段状态，加载 / 失败 / 空态都落在内容区中线上。
                    let state = if loading_cards {
                        loading_state(language.text("正在读取探索歌单…"))
                    } else if cards_failed {
                        // 一次都没读成功时不能说「暂无探索歌单」；页底的「加载更多」可以再试。
                        div()
                            .text_size(theme::Text::Small.size())
                            .text_color(theme::text_muted())
                            .child(language.text("探索歌单暂不可用").to_string())
                            .into_any_element()
                    } else {
                        empty_state("list-music", language.text("暂无探索歌单"))
                    };
                    return div()
                        .id(("scene-card-row", row))
                        .w_full()
                        .h(px(CARD_ROW_H))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(state)
                        .into_any_element();
                }
                let mut row_element = div()
                    .id(("scene-card-row", row))
                    .w_full()
                    .grid()
                    .grid_cols(card_columns as u16)
                    .items_start()
                    .gap(px(theme::space::LG))
                    .h(px(CARD_ROW_H));

                for column in 0..card_columns {
                    let Some(card) = cards.get(row * card_columns + column) else {
                        break;
                    };
                    let url = &card.playlist.cover;
                    let lookup = covers.lookup(url);
                    if lookup.should_request {
                        cover_mailbox.request(url);
                    }

                    let subtitle = if card.kind == sodam_core::library::SceneCardKind::Radio {
                        language.text("电台").to_string()
                    } else {
                        language.textf("{} 首", &[card.playlist.track_count.to_string()])
                    };
                    row_element = row_element.child(
                        div()
                            .id(gpui::ElementId::Name(
                                format!("scene-card-{}", card.inner_block_id).into(),
                            ))
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(theme::space::SM))
                            .w_full()
                            .min_w(px(0.0))
                            .p(px(theme::space::SM))
                            .rounded(px(theme::radius::CARD))
                            .cursor_pointer()
                            .hover(|style| style.bg(theme::surface_hover()))
                            .on_click({
                                let entity = entity.clone();
                                let card = card.clone();
                                move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                                    entity.update(cx, |root, cx| {
                                        root.start_scene_card(card.clone(), cx);
                                    });
                                }
                            })
                            .child(
                                div()
                                    .w_full()
                                    .max_w(px(EXPLORE_COVER))
                                    .h(px(EXPLORE_COVER))
                                    .flex_none()
                                    .flex()
                                    .justify_center()
                                    .overflow_hidden()
                                    .rounded(px(theme::radius::CARD))
                                    .child(cover(lookup.path, EXPLORE_COVER, theme::radius::CARD)),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .max_w(px(EXPLORE_COVER))
                                    .truncate()
                                    .text_size(theme::Text::Body.size())
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme::text())
                                    .child(card.playlist.title.clone()),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .max_w(px(EXPLORE_COVER))
                                    .truncate()
                                    .text_size(theme::Text::Small.size())
                                    .text_color(theme::text_muted())
                                    .child(subtitle),
                            ),
                    );
                }
                row_element.into_any_element()
            } else {
                // Load more row
                div()
                    .id("load-more-scene-cards-row")
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(theme::size::CONTROL + theme::space::MD))
                    .child(
                        div()
                            .id("load-more-scene-cards")
                            .flex()
                            .items_center()
                            .justify_center()
                            .h(px(theme::size::CONTROL))
                            .px(px(theme::space::XL))
                            .rounded(px(theme::radius::PILL))
                            .bg(theme::surface_elevated())
                            .cursor_pointer()
                            .hover(|style| style.bg(theme::surface_hover()))
                            .on_click({
                                let entity = entity.clone();
                                move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                                    entity.update(cx, |root, cx| {
                                        root.load_scenes(cx);
                                    });
                                }
                            })
                            .text_size(theme::Text::Small.size())
                            .text_color(theme::text_muted())
                            .child(if loading_cards {
                                language.text("正在加载…").to_string()
                            } else if cards_failed && cards.is_empty() {
                                // 一张都没读到：这颗按钮就是卡的恢复入口，直说重试。
                                language.text("重试加载").to_string()
                            } else {
                                language.textf(
                                    "加载更多探索歌单（当前 {} 张）",
                                    &[card_count.to_string()],
                                )
                            }),
                    )
                    .into_any_element()
            }
        }
    })
    .w_full()
    .flex_1()
    .min_h(px(0.0));

    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        // 按下时上报自己是这次拖动的目标；移动、松开由根元素统一收。
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(|root, event: &MouseDownEvent, _window, _cx| {
                root.begin_middle_drag_for(DragTarget::Scenes, f32::from(event.position.y));
            }),
        )
        .child(
            canvas(
                move |bounds: gpui::Bounds<gpui::Pixels>, window, _cx| {
                    if let Ok(mut width) = width_slot.lock() {
                        let measured = f32::from(bounds.size.width);
                        if (*width - measured).abs() > 0.5 {
                            *width = measured;
                            window.refresh();
                        }
                    }
                },
                |_bounds, _state, _window, _cx| {},
            )
            .absolute()
            .size_full(),
        )
        .when(root.scenes.len() > 2, |this| {
            this.child(filters(root, cx)).gap(px(theme::space::MD))
        })
        .child(list)
        .into_any_element()
}

pub(crate) fn retry_button(
    language: crate::ui::i18n::Language,
    cx: &mut Context<Root>,
) -> AnyElement {
    compact_retry_pill("retry-playback-assets", language.text("重试加载"))
        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
            if let Some(track) = root.current_track() {
                root.retry_playback_assets(track, cx);
            }
        }))
        .into_any_element()
}

/// 页面上两颗「重试加载」共用这一段，只有 id 不同。
fn scene_modes_retry_pill(
    id: &'static str,
    language: crate::ui::i18n::Language,
    entity: gpui::Entity<Root>,
) -> impl IntoElement {
    compact_retry_pill(id, language.text("重试加载")).on_click(
        move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
            entity.update(cx, |root, cx| {
                root.retry_scene_modes(cx);
            });
        },
    )
}

fn section_title(text: &str) -> AnyElement {
    div()
        .text_size(theme::Text::Large.size())
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::text())
        .child(text.to_string())
        .into_any_element()
}
