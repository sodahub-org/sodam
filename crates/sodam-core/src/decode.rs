//! 远端字节的解码闸门：解码只有这一个入口，上限也只有这一份。
//!
//! 一张图解出多少像素由服务端说了算，用户没法预防。封面缓存、托盘图标、
//! 取主色原先各解各的，谁也管不住对方；这里把宽高上限
//! （[`MAX_IMAGE_EDGE`]）和单次分配上限（[`MAX_DECODE_BYTES`]）收成一份，
//! 超限的字节一律当解码失败，界面显示占位图，不会把内存吃满。
//!
//! 矢量图没有像素，只能先读它声明的尺寸（[`svg_within_limit`]）：真按
//! 30000×30000 去渲就是几个 GB，宁可这张图不显示。
//!
//! 别绕过这里直接调 `image::load_from_memory` 一类函数：`clippy.toml` 把它们
//! 列进了禁止项，仓库内置的图标、以及测试里读回自己编出来的字节，都在调用
//! 点写了显式放行。这道禁令只管自由函数；自己 `ImageReader::new(..).decode()`
//! 拦不住，那种写法靠 review。

use image::{DynamicImage, ImageError, ImageFormat};

/// 单边像素上限。超过它的图不显示。
pub const MAX_IMAGE_EDGE: u32 = 4096;

/// 单次解码允许分配的上限：256 MiB。
///
/// 4096×4096 的 8 位 RGBA 是 64 MiB，16 位图翻到 128 MiB，都在这条线内。
/// 注意这条在 `image` 里是「非严格」限制：只有 PNG 解码器真按它卡分配，
/// JPEG / GIF / WebP 只吃尺寸检查。所以真正兜底的是 [`MAX_IMAGE_EDGE`]。
pub const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;

/// 只读前这么多字节找 `<svg>` 标签：正常文档的开头就是它，
/// 没有的话说明这份字节本来也不是能用的矢量图。
const SVG_HEAD_BYTES: usize = 8 * 1024;

fn limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_EDGE);
    limits.max_image_height = Some(MAX_IMAGE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    limits
}

/// 按内容猜格式再解码，带尺寸与分配上限。
///
/// 上限在解码器分配像素前就判掉，所以就算真收到一张 20000×20000 的图，
/// 也不会先分配 1.6 GB 再失败。
pub fn image_bytes(bytes: &[u8]) -> Result<DynamicImage, ImageError> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes));
    reader.limits(limits());
    reader.with_guessed_format()?.decode()
}

/// 已经知道格式时走这条（调用方多半刚做完 `image::guess_format`）。
pub fn image_bytes_with_format(
    bytes: &[u8],
    format: ImageFormat,
) -> Result<DynamicImage, ImageError> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes));
    reader.limits(limits());
    reader.set_format(format);
    reader.decode()
}

/// 矢量图声明的尺寸是否在上限内。
///
/// 读 `width` / `height` / `viewBox`，只要**读得出的那几边**里有一条越线就丢，
/// 不管另一边是不是百分比：`width="30000" height="100%"` 一样拦。
/// 一条都读不出来的放行——尺寸交给渲染器按容器算，这里只拦「明说了自己很大」的。
pub fn svg_within_limit(bytes: &[u8], max_edge: u32) -> bool {
    match svg_largest_side(bytes) {
        Some(side) => side <= f64::from(max_edge),
        None => true,
    }
}

/// 从 `<svg ...>` 开标签里读出它会导致多大的位图；读不出来返回 `None`。
///
/// 规则：
/// * 宽高都给了绝对长度 → 那就是渲染尺寸，`viewBox` 只是坐标系，不参与判断
///   （小图标配一个大坐标系很常见，按 viewBox 拒会误伤）；
/// * 有一边是百分比或干脆没给 → 渲染尺寸算不出来，把读得出的边和 `viewBox`
///   一起看，取其中最大的那条。`width="30000" height="100%"` 这样也要拦住。
///
/// 只认 `width` / `height` / `viewBox` 三种写法（贡献者图和封面缓存里的矢量图
/// 都是这三种）。`style="width:30000px"` 这类 CSS 写法这里不解析，读不出就
/// 放行——这道闸的目标是拦住「明说了自己很大」的图，不是做完整的 SVG 解析器。
fn svg_largest_side(bytes: &[u8]) -> Option<f64> {
    let head = &bytes[..bytes.len().min(SVG_HEAD_BYTES)];
    let text = String::from_utf8_lossy(head);
    let open = text.find("<svg")?;
    let rest = &text[open + "<svg".len()..];
    let tag = &rest[..rest.find('>')?];

    let width = attr_value(tag, "width").and_then(absolute_length);
    let height = attr_value(tag, "height").and_then(absolute_length);
    if let (Some(width), Some(height)) = (width, height) {
        return Some(width.max(height));
    }
    let mut sides: Vec<f64> = [width, height].into_iter().flatten().collect();
    if let Some((width, height)) = attr_value(tag, "viewBox").and_then(view_box_size) {
        sides.extend([width, height]);
    }
    sides.into_iter().max_by(f64::total_cmp)
}

