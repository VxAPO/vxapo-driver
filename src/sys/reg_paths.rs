//! sys/reg_paths.rs — 注册表路径与值名常量的单一来源
//!
//! driver 内部与 facade 导出共用此模块的路径拼装函数与值名常量，
//! 保证注册位置逐字符一致。

/// VxAPO 全局软件键（HKLM 下）。
pub const VXAPO_REG_ROOT: &str = r"SOFTWARE\VxAPO";

/// 安装验证管道名的值名（位于 [`VXAPO_REG_ROOT`] 下）。
pub const DEVICE_TEST_PIPE_VALUE: &str = "DeviceTestPipeName";

/// COM 类注册的 InprocServer32 相对路径（HKCR 下，`clsid_text` 为带花括号 GUID）。
pub fn clsid_inproc_server_path(clsid_text: &str) -> String {
    format!(r"CLSID\{clsid_text}\InprocServer32")
}

/// AudioEngine APO 注册键的相对路径（HKCR 下，`clsid_text` 为带花括号 GUID）。
pub fn audio_engine_apo_path(clsid_text: &str) -> String {
    format!(r"AudioEngine\AudioProcessingObjects\{clsid_text}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_CLSID: &str = "{EACD2258-FCAC-4FF4-B36D-419E924A6D79}";

    #[test]
    fn constants_match_registry_layout() {
        assert_eq!(VXAPO_REG_ROOT, r"SOFTWARE\VxAPO");
        assert_eq!(DEVICE_TEST_PIPE_VALUE, "DeviceTestPipeName");
    }

    #[test]
    fn clsid_inproc_server_path_keeps_braced_guid() {
        assert_eq!(
            clsid_inproc_server_path(SAMPLE_CLSID),
            r"CLSID\{EACD2258-FCAC-4FF4-B36D-419E924A6D79}\InprocServer32"
        );
    }

    #[test]
    fn audio_engine_apo_path_keeps_braced_guid() {
        assert_eq!(
            audio_engine_apo_path(SAMPLE_CLSID),
            r"AudioEngine\AudioProcessingObjects\{EACD2258-FCAC-4FF4-B36D-419E924A6D79}"
        );
    }
}
