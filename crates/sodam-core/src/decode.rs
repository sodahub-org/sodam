//! 远端字节的解码闸门：解码只有这一个入口，上限也只有这一份。
//!
//! 宽高上限（[`MAX_IMAGE_EDGE`]）和输出缓冲预算（[`MAX_DECODE_BYTES`]）收在
//! 一起，超限的字节一律当解码失败，界面显示占位图，不会把内存吃满。
//!
//! 矢量图没有像素，先读它声明的尺寸（[`svg_verdict`]）：真按 30000×30000
//! 去渲就是几个 GB，宁可这张图不显示。
//!
//! 别绕过这里直接调 `image::load_from_memory` 一类函数：`clippy.toml` 把它们
//! 列成了禁止项（含 `ImageReader::decode`），仓库内置的图标、测试里读回自己
//! 编的字节、以及本模块自己的解码入口在调用点显式放行。

use image::{DynamicImage, ImageError, ImageFormat};

/// 单边像素上限。超过它的图不显示。
pub const MAX_IMAGE_EDGE: u32 = 4096;

/// 单次解码的输出缓冲预算：256 MiB（尽力而为，不是硬上限）。
///
/// 4096×4096 的 8 位 RGBA 是 64 MiB，16 位图翻到 128 MiB，都在这条线内。
/// `image` 对每种格式都会先按这条预算预留输出缓冲（GIF 还会把临时帧也算进去），
/// 但各解码器自己的内部临时分配它管不全。所以真正兜底的是 [`MAX_IMAGE_EDGE`]。
pub const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;

/// 只读前这么多字节找 `<svg>` 标签。正常文档的开头就是它；再往前是
/// XML 声明和注释，超过这个窗口还找不到开标签的，按可疑处理（不放行）。
const SVG_HEAD_BYTES: usize = 64 * 1024;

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
// 禁令里也有 ImageReader::decode：这个入口就是它，只放行自己。
#[allow(clippy::disallowed_methods)]
pub fn image_bytes(bytes: &[u8]) -> Result<DynamicImage, ImageError> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes));
    reader.limits(limits());
    reader.with_guessed_format()?.decode()
}

/// 已经知道格式时走这条（调用方多半刚做完 `image::guess_format`）。
#[allow(clippy::disallowed_methods)]
pub fn image_bytes_with_format(
    bytes: &[u8],
    format: ImageFormat,
) -> Result<DynamicImage, ImageError> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes));
    reader.limits(limits());
    reader.set_format(format);
    reader.decode()
}

/// 矢量图声明的尺寸。某一维读不出来（相对单位、没写）是 `None`。
#[derive(Debug, Clone, Copy, Default)]
pub struct SvgSize {
    pub width: Option<f64>,
    pub height: Option<f64>,
    /// 两维都能当成**渲染尺寸**来算比例：绝对长度，或百分比按 `viewBox` 折算
    /// （渲染器对百分比也是拿 `viewBox` 当内禀尺寸）。
    ///
    /// 相对单位（`1em` / `ex`）退回 `viewBox` 得到的不算——那不是渲染器真正会
    /// 用的尺寸，拿它算比例会算出 0 像素的短边。
    pub scaled: bool,
}

impl SvgSize {
    /// 读得出的那几边里最大的一条。
    pub fn largest(&self) -> Option<f64> {
        match (self.width, self.height) {
            (Some(width), Some(height)) => Some(width.max(height)),
            (Some(width), None) => Some(width),
            (None, Some(height)) => Some(height),
            (None, None) => None,
        }
    }
}

/// 矢量图过了尺寸这道闸没有、为什么。
pub enum SvgVerdict {
    /// 在上限内（或没声明尺寸）。带上的尺寸用来算渲染比例。
    Within(SvgSize),
    /// 声明的尺寸超过上限。
    TooLarge,
    /// 连开标签都读不到：这份字节不是可用的矢量图。
    NotSvg,
    /// 声明清单不放心（参数实体、实体条数超上限）：拒绝，但成因跟尺寸、跟
    /// 「不是矢量图」都不是一回事，调用方的文案要分开说。
    Unsupported,
}

/// 矢量图声明的尺寸；读不出来返回 `None`。
///
/// 生产代码走 [`svg_verdict`]（它连「超限 / 不是矢量图」也一并给出）；
/// 这个函数只给测试与「只要尺寸」的调用点用。
pub fn svg_declared_size(bytes: &[u8]) -> Option<SvgSize> {
    match probe_svg(bytes) {
        SvgProbe::Declared(size) => Some(size),
        SvgProbe::Undeclared | SvgProbe::NotSvg | SvgProbe::Unsupported => None,
    }
}

/// 矢量图能不能交给渲染器，以及为什么不能。
///
/// 尺寸超限、声明清单不放心、与「压根不是矢量图」是三种不同的原因：
/// 调用方给用户的提示要分开说，不然会把人往尺寸上限上引。
pub fn svg_verdict(bytes: &[u8], max_edge: u32) -> SvgVerdict {
    let cap = f64::from(max_edge);
    match probe_svg(bytes) {
        SvgProbe::Declared(size) => {
            let over = size.width.is_some_and(|width| width > cap)
                || size.height.is_some_and(|height| height > cap);
            if over {
                SvgVerdict::TooLarge
            } else {
                SvgVerdict::Within(size)
            }
        }
        SvgProbe::Undeclared => SvgVerdict::Within(SvgSize::default()),
        SvgProbe::NotSvg => SvgVerdict::NotSvg,
        SvgProbe::Unsupported => SvgVerdict::Unsupported,
    }
}

