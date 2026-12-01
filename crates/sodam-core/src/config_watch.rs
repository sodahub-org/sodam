//! 配置文件热重载的状态机：指纹轮询 + 防抖 + 自写过滤（#185）。
//!
//! 纯逻辑、可单独测试：读文件与解析都在 [`ReloadTracker::poll`] 里完成，
//! UI 侧应放到后台线程调用，拿到事件回 UI 线程应用。
//!
//! 防抖要处理的正是外部编辑器的「先截断再写入」：截断态解析失败不报错，
//! 等文件稳定且能解析了才应用；稳定损坏（改完放在那不动）才提示一次。

use crate::config::{EnvCookieFill, LoadOutcome, Settings};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

/// 文件指纹：修改时间 + 长度。截断再写全会同时变化，足够识别「变过了」。
pub type Fingerprint = (SystemTime, u64);

/// 解析成功后，指纹保持不变的这段时间才应用——跨过编辑器的写入过程。
const APPLY_AFTER: Duration = Duration::from_millis(600);
/// 指纹稳定且持续解析失败超过这段时间，才当作「真的坏了」提示一次。
const CORRUPT_AFTER: Duration = Duration::from_secs(3);

/// 一次轮询的结论，UI 侧按此处理。
#[derive(Debug)]
pub enum ReloadEvent {
    /// 无事发生（没变化 / 自己写的 / 防抖中 / 已提示过）。
    Quiet,
    /// 文件变了、解析成功且与内存不同：应用这份新设置（已迁移、已钳制）。
    ///
    /// `fingerprint` 随事件带回去，由 UI 在**真正应用之后**确认（见
    /// [`Self::acknowledge`]）：应用被本地并发改动顶掉时，不确认指纹，
    /// 下一轮会用新快照重新比较，外部改动不会被吞掉。
    Apply {
        settings: Box<Settings>,
        fingerprint: Fingerprint,
    },
    /// 文件变了、解析成功但内容与应用内一致：不提示、不回写。
    Unchanged,
    /// 文件稳定损坏：提示一次（内存设置不动，文件不覆盖）。
    Corrupt(String),
}

/// 读一次文件指纹。启动加载在读盘前取一次，作为热重载基线与回写保护（#191）。
pub(crate) fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

#[derive(Default)]
struct PendingChange {
    /// 防抖针对的那次变化。
    fingerprint: Option<Fingerprint>,
    /// 第一次看到这个指纹的时刻。
    first_seen: Option<Instant>,
    /// 第一次解析成功的时刻（指纹不变跨过 [`APPLY_AFTER`] 才应用）。
    good_since: Option<Instant>,
    /// 已经为这个指纹报过损坏提示（同一来源只提示一条）。
    corrupt_reported: bool,
}

/// 热重载状态机。跨线程共享时包在 `Arc<Mutex<>>` 里。
#[derive(Default)]
pub struct ReloadTracker {
    /// 上次确认过的指纹（`None` = 文件不存在）。自写命中时会把基线推进到写盘指纹
    /// 并清空 pending（见 [`Self::poll`] 的认领分支）；窗口外未命中则按内容比较收尾，
    /// 一致时按 `Unchanged` 推进到这里。
    seen: Option<Fingerprint>,
    pending: PendingChange,
}

