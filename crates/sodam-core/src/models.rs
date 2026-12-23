//! UI 友好的数据模型（把 libresoda 的类型转成界面直接用得上的形状）。

use std::sync::OnceLock;

use libresoda::Song;
use serde::{Deserialize, Serialize};

/// 歌词原文的字节上限：512 KiB。
///
/// 歌词页整块滚动、不虚拟化，一句多长就生成多长的一段文本。服务端给一首
/// 十万行的歌词，这里不裁就会在渲染时把窗口拖死。
pub const LYRICS_MAX_BYTES: usize = 512 * 1024;
/// 歌词行数上限。
pub const LYRICS_MAX_LINES: usize = 2000;
/// 单行逐字轴的字/词数上限。
pub const LYRICS_MAX_WORDS: usize = 500;

/// 曲目（列表行 / 播放器 / 队列都用它）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TrackItem {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub artist_id: String,
    pub album_id: String,
    pub cover: String,
    pub duration_seconds: i64,
    pub vip: bool,
}

impl From<&Song> for TrackItem {
    fn from(song: &Song) -> Self {
        Self {
            id: song.id.clone(),
            title: song.name.clone(),
            artist: song.artist.clone(),
            album: song.album.clone(),
            artist_id: song.extra_get("artist_id").unwrap_or_default().to_string(),
            album_id: song.album_id.clone(),
            cover: song.cover.clone(),
            duration_seconds: song.duration,
            vip: song.is_vip,
        }
    }
}

impl From<Song> for TrackItem {
    fn from(song: Song) -> Self {
        Self::from(&song)
    }
}

impl TrackItem {
    /// `mm:ss`（时长未知时返回 `--:--`）。
    pub fn duration_label(&self) -> String {
        if self.duration_seconds <= 0 {
            return "--:--".to_string();
        }
        format!(
            "{:02}:{:02}",
            self.duration_seconds / 60,
            self.duration_seconds % 60
        )
    }
}

/// 歌单（自己创建的 / 收藏的 / 搜索到的）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaylistItem {
    pub id: String,
    pub title: String,
    pub cover: String,
    pub track_count: i64,
    pub creator: String,
}

/// 音乐人（搜索结果 / 音乐人页）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArtistItem {
    pub id: String,
    pub name: String,
    pub avatar: String,
    pub track_count: i64,
    pub follower_count: i64,
}

/// 专辑（搜索结果 / 专辑页）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AlbumItem {
    pub id: String,
    pub title: String,
    pub cover: String,
    pub artist: String,
    pub track_count: i64,
    pub release_date: i64,
    pub company: String,
}

/// 综合搜索里的一类结果。
#[derive(Debug, Clone, PartialEq)]
pub enum SearchEntry {
    Track(TrackItem),
    Artist(ArtistItem),
    Album(AlbumItem),
    Playlist(PlaylistItem),
}

/// 官方综合搜索的分组（你可能想搜 / 歌曲 / 音乐人 / 专辑 / 歌单）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchGroup {
    pub id: String,
    pub title: String,
    pub can_view_all: bool,
    pub entries: Vec<SearchEntry>,
}

/// 一页搜索结果；`groups` 只在综合搜索时有值。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchResults {
    pub keyword: String,
    pub groups: Vec<SearchGroup>,
    pub tracks: Vec<TrackItem>,
    pub artists: Vec<ArtistItem>,
    pub albums: Vec<AlbumItem>,
    pub playlists: Vec<PlaylistItem>,
}

impl SearchResults {
    /// 用于状态栏 / 空态判断的总条数。
    pub fn total_count(&self) -> usize {
        self.tracks.len() + self.artists.len() + self.albums.len() + self.playlists.len()
    }

    /// 把所有分组里的歌拍平，保证综合页也能一键替换队列。
    pub fn all_tracks(&self) -> Vec<TrackItem> {
        if !self.tracks.is_empty() {
            return self.tracks.clone();
        }
        self.groups
            .iter()
            .flat_map(|group| group.entries.iter())
            .filter_map(|entry| match entry {
                SearchEntry::Track(track) => Some(track.clone()),
                _ => None,
            })
            .collect()
    }
}

/// 音乐人页数据（详情接口 + 热歌/专辑）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArtistDetail {
    pub artist: ArtistItem,
    pub description: String,
    pub tracks: Vec<TrackItem>,
    pub albums: Vec<AlbumItem>,
    /// 详情接口的热歌只是第一页；继续加载用这个游标。
    pub tracks_cursor: String,
    pub tracks_has_more: bool,
}

/// 音乐人热歌的下一页。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArtistTracksPage {
    pub tracks: Vec<TrackItem>,
    pub next_cursor: String,
    pub has_more: bool,
}

/// 专辑页数据（详情接口 + 全碟曲目）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AlbumDetail {
    pub album: AlbumItem,
    pub tracks: Vec<TrackItem>,
}

/// 听歌模式（场景模式）条目。
///
/// 会落盘成快照；改字段要同步改 `scene_cache` 里的快照版本号。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SceneItem {
    pub text: String,
    pub entry_type: String,
    pub scene_mode_id: i64,
    pub sub_queue_type: String,
    pub cover: String,
}

/// 本地拼的模式（熟悉 / 新鲜）用的 id：服务端不会给负数。
const LOCAL_SEED_ID: i64 = -1;

impl SceneItem {
    /// 造一条本地模式：没有服务端 id，播放走偏好模式。
    pub fn local_seed(text: impl Into<String>, sub_queue_type: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            entry_type: "scene_mode".to_string(),
            scene_mode_id: LOCAL_SEED_ID,
            sub_queue_type: sub_queue_type.into(),
            cover: String::new(),
        }
    }

    /// 是不是本地拼的那两格（熟悉 / 新鲜）：`scene_mode_id` 是 -1 就是，服务端不给负数。
    pub fn is_local_seed(&self) -> bool {
        self.scene_mode_id == LOCAL_SEED_ID
    }
}

/// 服务端下发的模式 id 合不合格：负数只留给本地那两格。
///
/// 返回 `None` 就是坏数据，调用方该丢掉（并记一笔），别让它冒充本地模式。
pub fn server_scene_mode_id(id: i64) -> Option<i64> {
    (id >= 0).then_some(id)
}

/// 列表里有没有服务端给的模式：只有本地「熟悉 / 新鲜」的列表不值得落快照，
/// 存下来下次冷启动会把它当结果，6 小时不出网。
pub fn has_server_modes(scenes: &[SceneItem]) -> bool {
    scenes.iter().any(|scene| !scene.is_local_seed())
}

/// 一条模式能不能进列表、能不能从盘上读出来。
///
/// `text` 和 `sub_queue_type` 都不能是空串；id 只认「本地 -1」或服务端非负——
/// 负数只留给本地那两格，别的负数进了列表，播放时会被当成服务端 id 发出去。
///
/// 建内存列表、写盘、读盘三处共用这一条，不然同一批数据会「这次会话看得到、
/// 下次启动就没了」。
pub fn is_usable_scene(scene: &SceneItem) -> bool {
    !scene.text.trim().is_empty()
        && !scene.sub_queue_type.trim().is_empty()
        && (server_scene_mode_id(scene.scene_mode_id).is_some() || scene.is_local_seed())
}

/// 逐字歌词里的一个字/词。
#[derive(Debug, Clone, PartialEq)]
pub struct LyricWord {
    pub start_seconds: f64,
    pub end_seconds: f64,
    pub text: String,
}

