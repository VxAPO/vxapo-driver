//! pipeline/dsp/biquad.rs — 双二阶滤波器基础实现
//!
//! 提供三种经典双二阶结构：
//! - Direct Form I（直接形式 I）
//! - Direct Form II（直接形式 II）
//! - Direct Form II Transposed（转置直接形式 II，生产默认）
//!
//! 系数计算：均基于传递函数 H(z) 的标准公式（RBJ Audio EQ Cookbook），
//! **全程 f64 中间计算**，消除 `fc << sr` 时 `cos(w0) ≈ 1` 的精度丢失；
//! 完成后做有限性 + 极点稳定性校验，非法回退直通（P0 护栏）。
//!
//! 生产路径（DF2T）使用 `repr(C)` f64 `BiquadState`：16 字节固定布局、
//! FMA 单指令、硬件 FTZ/DAZ 下省略逐采样冲刷次正规数。
//!
//! 此模块仅依赖 `f32/f64`、`Filter` trait 与 `dsp/math.rs`，不依赖 Windows API。

use crate::pipeline::dsp::filter::Filter;
use crate::pipeline::dsp::math::{
    FILTER_CUT_FLOOR_DB, FILTER_FREQ_MAX_RATIO, FILTER_FREQ_MIN_HZ, Q_MAX, Q_MIN, clamp_gain_db,
    is_stable_biquad, warn_rate_limited,
};
use crate::pipeline::realtime::contract::RtSafe;

// ══════════════════════════════════════════════════════════════════════════════
// Biquad 系数
// ══════════════════════════════════════════════════════════════════════════════

/// 双二阶滤波器系数。
///
/// 标准传递函数：
/// ```text
///        b0 + b1*z^-1 + b2*z^-2
/// H(z) = ------------------------
///        a0 + a1*z^-1 + a2*z^-2
/// ```
///
/// `a0` 归一化为 1.0（所有系数已除以 a0）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BiquadCoeffs {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    pub a1: f32,
    pub a2: f32,
}

impl BiquadCoeffs {
    /// 直通系数（不修改信号）。
    pub const BYPASS: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    /// 检查系数是否有效（非 NaN / Inf）。
    pub fn is_valid(&self) -> bool {
        self.b0.is_finite()
            && self.b1.is_finite()
            && self.b2.is_finite()
            && self.a1.is_finite()
            && self.a2.is_finite()
    }
}

impl Default for BiquadCoeffs {
    fn default() -> Self {
        Self::BYPASS
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 系数计算函数（供 hp_lp / peq / graph_eq 使用）
// ══════════════════════════════════════════════════════════════════════════════

/// 滤波器类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BiquadType {
    Peaking,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
    /// 带通。生产路径不构造，测试用于验证系数公式。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "生产路径不构造，测试验证系数公式")
    )]
    BandPass,
    /// 陷波。生产路径不构造，测试用于验证系数公式。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "生产路径不构造，测试验证系数公式")
    )]
    Notch,
    /// 全通。生产路径不构造，测试用于验证系数公式。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "生产路径不构造，测试验证系数公式")
    )]
    AllPass,
}