impl ReloadTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// 把某个时刻的文件状态当作已确认基线（启动加载完成后调用）。
    pub fn acknowledge(&mut self, fingerprint: Option<Fingerprint>) {
        self.seen = fingerprint;
        self.pending = PendingChange::default();
    }

    /// 轮询一次。读盘与解析都在本调用线程完成。
    ///
    /// `self_write` 由调用方传入 [`crate::config::recent_self_write`]：窗口期内
    /// 是应用自己刚写盘后盘上那份文件的指纹，窗口外是 `None`。测试可注入固定值，
    /// 避免并行测试互相干扰。
    ///
    /// `cookie_fill` 由调用方决定：用户在界面上显式登出后传
    /// [`EnvCookieFill::Skip`]，本次运行里不再用 `SODA_COOKIE` 把身份补回来（#192）；
    /// 其余字段照常补。
    pub fn poll(
        &mut self,
        path: &Path,
        current: &Settings,
        now: Instant,
        self_write: Option<Fingerprint>,
        cookie_fill: EnvCookieFill,
    ) -> ReloadEvent {
        let observed = fingerprint(path);
        // 应用自己刚写的这份文件：认领它，把已确认基线推到这份指纹，然后安静返回。
        // 拖音量这类「内存改了、文件还是上次写的」组合，只要窗口内把盘上这份认掉，
        // 已确认基线就停在这里，之后内存再怎么变也不会把旧文件当成外部改动重放、
        // 回滚，或者弹「配置文件已更新」（#378）。写盘失败同样走这里兜住。
        if let Some(written) = self_write {
            if observed == Some(written) {
                self.acknowledge(Some(written));
                return ReloadEvent::Quiet;
            }
        }
        if observed == self.seen {
            return ReloadEvent::Quiet;
        }
        let Some(observed) = observed else {
            // 文件被外部删掉：不动内存设置，等它回来再重载。
            self.acknowledge(None);
            return ReloadEvent::Quiet;
        };
        // 指纹变了：进入（或延续）这次变化的防抖。
        if self.pending.fingerprint != Some(observed) {
            self.pending = PendingChange {
                fingerprint: Some(observed),
                first_seen: Some(now),
                good_since: None,
                corrupt_reported: false,
            };
        }

        match Settings::try_load_from(path) {
            LoadOutcome::Corrupt { error } => {
                // 读取内容前后文件可能又被写（编辑器第二次落盘）：对不上就重开防抖，
                // 不拿旧的稳定时间给新内容背书。
                if fingerprint(path) != Some(observed) {
                    self.pending = PendingChange {
                        fingerprint: Some(observed),
                        first_seen: Some(now),
                        good_since: None,
                        corrupt_reported: false,
                    };
                    return ReloadEvent::Quiet;
                }
                let first_seen = self.pending.first_seen.unwrap_or(now);
                let stable = now.duration_since(first_seen) >= CORRUPT_AFTER;
                if stable && !self.pending.corrupt_reported {
                    self.pending.corrupt_reported = true;
                    return ReloadEvent::Corrupt(error);
                }
                ReloadEvent::Quiet
            }
            LoadOutcome::NotFound(_) => {
                // metadata 时还在、读取时已被删：不能把默认值当外部配置应用，
                // 否则一次删除竞争就会把音量/主题/凭据全部重置。
                self.pending = PendingChange::default();
                ReloadEvent::Quiet
            }
            LoadOutcome::Loaded { settings, .. } => {
                // 读取内容前后文件可能又被写：对不上就重开防抖，新内容要重新等稳定。
                if fingerprint(path) != Some(observed) {
                    self.pending = PendingChange {
                        fingerprint: Some(observed),
                        first_seen: Some(now),
                        good_since: None,
                        corrupt_reported: false,
                    };
                    return ReloadEvent::Quiet;
                }
                // 每次外部重载后重新补环境变量，优先级与启动时一致（#185）；
                // 显式登出后只跳过 Cookie（#192）。签名服务的 env 补全只在
                // 内存生效且只流向 env 指向的服务（见 Settings::apply_signer_env）。
                // 这里故意不做 ensure_login_device：文件没带设备身份时不能在轮询里
                // 现生成一份（会悄悄轮换身份），交给应用侧沿用当前身份。
                let mut settings = settings.fill_empty_from_env(cookie_fill);
                settings.apply_signer_env();
                // 第一次解析成功只记账：等指纹稳定跨过 APPLY_AFTER 再应用，
                // 编辑器「截断 → 写全」的中间态不会被当成损坏，也不会应用半份。
                let good_since = *self.pending.good_since.get_or_insert(now);
                if now.duration_since(good_since) < APPLY_AFTER {
                    return ReloadEvent::Quiet;
                }
                if settings == *current {
                    self.acknowledge(Some(observed));
                    ReloadEvent::Unchanged
                } else {
                    // 应用与否由 UI 决定（轮询往返期间本地可能又有改动）；
                    // 指纹不在这里确认，避免被丢弃的外部改动从此无人处理。
                    ReloadEvent::Apply {
                        settings: Box::new(settings),
                        fingerprint: observed,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 外部改动（内容与内存不同）：防抖窗口过后应用一次。
    #[test]
    fn external_change_applies_after_stability_window() {
        let _serial = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut tracker = ReloadTracker::new();
        let mut current = Settings::default();
        // #321：与真实加载路径一致——读进来的配置都经过签名服务列表归一化。
        current.normalize_signers();
        let now = Instant::now();

        // 没有文件：安静。
        assert!(matches!(
            tracker.poll(&path, &current, now, None, EnvCookieFill::Allow),
            ReloadEvent::Quiet
        ));

        std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
        // 第一次看到变化：只进入防抖，不立刻应用。
        assert!(matches!(
            tracker.poll(&path, &current, now, None, EnvCookieFill::Allow),
            ReloadEvent::Quiet
        ));

        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        match tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow) {
            ReloadEvent::Apply { settings, .. } => assert_eq!(settings.theme, "dark"),
            other => panic!("稳定后应应用新内容，实际 {other:?}"),
        }
        // Apply 不在 watcher 里确认指纹（UI 应用后才确认）：模拟 UI 侧确认，
        // 未确认前轮询会重复报 Apply，避免被丢弃的外部改动从此无人处理。
        tracker.acknowledge(fingerprint(&path));
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet
        ));
    }

    /// 内容与应用内一致：不提示、不应用（编辑器回存同一份内容不打扰用户）。
    #[test]
    fn identical_content_settles_silently() {
        let _serial = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut current = Settings::default();
        // #321：与真实加载路径一致——读进来的配置都经过签名服务列表归一化。
        current.normalize_signers();
        std::fs::write(&path, serde_json::to_string(&current).unwrap()).unwrap();
        let mut tracker = ReloadTracker::new();

        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet
        ));
        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Unchanged
        ));
    }

    /// 应用自己刚写出的文件：窗口内看到同一份指纹就直接认领、推进已确认基线，
    /// 之后一直安静——不等内容比较，也不触发防抖（#378）。
    #[test]
    fn self_write_fingerprint_is_claimed_and_stays_quiet() {
        let _serial = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut current = Settings::default();
        // #321：与真实加载路径一致——读进来的配置都经过签名服务列表归一化。
        current.normalize_signers();
        std::fs::write(&path, serde_json::to_string(&current).unwrap()).unwrap();
        let written = fingerprint(&path);
        let mut tracker = ReloadTracker::new();

        // 窗口内：与写盘后盘上指纹一致，直接认领，安静返回（不进防抖）。
        assert!(matches!(
            tracker.poll(
                &path,
                &current,
                Instant::now(),
                written,
                EnvCookieFill::Allow
            ),
            ReloadEvent::Quiet
        ));
        // 认领之后窗口过了也保持安静：已确认基线就是这份指纹。
        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet
        ));
    }

    /// #378 回归：写盘后内存又变了（拖音量），盘上还是上次写的旧文件。
    /// 窗口内认领旧文件之后，内存再怎么领先文件，也不能把旧文件当外部改动重放。
    #[test]
    fn self_write_then_memory_moves_forward_is_not_reapplied() {
        let _serial = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // 盘上写的是音量 0.5 那一份。
        let mut on_disk = Settings::default();
        on_disk.normalize_signers();
        on_disk.set_volume(0.5);
        std::fs::write(&path, serde_json::to_string(&on_disk).unwrap()).unwrap();
        let written = fingerprint(&path);

        let mut tracker = ReloadTracker::new();
        // 应用自己写盘、窗口内轮询：认领这份旧文件，基线停在 0.5。
        assert!(matches!(
            tracker.poll(
                &path,
                &on_disk,
                Instant::now(),
                written,
                EnvCookieFill::Allow
            ),
            ReloadEvent::Quiet
        ));
        // 用户开始拖音量：内存变成 0.8，文件还是 0.5（故意延后写盘）。
        let mut in_memory = on_disk.clone();
        in_memory.set_volume(0.8);
        // 窗口过后轮询：盘上没变，基线也没变，必须安静，不能 Apply 回滚成 0.5。
        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        assert!(matches!(
            tracker.poll(
                &path,
                &in_memory,
                Instant::now(),
                None,
                EnvCookieFill::Allow
            ),
            ReloadEvent::Quiet
        ));
    }

    /// #378：写盘失败时内存已是新值、盘上还是旧文件。失败路径也会把盘上这份
    /// 指纹登记成自写，所以轮询看到它应当认领、安静返回，不把内存回滚成旧值。
    #[test]
    fn failed_write_does_not_roll_back_newer_in_memory_settings() {
        let _serial = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // 盘上停在旧值 0.4。
        let mut on_disk = Settings::default();
        on_disk.normalize_signers();
        on_disk.set_volume(0.4);
        std::fs::write(&path, serde_json::to_string(&on_disk).unwrap()).unwrap();
        let disk_fp = fingerprint(&path);
        // 内存已经被用户改成 0.9，但这次写盘失败了（文件没动）。
        let mut in_memory = on_disk.clone();
        in_memory.set_volume(0.9);

        let mut tracker = ReloadTracker::new();
        // 失败路径登记的是盘上旧指纹；轮询命中它就认领，安静，不回滚内存。
        assert!(matches!(
            tracker.poll(
                &path,
                &in_memory,
                Instant::now(),
                disk_fp,
                EnvCookieFill::Allow
            ),
            ReloadEvent::Quiet
        ));
    }

    /// 认领自己的写盘之后，外部对文件的改动仍然照常重载并应用（#185 语义不变）。
    #[test]
    fn external_change_still_applies_after_a_self_write() {
        let _serial = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut current = Settings::default();
        current.normalize_signers();
        std::fs::write(&path, serde_json::to_string(&current).unwrap()).unwrap();
        let written = fingerprint(&path);
        let mut tracker = ReloadTracker::new();
        // 先认领自己写的那份。
        assert!(matches!(
            tracker.poll(
                &path,
                &current,
                Instant::now(),
                written,
                EnvCookieFill::Allow
            ),
            ReloadEvent::Quiet
        ));
        // 外部编辑器改成 dark。
        std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
        // 窗口内即便还传着上次自写指纹，新指纹对不上，不会被误认领。
        assert!(matches!(
            tracker.poll(
                &path,
                &current,
                Instant::now(),
                written,
                EnvCookieFill::Allow
            ),
            ReloadEvent::Quiet
        ));
        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        match tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow) {
            ReloadEvent::Apply { settings, .. } => assert_eq!(settings.theme, "dark"),
            other => panic!("外部改动稳定后应应用，实际 {other:?}"),
        }
    }

    /// 编辑器「先截断再写全」：截断态解析失败不报损坏，写全后照常应用。
    #[test]
    fn truncated_then_full_write_is_not_treated_as_corrupt() {
        let _serial = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut current = Settings::default();
        // #321：与真实加载路径一致——读进来的配置都经过签名服务列表归一化。
        current.normalize_signers();
        let mut tracker = ReloadTracker::new();

        std::fs::write(&path, r#"{"theme":"dar"#).unwrap();
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet,
        ));
        std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet,
        ));

        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        match tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow) {
            ReloadEvent::Apply { settings, .. } => assert_eq!(settings.theme, "dark"),
            other => panic!("写全后应应用新内容，实际 {other:?}"),
        }
    }

    /// 稳定损坏：提示一次（不重复刷屏）；内存设置由上层保持，文件不动。
    #[test]
    fn stable_corruption_reports_once() {
        let _serial = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut current = Settings::default();
        // #321：与真实加载路径一致——读进来的配置都经过签名服务列表归一化。
        current.normalize_signers();
        let mut tracker = ReloadTracker::new();

        std::fs::write(&path, "{oops").unwrap();
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet,
        ));

        std::thread::sleep(CORRUPT_AFTER + Duration::from_millis(100));
        match tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow) {
            ReloadEvent::Corrupt(error) => assert!(error.contains("line"), "{error}"),
            other => panic!("稳定损坏应提示一次，实际 {other:?}"),
        }
        // 同一份坏文件不再重复提示。
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet
        ));
        // 用户修好之后照常应用。
        std::fs::write(&path, r#"{"theme":"light"}"#).unwrap();
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet,
        ));
        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        match tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow) {
            ReloadEvent::Apply { settings, .. } => assert_eq!(settings.theme, "light"),
            other => panic!("修好后应应用新内容，实际 {other:?}"),
        }
    }

    /// 文件被外部删掉：不动内存设置，等它回来再重载。
    #[test]
    fn missing_file_is_ignored_until_it_returns() {
        let _serial = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut current = Settings::default();
        // #321：与真实加载路径一致——读进来的配置都经过签名服务列表归一化。
        current.normalize_signers();
        let mut tracker = ReloadTracker::new();

        std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet
        ));
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet
        ));
        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        std::fs::write(&path, r#"{"theme":"light"}"#).unwrap();
        assert!(matches!(
            tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow),
            ReloadEvent::Quiet
        ));
        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        match tracker.poll(&path, &current, Instant::now(), None, EnvCookieFill::Allow) {
            ReloadEvent::Apply { settings, .. } => assert_eq!(settings.theme, "light"),
            other => panic!("文件回来后应应用新内容，实际 {other:?}"),
        }
    }

    /// 显式登出后（调用方传 `EnvCookieFill::Skip`）：同一份空 Cookie 文件
    /// 不会再被 `SODA_COOKIE` 补回身份；没有记号时照旧复活（#192）。
    #[test]
    fn env_cookie_opt_out_prevents_logout_resurrection() {
        /// 离开作用域时还原到设值前的状态（本机原本设过这个变量也不丢）。
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var(crate::config::ENV_COOKIE_KEY, value),
                    None => std::env::remove_var(crate::config::ENV_COOKIE_KEY),
                }
            }
        }

        let _serial = crate::env_test_lock();
        let _env = EnvGuard(std::env::var_os(crate::config::ENV_COOKIE_KEY));
        std::env::set_var(crate::config::ENV_COOKIE_KEY, "cookie-from-env");

        // 登出后的磁盘与内存：Cookie 都是空的。
        let mut current = Settings::default();
        // #321：与真实加载路径一致——读进来的配置都经过签名服务列表归一化。
        current.normalize_signers();
        let content = serde_json::to_string(&current).unwrap();

        // 记号置位：补全跳过 Cookie，与应用内一致，安静收尾，不会按「换身份」应用。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, &content).unwrap();
        let mut opted_out = ReloadTracker::new();
        assert!(matches!(
            opted_out.poll(&path, &current, Instant::now(), None, EnvCookieFill::Skip),
            ReloadEvent::Quiet
        ));
        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        assert!(matches!(
            opted_out.poll(&path, &current, Instant::now(), None, EnvCookieFill::Skip),
            ReloadEvent::Unchanged
        ));

        // 对照：没有记号时，同一份文件会被环境变量补回 Cookie 并应用。
        let other = tempfile::tempdir().unwrap();
        let other_path = other.path().join("config.json");
        std::fs::write(&other_path, &content).unwrap();
        let mut plain = ReloadTracker::new();
        assert!(matches!(
            plain.poll(
                &other_path,
                &current,
                Instant::now(),
                None,
                EnvCookieFill::Allow
            ),
            ReloadEvent::Quiet
        ));
        std::thread::sleep(APPLY_AFTER + Duration::from_millis(100));
        match plain.poll(
            &other_path,
            &current,
            Instant::now(),
            None,
            EnvCookieFill::Allow,
        ) {
            ReloadEvent::Apply { settings, .. } => {
                assert_eq!(settings.cookie, "cookie-from-env")
            }
            other => panic!("没有记号时应被环境变量补回身份，实际 {other:?}"),
        }
    }
}
