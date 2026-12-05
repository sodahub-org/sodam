//! 听歌模式「常用模式」的盘上快照。
//!
//! 存哪：`<缓存根>/scenes/<登录身份指纹>.json`，单文件整份覆盖。
//! 键是什么：登录 Cookie 的两路 FNV-1a 摘要。原值不落盘、不进日志，也不能拿来登录。
//! 多久算新鲜：6 小时。没满就进页直接用，满了先显示旧的再后台换新。
//! 什么时候删：内容不合格、整目录清理（登出、「清空缓存」）、格式版本对不上就不再用。
//!
//! 不用账号 id 做键：它要等 `/luna/pc/me` 回来才知道，而那条请求同样走签名服务，
//! 离线或签名慢的时候正好拿不到。Cookie 在本地配置里一直有，冷启动当场能算。
//!
//! 换 Cookie 但没走登出（重新扫码、环境变量变了）会留一份没人再读的旧文件，
//! 一份几 KB，下次「清空缓存」时一起删掉。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use crate::cache::{aged_out, identity_fingerprint, write_cache_file_atomic};
use crate::models::SceneItem;

/// 快照算新鲜多久。满这个时长后进页才值得再打一条签名请求。
/// 模式清单是官方运营的入口表，不是分钟级数据，别照抄推荐缓存那种短 TTL。
pub const SCENE_MODES_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// 一份清单实际只有几 KB；上限只挡坏文件，不参与正常判定。
const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024;
/// 缓存根下与 `audio/`、`covers/` 同级的目录。
const SCENE_MODES_DIR: &str = "scenes";
/// 文件格式版本：字段变了就换号，老文件当没命中，不做迁移。
const SNAPSHOT_VERSION: u32 = 1;
/// 文件名里的分域盐：与不可播探测等其它身份指纹互不串。
const FINGERPRINT_DOMAIN: &str = "sodam-scene-modes-v1";
/// 落盘与整目录清理互斥：清理会走到同步的登出代码里，不能和写盘交叉。
static SNAPSHOT_WRITE_LOCK: Mutex<()> = Mutex::new(());
/// 清理代数：登出/清缓存每清一次加一，早先排队的写盘看到变化就不再落盘。
///
/// 光有锁不够：一次「登出前排队、登出后才开始跑」的写盘会在清理之后把文件
/// 重新写回来。代数在锁里比一次，才能保证「清理完成之后不会再有那次写」。
static SNAPSHOT_GENERATION: AtomicU64 = AtomicU64::new(0);

/// 此刻的清理代数。排一次写盘时记下它，落盘前再对一次。
pub fn generation() -> u64 {
    SNAPSHOT_GENERATION.load(Ordering::Acquire)
}

fn lock_writes() -> std::sync::MutexGuard<'static, ()> {
    SNAPSHOT_WRITE_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

