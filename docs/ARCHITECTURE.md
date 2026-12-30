# 架构

## 总览

```text
┌────────────────────────── crates/sodam（GPUI 层） ───────────────────────────┐
│ Root                                                                          │
│  ├── 导航 / 设置 / 搜索输入 / 播放队列缓存 / 封面邮箱（CoverStore 在 core）    │
│  ├── app_actions.rs    播放、队列、收藏、歌单、推荐、设置、封面动作             │
│  ├── app_search.rs     搜索、艺人页、专辑页动作                                │
│  ├── ui::sidebar       侧边栏、品牌、导航                                     │
│  ├── views::*          Discover / Scenes / Search / Artist / Album / ...      │
│  ├── ui::player_bar    播放控制、进度、音量、播放队列                          │
│  ├── ui::theme         Dark/Light、ambient color、尺寸、共享颜色               │
│  └── tray.rs           StatusNotifierItem 托盘与托盘菜单                      │
└───────────────────────────────────────────────────────────────────────────────┘
                                 │
                                 ▼
┌──────────────────── crates/sodam-core（领域层，无 GPUI） ─────────────────────┐
│ Settings       配置文件 + 环境变量补全                                        │
│ Session        只持会话输入那几个字段（Cookie、设备身份、签名、音质意图）     │
│ library        推荐 / 听歌模式 / 搜索 / 歌单 / 收藏 / 艺人 / 专辑 / 歌词       │
│ Queue          当前曲目、历史、下一首、列表循环 / 单曲循环 / 随机             │
│ PlaybackEngine rodio 线程；接收 Load / Play / Pause / Seek / Volume 命令       │
│ CoverStore     封面缩略图 / 原图状态 + 主色（纯状态机）                       │
│ contributors   设置页贡献者墙：纯状态机、盘上缓存与三段超时拉取               │
└───────────────────────────────────────────────────────────────────────────────┘
                                 │
                                 ▼
                       libresoda（汽水接口、取流、解密、签名）
                                 │
                       libmssdk（可选远程签名服务）
```

## 状态模型

`Root` 是 GPUI 侧唯一根实体。子模块不保存第二份全局状态，只读 `&Root` 或通过
`cx.listener` / entity update 派发动作。列表滚动句柄、菜单位置、搜索输入等 UI 状态
放在 `Root`；缓存数据用 `Arc` 共享，避免渲染路径深拷贝。

当前曲目的取值顺序是：

```text
pending_track（正在装载的新歌）
  → queue.current()（已生效的当前歌）
```

这样可以避免切歌时出现“界面显示 A、耳朵听到 B”的竞态。

反馈分两条通道，各管一件事：

- **状态行**（`Root::status_line` → `ui::status_line`）：普通操作反馈（切档、开关、
  收藏、加载中…）的固定出口，渲染在播放栏上方，5 秒后消失，切页清空。写入方只管
  「写什么」；去重、超时与切页清空都在这一处。唯一要留意的是顺序——会被切页清空的
  确认，要写在切页之后。
- **全局 message**（`ui::message`）：需要用户注意的事件（登录、快捷键冲突、
  拉流或读取失败）。同一来源用稳定 key 替换，最多同时 4 条。这类事件同时写状态行：
  轻提示 3 秒就走，负责「叫住你」；状态行留到 5 秒，负责「留下来说过什么」。
  轻提示的 3 秒按**产生时刻**算（#212）：Info/Success 晚到只显示剩余、过期的直接
  不显示；Error/Warning 不按时间过期，关窗期间留着。这里要分清两种消失：
  **按时间过期**（只裁 Info/Success）和**按容量驱逐**（超过 4 条时的腾位规则）——
  所以 Error/Warning 只是不因时间过期，队列满时仍可能被挤掉。
  补弹讲一次：只有**还没渲染过**、留到重开的那条才拿到完整时长；关窗前已经画过的
  保持原计时和剩余时长，不会重新计满。腾位时先挤最旧的普通提示；没有普通提示可挤
  时，新来的普通提示直接不显示（3 秒的事，不换掉一条错误），新来的 Error/Warning
  才挤掉最旧的那条。刚入队这条永远不参与这次淘汰。

## 配置与环境变量

启动时 `Settings::merged_with_env` 用 `SODA_COOKIE` 等环境变量补空字段；配置文件被外部
改动会热重载，重载时同样补环境变量（#185）。例外：用户在界面上显式登出后，本次运行里
热重载不再用 `SODA_COOKIE` 补回 Cookie（#192）。这个记号不落盘，重启后仍按环境变量启动；
它只在扫码登录成功、或外部把非空 Cookie 写进配置文件并被热重载应用时解除。
`SODAM_AUDIO_BACKEND` / `SODAM_AUDIO_RATE` 优先级高于设置页字段。启动与热重载统一经
`audio_config::apply()` 归一配置字段、做环境变量覆盖并写入开流侧全局状态；
实际生效值用 `audio_config::backend()` / `sample_rate()` 读取，环境变量不写回
配置文件。音频线程读取归一后的全局配置，界面显示与实际开流保持同一口径。

