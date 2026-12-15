//! object/apo/process UnlockForProcess 实现。

use std::sync::atomic::Ordering;

use windows::core::Result;

use super::super::ApoObject_Impl;
use super::super::config::stop_watcher;
use super::super::state::ApoState;
use crate::sys::com::prelude::HRESULT;

/// `UnlockForProcess`：状态回退 + 子 APO 委托 + watcher 停止 + 过渡状态清理。
///
/// 子 APO 解锁失败不阻塞父解锁（UnlockForProcess 无重试语义）。
pub(crate) fn unlock_for_process(apo: &ApoObject_Impl) -> Result<()> {
    let unlock_start = std::time::Instant::now();

    apo.state_cell
        .transition(ApoState::Locked, ApoState::Initialized)
        .map_err(|e| windows::core::Error::from(HRESULT::from(e)))?;

    // 子 APO UnlockForProcess 委托，失败不阻塞父解锁。
    if let Some(child) = apo.child_apo.get().and_then(|c| c.as_ref()) {
        let hr = child.unlock_for_process();
        if hr.0 != 0 {
            log::warn!("child APO UnlockForProcess failed");
        }
    }

    // Stop watcher：SetEvent → join → close（stop_watcher）。先释放锁（join 可能等待）。
    drop(apo.mutex.lock().unwrap_or_else(|e| e.into_inner()));
    stop_watcher(apo);

    // 退役链 + 过渡状态由控制线程锁内统一析构。
    let mut inner = apo.mutex.lock().unwrap_or_else(|e| e.into_inner());
    inner.retired_chain = None;
    inner.outgoing_chain = None;
    inner.transition = None;
    inner.pending_reload = false;
    inner.reloading = false;
    // 指纹基线保留：Unlock 不清除 last_lock_key，
    // 同 config 的 Relock 复用现有链（保留状态），避免重协商瞬态。
    inner.startup_fade_total = 0;
    inner.startup_fade_remaining = 0;
    crate::object::apo::config::diag_append(&format!(
        "UNLOCK clsid={:?} path={} ms={} calls=[{}] hot=(out={:.4},in={:.4},call={}) silent_dirty=(calls={},max_in={:.4}) clamped=(normal={},rt={})",
        apo.clsid,
        apo.config_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        unlock_start.elapsed().as_millis(),
        inner
            .last_calls
            .iter()
            .map(|(s, f, ifl, ip, ofl, op)| format!("({s},{f},{ifl},{ip:.4},{ofl},{op:.4})"))
            .collect::<Vec<_>>()
            .join(" "),
        inner.hot_out_peak,
        inner.hot_in_peak,
        inner.hot_call_seq,
        inner.silent_dirty_calls,
        inner.silent_dirty_max_in,
        apo.process_stats
            .frame_count_clamped
            .swap(0, Ordering::Relaxed),
        inner.frame_count_clamped,
    ));
    inner.last_calls = [(0, 0, 0, 0.0, 0, 0.0); 8];
    inner.last_call_idx = 0;
    inner.hot_out_peak = 0.0;
    inner.hot_in_peak = 0.0;
    inner.hot_call_seq = 0;
    inner.silent_dirty_calls = 0;
    inner.silent_dirty_max_in = 0.0;
    inner.frame_count_clamped = 0;
    // 临时 RT 转储：控制线程落盘（实时路径零文件 I/O）。
    let rt_dump = inner.rt_dump.take();
    drop(inner);
    crate::object::apo::config::rt_dump_flush(rt_dump);
    Ok(())
}
