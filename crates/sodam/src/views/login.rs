//! 登录二维码弹层。

use super::*;
/// 登录 modal：居中卡片 + 二维码 + 扫码提示 + 关闭。
pub fn login_modal(root: &Root, cx: &mut Context<Root>) -> gpui::AnyElement {
    use gpui::deferred;

    let card = match &root.login {
        LoginState::Idle | LoginState::Loading => div()
            .w(px(320.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(theme::space::LG))
            .p(px(theme::space::XL))
            .rounded(px(theme::radius::CARD))
            .bg(theme::surface_elevated())
            .border_1()
            .border_color(theme::border())
            .shadow_lg()
            .child(crate::ui::spinner::loading_state(
                root.tr("正在创建二维码…"),
            ))
            .child(close_button(root.language, cx))
            .into_any_element(),
        LoginState::Waiting {
            matrix,
            status,
            token,
            expires_at,
            need_second_verify,
            verify_window,
        } => div()
            .w(px(360.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(theme::space::LG))
            .p(px(theme::space::XL))
            .rounded(px(theme::radius::CARD))
            .bg(theme::surface_elevated())
            .border_1()
            .border_color(theme::border())
            .shadow_lg()
            .child(
                div()
                    .text_size(theme::Text::Title.size())
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(theme::text())
                    .child(root.tr("扫码登录")),
            )
            .child(
                div()
                    .p(px(theme::space::SM))
                    .rounded(px(theme::radius::CARD))
                    .bg(gpui::white())
                    .child(qr_canvas(matrix.clone())),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(theme::space::XS))
                    .child(
                        div()
                            .text_size(theme::Text::Small.size())
                            .text_color(theme::text())
                            .child(root.tr("请使用汽水音乐 App 扫码登录")),
                    )
                    .child(
                        div()
                            .text_size(theme::Text::Tiny.size())
                            .text_color(theme::text_muted())
                            .child(status.clone()),
                    )
                    .child(
                        div()
                            .text_size(theme::Text::Tiny.size())
                            .text_color(theme::text_faint())
                            .child(root.language.textf(
                                root.tr("会话 {}…"),
                                &[token.chars().take(10).collect::<String>()],
                            )),
                    )
                    .child(
                        div()
                            .text_size(theme::Text::Tiny.size())
                            .text_color(if *verify_window == VerifyWindowState::Opened {
                                theme::text_muted()
                            } else {
                                theme::text_faint()
                            })
                            .child(match unix_now() {
                                Some(now) => qr_expiry_text(root.language, *expires_at, now),
                                None => root.tr("二维码有效期未知").to_string(),
                            }),
                    )
                    // 打开失败时状态行已经写着错误原因，这里不再重复一句，
                    // 更不能显示成「已打开」把人引到一个不存在的窗口（#186）。
                    .when(
                        *need_second_verify && *verify_window != VerifyWindowState::Failed,
                        |this| {
                            this.child(
                                div()
                                    .text_size(theme::Text::Tiny.size())
                                    .text_color(theme::warning())
                                    .child(if *verify_window == VerifyWindowState::Opened {
                                        root.tr("验证窗口已打开；完成后这里会自动更新")
                                    } else {
                                        root.tr("需要二次验证，正在打开验证窗口…")
                                    }),
                            )
                        },
                    ),
            )
            .child(close_button(root.language, cx))
            .into_any_element(),
        LoginState::LoggedIn(_) | LoginState::Failed(_) => {
            // 只有失败才给重试：已登录那张卡没有「再来一次」的理由（#353）。
            let mut actions = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(theme::space::SM));
            if matches!(&root.login, LoginState::Failed(_)) {
                actions = actions.child(retry_button(root.language, cx));
            }
            div()
                .w(px(320.0))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(theme::space::LG))
                .p(px(theme::space::XL))
                .rounded(px(theme::radius::CARD))
                .bg(theme::surface_elevated())
                .border_1()
                .border_color(theme::border())
                .shadow_lg()
                .child(
                    div()
                        .text_size(theme::Text::Small.size())
                        .text_color(theme::text_muted())
                        .child(match &root.login {
                            // 失败文案在写入 LoginState 前已经本地化。这里不能再套
                            // 「登录失败：{err}」，否则会显示成「登录失败：出现了一点问题…」。
                            LoginState::Failed(err) => err.clone(),
                            _ => root.tr("已登录").to_string(),
                        }),
                )
                .child(actions.child(close_button(root.language, cx)))
                .into_any_element()
        }
    };

    // 卡片自己挡住鼠标：点在卡片空白/内边距上别落到后面的遮罩上，把弹窗误关。
    let card = div().flex().occlude().child(card);

    let scrim = div()
        .id("login-modal")
        .absolute()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::black())
        .opacity(0.55)
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(|root, _event, _window, cx| {
                root.login_modal_open = false;
                cx.notify();
            }),
        );

    deferred(
        div()
            .id("login-modal-overlay")
            .absolute()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            // 整层挡住底下的界面：悬停高亮、左右中键、滚轮、tooltip 一起挡，这才像真模态。
            // 焦点也收在这层上，Esc/Enter 才收得到、全局快捷键才漏不下去。
            .track_focus(&root.modal_focus)
            .key_context(crate::shortcuts::MODAL_CONTEXT)
            .occlude()
            .child(scrim)
            .child(card),
    )
    .with_priority(10)
    .into_any_element()
}

