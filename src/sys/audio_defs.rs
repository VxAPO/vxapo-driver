//! sys/audio_defs.rs — Windows 音频基础定义
//!
//! 职责：提供通道掩码位标志常量、标准布局常量，以及通道掩码兜底/通道名映射函数。
//!
//! 引用来源：
//! - `windows::Win32::Media::KernelStreaming::SPEAKER_*`（re-export 优先，缺失位自定义补齐）
//!
//! 导出给：`install/device/format.rs`（`default_channel_mask` 兜底）、
//! `config/parser.rs`、`object/apo/{process,inner}.rs`（`get_channel_names`）。
//!
//! 职责边界：只包含 Windows SDK 语义的静态定义与纯函数。
//! 不包含任何 VxAPO 业务逻辑，不感知运行时状态。

// ══════════════════════════════════════════════════════════════════════════════
// 1. 通道掩码位标志
//
// windows-rs 0.62.2 的 Win32_Media_KernelStreaming 特性未导出 SPEAKER_* 常量，
// 此处按 Windows SDK(ksmedia.h) 定义自定义补齐（值完全一致）。
// ══════════════════════════════════════════════════════════════════════════════

/// 前左扬声器（0x1）
pub const SPEAKER_FRONT_LEFT: u32 = 0x1;
/// 前右扬声器（0x2）
pub const SPEAKER_FRONT_RIGHT: u32 = 0x2;
/// 前中置扬声器（0x4）
pub const SPEAKER_FRONT_CENTER: u32 = 0x4;
/// 低频效果扬声器（0x8）
pub const SPEAKER_LOW_FREQUENCY: u32 = 0x8;
/// 后左扬声器（0x10）
pub const SPEAKER_BACK_LEFT: u32 = 0x10;
/// 后右扬声器（0x20）
pub const SPEAKER_BACK_RIGHT: u32 = 0x20;
/// 前左中置扬声器（0x40）
#[cfg(test)]
pub const SPEAKER_FRONT_LEFT_OF_CENTER: u32 = 0x40;
/// 前右中置扬声器（0x80）
#[cfg(test)]
pub const SPEAKER_FRONT_RIGHT_OF_CENTER: u32 = 0x80;
/// 后中置扬声器（0x100）
#[cfg(test)]
pub const SPEAKER_BACK_CENTER: u32 = 0x100;
/// 侧左扬声器（0x200）
pub const SPEAKER_SIDE_LEFT: u32 = 0x200;
/// 侧右扬声器（0x400）
pub const SPEAKER_SIDE_RIGHT: u32 = 0x400;
/// 顶部中置扬声器（0x800）
#[cfg(test)]
pub const SPEAKER_TOP_CENTER: u32 = 0x800;
/// 顶部前左扬声器（0x1000）
#[cfg(test)]
pub const SPEAKER_TOP_FRONT_LEFT: u32 = 0x1000;
/// 顶部前中置扬声器（0x2000）
#[cfg(test)]
pub const SPEAKER_TOP_FRONT_CENTER: u32 = 0x2000;
/// 顶部前右扬声器（0x4000）
#[cfg(test)]
pub const SPEAKER_TOP_FRONT_RIGHT: u32 = 0x4000;
/// 顶部后左扬声器（0x8000）
#[cfg(test)]
pub const SPEAKER_TOP_BACK_LEFT: u32 = 0x8000;
/// 顶部后中置扬声器（0x10000）
#[cfg(test)]
pub const SPEAKER_TOP_BACK_CENTER: u32 = 0x10000;
/// 顶部后右扬声器（0x20000）
#[cfg(test)]
pub const SPEAKER_TOP_BACK_RIGHT: u32 = 0x20000;

// ══════════════════════════════════════════════════════════════════════════════
// 2. 标准布局常量
// ══════════════════════════════════════════════════════════════════════════════

/// 单声道：前中置
pub const KSAUDIO_SPEAKER_MONO: u32 = SPEAKER_FRONT_CENTER;

/// 立体声：前左 | 前右
pub const KSAUDIO_SPEAKER_STEREO: u32 = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT;

/// 四声道：前左 | 前右 | 后左 | 后右
pub const KSAUDIO_SPEAKER_QUAD: u32 =
    SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT | SPEAKER_BACK_LEFT | SPEAKER_BACK_RIGHT;

/// 5.1 声道：前左 | 前右 | 前中置 | 低音 | 后左 | 后右
pub const KSAUDIO_SPEAKER_5POINT1: u32 = SPEAKER_FRONT_LEFT
    | SPEAKER_FRONT_RIGHT
    | SPEAKER_FRONT_CENTER
    | SPEAKER_LOW_FREQUENCY
    | SPEAKER_BACK_LEFT
    | SPEAKER_BACK_RIGHT;

