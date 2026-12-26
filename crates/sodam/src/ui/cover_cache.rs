//! 有预算下限、**按显示尺寸解码**的封面缓存（照 sonora 的 `ArtworkCache` 移植）。
//!
//! gpui 的默认图片加载是「原分辨率解码」：歌词页原图 960×960 解出来就是 ~3.7MB，
//! 几十张就吃掉几百 MB 显存/堆。sonora 的做法是让缓存 key 带上**目标边长 `edge`**，
//! 解码后先 `resize_exact` 到实际显示尺寸再交给 gpui，于是 48px 的缩略图只占 64×64。
//!
//! 预算 64MiB 起步，并随一个满屏像素增长；再加 512 条的条数上限。
//! （sonora 实测 footprint 67MB / IOAccelerator 8.4MB。）

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use gpui::{
    App, AppContext, Asset, AssetLogger, Entity, Global, ImageCache, ImageCacheError, RenderImage,
    Resource, Window,
};
use image::{imageops, DynamicImage, Frame, ImageFormat, RgbaImage};
use sodam_core::log_outlet::{self, log_event, LogLevel, LogTopic};

/// 缓存预算下限（超出后淘汰）；实际预算 = `max(这个, 一个满屏像素)`。
const CACHE_BYTES: usize = 64 * 1024 * 1024;
/// 条数上限。
const CACHE_ITEMS: usize = 512;
/// 解码边长向上取整到 64 的倍数（2 的幂会让像素数最多翻 4 倍）。
const EDGE_STEP: u32 = 64;
/// 解码边长上限：列表缩略图 40pt、卡片封面 156pt，最大的真实请求是歌词页那面
/// 封面（`min(40vh, 30vw)`，3 倍屏约 1500 物理像素）。
///
/// 钳到 2048：歌词页那面封面在 2560×1440 的窗口上是 576pt、3 倍屏 1728 物理
/// 像素，钳到 1024 就是凭空少一档分辨率。单张纹理 2048²×4 = 16 MiB。
/// 原先跟「原图 4096」一样取 4096，万一某处按大尺寸要图，缓存里就会留下一张
/// 4096²×4 = 64 MiB 的纹理，八张并排就是半个 GB。
const MAX_SAMPLE_EDGE: u32 = 2048;

type Key = (Resource, u32);

/// 一个 widget 的显示尺寸 → 解码边长（物理像素，向上取整到 [`EDGE_STEP`]）。
pub fn sample_edge(size: f32, scale: f32) -> u32 {
    let physical = (size * scale).ceil().max(1.0) as u32;
    physical.next_multiple_of(EDGE_STEP).min(MAX_SAMPLE_EDGE)
}

/// 解码源：`(资源, 目标边长)`，因此同一张图在不同尺寸下是不同缓存项。
#[derive(Clone, Hash)]
struct CoverSource {
    resource: Resource,
    edge: u32,
}

enum CoverLoader {}

impl Asset for CoverLoader {
    type Source = CoverSource;
    type Output = Result<Arc<RenderImage>, ImageCacheError>;

