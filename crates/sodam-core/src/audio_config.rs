//! 音频输出的用户选择与环境变量覆盖。
//!
//! 设置页改动会立即重建输出并从原位置续播：新流打开成功后再停旧流，避免
//! 切换采样率或后端时产生爆音、无声窗口。环境变量仍保留最高优先级，方便部署时钉死行为。

use std::sync::{
    atomic::{AtomicU32, Ordering},
    RwLock,
};

#[cfg(all(target_os = "linux", not(feature = "pipewire")))]
use crate::log_outlet::{log_event, LogLevel, LogTopic};

pub const DEFAULT_BACKEND: &str = "auto";
pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;
pub const SUPPORTED_RATES: [u32; 4] = [44_100, 48_000, 96_000, 192_000];

pub fn default_backend() -> String {
    DEFAULT_BACKEND.to_string()
}

pub fn default_sample_rate() -> u32 {
    DEFAULT_SAMPLE_RATE
}

const ENV_BACKEND: &str = "SODAM_AUDIO_BACKEND";
const ENV_RATE: &str = "SODAM_AUDIO_RATE";

static BACKEND: RwLock<String> = RwLock::new(String::new());
static SAMPLE_RATE: AtomicU32 = AtomicU32::new(DEFAULT_SAMPLE_RATE);
#[cfg(all(target_os = "linux", not(feature = "pipewire")))]
static FEATURE_DISABLED_WARNED: std::sync::Once = std::sync::Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendChoice {
    Auto,
    PipeWire,
    Alsa,
}

/// 应用环境变量覆盖并写入开流侧全局状态；不碰配置文件字段。
fn store(backend: &str, sample_rate: u32) {
    // `SODAM_AUDIO_BACKEND` 只在 Linux 参与开流；其它平台保留配置文件原值，
    // 避免环境变量把隐藏字段改写到 config.json。
    let backend = if cfg!(target_os = "linux") {
        env_backend_override()
            .map(|choice| choice.as_key().to_string())
            .unwrap_or_else(|| backend.to_string())
    } else {
        backend.to_string()
    };
    let rate = env_rate_override().unwrap_or(sample_rate);
    if let Ok(mut slot) = BACKEND.write() {
        *slot = backend;
    }
    SAMPLE_RATE.store(rate, Ordering::SeqCst);
}

/// 归一用户配置字段并应用开流侧配置；启动、热重载、设置页回写共用。
pub fn apply(backend: &mut String, sample_rate: &mut u32) {
    let (normalized_backend, normalized_rate) = normalize(backend, *sample_rate);
    *backend = normalized_backend;
    *sample_rate = normalized_rate;
    store(backend, *sample_rate);
}

/// 归一用户配置字段（不读环境变量）；`apply` 使用。
pub fn normalize(backend: &str, sample_rate: u32) -> (String, u32) {
    (
        parse_backend(Some(backend)).as_key().to_string(),
        normalize_rate(sample_rate),
    )
}

/// 当前构建没有 PipeWire 特性时，Linux 上设置任何后端都等同于 ALSA。
pub fn backend() -> BackendChoice {
    #[cfg(all(target_os = "linux", not(feature = "pipewire")))]
    {
        if stored_backend() != BackendChoice::Alsa {
            FEATURE_DISABLED_WARNED.call_once(|| {
                log_event(
                    LogLevel::Warn,
                    LogTopic::Audio,
                    "pipewire_feature_disabled",
                    &[],
                );
            });
        }
        BackendChoice::Alsa
    }
    #[cfg(not(all(target_os = "linux", not(feature = "pipewire"))))]
    stored_backend()
}

pub fn sample_rate() -> u32 {
    env_rate_override().unwrap_or_else(configured_rate)
}

fn stored_backend() -> BackendChoice {
    if cfg!(target_os = "linux") {
        if let Some(choice) = env_backend_override() {
            return choice;
        }
    }
    BACKEND
        .read()
        .map(|slot| parse_backend(Some(slot.as_str())))
        .unwrap_or(BackendChoice::Auto)
}

/// 只有明确、合法的环境变量才算覆盖；`auto`/空串/非法值不应让设置页失效。
pub fn env_backend_override() -> Option<BackendChoice> {
    let value = std::env::var(ENV_BACKEND).ok()?;
    match parse_backend(Some(&value)) {
        // `auto` 等同于没有覆盖，让设置页保存的用户选择继续有效。
        BackendChoice::Auto => None,
        choice => Some(choice),
    }
}

pub fn env_rate_override() -> Option<u32> {
    let value = std::env::var(ENV_RATE).ok()?;
    parse_supported_rate(value.trim())
}

pub fn parse_backend(value: Option<&str>) -> BackendChoice {
    match value
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "alsa" => BackendChoice::Alsa,
        "pipewire" => BackendChoice::PipeWire,
        _ => BackendChoice::Auto,
    }
}

pub fn is_known_backend(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.eq_ignore_ascii_case(DEFAULT_BACKEND)
        || matches!(
            parse_backend(Some(trimmed)),
            BackendChoice::PipeWire | BackendChoice::Alsa
        )
}

