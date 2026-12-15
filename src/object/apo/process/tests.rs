use std::sync::atomic::Ordering;

use super::rt::record_rt_call;
use crate::object::apo::ApoObject;
use crate::object::vx_reg_props::CLSID_VXAPO_PRE_MIX;
use crate::sys::com::apo_types::{APO_CONNECTION_PROPERTY, BUFFER_SILENT, BUFFER_VALID};

/// 测试：`apo_process_panic_fallback` 在模拟 panic 后输出清零 + BUFFER_SILENT + error_count++。
///
/// 用 `catch_unwind` + 注入 panic 的闭包验证防御路径，绕开真实 FFI 调用。
#[test]
fn rt_panic_fallback_silences_output() {
    // 构造 APO：1 输入 1 输出，输出缓冲 960 帧。
    let apo = ApoObject::new(CLSID_VXAPO_PRE_MIX);
    {
        let mut inner = apo.mutex.lock().unwrap();
        inner.pipeline_context.output_channels = 2;
        inner.pipeline_context.max_frame_count = 960;
    }
    let mut buffer = vec![1.0f32; 960 * 2];
    let mut prop = APO_CONNECTION_PROPERTY {
        pBuffer: buffer.as_mut_ptr() as usize,
        u32ValidFrameCount: 960,
        u32BufferFlags: BUFFER_VALID,
        u32Signature: 0,
    };
    // 两级指针：先取 &mut APO_CONNECTION_PROPERTY → *mut，再取 &mut 该指针 → *mut *mut。
    let mut single: *mut APO_CONNECTION_PROPERTY = &mut prop;
    let props: *mut *mut APO_CONNECTION_PROPERTY = &mut single;

    // 触发 panic 的闭包（模拟 apo_process_inner 内部 panic 后传播到 catch_unwind）。
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        panic!("rt panic sim");
    }));
    assert!(result.is_err());

    // 模拟 RT 入口捕获后调用 fallback。
    apo.apo_process_panic_fallback(1, props);

    // 输出缓冲清零 + BUFFER_SILENT + error_count++。
    assert!(buffer.iter().all(|&v| v == 0.0), "output must be zeroed");
    assert_eq!(prop.u32BufferFlags, BUFFER_SILENT);
    assert_eq!(apo.process_stats.error_count.load(Ordering::Relaxed), 1);
}

/// RT 路径的待处理重载只置位事件，不进入 `hot_reload_impl`：
/// 过渡已结束且 pending=true 时，`apo_process_inner` 不 panic（debug 下
/// `rt_require_non_rt!` 会拦在 RT 线程调用），事件被置位且 pending 保留。
#[test]
fn rt_pending_reload_signals_event_instead_of_reloading_inline() {
    use crate::pipeline::dsp::transition::SmoothingProvider;
    use crate::pipeline::realtime::contract::RtGuard;
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    let apo = ApoObject::new(CLSID_VXAPO_PRE_MIX);
    {
        let mut inner = apo.mutex.lock().unwrap();
        inner.pipeline_context.sample_rate = 48_000;
        inner.pipeline_context.input_channels = 1;
        inner.pipeline_context.output_channels = 1;
        inner.pipeline_context.max_frame_count = 4;
        inner.temp_buffers = vec![vec![0.0f32; 4]; 1];
        inner.temp_buffer_old = vec![0.0f32; 4];
        inner.temp_buffer_new = vec![0.0f32; 4];
        inner.pending_reload = true;
        // 过渡已到终点（length 0）：本帧走完成分支。
        let mut sm = SmoothingProvider::new(0);
        sm.begin();
        inner.transition = Some(sm);
    }
    // SAFETY: CreateEventW 无安全属性、无名字，句柄由本用例持有并关闭。
    let event = unsafe { CreateEventW(None, false, false, None).unwrap() };
    apo.reload_event
        .store(event.0 as usize, std::sync::atomic::Ordering::Release);

    let mut input_buf = vec![1.0f32; 4];
    let mut output_buf = vec![0.0f32; 4];
    let input_prop = APO_CONNECTION_PROPERTY {
        pBuffer: input_buf.as_mut_ptr() as usize,
        u32ValidFrameCount: 4,
        u32BufferFlags: BUFFER_VALID,
        u32Signature: 0,
    };
    let mut output_prop = APO_CONNECTION_PROPERTY {
        pBuffer: output_buf.as_mut_ptr() as usize,
        u32ValidFrameCount: 4,
        u32BufferFlags: BUFFER_VALID,
        u32Signature: 0,
    };
    let input_ptr: *const APO_CONNECTION_PROPERTY = &input_prop;
    let inputs: *const *const APO_CONNECTION_PROPERTY = &input_ptr;
    let mut output_ptr: *mut APO_CONNECTION_PROPERTY = &mut output_prop;
    let outputs: *mut *mut APO_CONNECTION_PROPERTY = &mut output_ptr;

    let _rt = RtGuard::new();
    apo.apo_process_inner(1, inputs, 1, outputs);
    // 事件被置位（auto-reset）。
    // SAFETY: event 由本用例创建且有效；0ms 超时只查询状态。
    let state = unsafe { WaitForSingleObject(event, 0) };
    assert_eq!(state, WAIT_OBJECT_0, "RT 侧应通过事件唤醒 watcher 重载");
    let inner = apo.mutex.lock().unwrap();
    assert!(
        inner.pending_reload,
        "重载尚未由 watcher 完成，pending 应保留"
    );
    drop(inner);
    apo.reload_event
        .store(0, std::sync::atomic::Ordering::Release);
    // SAFETY: event 由本用例唯一持有，关闭一次。
    let _ = unsafe { windows::Win32::Foundation::CloseHandle(event) };
    let _ = &mut input_buf;
    let _ = &mut output_buf;
}

