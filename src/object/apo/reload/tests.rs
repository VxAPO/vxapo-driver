use super::*;

use std::sync::atomic::AtomicUsize;

use windows::Win32::Foundation::{GetHandleInformation, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::ComObject;

use crate::object::apo::ApoObject;
use crate::object::vx_reg_props::CLSID_VXAPO_PRE_MIX;

/// 句柄是否仍被内核视为有效（关闭后返回错误）。
fn handle_is_valid(raw: usize) -> bool {
    let mut flags = 0u32;
    // SAFETY: GetHandleInformation 只查询句柄值，不转移所有权；调用方保证
    // 查询期间没有并发关闭。
    unsafe { GetHandleInformation(HANDLE(raw as *mut core::ffi::c_void), &mut flags) }.is_ok()
}

/// 查询并消费重载事件的置位状态（0ms 阻塞上限）。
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

/// 重载事件随 ApoObject 创建；stop_watcher 之后句柄仍有效、可继续置位；
/// 再次 start_watcher 清除残留信号；Drop 后句柄关闭一次。
#[test]
fn reload_event_survives_stop_watcher_and_closes_on_drop() {
    let (dir, cfg) = temp_config("stop_keeps_event");
    let obj = boxed_apo(&cfg);
    let raw = obj.reload_event.load(Ordering::Acquire);
    assert_ne!(raw, 0, "ApoObject::new 必须创建重载事件");
    assert!(handle_is_valid(raw), "对象存活期间重载事件有效");

    // 第一轮：启动 → 停止；stop 只关闭 shutdown 事件与线程，不触碰重载事件。
    let apo: &ApoObject_Impl = &obj;
    start_watcher(apo).unwrap();
    assert!(apo.watcher_state.lock().unwrap().thread.is_some());
    // 幂等：重复 start_watcher 直接返回，不替换线程。
    start_watcher(apo).unwrap();
    assert_eq!(apo.reload_event.load(Ordering::Acquire), raw);
    stop_watcher(apo);
    {
        let st = apo.watcher_state.lock().unwrap();
        assert!(st.thread.is_none());
        assert!(st.shutdown_event.is_none());
    }
    assert_eq!(apo.reload_event.load(Ordering::Acquire), raw);
    assert!(handle_is_valid(raw), "stop_watcher 后重载事件句柄保持有效");

    // W2/W3 场景：stop 之后 RT 侧仍可置位同一事件（不是已关闭句柄）。
    apo.signal_reload();
    assert!(
        reload_event_signaled(raw),
        "stop_watcher 后 RT 置位应到达事件"
    );
    // auto-reset 已被消费；再次 signal 仍返回置位，证明句柄持续有效。
    apo.signal_reload();
    assert!(reload_event_signaled(raw), "句柄持续有效，再次置位可到达");

    // 残留置位：再次启动时 start_watcher 先 ResetEvent 清除，再 spawn。
    apo.signal_reload();
    start_watcher(apo).unwrap();
    assert!(handle_is_valid(raw));
    assert!(
        !reload_event_signaled(raw),
        "再次启动时 ResetEvent 应清除残留置位"
    );
    stop_watcher(apo);
    // 重复 stop 幂等。
    stop_watcher(apo);
    assert_eq!(apo.reload_event.load(Ordering::Acquire), raw);

    // Drop 后：watcher 已停，重载事件关闭一次。
    drop(obj);
    assert!(!handle_is_valid(raw), "ApoObject Drop 后重载事件句柄关闭");
    let _ = std::fs::remove_dir_all(dir);
}

/// 监控目录不可用：start_watcher 降级返回 Ok，只关闭 shutdown 事件，
/// 重载事件保持有效并仍可被 RT 侧置位。
#[test]
fn start_watcher_failure_keeps_reload_event_valid() {
    let dir = std::env::temp_dir().join(format!("vxapo_reload_missing_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("config.toml");
    let obj = boxed_apo(&cfg);
    let raw = obj.reload_event.load(Ordering::Acquire);
    assert_ne!(raw, 0);

    let apo: &ApoObject_Impl = &obj;
    start_watcher(apo).expect("目录不可用按降级返回 Ok");
    {
        let st = apo.watcher_state.lock().unwrap();
        assert!(st.thread.is_none(), "降级路径不启动线程");
        assert!(st.shutdown_event.is_none(), "降级路径已释放 shutdown 事件");
    }
    assert_eq!(apo.reload_event.load(Ordering::Acquire), raw);
    assert!(handle_is_valid(raw), "降级路径保持重载事件有效");
    apo.signal_reload();
    assert!(reload_event_signaled(raw), "降级后 RT 置位仍到达事件");

    drop(obj);
    assert!(!handle_is_valid(raw));
}

/// close_reload_event 幂等：首次关闭并清零原子槽，重复调用无副作用。
#[test]
fn close_reload_event_is_idempotent() {
    let slot = AtomicUsize::new(create_reload_event());
    let raw = slot.load(Ordering::Acquire);
    assert_ne!(raw, 0);
    assert!(handle_is_valid(raw));
    close_reload_event(&slot);
    assert_eq!(slot.load(Ordering::Acquire), 0);
    assert!(!handle_is_valid(raw));
    close_reload_event(&slot);
    assert_eq!(slot.load(Ordering::Acquire), 0);
}

/// 构造失败（原子槽为 0）时 start_watcher 降级返回 Ok、不创建线程，
/// signal_reload 与关闭路径均为空操作。
#[test]
fn start_watcher_without_reload_event_degrades() {
    let (dir, cfg) = temp_config("no_reload_event");
    let obj = boxed_apo(&cfg);
    let raw = obj.reload_event.load(Ordering::Acquire);
    obj.reload_event.store(0, Ordering::Release);
    let apo: &ApoObject_Impl = &obj;
    start_watcher(apo).unwrap();
    {
        let st = apo.watcher_state.lock().unwrap();
        assert!(st.thread.is_none());
        assert!(st.shutdown_event.is_none());
    }
    apo.signal_reload();
    // 恢复对象持有的真实句柄，由 Drop 统一关闭，避免用例泄漏。
    obj.reload_event.store(raw, Ordering::Release);
    drop(obj);
    let _ = std::fs::remove_dir_all(dir);
}

/// 重载事件创建失败路径等价于槽为 0：降级且不关闭任何句柄。
#[test]
fn zero_reload_slot_closes_without_side_effect() {
    let slot = AtomicUsize::new(0);
    close_reload_event(&slot);
    assert_eq!(slot.load(Ordering::Acquire), 0);
}

/// 未显式 stop_watcher 时直接 Drop：Drop 停止并 join 运行中的 watcher，
/// 关闭 shutdown 事件与重载事件，调用线程不阻塞。
#[test]
fn drop_stops_running_watcher_and_closes_events() {
    let (dir, cfg) = temp_config("drop_stops_watcher");
    let obj = boxed_apo(&cfg);
    let raw = obj.reload_event.load(Ordering::Acquire);
    let apo: &ApoObject_Impl = &obj;
    start_watcher(apo).unwrap();
    assert!(apo.watcher_state.lock().unwrap().thread.is_some());
    assert!(handle_is_valid(raw));

    drop(obj);
    assert!(!handle_is_valid(raw), "Drop 后重载事件句柄关闭");
    let _ = std::fs::remove_dir_all(dir);
}

/// 多轮 Lock/Unlock 形状的 start/stop 循环：每周期 shutdown 事件独立创建并关闭，
/// 重载事件全程复用同一有效句柄，周期结束后的 signal 仍可置位并由下周期清除。
#[test]
fn reload_event_reused_across_watcher_cycles() {
    let (dir, cfg) = temp_config("cycles");
    let obj = boxed_apo(&cfg);
    let raw = obj.reload_event.load(Ordering::Acquire);
    let apo: &ApoObject_Impl = &obj;
    for _ in 0..4 {
        start_watcher(apo).unwrap();
        assert!(handle_is_valid(raw));
        stop_watcher(apo);
        assert!(handle_is_valid(raw));
        assert_eq!(apo.reload_event.load(Ordering::Acquire), raw);
        apo.signal_reload();
        assert!(reload_event_signaled(raw), "每个周期结束后的置位均到达事件");
    }
    drop(obj);
    assert!(!handle_is_valid(raw));
    let _ = std::fs::remove_dir_all(dir);
}
