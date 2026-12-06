//! 听歌模式「常用模式」的盘上快照。
//!
//! 存哪：`<缓存根>/scenes/<登录身份指纹>.json`，单文件整份覆盖。
//! 键是什么：登录 Cookie 的两路 FNV-1a 摘要。原值不落盘、不进日志，也不能拿来登录。
//! 什么时候读：启动 / 登录成功后读一次进内存，进页直接用这份，不再等读盘。
//! 多久算新鲜：6 小时。新鲜度只决定「要不要再出网」，永远不决定「显示什么」。
//! 什么时候删：内容不合格、登出只删离开的那一份、「清空缓存」整目录删、格式版本对不上就不再用。
//!
//! 不用账号 id 做键：它要等 `/luna/pc/me` 回来才知道，而那条请求同样走签名服务，
//! 离线或签名慢的时候正好拿不到。Cookie 在本地配置里一直有，冷启动当场能算。
//!
//! 换 Cookie 但没走登出（重新扫码、环境变量变了）会留一份没人再读的旧文件，
//! 一份几 KB，下次「清空缓存」时一起删掉。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use crate::cache::{aged_out, identity_fingerprint, write_cache_file_atomic};
use crate::log_outlet::{log_event, LogLevel, LogTopic};
use crate::models::{has_server_modes, server_scene_mode_id, SceneItem};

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
/// 落盘与清理互斥：登出、「清空缓存」的删除都排在同一把锁后面，不能和写盘交叉。
static SNAPSHOT_WRITE_LOCK: Mutex<()> = Mutex::new(());
/// 全局清理代数：「清空缓存」每清一次加一，所有排队的写盘都作废。
static GLOBAL_GENERATION: AtomicU64 = AtomicU64::new(0);
/// 每个登录身份各自的清理代数：登出只作废离开那个身份的排队写盘，
/// 不会顺手把另一个账号刚排的写盘一起丢掉。
static LOGIN_GENERATIONS: LazyLock<Mutex<HashMap<String, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 排一次写盘时记下的清理代数；落盘前对一次，期间清理过就不写。
///
/// 光有锁不够：一次「登出前排队、登出后才开始跑」的写盘会在清理之后把文件
/// 重新写回来。代数在锁里比一次，才能保证「清理完成之后不会再有那次写」。
#[derive(Clone, Copy, Debug)]
pub struct SaveTicket {
    global: u64,
    login: u64,
}

/// 取此刻的清理代数：排队写盘时记下，交给 [`save_scene_modes`]。
pub fn ticket(login_key: &str) -> SaveTicket {
    SaveTicket {
        global: GLOBAL_GENERATION.load(Ordering::Acquire),
        login: login_generation(login_key),
    }
}

fn login_generation(login_key: &str) -> u64 {
    let Some(fingerprint) = identity_fingerprint(FINGERPRINT_DOMAIN, login_key) else {
        return 0;
    };
    LOGIN_GENERATIONS
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .get(&fingerprint)
        .copied()
        .unwrap_or(0)
}

/// 只给某个身份换代：别的账号排着的写盘不受影响。
fn bump_login_generation(login_key: &str) {
    let Some(fingerprint) = identity_fingerprint(FINGERPRINT_DOMAIN, login_key) else {
        return;
    };
    let mut generations = LOGIN_GENERATIONS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    *generations.entry(fingerprint).or_insert(0) += 1;
}

fn lock_writes() -> std::sync::MutexGuard<'static, ()> {
    SNAPSHOT_WRITE_LOCK
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

/// 读盘的结论：命中的清单 + 盘上那份写下的时刻。
///
/// 没命中就是 `None`。新鲜度由 [`is_stale`] 当场算，不用在读盘那一刻定死：
/// 进页可能已经是几个小时后，TTL 要在进页时再判一次。
#[derive(Debug, PartialEq)]
pub struct SceneModesSnapshot {
    pub scenes: Vec<SceneItem>,
    /// 盘上这份的 mtime，也就是「上次成功拿到的时刻」。
    pub saved_at: SystemTime,
}

