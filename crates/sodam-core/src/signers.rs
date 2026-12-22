//! 签名服务列表的领域助手：展示名、token 掩码与延时测量（#321）。
//!
//! 测延时是手动触发的一次性轻量请求：不走鉴权、不读响应体、不做并发与轮询。
//! 内置公共服务常量在 [`crate::config`]（`BUILTIN_COMMUNITY_SIGNER_*`）。

use crate::config::SignerService;
use crate::deadline::DeadlineResolver;
use crate::log_outlet::{log_event, LogLevel, LogTopic};
use std::time::{Duration, Instant};

/// 测延时的超时上限：超过就算失败，不再等。
pub const MEASURE_TIMEOUT: Duration = Duration::from_secs(5);

/// 测速超时的用户文案（也是 i18n key）：DNS 解析、建连或读写超时都归到这里，
/// 和普通网络失败分开显示。
pub const MEASURE_TIMEOUT_TEXT: &str = "测速超时：DNS 解析或网络长时间无响应";

/// 解析不出主机时显示这个占位（也是 i18n key）。
///
/// 不返回原文：写坏的地址可能带密码（`https://user:pass@`）。
pub const INVALID_SIGNER_DISPLAY: &str = "无效地址";

/// 从签名端点地址取展示名：去掉 scheme、userinfo 与路径，只留主机（含端口）。
///
/// 拿不到主机就返回 [`INVALID_SIGNER_DISPLAY`]：写坏的地址常常只剩半截凭据，
/// `https://user:pass@` 原样上屏就是明文密码。userinfo 与 query/fragment 不进
/// 展示名：那两段可能带凭据。
pub fn signer_display_name(url: &str) -> String {
    let (_, authority, _) = split_endpoint(url);
    let host = strip_userinfo(authority);
    // 和校验同一口径：`:8899` 这种只有端口的也算没有主机名（`host_without_port`
    // 两边共用），不然界面上会出现一个校验拒绝、展示却「有值」的地址。
    if host_without_port(host).is_empty() {
        INVALID_SIGNER_DISPLAY.to_string()
    } else {
        host.to_string()
    }
}

/// 展示用的端点地址：去掉 userinfo 与 query/fragment（可能带凭据的两段），
/// scheme + 主机 + 路径原样保留。
///
/// 和 [`signer_display_name`] 一样，拿不到主机就返回 [`INVALID_SIGNER_DISPLAY`]：
/// 写坏的地址可能是 `https://user:pass@`，原文里有密码，不能上屏。没有 scheme
/// 的输入没有「端点」可言，退回 [`signer_display_name`]，只给主机、丢掉路径。
pub fn display_endpoint(url: &str) -> String {
    let (scheme, authority, path) = split_endpoint(url);
    let Some(scheme) = scheme else {
        // 没有 scheme：只留能认出来的主机，同样不回吐原文。
        return signer_display_name(url);
    };
    let host = strip_userinfo(authority);
    if host_without_port(host).is_empty() {
        return INVALID_SIGNER_DISPLAY.to_string();
    }
    format!("{scheme}://{host}{path}")
}

/// 签名服务地址校验（添加 / 表单提交共用一条规则）：
/// - `https://` 任意主机都收；
/// - `http://` 只收环回主机（`127.0.0.1` / `localhost` / `::1` / `[::1]`）——
///   与 `HttpSignature::sign` 的拒绝语义一致，别让用户存一个必然发不出去的
///   明文远程地址；
/// - 其他一律拒绝，返回 i18n 稳定 key 交给界面翻译。
pub fn validate_signer_url(url: &str) -> Result<(), &'static str> {
    let (scheme, authority, _) = split_endpoint(url);
    let Some(scheme) = scheme else {
        return Err("签名服务地址要以 http(s):// 开头");
    };
    if scheme != "http" && scheme != "https" {
        return Err("签名服务地址要以 http(s):// 开头");
    }
    // userinfo（user:pass@host）一律拒绝：表单里不该有凭据，写进配置等于明文
    // 多存一份密码，客户端也不会拿它当 Bearer 用。
    if authority.contains('@') {
        return Err("签名服务地址不能包含用户名密码（user:pass@host）");
    }
    // 主机名必填：`https:///sign` 这种没有主机的地址之前会被放过去，存下来必然
    // 发不出去。
    let host = host_without_port(authority);
    if host.is_empty() {
        return Err("签名服务地址缺少主机名");
    }
    match scheme {
        "https" => Ok(()),
        // 环回判断大小写不敏感（与固定签名提供者对齐）：
        // `http://LOCALHOST/sign` 也是本机明文。
        "http" => {
            let loopback = matches!(
                host.to_ascii_lowercase().as_str(),
                "127.0.0.1" | "localhost" | "[::1]" | "::1"
            );
            if loopback {
                Ok(())
            } else {
                Err("明文 http 只能指向本机（127.0.0.1 / localhost / ::1）；远程服务请用 https")
            }
        }
        _ => Err("签名服务地址要以 http(s):// 开头"),
    }
}

