//! object/apo/process LockForProcess 实现。

use std::sync::atomic::Ordering;

use windows::core::Result;

use super::super::ApoObject_Impl;
use super::super::config::start_watcher;
use super::super::state::{ApoState, LockGuard};
use crate::config::parser::ConfigParser;
use crate::install::audiodg::ensure_can_load;
use crate::object::vx_reg_props::CLSID_VXAPO_POST_MIX;
use crate::pipeline::chain::Chain;
use crate::pipeline::context::PipelineContext;
use crate::pipeline::dsp::filter::{DeviceType, DspContext, ProcessingStage};
use crate::pipeline::format::{AudioFormat, extract_format, resolve_channel_mask};
use crate::sys::audio_defs::get_channel_names;
use crate::sys::com::apo_interfaces::IAudioMediaType;
use crate::sys::com::apo_types::{
    APO_CONNECTION_DESCRIPTOR, APOERR_INVALID_CONNECTION_FORMAT, APOERR_NUM_CONNECTIONS_INVALID,
};
use crate::sys::com::prelude::{E_FAIL, HRESULT};

/// `LockForProcess`：状态机 + 双格式协商 + 链组装 + 子 APO 委托 + watcher 启动。
///
/// EAPO 对齐：Lock 需读输入+输出**双格式**，引擎可协商
/// in≠out（如设备 5.1 输出）；输出通道数/掩码按输出格式（render 场景）。
pub(crate) fn lock_for_process(
    apo: &ApoObject_Impl,
    num_input: u32,
    pp_inputs: *const *const APO_CONNECTION_DESCRIPTOR,
    num_output: u32,
    pp_outputs: *const *const APO_CONNECTION_DESCRIPTOR,
) -> Result<()> {
    let lock_start = std::time::Instant::now();
    // Step 0: 状态机 Initialized → Locked，失败自动回退。
    apo.state_cell
        .transition(ApoState::Initialized, ApoState::Locked)
        .map_err(|e| windows::core::Error::from(HRESULT::from(e)))?;
    let _guard = LockGuard::new(&apo.state_cell);

    if num_input == 0 || pp_inputs.is_null() {
        return Err(windows::core::Error::from(APOERR_NUM_CONNECTIONS_INVALID));
    }
    if num_output == 0 || pp_outputs.is_null() {
        return Err(windows::core::Error::from(APOERR_NUM_CONNECTIONS_INVALID));
    }

    // Step 1: 从输入/输出连接描述符提取格式（pFormat 为 ManuallyDrop<Option<IAudioMediaType>>）。
    // SAFETY: pp_inputs / pp_outputs 由引擎按 APO 契约传入（指向 APO_CONNECTION_DESCRIPTOR
    // 的有效指针数组），本函数只借用其内容，不解引用空指针、不移动或不释放描述符。
    let input_descriptor = unsafe { &**pp_inputs };
    // SAFETY: pp_outputs 由引擎传入有效指针；借用只持续到本次 Process 调用结束。
    let output_descriptor = unsafe { &**pp_outputs };
    let extract_descriptor_format = |desc: &APO_CONNECTION_DESCRIPTOR| -> Result<AudioFormat> {
        match desc.pFormat.as_ref() {
            Some(media_type) => {
                let mt_ptr: *mut IAudioMediaType =
                    media_type as *const IAudioMediaType as *mut IAudioMediaType;
                // SAFETY: media_type 是描述符 pFormat 中的 IAudioMediaType 引用，
                // 引擎保证其在本帧内有效；转成可变指针只为匹配签名，extract_format 只读。
                unsafe { extract_format(mt_ptr) }
                    .map_err(|e| windows::core::Error::from(HRESULT::from(e)))
            }
            None => Err(windows::core::Error::from(APOERR_INVALID_CONNECTION_FORMAT)),
        }
    };
    let format = extract_descriptor_format(input_descriptor)?;
    let output_format = extract_descriptor_format(output_descriptor)?;

    // 通道掩码兜底决策：优先输出掩码；输出掩码为 0 且输入/输出通道数相同
    // → 回退输入掩码；仍为 0 → 按输出通道数取标准布局兜底（无标准布局时
    // 由 get_channel_names 生成位置名）。分支见 `resolve_channel_mask`。
    let channel_mask = resolve_channel_mask(
        output_format.channel_mask,
        format.channel_mask,
        format.channels,
        output_format.channels,
    );

    // Step 2: 构建 PipelineContext + DspContext。
    let pipeline_context = PipelineContext {
        sample_rate: format.sample_rate,
        input_channels: format.channels,
        output_channels: output_format.channels,
        channel_mask,
        max_frame_count: input_descriptor.u32MaxFrameCount as usize,
        bits_per_sample: format.bits_per_sample,
    };

    let channel_names = get_channel_names(channel_mask, output_format.channels);
    let dsp_ctx = DspContext {
        sample_rate: format.sample_rate,
        channel_count: format.channels,
        channel_mask,
        channel_names: channel_names.clone(),
        max_frame_count: input_descriptor.u32MaxFrameCount,
        bits_per_sample: format.bits_per_sample,
        device_type: DeviceType::Render,
        stage: ProcessingStage::None,
        variables: std::collections::HashMap::new(),
        rt_marker: std::marker::PhantomData,
    };

    // Step 3: 构建 FilterRegistry + ConfigParser，解析配置文件
    //         （路径来自 Initialize 确定的 per-device config_path）。
    // parse_file_with_spec → (滤波器列表, spec chain) 双返回。
    // active_spec 即本次解析产出的配置指纹（LockForProcess 建立基线）。
    // PostMix 实例默认直通：Windows 对渲染设备同时挂 SFX(PreMix) + EFX(PostMix)
    // 两个 VxAPO 实例，若都加载同一 config 会把用户配置（如 GraphicEQ 卷积）应用两次：
    // 音量异常偏低 + 双倍隐藏延迟/CPU（设备切换后帧协商更易错位）。
    // PostMix 保留 child APO 委托（前任 EFX APO 仍生效），自身只做直通。
    let config_path = apo
        .config_path
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let is_postmix = apo.clsid == CLSID_VXAPO_POST_MIX;
    // Step 3: 复用键先行，key = (config_path, 文件指纹, 采样率, 通道)，不依赖
    //         解析结果。同 config/格式直接复用现有链（切歌/新建流卡顿根因：每次
    //         Lock 都重读并解析 config.toml + 文件 I/O）；文件指纹保证配置变更时
    //         键失效、强制重新解析（避免复用旧配置链导致音频错乱）。PostMix 直通。
    let (cfg_mtime, cfg_size) = crate::object::apo::lock_key::config_stamp(&config_path);
    let lock_key = if is_postmix {
        None
    } else {
        Some((
            config_path.clone(),
            cfg_mtime,
            cfg_size,
            format.sample_rate,
            channel_names.clone(),
        ))
    };
    let reuse_cached;
    {
        let inner = apo.mutex.lock().unwrap_or_else(|e| e.into_inner());
        reuse_cached = lock_key.as_ref().is_some_and(|k| {
            inner.last_lock_key.as_ref() == Some(k) && !inner.current_chain.is_empty()
        });
    }

    // Step 3.5: 仅在缓存未命中时解析配置（parse_file_with_spec → 滤波器列表 + spec 指纹）。
    // active_spec 即本次解析产出的配置指纹（LockForProcess 建立热重载基线）。
    let (filters, spec_chain) = if is_postmix || reuse_cached {
        (Vec::new(), Vec::new())
    } else {
        let parser = ConfigParser::new();
        match parser.parse_file_with_spec(&config_path, &dsp_ctx) {
            Ok(r) => r,
            Err(e) => {
                // Lock 解析失败降级为 passthrough（有声无 EQ），
                // 配置缺失/损坏/保存中间态时新流 Lock 若返回错误会直接无声
                // （实证：config.toml 坏状态期间关闭网页后新网页无声音）。
                crate::object::apo::config::diag_append(&format!(
                    "LOCK parse-fail fallback clsid={:?} err={e}",
                    apo.clsid
                ));
                (Vec::new(), Vec::new())
            }
        }
    };
    let has_filters = !filters.is_empty();
    let build_ms = lock_start.elapsed().as_millis();

    // 诊断（控制线程，一行）：确认每个实例实际读取的配置路径与解析结果，
    // 用于定位“设备与配置目录 GUID 不一致”类问题（APP 写 1bbf5fba、
    // 驱动读 3b1c3cb8 等），以及复用/重解析行为。
    crate::object::apo::config::diag_append(&format!(
        "LOCK clsid={:?} path={} rate={} in={} out={} maxframes={} filters={} spec={} reuse={} build_ms={}",
        apo.clsid,
        config_path,
        format.sample_rate,
        format.channels,
        output_format.channels,
        input_descriptor.u32MaxFrameCount,
        filters.len(),
        spec_chain.len(),
        reuse_cached as u8,
        build_ms,
    ));

    // Step 4: 组装 Chain。
    // 修订：同 config/格式的 Unlock→Relock（如关闭网页触发的端点重协商）
    // 直接复用现有链、保留滤波器状态，避免重建瞬态（哔声 + 断流一瞬间）。
    let chain = if reuse_cached {
        Chain::new() // 占位：复用路径在 Step 6 保留现有 current_chain。
    } else {
        let mut chain = Chain::new();
        for f in filters {
            chain
                .add_filter(f)
                .map_err(|_| windows::core::Error::from(E_FAIL))?;
        }
        // DSP 依赖 initialize 预计算系数/状态（PEQ/IIR/Convolution）。
        chain.initialize(format.sample_rate, &channel_names);
        chain
    };

    // Step 5: 预分配过渡缓冲区（避免 RT 线程过渡首次 resize 扩容，
    //          EAPO 对齐：按 max_frame_count × max_ch 预分配充足容量）。
    // 按 APO 契约与全路径 clamp，临时缓冲只需 max_frame_count 帧：
    // process_audio、过渡路径与 checked_interleaved_slice 都以 frames <= max_frame_count 为界。
    let max_ch = pipeline_context
        .input_channels
        .max(pipeline_context.output_channels) as usize;
    let frame_capacity = pipeline_context.max_frame_count;
    let max_samples = frame_capacity * max_ch;
    let temp_buffer_old = vec![0.0f32; max_samples];
    let temp_buffer_new = vec![0.0f32; max_samples];

    // deinterleave 空间（channels 个 Vec）。
    // **必须用 vec![0.0; len]（带长度）**：Vec::with_capacity 只预留容量、长度为 0，
    // deinterleave_into 按 `output[ch][f]` 写会越界 panic → catch_unwind 捕获 →
    // panic 兜底输出清零 + BUFFER_SILENT → 完全无声（实测根因）。
    let mut temp_buffers: Vec<Vec<f32>> = Vec::with_capacity(max_ch);
    for _ in 0..max_ch {
        temp_buffers.push(vec![0.0f32; frame_capacity]);
    }

    // Step 6: 更新内部状态。（退役链由控制线程锁内统一析构）
    {
        let mut inner = apo.mutex.lock().unwrap_or_else(|e| e.into_inner());
        if !reuse_cached {
            // 复用既有 Box 分配（仅替换内容），避免每次 Lock 新分配一次堆块。
            *inner.current_chain = chain;
            inner.last_lock_key = lock_key;
            // active_spec 建立基线（当前生效链的配置指纹）。
            // 此后 hot_reload 与此基线比较决定是否真正切换。
            inner.active_spec = spec_chain;
        } else {
            // 复用链**结构**但清空滤波器运行时状态：旧流的 FIR 延迟线/IIR 状态
            // 若保留，会混进新流开头（实测“自从复用缓存后出现电流/嗡声”）。
            // Reset 仅清状态（微秒级 memset），不重建链、不重解析配置，
            // 保留复用本意的性能收益，同时保证新流从干净状态开始。
            inner.current_chain.reset();
        }
        inner.outgoing_chain = None;
        inner.retired_chain = None;
        inner.transition = None;
        inner.pipeline_context = pipeline_context;
        inner.temp_buffers = temp_buffers;
        inner.temp_buffer_old = temp_buffer_old;
        inner.temp_buffer_new = temp_buffer_new;
        inner.pending_reload = false;
        inner.reloading = false;
        // 临时 RT 转储（诊断）：HKLM\SOFTWARE\VxAPO\RtDumpSecs > 0 时，
        // 把本次流的前 N 秒 [in_L,in_R,out_L,out_R] 逐帧写入 rt_dump.f32。
        if !is_postmix && has_filters {
            inner.rt_dump = crate::object::apo::config::rt_dump_open(format.sample_rate);
        } else {
            inner.rt_dump = None;
        }
        // 启动静音停用（实测：切回开头轻微断续是 Windows 自带行为，
        // 静音可省）。保留字段与机制，置 0 即直通。
        inner.startup_fade_total = 0;
        inner.startup_fade_remaining = 0;
    }
    // 延迟不上报引擎：向引擎上报/补偿会导致帧协商错位、播放卡住
    // （实证：尝试激活后热重载/切歌均卡住，已回退）。
    apo.latency_samples.store(0, Ordering::SeqCst);
    apo.latency_frames_atomic.store(0, Ordering::SeqCst);

    // Step 6b：子 APO LockForProcess 委托（失败不阻塞父）。
    // 对齐 EAPO 341-347：childCfg->LockForProcess 结果仅 Trace 不 return。
    if let Some(child) = apo.child_apo.get().and_then(|c| c.as_ref()) {
        // SAFETY: 父描述符指针从引擎传入（只读语义）；child API 用可变指针仅因
        // windows-rs 绑定如此（描述符数组在调用期间有效且不被 child 修改）。
        unsafe {
            let _ = child.lock_for_process(
                num_input,
                pp_inputs as *mut *mut APO_CONNECTION_DESCRIPTOR,
                num_output,
                pp_outputs as *mut *mut APO_CONNECTION_DESCRIPTOR,
            );
        }
    }

    // Step 7: 第三方 APO 可加载性检查（只读；未启用时告警并继续锁定）。
    ensure_can_load();

    // Step 8()：Lock 末尾启动 watcher（config_path 已确定 + active_spec 基线就绪）。
    // PostMix 直通实例不启动 watcher（无配置可热重载，也避免双实例重复解析）。
    // 启动失败降级（仅日志），不阻塞锁定。
    if !is_postmix && let Err(e) = start_watcher(apo) {
        log::warn!("LockForProcess: watcher start failed: {e}");
    }

    // 全部成功 → 解除守卫（状态已定型）。
    _guard.disarm();
    Ok(())
}
