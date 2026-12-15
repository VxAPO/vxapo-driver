//! pipeline/dsp/transition.rs — 过渡混合
//!
//! 配置热重载时在旧链（`current_chain`）与新链（`next_chain`）之间平滑过渡，
//! 避免音频断裂（pop/click）。混合因子为升余弦：
//!
//! ```text
//! raised_cosine(counter, length) = 0.5 *(1.0 - cos(PI * counter / length))
//! ```
//!
//! `counter = 0` 得 0.0（纯旧链），`counter = length` 得 1.0（纯新链）。
//! `counter >= length` 时直接返回 1.0，规避浮点精度问题。
//!
//! 混合函数用切片签名，逐帧推进过渡并做纯数值计算，无堆分配。

// ══════════════════════════════════════════════════════════════════════════════
// 升余弦混合因子
// ══════════════════════════════════════════════════════════════════════════════

/// 计算升余弦混合因子。
///
/// ```text
/// factor = 0.5 *(1.0 - cos(PI * counter / length))
/// ```
///
/// - `counter`：当前过渡帧计数（0..=length）
/// - `length`：过渡总帧数
///
/// 返回值：0.0（旧配置）→ 1.0（新配置）。
///
/// `counter >= length` 时直接返回 1.0（避免浮点精度问题）。
///
/// # 实时安全
///
/// 纯数值计算，无分配。
#[inline(always)]
pub fn raised_cosine(counter: u32, length: u32) -> f32 {
    if length == 0 {
        return 1.0;
    }
    if counter >= length {
        return 1.0;
    }
    let ratio = counter as f32 / length as f32;
    0.5 * (1.0 - (std::f32::consts::PI * ratio).cos())
}

// ══════════════════════════════════════════════════════════════════════════════
// 交织缓冲混合
// ══════════════════════════════════════════════════════════════════════════════

