//! object/apo/reload.rs — 配置热重载与监控线程编排

//! 配置指纹变化时重建 DSP 链（hot_reload_impl），watcher 负责目录监控与去抖
//! （start_watcher / stop_watcher）；路径解析与诊断输出仍在 config.rs。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::Result;

use crate::config::parser::ConfigParser;
use crate::config::watcher::ConfigWatcher;
use crate::pipeline::chain::Chain;
use crate::pipeline::dsp::transition::{SmoothingProvider, default_smoothing_length};
use crate::rt_require_non_rt;
use crate::sys::com::prelude::GUID;

use super::ApoObject_Impl;
use super::config::diag_append;
use super::inner::{ApoObjectInner, build_dsp_context};
use super::rtdump::rt_dump_open;

/// watcher 运行时状态（外部驱动模型）。
///
/// 两个字段都由 `ApoObject` 持有：`start_watcher` 写入，`stop_watcher_state` 取出并释放。
/// 重载请求事件句柄归属 `ApoObject`，其有效期覆盖全部 watcher 周期。
#[derive(Default)]
pub(crate) struct WatcherState {
    pub thread: Option<std::thread::JoinHandle<()>>,
    pub shutdown_event: Option<windows::Win32::Foundation::HANDLE>,
}

// SAFETY: 两个字段都是跨线程合法的值型句柄。`JoinHandle` 由 std 保证 Send/Sync；
// `HANDLE` 是 Windows 内核对象的不透明句柄值，`WaitForMultipleObjects` / `SetEvent` /
// `CloseHandle` 均可在任意线程调用。本结构经 `Mutex` 访问，`stop_watcher_state` 在
// 释放锁后关闭 shutdown 句柄；`ApoObject` 已显式断言 Send/Sync，故此处同步断言。
unsafe impl Send for WatcherState {}
// SAFETY: 字段无内部可变性，`&WatcherState` 只读共享（句柄值读取）无数据竞争。
unsafe impl Sync for WatcherState {}

/// 创建重载请求事件（auto-reset，初始 non-signaled）。
///
/// 返回句柄裸指针值；`CreateEventW` 失败时返回 0，RT 侧 `signal_reload` 跳过置位。
pub(crate) fn create_reload_event() -> usize {
    use windows::Win32::System::Threading::CreateEventW;

    // SAFETY: CreateEventW 无安全属性、无名字；返回句柄由 ApoObject 持有，并在
    // Drop 停止 watcher 后经 close_reload_event 关闭一次。
    unsafe { CreateEventW(None, false, false, None) }
        .map(|h| h.0 as usize)
        .unwrap_or_else(|e| {
            log::warn!("create_reload_event: CreateEventW failed, reload signal disabled: {e}");
            0
        })
}

/// 关闭重载请求事件：原子槽清零并关闭旧句柄，重复调用无副作用。
///
/// 返回实际关闭的句柄值；槽为空时返回 0，调用方据此确定性判断本次是否执行了关闭。
pub(crate) fn close_reload_event(slot: &AtomicUsize) -> usize {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};

    let raw = slot.swap(0, Ordering::AcqRel);
    if raw != 0 {
        // SAFETY: `raw` 是 create_reload_event 创建并存入槽的句柄；swap 取回非 0 值
        // 表示本次调用是唯一取得关闭权的执行者，且调用方已停止 watcher 线程。
        let _ = unsafe { CloseHandle(HANDLE(raw as *mut core::ffi::c_void)) };
    }
    raw
}

/// 停止 watcher 线程：取出 shutdown 事件与线程句柄，释放状态锁后按
/// SetEvent(shutdown) → join(thread) → CloseHandle(shutdown) 收尾。
///
/// 幂等：状态中没有线程时直接返回。watcher 线程只持有 clone 的 `Arc` 与事件句柄值，
/// 访问 `watcher_state` 的只有 start/stop 路径，join 期间不存在互等。
pub(crate) fn stop_watcher_state(state: &Mutex<WatcherState>) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::SetEvent;

    // 先取出退出事件与线程句柄，释放 watcher_state 锁后再执行 join。
    let (shutdown, handle) = {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        (st.shutdown_event.take(), st.thread.take())
    };

    // 1. 置位退出事件（唤醒等待中的 wait_and_handle）。
    if let Some(evt) = shutdown {
        // SAFETY: shutdown 事件由 start_watcher 创建并写入 WatcherState；take 后本函数
        // 是唯一持有者，watcher 线程只等待该句柄。
        let _ = unsafe { SetEvent(evt) };
    }

    // 2. join 线程（确保已退出）。watcher 在线程内（move 消费），线程退出时
    //    watcher Drop 关闭 notify_handle（FindCloseChangeNotification）。
    if let Some(handle) = handle {
        let _ = handle.join();
    }

    // 3. 释放退出事件句柄。
    if let Some(evt) = shutdown {
        // SAFETY: take 后本函数唯一持有 shutdown 句柄；join 已确保等待线程退出，
        // 此处关闭一次。
        let _ = unsafe { CloseHandle(evt) };
    }
}