均衡器设置收在 `Settings.eq`（`enabled / preset / bands / custom_presets / next_custom_id`），
默认关闭且平直。`eq` 只接受 JSON 对象：非对象由 `sanitize_config_value` 整段丢掉并记
`config_fields_dropped=eq`，Cookie 与设备身份保留；对象内的坏字段由宽松反序列化修复，
好的自定义预设保留。`normalize_eq` 在加载（`try_load_from` 的 Loaded / NotFound、
`load_for_startup` 回退默认值、`load_from` 损坏回退、`load_settings_backup`）、每次写盘
（`persisted_snapshot` 覆盖六条写盘入口）和登录写回（`apply_login_cookie_to`）时执行，
保证 `preset` 与 `bands` 一致（内置 id 或存在的 `custom:<id>` 以预设曲线为准，`custom`
或未知值保留手改曲线）；归一化改动不计入 `needs_write_back`，避免热重载写盘循环。
热重载走 `try_load_from`，外部改 `eq` 同样归一后生效；启动加载（含备份恢复与默认值
回退）也先归一，内存与后续写盘口径一致。启动时 `Root::build` 在 `make_engine` 后、首次
`engine.load` 前调用 `engine.set_eq(&settings.eq)`；热重载在 `apply_external_settings`
入口先 `normalize_eq`，`old.eq != incoming.eq` 时再 `engine.set_eq(&incoming.eq)`。

## 线程与异步

libresoda 的 HTTP 和下载是阻塞的；GPUI 渲染不能阻塞。规则如下：

1. 网络请求、文件下载、解密、封面缩放放到 `cx.background_spawn` 或专用线程。
2. 完成后用 `cx.spawn` + entity update 回到 GPUI 实体上下文，然后 `cx.notify()`。
3. 带分页 / 可取消语义的请求使用 `request_seq` 丢弃过期结果。
4. 封面状态收在 `sodam-core` 的 `CoverStore`：缩略图和原图各一格，有界并发、
   一条 URL 一条记录；渲染路径只查内存快照。
5. 音频线程独立于 GPUI，通过 channel 接收命令，通过 snapshot 共享状态；EQ 参数走
   `Arc<EqControl>` 原子块直写（不进命令队列、不进 snapshot），回读走单独的 `EqSnapshot` 原子。

## 播放链路

```text
TrackItem + cache path
  → CachedTrack（本地路径、音质、缓存租约）
  → PlaybackEngine::load(track, cached) → 装载序号
  → rodio Decoder → EqSource（10 段 peaking + 自动前级 + 联动限幅 + 软削波）→ Player/Mixer
  → Linux: PipeWire F32LE stream（默认）或 cpal 默认输出（fallback）
  → macOS/Windows: cpal 默认输出
  → snapshot: track_id / title / playing / position / duration / quality / error
```

播放结束时音频线程标记 `finished` 并递增 `finished_seq`；GPUI 心跳据此自动续播：普通模式
先按不可播集合选下一个可播候选（`Queue::advance_playable`），单曲循环仍走「播完重播」语义
（自动路径，不算用户主动播放）。播放或装载中、有未处理的完成事件、有新 `error_seq` 时，
心跳走 200ms 热档；暂停且没有这些事件时走 1s 空闲档。空闲档仍取一份 snapshot 喂播放上报，
并跑设置保存尾巴（写错误与音量 / EQ 拖动停手后的落盘兜底）、推荐补货（条件解除时撤下整圈无候选提示）、
每 5s 预取巡检、按到期规则跑缓存维护，不推进进度条重绘。用户播放、暂停或开始装载时会叫醒等待，
按新状态重选档位，不必等满 1s。音量 / EQ 拖动未收尾时也暂留热档，保证停手 600ms 后的落盘兜底
不因空闲档拖到约 1.6s。签名不足或设备不匹配时，libresoda 可能只返回试听；错误会进入状态行或
播放页重试区。

音频装载成功/失败都回执 `load_seq`，心跳据此退出 loading，不再只比较 track id。

换登录身份时，音频线程处理 `Stop { forget: true }` 才递增 `forget_seq`；播放上报器等这个
序号到位再恢复收曲，排队旧装载写回的旧曲目不会被记到新账号。

输出设备错误：播放中设备失效（拔耳机、切虚拟声卡）会记下当时的进度与暂停态，
按有界退避（150ms 起逐次翻倍，最多 5 次）用当前默认设备重建输出、从原位置续播；
接上后稳定播放不够 10 秒又失效的算同一轮故障、继续消耗重试预算，避免一开就死的设备
无限重连；重试用尽或接不回去才释放输出并报告错误（曲目恰好在这一拍播完的按正常播完上报，
不会变成报错停机）；非暂停状态下 15 秒无进度同样释放失效输出
并报告错误。用户再次点播放时重新装载缓存、打开设备，不会因为启动/休眠后的一次
设备失败而永远不可播放。