/// 计算双二阶系数。
///
/// # 参数
///
/// - `filter_type`：滤波器类型
/// - `fc`：中心/截止频率（Hz），自动 clamp 到 `[FILTER_FREQ_MIN_HZ, 0.45*sr]`
/// - `gain_db`：增益（dB），经 `clamp_gain_db`（Peaking / LowShelf / HighShelf 用于目标电平；
///   LowPass / HighPass 把增益乘到通带，0 dB 时保持纯滤波行为）
/// - `q`：品质因数，自动 clamp 到 `[Q_MIN, Q_MAX]`
/// - `sample_rate`：采样率（Hz），0 → 直通
///
/// 所有公式基于 Robert Bristow-Johnson 的 Audio EQ Cookbook，
/// **全程 f64 中间计算**，最后转 f32。
/// 归一化后做有限性 + 极点稳定性校验，非法回退 `BYPASS`（P0 护栏）。
pub fn compute_coeffs(
    filter_type: BiquadType,
    fc: f32,
    gain_db: f32,
    q: f32,
    sample_rate: u32,
) -> BiquadCoeffs {
    if sample_rate == 0 {
        return BiquadCoeffs::BYPASS;
    }

    // 入口校验 + clamp（非 RT 路径）。
    let fc = fc.clamp(
        FILTER_FREQ_MIN_HZ,
        (sample_rate as f32 * FILTER_FREQ_MAX_RATIO).max(FILTER_FREQ_MIN_HZ),
    );
    let q = q.clamp(Q_MIN, Q_MAX);
    let gain_db = clamp_gain_db(gain_db);
    if !fc.is_finite() {
        return BiquadCoeffs::BYPASS;
    }

    let sr = sample_rate as f64;
    let f = fc as f64;
    let qq = q as f64;
    let mut g = gain_db as f64;

    // 深切地板回退：负增益（如 -120 dB）极点贴单位圆不稳定时，不整段直通，
    // 而是回退到 -60 dB 的稳定深切（该频段几乎静音但确有切除效果）。
    let mut floor_tried = false;
    loop {
        if let Some(coeffs) = normalize_checked(compute_raw(filter_type, f, qq, g, sr)) {
            return coeffs;
        }
        if !floor_tried && g < FILTER_CUT_FLOOR_DB as f64 {
            g = FILTER_CUT_FLOOR_DB as f64;
            floor_tried = true;
            continue;
        }
        warn_rate_limited(
            "biquad_unstable",
            "biquad 系数超出稳定范围，已回退直通（含深切地板 -60 dB 仍不稳定）",
        );
        return BiquadCoeffs::BYPASS;
    }
}

/// RBJ 公式原始系数（f64，未归一化）。
fn compute_raw(
    filter_type: BiquadType,
    f: f64,
    qq: f64,
    g: f64,
    sr: f64,
) -> (f64, f64, f64, f64, f64, f64) {
    let w0 = 2.0 * std::f64::consts::PI * f / sr;
    let cos_w0 = w0.cos();
    let sin_w0 = w0.sin();
    let alpha = sin_w0 / (2.0 * qq);

    // 增益因子：`sqrt_a` 两次相乘恒等于 `10^(dB/40)`，统一路径避免大增益下 `a²` 溢出。
    let sqrt_a = 10.0_f64.powf(g / 80.0);
    let a = sqrt_a * sqrt_a;

    match filter_type {
        BiquadType::Peaking => {
            let b0 = 1.0 + alpha * a;
            let b1 = -2.0 * cos_w0;
            let b2 = 1.0 - alpha * a;
            let a0 = 1.0 + alpha / a;
            let a1 = -2.0 * cos_w0;
            let a2 = 1.0 - alpha / a;
            (b0, b1, b2, a0, a1, a2)
        }
        BiquadType::LowShelf => {
            let sq = 2.0 * a.sqrt() * alpha;
            let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + sq);
            let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
            let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - sq);
            let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + sq;
            let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
            let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - sq;
            (b0, b1, b2, a0, a1, a2)
        }
        BiquadType::HighShelf => {
            let sq = 2.0 * a.sqrt() * alpha;
            let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + sq);
            let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
            let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - sq);
            let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + sq;
            let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
            let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - sq;
            (b0, b1, b2, a0, a1, a2)
        }
        BiquadType::LowPass => {
            // gain_db 作用于“通过部分”：整体通带乘线性增益（0 dB 时恒为 1，行为不变）。
            let lin = 10.0_f64.powf(g / 20.0);
            let b0 = (1.0 - cos_w0) / 2.0 * lin;
            let b1 = (1.0 - cos_w0) * lin;
            let b2 = (1.0 - cos_w0) / 2.0 * lin;
            let a0 = 1.0 + alpha;
            let a1 = -2.0 * cos_w0;
            let a2 = 1.0 - alpha;
            (b0, b1, b2, a0, a1, a2)
        }
        BiquadType::HighPass => {
            let lin = 10.0_f64.powf(g / 20.0);
            let b0 = (1.0 + cos_w0) / 2.0 * lin;
            let b1 = -(1.0 + cos_w0) * lin;
            let b2 = (1.0 + cos_w0) / 2.0 * lin;
            let a0 = 1.0 + alpha;
            let a1 = -2.0 * cos_w0;
            let a2 = 1.0 - alpha;
            (b0, b1, b2, a0, a1, a2)
        }
        BiquadType::BandPass => {
            let b0 = alpha;
            let b1 = 0.0;
            let b2 = -alpha;
            let a0 = 1.0 + alpha;
            let a1 = -2.0 * cos_w0;
            let a2 = 1.0 - alpha;
            (b0, b1, b2, a0, a1, a2)
        }
        BiquadType::Notch => {
            let b0 = 1.0;
            let b1 = -2.0 * cos_w0;
            let b2 = 1.0;
            let a0 = 1.0 + alpha;
            let a1 = -2.0 * cos_w0;
            let a2 = 1.0 - alpha;
            (b0, b1, b2, a0, a1, a2)
        }
        BiquadType::AllPass => {
            let b0 = 1.0 - alpha;
            let b1 = -2.0 * cos_w0;
            let b2 = 1.0 + alpha;
            let a0 = 1.0 + alpha;
            let a1 = -2.0 * cos_w0;
            let a2 = 1.0 - alpha;
            (b0, b1, b2, a0, a1, a2)
        }
    }
}

