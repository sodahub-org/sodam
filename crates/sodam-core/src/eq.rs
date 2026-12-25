//! 均衡器（EQ）的模型、预设曲线、归一化、自动前级与实时 DSP。
//!
//! 纯函数与配置模型可直接单测；`EqSource` / `EqControl` 是音频线程用的 DSP 级，
//! 不碰 UI，也不依赖 GPUI。

use rodio::source::SeekError;
use rodio::{ChannelCount, SampleRate, Source};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 频段数量：ISO 10 段。
pub const BAND_COUNT: usize = 10;

/// 代码 / 存储频点（Hz）：ISO 266 标称值。
pub const BAND_FREQUENCIES_HZ: [f64; BAND_COUNT] = [
    31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

/// UI 频率标签：32 / 64 对应 31.5 / 63 Hz。
pub const BAND_LABELS: [&str; BAND_COUNT] = [
    "32", "64", "125", "250", "500", "1k", "2k", "4k", "8k", "16k",
];

/// 全部频段都是 peaking，Q = √2。
pub const EQ_Q: f64 = std::f64::consts::SQRT_2;

/// 单段增益范围（dB）。
pub const MAX_GAIN_DB: f32 = 12.0;

/// 增益步进（dB）。
pub const GAIN_STEP_DB: f32 = 0.5;

/// 自定义预设上限。
pub const MAX_CUSTOM_PRESETS: usize = 20;

/// 自定义预设名称上限（Unicode 标量值）。
pub const MAX_CUSTOM_NAME_CHARS: usize = 32;

/// 自动命名自定义预设的文案 key（`textf` 模板）。
pub const CUSTOM_PRESET_LABEL_KEY: &str = "自定义预设 {}";

/// 自动前级对数网格点数。
pub const PREAMP_GRID_POINTS: usize = 512;

/// 自动前级网格下限（Hz）。
pub const PREAMP_GRID_MIN_HZ: f64 = 20.0;

/// 自动前级网格上限（Hz）；实际取 min(20 kHz, fs/2)。
pub const PREAMP_GRID_MAX_HZ: f64 = 20000.0;

/// 自动前级固定余量（dB）。
pub const PREAMP_HEADROOM_DB: f64 = 1.0;

/// 10 段增益（dB），序列化为 10 元素数组。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BandGains(pub [f32; BAND_COUNT]);

impl Default for BandGains {
    fn default() -> Self {
        Self([0.0; BAND_COUNT])
    }
}

impl BandGains {
    /// 逐段清洗：非有限归 0、钳位 ±12、量化 0.5 dB、`-0.0` 归 `+0.0`。
    pub fn sanitized(&self) -> Self {
        let mut gains = [0.0f32; BAND_COUNT];
        for (slot, gain) in gains.iter_mut().zip(self.0.iter()) {
            *slot = sanitize_gain(f64::from(*gain));
        }
        Self(gains)
    }

    /// 10 段是否全为 0 dB。
    pub fn is_all_zero(&self) -> bool {
        self.0.iter().all(|gain| *gain == 0.0)
    }

    fn from_json_value(value: &Value) -> Self {
        let mut gains = [0.0f32; BAND_COUNT];
        if let Some(items) = value.as_array() {
            for (slot, item) in gains.iter_mut().zip(items.iter()) {
                *slot = sanitize_gain(item.as_f64().unwrap_or(0.0));
            }
        }
        Self(gains)
    }
}

impl std::ops::Index<usize> for BandGains {
    type Output = f32;

    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

impl Serialize for BandGains {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BandGains {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(Self::from_json_value(&value))
    }
}

/// 单段增益清洗：反序列化与归一化共用同一实现。
pub fn sanitize_gain(value: f64) -> f32 {
    if !value.is_finite() {
        return 0.0;
    }
    let limit = f64::from(MAX_GAIN_DB);
    let clamped = value.clamp(-limit, limit);
    let step = f64::from(GAIN_STEP_DB);
    let quantized = (clamped / step).round() * step;
    if quantized == 0.0 {
        0.0
    } else {
        quantized as f32
    }
}

/// 自定义预设：`name = None` 表示自动命名（[`CUSTOM_PRESET_LABEL_KEY`]）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CustomPreset {
    pub id: u32,
    pub name: Option<String>,
    pub bands: BandGains,
}

impl CustomPreset {
    fn from_json_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let id = object
            .get("id")?
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string);
        let bands = object
            .get("bands")
            .map(BandGains::from_json_value)
            .unwrap_or_default();
        Some(Self { id, name, bands })
    }
}

impl<'de> Deserialize<'de> for CustomPreset {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Self::from_json_value(&value).ok_or_else(|| D::Error::custom("invalid custom preset"))
    }
}

/// 均衡器设置：默认关闭且平直。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EqSettings {
    pub enabled: bool,
    pub preset: String,
    pub bands: BandGains,
    pub custom_presets: Vec<CustomPreset>,
    pub next_custom_id: u32,
}

impl Default for EqSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: "flat".to_string(),
            bands: BandGains::default(),
            custom_presets: Vec::new(),
            next_custom_id: 1,
        }
    }
}

impl<'de> Deserialize<'de> for EqSettings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let object = value
            .as_object()
            .ok_or_else(|| D::Error::custom("eq settings must be a JSON object"))?;
        let enabled = object
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let bands = object
            .get("bands")
            .map(BandGains::from_json_value)
            .unwrap_or_default();
        let preset = match object.get("preset") {
            Some(value) => match value.as_str() {
                Some(preset) => preset.to_string(),
                None => "custom".to_string(),
            },
            None => {
                if bands.is_all_zero() {
                    "flat".to_string()
                } else {
                    "custom".to_string()
                }
            }
        };
        let custom_presets = match object.get("custom_presets") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(CustomPreset::from_json_value)
                .collect(),
            _ => Vec::new(),
        };
        let next_custom_id = object
            .get("next_custom_id")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(1);
        Ok(Self {
            enabled,
            preset,
            bands,
            custom_presets,
            next_custom_id,
        })
    }
}

/// 内置预设：id、中文文案 key 与冻结曲线单一来源。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BuiltinPreset {
    pub id: &'static str,
    pub label_key: &'static str,
    pub bands: BandGains,
}