/// 启动配置监控线程（外部驱动模型）。
///
/// 流程：读取对象持有的重载事件 → ResetEvent → CreateEventW(shutdown_event) →
/// ConfigWatcher::new(watch_dir, shutdown_event, reload_event) → spawn 线程循环
/// `wait_event` → `hot_reload_impl`（目录变化或重载请求 → 重载）。
/// 重载事件由 `ApoObject::new` 创建，watcher 周期只借用句柄，关闭由对象 Drop 执行。
/// 失败降级（watcher 未启动，仅日志）：不阻塞锁定，配置热重载失效但音频链路正常。
///
/// `#[implement]` 只暴露 `&self`（gen.rs：不向安全代码暴露所有权实例），因此用
/// `Arc<Mutex<WatcherState>>` 内部可变性；spawn 线程 clone `config_path`/
/// `mutex` 的 Arc 以 'static 生命周期传入，线程内调 `hot_reload_impl`（持 mutex 即够）。
pub(crate) fn start_watcher(apo: &ApoObject_Impl) -> Result<()> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{CreateEventW, ResetEvent};

    // 幂等：已有 watcher 线程则不重复。
    let mut st = apo.watcher_state.lock().unwrap_or_else(|e| e.into_inner());
    if st.thread.is_some() {
        return Ok(());
    }

    // 1. 重载请求事件由 ApoObject::new 创建并全程持有；watcher 周期只借用句柄。
    let raw = apo.reload_event.load(Ordering::Acquire);
    if raw == 0 {
        log::warn!("start_watcher: reload event unavailable, config hot-reload disabled");
        return Ok(());
    }
    let reload_event = HANDLE(raw as *mut core::ffi::c_void);
    // SAFETY: `raw` 为 ApoObject::new 创建的事件句柄，对象存活期间全程有效；
    // ResetEvent 清除上一周期可能残留的置位状态。
    let _ = unsafe { ResetEvent(reload_event) };

    // 2. 创建退出事件（manual-reset，初始 non-signaled），由 WatcherState 持有。
    // SAFETY: CreateEventW 无安全属性、无名字；返回句柄由 watcher_state 持有。
    let shutdown_event = unsafe { CreateEventW(None, true, false, None)? };

    // 3. 目录级监控器（不自启线程）。watch_dir = config_path 父目录。
    let config_path = apo
        .config_path
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let watch_dir = std::path::Path::new(&config_path)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::Path::new(&config_path).to_path_buf());
    let mut watcher = ConfigWatcher::new(watch_dir, shutdown_event, reload_event);
    if watcher.notify_handle().is_invalid() {
        // 目录不存在（FindFirstChangeNotificationW 失败）→ 只关闭本函数创建的退出事件。
        // SAFETY: shutdown_event 由本函数创建且尚未交给 watcher 线程，这里关闭一次。
        let _ = unsafe { CloseHandle(shutdown_event) };
        // 重载事件归 ApoObject 所有，此路径保持其有效。
        log::warn!("start_watcher: watch dir unavailable — config hot-reload disabled");
        return Ok(());
    }

    // 3. spawn 线程：wait_event → hot_reload_impl；shutdown 事件置位 → 退出。
    //    重载请求事件（auto-reset）在 RT 侧置位后唤醒本线程；transition 仍在途时
    //    进入待重载，按 250ms 节拍等待事件或超时重试，直到过渡结束或 shutdown。
    let cfg = apo.config_path.clone();
    let inner = apo.mutex.clone();
    let clsid = apo.clsid;
    // 仅诊断日志用（不 deref）：用 mutex Arc 的稳定堆地址，避免 &ApoObject 生命周期耦合。
    let obj_ptr = Arc::as_ptr(&apo.mutex) as usize;
    let handle = std::thread::spawn(move || {
        loop {
            if watcher.wait_event() == crate::config::watcher::WatchEvent::Shutdown {
                break; // shutdown 或句柄失效。
            }
            // 目录级变更或 RT 侧重载请求 → 热重载（spec 短路 + 128KB 闸门内部处理）。
            loop {
                hot_reload_impl(&cfg, &inner, clsid, obj_ptr);
                // 过渡在途：重载被记 pending，等待过渡结束（RT 推进）后重试。
                let still_pending = inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pending_reload;
                if !still_pending {
                    break;
                }
                // 待重载期间：等待重载事件、目录事件或 shutdown，最多一个节拍；
                // 超时后回到循环再做一次轻量检查，避免过渡卡住时紧密自旋。
                match watcher.wait_event_timeout(PENDING_RETRY_WAIT_MS) {
                    crate::config::watcher::WatchEvent::Shutdown => return,
                    crate::config::watcher::WatchEvent::DirectoryChanged
                    | crate::config::watcher::WatchEvent::Timeout => {}
                }
            }
        }
    });

    // 4. 记录 watcher 运行时状态（&self 可写：Arc<Mutex> 内部可变性）。
    //    watcher 已 move 进线程（循环消费）；线程退出时 watcher Drop 自动关闭
    //    notify_handle（FindCloseChangeNotification），stop 只需 SetEvent + join。
    st.shutdown_event = Some(shutdown_event);
    st.thread = Some(handle);
    Ok(())
}

