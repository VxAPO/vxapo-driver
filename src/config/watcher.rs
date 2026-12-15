//! config/watcher.rs — 配置文件变更监控，事件驱动
//!
//! **职责**：监控配置目录变更（Win32 事件驱动，对齐 EAPO `notificationThread`）。
//! 事件通知模式（轮询延迟高且浪费 CPU）。
//!
//! **目录级语义**：`FindFirstChangeNotificationW` 是目录级通知，只告知
//! "监控目录下有变更"，**不提供具体文件名**（文件名信息只有 `ReadDirectoryChangesW`
//! 扩展才有）。因此统一 `DirectoryChanged(watch_dir)`，不做逐文件过滤；
//! object 层 `hot_reload`（7.1.18）对任何目录变更：128KB 闸门 → 重新解析 →
//! spec 指纹比对（与 active_spec 逐项比较），内容未变幂等跳过。
//!
//! **线程模型**：本结构体**不自启线程**，`wait_and_handle` 由调用方
//! （object/apo.rs `start_watcher`）在自建线程内循环调用；`shutdown_event`
//! 由 APO 实例持有，`UnlockForProcess` 时 `SetEvent` 触发退出 + join。
//! （new 的入参为 2 个，
//!   线程由 object 层驱动。）

use std::path::PathBuf;

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FindCloseChangeNotification,
    FindFirstChangeNotificationW, FindNextChangeNotification,
};
use windows::Win32::System::Threading::WaitForMultipleObjects;
#[cfg(test)]
use windows::Win32::System::Threading::WaitForSingleObject;
// SetEvent 仅被 cfg(test) 下的用例使用。
#[cfg(test)]
use windows::Win32::System::Threading::SetEvent;

/// 等待结果：目录发生变更，或 shutdown 事件置位（含句柄失效/等待失败）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchEvent {
    /// 目录变更（去重窗口已过，通知句柄已重置）。
    DirectoryChanged,
    /// 限时等待到期且无事件（用于待重载状态的幂等重试节拍）。
    Timeout,
    /// shutdown 事件置位或句柄失效，调用方应退出循环。
    Shutdown,
}

/// 去重窗口：编辑器「写临时文件 + rename」的多次通知在此窗口内合并。
const DEDUP_WINDOW_MS: u32 = 10;

// ══════════════════════════════════════════════════════════════════════════════
// 事件类型
// ══════════════════════════════════════════════════════════════════════════════

// ══════════════════════════════════════════════════════════════════════════════
// ConfigWatcher
// ══════════════════════════════════════════════════════════════════════════════

/// 配置目录变更监控器（事件驱动）。
///
/// 核心：监控 **目录**（文件被删除重建时句柄失效，目录天然健壮）。
/// `wait_and_handle` 阻塞直到目录变更或 shutdown，由调用方线程循环驱动；
/// 10ms 去重窗口合并编辑器多次通知；shutdown 时置位事件使循环退出。
pub struct ConfigWatcher {
    /// 监控目录。
    watch_dir: PathBuf,
    /// 退出事件（APO 实例持有；UnlockForProcess 时 SetEvent + join）。
    shutdown_event: HANDLE,
    /// 目录变更通知句柄（FindFirstChangeNotificationW）。
    notify_handle: HANDLE,
    /// 重载请求事件（auto-reset；RT 侧在过渡结束帧置位，watcher 醒来补做重载）。
    reload_event: HANDLE,
}

impl ConfigWatcher {
    /// 创建监控器并建立目录变更通知句柄。
    ///
    /// - `watch_dir`：**监控目录**（如 `Documents\VxAPO\{GUID}`），非 config.toml 文件本身
    /// - `shutdown_event`：外部持有的退出事件（APO 实例持有；UnlockForProcess 时
    ///   `SetEvent` 后 join 线程，生命周期随锁定周期）
    ///
    /// 若 `FindFirstChangeNotificationW` 失败（目录不存在等），`notify_handle`
    /// 为无效句柄，`wait_and_handle` 立即返回 `false`（等效不监控）。
    /// 调用方（apo.rs `start_watcher`）可预检目录存在以降级日志。
    pub fn new(watch_dir: PathBuf, shutdown_event: HANDLE, reload_event: HANDLE) -> Self {
        // Safety: watch_dir 为所有权 PathBuf 转 HSTRING 借用（存活至调用返回）；
        // bWatchSubtree=true（含子目录）、FILE_NAME|LAST_WRITE 过滤。
        let notify_handle = unsafe {
            use windows::core::HSTRING;
            let dir_w = HSTRING::from(watch_dir.as_os_str());
            FindFirstChangeNotificationW(
                &dir_w,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )
        }
        .unwrap_or(HANDLE(std::ptr::null_mut()));

        Self {
            watch_dir,
            shutdown_event,
            notify_handle,
            reload_event,
        }
    }