/// 地址 → (scheme, authority, path)：剥掉 query/fragment，authority 原样保留
/// （可能带 userinfo，由调用方决定是剥掉还是拒绝）。
///
/// 展示名、展示端点、校验三处共用这一份解析：口径只写在同一个地方，改一处就
/// 三处一起改，不会出现「校验按一种规则、展示按另一种」。
fn split_endpoint(url: &str) -> (Option<&str>, &str, &str) {
    let trimmed = url.trim();
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, trimmed),
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let authority_and_path = &rest[..end];
    let authority_end = authority_and_path
        .find('/')
        .unwrap_or(authority_and_path.len());
    (
        scheme,
        &authority_and_path[..authority_end],
        &authority_and_path[authority_end..],
    )
}

/// 剥掉 authority 里的 userinfo（`user:pass@host` → `host`）。
fn strip_userinfo(authority: &str) -> &str {
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
}

/// authority → 主机段：剥掉端口；IPv6 括号优先（`[::1]:9000` → `[::1]`）。
fn host_without_port(authority: &str) -> &str {
    if authority.starts_with('[') {
        let end = authority
            .find(']')
            .map(|index| index + 1)
            .unwrap_or(authority.len());
        return &authority[..end];
    }
    authority.split(':').next().unwrap_or_default()
}

/// token 掩码展示（#321 红线）：只露末四位，不足四位整体打码。
///
/// 判断性信息（长度）也不完全隐藏：打码的圆点数按真实长度给，方便确认
/// 「确实填了东西」，又不至于把短 token 泄出去。
pub fn mask_token(token: &str) -> String {
    let token = token.trim();
    let chars: Vec<char> = token.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() <= 4 {
        return "•".repeat(chars.len());
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("••••{tail}")
}

/// 删除一条签名服务：返回删除后的列表与调整过的激活下标
/// （PR #348 三轮审查：删除 + 下标重映射统一收口在这一个纯函数里）。
///
/// 规则：删除**激活项之前**的项，激活下标减一（还是同一个服务）；删的就是
/// 激活项，回 0（内置项兜底，归一化保障下标有效）；删激活项**之后**的项，
/// 下标不变。调用方把返回的 `(列表, 下标)` 交给 `normalize_signers` 收尾——
/// 归一化会按地址重新定位激活项，重排（内置置顶）不会改变用户在用的服务。
pub fn remove_signer_entry(
    mut signers: Vec<SignerService>,
    active: usize,
    index: usize,
) -> (Vec<SignerService>, usize) {
    if index >= signers.len() {
        return (signers, active);
    }
    signers.remove(index);
    // 规则收在 `active_index_after_removal` 里（PR #348 四审 nitpick）：
    // 生产路径与单测用同一份实现，规则改一处就够了。
    let active = active_index_after_removal(active, index);
    (signers, active)
}

/// 删除一条服务后激活下标应该变成多少（PR #348 审查意见）。
///
/// 删除会移动后续条目的下标：删激活项**之前**的项，激活下标减一（同一服务）；
/// 删的恰好是激活项，回 0（内置项兜底，归一化保障下标有效）；删激活项
/// **之后**的项，下标不变。调用方先调这里再删列表项，交给归一化收尾。
pub fn active_index_after_removal(active: usize, removed: usize) -> usize {
    if removed < active {
        active - 1
    } else if removed == active {
        0
    } else {
        active
    }
}

/// 把一条服务写入列表的纯决策（PR #348 五轮 L2210）。
///
/// 同址只更新 token，但**空白 token 绝不静默覆盖已保存的 token**——正在生效的
/// 服务若需鉴权，清空等于当场掉凭据。同址 + 空 token 直接拒绝（返回 i18n 稳定
/// key），让用户显式填写新 token。新地址的 token 仍可为空（很多公共 / 本机服务
/// 不需要 token）。
pub fn upsert_signer_entry(
    signers: &mut Vec<SignerService>,
    url: &str,
    token: &str,
) -> Result<UpsertOutcome, &'static str> {
    let url = url.trim();
    let token = token.trim();
    if let Some(existing) = signers.iter_mut().find(|service| service.url.trim() == url) {
        if token.is_empty() {
            return Err("该签名服务已存在；如需更换 Token 请填写新 Token");
        }
        existing.token = token.to_string();
        Ok(UpsertOutcome::Updated)
    } else {
        signers.push(SignerService {
            url: url.to_string(),
            token: token.to_string(),
        });
        Ok(UpsertOutcome::Appended)
    }
}

