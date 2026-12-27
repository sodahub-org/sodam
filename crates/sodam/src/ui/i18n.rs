//! 极简中英文案层。中文原文作为 key，便于在 UI 里渐进接入。

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Language {
    System,
    #[default]
    Chinese,
    English,
}

impl Language {
    pub(crate) fn settings_tab_label(self, tab: crate::app::SettingsTab) -> &'static str {
        if tab == crate::app::SettingsTab::Playback && !self.resolved().is_zh() {
            return "Playback";
        }
        self.text(tab.label_key())
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "auto" | "system" => Some(Self::System),
            "zh" | "zh-cn" | "chinese" => Some(Self::Chinese),
            "en" | "en-us" | "english" => Some(Self::English),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::System => "auto",
            Self::Chinese => "zh",
            Self::English => "en",
        }
    }

    pub fn system_locale() -> Self {
        sys_locale::get_locale()
            .as_deref()
            .map(|locale| {
                if locale.to_ascii_lowercase().starts_with("zh") {
                    Self::Chinese
                } else {
                    Self::English
                }
            })
            .unwrap_or(Self::Chinese)
    }

    pub fn resolved(self) -> Self {
        match self {
            Self::System => Self::system_locale(),
            language => language,
        }
    }

    pub fn is_zh(self) -> bool {
        self.resolved() == Self::Chinese
    }

    /// 静态文案翻译；中文原文作为稳定 key。
    pub fn text(self, key: &'static str) -> &'static str {
        let language = self.resolved();
        if language.is_zh() {
            return key;
        }
        Self::english_text(key).unwrap_or(key)
    }

    /// 运行时拼出来的文案：命中词典就翻，没命中原样返回。
    ///
    /// 给展示函数那种「大部分是主机名、个别是固定占位」的返回值用：`无效地址`
    /// 在词典里有英文，主机名这种不该被翻译。传入的串直接用掉，不额外拷一份。
    pub fn localized_or_raw(self, text: String) -> String {
        if self.is_zh() {
            return text;
        }
        Self::english_text(&text)
            .map(str::to_string)
            .unwrap_or(text)
    }

    /// 这个 key 在词典里吗（用来区分「词典里的 key」与「临时拼的句子」）。
    pub fn has_text(self, key: &str) -> bool {
        Self::english_text(key).is_some()
    }

    /// 英文词典查表；`None` 表示没有这一条，界面会回退中文原文。
    #[allow(unreachable_patterns)]
    fn english_text(key: &str) -> Option<&'static str> {
        Some(match key {
            "发现" => "Discover",
            "跟随封面取色" => "Use cover colors",
            "搜索歌曲、音乐人" => "Search songs and artists",
            "心情" => "Mood",
            "全部" => "All",
            "场景" => "Activity",
            "曲风" => "Genre",
            "展开全部 {} 个模式" => "Show all {} modes",
            "收起模式" => "Show less",
            "全部歌单" => "All playlists",
            "登录后这里会显示为你准备的推荐" => "Sign in to see recommendations picked for you",
            "暂时没有推荐歌曲" => "No recommendations yet",
            "为你推荐" => "Recommended for you",
            "立即播放" => "Play now",
            "全部模式" => "All modes",
            "为你挑选" => "Picked for you",
            "加载更多推荐" => "Load more recommendations",
            "没有更多推荐了" => "No more recommendations",
            "选择模式，切换推荐队列" => "Choose a mode to switch the queue",
            "当前 · {}" => "Active · {}",
            "精选歌单" => "Curated playlists",
            "接下来" => "Up next",
            "共 {} 分钟" => "{} min total",
            "队列已空" => "Queue is empty",
            "去发现音乐" => "Discover music",
            "单曲循环中，暂无接下来的曲目" => "Repeat one is on; no upcoming tracks",
            "没有接下来的曲目" => "No upcoming tracks",
            "列表循环将从头继续" => "Loop queue will continue from the top",
            "已加载 {} 首推荐" => "Loaded {} recommendations",
            "推荐" => "Discover",
            "听歌模式" => "Listening Modes",
            "搜索" => "Search",
            "我喜欢的音乐" => "Liked Music",
            "我的歌单" => "My Playlists",
            "音乐人" => "Artists",
            "专辑" => "Albums",
            "设置" => "Settings",
            "常规" => "General",
            "高级" => "Advanced",
            "等待扫码" => "Waiting for scan",
            "已扫码" => "Scanned",
            "登录成功" => "Signed in",
            "已过期" => "Expired",
            "失败" => "Failed",
            "测速超时：DNS 解析或网络长时间无响应" => {
                "Speed test timed out: DNS lookup failed or the network isn't responding"
            }
            "正在保存…" => "Saving…",
            "已配置登录与签名服务，可以去「搜索」或「推荐」了" => "Signed in and signer ready. Try Discover or Search.",
            "还没配好：请在「设置」里填 Cookie 与签名服务地址（或设 SODA_COOKIE / QISHUI_SIGNER_URL）" => "Not ready: set Cookie and signer URL in Settings (or use SODA_COOKIE / QISHUI_SIGNER_URL).",
            "推荐队列" => "Recommendation queue",
            "请先在「设置 → 账户」扫码登录" => "Sign in with QR code in Settings → Account.",
            "语言已切换为中文" => "Language switched to Chinese",
            "语言已切换为英文" => "Language switched to English",
            "就绪" => "Ready",
            "等待扫码…" => "Waiting for scan…",
            "已打开二次验证窗口，请在其中完成验证" => {
                "Second-verification window opened. Complete the verification there."
            }
            "正在播放的曲目不能从队列移除，可直接点「下一首」" => {
                "The playing track can't be removed from the queue. Use Next instead."
            }
            "已登录：{}（{}）" => "Signed in: {} ({})",
            "账号" => "Account",
            "主题已切换为{}" => "Theme switched to {}",
            "浅色" => "Light",
            "深色" => "Dark",
            "窗口" => "Window",
            "Linux 下是否自绘最小化 / 最大化 / 关闭按钮" => {
                "Whether SodaM draws its own minimize / maximize / close buttons on Linux"
            }
            "自动（跟随桌面）" => "Auto (follow desktop)",
            "由桌面是否要求客户端自绘决定：GNOME 等显示，Hyprland 等平铺桌面不显示" => {
                "Decided by whether the desktop asks apps to draw their own decorations: shown on GNOME, hidden on tiling desktops like Hyprland"
            }
            "总是显示" => "Always show",
            "即使桌面自己不管窗口，也显示最小化 / 最大化 / 关闭按钮" => {
                "Draw the buttons even when the desktop manages windows itself"
            }
            "不显示" => "Never show",
            "完全交给桌面管理窗口，不画任何按钮" => {
                "Leave window management entirely to the desktop"
            }
            "窗口按钮：自动（跟随桌面）" => "Window controls: auto (follow desktop)",
            "窗口按钮：总是显示" => "Window controls: always shown",
            "窗口按钮：不显示" => "Window controls: hidden",
            "关闭主窗口时" => "When closing the main window",
            "点关闭按钮时怎么处理；托盘菜单里也能退出应用" => {
                "What the close button does; you can also quit from the tray menu"
            }
            "当前桌面没有系统托盘，关闭窗口会直接退出应用" => {
                "This desktop has no system tray, so closing the window quits the app"
            }
            "退出应用" => "Quit app",
            "直接结束进程，不再后台播放" => "End the process; nothing keeps playing in the background",
            "隐藏到托盘继续播放" => "Hide to tray and keep playing",
            "收进系统托盘，音乐继续播放" => "Move to the system tray; music keeps playing",
            "当前桌面没有系统托盘，这项暂时用不了" => {
                "No system tray on this desktop, so this option is unavailable for now"
            }
            "当前桌面没有系统托盘，弹窗里只会给「退出应用」" => {
                "No system tray on this desktop; the dialog only offers quitting"
            }
            "每次询问" => "Ask every time",
            "每次关闭都弹窗让你选" => "Show a dialog on every close",
            "关闭按钮：退出应用" => "Close button: quit the app",
            "关闭按钮：隐藏到托盘" => "Close button: hide to tray",
            "关闭按钮：每次询问" => "Close button: ask every time",
            "关闭 SodaM？" => "Close SodaM?",
            "关闭窗口后应用会继续在后台播放，可以从系统托盘重新打开。" => {
                "The window closes but playback continues in the background; reopen it from the system tray."
            }
            "当前桌面没有系统托盘，隐藏后将无法找回窗口，所以只能退出。" => {
                "This desktop has no system tray, so a hidden window could not be brought back. The only option is to quit."
            }
            "记住我的选择" => "Remember my choice",
            "打开主窗口失败，重启应用再试" => {
                "Could not open the main window. Restart the app and try again"
            }
            "隐藏到托盘" => "Hide to tray",
            "主题已恢复为跟随系统" => "Theme restored to system",
            "「{}」没有可用歌词" => "No lyrics available for {}",
            "「{}」歌词已加载" => "Lyrics loaded for {}",
            "「{}」是纯音乐，没有歌词" => "{} is instrumental — no lyrics",
            "已切换到{}队列" => "Switched to {} queue",
            "正在读取听歌模式…" => "Loading listening modes…",
            "正在加载更多探索歌单…" => "Loading more discovery playlists…",
            "没有更多探索歌单" => "No more discovery playlists",
            "探索歌单已追加 {added} 张" => "Added {} discovery playlists",
            "正在加载「{}」队列…" => "Loading {} queue…",
            "推荐" => "Discover",
            "正在加载电台「{}」…" => "Loading {} radio…",
            "电台「{}」没有可播放曲目" => "Radio {} has no playable tracks",
            "歌单「{}」没有可播放曲目" => "Playlist {} has no playable tracks",
            "推荐队列已追加 {added} 首" => "Added {} recommendation tracks",
            "已退出登录" => "Signed out",
            "正在退出登录…" => "Signing out…",
            "已退出登录；要彻底退出请取消环境变量 SODA_COOKIE，否则重启会重新登录" => {
                "Signed out. Unset SODA_COOKIE to stay signed out; next launch signs back in."
            }
            "退出登录失败，账号仍保持登录；检查配置文件能否写入后重试。" => {
                "Sign-out failed; you are still signed in. Check that the config file is writable, then try again."
            }
            "已收藏：{}" => "Liked: {}",
            "已取消收藏：{}" => "Unliked: {}",
            "已入队：{title}" => "Queued: {title}",
            "搜索歌单共 {count} 首" => "Search playlist: {} tracks",
            "下一首将播放：{title}" => "Play next: {}",
            "播放中" => "Playing",
            "已暂停" => "Paused",
            "试听" => "Preview",
            "地址解析（含签名）" => "stream resolution",
            "音频体传输" => "audio transfer",
            "网络传输" => "network transfer",
            "解密落盘" => "unpacking",
            "参数" => "input",
            "连续 3 首没播出来，已暂停" => "Paused after 3 tracks failed.",
            "这一轮没有能播的歌了" => "No playable tracks in this queue.",
            "暂时连不上，检查网络后重试。" => "Can't connect. Check your network and retry.",
            "出现了一点问题，检查网络后重试。" => "Something went wrong. Check your network.",
            "出现了一点问题，请重试。" => "Something went wrong. Try again.",
            "没能保存，检查磁盘空间后重试。" => "Couldn't save. Check your disk space.",
            "启动时的配置修正没写成功，本次运行照常；检查配置文件能否写入。" =>
                "Couldn't save the startup config change. This session is unaffected; check that the config file is writable.",
            "设置没法保存了，重启应用再试。" =>
                "Your settings can't be saved right now. Restart the app.",
            "账号登录已过期，已停止播放。" => {
                "Your account's sign-in expired. Playback stopped."
            }
            "账号登录已过期，请重新登录。" => {
                "Your account's sign-in expired. Sign in again."
            }
            "这首歌暂时放不出来。签名服务不可用，可在设置里更换。" => {
                "This song can't play now. Change the signer service in Settings."
            }
            "这首歌暂时放不出来。" => "This song can't play now.",
            "这首在你的账号下没有整曲，已跳过。" => {
                "Your account doesn't have the full track. Skipped."
            }
            "这首在你的账号下没有整曲。" => "Your account doesn't have the full track.",
            "这首当前取不到，已跳过。" => "This track isn't available right now. Skipped.",
            "这首当前取不到。" => "This track isn't available right now.",
            "这首的音频解不开，已跳过。" => "This track's audio can't be decoded. Skipped.",
            "这首的音频解不开。" => "This track's audio can't be decoded.",
            "本地缓存写入失败，检查磁盘空间。" => "Cache write failed. Check disk space.",
            "打开验证窗口失败，请改用官方客户端导出 Cookie。" => {
                "Couldn't open the verification window. Export your cookie from the official app instead."
            }
            "暂停" => "Pause",
            "播放" => "Play",
            "上一首" => "Previous Track",
            "下一首" => "Next Track",
            "显示主窗口" => "Show Main Window",
            "退出" => "Quit",
            "窗口" => "Window",
            "最小化" => "Minimize",
            "关闭窗口" => "Close Window",
            "快捷键" => "Shortcuts",
            "播放 / 暂停" => "Play / Pause",
            "音量加" => "Volume Up",
            "音量减" => "Volume Down",
            "重绑" => "Rebind",
            "恢复默认" => "Reset",
            "取消" => "Cancel",
            "按下新的组合键…（Esc 取消）" => "Press a new shortcut… (Esc to cancel)",
            "播放控制：系统媒体键同样可用；这里绑的是应用内快捷键" => {
                "Playback: system media keys work too; these bind in-app shortcuts"
            }
            "播放控制：系统媒体键同样可用；⌃←/⌃→ 被系统占用（切换桌面），别绑这两个" => {
                "Playback: system media keys work too; ⌃←/⌃→ are taken by macOS (switch spaces)"
            }
            "快捷键已更新" => "Shortcut updated",
            "快捷键已恢复默认" => "Shortcut reset to default",
            "恢复默认没成功：{}" => "Couldn't reset to default: {}",
            "聚焦搜索框" => "Focus the search box",
            "徽标键由系统占用，请换个组合键" => {
                "The Windows/Super key belongs to the system — pick another combination"
            }
            "这个键无法作为快捷键，请换个组合键" => {
                "This key can't be used as a shortcut — pick another combination"
            }
            "这一行的按键无法解析，未生效" => {
                "This row's key can't be parsed, so it is not bound"
            }
            "该组合键已被「{}」占用" => "Shortcut already used by \"{}\"",
            "该组合键已被「{}」占用，现在没生效" => {
                "Shortcut already used by \"{}\", and is not active"
            }
            "该组合键已用于「{}」，不能绑定" => {
                "Shortcut is already used by \"{}\" — can't bind it"
            }
            "该组合键由 macOS 菜单保留，不能绑定" => "Reserved by the macOS menu",
            "未在播放" => "Nothing playing",
            "「{}」共 {} 条结果" => "{}: {} results",
            "来自汽水的推荐" => "Recommended for you",
            "按场景选歌" => "Choose by scene",
            "音乐人详情" => "Artist Details",
            "专辑详情" => "Album Details",
            "我喜欢的音乐" => "Liked Music",
            "{} 首 · {}" => "{} tracks · {}",
            "搜索歌曲、歌手、专辑或歌单" => "Search songs, artists, albums or playlists",
            "亿" => "B",
            "万" => "K",
            "{}人关注 · {}首歌" => "{} followers · {} songs",
            "{} 首" => "{} tracks",
            "用户 {} · {}" => "User {} · {}",
            "语言已恢复为跟随系统" => "Language restored to system",
            "共 {}（歌曲 {} 首 {} / 封面 {} 张 {}）" => "Total {} ({} songs {}, {} covers {})",
            "签名服务：{}" => "Signing service: {}",
            "配置：{}" => "Config: {}",
            "加载更多探索歌单（当前 {} 张）" => "Load More Playlists ({} loaded)",
            "会话 {}…" => "Session {}…",
            "下一首播放" => "Play Next",
            "关闭" => "Close",
            // 签名服务面板（#321）：文案克制，延续减负风格；token 不出现在任何文案里。
            "测速" => "Test",
            "全部测速" => "Test All",
            "测速中…" => "Testing…",
            "设为当前" => "Set active",
            "删除" => "Remove",
            "当前" => "Active",
            "内置" => "Built-in",
            "添加服务" => "Add Service",
            "服务地址" => "Service URL",
            "Token（可选，只存本机配置）" => "Token (optional, stored locally only)",
            "添加" => "Add",
            "恢复内置签名服务" => "Restore built-in signers",
            "内置签名服务不可删除，可随时一键恢复" => {
                "Built-in signers can't be removed and can be restored anytime"
            }
            "{} ms" => "{} ms",
            "签名服务已切换，若播放异常请检查登录状态与设备指纹" => {
                "Signer switched. If playback misbehaves, check your sign-in state and device fingerprint."
            }
            "已添加签名服务 {}" => "Added signer {}",
            "已更新签名服务 {}" => "Updated signer {}",
            "已删除签名服务 {}" => "Removed signer {}",
            "该签名服务已存在；如需更换 Token 请填写新 Token" => {
                "This signer already exists; enter a new Token to replace it"
            }
            "已恢复内置签名服务" => "Built-in signers restored",
            "请先填写签名服务地址" => "Enter a signer URL first",
            "签名服务地址要以 http(s):// 开头" => "Signer URL must start with http(s)://",
            "签名服务地址不能包含用户名密码（user:pass@host）" => {
                "Signer URL can't contain credentials (user:pass@host)"
            }
            "签名服务地址缺少主机名" => "Signer URL is missing a host name",
            "明文 http 只能指向本机（127.0.0.1 / localhost / ::1）；远程服务请用 https" => {
                "Plain http is only allowed for localhost (127.0.0.1 / localhost / ::1); use https for remote signers"
            }
            "无效地址" => "Invalid address",
            "已切换签名服务；点播放即可用新服务装载这首歌" => {
                "Signer switched; press play to load this track with the new service"
            }
            // 旧版式（设置页 12 块平铺）自带的说明行文案，随版式回退恢复（#93 回退）。
            "已固定主题；可随时切换深色或浅色" => "Theme pinned; switch anytime",
            "已固定语言；可随时切换中文或 English" => {
                "Language pinned; switch anytime"
            }
            "当前跟随系统偏好，手动选择后会固定主题" => {
                "Following system; choose a theme to pin it"
            }
            "当前跟随系统语言；手动选择后会固定语言" => {
                "Following system; choose a language to pin it"
            }
            "扫码登录" => "QR Login",
            // 档位回退说明合并为一条（#93 §5.2）：六条「优先 X；没有可用档位时由服务端回退」
            // 是同一句复制，改为一处出现的通用说明。
            "不设上限，按账号权益和单曲可用档位取最高" => {
                "No cap; uses the best tier your account and each track allow"
            }
            "内置公共签名服务不可删除" => "The built-in public signers can't be removed",
            "恢复内置公共签名" => "Restore Built-in Signers",
            "没有可用档位时自动回退可用档位" => {
                "Falls back to an available tier when the selected one is unavailable"
            }
            "正在准备推荐队列…" => "Preparing recommendations…",
            "推荐队列还没有加载" => "Recommendations haven't loaded yet",
            "正在准备播放…" => "Preparing playback…",
            "正在创建二维码…" => "Creating QR code…",
            "正在播放" => "Now Playing",
            "综合" => "All",
            "歌曲" => "Songs",
            "歌单" => "Playlists",
            "输入关键词进行搜索" => "Type a keyword to search",
            "没有找到相关内容" => "No matching results",
            "没有找到相关歌曲" => "No matching songs",
            "没有找到相关音乐人" => "No matching artists",
            "没有找到相关专辑" => "No matching albums",
            "没有找到相关歌单" => "No matching playlists",
            "搜索中…" => "Searching…",
            "歌单已关闭" => "Playlist closed",
            "还没有选择音乐人" => "No artist selected",
            "正在读取音乐人热歌…" => "Loading artist hits…",
            "暂时没有读到音乐人热歌" => "Artist hits unavailable",
            "还没有选择专辑" => "No album selected",
            "正在读取专辑歌曲…" => "Loading album tracks…",
            "暂时没有读到专辑歌曲" => "Album tracks unavailable",
            "加载更多歌曲" => "Load more songs",
            "播放全部" => "Play All",
            "加载更多探索歌单" => "Load More Playlists",
            "加载更多探索歌单（当前 {n} 张）" => "Load More Playlists ({n} loaded)",
            "正在加载…" => "Loading…",
            "重试" => "Retry",
            "重试加载" => "Retry",
            "常用模式" => "Frequently Used",
            "探索更多新模式" => "Explore More Modes",
            "常用模式已更新" => "Modes updated",
            "服务端暂时没有可用的模式" => "No modes available right now",
            "正在读取探索歌单…" => "Loading playlists…",
            "暂无探索歌单" => "No discovery playlists",
            "探索歌单暂不可用" => "Playlists unavailable",
            "电台" => "Radio",
            "首" => "tracks",
            "账号" => "Account",
            "账号、签名服务与音质偏好" => "Account, signer and audio quality",
            "已登录" => "Signed in",
            "未登录" => "Signed out",
            "用户 {} · {}" => "User {} · {}",
            "VIP" => "VIP",
            "非 VIP" => "Non-VIP",
            "正在读取账号信息…" => "Loading account…",
            "登录后才能使用搜索、歌单与播放" => {
                "Sign in to use search, playlists and playback"
            }
            "去登录" => "Sign In",
            "退出登录" => "Sign Out",
            "主题" => "Theme",
            "语言" => "Language",
            "跟随系统" => "System",
            "点击关闭按钮时" => "When clicking the close button",
            "窗口按钮" => "Window controls",
            "窗口与搜索" => "Window & Search",
            "音质与输出" => "Audio Quality & Output",
            "音质偏好" => "Audio Quality",
            "音质已设为 {}，从下一首生效" => "Quality set to {}; applies from the next track",
            "音频输出" => "Audio Output",
            "自动（推荐）" => "Auto (recommended)",
            "优先原生 PipeWire，失败后回退 ALSA" => {
                "Prefer native PipeWire, fall back to ALSA on failure"
            }
            "PipeWire" => "PipeWire",
            "强制尝试原生 PipeWire；失败后仍回退 ALSA" => {
                "Always try native PipeWire; still falls back to ALSA on failure"
            }
            "ALSA" => "ALSA",
            "跳过 PipeWire，直接使用系统默认 ALSA 设备" => {
                "Skip PipeWire and use the system default ALSA device"
            }
            "输出采样率" => "Output Sample Rate",
            "默认 48 kHz；更高采样率需要音频设备支持" => {
                "48 kHz by default; higher rates require device support"
            }
            "44.1 kHz" => "44.1 kHz",
            "CD 音源；需要音频设备支持" => "CD audio; requires device support",
            "48 kHz（默认）" => "48 kHz (default)",
            "兼容性与稳定性最好" => "Best compatibility and stability",
            "96 kHz" => "96 kHz",
            "适合 24/96 无损；需要设备支持" => {
                "For 24/96 lossless; requires device support"
            }
            "192 kHz" => "192 kHz",
            "成本更高，需音频设备也支持" => "Higher cost; the device must support it too",
            "音频输出设置已保存：{}；失败时保留当前输出并提示" => {
                "Audio output setting saved: {}; the current output is kept if switching fails"
            }
            "输出采样率设置已保存：{}；失败时保留当前输出并提示" => {
                "Output sample rate setting saved: {}; the current output is kept if switching fails"
            }
            "选择播放输出方式；切换后会从原位置续播" => {
                "Choose the playback output; playback resumes from the current position"
            }
            "使用系统默认输出设备；切换后会从原位置续播" => {
                "Uses the system default output device; playback resumes from the current position"
            }
            "环境变量已设置，对应音频选择置灰且不生效" => {
                "Environment variables are set; the corresponding audio choices are disabled"
            }
            "平直" => "Flat",
            "流行" => "Pop",
            "摇滚" => "Rock",
            "古典" => "Classical",
            "低音增强" => "Bass Boost",
            "人声增强" => "Vocal Boost",
            "爵士" => "Jazz",
            "电子" => "Electronic",
            "高音增强" => "Treble Boost",
            "自定义预设 {}" => "Custom preset {}",
            "音效" => "Audio Effects",
            "均衡器" => "Equalizer",
            "恢复平直" => "Reset to Flat",
            "均衡器已关闭；开启后可调节曲线" => {
                "Equalizer is off. Turn it on to adjust the curve."
            }
            "自定义（未保存）" => "Custom (unsaved)",
            "自定义预设" => "Custom Presets",
            "已保存 {} / 20" => "{} / 20 saved",
            "保存为自定义预设" => "Save as Custom Preset",
            "另存为新预设" => "Save as New Preset",
            "还没有自定义预设；调好曲线后点「保存为自定义预设」" => {
                "No custom presets yet. Adjust the curve, then click \"Save as Custom Preset\"."
            }
            "显示全部 {} 条" => "Show all {}",
            "收起" => "Show less",
            "调节" => "Adjust",
            "最大 {} dB · 最小 {} dB" => "Max {} dB · Min {} dB",
            "最多保存 20 个自定义预设；删掉一个再保存" => {
                "Keeps up to 20 custom presets. Remove one to save another."
            }
            "自定义预设编号已用尽，无法再保存" => "Custom preset IDs are used up; can't save more.",
            "已保存自定义预设：{}" => "Saved custom preset: {}",
            "已另存为自定义预设：{}" => "Saved as new custom preset: {}",
            "已删除自定义预设：{}" => "Removed custom preset: {}",
            "已删除自定义预设：{}；曲线保留" => "Removed custom preset: {}; the curve is kept.",
            "已删除自定义预设：{}；已恢复平直" => "Removed custom preset: {}; reset to flat.",
            "当前曲目自动前级 {}" => "Current track auto preamp: {}",
            "{} 段增益 {}" => "{} band gain {}",
            "自动前级按当前曲线峰值预留 1 dB 余量，降低削波风险" => {
                "Auto preamp reserves 1 dB headroom above the current curve peak to reduce clipping risk."
            }
            "曲线按 48 kHz 参考采样率示意" => "Curve shown at 48 kHz reference (schematic).",
            "竖条是各段增益，曲线是合成频响；拖动竖条调节" => {
                "Bars are band gains; the curve is the combined response. Drag a bar to adjust."
            }
            "当前采样率下 {} 段不生效" => "{} bands are inactive at the current sample rate.",
            "曲线超出 ±12 dB 显示范围" => "Curve exceeds the ±12 dB display range.",
            "已开启均衡器" => "Equalizer on",
            "已关闭均衡器（曲线保留）" => "Equalizer off (curve kept)",
            "已切换到预设：{}" => "Switched to preset: {}",
            "已开启均衡器并切换到预设：{}" => "Equalizer on; switched to preset: {}",
            "已切换到预设：{}（未保存的修改已丢弃）" => {
                "Switched to preset: {} (unsaved changes discarded)"
            }
            "已开启均衡器并切换到预设：{}（未保存的修改已丢弃）" => {
                "Equalizer on; switched to preset: {} (unsaved changes discarded)"
            }
            "已恢复平直" => "Reset to flat",
            "已恢复平直（均衡器仍关闭）" => "Reset to flat (equalizer still off)",
            "当前已是平直" => "Already flat",
            "音质：从下一首生效" => "Quality: applies from the next track",
            "已降档：所选 {}，实际 {}" => "Lower tier than selected: chose {}, got {}",
            "高于所选：所选 {}，实际 {}" => "Higher tier than selected: chose {}, got {}",
            "不符" => "Mismatch",
            // 「自动」说明与档位回退说明合并进档位菜单（#93 §2.2），不再单独成句。
            "音质" => "Quality",
            "外观与语言" => "Appearance & Language",
            "播放与快捷键" => "Playback & Shortcuts",
            "存储" => "Storage",
            "高级与关于" => "Advanced & About",
            "缓存占用" => "Cache usage",
            "缓存上限" => "Cache limit",
            "容量上限" => "Cache limit",
            "缓存详情" => "Cache details",
            "诊断日志详情" => "Diagnostic log details",
            "关于" => "About",
            "签名服务" => "Signing service",
            "配置路径" => "Config path",
            "更改" => "Change",
            "未开启" => "Off",
            "清除诊断日志不会清空歌曲缓存" => {
                "Clearing diagnostic logs never clears the song cache"
            }
            "自动选择账号可用的最高音质" => {
                "Auto picks the best tier your account allows"
            }
            "若不是你选的，点「自动」即可恢复跟随账号权益" => {
                "Not your choice? Pick Auto to follow your account again"
            }
            "当前档位由程序推导，点「自动」即可恢复跟随账号权益" => {
                "Current tier was automatically derived; pick Auto to follow your account again"
            }
            "手动选择" => "Manual",
            "程序推导" => "Program-derived",
            "来源未知" => "Unknown",
            "已缓存的歌曲会保持原来的档位；想按新权益重取，清空缓存或换一首" => {
                "Cached songs keep their original tier; clear the cache or switch tracks to refetch"
            }
            "自动" => "Auto",
            "Hi-Res 无损" => "Hi-Res Lossless",
            "Hi-Res" => "Hi-Res",
            "杜比全景声" => "Dolby Atmos",
            "无损" => "Lossless",
            "极高" => "Very High",
            "较高" => "High",
            "流畅" => "Standard",
            "省流" => "Data saver",
            "未知" => "Unknown",
            "缓存" => "Cache",
            "共 {}（歌曲 {} 首 {} / 封面 {} 张 {}）" => {
                "Total {} ({} songs {}, {} covers {})"
            }
            "清除歌曲缓存" => "Clear Song Cache",
            "其他" => "Other",
            "贡献者" => "Contributors",
            "图没出来，点一下重试" => "Image didn't load. Click to retry.",
            "签名服务：{}" => "Signer: {}",
            "（未配置）" => "(not configured)",
            "未配置" => "Not configured",
            "配置：{}" => "Config: {}",
            "编辑" => "Edit",
            "GitHub: {}" => "GitHub: {}",
            "歌手" => "Artist",
            "时长" => "Time",
            "这里还没有内容" => "Nothing here yet",
            "未登录：先在「登录」页扫码" => "Sign in with QR code first",
            "正在读取…" => "Loading…",
            "来自汽水的推荐" => "Recommended for you",
            "按场景选歌" => "Choose by scene",
            "音乐人详情" => "Artist Details",
            "专辑详情" => "Album Details",
            "还没有歌单" => "No playlists",
            "登录后这里会显示你的歌单" => "Your playlists appear after sign-in",
            "正在读取歌单…" => "Loading playlists…",
            "登录后这里会显示你收藏的歌曲" => "Liked songs appear after sign-in",
            "还没有喜欢的歌曲" => "No liked songs yet",
            "正在读取我喜欢的音乐…" => "Loading liked music…",
            "正在读取歌单曲目…" => "Loading playlist tracks…",
            "播放中" => "Playing",
            "已暂停" => "Paused",
            "请使用汽水音乐 App 扫码登录" => "Scan with the Qishui Music app",
            "会话 {}…" => "Session {}…",
            "等待扫码" => "Waiting for scan",
            "已扫码" => "Scanned",
            "登录成功" => "Signed in",
            "已过期" => "Expired",
            "失败" => "Failed",
            "现在播放" => "Now Playing",
            "歌词" => "Lyrics",
            "队列" => "Queue",
            "播放队列 · {} 首" => "Queue · {} tracks",
            "已播放 · {} 首" => "Played · {}",
            "接下来 · {} 首" => "Up Next · {}",
            "没有可用歌词" => "No lyrics available",
            "纯音乐，请欣赏" => "Instrumental — enjoy the music",
            "正在读取歌词…" => "Loading lyrics…",
            "设置已保存" => "Settings saved",
            "配置文件已更新，改动已生效" => "Config file updated; changes are now live.",
            "配置文件解析失败（{}）：已保留当前设置，未改动文件" => {
                "Failed to parse the config file ({}). Current settings kept; file untouched."
            }
            "配置文件损坏，已从备份恢复；坏文件保留在 {}" => {
                "Config file was corrupt; recovered from backup. The broken file is saved at {}."
            }
            "配置文件损坏（{}）：已用默认设置启动，原文件未改动" => {
                "Config file is corrupt ({}): started with defaults. The original file was left untouched."
            }
            "已配置登录与签名服务，可以去「搜索」或「推荐」了" => "Signed in and signer ready. Try Discover or Search.",
            "还没配好：请在「设置」里填 Cookie 与签名服务地址（或设 SODA_COOKIE / QISHUI_SIGNER_URL）" => "Not ready: set Cookie and signer URL in Settings (or use SODA_COOKIE / QISHUI_SIGNER_URL).",
            "推荐队列" => "Recommendation queue",
            "请先在「设置 → 账户」扫码登录" => "Sign in with QR code in Settings → Account.",
            "语言已切换为中文" => "Language switched to Chinese",
            "就绪" => "Ready",
            "等待扫码…" => "Waiting for scan…",
            "已打开二次验证窗口，请在其中完成验证" => {
                "Second-verification window opened. Complete the verification there."
            }
            "正在播放的曲目不能从队列移除，可直接点「下一首」" => {
                "The playing track can't be removed from the queue. Use Next instead."
            }
            "已登录：{}（{}）" => "Signed in: {} ({})",
            "非 VIP" => "Non-VIP",
            "主题已切换为{}" => "Theme switched to {}",
            "主题已恢复为跟随系统" => "Theme restored to system",
            "正在读取「{}」歌词…" => "Loading lyrics for “{}”…",
            "已切换到{}队列" => "Switched to {} queue",
            "正在读取听歌模式…" => "Loading listening modes…",
            "正在加载更多探索歌单…" => "Loading more discovery playlists…",
            "没有更多探索歌单" => "No more discovery playlists",
            "探索歌单已追加 {} 张" => "Added {} discovery playlists",
            "「{}」队列" => "{} queue",
            "正在加载「{}」队列…" => "Loading {} queue…",
            "已准备播放：{}" => "Ready to play: {}",
            "「{}」电台" => "{} radio",
            "正在加载电台「{}」…" => "Loading radio “{}”…",
            "电台「{}」没有可播放曲目" => "Radio “{}” has no playable tracks",
            "正在加载歌单「{}」…" => "Loading playlist “{}”…",
            "歌单「{}」没有可播放曲目" => "Playlist “{}” has no playable tracks",
            "推荐队列已追加 {} 首" => "Added {} recommendation tracks",
            "已退出登录" => "Signed out",
            "共 {} 个歌单" => "{} playlists",
            "已收藏：{}" => "Liked: {}",
            "已取消收藏：{}" => "Unliked: {}",
            "我喜欢的音乐：{} 首" => "Liked Music: {} tracks",
            "已入队：{}" => "Queued: {}",
            "播放模式：{}" => "Play mode: {}",
            "列表循环" => "Loop queue",
            "单曲循环" => "Repeat one",
            "随机播放" => "Shuffle",
            "正在读取歌单「{}」…" => "Loading playlist “{}”…",
            "搜索歌单共 {} 首" => "Search playlist: {} tracks",
            "下一首将播放：{}" => "Play next: {}",
            "歌单" => "Playlist",
            "歌单共 {} 首" => "Playlist: {} tracks",
            "播放中" => "Playing",
            "已暂停" => "Paused",
            "正在准备播放：{}…" => "Preparing playback: {}…",
            "播放中：{}" => "Playing: {}",
            "先输入关键词再回车" => "Type a keyword and press Enter",
            "搜索历史" => "Search History",
            "仅保存在本机，最多保留 10 条；关闭后会清空记录" => {
                "Stored only on this device. Keeps up to 10 entries. Turning it off clears the history."
            }
            "保存搜索历史" => "Save search history",
            "已保存 {} 条搜索历史" => "{} saved searches",
            "搜索历史已清空" => "Search history cleared",
            "搜索历史已开启" => "Search history enabled",
            "搜索历史已关闭，记录已清空" => "Search history disabled; history cleared",
            "清空" => "Clear",
            "正在搜索「{}」…" => "Searching “{}”…",
            "「{}」共 {} 条结果" => "“{}”: {} results",
            "音乐人已加载" => "Artist loaded",
            "音乐人歌曲已加载" => "Artist tracks loaded",
            "专辑共 {} 首" => "Album: {} tracks",
            "暂停" => "Pause",
            "播放" => "Play",
            "上一首" => "Previous Track",
            "下一首" => "Next Track",
            "显示主窗口" => "Show Main Window",
            "退出" => "Quit",
            "未在播放" => "Not playing",
            "选择一首歌开始播放吧" => "Choose a song to start playback",
            "已播放 · {} 首" => "Played · {}",
            "接下来 · {} 首" => "Up Next · {}",
            "播放队列 · {} 首" => "Play Queue · {} tracks",
            "我的音乐" => "My Music",
            "会话 {}…" => "Session {}…",
            "搜索中…" => "Searching…",
            "{} 条结果" => "{} results",
            "未登录：先在「登录」页扫码" => "Sign in with QR code first",
            "正在读取…" => "Loading…",
            "{} 首" => "{} tracks",
            "{} 个歌单" => "{} playlists",
            "账号、签名服务与音质偏好" => "Account, signer and audio quality",
            "来自汽水的推荐" => "Recommended for you",
            "按场景选歌" => "Choose by scene",
            "音乐人详情" => "Artist Details",
            "专辑详情" => "Album Details",
            "亿" => "B",
            "万" => "K",
            "综合" => "All",
            "音乐人" => "Artists",
            "专辑" => "Albums",
            "{}人关注 · {}首歌" => "{} followers · {} songs",
            "搜索" => "Search",
            "电台" => "Radio",
            "正在加载…" => "Loading…",
            "加载更多探索歌单（当前 {} 张）" => "Load More Playlists ({} loaded)",
            "用户 {} · {}" => "User {} · {}",
            "中文" => "中文",
            "语言已恢复为跟随系统" => "Language restored to system",
            "共 {}（歌曲 {} 首 {} / 封面 {} 张 {}）" => "Total {} ({} songs {}, {} covers {})",
            "至少 {}（歌曲 {} 首 {} / 封面 {} 张 {}）" => {
                "At least {} ({} songs {}, {} covers {})"
            }
            "至少 {}（歌曲读不到 / 封面 {} 张 {}）" => {
                "At least {} (songs can't be read / {} covers {})"
            }
            "至少 {}（歌曲 {} 首 {} / 封面读不到）" => {
                "At least {} ({} songs {} / covers can't be read)"
            }
            "歌曲读不到（封面 {} 张 {}）" => "Songs can't be read ({} covers {})",
            "歌曲 {} 首 {}（封面读不到）" => "{} songs {} (covers can't be read)",
            "暂时读不到缓存占用，稍后会自动重试" => {
                "Cache usage can't be read right now. Retrying automatically."
            }
            "有缓存文件暂时读不到，数字可能偏小；稍后会自动重试" => {
                "Some cache files can't be read right now, so these numbers may be low. Retrying automatically."
            }
            "上限可能暂时没生效" => "The limit may not apply yet",
            "上限可能暂时没生效；稍后会自动重试" => {
                "The limit may not apply yet. Retrying automatically."
            }
            "已清理缓存：{} 个文件" => "Cleared {} cache files",
            "已清理缓存：{} 个文件；有缓存文件暂时读不到，可能没清干净" => {
                "Cleared {} cache files; some files couldn't be read, so a few may remain"
            }
            "已清理缓存：{} 个文件；有个别缓存目录清不掉，可能没清干净" => {
                "Cleared {} cache files; some cache folders couldn't be cleared, so some files may remain"
            }
            "音频缓存上限：{}（合计还含封面，封面另有 {} 上限）" => {
                "Audio cache limit: {} (the total also includes covers, which have their own {} limit)"
            }
            "自动清理较早使用的歌曲；占用偶尔会暂时超过上限" => {
                "Older songs are cleaned up automatically; usage can briefly go over the limit"
            }
            "上次清理没能删到上限以下：有文件正在使用或暂时删不掉" => {
                "The last cleanup couldn't get under the limit: some files are in use or can't be removed yet"
            }
            "上次清理没能删到上限以下：有文件正在使用或暂时删不掉，稍后会自动重试" => {
                "The last cleanup couldn't get under the limit: some files are in use or can't be removed yet. Retrying automatically."
            }
            "正在播放或下载的文件会保留，等它们停用后再清一次" => {
                "Files in use for playback or download are kept; clear again once they're released"
            }
            "清空缓存" => "Clear Cache",
            "正在清理…" => "Clearing…",
            "升级已缓存歌曲" => "Upgrade Cached Songs",
            "将已有低档位缓存重新拉取为更高音质，失败不会损坏旧缓存" => {
                "Re-fetch cached audio at a higher quality without affecting existing files on failure"
            }
            "没有可升级的歌曲：已达目标、30 天后会自动重探该档位，或当前缓存条件不支持升级" => {
                "No songs to upgrade: already at the target, that tier is automatically re-checked after 30 days, or the cache does not support upgrading"
            }
            "{} 首歌曲可升级 · 预估流量 {} · 存储变化 {}" => {
                "{} songs can be upgraded · Estimated data usage {} · Storage change {}"
            }
            "{} 首旧缓存未记录档位" => {
                "{} legacy caches have no recorded quality tier"
            }
            "正在计算升级预估…" => "Estimating upgrade…",
            "正在升级 ({} / {})…" => "Upgrading ({} / {})…",
            "批量升级" => "Batch Upgrade",
            "正在停止批量升级…" => "Stopping batch upgrade…",
            "正在停止…" => "Stopping…",
            "账号已变更，批量已停止 ({} / {})" => {
                "Account changed; batch upgrade stopped ({} / {})"
            }
            "登录状态已变化，批量已停止 ({} / {})" => {
                "Sign-in state changed; batch upgrade stopped ({} / {})"
            }
            "已取消 ({} / {})" => "Cancelled ({} / {})",
            "正在退出登录，批量已停止 ({} / {})" => {
                "Signing out; batch upgrade stopped ({} / {})"
            }
            "缓存升级完成：成功升级 {} 首，{} 首失败，{} 首无更好整曲，{} 首升级结果未知" => {
                "Cache upgrade complete: upgraded {} songs, {} failed, {} without a better full track, {} with unknown upgrade results"
            }
            "正在整理缓存，请稍后再试" => "Cache maintenance is running; try again in a moment",
            "正在退出登录，请稍后再试" => "Signing out; try again in a moment",
            "批量升级进行中，请先取消再清空缓存" => {
                "Batch upgrade is running; cancel it before clearing the cache"
            }
            "正在停止批量升级，等这一首跑完再清缓存" => {
                "Stopping batch upgrade; clear the cache after the current song finishes"
            }
            "「{}」音质需 VIP 会员权限" => "\"{}\" quality requires VIP membership",
            "「{}」音质需 VIP 会员权限，当前账号未确认该权益" => {
                "\"{}\" quality requires VIP membership; that entitlement isn't confirmed for the current account"
            }
            "诊断日志" => "Diagnostic Logs",
            "默认记录在本机，用于排查播放问题；「清空缓存」不会删除它们" => {
                "Stored on this device to help diagnose playback problems; Clear Cache never removes them"
            }
            "日志目录：{}" => "Log directory: {}",
            "日志可能含接口地址（查询串已移除），请勿公开上传" => {
                "Logs may contain service URLs (query strings removed). Don't upload them publicly."
            }
            "详细日志" => "Detailed Logs",
            "多记播放、预取与界面耗时等调试信息；仍不含 Cookie、签名与查询串" => {
                "Record more playback, prefetch and frame-time detail; still no cookies, signatures or query strings"
            }
            "已开启详细日志：六个话题都会记到 DEBUG，重启后保持" => {
                "Detailed logs on: all six topics record at DEBUG and stay on after restart"
            }
            "已关闭详细日志：回到 INFO，环境变量仍然有效" => {
                "Detailed logs off: back to INFO; environment variables still apply"
            }
            "打开日志目录" => "Open Log Folder",
            "清除诊断日志" => "Clear Diagnostic Logs",
            "正在清除…" => "Clearing…",
            "已清除诊断日志" => "Diagnostic logs cleared",
            "清除诊断日志失败，文件可能被其他程序占用" => {
                "Couldn't clear diagnostic logs. Another program may be using the files."
            }
            "签名服务：{}" => "Signing service: {}",
            "配置：{}" => "Config: {}",
            "创建二维码失败，可点「重新获取二维码」重试" => {
                "Failed to create QR code. Try again."
            }
            "请用汽水音乐 App 扫码并确认" => {
                "Scan and confirm with the Qishui Music app."
            }
            "登录成功，正在读取账号信息…" => "Signed in. Loading account…",
            "二维码已过期，正在自动换新码…" => "QR code expired. Refreshing…",
            "二维码已过期" => "QR code expired",
            "二维码多次过期，请重新获取二维码" => {
                "The QR code expired several times. Get a new one."
            }
            "二维码有效期未知" => "QR expiry unavailable",
            "二维码剩余 {} 分 {} 秒" => "QR code expires in {}m {}s",
            "二维码剩余 {} 秒" => "QR code expires in {}s",
            "二维码登录超时，请重新获取二维码" => {
                "QR sign-in timed out. Get a new QR code."
            }
            "二维码反复过期，请稍后重试" => {
                "The QR code keeps expiring. Try again in a moment."
            }
            "重新获取二维码" => "Get a new QR code",
            "验证窗口已打开；完成后这里会自动更新" => {
                "Verification window opened; this view updates when it completes."
            }
            "需要二次验证，正在打开验证窗口…" => {
                "Second verification required. Opening the verification window…"
            }
            "还没有正在播放的歌曲" => "No song is playing",
            "正在读取听歌模式…" => "Loading listening modes…",
            "正在加载更多探索歌单…" => "Loading more discovery playlists…",
            "没有更多探索歌单" => "No more discovery playlists",
            "读取听歌模式失败：" => "Failed to load listening modes: ",
            "正在加载推荐队列…" => "Loading recommendation queue…",
            "推荐队列还在加载，稍等一下…" => "Recommendations are still loading. One moment…",
            "加载推荐队列失败：" => "Failed to load recommendation queue: ",
            "加载电台失败：" => "Failed to load radio queue: ",
            "正在加载更多推荐…" => "Loading more recommendations…",
            "加载更多推荐失败：" => "Failed to load more recommendations: ",
            "已退出登录" => "Signed out",
            "需要先登录才能读取歌单" => "Sign in to load playlists",
            "读取歌单失败：" => "Failed to load playlists: ",
            "需要先登录才能读取收藏" => "Sign in to load liked music",
            "读取收藏失败：" => "Failed to load liked music: ",
            "队列是空的：先去搜索或打开一张歌单" => {
                "Queue is empty. Search or open a playlist."
            }
            "SodaM" => "SodaM",
            "正在搜索…" => "Searching…",
            "从队列移除" => "Remove from Queue",
            "这首歌暂时没有歌词" => "No lyrics for this track",
            _ => return None,
        })
    }

    /// 引擎错误文案的查表入口。
    ///
    /// 单独一张表是因为形状不同：`PlaybackSnapshot::error` 是运行时 `String`，
    /// 而 [`Self::text`] 的键是编译期 `&'static str`。表里的键必须与
    /// `sodam-core/src/audio.rs` 写进快照的说法逐字一致。
    pub fn engine_error(self, message: &str) -> String {
        if self.resolved().is_zh() {
            return message.to_string();
        }
        let english = match message {
            "音频播放没能启动，请重启应用。" => {
                "Audio playback couldn't start. Restart the app."
            }
            "音频线程已退出，请重启应用" => {
                "The audio worker stopped. Please restart the app."
            }
            "音频输出中断了。" => "Audio output stopped.",
            "找不到可用的音频设备。" => "No audio device is available.",
            "音频设备不可用，请重新播放。" => {
                "The audio device is unavailable. Press play to try again."
            }
            "音频输出长时间无响应，请重试播放" => {
                "Audio output stopped responding. Try playing again."
            }
            "切换音频设备后没能继续播放。" => {
                "Playback didn't resume after switching the audio device."
            }
            "音频输出重配失败，已保留当前输出。" => {
                "Audio output reconfiguration failed; the current output was kept."
            }
            "这首歌的文件读不出来，请重新播放。" => {
                "This song's file can't be read. Press play to try again."
            }
            "当前曲目没有可重新打开的缓存" => {
                "The current track has no cached file to reopen"
            }
            "音频源不支持后退/跳转" => {
                "This track can't seek backward or jump to a position"
            }
            "还没有可播放的曲目" => "Nothing to play yet",
            _ => message,
        };
        english.to_string()
    }
}

