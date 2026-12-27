//! 封面组件：统一尺寸、统一圆角，缺图时给同色系占位块。

use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{div, img, px, svg, AnyElement, ImageSource, Img, IntoElement, ObjectFit, Resource};

use crate::ui::cover_cache::{sample_edge, CoverImageCache};
use crate::ui::{icons, theme};

/// 封面图源：走自定义缓存（按显示尺寸解码，而非原分辨率）。
fn cover_img(path: PathBuf, size: f32, radius: f32) -> Img {
    let resource = Resource::from(path);
    let source = ImageSource::Custom(Arc::new(move |window, cx| {
        let edge = sample_edge(size, window.scale_factor());
        let cache = CoverImageCache::entity(cx);
        cache.update(cx, |cache, cx| cache.load_at(&resource, edge, window, cx))
    }));
    img(source)
        .w(px(size))
        .h(px(size))
        .flex_none()
        .rounded(px(radius))
        .object_fit(ObjectFit::Cover)
}

/// 缺图占位：抬升面 + 音符图标（列表行也要有视觉重量）。
fn cover_placeholder(size: f32, radius: f32) -> AnyElement {
    div()
        .w(px(size))
        .h(px(size))
        .flex_none()
        .rounded(px(radius))
        .bg(theme::surface_elevated())
        .flex()
        .items_center()
        .justify_center()
        .child(
            svg()
                .path(icons::path("music"))
                .size(px((size * 0.42).max(theme::ICON_SM)))
                .text_color(theme::text_faint()),
        )
        .into_any_element()
}

/// 大尺寸封面加载态：背景占位 + 旋转圆圈。
pub(crate) fn loading_placeholder(size: f32, radius: f32) -> AnyElement {
    div()
        .relative()
        .w(px(size))
        .h(px(size))
        .flex_none()
        .rounded(px(radius))
        .bg(theme::surface_elevated())
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .absolute()
                .size(px(size * 0.72))
                .rounded(px(radius))
                .bg(theme::surface_hover()),
        )
        .child(crate::ui::spinner::spinner(
            (size * 0.28).max(theme::ICON_LG),
            theme::text(),
        ))
        .into_any_element()
}

/// 渲染封面。
///
/// `path` 是已经下载到本地的封面文件（见 `sodam_core::Session::cover_path`）。
/// 调用方传入的路径都来自 `Root::covers` / `Root::original_covers` 内存表：
/// 表项在下载完成回执时验证过存在，淘汰删文件时由 `drop_removed_covers`
/// 同步清除。这里不做每帧 `path.exists()`（#135：渲染路径上的每次 stat 都
/// 是白做的系统调用），直接按表项渲染；但后台封面任务回执与淘汰删文件之间
/// 有竞态窗口——路径入表后文件可能已被清掉（PR #348 审查意见），所以挂上
/// `with_fallback` 占位：读图失败的帧显示占位块，不出现空白，也不需要
/// 每帧 stat。
pub fn cover(path: Option<PathBuf>, size: f32, radius: f32) -> AnyElement {
    match path {
        Some(path) => cover_img(path, size, radius)
            .with_fallback(move || cover_placeholder(size, radius))
            .into_any_element(),
        None => cover_placeholder(size, radius),
    }
}

/// 只在横幅可见时保留已解码的图。图片解码和切换都不改变渐变、圆角或裁切位置。
#[derive(Default)]
struct BannerImages {
    current: Option<Arc<gpui::RenderImage>>,
    // 记录上次真正绘制的各层权重；快速连切从合成结果继续，而不是选一张突然全亮。
    layers: Vec<(Arc<gpui::RenderImage>, f32)>,
    started: Option<std::time::Instant>,
    progress: f32,
}

// 插值权重转换成从底至顶的 source-over 透明度。等权重的两层是 1.0 和 0.5，
// 不是两个 0.5，否则过渡中间会把底色透出来。缺图时剩余权重留给背景。
fn banner_alphas(weights: &[f32]) -> Vec<f32> {
    let mut remaining: f32 = 1.0;
    let mut alphas = weights.to_vec();
    for alpha in alphas.iter_mut().rev() {
        let weight = *alpha;
        *alpha = (weight / remaining.max(f32::EPSILON)).clamp(0., 1.);
        remaining -= weight;
    }
    alphas
}

impl BannerImages {
    fn transition(&mut self, image: Option<Arc<gpui::RenderImage>>, now: std::time::Instant) {
        // 用上一帧进度冻结底图，相同图片合并，缩放换采样尺寸时也只保留最多三层。
        for (_, weight) in &mut self.layers {
            *weight *= 1.0 - self.progress;
        }
        if let Some(last) = self.current.take() {
            if let Some((_, w)) = self.layers.iter_mut().find(|(im, _)| *im == last) {
                *w += self.progress;
            } else {
                self.layers.push((last, self.progress));
            }
        }
        self.layers.retain(|(_, w)| *w > 0.001);
        if self.layers.len() > 3 {
            self.layers.sort_by(|a, b| b.1.total_cmp(&a.1));
            self.layers.truncate(3);
        }
        self.current = image;
        self.progress = 0.;
        self.started = Some(now);
    }
}

