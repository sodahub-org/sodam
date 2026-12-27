//! 发现页：真实推荐主视觉、常用模式快捷入口与推荐曲目列表。

use super::*;
use crate::app::QueueOrigin;
use crate::ui::middle_drag::DragTarget;
use crate::ui::spinner::spinner;
use sodam_core::library::RecommendationSource;
use sodam_core::models::TrackItem;
use std::sync::Arc;

/// 常用模式快捷入口展示的数量（对齐参考稿的一行五格）。
const SHORTCUT_COUNT: usize = 5;

pub(crate) fn discover_view(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let logged_in = !root.settings.cookie.trim().is_empty();
    if !logged_in {
        return signed_out_state(root, cx);
    }
    // 当前队列正在使用或装载推荐流时，发现页直接显示这份推荐队列。
    let feed_flow = root.queue_origin == QueueOrigin::Feed
        || matches!(root.switching_queue.as_ref(), Some(QueueOrigin::Feed));
    if feed_flow {
        if let Some(message) = &root.recommendation_error {
            return centered_state(recommendation_error_state(root, message.clone(), cx));
        }
        let feed_ready = root.queue_origin == QueueOrigin::Feed;
        let tracks = root.queue_cache.1.clone();
        if root.loading_recommendation && (!feed_ready || tracks.is_empty()) {
            return centered_state(loading_state(root.tr("正在准备推荐队列…")));
        }
        if !feed_ready || tracks.is_empty() {
            if feed_ready && root.recommendation.is_some() {
                return empty_recommendation_state(root, cx);
            }
            return centered_state(recommendation_error_state(
                root,
                root.tr("推荐队列还没有加载").to_string(),
                cx,
            ));
        }
        return render_discovery(
            root,
            cx,
            tracks,
            root.recommendation.clone(),
            root.loading_recommendation,
            true,
        );
    }
    if root.switching_queue.is_some() {
        return centered_state(loading_state(&root.switching_label));
    }
    if let Some(message) = &root.discover_error {
        return centered_state(recommendation_error_state(root, message.clone(), cx));
    }
    let tracks = root.discover_tracks.clone();
    if root.loading_discover && tracks.is_empty() {
        return centered_state(loading_state(root.tr("正在准备推荐队列…")));
    }
    if tracks.is_empty() {
        return centered_state(recommendation_error_state(
            root,
            root.tr("推荐队列还没有加载").to_string(),
            cx,
        ));
    }
    render_discovery(
        root,
        cx,
        tracks,
        root.discover_source.clone(),
        root.loading_more_discover,
        false,
    )
}

fn centered_state(child: AnyElement) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .items_center()
        .justify_center()
        .child(child)
        .into_any_element()
}

fn signed_out_state(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .items_center()
        .justify_center()
        .gap(px(theme::space::MD))
        .child(empty_state(
            "log-in",
            root.tr("登录后这里会显示为你准备的推荐"),
        ))
        .child(
            div()
                .id("discover-sign-in")
                .flex()
                .items_center()
                .justify_center()
                .h(px(theme::size::CONTROL))
                .px(px(theme::space::LG))
                .rounded(px(theme::radius::PILL))
                .bg(theme::accent())
                .cursor_pointer()
                .hover(|style| style.opacity(0.9))
                .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
                    root.set_nav(Nav::Settings, cx);
                }))
                .child(
                    div()
                        .text_size(theme::Text::Small.size())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme::accent_foreground())
                        .child(root.tr("去登录")),
                ),
        )
        .into_any_element()
}

fn empty_recommendation_state(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .items_center()
        .justify_center()
        .gap(px(theme::space::MD))
        .child(empty_state("music", root.tr("暂时没有推荐歌曲")))
        .child(
            compact_retry_pill("retry-empty-recommendation", root.tr("重试加载")).on_click(
                cx.listener(|root, _event: &ClickEvent, _window, cx| {
                    root.retry_recommendation(cx);
                }),
            ),
        )
        .into_any_element()
}

fn section_header(title: String, trailing: Option<AnyElement>) -> AnyElement {
    let mut row = div()
        .w_full()
        .h(px(theme::size::CONTROL_SM))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(theme::space::SM))
        .child(
            div()
                .min_w(px(0.0))
                .flex_1()
                .truncate()
                .text_size(theme::Text::Large.size())
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(title),
        );
    if let Some(trailing) = trailing {
        row = row.child(trailing);
    }
    row.into_any_element()
}

