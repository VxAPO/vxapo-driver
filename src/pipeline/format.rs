//! pipeline/format.rs — 从 IAudioMediaType 提取 WAVEFORMATEX 信息

use crate::sys::com::apo_interfaces::IAudioMediaType;
use crate::sys::com::apo_types::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE};
use crate::sys::com::prelude::GUID;
use crate::utils::vx_error::{Result, VxApoError};

/// 提取的音频格式。
#[derive(Debug, Clone)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
    pub channel_mask: u32,
}

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT（{00000003-0000-0010-8000-00aa00389b71}）。
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID::from_values(
    0x0000_0003,
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
);

/// 从 WAVEFORMATEX（可能是指向 WAVEFORMATEXTENSIBLE 的前缀）提取逻辑格式。
pub(crate) fn format_from_wave_format(wf: &WAVEFORMATEX) -> AudioFormat {
    let channels = wf.nChannels as u32;
    let sample_rate = wf.nSamplesPerSec;
    let bits_per_sample = wf.wBitsPerSample as u32;
    let channel_mask = if wf.wFormatTag == WAVE_FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
        // SAFETY: GetAudioFormat 返回指向 WAVEFORMATEX 的指针；当 cbSize>=22 时
        // 它实际是 WAVEFORMATEXTENSIBLE 前缀，可安全扩展读取。
        let ext = wf as *const WAVEFORMATEX as *const WAVEFORMATEXTENSIBLE;
        // SAFETY: cbSize>=22 已由调用方校验，dwChannelMask 落在
        // WAVEFORMATEXTENSIBLE 内；read_unaligned 容忍非对齐指针。
        let mask = unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*ext).dwChannelMask)) };
        if mask == 0 {
            crate::sys::audio_defs::default_channel_mask(channels)
        } else {
            mask
        }
    } else {
        crate::sys::audio_defs::default_channel_mask(channels)
    };
    AudioFormat {
        sample_rate,
        channels,
        bits_per_sample,
        channel_mask,
    }
}

/// 判断 WAVEFORMATEX 是否表示 IEEE float。
///
/// 现代音频引擎常用 WAVEFORMATEXTENSIBLE（wFormatTag=0xFFFE），真实格式在
/// SubFormat GUID 中；只判断 wFormatTag==3 会把 float extensible 误判为不支持。
pub(crate) fn is_float_wave_format(wf: &WAVEFORMATEX) -> bool {
    if wf.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
        return true;
    }
    if wf.wFormatTag == WAVE_FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
        // SAFETY: cbSize>=22 表示结构体含 SubFormat 字段，转换后读取不越界。
        let ext = wf as *const WAVEFORMATEX as *const WAVEFORMATEXTENSIBLE;
        // SAFETY: cbSize>=22 保证 SubFormat 字段在有效范围内；
        // read_unaligned 处理任意对齐的 GUID 拷贝。
        let sub: GUID = unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*ext).SubFormat)) };
        return sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    }
    false
}

/// 从 IAudioMediaType 提取格式信息。
///
/// `media_type` 为 null、或 `GetAudioFormat` 返回 null 时返回错误（不 panic）。
///
/// # Safety
/// `media_type` 必须指向有效的 IAudioMediaType COM 对象，或为 null。
pub unsafe fn extract_format(media_type: *mut IAudioMediaType) -> Result<AudioFormat> {
    // SAFETY: 调用方契约：media_type 指向有效 IAudioMediaType 或为 null；
    // as_ref 仅在非空时构造引用。
    let Some(media) = (unsafe { media_type.as_ref() }) else {
        return Err(VxApoError::format("media_type is null"));
    };
    // SAFETY: media 是上方构造的有效 COM 接口引用。
    let wfx = unsafe { media.GetAudioFormat() };
    // SAFETY: wfx 由 COM 返回、可能为 null；as_ref 仅在非空时构造引用。
    let Some(fmt) = (unsafe { (wfx as *const WAVEFORMATEX).as_ref() }) else {
        return Err(VxApoError::format("GetAudioFormat returned null"));
    };
    Ok(format_from_wave_format(fmt))
}