    fn load(
        source: Self::Source,
        cx: &mut App,
    ) -> impl std::future::Future<Output = Self::Output> + Send + 'static {
        let asset_source = cx.asset_source().clone();
        let svg_renderer = cx.svg_renderer();
        async move {
            let bytes = match &source.resource {
                Resource::Path(path) => std::fs::read(path.as_ref())
                    .map_err(|err| ImageCacheError::Io(Arc::new(err)))?,
                Resource::Embedded(path) => asset_source
                    .load(path)
                    .ok()
                    .flatten()
                    .map(|data| data.into_owned())
                    .ok_or_else(|| {
                        ImageCacheError::Asset(format!("封面资源不存在：{path}").into())
                    })?,
                Resource::Uri(uri) => {
                    return Err(ImageCacheError::Asset(
                        format!("封面缓存不支持远程 URL：{uri}").into(),
                    ));
                }
            };
            // 非栅格（SVG 图标之类）交给 gpui 的 svg 渲染器。
            let Ok(format) = image::guess_format(&bytes) else {
                // 矢量图没有像素，渲染成本全看它声明的画布：先读尺寸，超了就不给它
                // 进渲染器的机会（30000×30000 铺开就是几个 GB）。
                let size = match sodam_core::decode::svg_verdict(
                    &bytes,
                    sodam_core::decode::MAX_IMAGE_EDGE,
                ) {
                    sodam_core::decode::SvgVerdict::Within(size) => size,
                    sodam_core::decode::SvgVerdict::TooLarge => {
                        log_svg_rejected("too_large", &source.resource, source.edge);
                        return Err(ImageCacheError::Asset(
                            "矢量图声明尺寸超过上限，已跳过渲染".into(),
                        ));
                    }
                    sodam_core::decode::SvgVerdict::NotSvg => {
                        log_svg_rejected("not_svg", &source.resource, source.edge);
                        return Err(ImageCacheError::Asset(
                            "不是可识别的矢量图，已跳过渲染".into(),
                        ));
                    }
                    sodam_core::decode::SvgVerdict::Unsupported => {
                        log_svg_rejected("unsupported_dtd", &source.resource, source.edge);
                        return Err(ImageCacheError::Asset(
                            "矢量图声明里有无法处理的 DTD/实体，已跳过渲染".into(),
                        ));
                    }
                };
                // 按显示尺寸渲染：声明画布比目标边长大就按比例缩小，
                // 否则一张 4096×4096 的矢量图会渲出 64 MiB 的纹理。
                let scale = svg_render_scale(&size, source.edge);
                return svg_renderer
                    .render_single_frame(&bytes, scale)
                    .map_err(|err| {
                        log_svg_rejected("render_failed", &source.resource, source.edge);
                        ImageCacheError::Asset(format!("渲染矢量图失败：{err}").into())
                    });
            };
            let image = decode_resized(&bytes, format, source.edge)?;
            Ok(Arc::new(RenderImage::new(vec![Frame::new(image)])))
        }
    }
}

/// 矢量图被拒的原因留一条日志：错误只进缓存，用户那边看不见。
///
/// 带路径与目标边长：封面一多，只给 reason 查不出是哪张被拒的。
fn log_svg_rejected(reason: &str, resource: &Resource, edge: u32) {
    // 资源标识只在真被拒时才拼：热路径上不做用不上的分配。
    let label = match resource {
        Resource::Path(path) => path.to_string_lossy().to_string(),
        Resource::Embedded(path) => path.to_string(),
        Resource::Uri(uri) => uri.to_string(),
    };
    let edge = edge.to_string();
    log_event(
        LogLevel::Warn,
        LogTopic::App,
        "cover_cache_svg_rejected",
        &[
            ("reason", reason),
            ("path", label.as_str()),
            ("edge", edge.as_str()),
        ],
    );
}

/// 解码 + 居中裁方 + 缩到 `edge` + RGBA→BGRA（gpui 要 BGRA）。
fn decode_resized(
    bytes: &[u8],
    format: ImageFormat,
    edge: u32,
) -> Result<RgbaImage, ImageCacheError> {
    let image = sodam_core::decode::image_bytes_with_format(bytes, format)
        .map_err(|err| ImageCacheError::Other(Arc::new(err.into())))?;
    Ok(artwork_frame(image, edge))
}

/// 矢量图按目标边长渲染的比例。
///
/// 声明画布比目标边长小就按原尺寸渲（`edge` 是 0 表示不缩）；大就按比例缩，
/// 让渲出来的纹理跟栅格那条路一样是「按显示尺寸解码」。
fn svg_render_scale(size: &sodam_core::decode::SvgSize, edge: u32) -> f32 {
    if edge == 0 {
        return 1.0;
    }
    // 只有能当渲染尺寸用的两维才算比例：绝对长度，或百分比按 `viewBox` 折算
    // （渲染器对百分比也是拿 `viewBox` 当内禀尺寸）。相对单位（`1em`）退回
    // `viewBox` 的是假尺寸——渲染器会把 `1em` 解析成 12px，拿它算比例会算出
    // 0 像素的短边，所以那种情况按原尺寸渲。
    if !size.scaled {
        return 1.0;
    }
    let (Some(width), Some(height)) = (size.width, size.height) else {
        return 1.0;
    };
    let shortest = width.min(height);
    let longest = width.max(height);
    if shortest <= 0.0 || longest <= 0.0 {
        return 1.0;
    }
    let target = edge as f64 / longest;
    // 短边至少留 2 像素：渲染器按比例算像素时会取整，短边截成 0 就直接渲染
    // 失败（InvalidSize）。这是对渲染器缩放的保守假设，不猜它的内部常数。
    // 缩不到位（目标比例会把短边压到 2 像素以下）就不缩，交给渲染器按原尺寸画。
    let floor = 2.0 / shortest;
    if target < floor {
        1.0
    } else {
        target.min(1.0) as f32
    }
}

