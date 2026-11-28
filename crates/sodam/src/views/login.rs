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
                            .child(qr_expiry_text(root.language, *expires_at, unix_now())),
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
            .absolute()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(scrim)
            .child(card),
    )
    .with_priority(10)
    .into_any_element()
}

/// 二维码剩余时间文案（按秒）。
///
/// 时间由调用方给，函数本身只看两个数：好测，也不给「渲染时偷偷读钟」留口子。
/// 每秒的那次重绘由 `Root::schedule_login_tick` 负责（#353）。
fn qr_expiry_text(language: crate::ui::i18n::Language, expires_at: i64, now: i64) -> String {
    if expires_at <= 0 {
        return language.text("二维码有效期未知").to_string();
    }
    let remaining = (expires_at - now).max(0);
    if remaining == 0 {
        return language.text("二维码已过期，正在自动换新码…").to_string();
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

/// 当前 Unix 秒。取不到就按 0 算，只会让文案显示成「已过期」，不会 panic。
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// 失败后的重试入口：重新建码、重新轮询，不用先关掉弹层再去设置页点一次。
fn retry_button(language: crate::ui::i18n::Language, cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .id("login-retry")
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
        .text_color(theme::text())
        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
            root.start_login(cx);
        }))
        .child(language.text("重新获取二维码"))
}

fn close_button(language: crate::ui::i18n::Language, cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .id("login-close")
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
        .text_color(theme::text_muted())
        .on_click(cx.listener(|root, _event: &ClickEvent, _window, cx| {
            root.login_modal_open = false;
            cx.notify();
        }))
        .child(language.text("关闭"))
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
            "二维码已过期，正在自动换新码…"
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
            "二维码已过期，正在自动换新码…"
        );
    }
}
