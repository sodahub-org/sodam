# SodaM 配置指南

常用选项都可以在客户端的「设置」中调整。手动编辑配置文件前，先退出客户端并备份 `config.json`。文件中可能包含登录凭据，请勿上传配置文件、Cookie、Token、签名头或设备指纹。

## 设置入口

| 想调整的内容 | 位置 |
| --- | --- |
| 主题、跟随封面取色、语言 | 常规 → 外观与语言 |
| 关闭窗口的行为、搜索历史 | 常规 → 窗口与搜索 |
| 音质偏好、采样率、Linux 输出方式 | 播放 → 音质与输出 |
| [均衡器与自定义预设](EQUALIZER.md) | 播放 → 音效 → 调节 |
| 缓存上限、清空缓存、升级已缓存歌曲 | 存储 |
| 播放、切歌、音量按键 | 快捷键 |
| 诊断日志、签名服务、配置文件 | 高级 |

主题和语言默认跟随系统。关闭「跟随封面取色」后，界面使用默认青绿色。常用听歌模式按本机点击次数排序，配置字段 `mode_clicks` 保存模式标识和次数。自动轮播与自动续播不计数。

桌面有系统托盘时，关闭窗口默认保留后台播放。没有托盘时默认退出。需要完全退出时，可在设置页右上角的「更多」菜单中选择「退出应用」。

## 配置文件与日志

| 平台 | 默认配置文件 | 默认日志目录 | 默认缓存目录 |
| --- | --- | --- | --- |
| Windows | `%APPDATA%\sodam\config.json` | `%LOCALAPPDATA%\sodam\logs` | `%LOCALAPPDATA%\sodam` |
| macOS | `~/Library/Application Support/sodam/config.json` | `~/Library/Application Support/sodam/logs` | `~/Library/Caches/sodam` |
| Linux | `~/.config/sodam/config.json` | `~/.local/state/sodam/logs` | `~/.cache/sodam` |

Linux 上的配置、日志和缓存分别遵循 `XDG_CONFIG_HOME`、`XDG_STATE_HOME` 和 `XDG_CACHE_HOME`。例如，将 `XDG_CACHE_HOME` 设为绝对路径后，缓存位于 `$XDG_CACHE_HOME/sodam`。`SODAM_CACHE_DIR` 可直接指定 SodaM 的缓存目录。

日志默认在本机按 `INFO` 级别记录。排查问题时可在「高级 → 诊断日志」开启「详细日志」，重现问题后关闭。该设置会跨重启保留，清空音乐缓存不会删除日志。反馈时请注明系统版本、客户端版本和问题发生的时间，先检查并遮盖敏感信息。

## 音质与输出

**音质偏好**决定向服务端请求的档位。「自动」按账号权益和歌曲可用资源选择，实际档位看播放栏的音质徽章。手动选档从下一首开始生效。

**输出采样率**是播放器请求的采样率。默认 48 kHz，可选 44.1、48、96 或 192 kHz。实际输出取决于设备和系统混音器，可能发生重采样或回退到设备支持的档位。调高采样率不会提高源文件的音质。若有卡顿，可先尝试与系统混音采样率一致的设置。

更改输出设置会重建音频输出，并从原位置续播。采样率在输出流打开时确定，不随曲目切换。Windows 和 macOS 使用系统默认输出设备。Linux 默认先尝试 PipeWire，初始化失败时回退到 ALSA。纯 ALSA 环境可直接选择 ALSA。

## 音量与磁盘缓存

- 音量、静音状态及静音前的音量会自动保存，重启后恢复。
- 音频缓存默认上限 **10 GiB**，可按 1 GiB 步长在 1–1024 GiB 之间调整。配置字段 `audio_cache_limit_mb` 使用 MiB。
- 客户端按最近使用时间清理旧音频。封面另有 512 MiB 上限。正在播放、装载或下载的文件可能让缓存暂时超过上限。
- 「清空缓存」会清理音频、封面、封面原图和贡献者图。正在使用的音频和近期临时文件会保留，中断下载的临时文件超过 24 小时后可清理。
- 缓存按音质偏好区分。账号权益变化后，使用「自动」时仍可能命中旧缓存。可在「存储 → 升级已缓存歌曲」选择目标音质，升级失败会保留原缓存。

## 环境变量

### 登录、签名和音质

一般只需在客户端扫码登录。SodaM 内置公共签名服务，也可在「高级 → 签名服务」使用自己部署的 [libmssdk](https://github.com/sodahub-org/libmssdk)。只向可信的签名服务提供对应凭据。

| 变量 | 用途 |
| --- | --- |
| `SODA_COOKIE` | 本地登录字段为空时补充登录凭据。来自环境变量的 Cookie 仅用于当前进程 |
| `QISHUI_SIGNER_URL` | 签名服务的 `/sign` 地址 |
| `QISHUI_SIGNER_TOKEN` | 对应签名服务的 Bearer Token |
| `SODA_DEVICE_ID`、`SODA_IID`、`SODA_FP` | 补全缺失的设备身份字段，需与签名器一致 |
| `SODAM_QUALITY` | 未手动选过音质且当前为自动时生效。可用 `auto`、`best`、`hires`、`lossless`、`dolby`、`highest`、`medium`、`low` |

签名服务环境变量只对旧版单服务配置或仍允许环境变量选择服务的配置生效。在界面中手动选择服务后，保存的选择和凭据优先。只提供 `QISHUI_SIGNER_TOKEN` 时，当前服务地址必须与原绑定地址一致，且已保存的 Token 为空。环境变量提供的 Token 不写入配置文件。

### 输出与路径

有效的输出方式或采样率覆盖值优先于界面设置，对应控件会置灰。

| 变量 | 用途 |
| --- | --- |
| `SODAM_AUDIO_BACKEND` | 仅 Linux。`alsa` 指定 ALSA，`pipewire` 强制重试原生 PipeWire，`auto` 取消覆盖，沿用界面设置。要恢复自动探测，还需在界面选择「自动」 |
| `SODAM_AUDIO_RATE` | `44100`、`48000`、`96000`、`192000`，或 `auto` 取消覆盖 |
| `SODAM_VOLUME` | 启动音量，取值 0–1 |
| `SODAM_CONFIG_PATH` | 指定独立的配置文件 |
| `SODAM_CACHE_DIR` | 指定缓存根目录，音频和封面分别存入 `audio/`、`covers/` |
| `SODAM_LOG_DIR` | 指定日志目录 |

### 调试

`SODAM_PLAYER_LOG`、`SODAM_PREFETCH_LOG` 和 `SODAM_REPORT_LOG` 分别控制播放、预取和上报日志。`SODAM_SCENE_LOG`、`SODAM_THEME_LOG`、`SODAM_COVER_LOG` 和 `SODAM_FRAME_LOG` 共用 `app` 日志分类。设为 `1` 可开启对应的调试日志。音频设备和 PipeWire 回退信息通过界面的「详细日志」开关查看。

调试构建还支持 `SODAM_SLOW_SAVE_MS`，用于模拟写入设置前的延迟，单位为毫秒。

[返回项目首页](../README.md) · [隐私政策](../PRIVACY.md)