/// 归一化系数（除以 a0），带有限性 + 稳定性护栏。
///
/// `None` = 非法/不稳定（调用方决定回退策略）。
fn normalize_checked(
    (b0, b1, b2, a0, a1, a2): (f64, f64, f64, f64, f64, f64),
) -> Option<BiquadCoeffs> {
    if !a0.is_finite() || a0.abs() < 1e-30 {
        return None;
    }

    let inv_a0 = 1.0 / a0;
    let coeffs = BiquadCoeffs {
        b0: (b0 * inv_a0) as f32,
        b1: (b1 * inv_a0) as f32,
        b2: (b2 * inv_a0) as f32,
        a1: (a1 * inv_a0) as f32,
        a2: (a2 * inv_a0) as f32,
    };

    if !coeffs.is_valid() || !is_stable_biquad(coeffs.a1, coeffs.a2) {
        return None;
    }

    Some(coeffs)
}

// ══════════════════════════════════════════════════════════════════════════════
// BiquadState（生产 DF2T 状态，f64）
// ══════════════════════════════════════════════════════════════════════════════

/// DF2T 转置直接形式 II 的通道状态（f64）。
///
/// `repr(C)`：`s1/s2` 两个 f64，固定 16 字节、8 字节对齐，无 tag/padding；
/// 31 段级联数组 496 B 连续内存，cache 友好。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BiquadState {
    s1: f64,
    s2: f64,
}

impl BiquadState {
    /// 创建零状态。
    #[inline]
    pub fn new() -> Self {
        Self { s1: 0.0, s2: 0.0 }
    }

    /// 清零状态。
    #[inline]
    pub fn clear(&mut self) {
        self.s1 = 0.0;
        self.s2 = 0.0;
    }

    /// 处理单个采样（DF2T，f64 FMA）。
    ///
    /// 输出非有限时清零本通道状态并返回 0.0（哨声兜底，正常路径不命中）。
    #[inline]
    pub fn process_sample(&mut self, coeffs: &BiquadCoeffs, input: f32) -> f32 {
        let x = input as f64;
        let b0 = coeffs.b0 as f64;
        let b1 = coeffs.b1 as f64;
        let b2 = coeffs.b2 as f64;
        let a1 = coeffs.a1 as f64;
        let a2 = coeffs.a2 as f64;

        let out = b0.mul_add(x, self.s1);
        self.s1 = b1.mul_add(x, (-a1).mul_add(out, self.s2));
        self.s2 = b2.mul_add(x, -(a2 * out));

        let out32 = out as f32;
        if !out32.is_finite() {
            self.clear();
            0.0
        } else {
            out32
        }
    }
}