/// 一行歌词；有逐字数据时 `words` 与 `text` 顺序一致。
///
/// 这四个字段都是只读的（只能通过 [`LyricLine::new`] 构造）：逐字时间轴按它们
/// 算一次就存住，构造完再改就会拿到过期的时间轴——亮光位置慢慢偏，最后又变成
/// 「最后一个字不亮就切走」，这种 bug 很难查。
#[derive(Debug, Clone)]
pub struct LyricLine {
    start_seconds: f64,
    end_seconds: f64,
    text: String,
    words: Vec<LyricWord>,
    /// 这行是否来自增强 LRC 的逐字标签（`<start,end>字`）。
    ///
    /// 不能用 `words.len() > 1` 推断：普通 LRC 会被补一个覆盖整行的伪词，
    /// 而增强 LRC 的单字句也只有一个词。两者行为完全不同，必须显式区分。
    pub has_word_timeline: bool,
    /// 逐字时间轴的惰性缓存：每个字符一段 `(起, 止)`，长度等于 `text` 的字符数。
    ///
    /// 算出来的东西只跟 `text` / `words` / 行起止有关，而这些字段构造完就不再
    /// 变，所以算一次就够（#357）。
    timeline: OnceLock<Vec<(f64, f64)>>,
}

/// 判等只看歌词本身，不算那份缓存：同一行算没算过时间轴都是同一行。
impl PartialEq for LyricLine {
    fn eq(&self, other: &Self) -> bool {
        self.start_seconds == other.start_seconds
            && self.end_seconds == other.end_seconds
            && self.text == other.text
            && self.words == other.words
            && self.has_word_timeline == other.has_word_timeline
    }
}

impl LyricLine {
    /// 构造一行。逐字时间轴留空，第一次问的时候才算。
    pub fn new(
        start_seconds: f64,
        end_seconds: f64,
        text: String,
        words: Vec<LyricWord>,
        has_word_timeline: bool,
    ) -> Self {
        Self {
            start_seconds,
            end_seconds,
            text,
            words,
            has_word_timeline,
            timeline: OnceLock::new(),
        }
    }

    /// 这一行的歌词文本。
    pub fn text(&self) -> &str {
        &self.text
    }

    /// 这一行的开始时刻（秒）。
    pub fn start_seconds(&self) -> f64 {
        self.start_seconds
    }

    /// 这一行的结束时刻（秒）。
    pub fn end_seconds(&self) -> f64 {
        self.end_seconds
    }

    /// 逐字时间轴：每个字符一段 `(起, 止)`，长度恒等于 `text` 的字符数。
    ///
    /// 同一个 `LyricLine` 上只算一次，之后的调用直接返回已算好的结果。
    pub fn char_timeline(&self) -> &[(f64, f64)] {
        let timeline = self.timeline.get_or_init(|| self.build_char_timeline());
        &timeline[..]
    }

    /// 当前播放位置命中的字/词下标。
    pub fn active_word(&self, position_seconds: f64) -> Option<usize> {
        self.words
            .iter()
            .rposition(|word| position_seconds + 0.05 >= word.start_seconds)
    }

    /// 本行**保持高亮**到什么时候：下一句开始的那一刻。
    ///
    /// 不给"走满后先变暗"留窗口：上一句一直亮到下一句接管为止。
    /// 这样切句时是"旧的整句亮着 -> 新的整句接上"，中间不会出现
    /// 整屏都暗一下的空档。
    ///
    /// 没有下一句时（最后一句）就一直亮着。
    pub fn active_end_seconds(&self, next_start: Option<f64>) -> f64 {
        match next_start {
            Some(next) if next > self.start_seconds => next,
            _ => next_start.unwrap_or(f64::INFINITY),
        }
    }

    /// 本行此刻是否处于"正在唱"状态（应以强调色渲染）。
    ///
    /// 区间是 `[start_seconds, 下一句开始)`：走完之后亮光停在整行全亮，
    /// 直到下一句接管。普通 LRC 没有行时长时同样是这个区间，
    /// 只是它的进度会直接视为已满。
    pub fn is_active_at(&self, position_seconds: f64, next_start: Option<f64>) -> bool {
        position_seconds >= self.start_seconds
            && position_seconds < self.active_end_seconds(next_start)
    }

    /// 逐字高亮的**进度比例**：`0.0` = 整行未开始，`1.0` = 整行唱完。
    ///
    /// 有逐字时间轴时按**每个字真实的演唱时长**推进（见 [`Self::chars_revealed`]），
    /// 没有时退化成按行内时间线性摊平。
    ///
    /// 注意：渲染层**不应该**用这个比例去乘内容总宽。字符宽度差异很大
    /// （`I` 窄、`friends` 宽），按比例乘会让亮光位置与字形位置错位，
    /// 最后一段像素被一次性点亮（"最后一个字一闪而过"）。
    /// 渲染层请改用 [`Self::chars_revealed`]，拿到连续字符位置后再按真实
    /// 字形宽度换算像素。
    pub fn highlight_fraction(&self, position_seconds: f64) -> f32 {
        if position_seconds < self.start_seconds {
            return 0.0;
        }
        if position_seconds >= self.end_seconds {
            return 1.0;
        }
        if self.has_word_timeline {
            if let Some((revealed, total)) = self.chars_revealed(position_seconds) {
                if total > 0.0 {
                    return (revealed / total).clamp(0.0, 1.0);
                }
            }
        }
        let line_span = self.end_seconds - self.start_seconds;
        if line_span <= 0.0 {
            return 1.0;
        }
        // 没有可用逐字轴（普通 LRC / 脏数据）：按行内时间线性推进。
        (((position_seconds - self.start_seconds) / line_span) as f32).clamp(0.0, 1.0)
    }

    /// 亮光此刻走到**第几个字符**：`7.42` 表示前 7 个字已满、第 8 个字亮了 42%。
    ///
    /// 返回的字符位置与 `self.text` 的字符序列**一一对应**（含空格），
    /// 渲染层可以直接拿它去索引字形，不需要任何缩放。
    /// 没有可用逐字轴时返回 `None`。
    ///
    /// 为什么返回字符位置而不是比例：字符的**像素宽度差异很大**，
    /// 只有先落到"第几个字"，渲染层才能用该字真实的字形宽度把小数部分
    /// 换算成像素。直接乘总宽会错位，末尾那段会被一次性点亮。
    pub fn chars_revealed(&self, position_seconds: f64) -> Option<(f32, f32)> {
        if !self.has_word_timeline {
            return None;
        }
        // 时间轴的长度就是 `text` 的字符数，不用再单独数一遍字符。
        let timeline = self.char_timeline();
        let total = timeline.len();
        if total == 0 {
            return None;
        }

        // 把每个字符映射到它所属的词，再从词的时间区间里取该字的起止时刻。
        //
        // 关键：字符数一律以 `self.text` 为准。词的文本是 trim 过的、不含词间空格，
        // 直接按词字符数累加会和 `text` 错位（实测某行：词字符 34 个、文本 43 个），
        // 亮光位置偏到最后整段对不上，看起来就是"最后一个字不亮就切走了"。
        let mut done = 0.0f64;
        for &(start, end) in timeline {
            if position_seconds >= end {
                done += 1.0;
                continue;
            }
            if position_seconds > start {
                let span = end - start;
                if span > 0.0 {
                    done += ((position_seconds - start) / span).clamp(0.0, 1.0);
                } else {
                    done += 1.0;
                }
            }
            break;
        }
        Some((done as f32, total as f32))
    }