/// 这个「拿到时刻」离现在够不够 [`SCENE_MODES_TTL`]。
///
/// 过期只说明该出网换新，页面上照旧显示这份清单。
pub fn is_stale(saved_at: SystemTime, now: SystemTime) -> bool {
    aged_out(saved_at, SCENE_MODES_TTL, now)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SnapshotFile {
    version: u32,
    scenes: Vec<SceneItem>,
}

/// 只用来先看一眼版本号：这里只解析 `version`，其余字段这一趟不碰
/// （serde 默认忽略不认识的字段），所以新版本改了 `scenes` 的形状也不会被判成坏文件。
#[derive(serde::Deserialize)]
struct SnapshotVersion {
    version: u32,
}

/// 读快照：登录身份空着（未登录）就当没命中，绝不猜。
pub fn load_scene_modes(login_key: &str) -> Option<SceneModesSnapshot> {
    load_scene_modes_in(&crate::cache::root_dir(), login_key)
}

fn load_scene_modes_in(root: &Path, login_key: &str) -> Option<SceneModesSnapshot> {
    let path = scene_modes_path_in(root, login_key)?;
    let (scenes, saved_at) = read_snapshot(&path)?;
    Some(SceneModesSnapshot { scenes, saved_at })
}

/// 一条模式能不能进快照、能不能从快照读出来。
///
/// 名字和类型要有；id 只认「本地 -1」或服务端非负——负数只留给本地那两格，
/// 别的负数进了快照，播放时会被当成服务端 id 发出去。
/// 调用方：`library` 建内存清单、写盘、读盘——三处必须是同一条门槛，
/// 不然同一批数据会「这次会话看得到、下次启动就没了」。
pub(crate) fn is_usable_scene(scene: &SceneItem) -> bool {
    !scene.text.trim().is_empty()
        && !scene.sub_queue_type.trim().is_empty()
        && (server_scene_mode_id(scene.scene_mode_id).is_some() || scene.is_local_seed())
}

/// 写快照：整份覆盖，成功这一下就是新的「拿到时刻」。
///
/// `ticket` 是排队时 [`ticket`] 的值：期间清理过一次（登出、清空缓存），
/// 这次写就作废——不然它会把刚清掉的文件重新写回来。
///
/// 服务端这次一条可用的模式都没给就不写，盘上那份上次能用的留着：这里是客户端在挑
/// 数据（空 text / 空 sub_queue_type / 负数 id），挑光了不等于服务端说没有。删掉它
/// 只会让下次冷启动只剩两格；留着的那份还能点，过了 6 小时进页照样会再换新。
pub fn save_scene_modes(
    login_key: &str,
    scenes: &[SceneItem],
    ticket: SaveTicket,
) -> std::io::Result<()> {
    // 锁顺序：先写锁、再身份代数。清理那两路都是先取身份代数（取完就放）再取写锁，
    // 不会和这里形成环。
    let _guard = lock_writes();
    if GLOBAL_GENERATION.load(Ordering::Acquire) != ticket.global
        || login_generation(login_key) != ticket.login
    {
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
    // 服务端这次给了几条：过滤之前先数，后面分得清「本来就没给」和「全被挑掉」。
    let server_entries = scenes.iter().filter(|scene| !scene.is_local_seed()).count();
    // 和读盘用同一套门槛：不合格的条目先滤掉。
    let mut scenes: Vec<SceneItem> = scenes
        .iter()
        .filter(|scene| is_usable_scene(scene))
        .cloned()
        .collect();
    // 这次一条可用的服务端模式都没有：不写，盘上那份上次能用的留着（理由见上）。
    if !has_server_modes(&scenes) {
        if server_entries > 0 {
            // 服务端给了条目却全被本地门槛挑掉：坏数据，得在日志里露出来。
            crate::cache::log_cache_warn("scenes_modes_cache_skipped", "all_filtered", None);
        } else if crate::log_outlet::enabled(LogLevel::Debug, LogTopic::App) {
            // 服务端本来就没给模式：正常状态，Debug 够了。
            log_event(
                LogLevel::Debug,
                LogTopic::App,
                "scenes_modes_cache_skipped",
                &[("reason", "no_server_modes")],
            );
        }
        return Ok(());
    }
    // 封面页面不读，别让它跟着进快照。
    for scene in &mut scenes {
        scene.cover.clear();
    }
    let bytes = serde_json::to_vec(&SnapshotFile {
        version: SNAPSHOT_VERSION,
        scenes,
    })
    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_cache_file_atomic(&path, &bytes)
}

/// 删掉这台机器上所有账号的常用模式快照，返回这轮清空的账。
///
/// 给「清空缓存」用：用户要的就是整份清掉，不分账号。
/// 登出只清离开的那一份，走 [`remove_scene_modes_for`]——按目录清会把同一个
/// 缓存根下别的账号刚写的快照一起带走。
///
/// 走 [`crate::cache::clear_subdir`] 而不是自己枚举：`scenes` 要是指向别处的
/// 软链，自己删就成了删别人的树；被拒/读不全也要如实报给「清空缓存」。
pub fn remove_all_scene_modes() -> crate::cache::ClearReport {
    // 先换代再进锁：已经在排队的写盘要么在锁外被代数挡掉，
    // 要么在锁内已经写完、被这一轮清理一起删掉。
    // 只换全局代数。身份代数要一直往上走：这里清表会让「登出前排队、清缓存后
    // 才跑」的写盘重新对上号，把刚删掉的快照又写回来。
    GLOBAL_GENERATION.fetch_add(1, Ordering::AcqRel);
    let _guard = lock_writes();
    let dir = crate::cache::root_dir().join(SCENE_MODES_DIR);
    let report = crate::cache::clear_subdir(&dir);
    // 清完是空目录就收掉；删不掉不算问题，下次写入会直接用。
    let _ = std::fs::remove_dir(&dir);
    report
}

/// 删掉某个登录身份的快照。
///
/// 登出只清离开的那一份：同一个缓存根下可能刚有别的账号写了自己的快照，
/// 按整目录清会把人家的一起带走。登出流程手里有旧 Cookie，
/// 所以键算得出来；算不出来（Cookie 已经被摘掉）就什么都不做。
///
/// 走和写盘同一把写锁：排队的旧写盘要么在锁外被代数挡掉，要么在锁内写完、
/// 被这一轮一起删掉。锁是进程内的，多实例共用缓存根时不互斥。
pub fn remove_scene_modes_for(login_key: &str) {
    // 先算路径：键算不出来就什么都不做，别白换一次代把别人排队的写盘一起作废。
    let Some(path) = scene_modes_path_in(&crate::cache::root_dir(), login_key) else {
        return;
    };
    // 再换代、进锁：排队中的写盘不能把删掉的文件写回来。
    // 只给离开的这个身份换代：同一个缓存根下别的账号刚排的写盘照常落。
    bump_login_generation(login_key);
    let _guard = lock_writes();
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        // 本来就没有：登出也是正常状态。
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            let error = error.to_string();
            crate::cache::log_cache_warn(
                "scenes_modes_cleanup_remove_failed",
                "logout",
                Some(error.as_str()),
            );
        }
    }
    // 清完是空目录就收掉；删不掉不算问题，下次写入会直接用。
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

fn scene_modes_path_in(root: &Path, login_key: &str) -> Option<PathBuf> {
    let fingerprint = identity_fingerprint(FINGERPRINT_DOMAIN, login_key)?;
    Some(
        root.join(SCENE_MODES_DIR)
            .join(format!("{fingerprint}.json")),
    )
}

fn read_snapshot(path: &Path) -> Option<(Vec<SceneItem>, SystemTime)> {
    // 读和「判坏就删」一起锁住：和进程内的写者排同一把锁，判完删掉的
    // 一定是刚才读到的那一份，不会被别人刚换上的新文件顶包。
    let lock = crate::cache::download_lock(path);
    let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
    // 没成功写过是首次启动的正常状态，不记日志。
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() > MAX_SNAPSHOT_BYTES {
        let reason = if meta.len() == 0 { "empty" } else { "oversize" };
        reject(path, reason, None);
        return None;
    }
    let modified = match meta.modified() {
        Ok(modified) => modified,
        Err(err) => {
            // 读不到 mtime 只是这一下读不到，不代表文件坏了：留着下次再读。
            let error = err.to_string();
            crate::cache::log_cache_warn("scenes_modes_cache_unreadable", "no_mtime", Some(&error));
            return None;
        }
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            // 瞬时读失败（网络盘、权限、别的实例在换文件）不该顺手删掉好快照。
            let error = err.to_string();
            crate::cache::log_cache_warn(
                "scenes_modes_cache_unreadable",
                "read_error",
                Some(&error),
            );
            return None;
        }
    };
    let version: SnapshotVersion = match serde_json::from_slice(&bytes) {
        Ok(version) => version,
        Err(err) => {
            let error = err.to_string();
            reject(path, "parse_error", Some(error.as_str()));
            return None;
        }
    };
    if version.version != SNAPSHOT_VERSION {
        // 当没命中，但不在失败路径上删掉别人的缓存：这份可能是更新版本写的，
        // 而我们随后若刷新成功会整份覆盖它——那是正常换新，不是「判它坏」。
        crate::cache::log_cache_warn("scenes_modes_cache_rejected", "version", None);
        return None;
    }
    let parsed: SnapshotFile = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(err) => {
            let error = err.to_string();
            reject(path, "parse_error", Some(error.as_str()));
            return None;
        }
    };
    // 和写盘用同一套门槛：不合格的条目滤掉，滤完连一条服务端模式都不剩就是坏文件。
    // 这种文件只会是从前留下的：收下它就会被当成新鲜快照，6 小时都不出网。
    let scenes: Vec<SceneItem> = parsed.scenes.into_iter().filter(is_usable_scene).collect();
    if !has_server_modes(&scenes) {
        reject(path, "content", None);
        return None;
    }
    Some((scenes, modified))
}