impl Default for BiquadState {
    fn default() -> Self {
        Self::new()
    }
}

/// 立体声水平 SIMD：当滤波器自身作用域恰好为 2 个通道时（默认立体声，
/// 或显式 `Channel: L R` 选中两个通道），两个通道共用同一份系数，
/// 用 `__m128d` 两路 f64 并行处理。
///
/// **注意**：`Channel:` 语义是选择通道应用滤波。若作用域为 1 个通道
/// （如 `Channel: L` 或 `Channel: R`），`num_channels == 1`，本路径不触发，
/// 由标量路径处理，不会误碰另一通道。
///
/// 平面缓冲布局下每采样需要 2 次装载 + 2 次提取，但滤波器算术（5 次乘加/通道）
/// 合并为 1 条指令/操作，整体指令数约为标量的 55%–65%。
/// FMA 可用时与标量 `mul_add` 路径结果逐位一致；SSE2 回退误差 < 1e-9 量级。
#[cfg(target_arch = "x86_64")]
mod simd_df2t {
    use super::{BiquadCoeffs, BiquadState};
    use std::arch::x86_64::*;

    /// SSE2 回退：mul + add（x86_64 基线指令）。
    #[inline(always)]
    unsafe fn step_sse2(
        coeffs: &BiquadCoeffs,
        s1: __m128d,
        s2: __m128d,
        x: __m128d,
    ) -> (__m128d, __m128d, __m128d) {
        // SAFETY: SSE2 是 x86_64 基线指令集，本函数可在任何 x86_64 目标上执行；
        // coeffs 为有效引用，仅读取标量字段。
        unsafe {
            let b0 = _mm_set1_pd(coeffs.b0 as f64);
            let b1 = _mm_set1_pd(coeffs.b1 as f64);
            let b2 = _mm_set1_pd(coeffs.b2 as f64);
            let na1 = _mm_set1_pd(-(coeffs.a1 as f64));
            let a2 = _mm_set1_pd(coeffs.a2 as f64);

            let out = _mm_add_pd(_mm_mul_pd(b0, x), s1);
            let new_s1 = _mm_add_pd(_mm_add_pd(_mm_mul_pd(b1, x), _mm_mul_pd(na1, out)), s2);
            // 标量语义：s2 = b2*x - a2*out（逐项乘后相减）。
            let new_s2 = _mm_sub_pd(_mm_mul_pd(b2, x), _mm_mul_pd(a2, out));
            (out, new_s1, new_s2)
        }
    }

    /// FMA 路径：与标量 `mul_add` 表达式逐位一致。
    #[target_feature(enable = "fma")]
    #[inline]
    unsafe fn step_fma(
        coeffs: &BiquadCoeffs,
        s1: __m128d,
        s2: __m128d,
        x: __m128d,
    ) -> (__m128d, __m128d, __m128d) {
        let b0 = _mm_set1_pd(coeffs.b0 as f64);
        let b1 = _mm_set1_pd(coeffs.b1 as f64);
        let b2 = _mm_set1_pd(coeffs.b2 as f64);
        let na1 = _mm_set1_pd(-(coeffs.a1 as f64));
        let a2 = _mm_set1_pd(coeffs.a2 as f64);

        let out = _mm_fmadd_pd(b0, x, s1);
        let new_s1 = _mm_fmadd_pd(b1, x, _mm_fmadd_pd(na1, out, s2));
        // 与标量 `b2.mul_add(x, -(a2 * out))` 一致：先算 a2*out，再融合。
        let new_s2 = _mm_fmsub_pd(b2, x, _mm_mul_pd(a2, out));
        (out, new_s1, new_s2)
    }

