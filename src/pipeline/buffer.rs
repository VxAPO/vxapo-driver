//! pipeline/buffer.rs — 缓冲区描述与状态判定

use crate::sys::com::apo_types::{
    APO_BUFFER_FLAGS, APO_CONNECTION_PROPERTY, BUFFER_INVALID, BUFFER_SILENT, BUFFER_VALID,
};

/// 静音阈值（-200 dBFS 以下）。
#[cfg(test)]
const SILENCE_THRESHOLD: f32 = 1e-10;

/// 缓冲区信息，封装 APO_CONNECTION_PROPERTY 的字段。
pub(crate) struct BufferInfo {
    pub ptr: *mut f32,
    /// 有效帧数，按 `max_frames` 截断后的值。
    pub valid_frames: usize,
    #[allow(dead_code)] // 生产按 valid_frames 判静音，flags 供诊断
    pub flags: APO_BUFFER_FLAGS,
    pub channels: usize,
    /// 帧数上限，即本次处理的 max_frame_count。
    pub max_frames: usize,
}

impl BufferInfo {
    pub fn from_prop(prop: &APO_CONNECTION_PROPERTY, channels: usize, max_frames: usize) -> Self {
        Self {
            ptr: prop.pBuffer as *mut f32,
            valid_frames: (prop.u32ValidFrameCount as usize).min(max_frames),
            flags: prop.u32BufferFlags,
            channels,
            max_frames,
        }
    }

    pub fn from_prop_mut(
        prop: &mut APO_CONNECTION_PROPERTY,
        channels: usize,
        max_frames: usize,
    ) -> Self {
        Self {
            ptr: prop.pBuffer as *mut f32,
            valid_frames: (prop.u32ValidFrameCount as usize).min(max_frames),
            flags: prop.u32BufferFlags,
            channels,
            max_frames,
        }
    }

    pub fn total_samples(&self) -> usize {
        self.valid_frames.min(self.max_frames) * self.channels
    }

    /// 交织格式连续切片。
    ///
    /// 切片长度按 `max_frames` 截断后的帧数计算。
    ///
    /// # Safety
    /// 调用方必须保证 ptr 指向至少 total_samples() 个 f32 元素。
    pub unsafe fn as_slice(&self) -> &[f32] {
        // SAFETY: 调用方契约（见上）：ptr 指向至少 total_samples() 个有效 f32。
        unsafe { std::slice::from_raw_parts(self.ptr, self.total_samples()) }
    }

    /// 交织格式连续可变切片。
    ///
    /// 切片长度按 `max_frames` 截断后的帧数计算。
    ///
    /// # Safety
    /// 调用方必须保证 ptr 指向至少 total_samples() 个 f32 元素。
    pub unsafe fn as_slice_mut(&mut self) -> &mut [f32] {
        // SAFETY: 调用方契约（见上）：ptr 指向至少 total_samples() 个有效 f32，
        // 且 &mut self 保证独占访问。
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.total_samples()) }
    }

    /// 清零缓冲区。
    ///
    /// 清零长度按 `max_frames` 截断后的帧数计算。
    pub fn zero(&mut self) {
        // SAFETY: ptr 由构造方保证指向 total_samples() 个已初始化的 f32（见
        // as_slice/as_slice_mut 的契约），&mut self 保证此处独占访问；
        // write_bytes 只写不读，对全零写入 f32 是有效位模式。
        unsafe {
            std::ptr::write_bytes(self.ptr, 0, self.total_samples());
        }
    }
}

/// 缓冲区处理动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BufferAction {
    /// 正常处理。
    Process,
    /// 跳过（Invalid）。
    Skip,
    /// 静音（Silent 且不允许修改）。
    Silent,
}

/// 根据输入标志和 allowSilentBuffer 确定处理动作。
pub(crate) fn evaluate_buffer(
    flags: APO_BUFFER_FLAGS,
    allow_silent_buffer: bool,
) -> (BufferAction, APO_BUFFER_FLAGS) {
    if flags == BUFFER_INVALID {
        (BufferAction::Skip, BUFFER_INVALID)
    } else if flags == BUFFER_SILENT && !allow_silent_buffer {
        (BufferAction::Silent, BUFFER_SILENT)
    } else if flags == BUFFER_SILENT {
        (BufferAction::Process, BUFFER_SILENT)
    } else {
        (BufferAction::Process, BUFFER_VALID)
    }
}

