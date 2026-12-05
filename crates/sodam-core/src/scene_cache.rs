//! 听歌模式「常用模式」的账号级盘上快照（#394）。
//!
//! 冷启动第一次进听歌模式页要等两条签名请求，而模式清单本身变得很慢。这里把
//! 上次成功拿到的整份清单按账号落到缓存根下：进页先亮快照，过期了再后台换新。
//! shape 跟贡献者墙（#342）一致——单文件、mtime 就是「拿到时刻」、坏文件读一次
//! 就删，失败只影响这次换新，绝不碰已经能显示的内容。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::cache::{aged_out, identity_fingerprint, write_cache_file_atomic};
use crate::log_outlet::{log_event, LogLevel, LogTopic};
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

/// 读盘的三种结论：命中且新、命中但旧、没命中（#394）。
#[derive(Debug, PartialEq)]
pub enum SceneModesLoad {
    /// 盘上命中且没满 [`SCENE_MODES_TTL`]：直接显示，不必出网。
    Fresh(Vec<SceneItem>, SystemTime),
    /// 盘上命中但过期了：先把旧清单挂出来，这一轮接着出网。
    Stale(Vec<SceneItem>, SystemTime),
    /// 没命中（没成功写过、或内容过不了门槛）：直接出网。
    Missing,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SnapshotFile {
    version: u32,
    scenes: Vec<SceneItem>,
}

/// 读快照：账号 id 空着就当没命中，绝不跨账号猜。
pub fn load_scene_modes(user_id: &str) -> SceneModesLoad {
    load_scene_modes_in(&crate::cache::root_dir(), user_id)
}

fn load_scene_modes_in(root: &Path, user_id: &str) -> SceneModesLoad {
    let Some(path) = scene_modes_path_in(root, user_id) else {
        return SceneModesLoad::Missing;
    };
    let Some((scenes, modified)) = read_snapshot(&path) else {
        return SceneModesLoad::Missing;
    };
    if aged_out(modified, SCENE_MODES_TTL, SystemTime::now()) {
        SceneModesLoad::Stale(scenes, modified)
    } else {
        SceneModesLoad::Fresh(scenes, modified)
    }
}

/// 写快照：整份覆盖，成功这一下就是新的「拿到时刻」。
pub fn save_scene_modes(user_id: &str, scenes: &[SceneItem]) -> std::io::Result<()> {
    save_scene_modes_in(&crate::cache::root_dir(), user_id, scenes)
}

fn save_scene_modes_in(root: &Path, user_id: &str, scenes: &[SceneItem]) -> std::io::Result<()> {
    let Some(path) = scene_modes_path_in(root, user_id) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "账号指纹缺失，快照不落盘",
        ));
    };
    let bytes = serde_json::to_vec(&SnapshotFile {
        version: SNAPSHOT_VERSION,
        scenes: scenes.to_vec(),
    })
    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        sweep_orphaned_parts_in(parent);
    }
    write_cache_file_atomic(&path, &bytes)
}

/// 进程在换文件途中被干掉会留下 `.part`；这个目录没有别的清扫会碰它。
/// 清到正在写的那一个也没关系：这次写失败只记日志，下次刷新会重来（#342 同款）。
fn sweep_orphaned_parts_in(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let name = file_name.to_str().unwrap_or_default();
            if name.ends_with(".part") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// 登出时删掉这个账号的快照：盘上不留身份私有数据。
pub fn clear_scene_modes(user_id: &str) {
    clear_scene_modes_in(&crate::cache::root_dir(), user_id)
}

fn clear_scene_modes_in(root: &Path, user_id: &str) {
    let Some(path) = scene_modes_path_in(root, user_id) else {
        return;
    };
    if let Err(err) = std::fs::remove_file(&path) {
        if err.kind() != std::io::ErrorKind::NotFound {
            let error = err.to_string();
            log_event(
                LogLevel::Warn,
                LogTopic::App,
                "scenes_modes_cache_remove_failed",
                &[("error", error.as_str())],
            );
        }
    }
}

fn scene_modes_path_in(root: &Path, user_id: &str) -> Option<PathBuf> {
    let fingerprint = identity_fingerprint(FINGERPRINT_DOMAIN, user_id)?;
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
        reject(path, reason, None);
        return None;
    }
    let modified = meta.modified().ok()?;
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            let error = err.to_string();
            reject(path, "read_error", Some(error.as_str()));
            return None;
        }
    };
    let parsed: SnapshotFile = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(err) => {
            let error = err.to_string();
            reject(path, "parse_error", Some(error.as_str()));
            return None;
        }
    };
    if parsed.version != SNAPSHOT_VERSION {
        reject(path, "version", None);
        return None;
    }
    if parsed.scenes.is_empty()
        || parsed
            .scenes
            .iter()
            .any(|scene| scene.text.trim().is_empty() || scene.sub_queue_type.trim().is_empty())
    {
        reject(path, "content", None);
        return None;
    }
    Some((parsed.scenes, modified))
}