/// 对交织缓冲执行过渡混合，并逐采样帧推进过渡状态。
///
/// 每帧先调用 `transition.advance()` 取当前混合因子：
///
/// ```text
/// output[f][c] = old[f][c] * (1.0 - factor) + new[f][c] * factor
/// ```
///
/// - `factor` 为 0.0 时输出旧链，1.0 时输出新链。
/// - `transition` 为 `None` 或已结束（`advance()` 返回 `None`）时按 1.0 处理。
/// - `old` 为 `None` 表示旧链输出不可用，旧链分量按 0.0 参与混合。
///
/// 缓冲按交织布局 `[frame * out_channels + channel]` 排列。调用方需保证
/// `out`、`new`（以及 `old` 为 `Some` 时）长度覆盖 `frames * out_channels`。
///
/// # 参数
///
/// - `out`：混合结果写入目标
/// - `old`：旧链输出；`None` 表示旧链不可用
/// - `new`：新链输出
/// - `frames`：本帧采样帧数
/// - `out_channels`：输出通道数
/// - `transition`：过渡状态
///
/// # 实时安全
///
/// 纯数值计算与状态推进，无分配、无锁、无 I/O。
pub(crate) fn mix_interleaved_frame(
    out: &mut [f32],
    old: Option<&[f32]>,
    new: &[f32],
    frames: usize,
    out_channels: usize,
    transition: &mut Option<SmoothingProvider>,
) {
    let n = frames * out_channels;
    let out = &mut out[..n];
    let new = &new[..n];
    let old = old.map(|buf| &buf[..n]);
    for f in 0..frames {
        let factor = transition
            .as_mut()
            .and_then(SmoothingProvider::advance)
            .unwrap_or(1.0);
        let inv_factor = 1.0 - factor;
        let base = f * out_channels;
        for c in 0..out_channels {
            let idx = base + c;
            let old_v = old.map_or(0.0, |buf| buf[idx]);
            out[idx] = old_v * inv_factor + new[idx] * factor;
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// SmoothingProvider — 过渡状态管理
// ══════════════════════════════════════════════════════════════════════════════

/// 过渡混合状态。
///
/// 管理新旧配置之间的平滑过渡：
///
/// ```text
/// Idle → (nextConfig 到达) → Smoothing → (过渡完成) → Idle
/// ```
///
/// `object/apo/process/rt_process.rs` 混合路径通过 `mix_interleaved_frame`
/// 每帧调用 `advance` 获取当前混合因子。
pub struct SmoothingProvider {
    /// 过渡总帧数。
    length: u32,
    /// 当前过渡帧计数。
    counter: u32,
    /// 是否正在过渡中。
    active: bool,
}

impl SmoothingProvider {
    /// 创建新的过渡提供者。
    ///
    /// - `length`：过渡帧数。常见值 = 采样率 / 100（10ms 过渡）。
    pub fn new(length: u32) -> Self {
        Self {
            length,
            counter: 0,
            active: false,
        }
    }

    /// 开始过渡。
    ///
    /// 由 `object/apo/reload.rs` 在检测到新配置可用时调用。
    pub fn begin(&mut self) {
        self.counter = 0;
        self.active = true;
    }

    /// 推进一帧，返回当前混合因子。
    ///
    /// - 返回 `Some(factor)`：过渡进行中
    /// - 返回 `None`：过渡完成或未激活
    ///
    /// 每帧调用一次。`factor` 从 0.0（旧）平滑过渡到 1.0（新）。
    pub fn advance(&mut self) -> Option<f32> {
        if !self.active {
            return None;
        }

        let factor = raised_cosine(self.counter, self.length);
        self.counter += 1;

        if self.counter > self.length {
            self.active = false;
            return Some(1.0);
        }

        Some(factor)
    }

    /// 是否正在过渡中。
    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// 过渡总帧数。
    pub fn length(&self) -> u32 {
        self.length
    }

    /// 当前帧计数。
    pub fn counter(&self) -> u32 {
        self.counter
    }

    /// 进度百分比（0.0..=1.0）。
    #[cfg(test)]
    pub fn progress(&self) -> f32 {
        if self.length == 0 {
            return 1.0;
        }
        (self.counter as f32 / self.length as f32).min(1.0)
    }

    /// 重置到空闲状态。
    #[cfg(test)]
    pub fn reset(&mut self) {
        self.counter = 0;
        self.active = false;
    }

    /// 更改过渡长度（配置变更时可能需要调整）。
    #[cfg(test)]
    pub fn set_length(&mut self, length: u32) {
        self.length = length;
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 常用过渡长度预设
// ══════════════════════════════════════════════════════════════════════════════

/// 根据采样率计算默认过渡帧数（约 10ms，/ EAPO 对齐）。
pub fn default_smoothing_length(sample_rate: u32) -> u32 {
    sample_rate / 100 // 10ms
}

/// 根据采样率计算短过渡帧数（约 10ms）。
#[cfg(test)]
pub fn short_smoothing_length(sample_rate: u32) -> u32 {
    default_smoothing_length(sample_rate)
}

// ══════════════════════════════════════════════════════════════════════════════
// 测试
// ══════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    // ── raised_cosine ───────────────────────────────────────────────────────

    #[test]
    fn raised_cosine_start() {
        let f = raised_cosine(0, 100);
        assert!((f - 0.0).abs() < 1e-6, "expected 0.0, got {f}");
    }

    #[test]
    fn raised_cosine_end() {
        let f = raised_cosine(100, 100);
        assert!((f - 1.0).abs() < 1e-6, "expected 1.0, got {f}");
    }

    #[test]
    fn raised_cosine_midpoint() {
        let f = raised_cosine(50, 100);
        assert!((f - 0.5).abs() < 1e-5, "expected 0.5, got {f}");
    }

    #[test]
    fn raised_cosine_quarter() {
        // cos(PI * 0.25) = cos(45°) = √2/2 ≈ 0.7071
        // 0.5 *(1 - 0.7071) ≈ 0.1464
        let f = raised_cosine(25, 100);
        assert!((f - 0.1464).abs() < 0.001, "expected ~0.1464, got {f}");
    }

    #[test]
    fn raised_cosine_three_quarter() {
        // cos(PI * 0.75) = cos(135°) = -√2/2 ≈ -0.7071
        // 0.5 *(1 -(-0.7071)) ≈ 0.8536
        let f = raised_cosine(75, 100);
        assert!((f - 0.8536).abs() < 0.001, "expected ~0.8536, got {f}");
    }

    #[test]
    fn raised_cosine_beyond_length() {
        let f = raised_cosine(200, 100);
        assert_eq!(f, 1.0);
    }

    #[test]
    fn raised_cosine_zero_length() {
        let f = raised_cosine(0, 0);
        assert_eq!(f, 1.0);
    }

    #[test]
    fn raised_cosine_monotonically_increasing() {
        let length = 480u32;
        let mut prev = 0.0f32;
        for counter in 1..=length {
            let f = raised_cosine(counter, length);
            assert!(
                f >= prev,
                "not monotonic at counter={counter}: {f} < {prev}"
            );
            prev = f;
        }
    }

    #[test]
    fn raised_cosine_symmetry() {
        // f(x) + f(length - x) = 1.0
        let length = 100u32;
        for counter in 0..=length {
            let f1 = raised_cosine(counter, length);
            let f2 = raised_cosine(length - counter, length);
            assert!(
                (f1 + f2 - 1.0).abs() < 1e-6,
                "symmetry broken at counter={counter}: {f1} + {f2} = {}",
                f1 + f2
            );
        }
    }

    // ── mix_interleaved_frame ───────────────────────────────────────────────

    /// 构造处于指定推进步数的过渡状态：下一次 `advance()` 返回
    /// `raised_cosine(counter, length)`。
    fn transition_at(counter: u32, length: u32) -> Option<SmoothingProvider> {
        let mut sp = SmoothingProvider::new(length);
        sp.begin();
        for _ in 0..counter {
            sp.advance();
        }
        Some(sp)
    }

    #[test]
    fn mix_interleaved_factor_zero_is_old() {
        let old = [1.0f32, 2.0, 3.0, 4.0];
        let new = [10.0f32, 20.0, 30.0, 40.0];
        let mut out = [0.0f32; 4];
        let mut transition = transition_at(0, 100);

        // 单帧 4 通道：一帧内各通道共用同一因子（counter=0 → factor=0）。
        mix_interleaved_frame(&mut out, Some(&old), &new, 1, 4, &mut transition);
        assert_eq!(out, old);
    }

    #[test]
    fn mix_interleaved_factor_one_is_new() {
        let old = [1.0f32, 2.0, 3.0, 4.0];
        let new = [10.0f32, 20.0, 30.0, 40.0];
        let mut out = [0.0f32; 4];
        let mut transition = transition_at(100, 100);

        // 单帧 4 通道：counter=length → factor=1.0。
        mix_interleaved_frame(&mut out, Some(&old), &new, 1, 4, &mut transition);
        assert_eq!(out, new);
    }

    #[test]
    fn mix_interleaved_factor_half() {
        let old = [0.0f32, 0.0, 0.0, 0.0];
        let new = [2.0f32, 4.0, 6.0, 8.0];
        let mut out = [0.0f32; 4];
        let mut transition = transition_at(50, 100);

        // 单帧 4 通道：counter=length/2 → factor=0.5。
        mix_interleaved_frame(&mut out, Some(&old), &new, 1, 4, &mut transition);
        for (v, expected) in out.iter().zip([1.0f32, 2.0, 3.0, 4.0]) {
            assert!((v - expected).abs() < 1e-4, "expected {expected}, got {v}");
        }
    }

    #[test]
    fn mix_interleaved_partial_frame() {
        let old = [1.0f32; 8];
        let new = [3.0f32; 8];
        let mut out = [0.0f32; 8];
        let mut transition = transition_at(50, 100);

        mix_interleaved_frame(&mut out, Some(&old), &new, 4, 1, &mut transition);
        for (f, &v) in out.iter().take(4).enumerate() {
            let factor = raised_cosine(50 + f as u32, 100);
            let expected = old[f] * (1.0 - factor) + new[f] * factor;
            assert!(
                (v - expected).abs() < 1e-5,
                "frame {f}: expected {expected}, got {v}"
            );
        }
        assert_eq!(&out[4..], &[0.0; 4]);
    }

    #[test]
    fn mix_interleaved_old_none_uses_zero() {
        let new = [2.0f32, 4.0, 6.0, 8.0];
        let mut out = [9.0f32; 4];
        let mut transition = transition_at(50, 100);

        // old 缺席按 0 参与：输出 = new * factor。
        mix_interleaved_frame(&mut out, None, &new, 1, 4, &mut transition);
        for (v, expected) in out.iter().zip([1.0f32, 2.0, 3.0, 4.0]) {
            assert!((v - expected).abs() < 1e-4, "expected {expected}, got {v}");
        }

        let mut out_zero = [9.0f32; 4];
        let mut transition_zero = transition_at(0, 100);
        mix_interleaved_frame(&mut out_zero, None, &new, 1, 4, &mut transition_zero);
        assert_eq!(out_zero, [0.0; 4]);
    }

    #[test]
    fn mix_interleaved_stereo_channels() {
        // 交织布局：[L0, R0, L1, R1, ...]
        let old = [1.0f32, 10.0, 1.0, 10.0, 1.0, 10.0, 1.0, 10.0];
        let new = [3.0f32, 30.0, 3.0, 30.0, 3.0, 30.0, 3.0, 30.0];
        let mut out = [0.0f32; 8];
        let mut transition = transition_at(50, 100);

        mix_interleaved_frame(&mut out, Some(&old), &new, 4, 2, &mut transition);
        for f in 0..4 {
            let factor = raised_cosine(50 + f as u32, 100);
            let expected_l = 1.0 * (1.0 - factor) + 3.0 * factor;
            let expected_r = 10.0 * (1.0 - factor) + 30.0 * factor;
            assert!((out[f * 2] - expected_l).abs() < 1e-5);
            assert!((out[f * 2 + 1] - expected_r).abs() < 1e-5);
        }
    }

    #[test]
    fn mix_interleaved_without_transition_uses_new() {
        let old = [1.0f32, 2.0, 3.0, 4.0];
        let new = [10.0f32, 20.0, 30.0, 40.0];
        let mut out = [0.0f32; 4];
        let mut transition = None;

        mix_interleaved_frame(&mut out, Some(&old), &new, 4, 1, &mut transition);
        assert_eq!(out, new);
    }

    #[test]
    fn mix_interleaved_advances_per_frame() {
        let old = [0.0f32; 5];
        let new = [1.0f32; 5];
        let mut out = [0.0f32; 5];
        let mut transition = transition_at(0, 4);

        mix_interleaved_frame(&mut out, Some(&old), &new, 5, 1, &mut transition);
        let expected = [0.0f32, 0.1464, 0.5, 0.8536, 1.0];
        for f in 0..5 {
            assert!(
                (out[f] - expected[f]).abs() < 1e-3,
                "frame {f}: expected {}, got {}",
                expected[f],
                out[f]
            );
        }
        let sp = transition.as_ref().unwrap();
        assert_eq!(sp.counter(), 5);
        assert!(!sp.is_active());
    }

    #[test]
    fn mix_interleaved_inactive_transition_uses_new() {
        let old = [1.0f32, 2.0, 3.0, 4.0];
        let new = [10.0f32, 20.0, 30.0, 40.0];
        let mut out = [0.0f32; 4];
        // 未 begin 的过渡处于 inactive：advance() 返回 None，按 factor=1.0 输出新链。
        let mut transition = Some(SmoothingProvider::new(100));

        mix_interleaved_frame(&mut out, Some(&old), &new, 1, 4, &mut transition);
        assert_eq!(out, new);
        assert_eq!(transition.as_ref().unwrap().counter(), 0);
    }

    #[test]
    fn mix_interleaved_zero_frames_leaves_transition_untouched() {
        let mut out: [f32; 0] = [];
        let mut transition = transition_at(0, 100);

        mix_interleaved_frame(&mut out, None, &[], 0, 2, &mut transition);
        let sp = transition.as_ref().unwrap();
        assert_eq!(sp.counter(), 0);
        assert!(sp.is_active());
    }

    #[test]
    fn mix_interleaved_zero_channels_advances_without_writing() {
        let mut out: [f32; 0] = [];
        let mut transition = transition_at(0, 100);

        mix_interleaved_frame(&mut out, None, &[], 2, 0, &mut transition);
        let sp = transition.as_ref().unwrap();
        assert_eq!(sp.counter(), 2);
        assert!(sp.is_active());
    }

    // ── SmoothingProvider ───────────────────────────────────────────────────

    #[test]
    fn smoothing_new_not_active() {
        let sp = SmoothingProvider::new(480);
        assert!(!sp.is_active());
        assert_eq!(sp.length(), 480);
        assert_eq!(sp.counter(), 0);
    }

    #[test]
    fn smoothing_begin_activate() {
        let mut sp = SmoothingProvider::new(480);
        sp.begin();
        assert!(sp.is_active());
        assert_eq!(sp.counter(), 0);
    }

    #[test]
    fn smoothing_advance_returns_factor() {
        let mut sp = SmoothingProvider::new(100);
        sp.begin();

        let f0 = sp.advance().unwrap();
        assert!((f0 - 0.0).abs() < 1e-6);
        assert_eq!(sp.counter(), 1);

        let f50 = sp.advance().unwrap();
        // counter=1, length=100, not at midpoint yet
        assert!(f50 > 0.0);
    }

    #[test]
    fn smoothing_completes() {
        let mut sp = SmoothingProvider::new(10);
        sp.begin();

        let mut last_factor = 0.0;
        for _ in 0..10 {
            let f = sp.advance().unwrap();
            assert!(f >= last_factor, "not monotonic: {f} < {last_factor}");
            last_factor = f;
        }

        // 第 11 次：counter=10 > length=10 → 返回 1.0 并停止
        let f = sp.advance().unwrap();
        assert!((f - 1.0).abs() < 1e-6);
        assert!(!sp.is_active());
    }

    #[test]
    fn smoothing_advance_returns_none_when_inactive() {
        let mut sp = SmoothingProvider::new(100);
        assert!(sp.advance().is_none());
    }

    #[test]
    fn per_sample_advance_completes_in_length_samples() {
        // 热重载过渡按采样推进：480 次 advance 内完成（10ms @ 48k），单调无跳变。
        let length = 480u32;
        let mut sp = SmoothingProvider::new(length);
        sp.begin();

        let mut steps = 0u32;
        let mut last = 0.0f32;
        while sp.is_active() {
            let factor = sp.advance().unwrap_or(1.0);
            assert!(factor >= last, "factor 必须单调递增");
            last = factor;
            steps += 1;
            assert!(steps <= length + 1, "过渡超过 length+1 步");
        }

        assert_eq!(steps, length + 1);
        assert!((last - 1.0).abs() < 1e-6);
    }

    #[test]
    fn smoothing_progress() {
        let mut sp = SmoothingProvider::new(100);
        sp.begin();

        assert_eq!(sp.progress(), 0.0);

        for _ in 0..50 {
            sp.advance();
        }
        assert!((sp.progress() - 0.5).abs() < 0.01);
    }

    #[test]
    fn smoothing_reset() {
        let mut sp = SmoothingProvider::new(100);
        sp.begin();
        sp.advance();
        sp.advance();

        sp.reset();
        assert!(!sp.is_active());
        assert_eq!(sp.counter(), 0);
    }

    #[test]
    fn smoothing_set_length() {
        let mut sp = SmoothingProvider::new(100);
        sp.set_length(200);
        assert_eq!(sp.length(), 200);
    }

    // ── 完整过渡流程模拟 ────────────────────────────────────────────────────

    #[test]
    fn simulate_config_transition() {
        let frames = 100usize;
        let mut sp = SmoothingProvider::new(frames as u32);
        sp.begin();
        let mut transition = Some(sp);

        // 单声道交织缓冲：旧配置输出 1.0，新配置输出 2.0。
        let old_output = vec![1.0f32; frames];
        let new_output = vec![2.0f32; frames];
        let mut mixed = vec![0.0f32; frames];

        mix_interleaved_frame(
            &mut mixed,
            Some(&old_output),
            &new_output,
            frames,
            1,
            &mut transition,
        );

        // 逐帧推进：首帧纯旧配置，末帧 factor 接近 1.0（≈ 新配置）。
        assert_eq!(mixed[0], 1.0);
        for (f, &v) in mixed.iter().enumerate() {
            assert!(
                (1.0..=2.0).contains(&v),
                "sample {f} outside [1.0, 2.0]: {v}"
            );
        }
        assert!(
            (mixed[frames - 1] - 2.0).abs() < 0.01,
            "last sample expected ~2.0, got {}",
            mixed[frames - 1]
        );
    }

    #[test]
    fn simulate_transition_no_discontinuity() {
        let length = 480u32;
        let mut sp = SmoothingProvider::new(length);
        sp.begin();

        let mut prev_factor = 0.0f32;
        let max_step = 0.05; // 最大允许单步跳变

        for _ in 0..length {
            let factor = sp.advance().unwrap();
            let step = (factor - prev_factor).abs();
            assert!(
                step <= max_step,
                "discontinuity: factor jumped from {prev_factor} to {factor} (step={step})"
            );
            prev_factor = factor;
        }
    }

    // ── 预设 ────────────────────────────────────────────────────────────────

    #[test]
    fn default_smoothing_length_48k() {
        assert_eq!(default_smoothing_length(48000), 480); // 10ms
    }

    #[test]
    fn default_smoothing_length_441k() {
        assert_eq!(default_smoothing_length(44100), 441); // 10ms
    }

    #[test]
    fn short_smoothing_length_48k() {
        assert_eq!(short_smoothing_length(48000), 480); // 10ms
    }

    #[test]
    fn short_smoothing_length_96k() {
        assert_eq!(short_smoothing_length(96000), 960); // 10ms
    }
}
