//! object/apo/process RT 处理主体（ApoObject 内部实现）。

use std::sync::atomic::Ordering;

use super::super::ApoObject;
use super::rt::{checked_interleaved_slice, checked_interleaved_slice_mut, record_rt_call};
use crate::pipeline::dsp::transition::mix_interleaved_frame;
use crate::pipeline::process::{ProcessParams, process_audio, process_chain_interleaved};
use crate::rt_assert_in_rt;
use crate::sys::com::apo_types::{APO_CONNECTION_PROPERTY, BUFFER_SILENT, BUFFER_VALID};

// ══════════════════════════════════════════════════════════════════════════════
// RT 处理主体
// ══════════════════════════════════════════════════════════════════════════════

impl ApoObject {
    /// APOProcess 实际处理主体。
    ///
    /// 由 `apo_process` 用 `catch_unwind` 包裹调用，参数校验（状态 + 指针）留在壳外。
    /// 本方法即 前 `APOProcess` 的整体逻辑：双链过渡 + 升余弦混合 + 退役链
    /// + 触发重载 + 正常模式 `process_audio`。
    pub(super) fn apo_process_inner(
        &self,
        num_input: u32,
        pp_inputs: *const *const APO_CONNECTION_PROPERTY,
        num_output: u32,
        pp_outputs: *mut *mut APO_CONNECTION_PROPERTY,
    ) {
        // RT-safety 契约：本函数是实时处理核心，只允许经 RT 入口
        // `apo_process` 的 RtGuard 建立上下文后被调用。debug 下若不成立即 panic，
        // 把「谁把 RT 核心接错了路径」当场暴露，而不是留到实机表现为爆音/死锁。
        rt_assert_in_rt!("apo_process_inner must run under the RT context guard");

        // D1：childRT->APOProcess **前置每帧一次**。
        // 双链共享同一份 child 输出作输入；child 不在 current/outgoing 任一链内。
        // 锁 inner **前**调（child 是独立 COM 对象，持 inner 锁调它会形成循环依赖）。
        // child 经 `OnceLock::get()` 无锁读取，RT 每帧路径不取 child 互斥锁。
        if let Some(child) = self.child_apo.get().and_then(|c| c.as_ref()) {
            // SAFETY: 引擎保证 pp_inputs/pp_outputs 有效（APOProcess 契约）。
            unsafe { child.apo_process(num_input, pp_inputs, num_output, pp_outputs) };
            // CalcInputFrames 是引擎按需调用的 COM 查询（纯读 atomic、无副作用），
            // RT 路径跳过替引擎预调：此前每帧调一次、结果被丢弃，纯开销。
        }

        // 锁被前序 panic 污染时继续使用数据（PoisonError::into_inner），
        // 避免 RT 路径二次 panic 导致整个 audiodg 崩溃（实证）。
        let mut inner = self.mutex.lock().unwrap_or_else(|e| e.into_inner());
        let pending = inner.pending_reload;
        let max_frames = inner.pipeline_context.max_frame_count;

        // 过渡模式存在 → 双链处理 + 混合。
        if pending || inner.transition.is_some() {
            // 字段拆借用：各字段独立 &mut，省去“取出占位链再放回”，
            // RT 零分配由逻辑保证，不依赖编译器消除。
            // MutexGuard 的 Deref 不参与字段拆分，先取 `&mut *inner` 再拆字段。
            let inner_ref = &mut *inner;
            let mut outgoing = inner_ref.outgoing_chain.take();
            let mut transition = inner_ref.transition.take();
            let current_chain = &mut inner_ref.current_chain;
            let mut tbufs = std::mem::take(&mut inner_ref.temp_buffers);
            let mut tbuf_old = std::mem::take(&mut inner_ref.temp_buffer_old);
            let mut tbuf_new = std::mem::take(&mut inner_ref.temp_buffer_new);
            let in_ch = inner_ref.pipeline_context.input_channels as usize;
            let out_ch = inner_ref.pipeline_context.output_channels as usize;

            // engine-declared silent buffers may still contain our previous
            // output(in-place reuse); processing them re-enters the DSP and creates
            // the self-feedback buzz. For transition frames, output silence and keep
            // the in-flight transition state untouched.
            // SAFETY: pp_inputs 为引擎传入的有效指针数组（APO 契约），此处只读 flags。
            let input_silent = unsafe { (&**pp_inputs).u32BufferFlags == BUFFER_SILENT };
            if input_silent {
                // SAFETY: pp_inputs 由引擎传入有效指针，连接属性在本帧内有效且不被并发修改。
                let ip = unsafe { &**pp_inputs };
                let frames = (ip.u32ValidFrameCount as usize).min(max_frames);
                let in_peak = if frames > 0 && in_ch > 0 {
                    // SAFETY: 引擎缓冲按 u32MaxFrameCount × ch 分配；helper 已 clamp 帧数。
                    unsafe {
                        checked_interleaved_slice(
                            ip.pBuffer as *const f32,
                            frames,
                            in_ch,
                            max_frames,
                        )
                    }
                    .iter()
                    .fold(0.0f32, |m, &v| m.max(v.abs()))
                } else {
                    0.0
                };
                // SAFETY: 输出连接属性由本 APO 独占写入（引擎契约：每个输出连接只有一个
                // 写者），&mut 借用不与其他别名冲突。
                let op = unsafe { &mut **pp_outputs };
                if frames > 0 && out_ch > 0 {
                    // SAFETY: 同输入缓冲（输出由引擎按 u32MaxFrameCount × ch 分配）。
                    unsafe {
                        checked_interleaved_slice_mut(
                            op.pBuffer as *mut f32,
                            frames,
                            out_ch,
                            max_frames,
                        )
                    }
                    .fill(0.0);
                }
                op.u32ValidFrameCount = frames as u32;
                op.u32BufferFlags = BUFFER_SILENT;
                record_rt_call(
                    inner_ref,
                    frames as u32,
                    ip.u32ValidFrameCount as usize > max_frames,
                    BUFFER_SILENT.0 as u32,
                    in_peak,
                    BUFFER_SILENT.0 as u32,
                    0.0,
                );
                inner_ref.outgoing_chain = outgoing;
                inner_ref.transition = transition;
                inner_ref.temp_buffers = tbufs;
                inner_ref.temp_buffer_old = tbuf_old;
                inner_ref.temp_buffer_new = tbuf_new;
                return;
            }

            // 防御（风险①）：pending 残留但过渡不在途（transition 已被清空/
            // 被其它路径消费）→ 无混合器。此时**必须写出**（APO 契约：每帧写输出）：
            // 直接复制输入到输出（bypass），恢复状态、旧链退役；若可重载则触发补重载。
            if transition.is_none() {
                // SAFETY: pp_inputs / pp_outputs 为引擎传入的有效指针数组（APO 契约）；
                // 输入只读、输出由本 APO 独占写入。
                let input_prop = unsafe { &**pp_inputs };
                // SAFETY: pp_outputs 由引擎传入有效指针，输出由本 APO 独占写入。
                let output_prop = unsafe { &mut **pp_outputs };
                let frames = (input_prop.u32ValidFrameCount as usize).min(max_frames);
                // SAFETY: 引擎缓冲按 u32MaxFrameCount × ch 分配；helper 已 clamp 帧数。
                let src = unsafe {
                    checked_interleaved_slice(
                        input_prop.pBuffer as *const f32,
                        frames,
                        in_ch,
                        max_frames,
                    )
                };
                // SAFETY: 输出缓冲由引擎按 u32MaxFrameCount × 通道数分配，helper 已把帧数
                // clamp 到 max_frames；pBuffer 非空且长度足够。
                let dst = unsafe {
                    checked_interleaved_slice_mut(
                        output_prop.pBuffer as *mut f32,
                        frames,
                        out_ch,
                        max_frames,
                    )
                };
                // in-place 场景 src/dst 可能重叠，bypass_copy 为 memmove 语义。
                crate::pipeline::process::bypass_copy(src, dst);
                output_prop.u32ValidFrameCount = frames as u32;
                output_prop.u32BufferFlags = BUFFER_VALID;
                // 诊断：过渡旁通帧也记录输入/输出峰值。
                {
                    let in_peak = src.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
                    let out_peak = dst.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
                    record_rt_call(
                        inner_ref,
                        frames as u32,
                        input_prop.u32ValidFrameCount as usize > max_frames,
                        input_prop.u32BufferFlags.0 as u32,
                        in_peak,
                        BUFFER_VALID.0 as u32,
                        out_peak,
                    );
                }
                // 流启动淡入（静音保持 + 线性淡入，见 LockForProcess）。
                if inner_ref.startup_fade_remaining > 0 {
                    inner_ref.apply_startup_fade(dst, frames, out_ch);
                }

                inner_ref.retired_chain = outgoing; // 旧链退役（控制线程析构）
                inner_ref.outgoing_chain = None;
                inner_ref.transition = None;
                inner_ref.temp_buffers = tbufs;
                inner_ref.temp_buffer_old = tbuf_old;
                inner_ref.temp_buffer_new = tbuf_new;
                // RT 路径只保留 pending 并唤醒 watcher 线程：解析/分配/取锁都在
                // watcher 线程完成，实时线程不做 I/O。
                if pending {
                    inner_ref.pending_reload = true;
                    self.signal_reload();
                }
                return;
            }
            // SAFETY: pp_inputs/pp_outputs 由引擎传入有效指针，输入只读、输出由本 APO 独占写入。
            let input_prop = unsafe { &**pp_inputs };
            // SAFETY: pp_outputs 由引擎传入有效指针；输出由本 APO 独占写入，可安全取 &mut。
            let output_prop = unsafe { &mut **pp_outputs };
            let frames = (input_prop.u32ValidFrameCount as usize).min(max_frames);

            // 输入切片（交织）。
            // SAFETY: 引擎缓冲按 u32MaxFrameCount × ch 分配；helper 已 clamp 帧数。
            let input_slice = unsafe {
                checked_interleaved_slice(
                    input_prop.pBuffer as *const f32,
                    frames,
                    in_ch,
                    max_frames,
                )
            };
            // 输入峰值在构造输出切片前算完：in-place 场景输入与输出可能指向同一块
            // 缓冲，输出 `&mut` 切片构造时输入共享引用的使用已经结束。
            let in_peak = input_slice.iter().fold(0.0f32, |m, &v| m.max(v.abs()));

            // 旧链 → temp_buffer_old。
            let mut old_ready = true;
            if let Some(old_chain) = outgoing.as_mut() {
                // 过渡缓冲在 Lock 时已按 max_frame_count × ch 预分配，
                // 此处只允许容量内写入，禁止 resize（RT 零分配逻辑保证）。
                let n = frames.saturating_mul(out_ch);
                debug_assert!(
                    n <= tbuf_old.len(),
                    "transition old buffer under-allocated: {n} > {}",
                    tbuf_old.len()
                );
                tbuf_old[..n].fill(0.0);
                process_chain_interleaved(
                    old_chain,
                    input_slice,
                    tbuf_old.as_mut_slice(),
                    in_ch,
                    out_ch,
                    frames,
                    tbufs.as_mut_slice(),
                );
            } else {
                old_ready = false;
            }

            // 新链 → temp_buffer_new。
            let n = frames.saturating_mul(out_ch);
            debug_assert!(
                n <= tbuf_new.len(),
                "transition new buffer under-allocated: {n} > {}",
                tbuf_new.len()
            );
            tbuf_new[..n].fill(0.0);
            process_chain_interleaved(
                current_chain.as_mut(),
                input_slice,
                tbuf_new.as_mut_slice(),
                in_ch,
                out_ch,
                frames,
                tbufs.as_mut_slice(),
            );

            // 混合 → 输出。factor 从 0.0（旧）→ 1.0（新），**逐采样推进**：
            // 过渡长度按采样数计（10ms = 480 采样 @48k），不是按 APOProcess 调用次数。
            // 风险②：advance() 返回 None（已达上限）时**也必须写输出**，
            // 按 factor=1.0（纯新链）输出，APO 契约要求每帧写出。
            // SAFETY: 输出缓冲按 u32MaxFrameCount × ch 分配；helper 已 clamp 帧数。
            let out_slice = unsafe {
                checked_interleaved_slice_mut(
                    output_prop.pBuffer as *mut f32,
                    frames,
                    out_ch,
                    max_frames,
                )
            };
            mix_interleaved_frame(
                out_slice,
                old_ready.then_some(tbuf_old.as_slice()),
                tbuf_new.as_slice(),
                frames,
                out_ch,
                &mut transition,
            );
            // 流启动淡入（静音保持 + 线性淡入，见 LockForProcess）。
            if inner_ref.startup_fade_remaining > 0 {
                inner_ref.apply_startup_fade(out_slice, frames, out_ch);
            }
            output_prop.u32ValidFrameCount = frames as u32;
            output_prop.u32BufferFlags = BUFFER_VALID;
            // 诊断：过渡混合帧也记录输入/输出峰值。
            {
                let out_peak = out_slice.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
                record_rt_call(
                    inner_ref,
                    frames as u32,
                    input_prop.u32ValidFrameCount as usize > max_frames,
                    input_prop.u32BufferFlags.0 as u32,
                    in_peak,
                    BUFFER_VALID.0 as u32,
                    out_peak,
                );
            }

            // 过渡结束条件：advance 到达上限，或过渡处于未激活状态。
            let finished = transition
                .as_ref()
                .is_none_or(|p| p.counter() >= p.length());
            if finished {
                // 保留长度（容量即长度），仅清零内容，后续过渡帧直接写入。
                tbuf_old.fill(0.0);
                tbuf_new.fill(0.0);
                // 旧链放入退役槽（零析构），控制线程锁内统一 drop。
                inner_ref.retired_chain = outgoing;
                inner_ref.outgoing_chain = None;
                inner_ref.transition = None;
                inner_ref.temp_buffers = tbufs;
                inner_ref.temp_buffer_old = tbuf_old;
                inner_ref.temp_buffer_new = tbuf_new;
                // 过渡完成帧如需重载：RT 路径只保留 pending 并唤醒 watcher 线程，
                // 由 watcher 在非实时上下文重试（解析/分配/取锁不落在音频线程）。
                if pending {
                    inner_ref.pending_reload = true;
                    self.signal_reload();
                }
                return;
            } else {
                // 过渡进行中 → 写回迁移状态。
                inner_ref.outgoing_chain = outgoing;
                inner_ref.transition = transition;
            }
            // 写回栈上字段。
            inner_ref.temp_buffers = tbufs;
            inner_ref.temp_buffer_old = tbuf_old;
            inner_ref.temp_buffer_new = tbuf_new;
            return;
        }

        // 正常模式：构造 ProcessParams 并调用 process_audio。
        let in_ch = inner.pipeline_context.input_channels;
        let out_ch = inner.pipeline_context.output_channels;
        // SAFETY: pp_inputs 为引擎传入的有效指针数组；只读取帧数，不涉及缓冲区。
        let raw_frames = unsafe { (**pp_inputs).u32ValidFrameCount as usize };
        let frames = raw_frames.min(max_frames);
        let params = ProcessParams {
            input_channels: in_ch,
            output_channels: out_ch,
            sample_rate: inner.pipeline_context.sample_rate,
            max_frame_count: max_frames,
            // 传原始帧数，截断与计数都在 process_audio 的截断处完成（同一帧只计一次）。
            valid_frame_count: raw_frames,
            allow_silent_buffer: true,
        };
        // pp_inputs / pp_outputs 是 APO_CONNECTION_PROPERTY**（指针数组）。
        // SAFETY: 引擎契约保证元素有效；此处借用单个输入连接属性做单流处理。
        let input_one = unsafe { &**pp_inputs };
        let inputs = std::slice::from_ref(input_one);
        // SAFETY: pp_outputs 由引擎传入有效指针；输出由本 APO 独占写入，故可取 &mut 借用。
        let output_one = unsafe { &mut **pp_outputs };
        let outputs = std::slice::from_mut(output_one);
        // MutexGuard 的 Deref 不参与字段拆分，先取 `&mut *inner` 再拆字段。
        let inner_ref = &mut *inner;
        let current_chain = &mut inner_ref.current_chain;
        let mut tbufs = std::mem::take(&mut inner_ref.temp_buffers);
        // 诊断：处理前先取输入峰值（in-place 缓冲处理后会被输出覆盖）。
        let in_peak = if frames > 0 && in_ch > 0 {
            // SAFETY: 引擎缓冲按 u32MaxFrameCount × ch 分配；helper 已 clamp 帧数。
            unsafe {
                checked_interleaved_slice(
                    input_one.pBuffer as *const f32,
                    frames,
                    in_ch as usize,
                    max_frames,
                )
            }
            .iter()
            .fold(0.0f32, |m, &v| m.max(v.abs()))
        } else {
            0.0
        };
        process_audio(
            inputs,
            outputs,
            &params,
            current_chain.as_mut(),
            &self.process_stats,
            tbufs.as_mut_slice(),
        );
        // 流启动淡入（静音保持 + 线性淡入，见 LockForProcess）。
        // 引擎在设备切换后可能边加载目标链边开播，首段断续慢速；
        // 淡入把听感变为“加载完再播”。仅 PreMix 实例启用（PostMix 直通）。
        // SAFETY: 淡入写输出缓冲。输出连接属性由本 APO 独占写入（引擎契约）。
        let output_one = unsafe { &mut **pp_outputs };
        // SAFETY: 输出缓冲按 u32MaxFrameCount × ch 分配；helper 已 clamp 帧数。
        let out_slice = unsafe {
            checked_interleaved_slice_mut(
                output_one.pBuffer as *mut f32,
                frames,
                out_ch as usize,
                max_frames,
            )
        };
        if inner_ref.startup_fade_remaining > 0 {
            inner_ref.apply_startup_fade(out_slice, frames, out_ch as usize);
        }
        // 诊断：记录最近几次调用（Unlock 时输出），确认旧流停止前
        // 引擎是否送了最后一段真实音频（嗡声幅度随播放音量变化）。
        let out_peak = out_slice.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
        record_rt_call(
            inner_ref,
            frames as u32,
            // 正常模式的截断由 process_audio 计数，这里不重复计。
            false,
            input_one.u32BufferFlags.0 as u32,
            in_peak,
            output_one.u32BufferFlags.0 as u32,
            out_peak,
        );

        // 临时 RT 转储（诊断）：仅写内存缓冲，落盘交给 Unlock 控制线程。
        // SAFETY: 输入缓冲由引擎按 max_frame_count × in_ch 分配（同
        // checked_interleaved_slice 的契约）；frames 已 clamp。
        unsafe {
            super::super::rtdump::rt_dump_push(
                &mut inner_ref.rt_dump,
                frames,
                in_ch as usize,
                out_ch as usize,
                input_one.pBuffer as *const f32,
                out_slice,
            );
        }

        inner_ref.temp_buffers = tbufs;
    }