/// 不合格的文件读一次就删：留着只会每次进页都读满再拒，白等一轮 IO。
fn reject(path: &Path, reason: &str, error: Option<&str>) {
    match error {
        Some(error) => log_event(
            LogLevel::Warn,
            LogTopic::App,
            "scenes_modes_cache_rejected",
            &[("reason", reason), ("error", error)],
        ),
        None => log_event(
            LogLevel::Warn,
            LogTopic::App,
            "scenes_modes_cache_rejected",
            &[("reason", reason)],
        ),
    }
    let _ = std::fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: &str = "account-a";
    const OTHER_ACCOUNT: &str = "account-b";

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
    fn stored(root: &Path, user_id: &str, scenes: &[SceneItem], age_seconds: u64) -> PathBuf {
        save_scene_modes_in(root, user_id, scenes).unwrap();
        let path = scene_modes_path_in(root, user_id).unwrap();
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
        stored(dir.path(), ACCOUNT, &scenes(), 0);
        match load_scene_modes_in(dir.path(), ACCOUNT) {
            SceneModesLoad::Fresh(loaded, _) => assert_eq!(loaded, scenes()),
            other => panic!("应命中新鲜快照，实际 {other:?}"),
        }
    }

    #[test]
    fn aged_snapshot_comes_back_stale_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let ttl = SCENE_MODES_TTL.as_secs();
        stored(dir.path(), ACCOUNT, &scenes(), ttl + 60);
        match load_scene_modes_in(dir.path(), ACCOUNT) {
            SceneModesLoad::Stale(loaded, _) => assert_eq!(loaded, scenes()),
            other => panic!("过期快照还得能撑页面，实际 {other:?}"),
        }
    }

    #[test]
    fn accounts_do_not_see_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = stored(dir.path(), ACCOUNT, &scenes(), 0);
        assert_eq!(
            load_scene_modes_in(dir.path(), OTHER_ACCOUNT),
            SceneModesLoad::Missing
        );
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(!name.contains(ACCOUNT), "文件名里不能出现原始账号 id");
    }

    #[test]
    fn logout_removes_only_that_accounts_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        stored(dir.path(), ACCOUNT, &scenes(), 0);
        stored(dir.path(), OTHER_ACCOUNT, &scenes(), 0);
        clear_scene_modes_in(dir.path(), ACCOUNT);
        assert_eq!(
            load_scene_modes_in(dir.path(), ACCOUNT),
            SceneModesLoad::Missing
        );
        assert!(matches!(
            load_scene_modes_in(dir.path(), OTHER_ACCOUNT),
            SceneModesLoad::Fresh(..)
        ));
        // 再删一次不报错：登出流程重入不该炸。
        clear_scene_modes_in(dir.path(), ACCOUNT);
    }

    #[test]
    fn broken_file_is_rejected_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = stored(dir.path(), ACCOUNT, &scenes(), 0);
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(
            load_scene_modes_in(dir.path(), ACCOUNT),
            SceneModesLoad::Missing
        );
        assert!(!path.exists(), "坏文件读一次就该清掉");
    }

    #[test]
    fn empty_or_contentless_lists_are_not_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        save_scene_modes_in(dir.path(), ACCOUNT, &[]).unwrap();
        assert_eq!(
            load_scene_modes_in(dir.path(), ACCOUNT),
            SceneModesLoad::Missing
        );

        let mut blank = scenes();
        blank[0].sub_queue_type = "  ".into();
        save_scene_modes_in(dir.path(), ACCOUNT, &blank).unwrap();
        assert_eq!(
            load_scene_modes_in(dir.path(), ACCOUNT),
            SceneModesLoad::Missing
        );
    }

    #[test]
    fn blank_account_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(save_scene_modes_in(dir.path(), "  ", &scenes()).is_err());
        assert_eq!(load_scene_modes_in(dir.path(), ""), SceneModesLoad::Missing);
    }
}
