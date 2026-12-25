//! 均衡器界面用的几何换算、响应曲线与 canvas 绘制。
//!
//! 纯函数（`band_at_x` / `gain_at_y` / 量化 / 曲线点 / 自动前级文案）可直接单测；
//! 曲线点按 `(bands, sample_rate)` 缓存在 `Root::eq_curve_cache`，避免每帧重算
//! `tan` / `pow`。canvas 负责绘制并记录位置，透明 overlay 负责按下开始拖动。

use std::sync::{Arc, Mutex};

use gpui::prelude::*;
use gpui::{
    canvas, div, fill, point, px, size, AnyElement, Bounds, Context, Corners, Edges, IntoElement,
    MouseButton, MouseDownEvent, Path, PathBuilder, Pixels, Rgba, Window,
};
use sodam_core::audio_config::DEFAULT_SAMPLE_RATE;
use sodam_core::eq::sanitize_gain;
use sodam_core::eq::{
    is_band_active, peaking_magnitude_db, BandGains, CustomPreset, EqSettings, EqSnapshot,
    BAND_COUNT, BAND_FREQUENCIES_HZ, CUSTOM_PRESET_LABEL_KEY, MAX_CUSTOM_PRESETS, MAX_GAIN_DB,
    PREAMP_GRID_MAX_HZ, PREAMP_GRID_MIN_HZ,
};

use crate::app::Root;
use crate::ui::i18n::Language;
use crate::ui::theme;

/// canvas 高度 180px。
pub(crate) const CANVAS_HEIGHT: f32 = 180.0;
/// canvas 上下各留 10px，0 dB 在中线。
pub(crate) const CANVAS_PAD_Y: f32 = 10.0;
/// 关闭态 / 旁路段置灰的透明度。
pub(crate) const DIMMED_OPACITY: f32 = 0.45;
/// 响应曲线采样点数。
pub(crate) const CURVE_POINTS: usize = 128;
/// 自定义预设列表默认显示前 5 条。
pub(crate) const CUSTOM_PRESET_PREVIEW_LIMIT: usize = 5;
/// 竖条宽度 / thumb 直径 / 曲线线宽。
const BAR_WIDTH: f32 = 6.0;
const THUMB_SIZE: f32 = 10.0;
const CURVE_STROKE: f32 = 1.5;

/// 指针 x 落在哪一段：10 等宽列，x 出画布返回 `None`。
pub(crate) fn band_at_x(x: f32, left: f32, width: f32) -> Option<usize> {
    if width <= 0.0 || x < left || x > left + width {
        return None;
    }
    let column = width / BAND_COUNT as f32;
    let index = ((x - left) / column).floor() as isize;
    Some(index.clamp(0, BAND_COUNT as isize - 1) as usize)
}

/// 指针 y 换算成增益（dB）：±12 dB、上下各 10px padding、0 dB 在中线，
/// 钳位后按 0.5 dB 量化（half away from zero，`-0.0 → 0.0`）。
pub(crate) fn gain_at_y(y: f32, top: f32, height: f32) -> f32 {
    let usable = (height - CANVAS_PAD_Y * 2.0).max(1.0);
    let center = top + height / 2.0;
    let db = (center - y) / (usable / 2.0) * MAX_GAIN_DB;
    quantize_gain(db)
}

/// 增益（dB）换算成 canvas 内的 y 坐标。
pub(crate) fn y_for_gain(db: f32, top: f32, height: f32) -> f32 {
    let usable = (height - CANVAS_PAD_Y * 2.0).max(1.0);
    let center = top + height / 2.0;
    let clamped = db.clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
    center - (clamped / MAX_GAIN_DB) * (usable / 2.0)
}

/// 量化到 0.5 dB（half away from zero），钳位 ±12 dB，`-0.0 → 0.0`。
pub(crate) fn quantize_gain(db: f32) -> f32 {
    sanitize_gain(f64::from(db))
}

/// 量化后的新增益与当前值不同才调用 `set_band`；同值返回 `false`，
/// 避免点一下没动就把内置预设切成 `custom`。
pub(crate) fn apply_band_gain(eq: &mut EqSettings, band: usize, db: f32) -> bool {
    let Some(current) = eq.bands.0.get(band).copied() else {
        return false;
    };
    let next = quantize_gain(db);
    if next == current {
        return false;
    }
    eq.set_band(band, next);
    true
}

/// 关闭态 / 旁路段的透明度：只有开启且该段生效时才是 1.0。
pub(crate) fn band_opacity(enabled: bool, bypassed: bool) -> f32 {
    if enabled && !bypassed {
        1.0
    } else {
        DIMMED_OPACITY
    }
}

/// 该段此刻能不能拖：关闭态、越界下标、当前采样率下旁路的段都不能拖。
pub(crate) fn band_draggable(enabled: bool, sample_rate: u32, band: usize) -> bool {
    enabled && band < BAND_COUNT && !bypassed_bands(sample_rate)[band]
}

/// 按在画布上的 x 落在哪一段、且此刻能不能拖：关闭态 / 旁路段 / x 出画布返回 `None`。
pub(crate) fn draggable_band_at(
    enabled: bool,
    sample_rate: u32,
    bounds: Bounds<Pixels>,
    x: f32,
) -> Option<usize> {
    let band = band_at_x(x, f32::from(bounds.left()), f32::from(bounds.size.width))?;
    band_draggable(enabled, sample_rate, band).then_some(band)
}