fn render_discovery(
    root: &Root,
    cx: &mut Context<Root>,
    tracks: Arc<Vec<TrackItem>>,
    source: Option<RecommendationSource>,
    loading_more: bool,
    live_feed: bool,
) -> AnyElement {
    let entity = cx.entity();
    let track_count = tracks.len();
    let hero_index = if live_feed {
        root.queue.index().min(track_count.saturating_sub(1))
    } else {
        0
    };
    let hero_track = tracks.get(hero_index).cloned();
    let hero_is_playing = live_feed && root.playing && root.pending_track.is_none();
    let measured_width = root.list_width.lock().map(|width| *width).unwrap_or(1200.0);
    let cols = columns_for(measured_width);
    let banner_edge = (measured_width * 0.68).clamp(theme::size::BANNER_HEIGHT, 768.0);
    // 窄屏少放几格快捷入口，但始终只占一行：表头高度不随宽度变化，
    // 变高虚拟列表里已经测过的表头行不会被挤错位。
    let shortcut_columns = if measured_width < 510.0 {
        2
    } else if measured_width < 780.0 {
        3
    } else if measured_width < 880.0 {
        4
    } else {
        SHORTCUT_COUNT
    };
    let liked_ids = root.liked_ids.clone();
    let covers = root.cover_store.paths_handle();
    let cover_mailbox = root.cover_mailbox.clone();
    let current_track_id = if live_feed {
        root.queue.current().map(|track| track.id.clone())
    } else {
        None
    };
    let unplayable = root.unplayable.snapshot();
    let mut hero_cover_path = None;
    if let Some(track) = &hero_track {
        let lookup = covers.lookup(&track.cover);
        if lookup.should_request {
            cover_mailbox.request(&track.cover);
        }
        hero_cover_path = lookup.path;
    }

    // 常用模式来自同一份模式列表；首次进发现页时列表还没回来，先用内置的
    // 熟悉 / 新鲜种子（服务端结果回来后自然替换）。图标一律用模式自带图标，
    // 不拿封面冒充。
    let scenes = if root.scenes.is_empty() {
        Arc::new(sodam_core::library::scene_modes_seed())
    } else {
        root.scenes.clone()
    };
    let shortcuts: Vec<_> = scenes
        .iter()
        .take(SHORTCUT_COUNT)
        .map(|scene| {
            (
                scene.clone(),
                root.scene_display_text(&scene.sub_queue_type, &scene.text),
            )
        })
        .collect();
    let selected_scene = source
        .as_ref()
        .and_then(|source| source.scene.as_ref())
        .map(|scene| scene.sub_queue_type.clone());

    let hero_overline = root.tr("为你推荐").to_string();
    let hero_title = hero_track
        .as_ref()
        .map(|track| track.title.clone())
        .unwrap_or_default();
    let hero_meta = hero_track
        .as_ref()
        .map(
            |track| match (track.artist.is_empty(), track.album.is_empty()) {
                (false, false) => format!("{} · {}", track.artist, track.album),
                (false, true) => track.artist.clone(),
                (true, false) => track.album.clone(),
                (true, true) => String::new(),
            },
        )
        .unwrap_or_default();
    let play_now_label = root.tr("立即播放").to_string();
    let now_playing_label = root.tr("正在播放").to_string();
    let shortcut_columns = shortcut_columns.min(shortcuts.len());
    let modes_title = root.tr("常用模式").to_string();
    let all_modes_label = root.tr("全部模式").to_string();
    let for_you_title = root.tr("为你挑选").to_string();
    let count_label = root.localized("{} 首", &[track_count.to_string()]);
    let loading_more_label = root.tr("正在加载更多推荐…").to_string();
    let load_more_label = root.tr("加载更多推荐").to_string();
    let no_more_label = root.tr("没有更多推荐了").to_string();

    let source_has_more = source
        .as_ref()
        .map(|source| source.has_more)
        .unwrap_or(true);
    // 发现页和搜索详情独立滚动；分页只追加，保留当前视口。
    let list_state = root.discover_list.clone();
    let total_items = track_count + 2;
    let existing_items = list_state.item_count();
    if existing_items != total_items {
        if total_items > existing_items && existing_items >= 2 {
            list_state.splice(existing_items..existing_items, total_items - existing_items);
        } else {
            list_state.reset(total_items);
        }
    }

    let list = gpui::list(list_state, move |index, _window, _cx| {
        if index == 0 {
            let hero = div()
                .id("discover-hero")
                .relative()
                .w_full()
                .h(px(theme::size::BANNER_HEIGHT))
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .rounded(px(theme::radius::CARD))
                .bg(theme::surface_elevated())
                .border_1()
                .border_color(theme::border())
                .overflow_hidden()
                .when_some(hero_cover_path.clone(), |this,path|this.child(crate::ui::artwork::banner_image(path,banner_edge)))
                .child(div().absolute().inset_0().bg(theme::banner_background()))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .w(gpui::relative(0.56))
                        .pl(px(theme::space::XL))
                        .min_w(px(0.0))
                        .items_start()
                        .gap(px(theme::space::SM))
                        .child(
                            div()
                                .text_size(theme::Text::Tiny.size())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::accent())
                                .child(hero_overline.clone()),
                        )
                        .child(
                            div()
                                .w_full()
                                .truncate()
                                .text_size(px(theme::size::BANNER_TITLE))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme::text())
                                .child(hero_title.clone()),
                        )
                        .child(
                            div()
                                .w_full()
                                .truncate()
                                .text_size(theme::Text::Small.size())
                                .text_color(theme::text_muted())
                                .child(hero_meta.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(theme::space::SM))
                                .pt(px(theme::space::XS))
                                .child({
                                    let play_entity = entity.clone();
                                    div()
                                        .id("discover-hero-play")
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(theme::space::SM))
                                        .h(px(theme::size::CONTROL))
                                        .px(px(theme::space::LG))
                                        .rounded(px(theme::radius::PILL))
                                        .bg(theme::accent())
                                        .cursor_pointer()
                                        .hover(|style| style.opacity(0.9))
                                        .on_click(move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                                            play_entity.update(cx, |root, cx| {
                                                if live_feed {
                                                    if !root.playing && root.pending_track.is_none() {
                                                        root.toggle_play(cx);
                                                    }
                                                    root.open_playback(cx);
                                                } else {
                                                    let tracks = root.discover_tracks.clone();
                                                    root.play_selected_arc(tracks, 0, cx);
                                                    root.open_playback(cx);
                                                }
                                            });
                                        })
                                        .child(
                                            svg()
                                                .path(icons::path("play"))
                                                .size(px(theme::ICON_SM))
                                                .text_color(theme::accent_foreground()),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme::Text::Small.size())
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme::accent_foreground())
                                                .child(if hero_is_playing { now_playing_label.clone() } else { play_now_label.clone() }),
                                        )
                                })
                                ,
                        ),
                );

            let mut mode_row = div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(theme::space::MD))
                .h(px(theme::size::MODE_ROW));
            for column in 0..shortcut_columns {
                let Some((scene, label)) = shortcuts.get(column) else {
                    mode_row = mode_row.child(div().flex_1().min_w(px(0.0)));
                    continue;
                };
                let selected = selected_scene.as_deref() == Some(scene.sub_queue_type.as_str());
                let hover_bg = if selected {
                    theme::accent_soft()
                } else {
                    theme::surface_hover()
                };
                let click_scene = scene.clone();
                let click_entity = entity.clone();
                mode_row = mode_row.child(
                    div()
                        .id(gpui::ElementId::Name(
                            format!("discover-mode-{}", scene.sub_queue_type).into(),
                        ))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(theme::space::SM))
                        .flex_1()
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
                        .on_click(move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                            click_entity.update(cx, |root, cx| {
                                root.start_scene_queue(click_scene.clone(), cx);
                            });
                        })
                        .child(scene_image(&scene.sub_queue_type, theme::ICON_XL))
                        .child(
                            div()
                                .min_w(px(0.0))
                                .flex_1()
                                .truncate()
                                .text_size(theme::Text::Body.size())
                                .text_color(if selected {
                                    theme::accent()
                                } else {
                                    theme::text()
                                })
                                .child(label.clone()),
                        ),
                );
            }

            let modes_link = {
                let link_entity = entity.clone();
                div()
                    .id("discover-all-modes")
                    .flex()
                    .flex_none()
                    .flex_row()
                    .items_center()
                    .gap(px(theme::space::XS))
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.85))
                    .on_click(move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                        link_entity.update(cx, |root, cx| {
                            root.set_nav(Nav::Scenes, cx);
                        });
                    })
                    .child(
                        div()
                            .text_size(theme::Text::Small.size())
                            .text_color(theme::text_muted())
                            .child(all_modes_label.clone()),
                    )
                    .child(
                        svg()
                            .path(icons::path("chevron-right"))
                            .size(px(theme::ICON_SM))
                            .text_color(theme::text_muted()),
                    )
                    .into_any_element()
            };

            let header = div()
                .id("discover-header")
                .w_full()
                .flex()
                .flex_col()
                .gap(px(theme::space::LG))
                .pb(px(theme::space::SM))
                .child(hero)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(theme::space::SM))
                        .child(section_header(modes_title.clone(), Some(modes_link)))
                        .child(mode_row),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(theme::space::SM))
                        .child(section_header(
                            for_you_title.clone(),
                            Some(
                                div()
                                    .text_size(theme::Text::Small.size())
                                    .text_color(theme::text_muted())
                                    .child(count_label.clone())
                                    .into_any_element(),
                            ),
                        ))
                        ,
                );
            return header.into_any_element();
        }

        if index <= track_count {
            let track_index = index - 1;
            let Some(track) = tracks.get(track_index) else {
                return div()
                    .h(px(theme::size::LIST_ROW))
                    .into_any_element();
            };
            let click = if live_feed {
                TrackClick::JumpInQueue
            } else {
                TrackClick::PlayFrom
            };
            return track_row(
                &entity,
                track,
                track_index,
                cols,
                tracks.clone(),
                click,
                liked_ids.clone(),
                covers.clone(),
                cover_mailbox.clone(),
                current_track_id.clone(),
                unplayable.contains(&track.id),
            );
        }

        let footer_content = if loading_more {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(theme::space::SM))
                .child(spinner(theme::ICON_SM, theme::text_muted()))
                .child(
                    div()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(loading_more_label.clone()),
                )
                .into_any_element()
        } else if source_has_more {
            let load_entity = entity.clone();
            div()
                .id("discover-load-more")
                .flex()
                .items_center()
                .justify_center()
                .h(px(theme::size::CONTROL_SM))
                .px(px(theme::space::LG))
                .rounded(px(theme::radius::PILL))
                .bg(theme::surface_elevated())
                .cursor_pointer()
                .hover(|style| style.bg(theme::surface_hover()))
                .on_click(move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                    load_entity.update(cx, |root, cx| {
                        if live_feed {
                            root.load_more_recommendation(true, cx);
                        } else {
                            root.load_more_discover(true, cx);
                        }
                    });
                })
                .text_size(theme::Text::Small.size())
                .text_color(theme::text())
                .child(load_more_label.clone())
                .into_any_element()
        } else {
            div()
                .text_size(theme::Text::Small.size())
                .text_color(theme::text_faint())
                .child(no_more_label.clone())
                .into_any_element()
        };

        div()
            .id("discover-footer")
            .w_full()
            .h(px(theme::size::LIST_ROW))
            .flex()
            .items_center()
            .justify_center()
            .child(footer_content)
            .into_any_element()
    })
    .w_full()
    .flex_1()
    .min_h(px(0.0));

    let width_slot = root.list_width.clone();
    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(|root, event: &MouseDownEvent, _window, _cx| {
                root.begin_middle_drag_for(DragTarget::Discover, f32::from(event.position.y));
            }),
        )
        .child(
            canvas(
                move |bounds: gpui::Bounds<gpui::Pixels>, window, _cx| {
                    let width = f32::from(bounds.size.width);
                    let changed = width_slot
                        .lock()
                        .map(|mut slot| {
                            let changed = (*slot - width).abs() > 0.5;
                            *slot = width;
                            changed
                        })
                        .unwrap_or(false);
                    if changed {
                        window.refresh();
                    }
                },
                |_bounds, _state, _window, _cx| {},
            )
            .absolute()
            .size_full(),
        )
        .child(list)
        .into_any_element()
}
