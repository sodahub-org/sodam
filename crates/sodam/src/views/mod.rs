//! 右侧内容区路由与共享列表组件。

use gpui::prelude::*;
use gpui::{
    canvas, div, fill, img, point, px, size, svg, uniform_list, AnyElement, Bounds, ClickEvent,
    Div, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ObjectFit, Stateful, Window,
};

use crate::app::{LoginState, Nav, Root, VerifyWindowState};
use crate::ui::artwork::{cover, scene_image};
use crate::ui::icons;
use crate::ui::middle_drag::DragTarget;
use crate::ui::spinner::loading_state;
use crate::ui::theme;
use crate::ui::theme::ThemeKind;
use crate::ui::unplayable_mark;

pub use close_prompt::close_prompt;
pub use login::login_modal;
pub mod close_prompt;
pub mod discover;
pub mod eq;
pub mod login;
pub mod lyrics;
pub mod scenes;
pub mod search;
pub mod settings;
pub mod shortcut_card;
use settings::duration_of;

use sodam_core::library::SearchScope;
use sodam_core::models::{AlbumItem, ArtistItem, SearchEntry};

/// 官方客户端那种整宽列布局：`# / 歌曲 / 歌手 / 专辑 / 时长`。
///
/// 列表用 `uniform_list`（只渲染可见行），行内不发任何请求。
const COL_INDEX: f32 = 40.0;
const COL_ARTIST: f32 = 190.0;
const COL_ALBUM: f32 = 240.0;
const COL_TIME: f32 = 60.0;
/// 标题列保底宽度：固定列再多也不能把标题挤没。
const COL_TITLE_MIN: f32 = 160.0;
const COL_LIKE: f32 = 28.0;

fn vip_badge() -> AnyElement {
    div()
        .flex_none()
        .px(px(theme::space::SM))
        .py(px(1.0))
        .rounded(px(theme::radius::PILL))
        .bg(theme::accent_soft())
        .text_size(theme::Text::Tiny.size())
        .text_color(theme::accent())
        .child("VIP")
        .into_any_element()
}

/// 表头：# / 歌曲 / 歌手 / 专辑 / 时长。
/// 宽度不够时的折叠顺序（按用户要求）：先专辑 → 再时长 → 再歌手。
/// 列间距与行内左右内边距（与下面的 flex 设置保持一致）。
const COL_GAP: f32 = 12.0;
/// 列表行内容左右内边距：页面 XL(24) + 行内 SM(8) = 32，
/// 与歌单卡片网格的左基准线一致（#93 §4 第 5 项：24/32/36 三条线统一为 32，
/// 全部落在 space 梯度上；hero、表头、数据行共用这一个常量，列宽计算同步）。
const ROW_PAD: f32 = theme::space::SM;
/// 内联 VIP 徽章的宽度（含间距），标题文本需要先让出这一段。
const VIP_WIDTH: f32 = 76.0;
/// 不可播标记的宽度（图标 + 间距），标题文本同样要先让出这一段。
const UNPLAYABLE_MARK_W: f32 = theme::ICON_SM + theme::space::SM;

/// 当前可用宽度下各列是否显示 + **标题列的具体宽度**。
///
/// 宽度显式计算（而不是让 flex 自己分配），否则表头和每一行是彼此独立的
/// flex 容器，算出来的列宽会不一致 —— 表现就是「表头和内容对不上」。
#[derive(Clone, Copy)]
struct Columns {
    artist: bool,
    album: bool,
    time: bool,
    title: f32,
}

fn columns_for(width: f32) -> Columns {
    let usable = (width - ROW_PAD * 2.0).max(0.0);
    let base = COL_INDEX + COL_LIKE + theme::size::ROW_ART;
    let candidate = |artist: bool, album: bool, time: bool| -> Option<f32> {
        let mut fixed = base;
        // 4 个固定子项（#、爱心、封面、标题），间距数 = 子项数 - 1
        let mut count = 4.0;
        if artist {
            fixed += COL_ARTIST;
            count += 1.0;
        }
        if album {
            fixed += COL_ALBUM;
            count += 1.0;
        }
        if time {
            fixed += COL_TIME;
            count += 1.0;
        }
        let title = usable - fixed - COL_GAP * (count - 1.0);
        (title >= COL_TITLE_MIN).then_some(title)
    };
    // 折叠顺序：专辑 → 时长 → 歌手
    if let Some(title) = candidate(true, true, true) {
        return Columns {
            artist: true,
            album: true,
            time: true,
            title,
        };
    }
    if let Some(title) = candidate(true, false, true) {
        return Columns {
            artist: true,
            album: false,
            time: true,
            title,
        };
    }
    if let Some(title) = candidate(true, false, false) {
        return Columns {
            artist: true,
            album: false,
            time: false,
            title,
        };
    }
    Columns {
        artist: false,
        album: false,
        time: false,
        title: candidate(false, false, false).unwrap_or(COL_TITLE_MIN),
    }
}