    /// 处理一个立体声采样对。返回(L, R)。
    ///
    /// # Safety
    ///
    /// `st0/st1` 必须指向已初始化的左右通道状态；`use_fma` 必须来自
    /// `detect_fma()` 的缓存结果（false 时保证不调用 FMA 指令）。
    #[inline(always)]
    pub(super) unsafe fn process_sample(
        coeffs: &BiquadCoeffs,
        st0: &mut BiquadState,
        st1: &mut BiquadState,
        x_l: f32,
        x_r: f32,
        use_fma: bool,
    ) -> (f32, f32) {
        // SAFETY: SSE2 是 x86_64 基线指令集，下列 _mm_* 装载/提取在任何 x86_64
        // 目标上均安全；step_fma 的前提由 use_fma（非 RT 路径经 detect_fma 探测
        // 并缓存）保证；st0/st1 为已初始化的有效状态引用（见函数 Safety 契约）。
        unsafe {
            let x = _mm_set_pd(x_r as f64, x_l as f64);
            let s1 = _mm_set_pd(st1.s1, st0.s1);
            let s2 = _mm_set_pd(st1.s2, st0.s2);

            let (out, new_s1, new_s2) = if use_fma {
                step_fma(coeffs, s1, s2, x)
            } else {
                step_sse2(coeffs, s1, s2, x)
            };

            st0.s1 = _mm_cvtsd_f64(new_s1);
            st1.s1 = _mm_cvtsd_f64(_mm_unpackhi_pd(new_s1, new_s1));
            st0.s2 = _mm_cvtsd_f64(new_s2);
            st1.s2 = _mm_cvtsd_f64(_mm_unpackhi_pd(new_s2, new_s2));

            let mut out_l = _mm_cvtsd_f64(out) as f32;
            let mut out_r = _mm_cvtsd_f64(_mm_unpackhi_pd(out, out)) as f32;
            if !out_l.is_finite() {
                st0.clear();
                out_l = 0.0;
            }
            if !out_r.is_finite() {
                st1.clear();
                out_r = 0.0;
            }
            (out_l, out_r)
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 滤波器结构体（三种结构）
// ══════════════════════════════════════════════════════════════════════════════

/// 双二阶滤波器结构类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BiquadStructure {
    /// 直接形式 I（最直观，两组延迟线）。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "生产默认用转置形式，测试覆盖各形式")
    )]
    DirectFormI,
    /// 直接形式 II（一组延迟线，节省内存）。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "生产默认用转置形式，测试覆盖各形式")
    )]
    DirectFormII,
    /// 转置直接形式 II（数值最稳定，EqualizerAPO 默认，生产推荐）。
    DirectFormIITransposed,
}

/// 探测当前 CPU 是否支持 FMA（非 RT 控制路径调用，结果缓存到 `BiquadFilter`）。
#[cfg(target_arch = "x86_64")]
fn detect_fma() -> bool {
    std::is_x86_feature_detected!("fma")
}

/// 非 x86_64 目标没有 FMA 分支，固定返回 false。
#[cfg(not(target_arch = "x86_64"))]
fn detect_fma() -> bool {
    false
}

/// 双二阶滤波器。
///
/// 对每个通道维护独立的状态。
/// - DF1 / DF2：兼容/测试路径，f32 状态数组；
/// - DF2T：生产路径，`Vec<BiquadState>`（f64，FMA，NaN 兜底）。
#[derive(Debug)]
pub struct BiquadFilter {
    /// 系数。
    coeffs: BiquadCoeffs,
    /// 结构类型。
    structure: BiquadStructure,
    /// 通道数（initialize 时确定）。
    num_channels: usize,
    /// 是否启用 FMA：`new` / `initialize` 在非 RT 路径探测并缓存，`process` 直接读取。
    #[cfg_attr(
        not(target_arch = "x86_64"),
        expect(
            dead_code,
            reason = "非 x86_64 目标走标量路径，FMA 标志只在 x86_64 SIMD 分支读取"
        )
    )]
    use_fma: bool,
    /// 本滤波器作用的平面通道槽位（`Channel:` 选择，空 = 顺序 0..N）。
    channel_indices: Vec<usize>,
    /// Direct Form I 状态：`x[n-1]`, `x[n-2]` per channel。
    df1_x: Vec<[f32; 2]>,
    /// Direct Form I 状态：`y[n-1]`, `y[n-2]` per channel。
    df1_y: Vec<[f32; 2]>,
    /// Direct Form II 状态：`w[n-1]`, `w[n-2]` per channel（f32，兼容路径）。
    df2_w: Vec<[f32; 2]>,
    /// Direct Form II Transposed 状态（生产路径，f64）。
    df2t_states: Vec<BiquadState>,
}

