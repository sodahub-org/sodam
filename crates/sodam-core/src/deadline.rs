//! `ureq` 请求的 DNS 级时限：整体 timeout 盖不住解析，只能把解析丢进
//! 辅助线程、主线程限时收结果。

use std::io::ErrorKind;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

/// DNS 解析单独限时（#336）。ureq 2.12 的整体 timeout 盖不住解析——官方文档
/// 自己写明「Slow DNS resolution may cause a request to exceed the timeout,
/// because the DNS request cannot be interrupted」。所以这段必须自己兜：
/// 自定义 Resolver 把解析丢进辅助线程，主线程限时收结果。
pub const DNS_TIMEOUT: Duration = Duration::from_secs(3);

/// 把 DNS 解析套进 [`ureq`] 请求的时限：解析这段 ureq 自己的 timeout 管不了，
/// 只能包成 [`ureq::Resolver`] 自己限时；到点按 [`ErrorKind::TimedOut`] 返回，
/// 不等解析自己回来。
pub struct DeadlineResolver;

impl ureq::Resolver for DeadlineResolver {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        let netloc = netloc.to_owned();
        spawn_with_timeout(
            move || {
                netloc
                    .to_socket_addrs()
                    .map(|addrs| addrs.collect::<Vec<SocketAddr>>())
            },
            DNS_TIMEOUT,
        )
    }
}

/// 把一段可能卡死的解析工作丢进辅助线程，主线程只等 `timeout`：到点就报
/// TimedOut，不等它自己回来（`ToSocketAddrs` 没有可中断的 API）。
/// 超时后辅助线程还没干完也没人收了，随它自然结束，不影响下一次请求。
pub fn spawn_with_timeout<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
    timeout: Duration,
) -> std::io::Result<T> {
    let (sender, receiver) = mpsc::channel();
    // thread::spawn 建不出线程会 panic（系统配额、sandbox 限制），别把一次
    // 普通的解析失败升成任务内的 panic；`Builder` 能报错，按 io::Error 往上传。
    let handle = thread::Builder::new().spawn(move || {
        let _ = sender.send(work());
    });
    handle?;
    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            Err(std::io::Error::new(ErrorKind::TimedOut, "DNS 解析超时"))
        }
        // 解析线程自己没了（panic / 提前退出），结果永远等不来，按出错收。
        Err(RecvTimeoutError::Disconnected) => Err(std::io::Error::new(
            ErrorKind::Interrupted,
            "解析线程中途退出",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// 解析限时真的限时：活儿睡一秒，期限 10 毫秒——到点报 TimedOut 回来，
    /// 不干等系统解析自己结束（DNS 卡住时靠这条在期限到点收手）。
    #[test]
    fn spawn_with_timeout_cuts_off_a_hanging_resolution() {
        let started = Instant::now();
        let result = spawn_with_timeout(
            || {
                thread::sleep(Duration::from_secs(1));
                Ok(Vec::<u8>::new())
            },
            Duration::from_millis(10),
        );
        let err = result.expect_err("超期的解析必须按失败收");
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "到点就回来，不等活儿干完"
        );
    }

    /// 解析正常完成时结果原样带回，限时机制不碰成功的路。
    #[test]
    fn spawn_with_timeout_passes_through_a_finished_resolution() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 443));
        let result = spawn_with_timeout(move || Ok(vec![addr]), Duration::from_secs(1));
        assert_eq!(result.expect("正常完成不该报错"), vec![addr]);
    }
}
