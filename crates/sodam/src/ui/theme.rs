//! 主题：颜色、尺寸、字号、圆角、图标尺寸。
//!
//! 颜色取 #438「频域 C」修订版的冷色基底：所有表面、文字、描边都由同一个
//! 色相（当前播放封面主色；没有可用封面色时用 SodaM 标志的青绿色）按固定饱和度/亮度
//! 生成。和旧版逐色 `tint` 相比有两点好处：
//!
//! 1. **单一色相来源**：没有第二套固定强调色，强调色、选中底、悬停底、描边
//!    高光同源，封面换色时整窗一起过渡；
//! 2. **对比度可控**：强调色会按色相校正亮度（`MAX_ACCENT_LUMINANCE_LIGHT` /
//!    `MIN_ACCENT_LUMINANCE_DARK`），歌词未点亮色再按强调色亮度求出固定层级差，
//!    任意封面色相下正文 / 歌词都保持可读。
//!
//! 性能：主题函数每帧会被调用很多次，因此整套调色板按「主题 + 色相」缓存在
//! 线程本地（见 [`palette`]），命中时只做一次字段拷贝；色相/主题变化时才重建。

use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};

use gpui::{canvas, point, size, Bounds, IntoElement, Styled, TransformationMatrix};
use gpui::{linear_color_stop, linear_gradient, px, Background, Pixels, Rgba};