fn track_header(cols: Columns, language: crate::ui::i18n::Language) -> AnyElement {
    let mut header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(COL_GAP))
        .h(px(theme::size::CONTROL_SM))
        .px(px(ROW_PAD))
        .text_size(theme::Text::Small.size())
        .text_color(theme::text_faint())
        .border_b_1()
        .border_color(theme::border())
        .child(
            div()
                .w(px(COL_INDEX))
                .flex_none()
                .whitespace_nowrap()
                .child("#"),
        )
        .child(div().w(px(COL_LIKE)).flex_none())
        .child(div().w(px(theme::size::ROW_ART)).flex_none())
        .child(
            div()
                .w(px(cols.title))
                .flex_none()
                .whitespace_nowrap()
                .child(language.text("歌曲")),
        );
    if cols.artist {
        header = header.child(
            div()
                .w(px(COL_ARTIST))
                .flex_none()
                .whitespace_nowrap()
                .child(language.text("歌手")),
        );
    }
    if cols.album {
        header = header.child(
            div()
                .w(px(COL_ALBUM))
                .flex_none()
                .whitespace_nowrap()
                .child(language.text("专辑")),
        );
    }
    if cols.time {
        header = header.child(
            div()
                .w(px(COL_TIME))
                .flex_none()
                .text_right()
                .whitespace_nowrap()
                .child(language.text("时长")),
        );
    }
    header.into_any_element()
}

/// 曲目行的点击语义。
///
/// 列表播放（搜索 / 详情 / 收藏）走整份列表入队；发现页展示的是当前推荐队列，
/// 点行只跳队列里的同一首，不能拿列表副本去重建队列、换成别的来源。
#[derive(Clone, Copy)]
pub(super) enum TrackClick {
    PlayFrom,
    JumpInQueue,
}

/// 单首曲目行；歌曲 Tab、综合搜索、推荐列表与各详情页共用同一套交互与视觉。
#[allow(clippy::too_many_arguments)]
fn track_row(
    entity: &gpui::Entity<Root>,
    track: &sodam_core::models::TrackItem,
    index: usize,
    cols: Columns,
    tracks: std::sync::Arc<Vec<sodam_core::models::TrackItem>>,
    click: TrackClick,
    liked_ids: std::sync::Arc<std::collections::HashSet<String>>,
    covers: sodam_core::cover::CoverPaths,
    cover_mailbox: std::sync::Arc<crate::app::CoverMailbox>,
    current_track_id: Option<String>,
    // 这首在当前账号下已被确认放不出来：只加标记，不禁用、不隐藏。
    unplayable: bool,
) -> AnyElement {
    let play_entity = entity.clone();
    let like_entity = entity.clone();
    let menu_entity = entity.clone();
    let menu_track = track.clone();
    let cover_entity = entity.clone();
    let artist_entity = entity.clone();
    let is_current = current_track_id.as_ref() == Some(&track.id);
    crate::ui::list_row(("track", index), is_current)
        .gap(px(COL_GAP))
        .px(px(ROW_PAD))
        .on_click(move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
            play_entity.update(cx, |root, cx| {
                root.track_menu = None;
                match click {
                    TrackClick::PlayFrom => {
                        let tracks = tracks.clone();
                        root.play_selected_arc(tracks, index, cx);
                    }
                    TrackClick::JumpInQueue => root.jump_in_queue(index, cx),
                }
            });
        })
        .on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, _window, cx: &mut gpui::App| {
                menu_entity.update(cx, |root, cx| {
                    root.queue_menu = None;
                    root.track_menu = Some(crate::app::TrackMenu {
                        track: menu_track.clone(),
                        position: event.position,
                    });
                    cx.notify();
                });
            },
        )
        .child(
            div()
                .w(px(COL_INDEX))
                .flex_none()
                .text_size(theme::Text::Small.size())
                .text_color(theme::text_faint())
                .when(is_current, |this| this.text_color(theme::accent()))
                .group_hover(crate::ui::LIST_ROW_GROUP, |style| {
                    style.text_color(theme::accent())
                })
                .child(format!("{}", index + 1)),
        )
        .child({
            // 爱心：空心 = 未收藏，实心（强调色）= 已收藏；点一下切换
            let liked = liked_ids.contains(&track.id);
            let like_track = track.clone();
            div()
                .id(("like", index))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .w(px(COL_LIKE))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    // 别让点击冒泡到整行（否则会连播放一起触发）
                    cx.stop_propagation();
                })
                .on_click(move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                    let track = like_track.clone();
                    like_entity.update(cx, |root, cx| {
                        root.toggle_like(track, cx);
                    });
                })
                .child(
                    svg()
                        .path(icons::path(if liked { "heart-filled" } else { "heart" }))
                        .size(px(theme::ICON_SM))
                        .text_color(if liked {
                            theme::accent()
                        } else {
                            theme::text_faint()
                        }),
                )
        })
        .child({
            // 封面：点击打开专辑页，并阻止冒泡避免同时触发行播放。
            // 只在「这一行真的被渲染出来」时才把 URL 丢进请求队列，
            // 没滚到的行不会发任何请求（虚拟列表天然只渲染可见行）。
            let url = &track.cover;
            let lookup = covers.lookup(url);
            if lookup.should_request {
                cover_mailbox.request(url);
            }
            div()
                .id(("track-cover-link", index))
                .flex_none()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                })
                .on_click({
                    let track = track.clone();
                    move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                        let track = track.clone();
                        cover_entity.update(cx, |root, cx| {
                            root.open_track_album(track, cx);
                        });
                    }
                })
                .child(cover(lookup.path, theme::size::ROW_ART, theme::radius::ART))
        })
        .child({
            // 标题列宽度由 columns_for 显式算出（与表头同宽）；
            // 有 VIP 徽章 / 不可播标记时先给它们让出固定宽度，避免挤掉标题。
            let reserved = (if track.vip { VIP_WIDTH } else { 0.0 })
                + (if unplayable { UNPLAYABLE_MARK_W } else { 0.0 });
            let text_width = (cols.title - reserved).max(40.0);
            div()
                .w(px(cols.title))
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(theme::space::SM))
                // 标记放在歌名前面：固定列宽下跟在歌名后面会漂到列尾，
                // 读起来像是挂在歌手列上；前置也不影响未标记行的排版。
                .when(unplayable, |this| this.child(unplayable_mark()))
                .child(
                    // 标题只负责排版与截断，不单独绑定跳转：点歌名和其它
                    // 非交互区域都落回整行，正常播放歌曲。
                    div()
                        .w(px(text_width))
                        .flex_none()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(theme::Text::Body.size())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(track.title.clone()),
                )
                .when(track.vip, |this| this.child(vip_badge()))
        })
        .when(cols.artist, |this| {
            this.child(
                div()
                    .w(px(COL_ARTIST))
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .id(("track-artist-link", index))
                            .min_w(px(0.0))
                            .max_w(px(COL_ARTIST))
                            .truncate()
                            .cursor_pointer()
                            .text_size(theme::Text::Small.size())
                            .text_color(theme::text_muted())
                            .hover(|style| style.text_color(theme::accent()))
                            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                                cx.stop_propagation();
                            })
                            .on_click({
                                let track = track.clone();
                                move |_event: &ClickEvent, _window, cx: &mut gpui::App| {
                                    let track = track.clone();
                                    artist_entity.update(cx, |root, cx| {
                                        root.open_track_artist(track, cx);
                                    });
                                }
                            })
                            .child(track.artist.clone()),
                    ),
            )
        })
        .when(cols.album, |this| {
            this.child(
                div()
                    .w(px(COL_ALBUM))
                    .flex_none()
                    .truncate()
                    .text_size(theme::Text::Small.size())
                    .text_color(theme::text_muted())
                    .child(track.album.clone()),
            )
        })
        .when(cols.time, |this| {
            this.child(
                div()
                    .w(px(COL_TIME))
                    .flex_none()
                    .text_right()
                    .text_size(theme::Text::Small.size())
                    .text_color(theme::text_faint())
                    .child(track.duration_label()),
            )
        })
        .into_any_element()
}