impl BackendChoice {
    pub fn as_key(self) -> &'static str {
        match self {
            Self::Auto => DEFAULT_BACKEND,
            Self::PipeWire => "pipewire",
            Self::Alsa => "alsa",
        }
    }
}

fn parse_supported_rate(value: &str) -> Option<u32> {
    if value.is_empty() || value.eq_ignore_ascii_case("auto") {
        return None;
    }
    value
        .parse::<u32>()
        .ok()
        .filter(|rate| SUPPORTED_RATES.contains(rate))
}

fn configured_rate() -> u32 {
    SAMPLE_RATE.load(Ordering::SeqCst)
}

fn normalize_rate(rate: u32) -> u32 {
    if SUPPORTED_RATES.contains(&rate) {
        rate
    } else {
        DEFAULT_SAMPLE_RATE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_values_are_conservative() {
        assert_eq!(parse_backend(None), BackendChoice::Auto);
        assert_eq!(parse_backend(Some("auto")), BackendChoice::Auto);
        assert_eq!(parse_backend(Some(" ALSA ")), BackendChoice::Alsa);
        assert_eq!(parse_backend(Some("pipewire")), BackendChoice::PipeWire);
        assert_eq!(parse_backend(Some("unknown")), BackendChoice::Auto);
    }

    #[test]
    fn rate_values_are_conservative() {
        assert_eq!(normalize_rate(96_000), 96_000);
        assert_eq!(normalize_rate(19_199), DEFAULT_SAMPLE_RATE);
        assert_eq!(parse_supported_rate("192000"), Some(192_000));
        assert_eq!(parse_supported_rate("99999"), None);
        assert_eq!(parse_supported_rate("auto"), None);
    }

    #[test]
    fn normalize_config_fields() {
        assert_eq!(
            normalize("  PipeWire ", 12_345),
            ("pipewire".to_string(), DEFAULT_SAMPLE_RATE)
        );
        assert_eq!(normalize("bogus", 44_100), ("auto".to_string(), 44_100));
    }

    fn apply_fields(backend: &str, rate: u32) -> (String, u32) {
        let mut backend = backend.to_string();
        let mut rate = rate;
        apply(&mut backend, &mut rate);
        (backend, rate)
    }

    #[test]
    fn apply_keeps_config_backend_with_auto_env() {
        let _lock = crate::env_test_lock();
        let _backend = crate::EnvGuard::set("SODAM_AUDIO_BACKEND", std::ffi::OsStr::new("auto"));
        let _rate = crate::EnvGuard::set("SODAM_AUDIO_RATE", std::ffi::OsStr::new("auto"));
        apply_fields("pipewire", 96_000);
        #[cfg(any(not(target_os = "linux"), feature = "pipewire"))]
        assert_eq!(backend(), BackendChoice::PipeWire);
        assert_eq!(sample_rate(), 96_000);
    }

    #[test]
    fn apply_env_overrides_valid_rate() {
        let _lock = crate::env_test_lock();
        let _backend = crate::EnvGuard::set("SODAM_AUDIO_BACKEND", std::ffi::OsStr::new("auto"));
        let _rate = crate::EnvGuard::set("SODAM_AUDIO_RATE", std::ffi::OsStr::new("96000"));
        apply_fields("pipewire", 44_100);
        assert_eq!(sample_rate(), 96_000);
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    fn apply_env_overrides_backend_on_linux() {
        let _lock = crate::env_test_lock();
        let _backend = crate::EnvGuard::set("SODAM_AUDIO_BACKEND", std::ffi::OsStr::new("alsa"));
        let _rate = crate::EnvGuard::set("SODAM_AUDIO_RATE", std::ffi::OsStr::new("auto"));
        apply_fields("pipewire", 44_100);
        assert_eq!(backend(), BackendChoice::Alsa);
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    fn apply_keeps_env_override_out_of_settings() {
        let _lock = crate::env_test_lock();
        let _backend = crate::EnvGuard::set("SODAM_AUDIO_BACKEND", std::ffi::OsStr::new("alsa"));
        let _rate = crate::EnvGuard::set("SODAM_AUDIO_RATE", std::ffi::OsStr::new("auto"));
        let (backend, rate) = apply_fields("pipewire", 44_100);
        assert_eq!(backend, "pipewire");
        assert_eq!(rate, 44_100);
        assert_eq!(super::backend(), BackendChoice::Alsa);
    }

    #[test]
    fn apply_ignores_invalid_env() {
        let _lock = crate::env_test_lock();
        let _backend = crate::EnvGuard::set("SODAM_AUDIO_BACKEND", std::ffi::OsStr::new("bogus"));
        let _rate = crate::EnvGuard::set("SODAM_AUDIO_RATE", std::ffi::OsStr::new("99999"));
        apply_fields("pipewire", 44_100);
        #[cfg(any(not(target_os = "linux"), feature = "pipewire"))]
        assert_eq!(backend(), BackendChoice::PipeWire);
        assert_eq!(sample_rate(), 44_100);
    }
}
