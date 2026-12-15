//! pipeline/dsp/loudness.rs — ISO 226 等响曲线
//!
//! 实现 `LoudnessCorrection:` 命令。
//!
//! 根据 ISO 226:2003 标准，根据播放音量（phon）自动调整频率响应，
//! 模拟人耳在不同声压级下的感知差异。
//!
//! 实现方式：
//! 1. 预计算 ISO 226 曲线（在 `initialize` 中，非实时路径）
//! 2. 用多段 biquad（GraphicEq）拟合等响曲线
//! 3. `process` 时通过 biquad 级联执行 EQ 调整
//!
//! 当前为简化实现：以 1/3 倍频程 GraphicEq 近似 ISO 226 等响曲线；
//! 完整查表与曲线拟合见 CHANGELOG 的 roadmap。

use crate::pipeline::dsp::biquad::{BiquadFilter, BiquadStructure, BiquadType, compute_coeffs};
use crate::pipeline::dsp::filter::Filter;
use crate::pipeline::dsp::math::clamp_gain_db;

// ── 参数模型（随实现；聚合见 `dsp::model` 的 re-export）────────────────────

/// 等响校正。
#[derive(Debug, Clone, Copy)]
pub struct LoudnessParams {
    pub phon: f32,
    pub reference_phon: f32,
}

/// 等响曲线滤波器。
#[derive(Debug)]
pub struct LoudnessFilter {
    /// 目标声压级（phon）。
    phon: f32,
    /// 参考声压级（phon），曲线在此处为平直。
    reference_phon: f32,
    /// 各频段 biquad。
    biquads: Vec<BiquadFilter>,
    /// 本滤波器作用的平面通道槽位（`Channel:` 选择，空 = 顺序 0..N）。
    channel_indices: Vec<usize>,
    /// 补偿开关（默认开；关 = 无补偿，直通）。
    enabled: bool,
}

/// ISO 226 标准 1/3 倍频程中心频率。
const ISO_FREQUENCIES: [f32; 29] = [
    20.0, 25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0,
    500.0, 630.0, 800.0, 1000.0, 1250.0, 1600.0, 2000.0, 2500.0, 3150.0, 4000.0, 5000.0, 6300.0,
    8000.0, 10000.0, 12500.0,
];

impl LoudnessFilter {
    /// 创建等响曲线滤波器。
    ///
    /// - `phon`：目标声压级（phon），典型值 40–80
    /// - `reference_phon`：参考声压级，曲线在此处为平直（默认 80 phon）
    pub fn new(phon: f32, reference_phon: f32) -> Self {
        Self {
            phon,
            reference_phon,
            biquads: Vec::new(),
            channel_indices: Vec::new(),
            enabled: true,
        }
    }

    /// 设置补偿开关（`Loudness: on|off` / APP 未来接口）。
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// 当前开关状态。
    #[cfg(test)]
    pub fn enabled(&self) -> bool {
        self.enabled
    }
}

impl Filter for LoudnessFilter {
    fn initialize(&mut self, sample_rate: u32, channel_names: &[String]) -> Option<Vec<String>> {
        self.biquads.clear();

        // 开关关 → 无补偿（直通，不建任何 biquad）。
        if !self.enabled {
            return None;
        }

        let diff = self.phon - self.reference_phon;
        if diff.abs() < 0.1 {
            // 参考级别：保持原样
            return None;
        }

        // 简化 ISO 226 曲线拟合：低频 boost/cut + 高频微调
        // （完整查表见 CHANGELOG 的 roadmap）
        for &freq in ISO_FREQUENCIES.iter() {
            let gain = iso_226_approx(freq, diff);
            if gain.abs() > 0.05 {
                let coeffs = compute_coeffs(
                    BiquadType::Peaking,
                    freq,
                    gain,
                    1.414, // Q ≈ sqrt(2)，1/3 倍频程
                    sample_rate,
                );
                let mut bq = BiquadFilter::new(coeffs, BiquadStructure::DirectFormIITransposed);
                bq.set_channel_indices(&self.channel_indices);
                bq.initialize(sample_rate, channel_names);
                self.biquads.push(bq);
            }
        }

        None
    }

    fn process(&mut self, samples: &mut [Vec<f32>], frame_count: usize) {
        for bq in self.biquads.iter_mut() {
            bq.process(samples, frame_count);
        }
    }

    fn latency(&self) -> u32 {
        0
    }

    fn set_channel_indices(&mut self, indices: &[usize]) {
        self.channel_indices = indices.to_vec();
    }

    fn reset(&mut self) {
        for bq in self.biquads.iter_mut() {
            bq.reset();
        }
    }
}

/// 简化的 ISO 226 曲线近似。
///
/// `phon_diff` 是目标 phon 减参考 phon。返回该频率的增益调整量（dB）：
/// 目标声压级低于参考级时人耳对低频更不敏感，低频取正增益提升；
/// 目标声压级高于参考级时取负增益削减。
///
/// 这是一个粗糙的近似，完整实现需要 ISO 226 查表 + 插值。
fn iso_226_approx(freq: f32, phon_diff: f32) -> f32 {
    // 低频需要更多补偿，高频需要少量补偿
    // 基于等响曲线的一般特征
    let freq_factor = if freq < 200.0 {
        // 低频：补偿量随频率降低而增大
        let normalized = (200.0 / freq).log10(); // 0 at 200Hz, ~1 at 20Hz
        normalized * 0.8
    } else if freq > 6000.0 {
        // 高频：少量补偿
        let normalized = (freq / 6000.0).log10();
        normalized * 0.3
    } else {
        // 中频：补偿量小
        0.05
    };

    clamp_gain_db(-phon_diff * freq_factor)
}