系统默认输出设备被切换时（音响 → USB 耳机），播放线程每 2 秒探测一次默认设备 ID，
变化后换新输出并从原位置续播 —— Windows(WASAPI) / macOS(CoreAudio) 的流在创建时就
绑死设备，不重建就得重启应用才生效。Linux 优先打开原生 PipeWire 流（`f32le` / 双声道，
默认 48 kHz），由 PipeWire 自己接到默认 sink；macOS / Windows 使用系统默认输出设备。
设置页「音频输出」提供 44.1/48/96/192 kHz 选择，Linux 额外提供自动 / PipeWire / ALSA 输出方式；
环境变量 `SODAM_AUDIO_BACKEND` / `SODAM_AUDIO_RATE` 在合法明确时优先级更高。非 Linux 平台通过
`DeviceSinkBuilder::with_sample_rate()` 把采样率传给 cpal，设备不支持时由 rodio 回退并记录
`output_rate_fallback`。PipeWire 流显式协商 20ms buffer，位置快照按 PipeWire 报告的设备延迟
扣除预填充，避免歌词抢在声音前面。设置变化会发 `ReconfigureAudio` 给音频线程：先打开新输出，
再从原播放位置接回后停旧流；不随曲目切换，避免重建流导致爆音或无声窗口。
解码、seek、音量与暂停仍由 rodio `Mixer` / `Player` 负责。EQ 级 `EqSource` 包在 Decoder 之后：
`Command::Load` 与 `rebuild_player_at` 统一走 `wrap_decoder`；`Load` 先 `Player::new()`、`append`
再 `mixer.add(source)`，让 mixer 首次拿到的 span 就是 decoder 的声道与采样率（不再按队列默认格式
转换）。参数通过 `Arc<EqControl>` 原子块直写（10 段 6 bit 增益 + `enabled`），不走命令通道、
不进 `PlaybackSnapshot`；回读 `EqSnapshot { applied_preamp_db, decoder_sample_rate }` 单独发布，
generation 与采样率打包在回读原子、自动前级单独一个原子，发布/清零走 compare_exchange（回读只用于显示，不在音频回调自旋等锁）；停止或播完后 decoder 采样率清零。自动前级按
decoder 采样率在 512 点对数网格上取最大合成增益 M、衰减 `-(M + 1 dB)`；`f0 >= 0.45·fs` 的频段
逐段旁路；限幅 ceiling −1 dBFS（瞬时 attack、15 ms hold、100 ms release），软削波 D5 在干湿混合
之后、削波量随 wet 缩放（限幅输出 ≤ −1 dBFS，软削波主要保护交叉淡化时的干声混合）；10 ms 干湿交叉淡化、
30 ms 增益 ramp、前级下降 1.5 ms / 上升 30 ms；没有 look-ahead。换 EQ 只改原子块，
不重建 Player、不重开输出；同一套 DSP 跨 PipeWire / cpal 与 macOS / Windows 后端，按 decoder
采样率计算，snapshot 不含 EQ。`EqControl` 跨 `reconfigure_audio`、设备重连与
`stop_and_forget` 保留；`try_seek` 清空 EQ 状态并转发 seek。
性能基准：`cargo run --release -p sodam-core --example eq_bench`（输出单核占比；目标 48k ≤ 0.5%、192k ≤ 2%，未作为 CI 门禁）。
PipeWire stream 不请求 `RT_PROCESS`：回调中的 `MixerSource::next()` 会触发
rodio 同步解码/读包，不是 RT-safe 工作。PipeWire 不可用（没有 socket、连接失败、
协商格式失败或 5 秒就绪超时）时自动回退到 cpal ALSA `default`，因此没有 PipeWire 的机器仍可播放。
PipeWire **初始化失败**后，本次进程内后续开流默认直接走 ALSA，避免反复等待不可用的 PipeWire；
运行期 `Error` / `Unconnected` 只触发现有重连流程，重连时仍会尝试原生后端，若再次初始化失败则回退 ALSA。
`SODAM_AUDIO_BACKEND=pipewire` 可显式重试原生后端，`SODAM_AUDIO_BACKEND=alsa` 强制 ALSA。
旧 ALSA 路径通常表现为单一 `default` 设备，PipeWire/WirePlumber 也会迁移现有流，
所以常见情况下设备轮询不会触发；但代码仍每 2 秒探测 cpal 默认设备 ID，若该 ID 变化
仍会按既有逻辑重建输出。

歌词 ticker 在没有窗口时睡 1s；判断 `cx.windows()` 仍需借一次 app 上下文，所以地板是每秒一次，
这次借用也计入 loop probe 的 app 次数。有窗口但不在歌词页时仍走 120ms 空闲档；只有确实要
`notify` 时才进第二次实体更新。

登录弹层的二维码倒计时既不归主心跳、也不归歌词 ticker，是第三条独立的重绘链：剩余时间在渲染时
按钟表现算，`Root::schedule_login_tick` 只在「等待扫码且弹层可见」时挂一拍，触发后放下标记、
下一次渲染再挂上，关掉弹层或离开等待态就自然停。帧日志（`SODAM_FRAME_LOG=1`）里是
`loop=login_tick` 那一行，`timer_wakes_per_s` 应当约等于 1.00（#353）。扫码轮询仍是 6 秒一次，
两者互不替代。

## 设置落盘与磁盘缓存

- `SettingsWriter` 是唯一的设置写者：界面上改完设置只把整份快照排进这条后台队列，
  300ms 内没有新改动才落盘，所以连着拖音量、连点几个开关都只写一次盘。启动期欠下的
  回存（隔离坏文件 / 迁移回存 / 刷备份）和登出摘 Cookie 也排在同一条队列里，
  退出时只等一次 `flush()`（#259）。