/// 曲目列表（虚拟滚动，搜索页「歌曲」列表）。
#[allow(clippy::too_many_arguments)]
fn track_list(
    root: &Root,
    tracks: std::sync::Arc<Vec<sodam_core::models::TrackItem>>,
    nav: Nav,
    liked_ids: std::sync::Arc<std::collections::HashSet<String>>,
    covers: sodam_core::cover::CoverPaths,
    cover_mailbox: std::sync::Arc<crate::app::CoverMailbox>,
    cx: &mut Context<Root>,
) -> AnyElement {
    if tracks.is_empty() {
        return empty_state("music", root.tr("这里还没有内容"));
    }
    let entity = cx.entity();
    let count = tracks.len();
    let current_track_id = root.queue.current().map(|track| track.id.clone());
    let cols = columns_for(root.list_width.lock().map(|width| *width).unwrap_or(1200.0));
    let width_slot = root.list_width.clone();
    // 渲染只读快照：只含已确认结论，见 UnplayableTracks::snapshot。
    let unplayable = root.unplayable.snapshot();

    let list = uniform_list(
        ("track-list", nav as usize),
        count,
        move |range, _window, _cx| {
            range
                .map(|index| {
                    let track = &tracks[index];
                    track_row(
                        &entity,
                        track,
                        index,
                        cols,
                        tracks.clone(),
                        TrackClick::PlayFrom,
                        liked_ids.clone(),
                        covers.clone(),
                        cover_mailbox.clone(),
                        current_track_id.clone(),
                        unplayable.contains(&track.id),
                    )
                })
                .collect::<Vec<_>>()
        },
    )
    .flex_1()
    .min_h(px(0.0))
    .track_scroll(&root.search_tracks_scroll);

    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .gap(px(theme::space::XS))
        .child(track_header(cols, root.language))
        // 按下时上报自己是这次拖动的目标；移动、松开由根元素统一收。
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(|root, event: &MouseDownEvent, _window, _cx| {
                root.begin_middle_drag_for(DragTarget::SearchTracks, f32::from(event.position.y));
            }),
        )
        .child(
            canvas(
                move |bounds: gpui::Bounds<gpui::Pixels>, _window, _cx| {
                    if let Ok(mut slot) = width_slot.lock() {
                        *slot = f32::from(bounds.size.width);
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

/// 详情页：封面作为列表第一项，随歌曲列表一起滚动。
#[allow(clippy::too_many_arguments)]
pub(crate) fn scrolling_detail_page(
    root: &Root,
    title: String,
    subtitle: String,
    cover_url: String,
    kind: &'static str,
    tracks: std::sync::Arc<Vec<sodam_core::models::TrackItem>>,
    albums: std::sync::Arc<Vec<AlbumItem>>,
    show_load_more: bool,
    on_load_more: Option<gpui::Entity<Root>>,
    list_state: &gpui::ListState,
    drag_target: DragTarget,
    cx: &mut Context<Root>,
) -> AnyElement {
    let language = root.language;
    let entity = cx.entity();
    let cover_path = root.cover_of(&cover_url);
    let play_tracks = tracks.clone();
    let shuffle_tracks = tracks.clone();
    let row_tracks = tracks.clone();
    let current_track_id = root.queue.current().map(|track| track.id.clone());
    let cols = columns_for(root.list_width.lock().map(|width| *width).unwrap_or(1200.0));
    let width_slot = root.list_width.clone();
    let liked_ids = root.liked_ids.clone();
    let covers = root.cover_store.paths_handle();
    let cover_mailbox = root.cover_mailbox.clone();
    let albums = albums.clone();
    // 渲染只读快照：只含已确认结论，见 UnplayableTracks::snapshot。
    let unplayable = root.unplayable.snapshot();
    let list = gpui::list(list_state.clone(), move |index, _window, _cx| {
        if index == 0 {
            return div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(theme::space::XL))
                // 左侧与曲目行的内容起点对齐（页面 24 + 行内 8 = 32）；底部留白避免首行贴住封面
                .px(px(ROW_PAD))
                .py(px(theme::space::SM))
                .pb(px(theme::space::LG))
                .child(cover(
                    cover_path.clone(),
                    theme::size::CARD_COVER,
                    theme::radius::CARD,
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(theme::space::MD))
                        .min_w(px(0.0))
                        .pt(px(theme::space::SM))
                        .child(
                            div()
                                .text_size(theme::Text::Tiny.size())
                                .text_color(theme::text_faint())
                                .child(kind),
                        )
                        .child(
                            div()
                                .text_size(px(34.0))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme::text())
                                .truncate()
                                .child(title.clone()),
                        )
                        .child(
                            div()
                                .text_size(theme::Text::Small.size())
                                .text_color(theme::text_muted())
                                .truncate()
                                .child(subtitle.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(theme::space::SM))
                                .child(
                                    div()
                                        .id("detail-play-all")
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
                                        .on_click({
                                            let tracks = play_tracks.clone();
                                            let entity = entity.clone();
                                            move |_event: &ClickEvent, _window, cx| {
                                                let tracks = tracks.clone();
                                                entity.update(cx, |root, cx| {
                                                    root.play_from(tracks.as_ref().clone(), 0, cx);
                                                });
                                            }
                                        })
                                        .child(
                                            svg()
                                                .path(icons::path("play"))
                                                .size(px(theme::ICON))
                                                .text_color(theme::accent_foreground()),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme::Text::Small.size())
                                                .text_color(theme::accent_foreground())
                                                .child(language.text("播放全部")),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("detail-shuffle-all")
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(theme::size::CONTROL))
                                        .rounded(px(theme::radius::PILL))
                                        .bg(theme::surface_elevated())
                                        .cursor_pointer()
                                        .hover(|style| style.bg(theme::surface_hover()))
                                        .on_click({
                                            let tracks = shuffle_tracks.clone();
                                            let entity = entity.clone();
                                            move |_event: &ClickEvent, _window, cx| {
                                                let tracks = tracks.clone();
                                                entity.update(cx, |root, cx| {
                                                    root.shuffle_play_arc(tracks.clone(), cx);
                                                });
                                            }
                                        })
                                        .child(
                                            svg()
                                                .path(icons::path("shuffle"))
                                                .size(px(theme::ICON))
                                                .text_color(theme::text()),
                                        ),
                                ),
                        ),
                )
                .into_any_element();
        }

        let index = index - 1;
        if index < tracks.len() {
            let Some(track) = tracks.get(index) else {
                return div().h(px(theme::size::LIST_ROW)).into_any_element();
            };
            return track_row(
                &entity,
                track,
                index,
                cols,
                row_tracks.clone(),
                TrackClick::PlayFrom,
                liked_ids.clone(),
                covers.clone(),
                cover_mailbox.clone(),
                current_track_id.clone(),
                unplayable.contains(&track.id),
            );
        }

        let mut offset = index - tracks.len();
        if show_load_more {
            if offset == 0 {
                let on_load_more = on_load_more.clone();
                return div()
                    .id("detail-load-more")
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(px(theme::size::CONTROL))
                    .mx(px(theme::space::MD))
                    .my(px(theme::space::SM))
                    .rounded(px(theme::radius::PILL))
                    .bg(theme::surface_elevated())
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface_hover()))
                    .text_size(theme::Text::Small.size())
                    .text_color(theme::text())
                    .on_click(move |_event: &ClickEvent, _window, cx| {
                        if let Some(entity) = on_load_more.as_ref() {
                            entity.update(cx, |root, cx| root.load_more_detail(cx));
                        }
                    })
                    .child(language.text("加载更多歌曲"))
                    .into_any_element();
            }
            offset -= 1;
        }

        let album_index = offset;
        if albums.is_empty() {
            return div().into_any_element();
        }
        if album_index == 0 {
            return div()
                .pt(px(theme::space::LG))
                .text_size(theme::Text::Large.size())
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(language.text("专辑"))
                .into_any_element();
        }
        let album_index = album_index - 1;
        let Some(album) = albums.get(album_index) else {
            return div().into_any_element();
        };
        let item = album.clone();
        let lookup = covers.lookup(&album.cover);
        if lookup.should_request {
            cover_mailbox.request(&album.cover);
        }
        crate::ui::list_row(
            gpui::ElementId::Name(format!("detail-album-{}", album.id).into()),
            false,
        )
        .gap(px(theme::space::MD))
        .px(px(ROW_PAD))
        .on_click({
            let item = item.clone();
            let entity = entity.clone();
            move |_event: &ClickEvent, _window, cx| {
                let item = item.clone();
                entity.update(cx, |root, cx| {
                    root.open_album_page(item.clone(), cx);
                });
            }
        })
        .child(cover(lookup.path, theme::size::ROW_ART, theme::radius::ART))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(theme::space::XS))
                .child(
                    div()
                        .truncate()
                        .text_size(theme::Text::Body.size())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(album.title.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(album.artist.clone()),
                ),
        )
        .into_any_element()
    })
    .flex_1()
    .min_h(px(0.0));

    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        // 按下时上报自己是这次拖动的目标；移动、松开由根元素统一收。
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |root, event: &MouseDownEvent, _window, _cx| {
                root.begin_middle_drag_for(drag_target, f32::from(event.position.y));
            }),
        )
        .child(
            canvas(
                move |bounds: gpui::Bounds<gpui::Pixels>, _window, _cx| {
                    if let Ok(mut slot) = width_slot.lock() {
                        *slot = f32::from(bounds.size.width);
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

/// 通用返回组件：详情页统一按导航历史返回。
pub(crate) fn back_button(cx: &mut Context<Root>) -> AnyElement {
    div()
        .id("back-button")
        .flex()
        .items_center()
        .justify_center()
        .size(px(theme::size::CONTROL_SM))
        .rounded(px(theme::radius::ROW))
        .bg(theme::surface_elevated())
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_hover()))
        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
            root.go_back(cx);
        }))
        .child(
            svg()
                .path(icons::path("chevron-left"))
                .size(px(theme::ICON_SM))
                .text_color(theme::text()),
        )
        .into_any_element()
}

