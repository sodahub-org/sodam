//! 单实例防护：第二次启动不再开第二个窗口，而是把已有窗口提到前台。
//!
//! 目标（issue #14）：双击图标第二次启动时，不创建新的 GUI 窗口，并让已经
//! 在跑的实例浮到最前面。
//!
//! * **Unix**：在用户运行时目录下 `bind` 一个 Unix socket（`sodam.sock`）。
//!   首实例监听；后来者 `connect` 一下并退出，首实例收到连接就激活主窗口。
//!   进程崩溃残留的 socket 文件会被识别出来（`connect` 失败）并清理后重建。
//! * **Windows**：命名互斥体判断是否已有实例；后来者给命名事件置位，首实例的
//!   等待线程收到后往 `activations` 发一次信号，界面那边自己走 `show_window`：
//!   窗口还在就激活，不在就重建（收进托盘时窗口是真销毁的，见 issue #392）。
//!   不管事件走没走通都再 `FindWindowW` 按标题找一遍窗口（对面是旧版首实例、
//!   等待线程没起来时这就是唯一的通路），最小化的先还原再提到前台。
//!
//! 任何一步失败都退回「照常启动」——锁坏掉不能让人打不开应用。

use std::path::PathBuf;

#[cfg(target_os = "windows")]
use sodam_core::log_outlet::{log_event, LogLevel, LogTopic};

/// 启动结果。
pub enum Instance {
    /// 本进程是首个实例；`activations` 会在「又有人启动了一次」时收到通知。
    Primary {
        _guard: Guard,
        activations: std::sync::mpsc::Receiver<()>,
    },
    /// 已经有实例在跑：`acquire` 已经叫醒它的窗口（Windows），本进程应当直接退出。
    Secondary,
}

/// 进程存活期间持有它，Drop 时释放单实例标记。
pub struct Guard {
    /// 只为 Drop 时释放资源而持有。
    _backend: Backend,
}

enum Backend {
    #[cfg(unix)]
    Socket {
        path: PathBuf,
        /// 只用来保持 socket 处于监听状态。
        _listener: std::os::unix::net::UnixListener,
    },
    #[cfg(target_os = "windows")]
    Windows {
        /// 只用来保持互斥体、激活事件和等待线程活着；Drop 时统一释放。
        _guard: WindowsGuard,
    },
    /// 平台不支持时的空实现（照常启动）。
    None,
}

impl Drop for Backend {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Backend::Socket { path, .. } = self {
            // 只删自己创建的那个 socket 文件。
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 取单实例。第二个实例会顺手请求已有窗口到前台。
pub fn acquire() -> Instance {
    acquire_at(default_socket_path())
}

/// 与 [`acquire`] 相同，但显式指定 Unix socket 路径（测试用）。
pub fn acquire_at(path: PathBuf) -> Instance {
    #[cfg(unix)]
    {
        acquire_unix(path)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = path;
        acquire_windows()
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = path;
        Instance::Primary {
            _guard: Guard {
                _backend: Backend::None,
            },
            activations: std::sync::mpsc::channel().1,
        }
    }
}

/// Unix socket 的默认路径：优先 `$XDG_RUNTIME_DIR`（Linux），其余退回配置目录。
fn default_socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir).join("sodam.sock");
    }
    sodam_core::config::Settings::config_path()
        .parent()
        .map(|dir| dir.join("instance.sock"))
        .unwrap_or_else(|| std::env::temp_dir().join("sodam-instance.sock"))
}

#[cfg(unix)]
fn acquire_unix(path: PathBuf) -> Instance {
    use std::os::unix::net::{UnixListener, UnixStream};

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            // 已有实例在听就通知它；连不上说明是崩溃残留的 socket 文件，清掉重来。
            if UnixStream::connect(&path).is_ok() {
                return Instance::Secondary;
            }
            let _ = std::fs::remove_file(&path);
            match UnixListener::bind(&path) {
                Ok(listener) => listener,
                Err(_) => return degraded(),
            }
        }
        Err(_) => return degraded(),
    };

    let (tx, rx) = std::sync::mpsc::channel();
    // 独立线程只负责 accept，收到连接就发一个信号；不碰 UI 状态。
    let accept_listener = listener.try_clone();
    if let Ok(accept_listener) = accept_listener {
        std::thread::Builder::new()
            .name("sodam-single-instance".to_string())
            .spawn(move || {
                for stream in accept_listener.incoming() {
                    if stream.is_ok() && tx.send(()).is_err() {
                        break;
                    }
                }
            })
            .ok();
    }

    Instance::Primary {
        _guard: Guard {
            _backend: Backend::Socket {
                path,
                _listener: listener,
            },
        },
        activations: rx,
    }
}