- 拖动滑条（音量 / 进度 / EQ 竖条）共用 `DragSession` 生命周期：拖动中不落盘，
  松手 / 失焦 / 隐藏 / 退出都会收尾。音量与 EQ 在停手 600ms 由心跳补一次落盘，收尾时
  再补一次；EQ 离开设置页也会收尾，且没有预览，打断也保留当前值并保存。进度拖动只改
  `progress_preview`，松手提交一次 seek，失焦 / 隐藏只丢预览、不 seek。EQ 按下时捕获
  画布位置，滚动中仍按捕获值换算；窗口 resize 时的偏差按已知边界接受（不新增 resize
  hook）。
- 扫码登录成功那一次例外：界面线程当场写盘，否则「登录成功后三秒内退出」会丢 Cookie。
- 排队落盘的快照 Cookie 一律沿用盘上那份（`Settings::save_queued_to`）：登录、登出之外
  的保存带不回旧身份，慢一拍落盘也不会把刚登进去的新 Cookie 换掉。
- 环境变量补进来的 Cookie 与签名密码**只在内存生效**（#358）：六个存文件入口都先取
  `Settings::persisted_snapshot`，归一化时把这两样剥掉，`config.json` 和它的备份里永远
  没有它们。扫码登录真拿到的 Cookie 才落盘——写回前先摘掉「来自环境变量」那个标记。
  真正写主文件的 `Settings::save_to_locked` 是私有的，新加的主文件写入绕不过这一步。
- 普通设置写失败在下一拍（心跳热档 200ms / 空闲档 1s）进状态行；启动期回存失败由托盘的
  100ms 拍报告，退出等待期间不消费这条提示。所有配置写入用同一进程内锁和同目录原子替换。