    /// RT 入口 panic 兜底（debug `panic="unwind"` 测试态防御路径）。
    ///
    /// 捕获到 panic 后：输出缓冲清零 + `BUFFER_SILENT` + `stats.error_count++` + 日志
    /// （RT 零分配）。release（`panic="abort"`）下 `catch_unwind` 为编译移除的空操作，
    /// panic 即确定性 abort，本函数不会被执行。
    pub(super) fn apo_process_panic_fallback(
        &self,
        num_output: u32,
        pp_outputs: *mut *mut APO_CONNECTION_PROPERTY,
    ) {
        if num_output == 0 || pp_outputs.is_null() {
            return;
        }
        // Safety: 引擎保证 num_output>=1 时 pp_outputs 非空且指向有效 APO_CONNECTION_PROPERTY。
        let output_prop = unsafe { &mut **pp_outputs };
        // u32ValidFrameCount 由引擎在调用 APOProcess 前填充（即使内部 panic，引擎侧已设置）。
        let (out_ch, max_frames) = self.out_channel_count_safe();
        // 兜底同样 clamp：引擎违约（valid_frame_count > max_frame_count）时以截断代替越界。
        let frames = (output_prop.u32ValidFrameCount as usize).min(max_frames);
        if frames > 0 && out_ch > 0 {
            // Safety: 输出缓冲由引擎按 max_frame_count × out_ch 分配；frames 已 clamp。
            let out = unsafe {
                checked_interleaved_slice_mut(
                    output_prop.pBuffer as *mut f32,
                    frames,
                    out_ch,
                    max_frames,
                )
            };
            out.fill(0.0);
        }
        output_prop.u32BufferFlags = BUFFER_SILENT;
        self.process_stats
            .error_count
            .fetch_add(1, Ordering::Relaxed);
        // RT 零分配：log::error! 走 telemetry 定长环形缓冲。
        log::error!("APOProcess: panic caught — output silenced");
    }

    /// 读取当前输出通道数与最大帧数（panic 兜底路径专用）。
    ///
    /// 使用 `PoisonError::into_inner()` 容忍被前序 panic 污染的 mutex：panic 发生时
    /// 锁内数据本身仍有效（仅锁标记 poisoned），此路径保证**不二次 panic**。
    fn out_channel_count_safe(&self) -> (usize, usize) {
        let inner = self.mutex.lock().unwrap_or_else(|e| e.into_inner());
        (
            inner.pipeline_context.output_channels as usize,
            inner.pipeline_context.max_frame_count,
        )
    }
}