pub const fn hex(value: u32) -> Rgba {
    Rgba {
        r: ((value >> 16) & 0xFF) as f32 / 255.0,
        g: ((value >> 8) & 0xFF) as f32 / 255.0,
        b: (value & 0xFF) as f32 / 255.0,
        a: 1.0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeKind {
    Dark,
    Light,
}

impl ThemeKind {
    pub fn from_key(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    fn from_appearance(appearance: gpui::WindowAppearance) -> Self {
        match appearance {
            gpui::WindowAppearance::Light | gpui::WindowAppearance::VibrantLight => Self::Light,
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark => Self::Dark,
        }
    }
}

static CURRENT_THEME: AtomicU8 = AtomicU8::new(0);
/// bit31 表示存在可用的封面主色；低 16 位是色相（单位 0.1°，0..3599）。
/// 渲染线程每帧设置，后台只传值不读全局。
static AMBIENT_HUE: AtomicU32 = AtomicU32::new(0);

/// 使用封面取色算法预计算 assets/brand/sodam-logo.png 的主色相。
/// 换标时由测试校验，避免在渲染线程解码 PNG。Web 预览使用相同的值。
const LOGO_HUE: f32 = 178.2;
/// 封面色饱和度过低时色相不可信，按「未取色」处理，避免灰封面把界面染红。
const MIN_AMBIENT_SATURATION: f32 = 0.10;
const AMBIENT_PRESENT: u32 = 0x8000_0000;
const HUE_TENTHS_MASK: u32 = 0xFFFF;
/// 主题位放在 bit30（色相只占低 16 位，bit31 是存在位，互不冲突）。
const LIGHT_THEME_BIT: u32 = 1 << 30;
/// 频域 C 的次高光与主高光色相偏移。
const SOFT_GLOW_HUE_OFFSET: f32 = 29.0;

/// 浅色主题强调色允许的最大相对亮度：保证强调色文字 / 白字按钮至少 4.5:1。
const MAX_ACCENT_LUMINANCE_LIGHT: f32 = 0.13;
/// 深色主题强调色允许的最小相对亮度：保证强调色对深底、深色前景都够亮。
const MIN_ACCENT_LUMINANCE_DARK: f32 = 0.38;
/// 歌词「未点亮」与「已唱到」之间的目标相对亮度差。
const LYRIC_WEIGHT_DELTA: f32 = 0.14;

pub fn set_theme(theme: ThemeKind) {
    CURRENT_THEME.store(theme as u8, Ordering::Relaxed);
}

pub fn current_theme() -> ThemeKind {
    match CURRENT_THEME.load(Ordering::Relaxed) {
        1 => ThemeKind::Light,
        _ => ThemeKind::Dark,
    }
}

pub fn theme_from_appearance(appearance: gpui::WindowAppearance) -> ThemeKind {
    ThemeKind::from_appearance(appearance)
}

fn pack_ambient(color: Option<(u8, u8, u8)>) -> u32 {
    match color {
        Some((r, g, b)) => {
            let rgba = Rgba {
                r: f32::from(r) / 255.0,
                g: f32::from(g) / 255.0,
                b: f32::from(b) / 255.0,
                a: 1.0,
            };
            let (hue, saturation, _) = rgba_to_hsl(rgba);
            if saturation < MIN_AMBIENT_SATURATION {
                0
            } else {
                // 0.1° 精度足够让渐变看起来连续，又只占 16 位。
                let tenths = (hue * 3600.0).round() as u32 & HUE_TENTHS_MASK;
                AMBIENT_PRESENT | tenths
            }
        }
        None => 0,
    }
}

#[cfg(test)]
fn set_ambient_rgb(color: Option<(u8, u8, u8)>) {
    AMBIENT_HUE.store(pack_ambient(color), Ordering::Relaxed);
}

/// 只在色相变化期间请求帧。新封面晚到或连续切歌时，从当前显示色继续过渡。
#[derive(Default)]
pub(crate) struct AmbientTransition {
    target: u32,
    from: f32,
    start: Option<std::time::Instant>,
}

impl AmbientTransition {
    pub(crate) fn update(&mut self, color: Option<(u8, u8, u8)>, now: std::time::Instant) -> bool {
        let target = pack_ambient(color);
        if self.target != target {
            self.from = ambient_hue(AMBIENT_HUE.load(Ordering::Relaxed));
            self.target = target;
            self.start = Some(now);
        }
        let Some(start) = self.start else {
            AMBIENT_HUE.store(target, Ordering::Relaxed);
            return false;
        };
        let t = now.saturating_duration_since(start).as_secs_f32() / 0.48;
        if t >= 1.0 {
            self.start = None;
            AMBIENT_HUE.store(target, Ordering::Relaxed);
            return false;
        }
        let delta = (ambient_hue(target) - self.from + 180.0).rem_euclid(360.0) - 180.0;
        let hue = (self.from + delta * (1.0 - (1.0 - t).powi(3))).rem_euclid(360.0);
        AMBIENT_HUE.store(
            AMBIENT_PRESENT | (hue * 10.0).round() as u32,
            Ordering::Relaxed,
        );
        true
    }
}

fn ambient_hue(packed: u32) -> f32 {
    if packed & AMBIENT_PRESENT == 0 {
        LOGO_HUE
    } else {
        (packed & HUE_TENTHS_MASK) as f32 / 10.0
    }
}

fn is_dark() -> bool {
    current_theme() == ThemeKind::Dark
}

type Hsl = (f32, f32, f32);

/// 返回 `(hue 0..1, saturation, lightness)`。
fn rgba_to_hsl(color: Rgba) -> Hsl {
    let max = color.r.max(color.g).max(color.b);
    let min = color.r.min(color.g).min(color.b);
    let delta = max - min;
    let lightness = (max + min) / 2.0;
    let saturation = if delta == 0.0 {
        0.0
    } else {
        delta / (1.0 - (2.0 * lightness - 1.0).abs())
    };
    let hue = if delta == 0.0 {
        0.0
    } else if max == color.r {
        ((color.g - color.b) / delta).rem_euclid(6.0) / 6.0
    } else if max == color.g {
        ((color.b - color.r) / delta + 2.0) / 6.0
    } else {
        ((color.r - color.g) / delta + 4.0) / 6.0
    };
    (hue, saturation, lightness)
}

fn hsl_to_rgba(hue: f32, saturation: f32, lightness: f32, alpha: f32) -> Rgba {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let hue = (hue * 6.0).rem_euclid(6.0);
    let x = chroma * (1.0 - ((hue % 2.0) - 1.0).abs());
    let (red, green, blue) = match hue as u32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let shift = lightness - chroma / 2.0;
    Rgba {
        r: (red + shift).clamp(0.0, 1.0),
        g: (green + shift).clamp(0.0, 1.0),
        b: (blue + shift).clamp(0.0, 1.0),
        a: alpha,
    }
}

fn hsl_deg(hue_deg: f32, saturation: f32, lightness: f32) -> Rgba {
    hsl_to_rgba(
        (hue_deg / 360.0).rem_euclid(1.0),
        saturation,
        lightness,
        1.0,
    )
}

fn hsla_deg(hue_deg: f32, saturation: f32, lightness: f32, alpha: f32) -> Rgba {
    hsl_to_rgba(
        (hue_deg / 360.0).rem_euclid(1.0),
        saturation,
        lightness,
        alpha,
    )
}

fn relative_luminance(color: Rgba) -> f32 {
    let channel = |c: f32| {
        if c <= 0.039_28 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
}

/// 把带透明度的顶层颜色叠到不透明底色上，得到可直接用于渐变色标的实色。
fn over(base: Rgba, top: Rgba) -> Rgba {
    let alpha = top.a.clamp(0.0, 1.0);
    let keep = 1.0 - alpha;
    Rgba {
        r: base.r * keep + top.r * alpha,
        g: base.g * keep + top.g * alpha,
        b: base.b * keep + top.b * alpha,
        a: 1.0,
    }
}

/// 按色相校正强调色亮度：同一套饱和度/亮度参数下，蓝紫偏暗、黄绿偏亮；
/// 直接照搬会让浅色主题的黄绿强调色在浅底上对比不足，或深色主题的蓝紫强调色发灰。
/// 只在越过阈值时小步调整，保留封面或标志的色相。
fn corrected_accent(hue: f32, saturation: f32, base_lightness: f32, dark: bool) -> Rgba {
    let mut lightness = base_lightness;
    let mut color = hsl_deg(hue, saturation, lightness);
    if dark {
        while relative_luminance(color) < MIN_ACCENT_LUMINANCE_DARK && lightness < 0.95 {
            lightness = (lightness + 0.01).min(0.95);
            color = hsl_deg(hue, saturation, lightness);
        }
    } else {
        while relative_luminance(color) > MAX_ACCENT_LUMINANCE_LIGHT && lightness > 0.05 {
            lightness = (lightness - 0.01).max(0.05);
            color = hsl_deg(hue, saturation, lightness);
        }
    }
    color
}

/// 在固定色相/饱和度下求亮度，使颜色的相对亮度落在 `target` 附近。
/// 相对亮度随 HSL 亮度单调递增，二分即可。
fn solve_lightness(hue: f32, saturation: f32, target: f32) -> Rgba {
    let mut low = 0.05_f32;
    let mut high = 0.95_f32;
    for _ in 0..14 {
        let mid = (low + high) * 0.5;
        if relative_luminance(hsl_deg(hue, saturation, mid)) < target {
            low = mid;
        } else {
            high = mid;
        }
    }
    hsl_deg(hue, saturation, (low + high) * 0.5)
}

/// 当前主题 + 封面色相下预先算好的整套颜色。
#[derive(Clone, Copy)]
struct Palette {
    bg: Rgba,
    surface: Rgba,
    surface_elevated: Rgba,
    surface_hover: Rgba,
    surface_selected: Rgba,
    border: Rgba,
    text: Rgba,
    text_muted: Rgba,
    text_faint: Rgba,
    accent: Rgba,
    accent_foreground: Rgba,
    accent_soft: Rgba,
    lyric_dim: Rgba,
    warning: Rgba,
    danger: Rgba,
    stage_base: Rgba,
    glow: Rgba,
    softglow: Rgba,
}

fn palette_key() -> u32 {
    let ambient = AMBIENT_HUE.load(Ordering::Relaxed);
    if is_dark() {
        ambient
    } else {
        ambient | LIGHT_THEME_BIT
    }
}

fn build_palette(key: u32) -> Palette {
    let dark = key & LIGHT_THEME_BIT == 0;
    let hue = ambient_hue(key);
    let soft_hue = (hue + SOFT_GLOW_HUE_OFFSET).rem_euclid(360.0);
    // 语义色不参与封面取色，也不替代强调色。
    let warning = if dark { hex(0xF5A524) } else { hex(0xB7791F) };
    let danger = if dark { hex(0xF31260) } else { hex(0xC41D4A) };

    if dark {
        let accent = corrected_accent(hue, 0.84, 0.78, true);
        let tint = hsla_deg(hue, 0.76, 0.72, 0.145);
        let lyric_target = (relative_luminance(accent) - LYRIC_WEIGHT_DELTA).clamp(0.16, 0.45);
        Palette {
            // 侧栏 / 播放栏基色（频域 --side）。
            bg: hsl_deg(hue, 0.20, 0.10),
            // 抬升面板（频域 --sheet / --pop）。
            surface: hsl_deg(hue, 0.17, 0.14),
            surface_elevated: hsl_deg(hue, 0.16, 0.16),
            // 悬停 / 选中：直接叠半透明色相，和底色保持同一色系（--hover / --tint）。
            surface_hover: hsla_deg(hue, 0.70, 0.75, 0.065),
            surface_selected: tint,
            border: hsla_deg(hue, 0.55, 0.85, 0.10),
            text: hsl_deg(hue, 0.32, 0.96),
            // 对侧栏底（L=0.10）对比度 ≥ 8:1 / ≥ 6:1，满足 WCAG AA 正文线。
            text_muted: hsl_deg(hue, 0.12, 0.71),
            text_faint: hsl_deg(hue, 0.11, 0.62),
            accent,
            accent_foreground: hsl_deg(hue, 0.52, 0.12),
            accent_soft: tint,
            lyric_dim: solve_lightness(hue, 0.11, lyric_target),
            warning,
            danger,
            // 窗口底（频域 --bg）与双高光（--glow / --softglow）。
            stage_base: hsl_deg(hue, 0.22, 0.07),
            glow: hsla_deg(hue, 0.66, 0.46, 0.24),
            softglow: hsla_deg(soft_hue, 0.57, 0.48, 0.10),
        }
    } else {
        let accent = corrected_accent(hue, 0.68, 0.33, false);
        let tint = hsla_deg(hue, 0.68, 0.44, 0.125);
        let lyric_target = (relative_luminance(accent) + LYRIC_WEIGHT_DELTA).clamp(0.12, 0.42);
        Palette {
            bg: hsl_deg(hue, 0.38, 0.95),
            surface: hsl_deg(hue, 0.24, 0.99),
            surface_elevated: hsl_deg(hue, 0.25, 0.99),
            surface_hover: hsla_deg(hue, 0.67, 0.45, 0.07),
            surface_selected: tint,
            border: hsla_deg(hue, 0.39, 0.25, 0.12),
            text: hsl_deg(hue, 0.27, 0.13),
            // 对浅色侧栏底（L=0.95）任意色相下对比度 ≥ 5:1 / ≥ 4.5:1。
            text_muted: hsl_deg(hue, 0.15, 0.36),
            // 频域原值 43% 在黄绿系封面下对浅底只有约 4.0:1，压到 39% 守住 AA。
            text_faint: hsl_deg(hue, 0.14, 0.39),
            accent,
            accent_foreground: hsl_deg(hue, 0.0, 1.0),
            accent_soft: tint,
            lyric_dim: solve_lightness(hue, 0.14, lyric_target),
            warning,
            danger,
            stage_base: hsl_deg(hue, 0.30, 0.98),
            glow: hsla_deg(hue, 0.90, 0.67, 0.22),
            softglow: hsla_deg(soft_hue, 0.84, 0.70, 0.15),
        }
    }
}

thread_local! {
    /// 每线程一份：`(缓存键, 调色板)`。渲染线程每帧上百次取色只做比较和拷贝，
    /// 不拿锁、不重复做 HSL 转换和亮度求解。
    static PALETTE_CACHE: RefCell<Option<(u32, Palette)>> = const { RefCell::new(None) };
}

fn palette() -> Palette {
    let key = palette_key();
    PALETTE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let current = *cache;
        if let Some((cached_key, cached)) = current {
            if cached_key == key {
                return cached;
            }
        }
        let built = build_palette(key);
        *cache = Some((key, built));
        built
    })
}

// ---------------------------------------------------------------------------
// 颜色
// ---------------------------------------------------------------------------

/// 侧边栏底色（频域 --side）。
pub fn bg() -> Rgba {
    palette().bg
}

/// 内容区面板背景（频域 --sheet）。
pub fn surface() -> Rgba {
    palette().surface
}

/// 抬升面：搜索框、卡片、徽章、弹层（频域 --pop）。
pub fn surface_elevated() -> Rgba {
    palette().surface_elevated
}

/// 行悬停（频域 --hover，半透明色相叠加）。
pub fn surface_hover() -> Rgba {
    palette().surface_hover
}

/// 选中行（频域 --tint，与强调色同色相）。
pub fn surface_selected() -> Rgba {
    palette().surface_selected
}

/// 1px 描边（频域 --line）。
pub fn border() -> Rgba {
    palette().border
}

/// 主文本（频域 --fg）。
pub fn text() -> Rgba {
    palette().text
}

/// 次要文本（频域 --muted）。
///
/// 深色主题对侧栏底约 8:1，浅色主题对侧栏底约 5:1 以上；任意封面色相
/// 都保持 WCAG AA 正文线（≥4.5:1）。
pub fn text_muted() -> Rgba {
    palette().text_muted
}

/// 三级文本（频域 --soft）。
///
/// 队列时长、进度时间、说明灰字这类 Tiny/Small 正文色，对比度同样守住 AA 4.5:1；
/// 层级仍是 text > muted > faint。
pub fn text_faint() -> Rgba {
    palette().text_faint
}

/// 强调色（频域 --a）：跟随封面或使用 SodaM 标志色。
pub fn accent() -> Rgba {
    palette().accent
}

/// 主色上的前景（频域 --on）：深色主题是深色相字，浅色主题是白字。
pub fn accent_foreground() -> Rgba {
    palette().accent_foreground
}

/// 强调色的低透明底（频域 --tint）。
pub fn accent_soft() -> Rgba {
    palette().accent_soft
}

/// 歌词的「未点亮」颜色：**非高亮句**与**当前句还没唱到的部分**共用这一个颜色。
///
/// 歌词高亮只需要两种颜色（官方客户端也是这么做的：非当前句与当前句未走字部分
/// 用同一个次级色，只有已唱到的字用强调色）：
///
/// * [`accent`] —— 当前句已唱到的字；
/// * 本函数 —— 其余一切：非当前行、当前行未唱到的部分、已唱过的行。
///
/// 频域 C 把歌词次级色换成了低饱和的 `--soft` 色系。这里不直接写死亮度，而是
/// 按强调色当前的实际亮度求出「恒定差 `LYRIC_WEIGHT_DELTA`」的低饱和亮度：
/// 封面色相变化时（尤其浅色主题的黄绿封面），未点亮与已唱到的层级差不会缩水，
/// 同时深色主题仍明显亮于背景、浅色主题仍明显暗于背景，保证歌词可读。
pub fn lyric_dim() -> Rgba {
    palette().lyric_dim
}

/// 警示色：message 的 warning 级别，以及「需要留意」的状态标识（如与所选不符的档位徽章）使用；
/// 不替代主色，也不用于普通按钮。
pub fn warning() -> Rgba {
    palette().warning
}

/// 错误色：message 的 error 级别使用。
pub fn danger() -> Rgba {
    palette().danger
}

pub fn stage_base() -> Rgba {
    palette().stage_base
}

/// 固定分辨率的透明度蒙版由 GPUI 图集复用，缩放窗口和切换封面只改矩阵和着色。
/// 圆心和半径为整窗比例，主光由窗口上方落下，右下角是较弱的第二层。
pub fn ambient_glows() -> impl IntoElement {
    let colors = palette();
    canvas(
        |_, _, _| (),
        move |bounds: Bounds<Pixels>, _, window, cx| {
            const EDGE: f32 = 128.0;
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let tile = Bounds::new(bounds.origin, size(px(EDGE), px(EDGE)));
            let scale = window.scale_factor();
            window.paint_layer(bounds, |window| {
                // Web 的两层径向渐变分别在半径的 92% 和 96% 处完全透明。
                for (x, y, rx, ry, tint) in [
                    (1.0, 0.90, 0.55 * 0.92, 0.85 * 0.92, colors.softglow),
                    (0.37, -0.13, 0.78 * 0.96, 0.84 * 0.96, colors.glow),
                ] {
                    let center = bounds.origin + point(px(w * x), px(h * y));
                    let transform = TransformationMatrix::unit()
                        .translate(center.scale(scale))
                        .scale(size(2.0 * rx * w / EDGE, 2.0 * ry * h / EDGE))
                        .translate(tile.center().scale(-scale));
                    let _ = window.paint_svg(
                        tile,
                        "icons/ambient-mask.svg".into(),
                        None,
                        transform,
                        tint.into(),
                        cx,
                    );
                }
            });
        },
    )
    .absolute()
    .inset_0()
}

/// 推荐横幅：将封面的左边缘融进主题底色，标题区域始终保持不透明。
pub fn banner_background() -> Background {
    let hue = ambient_hue(palette_key());
    let base = if is_dark() {
        hsl_deg(hue, 0.46, 0.17)
    } else {
        hsl_deg(hue, 0.58, 0.90)
    };
    linear_gradient(
        90.0,
        linear_color_stop(base, 0.33),
        linear_color_stop(Rgba { a: 0.0, ..base }, 0.87),
    )
}

/// 侧栏背景：频域 `aside` 的 148° 次高光渐变，叠在侧栏基色上。
///
/// 与窗口背景共用同一封面色相，侧栏上沿带一点封面色的柔光，和内容区渐变连贯。
pub fn sidebar_bg() -> Background {
    let palette = palette();
    let from = over(bg(), palette.softglow);
    linear_gradient(
        148.0,
        linear_color_stop(from.opacity(0.83), 0.0),
        linear_color_stop(palette.bg.opacity(0.80), 0.62),
    )
}

/// 播放栏比侧栏更接近舞台底色，柔光只铺到进度条中段。
pub fn deck_bg() -> Background {
    let hue = ambient_hue(palette_key());
    let base = if is_dark() {
        hsl_deg(hue, 0.23, 0.10)
    } else {
        hsl_deg(hue, 0.37, 0.97)
    };
    linear_gradient(
        109.0,
        linear_color_stop(over(base, palette().softglow), 0.0),
        linear_color_stop(base, 0.55),
    )
}

// ---------------------------------------------------------------------------
// 尺寸
// ---------------------------------------------------------------------------

/// 尺寸基准：所有控件尺寸都由它推导。
pub const BASE: f32 = 14.0;

/// 侧栏尺寸：集中放在这里，`sidebar.rs` 不再散落 magic number。
///
/// 先保留完整导航和设置入口，再把剩余高度分给歌单快捷入口。
pub mod sidebar {
    /// 英文的 Listening Modes 较长，窄窗也保留完整栏宽。
    pub fn width(viewport: f32, chinese: bool) -> f32 {
        if chinese && viewport < 1030.0 {
            174.0
        } else {
            196.0
        }
    }
    /// 左右内边距。
    pub const PAD_X: f32 = 12.0;
    /// 顶部留白（标题栏之下）。
    pub const PAD_TOP: f32 = 5.0;
    /// 底部留白。
    pub const PAD_BOTTOM: f32 = 14.0;
    /// macOS 红绿灯占位高度（与 app.rs 内容区下移保持一致）。
    pub const MAC_TITLEBAR_H: f32 = 28.0;
    /// 相邻区块的纵向间距。
    pub const SECTION_GAP: f32 = 4.0;
    pub const BRAND_GAP_BOTTOM: f32 = 8.0;
    pub const BRAND_FONT: f32 = 22.0;
    pub const NAV_FONT: f32 = 15.0;
    pub const FOOTER_GAP: f32 = 10.0;

    /// 品牌行高度（不含下方留白）。
    pub const BRAND_H: f32 = 34.0;
    /// 品牌 logo 边长。
    pub const LOGO: f32 = 30.0;
    /// 品牌 logo 与文字的间距。
    pub const BRAND_GAP: f32 = 10.0;

    /// 导航行高度（紧凑档，配合 900×560 不溢出）。
    pub const NAV_H: f32 = 40.0;
    /// 导航行左右内边距。
    pub const NAV_PAD_X: f32 = 12.0;
    /// 导航图标与文字的间距。
    pub const NAV_GAP: f32 = 10.0;
    /// 导航图标边长。
    pub const ICON: f32 = 18.0;
    /// 选中项右侧圆点直径。
    pub const DOT: f32 = 4.0;

    /// 「我的音乐」分组标题行高。
    pub const CAPTION_H: f32 = 36.0;

    /// 最近歌单快捷区标题行高。
    pub const RECENT_HEADER_H: f32 = 36.0;
    /// 最近歌单快捷行高。
    pub const RECENT_ROW_H: f32 = 39.0;
    /// 最近歌单封面边长。
    pub const RECENT_ART: f32 = 27.0;
    /// 最近歌单封面圆角。
    pub const RECENT_ART_RADIUS: f32 = 4.0;
    /// 最近歌单标题字号（频域 `.pl` 为 13px）。
    pub const RECENT_FONT: f32 = 13.0;
    /// 多出的歌单通过「全部歌单」进入。
    pub const RECENT_MAX: usize = 4;

    pub fn playlist_capacity(height: f32, top: f32) -> usize {
        // 六个入口（含设置）和品牌、留白、两处分组标题、分隔线、九处间距。
        let fixed = top
            + PAD_BOTTOM
            + BRAND_H
            + BRAND_GAP_BOTTOM
            + 6.0 * NAV_H
            + CAPTION_H
            + RECENT_HEADER_H
            // 歌单和底部设置分隔线之间至少保留一段留白。
            + super::space::MD
            + FOOTER_GAP
            + 1.0
            + 9.0 * SECTION_GAP;
        (((height - fixed) / RECENT_ROW_H).floor() as usize).min(RECENT_MAX)
    }
}

/// 标题栏尺寸（Windows 自绘 / Linux 客户端装饰共用）。
pub mod titlebar {
    /// 标题条高度。
    pub const STRIP_H: f32 = 32.0;
    /// Windows 风格控制按钮宽高。
    pub const BUTTON_W: f32 = 44.0;
    /// 控制图标边长。
    pub const GLYPH: f32 = 12.0;
    /// Linux 客户端装饰的圆形按钮直径（频域 23px，取整到 24 便于对齐）。
    pub const LINUX_BUTTON: f32 = 24.0;
    /// Linux 圆形按钮间距。
    pub const LINUX_GAP: f32 = 8.0;
    /// Linux 圆形按钮区左右留白（避开窗口圆角与边框）。
    pub const LINUX_PAD_X: f32 = 12.0;
}

/// 顶部工具条 / 抽屉头高度。
pub const TOOLBAR_H: f32 = 48.0;
/// 底部播放条高度（频域紧凑档 72px）。
pub const PLAYER_H: f32 = 72.0;
/// 底部状态行的最大宽度：再长就省略，别横穿整个内容区。
pub const STATUS_LINE_MAX_W: f32 = 520.0;

/// 图标尺寸：导航与按钮统一 16，播放控制 20。
pub const ICON_SM: f32 = 14.0;
pub const ICON: f32 = 16.0;
pub const ICON_LG: f32 = 20.0;
pub const ICON_XL: f32 = 24.0;

/// 间距梯度：4 / 8 / 12 / 16 / 24 / 32，只用这几档。
pub mod space {
    pub const XS: f32 = 4.0;
    pub const SM: f32 = 8.0;
    pub const MD: f32 = 12.0;
    pub const LG: f32 = 16.0;
    pub const XL: f32 = 24.0;
    pub const XXL: f32 = 32.0;
}

/// 行高与控件尺寸梯度。
pub mod size {
    /// 导航行（与侧栏导航同高）。
    pub const NAV_ROW: f32 = super::sidebar::NAV_H;
    /// 列表行（歌曲/歌单）。
    pub const LIST_ROW: f32 = 56.0;
    /// 小控件（图标按钮）。
    pub const CONTROL_SM: f32 = 32.0;
    /// 常规控件（按钮/输入框）。
    pub const CONTROL: f32 = 36.0;
    /// 列表行封面。
    pub const ROW_ART: f32 = 40.0;
    /// 播放条封面。
    pub const PLAYER_THUMB: f32 = 48.0;
    pub const BANNER_HEIGHT: f32 = 172.0;
    pub const BANNER_TITLE: f32 = 32.0;
    pub const MODE_ROW: f32 = 52.0;
    pub const HEADER_SEARCH: f32 = 202.0;
    pub const PLAYBACK_HEADER: f32 = 36.0;
    pub const PLAYBACK_TOP: f32 = 8.0;
    pub const PLAYBACK_ART_MAX: f32 = 310.0;
    pub const PLAYBACK_ART_SHORT: f32 = 225.0;
    pub const PLAYBACK_TITLE: f32 = 22.0;
    /// 歌单卡片封面。
    pub const CARD_COVER: f32 = 156.0;
}

/// 圆角梯度：6 / 8 / 12 / 999。
pub mod radius {
    /// 封面（小图）。
    pub const ART: f32 = 6.0;
    /// 列表行 / 输入框。
    pub const ROW: f32 = 8.0;
    /// 卡片。
    pub const CARD: f32 = 12.0;
    /// 胶囊按钮。
    pub const PILL: f32 = 999.0;
}

/// 字号梯度（相对 `BASE` 的比例）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Text {
    Tiny,
    Small,
    Body,
    Large,
    Title,
}

impl Text {
    pub fn ratio(self) -> f32 {
        match self {
            Text::Tiny => 0.77,
            Text::Small => 0.85,
            Text::Body => 1.0,
            Text::Large => 1.38,
            Text::Title => 1.69,
        }
    }

    pub fn size(self) -> Pixels {
        px((BASE * self.ratio()).round())
    }
}

pub fn nav_row() -> Pixels {
    px(size::NAV_ROW)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_selected_nav_fits_six_chinese_characters() {
        let text_width = sidebar::width(900.0, true)
            - 1.0
            - 2.0 * sidebar::PAD_X
            - sidebar::NAV_PAD_X
            - space::SM
            - sidebar::ICON
            - sidebar::NAV_GAP
            - space::XS
            - sidebar::DOT;
        assert!(text_width >= 6.0 * sidebar::NAV_FONT);
    }

    #[test]
    fn sidebar_reserves_navigation_before_playlist_shortcuts() {
        assert_eq!(sidebar::width(900.0, true), 174.0);
        assert_eq!(sidebar::width(900.0, false), 196.0);
        assert_eq!(sidebar::width(1030.0, true), 196.0);
        let top = titlebar::STRIP_H + sidebar::PAD_TOP;
        let capacity = |height| sidebar::playlist_capacity(height - PLAYER_H, top);
        assert_eq!(capacity(560.0), 0);
        assert_eq!(capacity(640.0), 2);
        assert_eq!(capacity(720.0), 4);
        assert_eq!(capacity(1080.0), sidebar::RECENT_MAX);
    }

    /// 主题是进程级全局状态（`CURRENT_THEME` / `AMBIENT_HUE`），依赖它的测试共用这把锁串行
    /// 执行：一个测试切主题（如 WCAG 测试遍历 Light/Dark）时，另一个测试
    /// 可能正在按当时主题读色值，读到一半被换主题会间歇性失败
    /// （PR #348 审查意见：Rust 测试默认并行跑）。
    fn theme_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// 相对亮度（WCAG），用来比较两种颜色在感知上的"重量"。
    fn luminance(color: Rgba) -> f32 {
        let channel = |c: f32| {
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
    }

    /// 歌词只有两种颜色：未点亮共用 `lyric_dim`，已唱到用 `accent`。
    ///
    /// 未点亮色必须明显弱于已唱到的字，否则看不出高亮推进。
    ///
    /// "非高亮句"与"当前句未走字部分"在视图里取的是同一个 `lyric_dim()`，
    /// 一致性由调用点保证；这里守住两者的**层级差**。
    #[test]
    fn dimmed_color_is_weaker_than_lit() {
        let _guard = theme_lock().lock().unwrap_or_else(|err| err.into_inner());
        // 视图里两者都取 `lyric_dim()`，这里直接验证它与 `accent` 的层级关系：
        // 未点亮必须比已唱到更弱，且差距足够看得出来。
        let dim = luminance(lyric_dim());
        let lit = luminance(accent());
        let delta = (dim - lit).abs();
        assert!(
            delta > 0.10,
            "未点亮与已唱到的亮度差 {} 太小，看不出高亮",
            delta
        );
    }

    /// 未点亮色必须能与纯背景区分开，否则歌词读不清。
    #[test]
    fn dimmed_lyric_stays_readable() {
        let _guard = theme_lock().lock().unwrap_or_else(|err| err.into_inner());
        let (_, _, lightness) = rgba_to_hsl(lyric_dim());
        if is_dark() {
            assert!(lightness > 0.20, "深色主题下未点亮色太暗：{}", lightness);
        } else {
            assert!(lightness < 0.85, "浅色主题下未点亮色太亮：{}", lightness);
        }
    }

    /// WCAG 对比度，复用上面的相对亮度。
    fn contrast_ratio(fore: Rgba, back: Rgba) -> f32 {
        let l1 = luminance(fore);
        let l2 = luminance(back);
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    /// `text_muted` / `text_faint` 是队列时长、进度条时间、说明灰字这类
    /// Tiny/Small 正文色，对两主题底色的对比度不得低于 WCAG AA 正文线
    /// （4.5:1），防止日后调色回退（见 `text_muted` / `text_faint` 注释）。
    #[test]
    fn muted_and_faint_meet_wcag_aa_on_both_backgrounds() {
        let _guard = theme_lock().lock().unwrap_or_else(|err| err.into_inner());
        for theme in [ThemeKind::Dark, ThemeKind::Light] {
            set_theme(theme);
            let background = bg();
            for (name, color) in [("text_muted", text_muted()), ("text_faint", text_faint())] {
                let ratio = contrast_ratio(color, background);
                assert!(
                    ratio >= 4.5,
                    "{theme:?} 主题下 {name} 对比背景 {ratio:.2}:1，低于 AA 4.5:1"
                );
            }
        }
        // 测试进程共用全局主题状态，结束时还原为默认深色。
        set_theme(ThemeKind::Dark);
    }

    /// 未取到封面色（包括关掉跟随、灰度封面）时退回标志主色。
    #[test]
    fn fallback_palette_matches_bundled_logo() {
        let logo =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/brand/sodam-logo.png");
        let rgb =
            sodam_core::color::dominant_color(&logo).expect("SodaM logo has a dominant color");
        let packed = pack_ambient(Some(rgb));
        assert_ne!(packed & AMBIENT_PRESENT, 0);
        let logo_hue = ambient_hue(packed);
        assert!(
            (logo_hue - LOGO_HUE).abs() < 1.0,
            "请同步客户端和 Web 的标志色相：{logo_hue}°"
        );
        assert_eq!(ambient_hue(pack_ambient(Some((130, 130, 130)))), LOGO_HUE);
        let _guard = theme_lock().lock().unwrap_or_else(|err| err.into_inner());
        set_ambient_rgb(None);
        for theme in [ThemeKind::Light, ThemeKind::Dark] {
            set_theme(theme);
            let (hue, _, _) = rgba_to_hsl(accent());
            assert!((hue * 360.0 - logo_hue).abs() < 1.0);
        }
        // 有可用封面色时优先采用封面，而不是固定在标志色。
        set_ambient_rgb(Some((220, 60, 50)));
        let (warm_hue, _, _) = rgba_to_hsl(accent());
        let warm_degrees = warm_hue * 360.0;
        assert!(
            (warm_degrees - 3.0).abs() < 15.0,
            "封面暖色应把强调色相带到暖色附近，实际 {warm_degrees:.1}°"
        );
        set_ambient_rgb(None);
    }

    /// 任意封面色相（含浅色主题的黄绿系）下强调色、主色前景与歌词层级都不破线。
    #[test]
    fn accent_and_lyrics_stay_readable_for_any_ambient_hue() {
        let _guard = theme_lock().lock().unwrap_or_else(|err| err.into_inner());
        let samples = [
            None,
            Some((30, 20, 10)),   // 低饱和：按未取色处理
            Some((220, 60, 50)),  // 红
            Some((240, 200, 40)), // 黄绿（浅色主题最难保对比的色相）
            Some((40, 200, 180)), // 青
            Some((40, 80, 220)),  // 蓝
            Some((150, 90, 220)), // 紫
        ];
        for theme in [ThemeKind::Dark, ThemeKind::Light] {
            set_theme(theme);
            for color in samples {
                set_ambient_rgb(color);
                let background = bg();
                let accent = accent();
                let foreground = accent_foreground();
                let dim = lyric_dim();
                let accent_ratio = contrast_ratio(accent, background);
                assert!(
                    accent_ratio >= 4.5,
                    "{theme:?} {color:?} 强调色对底色 {accent_ratio:.2}:1，低于 AA 4.5:1"
                );
                let on_accent = contrast_ratio(foreground, accent);
                assert!(
                    on_accent >= 4.5,
                    "{theme:?} {color:?} 主色前景对强调色 {on_accent:.2}:1，低于 AA 4.5:1"
                );
                let delta = (luminance(dim) - luminance(accent)).abs();
                assert!(
                    delta > 0.10,
                    "{theme:?} {color:?} 歌词未点亮与已唱到亮度差 {delta:.3} 太小"
                );
                for (name, color) in [("text_muted", text_muted()), ("text_faint", text_faint())] {
                    let ratio = contrast_ratio(color, background);
                    assert!(
                        ratio >= 4.5,
                        "{theme:?} {color:?} {name} 对比背景 {ratio:.2}:1，低于 AA 4.5:1"
                    );
                }
            }
        }
        set_ambient_rgb(None);
        set_theme(ThemeKind::Dark);
    }
}
