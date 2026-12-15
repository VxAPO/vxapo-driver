//! pipeline/process.rs — APOProcess 调度 + 桥接函数 + 错误策略

use std::sync::atomic::{AtomicU32, Ordering};

use crate::pipeline::buffer::{BufferAction, BufferInfo, evaluate_buffer};
use crate::pipeline::chain::Chain;
use crate::pipeline::interleave::{deinterleave_into, interleave_from_guarded};
use crate::sys::com::apo_types::{APO_CONNECTION_PROPERTY, BUFFER_SILENT, BUFFER_VALID};
use crate::utils::vx_error::Result;

/// 错误恢复策略。
#[derive(Copy, Clone)]
pub enum ErrorPolicy {
    /// 链处理失败时直通（仅当输入有效时安全）。
    Bypass,
    /// 链处理失败时静音。生产默认 Bypass，测试覆盖静音分支。
    #[cfg_attr(not(test), allow(dead_code))]
    Silence,
}

/// 处理参数。
pub struct ProcessParams {
    pub input_channels: u32,
    pub output_channels: u32,
    #[allow(dead_code)] // 生产路径不读，测试断言采样率传递
    pub sample_rate: u32,
    pub max_frame_count: usize,
    pub valid_frame_count: usize,
    pub error_policy: ErrorPolicy,
    pub allow_silent_buffer: bool,
}

/// 处理统计（RT 安全原子计数）。
pub struct ProcessStatistics {
    pub error_count: AtomicU32,
    /// 引擎给出 `u32ValidFrameCount > max_frame_count` 的调用次数（截断发生处计数）。
    pub frame_count_clamped: AtomicU32,
}

impl ProcessStatistics {
    pub fn new() -> Self {
        Self {
            error_count: AtomicU32::new(0),
            frame_count_clamped: AtomicU32::new(0),
        }
    }
}

impl Default for ProcessStatistics {
    fn default() -> Self {
        Self::new()
    }
}

/// 覆盖式旁路复制：`dst[i] = src[i]`（memmove 语义，允许 in-place 重叠）+ 尾部清零。
///
/// 三处兜底共用（错误恢复 / 缓冲不就绪 / 过渡旁通）：输入输出可能是同一块
/// in-place 缓冲，`copy_from_slice` 在重叠时是 UB；`ptr::copy` 允许任意重叠。
pub(crate) fn bypass_copy(src: &[f32], dst: &mut [f32]) {
    // SAFETY: src 与 dst 分别来自有效切片，长度覆盖 copy_len；
    // ptr::copy 按 memmove 语义处理重叠区间。
    unsafe {
        bypass_copy_raw(src.as_ptr(), dst.as_mut_ptr(), src.len(), dst.len());
    }
}

/// 裸指针版覆盖式旁路复制：从 `src` 复制 `min(src_len, dst_len)` 个元素到 `dst`，
/// 其余 `dst` 尾部清零。memmove 语义，输入输出可指向同一块缓冲。
///
/// # Safety
/// `src` 可读至少 `src_len` 个 f32，`dst` 可写至少 `dst_len` 个 f32；
/// 两者重叠时由 `ptr::copy` 按 memmove 语义处理。
pub(crate) unsafe fn bypass_copy_raw(
    src: *const f32,
    dst: *mut f32,
    src_len: usize,
    dst_len: usize,
) {
    let copy_len = src_len.min(dst_len);
    // SAFETY: 调用方契约保证 src 可读 src_len、dst 可写 dst_len；
    // ptr::copy 处理重叠，write_bytes 只写 copy_len 之后的尾部。
    unsafe {
        std::ptr::copy(src, dst, copy_len);
        if dst_len > copy_len {
            std::ptr::write_bytes(dst.add(copy_len), 0, dst_len - copy_len);
        }
    }
}