/// 矢量图声明的尺寸是否在上限内。
///
/// 读 `width` / `height` / `viewBox`，读得出的那几边里有一条越线就丢，
/// 不管另一边是不是百分比：`width="30000" height="100%"` 一样拦。
/// 开了标签却没声明尺寸的放行（尺寸交给渲染器按容器算）；连开标签都找不到的
/// 按可疑拒绝——这份字节是要交给矢量渲染器的，尺寸读不出来就不能默认没事。
pub fn svg_within_limit(bytes: &[u8], max_edge: u32) -> bool {
    matches!(svg_verdict(bytes, max_edge), SvgVerdict::Within(_))
}

/// 矢量图能读出什么。
enum SvgProbe {
    /// 至少读出了一维。
    Declared(SvgSize),
    /// 找到了开标签，但没声明任何可读的长度。
    Undeclared,
    /// 连开标签都没找到：这份字节要么不是矢量图，要么把声明藏得太深。
    NotSvg,
    /// 有读不懂或用不了的声明（参数实体、实体条数超上限）：当可疑拒绝，
    /// 别跟「不是矢量图」混成一个结论。
    Unsupported,
}

/// 读一份矢量图声明了什么。
///
/// 规则：
/// * 宽高都给了绝对长度 → 那就是渲染尺寸，`viewBox` 只是坐标系，不参与判断
///   （小图标配一个大坐标系很常见，按 viewBox 拒会误伤）；
/// * 有一边是百分比 → 按 `viewBox` 的对应边折算（`3000%` 配 1000 的 `viewBox`
///   就是 30000）；`viewBox` 也没有就算不出这一维；
/// * 有一边是相对单位（em / ex）→ 算不出像素，这一维退回 `viewBox` 的对应边
///   （不精确，但比放行安全）。
///
/// 只认 `width` / `height` / `viewBox` 三种属性。`style="width:30000px"` 这类
/// CSS 写法这里不解析——这道闸的目标是拦住「明说了自己很大」的图，不是做完整
/// 的 SVG 解析器。
fn probe_svg(bytes: &[u8]) -> SvgProbe {
    let head = &bytes[..bytes.len().min(SVG_HEAD_BYTES)];
    let text = String::from_utf8_lossy(head);
    let Some(tag) = find_open_tag(&text) else {
        return SvgProbe::NotSvg;
    };

    // 文档自己声明的内部实体先收起来：渲染器会展开它们，闸门也得展开。
    // 有读不懂/用不了的声明（参数实体、实体超上限）时当可疑拒绝，
    // 别让认不出的引用被当成「没声明尺寸」放行。
    let Some(entities) = internal_entities(&text) else {
        return SvgProbe::Unsupported;
    };
    let attrs = parse_attrs(tag);
    // 尺寸相关的值里如果还有认不出的引用（未声明、环、太深、超总量），渲染器未必
    // 认同这个结论——按可疑拒绝，别把「读不出尺寸」当「没声明尺寸」放行。
    for key in ["width", "height", "viewBox"] {
        if let Some(value) = attr(&attrs, key) {
            if decode_refs(value, &entities).contains('&') {
                return SvgProbe::Unsupported;
            }
        }
    }
    let width_length =
        attr(&attrs, "width").map_or(Length::Unknown, |value| parse_length(value, &entities));
    let height_length =
        attr(&attrs, "height").map_or(Length::Unknown, |value| parse_length(value, &entities));
    let view_box = attr(&attrs, "viewBox").and_then(|value| view_box_size(value, &entities));

    // 百分比接 viewBox 的对应边折算；相对单位（em / ex）算不出像素，当没写。
    // 负的长度按「读不出」处理：规范里这种值不渲染，放行无害；带着负数去比
    // 上限反而会算出「小于上限」这种看着安全的错觉。
    let resolve = |length: Length, basis: Option<f64>| match length {
        Length::Px(pixels) if pixels > 0.0 => Some(pixels),
        Length::Px(_) => None,
        Length::Percent(percent) => basis.map(|basis| percent / 100.0 * basis),
        Length::Unknown => None,
    };
    // 解不出来的那一维退回 viewBox 的对应边：它不精确，但比放行安全。
    let resolved_width = resolve(width_length, view_box.map(|(width, _)| width));
    let resolved_height = resolve(height_length, view_box.map(|(_, height)| height));
    let width = resolved_width.or(view_box.map(|(width, _)| width));
    let height = resolved_height.or(view_box.map(|(_, height)| height));

    if width.is_none() && height.is_none() {
        return SvgProbe::Undeclared;
    }
    // 能拿来算渲染比例的两维：绝对长度，或百分比按 viewBox 折算（渲染器同样
    // 拿 viewBox 当内禀尺寸）。相对单位退回 viewBox 的不算，那是假尺寸。
    let scaled = resolved_width.is_some() && resolved_height.is_some();
    SvgProbe::Declared(SvgSize {
        width,
        height,
        scaled,
    })
}