/// 检查去交织平面缓冲区中所有采样是否为静音。
#[cfg(test)]
pub(crate) fn is_silent(samples: &[Vec<f32>], frame_count: usize) -> bool {
    samples.iter().all(|ch| {
        ch[..frame_count]
            .iter()
            .all(|&v| v.abs() <= SILENCE_THRESHOLD)
    })
}

/// 将去交织平面缓冲区所有通道清零。
#[cfg(test)]
pub(crate) fn zero_buffers(buffers: &mut [Vec<f32>], frame_count: usize) {
    for ch in buffers.iter_mut() {
        ch[..frame_count].fill(0.0);
    }
}

/// 将源缓冲区内容复制到目标缓冲区（避免隐式堆分配）。
#[cfg(test)]
pub(crate) fn copy_buffers(src: &[Vec<f32>], dst: &mut [Vec<f32>], frame_count: usize) {
    let n = src.len().min(dst.len());
    for i in 0..n {
        dst[i][..frame_count].copy_from_slice(&src[i][..frame_count]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_valid_process() {
        assert_eq!(
            evaluate_buffer(BUFFER_VALID, false),
            (BufferAction::Process, BUFFER_VALID)
        );
    }

    #[test]
    fn evaluate_invalid_skip() {
        assert_eq!(
            evaluate_buffer(BUFFER_INVALID, true),
            (BufferAction::Skip, BUFFER_INVALID)
        );
    }

    #[test]
    fn evaluate_silent_no_allow() {
        assert_eq!(
            evaluate_buffer(BUFFER_SILENT, false),
            (BufferAction::Silent, BUFFER_SILENT)
        );
    }

    #[test]
    fn evaluate_silent_allow() {
        assert_eq!(
            evaluate_buffer(BUFFER_SILENT, true),
            (BufferAction::Process, BUFFER_SILENT)
        );
    }

    #[test]
    fn is_silent_detects() {
        assert!(is_silent(&[vec![0.0, 0.0], vec![0.0, 0.0]], 2));
        assert!(!is_silent(&[vec![0.0, 1.0], vec![0.0, 0.0]], 2));
    }

    #[test]
    fn zero_and_copy() {
        let mut b = vec![vec![1.0, 2.0], vec![3.0, 4.0]];
        zero_buffers(&mut b, 2);
        assert!(b.iter().all(|ch| ch.iter().all(|&v| v == 0.0)));

        let src = vec![vec![5.0, 6.0], vec![7.0, 8.0]];
        copy_buffers(&src, &mut b, 2);
        assert_eq!(b[0][0], 5.0);
        assert_eq!(b[1][1], 8.0);
    }

    /// 引擎给出超过 max_frames 的帧数时，`zero()` 只清零截断后的样本，哨兵尾部保持原值。
    #[test]
    fn zero_truncates_to_max_frames() {
        let mut backing = vec![9.0f32; 128];
        let prop = APO_CONNECTION_PROPERTY {
            pBuffer: backing.as_mut_ptr() as usize,
            u32ValidFrameCount: 99,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let mut info = BufferInfo::from_prop(&prop, 1, 4);
        assert_eq!(info.total_samples(), 4);
        info.zero();
        assert!(backing[..4].iter().all(|&v| v == 0.0));
        assert!(backing[4..].iter().all(|&v| v == 9.0), "哨兵尾部被越界写入");
    }

    /// 帧数截断同时作用于 `as_slice` / `as_slice_mut` 的切片长度。
    #[test]
    fn slices_truncate_to_max_frames() {
        let mut backing = vec![1.0f32; 128];
        let mut prop = APO_CONNECTION_PROPERTY {
            pBuffer: backing.as_mut_ptr() as usize,
            u32ValidFrameCount: 99,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0,
        };
        let info = BufferInfo::from_prop(&prop, 2, 4);
        assert_eq!(info.valid_frames, 4);
        assert_eq!(info.total_samples(), 8);
        // SAFETY: backing 长度为 128，远大于 total_samples()=8。
        assert_eq!(unsafe { info.as_slice() }.len(), 8);

        let mut info_mut = BufferInfo::from_prop_mut(&mut prop, 2, 4);
        // SAFETY: backing 长度为 128，远大于 total_samples()=8，且 &mut info_mut 独占。
        assert_eq!(unsafe { info_mut.as_slice_mut() }.len(), 8);
    }
}