/// 读盘的三种结论：命中且新、命中但旧、没命中。
#[derive(Debug, PartialEq)]
pub enum SceneModesLoad {
    /// 盘上命中且没满 [`SCENE_MODES_TTL`]：直接显示，这一轮不必出网。
    Fresh(Vec<SceneItem>),
    /// 盘上命中但过期了：先把旧清单挂出来，这一轮接着出网。
    Stale(Vec<SceneItem>),
    /// 没命中（没成功写过、或内容过不了门槛）：直接出网。
    Missing,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SnapshotFile {
    version: u32,
    scenes: Vec<SceneItem>,
}

/// 只用来先看一眼版本号：新版本改了 `scenes` 的形状时，全量解析会失败，
/// 但版本号本身总是这个结构里的第一个字段（serde 默认忽略多余字段）。
#[derive(serde::Deserialize)]
struct SnapshotVersion {
    version: u32,
}

/// 读快照：登录身份空着（未登录）就当没命中，绝不猜。
pub fn load_scene_modes(login_key: &str) -> SceneModesLoad {
    load_scene_modes_in(&crate::cache::root_dir(), login_key)
}

fn load_scene_modes_in(root: &Path, login_key: &str) -> SceneModesLoad {
    let Some(path) = scene_modes_path_in(root, login_key) else {
        return SceneModesLoad::Missing;
    };
    let Some((scenes, modified)) = read_snapshot(&path) else {
        return SceneModesLoad::Missing;
    };
    if aged_out(modified, SCENE_MODES_TTL, SystemTime::now()) {
        SceneModesLoad::Stale(scenes)
    } else {
        SceneModesLoad::Fresh(scenes)
    }
}

/// 写快照：整份覆盖，成功这一下就是新的「拿到时刻」。
///
/// `scheduled_generation` 是排队时 [`generation`] 的值：期间清理过一次（登出、清空缓存），
/// 这次写就作废——不然它会把刚清掉的文件重新写回来。
pub fn save_scene_modes(
    login_key: &str,
    scenes: &[SceneItem],
    scheduled_generation: u64,
) -> std::io::Result<()> {
    let _guard = lock_writes();
    if generation() != scheduled_generation {
        return Ok(());
    }
    save_scene_modes_in(&crate::cache::root_dir(), login_key, scenes)
}

fn save_scene_modes_in(root: &Path, login_key: &str, scenes: &[SceneItem]) -> std::io::Result<()> {
    let Some(path) = scene_modes_path_in(root, login_key) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "登录身份缺失，快照不落盘",
        ));
    };
    let bytes = serde_json::to_vec(&SnapshotFile {
        version: SNAPSHOT_VERSION,
        scenes: scenes.to_vec(),
    })
    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_cache_file_atomic(&path, &bytes)
}

/// 删掉这台机器上所有账号的常用模式快照，返回这轮清空的账。
///
/// 登出时按整目录清，不按单个 Cookie 摘要找：登出流程走到清理那一步时 Cookie
/// 已经从内存里摘掉了，算不出键；而且留着的也只是缓存，删多一份的代价只是
/// 下次多等一条请求（#394）。
///
/// 走 [`crate::cache::clear_subdir`] 而不是自己枚举：`scenes` 要是指向别处的
/// 软链，自己删就成了删别人的树；被拒/读不全也要如实报给「清空缓存」。
pub fn remove_all_scene_modes() -> crate::cache::ClearReport {
    // 先换代再进锁：已经在排队的写盘要么在锁外被代数挡掉，
    // 要么在锁内已经写完、被这一轮清理一起删掉。
    SNAPSHOT_GENERATION.fetch_add(1, Ordering::AcqRel);
    let _guard = lock_writes();
    let dir = crate::cache::root_dir().join(SCENE_MODES_DIR);
    let report = crate::cache::clear_subdir(&dir);
    // 清完是空目录就收掉；删不掉不算问题，下次写入会直接用。
    let _ = std::fs::remove_dir(&dir);
    report
}

fn scene_modes_path_in(root: &Path, login_key: &str) -> Option<PathBuf> {
    let fingerprint = identity_fingerprint(FINGERPRINT_DOMAIN, login_key)?;
    Some(
        root.join(SCENE_MODES_DIR)
            .join(format!("{fingerprint}.json")),
    )
}

fn read_snapshot(path: &Path) -> Option<(Vec<SceneItem>, SystemTime)> {
    // 没成功写过是首次启动的正常状态，不记日志。
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() > MAX_SNAPSHOT_BYTES {
        let reason = if meta.len() == 0 { "empty" } else { "oversize" };
        reject(path, reason, None, &meta);
        return None;
    }
    let modified = match meta.modified() {
        Ok(modified) => modified,
        Err(err) => {
            let error = err.to_string();
            reject(path, "no_mtime", Some(error.as_str()), &meta);
            return None;
        }
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            let error = err.to_string();
            reject(path, "read_error", Some(error.as_str()), &meta);
            return None;
        }
    };
    let version: SnapshotVersion = match serde_json::from_slice(&bytes) {
        Ok(version) => version,
        Err(err) => {
            let error = err.to_string();
            reject(path, "parse_error", Some(error.as_str()), &meta);
            return None;
        }
    };
    if version.version != SNAPSHOT_VERSION {
        // 不删：可能是更新版本的程序写的，人家还要用。这次当没命中就行。
        // 必须只解析版本号：新版本一改字段形状，全量解析就先失败了，会误当坏文件删掉。
        crate::cache::log_rejected("scenes_modes_cache_rejected", "version", None);
        return None;
    }
    let parsed: SnapshotFile = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(err) => {
            let error = err.to_string();
            reject(path, "parse_error", Some(error.as_str()), &meta);
            return None;
        }
    };
    if parsed.scenes.is_empty()
        || parsed
            .scenes
            .iter()
            .any(|scene| scene.text.trim().is_empty() || scene.sub_queue_type.trim().is_empty())
    {
        reject(path, "content", None, &meta);
        return None;
    }
    Some((parsed.scenes, modified))
}