/// 裁成中心正方形并缩到 `edge`；原图不大于 `edge`（或 `edge == 0`）时保持原样。
fn artwork_frame(image: DynamicImage, edge: u32) -> RgbaImage {
    let (width, height) = (image.width(), image.height());
    let side = width.min(height);
    let image = if edge == 0 || side <= edge {
        image
    } else {
        let square = if width == height {
            image
        } else {
            image.crop_imm((width - side) / 2, (height - side) / 2, side, side)
        };
        if side > edge.saturating_mul(2) {
            square.thumbnail_exact(edge, edge)
        } else {
            square.resize_exact(edge, edge, imageops::FilterType::Triangle)
        }
    };
    let mut rgba = image.into_rgba8();
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    rgba
}

struct Cached {
    value: Result<Arc<RenderImage>, ImageCacheError>,
    bytes: usize,
    /// 内存缓存 LRU 用的单调时钟；系统挂起期间可能不走。
    used: Instant,
    /// 磁盘淘汰用的墙钟显示时间。与 `used` 分开存，挂起恢复后不会把旧记录“推新”。
    shown_at: SystemTime,
}

/// 全局安装的封面缓存实体。
struct Installed(Entity<CoverImageCache>);

impl Global for Installed {}

/// 封面缓存。`cover()` 在渲染时拿不到 `cx`，所以实例通过 `Global` 暴露。
pub struct CoverImageCache {
    items: HashMap<Key, Cached>,
    /// 这台机器上查询过的全部 (资源, 边长) 组合（PR #348 三轮审查）：
    /// gpui 的 asset 缓存按这个 key 记结果（含失败），而失败结果可能还没进
    /// `items` 就被下载成功的回调撞上——失效时要把**查询过**的 key 全部
    /// 从 gpui 缓存里清掉，不能只看 items 里已落账的那些。
    ///
    /// 四审（L254）换成 `HashSet`：查询路径每帧都走，用 Vec 查重是线性扫描，
    /// 浏览历史长了以后缓存命中都要先扫几千条。
    touched: HashSet<Key>,
    bytes: usize,
    /// 见过的最大的窗口像素字节数（预算会向它看齐）。
    screen: usize,
}

impl CoverImageCache {
    /// 取全局实例（没有就创建）。启动时调一次即可。
    pub fn entity(cx: &mut App) -> Entity<Self> {
        if let Some(installed) = cx.try_global::<Installed>() {
            return installed.0.clone();
        }
        let entity = cx.new(|_cx| Self {
            items: HashMap::new(),
            touched: HashSet::new(),
            bytes: 0,
            screen: 0,
        });
        cx.set_global(Installed(entity.clone()));
        entity
    }

    /// 这个路径的封面重新下好了：清掉它之前留下的**失败**缓存条目，并把
    /// gpui 侧的对应 asset 一并移除（PR #348 二轮审查）。不清的话读错误会
    /// 永久滞留——`load_at` 缓存错误、`evict` 排除失败条目、gpui 的 asset
    /// 缓存也只认第一次结果，重新下好的封面在同一尺寸上永远拿不回来。
    /// 失败条目没有纹理要还（`drop_image` 分支只是防御），不需要 window。
    pub fn invalidate_failed(&mut self, path: &Path, cx: &mut App) {
        let resource = Resource::from(path.to_path_buf());
        // gpui 侧按「查询过」的全部边长清 asset（PR #348 三轮审查）：失败结果
        // 可能还在解码任务里没落进 items，只清 items 会漏——在飞解码回来会
        // 把旧失败重新发布到 asset 缓存，路径已被替换也救不回来。
        let edges: Vec<u32> = self
            .touched
            .iter()
            .filter(|(res, _)| *res == resource)
            .map(|(_, edge)| *edge)
            .collect();
        for edge in &edges {
            cx.remove_asset::<AssetLogger<CoverLoader>>(&CoverSource {
                resource: resource.clone(),
                edge: *edge,
            });
        }
        // 本缓存里该资源的条目全部作废（含成功的：路径内容已被替换）。
        let stale: Vec<Key> = self
            .items
            .keys()
            .filter(|(res, _)| *res == resource)
            .cloned()
            .collect();
        for key in stale {
            if let Some(cached) = self.items.remove(&key) {
                self.bytes = self.bytes.saturating_sub(cached.bytes);
                if let Ok(image) = cached.value {
                    cx.drop_image(image, None);
                }
            }
        }
        // 已失效的查询记录清掉，touched 不无限增长；之后同边长的新查询会
        // 重新入账。
        self.touched.retain(|(res, _)| *res != resource);
    }