impl Language {
    fn normalize_placeholders(value: String) -> String {
        let chars: Vec<char> = value.chars().collect();
        let mut out = String::with_capacity(value.capacity());
        let mut index = 0;
        while index < chars.len() {
            if chars[index] != '{' {
                out.push(chars[index]);
                index += 1;
                continue;
            }
            if chars.get(index + 1) == Some(&'}') {
                out.push_str("{}");
                index += 2;
                continue;
            }
            let mut cursor = index + 1;
            while cursor < chars.len()
                && (chars[cursor].is_ascii_alphanumeric() || chars[cursor] == '_')
            {
                cursor += 1;
            }
            if cursor > index + 1 && chars.get(cursor) == Some(&'}') {
                out.push_str("{}");
                index = cursor + 1;
            } else {
                let end = (cursor + 1).min(chars.len());
                out.extend(&chars[index..end]);
                index = end;
            }
        }
        out
    }

    /// 用顺序占位符格式化；词典里的 `{err}` 这类命名占位符也会按顺序填充。
    pub fn textf(self, key: &'static str, args: &[String]) -> String {
        let mut value = Self::normalize_placeholders(self.text(key).to_string());
        for arg in args {
            value = value.replacen("{}", arg, 1);
        }
        value
    }
}

/// 官方 47 种听歌模式是固定集合；服务端只下发中文名，
/// 这里按稳定的 `sub_queue_type` 提供英文展示名。
pub fn scene_mode_text(language: Language, sub_queue_type: &str, fallback: &str) -> String {
    if language.resolved().is_zh() {
        return fallback.to_string();
    }
    // 服务端常见格式是 `scene_mode_emo`；本地熟悉/新鲜没有前缀。
    let sub_queue_type = sub_queue_type
        .strip_prefix("scene_mode_")
        .unwrap_or(sub_queue_type);
    match sub_queue_type {
        "familiar" => "Familiar".to_string(),
        "fresh" => "Fresh".to_string(),
        "bath" => "Bath Time".to_string(),
        "beach" => "Beach".to_string(),
        "bedtime" => "Bedtime".to_string(),
        "breakup" => "Breakup".to_string(),
        "calm" => "Calm".to_string(),
        "cantonese" => "Cantonese".to_string(),
        "car_mode" => "Car Mode".to_string(),
        "child" => "Kids".to_string(),
        "chill" => "Chill".to_string(),
        "chinese_style" => "Chinese Style".to_string(),
        "classic" => "Classical".to_string(),
        "clean_up" => "Clean Up".to_string(),
        "commute" => "Commute".to_string(),
        "country" => "Country".to_string(),
        "dj" => "DJ".to_string(),
        "douyin_roam" => "Douyin Roaming".to_string(),
        "drunk" => "Tipsy".to_string(),
        "electronic" => "Electronic".to_string(),
        "emo" => "Emo".to_string(),
        "english" => "English Songs".to_string(),
        "fish" => "Fishing".to_string(),
        "focus" => "Focus".to_string(),
        "folk" => "Folk".to_string(),
        "game" => "Gaming".to_string(),
        "get_up" => "Wake Up".to_string(),
        "happy" => "Happy".to_string(),
        "heal" => "Healing".to_string(),
        "jpop" => "J-Pop".to_string(),
        "kpop" => "K-Pop".to_string(),
        "ktv" => "KTV".to_string(),
        "library" => "Library".to_string(),
        "love_song" => "Love Songs".to_string(),
        "lucky" => "Lucky".to_string(),
        "lying_flat" => "Lying Flat".to_string(),
        "night_time" => "Late Night".to_string(),
        "non_vocal" => "Non-Vocal".to_string(),
        "nostalgic" => "Nostalgia".to_string(),
        "rain" => "Rain".to_string(),
        "rap" => "Rap".to_string(),
        "rnb" => "R&B".to_string(),
        "rock" => "Rock".to_string(),
        "slow_motion" => "Slow Motion".to_string(),
        "sport" => "Workout".to_string(),
        "sweet_girl" => "Sweet Girl".to_string(),
        "travel" => "Travel".to_string(),
        _ => fallback.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                rs_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    /// 一条模板填几个参数：`{}` 和 `{name}` 都算一个，`textf` 两种都认。
    fn placeholders(template: &str) -> usize {
        Language::normalize_placeholders(template.to_string())
            .matches("{}")
            .count()
    }

    /// 取出 `needle`（如 `.tr(`）后紧跟的字符串字面量；允许换行缩进。
    fn literal_keys<'a>(source: &'a str, needle: &str) -> Vec<&'a str> {
        let mut keys = Vec::new();
        let mut index = 0;
        while let Some(found) = source[index..].find(needle) {
            let after_needle = index + found + needle.len();
            let rest = &source[after_needle..];
            let trimmed = rest.trim_start();
            let skipped = rest.len() - trimmed.len();
            let Some(body) = trimmed.strip_prefix('"') else {
                index = after_needle;
                continue;
            };
            let Some(end) = body.find('"') else {
                break;
            };
            let key = &body[..end];
            if !key.chars().any(|c| matches!(c, '\\' | '\n' | '\r')) {
                keys.push(key);
            }
            index = after_needle + skipped + end + 2;
        }
        keys
    }

    /// 从 `start`（开括号之后）按顶层逗号切分参数；字符串字面量整体跳过。
    fn call_arguments(source: &str, start: usize) -> Option<Vec<&str>> {
        let bytes = source.as_bytes();
        let mut args = Vec::new();
        let mut depth = 0usize;
        let mut arg_start = start;
        let mut i = start;
        while i < bytes.len() {
            match bytes[i] {
                b'"' => {
                    i += 1;
                    while i < bytes.len() {
                        match bytes[i] {
                            b'\\' => i += 2,
                            b'"' => {
                                i += 1;
                                break;
                            }
                            _ => i += 1,
                        }
                    }
                    continue;
                }
                b'(' | b'[' | b'{' => depth += 1,
                b')' => {
                    if depth == 0 {
                        args.push(&source[arg_start..i]);
                        return Some(args);
                    }
                    depth -= 1;
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    args.push(&source[arg_start..i]);
                    arg_start = i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    /// 取出 `needle`（如 `.failure_text(`）调用的第 `index` 个参数；只接受纯字符串字面量。
    fn nth_argument_literal<'a>(source: &'a str, needle: &str, index: usize) -> Vec<&'a str> {
        let mut keys = Vec::new();
        let mut search = 0;
        while let Some(found) = source[search..].find(needle) {
            let after_needle = search + found + needle.len();
            if let Some(arg) =
                call_arguments(source, after_needle).and_then(|args| args.get(index).copied())
            {
                let arg = arg.trim();
                let literal = arg
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .filter(|body| !body.chars().any(|c| matches!(c, '\\' | '"' | '\n' | '\r')));
                if let Some(body) = literal {
                    keys.push(body);
                }
            }
            search = after_needle;
        }
        keys
    }

    /// `failure_text` 的第三个参数才是用户可见文案；常量参数不参与字典检查。
    #[test]
    fn failure_text_visible_literal_is_scanned() {
        let source = r#"
            let a = root.failure_text("上下文", &err, "可见文案");
            let b = root.failure_text("上下文", &err, RETRY_TEXT);
            let c = root.failure_text(
                "多行上下文",
                &err,
                "多行可见文案",
            );
        "#;
        assert_eq!(
            nth_argument_literal(source, ".failure_text(", 2),
            vec!["可见文案", "多行可见文案"]
        );
    }

    /// 英文界面的静态文案必须都能在词典里查到，否则会静默回退中文。
    ///
    /// `set_status` 也要扫：它就是「`localized` + 写状态行」，而状态行现在是切档、
    /// 档位不符这类反馈的唯一去处（#82），漏在守卫外面等于英文界面随时会露出中文。
    #[test]
    fn every_static_ui_key_has_an_english_entry() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rs_files(&src, &mut files);
        assert!(files.len() > 20, "没扫到源码文件，扫描逻辑可能已失效");

        let mut scanned = 0;
        let mut missing = Vec::new();
        let mut mismatched = Vec::new();
        for file in files {
            if file.ends_with("ui/i18n.rs") {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&file) else {
                continue;
            };
            let mut keys = literal_keys(&source, ".tr(");
            keys.extend(literal_keys(&source, ".localized("));
            keys.extend(literal_keys(&source, ".set_status("));
            // 直接拿 Language 查表的地方也要扫：设置页这类纯函数没法拿到 Root，
            // 文案只能走 `text` / `textf`，漏掉它们等于开一扇后门。
            keys.extend(literal_keys(&source, ".text("));
            // `localized_or_raw` 只在直接传字面量时才扫得到：展示名那类调用点
            // 传的是函数结果（`signer_display_name(..)`），这里扫不到——那些展示
            // 串由 `signer_url_error_keys_have_english_entries` 守着。
            keys.extend(literal_keys(&source, ".localized_or_raw("));
            keys.extend(literal_keys(&source, ".textf("));
            // 行内提示存的是 key，渲染时才查表（`ShortcutNote::Text("…")`），
            // 不经过 `.tr(` 的样子，这里补扫一处。
            keys.extend(literal_keys(&source, "ShortcutNote::Text("));
            keys.extend(nth_argument_literal(&source, ".failure_text(", 2));
            for key in keys {
                scanned += 1;
                let Some(english) = Language::english_text(key) else {
                    missing.push(format!("{}: {key}", file.display()));
                    continue;
                };
                // `textf` 按顺序填占位符：英文少一个就会输出半截话，界面看不出来。
                let want = placeholders(key);
                let got = placeholders(english);
                if want != got {
                    mismatched.push(format!(
                        "{}: {key}（{} 个 -> {} 个）",
                        file.display(),
                        want,
                        got
                    ));
                }
            }
        }

        assert!(scanned > 100, "没扫到 UI 文案，扫描逻辑可能已失效");
        missing.sort();
        missing.dedup();
        assert!(
            missing.is_empty(),
            "英文词典缺少这些 key：\n{}",
            missing.join("\n")
        );
        mismatched.sort();
        mismatched.dedup();
        assert!(
            mismatched.is_empty(),
            "英文词典的占位符个数和中文 key 对不上：\n{}",
            mismatched.join("\n")
        );
    }

    /// 走常量传进去的文案（`root.tr(SAVE_TEXT)` 这类）扫描扫不到，单独守一道。
    #[test]
    fn failure_text_constants_have_english_entries() {
        use crate::app::{
            QUEUE_STOPPED_TEXT, REMOTE_TEXT, RETRY_TEXT, SAVE_TEXT, STARTUP_SAVE_TEXT,
        };
        use sodam_core::signers::MEASURE_TIMEOUT_TEXT;
        for key in [
            REMOTE_TEXT,
            RETRY_TEXT,
            SAVE_TEXT,
            STARTUP_SAVE_TEXT,
            QUEUE_STOPPED_TEXT,
            MEASURE_TIMEOUT_TEXT,
        ] {
            assert_ne!(Language::English.text(key), key, "英文词典缺少这条：{key}");
        }
    }

    /// 音频设置页的标题/说明经 `root.tr(title)` 动态查表，字面量扫描器看不到。
    #[test]
    fn audio_output_labels_have_english_entries() {
        #[cfg(target_os = "linux")]
        use crate::views::settings::AUDIO_BACKEND_LABEL_KEYS;
        use crate::views::settings::AUDIO_RATE_LABEL_KEYS;

        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut keys: Vec<&'static str> = AUDIO_RATE_LABEL_KEYS.to_vec();
        #[cfg(target_os = "linux")]
        keys.extend(AUDIO_BACKEND_LABEL_KEYS);

        for key in keys {
            assert!(
                Language::english_text(key).is_some(),
                "英文词典缺少音频输出选项的翻译：{key}"
            );
        }
    }

    /// 确保音质档位的显示名都有英文翻译，避免核心层新增档位后英文界面露出中文。
    #[test]
    fn quality_tier_labels_have_english_entries() {
        use std::collections::BTreeSet;

        use sodam_core::quality::{tier_label, QualityIntent, TIERS, TIER_LABELS};

        let mut keys: Vec<&'static str> =
            vec![QualityIntent::Auto.label_key().expect("自动必须有显示名")];
        keys.extend(
            TIERS
                .iter()
                .filter_map(|tier| QualityIntent::parse(tier).label_key()),
        );

        // 遍历完整分数区间，确保 `tier_label` 没有产出 `TIER_LABELS` 之外的档名；
        // 同时把实际值域与清单对齐，新增档名时漏登记会在这里失败。
        let mut seen = BTreeSet::new();
        for rank in -10..=1000 {
            let label = tier_label(rank);
            assert!(
                TIER_LABELS.contains(&label),
                "tier_label({rank}) = {label} 未登记到 TIER_LABELS"
            );
            seen.insert(label);
        }
        let expected: BTreeSet<_> = TIER_LABELS.into_iter().collect();
        assert_eq!(seen, expected, "TIER_LABELS 与 tier_label 的值域不一致");
        keys.extend(TIER_LABELS);

        for key in keys {
            assert!(
                Language::english_text(key).is_some(),
                "英文词典缺少音质档位的翻译：{key}"
            );
        }
    }

    /// EQ 相关文案 key 清单：只给不夸大守卫用；预设标签守卫单独查 `CUSTOM_PRESET_LABEL_KEY`。
    const EQ_COPY_KEYS: &[&str] = &[
        "音效",
        "均衡器",
        "恢复平直",
        "均衡器已关闭；开启后可调节曲线",
        "自定义（未保存）",
        "自定义预设",
        "已保存 {} / 20",
        "保存为自定义预设",
        "另存为新预设",
        "还没有自定义预设；调好曲线后点「保存为自定义预设」",
        "显示全部 {} 条",
        "收起",
        "调节",
        "最大 {} dB · 最小 {} dB",
        "平直",
        "当前",
        "设为当前",
        "删除",
        "最多保存 20 个自定义预设；删掉一个再保存",
        "自定义预设编号已用尽，无法再保存",
        "已保存自定义预设：{}",
        "已另存为自定义预设：{}",
        "已删除自定义预设：{}",
        "已删除自定义预设：{}；曲线保留",
        "已删除自定义预设：{}；已恢复平直",
        "当前曲目自动前级 {}",
        "{} 段增益 {}",
        "自动前级按当前曲线峰值预留 1 dB 余量，降低削波风险",
        "曲线按 48 kHz 参考采样率示意",
        "竖条是各段增益，曲线是合成频响；拖动竖条调节",
        "当前采样率下 {} 段不生效",
        "曲线超出 ±12 dB 显示范围",
        "已开启均衡器",
        "已关闭均衡器（曲线保留）",
        "已切换到预设：{}",
        "已开启均衡器并切换到预设：{}",
        "已切换到预设：{}（未保存的修改已丢弃）",
        "已开启均衡器并切换到预设：{}（未保存的修改已丢弃）",
        "已恢复平直",
        "已恢复平直（均衡器仍关闭）",
        "当前已是平直",
    ];

    /// EQ 预设显示名来自 `sodam-core::eq` 的单一来源，必须都有英文翻译，
    /// 且模板占位符个数一致。
    #[test]
    fn eq_preset_labels_have_english_entries() {
        use std::collections::BTreeSet;

        use sodam_core::eq::{BUILTIN_PRESETS, CUSTOM_PRESET_LABEL_KEY};

        let mut ids = BTreeSet::new();
        let mut keys = BTreeSet::new();
        for preset in BUILTIN_PRESETS {
            assert!(ids.insert(preset.id), "预设 id 重复：{}", preset.id);
            assert!(
                keys.insert(preset.label_key),
                "预设文案 key 重复：{}",
                preset.label_key
            );
            let english = Language::english_text(preset.label_key)
                .unwrap_or_else(|| panic!("英文词典缺少预设文案：{}", preset.label_key));
            assert_ne!(
                english, preset.label_key,
                "英文翻译不能和中文 key 一样：{}",
                preset.label_key
            );
        }
        let key = CUSTOM_PRESET_LABEL_KEY;
        let english = Language::english_text(key).expect("英文词典缺少自定义预设模板");
        assert_ne!(english, key);
        assert_eq!(key.matches("{}").count(), english.matches("{}").count());
    }

    /// 上限文案里的数字必须和 `MAX_CUSTOM_PRESETS` 对得上：常量改了要让测试提醒同步文案。
    #[test]
    fn eq_custom_preset_limit_copy_matches_core_constant() {
        use sodam_core::eq::MAX_CUSTOM_PRESETS;

        let limit = MAX_CUSTOM_PRESETS.to_string();
        let limit_keys: Vec<&str> = EQ_COPY_KEYS
            .iter()
            .copied()
            .filter(|key| key.contains(" / ") || key.contains("最多保存"))
            .collect();
        assert_eq!(limit_keys.len(), 2, "上限文案 key 数量变了，要同步守卫");
        for key in limit_keys {
            let english = Language::english_text(key)
                .unwrap_or_else(|| panic!("词典缺少上限文案的英文条目：{key}"));
            assert!(key.contains(&limit), "中文上限文案要写 {limit}：{key}");
            assert!(
                english.contains(&limit),
                "英文上限文案要写 {limit}：{english}"
            );
        }
    }

    /// EQ 文案不夸大：只扫 EQ 相关 key，不扫全词典（现有「适合 24/96 无损」会误伤）。
    #[test]
    fn eq_copy_avoids_overclaiming() {
        use sodam_core::eq::BUILTIN_PRESETS;

        const FORBIDDEN: &[&str] = &[
            "无损",
            "原音",
            "原声",
            "Hi-Fi",
            "发烧",
            "录音室",
            "母带",
            "bit-perfect",
            "零延迟",
            "无延迟",
            "零削波",
            "绝不削波",
            "无失真",
            "高保真",
            "响度归一化",
            "音量平衡",
            "自动音量",
            "等响",
            "官方同款",
            "汽水官方",
            "云端同步",
            "恢复默认",
            "恢复出厂",
            "旁路",
            "不影响音质",
            "实测频响",
            "增益补偿",
            "lossless",
            "zero latency",
            "no latency",
            "zero clipping",
            "never clips",
            "no distortion",
            "high fidelity",
            "loudness normalization",
            "volume leveling",
            "auto volume",
            "equal loudness",
            "official",
            "cloud sync",
            "reset to default",
            "restore defaults",
            "factory reset",
            "bypass",
            "no impact on quality",
            "measured response",
            "gain compensation",
            "studio",
            "mastering",
            "audiophile",
            "original sound",
        ];

        let mut keys: Vec<&str> = EQ_COPY_KEYS.to_vec();
        keys.extend(BUILTIN_PRESETS.iter().map(|preset| preset.label_key));
        keys.push(sodam_core::eq::CUSTOM_PRESET_LABEL_KEY);
        for key in keys {
            let english = Language::english_text(key)
                .unwrap_or_else(|| panic!("英文词典缺少 EQ 文案：{key}"));
            let haystack = format!("{key} {english}").to_lowercase();
            for word in FORBIDDEN {
                assert!(
                    !haystack.contains(word.to_lowercase().as_str()),
                    "EQ 文案不能出现「{word}」：{key} -> {english}"
                );
            }
        }
    }

    /// `views/eq.rs` 与 `app_actions.rs` 里的 EQ 文案必须登记到 `EQ_COPY_KEYS`，
    /// 清单里的 key 也必须能在源码里找到调用点，防止漏检和死文案。
    #[test]
    fn eq_view_copy_is_registered_in_eq_copy_keys() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let eq_view =
            std::fs::read_to_string(manifest.join("src/views/eq.rs")).expect("读取 views/eq.rs");
        let actions = std::fs::read_to_string(manifest.join("src/app_actions.rs"))
            .expect("读取 app_actions.rs");
        let mut view_keys = literal_keys(&eq_view, ".tr(");
        view_keys.extend(literal_keys(&eq_view, ".localized("));
        assert!(
            !view_keys.is_empty(),
            "没扫到 views/eq.rs 的文案，扫描逻辑可能已失效"
        );
        for key in view_keys.iter() {
            assert!(
                EQ_COPY_KEYS.contains(key),
                "views/eq.rs 的文案未登记到 EQ_COPY_KEYS：{key}"
            );
        }
        let mut action_keys = literal_keys(&actions, ".tr(");
        action_keys.extend(literal_keys(&actions, ".localized("));
        for key in action_keys.iter() {
            if ["均衡器", "预设", "平直", "音效"]
                .iter()
                .any(|word| key.contains(word))
            {
                assert!(
                    EQ_COPY_KEYS.contains(key),
                    "app_actions.rs 的 EQ 文案未登记到 EQ_COPY_KEYS：{key}"
                );
            }
        }
        for key in EQ_COPY_KEYS {
            assert!(
                view_keys.contains(key) || action_keys.contains(key),
                "EQ_COPY_KEYS 里的 key 在源码里没有调用点：{key}"
            );
        }
    }

    /// 不符文案的模板放在核心层（状态行与档位菜单共用），也必须进词典：
    /// 调用点是 `direction.notice_key()`，守卫扫不到字面量，靠这一条兜底。
    #[test]
    fn quality_mismatch_notice_templates_have_english_entries() {
        use sodam_core::quality::TierMismatch;

        for direction in [TierMismatch::Below, TierMismatch::Above] {
            let key = direction.notice_key();
            let english = Language::english_text(key)
                .unwrap_or_else(|| panic!("英文词典缺少不符文案：{key}"));
            // `textf` 按顺序替换占位符：少写一个 `{}` 会静默吞掉一个参数，
            // 界面上就成了「所选 X，实际」这种半句话。
            assert_eq!(key.matches("{}").count(), 2, "中文模板要两个占位符：{key}");
            assert_eq!(
                english.matches("{}").count(),
                2,
                "英文模板要两个占位符：{english}"
            );
        }
    }

    /// 签名地址校验的每条错误都得是词典 key，不能是临时拼的句子：
    /// 界面直接拿 `validate_signer_url` 返回的字符串查词典，拼出来的话在英文
    /// 界面会原样露出中文。
    #[test]
    fn signer_url_error_keys_have_english_entries() {
        let samples = [
            "signer.example.com",                        // 没有 scheme
            "ftp://signer.example.com",                  // 不支持的 scheme
            "https://user:pass@signer.example.com/sign", // 带 userinfo
            "https:///sign",                             // 缺主机名
            "http://192.168.1.10:8899/sign",             // 明文远程 http（内网）
        ];
        for input in samples {
            let Err(key) = sodam_core::signers::validate_signer_url(input) else {
                panic!("{input} 应当被拒绝");
            };
            assert!(
                Language::english_text(key).is_some(),
                "英文词典缺少这条签名地址错误：{key}"
            );
        }
        // 展示占位也走同一本词典（`localized_or_raw`）。
        assert_eq!(
            Language::english_text(sodam_core::signers::INVALID_SIGNER_DISPLAY),
            Some("Invalid address")
        );
    }

    /// `localized_or_raw` 只翻词典里有的，主机名这类原样返回。
    #[test]
    fn localized_or_raw_translates_dictionary_keys_only() {
        assert_eq!(
            Language::English
                .localized_or_raw(sodam_core::signers::INVALID_SIGNER_DISPLAY.to_string()),
            "Invalid address"
        );
        assert_eq!(
            Language::English.localized_or_raw("signer.example.com".to_string()),
            "signer.example.com"
        );
        assert_eq!(
            Language::Chinese
                .localized_or_raw(sodam_core::signers::INVALID_SIGNER_DISPLAY.to_string()),
            "无效地址"
        );
    }

    /// 确保 sodam-core 中 QualitySource 的所有标签在词典中都有英文翻译，杜绝核心层与 UI 词典漂移。
    #[test]
    fn quality_source_label_keys_have_english_entries() {
        use sodam_core::quality::QualitySource;
        for source in [
            QualitySource::Unknown,
            QualitySource::User,
            QualitySource::Derived,
        ] {
            assert!(
                Language::english_text(source.label_key()).is_some(),
                "英文词典缺少 QualitySource::{} 的翻译：{}",
                source.as_str(),
                source.label_key()
            );
        }
    }

    /// 钉死贡献者墙重试文案的英文原文，防止词典被改错字。
    #[test]
    fn contributors_retry_english_text() {
        assert_eq!(
            Language::english_text("图没出来，点一下重试"),
            Some("Image didn't load. Click to retry.")
        );
    }

    /// 设置页顶部六个分类经 `root.tr(tab.label_key())` 动态查表，字面量扫描器看不到。
    #[test]
    fn settings_tab_labels_have_english_entries() {
        assert_eq!(
            Language::English.settings_tab_label(crate::app::SettingsTab::Playback),
            "Playback"
        );
        assert_eq!(Language::English.text("播放"), "Play");
        for tab in crate::app::SettingsTab::ALL {
            let key = tab.label_key();
            assert!(
                Language::english_text(key).is_some(),
                "英文词典缺少设置页分类名：{key}"
            );
        }
    }
}