/// 7.1 声道：前左 | 前右 | 前中置 | 低音 | 后左 | 后右 | 侧左 | 侧右
pub const KSAUDIO_SPEAKER_7POINT1: u32 = SPEAKER_FRONT_LEFT
    | SPEAKER_FRONT_RIGHT
    | SPEAKER_FRONT_CENTER
    | SPEAKER_LOW_FREQUENCY
    | SPEAKER_BACK_LEFT
    | SPEAKER_BACK_RIGHT
    | SPEAKER_SIDE_LEFT
    | SPEAKER_SIDE_RIGHT;

// ══════════════════════════════════════════════════════════════════════════════
// 3. 函数
// ══════════════════════════════════════════════════════════════════════════════

/// 按通道数返回标准布局掩码（兜底用）。
///
/// 1→MONO、2→STEREO、4→QUAD、6→5POINT1、8→7POINT1；其余返回 0。
pub fn default_channel_mask(channels: u32) -> u32 {
    match channels {
        1 => KSAUDIO_SPEAKER_MONO,
        2 => KSAUDIO_SPEAKER_STEREO,
        4 => KSAUDIO_SPEAKER_QUAD,
        6 => KSAUDIO_SPEAKER_5POINT1,
        8 => KSAUDIO_SPEAKER_7POINT1,
        _ => 0,
    }
}

/// 掩码 → 通道名列表（L/R/C/LFE/BL/BR/SL/SR，按标准位顺序）。
///
/// 掩码为 0 时先按 `channels` 取 `default_channel_mask` 兜底。掩码位命名的
/// 名字在前，数量不足 `channels` 时按槽位顺序补 `CH{槽位序号}`（1 起始）；
/// 超过 `channels` 的位被截断。通道数无标准布局（3/5/7）时整组为 `CH1..CHn`。
pub fn get_channel_names(mask: u32, channels: u32) -> Vec<String> {
    let mask = if mask == 0 {
        default_channel_mask(channels)
    } else {
        mask
    };

    // (短名, 位标志) 按标准位顺序排列
    const MAPPINGS: [(&str, u32); 8] = [
        ("L", SPEAKER_FRONT_LEFT),
        ("R", SPEAKER_FRONT_RIGHT),
        ("C", SPEAKER_FRONT_CENTER),
        ("LFE", SPEAKER_LOW_FREQUENCY),
        ("BL", SPEAKER_BACK_LEFT),
        ("BR", SPEAKER_BACK_RIGHT),
        ("SL", SPEAKER_SIDE_LEFT),
        ("SR", SPEAKER_SIDE_RIGHT),
    ];

    let mut names: Vec<String> = MAPPINGS
        .iter()
        .filter(|(_, bit)| mask & bit != 0)
        .map(|(name, _)| (*name).to_owned())
        .collect();
    let target = channels as usize;
    if target == 0 {
        return names;
    }
    names.truncate(target);
    let mut slot = names.len() + 1;
    while names.len() < target {
        names.push(format!("CH{slot}"));
        slot += 1;
    }
    names
}