/// 当前页面的副标题：**从状态推导**，不要复用全局 `status`
/// （否则切页会残留上一页的文案，比如「共 11 个歌单」出现在收藏页）。
fn subtitle_for(root: &Root) -> String {
    let logged_in = !root.settings.cookie.trim().is_empty();
    match root.nav {
        // 搜索页有自己的标题，不走 page_header，因此没有副标题
        Nav::Search => String::new(),
        Nav::Liked => {
            if !logged_in {
                root.tr("未登录：先在「登录」页扫码").to_string()
            } else if root.liked.is_empty() {
                root.tr("正在读取…").to_string()
            } else {
                root.localized("{} 首", &[root.liked.len().to_string()])
            }
        }
        Nav::Library => match &root.open_playlist {
            Some((_, _, tracks)) => root.localized("{} 首", &[tracks.len().to_string()]),
            None => {
                if !logged_in {
                    root.tr("未登录：先在「登录」页扫码").to_string()
                } else if root.loading_library {
                    root.tr("正在读取…").to_string()
                } else if root.library_load_failed {
                    String::new()
                } else {
                    root.localized("{} 个歌单", &[root.playlists.len().to_string()])
                }
            }
        },
        Nav::Settings => root.tr("账号、签名服务与音质偏好").to_string(),
        Nav::Lyrics => root.tr("正在播放").to_string(),
        Nav::Home => root.tr("来自汽水的推荐").to_string(),
        Nav::Scenes => root.tr("按场景选歌").to_string(),
        Nav::Artist => root.tr("音乐人详情").to_string(),
        Nav::Album => root.tr("专辑详情").to_string(),
    }
}

