use super::*;

use std::sync::atomic::AtomicUsize;

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::ComObject;

use crate::object::apo::ApoObject;
use crate::object::vx_reg_props::CLSID_VXAPO_PRE_MIX;

/// 串行化会改变/读取 `HOT_RELOAD_CALLS` 的用例，避免并行计数互相污染。
static RELOAD_CALL_COUNT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 查询并消费本用例自有重载事件的置位状态（0ms 阻塞上限）。
/// 句柄值由该用例的对象创建并独占至 Drop，进程内无其他使用者。
fn reload_event_signaled(raw: usize) -> bool {
    // SAFETY: raw 为调用方持有且仍有效的 auto-reset 事件句柄；0ms 等待只查询状态并复位。
    let state = unsafe { WaitForSingleObject(HANDLE(raw as *mut core::ffi::c_void), 0) };
    state == WAIT_OBJECT_0
}

/// 在独立临时目录写一份空配置，返回 config.toml 路径与目录。
fn temp_config(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "vxapo_reload_lifecycle_{}_{}",
        std::process::id(),
        label
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("config.toml");
    std::fs::write(&cfg, "# empty config for watcher lifecycle test\n").unwrap();
    (dir, cfg)
}

/// 用 ComObject 构造真实 ApoObject，经 Deref 得到 `&ApoObject_Impl` 驱动 start/stop。
fn boxed_apo(config_path: &std::path::Path) -> ComObject<ApoObject> {
    let obj = ComObject::new(ApoObject::new(CLSID_VXAPO_PRE_MIX));
    *obj.config_path.lock().unwrap() = config_path.display().to_string();
    obj
}