    /// 给 `text` 的每个字符分配 `(起, 止)` 时刻，长度恒等于字符数。
    ///
    /// 逐字标签是词级的，词内没有独立时间，所以把词的时长**按字符数均分**。
    /// 词之间与行首/行尾的空档，摊给相邻的未分配字符，保证时间轴连续、
    /// 不出现"某个字时长为 0 于是永远不亮"。
    ///
    /// 只由 [`Self::char_timeline`] 调用：算一次就存住，不在渲染路径上重算。
    fn build_char_timeline(&self) -> Vec<(f64, f64)> {
        let chars: Vec<char> = self.text.chars().collect();
        let mut assigned: Vec<Option<(f64, f64)>> = vec![None; chars.len()];

        // 把每个词的文本（去空白）按顺序在 `text` 里定位，得到 `[begin, end)`。
        //
        // 必须用 `text` 的真实下标：词文本是 trim 过的、不含词间空格，
        // 若按词字符数累加，会和 `text` 错位（实测某行词字符 34 个、文本 43 个），
        // 亮光位置一路偏移，末尾整段对不上 —— 表现就是"最后一个字不亮就切走"。
        let mut cursor = 0usize;
        for word in &self.words {
            let needle: Vec<char> = word.text.chars().filter(|c| !c.is_whitespace()).collect();
            if needle.is_empty() {
                continue;
            }
            let Some((begin, end_ix)) = find_subsequence(&chars, &needle, cursor) else {
                continue;
            };
            let count = end_ix.saturating_sub(begin);
            if count == 0 {
                continue;
            }
            let span = (word.end_seconds - word.start_seconds).max(0.0);
            let per = span / count as f64;
            for offset in 0..count {
                let start = word.start_seconds + per * offset as f64;
                assigned[begin + offset] = Some((start, start + per));
            }
            cursor = end_ix;
        }

        // 词与原文完全对不上：整行按行时长均分，至少让亮光能走。
        if assigned.iter().all(Option::is_none) {
            let span = (self.end_seconds - self.start_seconds).max(0.0);
            let per = span / chars.len() as f64;
            return (0..chars.len())
                .map(|index| {
                    let start = self.start_seconds + per * index as f64;
                    (start, start + per)
                })
                .collect();
        }

        // 未分配的字符（空格、行首/行尾、词间空隙）：在左右最近的已分配区间
        // 之间均分，把空档一起摊掉。
        let mut index = 0;
        while index < assigned.len() {
            if assigned[index].is_some() {
                index += 1;
                continue;
            }
            let run_start = index;
            while index < assigned.len() && assigned[index].is_none() {
                index += 1;
            }
            let run_end = index; // 不含
            let left = if run_start > 0 {
                assigned[run_start - 1]
                    .map(|(_, end)| end)
                    .unwrap_or(self.start_seconds)
            } else {
                self.start_seconds
            };
            let right = if run_end < assigned.len() {
                assigned[run_end]
                    .map(|(start, _)| start)
                    .unwrap_or(self.end_seconds)
            } else {
                self.end_seconds
            };
            let count = run_end - run_start;
            let usable = (right - left).max(0.0);
            let step = if count > 0 {
                usable / count as f64
            } else {
                0.0
            };
            for offset in 0..count {
                let start = left + step * offset as f64;
                assigned[run_start + offset] = Some((start, start + step));
            }
        }

        assigned
            .into_iter()
            .map(|slot| slot.unwrap_or((self.start_seconds, self.end_seconds)))
            .collect()
    }
}

/// 当前播放位置命中的行号：已经过的最后一行；还没到第一行时退回第一行。
///
/// 渲染侧与歌词 ticker 必须共用它：两边各写一份就会分叉，前奏期间 ticker 会一直
/// 误判"行变了"，每拍空叫醒一次重绘。
pub fn active_line_index(lines: &[LyricLine], position_seconds: f64) -> Option<usize> {
    lines
        .iter()
        .rposition(|line| position_seconds >= line.start_seconds())
        .or_else(|| (!lines.is_empty()).then_some(0))
}

/// 在两次进度快照之间做线性外推，让逐字高亮连续推进（#80）。
///
/// 背景：音频线程每 100ms 才把播放位置写进快照一次（那是为了省电，不该为歌词改），
/// 而歌词页以 60fps 重绘。直接读快照会让亮光每 100ms 跳一格，肉眼就是“一顿一顿”。
///
/// `anchor` 是「上次读到快照值的本地时刻 + 那个值」。快照值没变说明还在同一拍里，
/// 就按本地时钟往前外推；变了就重新锚定。
///
/// 两个上限都是为了“宁可慢半拍，也不要乱跳”：
/// * `max_lookahead`：快照长时间不动（卡顿 / 缓冲）时不要凭空往前跑；
/// * `duration`：不要超过曲目长度。
///
/// 只在播放中调用；暂停时位置本就不该变。
pub fn extrapolate_position(
    anchor: (std::time::Instant, f64),
    snapshot_position: f64,
    now: std::time::Instant,
    duration_seconds: f64,
    max_lookahead: f64,
) -> (f64, (std::time::Instant, f64)) {
    // 快照值变了 → 用新的值重新锚定到“现在”。
    let anchored = if (anchor.1 - snapshot_position).abs() > 1e-6 {
        (now, snapshot_position)
    } else {
        anchor
    };
    let elapsed = now.duration_since(anchored.0).as_secs_f64().max(0.0);
    let position = (anchored.1 + elapsed.min(max_lookahead)).min(duration_seconds.max(0.0));
    (position, anchored)
}

/// 解析汽水增强 LRC，保留逐字时间轴；也兼容普通 LRC。
///
/// 超长的歌词在这里就裁掉（[`LYRICS_MAX_BYTES`] / [`LYRICS_MAX_LINES`] /
/// [`LYRICS_MAX_WORDS`]）：一是渲染层拿到的行数有上限，二是解析本身不会被
/// 十万行撑爆。字节裁剪只按字符边界切、再退回行尾——按字节切会把一个汉字
/// 劈成两半，`&str` 从此不能再用（本仓踩过这个坑）。行数按 `start_seconds`
/// 排序后截前 [`LYRICS_MAX_LINES`] 行，留的是时间最早的那批，而不是文档里靠前的。
pub fn parse_lrc(raw: &str) -> Vec<LyricLine> {
    let raw = truncate_lyrics(raw);
    let mut lines = Vec::new();
    for raw_line in raw.lines() {
        let mut rest = raw_line.trim();
        let mut start_seconds = None;
        let mut line_duration = None;
        while rest.starts_with('[') {
            let Some((tag, tail)) = rest[1..].split_once(']') else {
                break;
            };
            if let Some((first, second)) = tag.split_once(',') {
                let Ok(first) = first.trim().parse::<f64>() else {
                    break;
                };
                let second = second.trim().parse::<f64>().unwrap_or(0.0);
                start_seconds = Some(first / 1000.0);
                line_duration = Some(second.max(0.0) / 1000.0);
                rest = tail.trim_start();
                break;
            }
            match parse_lrc_time_tag(tag) {
                Some(value) => {
                    start_seconds = Some(value);
                    rest = tail.trim_start();
                }
                None => break,
            }
        }
        let Some(start_seconds) = start_seconds else {
            continue;
        };
        let text = strip_word_tags(rest).trim().to_string();
        if text.is_empty() {
            continue;
        }
        let mut words = parse_word_tags(rest, start_seconds, line_duration);
        let has_word_timeline = !words.is_empty();
        if words.is_empty() {
            let end = line_duration
                .map(|duration| start_seconds + duration)
                .unwrap_or(start_seconds);
            words.push(LyricWord {
                start_seconds,
                end_seconds: end,
                text: text.clone(),
            });
        }
        // 先按时间排：截断要留最早的那 500 个，而不是文档里靠前的。
        words.sort_by(|a, b| a.start_seconds.total_cmp(&b.start_seconds));
        // 行结束时间：优先用行级时长（`[start,duration]` 里的 duration），
        // 没给时长时取逐字词里最晚的结束时间。
        // 不能直接取 `words.last().end_seconds`：按 start 排序不等于按 end 排序，
        // 末尾那个词的结束时间不一定最大。
        //
        // 必须在截断**之前**算：这一行的结束时间由整行决定，截掉尾巴不该把
        // 行尾提前——否则最后几个字拿到零长度区间，永远亮不起来。
        let end_seconds = match line_duration {
            Some(duration) if duration > 0.0 => start_seconds + duration,
            _ => words
                .iter()
                .map(|word| word.end_seconds)
                .fold(start_seconds, f64::max),
        };
        // 一行塞几千个逐字标签的脏数据：留前 500 个足够唱，剩下的不再算。
        // 截断后 `text` 仍比词长，逐字轴按 `text` 的字符数铺，末尾几个字由
        // `build_char_timeline` 的均分兜住，不会卡在最后一个亮不起来的字上。
        words.truncate(LYRICS_MAX_WORDS);
        lines.push(LyricLine::new(
            start_seconds,
            end_seconds,
            text,
            words,
            has_word_timeline,
        ));
    }
    lines.sort_by(|a, b| a.start_seconds.total_cmp(&b.start_seconds));
    lines.dedup_by(|a, b| a.start_seconds == b.start_seconds && a.text == b.text);
    // 排序之后才截：留的是时间最早的那 2000 行，不是文档里靠前的 2000 行。
    lines.truncate(LYRICS_MAX_LINES);
    lines
}

