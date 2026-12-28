//! 左侧导航栏：品牌区 + 发现/听歌模式/搜索 + 「我的音乐」分组 + 底部设置。
//!
//! 布局节奏与选中态对齐 #438「频域 C」修订版：
//!
//! * 选中项：强调色文字 + 强调色低透明底（`accent_soft`）+ 字重 600 + 行尾圆点，
//!   图标同用强调色；
//! * 悬停项：同样换成强调色文字与强调色低透明底，但保持常规字重、不显示圆点；
//! * 未选中项：`text_muted`，图标同色；
//! * 所有尺寸来自 `theme::sidebar`，最小窗口 900×560 下不溢出。

use gpui::prelude::*;
use gpui::{div, img, px, svg, AnyElement, ClickEvent, Context, FontWeight, IntoElement};

use crate::app::{Nav, QueueOrigin, Root};
use crate::ui::{icons, theme};

/// 导航项的图标名（Lucide 线性图标）。
fn icon_name(nav: Nav) -> &'static str {
    match nav {
        Nav::Home => "house",
        Nav::Scenes => "radio",
        Nav::Search => "search",
        Nav::Liked => "heart",
        Nav::Library => "list-music",
        Nav::Artist | Nav::Album => "search",
        Nav::Settings => "settings",
        Nav::Lyrics => "music",
    }
}

/// 行悬停时给图标换强调色用的分组名（`&'static str` 避免每帧分配）。
fn nav_group(nav: Nav) -> &'static str {
    match nav {
        Nav::Home => "sidebar-nav-home",
        Nav::Scenes => "sidebar-nav-scenes",
        Nav::Search => "sidebar-nav-search",
        Nav::Liked => "sidebar-nav-liked",
        Nav::Library => "sidebar-nav-library",
        Nav::Settings => "sidebar-nav-settings",
        Nav::Artist | Nav::Album | Nav::Lyrics => "sidebar-nav-other",
    }
}

fn nav_row(nav: Nav, label: String, selected: bool, cx: &mut Context<Root>) -> AnyElement {
    let foreground = if selected {
        theme::accent()
    } else {
        theme::text_muted()
    };
    let group = nav_group(nav);
    let icon = svg()
        .path(icons::path(icon_name(nav)))
        .size(px(theme::sidebar::ICON))
        .mr(px(theme::sidebar::NAV_GAP))
        .flex_none()
        .text_color(foreground);
    // 选中项图标已是强调色；未选中项靠 group_hover 在整行悬停时一起变强调色。
    let icon = if selected {
        icon
    } else {
        icon.group_hover(group, |style| style.text_color(theme::accent()))
    };

    div()
        .id(("nav", nav as usize))
        .group(group)
        .flex()
        .flex_row()
        .items_center()
        .h(theme::nav_row())
        .flex_none()
        .pl(px(theme::sidebar::NAV_PAD_X))
        .pr(px(theme::space::SM))
        .rounded(px(theme::radius::ROW))
        .cursor_pointer()
        .when(selected, |this| this.bg(theme::accent_soft()))
        .hover(|style| style.bg(theme::accent_soft()).text_color(theme::accent()))
        .text_color(foreground)
        .text_size(if label.is_ascii() {
            theme::Text::Body.size()
        } else {
            px(theme::sidebar::NAV_FONT)
        })
        .font_weight(if selected {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
            // 未登录时只放行「设置」，其他入口都拦回去（登录在设置 → 账户）
            if root.settings.cookie.trim().is_empty() && nav != Nav::Settings {
                root.set_nav(Nav::Settings, cx);
                root.set_status("请先在「设置 → 账户」扫码登录", &[]);
                return;
            }
            if nav == Nav::Home {
                root.activate_recommendation(cx);
            } else if nav == Nav::Library
                && root.nav == Nav::Library
                && root.open_playlist.is_some()
            {
                // 已在歌单详情里再点「我的歌单」：退回歌单网格。
                root.go_back(cx);
            } else {
                root.set_nav(nav, cx);
            }
        }))
        .child(icon)
        .child(div().flex_1().min_w(px(0.0)).truncate().child(label))
        .when(selected, |this| {
            this.child(
                div()
                    .flex_none()
                    // 圆点只需 4px 留白，不复用图标和文字之间的宽间距。
                    .ml(px(theme::space::XS))
                    .size(px(theme::sidebar::DOT))
                    .rounded_full()
                    .bg(theme::accent()),
            )
        })
        .into_any_element()
}

