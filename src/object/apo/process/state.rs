//! object/apo/process 状态维护与 RT 入口壳。

use std::sync::atomic::Ordering;

use windows::core::Result;

use super::super::ApoObject_Impl;
use super::super::state::ApoState;
use crate::pipeline::dsp::math::init_audio_thread;
use crate::pipeline::realtime::contract::RtGuard;
use crate::sys::com::apo_types::{APO_CONNECTION_PROPERTY, APOERR_NOT_INITIALIZED};

/// `Reset`：正常重置，重置滤波器状态与过渡，保留配置链。
///
/// `current_chain` 保持原链：引擎在设备切换/流停止时可能先 `Reset`
/// 再继续排空最后一段音频：最后一段突然失去 EQ（负增益配置下原始信号变响），
/// 表现为 M16+ 切换走时“嗡”一声；若 `Reset` 后引擎继续 `APOProcess`，
/// 链与临时缓冲被清空还会导致直通突变/无声。
/// 实测引擎从不调用 Reset（日志 0 次），因此保持“正常重置”语义：
/// 保留链/上下文/缓冲结构，仅清滤波器状态与过渡。
pub(crate) fn reset(apo: &ApoObject_Impl) -> Result<()> {
    let mut inner = apo.mutex.lock().unwrap_or_else(|e| e.into_inner());
    inner.current_chain.reset();
    inner.outgoing_chain = None;
    inner.retired_chain = None; // 控制线程锁内统一析构
    inner.transition = None;
    inner.pending_reload = false;
    inner.reloading = false;
    // 清空配置指纹基线（重新 Lock 重新建立）。
    inner.active_spec.clear();
    // 保留 pipeline_context / current_chain / temp_buffers 结构与容量；
    // 临时缓冲清零（内容作废），结构保留（Reset 后引擎可能继续 APOProcess）。
    for b in inner.temp_buffers.iter_mut() {
        b.fill(0.0);
    }
    inner.temp_buffer_old.fill(0.0);
    inner.temp_buffer_new.fill(0.0);
    inner.startup_fade_total = 0;
    inner.startup_fade_remaining = 0;
    apo.latency_samples.store(0, Ordering::SeqCst);
    apo.latency_frames_atomic.store(0, Ordering::SeqCst);
    Ok(())
}

/// `GetLatency`：有 child → 委托 child；无 child → 返回 0。
///
/// 分区块已缩至 32 采样（≈0.67ms），隐藏延迟不会造成可闻慢放；
/// 向引擎上报延迟会导致帧协商错位/无声（实证），因此不上报。
pub(crate) fn get_latency(apo: &ApoObject_Impl) -> Result<i64> {
    if let Some(child) = apo.child_apo.get().and_then(|c| c.as_ref()) {
        return Ok(child.get_latency());
    }
    // 延迟不上报引擎（实证：上报会触发帧协商错位/播放卡住，已回退）。
    Ok(0)
}

/// `GetInputChannelCount`：仅锁定状态返回输入通道数。
pub(crate) fn get_input_channel_count(apo: &ApoObject_Impl) -> Result<u32> {
    if apo.state_cell.current() != ApoState::Locked {
        return Err(windows::core::Error::from(APOERR_NOT_INITIALIZED));
    }
    let inner = apo.mutex.lock().unwrap_or_else(|e| e.into_inner());
    Ok(inner.pipeline_context.input_channels)
}

/// `APOProcess` 壳：状态 + 指针校验，catch_unwind 包裹处理主体。
///
/// 参数校验在壳外（状态 + 指针）：panic 兜底路径依赖合法的 `pp_outputs`，
/// 若非法指针在壳内被 panic 污染，兜底访问会二次访问非法内存（不可救）。
pub(crate) fn apo_process(
    apo: &ApoObject_Impl,
    num_input: u32,
    pp_inputs: *const *const APO_CONNECTION_PROPERTY,
    num_output: u32,
    pp_outputs: *mut *mut APO_CONNECTION_PROPERTY,
) {
    // RT 线程入口：硬件 FTZ/DAZ（thread_local 幂等，重复调用零开销）。
    init_audio_thread();

    // RT 上下文守卫：本函数即实时线程入口，在此建立 RT 上下文，
    // 使 `rt_require_non_rt!` / `rt_assert_in_rt!` 在 debug 下能真正生效。
    // 任何被 RT 路径间接触达的非 RT 操作（取锁、分配、I/O）都会当场 panic，
    // 而不是留到实机上表现为爆音或死锁。release 下为空操作、零开销。
    let _rt = RtGuard::new();

    if apo.state_cell.current() != ApoState::Locked {
        return;
    }
    if num_input == 0 || num_output == 0 || pp_inputs.is_null() || pp_outputs.is_null() {
        return;
    }

    // catch_unwind 入口包裹：debug（panic="unwind"）测试态
    // 防御路径，验证「即便 panic 也不跨 FFI 传播」；release（panic="abort"）下
    // catch_unwind 为编译移除的空操作（主规范十五），panic 即确定性 abort。
    // AssertUnwindSafe：闭包持有裸指针（FFI 参数），跨包装需显式断言
    // （catch_unwind 仅需闭包内不产生未定义行为，panic 后兜底回避输入指针）。
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        apo.apo_process_inner(num_input, pp_inputs, num_output, pp_outputs)
    }));
    if result.is_err() {
        // panic 捕获：输出清零 + BUFFER_SILENT + stats.error_count++ + 日志（RT 零分配）。
        apo.apo_process_panic_fallback(num_output, pp_outputs);
    }
}

/// `CalcInputFrames`：panic 保守值 = output_frames（不多不少、不二次 load）。
///
/// 实现注：panic 分支不 load latency_frames_atomic（避免二次
/// panic）；保守策略以「不 panic + 不越界」为第一约束。
pub(crate) fn calc_input_frames(apo: &ApoObject_Impl, output_frames: u32) -> u32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        output_frames.saturating_add(apo.latency_frames_atomic.load(Ordering::Acquire))
    }))
    .unwrap_or(output_frames)
}

/// `CalcOutputFrames`：panic 保守值 = 0（可丢帧不可越界，不二次 load）。
pub(crate) fn calc_output_frames(apo: &ApoObject_Impl, input_frames: u32) -> u32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let latency = apo.latency_frames_atomic.load(Ordering::Acquire);
        input_frames.saturating_sub(latency)
    }))
    .unwrap_or(0)
}