    /// 通知句柄（供调用方检查是否有效）。
    pub fn notify_handle(&self) -> HANDLE {
        self.notify_handle
    }

    /// 等待并处理一个事件（阻塞直到文件变更或 shutdown）。
    ///
    /// - 返回 `true`：目录发生变更（已重置通知句柄，可继续下一次等待）。
    ///   调用方应触发 `hot_reload`（object 层：128KB 闸门 + spec 指纹短路）。
    /// - 返回 `false`：shutdown 事件已置位（循环应退出）；或句柄无效/等待失败。
    ///
    /// 内部流程：
    ///   1. `WaitForMultipleObjects([shutdown_event, notify_handle], false, 无限)` 异步阻塞
    ///   2. shutdown → 返回 false
    ///   3. 目录变更 → `WaitForMultipleObjects([notify_handle], false, 10ms)` 去重
    ///      （合并编辑器「写临时文件 + rename」的多次通知， 对齐 EAPO）→
    ///      `FindNextChangeNotification` 重置通知句柄 → 返回 true
    #[cfg(test)]
    pub fn wait_and_handle(&mut self) -> bool {
        self.wait_event() == WatchEvent::DirectoryChanged
    }

    /// 限时等待目录变更、重载请求或 shutdown，最多 `timeout_ms` 毫秒。
    ///
    /// 返回 `Shutdown`：shutdown 置位或句柄无效；`DirectoryChanged`：目录变更或
    /// 重载请求事件置位；`Timeout`：时限内无事件（调用方据此做待重载的节拍重试）。
    pub fn wait_event_timeout(&mut self, timeout_ms: u32) -> WatchEvent {
        if self.notify_handle.is_invalid() {
            return WatchEvent::Shutdown;
        }
        let handles = [self.shutdown_event, self.notify_handle, self.reload_event];
        // Safety: shutdown_event 与 reload_event 由调用方保证有效，notify 已检；bWaitAll=false。
        let wait = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
        if wait.0 == WAIT_OBJECT_0.0 {
            return WatchEvent::Shutdown;
        }
        if wait.0 == WAIT_OBJECT_0.0 + 1 {
            if !self.reset_notify() {
                return WatchEvent::Shutdown;
            }
            // Safety: 三个句柄均有效；bWaitAll=false，10ms 短超时。
            let follow = unsafe { WaitForMultipleObjects(&handles, false, DEDUP_WINDOW_MS) };
            if follow.0 == WAIT_OBJECT_0.0 {
                return WatchEvent::Shutdown;
            }
            if follow.0 == WAIT_OBJECT_0.0 + 1 && !self.reset_notify() {
                return WatchEvent::Shutdown;
            }
            return WatchEvent::DirectoryChanged;
        }
        if wait.0 == WAIT_OBJECT_0.0 + 2 {
            return WatchEvent::DirectoryChanged;
        }
        if wait.0 == WAIT_TIMEOUT.0 {
            return WatchEvent::Timeout;
        }
        WatchEvent::Shutdown
    }

    /// 等待下一个事件：目录变更、重载请求或 shutdown。
    ///
    /// 目录变更在 10ms 去重窗口后返回 `DirectoryChanged`；RT 侧置位
    /// `reload_event` 时返回 `DirectoryChanged`（由调用方在锁内判断是否补做
    /// 待处理重载）；shutdown 置位或句柄失效返回 `Shutdown`。
    pub fn wait_event(&mut self) -> WatchEvent {
        if self.notify_handle.is_invalid() {
            // 句柄无效（new 时 FindFirst 失败）→ 等效不监控。
            return WatchEvent::Shutdown;
        }

        // 句柄顺序：[shutdown, notify, reload]。
        let handles = [self.shutdown_event, self.notify_handle, self.reload_event];
        // Safety: 三个 HANDLE 均有效（shutdown_event 与 reload_event 由调用方保证，
        // notify 已检）；bWaitAll=false 任一触发即返回。
        let wait = unsafe { WaitForMultipleObjects(&handles, false, u32::MAX) };

        // WAIT_OBJECT_0 = shutdown_event 触发 → 退出。
        if wait.0 == WAIT_OBJECT_0.0 {
            return WatchEvent::Shutdown;
        }
        // WAIT_OBJECT_0 + 1 = notify_handle 触发 → 目录变更。
        if wait.0 == WAIT_OBJECT_0.0 + 1 {
            // 先重置通知句柄，再进入去重窗口：后续事件落在窗口内时由下方等待
            // 消费并再次重置，合并为一次返回。
            if !self.reset_notify() {
                return WatchEvent::Shutdown;
            }
            // 去重窗口 10ms：等待同一次保存产生的后续目录事件；重载请求或 shutdown
            // 落在窗口内时立即返回对应事件。
            // Safety: 三个句柄均有效；bWaitAll=false，10ms 短超时。
            let follow = unsafe { WaitForMultipleObjects(&handles, false, DEDUP_WINDOW_MS) };
            if follow.0 == WAIT_OBJECT_0.0 {
                return WatchEvent::Shutdown;
            }
            if follow.0 == WAIT_OBJECT_0.0 + 1 && !self.reset_notify() {
                return WatchEvent::Shutdown;
            }
            return WatchEvent::DirectoryChanged;
        }
        // WAIT_OBJECT_0 + 2 = reload_event 触发 → 补做待处理重载。
        if wait.0 == WAIT_OBJECT_0.0 + 2 {
            return WatchEvent::DirectoryChanged;
        }

        // WAIT_TIMEOUT/WAIT_FAILED：不应发生（首等待无限），保守退出。
        WatchEvent::Shutdown
    }