impl BiquadFilter {
    /// 创建新的双二阶滤波器。
    pub fn new(coeffs: BiquadCoeffs, structure: BiquadStructure) -> Self {
        Self {
            coeffs,
            structure,
            num_channels: 0,
            use_fma: detect_fma(),
            channel_indices: Vec::new(),
            df1_x: Vec::new(),
            df1_y: Vec::new(),
            df2_w: Vec::new(),
            df2t_states: Vec::new(),
        }
    }

    /// 更新系数（参数变化时立即切换；平滑过渡见 CHANGELOG 的 roadmap）。
    #[cfg(test)]
    pub fn set_coeffs(&mut self, coeffs: BiquadCoeffs) {
        self.coeffs = coeffs;
    }

    /// 获取当前系数。测试用于断言系数更新。
    #[cfg_attr(not(test), expect(dead_code, reason = "测试用于断言系数更新"))]
    pub fn coeffs(&self) -> BiquadCoeffs {
        self.coeffs
    }

    /// 重置状态（延迟线清零）。
    pub fn reset_state(&mut self) {
        for s in self.df1_x.iter_mut() {
            *s = [0.0; 2];
        }
        for s in self.df1_y.iter_mut() {
            *s = [0.0; 2];
        }
        for s in self.df2_w.iter_mut() {
            *s = [0.0; 2];
        }
        for s in self.df2t_states.iter_mut() {
            s.clear();
        }
    }

    /// Direct Form I 处理单采样。
    #[inline]
    fn process_df1(&mut self, ch: usize, input: f32) -> f32 {
        let c = &self.coeffs;
        let x = &mut self.df1_x[ch];
        let y = &mut self.df1_y[ch];

        let out = c.b0 * input + c.b1 * x[0] + c.b2 * x[1] - c.a1 * y[0] - c.a2 * y[1];

        x[1] = x[0];
        x[0] = input;
        y[1] = y[0];
        y[0] = out;

        out
    }

    /// Direct Form II 处理单采样。
    #[inline]
    fn process_df2(&mut self, ch: usize, input: f32) -> f32 {
        let c = &self.coeffs;
        let w = &mut self.df2_w[ch];

        let w0 = input - c.a1 * w[0] - c.a2 * w[1];
        let out = c.b0 * w0 + c.b1 * w[0] + c.b2 * w[1];

        w[1] = w[0];
        w[0] = w0;

        out
    }
}

// SAFETY: process 只在 initialize 预分配的 DF1/DF2/DF2T 状态上计算，按 channel_indices
// 读写 samples；SIMD 路径只调用 SSE2/FMA intrinsics，FMA 能力标志在控制路径缓存为
// bool，process 内无运行时特征探测，不分配、不取锁、不做 I/O、不 panic。
unsafe impl RtSafe for BiquadFilter {}

