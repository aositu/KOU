//! 「别在 winit 的事件回调里跑会进入 CFRunLoop 的 API」。
//!
//! 踩过的坑：hidapi 的 `HidApi::new()`（枚举）和 nokhwa 的 AVFoundation 查询
//! 内部都会自己跑 `CFRunLoopRunInMode`。如果这些调用发生在 winit 的事件回调里
//! （比如 `resumed`），winit 会发现「事件正在被处理时又冒出新事件」，直接
//! `panic!("tried to handle event while another event is currently being handled")`；
//! 而那次 panic 已经在 IOKit 的 C 回调里，跨 FFI 无法 unwind，于是整个进程
//! `abort`（表现为双击就闪退）。
//!
//! 所以这类调用统一改成「临时线程里跑、join 等结果」：线程里没有 winit 的
//! 事件处理器，CFRunLoop 随便转都不会打到 winit。

use std::thread;

/// 在临时线程里执行 `f` 并等它结束。`f` panic 时返回 `None`。
pub fn run<T, F>(f: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    thread::scope(|scope| scope.spawn(f).join().ok())
}

/// 同 [`run`]，但结果包一层 `Result`，方便直接 `?`。
#[allow(dead_code)]
pub fn run_result<T, E, F>(f: F) -> Result<T, E>
where
    T: Send + 'static,
    E: Send + 'static + From<anyhow::Error>,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    match thread::scope(|scope| scope.spawn(f).join()) {
        Ok(res) => res,
        Err(_) => Err(anyhow::anyhow!("后台调用 panic（已拦截）").into()),
    }
}