/// 锁机制不可用时的降级：照常启动，只是不防多开。
#[cfg(unix)]
fn degraded() -> Instance {
    let (_tx, rx) = std::sync::mpsc::channel();
    Instance::Primary {
        _guard: Guard {
            _backend: Backend::None,
        },
        activations: rx,
    }
}

#[cfg(target_os = "windows")]
mod win {
    use std::ffi::c_void;

    pub type Handle = *mut c_void;
    pub const ERROR_ALREADY_EXISTS: u32 = 183;
    pub const ERROR_FILE_NOT_FOUND: u32 = 2;
    pub const SW_RESTORE: i32 = 9;
    pub const EVENT_MODIFY_STATE: u32 = 0x0002;
    pub const INFINITE: u32 = 0xFFFF_FFFF;
    pub const WAIT_OBJECT_0: u32 = 0;
    pub const ASFW_ANY: u32 = 0xFFFF_FFFF;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateMutexW(attrs: *mut c_void, owner: i32, name: *const u16) -> Handle;
        pub fn GetLastError() -> u32;
        pub fn SetLastError(code: u32);
        pub fn CloseHandle(handle: Handle) -> i32;
        pub fn CreateEventW(
            attrs: *mut c_void,
            manual_reset: i32,
            initial: i32,
            name: *const u16,
        ) -> Handle;
        pub fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> Handle;
        pub fn SetEvent(handle: Handle) -> i32;
        pub fn WaitForMultipleObjects(
            count: u32,
            handles: *const Handle,
            wait_all: i32,
            millis: u32,
        ) -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        pub fn FindWindowW(class: *const u16, title: *const u16) -> Handle;
        pub fn IsIconic(hwnd: Handle) -> i32;
        pub fn ShowWindow(hwnd: Handle, cmd: i32) -> i32;
        pub fn SetForegroundWindow(hwnd: Handle) -> i32;
        pub fn BringWindowToTop(hwnd: Handle) -> i32;
        pub fn AllowSetForegroundWindow(pid: u32) -> i32;
    }

    /// 内核对象句柄可以跨线程用；包一层只是为了让等待线程能按整个结构体捕获它。
    ///
    /// 直接用 `.0` 会被闭包按字段捕获成裸指针，裸指针不是 `Send`——所以取句柄走
    /// [`SendHandle::raw`]，让闭包捕获整个结构体。
    pub struct SendHandle(pub Handle);

    // SAFETY: HANDLE 是进程级的，同一个内核对象允许在任意线程上等待和置位。
    unsafe impl Send for SendHandle {}

    impl SendHandle {
        pub fn raw(self) -> Handle {
            self.0
        }
    }

    pub fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

/// 激活事件名：和互斥体一样用会话内命名空间，多用户同时登录互不干扰。
#[cfg(target_os = "windows")]
const ACTIVATE_EVENT: &str = r"Local\SodaM-activate";

/// 连窗口都提不到时，等首实例把事件建出来的耐心：一次线程时间片 15~45ms，
/// 冷启动、杀毒扫描都可能把首实例换下 CPU，等太短会静默失败。
///
/// 这段只在确实没有现成窗口可提时才付：对面是有窗口的老版本时，早提窗口走了。
#[cfg(target_os = "windows")]
const ACTIVATE_RETRIES: u32 = 10;
#[cfg(target_os = "windows")]
const ACTIVATE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

/// 首实例持有的 Windows 资源：互斥体、退出闸门、等待线程。
///
/// 激活事件由等待线程持有并在退出时关闭：线程没了，事件就跟着消失，
/// 后来者打不开会退回按标题找窗口，不会把没人收的信号当成成功。
#[cfg(target_os = "windows")]
struct WindowsGuard {
    /// 互斥体句柄：进程活着就一直拿着。
    mutex: win::Handle,
    /// 退出闸门：析构时置位，让等待线程从 `WaitForMultipleObjects` 醒过来。
    stop: win::Handle,
    /// 等待线程；事件没建齐或线程起不来时为空。激活事件句柄归这条线程所有。
    waiter: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "windows")]
impl Drop for WindowsGuard {
    fn drop(&mut self) {
        // 关句柄前先叫醒线程并等它退出：线程还在 Wait 的时候关句柄属于未定义行为。
        if !self.stop.is_null() {
            unsafe { win::SetEvent(self.stop) };
        }
        if let Some(waiter) = self.waiter.take() {
            let _ = waiter.join();
        }
        close_handle(self.mutex);
        close_handle(self.stop);
    }
}