/// 品牌区：频域 logo + SodaM 字标。
fn brand() -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(theme::sidebar::BRAND_GAP))
        .h(px(theme::sidebar::BRAND_H))
        .flex_none()
        .px(px(theme::sidebar::NAV_PAD_X))
        .child(
            img("icons/sodam-logo.png")
                .size(px(theme::sidebar::LOGO))
                .rounded(px(theme::radius::ROW))
                .flex_none(),
        )
        .child(
            div()
                .min_w(px(0.0))
                .truncate()
                .text_size(px(theme::sidebar::BRAND_FONT))
                .font_weight(FontWeight::BOLD)
                .text_color(theme::text())
                .child("SodaM"),
        )
}

/// 「我的音乐」分组标题。
fn section_label(text: &str) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .h(px(theme::sidebar::CAPTION_H))
        .pt(px(theme::space::MD))
        .flex_none()
        .px(px(theme::sidebar::NAV_PAD_X))
        .text_size(theme::Text::Small.size())
        .text_color(theme::text_faint())
        .child(text.to_string())
}

/// 渲染导航栏：点击切换 [`Root::nav`]。
/// `content_top`：与内容区共用窗口控件预留高度。
pub fn render(
    root: &Root,
    cx: &mut Context<Root>,
    content_top: f32,
    width: f32,
) -> impl IntoElement {
    let current = root.nav;
    let playing = current == Nav::Lyrics;
    // 切换队列时立刻用目标来源决定高亮，避免推荐 -> 听歌模式闪一次推荐。
    let active_origin = root
        .switching_queue
        .clone()
        .unwrap_or_else(|| root.queue_origin.clone());
    let home_active = if playing {
        matches!(active_origin, QueueOrigin::Feed)
    } else {
        current == Nav::Home
    };
    let scene_active = if playing {
        matches!(active_origin, QueueOrigin::FeedMode(_))
    } else {
        current == Nav::Scenes
    };
    let liked_active = if playing {
        matches!(active_origin, QueueOrigin::Liked)
    } else {
        current == Nav::Liked
    };
    let library_active = if playing {
        matches!(active_origin, QueueOrigin::Playlist(_))
    } else {
        current == Nav::Library
    };

    let main_items: Vec<AnyElement> = [Nav::Home, Nav::Scenes, Nav::Search]
        .into_iter()
        .map(|nav| {
            let active = match nav {
                Nav::Home => home_active,
                Nav::Scenes => scene_active,
                _ => current == nav,
            };
            nav_row(nav, root.nav_display_label(nav), active, cx)
        })
        .collect();
    let library_items: Vec<AnyElement> = [Nav::Liked, Nav::Library]
        .into_iter()
        .map(|nav| {
            let active = match nav {
                Nav::Liked => liked_active,
                Nav::Library => library_active,
                _ => current == nav,
            };
            nav_row(nav, root.nav_display_label(nav), active, cx)
        })
        .collect();
    let settings = nav_row(
        Nav::Settings,
        root.nav_display_label(Nav::Settings),
        current == Nav::Settings,
        cx,
    );
    let top_pad = theme::sidebar::PAD_TOP + content_top.max(theme::space::LG);
    div()
        .flex()
        .flex_col()
        .w(px(width))
        .h_full()
        .flex_none()
        .bg(theme::sidebar_bg())
        .border_r_1()
        .border_color(theme::border())
        .px(px(theme::sidebar::PAD_X))
        .pt(px(top_pad))
        .pb(px(theme::sidebar::PAD_BOTTOM))
        .gap(px(theme::sidebar::SECTION_GAP))
        .child(brand())
        .child(div().h(px(theme::sidebar::BRAND_GAP_BOTTOM)).flex_none())
        .children(main_items)
        .child(section_label(root.tr("我的音乐")))
        .children(library_items)
        // 底部设置区推到底边；分隔线用 1px 实色，对齐原型 `.navEnd`。
        .child(
            div()
                .mt_auto()
                .flex()
                .flex_col()
                .w_full()
                .flex_none()
                .gap(px(theme::sidebar::FOOTER_GAP))
                .child(div().w_full().h(px(1.0)).flex_none().bg(theme::border()))
                .child(settings),
        )
}