/// 停止配置监控线程（外部驱动模型）。
///
/// 委托 `stop_watcher_state`：SetEvent(shutdown_event) → join(thread) →
/// CloseHandle(shutdown_event)。重载事件归 `ApoObject` 所有，此路径保持其有效。
/// 幂等：watcher 未运行时直接返回。
pub(crate) fn stop_watcher(apo: &ApoObject_Impl) {
    stop_watcher_state(&apo.watcher_state);
}

/// 热重载实现（六步）。
pub(crate) fn hot_reload_impl(
    config_path: &Arc<Mutex<String>>,
    inner: &Arc<Mutex<ApoObjectInner>>,
    clsid: GUID,
    obj_ptr: usize,
) {
    #[cfg(test)]
    HOT_RELOAD_CALLS.fetch_add(1, Ordering::Relaxed);
    // RT-safety 契约：本函数取 Mutex、做文件 I/O、分配内存，
    // **绝不允许**在实时线程上执行（会造成爆音/死锁）。它由 watcher 后台线程调用，
    // 该线程与 RT 线程并发，用 thread-local 上下文断言二者不会串。
    rt_require_non_rt!("hot_reload_impl");

    // 1. 阻塞式（短锁检查，不构建新链）。
    {
        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.transition.is_some() || guard.reloading {
            // 过渡在途：不丢弃，记 pending，由 watcher 线程在过渡结束后重试
            //（RT 侧只保留 pending 并唤醒 watcher）。
            // 若过渡对象已到终点但未被 APOProcess 清掉（实例可能未走 RT 路径），
            // 直接清掉陈旧 transition，让本次变更立即走正常解析。
            let finished = guard
                .transition
                .as_ref()
                .is_some_and(|p| p.counter() >= p.length());
            if finished {
                guard.transition = None;
            } else {
                let first_pending = mark_pending_first(&mut guard);
                let msg = format!("RELOAD pending(transition) clsid={clsid:?} obj=0x{obj_ptr:x}");
                drop(guard);
                if first_pending {
                    diag_append(&msg); // 锁外写盘（不持 inner 锁做磁盘 I/O）
                }
                return;
            }
        }
        // 决策继续解析 → 立即置位防覆盖（reloading 表示“正在解析中”），
        // 并发 watcher 事件在短锁检查看到 true 时只记 pending_reload。
        guard.reloading = true;
    }
    // RAII：任意提前返回路径（大小闸门/解析失败/spec 相同/二次过渡）都复位标志。
    let _reloading_clear = ReloadingClear { inner };

    // 2. 锁外解析（不持有 mutex）：大小闸门在 parse_file_with_spec 内统一执行。
    let config_path = config_path
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    // 3. parse_file_with_spec 双返回（滤波器列表 + spec 指纹）。
    let current_ctx = {
        inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pipeline_context
            .clone()
    };
    let dsp_ctx = build_dsp_context(&current_ctx);
    let parser = ConfigParser::new();
    let (filters, new_spec) = match parser.parse_file_with_spec(&config_path, &dsp_ctx) {
        Ok(r) => r,
        Err(e) => {
            log::warn!("hot_reload: config parse failed — keeping old chain");
            clear_pending_reload(inner);
            diag_append(&format!("RELOAD parse-fail clsid={clsid:?} err={e}"));
            return;
        }
    };

    // 4. spec 指纹短路（短锁内比较，避免与交换的 TOCTOU）。
    let same = {
        let guard = inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_spec.len() == new_spec.len()
            && guard.active_spec.iter().zip(&new_spec).all(|(a, b)| a == b)
    };
    if same {
        clear_pending_reload(inner);
        log::debug!("hot_reload: config unchanged — skip");
        diag_append(&format!("RELOAD spec-same clsid={clsid:?}"));
        return;
    }

    // 5. 锁内构建 + 交换。构建成功即更新 active_spec（与 current_chain 同步）。
    let spec_len = new_spec.len();
    let mut new_chain = Chain::new();
    for f in filters {
        if new_chain.add_filter(f).is_err() {
            log::warn!("hot_reload: add_filter failed — keeping old chain");
            clear_pending_reload(inner);
            return;
        }
    }
    // DSP 依赖 initialize 预计算系数/状态（GraphicEQ/PEQ/IIR/Delay/Convolution）。
    new_chain.initialize(dsp_ctx.sample_rate, &dsp_ctx.channel_names);

    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
    if guard.transition.is_some() {
        guard.pending_reload = true;
        return;
    }
    let old = std::mem::replace(&mut guard.current_chain, Box::new(new_chain));
    guard.outgoing_chain = Some(old);
    guard.pending_reload = false;
    guard.reloading = false;
    // 热重载后同步复用键（config_path + 文件指纹 + 采样率 + 通道），
    // 下次 Relock 直接复用热重载后的链。
    let (cfg_mtime, cfg_size) = crate::object::apo::lock_key::config_stamp(&config_path);
    guard.last_lock_key = Some((
        config_path.clone(),
        cfg_mtime,
        cfg_size,
        dsp_ctx.sample_rate,
        dsp_ctx.channel_names.clone(),
    ));
    guard.active_spec = new_spec;
    let filter_count = guard.current_chain.filter_count();
    // 临时 RT 转储（诊断）：热重载应用含滤波器的新链时也开启采集，
    // 用户“播放中加 PEQ”的电流现场发生在 hot reload 路径，Lock 时未必命中。
    if filter_count > 0 && guard.rt_dump.is_none() {
        guard.rt_dump = rt_dump_open(guard.pipeline_context.sample_rate);
    }
    let length = default_smoothing_length(guard.pipeline_context.sample_rate);
    let mut sm = SmoothingProvider::new(length);
    sm.begin();
    guard.transition = Some(sm);
    drop(guard);
    // 锁外写盘。
    diag_append(&format!(
        "RELOAD applied clsid={clsid:?} path={config_path} filters={filter_count} spec={spec_len}"
    ));
}