/// 不合格的文件读一次就删：留着只会每次进页都读满再拒，白等一轮 IO。
///
/// 删之前和写者排同一把锁（`write_cache_file_atomic` 用的就是它），锁内再确认
/// 还是刚才读到的那一份：期间被换掉的新文件不能算在它头上。
fn reject(path: &Path, reason: &str, error: Option<&str>, seen: &std::fs::Metadata) {
    crate::cache::log_rejected("scenes_modes_cache_rejected", reason, error);
    let lock = crate::cache::download_lock(path);
    let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
    let same = std::fs::metadata(path)
        .map(|now| now.len() == seen.len() && now.modified().ok() == seen.modified().ok())
        .unwrap_or(false);
    if same {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGIN: &str = "cookie-value-a";
    const OTHER_LOGIN: &str = "cookie-value-b";

    fn scenes() -> Vec<SceneItem> {
        vec![
            SceneItem {
                text: "熟悉模式".into(),
                entry_type: "scene_mode".into(),
                scene_mode_id: -1,
                sub_queue_type: "familiar".into(),
                cover: String::new(),
            },
            SceneItem {
                text: "专注".into(),
                entry_type: "scene_mode".into(),
                scene_mode_id: 7,
                sub_queue_type: "focus".into(),
                cover: "https://example.com/a.png".into(),
            },
        ]
    }

    /// 落一份快照，把 mtime 拨回 `age_seconds` 之前；0 表示保持写入时刻。
    fn stored(root: &Path, login_key: &str, scenes: &[SceneItem], age_seconds: u64) -> PathBuf {
        save_scene_modes_in(root, login_key, scenes).unwrap();
        let path = scene_modes_path_in(root, login_key).unwrap();
        if age_seconds != 0 {
            let backdated = SystemTime::now() - Duration::from_secs(age_seconds);
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(backdated)
                .unwrap();
        }
        path
    }

    #[test]
    fn saved_snapshot_round_trips_as_fresh() {
        let dir = tempfile::tempdir().unwrap();
        stored(dir.path(), LOGIN, &scenes(), 0);
        match load_scene_modes_in(dir.path(), LOGIN) {
            SceneModesLoad::Fresh(loaded) => assert_eq!(loaded, scenes()),
            other => panic!("应命中新鲜快照，实际 {other:?}"),
        }
    }

    #[test]
    fn aged_snapshot_comes_back_stale_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let ttl = SCENE_MODES_TTL.as_secs();
        stored(dir.path(), LOGIN, &scenes(), ttl + 60);
        match load_scene_modes_in(dir.path(), LOGIN) {
            SceneModesLoad::Stale(loaded) => assert_eq!(loaded, scenes()),
            other => panic!("过期快照还得能撑页面，实际 {other:?}"),
        }
    }

    #[test]
    fn different_logins_do_not_see_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = stored(dir.path(), LOGIN, &scenes(), 0);
        assert_eq!(
            load_scene_modes_in(dir.path(), OTHER_LOGIN),
            SceneModesLoad::Missing
        );
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(!name.contains(LOGIN), "文件名里不能出现原始登录凭据");
    }

    #[test]
    fn removing_all_clears_every_login() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::EnvGuard::set(crate::cache::CACHE_DIR_ENV_KEY, dir.path().as_os_str());
        save_scene_modes(LOGIN, &scenes(), generation()).unwrap();
        save_scene_modes(OTHER_LOGIN, &scenes(), generation()).unwrap();

        let report = remove_all_scene_modes();
        assert_eq!(report.removed, 2);
        assert!(!report.incomplete);
        assert_eq!(report.refused, 0);
        assert_eq!(load_scene_modes(LOGIN), SceneModesLoad::Missing);
        assert_eq!(load_scene_modes(OTHER_LOGIN), SceneModesLoad::Missing);

        // 再删一次不报错：登出流程重入不该炸。
        assert_eq!(remove_all_scene_modes().removed, 0);
    }

    /// 0 字节 / 超上限 / 版本对不上：前两种读一次就删，版本对不上的留给新版本用。
    #[test]
    fn unreadable_snapshots_are_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = stored(dir.path(), LOGIN, &scenes(), 0);

        std::fs::write(&path, b"").unwrap();
        assert_eq!(
            load_scene_modes_in(dir.path(), LOGIN),
            SceneModesLoad::Missing
        );
        assert!(!path.exists(), "0 字节的文件留着只会每次白读");

        std::fs::write(&path, vec![b'{'; MAX_SNAPSHOT_BYTES as usize + 1]).unwrap();
        assert_eq!(
            load_scene_modes_in(dir.path(), LOGIN),
            SceneModesLoad::Missing
        );
        assert!(!path.exists(), "超上限的文件不该反复读进内存");

        // 新版本写的文件：当没命中，但不删——人家还要用。
        save_scene_modes_in(dir.path(), LOGIN, &scenes()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("\"version\":1", "\"version\":2")).unwrap();
        assert_eq!(
            load_scene_modes_in(dir.path(), LOGIN),
            SceneModesLoad::Missing
        );
        assert!(path.exists(), "别的版本写的快照不能删");
    }

    #[test]
    fn broken_file_is_rejected_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = stored(dir.path(), LOGIN, &scenes(), 0);
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(
            load_scene_modes_in(dir.path(), LOGIN),
            SceneModesLoad::Missing
        );
        assert!(!path.exists(), "坏文件读一次就该清掉");
    }

    #[test]
    fn empty_or_contentless_lists_are_not_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        save_scene_modes_in(dir.path(), LOGIN, &[]).unwrap();
        assert_eq!(
            load_scene_modes_in(dir.path(), LOGIN),
            SceneModesLoad::Missing
        );

        let mut blank = scenes();
        blank[0].sub_queue_type = "  ".into();
        save_scene_modes_in(dir.path(), LOGIN, &blank).unwrap();
        assert_eq!(
            load_scene_modes_in(dir.path(), LOGIN),
            SceneModesLoad::Missing
        );
    }

    /// 登出前排队、登出后才跑起来的写盘：清理过一次就不再落盘（#394 review）。
    #[test]
    fn a_save_queued_before_removal_does_not_come_back() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::EnvGuard::set(crate::cache::CACHE_DIR_ENV_KEY, dir.path().as_os_str());

        let queued = generation();
        assert_eq!(remove_all_scene_modes().removed, 0);
        // 这里就是「登出后才开始跑的那次写」：代数对不上，一个字都不写。
        save_scene_modes(LOGIN, &scenes(), queued).unwrap();
        assert_eq!(load_scene_modes(LOGIN), SceneModesLoad::Missing);

        // 新代数下照常能写：清理不该把之后的正常保存一起挡掉。
        save_scene_modes(LOGIN, &scenes(), generation()).unwrap();
        assert!(matches!(load_scene_modes(LOGIN), SceneModesLoad::Fresh(..)));
    }

    #[test]
    fn blank_login_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(save_scene_modes_in(dir.path(), "  ", &scenes()).is_err());
        assert_eq!(load_scene_modes_in(dir.path(), ""), SceneModesLoad::Missing);
    }
}