    /// 重置通知句柄（FindNextChangeNotification），失败时尝试重建。
    fn reset_notify(&mut self) -> bool {
        // Safety: notify_handle 有效（调用方已检查）。
        let ok = unsafe { FindNextChangeNotification(self.notify_handle) };
        // 重置失败 → 句柄保持 signaled → wait 会立即返回 → hot_reload
        // 无限自旋（audiodg CPU 持续高位、声音设置页卡顿）。失败时先尝试
        // **重建**监控句柄；重建也失败才退出（等效不监控），绝不自旋。
        ok.is_ok() || self.recreate_notify()
    }

    /// 停止监控：置位 shutdown 事件 + 关闭通知句柄。
    ///
    /// 调用方（apo.rs UnlockForProcess）随后 join 自己的 watcher 线程。
    /// 重复调用幂等（句柄关闭后置位无副作用）。
    #[cfg(test)]
    pub fn shutdown(&mut self) {
        // Safety: shutdown_event 由 APO 实例持有且有效；SetEvent 置位唤醒等待线程。
        let _ = unsafe { SetEvent(self.shutdown_event) };
        if !self.notify_handle.is_invalid() {
            // Safety: 关闭 FindFirstChangeNotificationW 返回的通知句柄。
            let _ = unsafe { FindCloseChangeNotification(self.notify_handle) };
            // 标记失效（幂等：重复 shutdown 只关闭一次）。
            self.notify_handle = HANDLE(std::ptr::null_mut());
        }
        // 不关闭 shutdown_event，由 APO 实例在 Drop/Unlock 统一管理，
        // 避免 ConfigWatcher 与 ApoObject 生命周期竞态（双关闭）。
    }

    /// 重建目录变更通知句柄（`FindNextChangeNotification` 失败后的自愈路径）。
    fn recreate_notify(&mut self) -> bool {
        // SAFETY: notify_handle 由 FindFirstChangeNotificationW 创建、此处尚未关闭；
        // 自愈路径下先关闭旧句柄再重建，关闭后立即置为无效句柄，不会重复关闭。
        let _ = unsafe { FindCloseChangeNotification(self.notify_handle) };
        self.notify_handle = HANDLE(std::ptr::null_mut());
        // Safety: watch_dir 为所有权 PathBuf 转 HSTRING 借用（存活至调用返回）。
        let new_handle = unsafe {
            use windows::core::HSTRING;
            let dir_w = HSTRING::from(self.watch_dir.as_os_str());
            FindFirstChangeNotificationW(
                &dir_w,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )
        }
        .unwrap_or(HANDLE(std::ptr::null_mut()));
        if new_handle.is_invalid() {
            return false;
        }
        self.notify_handle = new_handle;
        true
    }
}