- `cache` 默认限制音频为 10 GiB，设置页可调整；维护在后台线程跑，不在渲染线程扫盘。
  常规轮次里，一轮维护对音频树、封面树各只扫一遍，配额淘汰、暂存清扫、统计都吃同一份盘点结果；
  未超上限的树连分组排序都不做。进程首轮维护还会另列一次音频根顶层旧残留；进设置页则有
  一次独立的一次性统计扫描（`audio::cache_stats`）。心跳每 60 秒只问一次「到期没」：上次维护
  的完成时刻与当时的占用落盘在缓存根的 `maintenance.tsv`（进程重启不清零），常规 6 小时一轮；
  已用摸到九成时 30 分钟查一次；上一轮有子树读不全时也按 30 分钟重查（那次的字节只是下界）；
  已知超限时 10 分钟重试（播放中的文件会被租约挡住，重试不能按分钟来）。
  该不该跑、被挡下的请求要不要回头补，判断都收在 `cache_check::CacheCheck::ask`：界面把
  当前时刻、触发来源、挡路原因、上次结论、上限和账本增量喂进去，拿回 `Run` / `Skip` /
  `Defer` 照做。挡路有「上一轮在跑、正在清缓存、正在批量升级」三种；只有强制请求或已经
  欠着的强制请求被挡下时才记 `Defer`，到期与账本触发被挡下时只跳过。欠账只在内存里，
  挡路结束后下一次到期检查最迟约 60 秒补跑；若维护途中改了上限，维护完成会立即再问一次。
  心跳每拍先用 `cache_check::ledger_pressure` 读一眼账本，越线就不等那 60 秒；真正入队前
  `ask` 还会按同样输入再确认一次。
  两次看盘之间的写入另有一本进程内的增量账（`cache::AUDIO_DELTA`，一个原子计数，不加锁）：
  每次下载尝试在动手之前先量一遍暂存族多大（含马上会被清掉的残留交付目标），失败/中止时
  只记这次长出来（或缩掉）的差额；落进正式缓存时改记「加新减旧」（新音频与边车减掉被换掉
  的旧文件）。服务端判定早已下完、本次传输量为 0 时，按盘上完整文件大小记，不按传输量记。
  续传、重试只补本次差额，不重复加整族；但下载与看盘并发时账可能偏大，进程
  重启后减掉旧文件也可能偏小，两者都只影响提前多少，下一轮扫描会纠正。账本只认「音频
  从低于九成推到九成以上」，不替代到期规则，也不处理封面超限或读不全。扫描一开始账本就
  整本作废，新数字以这一轮扫描为准，所以手动删目录、换缓存位置下一轮自然纠正。上次已经
  在九成以上时不再按账本反复触发，仍由到期规则兜住（≥90% 未超限 30 分钟，已超限 10 分钟）。
  维护日志 `cache_maintenance` 记 `duration_ms` / `scanned_files` / `removed_files` /
  `audio_bytes` / `skipped_reason`（`none` / `below_limit` / `blocked` / `over_limit` /
  `audio_incomplete` / `covers_incomplete`）、`audio_gap` / `cover_gap`（每棵树首处缺口：
  `none` / `dir` / `entries` / `metadata`）、`audio_incomplete`（0/1，为 1 时 `audio_bytes`
  只是下界）与 `over_limit`。`audio_bytes` 是这一轮扫描后、成功删除扣减后的音频树总量，
  不重新扫盘；扫描完整且没有并发写入时能和磁盘占用对账，下载恰好跨过扫描/删除时可能有偏差。
  耗时与扫描数不含首轮旧残留巡检。
  两棵树的用量统一用 `cache::CacheUsage` 表示：字节、文件数、歌曲数，加一个「这轮读全了没有」；
  维护报告与进设置页的一次性统计都产出它。读不全时这几个数只是下界，设置页写成「至少 X」；
  两棵树都读到了数、只是盘点没全时再跟一句「有缓存文件暂时读不到，数字可能偏小；稍后会
  自动重试」，不写具体原因。整棵树一个文件都没读到时那一段写「读不到」而不是 0 B；两棵树
  都读不到才整行说读不到，一棵读不到、另一棵是空时仍写可读树的 0，并标明另一棵读不到。
  当前音频真超限且音频读不全时，上限行提示「上限可能暂时没生效」；否则当前和上次都超限
  才提示上次没删到，维护中或欠账时隐藏旧结论。手动清空返回 `cache::ClearReport`，提示里
  说清这一轮有没有读全。手动清空只认缓存根的直接子目录（`cache::clear_subdir`，
  `audio::clear_cache` 传的就是 `<缓存根>/audio` 与 `<缓存根>/covers`）：目标在缓存根之外、
  就是缓存根本身、或名字里带 `..`／再往下一层时一个文件都不删；目标本身不是真目录
  （被换成了指向别处的符号链接或 Windows junction）也不删——那种情况下 `read_dir` 会
  跟过去，删的就是别人的树。判定分两步：先把两边 `canonicalize` 到底核一遍前缀，
  解析不出来也算拒绝，再确认那确实是个目录。被拒的目录数记在 `ClearReport::refused` 里，状态行
  照实说「有个别缓存目录清不掉」，不报成「已清干净」；日志分四条：路径不在根下、或
  解析后落在根外 `cache_clear_refused_outside_root`，解析本身失败
  `cache_clear_resolution_failed`，不是真目录 `cache_clear_refused_not_directory`，
  元数据读不出 `cache_clear_metadata_failed`。
  递归删除那层（`cache::clear_in`）不对外。这道闸挡的是「调用方传错路径」和「目标不是
  真目录」，挡不住「缓存根本身指错」：`SODAM_CACHE_DIR` 指到家目录时，清的仍是
  `<家目录>/audio` 这一层。根下的贡献者图 `contributors.svg` 不走这道闸，它由
  `contributors::remove_contributors_svg` 按缓存根拼固定文件名。
  听歌模式「常用模式」快照落在 `<缓存根>/scenes/<登录身份指纹>.json`（`scene_cache`）：文件名
  是登录 Cookie 的两路 FNV-1a 摘要（原值不落盘、不进日志，摘要也不能拿来登录），所以冷启动
  不用等 `/luna/pc/me` 就能算出来；单文件整份覆盖，mtime 就是拿到时刻。启动 / 登录成功后
  在后台读一次进内存，进页首帧直接显示整份列表（读盘没回来时进页先不出网，读完再判）；
  6 小时 TTL 只决定要不要再出网，过期照显示旧清单、后台换新，换新失败保留列表只提示（#394）。它不参与音频/封面两棵树的配额淘汰；
  登出只删离开身份的那份文件（同一个缓存根下别的账号的快照不动），设置页「清空缓存」清空整个 `scenes/`。
  规模基准一条命令：`cargo run --release -p sodam-core --example cache_bench`，造
  1000 / 5000 / 20000 个文件各跑一轮，输出耗时、扫描文件数、删除数、歌曲数、封面数；入口
  `cache::maintain_in` 使用指定临时目录，不碰全局缓存根、不清账本、不写维护日志/mark，也不
  含旧残留巡检。测试文件是 8 字节，封面保持新鲜，因此封面数只用于核对扫描口径。
  实际缓存命中更新音频 mtime，巡检的 `is_cached` 不刷新最近使用时间。
- `CacheLease` 随当前装载项持有，换曲、停止或输出失效时释放；淘汰与手动清理都跳过被租用的
  音频及其 sidecar。同一正式缓存目标的写入串行化；普通下载与升级可并行，正式替换时共用
  目标锁。
- `.quality` sidecar 按制表符分十段：档位、字节数、是否试听、实际档位分数、已探测目标档位、
  探测时间、补整曲尝试时间、未知档探测目标、未知档探测时间、账号/VIP 范围指纹。后七段是逐步
  加上去的，缺段的旧记录按「未知」读，不影响命中判定；第 4 段也可能是空串——档位未知的旧缓存
  记下「已探测过目标档位」之后就是这个样子。第 5、6 段记录「用当时账号向服务端要过哪个档位、
  没拿到更高流」，30 天后过期重探；记录按当时账号算，换号或会员权益变化不会立刻作废，最多等到
  过期再试。第 7 段只给试听片段用，记上次为补整曲重新取流的时间，退避期内不再自动重下。
  第 8–10 段只记录「完整流探测过但档位未知」：不写实际档位，也不写确认性 miss；同账号/VIP 范围、
  同目标退避 30 天，换号、权益变化、目标变化、过期、时钟回拨或范围缺失会解除这层限制，是否真的
  重试仍要过其余升级判定。试听、未知档探测与确认结论不能互相冒充。档位未知时界面就说未知，
  只有旧「无损」标签允许按无损下限抑制一次注定没有收益的重下。