/// 9 个冻结的内置预设。
pub const BUILTIN_PRESETS: [BuiltinPreset; 9] = [
    BuiltinPreset {
        id: "flat",
        label_key: "平直",
        bands: BandGains([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    },
    BuiltinPreset {
        id: "pop",
        label_key: "流行",
        bands: BandGains([1.0, 0.5, 0.0, -1.0, -1.5, -1.0, 0.0, 1.0, 1.5, 1.5]),
    },
    BuiltinPreset {
        id: "rock",
        label_key: "摇滚",
        bands: BandGains([2.5, 2.0, 1.0, -0.5, -2.5, -3.0, -1.5, 0.5, 1.5, 2.0]),
    },
    BuiltinPreset {
        id: "classical",
        label_key: "古典",
        bands: BandGains([2.0, 1.5, 1.0, 0.0, -2.0, -2.0, -1.0, 0.0, 1.0, 1.5]),
    },
    BuiltinPreset {
        id: "bass_boost",
        label_key: "低音增强",
        bands: BandGains([4.5, 4.0, 2.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    },
    BuiltinPreset {
        id: "vocal_boost",
        label_key: "人声增强",
        bands: BandGains([-2.0, -1.5, -0.5, 1.0, 2.5, 3.0, 2.5, 1.5, 0.0, -0.5]),
    },
    BuiltinPreset {
        id: "jazz",
        label_key: "爵士",
        bands: BandGains([2.0, 1.5, 1.0, 1.0, -1.0, -1.0, 0.0, 0.5, 1.5, 2.0]),
    },
    BuiltinPreset {
        id: "electronic",
        label_key: "电子",
        bands: BandGains([3.0, 2.5, 1.0, 0.0, -1.5, 0.5, 1.0, 1.5, 2.5, 3.0]),
    },
    BuiltinPreset {
        id: "treble_boost",
        label_key: "高音增强",
        bands: BandGains([0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 2.0, 3.5, 4.5, 5.5]),
    },
];

/// 按 id 查内置预设。
pub fn builtin_preset(id: &str) -> Option<&'static BuiltinPreset> {
    BUILTIN_PRESETS.iter().find(|preset| preset.id == id)
}

fn normalize_custom_name(name: Option<String>) -> Option<String> {
    let name = name?;
    let truncated: String = name.trim().chars().take(MAX_CUSTOM_NAME_CHARS).collect();
    let trimmed = truncated.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_custom_preset_id(preset: &str) -> Option<u32> {
    let digits = preset.strip_prefix("custom:")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok()
}

/// 归一化 EQ 设置（幂等）：清洗增益、整理自定义预设、规范 preset 并按预设覆盖曲线。
///
/// 自定义预设重名按 `name.to_lowercase()` 去重（Unicode lowercase，不是完整 casefold），
/// 保留第一条，后面的 `name` 清空。
pub fn normalize_eq(eq: &mut EqSettings) {
    eq.bands = eq.bands.sanitized();

    let mut max_id = 0u32;
    for preset in &mut eq.custom_presets {
        preset.bands = preset.bands.sanitized();
        preset.name = normalize_custom_name(preset.name.take());
        max_id = max_id.max(preset.id);
    }

    let mut seen_ids = HashSet::new();
    eq.custom_presets
        .retain(|preset| seen_ids.insert(preset.id));

    let mut seen_names = HashSet::new();
    for preset in &mut eq.custom_presets {
        let Some(name) = &preset.name else {
            continue;
        };
        let key = name.to_lowercase();
        if !seen_names.insert(key) {
            preset.name = None;
        }
    }

    eq.custom_presets.truncate(MAX_CUSTOM_PRESETS);
    eq.next_custom_id = eq.next_custom_id.max(1).max(max_id.saturating_add(1));

    let normalized = eq.preset.trim().to_ascii_lowercase();
    if let Some(builtin) = builtin_preset(&normalized) {
        eq.bands = builtin.bands;
        eq.preset = builtin.id.to_string();
    } else if normalized == "custom" {
        eq.preset = "custom".to_string();
    } else if let Some(id) = parse_custom_preset_id(&normalized) {
        if let Some(preset) = eq.custom_presets.iter().find(|preset| preset.id == id) {
            eq.bands = preset.bands;
            eq.preset = format!("custom:{id}");
        } else {
            eq.preset = "custom".to_string();
        }
    } else {
        eq.preset = "custom".to_string();
    }
}

impl EqSettings {
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// 当前 preset 是 `custom:<id>` 时返回 id；其他情况返回 `None`。
    pub fn preset_custom_id(&self) -> Option<u32> {
        parse_custom_preset_id(&self.preset)
    }

    pub fn set_band(&mut self, index: usize, db: f32) {
        if let Some(slot) = self.bands.0.get_mut(index) {
            *slot = sanitize_gain(f64::from(db));
            self.preset = "custom".to_string();
        }
    }

    /// 选中内置预设：复制曲线并记录 preset id。
    ///
    /// 未知 id 不改任何状态并返回 `None`；选中时返回预设，调用方可用
    /// `label_key` 取文案 key。
    pub fn select_builtin(&mut self, id: &str) -> Option<&'static BuiltinPreset> {
        let preset = builtin_preset(id)?;
        self.bands = preset.bands;
        self.preset = preset.id.to_string();
        Some(preset)
    }

    pub fn select_custom(&mut self, id: u32) -> bool {
        let Some(preset) = self.custom_presets.iter().find(|preset| preset.id == id) else {
            return false;
        };
        self.bands = preset.bands;
        self.preset = format!("custom:{id}");
        true
    }

    pub fn save_custom(&mut self) -> Option<u32> {
        if self.custom_presets.len() >= MAX_CUSTOM_PRESETS {
            return None;
        }
        let id = self.allocate_custom_id()?;
        self.custom_presets.push(CustomPreset {
            id,
            name: None,
            bands: self.bands,
        });
        self.preset = format!("custom:{id}");
        Some(id)
    }

    pub fn delete_custom(&mut self, id: u32) {
        let Some(position) = self
            .custom_presets
            .iter()
            .position(|preset| preset.id == id)
        else {
            return;
        };
        self.custom_presets.remove(position);
        if parse_custom_preset_id(&self.preset) == Some(id) {
            let sanitized = self.bands.sanitized();
            if sanitized.is_all_zero() {
                self.bands = sanitized;
                self.preset = "flat".to_string();
            } else {
                self.preset = "custom".to_string();
            }
        }
    }

    pub fn reset_flat(&mut self) {
        self.bands = BandGains::default();
        self.preset = "flat".to_string();
    }

    fn next_custom_id_slot(&self) -> Option<u32> {
        let max_id = self
            .custom_presets
            .iter()
            .map(|preset| preset.id)
            .max()
            .unwrap_or(0);
        if self
            .custom_presets
            .iter()
            .any(|preset| preset.id == self.next_custom_id)
        {
            max_id.checked_add(1)
        } else {
            Some(self.next_custom_id)
        }
    }

    pub fn allocate_custom_id(&mut self) -> Option<u32> {
        let id = self.next_custom_id_slot()?;
        self.next_custom_id = id.saturating_add(1);
        Some(id)
    }

    /// 编号是否已经用尽（不消耗编号）。
    pub fn custom_ids_exhausted(&self) -> bool {
        self.next_custom_id_slot().is_none()
    }
}

/// 频段是否在当前采样率下生效：`f0 < 0.45·fs`。
pub fn is_band_active(f0_hz: f64, sample_rate: u32) -> bool {
    let fs = f64::from(sample_rate);
    fs > 0.0 && f0_hz < 0.45 * fs
}

fn band_coefficients(f0_hz: f64, gain_db: f64, sample_rate: u32) -> (f64, f64, f64) {
    let a = 10f64.powf(gain_db / 40.0);
    let g = (std::f64::consts::PI * f0_hz / f64::from(sample_rate)).tan();
    let k = 1.0 / (EQ_Q * a);
    (a, g, k)
}

fn peaking_magnitude_db_from_trig(a: f64, g: f64, k: f64, cos_w: f64, sin_w: f64) -> f64 {
    let re = 2.0 * g * g * (1.0 + cos_w) - 2.0 * (1.0 - cos_w);
    let im = 2.0 * g * k * sin_w;
    let a2 = a * a;
    let num = re * re + a2 * a2 * im * im;
    let den = re * re + im * im;
    10.0 * (num / den).log10()
}

/// 单段 peaking 的闭式幅度响应（dB），TPT SVF 等价式。
pub fn peaking_magnitude_db(f0_hz: f64, gain_db: f64, sample_rate: u32, freq_hz: f64) -> f64 {
    let fs = f64::from(sample_rate);
    if fs <= 0.0 || !is_band_active(f0_hz, sample_rate) || gain_db == 0.0 {
        return 0.0;
    }
    if freq_hz <= 0.0 || freq_hz >= fs / 2.0 {
        return 0.0;
    }
    let (a, g, k) = band_coefficients(f0_hz, gain_db, sample_rate);
    let w = 2.0 * std::f64::consts::PI * freq_hz / fs;
    peaking_magnitude_db_from_trig(a, g, k, w.cos(), w.sin())
}

fn peak_gain_from_bands(bands: &BandGains, sample_rate: u32) -> Option<f64> {
    let fs = f64::from(sample_rate);
    let max_freq = PREAMP_GRID_MAX_HZ.min(fs / 2.0);
    if max_freq <= PREAMP_GRID_MIN_HZ {
        return None;
    }
    // 每个活跃频段的系数只算一次；512 点网格里只做三角与 log10，
    // 避免控制块变化时在音频线程重复 5120 次 tan / pow。
    let mut coeffs = [(0.0f64, 0.0f64, 0.0f64); BAND_COUNT];
    let mut active = 0usize;
    for (f0, gain) in BAND_FREQUENCIES_HZ.iter().zip(bands.0.iter()) {
        if is_band_active(*f0, sample_rate) && *gain != 0.0 {
            coeffs[active] = band_coefficients(*f0, f64::from(*gain), sample_rate);
            active += 1;
        }
    }
    if active == 0 {
        return None;
    }
    let steps = (PREAMP_GRID_POINTS - 1) as f64;
    let mut peak = 0.0f64;
    for index in 0..PREAMP_GRID_POINTS {
        let t = index as f64 / steps;
        let freq = PREAMP_GRID_MIN_HZ * (max_freq / PREAMP_GRID_MIN_HZ).powf(t);
        if freq >= fs / 2.0 {
            continue;
        }
        let w = 2.0 * std::f64::consts::PI * freq / fs;
        let cos_w = w.cos();
        let sin_w = w.sin();
        let mut total = 0.0;
        for &(a, g, k) in &coeffs[..active] {
            total += peaking_magnitude_db_from_trig(a, g, k, cos_w, sin_w);
        }
        peak = peak.max(total);
    }
    Some(peak)
}

/// 活跃频段在 512 点对数网格上的最大合成增益 M（dB），下限 0。
pub fn peak_gain_db(bands: &BandGains, sample_rate: u32) -> f64 {
    peak_gain_from_bands(bands, sample_rate).unwrap_or(0.0)
}

/// 自动前级（dB）：`−(M + 1 dB)`，M 按 0.1 dB half-up 取整；平直 / 全旁路返回 0。
pub fn auto_preamp_db(bands: &BandGains, sample_rate: u32) -> f32 {
    let Some(peak) = peak_gain_from_bands(bands, sample_rate) else {
        return 0.0;
    };
    let rounded = (peak * 10.0 + 0.5).floor() / 10.0;
    (-(rounded + PREAMP_HEADROOM_DB)) as f32
}

/// 实际生效的自动前级：关闭（inactive）时返回 0。
pub fn applied_preamp_db(enabled: bool, bands: &BandGains, sample_rate: u32) -> f32 {
    if !enabled {
        return 0.0;
    }
    auto_preamp_db(bands, sample_rate)
}

/// 自动前级与 decoder 采样率回读快照（不进 `PlaybackSnapshot`）。
///
/// 两个字段分别来自 `preamp` 与 `readback` 两个原子，不保证同一代；只用于显示，
/// 不要当成一致快照做逻辑判断。`decoder_sample_rate` 是当前/最近一个 `EqSource`
/// 的 decoder 采样率；停止或播完后清零。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EqSnapshot {
    pub applied_preamp_db: f32,
    pub decoder_sample_rate: u32,
}

/// 限幅器 ceiling：−1 dBFS。
fn limiter_ceiling() -> f64 {
    10f64.powf(-1.0 / 20.0)
}

/// 软削波 D5 曲线：`|x| ≤ 0.98` 原样，超过按 `0.98 + 0.02·tanh(...)` 压缩。
fn soft_clip(x: f64) -> f64 {
    let abs = x.abs();
    if abs <= 0.98 {
        x
    } else {
        x.signum() * (0.98 + 0.02 * ((abs - 0.98) / 0.02).tanh())
    }
}

fn encode_gain(gain: f32) -> u8 {
    if !gain.is_finite() {
        return 24;
    }
    let steps = (f64::from(gain) / f64::from(GAIN_STEP_DB))
        .clamp(-24.0, 24.0)
        .round() as i64
        + 24;
    steps as u8
}

fn decode_gain(steps: u64) -> f64 {
    (steps as f64 - 24.0) * f64::from(GAIN_STEP_DB)
}

fn next_readback_generation(packed: u64) -> u64 {
    let next = ((packed >> 32) + 1) & 0xffff_ffff;
    if next == 0 {
        1
    } else {
        next
    }
}

fn pack_control(enabled: bool, gains: &[f32; BAND_COUNT]) -> u64 {
    let mut packed = 0u64;
    for (index, gain) in gains.iter().enumerate() {
        packed |= u64::from(encode_gain(*gain)) << (index * 6);
    }
    if enabled {
        packed |= 1 << 60;
    }
    packed
}

/// 实时 EQ 参数块：控制原子 + 回读原子 + 自动前级原子。
///
/// 控制原子一次 `store(Release)` / `load(Acquire)` 打包 10 段 6 bit 增益（0.5 dB 步进）
/// 与 1 bit `enabled`；回读原子高 32 位是 generation、低 32 位是 `decoder_sample_rate`，
/// 自动前级单独放在 `preamp` 原子。音频线程每次创建新 `EqSource` 递增 generation；
/// 发布回读和停止清零都用 compare_exchange 更新回读原子，旧 source 不会在清零后把旧采样率
/// 写回来。回读只用于显示，不参与音频链路，因此音频回调里不做自旋等锁。
pub struct EqControl {
    control: AtomicU64,
    readback: AtomicU64,
    preamp: AtomicU32,
}

impl Default for EqControl {
    fn default() -> Self {
        Self::new()
    }
}

impl EqControl {
    pub fn new() -> Self {
        Self {
            control: AtomicU64::new(pack_control(false, &[0.0; BAND_COUNT])),
            readback: AtomicU64::new(0),
            preamp: AtomicU32::new(0),
        }
    }

    /// 只取 `enabled` 与 `bands`；`preset` / 自定义预设不参与 DSP。
    pub fn set_eq(&self, eq: &EqSettings) {
        self.set_params(eq.enabled, &eq.bands);
    }

    fn set_params(&self, enabled: bool, bands: &BandGains) {
        self.control
            .store(pack_control(enabled, &bands.0), Ordering::Release);
    }

    pub fn snapshot(&self) -> EqSnapshot {
        let packed = self.readback.load(Ordering::Acquire);
        EqSnapshot {
            applied_preamp_db: f32::from_bits(self.preamp.load(Ordering::Acquire)),
            decoder_sample_rate: packed as u32,
        }
    }

    fn load_packed(&self) -> u64 {
        self.control.load(Ordering::Acquire)
    }

    fn decode_params(packed: u64) -> (bool, [f64; BAND_COUNT]) {
        let enabled = (packed >> 60) & 1 == 1;
        let mut gains = [0.0f64; BAND_COUNT];
        for (index, gain) in gains.iter_mut().enumerate() {
            let steps = (packed >> (index * 6)) & 0x3f;
            *gain = decode_gain(steps);
        }
        (enabled, gains)
    }

    /// 读回控制块里的 `enabled` 与 10 段增益；测试专用，不参与音频链路。
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn control_params(&self) -> (bool, [f32; BAND_COUNT]) {
        let (enabled, gains) = Self::decode_params(self.load_packed());
        let mut out = [0.0f32; BAND_COUNT];
        for (slot, gain) in out.iter_mut().zip(gains.iter()) {
            *slot = *gain as f32;
        }
        (enabled, out)
    }

    fn next_generation(&self) -> u64 {
        loop {
            let current = self.readback.load(Ordering::Acquire);
            let generation = next_readback_generation(current);
            let next = generation << 32;
            if self
                .readback
                .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return generation;
            }
        }
    }

    fn publish_readback(&self, generation: u64, preamp_db: f32, sample_rate: u32) {
        let packed = (generation << 32) | u64::from(sample_rate);
        loop {
            let current = self.readback.load(Ordering::Acquire);
            if (current >> 32) != generation {
                return;
            }
            if self
                .readback
                .compare_exchange(current, packed, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.preamp.store(preamp_db.to_bits(), Ordering::Release);
                return;
            }
        }
    }

    /// 停止或播完后清掉 decoder 采样率，保留由参数推导的自动前级。
    pub(crate) fn clear_decoder_rate(&self) {
        let _ = self.next_generation();
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct BandCoeffs {
    a1: f64,
    a2: f64,
    a3: f64,
    k_scale: f64,
    active: bool,
}

impl BandCoeffs {
    fn for_band(f0_hz: f64, gain_db: f64, sample_rate: u32) -> Self {
        let (a, g, k) = band_coefficients(f0_hz, gain_db, sample_rate);
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;
        Self {
            a1,
            a2,
            a3,
            k_scale: k * (a * a - 1.0),
            active: true,
        }
    }
}

fn process_band(coeff: &BandCoeffs, state: &mut [f64; 2], x: f64) -> f64 {
    let ic1 = state[0];
    let ic2 = state[1];
    let v3 = x - ic2;
    let v1 = coeff.a1 * ic1 + coeff.a2 * v3;
    let v2 = ic2 + coeff.a2 * ic1 + coeff.a3 * v3;
    state[0] = 2.0 * v1 - ic1;
    state[1] = 2.0 * v2 - ic2;
    x + coeff.k_scale * v1
}

#[derive(Debug, Clone, Copy)]
struct Ramp {
    current: f64,
    target: f64,
    step: f64,
    remaining: usize,
}

impl Ramp {
    fn new(value: f64) -> Self {
        Self {
            current: value,
            target: value,
            step: 0.0,
            remaining: 0,
        }
    }

    fn snap(&mut self, value: f64) {
        self.current = value;
        self.target = value;
        self.step = 0.0;
        self.remaining = 0;
    }

    fn set_target(&mut self, target: f64, frames: usize) {
        if (target - self.target).abs() < 1e-12 {
            return;
        }
        self.target = target;
        if frames == 0 {
            self.current = target;
            self.step = 0.0;
            self.remaining = 0;
        } else {
            self.step = (target - self.current) / frames as f64;
            self.remaining = frames;
        }
    }

    fn advance(&mut self, frames: usize) {
        if self.remaining == 0 {
            return;
        }
        let steps = frames.min(self.remaining);
        self.current += self.step * steps as f64;
        self.remaining -= steps;
        if self.remaining == 0 {
            self.current = self.target;
        }
    }
}

struct Limiter {
    gain: f64,
    hold_remaining: usize,
    hold_samples: usize,
    release_coeff: f64,
    ceiling: f64,
}

impl Limiter {
    fn new(sample_rate: u32) -> Self {
        let fs = f64::from(sample_rate.max(1));
        Self {
            gain: 1.0,
            hold_remaining: 0,
            hold_samples: (0.015 * fs).round().max(0.0) as usize,
            release_coeff: (-1.0 / (0.100 * fs)).exp(),
            ceiling: limiter_ceiling(),
        }
    }

    fn reset(&mut self) {
        self.gain = 1.0;
        self.hold_remaining = 0;
    }

    fn process(&mut self, samples: &mut [f64]) {
        let mut peak = 0.0f64;
        for sample in samples.iter() {
            peak = peak.max(sample.abs());
        }
        if peak > self.ceiling {
            let required = self.ceiling / peak;
            if required < self.gain {
                self.gain = required;
            }
            // 只要输入仍高于 ceiling，就刷新 hold；否则持续过载时增益会在
            // hold 结束后开始释放，下一帧又被压回去，形成不必要的抖动。
            self.hold_remaining = self.hold_samples;
        } else if self.hold_remaining > 0 {
            self.hold_remaining -= 1;
        } else if self.gain < 1.0 {
            self.gain = 1.0 - (1.0 - self.gain) * self.release_coeff;
            if 1.0 - self.gain < 1e-25 {
                self.gain = 1.0;
            }
        }
        for sample in samples.iter_mut() {
            *sample *= self.gain;
        }
    }
}

fn effective_gains(gains: &[f64; BAND_COUNT], sample_rate: u32) -> [f64; BAND_COUNT] {
    std::array::from_fn(|index| {
        if is_band_active(BAND_FREQUENCIES_HZ[index], sample_rate) {
            gains[index]
        } else {
            0.0
        }
    })
}

fn db_to_linear_f64(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// 包在解码器后的 EQ 级：10 段 peaking 串联 + 自动前级 + 联动限幅 + 干湿混合后软削波。
///
/// `next()` 在音频回调里运行：正常路径零锁、零分配、零日志、零 panic。
pub struct EqSource<S> {
    inner: S,
    control: Arc<EqControl>,
    generation: u64,
    channels: usize,
    sample_rate: u32,
    frame_channels: usize,
    frame_sample_rate: u32,
    frame_span_len: Option<usize>,
    frame: Vec<f32>,
    work: Vec<f64>,
    frame_pos: usize,
    frame_len: usize,
    eof: bool,
    filters: Vec<f64>,
    coeffs: [BandCoeffs; BAND_COUNT],
    coeff_gains: [f64; BAND_COUNT],
    gain_ramps: [Ramp; BAND_COUNT],
    current_gains: [f64; BAND_COUNT],
    preamp: Ramp,
    wet: f64,
    wet_target: f64,
    wet_step: f64,
    limiter: Limiter,
    fade_samples: usize,
    ramp_samples: usize,
    preamp_fast_samples: usize,
    preamp_slow_samples: usize,
    block_frames: usize,
    frames_until_update: usize,
    inactive_countdown: usize,
    active: bool,
    target_active: bool,
    target_preamp_db: f32,
    last_published_preamp: f32,
    last_published_rate: u32,
    last_control: u64,
}

struct TargetState {
    gains: [f64; BAND_COUNT],
    active: bool,
    preamp_db: f32,
}

impl<S> EqSource<S>
where
    S: Source<Item = f32>,
{
    pub fn new(inner: S, control: Arc<EqControl>) -> Self {
        let generation = control.next_generation();
        let channels = inner.channels().get() as usize;
        let sample_rate = inner.sample_rate().get();
        let mut source = Self {
            inner,
            control,
            generation,
            channels: channels.max(1),
            sample_rate: sample_rate.max(1),
            frame_channels: channels.max(1),
            frame_sample_rate: sample_rate.max(1),
            frame_span_len: None,
            frame: Vec::new(),
            work: Vec::new(),
            frame_pos: 0,
            frame_len: 0,
            eof: false,
            filters: Vec::new(),
            coeffs: [BandCoeffs::default(); BAND_COUNT],
            coeff_gains: [f64::NAN; BAND_COUNT],
            gain_ramps: [Ramp::new(0.0); BAND_COUNT],
            current_gains: [0.0; BAND_COUNT],
            preamp: Ramp::new(1.0),
            wet: 0.0,
            wet_target: 0.0,
            wet_step: 0.0,
            limiter: Limiter::new(sample_rate.max(1)),
            fade_samples: 1,
            ramp_samples: 1,
            preamp_fast_samples: 1,
            preamp_slow_samples: 1,
            block_frames: 64,
            frames_until_update: 0,
            inactive_countdown: 0,
            active: false,
            target_active: false,
            target_preamp_db: 0.0,
            last_published_preamp: f32::NAN,
            last_published_rate: 0,
            last_control: u64::MAX,
        };
        source.configure_span(channels, sample_rate);
        source
    }

    fn clear_state(&mut self) {
        self.frame_pos = 0;
        self.frame_len = 0;
        self.frame_span_len = None;
        self.eof = false;
        self.clear_dsp_state();
    }

    /// 清帧缓冲、滤波器、限幅器、平滑与交叉淡化状态，并吸附到当前目标。
    fn reset_state(&mut self) {
        self.clear_state();
        self.snap_to_target();
    }

    fn configure_span(&mut self, channels: usize, sample_rate: u32) {
        let channels = channels.max(1);
        let sample_rate = sample_rate.max(1);
        self.channels = channels;
        self.sample_rate = sample_rate;
        self.frame_channels = channels;
        self.frame_sample_rate = sample_rate;
        self.frame_span_len = None;
        self.frame.resize(channels, 0.0);
        self.work.resize(channels, 0.0);
        self.filters.clear();
        self.filters.resize(channels * BAND_COUNT * 2, 0.0);
        let fs = f64::from(sample_rate);
        self.fade_samples = (0.010 * fs).round().max(1.0) as usize;
        self.ramp_samples = (0.030 * fs).round().max(1.0) as usize;
        self.preamp_fast_samples = (0.0015 * fs).round().max(1.0) as usize;
        self.preamp_slow_samples = (0.030 * fs).round().max(1.0) as usize;
        self.limiter = Limiter::new(sample_rate);
        self.block_frames = 64;
        self.frame_pos = 0;
        self.frame_len = 0;
        self.eof = false;
        self.clear_dsp_state();
        self.snap_to_target();
    }

    fn clear_dsp_state(&mut self) {
        self.filters.fill(0.0);
        for coeff in &mut self.coeffs {
            *coeff = BandCoeffs::default();
        }
        self.coeff_gains.fill(f64::NAN);
        for (index, ramp) in self.gain_ramps.iter_mut().enumerate() {
            ramp.snap(0.0);
            self.current_gains[index] = 0.0;
        }
        self.preamp.snap(1.0);
        self.wet = 0.0;
        self.wet_target = 0.0;
        self.wet_step = 0.0;
        self.limiter.reset();
        self.active = false;
        self.target_active = false;
        self.target_preamp_db = 0.0;
        self.frames_until_update = 0;
        self.inactive_countdown = 0;
    }

    fn target_state(&self, packed: u64) -> TargetState {
        let (enabled, gains) = EqControl::decode_params(packed);
        let bands = BandGains(gains.map(|gain| gain as f32));
        let target_gains = effective_gains(&gains, self.sample_rate);
        let active = enabled && target_gains.iter().any(|gain| *gain != 0.0);
        let preamp_db = applied_preamp_db(enabled, &bands, self.sample_rate);
        TargetState {
            gains: target_gains,
            active,
            preamp_db,
        }
    }

    fn snap_gains_and_preamp(&mut self, gains: &[f64; BAND_COUNT], preamp_db: f32) {
        for (index, ramp) in self.gain_ramps.iter_mut().enumerate() {
            ramp.snap(gains[index]);
            self.current_gains[index] = gains[index];
            self.coeff_gains[index] = f64::NAN;
        }
        self.preamp.snap(db_to_linear_f64(f64::from(preamp_db)));
    }

    fn snap_to_target(&mut self) {
        let packed = self.control.load_packed();
        self.last_control = packed;
        let target = self.target_state(packed);
        self.target_active = target.active;
        self.active = target.active;
        self.target_preamp_db = target.preamp_db;
        self.snap_gains_and_preamp(&target.gains, target.preamp_db);
        self.wet = if target.active { 1.0 } else { 0.0 };
        self.wet_target = self.wet;
        self.wet_step = 0.0;
        self.recompute_coeffs();
        self.publish_readback(true);
    }

    fn publish_readback(&mut self, force: bool) {
        let applied = self.target_preamp_db;
        let rate = self.sample_rate;
        if force
            || (applied - self.last_published_preamp).abs() > 1e-6
            || rate != self.last_published_rate
        {
            self.control
                .publish_readback(self.generation, applied, rate);
            self.last_published_preamp = applied;
            self.last_published_rate = rate;
        }
    }

    #[allow(clippy::needless_range_loop)]
    fn recompute_coeffs(&mut self) {
        for index in 0..BAND_COUNT {
            let gain = self.current_gains[index];
            let f0 = BAND_FREQUENCIES_HZ[index];
            let active = is_band_active(f0, self.sample_rate) && gain != 0.0;
            if !active {
                if self.coeffs[index].active {
                    for channel in 0..self.channels {
                        let offset = (channel * BAND_COUNT + index) * 2;
                        self.filters[offset] = 0.0;
                        self.filters[offset + 1] = 0.0;
                    }
                }
                self.coeffs[index] = BandCoeffs::default();
                self.coeff_gains[index] = 0.0;
                continue;
            }
            if self.coeffs[index].active && self.coeff_gains[index] == gain {
                continue;
            }
            self.coeffs[index] = BandCoeffs::for_band(f0, gain, self.sample_rate);
            self.coeff_gains[index] = gain;
        }
    }

    fn update_control(&mut self) {
        let packed = self.control.load_packed();
        if packed != self.last_control {
            self.last_control = packed;
            let target = self.target_state(packed);
            if target.active {
                if !self.active {
                    self.clear_dsp_state();
                    self.target_active = true;
                    self.active = true;
                    self.target_preamp_db = target.preamp_db;
                    self.snap_gains_and_preamp(&target.gains, target.preamp_db);
                    self.recompute_coeffs();
                    self.wet = 0.0;
                    self.wet_target = 1.0;
                    self.wet_step = 1.0 / self.fade_samples.max(1) as f64;
                    self.publish_readback(true);
                    return;
                }
                self.target_active = true;
                self.target_preamp_db = target.preamp_db;
                for (index, ramp) in self.gain_ramps.iter_mut().enumerate() {
                    ramp.set_target(target.gains[index], self.ramp_samples);
                }
                let target_linear = db_to_linear_f64(f64::from(target.preamp_db));
                let preamp_frames = if target_linear < self.preamp.current {
                    self.preamp_fast_samples
                } else {
                    self.preamp_slow_samples
                };
                self.preamp.set_target(target_linear, preamp_frames);
                self.wet_target = 1.0;
                if self.wet < 1.0 {
                    self.wet_step = 1.0 / self.fade_samples.max(1) as f64;
                }
                self.publish_readback(false);
            } else {
                self.target_preamp_db = 0.0;
                if self.active {
                    self.target_active = false;
                    self.wet_target = 0.0;
                    self.wet_step = 1.0 / self.fade_samples.max(1) as f64;
                } else {
                    self.target_active = false;
                }
                self.publish_readback(false);
            }
        }
        if self.active {
            let block_frames = self.block_frames;
            let mut changed = false;
            for (index, ramp) in self.gain_ramps.iter_mut().enumerate() {
                let before = ramp.current;
                ramp.advance(block_frames);
                if ramp.current != before {
                    changed = true;
                }
                self.current_gains[index] = ramp.current;
            }
            if changed {
                self.recompute_coeffs();
            }
        }
    }

    #[allow(clippy::needless_range_loop)]
    fn process_frame(&mut self, count: usize) {
        let mut reset_needed = false;
        for sample in &mut self.frame[..count] {
            if !sample.is_finite() {
                *sample = 0.0;
                reset_needed = true;
            }
        }
        if reset_needed {
            self.clear_dsp_state();
            self.snap_to_target();
        }
        if !self.active {
            return;
        }
        self.preamp.advance(1);
        let preamp_gain = self.preamp.current;
        if self.wet < self.wet_target {
            self.wet = (self.wet + self.wet_step).min(self.wet_target);
        } else if self.wet > self.wet_target {
            self.wet = (self.wet - self.wet_step).max(self.wet_target);
        }
        let count = count.min(self.channels);
        for channel in 0..count {
            let mut x = f64::from(self.frame[channel]) * preamp_gain;
            for index in 0..BAND_COUNT {
                let coeff = &self.coeffs[index];
                if !coeff.active {
                    continue;
                }
                let offset = (channel * BAND_COUNT + index) * 2;
                let mut state = [self.filters[offset], self.filters[offset + 1]];
                x = process_band(coeff, &mut state, x);
                self.filters[offset] = state[0];
                self.filters[offset + 1] = state[1];
            }
            self.work[channel] = x;
        }
        self.limiter.process(&mut self.work[..count]);
        let wet = self.wet;
        let mut output_non_finite = false;
        for channel in 0..count {
            let dry = f64::from(self.frame[channel]);
            let processed = self.work[channel];
            let out = if wet <= 0.0 {
                // wet=0 直接走干声：处理支路算出 NaN/Inf 时，0.0 * NaN 会把干声一块毁掉。
                dry
            } else {
                let mixed = dry * (1.0 - wet) + processed * wet;
                // 削波量随 wet 缩放，淡出末端不会从削波值跳回干声。
                let clipped = soft_clip(mixed);
                mixed + wet * (clipped - mixed)
            };
            let out = if out.is_finite() {
                if out.abs() < 1e-25 {
                    0.0
                } else {
                    out
                }
            } else {
                output_non_finite = true;
                0.0
            };
            self.frame[channel] = out as f32;
        }
        if output_non_finite {
            self.clear_dsp_state();
            self.snap_to_target();
            return;
        }
        if !self.target_active && self.wet <= 0.0 {
            self.clear_dsp_state();
            self.snap_to_target();
        }
    }

    fn flush_denormals(&mut self) {
        for value in &mut self.filters {
            if value.abs() < 1e-25 {
                *value = 0.0;
            }
        }
        if 1.0 - self.limiter.gain < 1e-25 {
            self.limiter.gain = 1.0;
        }
    }
}

impl<S> Iterator for EqSource<S>
where
    S: Source<Item = f32>,
{
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.frame_pos < self.frame_len {
            let sample = self.frame[self.frame_pos];
            self.frame_pos += 1;
            return Some(sample);
        }
        if self.eof {
            return None;
        }
        let inner_channels = self.inner.channels().get() as usize;
        let inner_rate = self.inner.sample_rate().get();
        if inner_channels != self.channels || inner_rate != self.sample_rate {
            self.configure_span(inner_channels, inner_rate);
        }
        if !self.active {
            if self.inactive_countdown == 0 {
                self.update_control();
                self.inactive_countdown = self.block_frames * self.channels;
                if self.active {
                    self.frames_until_update = self.block_frames;
                }
            }
            if !self.active {
                self.inactive_countdown = self.inactive_countdown.saturating_sub(1);
                let sample = self.inner.next();
                if sample.is_none() {
                    self.eof = true;
                }
                return sample;
            }
        }
        if self.frames_until_update == 0 {
            self.update_control();
            self.frames_until_update = self.block_frames;
        }
        self.frame_channels = self.channels;
        self.frame_sample_rate = self.sample_rate;
        self.frame_span_len = self.inner.current_span_len();
        let channels = self.channels;
        let mut count = 0usize;
        while count < channels {
            match self.inner.next() {
                Some(sample) => {
                    self.frame[count] = sample;
                    count += 1;
                }
                None => break,
            }
        }
        if count == 0 {
            self.eof = true;
            return None;
        }
        if count < channels {
            self.eof = true;
        }
        self.process_frame(count);
        self.frames_until_update = self.frames_until_update.saturating_sub(1);
        if self.frames_until_update == 0 {
            self.flush_denormals();
        }
        self.frame_pos = 1;
        self.frame_len = count;
        Some(self.frame[0])
    }
}

impl<S> Source for EqSource<S>
where
    S: Source<Item = f32>,
{
    fn current_span_len(&self) -> Option<usize> {
        let pending = self.frame_len.saturating_sub(self.frame_pos);
        if pending > 0 {
            let inner_len = self.inner.current_span_len();
            if inner_len == Some(0) {
                return Some(pending);
            }
            if let Some(frame_len) = self
                .frame_span_len
                .filter(|len| *len > 0 && inner_len != Some(*len))
            {
                return Some(frame_len);
            }
            return inner_len.or(Some(pending));
        }
        if self.eof {
            return Some(0);
        }
        self.inner.current_span_len()
    }

    fn channels(&self) -> ChannelCount {
        if self.frame_len > self.frame_pos {
            ChannelCount::new(self.frame_channels as u16).unwrap_or_else(|| self.inner.channels())
        } else {
            self.inner.channels()
        }
    }

    fn sample_rate(&self) -> SampleRate {
        if self.frame_len > self.frame_pos {
            SampleRate::new(self.frame_sample_rate).unwrap_or_else(|| self.inner.sample_rate())
        } else {
            self.inner.sample_rate()
        }
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        match self.inner.try_seek(pos) {
            Ok(()) => {
                let inner_channels = self.inner.channels().get() as usize;
                let inner_rate = self.inner.sample_rate().get();
                if inner_channels != self.channels || inner_rate != self.sample_rate {
                    self.configure_span(inner_channels, inner_rate);
                } else {
                    self.reset_state();
                }
                Ok(())
            }
            Err(err) if err.source_intact() => Err(err),
            Err(err) => {
                self.reset_state();
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{rms, SpanSource};

    fn approx(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-6,
            "expected {expected}, got {actual}"
        );
    }

    fn approx64(actual: f64, expected: f64, tolerance: f64) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "expected {expected} ± {tolerance}, got {actual}"
        );
    }

    fn eq_with(preset: &str, bands: [f32; BAND_COUNT]) -> EqSettings {
        EqSettings {
            preset: preset.to_string(),
            bands: BandGains(bands),
            ..EqSettings::default()
        }
    }

    fn rbj_peaking_db(f0: f64, gain_db: f64, fs: f64, freq: f64) -> f64 {
        let a = 10f64.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * f0 / fs;
        let alpha = w0.sin() / (2.0 * EQ_Q);
        let cos_w0 = w0.cos();
        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;
        let w = 2.0 * std::f64::consts::PI * freq / fs;
        let (sin_w, cos_w) = w.sin_cos();
        let (sin_2w, cos_2w) = (2.0 * w).sin_cos();
        let num_re = b0 + b1 * cos_w + b2 * cos_2w;
        let num_im = -(b1 * sin_w + b2 * sin_2w);
        let den_re = a0 + a1 * cos_w + a2 * cos_2w;
        let den_im = -(a1 * sin_w + a2 * sin_2w);
        let num = num_re * num_re + num_im * num_im;
        let den = den_re * den_re + den_im * den_im;
        10.0 * (num / den).log10()
    }

    #[test]
    fn default_eq_settings_is_off_and_flat() {
        let eq = EqSettings::default();
        assert!(!eq.enabled);
        assert_eq!(eq.preset, "flat");
        assert_eq!(eq.bands, BandGains::default());
        assert!(eq.bands.is_all_zero());
        assert!(eq.custom_presets.is_empty());
        assert_eq!(eq.next_custom_id, 1);

        let json = serde_json::to_string(&eq).unwrap();
        assert!(json.contains(r#""enabled":false"#));
        assert!(json.contains(r#""preset":"flat""#));
        assert!(json.contains(r#""next_custom_id":1"#));
        assert!(!json.contains("preamp_db"));
        assert!(!json.contains("auto_headroom"));
        assert!(!json.contains("version"));
        let roundtrip: EqSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, eq);

        let mut changed = eq.clone();
        changed.enabled = true;
        assert_ne!(changed, eq);
    }

    #[test]
    fn eq_settings_only_accepts_json_object() {
        for bad in ["null", "[]", "\"flat\"", "1", "true"] {
            assert!(
                serde_json::from_str::<EqSettings>(bad).is_err(),
                "非对象应被拒绝：{bad}"
            );
        }
        let empty: EqSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, EqSettings::default());
        let unknown: EqSettings = serde_json::from_str(r#"{"unknown":true}"#).unwrap();
        assert_eq!(unknown, EqSettings::default());
    }

    #[test]
    fn band_gains_deserialization_is_total() {
        for bad in ["null", "\"x\"", "{}", "1", "true"] {
            let bands: BandGains = serde_json::from_str(bad).unwrap();
            assert_eq!(bands, BandGains::default(), "非数组应归零：{bad}");
        }

        let mixed: BandGains =
            serde_json::from_str(r#"[1, "x", null, true, {}, [], 2.5]"#).unwrap();
        assert_eq!(
            mixed,
            BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.5, 0.0, 0.0, 0.0])
        );

        let empty: BandGains = serde_json::from_str("[]").unwrap();
        assert_eq!(empty, BandGains::default());

        let short: BandGains = serde_json::from_str("[1, 2, 3, 4, 5]").unwrap();
        assert_eq!(
            short,
            BandGains([1.0, 2.0, 3.0, 4.0, 5.0, 0.0, 0.0, 0.0, 0.0, 0.0])
        );

        let exact: BandGains = serde_json::from_str("[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]").unwrap();
        assert_eq!(
            exact,
            BandGains([1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0])
        );

        let long: BandGains = serde_json::from_str("[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]").unwrap();
        assert_eq!(
            long,
            BandGains([1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0])
        );

        let clamped: BandGains =
            serde_json::from_str("[12.3, -12.3, 1e39, -1e39, 1e308, -1e308]").unwrap();
        assert_eq!(
            clamped,
            BandGains([12.0, -12.0, 12.0, -12.0, 12.0, -12.0, 0.0, 0.0, 0.0, 0.0])
        );

        let quantized: BandGains = serde_json::from_str(
            "[0.25, -0.25, 0.75, -0.75, 11.74, 11.9, -11.74, -11.9, 0.0, -0.0]",
        )
        .unwrap();
        assert_eq!(
            quantized,
            BandGains([0.5, -0.5, 1.0, -1.0, 11.5, 12.0, -11.5, -12.0, 0.0, 0.0])
        );
        assert!(quantized[9].is_sign_positive(), "-0.0 应归一成 +0.0");

        let serialized = serde_json::to_value(quantized).unwrap();
        let array = serialized.as_array().expect("序列化为数组");
        assert_eq!(array.len(), BAND_COUNT);
    }

    #[test]
    fn eq_settings_deserialization_is_lenient_per_field() {
        let eq: EqSettings = serde_json::from_str(
            r#"{
                "enabled": "yes",
                "preset": 123,
                "bands": "oops",
                "custom_presets": [
                    {"id": 7, "name": "Good", "bands": [1, 2]},
                    {"id": "bad", "name": "skip"},
                    {"id": 8, "name": 42, "bands": "oops"},
                    "not-an-object"
                ],
                "next_custom_id": -1,
                "unknown": true
            }"#,
        )
        .unwrap();
        assert!(!eq.enabled);
        assert_eq!(eq.preset, "custom");
        assert_eq!(eq.bands, BandGains::default());
        assert_eq!(eq.custom_presets.len(), 2);
        assert_eq!(eq.custom_presets[0].id, 7);
        assert_eq!(eq.custom_presets[0].name.as_deref(), Some("Good"));
        assert_eq!(
            eq.custom_presets[0].bands,
            BandGains([1.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])
        );
        assert_eq!(eq.custom_presets[1].id, 8);
        assert_eq!(eq.custom_presets[1].name, None);
        assert_eq!(eq.custom_presets[1].bands, BandGains::default());
        assert_eq!(eq.next_custom_id, 1);

        let missing_preset_flat: EqSettings =
            serde_json::from_str(r#"{"bands":[0,0,0,0,0,0,0,0,0,0]}"#).unwrap();
        assert_eq!(missing_preset_flat.preset, "flat");
        let missing_preset_custom: EqSettings =
            serde_json::from_str(r#"{"bands":[1,0,0,0,0,0,0,0,0,0]}"#).unwrap();
        assert_eq!(missing_preset_custom.preset, "custom");

        let non_array_presets: EqSettings =
            serde_json::from_str(r#"{"custom_presets":{}}"#).unwrap();
        assert!(non_array_presets.custom_presets.is_empty());

        let valid_id: EqSettings =
            serde_json::from_str(r#"{"next_custom_id":4294967295}"#).unwrap();
        assert_eq!(valid_id.next_custom_id, u32::MAX);
        let too_big: EqSettings = serde_json::from_str(r#"{"next_custom_id":4294967296}"#).unwrap();
        assert_eq!(too_big.next_custom_id, 1);
        let zero_id: EqSettings = serde_json::from_str(r#"{"next_custom_id":0}"#).unwrap();
        assert_eq!(zero_id.next_custom_id, 0);
    }

    #[test]
    fn builtin_presets_are_frozen() {
        assert_eq!(BUILTIN_PRESETS.len(), 9);
        let expected: [(&str, &str, [f32; BAND_COUNT]); 9] = [
            (
                "flat",
                "平直",
                [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ),
            (
                "pop",
                "流行",
                [1.0, 0.5, 0.0, -1.0, -1.5, -1.0, 0.0, 1.0, 1.5, 1.5],
            ),
            (
                "rock",
                "摇滚",
                [2.5, 2.0, 1.0, -0.5, -2.5, -3.0, -1.5, 0.5, 1.5, 2.0],
            ),
            (
                "classical",
                "古典",
                [2.0, 1.5, 1.0, 0.0, -2.0, -2.0, -1.0, 0.0, 1.0, 1.5],
            ),
            (
                "bass_boost",
                "低音增强",
                [4.5, 4.0, 2.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            ),
            (
                "vocal_boost",
                "人声增强",
                [-2.0, -1.5, -0.5, 1.0, 2.5, 3.0, 2.5, 1.5, 0.0, -0.5],
            ),
            (
                "jazz",
                "爵士",
                [2.0, 1.5, 1.0, 1.0, -1.0, -1.0, 0.0, 0.5, 1.5, 2.0],
            ),
            (
                "electronic",
                "电子",
                [3.0, 2.5, 1.0, 0.0, -1.5, 0.5, 1.0, 1.5, 2.5, 3.0],
            ),
            (
                "treble_boost",
                "高音增强",
                [0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 2.0, 3.5, 4.5, 5.5],
            ),
        ];
        for (preset, (id, label_key, bands)) in BUILTIN_PRESETS.iter().zip(expected.iter()) {
            assert_eq!(preset.id, *id);
            assert_eq!(preset.label_key, *label_key);
            assert_eq!(preset.bands, BandGains(*bands));
            let found = builtin_preset(preset.id).expect("内置预设应能查到");
            assert_eq!(found.id, preset.id);
            assert_eq!(found.label_key, preset.label_key);
            assert_eq!(found.bands, preset.bands);
        }
        assert_eq!(builtin_preset("unknown"), None);

        assert_eq!(
            BAND_FREQUENCIES_HZ,
            [31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0]
        );
        assert_eq!(
            BAND_LABELS,
            ["32", "64", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"]
        );
        assert_eq!(BAND_LABELS[0], "32");
        assert_eq!(BAND_FREQUENCIES_HZ[0], 31.5);
        assert_eq!(BAND_LABELS[1], "64");
        assert_eq!(BAND_FREQUENCIES_HZ[1], 63.0);
    }

    #[test]
    fn normalize_eq_preset_forms_and_consistency() {
        let rock = builtin_preset("rock").unwrap().bands;
        let mut eq = eq_with(" ROCK ", [0.0; BAND_COUNT]);
        normalize_eq(&mut eq);
        assert_eq!(eq.preset, "rock");
        assert_eq!(eq.bands, rock);

        for preset in BUILTIN_PRESETS {
            let mut eq = eq_with(&preset.id.to_ascii_uppercase(), [1.0; BAND_COUNT]);
            normalize_eq(&mut eq);
            assert_eq!(eq.preset, preset.id);
            assert_eq!(eq.bands, preset.bands);
        }

        let custom_bands = BandGains([1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let mut eq = EqSettings {
            preset: "custom:03".into(),
            bands: BandGains::default(),
            custom_presets: vec![CustomPreset {
                id: 3,
                name: None,
                bands: custom_bands,
            }],
            ..EqSettings::default()
        };
        normalize_eq(&mut eq);
        assert_eq!(eq.preset, "custom:3");
        assert_eq!(eq.bands, custom_bands);

        for invalid in [
            "custom:+3",
            "custom: 3",
            "custom:",
            "custom:abc",
            "custom:-1",
            "custom:4294967296",
            "custom:99",
            "unknown",
            "",
        ] {
            let mut eq = eq_with(invalid, [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
            normalize_eq(&mut eq);
            assert_eq!(
                eq.preset, "custom",
                "非法/未知 preset 应回 custom：{invalid}"
            );
            assert_eq!(
                eq.bands,
                BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])
            );
        }

        let mut custom_zero = eq_with("custom", [0.0; BAND_COUNT]);
        normalize_eq(&mut custom_zero);
        assert_eq!(custom_zero.preset, "custom");
        assert!(custom_zero.bands.is_all_zero());

        let mut flat_zero = eq_with("flat", [0.0; BAND_COUNT]);
        normalize_eq(&mut flat_zero);
        assert_eq!(flat_zero.preset, "flat");

        let mut flat_nonzero = eq_with("flat", [1.0; BAND_COUNT]);
        normalize_eq(&mut flat_nonzero);
        assert_eq!(flat_nonzero.preset, "flat");
        assert!(flat_nonzero.bands.is_all_zero());

        let mut enabled = eq_with("rock", [0.0; BAND_COUNT]);
        enabled.enabled = true;
        normalize_eq(&mut enabled);
        assert!(enabled.enabled, "enabled 不变");
    }

    #[test]
    fn normalize_eq_custom_presets_dedupe_truncate_and_ids() {
        let presets: Vec<CustomPreset> = (1..=25)
            .map(|id| CustomPreset {
                id,
                name: Some(format!("Preset {id}")),
                bands: BandGains([id as f32 * 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            })
            .collect();
        let mut eq = EqSettings {
            preset: "custom".into(),
            custom_presets: presets,
            next_custom_id: 1,
            ..EqSettings::default()
        };
        normalize_eq(&mut eq);
        assert_eq!(eq.custom_presets.len(), MAX_CUSTOM_PRESETS);
        assert_eq!(eq.custom_presets[0].id, 1);
        assert_eq!(eq.custom_presets[19].id, 20);
        assert_eq!(
            eq.next_custom_id, 26,
            "截断掉的 id 25 也要计入 next_custom_id"
        );

        let mut eq = EqSettings {
            custom_presets: vec![
                CustomPreset {
                    id: 1,
                    name: Some("First".into()),
                    bands: BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                },
                CustomPreset {
                    id: 1,
                    name: Some("Duplicate id".into()),
                    bands: BandGains([2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                },
                CustomPreset {
                    id: 2,
                    name: Some("rock".into()),
                    bands: BandGains([3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                },
                CustomPreset {
                    id: 3,
                    name: Some("ROCK".into()),
                    bands: BandGains([4.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                },
                CustomPreset {
                    id: 4,
                    name: None,
                    bands: BandGains([5.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                },
                CustomPreset {
                    id: 5,
                    name: Some("  spaced  ".into()),
                    bands: BandGains([6.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                },
            ],
            ..EqSettings::default()
        };
        normalize_eq(&mut eq);
        assert_eq!(eq.custom_presets.len(), 5);
        assert_eq!(eq.custom_presets[0].id, 1);
        assert_eq!(eq.custom_presets[0].name.as_deref(), Some("First"));
        assert_eq!(eq.custom_presets[1].id, 2);
        assert_eq!(eq.custom_presets[1].name.as_deref(), Some("rock"));
        assert_eq!(eq.custom_presets[2].id, 3);
        assert_eq!(
            eq.custom_presets[2].name, None,
            "大小写折叠重名保留曲线、名字清空"
        );
        assert_eq!(
            eq.custom_presets[2].bands,
            BandGains([4.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])
        );
        assert_eq!(eq.custom_presets[3].id, 4);
        assert_eq!(eq.custom_presets[3].name, None);
        assert_eq!(eq.custom_presets[4].id, 5);
        assert_eq!(eq.custom_presets[4].name.as_deref(), Some("spaced"));
        assert_eq!(eq.next_custom_id, 6);
    }

    #[test]
    fn normalize_eq_name_limits_and_id_zero() {
        let chinese_32: String = "音".repeat(32);
        let chinese_other_32: String = "乐".repeat(32);
        let chinese_other_33: String = "乐".repeat(33);
        let emoji_32: String = "🎵".repeat(32);
        let a31 = "a".repeat(31);
        let mut eq = EqSettings {
            preset: "custom:0".into(),
            bands: BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            custom_presets: vec![
                CustomPreset {
                    id: 0,
                    name: Some(chinese_32.clone()),
                    bands: BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                },
                CustomPreset {
                    id: 1,
                    name: Some(chinese_other_33.clone()),
                    bands: BandGains::default(),
                },
                CustomPreset {
                    id: 2,
                    name: Some(emoji_32.clone()),
                    bands: BandGains::default(),
                },
                CustomPreset {
                    id: 3,
                    name: Some("   ".into()),
                    bands: BandGains::default(),
                },
                CustomPreset {
                    id: 6,
                    name: Some(String::new()),
                    bands: BandGains::default(),
                },
                CustomPreset {
                    id: 4,
                    name: Some("  abc  ".into()),
                    bands: BandGains::default(),
                },
                CustomPreset {
                    id: 5,
                    name: Some(format!("{a31}  tail")),
                    bands: BandGains::default(),
                },
            ],
            ..EqSettings::default()
        };
        normalize_eq(&mut eq);
        assert_eq!(eq.preset, "custom:0");
        assert_eq!(
            eq.bands,
            BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])
        );
        assert_eq!(
            eq.custom_presets[0].name.as_deref(),
            Some(chinese_32.as_str())
        );
        assert_eq!(
            eq.custom_presets[1].name.as_deref(),
            Some(chinese_other_32.as_str())
        );
        assert_eq!(
            eq.custom_presets[2].name.as_deref(),
            Some(emoji_32.as_str())
        );
        assert_eq!(eq.custom_presets[3].name, None);
        assert_eq!(eq.custom_presets[4].name, None);
        assert_eq!(eq.custom_presets[5].name.as_deref(), Some("abc"));
        assert_eq!(eq.custom_presets[6].name.as_deref(), Some(a31.as_str()));
    }

    #[test]
    fn normalize_eq_next_custom_id_monotonic_and_saturating() {
        let cases = [
            (0u32, 0u32, 1u32),
            (0, 5, 6),
            (10, 5, 10),
            (5, 5, 6),
            (u32::MAX, 5, u32::MAX),
            (1, u32::MAX, u32::MAX),
        ];
        for (next, max_id, expected) in cases {
            let mut eq = EqSettings {
                custom_presets: vec![CustomPreset {
                    id: max_id,
                    name: None,
                    bands: BandGains::default(),
                }],
                next_custom_id: next,
                ..EqSettings::default()
            };
            normalize_eq(&mut eq);
            assert_eq!(eq.next_custom_id, expected, "next={next}, max_id={max_id}");
        }

        let mut eq = EqSettings {
            custom_presets: vec![CustomPreset {
                id: 5,
                name: None,
                bands: BandGains::default(),
            }],
            next_custom_id: 6,
            ..EqSettings::default()
        };
        eq.delete_custom(5);
        assert_eq!(eq.next_custom_id, 6, "删除最高 id 不降 next_custom_id");
    }

    #[test]
    fn allocate_custom_id_boundaries() {
        let mut eq = EqSettings::default();
        assert!(!eq.custom_ids_exhausted());
        assert_eq!(eq.allocate_custom_id(), Some(1));
        assert_eq!(eq.next_custom_id, 2);
        assert_eq!(eq.allocate_custom_id(), Some(2));
        assert_eq!(eq.next_custom_id, 3);
        assert!(!eq.custom_ids_exhausted());

        let mut eq = EqSettings {
            custom_presets: vec![CustomPreset {
                id: 1,
                name: None,
                bands: BandGains::default(),
            }],
            next_custom_id: 1,
            ..EqSettings::default()
        };
        assert!(!eq.custom_ids_exhausted());
        assert_eq!(
            eq.allocate_custom_id(),
            Some(2),
            "跳过已占用的 next_custom_id"
        );
        assert_eq!(eq.next_custom_id, 3);

        let mut eq = EqSettings {
            next_custom_id: u32::MAX,
            ..EqSettings::default()
        };
        assert!(
            !eq.custom_ids_exhausted(),
            "还没占用 u32::MAX 时还能分配一次"
        );
        assert_eq!(eq.allocate_custom_id(), Some(u32::MAX));
        assert_eq!(eq.next_custom_id, u32::MAX);
        eq.custom_presets.push(CustomPreset {
            id: u32::MAX,
            name: None,
            bands: BandGains::default(),
        });
        assert!(eq.custom_ids_exhausted());
        assert_eq!(eq.allocate_custom_id(), None);

        let mut eq = EqSettings {
            custom_presets: vec![CustomPreset {
                id: u32::MAX,
                name: None,
                bands: BandGains::default(),
            }],
            ..EqSettings::default()
        };
        normalize_eq(&mut eq);
        assert_eq!(eq.next_custom_id, u32::MAX);
        assert!(eq.custom_ids_exhausted());
        assert_eq!(eq.allocate_custom_id(), None);
    }

    #[test]
    fn save_custom_limits_and_behavior() {
        let mut eq = EqSettings {
            enabled: true,
            bands: BandGains([1.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            ..EqSettings::default()
        };
        let id = eq.save_custom().expect("应能保存");
        assert_eq!(id, 1);
        assert_eq!(eq.preset, "custom:1");
        assert!(eq.enabled, "保存不改开关");
        assert_eq!(eq.custom_presets.len(), 1);
        assert_eq!(eq.custom_presets[0].id, 1);
        assert_eq!(eq.custom_presets[0].name, None);
        assert_eq!(eq.custom_presets[0].bands, eq.bands);

        let second = eq.save_custom().expect("应能再保存");
        assert_eq!(second, 2);
        assert_eq!(eq.custom_presets.len(), 2);
        assert_eq!(eq.preset, "custom:2");

        eq.bands = BandGains::default();
        let flat_id = eq.save_custom().expect("平直曲线也能保存");
        assert_eq!(flat_id, 3);
        assert_eq!(eq.custom_presets[2].bands, BandGains::default());

        let mut full = EqSettings::default();
        for _ in 0..MAX_CUSTOM_PRESETS {
            assert!(full.save_custom().is_some());
        }
        assert_eq!(full.custom_presets.len(), MAX_CUSTOM_PRESETS);
        let next_before = full.next_custom_id;
        assert_eq!(full.save_custom(), None);
        assert_eq!(full.next_custom_id, next_before, "满 20 条不消耗编号");

        let mut exhausted = EqSettings {
            next_custom_id: u32::MAX,
            ..EqSettings::default()
        };
        assert_eq!(exhausted.save_custom(), Some(u32::MAX));
        assert_eq!(exhausted.save_custom(), None);
        assert_eq!(exhausted.custom_presets.len(), 1);
    }

    #[test]
    fn model_methods_set_band_select_and_reset() {
        let mut eq = EqSettings::default();
        eq.set_enabled(true);
        assert!(eq.enabled);
        eq.set_enabled(false);
        assert!(!eq.enabled);

        eq.set_band(0, 3.26);
        assert_eq!(eq.bands[0], 3.5);
        assert_eq!(eq.preset, "custom");
        eq.set_band(1, -0.25);
        assert_eq!(eq.bands[1], -0.5);
        eq.set_band(2, f32::NAN);
        assert_eq!(eq.bands[2], 0.0);
        eq.set_band(3, -0.0);
        assert_eq!(eq.bands[3], 0.0);
        assert!(eq.bands[3].is_sign_positive());

        let mut eq = EqSettings::default();
        assert!(eq.select_builtin("rock").is_some());
        assert_eq!(eq.preset, "rock");
        assert_eq!(eq.bands, builtin_preset("rock").unwrap().bands);
        let rock_bands = eq.bands;
        eq.set_band(99, 6.0);
        assert_eq!(eq.preset, "rock", "越界不改 preset");
        assert_eq!(eq.bands, rock_bands, "越界不改曲线");
        assert!(eq.select_builtin("nope").is_none());
        assert_eq!(eq.preset, "rock");

        let custom_bands = BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        eq.custom_presets.push(CustomPreset {
            id: 7,
            name: None,
            bands: custom_bands,
        });
        assert!(eq.select_custom(7));
        assert_eq!(eq.preset, "custom:7");
        assert_eq!(eq.bands, custom_bands);
        assert!(!eq.select_custom(99));
        assert_eq!(eq.preset, "custom:7");

        eq.enabled = true;
        eq.reset_flat();
        assert_eq!(eq.preset, "flat");
        assert!(eq.bands.is_all_zero());
        assert!(eq.enabled, "恢复平直保留开关");
        assert_eq!(eq.custom_presets.len(), 1, "恢复平直保留自定义预设");
    }

    #[test]
    fn delete_custom_fallback() {
        let zero = BandGains::default();
        let nonzero = BandGains([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);

        let mut eq = EqSettings {
            enabled: true,
            preset: "custom:1".into(),
            bands: zero,
            custom_presets: vec![
                CustomPreset {
                    id: 1,
                    name: None,
                    bands: zero,
                },
                CustomPreset {
                    id: 2,
                    name: None,
                    bands: nonzero,
                },
            ],
            next_custom_id: 3,
        };
        eq.delete_custom(1);
        assert_eq!(eq.preset, "flat", "当前自定义预设全零，删除后回平直");
        assert!(eq.bands.is_all_zero(), "保留曲线");
        assert!(eq.enabled, "保留开关");
        assert_eq!(eq.custom_presets.len(), 1);
        assert_eq!(eq.next_custom_id, 3, "next_custom_id 不降");

        let mut eq = EqSettings {
            enabled: true,
            preset: "custom:2".into(),
            bands: nonzero,
            custom_presets: vec![
                CustomPreset {
                    id: 1,
                    name: None,
                    bands: zero,
                },
                CustomPreset {
                    id: 2,
                    name: None,
                    bands: nonzero,
                },
            ],
            next_custom_id: 3,
        };
        eq.delete_custom(2);
        assert_eq!(eq.preset, "custom", "当前自定义预设非全零，删除后回自定义");
        assert_eq!(eq.bands, nonzero);
        assert_eq!(eq.custom_presets.len(), 1);

        let mut eq = EqSettings {
            enabled: true,
            preset: "custom:1".into(),
            bands: BandGains([f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            custom_presets: vec![CustomPreset {
                id: 1,
                name: None,
                bands: zero,
            }],
            next_custom_id: 2,
        };
        eq.delete_custom(1);
        assert_eq!(eq.preset, "flat", "非有限值不算增益，删除当前回平直");
        assert!(eq.bands.is_all_zero(), "回平直时把 bands 一并清洗归零");

        let mut eq = EqSettings {
            preset: "custom:1".into(),
            bands: nonzero,
            custom_presets: vec![
                CustomPreset {
                    id: 1,
                    name: None,
                    bands: nonzero,
                },
                CustomPreset {
                    id: 2,
                    name: None,
                    bands: zero,
                },
            ],
            next_custom_id: 3,
            ..EqSettings::default()
        };
        eq.delete_custom(2);
        assert_eq!(eq.preset, "custom:1", "删非当前不改 preset");
        assert_eq!(eq.custom_presets.len(), 1);

        eq.delete_custom(99);
        assert_eq!(eq.preset, "custom:1", "删不存在无操作");
        assert_eq!(eq.custom_presets.len(), 1);
    }

    #[test]
    fn normalize_eq_is_idempotent_and_roundtrips() {
        let mut eq = EqSettings {
            enabled: true,
            preset: " CUSTOM:03 ".into(),
            bands: BandGains([0.3, 99.0, -99.0, 0.25, -0.25, 0.0, 0.0, 0.0, 0.0, 0.0]),
            custom_presets: vec![
                CustomPreset {
                    id: 3,
                    name: Some("  My Curve  ".into()),
                    bands: BandGains([1.2, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                },
                CustomPreset {
                    id: 3,
                    name: Some("dup".into()),
                    bands: BandGains([2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                },
                CustomPreset {
                    id: 4,
                    name: Some("my curve".into()),
                    bands: BandGains([3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                },
            ],
            next_custom_id: 0,
        };
        normalize_eq(&mut eq);
        let once = eq.clone();
        normalize_eq(&mut eq);
        assert_eq!(eq, once, "normalize_eq 应幂等");

        let json = serde_json::to_string(&eq).unwrap();
        let mut roundtrip: EqSettings = serde_json::from_str(&json).unwrap();
        normalize_eq(&mut roundtrip);
        assert_eq!(roundtrip, eq, "序列化往返后归一化结果一致");

        let custom = CustomPreset {
            id: 9,
            name: None,
            bands: BandGains::default(),
        };
        let custom_json = serde_json::to_string(&custom).unwrap();
        assert!(custom_json.contains(r#""name":null"#));
        let custom_roundtrip: CustomPreset = serde_json::from_str(&custom_json).unwrap();
        assert_eq!(custom_roundtrip, custom);
    }

    #[test]
    fn svf_magnitude_matches_rbj() {
        let sample_rates = [8000u32, 16000, 24000, 32000, 44100, 48000, 96000, 192000];
        let gains: Vec<f64> = (-24..=24).map(|step| f64::from(step) * 0.5).collect();
        for sample_rate in sample_rates {
            let fs = f64::from(sample_rate);
            let freqs = [20.0, 100.0, 1000.0, 5000.0, 20000.0f64.min(fs / 2.0 * 0.99)];
            for (index, f0) in BAND_FREQUENCIES_HZ.iter().enumerate() {
                if !is_band_active(*f0, sample_rate) {
                    continue;
                }
                for &gain in &gains {
                    for &freq in &freqs {
                        if freq >= fs / 2.0 {
                            continue;
                        }
                        let svf = peaking_magnitude_db(*f0, gain, sample_rate, freq);
                        let rbj = rbj_peaking_db(*f0, gain, fs, freq);
                        assert!(
                            (svf - rbj).abs() <= 1e-6,
                            "fs={sample_rate} band={index} f0={f0} gain={gain} freq={freq}: svf={svf} rbj={rbj}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn single_band_plus_six_center_is_six_db() {
        for sample_rate in [44100u32, 48000, 96000, 192000] {
            let db = peaking_magnitude_db(1000.0, 6.0, sample_rate, 1000.0);
            assert!(
                (db - 6.0).abs() < 1e-9,
                "fs={sample_rate}: 中心增益应为 6.000 dB，实际 {db}"
            );
        }
    }

    #[test]
    fn auto_preamp_expected_values() {
        let expected_48k = [
            ("flat", 0.0f32),
            ("pop", -2.7),
            ("rock", -3.9),
            ("classical", -3.3),
            ("bass_boost", -6.4),
            ("vocal_boost", -5.0),
            ("jazz", -3.3),
            ("electronic", -4.5),
            ("treble_boost", -6.9),
        ];
        for (id, expected) in expected_48k {
            let bands = builtin_preset(id).unwrap().bands;
            approx(auto_preamp_db(&bands, 48000), expected);
        }

        let single_six = BandGains([0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        approx(auto_preamp_db(&single_six, 48000), -7.0);

        let ten_twelve = BandGains([12.0; BAND_COUNT]);
        approx(auto_preamp_db(&ten_twelve, 48000), -19.4);
        approx64(peak_gain_db(&ten_twelve, 48000), 18.406, 0.01);

        let treble = builtin_preset("treble_boost").unwrap().bands;
        approx(auto_preamp_db(&treble, 8000), -3.1);
        approx(auto_preamp_db(&treble, 16000), -4.7);
        approx(auto_preamp_db(&treble, 24000), -5.8);
        approx(auto_preamp_db(&treble, 32000), -5.9);

        let pop = builtin_preset("pop").unwrap().bands;
        approx(auto_preamp_db(&pop, 8000), -2.1);
        approx(auto_preamp_db(&pop, 16000), -2.1);

        let vocal = builtin_preset("vocal_boost").unwrap().bands;
        approx(auto_preamp_db(&vocal, 8000), -4.7);

        let bass = builtin_preset("bass_boost").unwrap().bands;
        approx(auto_preamp_db(&bass, 8000), -6.4);

        approx64(peak_gain_db(&treble, 8000), 2.056, 0.01);
        approx64(peak_gain_db(&treble, 16000), 3.731, 0.01);
        approx64(peak_gain_db(&treble, 24000), 4.754, 0.01);
        approx64(peak_gain_db(&treble, 32000), 4.948, 0.01);
        approx64(peak_gain_db(&pop, 8000), 1.081, 0.01);
        approx64(peak_gain_db(&pop, 16000), 1.081, 0.01);
        approx64(peak_gain_db(&vocal, 8000), 3.715, 0.01);

        let all_cut = BandGains([-6.0; BAND_COUNT]);
        approx(auto_preamp_db(&all_cut, 48000), -1.0);

        let all_bypass = BandGains([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 8.0, 6.0]);
        approx(auto_preamp_db(&all_bypass, 8000), 0.0);

        approx(
            applied_preamp_db(false, &builtin_preset("rock").unwrap().bands, 48000),
            0.0,
        );
        approx(
            applied_preamp_db(true, &builtin_preset("rock").unwrap().bands, 48000),
            -3.9,
        );
        approx(auto_preamp_db(&BandGains::default(), 48000), 0.0);
        assert_eq!(peak_gain_db(&ten_twelve, 0), 0.0);
        approx(auto_preamp_db(&ten_twelve, 0), 0.0);
    }

    #[test]
    fn peaking_magnitude_bypass_and_zero_gain() {
        assert_eq!(peaking_magnitude_db(16000.0, 6.0, 8000, 1000.0), 0.0);
        assert_eq!(peaking_magnitude_db(1000.0, 0.0, 48000, 1000.0), 0.0);
        assert_eq!(peaking_magnitude_db(1000.0, 6.0, 0, 1000.0), 0.0);
        assert_eq!(peaking_magnitude_db(1000.0, 6.0, 48000, 0.0), 0.0);
        assert_eq!(peaking_magnitude_db(1000.0, 6.0, 48000, 24000.0), 0.0);
    }

    fn control_with(enabled: bool, bands: [f32; BAND_COUNT]) -> Arc<EqControl> {
        let control = Arc::new(EqControl::new());
        control.set_params(enabled, &BandGains(bands));
        control
    }

    fn samples_source(samples: Vec<f32>, channels: u16, rate: u32) -> rodio::buffer::SamplesBuffer {
        rodio::buffer::SamplesBuffer::new(
            ChannelCount::new(channels).expect("channels"),
            SampleRate::new(rate).expect("rate"),
            samples,
        )
    }

    fn sine_buffer(rate: u32, channels: u16, frames: usize, freq: f64, amplitude: f64) -> Vec<f32> {
        let mut samples = Vec::with_capacity(frames * channels as usize);
        for frame in 0..frames {
            let value = amplitude
                * (2.0 * std::f64::consts::PI * freq * frame as f64 / f64::from(rate)).sin();
            for _ in 0..channels {
                samples.push(value as f32);
            }
        }
        samples
    }

    fn constant_buffer(value: f32, channels: u16, frames: usize) -> Vec<f32> {
        vec![value; frames * channels as usize]
    }

    fn channel_rms(samples: &[f32], channels: usize, channel: usize, skip_frames: usize) -> f64 {
        rms(samples
            .chunks_exact(channels)
            .skip(skip_frames)
            .map(|chunk| f64::from(chunk[channel])))
    }

    fn channel_peak(samples: &[f32], channels: usize, channel: usize) -> f32 {
        samples
            .chunks_exact(channels)
            .map(|chunk| chunk[channel].abs())
            .fold(0.0f32, f32::max)
    }

    struct NoSeekSource(rodio::buffer::SamplesBuffer);

    impl Iterator for NoSeekSource {
        type Item = f32;

        fn next(&mut self) -> Option<f32> {
            self.0.next()
        }
    }

    impl Source for NoSeekSource {
        fn current_span_len(&self) -> Option<usize> {
            self.0.current_span_len()
        }

        fn channels(&self) -> ChannelCount {
            self.0.channels()
        }

        fn sample_rate(&self) -> SampleRate {
            self.0.sample_rate()
        }

        fn total_duration(&self) -> Option<Duration> {
            self.0.total_duration()
        }

        fn try_seek(&mut self, _pos: Duration) -> Result<(), SeekError> {
            Err(SeekError::NotSupported {
                underlying_source: "NoSeekSource",
            })
        }
    }

    #[test]
    fn svf_time_domain_matches_closed_form() {
        let cases = [
            (1000.0, 6.0, 48_000, 1000.0),
            (125.0, -6.0, 48_000, 125.0),
            (8000.0, 6.0, 44_100, 8000.0),
            (1000.0, 12.0, 96_000, 500.0),
            (250.0, -9.0, 48_000, 250.0),
        ];
        for (f0, gain_db, rate, freq) in cases {
            let coeff = BandCoeffs::for_band(f0, gain_db, rate);
            let mut state = [0.0f64; 2];
            let frames = (rate as usize) * 2;
            let mut input = Vec::with_capacity(frames);
            let mut output = Vec::with_capacity(frames);
            for frame in 0..frames {
                let x = 0.1
                    * (2.0 * std::f64::consts::PI * freq * frame as f64 / f64::from(rate)).sin();
                input.push(x);
                output.push(process_band(&coeff, &mut state, x));
            }
            let skip = frames / 2;
            let measured = 20.0
                * (rms(output[skip..].iter().copied()) / rms(input[skip..].iter().copied()))
                    .log10();
            let expected = peaking_magnitude_db(f0, gain_db, rate, freq);
            assert!(
                (measured - expected).abs() < 0.05,
                "f0={f0} gain={gain_db} fs={rate} freq={freq}: measured={measured}, expected={expected}"
            );
        }
    }

    #[test]
    fn single_band_plus_six_center_is_six_db_time_domain() {
        for rate in [44_100u32, 48_000, 96_000, 192_000] {
            let coeff = BandCoeffs::for_band(1000.0, 6.0, rate);
            let mut state = [0.0f64; 2];
            let frames = (rate as usize) / 2;
            let mut input = Vec::with_capacity(frames);
            let mut output = Vec::with_capacity(frames);
            for frame in 0..frames {
                let x = 0.1
                    * (2.0 * std::f64::consts::PI * 1000.0 * frame as f64 / f64::from(rate)).sin();
                input.push(x);
                output.push(process_band(&coeff, &mut state, x));
            }
            let skip = frames / 2;
            let measured = 20.0
                * (rms(output[skip..].iter().copied()) / rms(input[skip..].iter().copied()))
                    .log10();
            assert!(
                (measured - 6.0).abs() < 0.001,
                "fs={rate}: 时域中心增益应为 6.000 dB，实际 {measured}"
            );
        }
    }

    #[test]
    fn multi_band_combined_response_at_1k() {
        let cases = [
            ("rock", -3.70),
            ("vocal_boost", 3.98),
            ("bass_boost", 0.05),
            ("treble_boost", 1.01),
        ];
        for (id, expected) in cases {
            let bands = builtin_preset(id).unwrap().bands;
            let total: f64 = BAND_FREQUENCIES_HZ
                .iter()
                .zip(bands.0.iter())
                .filter(|(_, gain)| **gain != 0.0)
                .map(|(f0, gain)| peaking_magnitude_db(*f0, f64::from(*gain), 48_000, 1000.0))
                .sum();
            assert!(
                (total - expected).abs() < 0.02,
                "{id}: 1 kHz 合成响应应为 {expected} dB，实际 {total}"
            );
            let band_1k = f64::from(bands.0[5]);
            assert!(
                (total - band_1k).abs() > 0.01,
                "{id}: 1 kHz 合成响应不应等于 1k 段增益 {band_1k} dB"
            );
        }
    }

    #[test]
    fn eq_source_single_band_net_gain_includes_auto_preamp() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let rate = 48_000u32;
        let frames = rate as usize;
        let input = sine_buffer(rate, 1, frames, 1000.0, 0.05);
        let mut source = EqSource::new(samples_source(input.clone(), 1, rate), control.clone());
        let output: Vec<f32> = source.by_ref().collect();
        let skip = frames / 2;
        let measured = 20.0
            * (rms(output[skip..].iter().copied()) / rms(input[skip..].iter().copied())).log10();
        assert!(
            (measured + 1.0).abs() < 0.1,
            "单段 +6 dB 含自动前级 -7 dB，净增益应约 -1.0 dB，实际 {measured}"
        );
        let snap = control.snapshot();
        assert_eq!(snap.decoder_sample_rate, rate);
        assert!((snap.applied_preamp_db + 7.0).abs() < 1e-6);
    }

    #[test]
    fn eq_source_rock_net_gain_at_1k() {
        let rock = builtin_preset("rock").unwrap().bands;
        let control = Arc::new(EqControl::new());
        let eq = EqSettings {
            enabled: true,
            bands: rock,
            ..EqSettings::default()
        };
        control.set_eq(&eq);
        let rate = 48_000u32;
        let frames = rate as usize;
        let input = sine_buffer(rate, 1, frames, 1000.0, 0.05);
        let mut source = EqSource::new(samples_source(input.clone(), 1, rate), control.clone());
        let output: Vec<f32> = source.by_ref().collect();
        let skip = frames / 2;
        let measured = 20.0
            * (rms(output[skip..].iter().copied()) / rms(input[skip..].iter().copied())).log10();
        assert!(
            (measured + 7.6).abs() < 0.2,
            "Rock 1 kHz 净增益应约 -7.6 dB，实际 {measured}"
        );
        assert!((control.snapshot().applied_preamp_db + 3.9).abs() < 1e-6);
    }

    #[test]
    fn eq_source_bypass_and_flat_are_bit_exact() {
        let input = vec![0.0f32, -0.0, 0.5, -0.5, 1e-30, -1e-30, 0.125, -0.125];
        for (enabled, bands) in [(false, [6.0; BAND_COUNT]), (true, [0.0; BAND_COUNT])] {
            let control = control_with(enabled, bands);
            let mut source =
                EqSource::new(samples_source(input.clone(), 1, 48_000), control.clone());
            let output: Vec<f32> = source.by_ref().collect();
            assert_eq!(output.len(), input.len());
            for (index, (out, expected)) in output.iter().zip(input.iter()).enumerate() {
                assert_eq!(
                    out.to_bits(),
                    expected.to_bits(),
                    "index {index} 应逐位直通"
                );
            }
            let snap = control.snapshot();
            assert_eq!(snap.applied_preamp_db, 0.0);
            assert_eq!(snap.decoder_sample_rate, 48_000);
        }
    }

    #[test]
    fn eq_source_all_bypass_at_low_rate_is_passthrough() {
        let bands = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 8.0, 6.0];
        let control = control_with(true, bands);
        let input = sine_buffer(8_000, 1, 800, 1000.0, 0.25);
        let mut source = EqSource::new(samples_source(input.clone(), 1, 8_000), control.clone());
        let output: Vec<f32> = source.by_ref().collect();
        for (out, expected) in output.iter().zip(input.iter()) {
            assert_eq!(
                out.to_bits(),
                expected.to_bits(),
                "8k 下 4k/8k/16k 全旁路应直通"
            );
        }
        let snap = control.snapshot();
        assert_eq!(snap.decoder_sample_rate, 8_000);
        assert_eq!(snap.applied_preamp_db, 0.0);
    }

    #[test]
    fn eq_source_treble_low_rate_preamp() {
        let treble = builtin_preset("treble_boost").unwrap().bands;
        let control = control_with(true, treble.0);
        let input = sine_buffer(8_000, 1, 800, 1000.0, 0.1);
        let mut source = EqSource::new(samples_source(input, 1, 8_000), control.clone());
        let _: Vec<f32> = source.by_ref().collect();
        let snap = control.snapshot();
        assert_eq!(snap.decoder_sample_rate, 8_000);
        assert!(
            (snap.applied_preamp_db + 3.1).abs() < 1e-6,
            "Treble@8k 自动前级应为 -3.1：{}",
            snap.applied_preamp_db
        );
    }

    #[test]
    fn eq_source_low_rate_bypasses_high_bands() {
        let rate = 8_000u32;
        let input = sine_buffer(rate, 1, 1_600, 1000.0, 0.1);
        let treble = builtin_preset("treble_boost").unwrap().bands;
        let mut reduced = treble;
        reduced.0[7] = 0.0;
        reduced.0[8] = 0.0;
        reduced.0[9] = 0.0;
        let control_a = control_with(true, treble.0);
        let control_b = control_with(true, reduced.0);
        let mut source_a = EqSource::new(samples_source(input.clone(), 1, rate), control_a);
        let mut source_b = EqSource::new(samples_source(input, 1, rate), control_b);
        let out_a: Vec<f32> = source_a.by_ref().collect();
        let out_b: Vec<f32> = source_b.by_ref().collect();
        for (index, (a, b)) in out_a.iter().zip(out_b.iter()).enumerate() {
            assert!(
                (a - b).abs() < 1e-6,
                "8k 下 4k/8k/16k 应旁路，index {index}: {a} vs {b}"
            );
        }
    }

    #[test]
    fn limiter_ceiling_attack_hold_release_and_stereo_link() {
        let rate = 48_000u32;
        let ceiling = limiter_ceiling();
        let mut limiter = Limiter::new(rate);
        let mut frame = [2.0f64, 0.1];
        limiter.process(&mut frame);
        assert!(
            (frame[0] - ceiling).abs() < 1e-12,
            "左声道应压到 ceiling：{}",
            frame[0]
        );
        let gain_after_attack = limiter.gain;
        assert!((gain_after_attack - ceiling / 2.0).abs() < 1e-12);
        assert!(
            (frame[1] - 0.1 * gain_after_attack).abs() < 1e-12,
            "右声道应联动同一增益"
        );
        let hold_frames = (0.015 * f64::from(rate)).round() as usize;
        for _ in 0..hold_frames {
            let mut quiet = [0.01, 0.01];
            limiter.process(&mut quiet);
            assert!(
                (limiter.gain - gain_after_attack).abs() < 1e-12,
                "hold 期间增益不应释放"
            );
        }
        let mut previous = limiter.gain;
        let release_frames = (0.100 * f64::from(rate)).round() as usize;
        for _ in 0..release_frames {
            let mut quiet = [0.0, 0.0];
            limiter.process(&mut quiet);
            assert!(limiter.gain >= previous, "release 应单调回升");
            previous = limiter.gain;
        }
        let ratio = (1.0 - limiter.gain) / (1.0 - gain_after_attack);
        assert!(
            (ratio - (-1.0f64).exp()).abs() < 0.05,
            "100 ms 后残余衰减应约为初始的 1/e：{ratio}"
        );
        let mut loud = [3.0, -3.0];
        limiter.process(&mut loud);
        assert!(loud[0].abs() <= ceiling + 1e-12 && loud[1].abs() <= ceiling + 1e-12);
    }

    #[test]
    fn limiter_hold_refreshes_while_signal_stays_above_ceiling() {
        let rate = 48_000u32;
        let ceiling = limiter_ceiling();
        let mut limiter = Limiter::new(rate);
        let mut frame = [2.0f64, 0.1];
        limiter.process(&mut frame);
        let gain_after_attack = limiter.gain;
        let hold_frames = (0.015 * f64::from(rate)).round() as usize;

        // 持续过载：即使当前增益已经够用，也要刷新 hold，不能开始释放。
        for _ in 0..hold_frames * 2 {
            let mut loud = [2.0, 0.1];
            limiter.process(&mut loud);
            assert!(
                (limiter.gain - gain_after_attack).abs() < 1e-12,
                "持续过载时 hold 不应释放"
            );
            assert!(loud[0].abs() <= ceiling + 1e-12);
        }

        // 输入回落后仍要完整 hold 15 ms，再开始释放。
        for _ in 0..hold_frames {
            let mut quiet = [0.01, 0.01];
            limiter.process(&mut quiet);
            assert!(
                (limiter.gain - gain_after_attack).abs() < 1e-12,
                "回落后的 hold 期间增益不应释放"
            );
        }
        let mut quiet = [0.0, 0.0];
        limiter.process(&mut quiet);
        assert!(limiter.gain > gain_after_attack, "hold 结束后应开始释放");
    }

    #[test]
    fn soft_clip_d5_curve_is_bounded_and_monotonic() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.5), -0.5);
        assert_eq!(soft_clip(0.98), 0.98);
        assert_eq!(soft_clip(-0.98), -0.98);
        let expected = 0.98 + 0.02 * ((0.99_f64 - 0.98) / 0.02).tanh();
        assert!((soft_clip(0.99) - expected).abs() < 1e-12);
        assert!((soft_clip(-0.99) + expected).abs() < 1e-12);
        assert!(soft_clip(1.5) <= 1.0 && soft_clip(1.5) > 0.999);
        assert!(soft_clip(-1.5) >= -1.0 && soft_clip(-1.5) < -0.999);
        let mut previous = -1.0;
        for step in 0..=200 {
            let x = -2.0 + step as f64 * 0.02;
            let y = soft_clip(x);
            assert!(y >= previous, "软削波应单调");
            assert!(y.abs() <= 1.0, "软削波应有界");
            previous = y;
        }
    }

    #[test]
    fn eq_source_limiter_engages_for_all_cut_and_never_exceeds_ceiling() {
        let bands = [-6.0; BAND_COUNT];
        let control = control_with(true, bands);
        let rate = 48_000u32;
        let frames = 4_800;
        let input = sine_buffer(rate, 2, frames, 1000.0, 4.0);
        let mut source = EqSource::new(samples_source(input, 2, rate), control.clone());
        let output: Vec<f32> = source.by_ref().collect();
        let peak = output
            .iter()
            .fold(0.0f32, |max, sample| max.max(sample.abs()));
        let ceiling = limiter_ceiling() as f32;
        assert!(
            peak <= ceiling + 1e-4,
            "限幅后峰值不应超过 ceiling：{peak} vs {ceiling}"
        );
        assert!(peak > 0.5, "全衰减曲线仍应出声（限幅器启用）：{peak}");
        assert!(
            (control.snapshot().applied_preamp_db + 1.0).abs() < 1e-6,
            "全衰减自动前级应为 -1.0"
        );
    }

    #[test]
    fn eq_source_stereo_limiter_is_linked() {
        let control = control_with(true, [-6.0; BAND_COUNT]);
        let rate = 48_000u32;
        let frames = 2_400;
        let mut input = vec![0.0f32; frames * 2];
        for frame in 0..frames {
            let value = (4.0
                * (2.0 * std::f64::consts::PI * 1000.0 * frame as f64 / f64::from(rate)).sin())
                as f32;
            input[frame * 2] = value;
            input[frame * 2 + 1] = value * 0.01;
        }
        let mut source = EqSource::new(samples_source(input, 2, rate), control.clone());
        let output: Vec<f32> = source.by_ref().collect();
        let left_peak = channel_peak(&output, 2, 0);
        let right_peak = channel_peak(&output, 2, 1);
        let ceiling = limiter_ceiling() as f32;
        assert!(left_peak <= ceiling + 1e-4, "左声道峰值应受限：{left_peak}");
        assert!(right_peak > 0.0);
        let ratio = right_peak / left_peak;
        assert!(
            (ratio - 0.01).abs() < 0.005,
            "立体声限幅应联动：ratio={ratio}"
        );
    }

    #[test]
    fn eq_source_crossfade_is_smooth_and_about_10ms() {
        let rate = 48_000u32;
        let bands = [-6.0; BAND_COUNT];
        let control = control_with(true, bands);
        let frames = rate as usize;
        let input = constant_buffer(0.5, 1, frames);
        let mut source = EqSource::new(samples_source(input, 1, rate), control.clone());
        let settled: Vec<f32> = source.by_ref().take(24_000).collect();
        let processed_level = *settled.last().unwrap();
        let expected_level = 0.5 * 10f32.powf(-1.0 / 20.0);
        assert!(
            (processed_level - expected_level).abs() < 0.01,
            "稳态电平不对：{processed_level}"
        );
        control.set_params(false, &BandGains(bands));
        let fade: Vec<f32> = source.by_ref().take(1_200).collect();
        let mut max_step = 0.0f32;
        let mut previous = processed_level;
        for sample in &fade {
            max_step = max_step.max((sample - previous).abs());
            previous = *sample;
        }
        assert!(max_step < 0.005, "淡出不应有 click：max_step={max_step}");
        assert!(
            (previous - 0.5).abs() < 0.001,
            "淡出后应回到干声 0.5：{previous}"
        );
        let fade_frames = (0.010 * f64::from(rate)).round() as usize;
        let first_dry = fade
            .iter()
            .position(|sample| (*sample - 0.5).abs() < 1e-4)
            .unwrap_or(fade.len());
        assert!(
            first_dry >= fade_frames.saturating_sub(64) && first_dry <= fade_frames + 128,
            "淡出长度应约 10 ms（{fade_frames} 帧），实际 {first_dry}"
        );
        control.set_params(true, &BandGains(bands));
        let fade_in: Vec<f32> = source.by_ref().take(1_200).collect();
        let mut max_step_in = 0.0f32;
        let mut previous = 0.5f32;
        for sample in &fade_in {
            max_step_in = max_step_in.max((sample - previous).abs());
            previous = *sample;
        }
        assert!(
            max_step_in < 0.01,
            "淡入不应有 click：max_step={max_step_in}"
        );
        assert!(
            (previous - expected_level).abs() < 0.01,
            "淡入后应回到处理电平：{previous}"
        );
    }

    #[test]
    fn eq_source_wet_zero_keeps_dry_when_processed_non_finite() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let mut source = EqSource::new(samples_source(vec![0.5f32; 64], 1, 48_000), control);
        source.active = true;
        source.wet = 0.0;
        source.wet_target = 0.0;
        source.filters.fill(f64::NAN);
        source.frame = vec![0.5];
        source.frame_len = 1;
        source.frame_pos = 0;
        source.process_frame(1);
        assert_eq!(source.frame[0], 0.5, "wet=0 时不应让非有限处理值污染干声");
    }

    #[test]
    fn eq_source_fade_out_with_loud_dry_has_no_step() {
        let rate = 48_000u32;
        let bands = [-6.0; BAND_COUNT];
        let control = control_with(true, bands);
        let frames = rate as usize;
        let input = constant_buffer(1.2, 1, frames);
        let mut source = EqSource::new(samples_source(input, 1, rate), control.clone());
        let settled: Vec<f32> = source.by_ref().take(24_000).collect();
        let processed_level = *settled.last().unwrap();
        assert!(
            processed_level < 0.98,
            "处理支路应被限幅在 0.98 以下：{processed_level}"
        );
        control.set_params(false, &BandGains(bands));
        let fade: Vec<f32> = source.by_ref().take(1_200).collect();
        let mut max_step = 0.0f32;
        let mut previous = processed_level;
        for sample in &fade {
            max_step = max_step.max((sample - previous).abs());
            previous = *sample;
        }
        assert!(max_step < 0.01, "淡出不应有 click：max_step={max_step}");
        assert_eq!(previous, 1.2f32, "淡出后应逐位回到干声 1.2");
    }

    #[test]
    fn eq_source_bypass_fade_resets_filter_state() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let input = sine_buffer(48_000, 1, 4_800, 1000.0, 0.1);
        let mut source = EqSource::new(samples_source(input, 1, 48_000), control.clone());
        let _: Vec<f32> = source.by_ref().take(1_000).collect();
        assert!(source.filters.iter().any(|value| *value != 0.0));
        control.set_params(
            false,
            &BandGains([0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]),
        );
        let _: Vec<f32> = source.by_ref().take(1_000).collect();
        assert!(!source.active, "淡出完成后应进入旁路");
        assert!(
            source.filters.iter().all(|value| *value == 0.0),
            "进入旁路后滤波器状态应清零"
        );
        assert_eq!(source.wet, 0.0);
        assert_eq!(control.snapshot().applied_preamp_db, 0.0);
    }

    #[test]
    fn eq_source_denormal_flush() {
        let control = control_with(true, [-6.0; BAND_COUNT]);
        let input = vec![1e-30f32; 128];
        let mut source = EqSource::new(samples_source(input, 1, 48_000), control.clone());
        let output: Vec<f32> = source.by_ref().collect();
        assert!(
            output.iter().all(|sample| *sample == 0.0),
            "极小信号应被冲成 0：{output:?}"
        );
        assert!(
            source.filters.iter().all(|value| *value == 0.0),
            "块末滤波器状态应清零"
        );
        assert_eq!(source.limiter.gain, 1.0);
    }

    #[test]
    fn eq_source_nan_inf_resets_and_stays_finite() {
        let control = control_with(true, [6.0; BAND_COUNT]);
        let input = vec![
            0.5f32,
            f32::NAN,
            0.5,
            f32::INFINITY,
            -0.5,
            f32::NEG_INFINITY,
            0.5,
            0.5,
        ];
        let mut source = EqSource::new(samples_source(input, 1, 48_000), control.clone());
        let output: Vec<f32> = source.by_ref().collect();
        assert_eq!(output.len(), 8);
        assert!(
            output.iter().all(|sample| sample.is_finite()),
            "输出必须有限：{output:?}"
        );
        assert_eq!(output[1], 0.0, "NaN 输入应替换为 0");
        assert_eq!(output[3], 0.0, "Inf 输入应替换为 0");
        assert_eq!(output[5], 0.0, "-Inf 输入应替换为 0");
    }

    #[test]
    fn eq_source_mono_stereo_and_5_1() {
        let rate = 48_000u32;
        let bands = [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0];
        let control = control_with(true, bands);
        let mono_in = sine_buffer(rate, 1, 4_800, 1000.0, 0.05);
        let mut mono = EqSource::new(samples_source(mono_in.clone(), 1, rate), control.clone());
        let mono_out: Vec<f32> = mono.by_ref().collect();
        assert_eq!(mono_out.len(), mono_in.len());
        assert!(mono_out.iter().all(|sample| sample.is_finite()));

        let mut stereo_in = vec![0.0f32; 4_800 * 2];
        for frame in 0..4_800 {
            stereo_in[frame * 2] = (0.05
                * (2.0 * std::f64::consts::PI * 1000.0 * frame as f64 / f64::from(rate)).sin())
                as f32;
        }
        let mut stereo = EqSource::new(samples_source(stereo_in.clone(), 2, rate), control.clone());
        let stereo_out: Vec<f32> = stereo.by_ref().collect();
        assert_eq!(stereo_out.len(), stereo_in.len());
        let right_peak = channel_peak(&stereo_out, 2, 1);
        assert!(
            right_peak < 1e-6,
            "右声道静音不应被左声道串扰：{right_peak}"
        );
        let left_rms = channel_rms(&stereo_out, 2, 0, 2_400);
        let left_in_rms = channel_rms(&stereo_in, 2, 0, 2_400);
        let gain = 20.0 * (left_rms / left_in_rms).log10();
        assert!((gain + 1.0).abs() < 0.1, "左声道净增益应约 -1.0 dB：{gain}");

        let mut surround_in = vec![0.0f32; 2_400 * 6];
        for frame in 0..2_400 {
            surround_in[frame * 6] = (0.05
                * (2.0 * std::f64::consts::PI * 1000.0 * frame as f64 / f64::from(rate)).sin())
                as f32;
        }
        let mut surround = EqSource::new(
            samples_source(surround_in.clone(), 6, rate),
            control.clone(),
        );
        let surround_out: Vec<f32> = surround.by_ref().collect();
        assert_eq!(surround_out.len(), surround_in.len());
        assert_eq!(surround.channels().get(), 6);
        assert!(surround_out.iter().all(|sample| sample.is_finite()));
        for channel in 1..6 {
            let peak = channel_peak(&surround_out, 6, channel);
            assert!(peak < 1e-6, "5.1 第 {channel} 声道应保持静音：{peak}");
        }
    }

    #[test]
    fn eq_source_reset_state_clears_frame_buffer_and_dsp() {
        let control = control_with(true, [6.0; BAND_COUNT]);
        let input = vec![0.5f32, -0.5, 0.25, -0.25, 0.125, -0.125];
        let mut source = EqSource::new(samples_source(input, 2, 48_000), control.clone());
        let first = source.next().expect("第一帧左声道");
        assert!(first.is_finite());
        assert_eq!(source.frame_pos, 1);
        assert_eq!(source.frame_len, 2);
        assert!(
            source.filters.iter().any(|value| *value != 0.0),
            "处理一帧后滤波器状态应非零"
        );
        source.reset_state();
        assert_eq!(source.frame_pos, 0);
        assert_eq!(source.frame_len, 0);
        assert!(source.filters.iter().all(|value| *value == 0.0));
        assert_eq!(source.limiter.gain, 1.0);
        assert_eq!(source.wet, 1.0, "active 时 reset 后 wet 应吸附到 1");
        let next = source.next().expect("reset 后下一帧左声道");
        assert!(next.is_finite());
        let right = source.next().expect("reset 后下一帧右声道");
        assert!(right.is_finite());
        assert!(
            (next - (-0.5)).abs() > 0.01,
            "reset 后不应吐出旧帧残留：{next}"
        );
    }

    #[test]
    fn eq_source_try_seek_clears_state_and_forwards_error() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, -12.0, 0.0, 0.0, 0.0, 0.0]);
        let input = sine_buffer(48_000, 1, 4_800, 1000.0, 0.1);
        let mut source = EqSource::new(samples_source(input, 1, 48_000), control.clone());
        let _: Vec<f32> = source.by_ref().take(1_000).collect();
        assert!(source.filters.iter().any(|value| *value != 0.0));
        source
            .try_seek(Duration::ZERO)
            .expect("SamplesBuffer 支持 seek");
        assert!(
            source.filters.iter().all(|value| *value == 0.0),
            "seek 应清滤波器状态"
        );
        assert_eq!(source.limiter.gain, 1.0);
        assert_eq!(source.wet, 1.0, "seek 后 active 应保持 wet=1");
        assert_eq!(source.frame_pos, 0);
        assert_eq!(source.frame_len, 0);
        let snap = control.snapshot();
        assert_eq!(snap.decoder_sample_rate, 48_000);
        assert!((snap.applied_preamp_db + 1.0).abs() < 1e-6);
        let after: Vec<f32> = source.by_ref().take(2_400).collect();
        let measured = rms(after[480..].iter().copied());
        let expected = 0.1 / 2.0f64.sqrt() * 10f64.powf(-13.0 / 20.0);
        assert!(
            (measured - expected).abs() < 0.005,
            "seek 后 EQ 应仍生效：{measured} vs {expected}"
        );

        let mut fresh = EqSource::new(
            samples_source(sine_buffer(48_000, 1, 480, 1000.0, 0.1), 1, 48_000),
            control.clone(),
        );
        fresh
            .try_seek(Duration::from_millis(5))
            .expect("第一次 next 前也能 seek");
        assert!(fresh.next().is_some());

        let mut empty = EqSource::new(rodio::source::Empty::new(), control.clone());
        let err = empty
            .try_seek(Duration::from_secs(1))
            .expect_err("Empty 不支持 seek");
        assert!(matches!(err, SeekError::NotSupported { .. }));
        assert!(err.source_intact());
    }

    #[test]
    fn eq_source_try_seek_clears_pending_frame() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let input = vec![0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6];
        let mut source = EqSource::new(samples_source(input.clone(), 2, 48_000), control.clone());
        let first = source.next().expect("第一帧左声道");
        assert!(first.is_finite());
        assert_eq!(source.frame_pos, 1);
        assert_eq!(source.frame_len, 2, "active 路径应缓冲整帧");

        // 已消费一整帧（偶数样本），SamplesBuffer 的 seek 不会踩到奇声道偏移。
        source.try_seek(Duration::ZERO).expect("seek");
        assert_eq!(source.frame_pos, 0);
        assert_eq!(source.frame_len, 0);

        let mut fresh = EqSource::new(samples_source(input, 2, 48_000), control);
        let expected: Vec<f32> = fresh.by_ref().take(4).collect();
        let actual: Vec<f32> = source.by_ref().take(4).collect();
        assert_eq!(
            actual, expected,
            "seek 后应从第一帧重新开始，不能吐出旧帧残留"
        );
    }

    #[test]
    fn eq_source_current_span_len_and_eof_half_frame() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let mut source = EqSource::new(samples_source(vec![0.1, 0.2], 2, 48_000), control.clone());
        assert_eq!(source.channels().get(), 2);
        assert_eq!(source.sample_rate().get(), 48_000);
        assert!(source.total_duration().is_some());
        assert_eq!(source.current_span_len(), Some(2));
        let _ = source.next();
        assert_eq!(
            source.current_span_len(),
            Some(1),
            "inner 耗尽但帧缓冲 pending 非空时不能返回 Some(0)"
        );
        let _ = source.next();
        assert_eq!(source.current_span_len(), Some(0));
        assert_eq!(source.next(), None);

        let mut span_source =
            EqSource::new(samples_source(vec![0.1; 6], 2, 48_000), control.clone());
        assert_eq!(span_source.current_span_len(), Some(6));
        let _ = span_source.next();
        assert_eq!(
            span_source.current_span_len(),
            Some(6),
            "应转发 total span size，不是 remaining"
        );

        let mut half_source = EqSource::new(
            samples_source(vec![0.1, 0.2, 0.3], 2, 48_000),
            control.clone(),
        );
        let mut count = 0;
        while half_source.next().is_some() {
            count += 1;
        }
        assert_eq!(count, 3, "EOF 半帧也要输出剩余样本");
    }

    #[test]
    fn eq_source_span_change_recomputes_and_publishes_rate() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let span0 = sine_buffer(8_000, 1, 800, 1000.0, 0.1);
        let span1 = sine_buffer(48_000, 2, 4_800, 1000.0, 0.1);
        let source = SpanSource::new(vec![(1, 8_000, span0), (2, 48_000, span1)]);
        let mut eq_source = EqSource::new(source, control.clone());
        let snap = control.snapshot();
        assert_eq!(snap.decoder_sample_rate, 8_000);
        assert!((snap.applied_preamp_db + 7.0).abs() < 1e-6);
        let output: Vec<f32> = eq_source.by_ref().collect();
        assert_eq!(output.len(), 800 + 4_800 * 2);
        assert!(output.iter().all(|sample| sample.is_finite()));
        let snap = control.snapshot();
        assert_eq!(
            snap.decoder_sample_rate, 48_000,
            "span 变化后应发布新的 decoder 采样率"
        );
        assert!((snap.applied_preamp_db + 7.0).abs() < 1e-6);
    }

    #[test]
    fn eq_source_buffered_frame_keeps_span_properties() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let span0 = vec![0.1f32, 0.2];
        let span1 = vec![0.3f32; 800];
        let source = SpanSource::new(vec![(2, 48_000, span0), (1, 8_000, span1)]);
        let mut eq_source = EqSource::new(source, control);
        assert_eq!(eq_source.channels().get(), 2);
        assert_eq!(eq_source.sample_rate().get(), 48_000);
        assert_eq!(eq_source.current_span_len(), Some(2));

        let _ = eq_source.next();
        assert_eq!(eq_source.channels().get(), 2, "pending 样本仍属于旧 span");
        assert_eq!(eq_source.sample_rate().get(), 48_000);
        assert_eq!(eq_source.current_span_len(), Some(2));

        let _ = eq_source.next();
        assert_eq!(eq_source.channels().get(), 1);
        assert_eq!(eq_source.sample_rate().get(), 8_000);
        assert_eq!(eq_source.current_span_len(), Some(800));
    }

    #[test]
    fn eq_source_try_seek_preserves_pending_on_intact_error() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let input = vec![0.1f32, 0.2, 0.3, 0.4];
        let mut source = EqSource::new(NoSeekSource(samples_source(input, 2, 48_000)), control);
        let first = source.next().expect("第一帧左声道");
        assert!(first.is_finite());
        assert_eq!(source.frame_pos, 1);
        assert_eq!(source.frame_len, 2);

        let err = source.try_seek(Duration::ZERO).expect_err("seek 应失败");
        assert!(err.source_intact());
        assert_eq!(source.frame_pos, 1, "source_intact 错误应保留 pending 帧");
        assert_eq!(source.frame_len, 2);
        let second = source.next().expect("pending 右声道");
        assert!(second.is_finite());
        assert_eq!(source.frame_pos, 2);
    }

    #[test]
    fn eq_source_try_seek_reconfigures_span_and_readback() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let span0 = vec![0.1f32; 800];
        let span1 = vec![0.1f32; 4_800 * 2];
        let source = SpanSource::new(vec![(1, 8_000, span0), (2, 48_000, span1)]);
        let mut eq_source = EqSource::new(source, control.clone());
        assert_eq!(control.snapshot().decoder_sample_rate, 8_000);

        eq_source.try_seek(Duration::ZERO).expect("seek");
        assert_eq!(eq_source.channels().get(), 2);
        assert_eq!(eq_source.sample_rate().get(), 48_000);
        assert_eq!(control.snapshot().decoder_sample_rate, 48_000);
        assert!((control.snapshot().applied_preamp_db + 7.0).abs() < 1e-6);
        assert_eq!(eq_source.wet, 1.0);
        assert!(eq_source.next().is_some());
    }

    #[test]
    fn eq_control_set_eq_only_uses_enabled_and_bands() {
        let control = EqControl::new();
        assert_eq!(control.snapshot(), EqSnapshot::default());
        let mut eq = EqSettings {
            enabled: true,
            preset: "rock".into(),
            bands: BandGains([1.0, -2.0, 0.5, 0.0, 0.0, 3.5, 0.0, 0.0, 0.0, 0.0]),
            custom_presets: vec![CustomPreset {
                id: 1,
                name: None,
                bands: BandGains([6.0; BAND_COUNT]),
            }],
            next_custom_id: 2,
        };
        control.set_eq(&eq);
        let (enabled, gains) = control.control_params();
        assert!(enabled);
        for (index, expected) in eq.bands.0.iter().enumerate() {
            assert!((gains[index] - *expected).abs() < 1e-6, "band {index}");
        }
        eq.preset = "flat".into();
        eq.custom_presets.clear();
        control.set_eq(&eq);
        let (enabled, gains_again) = control.control_params();
        assert!(enabled);
        assert_eq!(gains, gains_again);
        control.set_params(
            true,
            &BandGains([
                12.3,
                -12.3,
                0.25,
                -0.25,
                0.75,
                -0.75,
                f32::NAN,
                f32::INFINITY,
                -0.0,
                11.9,
            ]),
        );
        let (_, gains) = control.control_params();
        let expected: [f32; BAND_COUNT] = [12.0, -12.0, 0.5, -0.5, 1.0, -1.0, 0.0, 0.0, 0.0, 12.0];
        for (index, value) in expected.iter().enumerate() {
            assert!(
                (gains[index] - *value).abs() < 1e-6,
                "band {index}: {}",
                gains[index]
            );
        }
        control.set_params(
            true,
            &BandGains([1e30, -1e30, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
        );
        let (_, gains) = control.control_params();
        assert_eq!(gains[0], 12.0, "超大有限增益应钳到 +12 dB 而不是溢出");
        assert_eq!(gains[1], -12.0, "超小有限增益应钳到 -12 dB 而不是溢出");
    }

    #[test]
    fn eq_control_set_eq_is_atomic_across_threads() {
        let control = Arc::new(EqControl::new());
        let high = BandGains([12.0; BAND_COUNT]);
        let low = BandGains([-12.0; BAND_COUNT]);
        control.set_params(true, &high);
        let writer = control.clone();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_writer = done.clone();
        let handle = std::thread::spawn(move || {
            for index in 0..10_000 {
                let bands = if index % 2 == 0 { high } else { low };
                writer.set_params(true, &bands);
            }
            done_writer.store(true, Ordering::Release);
        });
        loop {
            let (enabled, gains) = control.control_params();
            assert!(enabled);
            let all_high = gains.iter().all(|gain| (*gain - 12.0).abs() < 1e-6);
            let all_low = gains.iter().all(|gain| (*gain + 12.0).abs() < 1e-6);
            assert!(all_high || all_low, "读到撕裂参数：{gains:?}");
            if done.load(Ordering::Acquire) {
                break;
            }
        }
        handle.join().unwrap();
    }

    #[test]
    fn eq_control_generation_prevents_stale_readback() {
        let control = Arc::new(EqControl::new());
        let rock = EqSettings {
            enabled: true,
            bands: builtin_preset("rock").unwrap().bands,
            ..EqSettings::default()
        };
        control.set_eq(&rock);
        let source1 = EqSource::new(samples_source(vec![0.0; 64], 1, 48_000), control.clone());
        let gen1 = source1.generation;
        let snap1 = control.snapshot();
        assert_eq!(snap1.decoder_sample_rate, 48_000);
        assert!((snap1.applied_preamp_db + 3.9).abs() < 1e-6);

        let pop = EqSettings {
            enabled: true,
            bands: builtin_preset("pop").unwrap().bands,
            ..EqSettings::default()
        };
        control.set_eq(&pop);
        let source2 = EqSource::new(samples_source(vec![0.0; 64], 1, 44_100), control.clone());
        let gen2 = source2.generation;
        assert!(gen2 > gen1);
        let snap2 = control.snapshot();
        assert_eq!(snap2.decoder_sample_rate, 44_100);
        assert!((snap2.applied_preamp_db + 2.7).abs() < 1e-6);

        control.publish_readback(gen1, -99.0, 8_000);
        assert_eq!(control.snapshot(), snap2, "旧 generation 不得覆盖新回读");

        control.clear_decoder_rate();
        let cleared = control.snapshot();
        assert_eq!(cleared.decoder_sample_rate, 0);
        assert_eq!(cleared.applied_preamp_db, snap2.applied_preamp_db);
        control.publish_readback(gen2, -99.0, 8_000);
        assert_eq!(
            control.snapshot(),
            cleared,
            "清零后旧 generation 不得把采样率写回来"
        );
        drop(source1);
        drop(source2);
    }

    #[test]
    fn eq_source_is_send_and_static() {
        fn assert_send_static<T: Send + 'static>() {}
        assert_send_static::<EqSource<rodio::buffer::SamplesBuffer>>();
        assert_send_static::<EqControl>();
    }

    #[test]
    fn eq_source_caches_control_between_blocks() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let input = sine_buffer(48_000, 1, 256, 1000.0, 0.1);
        let mut source = EqSource::new(samples_source(input, 1, 48_000), control.clone());
        let initial = source.last_control;
        assert_ne!(initial, u64::MAX, "构造时应记录当前控制块");
        let _: Vec<f32> = source.by_ref().take(64).collect();
        assert_eq!(source.last_control, initial, "控制块没变时不应重算");
        control.set_params(
            true,
            &BandGains([0.0, 0.0, 0.0, 0.0, 0.0, -6.0, 0.0, 0.0, 0.0, 0.0]),
        );
        let _: Vec<f32> = source.by_ref().take(64).collect();
        assert_ne!(source.last_control, initial, "控制块变化后应更新缓存");
    }

    #[test]
    fn eq_source_realtime_param_change_keeps_state_and_ramps() {
        let control = control_with(true, [0.0, 0.0, 0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0, 0.0]);
        let input = sine_buffer(48_000, 1, 9_600, 1000.0, 0.05);
        let mut source = EqSource::new(samples_source(input, 1, 48_000), control.clone());
        let _: Vec<f32> = source.by_ref().take(4_800).collect();
        assert!(source.filters.iter().any(|value| *value != 0.0));
        control.set_params(
            true,
            &BandGains([0.0, 0.0, 0.0, 0.0, 0.0, -6.0, 0.0, 0.0, 0.0, 0.0]),
        );
        let transition: Vec<f32> = source.by_ref().take(2_400).collect();
        assert!(
            source.filters.iter().any(|value| *value != 0.0),
            "实时改参不应清滤波器状态"
        );
        assert!(transition.iter().all(|sample| sample.is_finite()));
        assert!(
            (control.snapshot().applied_preamp_db + 1.0).abs() < 1e-6,
            "切到 -6 dB 后自动前级应为 -1.0"
        );
        let tail = &transition[transition.len() - 480..];
        let tail_rms = rms(tail.iter().copied());
        let expected = 0.05 / 2.0f64.sqrt() * 10f64.powf(-7.0 / 20.0);
        assert!(
            (tail_rms - expected).abs() < 0.005,
            "ramp 后应接近新目标：{tail_rms} vs {expected}"
        );
    }
}