// ══════════════════════════════════════════════════════════════════════════════
// 测试
// ══════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo_names() -> Vec<String> {
        vec!["L".into(), "R".into()]
    }

    // ── LoudnessFilter ──────────────────────────────────────────────────────

    #[test]
    fn reference_phon_passthrough() {
        let mut filter = LoudnessFilter::new(80.0, 80.0);
        filter.initialize(48000, &stereo_names());

        // 参考级别：无 biquad 创建
        assert!(filter.biquads.is_empty());

        let mut samples = vec![vec![1.0, 2.0, 3.0], vec![0.5, 1.0, 1.5]];
        let input = samples.clone();
        filter.process(&mut samples, 3);

        assert_eq!(samples, input);
    }

    #[test]
    fn low_phon_creates_eq() {
        let mut filter = LoudnessFilter::new(40.0, 80.0);
        filter.initialize(48000, &stereo_names());

        // 40 phon vs 80 phon reference → 应创建低频 boost 段
        assert!(!filter.biquads.is_empty());
    }

    #[test]
    fn silence_stays_silent() {
        let mut filter = LoudnessFilter::new(40.0, 80.0);
        filter.initialize(48000, &stereo_names());

        let mut samples = vec![vec![0.0f32; 200]; 2];
        filter.process(&mut samples, 200);

        for &v in samples[0].iter().take(200) {
            assert!(v.abs() < 1e-10);
        }
    }

    #[test]
    fn latency_zero() {
        let filter = LoudnessFilter::new(40.0, 80.0);
        assert_eq!(filter.latency(), 0);
    }

    #[test]
    fn enabled_by_default() {
        let filter = LoudnessFilter::new(40.0, 80.0);
        assert!(filter.enabled());
    }

    #[test]
    fn disabled_switch_is_passthrough() {
        let mut filter = LoudnessFilter::new(40.0, 80.0);
        filter.set_enabled(false);
        assert!(!filter.enabled());
        filter.initialize(48000, &stereo_names());

        // 关 → 无 biquad、逐位直通。
        assert!(filter.biquads.is_empty());
        let mut samples = vec![vec![1.0, 2.0, 3.0], vec![0.5, 1.0, 1.5]];
        let input = samples.clone();
        filter.process(&mut samples, 3);
        assert_eq!(samples, input);
    }

    /// 等响补偿方向：目标声压级低于参考级时低频取正增益（小音量提升低频），
    /// 高于参考级时低频取负增益；参考级平直。
    #[test]
    fn iso_226_compensation_direction() {
        // 40 phon 相对 80 phon 参考：低频提升、高频提升、中频微调。
        assert!(
            iso_226_approx(50.0, -40.0) > 0.0,
            "小音量 50Hz 应提升，got {}",
            iso_226_approx(50.0, -40.0)
        );
        assert!(
            iso_226_approx(50.0, -40.0) > 10.0,
            "40 phon 相对 80 phon 的 50Hz 提升应显著，got {}",
            iso_226_approx(50.0, -40.0)
        );
        assert!(iso_226_approx(10000.0, -40.0) > 0.0);
        assert!(iso_226_approx(1000.0, -40.0) > 0.0);
        // 反向（目标高于参考）：补偿方向翻转。
        assert!(iso_226_approx(50.0, 40.0) < 0.0);
        assert!(iso_226_approx(10000.0, 40.0) < 0.0);
        // 参考级：平直。
        assert_eq!(iso_226_approx(50.0, 0.0), 0.0);
    }

    /// 喂大信号后 reset，再喂零输出全零（等响 biquad 状态已清）。
    #[test]
    fn reset_clears_biquad_state() {
        let mut filter = LoudnessFilter::new(40.0, 80.0);
        filter.initialize(48000, &stereo_names());
        let mut loud = vec![vec![0.8f32; 256]; 2];
        filter.process(&mut loud, 256);
        filter.reset();
        let mut zeros = vec![vec![0.0f32; 256]; 2];
        filter.process(&mut zeros, 256);
        for ch in &zeros {
            for &v in ch {
                assert!(v.abs() < 1e-12, "reset 后应全零，got {v}");
            }
        }
    }

    /// 40 phon / 80 phon 参考的滤波器把 50 Hz 正弦放大，且参考级输出等于输入。
    #[test]
    fn low_phon_boosts_bass_rms() {
        let sr = 48_000u32;
        let frames = 48_000usize;
        let mut filter = LoudnessFilter::new(40.0, 80.0);
        filter.initialize(sr, &stereo_names());
        let mut samples = vec![vec![0.0f32; frames]; 2];
        for i in 0..frames {
            let v = 0.25 * (std::f32::consts::TAU * 50.0 * i as f32 / sr as f32).sin();
            samples[0][i] = v;
            samples[1][i] = v;
        }
        let in_rms = (0.25f32 * 0.25 / 2.0).sqrt();
        filter.process(&mut samples, frames);
        let start = frames / 2;
        let out_rms = (samples[0][start..].iter().map(|x| x * x).sum::<f32>()
            / (frames - start) as f32)
            .sqrt();
        assert!(
            out_rms > in_rms * 1.1,
            "40 phon 50Hz 输出应大于输入：in {in_rms:.4} out {out_rms:.4}"
        );
    }
}