- 清理不跟随符号链接，覆盖封面原图子目录；上限是软上限：受保护文件允许暂时超额，
  释放后由下一轮维护淘汰。音频下载暂存（`staging/` 子目录，libresoda 可续传的
  `.part` / `.part.meta` / `.dec.tmp` 等，名单见 `cache::STAGED_SUFFIXES`）有两道收尾：
  每轮维护按 7 天保留期**整族**清扫过期残留：族里任一成员还年轻就整族保留，不在边界上
  拆开续传对；`.part.lock` 永不删——它的 mtime 停在首次下载，删掉正被内核锁挂着的锁会
  让后到的下载者另立新锁、破坏跨进程互斥。staging 这一层没整个看见时整轮跳过——
  看不到的可能是族里最新的一员，见过的那几条会显得「整族都过期」；缺口不在这层、
  也不在它的上层路径上（这层确实列全了）时，照常清。启动后的首轮维护另清一次音频根**顶层**的旧格式
  （#241 之前）非锁残留——只列这一层、不递归，`staging/` 里的交给上面那条 7 天清扫；认族只
  看文件名后缀（`is_staged_part`），所以这一层里哪怕是不相干的 `notes.txt.part` 也算
  残留、到龄一起清。24 小时门槛 + 租约 + 进程级一次性门（`legacy_residue_swept` 记删除数；
  目录没读全这轮不算数、下轮重试，连续 5 轮不完整就放弃，
  `legacy_residue_sweep_incomplete` / `legacy_residue_sweep_gave_up` 两条 Warn 留痕）。
  配额超额时续传族同样按整族保护，不会被淘汰拆开。
- 音频与封面共用同一份递归扫描（`cache::scan_files`）和同一个按组 LRU 淘汰器，但分组键、
  最近使用时间来源、删除保护和读不全处理都不同。扫描区分「目录不存在」和「子树读不到」：
  前者按空目录正常处理，后者把扫描标成不完整，可读部分照旧收进来，并记下缺口落在哪一层
  （`ScanGap`：`dir` / `entries` / `metadata`）与路径；维护报告和日志带每棵树首处缺口层级，
  扫描内部则用完整路径列表判断 `staging/` 是否整个看见。不完整扫描下，封面只在「可读部分
  自己已超限」时淘汰，否则本轮不删；两种情况都写一条 Warn 日志 `cover_trim_incomplete`
  （`readable_bytes` / `readable_files` / `action`），同一个动作只写一次，扫描恢复完整后复位。
  音频仍只看可读部分淘汰：一刀切不删会让长期读不全的用户永远清不动，用户设的音频上限
  会永久失效；封面是「别无限涨」的软约束，可读部分没超限时先不猜。读不全时设置页会按
  可读情况显示「至少」或「读不到」；只有音频可读下界已超上限才提示「上限可能暂时没生效」，
  日志不再是唯一线索。
- 封面淘汰的排序键是 `max(mtime, 最近显示时间)`：渲染时 `load_at` 在每次布局/绘制命中时
  同时更新内存缓存 LRU 的 `Instant` 和磁盘淘汰用的墙钟显示时间；后台维护前在渲染线程采样
  一次（`CoverImageCache::last_shown_times`）传给淘汰器。墙钟时间与 `Instant` 分开记录，
  系统挂起恢复后不会把旧记录“推新”。快照只覆盖仍在内存缓存里的封面，其余退回 mtime；
  启动时若到期，会在首帧前发起维护并采样空快照，因此这一轮仍按 mtime 淘汰；后台删除本身
  可能跨首帧完成。mtime 在磁盘缓存命中时也会更新，所以两者取较晚者，避免常看的封面因旧
  mtime 先被删。
- 封面（缩略图与原图）落盘走 `cache::write_cache_file_atomic`：先写同目录的 `.part` 临时
  文件，整份写好再一次性换到正式文件（`rename` 在三个平台上都是覆盖式的）。换不动时只删
  自己的临时文件，旧封面一动不动；所以正式路径上要么是旧封面，要么是整份新封面。