/// 指针 x 是否落在画布横向范围内（拖动中锁定频段时只用来判断 x 出没出画布）。
pub(crate) fn x_in_bounds(bounds: Bounds<Pixels>, x: f32) -> bool {
    band_at_x(x, f32::from(bounds.left()), f32::from(bounds.size.width)).is_some()
}

/// 指针 y 按画布位置换算成增益（dB）。
pub(crate) fn gain_at_bounds(bounds: Bounds<Pixels>, y: f32) -> f32 {
    gain_at_y(y, f32::from(bounds.top()), f32::from(bounds.size.height))
}

fn effective_sample_rate(sample_rate: u32) -> u32 {
    if sample_rate == 0 {
        DEFAULT_SAMPLE_RATE
    } else {
        sample_rate
    }
}

/// 当前采样率下哪些频段不生效（`f0 >= 0.45·fs`）；采样率未知按 48 kHz 参考。
pub(crate) fn bypassed_bands(sample_rate: u32) -> [bool; BAND_COUNT] {
    let effective = effective_sample_rate(sample_rate);
    std::array::from_fn(|index| !is_band_active(BAND_FREQUENCIES_HZ[index], effective))
}

/// 自动前级显示：无曲目 / 加载中 / 采样率未知 → 「—」；关闭 / 平直 / 全旁路 → `0.0 dB`；
/// 否则显示引擎回读的 `applied_preamp_db`（0.1 dB 取整、U+2212）。
pub(crate) fn preamp_display(
    eq: &EqSettings,
    has_track: bool,
    eq_snapshot: EqSnapshot,
    loading: bool,
) -> String {
    let rate = eq_snapshot.decoder_sample_rate;
    if !has_track || loading || rate == 0 {
        return "—".to_string();
    }
    let active =
        eq.enabled
            && eq.bands.0.iter().enumerate().any(|(index, gain)| {
                *gain != 0.0 && is_band_active(BAND_FREQUENCIES_HZ[index], rate)
            });
    if !active {
        return format_db(0.0);
    }
    format_db(eq_snapshot.applied_preamp_db)
}

fn round_tenth(value: f32) -> f32 {
    if !value.is_finite() {
        return 0.0;
    }
    let rounded = (value * 10.0).round() / 10.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn format_tenth(value: f32, plus_sign: bool, suffix: &str) -> String {
    let rounded = round_tenth(value);
    if rounded < 0.0 {
        format!("−{:.1}{suffix}", -rounded)
    } else if plus_sign && rounded > 0.0 {
        format!("+{:.1}{suffix}", rounded)
    } else {
        format!("{:.1}{suffix}", rounded)
    }
}

fn format_db_with_sign(value: f32, plus_sign: bool) -> String {
    format_tenth(value, plus_sign, " dB")
}

/// 带符号的 1 位小数：正数 `+4.5`、负数 `−2.0`、零 `0.0`（U+2212）。
fn format_signed_tenth(value: f32) -> String {
    format_tenth(value, true, "")
}

/// 自定义预设摘要：全零返回 `None`（界面显示「平直」），否则返回 `(最大, 最小)` 文本。
/// 固定按曲线形状，不随采样率变。
pub(crate) fn preset_summary(bands: &BandGains) -> Option<(String, String)> {
    let sanitized = bands.sanitized();
    if sanitized.is_all_zero() {
        return None;
    }
    let mut max = f32::NEG_INFINITY;
    let mut min = f32::INFINITY;
    for gain in sanitized.0 {
        max = max.max(gain);
        min = min.min(gain);
    }
    Some((format_signed_tenth(max), format_signed_tenth(min)))
}

/// 自定义预设的自动名：`自定义预设 N`（按稳定 id，不用数量 / 下标）。
pub(crate) fn custom_preset_auto_name(language: Language, id: u32) -> String {
    language.textf(CUSTOM_PRESET_LABEL_KEY, &[id.to_string()])
}

/// 自定义预设显示名：有名字原样显示，没有名字用自动名。
pub(crate) fn custom_preset_display_name(language: Language, preset: &CustomPreset) -> String {
    match &preset.name {
        Some(name) => name.clone(),
        None => custom_preset_auto_name(language, preset.id),
    }
}

/// chips 行是否显示「自定义（未保存）」pill：当前曲线是未保存的自定义状态。
pub(crate) fn shows_unsaved_custom_pill(eq: &EqSettings) -> bool {
    eq.preset == "custom"
}

/// 自定义预设渲染顺序：按 id 倒序（最新在前），不改存储顺序。
fn custom_presets_newest_first(presets: &[CustomPreset]) -> Vec<&CustomPreset> {
    let mut ordered: Vec<&CustomPreset> = presets.iter().collect();
    ordered.sort_by_key(|preset| std::cmp::Reverse(preset.id));
    ordered
}

/// 列表实际显示的自定义预设：默认前 5 条，展开后全部。
pub(crate) fn visible_custom_presets(
    presets: &[CustomPreset],
    expanded: bool,
) -> Vec<&CustomPreset> {
    let mut ordered = custom_presets_newest_first(presets);
    if !expanded {
        ordered.truncate(CUSTOM_PRESET_PREVIEW_LIMIT);
    }
    ordered
}

/// 保存自定义预设被拦的原因：先看 20 条上限，再看编号是否耗尽。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CustomSaveBlock {
    Limit,
    IdsExhausted,
}

