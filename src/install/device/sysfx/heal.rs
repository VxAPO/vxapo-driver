//! install/device/sysfx 微软 CAPX 模板的运行期自愈。

use crate::install::device::slots::ApoSlot;
use crate::object::vx_reg_props::CLSID_VXAPO_PRE_MIX;
use crate::sys::com::prelude::guid_to_string;
use crate::sys::registry::RegKey;
use crate::utils::vx_error::Result;
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

use super::plan::{
    endpoint_identity, find_msfx_entries, is_ms_mode_clsid, is_ms_stream_clsid, is_vxapo_clsid,
};
use super::types::{PKEY_FX_MODE_EFFECT_CLSID, PKEY_FX_STREAM_EFFECT_CLSID, WMALFX_CONTEXT};

/// 单个 `MSFX\N` 条目的运行期自愈动作（纯决策，可单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealAction {
    /// 保持原样。
    Noop,
    /// 将微软 StreamEffect 指向 VxAPO PreMix，并清除微软 ModeEffect。
    ReplaceStreamDeleteMode,
    /// 只将微软 StreamEffect 指向 VxAPO PreMix（ModeEffect 是第三方 APO，保留）。
    ReplaceStreamOnly,
    /// 只删除微软 ModeEffect（StreamEffect 已是 VxAPO 或第三方）。
    DeleteModeOnly,
}

/// 判断单个 `MSFX\N` 条目是否需要运行期接管。
///
/// 铁律：**只动微软 CAPX**。stream 是微软 CAPX 时指向 VxAPO PreMix；
/// mode 是微软 CAPX 或不存在 → 删除；mode 是第三方 APO → 保留，仅替换 stream。
/// 含 WMALFX 上下文但值缺失也视为微软条目。
/// 第三方 APO 一律不动。
pub fn msfx_heal_action(stream: Option<&str>, mode: Option<&str>, has_context: bool) -> HealAction {
    let stream_is_ms = stream.is_some_and(is_ms_stream_clsid);
    let mode_is_ms = mode.is_some_and(is_ms_mode_clsid);
    let stream_is_vx = stream.is_some_and(is_vxapo_clsid);

    if stream_is_ms {
        return if mode_is_ms || mode.is_none() {
            HealAction::ReplaceStreamDeleteMode
        } else {
            HealAction::ReplaceStreamOnly
        };
    }
    if mode_is_ms || (has_context && stream_is_vx) {
        return HealAction::DeleteModeOnly;
    }
    HealAction::Noop
}

/// 运行期自愈：Windows 重新枚举/重启后可能从驱动模板把微软 CAPX 重新灌回
/// `MSFX\N`（与 VxAPO 同时加载 → 断断续续/慢放， 仅安装时接管不够）。
///
/// 本函数在本 DLL 被加载（`Initialize`，控制线程）时调用：
/// - 仅当端点 FxProperties 已装 VxAPO（本 DLL 管理该端点）才动作；
/// - 只替换/删除微软 CAPX CLSID，绝不覆盖第三方 APO；
/// - 与安装流程的增强链处理保持一致，同时删除禁用增强链的值，保证接管生效；
/// - 幂等：无微软条目时零写入；单条写入失败记日志并继续处理其余条目。
pub fn ensure_takeover_for_endpoint(endpoint_path: &str) -> Result<()> {
    // 1. 端点必须由 VxAPO 管理（任一槽位含 VxAPO CLSID）。
    let fx_path = format!("{}\\{}", endpoint_path, "FxProperties");
    let fx = match RegKey::open(HKEY_LOCAL_MACHINE, &fx_path) {
        Ok(k) => k,
        Err(_) => return Ok(()),
    };
    let managed = ApoSlot::ALL.iter().any(|slot| {
        fx.read_sz(&ApoSlot::value_name(*slot))
            .as_deref()
            .is_some_and(is_vxapo_clsid)
    });
    if !managed {
        return Ok(());
    }

    // 1b. 强制启用增强链（与安装流程一致：删除 DisableEnhancements /
    //     PKEY_AudioEndpoint_Disable_SysFx），否则接管了模板也可能整链被禁用。
    if let Ok(fx_write) = RegKey::open_for_write(HKEY_LOCAL_MACHINE, &fx_path) {
        let _ = fx_write.delete_value("DisableEnhancements");
        let _ = fx_write.delete_value("{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},5");
    }

    // 2. 定位 MSFX 模板（失败视为无模板，不阻塞）。
    let endpoint_key = RegKey::open(HKEY_LOCAL_MACHINE, endpoint_path)?;
    let (device_id, node_type) = endpoint_identity(&endpoint_key);
    let paths = find_msfx_entries(device_id.as_deref(), node_type.as_deref())?;
    if paths.is_empty() {
        return Ok(());
    }

    heal_msfx_entries(&paths);

    Ok(())
}

/// 按 [`msfx_heal_action`] 逐条接管 `MSFX\N` 模板键。
///
/// 单条读取失败记日志并跳过该条；写失败记日志并继续处理其余条目。
fn heal_msfx_entries(paths: &[String]) {
    for path in paths {
        let key = match RegKey::open(HKEY_LOCAL_MACHINE, path) {
            Ok(k) => k,
            Err(_) => continue,
        };
        let stream = key.read_sz(PKEY_FX_STREAM_EFFECT_CLSID);
        let mode = key.read_sz(PKEY_FX_MODE_EFFECT_CLSID);
        // 子键访问失败与「无上下文」分开处理：记日志并跳过该条目，避免误判。
        let has_context = match key.key_exists_child(WMALFX_CONTEXT) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("sysfx self-heal: 探测 WMALFX 上下文失败，跳过 {path}：{e}");
                continue;
            }
        };
        let action = msfx_heal_action(stream.as_deref(), mode.as_deref(), has_context);
        if let Err(e) = apply_heal_action(path, action) {
            log::warn!("sysfx self-heal: 应用 {action:?} 到 {path} 失败：{e}");
        }
    }
}

/// 把单个自愈动作写到注册表。
fn apply_heal_action(path: &str, action: HealAction) -> Result<()> {
    match action {
        HealAction::Noop => {}
        HealAction::ReplaceStreamDeleteMode => {
            let write_key = RegKey::open_for_write(HKEY_LOCAL_MACHINE, path)?;
            write_key.write_sz(
                PKEY_FX_STREAM_EFFECT_CLSID,
                &guid_to_string(&CLSID_VXAPO_PRE_MIX),
            )?;
            let _ = write_key.delete_value(PKEY_FX_MODE_EFFECT_CLSID);
        }
        HealAction::ReplaceStreamOnly => {
            let write_key = RegKey::open_for_write(HKEY_LOCAL_MACHINE, path)?;
            write_key.write_sz(
                PKEY_FX_STREAM_EFFECT_CLSID,
                &guid_to_string(&CLSID_VXAPO_PRE_MIX),
            )?;
        }
        HealAction::DeleteModeOnly => {
            let write_key = RegKey::open_for_write(HKEY_LOCAL_MACHINE, path)?;
            let _ = write_key.delete_value(PKEY_FX_MODE_EFFECT_CLSID);
        }
    }
    Ok(())
}