- 设置页底部的贡献者墙（`sodam_core::contributors`，拉取 `contrib.rocks` 组合 SVG）独立于
  音频与封面树，不进两棵树的用量统计与 LRU 淘汰，生命周期由纯状态机 `ContributorsState`
  管理（#339）：
  - **缓存位置与读写**：落在缓存根目录单文件 `contributors.svg`（`cache::root_dir()` 下，
    与 `audio/`、`covers/` 同级，同名覆盖；设置 `SODAM_CACHE_DIR` 时跟着迁移）。写盘先确保
    缓存根目录存在，再走 `cache::write_cache_file_atomic`；写失败只记 Warn 日志
    `contributors_cache_write_failed`，内存里的图照常显示。读盘与拉取共用同一门槛：非空、
    不超过 4 MiB（恰好 4 MiB 放行），且以 `<svg` 或 `<?xml` 开头、以 `</svg>` 结尾（截断
    文档当没图）；声明的画布还要在 4096 以内（`decode::svg_within_limit`），超限的图读盘
    拒收时顺手删掉，免得每次进设置页都读满再拒一次。读盘拒收记 Warn
    `contributors_disk_rejected`（`empty` / `oversize` / `read_error` / `no_mtime` /
    `not_svg` / `svg_too_large` / `svg_unreadable` / `svg_unsupported`）。
  - **过期时间（TTL）与清理**：TTL 为 86400 秒（24 小时，`CONTRIBUTORS_TTL`），年龄取文件
    `mtime` 且读盘不刷新它，新鲜度复用 `cache::aged_out`（时钟回拨按未过期算）。启动时不
    预取；手头没图进入设置页先读盘，未满 86400 秒直接显示不出网，满 86400 秒先挂旧图再出网
    刷新，没命中直接出网。「清空缓存」（`audio::clear_cache`）会一并删掉 `contributors.svg`
    并顺手清扫缓存根下残留的 `contributors.svg.*.part`；只有图本体确实删掉才计入删除数
    +1，删失败不改 `incomplete` 标志，也不重置当前进程内存里的图（重启后再联网进设置页，
    或内存里的图满 86400 秒过期后重拉成功，才会重新落盘）。登出或换号不清。
  - **三段超时与退避**：拉取（`fetch_contributors_svg`）设三段超时——DNS 解析 3 秒
    （`DNS_TIMEOUT`，`ureq 2.12` 整体超时盖不住慢解析，由自定义 `DeadlineResolver` 丢进
    辅助线程再用 `recv_timeout(3s)` 兜底）、TCP 建连 3 秒（`CONNECT_TIMEOUT`）、整体请求
    10 秒（`TOTAL_TIMEOUT`，不单设 `timeout_read`，读响应体跟随整体截止时间）；拉取失败按
    原因记 Warn（`contributors_fetch_failed` / `contributors_read_failed` /
    `contributors_read_over_cap` / `contributors_body_rejected` /
    `contributors_svg_too_large`）。自动刷新只在设置页渲染时
    问 `should_fetch(now, false)`，判定优先级为「在飞不叠加 → 用户点重试 → 一轮三次用完停
    手 → 退避截止时刻 → 无图或满 86400 秒」。一轮最多自动试 3 次（`MAX_ATTEMPTS`），第 1、
    2 次失败后分别等 10 秒、30 秒（`RETRY_DELAYS`），到点后的下一次设置页重绘才继续（不另
    起定时器，离开设置页即暂停）。用完 3 次后分两路：没图（冷失败）停手，只等用户点重试或
    重启；有旧图（热失败）保留旧图不弹错，次数归零并等 86400 秒后再开新一轮。
  - **界面三态**：有图（含热失败）只显示图、不写错误字；没图且本轮没失败过显示 64px 灰底
    空白、不写「正在加载」、不可点；没图且本轮失败过（`shows_retry()`）显示整块可点的
    「图没出来，点一下重试」，非在飞时点击走 `force = true` 立即归零次数并重绘收起文案，
    新一轮第一次失败后再出现（第 2、3 次自动重试在飞期间点击会被 `loading` 拦下，不归零）。
- 预取巡检约每 5 秒补一次。全局故障（登录过期 / 签名服务不可用 / 磁盘写满 / 缺 Cookie）
  期间整条管线挂起，恢复信号按故障类分：重新登录成功、用户主动播放、或 60 秒兜底冷却。
  冷却从挂起时刻算，`expire_cooldown` 只在**未落闸**的预取巡检拍上调用；落闸期间这条巡检
  不排新预取，实际恢复顺延到用户主动播放后的下一拍。装载成功、切档、下一首播放等显式触发点
  仍各自调用 `spawn_prefetch`，但同样受管线闸门约束。挂起只在日志留痕，不打扰用户
  （见 `sodam_core::prefetch`）。
- 预取的逐曲失败只做 60 秒冷却；按曲目结论进不可播集合，全局故障挂管线闸门，
  两者都不进冷却表，因此不会出现「永不过期」的逐曲黑名单。账号 / 会员状态变化时，
  冷却表与不可播集合一并作废。

## 导航与详情页

`Nav` 包含固定入口和详情页：`Discover`、`Listening Modes`、`Search`、`Liked Music`、
`My Playlists`、`Artist`、`Album`、`Settings`、`Now Playing`。

- 详情页使用 `nav_history` 做返回。
- 歌手页 / 专辑页由 `app_search.rs` 拉取并缓存在 `open_artist` / `open_album`。
- 曲目里的封面和歌手可以打开专辑 / 音乐人页；点击事件会 stop propagation，
  避免触发行点击播放。歌名和其他非交互区域落回整行，播放歌曲。

## 队列与历史

`Queue` 保存曲目列表和当前索引；播放后的曲目进入 `played_history`。
队列展示分为已播放、正在播放、接下来三段。

播放模式有三种，对齐官方客户端的 `QueuePlayOrder`，点击按
「列表循环 → 单曲循环 → 随机播放」轮换，存在 `Settings.play_mode`：