/// 待重载节拍（毫秒）：过渡未结束时 watcher 线程的等待上限，超时后重试一次，
/// 上限约 4 次/秒；过渡结束或 shutdown 由事件立即唤醒。
const PENDING_RETRY_WAIT_MS: u32 = 250;

/// 置位待重载并返回本次是否为从「无待重载」到「有待重载」的首次置位。
/// 仅在首次置位时写 pending 诊断日志，避免卡住时日志刷屏。
fn mark_pending_first(guard: &mut ApoObjectInner) -> bool {
    let first = !guard.pending_reload;
    guard.pending_reload = true;
    first
}

/// 提前返回（解析失败/规格未变/add_filter 失败）时清掉待重载标记，
/// 避免 watcher 线程按 250ms 节拍无限重试同一份无变化配置。
fn clear_pending_reload(inner: &Arc<Mutex<ApoObjectInner>>) {
    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
    guard.pending_reload = false;
}

/// 测试计数：hot_reload_impl 被调用的次数（验证待重载期间的重试节拍）。
#[cfg(test)]
static HOT_RELOAD_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// RAII 清位：`reloading` 表示“正在解析中”，任意提前返回路径
/// （大小闸门/解析失败/spec 相同/add_filter 失败/二次过渡）都必须复位，
/// 防止后续重载被自己拦截。
struct ReloadingClear<'a> {
    inner: &'a Arc<Mutex<ApoObjectInner>>,
}

impl Drop for ReloadingClear<'_> {
    fn drop(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reloading = false;
    }
}

#[cfg(test)]
mod tests;