// ══════════════════════════════════════════════════════════════════════════════
// 测试
// ══════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    // ── 位标志值 ──────────────────────────────────────────────────────────

    #[test]
    fn speaker_bit_values() {
        assert_eq!(SPEAKER_FRONT_LEFT, 0x1);
        assert_eq!(SPEAKER_FRONT_RIGHT, 0x2);
        assert_eq!(SPEAKER_FRONT_CENTER, 0x4);
        assert_eq!(SPEAKER_LOW_FREQUENCY, 0x8);
        assert_eq!(SPEAKER_BACK_LEFT, 0x10);
        assert_eq!(SPEAKER_BACK_RIGHT, 0x20);
        assert_eq!(SPEAKER_FRONT_LEFT_OF_CENTER, 0x40);
        assert_eq!(SPEAKER_FRONT_RIGHT_OF_CENTER, 0x80);
        assert_eq!(SPEAKER_BACK_CENTER, 0x100);
        assert_eq!(SPEAKER_SIDE_LEFT, 0x200);
        assert_eq!(SPEAKER_SIDE_RIGHT, 0x400);
        assert_eq!(SPEAKER_TOP_CENTER, 0x800);
        assert_eq!(SPEAKER_TOP_FRONT_LEFT, 0x1000);
        assert_eq!(SPEAKER_TOP_FRONT_CENTER, 0x2000);
        assert_eq!(SPEAKER_TOP_FRONT_RIGHT, 0x4000);
        assert_eq!(SPEAKER_TOP_BACK_LEFT, 0x8000);
        assert_eq!(SPEAKER_TOP_BACK_CENTER, 0x10000);
        assert_eq!(SPEAKER_TOP_BACK_RIGHT, 0x20000);
    }

    // ── 标准布局 ──────────────────────────────────────────────────────────

    #[test]
    fn standard_layout_values() {
        assert_eq!(KSAUDIO_SPEAKER_MONO, 0x4);
        assert_eq!(KSAUDIO_SPEAKER_STEREO, 0x3);
        assert_eq!(KSAUDIO_SPEAKER_QUAD, 0x33);
        assert_eq!(
            KSAUDIO_SPEAKER_5POINT1,
            0x3F // 0x1|0x2|0x4|0x8|0x10|0x20
        );
        assert_eq!(
            KSAUDIO_SPEAKER_7POINT1,
            0x63F // 5.1 + SIDE_LEFT|SIDE_RIGHT(0x200|0x400)
        );
    }

    // ── default_channel_mask ──────────────────────────────────────────────

    #[test]
    fn default_mask_mapping() {
        assert_eq!(default_channel_mask(1), KSAUDIO_SPEAKER_MONO);
        assert_eq!(default_channel_mask(2), KSAUDIO_SPEAKER_STEREO);
        assert_eq!(default_channel_mask(4), KSAUDIO_SPEAKER_QUAD);
        assert_eq!(default_channel_mask(6), KSAUDIO_SPEAKER_5POINT1);
        assert_eq!(default_channel_mask(8), KSAUDIO_SPEAKER_7POINT1);
        assert_eq!(default_channel_mask(3), 0);
        assert_eq!(default_channel_mask(0), 0);
    }

    // ── get_channel_names ─────────────────────────────────────────────────

    #[test]
    fn channel_names_stereo() {
        let names = get_channel_names(KSAUDIO_SPEAKER_STEREO, 2);
        assert_eq!(names, vec!["L", "R"]);
    }

    #[test]
    fn channel_names_51() {
        let names = get_channel_names(KSAUDIO_SPEAKER_5POINT1, 6);
        assert_eq!(names, vec!["L", "R", "C", "LFE", "BL", "BR"]);
    }

    #[test]
    fn channel_names_71() {
        let names = get_channel_names(KSAUDIO_SPEAKER_7POINT1, 8);
        assert_eq!(names, vec!["L", "R", "C", "LFE", "BL", "BR", "SL", "SR"]);
    }

    #[test]
    fn channel_names_mono() {
        let names = get_channel_names(KSAUDIO_SPEAKER_MONO, 1);
        assert_eq!(names, vec!["C"]);
    }

    #[test]
    fn channel_names_unknown_bit_ignored() {
        // 0x80000 未定义位应被忽略（未命中位不补）。
        let names = get_channel_names(SPEAKER_FRONT_LEFT | 0x80000, 1);
        assert_eq!(names, vec!["L"]);
    }

    /// 掩码为 0 时按通道数取标准布局兜底；无标准布局的通道数生成位置名。
    #[test]
    fn channel_names_zero_mask_falls_back_by_channel_count() {
        assert_eq!(get_channel_names(0, 1), vec!["C"]);
        assert_eq!(get_channel_names(0, 2), vec!["L", "R"]);
        assert_eq!(get_channel_names(0, 4), vec!["L", "R", "BL", "BR"]);
        assert_eq!(
            get_channel_names(0, 6),
            vec!["L", "R", "C", "LFE", "BL", "BR"]
        );
        assert_eq!(
            get_channel_names(0, 8),
            vec!["L", "R", "C", "LFE", "BL", "BR", "SL", "SR"]
        );
        assert_eq!(get_channel_names(0, 3), vec!["CH1", "CH2", "CH3"]);
        assert_eq!(
            get_channel_names(0, 5),
            vec!["CH1", "CH2", "CH3", "CH4", "CH5"]
        );
        assert_eq!(
            get_channel_names(0, 7),
            vec!["CH1", "CH2", "CH3", "CH4", "CH5", "CH6", "CH7"]
        );
    }

    /// 掩码位数少于通道数时补位置名；位数多于通道数时截断到通道数。
    #[test]
    fn channel_names_pads_and_truncates_to_channel_count() {
        assert_eq!(
            get_channel_names(KSAUDIO_SPEAKER_STEREO, 6),
            vec!["L", "R", "CH3", "CH4", "CH5", "CH6"]
        );
        assert_eq!(
            get_channel_names(KSAUDIO_SPEAKER_5POINT1, 2),
            vec!["L", "R"]
        );
    }
}