/// 找到 `<svg ...>` 开标签的内容（不含首尾）。
///
/// 没声明尺寸、或声明的是相对单位（`1em`）又没给 `viewBox` → 读不出尺寸，
/// 这种按「交给渲染器按容器算」放行：渲染器把 `1em` 解析成 12px，画布很小。
/// 明说了自己很大（绝对长度超上限）才拦。
///
/// 只认**第一个真正的元素**：注释、XML 声明、DOCTYPE 都先跳过去。直接搜
/// `<svg` 会在注释里停下——`<!-- <svg width="24"> -->` 里的假标签会让人
/// 读到一个漂亮的 24×24，真那张 30000×30000 的画布照旧送进渲染器。
///
/// 结束位置按 XML 的规矩找：**引号里的 `>` 不算标签结束**
/// （`aria-label="a>b"` 是合法的），否则后面的宽高会被整段丢掉。
fn find_open_tag(text: &str) -> Option<&str> {
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find('<') {
        let start = cursor + offset;
        let rest = &text[start..];
        if rest.starts_with("<!--") {
            // 注释：跳到 `-->`。没闭合的注释当没找到开标签。
            let end = rest.find("-->")?;
            cursor = start + end + "-->".len();
            continue;
        }
        if rest.starts_with("<!DOCTYPE") {
            // DOCTYPE 整条吃完：内部子集 `[...]` 与引号里的 `>` 都不算声明结束
            // （`<!DOCTYPE svg [<!ENTITY decoy '> <svg width="24"/>'>]>` 里
            // 藏着假标签，只跳到第一个 `>` 会选中它）。
            let end = skip_declaration(rest)?;
            cursor = start + end;
            continue;
        }
        if rest.starts_with("<?") {
            // 处理指令跳到 `?>`（不是第一个 `>`）：`<?probe > <svg width="32"> ?>`
            // 里藏着假标签，只跳到 `>` 会选中它。
            let end = rest.find("?>")?;
            cursor = start + end + 2;
            continue;
        }
        if rest.starts_with("<!") {
            // 其它声明：跳到下一个 `>`。
            let end = rest.find('>')?;
            cursor = start + end + 1;
            continue;
        }
        // 取开标签的名字（`<` 之后到空白 / `/` / `>` 之前），要等于 `svg`
        // 或带命名空间前缀的 `前缀:svg`；`<svgfoo>` 这种不算。
        let name_end = rest[1..].find(|character: char| {
            character.is_whitespace() || character == '/' || character == '>'
        });
        let name = match name_end {
            Some(end) => &rest[1..1 + end],
            None => &rest[1..],
        };
        if !(name == "svg" || name.ends_with(":svg")) {
            // 第一个真正的元素不是 svg：这份字节不是我们要的矢量图。
            return None;
        }
        let after = &rest[1 + name.len()..];
        let end = find_tag_end(after)?;
        return Some(&after[..end]);
    }
    None
}

/// 一条声明（DOCTYPE）的结束位置：引号里的 `>` 与内部子集 `[...]` 都不算结束。
fn skip_declaration(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    let mut subset = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(open) = quote {
            if byte == open {
                quote = None;
            }
            index += 1;
            continue;
        }
        if byte == b'<' && text[index..].starts_with("<!--") {
            index += skip_comment(&text[index..])?;
            continue;
        }
        match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'[' => subset += 1,
            b']' => subset = subset.saturating_sub(1),
            b'>' if subset == 0 => return Some(index + 1),
            _ => {}
        }
        index += 1;
    }
    None
}

/// 一条声明内部子集里的注释：`<!-- ]> <svg width="24"/> -->` 里的 `]>` 不算
/// 子集结束，跳到 `-->` 再说。
fn skip_comment(text: &str) -> Option<usize> {
    let end = text.find("-->")?;
    Some(end + "-->".len())
}

/// 开标签的结束位置：跳过引号里的内容，只认引号外的 `>`。
fn find_tag_end(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(open) => {
                if byte == open {
                    quote = None;
                }
            }
            None => {
                if byte == b'"' || byte == b'\'' {
                    quote = Some(byte);
                } else if byte == b'>' {
                    return Some(index);
                }
            }
        }
        index += 1;
    }
    None
}

/// 开标签的属性表，按 XML 的规矩读：**引号里的内容不算属性名**。
///
/// 逐字符扫，不走「搜索属性名」那套：`data-note='width="30000"'` 里的 `width`
/// 只是另一个属性的值，搜出来会误判成 `width="30000"`。
fn parse_attrs(tag: &str) -> Vec<(&str, &str)> {
    let mut attrs = Vec::new();
    let mut rest = tag;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('/') {
            break;
        }
        let name_end = rest
            .find(|character: char| character.is_whitespace() || character == '=')
            .unwrap_or(rest.len());
        if name_end == 0 {
            // 既不是名字也不是分隔符（孤零零一个 `=` 之类）：吃掉一个字符往前走。
            rest = &rest[rest.chars().next().map_or(1, char::len_utf8)..];
            continue;
        }
        let name = &rest[..name_end];
        rest = &rest[name_end..];
        // `width = "30000"` 这种等号前后带空格的写法 XML 允许，一样要认。
        // 空白在这里就吃掉（写回 `rest`），别留到下一轮再 trim 一遍——一长段空白
        // 配一个畸形属性会让这里退化成平方级扫描。
        let trimmed = rest.trim_start();
        rest = trimmed;
        let Some(after_eq) = rest.strip_prefix('=') else {
            continue;
        };
        let (value, tail) = read_value(after_eq.trim_start());
        attrs.push((name, value));
        rest = tail;
    }
    attrs
}

/// 读一个属性值：带引号的读到配对引号为止，裸值读到空白为止。
fn read_value(text: &str) -> (&str, &str) {
    let quote = text
        .chars()
        .next()
        .filter(|character| *character == '"' || *character == '\'');
    let Some(quote) = quote else {
        let end = text.find(char::is_whitespace).unwrap_or(text.len());
        return (&text[..end], &text[end..]);
    };
    let body = &text[quote.len_utf8()..];
    match body.find(quote) {
        Some(end) => (&body[..end], &body[end + quote.len_utf8()..]),
        None => (body, ""),
    }
}

/// 按属性名取值。先找**完全同名**的，找不到再退回带命名空间前缀的（按本地名）。
/// 先精确后前缀是因为渲染器只认不带前缀的 `width`/`height`/`viewBox`，前缀名只是兜底。
fn attr<'a>(attrs: &[(&'a str, &'a str)], name: &str) -> Option<&'a str> {
    if let Some((_, value)) = attrs.iter().find(|(key, _)| *key == name) {
        return Some(value);
    }
    attrs
        .iter()
        .find(|(key, _)| is_attr_named(key, name))
        .map(|(_, value)| *value)
}

