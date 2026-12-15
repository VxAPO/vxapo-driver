//! install/audiodg 端点设备重启与实例 ID 构造。

use crate::utils::vx_error::{Result, VxApoError};

/// 定向重启指定音频端点设备，让 Windows 重新载入该端点。
///
/// 端点设备实例 ID 格式：
/// - 播放端点：`SWD\MMDEVAPI\{0.0.0.00000000}.{endpoint-guid}`
/// - 采集端点：`SWD\MMDEVAPI\{0.0.1.00000000}.{endpoint-guid}`
///
/// 与整服重启相比只影响目标端点，且 Windows 会保留其默认身份，
/// 避免应用在重启后优先路由到其他设备。
pub(crate) fn restart_endpoint_device(device_guid: &str, is_capture: bool) -> Result<()> {
    let instance_id = endpoint_instance_id(device_guid, is_capture);
    let out = std::process::Command::new("pnputil")
        .args(["/restart-device", &instance_id])
        .output()
        .map_err(|e| VxApoError::internal(format!("pnputil 启动失败：{e}")))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        return Err(VxApoError::internal(format!(
            "pnputil /restart-device 失败：{}",
            msg.trim()
        )));
    }
    log::info!("endpoint device restarted: {instance_id}");
    Ok(())
}

/// 播放端点的实例 ID 前缀（与 CLI `verify/trigger.rs` 及端点历史属性一致）。
pub(super) const ENDPOINT_FLOW_RENDER: &str = "0.0.0.00000000";
/// 采集端点的实例 ID 前缀（与 CLI `verify/trigger.rs` 及端点历史属性一致）。
pub(super) const ENDPOINT_FLOW_CAPTURE: &str = "0.0.1.00000000";

/// 构造端点设备实例 ID：`SWD\MMDEVAPI\{flow}.{guid}`。
pub(super) fn endpoint_instance_id(device_guid: &str, is_capture: bool) -> String {
    let flow = if is_capture {
        ENDPOINT_FLOW_CAPTURE
    } else {
        ENDPOINT_FLOW_RENDER
    };
    let guid = device_guid.trim_matches(|c| c == '{' || c == '}');
    format!(r"SWD\MMDEVAPI\{{{flow}}}.{{{guid}}}")
}