/// 二维码剩余时间文案（按秒）。
///
/// 只看调用方给的两个时间点，自己不读钟；每秒的那次重绘由 `Root::schedule_login_tick`
/// 触发，6 秒一次的轮询不再管秒数。
fn qr_expiry_text(language: crate::ui::i18n::Language, expires_at: i64, now: i64) -> String {
    if expires_at <= 0 {
        return language.text("二维码有效期未知").to_string();
    }
    let remaining = (expires_at - now).max(0);
    if remaining == 0 {
        // 这一刻只是「剩余 0 秒」：真正的换码要等下一轮轮询判出过期，
        // 文案不能提前替它许诺「正在换新码」。
        return language.text("二维码已过期").to_string();
    }
    if remaining >= 60 {
        language.textf(
            "二维码剩余 {} 分 {} 秒",
            &[(remaining / 60).to_string(), (remaining % 60).to_string()],
        )
    } else {
        language.textf("二维码剩余 {} 秒", &[remaining.to_string()])
    }
}

/// 当前 Unix 秒。系统钟早于 1970 时返回 `None`，调用方按「有效期未知」渲染，
/// 不会把 0 当成「现在」算出一个几千万分钟的数。
fn unix_now() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs() as i64)
}

/// 弹层底部的小药丸按钮；重试和关闭只有 id、文案、颜色和点击动作不一样。
fn pill_button(
    id: &'static str,
    label: &'static str,
    text_color: gpui::Rgba,
    on_click: impl Fn(&mut Root, &mut Context<Root>) + 'static,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(theme::space::XS))
        .px(px(theme::space::MD))
        .h(px(theme::size::CONTROL_SM))
        .rounded(px(theme::radius::PILL))
        .bg(theme::surface_hover())
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_selected()))
        .text_size(theme::Text::Tiny.size())
        .text_color(text_color)
        .on_click(cx.listener(move |root, _event: &ClickEvent, _window, cx| {
            on_click(root, cx);
        }))
        .child(label)
}

/// 失败后的重试入口：重新建码、重新轮询，不用先关掉弹层再去设置页点一次。
fn retry_button(language: crate::ui::i18n::Language, cx: &mut Context<Root>) -> impl IntoElement {
    pill_button(
        "login-retry",
        language.text("重新获取二维码"),
        theme::text(),
        |root, cx| root.restart_login(cx),
        cx,
    )
}

fn close_button(language: crate::ui::i18n::Language, cx: &mut Context<Root>) -> impl IntoElement {
    pill_button(
        "login-close",
        language.text("关闭"),
        theme::text_muted(),
        |root, cx| {
            root.login_modal_open = false;
            cx.notify();
        },
        cx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::i18n::Language;

    /// 剩余时间是「过期时刻 - 现在」，不是每秒减一的计数：中间少画几帧也不会走偏。
    #[test]
    fn countdown_reads_the_clock_not_a_tick_counter() {
        let expires_at = 1_800_000_000;
        assert_eq!(
            qr_expiry_text(Language::Chinese, expires_at, expires_at - 125),
            "二维码剩余 2 分 5 秒"
        );
        assert_eq!(
            qr_expiry_text(Language::Chinese, expires_at, expires_at - 42),
            "二维码剩余 42 秒"
        );
    }

    #[test]
    fn expired_and_unknown_have_their_own_lines() {
        let expires_at = 1_800_000_000;
        assert_eq!(
            qr_expiry_text(Language::Chinese, expires_at, expires_at),
            "二维码已过期"
        );
        assert_eq!(
            qr_expiry_text(Language::Chinese, 0, expires_at),
            "二维码有效期未知"
        );
    }

    #[test]
    fn english_keeps_the_same_placeholders() {
        let expires_at = 1_800_000_000;
        assert_eq!(
            qr_expiry_text(Language::English, expires_at, expires_at - 125),
            "QR code expires in 2m 5s"
        );
    }

    /// 本机时钟跑到过期时刻之后，也不能显示负数秒。
    #[test]
    fn clock_past_the_deadline_never_shows_negative() {
        let expires_at = 1_800_000_000;
        assert_eq!(
            qr_expiry_text(Language::Chinese, expires_at, expires_at + 30),
            "二维码已过期"
        );
    }
}