/// 统一错误恢复：链处理失败时按策略恢复输出。
///
/// 裸指针接口供 in-place 场景使用，输入与输出可重叠。
///
/// # Safety
/// `input` 可读至少 `input_len` 个 f32，`output` 可写至少 `output_len` 个 f32；
/// 两者重叠时 Bypass 分支由 `bypass_copy_raw` 按 memmove 语义处理。
pub unsafe fn apply_error_policy_raw(
    result: Result<()>,
    input: *const f32,
    input_len: usize,
    output: *mut f32,
    output_len: usize,
    policy: ErrorPolicy,
    stats: &ProcessStatistics,
) {
    match result {
        Ok(()) => {}
        Err(_) => {
            stats.error_count.fetch_add(1, Ordering::Relaxed);
            match policy {
                // SAFETY: 调用方契约保证 input/output 容量覆盖各自长度，
                // bypass_copy_raw 按 memmove 语义处理重叠区间。
                ErrorPolicy::Bypass => unsafe {
                    bypass_copy_raw(input, output, input_len, output_len);
                },
                ErrorPolicy::Silence => {
                    // SAFETY: 调用方契约保证 output 可写至少 output_len 个 f32。
                    unsafe {
                        std::ptr::write_bytes(output, 0, output_len);
                    }
                }
            }
        }
    }
}

/// 对单个 Chain 执行完整的交织→去交织→处理→交织流程。
///
/// `in_channels` 与 `out_channels` 分开给出：过渡路径的端点可能 in != out，
/// 输入按 `in_channels` 去交织，输出按 `out_channels` 交织；`out_channels > in_channels`
/// 时后通道清零，mono → 多声道时第 1 路复制第 0 路（与 `process_audio` 同一扩展规则）。
pub fn process_chain_interleaved(
    chain: &mut Chain,
    input: &[f32],
    output: &mut [f32],
    in_channels: usize,
    out_channels: usize,
    frame_count: usize,
    temp: &mut [Vec<f32>],
) -> Result<()> {
    // 防御：过渡路径可能收到超过平面缓冲容量的帧数，
    // 直接旁通而不是 panic，避免 audiodg 崩溃/连锁静音。
    let io_ok = frame_count
        .checked_mul(in_channels)
        .is_some_and(|n| n <= input.len())
        && frame_count
            .checked_mul(out_channels)
            .is_some_and(|n| n <= output.len());
    let temp_ok = temp.len() >= in_channels
        && temp[..in_channels].iter().all(|b| b.len() >= frame_count)
        && temp.len() >= out_channels
        && temp[..out_channels].iter().all(|b| b.len() >= frame_count);
    if !(io_ok && temp_ok) {
        bypass_copy(input, output);
        return Ok(());
    }
    deinterleave_into(input, temp, in_channels, frame_count);
    // 输出通道扩展：后通道清零 + mono 上混（与 process_audio 的 Step 3 一致）。
    for ch in temp.iter_mut().take(out_channels).skip(in_channels) {
        ch[..frame_count].fill(0.0);
    }
    if in_channels == 1 && out_channels >= 2 {
        let (first, rest) = temp.split_at_mut(1);
        rest[0][..frame_count].copy_from_slice(&first[0][..frame_count]);
    }
    chain.process(&mut temp[..out_channels], frame_count)?;
    interleave_from_guarded(&temp[..out_channels], output, out_channels, frame_count);
    Ok(())
}