/// 保存自定义预设被拦的原因；`None` 表示可以保存（都不消耗编号）。
pub(crate) fn custom_save_block(eq: &EqSettings) -> Option<CustomSaveBlock> {
    if eq.custom_presets.len() >= MAX_CUSTOM_PRESETS {
        Some(CustomSaveBlock::Limit)
    } else if eq.custom_ids_exhausted() {
        Some(CustomSaveBlock::IdsExhausted)
    } else {
        None
    }
}

/// 保存按钮是否该置灰。
pub(crate) fn custom_save_blocked(eq: &EqSettings) -> bool {
    custom_save_block(eq).is_some()
}

/// 自动前级 / 读数格式：0.1 dB 取整，负数用 U+2212，`-0.0 → 0.0`。
pub(crate) fn format_db(value: f32) -> String {
    format_db_with_sign(value, false)
}

/// 拖动读数里的增益：正数带 `+`、负数用 U+2212、零写 `0.0 dB`（1 位小数）。
pub(crate) fn format_gain_readout(value: f32) -> String {
    format_db_with_sign(value, true)
}

/// 曲线 knots：`(0, 20 Hz)`、`((i+0.5)/10, f_i)`、`(1, 20 kHz)`。
fn curve_knots() -> [(f32, f64); BAND_COUNT + 2] {
    let mut knots = [(0.0f32, 0.0f64); BAND_COUNT + 2];
    knots[0] = (0.0, PREAMP_GRID_MIN_HZ);
    for (index, f0) in BAND_FREQUENCIES_HZ.iter().enumerate() {
        knots[index + 1] = ((index as f32 + 0.5) / BAND_COUNT as f32, *f0);
    }
    knots[BAND_COUNT + 1] = (1.0, PREAMP_GRID_MAX_HZ);
    knots
}

/// 归一化 x（0..1）对应的频率：相邻 knot 之间按 `log2(f)` 对 x 线性。
pub(crate) fn frequency_at_x(x: f32) -> f64 {
    let knots = curve_knots();
    let x = x.clamp(0.0, 1.0);
    for index in 0..knots.len() - 1 {
        let (x0, f0) = knots[index];
        let (x1, f1) = knots[index + 1];
        if x <= x1 || index == knots.len() - 2 {
            let t = if x1 > x0 { (x - x0) / (x1 - x0) } else { 0.0 };
            let log2 = f0.log2() + f64::from(t) * (f1.log2() - f0.log2());
            return 2f64.powf(log2);
        }
    }
    PREAMP_GRID_MAX_HZ
}

/// 频率对应的归一化 x（0..1），与 [`frequency_at_x`] 互逆。
pub(crate) fn x_at_frequency(freq_hz: f64) -> f32 {
    let knots = curve_knots();
    let freq = freq_hz.clamp(PREAMP_GRID_MIN_HZ, PREAMP_GRID_MAX_HZ);
    let log2 = freq.log2();
    for index in 0..knots.len() - 1 {
        let (x0, f0) = knots[index];
        let (x1, f1) = knots[index + 1];
        let l0 = f0.log2();
        let l1 = f1.log2();
        if log2 <= l1 || index == knots.len() - 2 {
            let t = if l1 > l0 {
                (log2 - l0) / (l1 - l0)
            } else {
                0.0
            };
            return x0 + (t as f32) * (x1 - x0);
        }
    }
    1.0
}

fn combined_response_db(bands: &BandGains, sample_rate: u32, freq_hz: f64) -> f64 {
    let mut total = 0.0;
    for (f0, gain) in BAND_FREQUENCIES_HZ.iter().zip(bands.0.iter()) {
        if *gain == 0.0 || !is_band_active(*f0, sample_rate) {
            continue;
        }
        total += peaking_magnitude_db(*f0, f64::from(*gain), sample_rate, freq_hz);
    }
    total
}

/// 一条响应曲线：128 个 `(x_norm, db)` 点（低采样率只画到 `min(20 kHz, fs/2)`）。
#[derive(Debug, Clone, Default)]
pub(crate) struct EqCurve {
    pub points: Arc<Vec<(f32, f32)>>,
    pub clipped: bool,
    pub reference_rate: bool,
    pub effective_rate: u32,
}