fn is_attr_named(key: &str, name: &str) -> bool {
    key == name || key.rsplit_once(':').is_some_and(|(_, local)| local == name)
}

/// 一个声明长度，读出来是什么量纲。
#[derive(Clone, Copy)]
enum Length {
    /// 绝对长度，已换算成像素。
    Px(f64),
    /// 百分比：只有配上 `viewBox` 的对应边才算得出像素。
    Percent(f64),
    /// 读不出（相对单位、空值、非法数字）。
    Unknown,
}

/// `640` / `24pt` / `3e4` 这类绝对长度换算成像素；百分比单独标出来；
/// 其余当读不出。
///
/// 单位换算按 CSS 的 96dpi 约定：`1in = 96px`、`1pt = 4/3 px`、`1pc = 16px`。
/// 渲染器认这些单位，所以这里也得认，否则 `width="30000pt"` 会被当成读不出
/// 而放行。数字按 SVG 的写法读：正负号、小数、指数都算数（`3e4` 就是 30000）。
fn parse_length(value: &str, entities: &[(String, String)]) -> Length {
    // 先还原引用再 trim：`&#32;30000` 解码后前面带一个空格。
    let decoded = decode_refs(value, entities);
    let Some((number, unit)) = split_number(decoded.trim()) else {
        return Length::Unknown;
    };
    let unit = unit.trim().to_ascii_lowercase();
    match unit.as_str() {
        "" | "px" => Length::Px(number),
        "pt" => Length::Px(number * 4.0 / 3.0),
        "pc" => Length::Px(number * 16.0),
        "in" => Length::Px(number * 96.0),
        "cm" => Length::Px(number * 96.0 / 2.54),
        "mm" => Length::Px(number * 96.0 / 25.4),
        "q" => Length::Px(number * 96.0 / 25.4 / 4.0),
        "%" => Length::Percent(number),
        _ => Length::Unknown,
    }
}

/// 把一段声明切成「数字」和「单位」：数字按 SVG 的语法读（符号、小数、指数）。
fn split_number(value: &str) -> Option<(f64, &str)> {
    let bytes = value.as_bytes();
    let mut index = 0;
    if matches!(bytes.first(), Some(&b'+') | Some(&b'-')) {
        index += 1;
    }
    let integer_start = index;
    index += digits(bytes, index);
    let mut seen_digit = index > integer_start;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let fraction_start = index;
        index += digits(bytes, index);
        seen_digit |= index > fraction_start;
    }
    if !seen_digit {
        return None;
    }
    // 指数部分：`e` / `E` 后面必须真有数字，否则整段当读不出（`3e` 不是数）。
    if matches!(bytes.get(index), Some(&b'e') | Some(&b'E')) {
        let mut cursor = index + 1;
        if matches!(bytes.get(cursor), Some(&b'+') | Some(&b'-')) {
            cursor += 1;
        }
        let exponent_start = cursor;
        cursor += digits(bytes, cursor);
        if cursor == exponent_start {
            return None;
        }
        index = cursor;
    }
    let number = value.get(..index)?.parse::<f64>().ok()?;
    Some((number, value.get(index..)?))
}