/// 歌词内容分类：正常歌词 / 纯音乐（无需歌词）/ 空（暂无歌词）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LyricsKind {
    /// 正常歌词行。
    Lines,
    /// 纯音乐：`vocal == 2` 且歌词为空，或整首歌词都是服务端下发的占位句。
    Instrumental,
    /// 歌词为空，且不是纯音乐（保持现有「这首歌暂时没有歌词」空态）。
    Empty,
}

/// 一次歌词读取的结果：解析后的行 + 分类。
#[derive(Debug, Clone, PartialEq)]
pub struct LyricsOutcome {
    pub lines: Vec<LyricLine>,
    pub kind: LyricsKind,
}

/// 汽水 `Track.vocal` 的纯音乐取值（官方客户端用 `vocal == 2` 判纯音乐，普通歌为 1）。
const VOCAL_INSTRUMENTAL: i64 = 2;
/// 整首歌词都是占位句时最多认几行，避免误伤正常歌词里偶然出现的字样。
const INSTRUMENTAL_NOTICE_MAX_LINES: usize = 3;

/// 服务端下发的「无需歌词」占位句（去掉空白和标点后的整句）。
///
/// 汽水实测有两种：`此歌曲为无需添加歌词的音乐`、`此歌曲为没有填词的纯音乐 请欣赏`；
/// 另外兼容网易云/QQ 音乐常见的「纯音乐，请欣赏」系文案。只认整句，避免正常歌词里
/// 偶然出现「纯音乐，请欣赏」几个字就被当成占位句。
const INSTRUMENTAL_NOTICES: &[&str] = &[
    "纯音乐请欣赏",
    "此歌曲为没有填词的纯音乐请欣赏",
    "此歌曲为没有填词的纯音乐请您欣赏",
    "此歌曲为无需添加歌词的音乐",
];

/// 判断一行文本是不是服务端下发的「无需歌词」占位句。
///
/// 比较前先去掉空白和标点，避免全角/半角逗号、空格差异导致漏判。
fn is_instrumental_notice(text: &str) -> bool {
    let normalized: String = text
        .chars()
        .filter(|ch| {
            !ch.is_whitespace()
                && !matches!(
                    ch,
                    '，' | '。' | ',' | '.' | '!' | '！' | '、' | '；' | ';' | '：' | ':'
                )
        })
        .collect();
    INSTRUMENTAL_NOTICES.contains(&normalized.as_str())
}

/// 把解析后的歌词分成三类：正常歌词 / 纯音乐 / 空。
///
/// 纯音乐有两种来源：
/// 1. 歌词为空且 `vocal == 2`（汽水官方客户端的判断口径）；
/// 2. 整首歌词都是占位句（最多 3 行，避免误伤正常歌词里偶然出现的字样）。
pub fn classify_lyrics(lines: &[LyricLine], vocal: i64) -> LyricsKind {
    if lines.is_empty() {
        return if vocal == VOCAL_INSTRUMENTAL {
            LyricsKind::Instrumental
        } else {
            LyricsKind::Empty
        };
    }
    if lines.len() <= INSTRUMENTAL_NOTICE_MAX_LINES
        && lines.iter().all(|line| is_instrumental_notice(line.text()))
    {
        return LyricsKind::Instrumental;
    }
    LyricsKind::Lines
}

/// 把原文裁到 [`LYRICS_MAX_BYTES`] 以内：先退到字符边界，再退到行尾。
fn truncate_lyrics(raw: &str) -> &str {
    if raw.len() <= LYRICS_MAX_BYTES {
        return raw;
    }
    let mut end = LYRICS_MAX_BYTES;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    // 切点紧挨着换行：`raw[..end]` 已经是完整一行的内容（换行本身不进来），
    // 直接留着，别为了找上一个换行把这行也丢了。
    if raw.as_bytes().get(end) == Some(&b'\n') {
        return &raw[..end];
    }
    // 切点落在一行中间时退回上一行尾：歌词宁可少一行，也别留半句。
    match raw[..end].rfind('\n') {
        Some(line_end) if line_end > 0 => &raw[..line_end],
        _ => &raw[..end],
    }
}

fn parse_lrc_time_tag(tag: &str) -> Option<f64> {
    let (minutes, seconds) = tag.split_once(':')?;
    let minutes = minutes.trim().parse::<f64>().ok()?;
    let seconds = seconds.trim().parse::<f64>().ok()?;
    Some(minutes * 60.0 + seconds)
}

/// 在 `haystack` 中从 `from` 起找 `needle`（跳过空白后再逐字比对）。
///
/// 返回 `haystack` 里匹配段的真实下标 `[begin, end)`，用于把词文本对回原文。
fn find_subsequence(haystack: &[char], needle: &[char], from: usize) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    for begin in from..haystack.len() {
        let mut at = begin;
        // 返回**首个匹配字符**的下标，而不是扫描起点。
        //
        // 若返回扫描起点（可能指向词前空格），那个空格就会被算进这个词的时长里：
        // 例如 `ab cd ef` 里 `cd` 的时长会被摊成 3 份（空格 + c + d），
        // `c` 要等到 1.333s 才开始亮，而正确值是 1.0s。
        let mut first = None;
        let mut matched = true;
        for want in needle {
            while at < haystack.len() && haystack[at].is_whitespace() {
                at += 1;
            }
            if at >= haystack.len() || haystack[at] != *want {
                matched = false;
                break;
            }
            first.get_or_insert(at);
            at += 1;
        }
        if matched {
            return first.map(|first| (first, at));
        }
    }
    None
}

/// 保留文字并删除 `<...>` 标记。
fn strip_word_tags(content: &str) -> String {
    let mut text = String::with_capacity(content.len());
    let mut inside = false;
    for character in content.chars() {
        match character {
            '<' => inside = true,
            '>' => inside = false,
            value if !inside => text.push(value),
            _ => {}
        }
    }
    text
}

/// 解析 `<start,end>字词</start,end>`（汽水内容）；时间单位是毫秒。
fn parse_word_tags(content: &str, line_start: f64, line_duration: Option<f64>) -> Vec<LyricWord> {
    let mut words = Vec::new();
    let mut cursor = 0usize;
    let mut current: Option<(f64, f64)> = None;
    // 只有真的遇到「可解析的逐字时间标签」才说明这行带逐字时间轴。
    // 不能用 `words` 非空判断：没有标签时剩下的整行文本也会被当成一个词推入。
    let mut saw_timeline_tag = false;

    while let Some(offset) = content[cursor..].find('<') {
        let open = cursor + offset;
        push_text_before(&mut words, &content[cursor..open], line_start, current);
        let Some(close_offset) = content[open..].find('>') else {
            break;
        };
        let close = open + close_offset;
        let tag = &content[open + 1..close];
        current = if tag.starts_with('/') {
            None
        } else {
            let parsed = parse_word_tag(tag, line_start, line_duration);
            saw_timeline_tag |= parsed.is_some();
            parsed
        };
        cursor = close + 1;
    }
    push_text_before(&mut words, &content[cursor..], line_start, current);
    if !saw_timeline_tag {
        // 没有逐字标签：把推入的词清掉，让调用方当成普通 LRC。
        words.clear();
    }
    words
}