/// 开标签里 `name="值"` / `name='值'` 的值。`name` 必须是完整属性名
/// （`idwidth` 里的 `width` 不算）。
fn attr_value<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = tag;
    while let Some(index) = rest.find(name) {
        let head_ok = rest[..index]
            .chars()
            .next_back()
            .is_none_or(|prev| !is_name_char(prev));
        rest = &rest[index + name.len()..];
        if !head_ok {
            continue;
        }
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        let quote = value.chars().next()?;
        if quote != '"' && quote != '\'' {
            continue;
        }
        let body = &value[1..];
        return body.find(quote).map(|end| &body[..end]);
    }
    None
}

fn is_name_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '-' || character == '_'
}

/// `640` / `640px` 这类绝对长度；百分比、`em` 这类相对单位返回 `None`。
fn absolute_length(value: &str) -> Option<f64> {
    let value = value.trim();
    let digits: String = value
        .chars()
        .take_while(|character| character.is_ascii_digit() || *character == '.')
        .collect();
    let number: f64 = digits.parse().ok()?;
    let unit = value[digits.len()..].trim();
    if unit.is_empty() || unit.eq_ignore_ascii_case("px") {
        Some(number)
    } else {
        None
    }
}

/// `viewBox="0 0 30000 30000"` 的后两个数就是宽高。
fn view_box_size(value: &str) -> Option<(f64, f64)> {
    let numbers: Vec<f64> = value
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<f64>().ok())
        .collect();
    match numbers.as_slice() {
        [_, _, width, height, ..] => Some((*width, *height)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 编一张真图再解：只给 PNG 头的话，切断的字节本来就会失败，
    /// 证明不了上限真的拦住了东西。4097×1 只有十几 KB，上限失灵也不会拖垮 CI。
    fn png(width: u32, height: u32) -> Vec<u8> {
        let rgba = image::RgbaImage::from_pixel(width, height, image::Rgba([9, 9, 9, 255]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(&mut std::io::Cursor::new(&mut bytes), ImageFormat::Png)
            .expect("编码 PNG");
        bytes
    }

    #[test]
    fn rejects_image_wider_than_the_edge_cap() {
        assert!(
            image_bytes(&png(4097, 1)).is_err(),
            "4097 宽必须被拒，不能真去分配"
        );
    }

    #[test]
    fn accepts_image_at_the_edge_cap() {
        let decoded = image_bytes(&png(4096, 1)).expect("4096 宽是边界内");
        assert_eq!(decoded.width(), 4096);
    }

    #[test]
    fn known_format_path_enforces_the_same_cap() {
        let bytes = png(1, 4097);
        assert!(image_bytes_with_format(&bytes, ImageFormat::Png).is_err());
        assert!(image_bytes_with_format(&png(1, 8), ImageFormat::Png).is_ok());
    }

    #[test]
    fn rejects_svg_declaring_an_enormous_canvas() {
        let svg = br#"<?xml version="1.0"?>
            <svg xmlns="http://www.w3.org/2000/svg" width="30000" height="30000"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    #[test]
    fn rejects_svg_that_is_enormous_only_through_viewbox() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 30000 30000"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    #[test]
    fn accepts_a_normal_contributors_svg() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="640" height="160" viewBox="0 0 640 160"><g/></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 百分比宽高读不出像素，退回 viewBox；两者都没有的放行，交给渲染器按容器算。
    #[test]
    fn relative_sizes_fall_back_and_missing_sizes_pass() {
        let percent = br#"<svg width="100%" height="100%" viewBox="0 0 800 200"></svg>"#;
        assert!(svg_within_limit(percent, MAX_IMAGE_EDGE));
        let percent_huge = br#"<svg width="100%" height="100%" viewBox="0 0 9000 200"></svg>"#;
        assert!(!svg_within_limit(percent_huge, MAX_IMAGE_EDGE));
        assert!(svg_within_limit(
            br#"<svg><path d="M0 0"/></svg>"#,
            MAX_IMAGE_EDGE
        ));
    }

    /// 一边说死、一边写百分比：说死的那边越线一样要拦，不能因为另一边算不出来就放行。
    #[test]
    fn one_absolute_side_over_the_cap_is_enough_to_reject() {
        let svg = br#"<svg width="30000" height="100%"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
        let svg = br#"<svg width="100%" height="30000"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 宽高都是绝对长度时它就是渲染尺寸：小图标配一个大坐标系很常见，
    /// 不能因为 viewBox 大就把这张图丢掉。
    #[test]
    fn small_icon_with_a_large_coordinate_system_still_passes() {
        let svg = br#"<svg width="24" height="24" viewBox="0 0 9000 9000"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
        // 反过来，宽高自己超限照样拒，跟 viewBox 无关。
        let svg = br#"<svg width="9000" height="9000" viewBox="0 0 24 24"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// `id="width"` 这种值里的字符串不能被当成属性名。
    #[test]
    fn attribute_lookup_needs_a_whole_name() {
        let svg = br#"<svg id="width" width="32" height="32"></svg>"#;
        assert_eq!(svg_largest_side(svg), Some(32.0));
    }
}
