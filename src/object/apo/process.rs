//! object/apo/process 模块根：Lock/Unlock/APOProcess 实现
//!
//! 接口方法的大体积逻辑下沉到这里，`apo.rs` 的 trait 实现只保留参数转发：
//! - IAudioProcessingObjectRT：APOProcess / CalcInputFrames / CalcOutputFrames
//! - IAudioProcessingObjectConfiguration：LockForProcess / UnlockForProcess
//! - 对象级状态维护：Reset / GetLatency / GetInputChannelCount

mod lock;
mod rt;
mod rt_process;
mod state;
mod unlock;

pub(crate) use lock::lock_for_process;
pub(crate) use state::{
    apo_process, calc_input_frames, calc_output_frames, get_input_channel_count, get_latency, reset,
};
pub(crate) use unlock::unlock_for_process;

#[cfg(test)]
mod tests;