- **列表循环**：播到末尾回到第一首。
- **单曲循环**：停止在同一首，由播放器决定是否重播。
- **随机播放**：不洗牌队列本身（抽屉里仍是真实曲目顺序），而是预生成一整轮
  待播下标 `shuffle_round`，`advance` 依次取用；一轮播完立即重建并清空
  `history`。`history` 记录走过的下标，「上一首」沿它回退到真正播过的那首，
  `redo` 让「上一首 → 下一首」原路返回。

`shuffle_round` 与 `history` 存的都是下标，所以队列变更必须同步：
`remove` 左移、`insert_next` 右移并把新项插到轮次首位、`jump` 把目标从轮次
剔除（否则会重播）。`Queue::upcoming()` 给出当前项之后的顺序；抽屉在此基础上为列表循环补上
回绕前缀（跳过已出现在「已播放」里的曲目），与真实播放顺序一致。

不可播集合（`failure::UnplayableTracks`）记录当前账号在本会话内确认放不出来的曲目：
只由按曲目类失败写入，全局故障不写，账号 id / 会员状态变化整份作废，仅存内存。
`next_playable` / `advance_playable` 据此跳过命中项并同步随机轮次；整圈无候选时
落闸并把「这一轮没有能播的歌了」留在常驻错误位，条件解除后自动撤下。
用户显式点播命中集合的曲目（列表行、队列项、播放键）时不换歌、不发装载请求，
直接用集合记住的成因给出按曲目类文案；拦截发生在改队列之前，播放状态与当前曲目
都不动，单曲循环下同样不会触发自动前进。条目仍可点击；已落盘的**整曲**缓存先于
结论（试听片段不算）。
启动时「自动装载第一首但不播放」的那条路（`pause_pending`）用同一个判据换歌
（`PlaybackFailure::is_per_track`）：关于某一首的失败先记进集合再让队列推进，
换到了继续只装载、不替用户按下播放，换不到就说整圈没有能播的歌并落闸；
全局故障与网络抖动都不换歌，照旧提示，并同样挂起预取管线——这条路还没播过声音，
所以全局故障只给提示，不落闸。

点播与自动续播的失败后果由 `play_failure::decide_play_failure` 纯决策产出：记账、提示
槽位与渠道、前进方式、落闸方式。调用方只执行结果，身份校验与预取挂起仍留在决策之前。
预装路径暂不接入：它只试一次、不累计连败，也没有点播的原地重试与连败封顶；13 行验收由
12 行纯决策表和 1 行身份门测试组成，预装代码仍保持原样，等第二刀再决定是否对齐。

推荐 / 听歌模式 / 电台这类无限流不显示模式按钮，并强制列表循环——那边的歌
由服务端持续追加，单曲循环会让流停住。

## 主题、ambient color 与 i18n

- 主题支持 `Dark`、`Light` 和首次启动跟随系统。
- 封面主色提取后写入 `CoverStore`，由 `Root::render` 每帧交给
  `theme::AmbientTransition` 沿最短色相路径过渡，影响背景、表面、边框、强调色；
  关闭跟随或没有可用封面色时回退到 SodaM 标志的青绿色主色相。
- 左上角与设置页的四色 logo 基于当前封面主色生成：主色、互补色、两个相近色。
- 界面文案使用 `ui/i18n.rs`；中文原文是稳定 key，英文由词典映射。

## 打包与运行时

- Linux ARM64 使用 `packaging/arch/PKGBUILD` 生成 pacman 包；
  x86_64 / aarch64 另用 `packaging/deb/make-deb.sh` 从同一份 release 二进制打 `.deb`。
- Linux x86_64 的发布包按 x86-64 baseline 构建：x86_64 的 runner 钉在 `ubuntu-24.04`
  （26.04 的镜像默认用 amd64v3 变体的 GCC，C 依赖会带上 AVX2/BMI2，没有这些指令的老 CPU
  一发起 HTTPS 就 SIGILL，见 #306）。构建时另给 C 代码钉 `-march=x86-64`，构建完再用
  `scripts/check-x86-64-baseline.sh` 扫一遍产物兜底。
- 安装内容：`/usr/bin/sodam`、desktop entry、hicolor icon。
- GUI 通过 `scripts/run.sh` 启动时带 `MemoryMax=2G` 护栏。
- 托盘和窗口关闭逻辑使用显式退出模式：窗口关闭**默认**不结束进程，关窗行为由
  `CloseAction`（退出 / 收进托盘 / 每次询问）决定，默认有托盘就收进托盘。
  没有托盘宿主时（GNOME 默认如此）不收起，直接退出；用户显式选了「每次询问」
  才会弹窗（弹窗里不给「隐藏」）。避免留下看不见也退不掉的进程（#324）。
- 应用内退出（托盘 / ⌘Q / 关窗退出 / 设置页「退出应用」）先过 `sodam-core` 的退出闸门：状态行提示「正在保存…」，
  等设置写队列 `flush()` 刷干净（排队中的改动、启动回存、登出摘 Cookie 都在里头）
  再 `cx.quit()`；最长等 3 秒，到点强制退出并写日志。再次点击退出立即退出；
  这两条强制路径不再等写线程 `join`，避免慢盘把进程挂住。GPUI 的 `on_app_quit`
  只留 200ms 兜底，只覆盖 GPUI 能执行退出回调的路径；SIGKILL / 任务管理器强杀
  不执行任何回调，这类路径只能等下次启动重做。