impl Filter for BiquadFilter {
    fn initialize(&mut self, _sample_rate: u32, channel_names: &[String]) -> Option<Vec<String>> {
        self.use_fma = detect_fma();
        if self.channel_indices.is_empty() {
            // 直接调用（无 Chain 选择）→ 顺序处理前 N 个槽位。
            self.channel_indices = (0..channel_names.len()).collect();
        }
        self.num_channels = channel_names.len().max(1);
        self.num_channels = self.num_channels.min(self.channel_indices.len());
        self.df1_x = Vec::new();
        self.df1_y = Vec::new();
        self.df2_w = Vec::new();
        self.df2t_states = Vec::new();

        match self.structure {
            BiquadStructure::DirectFormI => {
                self.df1_x = vec![[0.0; 2]; self.num_channels];
                self.df1_y = vec![[0.0; 2]; self.num_channels];
            }
            BiquadStructure::DirectFormII => {
                self.df2_w = vec![[0.0; 2]; self.num_channels];
            }
            BiquadStructure::DirectFormIITransposed => {
                self.df2t_states = vec![BiquadState::new(); self.num_channels];
            }
        }
        None // 输出通道不变
    }

    fn process(&mut self, samples: &mut [Vec<f32>], frame_count: usize) {
        let num_ch = self.num_channels.min(self.channel_indices.len());
        // 多通道缓冲不等长时按最短通道截断，逐通道写入不越界。
        let frame_count = crate::pipeline::dsp::filter::effective_frame_count(
            samples,
            &self.channel_indices[..num_ch],
            frame_count,
        );

        match self.structure {
            BiquadStructure::DirectFormI => {
                for k in 0..num_ch {
                    let slot = self.channel_indices[k];
                    if slot >= samples.len() {
                        continue;
                    }
                    for x in &mut samples[slot][..frame_count] {
                        *x = self.process_df1(k, *x);
                    }
                }
            }
            BiquadStructure::DirectFormII => {
                for k in 0..num_ch {
                    let slot = self.channel_indices[k];
                    if slot >= samples.len() {
                        continue;
                    }
                    for x in &mut samples[slot][..frame_count] {
                        *x = self.process_df2(k, *x);
                    }
                }
            }
            BiquadStructure::DirectFormIITransposed => {
                // 立体声水平 SIMD：仅当本滤波器作用域 == 2 通道时触发
                // （`Channel: L R` 或默认立体声）；作用域为 1 通道时走标量。
                // 选中通道 → 平面缓冲前 num_channels 槽位的映射与标量路径一致。
                #[cfg(target_arch = "x86_64")]
                if num_ch == 2 && samples.len() >= 2 && self.df2t_states.len() >= 2 {
                    let i0 = self.channel_indices[0];
                    let i1 = self.channel_indices[1];
                    if i0 != i1 && i0 < samples.len() && i1 < samples.len() {
                        let use_fma = self.use_fma;
                        let coeffs = &self.coeffs;
                        let (head, tail) = self.df2t_states.split_at_mut(1);
                        let st0 = &mut head[0];
                        let st1 = &mut tail[0];
                        // 两个不同槽位 → split_at_mut 取得两个可变通道缓冲。
                        let (a, b) = if i0 < i1 {
                            let (front, back) = samples.split_at_mut(i1);
                            (&mut front[i0], &mut back[0])
                        } else {
                            let (front, back) = samples.split_at_mut(i0);
                            (&mut back[0], &mut front[i1])
                        };
                        for f in 0..frame_count {
                            // SAFETY: 仅调用 SSE2/FMA 数学 intrinsics；st0/st1 与 samples 均为有效内存。
                            let (l, r) = unsafe {
                                simd_df2t::process_sample(coeffs, st0, st1, a[f], b[f], use_fma)
                            };
                            a[f] = l;
                            b[f] = r;
                        }
                        return;
                    }
                }

                for k in 0..num_ch {
                    let slot = self.channel_indices[k];
                    if slot >= samples.len() {
                        continue;
                    }
                    let state = &mut self.df2t_states[k];
                    let coeffs = &self.coeffs;
                    for x in &mut samples[slot][..frame_count] {
                        *x = state.process_sample(coeffs, *x);
                    }
                }
            }
        }
    }

    fn set_channel_indices(&mut self, indices: &[usize]) {
        self.channel_indices = indices.to_vec();
    }

    fn latency(&self) -> u32 {
        0 // biquad 无固有延迟
    }

    fn reset(&mut self) {
        self.reset_state();
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 测试
// ══════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests;