pub(crate) fn banner_image(
    original: Option<PathBuf>,
    thumbnail: Option<PathBuf>,
    edge: f32,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) -> impl IntoElement {
    let edge = sample_edge(edge, window.scale_factor());
    let cache = CoverImageCache::entity(cx);
    let mut pending = false;
    let decoded = [original, thumbnail]
        .into_iter()
        .flatten()
        .find_map(|path| {
            let resource = Resource::from(path);
            let result = cache.update(cx, |cache, cx| cache.load_at(&resource, edge, window, cx));
            pending |= result.is_none();
            result.and_then(Result::ok)
        });
    window.with_global_id("discover-art".into(), |id, window| {
        window.with_element_state_mut(id, |state: &mut Option<BannerImages>, window| {
            let images = state.get_or_insert_default();
            let now = std::time::Instant::now();
            // 缓存未解码完成时保留上一帧；切换时才开始计时，不让空白消耗动画。
            if decoded != images.current && (decoded.is_some() || !pending) {
                images.transition(decoded, now);
            }
            let t = if cx.reduce_motion() {
                1.0
            } else {
                images
                    .started
                    .map_or(1.0, |at| fade(now.duration_since(at)))
            };
            images.progress = t;
            if t >= 1.0 {
                images.layers.clear();
                images.started = None;
            } else {
                window.request_animation_frame();
            }
            let layer = |image: Arc<gpui::RenderImage>, opacity| {
                img(ImageSource::Render(image))
                    .absolute()
                    .inset_0()
                    .size_full()
                    .object_fit(ObjectFit::Cover)
                    .rounded(px(theme::radius::CARD))
                    .opacity(opacity)
            };
            let mut art = div()
                .absolute()
                .top_0()
                .right_0()
                .w(gpui::relative(0.68))
                .h_full();
            if !images.layers.is_empty() {
                let mut weights: Vec<_> = images
                    .layers
                    .iter()
                    .map(|(_, weight)| weight * (1.0 - t))
                    .collect();
                if images.current.is_some() {
                    weights.push(t);
                }
                for ((image, _), alpha) in images.layers.iter().zip(banner_alphas(&weights)) {
                    art = art.child(layer(image.clone(), alpha));
                }
            }
            art.when_some(images.current.clone(), |el, image| {
                el.child(layer(image, t))
            })
        })
    })
}

/// 渲染内置听歌模式图标。
pub fn scene_image(sub_queue_type: &str, size: f32) -> AnyElement {
    // 服务端原图是黑色/透明；Dark 使用反色后的白色版本。
    let light = crate::ui::theme::current_theme() == crate::ui::theme::ThemeKind::Light;
    // 熟悉/新鲜的本地基础图是白色版；浅色使用生成的黑色版。
    let local_suffix = if light { "-dark" } else { "" };
    if matches!(sub_queue_type, "familiar" | "fresh") {
        return img(format!("icons/{sub_queue_type}-mode{local_suffix}.png"))
            .w(px(size))
            .h(px(size))
            .flex_none()
            .object_fit(ObjectFit::Cover)
            .into_any_element();
    }
    match crate::ui::icons::scene_image_path(sub_queue_type, light) {
        Some(path) => img(path)
            .w(px(size))
            .h(px(size))
            .flex_none()
            .object_fit(ObjectFit::Cover)
            .into_any_element(),
        None => div()
            .w(px(size))
            .h(px(size))
            .flex_none()
            .rounded(px(theme::radius::ART))
            .bg(theme::surface_elevated())
            .into_any_element(),
    }
}

/// 图标按钮：固定点击区（避免图标大小各异导致「点不准」），悬停给一层浅底。
pub fn icon_button(
    id: impl Into<gpui::ElementId>,
    icon: &'static str,
    size: f32,
    color: gpui::Rgba,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(theme::size::CONTROL_SM))
        .rounded(px(theme::radius::ROW))
        .cursor_pointer()
        .hover(|style| style.bg(theme::surface_hover()))
        .child(
            svg()
                .path(icons::path(icon))
                .size(px(size))
                .text_color(color),
        )
}

/// 播放页原图解码时继续用缩略图。只从现有缓存取已解码帧，不在 UI 线程读文件。
pub(crate) struct PlaybackArt<'a> {
    pub url: &'a str,
    pub original: Option<PathBuf>,
    pub thumbnail: Option<PathBuf>,
    pub pending: bool,
}

#[derive(Default)]
pub(crate) struct PlaybackCover {
    url: String,
    current: Option<Arc<gpui::RenderImage>>,
    previous: Option<Arc<gpui::RenderImage>>,
    current_alpha: f32,
    previous_alpha: f32,
    previous_start: f32,
    changed: Option<std::time::Instant>,
    ready: Option<std::time::Instant>,
}