/// 解析渲染通道掩码的兜底决策。
///
/// 优先采用输出格式掩码；输出掩码为 0 且输入/输出通道数相同 → 回退输入掩码；
/// 仍为 0 → 按输出通道数取标准布局；仍为 0 → 按输入通道数取标准布局。
/// 无标准布局的通道数（3/5/7 等）返回 0，由通道命名层按槽位补名。
pub(crate) fn resolve_channel_mask(
    output_mask: u32,
    input_mask: u32,
    input_channels: u32,
    output_channels: u32,
) -> u32 {
    let mut channel_mask = output_mask;
    if channel_mask == 0 && input_channels == output_channels {
        channel_mask = input_mask;
    }
    if channel_mask == 0 {
        channel_mask = crate::sys::audio_defs::default_channel_mask(output_channels);
    }
    if channel_mask == 0 {
        channel_mask = crate::sys::audio_defs::default_channel_mask(input_channels);
    }
    channel_mask
}

/// 检查是否为浮点格式（WAVE_FORMAT_IEEE_FLOAT = 3）。
///
/// `media_type` 为 null、或 `GetAudioFormat` 返回 null 时返回错误（不 panic）。
///
/// # Safety
/// `media_type` 必须指向有效的 IAudioMediaType COM 对象，或为 null。
pub unsafe fn is_float_format(media_type: *mut IAudioMediaType) -> Result<bool> {
    // SAFETY: 调用方契约：media_type 指向有效 IAudioMediaType 或为 null；
    // as_ref 仅在非空时构造引用。
    let Some(media) = (unsafe { media_type.as_ref() }) else {
        return Err(VxApoError::format("media_type is null"));
    };
    // SAFETY: media 是上方构造的有效 COM 接口引用。
    let wfx = unsafe { media.GetAudioFormat() };
    // SAFETY: wfx 由 COM 返回、可能为 null；as_ref 仅在非空时构造引用。
    let Some(fmt) = (unsafe { (wfx as *const WAVEFORMATEX).as_ref() }) else {
        return Err(VxApoError::format("GetAudioFormat returned null"));
    };
    Ok(is_float_wave_format(fmt))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_ieee_float() -> WAVEFORMATEX {
        WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 384_000,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        }
    }

    #[test]
    fn base_ieee_float_is_float() {
        let wf = base_ieee_float();
        assert!(is_float_wave_format(&wf));
        let f = format_from_wave_format(&wf);
        assert_eq!(f.sample_rate, 48_000);
        assert_eq!(f.channels, 2);
        assert_eq!(f.bits_per_sample, 32);
        assert_eq!(f.channel_mask, 0x3);
    }

    #[test]
    fn base_pcm_is_not_float() {
        let wf = WAVEFORMATEX {
            wFormatTag: 1,
            ..base_ieee_float()
        };
        assert!(!is_float_wave_format(&wf));
    }

    #[test]
    fn extensible_ieee_float_is_float_and_reads_mask() {
        // SAFETY: WAVEFORMATEXTENSIBLE 是 repr(C) POD，全零位模式合法（随后逐字段赋值）。
        let mut ext: WAVEFORMATEXTENSIBLE = unsafe { std::mem::zeroed() };
        ext.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE;
        ext.Format.nChannels = 6;
        ext.Format.nSamplesPerSec = 48_000;
        ext.Format.nAvgBytesPerSec = 1_152_000;
        ext.Format.nBlockAlign = 24;
        ext.Format.wBitsPerSample = 32;
        ext.Format.cbSize = 22;
        ext.Samples.wValidBitsPerSample = 32;
        ext.dwChannelMask = 0x3F;
        ext.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;

        // SAFETY: WAVEFORMATEXTENSIBLE 的首字段即 WAVEFORMATEX（repr(C)），
        // 因此按前缀指针读取合法；ext 在本作用域内存活，不存在悬垂。
        let wf = unsafe { &*(&ext as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX) };
        assert!(is_float_wave_format(wf));
        let f = format_from_wave_format(wf);
        assert_eq!(f.channels, 6);
        assert_eq!(f.channel_mask, 0x3F);
    }

    /// WAVEFORMATEXTENSIBLE 且 dwChannelMask=0：按通道数取标准布局兜底。
    #[test]
    fn extensible_zero_mask_falls_back_by_channel_count() {
        // SAFETY: WAVEFORMATEXTENSIBLE 是 repr(C) POD，全零位模式合法（随后逐字段赋值）。
        let mut ext: WAVEFORMATEXTENSIBLE = unsafe { std::mem::zeroed() };
        ext.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE;
        ext.Format.nChannels = 2;
        ext.Format.nSamplesPerSec = 48_000;
        ext.Format.wBitsPerSample = 32;
        ext.Format.cbSize = 22;
        ext.Samples.wValidBitsPerSample = 32;
        ext.dwChannelMask = 0;
        ext.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;

        // SAFETY: ext 在本作用域内存活，WAVEFORMATEX 是 WAVEFORMATEXTENSIBLE 的首字段。
        let wf = unsafe { &*(&ext as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX) };
        let f = format_from_wave_format(wf);
        assert_eq!(f.channels, 2);
        assert_eq!(f.channel_mask, 0x3, "2 声道 mask=0 应兜底为 STEREO");
    }

    #[test]
    fn extensible_pcm_is_not_float() {
        // SAFETY: WAVEFORMATEXTENSIBLE 是 POD，全零位模式合法，随后逐字段赋值。
        let mut ext: WAVEFORMATEXTENSIBLE = unsafe { std::mem::zeroed() };
        ext.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE;
        ext.Format.nChannels = 2;
        ext.Format.nSamplesPerSec = 48_000;
        ext.Format.wBitsPerSample = 16;
        ext.Format.cbSize = 22;
        ext.Samples.wValidBitsPerSample = 16;
        ext.dwChannelMask = 0x3;
        ext.SubFormat = GUID::from_values(
            0x0000_0001,
            0x0000,
            0x0010,
            [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
        );

        // SAFETY: ext 在作用域内存活，WAVEFORMATEX 是 WAVEFORMATEXTENSIBLE 的首字段。
        let wf = unsafe { &*(&ext as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX) };
        assert!(!is_float_wave_format(wf));
    }

    #[test]
    fn extract_format_null_pointer_is_error() {
        // SAFETY: extract_format 的契约即接受空指针并返回 Err，本用例正是校验该分支。
        // 空指针不会在函数内被解引用。
        let r = unsafe { extract_format(std::ptr::null_mut()) };
        assert!(r.is_err());
    }

    #[test]
    fn is_float_format_null_pointer_is_error() {
        // SAFETY: is_float_format 对空指针返回 Err，不解引用入参。
        let r = unsafe { is_float_format(std::ptr::null_mut()) };
        assert!(r.is_err());
    }

    #[test]
    fn resolve_channel_mask_prefers_output_mask() {
        assert_eq!(resolve_channel_mask(0x3, 0x4, 1, 2), 0x3);
    }

    #[test]
    fn resolve_channel_mask_equal_channels_falls_back_to_input_mask() {
        assert_eq!(resolve_channel_mask(0, 0x4, 1, 1), 0x4);
    }

    #[test]
    fn resolve_channel_mask_uses_standard_layouts_by_channel_count() {
        assert_eq!(resolve_channel_mask(0, 0, 2, 2), 0x3);
        assert_eq!(resolve_channel_mask(0, 0, 2, 6), 0x3F);
        assert_eq!(resolve_channel_mask(0, 0, 6, 2), 0x3);
        assert_eq!(resolve_channel_mask(0, 0, 1, 1), 0x4);
    }

    #[test]
    fn resolve_channel_mask_nonstandard_channel_count_stays_zero() {
        assert_eq!(resolve_channel_mask(0, 0, 3, 3), 0);
        assert_eq!(resolve_channel_mask(0, 0, 5, 5), 0);
        assert_eq!(resolve_channel_mask(0, 0, 0, 0), 0);
    }
}