    fn budget(&self) -> usize {
        CACHE_BYTES.max(self.screen)
    }

    /// 最近显示时间快照：`路径 → 最后一次布局/绘制时见到的墙钟时间`。
    ///
    /// `load_at` 在每次布局/绘制命中时记录墙钟时间；这里不做换算，直接导出，避免
    /// `Instant` 在系统挂起期间停走导致旧记录被“推新”。只在渲染线程只读采样，不加锁、
    /// 不碰文件系统。同一路径可能因目标边长不同而有多条缓存，取其中最近的一次；解码失败
    /// 的条目没画出来，不算显示。快照只覆盖仍在内存缓存里的封面，其余封面会退回 mtime。
    pub fn last_shown_times(&self) -> HashMap<PathBuf, SystemTime> {
        let mut latest: HashMap<&Path, SystemTime> = HashMap::new();
        for ((resource, _edge), cached) in &self.items {
            if cached.value.is_err() {
                continue;
            }
            let Resource::Path(path) = resource else {
                continue;
            };
            let path = path.as_ref();
            let seen = latest.entry(path).or_insert(cached.shown_at);
            *seen = (*seen).max(cached.shown_at);
        }
        latest
            .into_iter()
            .map(|(path, shown)| (path.to_path_buf(), shown))
            .collect()
    }

    /// 按「资源 + 目标边长」取图；未解码完返回 `None`（gpui 会在完成后重绘）。
    pub fn load_at(
        &mut self,
        resource: &Resource,
        edge: u32,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = (resource.clone(), edge);
        // 记一笔「这个资源 × 边长查询过」（四审 L254）：HashSet 插入就是查重，
        // 不再对历史做线性扫描。
        self.touched.insert(key.clone());
        if let Some(cached) = self.items.get_mut(&key) {
            cached.used = Instant::now();
            cached.shown_at = SystemTime::now();
            return Some(cached.value.clone());
        }

        let viewport = window.viewport_size();
        let scale = window.scale_factor();
        let screen =
            (viewport.width.as_f32() * viewport.height.as_f32() * scale * scale) as usize * 4;
        self.screen = self.screen.max(screen);

        let source = CoverSource {
            resource: resource.clone(),
            edge,
        };
        let Some(value) = window.use_asset::<AssetLogger<CoverLoader>>(&source, cx) else {
            // 还在解码；完成后 gpui 会主动重绘，下一帧再问一次。
            return None;
        };

        let bytes = value
            .as_ref()
            .ok()
            .and_then(|image| image.as_bytes(0).map(<[u8]>::len))
            .unwrap_or(0);
        self.items.insert(
            key,
            Cached {
                value: value.clone(),
                bytes,
                used: Instant::now(),
                shown_at: SystemTime::now(),
            },
        );
        self.bytes = self.bytes.saturating_add(bytes);
        self.evict(window, cx);
        Some(value)
    }

    /// 预算和条数都没超就不用淘汰；条数按含新插入的这一张算。
    fn needs_eviction(bytes: usize, items: usize, budget: usize) -> bool {
        bytes > budget || items > CACHE_ITEMS
    }