/// 页面标题。
fn page_title(title: &str) -> AnyElement {
    div()
        .text_size(theme::Text::Title.size())
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(theme::text())
        .child(title.to_string())
        .into_any_element()
}

fn theme_toggle(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let (icon, next) = match root.theme {
        ThemeKind::Dark => ("sun", ThemeKind::Light),
        ThemeKind::Light => ("moon", ThemeKind::Dark),
    };
    div()
        .id("toggle-theme")
        .flex()
        .items_center()
        .justify_center()
        .size(px(theme::size::CONTROL_SM))
        .flex_none()
        .cursor_pointer()
        .rounded(px(theme::radius::ROW))
        .hover(|s| s.bg(theme::surface_hover()))
        .on_click(cx.listener(move |root, _, _, cx| root.set_ui_theme(next, cx)))
        .child(
            svg()
                .path(icons::path(icon))
                .size(px(theme::ICON))
                .text_color(theme::text()),
        )
        .into_any_element()
}

/// 页面标题 + 副标题。
fn page_header(title: &str, subtitle: &str) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(theme::space::XS))
        .child(page_title(title))
        .child(
            div()
                .text_size(theme::Text::Small.size())
                .text_color(theme::text_muted())
                .child(subtitle.to_string()),
        )
        .into_any_element()
}