fn push_text_before(
    words: &mut Vec<LyricWord>,
    text: &str,
    line_start: f64,
    current: Option<(f64, f64)>,
) {
    if text.trim().is_empty() {
        return;
    }
    let (start, end) = current.unwrap_or((line_start, line_start));
    words.push(LyricWord {
        start_seconds: start,
        end_seconds: end.max(start),
        text: text.trim().to_string(),
    });
}

/// 解析一个逐字标签，换成行内绝对时间（秒）。
///
/// 汽水真实格式是**三个字段**：`<offset, span, flag>`，单位毫秒，且
/// **`offset` 是相对行首的偏移**，不是绝对时间。例如：
///
/// ```text
/// [17240,5060]<0,480,0>Don't <480,240,0>want <720,240,0>it
/// ```
///
/// 旧实现只切两段、还当绝对时间，结果真实数据一个词都解析不出来（`words` 只剩
/// 解析器补的整行伪词），逐字高亮只能空跑。这里按行首 + 偏移换算。
fn parse_word_tag(tag: &str, line_start: f64, _line_duration: Option<f64>) -> Option<(f64, f64)> {
    let mut parts = tag.split(',');
    let offset: f64 = parts.next()?.trim().parse().ok()?;
    let span: f64 = parts.next()?.trim().parse().ok()?;
    // 第三个字段（flag）不参与时间计算，但要允许它存在。
    let start = line_start + offset / 1000.0;
    let end = start + span.max(0.0) / 1000.0;
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 负数 id 只认本地 -1：别的负数当坏数据，服务端给的非负值原样透传。
    #[test]
    fn server_ids_reject_negatives() {
        assert_eq!(server_scene_mode_id(0), Some(0));
        assert_eq!(server_scene_mode_id(7), Some(7));
        assert_eq!(server_scene_mode_id(-1), None);
        assert_eq!(server_scene_mode_id(-2), None);
    }

    /// 只有本地两格的列表不值得落快照。
    #[test]
    fn a_seed_only_list_has_no_server_modes() {
        let mut modes = vec![
            SceneItem::local_seed("熟悉模式", "familiar"),
            SceneItem::local_seed("新鲜模式", "fresh"),
        ];
        assert!(!has_server_modes(&modes));
        modes.push(SceneItem {
            scene_mode_id: 7,
            ..SceneItem::default()
        });
        assert!(has_server_modes(&modes));
    }

    #[test]
    fn parse_lrc_preserves_word_timings() {
        // 汽水真实格式：`<相对偏移,时长,flag>`，偏移**相对行首**。
        let raw = "[14500,5200]<0,180,0>你<180,180,0>好<360,340,0>呀\n[00:01.20]普通行\n";
        let lines = parse_lrc(raw);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].start_seconds, 1.2);
        assert_eq!(lines[0].text, "普通行");
        assert_eq!(lines[0].words.len(), 1);
        // 普通 LRC 没有逐字时间轴。
        assert!(!lines[0].has_word_timeline);
        assert_eq!(lines[1].start_seconds, 14.5);
        assert_eq!(lines[1].text, "你好呀");
        assert!(lines[1].has_word_timeline);
        assert_eq!(lines[1].words.len(), 3);
        assert_eq!(lines[1].words[0].text, "你");
        // 首词从行首开始，持续 180ms。
        assert!((lines[1].words[0].start_seconds - 14.5).abs() < 1e-9);
        assert!((lines[1].words[0].end_seconds - 14.68).abs() < 1e-9);
    }

    /// 逐字高亮：行开始前是 0，行结束后是 1。
    #[test]
    fn highlight_is_empty_before_the_line_and_full_after_it() {
        let raw = "[10000,2000]<0,500,0>你<500,500,0>好<1000,1000,0>呀";
        let line = &parse_lrc(raw)[0];
        assert_eq!(line.text, "你好呀");
        assert_eq!(line.highlight_fraction(9.9), 0.0, "行开始前不该亮");
        assert_eq!(line.highlight_fraction(10.0), 0.0, "刚开嗓时还一个字没吐");
        assert_eq!(line.highlight_fraction(12.0), 1.0, "行结束后整行亮");
        assert_eq!(line.highlight_fraction(99.0), 1.0);
    }

    /// 亮光必须随时间往前推，并且是连续值（不是只落在整字边界上）。
    #[test]
    fn highlight_advances_with_time() {
        let raw = "[0,2000]<0,1000,0>你<1000,1000,0>好";
        let line = &parse_lrc(raw)[0];
        let at = |seconds: f64| line.highlight_fraction(seconds);

        assert_eq!(at(0.0), 0.0);
        // 一半进度：这正是“字内过渡”的来源——旧实现只能整字跳变，这里必须是 0.5。
        assert!((at(1.0) - 0.5).abs() < 1e-3, "got {}", at(1.0));
        assert!((at(1.5) - 0.75).abs() < 1e-3, "got {}", at(1.5));
        assert_eq!(at(2.0), 1.0);
    }

    /// 普通 LRC（无逐字数据）没有时长信息，到点即整行点亮。
    #[test]
    fn plain_lrc_has_no_word_progress() {
        let line = &parse_lrc("[00:01.00]普通行")[0];
        assert_eq!(line.text, "普通行");
        assert!(!line.has_word_timeline);
        assert_eq!(line.highlight_fraction(0.5), 0.0, "行开始前");
        assert_eq!(line.highlight_fraction(1.0), 1.0, "行到时即满");
        assert_eq!(line.highlight_fraction(99.0), 1.0);
    }

    /// 词与原文对不上、或词里带空格（`trim` 后与原文不一致）时不能崩、不能越界。
    ///
    /// 旧实现靠“累加 word.text.len()”定位字节偏移，这两种情况都会错位；
    /// 现在按时间比例计算，天然不受文本与词表长度差异影响。
    #[test]
    fn highlight_tolerates_mismatched_and_spaced_words() {
        // 脏数据：词与原文完全对不上。
        let broken = LyricLine::new(
            0.0,
            2.0,
            "实际歌词".to_string(),
            vec![LyricWord {
                start_seconds: 0.0,
                end_seconds: 1.0,
                text: "对不上的词".to_string(),
            }],
            true,
        );
        let value = broken.highlight_fraction(1.5);
        assert!((0.0..=1.0).contains(&value), "比例必须落在 0..=1：{value}");

        // 词之间的空格被 trim 掉，而 text 保留空格。
        let spaced = &parse_lrc("[0,3000]<0,1500,0>first <1500,1500,0>second")[0];
        assert!(
            spaced.text.contains(' '),
            "原文应保留空格：{:?}",
            spaced.text
        );
        assert_eq!(spaced.highlight_fraction(3.0), 1.0, "全部唱完是整行");
    }

    /// 词时长不同时，进度按**词内字符均分的真实时长**累加。
    #[test]
    fn highlight_fraction_is_time_weighted_per_char() {
        // 三个词：1 字/0.5s、2 字/0.25s、4 字/1.25s，共 7 字、2s。
        let raw = "[0,2000]<0,500,0>短<500,250,0>很短<750,1250,0>很长很长";
        let line = &parse_lrc(raw)[0];
        let at = |t: f64| line.highlight_fraction(t);

        assert!((at(-1.0) - 0.0).abs() < 1e-6, "行开始前是 0");
        assert!((at(0.0) - 0.0).abs() < 1e-6);
        // 第 1 个词（1 字）唱完 -> 1/7
        assert!((at(0.5) - 1.0 / 7.0).abs() < 1e-3, "got {}", at(0.5));
        // 第 2 个词（2 字）唱完 -> 3/7
        assert!((at(0.75) - 3.0 / 7.0).abs() < 1e-3, "got {}", at(0.75));
        // 第 3 个词走一半（1.375s）-> 3 + 2 = 5/7
        assert!((at(1.375) - 5.0 / 7.0).abs() < 1e-3, "got {}", at(1.375));
        assert!((at(2.0) - 1.0).abs() < 1e-6);
        assert!((at(99.0) - 1.0).abs() < 1e-6);
    }

    /// 词与词之间的空档（真实换气）会让进度短暂停住，但**不能倒退**，
    /// 且空档结束后必须继续推进。
    ///
    /// 这是按字推进的必然结果：空档里没有字在唱，进度自然不前进。
    /// 实测词间空档约 0.28s，观感上像一次换气，比"匀速硬走"更自然。
    #[test]
    fn progress_pauses_in_gaps_but_never_rewinds() {
        // 实测形状：`I` 0~0.56s，下一个词 0.84s 才开始（空 0.28s）。
        let raw = "[0,4820]<0,560,0>I<840,240,0>wanna<1080,480,0>talk<4340,480,0>end";
        let line = &parse_lrc(raw)[0];
        let at = |t: f64| line.highlight_fraction(t);

        // 空档期间（0.56~0.84）进度停在词 1 结束处。
        assert!((at(0.7) - at(0.56)).abs() < 1e-6, "空档内应停住");
        // 空档结束后继续推进。
        assert!(at(1.0) > at(0.84), "空档后必须继续走");

        // 全程单调不倒退。
        let mut prev = at(0.0);
        let mut t = 0.0;
        while t <= 4.82 {
            let value = at(t);
            assert!(value >= prev, "t={t} 时进度倒退：{prev} -> {value}");
            prev = value;
            t += 0.02;
        }
    }

    /// 行尾恰好走到 1.0（最后一个词结束 == 行结束，实测数据就是这个形状）。
    #[test]
    fn highlight_fraction_reaches_one_at_line_end() {
        let raw = "[0,2000]<0,1200,0>前半<1200,800,0>末字";
        let line = &parse_lrc(raw)[0];

        assert!((line.highlight_fraction(2.0) - 1.0).abs() < 1e-6);
        // 最后一词走一半时是 3/4（前 2 字 + 末词 1/2）。
        assert!(
            (line.highlight_fraction(1.6) - 0.75).abs() < 1e-3,
            "got {}",
            line.highlight_fraction(1.6)
        );
    }

    /// 走字必须在行结束处走到 1.0，并一直亮到下一句接管。
    ///
    /// "走不完"的根因是走满的瞬间同时也是取消高亮的瞬间，
    /// `progress == 1.0` 那一帧没机会被画出来。现在不再提前取消：
    /// 整行亮着，直到下一句开始。
    #[test]
    fn highlight_stays_lit_until_the_next_line_takes_over() {
        // 本行 10.0~12.0，下一句 13.0 开始（中间空 1s，与实测数据形状一致）。
        let line = &parse_lrc("[10000,2000]<0,2000,0>整句")[0];

        assert!(
            (line.highlight_fraction(12.0) - 1.0).abs() < 1e-6,
            "12.0s 应走满"
        );
        // 走满之后到下一句之前，保持高亮，不再"先变暗"。
        assert!(line.is_active_at(12.0, Some(13.0)));
        assert!(
            line.is_active_at(12.5, Some(13.0)),
            "下一句开始前必须一直亮着"
        );
        assert!(line.is_active_at(12.99, Some(13.0)));
        // 下一句开始当即让位。
        assert!(!line.is_active_at(13.0, Some(13.0)));
    }

    /// 每个字按**自己真实的演唱时长**推进，不能按行内时间线性摊平。
    ///
    /// 线性摊平会让拖长音的字走得飞快（"最后一个字唰一下就过去了"）。
    #[test]
    fn chars_advance_by_their_own_duration() {
        // 2.0s 一行，3 个字：
        //   "AB" 占 0~0.5s（快），"C" 占 0.5~2.0s（拖长音 1.5s）。
        let line = &parse_lrc("[0,2000]<0,500,0>AB<500,1500,0>C")[0];

        // t=1.25 是 C 的中间：已唱完 2 个字 + C 的一半 = 2.5/3 = 0.833。
        // 若按行内时间线性摊平，这里只有 1.25/2 = 0.625，最后一个字会明显走得快。
        let at_mid_c = line.highlight_fraction(1.25);
        assert!(
            (at_mid_c - 0.833).abs() < 5e-3,
            "拖长音的字应按自身时长推进，期望 0.833，实际 {at_mid_c}"
        );

        // C 走一半（0.5 + 0.75 = 1.25s）刚好一半宽 —— 末字速度与时长成正比。
        assert!((line.highlight_fraction(0.5) - 2.0 / 3.0).abs() < 5e-3);
        assert!((line.highlight_fraction(2.0) - 1.0).abs() < 1e-6);
    }

    /// 没有行时长（普通 LRC）时退化成"亮到下一句开始"。
    #[test]
    fn plain_lrc_stays_lit_until_next_line() {
        let line = &parse_lrc("[00:10.00]普通行")[0];
        assert_eq!(line.end_seconds, line.start_seconds, "普通 LRC 没有时长");
        assert!(line.is_active_at(10.5, Some(14.0)));
        assert!(!line.is_active_at(14.0, Some(14.0)), "下一句开始即让位");
        // 没有下一句就一直亮着。
        assert!(line.is_active_at(99.0, None));
    }

    /// 词文本不含词间空格，而 `text` 含空格 —— 字符位置必须以 `text` 为准。
    ///
    /// 这是"最后一个字不亮就切走"的根因：词字符数（34）与文本字符数（43）
    /// 不一致时，若按词字符累加，亮光位置会一路偏移，末尾整段对不上。
    #[test]
    fn char_timeline_aligns_with_text_not_words() {
        // 逐字标签里词后带空格（汽水真实形态）：空格属于 text，但不属于词文本。
        let line = &parse_lrc("[0,3000]<0,1000,0>ab <1000,1000,0>cd <2000,1000,0>ef")[0];
        assert_eq!(line.text, "ab cd ef", "原文保留空格");
        assert_eq!(line.text.chars().count(), 8);
        let (done, total) = line.chars_revealed(3.0).expect("应有逐字轴");
        assert_eq!(total, 8.0, "总字符数必须是 text 的长度（含空格）");
        assert_eq!(done, 8.0, "走满时每个字符都要算上");

        // 中途：`ab` 唱完那一刻，已完成字符数应落在 [2, 3]：
        // 2 = 两个字符都亮完；3 = 词间的零时长空格也被算作完成（它的时间窗是
        // [1.0, 1.0]，恰好在边界上，两种都合理）。关键是**不能超过 3**，
        // 否则说明后面的词被提前算进来了。
        let (done, _) = line.chars_revealed(1.0).expect("应有逐字轴");
        assert!(
            (2.0..=3.0).contains(&done),
            "1.0s 应只亮完前 2~3 个字符，得到 {done}"
        );
    }

    /// 词前的空格不能算进该词的时长。
    ///
    /// 旧实现返回扫描起点（可能指向空格），于是 `cd` 的 1.0s 被摊成 3 份
    /// （空格 + c + d），`c` 要等到 1.333s 才开始亮。
    #[test]
    fn leading_space_is_not_charged_to_the_word() {
        // `ab` 0~1s，`cd` 1~2s，`ef` 2~3s
        let line = &parse_lrc("[0,3000]<0,1000,0>ab <1000,1000,0>cd <2000,1000,0>ef")[0];
        assert_eq!(line.text, "ab cd ef");

        // `ab` 唱完、还没进 `cd`：最多算到 2~3 个字符
        // （3 = 词间零时长空格在边界上也被算作完成，见上一个测试的说明）。
        let (done, _) = line.chars_revealed(1.0).expect("应有逐字轴");
        assert!((2.0..=3.0).contains(&done), "1.0s 应只亮完 ab，得到 {done}");

        // 关键断言：`cd` 从 1.0s 就开始，而不是 1.333s。
        // 1.25s 时 `c` 已走了一半 -> 3.5 个字符。
        // 若词前空格被摊进词时长，`c` 要到 1.333s 才开始，这里只会是 3.0。
        let (done, _) = line.chars_revealed(1.25).expect("应有逐字轴");
        assert!(
            (done - 3.5).abs() < 1e-3,
            "1.25s 应亮到 c 的一半（3.5），得到 {done}——偏小说明空格被摊进了词时长"
        );
    }

    /// 走满之后 `done` 必须等于 `total`，否则最后一个字永远不亮。
    #[test]
    fn completed_line_reveals_every_char() {
        let line = &parse_lrc("[0,2000]<0,1000,0>ab<1000,1000,0>cd")[0];
        let (done, total) = line.chars_revealed(line.end_seconds).expect("应有逐字轴");
        assert_eq!(done, total, "走到行结束必须一个字符都不少");
        // 稍微超过也要保持走满。
        let (done, total) = line.chars_revealed(99.0).expect("应有逐字轴");
        assert_eq!(done, total);
    }

    /// 词与原文完全对不上时不能崩，且仍能走满。
    #[test]
    fn mismatched_words_still_reveal() {
        let line = LyricLine::new(
            0.0,
            2.0,
            "实际歌词".to_string(),
            vec![LyricWord {
                start_seconds: 0.0,
                end_seconds: 1.0,
                text: "对不上的词".to_string(),
            }],
            true,
        );
        let (done, total) = line.chars_revealed(2.0).expect("应有逐字轴");
        assert_eq!(total, 4.0);
        assert_eq!(done, total, "对不上时也要能走满，不能卡住");
    }

    /// 逐字时间轴只算一次：连着问两遍拿到的是同一块内存（#357）。
    ///
    /// 歌词页 60fps 重绘，每帧问一次；重算的代价是每帧一次
    /// `Vec<Option<_>>` + 若干 `Vec<char>` 的分配。
    #[test]
    fn char_timeline_is_computed_once() {
        let line = &parse_lrc("[0,2000]<0,1000,0>你<1000,1000,0>好")[0];
        let first = line.char_timeline();
        let second = line.char_timeline();
        assert_eq!(first.len(), 2, "两个字符两段");
        assert_eq!(first.as_ptr(), second.as_ptr(), "同一个对象上不能重算一遍");
    }

    /// 时间轴的每段结束时刻必须单调不减：`chars_revealed` 判的是「位置 >= 结束」，
    /// 结束时刻一回退，亮光就会先停住、再跳回更早的区间（看着像倒着走一段）。
    ///
    /// 用例要带**空档**：词与词之间的空档靠左右邻字均分，那条路才可能让结束
    /// 时刻回退；两个词首尾相接的输入本来就单调，测不出东西。
    #[test]
    fn char_timeline_ends_are_monotonic() {
        let line = &parse_lrc("[0,2000]<0,1000,0>你 <1000,1000,0>好")[0];
        let timeline = line.char_timeline();
        assert!(
            timeline.windows(2).all(|pair| pair[0].1 <= pair[1].1),
            "结束时刻不能回退：{timeline:?}"
        );
    }

    /// 超长歌词收到就裁断，且不 panic（#357）：行数、整份字节数、单行词数三条都封顶。
    ///
    /// 仓库里踩过按字节切的坑：把一个汉字劈成两半，`&str` 从此不能再用。
    /// 这里专门用三字节的「长」拼到 512 KiB 之外，落点必然在字中间。
    #[test]
    fn oversized_lyrics_are_truncated_on_receipt() {
        // 三千行 → 只剩 2000 行。
        let many: String = (0..3000)
            .map(|index| format!("[00:{:02}.00]第{index}行\n", index % 60))
            .collect();
        assert_eq!(parse_lrc(&many).len(), LYRICS_MAX_LINES);

        // 一行 900 KiB 中文 → 切到 512 KiB 以内，且切在字符边界上。
        let long = format!("[00:01.00]{}", "长".repeat(300_000));
        let lines = parse_lrc(&long);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].text.len() <= LYRICS_MAX_BYTES,
            "单行字节数必须有上限，实际 {}",
            lines[0].text.len()
        );
        assert!(
            lines[0].text.chars().all(|character| character == '长'),
            "切在字符中间会切出半个汉字"
        );

        // 一行一千个逐字标签 → 只留前 500 个，逐字轴仍然可用。
        let mut dense = String::from("[0,600000]");
        for index in 0..1000 {
            dense.push_str(&format!("<{},100,0>字", index * 100));
        }
        let lines = parse_lrc(&dense);
        assert_eq!(lines[0].words.len(), LYRICS_MAX_WORDS);
        let (done, total) = lines[0]
            .chars_revealed(1.0)
            .expect("裁断之后逐字轴还得能用");
        assert!(done <= total);
    }

    /// 时间戳乱序时也要留最早的：不按文档顺序提前截断，最早的一行即使排在最后也得留。
    /// 凑两千多行（整份仍 < 512 KiB），把最早的一行放到末尾来钉住这一点。
    #[test]
    fn out_of_order_lines_still_keep_the_earliest() {
        let mut raw = String::new();
        while raw.len() < 240_000 {
            raw.push_str("[1000,1]a\n");
        }
        raw.push_str("[0,1]b\n");
        let lines = parse_lrc(&raw);
        assert!(
            lines.iter().any(|line| line.text == "b"),
            "排在文档末尾的最早一行不能被丢"
        );
    }

    /// 512 KiB 的切点落在一行中间时，退回上一个完整行尾，别给渲染层留半句。
    #[test]
    fn truncate_lyrics_falls_back_to_a_line_boundary() {
        let mut raw = String::from("[00:00.00]first\n");
        raw.push_str("[00:00.00]");
        raw.push_str(&"x".repeat(LYRICS_MAX_BYTES + 10));
        let cut = truncate_lyrics(&raw);
        assert!(cut.len() <= LYRICS_MAX_BYTES);
        assert_eq!(cut, "[00:00.00]first", "切点落在行中间时要退到上一个完整行");
    }

    /// 切点正好是换行：上一行本来就是完整的，保留它，别退回更早的换行。
    ///
    /// 特意把第二行的 `\n` 顶到 LYRICS_MAX_BYTES：没有修复时 rfind 会退到第一行
    /// 的换行、把第二行整条丢掉，这条断言就会红。
    #[test]
    fn truncate_lyrics_keeps_a_line_ending_at_the_cutoff() {
        let mut raw = String::from("[00:00.00]first\n");
        raw.push_str("[00:00.01]");
        let pad = LYRICS_MAX_BYTES - raw.len();
        raw.push_str(&"a".repeat(pad));
        raw.push('\n');
        raw.push_str("[00:00.02]tail");
        let cut = truncate_lyrics(&raw);
        assert_eq!(cut.len(), LYRICS_MAX_BYTES, "切点紧挨换行时整行都要留");
        assert!(cut.contains("[00:00.01]"), "切点紧挨换行时上一行也要留");
        assert!(!cut.contains("tail"));
    }

    /// 没有声明行时长时，行尾由**全部**逐字标签决定：截掉第 500 个之后的词
    /// 不能让行提前结束，否则最后几个字拿到零长度区间，永远亮不起来。
    #[test]
    fn truncating_words_does_not_pull_the_line_end_earlier() {
        let mut raw = String::from("[00:00.00]");
        for index in 0..501 {
            raw.push_str(&format!("<{},1000,0>字", index * 1000));
        }
        let lines = parse_lrc(&raw);
        assert_eq!(lines[0].words.len(), LYRICS_MAX_WORDS);
        assert!(
            (lines[0].end_seconds() - 501.0).abs() < 1e-6,
            "行尾要按全部 501 个标签算，实际 {}",
            lines[0].end_seconds
        );
    }

    /// 外推：同一拍快照内按本地时钟连续推进，快照变化时重新锚定。
    #[test]
    fn extrapolation_advances_within_a_snapshot_tick() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let anchor = (t0, 10.0);
        let lookahead = 0.25;

        // 快照还是 10.0，过了 50ms → 外推到 10.05
        let (pos, _) = extrapolate_position(
            anchor,
            10.0,
            t0 + Duration::from_millis(50),
            200.0,
            lookahead,
        );
        assert!((pos - 10.05).abs() < 1e-6, "got {pos}");

        // 快照跳到 10.1（音频线程写了新值）→ 立即以新值为准，不叠加旧外推
        let (pos, new_anchor) = extrapolate_position(
            anchor,
            10.1,
            t0 + Duration::from_millis(100),
            200.0,
            lookahead,
        );
        assert!((pos - 10.1).abs() < 1e-6, "got {pos}");
        assert!((new_anchor.1 - 10.1).abs() < 1e-6);
    }

    /// 快照长期不动（卡顿 / 缓冲）时，外推必须有上限，不能跑到声音前面。
    #[test]
    fn extrapolation_is_capped_when_the_snapshot_stalls() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let (pos, _) =
            extrapolate_position((t0, 5.0), 5.0, t0 + Duration::from_secs(5), 200.0, 0.25);
        assert!((pos - 5.25).abs() < 1e-6, "最多外推 250ms，got {pos}");
    }

    /// 外推不能超过曲目时长。
    #[test]
    fn extrapolation_never_exceeds_duration() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let (pos, _) =
            extrapolate_position((t0, 199.9), 199.9, t0 + Duration::from_secs(1), 200.0, 0.25);
        assert!(pos <= 200.0, "got {pos}");
    }

    /// 单调性：外推不能让位置倒退（倒退比慢半拍更刺眼）。
    #[test]
    fn extrapolation_never_goes_backwards() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut anchor = (t0, 0.0);
        let mut last = 0.0f64;
        // 模拟快照每 100ms 更新、UI 每 16ms 读一次
        for frame in 0..30u64 {
            let now = t0 + Duration::from_millis(frame * 16);
            let snapshot = (frame * 16 / 100) as f64 * 0.1;
            let (pos, next) = extrapolate_position(anchor, snapshot, now, 200.0, 0.25);
            assert!(pos >= last - 1e-9, "第 {frame} 帧倒退了：{last} -> {pos}");
            last = pos;
            anchor = next;
        }
        assert!(last > 0.3, "应当持续推进到 0.3 以上，got {last}");
    }

    /// 比例必须单调递增：不能出现“倒回去”。
    #[test]
    fn highlight_fraction_never_goes_backwards() {
        let raw = "[0,3000]<0,1000,0>甲<1000,1000,0>乙<2000,1000,0>丙";
        let line = &parse_lrc(raw)[0];
        let mut last = -1.0f32;
        let mut t = 0.0;
        while t <= 3.0 {
            let value = line.highlight_fraction(t);
            assert!(value >= last, "t={t} 时倒退了：{last} -> {value}");
            assert!((0.0..=1.0).contains(&value));
            last = value;
            t += 0.05;
        }
        assert!((last - 1.0).abs() < 1e-6);
    }

    #[test]
    fn duration_label_formats() {
        let mut track = TrackItem {
            duration_seconds: 236,
            ..Default::default()
        };
        assert_eq!(track.duration_label(), "03:56");
        track.duration_seconds = 0;
        assert_eq!(track.duration_label(), "--:--");
    }

    /// 当前行号：前奏退回第一行，唱到哪句算哪句，唱完停在最后一句。
    #[test]
    fn active_line_falls_back_to_the_first_line_and_sticks_to_the_last() {
        let lines = parse_lrc("[00:10.00]一\n[00:20.00]二\n[00:30.00]三");
        assert_eq!(active_line_index(&[], 5.0), None, "没有歌词就没有当前句");
        assert_eq!(
            active_line_index(&lines, 5.0),
            Some(0),
            "前奏阶段渲染侧要停在第一句上"
        );
        assert_eq!(active_line_index(&lines, 10.0), Some(0), "行首当刻就算这句");
        assert_eq!(active_line_index(&lines, 19.9), Some(0));
        assert_eq!(active_line_index(&lines, 20.0), Some(1));
        assert_eq!(
            active_line_index(&lines, 99.0),
            Some(2),
            "最后一句唱完不回退"
        );
    }

    /// 空歌词时按汽水官方的 `vocal` 口径分：2 是纯音乐，其余是暂无歌词。
    #[test]
    fn classify_lyrics_uses_vocal_for_empty_lyrics() {
        assert_eq!(classify_lyrics(&[], 2), LyricsKind::Instrumental);
        assert_eq!(classify_lyrics(&[], 1), LyricsKind::Empty);
        assert_eq!(classify_lyrics(&[], 0), LyricsKind::Empty);
    }

    /// 汽水实测的两种占位句：带逐字标签的增强 LRC 解析后也要认出来。
    #[test]
    fn classify_lyrics_recognizes_soda_notices() {
        let classical = parse_lrc(
            "[24910,127380]<0,130,0>此<130,60,0>歌<190,110,0>曲<4440,180,0>为<19720,180,0>无<37600,180,0>需<91680,170,0>添<91850,170,0>加<93280,180,0>歌<99120,180,0>词<122520,180,0>的<122960,180,0>音<125200,2180,0>乐",
        );
        assert_eq!(classical.len(), 1);
        assert_eq!(classical[0].text(), "此歌曲为无需添加歌词的音乐");
        assert_eq!(classify_lyrics(&classical, 1), LyricsKind::Instrumental);

        let loyal = parse_lrc(
            "[950,2790]<0,190,0>此<190,200,0>歌<390,200,0>曲<590,190,0>为<780,190,0>没<970,180,0>有<1150,180,0>填<1330,190,0>词<1520,180,0>的<1700,210,0>纯<1910,180,0>音<2090,170,0>乐 <2260,190,0>请<2450,180,0>欣<2630,160,0>赏",
        );
        assert_eq!(loyal[0].text(), "此歌曲为没有填词的纯音乐 请欣赏");
        assert_eq!(classify_lyrics(&loyal, 2), LyricsKind::Instrumental);
    }

    /// 常见中文占位句、多行占位句都算纯音乐；超过 3 行不判，避免误伤。
    #[test]
    fn classify_lyrics_handles_common_notices_and_multiple_lines() {
        let lines =
            parse_lrc("[00:00.00]纯音乐，请欣赏\n[00:03.00]此歌曲为没有填词的纯音乐，请您欣赏");
        assert_eq!(lines.len(), 2);
        assert_eq!(classify_lyrics(&lines, 1), LyricsKind::Instrumental);

        let too_many = parse_lrc(
            "[00:00.00]纯音乐，请欣赏\n[00:01.00]纯音乐，请欣赏\n[00:02.00]纯音乐，请欣赏\n[00:03.00]纯音乐，请欣赏",
        );
        assert_eq!(too_many.len(), 4);
        assert_eq!(classify_lyrics(&too_many, 1), LyricsKind::Lines);
    }

    /// 正常歌词、近似文本、正常歌词里混了占位句，都不能误判成纯音乐。
    #[test]
    fn classify_lyrics_keeps_normal_lyrics() {
        let normal = parse_lrc("[00:01.00]我喜欢纯音乐\n[00:02.00]但这不是占位句");
        assert_eq!(classify_lyrics(&normal, 2), LyricsKind::Lines);

        let mixed = parse_lrc("[00:01.00]纯音乐，请欣赏\n[00:02.00]真正的歌词");
        assert_eq!(classify_lyrics(&mixed, 2), LyricsKind::Lines);

        assert!(!is_instrumental_notice("我喜欢纯音乐"));
        assert!(!is_instrumental_notice("这首歌没有歌词"));
        assert!(!is_instrumental_notice("这不是纯音乐，请欣赏"));
        assert!(!is_instrumental_notice("这首歌无需添加歌词"));
        assert!(!is_instrumental_notice(""));
        assert!(is_instrumental_notice("纯音乐，请欣赏"));
        assert!(is_instrumental_notice("此歌曲为无需添加歌词的音乐"));
        assert!(is_instrumental_notice("此歌曲为没有填词的纯音乐 请欣赏"));
    }
}
