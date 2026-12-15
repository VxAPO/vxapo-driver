//! object/apo/process RT 调用诊断与交错切片构造。

use crate::sys::com::apo_types::BUFFER_SILENT;

/// 记录一次 RT 调用的诊断快照：调用序号取 `last_call_idx + 1`（同一锁定周期内从 1
/// 起逐次递增），与输入/输出峰值及缓冲标志写入环形数组，同时维护锁定周期内的
/// 输出峰值高水位（Unlock 时随日志输出）。
///
/// 序号由 RT 侧自维护，不经系统时钟，记录路径只做内存读写。
///
/// `clamped` 表示本帧在过渡/旁通路径发生了帧数截断，计数记入
/// `inner.frame_count_clamped`；正常模式的截断由 `process_audio` 在截断处
/// 计 `ProcessStatistics::frame_count_clamped`，同一帧只计一次。
#[allow(clippy::too_many_arguments)]
pub(super) fn record_rt_call(
    inner: &mut crate::object::apo::inner::ApoObjectInner,
    frames: u32,
    clamped: bool,
    in_flags: u32,
    in_peak: f32,
    out_flags: u32,
    out_peak: f32,
) {
    let seq = inner.last_call_idx + 1;
    let idx = (inner.last_call_idx % inner.last_calls.len() as u64) as usize;
    inner.last_calls[idx] = (seq, frames, in_flags, in_peak, out_flags, out_peak);
    inner.last_call_idx += 1;
    if clamped {
        inner.frame_count_clamped = inner.frame_count_clamped.saturating_add(1);
    }
    if out_peak > inner.hot_out_peak {
        inner.hot_out_peak = out_peak;
        inner.hot_in_peak = in_peak;
        inner.hot_call_seq = seq;
    }
    // dirty silent buffers(BUFFER_SILENT flag with non-zero content)
    // are the root cause of the self-feedback buzz; count them for verification.
    if in_flags == BUFFER_SILENT.0 as u32 && in_peak > SILENT_DIRTY_THRESHOLD {
        inner.silent_dirty_calls = inner.silent_dirty_calls.saturating_add(1);
        inner.silent_dirty_max_in = inner.silent_dirty_max_in.max(in_peak);
    }
}

/// 脏静音缓冲判定阈值：输入峰值超过该值视为内容非零。
const SILENT_DIRTY_THRESHOLD: f32 = 1.0e-3;

/// RT 路径统一交错切片构造。
///
/// 帧数先 clamp 到 `max_frames`，再做 `saturating_mul`，杜绝“切片先于校验构造”
/// 导致的越界读写（引擎违约时以截断代替 OOB）；零长度返回空切片。
///
/// # Safety
/// `ptr` 必须指向引擎分配的、容量至少 `max_frames * ch` 的 f32 缓冲
/// （APO 连接契约：缓冲按连接描述符的 `u32MaxFrameCount` 分配）。
pub(super) unsafe fn checked_interleaved_slice<'a>(
    ptr: *const f32,
    frames: usize,
    ch: usize,
    max_frames: usize,
) -> &'a [f32] {
    let frames = frames.min(max_frames);
    let n = frames.saturating_mul(ch);
    if n == 0 {
        return &[];
    }
    // SAFETY: 调用方契约（见上）：ptr 指向容量至少 max_frames * ch 的引擎缓冲；
    // n = min(frames, max_frames) * ch 不会超出该容量。
    unsafe { std::slice::from_raw_parts(ptr, n) }
}

/// [`checked_interleaved_slice`] 的可变版本。
///
/// # Safety
/// 同 [`checked_interleaved_slice`]：`ptr` 为可写引擎缓冲，容量至少
/// `max_frames * ch`。
pub(super) unsafe fn checked_interleaved_slice_mut<'a>(
    ptr: *mut f32,
    frames: usize,
    ch: usize,
    max_frames: usize,
) -> &'a mut [f32] {
    let frames = frames.min(max_frames);
    let n = frames.saturating_mul(ch);
    if n == 0 {
        return &mut [];
    }
    // SAFETY: ptr 由调用方保证指向可写引擎缓冲，容量覆盖 n 个 f32。
    unsafe { std::slice::from_raw_parts_mut(ptr, n) }
}