/// 紧凑的「重试」按钮外壳：行内高度，给失败终态的一行用。
///
/// 推荐页失败终态、播放资源重试、听歌模式失败都走这个形状，样式只留一处（#213）。
fn compact_retry_pill(id: &'static str, label: impl IntoElement) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .h(px(theme::size::CONTROL_SM))
        .px(px(theme::space::MD))
        .rounded(px(theme::radius::PILL))
        .bg(theme::surface_elevated())
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_hover()))
        .text_size(theme::Text::Tiny.size())
        .text_color(theme::text_muted())
        .child(label)
}

/// 推荐页的失败终态：一句人话 + 重试。
///
/// 不能退回「正在准备推荐队列…」那个加载态：断网时它会一直转圈，用户既看不出
/// 出了什么事，也没有任何能按的地方（#55）。
fn recommendation_error_state(root: &Root, message: String, cx: &mut Context<Root>) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(theme::space::MD))
        .py(px(theme::space::XXL))
        .child(
            svg()
                .path(icons::path("house"))
                .size(px(theme::ICON_XL))
                .text_color(theme::text_faint()),
        )
        .child(
            div()
                .text_size(theme::Text::Small.size())
                .text_color(theme::text_muted())
                .child(message),
        )
        .child(
            compact_retry_pill("retry-recommendation", root.tr("重试加载")).on_click(cx.listener(
                |root, _event: &ClickEvent, _window, cx| {
                    root.retry_recommendation_or_discover(cx);
                },
            )),
        )
        .into_any_element()
}

/// 空状态：图标 + 一句说明（不要空白页）。
fn empty_state(icon: &'static str, text: &str) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(theme::space::MD))
        .py(px(theme::space::XXL))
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
                .child(text.to_string()),
        )
        .into_any_element()
}

/// 歌单卡片网格（我的歌单 / 收藏）。
fn playlist_grid(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    if root.playlists.is_empty() {
        return empty_state("list-music", root.tr("还没有歌单"));
    }
    let cards: Vec<AnyElement> = root
        .playlists
        .iter()
        .map(|playlist| {
            let lookup = root.cover_store.paths_handle().lookup(&playlist.cover);
            let id = playlist.id.clone();
            div()
                .id(gpui::ElementId::Name(
                    format!("playlist-{}", playlist.id).into(),
                ))
                .flex()
                .flex_col()
                .gap(px(theme::space::SM))
                .p(px(theme::space::SM))
                .rounded(px(theme::radius::CARD))
                .cursor_pointer()
                .hover(|style| style.bg(theme::surface_hover()))
                .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                    root.track_menu = None;
                    root.open_playlist(id.clone(), cx);
                }))
                .child(cover(
                    lookup.path,
                    theme::size::CARD_COVER,
                    theme::radius::CARD,
                ))
                .when(lookup.should_request, |card| {
                    // 歌单网格不是虚拟列表，只为可见的缺图卡片投递请求，避免长列表挤掉首屏。
                    let url = playlist.cover.clone();
                    let mailbox = root.cover_mailbox.clone();
                    card.relative().child(
                        canvas(
                            move |bounds, window, _| {
                                if window.content_mask().bounds.intersects(&bounds) {
                                    mailbox.request(&url);
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                })
                .child(
                    div()
                        .w(px(theme::size::CARD_COVER))
                        .truncate()
                        .text_size(theme::Text::Body.size())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(playlist.title.clone()),
                )
                .child(
                    div()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(root.localized("{} 首", &[playlist.track_count.to_string()])),
                )
                .into_any_element()
        })
        .collect();
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(theme::space::LG))
        .children(cards)
        .into_any_element()
}

/// 歌曲行右键菜单：锚在鼠标位置，目前提供「下一首播放」。
pub fn track_menu(root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let Some(menu) = &root.track_menu else {
        return div().into_any_element();
    };
    let menu_track = menu.track.clone();

    gpui::deferred(
        gpui::anchored()
            .snap_to_window()
            .position(point(menu.position.x, menu.position.y))
            .child(
                div()
                    .id("track-menu")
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
                            .px(px(theme::space::SM))
                            .py(px(theme::space::XS))
                            .truncate()
                            .text_size(theme::Text::Tiny.size())
                            .text_color(theme::text_faint())
                            .child(menu_track.title.clone()),
                    )
                    .child(
                        div()
                            .id("track-play-next")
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
                            .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
                                root.play_track_next(menu_track.clone(), cx);
                            }))
                            .child(
                                svg()
                                    .path(icons::path("skip-forward"))
                                    .size(px(theme::ICON_SM))
                                    .text_color(theme::text_muted()),
                            )
                            .child(root.tr("下一首播放")),
                    ),
            ),
    )
    .with_priority(2)
    .into_any_element()
}