/// [`upsert_signer_entry`] 的结果：更新了同址条目还是追加了新条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertOutcome {
    Updated,
    Appended,
}

/// 对签名端点发一次轻量 GET 测往返耗时（毫秒）。
///
/// 只测「网络可达 + 服务应答」：拿到任何 HTTP 应答（含 3xx/4xx/5xx）都算成功——
/// 签名端点只认带完整载荷的 POST，GET 被拒不影响时延结论；连接失败或超时
/// 才返回 `Err`。请求不带 token：测时延不需要鉴权，也不把凭据发到非必要路径上。
/// 不跟随重定向（PR #348 二轮审查）：302 说明配置的端点本身应答了，重定向
/// 目标不可达不该算成这条服务失败。
///
/// 先过和表单同一条校验：测速是不经表单、点一下就出网的入口，内网地址、明文
/// 远程 http、带 userinfo 的地址都在发请求之前返回校验错误（不是超时），
/// 不会真的去连那台机器。
///
/// DNS 解析、建连与读写都各自限时，超时统一返回 [`MEASURE_TIMEOUT_TEXT`]；
/// 不再依赖 UI 侧计时器竞速。
pub fn measure_signer_latency(url: &str) -> Result<u128, String> {
    let url = url.trim();
    validate_signer_url(url).map_err(str::to_string)?;
    // 测速用**无凭据端点**（PR #348 三轮审查）：剥掉 query 与 fragment——
    // 面板展示也看不见它们，但 ureq 会把 query 原样放进请求行，明文 http
    // 下等于把 query 里的凭据白送给路径上的旁观者。签名端点靠主机与路径
    // 就能识别，剥掉不影响时延结论。
    let url = probe_endpoint(url);
    let start = Instant::now();
    let agent = ureq::AgentBuilder::new()
        // 302 也算「配置的端点应答了」，不要追着重定向目标打。
        .redirects(0)
        // ureq 的整体超时盖不住 DNS 解析，解析另套一层时限。
        .resolver(DeadlineResolver)
        // `.timeout()` 盖不住建连（默认 timeout_connect 30 秒且优先于整体 timeout），
        // 建连也压回 `MEASURE_TIMEOUT` 内。
        .timeout_connect(MEASURE_TIMEOUT)
        .build();
    let result = agent.get(url).timeout(MEASURE_TIMEOUT).call();
    let elapsed = start.elapsed();
    match result {
        Ok(_) => Ok(elapsed.as_millis()),
        // 服务器的 3xx/4xx/5xx 应答也算「应答了」：时延有效。
        Err(ureq::Error::Status(_, _)) => Ok(elapsed.as_millis()),
        Err(err) => {
            let detail = err.to_string();
            if is_timeout_error(&err) {
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "signer_measure_timed_out",
                    &[("detail", detail.as_str())],
                );
                Err(MEASURE_TIMEOUT_TEXT.to_string())
            } else {
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "signer_measure_failed",
                    &[("detail", detail.as_str())],
                );
                Err(detail)
            }
        }
    }
}

/// 沿错误链找超时：Unix 的 socket 超时可能是 `WouldBlock`，一并按超时算。
fn is_timeout_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut source = Some(err);
    while let Some(error) = source {
        if error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_error| {
                matches!(
                    io_error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                )
            })
        {
            return true;
        }
        source = std::error::Error::source(error);
    }
    false
}