// Safety: ConfigWatcher 持有的 HANDLE（FindFirstChangeNotificationW 返回的目录通知句柄）
// 是句柄值（非拥有指针），跨线程传递合法；wait_and_handle 在任一线程调用均有效
// （Windows API 句柄线程安全）。shutdown_event 由 APO 实例创建、跨线程只读/置位。
unsafe impl Send for ConfigWatcher {}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        // 兜底：若调用方未显式 shutdown（异常路径），关闭通知句柄。
        if !self.notify_handle.is_invalid() {
            // Safety: 同上。
            let _ = unsafe { FindCloseChangeNotification(self.notify_handle) };
            self.notify_handle = HANDLE(std::ptr::null_mut());
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 测试
// ══════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_nonexistent_dir_returns_invalid_handle() {
        // 监控不存在的目录 → new 失败 → notify_handle 无效 → wait 立即返回 false。
        let dir = std::env::temp_dir().join("vxapo_nonexistent_dir_for_test");
        let _ = std::fs::remove_dir_all(&dir);
        let shutdown = HANDLE(std::ptr::null_mut());
        let mut watcher = ConfigWatcher::new(dir, shutdown, HANDLE(std::ptr::null_mut()));
        assert!(watcher.notify_handle().is_invalid());
        assert!(!watcher.wait_and_handle());
        // shutdown 幂等（句柄已无效）。
        watcher.shutdown();
    }

    /// 连续两次写入目录，`wait_and_handle` 在 10ms 去重窗口内合并为一次返回。
    #[test]
    fn watcher_dedups_burst_writes_into_single_event() {
        use windows::Win32::System::Threading::CreateEventW;

        let dir = std::env::temp_dir().join("vxapo_watcher_dedup_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: CreateEventW 无安全属性、无名字，返回句柄由本用例持有并显式关闭。
        let shutdown = unsafe { CreateEventW(None, true, false, None).unwrap() };
        // SAFETY: CreateEventW 无安全属性、无名字，返回句柄由本用例持有并显式关闭。
        let reload = unsafe { CreateEventW(None, false, false, None).unwrap() };
        let mut watcher = ConfigWatcher::new(dir.clone(), shutdown, reload);
        // 先写一次触发 notify，再写一次落在去重窗口内。
        std::fs::write(dir.join("config.toml"), "version = 1\n").unwrap();
        let first = watcher.wait_and_handle();
        assert!(first, "首次目录写入必须唤醒 watcher");
        // 去重窗口先 reset 再等待：窗口内事件合并消费后句柄保持 non-signaled，
        // 后续 wait 不会被残留信号立刻唤醒。
        // SAFETY: notify_handle 由 ConfigWatcher 创建且有效；0ms 超时只查询状态。
        let state = unsafe { WaitForSingleObject(watcher.notify_handle(), 0) };
        assert_ne!(state, WAIT_OBJECT_0, "去重窗口后通知句柄应为 non-signaled");
        // 置位 shutdown 后 wait 必须返回 false。
        // SAFETY: shutdown 由本用例创建且有效；置位后 wait 返回 false。
        let _ = unsafe { SetEvent(shutdown) };
        assert!(
            !watcher.wait_and_handle(),
            "shutdown 置位后 wait 必须返回 false"
        );
        watcher.shutdown();
        // SAFETY: shutdown 由本用例创建且唯一持有，关闭一次。
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(shutdown) };
        // SAFETY: reload 由本用例创建且唯一持有，关闭一次。
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(reload) };
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn watcher_rejects_null_shutdown_event() {
        // shutdown_event 为空句柄：wait 会返回 WAIT_FAILED → 返回 false（退出）。
        let dir = std::env::temp_dir().join("vxapo_watcher_test2");
        std::fs::create_dir_all(&dir).unwrap();
        let shutdown = HANDLE(std::ptr::null_mut());
        let mut watcher = ConfigWatcher::new(dir.clone(), shutdown, HANDLE(std::ptr::null_mut()));
        // 空 shutdown + 可能有效的 notify → WaitForMultipleObjects 返回 WAIT_FAILED → false。
        // 不阻塞（句柄参数含 null 时 Win32 立即返回失败）。
        let _ = watcher.wait_and_handle();
        watcher.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 限时等待：无事件时超时返回 `Timeout`；reload 事件置位返回 `DirectoryChanged`。
    #[test]
    fn wait_event_timeout_reports_timeout_and_reload() {
        use windows::Win32::System::Threading::CreateEventW;

        let dir =
            std::env::temp_dir().join(format!("vxapo_watcher_timeout_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: CreateEventW 无安全属性、无名字，返回句柄由本用例持有并显式关闭。
        let shutdown = unsafe { CreateEventW(None, true, false, None).unwrap() };
        // SAFETY: CreateEventW 无安全属性、无名字，返回句柄由本用例持有并显式关闭。
        let reload = unsafe { CreateEventW(None, false, false, None).unwrap() };
        let mut watcher = ConfigWatcher::new(dir.clone(), shutdown, reload);

        assert_eq!(watcher.wait_event_timeout(30), WatchEvent::Timeout);
        // SAFETY: reload 由本用例创建且有效；置位后 wait 立即返回事件。
        let _ = unsafe { SetEvent(reload) };
        assert_eq!(
            watcher.wait_event_timeout(200),
            WatchEvent::DirectoryChanged
        );

        watcher.shutdown();
        // SAFETY: shutdown 由本用例创建且唯一持有，关闭一次。
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(shutdown) };
        // SAFETY: reload 由本用例创建且唯一持有，关闭一次。
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(reload) };
        let _ = std::fs::remove_dir_all(dir);
    }
}