#[cfg(target_os = "windows")]
fn close_handle(handle: win::Handle) {
    if !handle.is_null() {
        unsafe { win::CloseHandle(handle) };
    }
}

/// 记一条带 Win32 错误码的告警：这几处失败都只有错误码这一个线索。
#[cfg(target_os = "windows")]
fn warn_os_error(event: &str, code: u32) {
    let detail = code.to_string();
    log_event(
        LogLevel::Warn,
        LogTopic::App,
        event,
        &[("os_error", detail.as_str())],
    );
}

#[cfg(target_os = "windows")]
fn acquire_windows() -> Instance {
    // `Local\` 前缀 = 每个登录会话一把锁，多用户同时登录互不影响。
    let name = win::wide(r"Local\SodaM-single-instance");
    // 先清零：新建内核对象成功时 Win32 不会重置 last error，留着上一轮的值会
    // 把「新建成功」误判成「已经存在」。
    unsafe { win::SetLastError(0) };
    let handle = unsafe { win::CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr()) };
    if handle.is_null() {
        // 建不出互斥体就照常启动，不能因为锁失败让人打不开应用。
        return degraded();
    }
    if unsafe { win::GetLastError() } == win::ERROR_ALREADY_EXISTS {
        close_handle(handle);
        // 先把后来者自己的日志开好，叫醒失败的线索才落得下盘；叫醒本身也是
        // `acquire` 的承诺，不能留给调用方去记。
        sodam_core::log_outlet::init_secondary();
        activate_primary();
        return Instance::Secondary;
    }

    // 抢到互斥体之后才建事件：后来者不会自己造一个没人收的事件、误当成通知成功。
    // 它到得比这里早的话，signal_named_event 会短暂重试等这个事件出现。
    unsafe { win::SetLastError(0) };
    let event_name = win::wide(ACTIVATE_EVENT);
    let activate = unsafe { win::CreateEventW(std::ptr::null_mut(), 0, 0, event_name.as_ptr()) };
    let activate_error = unsafe { win::GetLastError() };

    // 事件已经建出来，后来者等它的窗口到此为止。日志出口挪到这儿开：下面几条
    // 告警才落得下盘，又不至于把那段竞争窗口拖长。
    sodam_core::log_outlet::init();

    if activate.is_null() {
        warn_os_error("activate_event_create_failed", activate_error);
    } else if activate_error == win::ERROR_ALREADY_EXISTS {
        // 同名事件已经在：可能是上一次同名进程没退干净，也可能是别的程序占了名字。
        // 照用不误——它就是后来者要打开的那个对象，记一条方便排查来源。
        warn_os_error("activate_event_already_exists", win::ERROR_ALREADY_EXISTS);
    }

    let stop = unsafe { win::CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
    if stop.is_null() {
        warn_os_error("stop_event_create_failed", unsafe { win::GetLastError() });
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = if activate.is_null() || stop.is_null() {
        // 事件没建齐就只能退回旧行为：收不到激活信号，但应用照常能用。
        close_handle(activate);
        None
    } else {
        match spawn_activation_waiter(win::SendHandle(activate), win::SendHandle(stop), tx) {
            Some(waiter) => Some(waiter),
            None => {
                log_event(
                    LogLevel::Warn,
                    LogTopic::App,
                    "activate_waiter_spawn_failed",
                    &[],
                );
                // 线程没起来，事件就没人收：关掉它，让后来者退回按标题找窗口。
                close_handle(activate);
                None
            }
        }
    };

    Instance::Primary {
        _guard: Guard {
            _backend: Backend::Windows {
                _guard: WindowsGuard {
                    mutex: handle,
                    stop,
                    waiter,
                },
            },
        },
        activations: rx,
    }
}

/// 等激活事件：置位一次就往 `activations` 发一次信号，退出闸门置位就收工。
#[cfg(target_os = "windows")]
fn spawn_activation_waiter(
    activate: win::SendHandle,
    stop: win::SendHandle,
    tx: std::sync::mpsc::Sender<()>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("sodam-single-instance".to_string())
        .spawn(move || {
            let handles = [activate.raw(), stop.raw()];
            loop {
                let index = unsafe {
                    win::WaitForMultipleObjects(
                        handles.len() as u32,
                        handles.as_ptr(),
                        0,
                        win::INFINITE,
                    )
                };
                if index == win::WAIT_OBJECT_0 {
                    if tx.send(()).is_err() {
                        break;
                    }
                    continue;
                }
                // 1 = 退出闸门，正常收工；其它（含 WAIT_FAILED）说明等待废了，留一条日志。
                if index != win::WAIT_OBJECT_0 + 1 {
                    let detail = index.to_string();
                    log_event(
                        LogLevel::Warn,
                        LogTopic::App,
                        "activate_waiter_failed",
                        &[("wait_result", detail.as_str())],
                    );
                }
                break;
            }
            // 激活事件句柄只归这条线程：线程一退，命名事件就没了，后来者
            // OpenEventW 会失败并退回按标题找窗口，不会把没人收的信号当成成功。
            close_handle(handles[0]);
        })
        .ok()
}

/// 通知已经在跑的首实例：优先走命名事件（先交接前台权限，再置位）。
///
/// 两段式：先不等就试一次事件，同时按标题找一遍窗口。
///
/// * 事件在 → 置位，首实例收到后自己重建窗口；置位成功也可能没人收（等待线程
///   没起来，见 [`acquire_windows`] 的失败分支），所以窗口还在也顺手提上来。
/// * 事件不在但窗口在 → 老版本首实例没有这个事件，提窗口就够了，不用干等。
/// * 两样都没有 → 窗口被收进托盘时是真销毁的，唯一通路是事件。首实例可能刚抢到
///   互斥体就被换下 CPU，这时才值得按时间片等一会儿。
#[cfg(target_os = "windows")]
fn activate_primary() {
    let name = win::wide(ACTIVATE_EVENT);
    let outcome = signal_named_event(&name, 1, std::time::Duration::ZERO);
    let raised = focus_existing_window();
    if outcome == WakeOutcome::Signalled || raised {
        return;
    }
    if outcome != WakeOutcome::Missing {
        // 打不开或置位失败已经记过一条带错误码的日志，再等也不会变。
        return;
    }
    // 两样都没有：只剩事件这一条路，给首实例一两个时间片的余量。
    match signal_named_event(&name, ACTIVATE_RETRIES, ACTIVATE_RETRY_DELAY) {
        WakeOutcome::Missing => warn_os_error("activate_event_missing", win::ERROR_FILE_NOT_FOUND),
        WakeOutcome::Signalled | WakeOutcome::Failed => {}
    }
}

/// 一次叫醒尝试的结果。
#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WakeOutcome {
    /// 事件置位成功。
    Signalled,
    /// 事件不存在：可能还没建好，也可能是没有这个事件的老版本。
    Missing,
    /// 打不开或置位失败；已经记过一条带错误码的日志。
    Failed,
}