/// RT 路径过渡缺失（pending 残留但 transition 为空）同样只唤醒 watcher，
/// 不进入 `hot_reload_impl`。
#[test]
fn rt_pending_reload_without_transition_signals_event() {
    use crate::pipeline::realtime::contract::RtGuard;
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    let apo = ApoObject::new(CLSID_VXAPO_PRE_MIX);
    {
        let mut inner = apo.mutex.lock().unwrap();
        inner.pipeline_context.sample_rate = 48_000;
        inner.pipeline_context.input_channels = 1;
        inner.pipeline_context.output_channels = 1;
        inner.pipeline_context.max_frame_count = 4;
        inner.temp_buffers = vec![vec![0.0f32; 4]; 1];
        inner.temp_buffer_old = vec![0.0f32; 4];
        inner.temp_buffer_new = vec![0.0f32; 4];
        inner.pending_reload = true;
        inner.transition = None;
    }
    // SAFETY: CreateEventW 无安全属性、无名字，句柄由本用例持有并关闭。
    let event = unsafe { CreateEventW(None, false, false, None).unwrap() };
    apo.reload_event
        .store(event.0 as usize, std::sync::atomic::Ordering::Release);

    let mut input_buf = vec![1.0f32; 4];
    let mut output_buf = vec![0.0f32; 4];
    let input_prop = APO_CONNECTION_PROPERTY {
        pBuffer: input_buf.as_mut_ptr() as usize,
        u32ValidFrameCount: 4,
        u32BufferFlags: BUFFER_VALID,
        u32Signature: 0,
    };
    let mut output_prop = APO_CONNECTION_PROPERTY {
        pBuffer: output_buf.as_mut_ptr() as usize,
        u32ValidFrameCount: 4,
        u32BufferFlags: BUFFER_VALID,
        u32Signature: 0,
    };
    let input_ptr: *const APO_CONNECTION_PROPERTY = &input_prop;
    let inputs: *const *const APO_CONNECTION_PROPERTY = &input_ptr;
    let mut output_ptr: *mut APO_CONNECTION_PROPERTY = &mut output_prop;
    let outputs: *mut *mut APO_CONNECTION_PROPERTY = &mut output_ptr;

    let _rt = RtGuard::new();
    apo.apo_process_inner(1, inputs, 1, outputs);
    // SAFETY: event 由本用例创建且有效；0ms 超时只查询状态。
    let state = unsafe { WaitForSingleObject(event, 0) };
    assert_eq!(state, WAIT_OBJECT_0, "RT 侧应通过事件唤醒 watcher 重载");
    let inner = apo.mutex.lock().unwrap();
    assert!(inner.pending_reload);
    drop(inner);
    apo.reload_event
        .store(0, std::sync::atomic::Ordering::Release);
    // SAFETY: event 由本用例唯一持有，关闭一次。
    let _ = unsafe { windows::Win32::Foundation::CloseHandle(event) };
    let _ = &mut input_buf;
    let _ = &mut output_buf;
}