/// 正常模式的完整处理流程。
///
/// 输入先按 `in_ch` 复制到 `temp_buffers` 平面缓冲并释放输入借用，之后才建输出 `&mut` 切片，
/// 因此 in-place 场景（输入输出指向同一块缓冲）不存在共享与独占引用并存。
pub fn process_audio(
    input_props: &[APO_CONNECTION_PROPERTY],
    output_props: &mut [APO_CONNECTION_PROPERTY],
    params: &ProcessParams,
    chain: &mut Chain,
    stats: &ProcessStatistics,
    temp_buffers: &mut [Vec<f32>],
) -> Result<()> {
    let in_ch = params.input_channels as usize;
    let out_ch = params.output_channels as usize;
    // 引擎违约给出超过 max_frame_count 的帧数时以截断代替越界：
    // frames 同时作为 BufferInfo 的帧数上限，切片与清零长度都按它截断。
    let frames = params.valid_frame_count.min(params.max_frame_count);
    if params.valid_frame_count > params.max_frame_count {
        stats.frame_count_clamped.fetch_add(1, Ordering::Relaxed);
    }

    for (input_prop, output_prop) in input_props.iter().zip(output_props.iter_mut()) {
        let input_info = BufferInfo::from_prop(input_prop, in_ch, frames);
        let mut output_info = BufferInfo::from_prop_mut(output_prop, out_ch, frames);

        // Step 1: evaluate_buffer
        let (action, _) = evaluate_buffer(input_prop.u32BufferFlags, params.allow_silent_buffer);
        match action {
            BufferAction::Skip | BufferAction::Silent => {
                output_info.zero();
                output_prop.u32BufferFlags = BUFFER_SILENT;
                // EAPO:482 对齐：所有输出路径必须设置帧数（含静音/无效分支）。
                output_prop.u32ValidFrameCount = frames as u32;
                continue;
            }
            BufferAction::Process => {}
        }

        // BUFFER_SILENT 标志是权威的："内容无效，勿读"。
        // 引擎（如浏览器音效菜单切换）会复用上一帧缓冲，SILENT 标志下里面
        // 残留的可能是我们自己上一帧的输出；若按有效数据处理会形成
        // “输出→下一帧输入”的自我反馈爆音（日志实证 in_peak≈30 @ in_flags=2）。
        let input_silent = input_prop.u32BufferFlags == BUFFER_SILENT;
        // 输入与输出的借用不同时存活：输入仅在去交织步骤内借用，输出 `&mut`
        // 在 DSP 与交织步骤才构造。in-place 场景两者指向同一块缓冲，
        // 不会出现共享引用与独占引用并存。
        let input_ptr = input_info.ptr;
        let input_len = input_info.total_samples();
        let output_ptr = output_info.ptr;
        let output_len = output_info.total_samples();

        // 防御（多流崩溃根因）：引擎传入的帧数偶尔会超过按
        // max_frame_count 分配的临时缓冲。此时直通而非 panic，避免 audiodg 崩溃。
        let input_ok = frames.checked_mul(in_ch).is_some_and(|n| n <= input_len);
        let output_ok = frames.checked_mul(out_ch).is_some_and(|n| n <= output_len);
        let deinterleave_ready = temp_buffers.len() >= in_ch
            && temp_buffers[..in_ch].iter().all(|b| b.len() >= frames)
            && input_ok
            && output_ok;
        if !deinterleave_ready {
            let copy_len = input_len.min(output_len);
            // SAFETY: input_info / output_info 的 total_samples() 不超过各自引擎缓冲容量，
            // 两者可重叠，bypass_copy_raw 按 memmove 语义处理。
            unsafe {
                apply_error_policy_raw(
                    Err(crate::utils::vx_error::VxApoError::internal(
                        "temp buffer smaller than valid frame count",
                    )),
                    input_ptr,
                    input_len,
                    output_ptr,
                    output_len,
                    ErrorPolicy::Bypass,
                    stats,
                );
            }
            output_prop.u32BufferFlags = BUFFER_VALID;
            // 帧数须如实上报：输出缓冲装不下 frames 时，只报实际写入的帧数。
            output_prop.u32ValidFrameCount = (copy_len / out_ch.max(1)) as u32;
            continue;
        }

        // Step 2: 交织 → 去交织（SILENT 输入按全零处理，绝不读取残留内容）
        if input_silent {
            for ch in temp_buffers[..in_ch].iter_mut() {
                ch[..frames].fill(0.0);
            }
        } else {
            // SAFETY: BufferInfo 由引擎传来的 APO_CONNECTION_PROPERTY 构造，
            // pBuffer 按 u32MaxFrameCount 分配（APO 契约），BufferInfo 已把帧数
            // 截断到 frames <= max_frame_count，total_samples() 不超过引擎缓冲容量。
            let input_slice = unsafe { input_info.as_slice() };
            deinterleave_into(input_slice, &mut temp_buffers[..in_ch], in_ch, frames);
        }

        // Step 3: 输出通道扩展（后通道清零 + mono 上混）
        if out_ch > in_ch {
            for ch in in_ch..out_ch.min(temp_buffers.len()) {
                temp_buffers[ch][..frames].fill(0.0);
            }
        }
        if in_ch == 1 && out_ch >= 2 {
            // mono → 立体声上混：第 0 路复制到第 1 路（两路为独立分配，无别名）。
            let (first, rest) = temp_buffers.split_at_mut(1);
            rest[0][..frames].copy_from_slice(&first[0][..frames]);
        }

        // Step 4: DSP 处理（先取长度避免借用冲突）
        let active_ch = out_ch.min(temp_buffers.len());

        // 空链快路径：去交织缓冲原样即输出，跳过链遍历。
        let result = if chain.is_empty() {
            // 空链：temp_buffers 已是输入（deinterleave 写入），无操作即通过。
            Ok(())
        } else {
            // 用 RT 编译期见证标记此路径为实时处理。
            let _rt = crate::pipeline::realtime::contract::RealtimeContext::new();
            chain.process(&mut temp_buffers[..active_ch], frames)
        };

        // SAFETY: output_info 的 total_samples() 不超过输出缓冲容量，
        // &mut output_info 保证独占访问；输入借用在上方使用完毕后已释放。
        let output_slice = unsafe { output_info.as_slice_mut() };

        // Step 5: 错误恢复
        if result.is_err() {
            // SAFETY: 输入与输出的 total_samples() 不超过各自引擎缓冲容量，
            // 两者可重叠，bypass_copy_raw 按 memmove 语义处理。
            unsafe {
                apply_error_policy_raw(
                    result,
                    input_ptr,
                    input_len,
                    output_ptr,
                    output_len,
                    params.error_policy,
                    stats,
                );
            }
            output_prop.u32BufferFlags = match params.error_policy {
                ErrorPolicy::Bypass => BUFFER_VALID,
                ErrorPolicy::Silence => BUFFER_SILENT,
            };
            output_prop.u32ValidFrameCount = frames as u32;
            continue;
        }

        // Step 6: 去交织 → 交织
        interleave_from_guarded(
            &temp_buffers[..out_ch.min(temp_buffers.len())],
            output_slice,
            out_ch.min(temp_buffers.len()),
            frames,
        );
        if input_silent {
            // 引擎声明静音：输出必须为静音（链状态照常更新，但内容不落到输出）。
            output_slice.fill(0.0);
            output_prop.u32BufferFlags = BUFFER_SILENT;
        } else {
            output_prop.u32BufferFlags = BUFFER_VALID;
        }
        // EAPO:482 对齐：显式设置输出帧数（APO 契约要求 APO 写回），
        // 缺失 → 引擎判输出无效 → 完全无声（实测 audiodg 加载但无声根因）。
        output_prop.u32ValidFrameCount = frames as u32;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::com::apo_types::BUFFER_INVALID;

    #[test]
    fn error_policy_bypass_copies_input() {
        let stats = ProcessStatistics::new();
        let input = [1.0f32, 2.0, 3.0, 4.0];
        let mut out = [0.0f32; 4];
        let result: Result<()> = Err(crate::utils::vx_error::VxApoError::internal("test"));
        // SAFETY: input 与 out 为不同分配、长度均为 4，裸指针接口只读写 4 个元素。
        unsafe {
            apply_error_policy_raw(
                result,
                input.as_ptr(),
                input.len(),
                out.as_mut_ptr(),
                out.len(),
                ErrorPolicy::Bypass,
                &stats,
            );
        }
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(stats.error_count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn error_policy_silence_zeroes() {
        let stats = ProcessStatistics::new();
        let input = [9.0f32; 4];
        let mut out = [1.0f32; 4];
        let result: Result<()> = Err(crate::utils::vx_error::VxApoError::internal("test"));
        // SAFETY: input 与 out 为不同分配、长度均为 4，Silence 分支只清零 out。
        unsafe {
            apply_error_policy_raw(
                result,
                input.as_ptr(),
                input.len(),
                out.as_mut_ptr(),
                out.len(),
                ErrorPolicy::Silence,
                &stats,
            );
        }
        assert_eq!(out, [0.0; 4]);
    }

    #[test]
    fn process_chain_interleaved_passthrough() {
        let mut chain = Chain::new();
        let input = vec![1.0, 2.0, 3.0, 4.0];
        let mut output = vec![0.0; 4];
        let mut temp = vec![vec![0.0; 4]; 2];
        process_chain_interleaved(&mut chain, &input, &mut output, 2, 2, 2, &mut temp).unwrap();
        assert_eq!(input, output);
    }

    /// 过渡路径 in_ch != out_ch：按 in_ch 去交织、按 out_ch 交织，
    /// 后通道清零且 mono 上混复制到第 1 路。
    #[test]
    fn process_chain_interleaved_channel_expansion() {
        let mut chain = Chain::new();
        // 2 帧 2 声道：帧 0 = (1,2)，帧 1 = (3,4)。
        let input = vec![1.0, 2.0, 3.0, 4.0];
        let mut output = vec![9.0; 12];
        let mut temp = vec![vec![0.0; 2]; 6];
        process_chain_interleaved(&mut chain, &input, &mut output, 2, 6, 2, &mut temp).unwrap();
        assert_eq!(
            output,
            vec![1.0, 2.0, 0.0, 0.0, 0.0, 0.0, 3.0, 4.0, 0.0, 0.0, 0.0, 0.0]
        );

        // mono → 6 声道：第 1 路复制第 0 路。
        let input = vec![1.0, 2.0];
        let mut output = vec![9.0; 12];
        let mut temp = vec![vec![0.0; 2]; 6];
        process_chain_interleaved(&mut chain, &input, &mut output, 1, 6, 2, &mut temp).unwrap();
        assert_eq!(
            output,
            vec![1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 2.0, 2.0, 0.0, 0.0, 0.0, 0.0]
        );
    }

    /// in-place 场景：输入与输出指向同一块缓冲，处理结果正确且不 panic。
    #[test]
    fn process_audio_in_place_same_buffer() {
        use crate::pipeline::dsp::filter::Filter;

        #[derive(Debug)]
        struct Double;
        impl Filter for Double {
            fn process(&mut self, samples: &mut [Vec<f32>], frame_count: usize) {
                for ch in samples.iter_mut() {
                    for v in ch[..frame_count].iter_mut() {
                        *v *= 2.0;
                    }
                }
            }
            fn initialize(
                &mut self,
                _sample_rate: u32,
                _channel_names: &[String],
            ) -> Option<Vec<String>> {
                None
            }
        }

        let mut chain = Chain::new();
        chain.add_filter(Box::new(Double)).unwrap();
        let stats = ProcessStatistics::new();
        let mut buf = vec![1.0f32, 2.0, 3.0, 4.0];
        let ptr = buf.as_mut_ptr() as usize;
        let input_prop = APO_CONNECTION_PROPERTY {
            pBuffer: ptr,
            u32ValidFrameCount: 2,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let mut output_prop = APO_CONNECTION_PROPERTY {
            pBuffer: ptr,
            u32ValidFrameCount: 2,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let params = ProcessParams {
            input_channels: 2,
            output_channels: 2,
            sample_rate: 48_000,
            max_frame_count: 2,
            valid_frame_count: 2,
            error_policy: ErrorPolicy::Bypass,
            allow_silent_buffer: true,
        };
        let mut temp = vec![vec![0.0f32; 2]; 2];
        process_audio(
            std::slice::from_ref(&input_prop),
            std::slice::from_mut(&mut output_prop),
            &params,
            &mut chain,
            &stats,
            &mut temp,
        )
        .unwrap();
        assert_eq!(buf, vec![2.0, 4.0, 6.0, 8.0]);
        assert_eq!(output_prop.u32BufferFlags, BUFFER_VALID);
        assert_eq!(output_prop.u32ValidFrameCount, 2);
    }

    /// bypass_copy 为 memmove 语义：dst = src[1..] 部分重叠时结果与 copy_within 一致。
    #[test]
    fn bypass_copy_handles_partial_overlap() {
        let src = [1.0f32, 2.0, 3.0, 4.0, 5.0];
        let mut dst = [0.0f32; 4];
        // SAFETY: src 与 dst 为不同分配、长度分别为 5 与 4，
        // bypass_copy_raw 只读 src[..4]、写 dst[..4]。
        unsafe {
            bypass_copy_raw(src.as_ptr(), dst.as_mut_ptr(), src.len(), dst.len());
        }
        assert_eq!(dst, [1.0, 2.0, 3.0, 4.0]);

        // 同缓冲内前移重叠：dst = src[1..]（memmove 语义，源区间被目标覆盖前已读出）。
        let mut buf = [1.0f32, 2.0, 3.0, 4.0, 5.0];
        // SAFETY: buf 长度 5，src = buf[1..]（4 元素）可读，dst = buf[..4] 可写；
        // 区间重叠，ptr::copy 按 memmove 语义处理。
        unsafe {
            bypass_copy_raw(buf.as_ptr().add(1), buf.as_mut_ptr(), 4, 4);
        }
        assert_eq!(buf, [2.0, 3.0, 4.0, 5.0, 5.0]);
    }

    /// 回归：引擎标记 BUFFER_SILENT 但缓冲内残留大数值（脏静音缓冲）时，
    /// 必须输出静音且不得把残留内容当有效音频处理（自我反馈爆音根因）。
    #[test]
    fn silent_buffer_with_garbage_outputs_silence() {
        let mut chain = Chain::new();
        let stats = ProcessStatistics::new();
        let mut input_buf = vec![5.0f32; 4]; // 残留“上一帧输出”式的大数值
        let mut output_buf = vec![1.0f32; 4];
        let input_prop = APO_CONNECTION_PROPERTY {
            pBuffer: input_buf.as_mut_ptr() as usize,
            u32ValidFrameCount: 4,
            u32BufferFlags: BUFFER_SILENT,
            u32Signature: 0,
        };
        let mut output_prop = APO_CONNECTION_PROPERTY {
            pBuffer: output_buf.as_mut_ptr() as usize,
            u32ValidFrameCount: 4,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let params = ProcessParams {
            input_channels: 1,
            output_channels: 1,
            sample_rate: 48_000,
            max_frame_count: 4,
            valid_frame_count: 4,
            error_policy: ErrorPolicy::Bypass,
            allow_silent_buffer: true,
        };
        let mut temp = vec![vec![0.0f32; 4]; 1];
        process_audio(
            std::slice::from_ref(&input_prop),
            std::slice::from_mut(&mut output_prop),
            &params,
            &mut chain,
            &stats,
            &mut temp,
        )
        .unwrap();
        assert!(
            output_buf.iter().all(|&v| v == 0.0),
            "silent input must zero output"
        );
        assert_eq!(output_prop.u32BufferFlags, BUFFER_SILENT);
        assert_eq!(output_prop.u32ValidFrameCount, 4);
    }

    /// 引擎给出超过 max_frame_count 的帧数时，先截断再处理，
    /// 切片构造处不越界，输出帧数按实际写入上报。
    #[test]
    fn process_audio_clamps_frames_to_max_frame_count() {
        let mut chain = Chain::new();
        let stats = ProcessStatistics::new();
        // 缓冲按 max_frame_count=4 分配，但引擎违约报 99 帧。
        let mut input_buf = vec![0.0f32; 4];
        let mut output_buf = vec![9.0f32; 4];
        let input_prop = APO_CONNECTION_PROPERTY {
            pBuffer: input_buf.as_mut_ptr() as usize,
            u32ValidFrameCount: 99,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let mut output_prop = APO_CONNECTION_PROPERTY {
            pBuffer: output_buf.as_mut_ptr() as usize,
            u32ValidFrameCount: 99,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let params = ProcessParams {
            input_channels: 1,
            output_channels: 1,
            sample_rate: 48_000,
            max_frame_count: 4,
            valid_frame_count: 99,
            error_policy: ErrorPolicy::Bypass,
            allow_silent_buffer: true,
        };
        let mut temp = vec![vec![0.0f32; 4]; 1];
        process_audio(
            std::slice::from_ref(&input_prop),
            std::slice::from_mut(&mut output_prop),
            &params,
            &mut chain,
            &stats,
            &mut temp,
        )
        .unwrap();
        assert_eq!(
            output_prop.u32ValidFrameCount, 4,
            "必须上报实际写入的 clamp 后帧数"
        );
        assert!(output_buf.iter().all(|&v| v == 0.0));
    }

    /// 帧截断计数：valid_frame_count > max_frame_count 时计 1，正常帧不计。
    #[test]
    fn frame_clamp_counter_increments_only_on_overflow() {
        let stats = ProcessStatistics::new();
        let mut chain = Chain::new();
        let mut input_buf = vec![0.0f32; 8];
        let mut output_buf = vec![0.0f32; 8];
        let input_prop = APO_CONNECTION_PROPERTY {
            pBuffer: input_buf.as_mut_ptr() as usize,
            u32ValidFrameCount: 8,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let mut output_prop = APO_CONNECTION_PROPERTY {
            pBuffer: output_buf.as_mut_ptr() as usize,
            u32ValidFrameCount: 8,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let mut temp = vec![vec![0.0f32; 8]; 1];
        // 正常帧：8 <= 8，不计数。
        let params_ok = ProcessParams {
            input_channels: 1,
            output_channels: 1,
            sample_rate: 48_000,
            max_frame_count: 8,
            valid_frame_count: 8,
            error_policy: ErrorPolicy::Bypass,
            allow_silent_buffer: true,
        };
        process_audio(
            std::slice::from_ref(&input_prop),
            std::slice::from_mut(&mut output_prop),
            &params_ok,
            &mut chain,
            &stats,
            &mut temp,
        )
        .unwrap();
        assert_eq!(stats.frame_count_clamped.load(Ordering::Relaxed), 0);

        // 违约帧：99 > 4，计 1 且输出帧数截断到 4。
        let params_bad = ProcessParams {
            input_channels: 1,
            output_channels: 1,
            sample_rate: 48_000,
            max_frame_count: 4,
            valid_frame_count: 99,
            error_policy: ErrorPolicy::Bypass,
            allow_silent_buffer: true,
        };
        process_audio(
            std::slice::from_ref(&input_prop),
            std::slice::from_mut(&mut output_prop),
            &params_bad,
            &mut chain,
            &stats,
            &mut temp,
        )
        .unwrap();
        assert_eq!(stats.frame_count_clamped.load(Ordering::Relaxed), 1);
        assert_eq!(output_prop.u32ValidFrameCount, 4);
    }

    /// 引擎违约帧数同时出现在 BUFFER_INVALID（Skip）与 BUFFER_SILENT（Silent）分支时，
    /// 清零与切片长度都按 max_frame_count 截断，输出缓冲哨兵尾部保持原值。
    #[test]
    fn process_audio_truncates_skip_and_silent_branches() {
        for (flags, allow_silent) in [(BUFFER_INVALID, true), (BUFFER_SILENT, false)] {
            let mut chain = Chain::new();
            let stats = ProcessStatistics::new();
            let mut input_backing = vec![7.0f32; 128];
            let mut output_backing = vec![9.0f32; 128];
            let input_prop = APO_CONNECTION_PROPERTY {
                pBuffer: input_backing.as_mut_ptr() as usize,
                u32ValidFrameCount: 99,
                u32BufferFlags: flags,
                u32Signature: 0,
            };
            let mut output_prop = APO_CONNECTION_PROPERTY {
                pBuffer: output_backing.as_mut_ptr() as usize,
                u32ValidFrameCount: 99,
                u32BufferFlags: BUFFER_VALID,
                u32Signature: 0,
            };
            let params = ProcessParams {
                input_channels: 1,
                output_channels: 1,
                sample_rate: 48_000,
                max_frame_count: 4,
                valid_frame_count: 99,
                error_policy: ErrorPolicy::Bypass,
                allow_silent_buffer: allow_silent,
            };
            let mut temp = vec![vec![0.0f32; 4]; 1];
            process_audio(
                std::slice::from_ref(&input_prop),
                std::slice::from_mut(&mut output_prop),
                &params,
                &mut chain,
                &stats,
                &mut temp,
            )
            .unwrap();
            assert_eq!(output_prop.u32BufferFlags, BUFFER_SILENT);
            assert_eq!(output_prop.u32ValidFrameCount, 4);
            assert!(output_backing[..4].iter().all(|&v| v == 0.0));
            assert!(
                output_backing[4..].iter().all(|&v| v == 9.0),
                "Skip/Silent 分支清零越界写入了哨兵尾部"
            );
        }
    }

    /// BUFFER_SILENT 允许处理（Process 分支）时，输入/输出切片长度按 max_frame_count 截断，
    /// 处理与静音清零只触及前 max_frame_count 帧。
    #[test]
    fn process_audio_truncates_silent_process_branch() {
        let mut chain = Chain::new();
        let stats = ProcessStatistics::new();
        let mut input_backing = vec![7.0f32; 128];
        let mut output_backing = vec![9.0f32; 128];
        let input_prop = APO_CONNECTION_PROPERTY {
            pBuffer: input_backing.as_mut_ptr() as usize,
            u32ValidFrameCount: 99,
            u32BufferFlags: BUFFER_SILENT,
            u32Signature: 0,
        };
        let mut output_prop = APO_CONNECTION_PROPERTY {
            pBuffer: output_backing.as_mut_ptr() as usize,
            u32ValidFrameCount: 99,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let params = ProcessParams {
            input_channels: 1,
            output_channels: 1,
            sample_rate: 48_000,
            max_frame_count: 4,
            valid_frame_count: 99,
            error_policy: ErrorPolicy::Bypass,
            allow_silent_buffer: true,
        };
        let mut temp = vec![vec![0.0f32; 4]; 1];
        process_audio(
            std::slice::from_ref(&input_prop),
            std::slice::from_mut(&mut output_prop),
            &params,
            &mut chain,
            &stats,
            &mut temp,
        )
        .unwrap();
        assert_eq!(output_prop.u32BufferFlags, BUFFER_SILENT);
        assert_eq!(output_prop.u32ValidFrameCount, 4);
        assert!(output_backing[..4].iter().all(|&v| v == 0.0));
        assert!(
            output_backing[4..].iter().all(|&v| v == 9.0),
            "Process 分支切片或清零越界写入了哨兵尾部"
        );
        assert!(
            input_backing.iter().all(|&v| v == 7.0),
            "输入缓冲应保持只读"
        );
    }

    /// BUFFER_VALID 路径：输入/输出切片长度按 max_frame_count 截断，
    /// 只读取前 max_frame_count 帧、只写前 max_frame_count 帧。
    #[test]
    fn process_audio_truncates_valid_slices() {
        let mut chain = Chain::new();
        let stats = ProcessStatistics::new();
        let mut input_backing = vec![7.0f32; 128];
        input_backing[..4].fill(1.0);
        let mut output_backing = vec![9.0f32; 128];
        let input_prop = APO_CONNECTION_PROPERTY {
            pBuffer: input_backing.as_mut_ptr() as usize,
            u32ValidFrameCount: 99,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let mut output_prop = APO_CONNECTION_PROPERTY {
            pBuffer: output_backing.as_mut_ptr() as usize,
            u32ValidFrameCount: 99,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let params = ProcessParams {
            input_channels: 1,
            output_channels: 1,
            sample_rate: 48_000,
            max_frame_count: 4,
            valid_frame_count: 99,
            error_policy: ErrorPolicy::Bypass,
            allow_silent_buffer: true,
        };
        let mut temp = vec![vec![0.0f32; 4]; 1];
        process_audio(
            std::slice::from_ref(&input_prop),
            std::slice::from_mut(&mut output_prop),
            &params,
            &mut chain,
            &stats,
            &mut temp,
        )
        .unwrap();
        assert_eq!(output_prop.u32BufferFlags, BUFFER_VALID);
        assert_eq!(output_prop.u32ValidFrameCount, 4);
        assert!(output_backing[..4].iter().all(|&v| v == 1.0));
        assert!(
            output_backing[4..].iter().all(|&v| v == 9.0),
            "输出切片越界写入了哨兵尾部"
        );
        assert!(
            input_backing[4..].iter().all(|&v| v == 7.0),
            "输入切片越界读取或改写"
        );
    }
}