/// 从 `from` 起有几个数字字符。
fn digits(bytes: &[u8], from: usize) -> usize {
    bytes[from..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count()
}

/// 展开属性值里的引用：字符引用（`&#51;`）与文档自己声明的内部实体（`&n;`）。
///
/// 渲染器读的是**展开后**的值：`width="&#51;0000"` 或 `width="&n;"`（`n` 声明成
/// 数字/字符引用）在它眼里都是真实尺寸，这里不展开就是给上限留后门。
///
/// 内部实体按声明值递归展开（`n` 的值里还能再引用别的实体），但有深度、展开次数、
/// 总量三道上限；展开不了（环、太深、太多次、超总量）时原样留下 `&`，交给调用方
/// 按「读不出 → 可疑」处理。
fn decode_refs(value: &str, entities: &[(String, String)]) -> String {
    let mut budget = MAX_ENTITY_WORK;
    decode_refs_at(value, entities, 0, &mut budget)
}

fn decode_refs_at(
    value: &str,
    entities: &[(String, String)],
    depth: usize,
    budget: &mut usize,
) -> String {
    if !value.contains('&') {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        let Some(end) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let name = &tail[1..end];
        if let Some(decoded) = decode_entity(name) {
            out.push(decoded);
            rest = &tail[end + 1..];
            continue;
        }
        let can_expand = depth < MAX_ENTITY_DEPTH && *budget > 0;
        match entities.iter().find(|(declared, _)| declared == name) {
            Some((_, literal)) if can_expand => {
                *budget -= 1;
                let expanded = decode_refs_at(literal, entities, depth + 1, budget);
                if out.len() + expanded.len() <= MAX_ENTITY_EXPANSION {
                    out.push_str(&expanded);
                    rest = &tail[end + 1..];
                } else {
                    out.push('&');
                    rest = &tail[1..];
                }
            }
            _ => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// 展开后的实体文本上限：再多就是「读不出」，不是无限展开。
const MAX_ENTITY_EXPANSION: usize = 4096;
/// 内部实体声明的嵌套展开深度上限（防 `<!ENTITY a "&a;">` 这种环）。
const MAX_ENTITY_DEPTH: usize = 8;
/// 实体展开次数上限：只限输出长度挡不住互相引用的指数放大，超了留下 `&` 按读不出处理。
const MAX_ENTITY_WORK: usize = 256;
/// 内部实体声明最多认这么多个。
const MAX_ENTITY_COUNT: usize = 32;

/// 收文档里的内部实体声明（`<!ENTITY name "value">`）。
///
/// 只收字面量值（带引号的），参数实体与外部实体不收。渲染器（usvg）会解析
/// DTD 并展开实体，所以闸门也得展开，否则 `width="&n;"` 在我们眼里是未知、
/// 在渲染器眼里是 30000。
///
/// 两处较真：
/// * 注释里写的 `<!ENTITY ...>` 只是说明文字，不是声明——整段跳过，免得「文档
///   里提到的旧尺寸」被当真、把小图误拒；
/// * 一处真·畸形（名字后没空白、引号没闭合）只跳过这一处，别把后面所有合法声明
///   一并丢掉——渲染器未必跟这里一样容错，丢一条就等于放行一个大值。
///
/// 返回 `None` 表示这份声明清单「不放心」，整份按可疑拒绝：
/// * 参数实体（`<!ENTITY % name ...>`）：它能在 DTD 里展开成我们看不见的普通
///   实体声明（如 `<!ENTITY % d '<!ENTITY n "30000">'>%d;`），那条声明收不到，
///   就会把大值当成「没声明尺寸」放行；
/// * 声明多到超过 [`MAX_ENTITY_COUNT`]：再收下去就要担心名额被诱饵挤占。
fn internal_entities(text: &str) -> Option<Vec<(String, String)>> {
    const KEYWORD: &str = "<!ENTITY";
    let mut entities = Vec::new();
    let mut rest = text;
    while let Some(index) = rest.find(KEYWORD) {
        // 这个 `<!ENTITY` 落在一段注释里：跳到注释之后再找。
        if let Some(open) = rest[..index].rfind("<!--") {
            if let Some(close) = rest[open + 4..].find("-->") {
                let comment_end = open + 4 + close + 3;
                if comment_end > index {
                    rest = &rest[comment_end..];
                    continue;
                }
            }
        }
        let after = &rest[index + KEYWORD.len()..];
        // 参数实体不在正文里用 `%name;`，正文的 `&name;` 只认普通实体；但它能
        // 在 DTD 里展开成我们看不见的普通实体声明（把大值藏起来），所以直接判可疑。
        if after.trim_start().starts_with('%') {
            return None;
        }
        match parse_entity(after) {
            Some((name, value, consumed)) => {
                if entities.len() >= MAX_ENTITY_COUNT {
                    return None;
                }
                entities.push((name, value));
                // 跳到值的右引号之后：值里写着的 `<!ENTITY ...>` 只是文本，不算声明，
                // 否则诱饵能挤占名额。
                rest = &after[consumed..];
            }
            // 真·畸形：只跳过这次 `<!ENTITY`，后面合法声明照收。
            None => rest = after,
        }
    }
    Some(entities)
}

/// 读一条 `<!ENTITY` 之后的 `name "value"`；读不下去返回 `None`。
/// 成功时一并返回从 `text` 起点算起读过的字节数（到值的右引号为止）。
fn parse_entity(text: &str) -> Option<(String, String, usize)> {
    let trimmed = text.trim_start();
    let leading = text.len() - trimmed.len();
    let name_end = trimmed.find(char::is_whitespace)?;
    let name = trimmed[..name_end].trim();
    // 名字里混进引号 / 尖括号说明这处是畸形写法（比如 `n"30000"` 没空格），
    // 不能当合法声明收下。
    if name.is_empty()
        || !name.chars().all(|character| {
            character.is_alphanumeric() || matches!(character, '_' | '-' | '.' | ':')
        })
    {
        return None;
    }
    let after_name = &trimmed[name_end..];
    let quote_start = after_name.find(['"', '\''])?;
    let quote = after_name.as_bytes()[quote_start];
    let value_start = quote_start + 1;
    let value_end = after_name[value_start..].find(quote as char)?;
    let consumed = leading + name_end + value_start + value_end + 1;
    Some((
        name.to_string(),
        after_name[value_start..value_start + value_end].to_string(),
        consumed,
    ))
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = entity.strip_prefix('#')?;
            let code = match number
                .strip_prefix('x')
                .or_else(|| number.strip_prefix('X'))
            {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse::<u32>().ok()?,
            };
            char::from_u32(code)
        }
    }
}

/// `viewBox="0 0 30000 30000"` 的后两个数就是宽高。
///
/// 解析不出来（`viewBox="0 0 100% 100%"` 这类）或宽高非正数时返回 `None`：
/// 这一维按「读不出」处理，交给渲染器按容器算——刻意放行，不是漏判。
fn view_box_size(value: &str, entities: &[(String, String)]) -> Option<(f64, f64)> {
    // SVG 的数字表允许相邻：`viewBox="0 0 30000+30000"` 是四个数，不是两个。
    // 按空白/逗号切开再解析会丢掉第二个 30000，闸门就漏了。
    let decoded = decode_refs(value, entities);
    let mut numbers: Vec<f64> = Vec::with_capacity(4);
    let mut rest = decoded.as_str();
    while numbers.len() < 4 {
        rest = rest
            .trim_start_matches(|character: char| character.is_whitespace() || character == ',');
        if rest.is_empty() {
            break;
        }
        let Some((number, tail)) = split_number(rest) else {
            break;
        };
        numbers.push(number);
        rest = tail;
    }
    match numbers.as_slice() {
        [_, _, width, height, ..] if *width > 0.0 && *height > 0.0 => Some((*width, *height)),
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

    /// 百分比按 viewBox 的对应边折算：`3000%` 配 1000 的坐标系就是 30000，
    /// 不能因为「百分比算不出像素」就放行。
    #[test]
    fn percentage_sizes_resolve_against_the_viewbox() {
        let svg = br#"<svg width="3000%" height="3000%" viewBox="0 0 1000 1000"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
        let svg = br#"<svg width="100%" height="100%" viewBox="0 0 800 200"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 两维都靠百分比解出来了，就不该再拿 viewBox 的原始边长去拒：
    /// `1%` 配 9000 的坐标系渲染出来只有 90px。
    #[test]
    fn resolved_percentages_do_not_fall_back_to_the_raw_viewbox() {
        let svg = br#"<svg width="1%" height="1%" viewBox="0 0 9000 9000"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// `scaled` 要由 probe 真算出来：绝对长度、百分比按 viewBox 折算都算「能缩」，
    /// 相对单位（em）退回 viewBox 的不算（那些用例手搓 SvgSize 盖不到这一层）。
    #[test]
    fn scaled_flag_reflects_how_the_size_was_resolved() {
        let px = br#"<svg width="64" height="64"></svg>"#;
        assert!(svg_declared_size(px).expect("读出尺寸").scaled);
        let percent = br#"<svg width="100%" height="100%" viewBox="0 0 800 200"></svg>"#;
        assert!(svg_declared_size(percent).expect("读出尺寸").scaled);
        let em = br#"<svg width="1em" height="1em" viewBox="0 0 800 200"></svg>"#;
        assert!(!svg_declared_size(em).expect("读出尺寸").scaled);
    }

    /// 渲染器认 CSS 绝对单位：`30000pt` 是 40000px，不能当成「读不出」放行。
    #[test]
    fn absolute_units_are_converted_before_the_check() {
        assert!(!svg_within_limit(
            br#"<svg width="30000pt" height="1"></svg>"#,
            MAX_IMAGE_EDGE
        ));
        assert!(svg_within_limit(
            br#"<svg width="24pt" height="24pt"></svg>"#,
            MAX_IMAGE_EDGE
        ));
    }

    /// 数字按 SVG 的语法读：正负号、小数、指数都算数，`3e4` 就是 30000。
    #[test]
    fn numbers_may_carry_signs_and_exponents() {
        assert!(!svg_within_limit(
            br#"<svg width="3e4" height="1"></svg>"#,
            MAX_IMAGE_EDGE
        ));
        assert!(!svg_within_limit(
            br#"<svg width="+30000" height="1"></svg>"#,
            MAX_IMAGE_EDGE
        ));
        assert!(svg_within_limit(
            br#"<svg width="3e1" height="3e1"></svg>"#,
            MAX_IMAGE_EDGE
        ));
    }

    /// XML 字符引用要先还原：`&#51;0000` 在渲染器眼里就是 `30000`。
    /// 还原出来的空格也要重新 trim，否则 `&#32;30000` 会读成「读不出」。
    #[test]
    fn character_references_are_decoded_before_the_check() {
        let svg = br#"<svg width="&#51;0000" height="1"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
        let svg = br#"<svg width="&#x33;0000" height="1"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
        let svg = br#"<svg width="&#32;30000" height="1"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 别的属性值里写着 `width="30000"` 不算数：那是值，不是属性。
    #[test]
    fn attribute_names_inside_quoted_values_are_ignored() {
        let svg = br#"<svg data-note='width="30000"' width="32" height="32"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
        let size = svg_declared_size(svg).expect("应读出尺寸");
        assert_eq!(size.width, Some(32.0));
    }

    /// `id="width"` 这种值里的字符串不能被当成属性名。
    #[test]
    fn attribute_lookup_needs_a_whole_name() {
        let svg = br#"<svg id="width" width="32" height="32"></svg>"#;
        let size = svg_declared_size(svg).expect("应读出尺寸");
        assert_eq!(size.width, Some(32.0));
        assert_eq!(size.height, Some(32.0));
    }

    /// viewBox 的宽高非正数时整份 viewBox 作废（按「读不出尺寸」处理）。
    ///
    /// SVG 规范里这种 viewBox 本来就不渲染，放行说得过去——正因为是刻意跳过
    /// 判断，更要用测试把意图写死，别让后人当成漏判给「修」回去。
    #[test]
    fn a_view_box_with_a_non_positive_side_is_treated_as_undeclared() {
        let svg = br#"<svg viewBox="0 0 -30000 -30000"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
        let size = svg_declared_size(svg);
        assert_eq!(
            size.map(|size| size.largest()),
            None,
            "非正的 viewBox 读不出尺寸"
        );
    }

    /// 负的长度（`width="-30000"`）同样按「读不出尺寸」处理：不是漏判，
    /// 是规范里这种值本来就不渲染。
    #[test]
    fn a_negative_length_is_treated_as_undeclared() {
        let svg = br#"<svg width="-30000" height="-30000"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
        let size = svg_declared_size(svg);
        assert_eq!(size.map(|size| size.largest()), None, "负的长度读不出尺寸");
    }

    /// DOCTYPE 内部子集里可以藏一个假的 `<svg>`：要选的是真正的根元素。
    #[test]
    fn a_decoy_svg_inside_a_doctype_is_not_the_root() {
        let svg = br#"<!DOCTYPE svg [<!ENTITY decoy '> <svg width="24" height="24"/>'>]>
<svg xmlns="http://www.w3.org/2000/svg" width="30000" height="30000"/>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
        // 真的小根元素仍然放行。
        let svg = br#"<!DOCTYPE svg [<!ENTITY decoy 'x'>]>
<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"/>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 畸形属性（长空白 + 没有等号）不能让解析退化成平方级扫描：
    /// 64 KiB 窗口里的空白一次吃掉，解析次数与长度成正比。
    #[test]
    fn a_malformed_attribute_does_not_blow_up_the_scan() {
        let mut svg = String::from("<svg");
        svg.push_str(&" ".repeat(4096));
        svg.push_str("x width=\"32\" height=\"32\"></svg>");
        let bytes = svg.as_bytes();
        assert!(svg_within_limit(bytes, MAX_IMAGE_EDGE));
    }

    /// 处理指令里也能藏假标签：指令跳到 `?>` 结束，不是第一个 `>`。
    #[test]
    fn a_decoy_svg_inside_a_processing_instruction_is_not_the_root() {
        let svg = br#"<?probe > <svg width="32" height="32"> ?>
<svg xmlns="http://www.w3.org/2000/svg" width="30000" height="30000"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// DOCTYPE 内部子集里的注释里也能藏假标签：`<!-- ]> ... -->` 里的 `]>` 不算
    /// 子集结束。
    #[test]
    fn a_decoy_svg_inside_a_doctype_comment_is_not_the_root() {
        let svg = br#"<!DOCTYPE svg [<!-- ]> <svg width="24" height="24"/> -->]>
<svg xmlns="http://www.w3.org/2000/svg" width="30000" height="30000"/>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 文档自己声明的内部实体：渲染器会展开，闸门也得展开。
    #[test]
    fn an_internal_entity_is_expanded_before_the_size_check() {
        let svg = br#"<?xml version="1.0"?>
<!DOCTYPE svg [<!ENTITY n "30000">]>
<svg xmlns="http://www.w3.org/2000/svg" width="&n;" height="&n;"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
        let svg = br#"<?xml version="1.0"?>
<!DOCTYPE svg [<!ENTITY n "32">]>
<svg xmlns="http://www.w3.org/2000/svg" width="&n;" height="&n;"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 注释里写着的 `<!ENTITY ...>` 只是说明文字，不是声明：真声明是 32 就按 32 放行。
    #[test]
    fn an_entity_mentioned_in_a_comment_is_not_a_declaration() {
        let svg = br#"<?xml version="1.0"?>
<!DOCTYPE svg [
<!-- old: <!ENTITY n "9000"> -->
<!ENTITY n "32">
]>
<svg xmlns="http://www.w3.org/2000/svg" width="&n;" height="&n;"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 一处畸形的 `<!ENTITY`（名字后没空白）不能把后面的合法声明一起丢掉。
    #[test]
    fn a_malformed_entity_does_not_drop_later_ones() {
        let svg = br#"<?xml version="1.0"?>
<!DOCTYPE svg [<!ENTITY n"x"><!ENTITY n "30000">]>
<svg xmlns="http://www.w3.org/2000/svg" width="&n;" height="&n;"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 值里写着的 `<!ENTITY ...>` 只是文本，不算独立声明，也不能挤占名额：
    /// 诱饵 `n '1'` 若被当真，`&n;` 会被解析成 1 而放行，真声明 30000 反而没用。
    #[test]
    fn an_entity_inside_a_value_is_not_a_separate_declaration() {
        let svg = br#"<?xml version="1.0"?>
<!DOCTYPE svg [<!ENTITY a "<!ENTITY n '1'>"><!ENTITY n "30000">]>
<svg xmlns="http://www.w3.org/2000/svg" width="&n;" height="&n;"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 声明多到超过上限：按可疑拒绝，不当成「读不出尺寸」放行。
    #[test]
    fn too_many_entity_declarations_are_rejected() {
        let mut svg = String::from("<?xml version=\"1.0\"?>\n<!DOCTYPE svg [");
        for index in 0..40 {
            svg.push_str(&format!("<!ENTITY e{index} \"1\">"));
        }
        svg.push_str("<!ENTITY n \"30000\">]>\n");
        svg.push_str(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"&n;\" height=\"&n;\"></svg>",
        );
        assert!(!svg_within_limit(svg.as_bytes(), MAX_IMAGE_EDGE));
    }

    /// 参数实体能展开成我们看不见的普通实体声明（把大值藏起来）：按可疑拒绝。
    #[test]
    fn a_parameter_entity_is_rejected() {
        let svg = br#"<?xml version="1.0"?>
<!DOCTYPE svg [<!ENTITY % n "30000"><!ENTITY n "32">]>
<svg xmlns="http://www.w3.org/2000/svg" width="&n;" height="&n;"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 可疑声明要落到 `SvgVerdict::Unsupported`，不能只是 false——调用方的文案押在这个
    /// 分支上，把它并回 TooLarge 得有人在测试里发现。
    #[test]
    fn svg_verdict_reports_unsupported_for_untrusted_declarations() {
        let parameter = br#"<?xml version="1.0"?>
<!DOCTYPE svg [<!ENTITY % n "30000"><!ENTITY n "32">]>
<svg xmlns="http://www.w3.org/2000/svg" width="&n;" height="&n;"></svg>"#;
        assert!(matches!(
            svg_verdict(parameter, MAX_IMAGE_EDGE),
            SvgVerdict::Unsupported
        ));
        // 未声明的引用同样读不出，按可疑拒绝。
        let undeclared = br#"<svg width="&nope;" height="1"></svg>"#;
        assert!(matches!(
            svg_verdict(undeclared, MAX_IMAGE_EDGE),
            SvgVerdict::Unsupported
        ));
    }

    /// 前缀写法（`s:width`）渲染器多半不认，但闸门仍按本地名兜底查一遍，宁可多拦。
    #[test]
    fn namespace_qualified_dimensions_are_still_checked() {
        let big =
            br#"<svg xmlns:s="http://www.w3.org/2000/svg" s:width="30000" s:height="30000"></svg>"#;
        assert!(!svg_within_limit(big, MAX_IMAGE_EDGE));
        let small =
            br#"<svg xmlns:s="http://www.w3.org/2000/svg" s:width="32" s:height="32"></svg>"#;
        assert!(svg_within_limit(small, MAX_IMAGE_EDGE));
        // 前缀写小、不带前缀的真名写大：渲染器用真名，闸门也得按真名的 30000 拒，
        // 不能被先出现的 `x:width="32"` 带偏。
        let trick =
            br#"<svg xmlns:x="urn:x" x:width="32" x:height="32" width="30000" height="30000"></svg>"#;
        assert!(!svg_within_limit(trick, MAX_IMAGE_EDGE));
    }

    /// 内部实体的值里再写字符引用（`&#51;0000`）：展开后按 30000 拦。
    #[test]
    fn a_character_reference_inside_an_entity_value_is_decoded() {
        let big = br#"<?xml version="1.0"?>
<!DOCTYPE svg [<!ENTITY n "&#51;0000">]>
<svg xmlns="http://www.w3.org/2000/svg" width="&n;" height="&n;"></svg>"#;
        assert!(!svg_within_limit(big, MAX_IMAGE_EDGE));
        let small = br#"<?xml version="1.0"?>
<!DOCTYPE svg [<!ENTITY n "&#51;2">]>
<svg xmlns="http://www.w3.org/2000/svg" width="&n;" height="&n;"></svg>"#;
        assert!(svg_within_limit(small, MAX_IMAGE_EDGE));
    }

    /// 实体引用另一个实体（`n` 的值是 `&m;`）要递归展开，不能当成读不出放行。
    #[test]
    fn an_entity_value_naming_another_entity_is_resolved() {
        let big = br#"<?xml version="1.0"?>
<!DOCTYPE svg [<!ENTITY m "30000"><!ENTITY n "&m;">]>
<svg xmlns="http://www.w3.org/2000/svg" width="&n;" height="&n;"></svg>"#;
        assert!(!svg_within_limit(big, MAX_IMAGE_EDGE));
    }

    /// 实体互相成倍引用会指数放大：只限输出长度/深度挡不住次数，预算耗尽要按可疑拒绝，
    /// 用例本身还得秒回（预算有界，不会真去展开 4^4）。
    #[test]
    fn entity_expansion_budget_stops_branching_documents() {
        let mut svg = String::from("<?xml version=\"1.0\"?>\n<!DOCTYPE svg [");
        svg.push_str("<!ENTITY e4 \"30000\">");
        for (outer, inner) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
            let value = format!("&e{inner};").repeat(4);
            svg.push_str(&format!("<!ENTITY e{outer} \"{value}\">"));
        }
        svg.push_str("]>\n");
        svg.push_str(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"&e0;\" height=\"&e0;\"></svg>",
        );
        assert!(matches!(
            svg_verdict(svg.as_bytes(), MAX_IMAGE_EDGE),
            SvgVerdict::Unsupported
        ));
    }

    /// `viewBox` 的数字表允许相邻：`0 0 30000+30000` 是四个数。
    #[test]
    fn adjacent_signed_numbers_in_a_view_box_are_read_separately() {
        // 不声明 width/height：这题考的就是 viewBox 本身。
        let svg = br#"<svg viewBox="0 0 30000+30000"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
        let svg = br#"<svg viewBox="0 0 32+32"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 带命名空间前缀的 SVG 也是矢量图；`<svgfoo>` 不是。
    #[test]
    fn a_namespaced_svg_is_still_a_vector_image() {
        let svg =
            br#"<ns:svg xmlns:ns="http://www.w3.org/2000/svg" width="32" height="32"></ns:svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
        assert!(!svg_within_limit(
            br#"<svgfoo width="32" height="32"></svgfoo>"#,
            MAX_IMAGE_EDGE
        ));
    }

    /// `svg_verdict` 要把「超限」与「不是矢量图」分开：调用方给用户看的提示
    /// 押在这条区分上（封面缓存的两条文案）。
    #[test]
    fn svg_verdict_separates_too_large_from_not_svg() {
        let too_large = br#"<svg width="30000" height="30000"></svg>"#;
        assert!(matches!(
            svg_verdict(too_large, MAX_IMAGE_EDGE),
            SvgVerdict::TooLarge
        ));
        let not_svg = b"this is not an image at all";
        assert!(matches!(
            svg_verdict(not_svg, MAX_IMAGE_EDGE),
            SvgVerdict::NotSvg
        ));
        let within = br#"<svg width="32" height="32"></svg>"#;
        assert!(matches!(
            svg_verdict(within, MAX_IMAGE_EDGE),
            SvgVerdict::Within(_)
        ));
    }

    /// 属性值里带 `>` 是合法的：标签结束位置必须跳过引号里的内容，
    /// 否则后面的宽高整段丢掉，30000×30000 就这样绕过去了。
    #[test]
    fn a_greater_than_sign_inside_a_value_does_not_end_the_tag() {
        let svg = br#"<svg aria-label="a>b" width="30000" height="30000"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
        let svg = br#"<svg aria-label="a>b" width="32" height="32"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 等号前后带空格是 XML 允许的写法，一样要读出来。
    #[test]
    fn spaces_around_the_equals_sign_are_allowed() {
        let svg = br#"<svg width = "30000" height = "30000"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
        let svg = br#"<svg width = "32" height = "32"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
    }

    /// 看着是矢量图却找不到开标签：尺寸无从判断，按可疑拒绝，不默认放行。
    #[test]
    fn an_svg_without_a_readable_open_tag_is_rejected() {
        // 开标签被推到读取窗口之外：找不到就是找不到，不当「没声明尺寸」。
        let mut bytes = vec![b' '; 64 * 1024 + 16];
        bytes.extend_from_slice(b"<svg width=\"30000\" height=\"30000\"></svg>");
        assert!(!svg_within_limit(&bytes, MAX_IMAGE_EDGE));
    }

    /// 注释里写个漂亮的开标签不算数：真正的那张画布多大，按它算。
    #[test]
    fn an_open_tag_inside_a_comment_does_not_count() {
        let svg =
            br#"<!-- <svg width="24" height="24"> --><svg width="30000" height="30000"></svg>"#;
        assert!(!svg_within_limit(svg, MAX_IMAGE_EDGE));
        let svg = br#"<!-- <svg width="24" height="24"> --><svg width="32" height="32"></svg>"#;
        assert!(svg_within_limit(svg, MAX_IMAGE_EDGE));
    }
}