/// 打开命名事件并置位。
///
/// 只有「事件还没建出来」才按 `retries` / `delay` 重试，别的错误等下去也不会变，
/// 记一条带错误码的日志就收工。打不开事件本身不算错误：对面可能是没有这个事件的
/// 老版本，由调用方决定是先提窗口还是再等一会儿。
#[cfg(target_os = "windows")]
fn signal_named_event(name: &[u16], retries: u32, delay: std::time::Duration) -> WakeOutcome {
    for attempt in 0..retries {
        let event = unsafe { win::OpenEventW(win::EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if event.is_null() {
            let error = unsafe { win::GetLastError() };
            // 只有「事件还没建出来」值得再等一会儿；权限之类的错误等多少次都一样。
            if error != win::ERROR_FILE_NOT_FOUND {
                warn_os_error("activate_event_open_failed", error);
                return WakeOutcome::Failed;
            }
            if attempt + 1 == retries {
                return WakeOutcome::Missing;
            }
            std::thread::sleep(delay);
            continue;
        }

        let mut error = 0;
        let signalled = unsafe {
            // 前台权限只能「交接」：后来者是用户刚启动的，有资格转交，首实例才抢得到前台。
            win::AllowSetForegroundWindow(win::ASFW_ANY);
            let signalled = win::SetEvent(event) != 0;
            if !signalled {
                error = win::GetLastError();
            }
            win::CloseHandle(event);
            signalled
        };
        if signalled {
            return WakeOutcome::Signalled;
        }
        warn_os_error("activate_event_set_failed", error);
        return WakeOutcome::Failed;
    }
    WakeOutcome::Missing
}

/// 锁机制不可用时的降级（Windows）：照常启动，只是不防多开。
#[cfg(target_os = "windows")]
fn degraded() -> Instance {
    let (_tx, rx) = std::sync::mpsc::channel();
    Instance::Primary {
        _guard: Guard {
            _backend: Backend::None,
        },
        activations: rx,
    }
}

/// 把已经在跑的那个窗口提到前台（Windows）；找到窗口返回 `true`。
///
/// 只保证「找到了」：前台锁挡着时 `SetForegroundWindow` 会失败。这个返回值只用来
/// 判断还要不要等激活事件——有窗口可提就不必等。
#[cfg(target_os = "windows")]
fn focus_existing_window() -> bool {
    focus_window_titled(&win::wide("SodaM"))
}

/// 按标题找窗口并提到前台；找到窗口返回 `true`。
#[cfg(target_os = "windows")]
fn focus_window_titled(title: &[u16]) -> bool {
    let hwnd = unsafe { win::FindWindowW(std::ptr::null(), title.as_ptr()) };
    if hwnd.is_null() {
        return false;
    }
    // 只在最小化时还原：`SW_RESTORE` 对最大化的窗口同样会把它缩回原来的尺寸。
    // SetForegroundWindow 被前台锁挡住时 BringWindowToTop 兜底。
    unsafe {
        if win::IsIconic(hwnd) != 0 {
            win::ShowWindow(hwnd, win::SW_RESTORE);
        }
        win::BringWindowToTop(hwnd);
        win::SetForegroundWindow(hwnd);
    }
    true
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use super::*;

    /// 每个用例一个独立事件名，并行测试不互相串信号。
    fn unique_event_name() -> Vec<u16> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        win::wide(&format!(
            r"Local\sodam-test-activate-{}-{nanos}",
            std::process::id()
        ))
    }

    /// 后来者置位事件后，首实例的 `activations` 应当收到一次信号。
    #[test]
    fn second_instance_wakes_the_first_through_the_event() {
        let name = unique_event_name();
        let activate = unsafe { win::CreateEventW(std::ptr::null_mut(), 0, 0, name.as_ptr()) };
        assert!(!activate.is_null(), "创建激活事件");
        let stop = unsafe { win::CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        assert!(!stop.is_null(), "创建退出闸门");

        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = spawn_activation_waiter(win::SendHandle(activate), win::SendHandle(stop), tx)
            .expect("等待线程应能启动");

        assert_eq!(
            signal_named_event(&name, 3, std::time::Duration::from_millis(5)),
            WakeOutcome::Signalled,
            "置位应成功"
        );
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok(),
            "首实例应收到一次激活信号"
        );

        unsafe { win::SetEvent(stop) };
        assert!(waiter.join().is_ok(), "等待线程应随退出闸门收工");
        // 激活事件句柄由等待线程关闭，这里只关退出闸门。
        close_handle(stop);
    }

    /// 事件根本不存在时叫醒应当直接报 Missing：既不死等，也不 panic。
    #[test]
    fn missing_event_is_reported_as_missing() {
        let name = unique_event_name();
        assert_eq!(
            signal_named_event(&name, 3, std::time::Duration::from_millis(5)),
            WakeOutcome::Missing
        );
    }

    /// 没有同名窗口时提窗口返回 false：这就是「窗口收进托盘、只能靠事件」那条路。
    #[test]
    fn focusing_a_missing_window_reports_false() {
        let title = unique_event_name();
        assert!(!focus_window_titled(&title));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// 每个用例一个独立目录，避免并行测试互相抢同一个 socket。
    fn temp_socket(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("sodam-si-{}-{tag}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir.join("sodam.sock")
    }

    /// 同一个 socket 路径：第一次拿到 Primary，第二次判定为 Secondary。
    #[test]
    fn second_instance_is_secondary() {
        let path = temp_socket("second");

        let first = acquire_at(path.clone());
        assert!(matches!(first, Instance::Primary { .. }));

        let second = acquire_at(path.clone());
        assert!(matches!(second, Instance::Secondary));

        drop(first);
        // 守卫释放后 socket 文件被清掉，可以重新获得
        let third = acquire_at(path);
        assert!(matches!(third, Instance::Primary { .. }));
    }

    /// 崩溃残留的 socket 文件（没人 listen）不应把新进程挡在外面。
    #[test]
    fn stale_socket_file_is_reclaimed() {
        let path = temp_socket("stale");
        {
            // bind 后立即 drop，文件留下但没人 accept
            let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
            drop(listener);
        }
        assert!(path.exists());

        let instance = acquire_at(path.clone());
        assert!(matches!(instance, Instance::Primary { .. }));
        drop(instance);
        let _ = std::fs::remove_file(&path);
    }

    /// 第二个实例能通知到首实例（activations 收到一次）。
    #[test]
    fn second_instance_signals_the_first() {
        let path = temp_socket("signal");
        // 注意：`..` 会立刻丢掉守卫（等于释放 socket），必须显式绑定住。
        let Instance::Primary {
            activations,
            _guard,
        } = acquire_at(path.clone())
        else {
            panic!("first instance should be primary");
        };
        assert!(matches!(acquire_at(path), Instance::Secondary));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if activations.try_recv().is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("第一个实例没有收到第二次启动的信号");
    }
}