    /// 超出预算就按 LRU 淘汰，并把纹理交还 gpui（`drop_image`）。
    ///
    /// 严格按预算淘汰：正在显示的封面每帧都会被 touch、排在队尾，自然最后被选中。
    fn evict(&mut self, window: &mut Window, cx: &mut App) {
        let budget = self.budget();
        if !Self::needs_eviction(self.bytes, self.items.len(), budget) {
            return;
        }

        let mut candidates: Vec<(Key, Instant)> = self
            .items
            .iter()
            .filter(|(_, cached)| cached.value.is_ok())
            .map(|(key, cached)| (key.clone(), cached.used))
            .collect();
        candidates.sort_unstable_by_key(|(_, used)| *used);

        for (key, _) in candidates {
            if !Self::needs_eviction(self.bytes, self.items.len(), budget) {
                break;
            }
            // 至少留一张（正在显示的那个）。
            if self.items.len() <= 1 {
                break;
            }
            if let Some(cached) = self.items.remove(&key) {
                self.bytes = self.bytes.saturating_sub(cached.bytes);
                if let Ok(image) = cached.value {
                    cx.drop_image(image, Some(window));
                }
            }
        }

        if log_outlet::enabled(LogLevel::Debug, LogTopic::App) {
            let held = self.items.len().to_string();
            let kib = (self.bytes / 1024).to_string();
            let budget_kib = (budget / 1024).to_string();
            log_event(
                LogLevel::Debug,
                LogTopic::App,
                "cover_cache_stats",
                &[
                    ("held", held.as_str()),
                    ("kib", kib.as_str()),
                    ("budget_kib", budget_kib.as_str()),
                ],
            );
        }
    }
}

/// 在渲染线程采样一次「最近显示时间」，供后台封面淘汰使用。
///
/// 不要在 `CoverImageCache::update` 内部调用：那里已经可变借用了缓存实体。
pub fn shown_snapshot(cx: &mut App) -> HashMap<PathBuf, SystemTime> {
    CoverImageCache::entity(cx).read(cx).last_shown_times()
}