/// 按 `(量化到 0.5 dB 的 bands, sample_rate)` 缓存一条曲线；键变即重算。
#[derive(Debug, Default)]
pub(crate) struct EqCurveCache {
    key: Option<CurveKey>,
    curve: EqCurve,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CurveKey {
    bands: [u32; BAND_COUNT],
    sample_rate: u32,
}

impl CurveKey {
    fn new(bands: &BandGains, sample_rate: u32) -> Self {
        let sanitized = bands.sanitized();
        let mut bits = [0u32; BAND_COUNT];
        for (slot, gain) in bits.iter_mut().zip(sanitized.0.iter()) {
            *slot = gain.to_bits();
        }
        Self {
            bands: bits,
            sample_rate,
        }
    }
}

impl EqCurveCache {
    pub(crate) fn get_or_compute(&mut self, bands: &BandGains, sample_rate: u32) -> EqCurve {
        let key = CurveKey::new(bands, sample_rate);
        if self.key != Some(key) {
            self.curve = compute_curve(bands, sample_rate);
            self.key = Some(key);
        }
        self.curve.clone()
    }
}

/// 真实合成响应：活跃段叠加、不含自动前级 / 限幅；超 ±12 dB 裁剪并标记。
pub(crate) fn compute_curve(bands: &BandGains, sample_rate: u32) -> EqCurve {
    let bands = bands.sanitized();
    let reference_rate = sample_rate == 0;
    let rate = effective_sample_rate(sample_rate);
    let max_freq = PREAMP_GRID_MAX_HZ.min(f64::from(rate) / 2.0);
    let mut points = Vec::with_capacity(CURVE_POINTS);
    let mut clipped = false;
    if max_freq > PREAMP_GRID_MIN_HZ {
        let x_end = x_at_frequency(max_freq).clamp(0.0, 1.0);
        let last = (CURVE_POINTS - 1) as f32;
        for index in 0..CURVE_POINTS {
            let x = index as f32 / last;
            if x > x_end {
                break;
            }
            let raw = combined_response_db(&bands, rate, frequency_at_x(x));
            if raw > f64::from(MAX_GAIN_DB) || raw < -f64::from(MAX_GAIN_DB) {
                clipped = true;
            }
            let db = raw.clamp(-f64::from(MAX_GAIN_DB), f64::from(MAX_GAIN_DB)) as f32;
            points.push((x, db));
        }
        if x_end < 1.0 {
            let last_x = points.last().map(|(x, _)| *x).unwrap_or(0.0);
            if last_x < x_end {
                let raw = combined_response_db(&bands, rate, max_freq);
                if raw > f64::from(MAX_GAIN_DB) || raw < -f64::from(MAX_GAIN_DB) {
                    clipped = true;
                }
                let db = raw.clamp(-f64::from(MAX_GAIN_DB), f64::from(MAX_GAIN_DB)) as f32;
                points.push((x_end, db));
            }
        }
    }
    EqCurve {
        points: Arc::new(points),
        clipped,
        reference_rate,
        effective_rate: rate,
    }
}

fn rounded_quad(bounds: Bounds<Pixels>, radius: f32, color: Rgba) -> gpui::PaintQuad {
    gpui::quad(
        bounds,
        Corners::all(px(radius)),
        color,
        Edges::all(px(0.0)),
        gpui::transparent_black(),
        gpui::BorderStyle::Solid,
    )
}

fn build_curve_path(points: &[(f32, f32)], bounds: Bounds<Pixels>) -> Option<Path<Pixels>> {
    if points.len() < 2 {
        return None;
    }
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let left = f32::from(bounds.origin.x);
    let top = f32::from(bounds.origin.y);
    let mut builder = PathBuilder::stroke(px(CURVE_STROKE));
    for (index, &(x_norm, db)) in points.iter().enumerate() {
        if !x_norm.is_finite() || !db.is_finite() {
            return None;
        }
        let x = left + x_norm.clamp(0.0, 1.0) * width;
        let y = y_for_gain(db, top, height);
        let target = point(px(x), px(y));
        if index == 0 {
            builder.move_to(target);
        } else {
            builder.line_to(target);
        }
    }
    builder.build().ok()
}

fn paint_canvas(
    bounds: Bounds<Pixels>,
    bands: BandGains,
    curve: &EqCurve,
    enabled: bool,
    bypassed: &[bool; BAND_COUNT],
    window: &mut Window,
) {
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let left = f32::from(bounds.origin.x);
    let top = f32::from(bounds.origin.y);
    let center_y = top + height / 2.0;
    let usable = (height - CANVAS_PAD_Y * 2.0).max(1.0);
    let grid_alpha = band_opacity(enabled, false);

    for db in [
        MAX_GAIN_DB,
        MAX_GAIN_DB / 2.0,
        0.0,
        -MAX_GAIN_DB / 2.0,
        -MAX_GAIN_DB,
    ] {
        let y = y_for_gain(db, top, height);
        let color = if db == 0.0 {
            theme::text_faint().opacity(0.55 * grid_alpha)
        } else {
            theme::border().opacity(0.7 * grid_alpha)
        };
        let rect = Bounds {
            origin: point(px(left), px(y - 0.5)),
            size: size(px(width), px(1.0)),
        };
        window.paint_quad(fill(rect, color));
    }

    let column = width / BAND_COUNT as f32;
    for (index, gain) in bands.0.iter().enumerate() {
        let center_x = left + (index as f32 + 0.5) * column;
        let alpha = band_opacity(enabled, bypassed[index]);
        let track = Bounds {
            origin: point(px(center_x - BAR_WIDTH / 2.0), px(top + CANVAS_PAD_Y)),
            size: size(px(BAR_WIDTH), px(usable)),
        };
        window.paint_quad(rounded_quad(
            track,
            BAR_WIDTH / 2.0,
            theme::surface_hover().opacity(alpha),
        ));

        let gain = gain.clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
        let gain_y = y_for_gain(gain, top, height);
        let (fill_top, fill_bottom) = if gain >= 0.0 {
            (gain_y, center_y)
        } else {
            (center_y, gain_y)
        };
        if fill_bottom - fill_top > 0.5 {
            let fill_rect = Bounds {
                origin: point(px(center_x - BAR_WIDTH / 2.0), px(fill_top)),
                size: size(px(BAR_WIDTH), px(fill_bottom - fill_top)),
            };
            window.paint_quad(rounded_quad(
                fill_rect,
                BAR_WIDTH / 2.0,
                theme::accent().opacity(alpha),
            ));
        }

        let thumb_rect = Bounds {
            origin: point(
                px(center_x - THUMB_SIZE / 2.0),
                px(gain_y - THUMB_SIZE / 2.0),
            ),
            size: size(px(THUMB_SIZE), px(THUMB_SIZE)),
        };
        window.paint_quad(rounded_quad(
            thumb_rect,
            THUMB_SIZE / 2.0,
            theme::text().opacity(alpha),
        ));
    }

    if let Some(path) = build_curve_path(&curve.points, bounds) {
        let alpha = band_opacity(enabled, false);
        window.paint_path(path, theme::accent().opacity(alpha));
    }
}

/// 180px 高的 canvas：网格 + 10 根竖条 + 真实合成响应曲线；绘制时把位置写进 `bounds_slot`。
pub(crate) fn eq_canvas(
    bands: BandGains,
    curve: EqCurve,
    enabled: bool,
    bypassed: [bool; BAND_COUNT],
    bounds_slot: Arc<Mutex<Option<Bounds<Pixels>>>>,
) -> impl IntoElement {
    canvas(
        move |bounds, _window, _cx| {
            if let Ok(mut guard) = bounds_slot.lock() {
                *guard = Some(bounds);
            }
        },
        move |bounds, _state, window, _cx| {
            paint_canvas(bounds, bands, &curve, enabled, &bypassed, window);
        },
    )
    .absolute()
    .size_full()
}

/// 设置页「音效」分区里 canvas 外层的容器（显式 180px 高）：
/// 画布记录位置，透明 overlay 负责按下开始拖动；关闭态不绑拖动、不显示手型。
pub(crate) fn canvas_box(
    bands: BandGains,
    curve: EqCurve,
    enabled: bool,
    bypassed: [bool; BAND_COUNT],
    bounds_slot: Arc<Mutex<Option<Bounds<Pixels>>>>,
    cx: &mut Context<Root>,
) -> AnyElement {
    let on_down = cx.listener(|root, event: &MouseDownEvent, _window, cx| {
        root.begin_eq_drag(f32::from(event.position.x), f32::from(event.position.y));
        cx.notify();
    });
    div()
        .relative()
        .w_full()
        .h(px(CANVAS_HEIGHT))
        .child(eq_canvas(bands, curve, enabled, bypassed, bounds_slot))
        .child(
            div()
                .id("eq-canvas-overlay")
                .absolute()
                .size_full()
                .when(enabled, |this| {
                    this.cursor_pointer()
                        .on_mouse_down(MouseButton::Left, on_down)
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sodam_core::eq::{BandGains, EqSettings};

    fn eq_with(preset: &str) -> EqSettings {
        let mut eq = EqSettings::default();
        assert!(eq.select_builtin(preset).is_some());
        eq
    }

    #[test]
    fn band_at_x_splits_ten_equal_columns() {
        assert_eq!(band_at_x(0.0, 0.0, 100.0), Some(0));
        assert_eq!(band_at_x(9.9, 0.0, 100.0), Some(0));
        assert_eq!(band_at_x(10.0, 0.0, 100.0), Some(1));
        assert_eq!(band_at_x(99.9, 0.0, 100.0), Some(9));
        assert_eq!(band_at_x(100.0, 0.0, 100.0), Some(9));
        assert_eq!(band_at_x(-0.1, 0.0, 100.0), None);
        assert_eq!(band_at_x(100.1, 0.0, 100.0), None);
        assert_eq!(band_at_x(50.0, 0.0, 0.0), None);
        assert_eq!(band_at_x(20.0, 10.0, 100.0), Some(1));
    }

    #[test]
    fn gain_at_y_maps_center_to_zero_and_clamps_edges() {
        let top = 0.0;
        let height = 180.0;
        assert_eq!(gain_at_y(90.0, top, height), 0.0);
        assert!(gain_at_y(90.0, top, height).is_sign_positive());
        assert_eq!(gain_at_y(10.0, top, height), 12.0);
        assert_eq!(gain_at_y(170.0, top, height), -12.0);
        assert_eq!(gain_at_y(0.0, top, height), 12.0);
        assert_eq!(gain_at_y(180.0, top, height), -12.0);
        assert_eq!(gain_at_y(90.0 - 80.0 / 12.0, top, height), 1.0);
        assert_eq!(gain_at_y(90.0 - 80.0 / 12.0 * 0.3, top, height), 0.5);
        assert_eq!(gain_at_y(90.0 + 80.0 / 12.0 * 0.3, top, height), -0.5);
        assert_eq!(gain_at_y(90.0 - 80.0 / 12.0 * 0.2, top, height), 0.0);
        assert_eq!(gain_at_y(90.0 + 80.0 / 12.0 * 0.2, top, height), 0.0);
    }

    #[test]
    fn quantize_gain_rounds_half_away_from_zero_and_normalizes_negative_zero() {
        assert_eq!(quantize_gain(0.25), 0.5);
        assert_eq!(quantize_gain(-0.25), -0.5);
        assert_eq!(quantize_gain(0.75), 1.0);
        assert_eq!(quantize_gain(-0.75), -1.0);
        assert_eq!(quantize_gain(0.24), 0.0);
        assert_eq!(quantize_gain(-0.24), 0.0);
        assert_eq!(quantize_gain(12.3), 12.0);
        assert_eq!(quantize_gain(-12.3), -12.0);
        assert_eq!(quantize_gain(f32::NAN), 0.0);
        assert_eq!(quantize_gain(f32::INFINITY), 0.0);
        let zero = quantize_gain(-0.0);
        assert_eq!(zero, 0.0);
        assert!(zero.is_sign_positive());
    }

    #[test]
    fn y_for_gain_roundtrips_through_gain_at_y() {
        for db in [-12.0, -6.5, -0.5, 0.0, 0.5, 3.5, 12.0] {
            let y = y_for_gain(db, 20.0, 180.0);
            assert_eq!(gain_at_y(y, 20.0, 180.0), db);
        }
    }

    #[test]
    fn same_band_value_does_not_switch_preset() {
        let mut eq = eq_with("rock");
        let current = eq.bands[0];
        assert!(!apply_band_gain(&mut eq, 0, current));
        assert_eq!(eq.preset, "rock", "同值不切 preset");
        assert!(!apply_band_gain(&mut eq, 0, current + 0.1));
        assert_eq!(eq.preset, "rock", "量化后同值也不切 preset");
        assert!(apply_band_gain(&mut eq, 0, current + 1.0));
        assert_eq!(eq.preset, "custom");
        assert_eq!(eq.bands[0], current + 1.0);
        assert!(!apply_band_gain(&mut eq, 99, 6.0));
    }

    #[test]
    fn disabled_and_bypassed_bands_are_dimmed() {
        assert_eq!(band_opacity(true, false), 1.0);
        assert_eq!(band_opacity(false, false), DIMMED_OPACITY);
        assert_eq!(band_opacity(true, true), DIMMED_OPACITY);
        assert_eq!(band_opacity(false, true), DIMMED_OPACITY);
    }

    #[test]
    fn band_draggable_requires_enabled_and_active_band() {
        assert!(band_draggable(true, 48_000, 0));
        assert!(band_draggable(true, 48_000, 9));
        assert!(!band_draggable(false, 48_000, 0), "关闭态不可拖");
        assert!(!band_draggable(true, 8_000, 7), "8k 下 8k 段旁路不可拖");
        assert!(!band_draggable(true, 8_000, 8));
        assert!(!band_draggable(true, 8_000, 9));
        assert!(band_draggable(true, 8_000, 6), "8k 下 2k 段仍可拖");
        assert!(!band_draggable(true, 48_000, BAND_COUNT), "越界下标不可拖");
        assert!(band_draggable(true, 0, 9), "采样率未知按 48k 参考");
    }

    #[test]
    fn draggable_band_at_rejects_disabled_bypassed_and_outside() {
        let bounds = Bounds {
            origin: point(px(0.0), px(100.0)),
            size: size(px(300.0), px(180.0)),
        };
        assert_eq!(draggable_band_at(true, 48_000, bounds, 150.0), Some(5));
        assert_eq!(
            draggable_band_at(false, 48_000, bounds, 150.0),
            None,
            "关闭态不可拖"
        );
        assert_eq!(
            draggable_band_at(true, 8_000, bounds, 225.0),
            None,
            "8k 下 4k 段旁路不可拖"
        );
        assert_eq!(
            draggable_band_at(true, 8_000, bounds, 195.0),
            Some(6),
            "8k 下 2k 段仍可拖"
        );
        assert_eq!(
            draggable_band_at(true, 48_000, bounds, -1.0),
            None,
            "x 出画布忽略"
        );
        assert_eq!(
            draggable_band_at(true, 48_000, bounds, 301.0),
            None,
            "x 出画布忽略"
        );
    }

    #[test]
    fn bypassed_bands_follow_sample_rate() {
        assert_eq!(bypassed_bands(48_000), [false; BAND_COUNT]);
        assert_eq!(bypassed_bands(44_100), [false; BAND_COUNT]);
        assert_eq!(bypassed_bands(0), [false; BAND_COUNT]);
        let at_8k = bypassed_bands(8_000);
        assert_eq!(
            at_8k,
            [false, false, false, false, false, false, false, true, true, true]
        );
        let at_16k = bypassed_bands(16_000);
        assert_eq!(
            at_16k,
            [false, false, false, false, false, false, false, false, true, true]
        );
        let at_32k = bypassed_bands(32_000);
        assert_eq!(
            at_32k,
            [false, false, false, false, false, false, false, false, false, true]
        );
    }

    #[test]
    fn curve_knots_land_on_band_centers() {
        assert!((frequency_at_x(0.0) - 20.0).abs() < 1e-6);
        assert!((frequency_at_x(1.0) - 20_000.0).abs() < 1e-6);
        for (index, f0) in BAND_FREQUENCIES_HZ.iter().enumerate() {
            let x = (index as f32 + 0.5) / BAND_COUNT as f32;
            assert!(
                (frequency_at_x(x) - *f0).abs() < 1e-6,
                "band {index} 中心应落在 {f0} Hz"
            );
            assert!((x_at_frequency(*f0) - x).abs() < 1e-5);
        }
    }

    #[test]
    fn flat_curve_is_zero_and_reference_rate_is_flagged() {
        let flat = BandGains::default();
        let curve = compute_curve(&flat, 48_000);
        assert!(!curve.reference_rate);
        assert_eq!(curve.effective_rate, 48_000);
        assert_eq!(curve.points.len(), CURVE_POINTS);
        assert!(curve.points.iter().all(|(_, db)| *db == 0.0));
        assert!(!curve.clipped);

        let reference = compute_curve(&flat, 0);
        assert!(reference.reference_rate);
        assert_eq!(reference.effective_rate, 48_000);
        assert_eq!(reference.points.len(), CURVE_POINTS);
        assert!(reference.points.iter().all(|(_, db)| *db == 0.0));
    }

    #[test]
    fn curve_uses_combined_response_and_clips_at_twelve_db() {
        let rock = eq_with("rock");
        let curve = compute_curve(&rock.bands, 48_000);
        assert_eq!(curve.points.len(), CURVE_POINTS);
        assert!(!curve.clipped);
        assert!(curve.points.iter().any(|(_, db)| *db != 0.0));

        let all_boost = BandGains([12.0; BAND_COUNT]);
        let clipped = compute_curve(&all_boost, 48_000);
        assert!(clipped.clipped, "十段全 +12 dB 应超出 ±12 dB 显示范围");
        assert!(clipped
            .points
            .iter()
            .all(|(_, db)| *db >= -MAX_GAIN_DB && *db <= MAX_GAIN_DB));
    }

    #[test]
    fn low_sample_rate_curve_stops_at_nyquist() {
        let treble = eq_with("treble_boost");
        let at_8k = compute_curve(&treble.bands, 8_000);
        let last_x = at_8k.points.last().map(|(x, _)| *x).unwrap_or(0.0);
        assert!((last_x - 0.75).abs() < 1e-4, "8k 只画到 4 kHz（x=0.75）");
        let at_16k = compute_curve(&treble.bands, 16_000);
        let last_x = at_16k.points.last().map(|(x, _)| *x).unwrap_or(0.0);
        assert!((last_x - 0.85).abs() < 1e-4, "16k 只画到 8 kHz（x=0.85）");
    }

    #[test]
    fn curve_sanitizes_bands_before_computing() {
        let raw = BandGains([12.3, f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let sanitized = raw.sanitized();
        let from_raw = compute_curve(&raw, 48_000);
        let from_sanitized = compute_curve(&sanitized, 48_000);
        assert_eq!(from_raw.points, from_sanitized.points);
    }

    #[test]
    fn curve_cache_reuses_points_until_key_changes() {
        let rock = eq_with("rock");
        let mut cache = EqCurveCache::default();
        let first = cache.get_or_compute(&rock.bands, 48_000);
        let second = cache.get_or_compute(&rock.bands, 48_000);
        assert!(Arc::ptr_eq(&first.points, &second.points), "同键复用缓存");

        let other_rate = cache.get_or_compute(&rock.bands, 44_100);
        assert!(!Arc::ptr_eq(&first.points, &other_rate.points));

        let pop = eq_with("pop");
        let other_bands = cache.get_or_compute(&pop.bands, 44_100);
        assert!(!Arc::ptr_eq(&other_rate.points, &other_bands.points));
    }

    #[test]
    fn curve_path_is_none_when_any_point_is_not_finite() {
        let bounds = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(300.0), px(180.0)),
        };
        assert!(build_curve_path(&[], bounds).is_none());
        assert!(build_curve_path(&[(0.0, 0.0)], bounds).is_none());
        assert!(build_curve_path(&[(0.0, 0.0), (f32::NAN, 0.0)], bounds).is_none());
        assert!(build_curve_path(&[(0.0, 0.0), (1.0, 0.0)], bounds).is_some());
    }

    #[test]
    fn preamp_display_follows_priority() {
        let mut eq = eq_with("rock");
        eq.enabled = true;
        let rock_bands = eq.bands;
        let active = EqSnapshot {
            applied_preamp_db: -3.9,
            decoder_sample_rate: 48_000,
        };
        assert_eq!(preamp_display(&eq, true, active, false), "−3.9 dB");

        assert_eq!(preamp_display(&eq, false, active, false), "—");
        assert_eq!(preamp_display(&eq, true, active, true), "—");
        assert_eq!(
            preamp_display(
                &eq,
                true,
                EqSnapshot {
                    applied_preamp_db: -3.9,
                    decoder_sample_rate: 0,
                },
                false
            ),
            "—"
        );

        eq.enabled = false;
        assert_eq!(preamp_display(&eq, true, active, false), "0.0 dB");

        eq.enabled = true;
        eq.bands = BandGains::default();
        assert_eq!(preamp_display(&eq, true, active, false), "0.0 dB");

        eq.bands = BandGains([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 6.0]);
        let at_8k = EqSnapshot {
            applied_preamp_db: -3.1,
            decoder_sample_rate: 8_000,
        };
        assert_eq!(preamp_display(&eq, true, at_8k, false), "0.0 dB");

        eq.bands = rock_bands;
        let rounded = EqSnapshot {
            applied_preamp_db: -3.25,
            decoder_sample_rate: 48_000,
        };
        assert_eq!(preamp_display(&eq, true, rounded, false), "−3.3 dB");
        let tiny = EqSnapshot {
            applied_preamp_db: -0.04,
            decoder_sample_rate: 48_000,
        };
        assert_eq!(preamp_display(&eq, true, tiny, false), "0.0 dB");
    }

    #[test]
    fn db_formatting_uses_unicode_minus() {
        assert_eq!(format_db(0.0), "0.0 dB");
        assert_eq!(format_db(-0.0), "0.0 dB");
        assert_eq!(format_db(-3.2), "−3.2 dB");
        assert_eq!(format_db(-3.25), "−3.3 dB");
    }

    #[test]
    fn gain_readout_formats_positive_negative_and_zero() {
        assert_eq!(format_gain_readout(3.5), "+3.5 dB");
        assert_eq!(format_gain_readout(-3.5), "−3.5 dB");
        assert_eq!(format_gain_readout(0.0), "0.0 dB");
        assert_eq!(format_gain_readout(-0.0), "0.0 dB");
        assert_eq!(format_gain_readout(0.5), "+0.5 dB");
    }

    #[test]
    fn custom_preset_summary_formats_max_min_and_flat() {
        assert_eq!(preset_summary(&BandGains::default()), None, "全零显示平直");
        assert_eq!(
            preset_summary(&BandGains([
                4.5, 0.0, -2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0
            ])),
            Some(("+4.5".to_string(), "−2.0".to_string()))
        );
        assert_eq!(
            preset_summary(&BandGains([
                0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.5
            ])),
            Some(("+0.5".to_string(), "0.0".to_string()))
        );
        assert_eq!(
            preset_summary(&BandGains([
                -1.0, -3.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0
            ])),
            Some(("0.0".to_string(), "−3.5".to_string()))
        );
        assert_eq!(
            preset_summary(&BandGains([
                1.0, 2.0, 1.5, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0
            ])),
            Some(("+2.0".to_string(), "+1.0".to_string()))
        );
        assert_eq!(
            preset_summary(&BandGains([
                12.3,
                f32::NAN,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0
            ])),
            Some(("+12.0".to_string(), "0.0".to_string())),
            "先按 0.5 dB 量化再取最大最小"
        );
    }

    #[test]
    fn custom_presets_render_newest_first_and_collapse_after_five() {
        let presets: Vec<CustomPreset> = (1..=7)
            .map(|id| CustomPreset {
                id,
                name: None,
                bands: BandGains::default(),
            })
            .collect();
        let ordered: Vec<u32> = custom_presets_newest_first(&presets)
            .into_iter()
            .map(|preset| preset.id)
            .collect();
        assert_eq!(ordered, vec![7, 6, 5, 4, 3, 2, 1], "按 id 倒序渲染");
        assert_eq!(
            presets.iter().map(|preset| preset.id).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6, 7],
            "不改存储顺序"
        );
        let collapsed: Vec<u32> = visible_custom_presets(&presets, false)
            .into_iter()
            .map(|preset| preset.id)
            .collect();
        assert_eq!(collapsed, vec![7, 6, 5, 4, 3], "默认前 5 条");
        let expanded: Vec<u32> = visible_custom_presets(&presets, true)
            .into_iter()
            .map(|preset| preset.id)
            .collect();
        assert_eq!(expanded, vec![7, 6, 5, 4, 3, 2, 1], "展开显示全部");
        let five: Vec<CustomPreset> = presets.into_iter().take(5).collect();
        assert_eq!(visible_custom_presets(&five, false).len(), 5);
    }

    #[test]
    fn custom_preset_names_and_unsaved_pill_follow_spec() {
        let named = CustomPreset {
            id: 7,
            name: Some("我的曲线".to_string()),
            bands: BandGains::default(),
        };
        let auto = CustomPreset {
            id: 8,
            name: None,
            bands: BandGains::default(),
        };
        assert_eq!(
            custom_preset_display_name(Language::Chinese, &named),
            "我的曲线",
            "自定义名原样显示"
        );
        assert_eq!(
            custom_preset_display_name(Language::English, &named),
            "我的曲线",
            "自定义名不过 localized_or_raw"
        );
        assert_eq!(
            custom_preset_display_name(Language::Chinese, &auto),
            "自定义预设 8"
        );
        assert_eq!(
            custom_preset_display_name(Language::English, &auto),
            "Custom preset 8"
        );

        let mut eq = EqSettings::default();
        assert!(!shows_unsaved_custom_pill(&eq));
        eq.preset = "custom".to_string();
        assert!(shows_unsaved_custom_pill(&eq));
        eq.preset = "custom:1".to_string();
        assert!(
            !shows_unsaved_custom_pill(&eq),
            "已保存自定义不显示未保存 pill"
        );
        eq.preset = "flat".to_string();
        assert!(!shows_unsaved_custom_pill(&eq));
    }

    #[test]
    fn custom_save_blocked_checks_count_then_exhausted_ids() {
        let mut eq = EqSettings::default();
        assert_eq!(custom_save_block(&eq), None);
        assert!(!custom_save_blocked(&eq));
        for _ in 0..MAX_CUSTOM_PRESETS {
            assert!(eq.save_custom().is_some());
        }
        assert_eq!(custom_save_block(&eq), Some(CustomSaveBlock::Limit));
        assert!(custom_save_blocked(&eq), "满 20 条置灰");

        let mut exhausted = EqSettings {
            next_custom_id: u32::MAX,
            ..EqSettings::default()
        };
        assert_eq!(custom_save_block(&exhausted), None);
        assert!(!custom_save_blocked(&exhausted), "还能分配一次 u32::MAX");
        assert_eq!(exhausted.save_custom(), Some(u32::MAX));
        assert_eq!(
            custom_save_block(&exhausted),
            Some(CustomSaveBlock::IdsExhausted)
        );
        assert!(custom_save_blocked(&exhausted), "编号耗尽置灰");

        let mut both = EqSettings::default();
        for _ in 0..MAX_CUSTOM_PRESETS {
            assert!(both.save_custom().is_some());
        }
        both.next_custom_id = u32::MAX;
        both.custom_presets[0].id = u32::MAX;
        assert_eq!(
            custom_save_block(&both),
            Some(CustomSaveBlock::Limit),
            "先检查 20 条上限，再检查编号耗尽"
        );
    }
}