fn fade(elapsed: std::time::Duration) -> f32 {
    let t = (elapsed.as_secs_f32() / 0.22).min(1.0);
    t * t * (3.0 - 2.0 * t)
}

fn cover_layer(image: Arc<gpui::RenderImage>, size: f32, opacity: f32) -> impl IntoElement {
    img(ImageSource::Render(image))
        .absolute()
        .inset_0()
        .size(px(size))
        .object_fit(ObjectFit::Cover)
        .rounded(px(theme::radius::CARD))
        .opacity(opacity)
}

impl PlaybackCover {
    pub(crate) fn render(
        &mut self,
        art: PlaybackArt<'_>,
        size: f32,
        window: &mut gpui::Window,
        cx: &mut gpui::App,
    ) -> (AnyElement, bool) {
        let now = std::time::Instant::now();
        if self.url != art.url || self.changed.is_none() {
            self.url = art.url.to_owned();
            self.changed = Some(now);
            self.ready = None;
            // 快速连切只延续上一帧占主导的图层，按原透明度继续，不能突然全亮。
            if self.current_alpha >= self.previous_alpha {
                self.previous = self.current.take();
                self.previous_alpha = self.current_alpha;
            }
            self.current = None;
            self.current_alpha = 0.0;
            self.previous_start = self.previous_alpha;
        }
        let edge = sample_edge(size, window.scale_factor());
        let cache = CoverImageCache::entity(cx);
        let mut waiting = art.pending;
        let mut decoded = None;
        let mut decode_failed = false;
        for (original, path) in [(true, art.original), (false, art.thumbnail)] {
            let Some(path) = path else {
                continue;
            };
            let resource = Resource::from(path);
            match cache.update(cx, |cache, cx| cache.load_at(&resource, edge, window, cx)) {
                Some(Ok(image)) => {
                    decoded = Some(image);
                    break;
                }
                None => waiting = true,
                Some(Err(_)) => decode_failed |= original,
            }
        }
        let reduced = cx.reduce_motion();
        if let Some(image) = decoded {
            if self.current.is_none() {
                self.ready = Some(now);
            }
            // 同一张封面从缩略图升级到原图、或窗口缩放时，不重新播放切歌动画。
            self.current = Some(image);
        }
        let mut layer = div()
            .relative()
            .size(px(size))
            .rounded(px(theme::radius::CARD))
            .bg(theme::surface_elevated());
        // 留出缓存解码时间，慢请求才先淡出旧图。
        let fade_start = self.changed.unwrap_or(now) + std::time::Duration::from_millis(120);
        let elapsed = now.saturating_duration_since(fade_start);
        let ready = self.ready.map(|at| now.saturating_duration_since(at));
        // 新图一到就叠在旧图上淡入；慢请求在等待 120ms 后逐渐淡出旧图，之后只留占位。
        let opacity = if reduced {
            1.0
        } else {
            fade(ready.unwrap_or(elapsed))
        };
        self.current_alpha = if self.current.is_some() { opacity } else { 0.0 };
        // 透明 PNG 无法遮住底图；旧层也必须连续淡出到零。
        self.previous_alpha = self.previous_start
            * (1.0
                - fade(
                    self.ready
                        .unwrap_or(now)
                        .saturating_duration_since(fade_start),
                ))
            * (1.0 - self.current_alpha);
        if opacity < 1.0 {
            if let Some(old) = &self.previous {
                layer = layer.child(cover_layer(old.clone(), size, self.previous_alpha));
            }
            window.request_animation_frame();
        } else {
            self.previous = None;
            self.previous_alpha = 0.0;
        }
        if let Some(current) = &self.current {
            layer = layer.child(cover_layer(current.clone(), size, opacity));
        } else if opacity >= 1.0 {
            layer = layer.child(if waiting {
                loading_placeholder(size, theme::radius::CARD)
            } else {
                cover_placeholder(size, theme::radius::CARD)
            });
        }
        (layer.into_any_element(), decode_failed)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn interrupted_banner_keeps_the_composited_weights() {
        assert_eq!(super::banner_alphas(&[0.5, 0.5, 0.]), vec![1., 0.5, 0.]);
        assert_eq!(super::banner_alphas(&[0.25, 0.25, 0.5]), vec![1., 0.5, 0.5]);
        assert_eq!(super::banner_alphas(&[0.5]), vec![0.5]);
        assert_eq!(super::banner_alphas(&[0.0, 1.0]), vec![0., 1.]);
    }

    #[test]
    fn cover_fade_is_monotonic_and_finishes() {
        let sample = |ms| super::fade(std::time::Duration::from_millis(ms));
        assert_eq!(sample(0), 0.0);
        assert!((sample(110) - 0.5).abs() < 0.001);
        assert!(sample(55) < sample(165));
        assert_eq!(sample(220), 1.0);
        assert_eq!(sample(5000), 1.0);
    }
}