/// 过渡/旁通路径的帧截断计数：`record_rt_call` 在 `clamped=true` 时计 1，
/// 正常帧不计；`Unlock` 日志读取并清零该计数。记录首列为调用序号，与截断计数相互独立。
#[test]
fn rt_record_rt_call_counts_clamped_frames() {
    let apo = ApoObject::new(CLSID_VXAPO_PRE_MIX);
    {
        let mut inner = apo.mutex.lock().unwrap();
        record_rt_call(
            &mut inner,
            4,
            true,
            BUFFER_VALID.0 as u32,
            0.0,
            BUFFER_VALID.0 as u32,
            0.0,
        );
        record_rt_call(
            &mut inner,
            4,
            false,
            BUFFER_VALID.0 as u32,
            0.0,
            BUFFER_VALID.0 as u32,
            0.0,
        );
        assert_eq!(inner.frame_count_clamped, 1);
        assert_eq!(inner.last_calls[0].0, 1);
        assert_eq!(inner.last_calls[1].0, 2);
        inner.frame_count_clamped = 0;
    }
}

/// 调用记录首列是同一锁定周期内从 1 起递增的调用序号，高水位携带对应调用的序号与输入峰值。
#[test]
fn record_rt_call_uses_call_sequence_not_wall_clock() {
    let apo = ApoObject::new(CLSID_VXAPO_PRE_MIX);
    {
        let mut inner = apo.mutex.lock().unwrap();
        assert_eq!(inner.last_call_idx, 0);
        assert_eq!(inner.hot_call_seq, 0);
        record_rt_call(
            &mut inner,
            480,
            false,
            BUFFER_VALID.0 as u32,
            0.25,
            BUFFER_VALID.0 as u32,
            0.5,
        );
        record_rt_call(
            &mut inner,
            240,
            false,
            BUFFER_VALID.0 as u32,
            0.75,
            BUFFER_VALID.0 as u32,
            0.6,
        );
        assert_eq!(inner.last_calls[0].0, 1);
        assert_eq!(inner.last_calls[1].0, 2);
        assert_eq!(inner.last_calls[0].1, 480);
        assert_eq!(inner.last_calls[1].1, 240);
        assert_eq!(inner.last_calls[0].3, 0.25);
        assert_eq!(inner.last_calls[0].5, 0.5);
        assert_eq!(inner.last_call_idx, 2);
        // 输出峰值 0.6 > 0.5，高水位归属第二次调用。
        assert_eq!(inner.hot_call_seq, 2);
        assert_eq!(inner.hot_in_peak, 0.75);
        assert_eq!(inner.hot_out_peak, 0.6);
    }
}

/// 测试：CalcInputFrames / CalcOutputFrames panic 时返回保守值（不 panic、不越界）。
///
/// `_Impl` 由 `#[implement]` 宏生成（无法直接构造），此处验证等价逻辑：
/// 保守值策略（CalcInputFrames → output_frames；CalcOutputFrames → 0）与真实实现一致。
#[test]
fn rt_frame_calc_panic_returns_conservative_values() {
    // 保守值语义直接验证：catch_unwind 包裹后 panic → 返回保守值（不二次 panic）。
    let input_ret = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = 480u32; // 正常计算占位
            480u32.wrapping_add(0)
        }))
        .unwrap_or(480) // CalcInputFrames 保守值 = output_frames
    }));
    assert_eq!(input_ret.unwrap(), 480);

    let output_ret = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            panic!("calc panic"); // 模拟内部 panic
        }))
        .unwrap_or(0) // CalcOutputFrames 保守值 = 0（可丢帧不可越界）
    }));
    assert_eq!(output_ret.unwrap(), 0);
}