/// 不合格的文件读一次就删：留着只会每次进页都读满再拒，白等一轮 IO。
///
/// 调用方持有这条路径的锁，删的就是它刚才读到的那一份。
fn reject(path: &Path, reason: &str, error: Option<&str>) {
    crate::cache::log_cache_warn("scenes_modes_cache_rejected", reason, error);
    let _ = std::fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGIN: &str = "cookie-value-a";
    const OTHER_LOGIN: &str = "cookie-value-b";

    fn scenes() -> Vec<SceneItem> {
        vec![
            SceneItem::local_seed("熟悉模式", "familiar"),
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
        let snapshot = load_scene_modes_in(dir.path(), LOGIN).expect("应命中快照");
        // 封面不进快照：页面不读它，存了也是白占地方。
        let mut expected = scenes();
        for scene in &mut expected {
            scene.cover.clear();
        }
        assert_eq!(snapshot.scenes, expected);
        assert!(
            !is_stale(snapshot.saved_at, SystemTime::now()),
            "刚写的快照要算新鲜"
        );
    }

    #[test]
    fn aged_snapshot_is_still_usable() {
        let dir = tempfile::tempdir().unwrap();
        let ttl = SCENE_MODES_TTL.as_secs();
        stored(dir.path(), LOGIN, &scenes(), ttl + 60);
        let snapshot = load_scene_modes_in(dir.path(), LOGIN).expect("过期快照还得能撑页面");
        let mut expected = scenes();
        for scene in &mut expected {
            scene.cover.clear();
        }
        assert_eq!(snapshot.scenes, expected);
        assert!(
            is_stale(snapshot.saved_at, SystemTime::now()),
            "过了 TTL 只说明该出网换新"
        );
    }

    #[test]
    fn different_logins_do_not_see_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = stored(dir.path(), LOGIN, &scenes(), 0);
        assert!(load_scene_modes_in(dir.path(), OTHER_LOGIN).is_none());
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(!name.contains(LOGIN), "文件名里不能出现原始登录凭据");
    }

    #[test]
    fn removing_all_clears_every_login() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::EnvGuard::set(crate::cache::CACHE_DIR_ENV_KEY, dir.path().as_os_str());
        save_scene_modes(LOGIN, &scenes(), ticket(LOGIN)).unwrap();
        save_scene_modes(OTHER_LOGIN, &scenes(), ticket(OTHER_LOGIN)).unwrap();

        let report = remove_all_scene_modes();
        assert_eq!(report.removed, 2);
        assert!(!report.incomplete);
        assert_eq!(report.refused, 0);
        assert!(load_scene_modes(LOGIN).is_none());
        assert!(load_scene_modes(OTHER_LOGIN).is_none());

        // 再删一次不报错：登出流程重入不该炸。
        assert_eq!(remove_all_scene_modes().removed, 0);
    }

    /// 0 字节 / 超上限 / 版本对不上：前两种读一次就删，版本对不上的留给新版本用。
    #[test]
    fn unreadable_snapshots_are_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = stored(dir.path(), LOGIN, &scenes(), 0);

        std::fs::write(&path, b"").unwrap();
        assert!(load_scene_modes_in(dir.path(), LOGIN).is_none());
        assert!(!path.exists(), "0 字节的文件留着只会每次白读");

        std::fs::write(&path, vec![b'{'; MAX_SNAPSHOT_BYTES as usize + 1]).unwrap();
        assert!(load_scene_modes_in(dir.path(), LOGIN).is_none());
        assert!(!path.exists(), "超上限的文件不该反复读进内存");

        // 新版本写的文件：当没命中，但不删——人家还要用。
        // 故意把 scenes 换成另一种形状：全量解析必然失败，只有先探版本才不会被当坏文件删。
        std::fs::write(&path, b"{\"version\":2,\"scenes\":{\"list\":[]}}").unwrap();
        assert!(load_scene_modes_in(dir.path(), LOGIN).is_none());
        assert!(path.exists(), "别的版本写的快照不能删");
    }

    /// 登出只删离开身份那一份：同一个缓存根下别的账号的快照要留着。
    #[test]
    fn removing_one_login_keeps_the_other() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::EnvGuard::set(crate::cache::CACHE_DIR_ENV_KEY, dir.path().as_os_str());

        save_scene_modes(LOGIN, &scenes(), ticket(LOGIN)).unwrap();
        save_scene_modes(OTHER_LOGIN, &scenes(), ticket(OTHER_LOGIN)).unwrap();

        remove_scene_modes_for(LOGIN);
        assert!(load_scene_modes(LOGIN).is_none());
        assert!(
            load_scene_modes(OTHER_LOGIN).is_some(),
            "别的账号的快照不该被一起清掉"
        );
        assert!(
            dir.path().join(SCENE_MODES_DIR).exists(),
            "还有别人的快照在，目录不能收"
        );

        // 最后一份删掉后，空目录一起收掉。
        remove_scene_modes_for(OTHER_LOGIN);
        assert!(load_scene_modes(OTHER_LOGIN).is_none());
        assert!(
            !dir.path().join(SCENE_MODES_DIR).exists(),
            "一份不剩就该收掉空目录"
        );
    }

    /// 删不掉（比如同名目录）时不 panic、目标留在原地、同轮别的账号的快照不受影响。
    #[test]
    fn an_undeletable_snapshot_stays_put_and_spares_the_rest() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::EnvGuard::set(crate::cache::CACHE_DIR_ENV_KEY, dir.path().as_os_str());

        // 同名目录占住 LOGIN 的位置：这个路径上的 remove_file 必然失败。
        let stuck = scene_modes_path_in(dir.path(), LOGIN).unwrap();
        std::fs::create_dir_all(&stuck).unwrap();
        save_scene_modes(OTHER_LOGIN, &scenes(), ticket(OTHER_LOGIN)).unwrap();

        remove_scene_modes_for(LOGIN);
        assert!(stuck.is_dir(), "删不掉的目标要留在原地");
        assert!(
            load_scene_modes(OTHER_LOGIN).is_some(),
            "一次删失败不能顺手把别人的快照带走"
        );
    }

    #[test]
    fn broken_file_is_rejected_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = stored(dir.path(), LOGIN, &scenes(), 0);
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(load_scene_modes_in(dir.path(), LOGIN).is_none());
        assert!(!path.exists(), "坏文件读一次就该清掉");
    }

    #[test]
    fn empty_lists_are_not_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        save_scene_modes_in(dir.path(), LOGIN, &[]).unwrap();
        assert!(load_scene_modes_in(dir.path(), LOGIN).is_none());

        // 一条合格的都没有：一个字都不写，别留一份下次必被拒收的文件。
        let blank = vec![SceneItem {
            text: "  ".into(),
            ..SceneItem::local_seed("熟悉模式", "familiar")
        }];
        save_scene_modes_in(dir.path(), LOGIN, &blank).unwrap();
        assert!(load_scene_modes_in(dir.path(), LOGIN).is_none());
    }

    /// 写盘和读盘用同一套门槛：不合格的条目落盘前就滤掉。
    #[test]
    fn unusable_entries_are_dropped_before_saving() {
        let dir = tempfile::tempdir().unwrap();
        let mut list = scenes();
        list[0].sub_queue_type = "  ".into();
        save_scene_modes_in(dir.path(), LOGIN, &list).unwrap();

        let snapshot = load_scene_modes_in(dir.path(), LOGIN).expect("剩下那条合格的要能读回来");
        let mut expected = scenes()[1].clone();
        expected.cover.clear();
        assert_eq!(snapshot.scenes, vec![expected]);
    }

    /// 别的负数 id 读的时候丢掉，同一份里合格的服务端条目要留着。
    #[test]
    fn unknown_negative_ids_are_dropped_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = scene_modes_path_in(dir.path(), LOGIN).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bad = scenes();
        bad.push(SceneItem {
            text: "电台".into(),
            entry_type: "scene_mode".into(),
            scene_mode_id: -2,
            sub_queue_type: "radio".into(),
            cover: String::new(),
        });
        let bytes = serde_json::to_vec(&SnapshotFile {
            version: SNAPSHOT_VERSION,
            scenes: bad,
        })
        .unwrap();
        std::fs::write(&path, bytes).unwrap();

        let snapshot = load_scene_modes_in(dir.path(), LOGIN).expect("合格条目要留着");
        assert_eq!(snapshot.scenes.len(), 2, "负数那条丢掉，种子和正数那条留着");
        assert!(snapshot.scenes[0].is_local_seed());
        assert_eq!(snapshot.scenes[1].scene_mode_id, 7);
        assert!(path.exists(), "还有能用的服务端条目，别删文件");
    }

    /// 只剩本地两格的文件当坏文件：收下它就会 6 小时不出网。
    #[test]
    fn seed_only_snapshots_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = scene_modes_path_in(dir.path(), LOGIN).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = serde_json::to_vec(&SnapshotFile {
            version: SNAPSHOT_VERSION,
            scenes: crate::library::scene_modes_seed(),
        })
        .unwrap();
        std::fs::write(&path, bytes).unwrap();

        assert!(load_scene_modes_in(dir.path(), LOGIN).is_none());
        assert!(!path.exists(), "只剩两格的快照当坏文件删掉");
    }

    /// 这次结果一条服务端模式都没有：不写盘，盘上那份上次能用的原样留着。
    #[test]
    fn seed_only_refresh_keeps_the_last_usable_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = stored(dir.path(), LOGIN, &scenes(), 0);
        let before = std::fs::read(&path).unwrap();

        save_scene_modes_in(dir.path(), LOGIN, &crate::library::scene_modes_seed()).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "旧快照不该被这次结果改掉"
        );
    }

    /// 滤完一条服务端模式都不剩才算坏文件：整份拒收并删掉。
    #[test]
    fn an_all_bad_snapshot_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = scene_modes_path_in(dir.path(), LOGIN).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bad = scenes();
        for scene in &mut bad {
            scene.text = "  ".into();
        }
        let bytes = serde_json::to_vec(&SnapshotFile {
            version: SNAPSHOT_VERSION,
            scenes: bad,
        })
        .unwrap();
        std::fs::write(&path, bytes).unwrap();

        assert!(load_scene_modes_in(dir.path(), LOGIN).is_none());
        assert!(!path.exists(), "一条能用的都没有就删掉");
    }

    /// 登出前排队、登出后才跑起来的写盘：清理过一次就不再落盘。
    #[test]
    fn a_save_queued_before_removal_does_not_come_back() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::EnvGuard::set(crate::cache::CACHE_DIR_ENV_KEY, dir.path().as_os_str());

        let queued = ticket(LOGIN);
        assert_eq!(remove_all_scene_modes().removed, 0);
        // 这里就是「登出后才开始跑的那次写」：代数对不上，一个字都不写。
        save_scene_modes(LOGIN, &scenes(), queued).unwrap();
        assert!(load_scene_modes(LOGIN).is_none());

        // 新代数下照常能写：清理不该把之后的正常保存一起挡掉。
        save_scene_modes(LOGIN, &scenes(), ticket(LOGIN)).unwrap();
        assert!(load_scene_modes(LOGIN).is_some());
    }

    /// 登出 A 只作废 A 排着的写盘：B 刚排的那次照常落。
    #[test]
    fn logging_out_one_login_does_not_discard_the_other_saves() {
        let _lock = crate::env_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::EnvGuard::set(crate::cache::CACHE_DIR_ENV_KEY, dir.path().as_os_str());

        save_scene_modes(LOGIN, &scenes(), ticket(LOGIN)).unwrap();
        let queued = ticket(OTHER_LOGIN);
        remove_scene_modes_for(LOGIN);
        // B 的写盘在 A 的清理之后才跑起来：代数没被 A 带走，照常落盘。
        save_scene_modes(OTHER_LOGIN, &scenes(), queued).unwrap();
        assert!(load_scene_modes(OTHER_LOGIN).is_some());
        assert!(load_scene_modes(LOGIN).is_none());
    }

    #[test]
    fn blank_login_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(save_scene_modes_in(dir.path(), "  ", &scenes()).is_err());
        assert!(load_scene_modes_in(dir.path(), "").is_none());
    }
}