/// 二维码点阵 → GPUI 画布（逐格 quad 绘制，比堆几百个 div 轻）。
fn qr_canvas(matrix: Vec<Vec<bool>>) -> impl IntoElement {
    let modules = matrix.len();
    canvas(
        |_bounds, _window, _cx| (),
        move |bounds, _state, window, _cx| {
            if modules == 0 {
                return;
            }
            let cell = bounds.size.width / modules as f32;
            for (y, row) in matrix.iter().enumerate() {
                for (x, dark) in row.iter().enumerate() {
                    if !*dark {
                        continue;
                    }
                    let origin = bounds.origin + point(cell * x as f32, cell * y as f32);
                    let rect = Bounds {
                        origin,
                        size: size(cell, cell),
                    };
                    // 白底 + 黑色模块（之前这里错用了白色，二维码等于没画出来）
                    window.paint_quad(fill(rect, gpui::black()));
                }
            }
        },
    )
    .w(px(240.0))
    .h(px(240.0))
}

/// 渲染内容区。
pub fn render(
    root: &mut Root,
    window: &mut Window,
    content_top: f32,
    sidebar_width: f32,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    let settings = &root.settings;
    let logged_in = !settings.cookie.trim().is_empty();

    let body = match root.nav {
        // 发现页：真实推荐主视觉、常用模式快捷入口与推荐曲目列表。
        // 加载 / 失败重试 / 未登录 / 空态都在视图内部按状态分流（#55）。
        Nav::Home => discover::discover_view(root, cx),
        Nav::Scenes => scenes::scenes_view(root, cx),
        Nav::Search => search::search_page(root, window, cx),
        Nav::Liked => div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .gap(px(theme::space::SM))
            .child(if !logged_in {
                empty_state("heart", root.tr("登录后这里会显示你收藏的歌曲"))
            } else if root.loading_liked && root.liked.is_empty() {
                loading_state(root.tr("正在读取我喜欢的音乐…"))
            } else if root.liked.is_empty() {
                empty_state("heart", root.tr("还没有喜欢的歌曲"))
            } else {
                let tracks = root.liked.clone();
                let cover_url = tracks
                    .first()
                    .map(|track| track.cover.clone())
                    .unwrap_or_default();
                let total: i64 = tracks
                    .iter()
                    .map(|track| track.duration_seconds.max(0))
                    .sum();
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .gap(px(theme::space::LG))
                    .child(scrolling_detail_page(
                        root,
                        root.tr("我喜欢的音乐").to_string(),
                        root.localized(
                            "{} 首 · {}",
                            &[tracks.len().to_string(), duration_of(total)],
                        ),
                        cover_url,
                        "PLAYLIST",
                        tracks.clone(),
                        std::sync::Arc::new(Vec::new()),
                        false,
                        None,
                        &root.liked_detail_list,
                        DragTarget::LikedDetail,
                        cx,
                    ))
                    .into_any_element()
            })
            .into_any_element(),
        Nav::Library => match (&root.open_playlist, logged_in) {
            (Some(_), _) if root.loading_playlist_detail => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .gap(px(theme::space::MD))
                .child(back_button(cx))
                .child(loading_state(root.tr("正在读取歌单曲目…")))
                .into_any_element(),
            (Some((id, title, tracks)), _) => {
                let cover_url = root
                    .playlists
                    .iter()
                    .find(|playlist| &playlist.id == id)
                    .map(|playlist| playlist.cover.clone())
                    .unwrap_or_default();
                let total: i64 = tracks
                    .iter()
                    .map(|track| track.duration_seconds.max(0))
                    .sum();
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .gap(px(theme::space::MD))
                    .child(back_button(cx))
                    .child(scrolling_detail_page(
                        root,
                        title.clone(),
                        root.localized(
                            "{} 首 · {}",
                            &[tracks.len().to_string(), duration_of(total)],
                        ),
                        cover_url,
                        "PLAYLIST",
                        tracks.clone(),
                        std::sync::Arc::new(Vec::new()),
                        false,
                        None,
                        &root.library_detail_list,
                        DragTarget::LibraryDetail,
                        cx,
                    ))
                    .into_any_element()
            }
            (None, false) => empty_state("list-music", root.tr("登录后这里会显示你的歌单")),
            (None, true) if root.loading_library && root.playlists.is_empty() => {
                loading_state(root.tr("正在读取歌单…"))
            }
            (None, true) if root.library_load_failed => div()
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .child(empty_state("list-music", root.tr(crate::app::REMOTE_TEXT)))
                .child(
                    compact_retry_pill("retry-library", root.tr("重试加载")).on_click(cx.listener(
                        |root, _event: &ClickEvent, _window, cx| root.load_playlists(cx),
                    )),
                )
                .into_any_element(),
            (None, true) => div()
                .id("library-scroll")
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .gap(px(theme::space::SM))
                .overflow_y_scroll()
                .track_scroll(&root.playlist_grid_scroll)
                // 按下时上报自己是这次拖动的目标；移动、松开由根元素统一收。
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(|root, event: &MouseDownEvent, _window, _cx| {
                        root.begin_middle_drag_for(
                            DragTarget::PlaylistGrid,
                            f32::from(event.position.y),
                        );
                    }),
                )
                .child(playlist_grid(root, cx))
                .into_any_element(),
        },
        Nav::Artist => search::artist_page(root, cx),
        Nav::Album => search::album_page(root, cx),
        Nav::Settings => settings::settings_view(root, window, cx),
        Nav::Lyrics => lyrics::lyrics_view(root, window, content_top, sidebar_width, cx),
    };

    div()
        .flex()
        .flex_col()
        .size_full()
        // 不重复画渐变：背景统一由根元素（整窗尺寸）负责，
        // 否则内容区渐变从自身顶部重新起算，会在标题栏下沿出现色差横缝。
        .p(px(theme::space::XL))
        .when(root.nav == Nav::Lyrics, |this| {
            this.pt(px(theme::size::PLAYBACK_TOP))
        })
        .gap(px(theme::space::LG))
        .when(
            !matches!(
                root.nav,
                Nav::Search | Nav::Artist | Nav::Album | Nav::Settings
            ),
            |this| {
                let title = if root.nav == Nav::Scenes {
                    root.tr("听歌模式").to_string()
                } else {
                    root.nav_display_label(root.nav)
                };
                let wide = !root.queue_open || f32::from(window.viewport_size().width) >= 1160.0;
                let avatar = root
                    .account
                    .as_ref()
                    .and_then(|a| root.cover_of(&a.avatar_url));
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(theme::space::SM))
                        .when(root.nav == Nav::Lyrics, |this| {
                            this.flex_none()
                                .h(px(theme::size::PLAYBACK_HEADER))
                                .child(back_button(cx))
                        })
                        .child(div().flex_1().min_w(px(0.)).child(
                            if matches!(root.nav, Nav::Home | Nav::Scenes | Nav::Lyrics) {
                                page_title(&title)
                            } else {
                                page_header(&title, &subtitle_for(root))
                            },
                        ))
                        .child(
                            div()
                                .id("header-search")
                                .flex()
                                .items_center()
                                .justify_center()
                                .h(px(theme::size::CONTROL_SM))
                                .w(px(if wide {
                                    theme::size::HEADER_SEARCH
                                } else {
                                    theme::size::CONTROL_SM
                                }))
                                .gap(px(theme::space::SM))
                                .when(wide, |this| {
                                    this.bg(theme::surface())
                                        .border_1()
                                        .border_color(theme::border())
                                })
                                .flex_none()
                                .cursor_pointer()
                                .rounded_full()
                                .hover(|s| s.bg(theme::surface_hover()))
                                .on_click(cx.listener(|root, _, window, cx| {
                                    root.focus_search(&crate::app_text::FocusSearch, window, cx)
                                }))
                                .child(
                                    svg()
                                        .path(icons::path("search"))
                                        .size(px(theme::ICON))
                                        .text_color(theme::text_muted()),
                                )
                                .when(wide, |this| {
                                    this.text_color(theme::text_muted())
                                        .text_size(theme::Text::Small.size())
                                        .child(root.tr("搜索歌曲、音乐人"))
                                }),
                        )
                        .child(theme_toggle(root, cx))
                        .when_some(avatar, |this, path| {
                            this.child(
                                div()
                                    .id("header-account")
                                    .cursor_pointer()
                                    .flex_none()
                                    .child(cover(
                                        Some(path),
                                        theme::size::CONTROL_SM,
                                        theme::radius::PILL,
                                    ))
                                    .on_click(cx.listener(|root, _, _, cx| {
                                        root.set_nav(Nav::Settings, cx);
                                        root.settings_tab = crate::app::SettingsTab::General;
                                        root.settings_scroll.set_offset(point(px(0.), px(0.)));
                                        cx.notify();
                                    })),
                            )
                        }),
                )
            },
        )
        .child(
            div()
                .id("page-body")
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .gap(px(theme::space::LG))
                .child(body),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 表头与数据行共用的列宽必须装得进内容区，否则行右侧内边距会被吃掉。
    #[test]
    fn columns_fit_content_width() {
        // 400 起：更窄时退化到 COL_TITLE_MIN，允许溢出。
        for width in [400.0_f32, 640.0, 900.0, 1200.0] {
            let cols = columns_for(width);
            let mut total =
                ROW_PAD * 2.0 + COL_INDEX + COL_LIKE + theme::size::ROW_ART + cols.title;
            let mut items = 4.0;
            if cols.artist {
                total += COL_ARTIST;
                items += 1.0;
            }
            if cols.album {
                total += COL_ALBUM;
                items += 1.0;
            }
            if cols.time {
                total += COL_TIME;
                items += 1.0;
            }
            total += COL_GAP * (items - 1.0);
            assert!(total <= width + 0.01, "width={width} total={total}");
        }
    }
}