/// 重载事件随 ApoObject 创建；stop_watcher 之后句柄仍可用、可继续置位；
/// 重复 stop 幂等；Drop 使关闭计数恰好增加 1。
#[test]
fn reload_event_survives_stop_watcher_and_closes_on_drop() {
    let (dir, cfg) = temp_config("stop_keeps_event");
    let obj = boxed_apo(&cfg);
    let closes = obj.reload_event_closes.clone();
    assert_ne!(
        obj.reload_event.load(Ordering::Acquire),
        0,
        "ApoObject::new 必须创建重载事件"
    );
    assert_eq!(closes.load(Ordering::Acquire), 0);

    // 第一轮：启动 → 停止；stop 只关闭 shutdown 事件与线程，不触碰重载事件。
    let apo: &ApoObject_Impl = &obj;
    start_watcher(apo).unwrap();
    assert!(apo.watcher_state.lock().unwrap().thread.is_some());
    // 幂等：重复 start_watcher 直接返回，不替换线程。
    start_watcher(apo).unwrap();
    stop_watcher(apo);
    {
        let st = apo.watcher_state.lock().unwrap();
        assert!(st.thread.is_none());
        assert!(st.shutdown_event.is_none());
    }
    let raw = apo.reload_event.load(Ordering::Acquire);
    assert_ne!(raw, 0);
    assert_eq!(closes.load(Ordering::Acquire), 0);

    // 事件在停止 watcher 后仍可由 RT 侧置位并到达（句柄未被周期关闭）。
    apo.signal_reload();
    assert!(
        reload_event_signaled(raw),
        "stop_watcher 后 RT 置位应到达事件"
    );
    // auto-reset 已被消费；再次 signal 仍返回置位，证明句柄持续可用。
    apo.signal_reload();
    assert!(reload_event_signaled(raw), "句柄持续有效，再次置位可到达");

    // 残留置位：先置位事件，再启动下一周期；start_watcher 先 ResetEvent 清除，
    // 再创建 watcher；停止后事件保持 non-signaled。
    apo.signal_reload();
    start_watcher(apo).unwrap();
    stop_watcher(apo);
    assert!(
        !reload_event_signaled(raw),
        "再次启动时 ResetEvent 应清除残留置位"
    );
    assert_eq!(apo.reload_event.load(Ordering::Acquire), raw);
    assert_eq!(closes.load(Ordering::Acquire), 0);
    // 重复 stop 幂等。
    stop_watcher(apo);
    assert_eq!(apo.reload_event.load(Ordering::Acquire), raw);
    assert_eq!(closes.load(Ordering::Acquire), 0);

    // Drop 后：watcher 已停，重载事件关闭一次，关闭计数恰好为 1。
    drop(obj);
    assert_eq!(
        closes.load(Ordering::Acquire),
        1,
        "ApoObject Drop 必须关闭重载事件恰好一次"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// 监控目录不可用：start_watcher 降级返回 Ok，只关闭 shutdown 事件，
/// 重载事件保持可用并仍可被 RT 侧置位；Drop 时关闭一次。
#[test]
fn start_watcher_failure_keeps_reload_event_valid() {
    let dir = std::env::temp_dir().join(format!("vxapo_reload_missing_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("config.toml");
    let obj = boxed_apo(&cfg);
    let raw = obj.reload_event.load(Ordering::Acquire);
    let closes = obj.reload_event_closes.clone();
    assert_ne!(raw, 0);
    assert_eq!(closes.load(Ordering::Acquire), 0);
    let apo: &ApoObject_Impl = &obj;
    start_watcher(apo).expect("目录不可用按降级返回 Ok");
    {
        let st = apo.watcher_state.lock().unwrap();
        assert!(st.thread.is_none(), "降级路径不启动线程");
        assert!(st.shutdown_event.is_none(), "降级路径已释放 shutdown 事件");
    }
    assert_eq!(apo.reload_event.load(Ordering::Acquire), raw);
    assert_eq!(
        closes.load(Ordering::Acquire),
        0,
        "降级路径保持重载事件所有权，不关闭"
    );
    apo.signal_reload();
    assert!(reload_event_signaled(raw), "降级后 RT 置位仍到达事件");

    drop(obj);
    assert_eq!(
        closes.load(Ordering::Acquire),
        1,
        "对象 Drop 关闭重载事件恰好一次"
    );
}

/// close_reload_event 幂等：首次关闭返回旧句柄并清零原子槽，
/// 重复调用返回 0 且关闭计数不增加。
#[test]
fn close_reload_event_is_idempotent() {
    let slot = AtomicUsize::new(create_reload_event());
    let raw = slot.load(Ordering::Acquire);
    assert_ne!(raw, 0);
    assert_eq!(
        close_reload_event(&slot),
        raw,
        "首次调用实际关闭并发回旧句柄"
    );
    assert_eq!(slot.load(Ordering::Acquire), 0);
    assert_eq!(close_reload_event(&slot), 0, "重复调用不产生第二次关闭");
    assert_eq!(slot.load(Ordering::Acquire), 0);
}

/// 构造失败（原子槽为 0）时 start_watcher 降级返回 Ok、不创建线程，
/// signal_reload 与关闭路径均为空操作；恢复对象真实句柄后 Drop 关闭一次。
#[test]
fn start_watcher_without_reload_event_degrades() {
    let (dir, cfg) = temp_config("no_reload_event");
    let obj = boxed_apo(&cfg);
    let raw = obj.reload_event.load(Ordering::Acquire);
    let closes = obj.reload_event_closes.clone();
    obj.reload_event.store(0, Ordering::Release);
    let apo: &ApoObject_Impl = &obj;
    start_watcher(apo).unwrap();
    {
        let st = apo.watcher_state.lock().unwrap();
        assert!(st.thread.is_none());
        assert!(st.shutdown_event.is_none());
    }
    apo.signal_reload();
    assert_eq!(closes.load(Ordering::Acquire), 0);
    // 恢复对象持有的真实句柄，由 Drop 统一关闭，避免用例泄漏。
    obj.reload_event.store(raw, Ordering::Release);
    drop(obj);
    assert_eq!(closes.load(Ordering::Acquire), 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// 重载事件创建失败路径等价于槽为 0：close_reload_event 返回 0，关闭计数不增加。
#[test]
fn zero_reload_slot_closes_without_side_effect() {
    let slot = AtomicUsize::new(0);
    assert_eq!(close_reload_event(&slot), 0);
    assert_eq!(slot.load(Ordering::Acquire), 0);
}

/// 未显式 stop_watcher 时直接 Drop：Drop 停止并 join 运行中的 watcher，
/// take 清空状态并关闭重载事件恰好一次，调用线程不阻塞。
#[test]
fn drop_stops_running_watcher_and_closes_events() {
    let (dir, cfg) = temp_config("drop_stops_watcher");
    let obj = boxed_apo(&cfg);
    let closes = obj.reload_event_closes.clone();
    let watcher = obj.watcher_state.clone();
    let apo: &ApoObject_Impl = &obj;
    start_watcher(apo).unwrap();
    assert!(watcher.lock().unwrap().thread.is_some());
    assert_ne!(apo.reload_event.load(Ordering::Acquire), 0);
    assert_eq!(closes.load(Ordering::Acquire), 0);

    drop(obj);
    assert_eq!(
        closes.load(Ordering::Acquire),
        1,
        "Drop 关闭重载事件恰好一次"
    );
    {
        let st = watcher.lock().unwrap();
        assert!(st.thread.is_none(), "Drop 已 take 并 join watcher 线程");
        assert!(st.shutdown_event.is_none(), "Drop 已关闭 shutdown 事件");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// 多轮 Lock/Unlock 形状的 start/stop 循环：每周期 shutdown 事件独立创建并关闭，
/// 重载事件全程复用同一句柄且不关闭；周期结束后的 signal 到达事件，下周期清除；
/// Drop 时关闭一次。
#[test]
fn reload_event_reused_across_watcher_cycles() {
    let (dir, cfg) = temp_config("cycles");
    let obj = boxed_apo(&cfg);
    let raw = obj.reload_event.load(Ordering::Acquire);
    let closes = obj.reload_event_closes.clone();
    let watcher = obj.watcher_state.clone();
    let apo: &ApoObject_Impl = &obj;
    for _ in 0..4 {
        start_watcher(apo).unwrap();
        stop_watcher(apo);
        assert_eq!(apo.reload_event.load(Ordering::Acquire), raw);
        assert_eq!(
            closes.load(Ordering::Acquire),
            0,
            "每周期结束不关闭重载事件"
        );
        apo.signal_reload();
        assert!(reload_event_signaled(raw), "每个周期结束后的置位均到达事件");
    }
    drop(obj);
    assert_eq!(
        closes.load(Ordering::Acquire),
        1,
        "Drop 关闭重载事件恰好一次"
    );
    {
        let st = watcher.lock().unwrap();
        assert!(st.thread.is_none());
        assert!(st.shutdown_event.is_none());
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// 过渡卡住时（pending_reload=true 且 transition 未结束），watcher 线程按节拍重试，
/// 约 1 秒内调用 hot_reload_impl 次数有界（节拍 250ms → <=8 次，而非空转的约 60 次）。
#[test]
fn pending_watcher_retries_are_throttled() {
    use crate::pipeline::dsp::transition::SmoothingProvider;
    use std::sync::atomic::Ordering;

    let _serial = RELOAD_CALL_COUNT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (dir, cfg) = temp_config("pending_throttle");
    let obj = boxed_apo(&cfg);
    let apo: &ApoObject_Impl = &obj;
    start_watcher(apo).unwrap();
    // 注入未结束的过渡并置 pending，再用重载事件唤醒 watcher；
    // 事件先于 wait_event 置位也会被立即观察到，不依赖目录事件时序。
    {
        let mut inner = apo.mutex.lock().unwrap();
        let mut sm = SmoothingProvider::new(480);
        sm.begin();
        inner.transition = Some(sm);
        inner.pending_reload = true;
    }
    apo.signal_reload();
    for _ in 0..100 {
        if apo.mutex.lock().unwrap().pending_reload {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let before = HOT_RELOAD_CALLS.load(Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_millis(1000));
    let calls = HOT_RELOAD_CALLS.load(Ordering::Relaxed) - before;
    stop_watcher(apo);
    assert!(
        (1..=8).contains(&calls),
        "待重载节拍内 1 秒调用 hot_reload 应为 1..=8 次，实测 {calls}"
    );
    {
        let mut inner = apo.mutex.lock().unwrap();
        inner.transition = None;
        inner.pending_reload = false;
    }
    drop(obj);
    let _ = std::fs::remove_dir_all(dir);
}

/// 解析失败/规格未变的提前返回会清掉 pending_reload，
/// 避免 watcher 线程对同一份未变化/损坏配置 4 次/秒无限重试。
#[test]
fn terminal_reload_outcomes_clear_pending_flag() {
    let _serial = RELOAD_CALL_COUNT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (dir, cfg) = temp_config("clear_pending");
    let obj = boxed_apo(&cfg);
    obj.mutex.lock().unwrap().pending_reload = true;
    hot_reload_impl(&obj.config_path, &obj.mutex, obj.clsid, 0);
    assert!(
        !obj.mutex.lock().unwrap().pending_reload,
        "spec 未变化时应清掉 pending_reload"
    );

    std::fs::write(&cfg, "this is not valid toml [[[").unwrap();
    obj.mutex.lock().unwrap().pending_reload = true;
    hot_reload_impl(&obj.config_path, &obj.mutex, obj.clsid, 0);
    assert!(
        !obj.mutex.lock().unwrap().pending_reload,
        "解析失败时应清掉 pending_reload"
    );

    drop(obj);
    let _ = std::fs::remove_dir_all(dir);
}