/// 测速用的端点：剥掉 query 与 fragment（可能带凭据的两段，PR #348 三轮审查）。
fn probe_endpoint(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Settings;

    #[test]
    fn display_name_keeps_host_and_port() {
        assert_eq!(
            signer_display_name("https://signer.example.com:8443/sign"),
            "signer.example.com:8443"
        );
        assert_eq!(
            signer_display_name("http://127.0.0.1:8899/sign"),
            "127.0.0.1:8899"
        );
        assert_eq!(
            signer_display_name("signer.example.com"),
            "signer.example.com"
        );
        // 拿不到主机时给占位，不把原文抄上屏：原文可能是半截凭据。
        assert_eq!(signer_display_name("https:///sign"), INVALID_SIGNER_DISPLAY);
        assert_eq!(signer_display_name(""), INVALID_SIGNER_DISPLAY);
    }

    /// 展示名与展示端点都不得带 userinfo / query（PR #348 二轮审查，安全项）：
    /// 那两段可能携带凭据，不能上屏。
    #[test]
    fn display_helpers_strip_userinfo_and_query() {
        assert_eq!(
            signer_display_name("https://alice:pass@signer.example.com/sign"),
            "signer.example.com"
        );
        assert_eq!(
            display_endpoint("https://alice:pass@signer.example.com/sign"),
            "https://signer.example.com/sign"
        );
        assert_eq!(
            display_endpoint("https://signer.example.com/sign?token=1#frag"),
            "https://signer.example.com/sign"
        );
        assert_eq!(
            display_endpoint("http://127.0.0.1:8899/sign"),
            "http://127.0.0.1:8899/sign"
        );
        assert_eq!(display_endpoint("signer.example.com"), "signer.example.com");
    }

    /// 写坏的地址不能原样回吐：`https://user:pass@` 没有主机，
    /// 之前的实现会把进门的那串直接返回，等于把密码摆到设置页上。
    #[test]
    fn display_helpers_never_echo_broken_address() {
        for broken in [
            "https://user:pass@",
            "https://user:pass@/sign",
            "https:///sign",
            // 只有端口没有主机：`validate_signer_url` 判「缺少主机名」，展示也得一致。
            "https://:8899/sign",
            "",
            "   ",
        ] {
            let name = signer_display_name(broken);
            let endpoint = display_endpoint(broken);
            // 先断言不含密码，再做等值断言：反过来的话这一条永远为真。
            assert!(!name.contains("pass"), "{name}");
            assert!(!endpoint.contains("pass"), "{endpoint}");
            assert_eq!(name, INVALID_SIGNER_DISPLAY, "{broken}");
            assert_eq!(endpoint, INVALID_SIGNER_DISPLAY, "{broken}");
        }
        // 去掉 scheme 的裸 userinfo 也不许整串回吐。
        assert_eq!(
            display_endpoint("user:pass@signer.example.com"),
            "signer.example.com"
        );
    }

    /// 地址校验：https 任意主机；http 仅环回（与 HttpSignature::sign 的拒绝
    /// 语义一致，PR #348 二轮审查）。
    #[test]
    fn validate_signer_url_accepts_https_and_loopback_http_only() {
        assert_eq!(
            validate_signer_url("https://signer.example.com/sign"),
            Ok(())
        );
        assert_eq!(validate_signer_url("http://127.0.0.1:8899/sign"), Ok(()));
        assert_eq!(validate_signer_url("http://localhost/sign"), Ok(()));
        assert_eq!(validate_signer_url("http://[::1]:9000/sign"), Ok(()));
        assert_eq!(validate_signer_url("http://[::1]/sign"), Ok(()));
        assert_eq!(validate_signer_url("  https://a.example.com  "), Ok(()));
        // 明文远程 http 一律拒绝（含公司内网段）。
        assert!(validate_signer_url("http://signer.example.com/sign").is_err());
        assert!(validate_signer_url("http://192.168.1.10:8899/sign").is_err());
        assert!(validate_signer_url("http://10.0.0.5:8899/sign").is_err());
        assert!(validate_signer_url("http://172.16.3.4/sign").is_err());
        // userinfo 一律拒绝（PR #348 三轮审查）：表单里不该有凭据，环回
        // 主机也不例外——环回判断不看 @ 之后的主机段。
        assert!(validate_signer_url("http://user@localhost/sign").is_err());
        assert!(validate_signer_url("https://user@signer.example.com/sign").is_err());
        assert!(validate_signer_url("http://user@remote.example.com/sign").is_err());
        // 无 scheme / 其他 scheme / 空串拒绝。
        assert!(validate_signer_url("signer.example.com").is_err());
        assert!(validate_signer_url("ftp://signer.example.com").is_err());
        assert!(validate_signer_url("").is_err());
    }

    /// 每条拒绝都给出能进英文词典的 key，不是临时拼的句子：UI 直接拿
    /// 这个字符串查词典，拼出来的话在英文界面会原样露出中文。
    #[test]
    fn validate_signer_url_errors_are_stable_keys() {
        assert_eq!(
            validate_signer_url("signer.example.com"),
            Err("签名服务地址要以 http(s):// 开头")
        );
        assert_eq!(
            validate_signer_url("ftp://signer.example.com"),
            Err("签名服务地址要以 http(s):// 开头")
        );
        assert_eq!(
            validate_signer_url("https://user:pass@signer.example.com/sign"),
            Err("签名服务地址不能包含用户名密码（user:pass@host）")
        );
        assert_eq!(
            validate_signer_url("https:///sign"),
            Err("签名服务地址缺少主机名")
        );
        assert_eq!(
            validate_signer_url("http://192.168.1.10:8899/sign"),
            Err("明文 http 只能指向本机（127.0.0.1 / localhost / ::1）；远程服务请用 https")
        );
    }

    #[test]
    fn mask_shows_only_last_four() {
        assert_eq!(mask_token(""), "");
        assert_eq!(mask_token("abc"), "•••");
        assert_eq!(mask_token("abcd"), "••••");
        assert_eq!(mask_token("abcde"), "••••bcde");
        assert_eq!(mask_token("05f8089b8c5f"), "••••8c5f");
        // 长度按字符数算，不按字节：中文 token 也不会被切成半个字符。
        assert_eq!(mask_token("令牌一二三四五"), "••••二三四五");
    }

    #[test]
    fn timeout_error_chain_recognizes_timed_out_and_would_block() {
        #[derive(Debug)]
        struct Wrapper(Box<dyn std::error::Error + 'static>);

        impl std::fmt::Display for Wrapper {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("wrapper")
            }
        }

        impl std::error::Error for Wrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(self.0.as_ref())
            }
        }

        let timed_out = Wrapper(Box::new(Wrapper(Box::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        )))));
        assert!(is_timeout_error(&timed_out));

        let would_block = Wrapper(Box::new(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "would block",
        )));
        assert!(is_timeout_error(&would_block));

        let refused = Wrapper(Box::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "refused",
        )));
        assert!(!is_timeout_error(&refused));
    }

    #[test]
    fn measure_rejects_empty_url_without_network() {
        assert!(measure_signer_latency("  ").is_err());
    }

    /// 带 userinfo 的地址在发请求之前就被拒绝（PR #348 二轮审查，安全项）：
    /// ureq 会把 userinfo 变成 Basic 认证头，测时延不需要凭据。
    #[test]
    fn measure_rejects_userinfo_urls_before_request() {
        let err = measure_signer_latency("http://user:pass@signer.example.com/sign")
            .expect_err("userinfo 地址必须被拒绝");
        assert_eq!(
            err, "签名服务地址不能包含用户名密码（user:pass@host）",
            "错误要来自地址校验，不是网络"
        );
    }

    /// 内网地址在点「测速」时就被挡住：不加校验的话这条会真去连 192.168.x.x，
    /// 卡满 5 秒超时才失败——既慢又在别人的网里留下探测痕迹。断言错误原文是
    /// 校验的 key、且远快于超时，证明它压根没出网。
    #[test]
    fn measure_rejects_private_network_before_request() {
        let started = std::time::Instant::now();
        let err = measure_signer_latency("http://192.168.1.10:8899/sign")
            .expect_err("内网明文 http 必须在发请求前被拒绝");
        assert_eq!(
            err,
            "明文 http 只能指向本机（127.0.0.1 / localhost / ::1）；远程服务请用 https"
        );
        assert!(
            started.elapsed() < MEASURE_TIMEOUT,
            "等到了超时，说明真的出了网：{:?}",
            started.elapsed()
        );
    }

    /// 测速端点剥掉 query / fragment（PR #348 三轮审查，安全项）：query 里
    /// 可能带凭据，ureq 会原样放进请求行。
    #[test]
    fn probe_endpoint_strips_query_and_fragment() {
        assert_eq!(
            probe_endpoint("https://signer.example.com/sign?token=abc#frag"),
            "https://signer.example.com/sign"
        );
        assert_eq!(
            probe_endpoint("https://signer.example.com/sign"),
            "https://signer.example.com/sign"
        );
        assert_eq!(
            probe_endpoint("https://signer.example.com/sign#frag"),
            "https://signer.example.com/sign"
        );
    }

    /// 删除服务时激活下标的三条规则（PR #348 审查意见）：删激活项之前的减一、
    /// 删激活项回 0、删激活项之后的保持——否则删掉前置条目后旧下标会指向
    /// 别的服务，归一化把「没选过」的服务当激活项。
    #[test]
    fn active_index_rules_after_removal() {
        // [默认, 社区, A, B, C]，激活 B（下标 3）。
        // 删激活项之前的 A（下标 2）：B 前移到 2，还是 B。
        assert_eq!(active_index_after_removal(3, 2), 2);
        // 删的正是激活项 B（下标 3）：回 0，归一化落内置默认服务。
        assert_eq!(active_index_after_removal(3, 3), 0);
        // 删激活项之后的 C（下标 4）：B 仍在 3。
        assert_eq!(active_index_after_removal(3, 4), 3);
        // 边界：删 0 号（内置默认）且激活在 0——回 0。
        assert_eq!(active_index_after_removal(0, 0), 0);
    }

    /// 删除 + 重映射 + 归一化的组合路径（PR #348 三轮审查）：审查方给的
    /// 场景 `[默认, 社区, A, B, C]`、B 激活（下标 3）、删 A——激活的必须是
    /// B 而不是移位后下标 3 指到的 C。列表收口在 `remove_signer_entry`，
    /// 归一化按地址重定位，两步合起来不丢激活服务。
    #[test]
    fn remove_then_normalize_keeps_active_service() {
        // 真实列表形态：两台内置项置顶，用户服务排其后。
        let list = |names: &[&str]| -> Vec<SignerService> {
            [
                (
                    crate::config::DEFAULT_SIGNER_URL,
                    crate::config::DEFAULT_SIGNER_TOKEN,
                ),
                (
                    crate::config::BUILTIN_COMMUNITY_SIGNER_URL,
                    crate::config::BUILTIN_COMMUNITY_SIGNER_TOKEN,
                ),
            ]
            .into_iter()
            .map(|(url, token)| SignerService {
                url: url.to_string(),
                token: token.to_string(),
            })
            .chain(names.iter().map(|name| SignerService {
                // 用 https：明文远程 http 归一化时会被丢掉，列表就不成形了。
                url: format!("https://{name}.example.com/sign"),
                token: String::new(),
            }))
            .collect()
        };
        // [默认, 社区, A, B, C]（内置置顶），B 激活在下标 3。
        let (signers, active) = remove_signer_entry(
            list(&["a", "b", "c"]),
            3,
            2, // 删 A（激活项之前）
        );
        let mut settings = Settings {
            signers,
            active_signer: active,
            ..Default::default()
        };
        assert!(settings.normalize_signers());
        let active_url = settings.signers[settings.active_signer].url.clone();
        assert_eq!(active_url, "https://b.example.com/sign");
        assert_eq!(settings.signer_url, active_url);

        // 删的就是激活项 B：回 0，归一化落内置默认服务。
        let (signers, active) = remove_signer_entry(list(&["a", "b", "c"]), 3, 3);
        let mut settings = Settings {
            signers,
            active_signer: active,
            ..Default::default()
        };
        // 删激活项回 0 后状态已是归一化形态（normalize 可能返回 false）。
        settings.normalize_signers();
        assert!(Settings::is_builtin_signer(
            &settings.signers[settings.active_signer].url
        ));
    }

    /// 添加服务：同址 + 空 token 不得静默覆盖已保存 token（PR #348 五轮 L2210），
    /// 同址 + 新 token 更新，新地址空 token 仍可追加。
    #[test]
    fn upsert_signer_entry_refuses_blank_token_overwrite() {
        let mut signers = vec![SignerService {
            url: "https://a.example.com/sign".into(),
            token: "saved-token".into(),
        }];
        // 同址 + 空 token：拒绝，原 token 与列表长度都不变。
        let err = upsert_signer_entry(&mut signers, "https://a.example.com/sign", "   ")
            .expect_err("空 token 覆盖同址必须被拒绝");
        assert!(err.contains("已存在"), "{err}");
        assert_eq!(signers[0].token, "saved-token");
        assert_eq!(signers.len(), 1);
        // 同址 + 新 token：更新。
        assert_eq!(
            upsert_signer_entry(&mut signers, "https://a.example.com/sign", "new-token"),
            Ok(UpsertOutcome::Updated)
        );
        assert_eq!(signers[0].token, "new-token");
        // 新地址 + 空 token：允许追加（公共 / 本机服务常常不需要 token）。
        assert_eq!(
            upsert_signer_entry(&mut signers, "https://b.example.com/sign", ""),
            Ok(UpsertOutcome::Appended)
        );
        assert_eq!(signers.len(), 2);
        assert_eq!(signers[1].token, "");
    }
}