impl ImageCache for CoverImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        // 不带尺寸的调用（兜底）：edge = 0 表示保留原图。
        self.load_at(resource, 0, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_cache(screen: usize) -> CoverImageCache {
        CoverImageCache {
            items: HashMap::new(),
            touched: HashSet::new(),
            bytes: 0,
            screen,
        }
    }

    #[test]
    fn budget_floor_is_64_mib() {
        assert_eq!(empty_cache(0).budget(), 64 * 1024 * 1024);
    }

    #[test]
    fn budget_still_follows_larger_screen() {
        let full_screen = 100 * 1024 * 1024;
        assert_eq!(empty_cache(full_screen).budget(), full_screen);
    }

    #[test]
    fn item_limit_needs_eviction_at_513() {
        // 这里只关心条数，预算直接用生产值；64MiB 本身由 budget_floor 测试锁住。
        let budget = CACHE_BYTES;
        // 512 放得下，513 就超；没到条数但超预算也要淘汰。
        assert!(
            !CoverImageCache::needs_eviction(0, 512, budget),
            "512 条不淘汰"
        );
        assert!(
            CoverImageCache::needs_eviction(0, 513, budget),
            "第 513 条触发淘汰"
        );
        assert!(
            CoverImageCache::needs_eviction(budget + 1, 1, budget),
            "没到条数但超预算也要淘汰"
        );
    }

    #[test]
    fn sample_edge_rounds_up_to_step() {
        assert_eq!(sample_edge(48.0, 1.0), 64);
        assert_eq!(sample_edge(48.0, 2.0), 128);
        assert_eq!(sample_edge(160.0, 1.0), 192);
    }

    #[test]
    fn sample_edge_caps_and_floors() {
        assert_eq!(sample_edge(0.0, 1.0), 64, "最小 1 物理像素 → 64");
        assert_eq!(sample_edge(10_000.0, 2.0), MAX_SAMPLE_EDGE);
    }

    #[test]
    fn artwork_frame_downsizes_and_swaps_channels() {
        // 200x100 红图 → edge 64：裁方后缩到 64x64，且 R/B 互换。
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            200,
            100,
            image::Rgba([10, 20, 30, 255]),
        ));
        let out = artwork_frame(image, 64);
        assert_eq!(out.width(), 64);
        assert_eq!(out.height(), 64);
        let px = out.get_pixel(0, 0).0;
        assert_eq!([px[0], px[2]], [30, 10], "R 与 B 应互换");
    }

    #[test]
    fn artwork_frame_keeps_small_images() {
        let image =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(32, 32, image::Rgba([1, 2, 3, 255])));
        let out = artwork_frame(image, 128);
        assert_eq!((out.width(), out.height()), (32, 32));
    }

    /// 矢量图按目标边长缩着渲：声明画布比目标大就按比例缩，
    /// 小于等于目标就按原尺寸渲。
    #[test]
    fn svg_render_scale_follows_the_requested_edge() {
        let size =
            |bytes: &[u8]| sodam_core::decode::svg_declared_size(bytes).expect("应读出声明尺寸");
        let big = br#"<svg xmlns="http://www.w3.org/2000/svg" width="4096" height="4096"></svg>"#;
        assert!((svg_render_scale(&size(big), 256) - 0.0625).abs() < 1e-6);
        let small = br#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"></svg>"#;
        assert_eq!(svg_render_scale(&size(small), 256), 1.0);
        // edge = 0 是「不缩」的兜底调用。
        assert_eq!(svg_render_scale(&size(big), 0), 1.0);
        // 没有声明尺寸就不知道该缩多少，按原尺寸渲。
        assert_eq!(
            svg_render_scale(&sodam_core::decode::SvgSize::default(), 256),
            1.0
        );
    }

    /// 细长图（4096×1）按目标边长缩下去会让短边被截成 0 像素，渲染直接失败：
    /// 缩不到短边 2 像素时干脆不缩，交给渲染器按原尺寸画。
    #[test]
    fn svg_render_scale_keeps_the_short_side_at_least_two_pixels() {
        let px = |width: f64, height: f64| sodam_core::decode::SvgSize {
            width: Some(width),
            height: Some(height),
            scaled: true,
        };
        let wide = px(4096.0, 1.0);
        assert_eq!(svg_render_scale(&wide, 256), 1.0, "短边留不住就不缩");
        let tall = px(1.0, 4096.0);
        assert_eq!(svg_render_scale(&tall, 256), 1.0, "竖着的细长图同理");
        // 正常比例不受影响。
        let square = px(4096.0, 4096.0);
        assert!((svg_render_scale(&square, 256) - 0.0625).abs() < 1e-6);
        // 相对单位（`1em`）退回 viewBox 得到的是假尺寸，不拿来算比例。
        let estimated = sodam_core::decode::SvgSize {
            width: Some(4096.0),
            height: Some(4096.0),
            scaled: false,
        };
        assert_eq!(svg_render_scale(&estimated, 256), 1.0);
        // 百分比按 viewBox 折算出来的尺寸能算比例（渲染器也这么算）：
        // `width="100%" viewBox="0 0 4096 4096"` 要按目标边长缩，否则渲出 64 MiB 纹理。
        let percent = sodam_core::decode::SvgSize {
            width: Some(4096.0),
            height: Some(4096.0),
            scaled: true,
        };
        assert!((svg_render_scale(&percent, 256) - 0.0625).abs() < 1e-6);
    }

    fn decoded_1x1() -> Result<Arc<RenderImage>, ImageCacheError> {
        Ok(Arc::new(RenderImage::new(vec![Frame::new(
            RgbaImage::new(1, 1),
        )])))
    }

    /// 同一路径的不同解码尺寸取最近一次显示；解码失败不算显示。
    #[test]
    fn last_shown_times_reports_latest_display_per_path() {
        use std::time::Duration;

        let mut cache = empty_cache(0);
        let path = PathBuf::from("/cache/covers/0000-160.img");
        let failed = PathBuf::from("/cache/covers/0001-160.img");
        let now = Instant::now();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let entry = |value, used, shown_at| Cached {
            value,
            bytes: 0,
            used,
            shown_at,
        };

        cache.items.insert(
            (Resource::from(path.clone()), 64),
            entry(
                decoded_1x1(),
                now - Duration::from_secs(30),
                wall - Duration::from_secs(30),
            ),
        );
        cache.items.insert(
            (Resource::from(path.clone()), 160),
            entry(
                decoded_1x1(),
                now - Duration::from_secs(5),
                wall - Duration::from_secs(5),
            ),
        );
        cache.items.insert(
            (Resource::from(failed.clone()), 64),
            entry(
                Err(ImageCacheError::Io(Arc::new(std::io::Error::other(
                    "decode failed",
                )))),
                now,
                wall,
            ),
        );

        let shown = cache.last_shown_times();
        assert_eq!(
            shown.get(&path),
            Some(&(wall - Duration::from_secs(5))),
            "同一路径取最近一次显示"
        );
        assert!(!shown.contains_key(&failed), "没画出来的不能当成显示");
    }
}
