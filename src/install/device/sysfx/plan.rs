//! install/device/sysfx 端点定位与接管/恢复计划。

use crate::install::device::slots::InstallMode;
use crate::object::vx_reg_props::{CLSID_VXAPO_POST_MIX, CLSID_VXAPO_PRE_MIX};
use crate::sys::com::prelude::guid_to_string;
use crate::sys::registry::RegKey;
use crate::utils::vx_error::Result;
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

use super::types::{
    DEVICE_CLASSES_ROOT, FX_SLOT_MFX_VALUE_NAME, FX_SLOT_SFX_VALUE_NAME, KS_AUDIO_CLASS,
    KS_RENDER_CLASS, MS_CAPX_MODE_CLSID, MS_CAPX_STREAM_CLSID, PKEY_AUDIO_ENDPOINT_ASSOCIATION,
    PKEY_DEVICE_INSTANCE_ID, PKEY_FX_ASSOCIATION, PKEY_FX_MODE_EFFECT_CLSID,
    PKEY_FX_STREAM_EFFECT_CLSID, SysFxBackup, SysFxChange, WMALFX_CONTEXT,
};

// ── 公开 API ───────────────────────────────────────────────────────────────

/// 从端点根键读取设备实例 ID 与节点类型。
///
/// 返回 `(device_instance_id, node_type_guid)`，缺失时为 `None`。
pub fn endpoint_identity(endpoint_key: &RegKey) -> (Option<String>, Option<String>) {
    let props = match endpoint_key.open_sub_key("Properties") {
        Ok(k) => k,
        Err(_) => return (None, None),
    };
    (
        props.read_sz(PKEY_DEVICE_INSTANCE_ID),
        props.read_sz(PKEY_AUDIO_ENDPOINT_ASSOCIATION),
    )
}

/// 查找与指定端点对应的 `MSFX\N` 模板键（HKLM 相对路径列表）。
///
/// 匹配规则：
/// - 设备实例 ID 归一化后出现在 DeviceClasses 实例键名中；
/// - `MSFX\N` 的 `PKEY_FX_Association` 与端点节点类型一致；
/// - 键内存在微软 CAPX APO 或 `{B13412EE-...}` 上下文，才会纳入接管范围。
pub fn find_msfx_entries(device_id: Option<&str>, node_type: Option<&str>) -> Result<Vec<String>> {
    let mut result = Vec::new();
    let Some(device_id) = device_id else {
        return Ok(result);
    };
    let normalized = normalize_device_id(device_id);
    if normalized.is_empty() {
        return Ok(result);
    }

    // 快速路径：DeviceClasses 实例键名 = `##?#{归一化设备ID}#{KS类GUID}`
    // （USB 等标准设备，大小写不敏感）。直接构造候选路径，把「首次切换到
    // 新端点时 Initialize 的数百次注册表打开」降为几次，全树自愈扫描会阻塞
    // 音频服务控制线程，导致切换设备后首秒音频断续。
    for class_guid in [KS_RENDER_CLASS, KS_AUDIO_CLASS] {
        let candidates = [
            format!("{DEVICE_CLASSES_ROOT}\\{class_guid}\\##?#{normalized}#{class_guid}"),
            format!("{DEVICE_CLASSES_ROOT}\\{class_guid}\\{normalized}#{class_guid}"),
        ];
        for instance_path in candidates {
            if RegKey::open(HKEY_LOCAL_MACHINE, &instance_path).is_err() {
                continue;
            }
            collect_msfx_from_instance(&instance_path, node_type, &mut result)?;
        }
    }
    if !result.is_empty() {
        return Ok(result);
    }

    // 回退：完整树枚举（非标准实例名变体，如虚拟设备）。
    for class_guid in [KS_RENDER_CLASS, KS_AUDIO_CLASS] {
        let class_path = format!("{DEVICE_CLASSES_ROOT}\\{class_guid}");
        let class_key = match RegKey::open(HKEY_LOCAL_MACHINE, &class_path) {
            Ok(k) => k,
            Err(_) => continue,
        };

        let instances = match class_key.enum_sub_keys() {
            Ok(v) => v,
            Err(_) => continue,
        };
        for instance in instances {
            if !instance.to_lowercase().contains(&normalized) {
                continue;
            }
            let instance_path = format!("{}\\{}", class_path, instance);
            collect_msfx_from_instance(&instance_path, node_type, &mut result)?;
        }
    }

    Ok(result)
}

/// 枚举单个 DeviceClasses 实例下所有引用（如 `#GLOBAL`）的 `MSFX\N` 条目，
/// 命中端点节点类型的条目写入 `result`（快速路径与全树回退共用）。
fn collect_msfx_from_instance(
    instance_path: &str,
    node_type: Option<&str>,
    result: &mut Vec<String>,
) -> Result<()> {
    let instance_key = match RegKey::open(HKEY_LOCAL_MACHINE, instance_path) {
        Ok(k) => k,
        Err(_) => return Ok(()),
    };
    let references = match instance_key.enum_sub_keys() {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    for reference in references {
        let msfx_root = format!("{}\\{}\\Device Parameters\\MSFX", instance_path, reference);
        let msfx_key = match RegKey::open(HKEY_LOCAL_MACHINE, &msfx_root) {
            Ok(k) => k,
            Err(_) => continue,
        };
        let indexes = match msfx_key.enum_sub_keys() {
            Ok(v) => v,
            Err(_) => continue,
        };
        for index in indexes {
            let entry_path = format!("{}\\{}", msfx_root, index);
            if matches_endpoint(&entry_path, node_type)? {
                result.push(entry_path);
            }
        }
    }
    Ok(())
}

/// 计算接管 `MSFX\N` 模板所需的注册表变更。
///
/// - 默认/EFX 模式：`,5` 指向 VxAPO PreMix，清除 `,6`（微软 MFX 因此不参与）；
/// - SfxMfx 模式：把 `,5` 换成 VxAPO PreMix，`,6` 换成 VxAPO PostMix。
pub fn plan_msfx_takeover(
    paths: &[String],
    mode: InstallMode,
    install_premix: bool,
    install_postmix: bool,
) -> Result<Vec<SysFxChange>> {
    let mut changes = Vec::new();
    for path in paths {
        let key = RegKey::open(HKEY_LOCAL_MACHINE, path)?;
        changes.extend(super::plan_takeover_for_key(
            &key,
            path,
            mode,
            install_premix,
            install_postmix,
        )?);
    }
    Ok(changes)
}

/// 单个 `MSFX\N` 模板键的接管计划（读值来自传入的键，便于用 HKCU 键单测）。
///
/// 只生成针对模板值 `PKEY_FX_STREAM_EFFECT_CLSID` / `PKEY_FX_MODE_EFFECT_CLSID`
/// 的变更；端点 `FxProperties` 槽位值由安装流程按 [`ApoSlot`] 管理。
pub(in crate::install::device) fn plan_takeover_for_key(
    key: &RegKey,
    path: &str,
    mode: InstallMode,
    install_premix: bool,
    install_postmix: bool,
) -> Result<Vec<SysFxChange>> {
    let mut changes = Vec::new();
    let stream = key.read_sz(PKEY_FX_STREAM_EFFECT_CLSID);
    let mode_effect = key.read_sz(PKEY_FX_MODE_EFFECT_CLSID);
    let has_context = key.key_exists_child(WMALFX_CONTEXT)?;

    let stream_is_ms = stream.as_deref().is_some_and(is_ms_stream_clsid);
    let stream_is_vxapo = stream.as_deref().is_some_and(is_vxapo_clsid);
    if !(stream_is_ms || stream_is_vxapo || has_context) {
        return Ok(changes);
    }

    // StreamEffect：仅当存在微软/旧 VxAPO 值时才替换。
    if install_premix && (stream_is_ms || stream_is_vxapo) && !stream_is_vxapo {
        changes.push(SysFxChange {
            key_path: path.to_string(),
            value_name: PKEY_FX_STREAM_EFFECT_CLSID.to_string(),
            original: stream,
            target: Some(guid_to_string(&CLSID_VXAPO_PRE_MIX)),
        });
    }

    // ModeEffect：SfxMfx 用 VxAPO PostMix，其余模式删除微软 MFX。
    let mode_is_ms = mode_effect.as_deref().is_some_and(is_ms_mode_clsid);
    let mode_is_vxapo = mode_effect.as_deref().is_some_and(is_vxapo_clsid);
    if mode == InstallMode::SfxMfx && install_postmix {
        if mode_is_ms && !mode_is_vxapo {
            changes.push(SysFxChange {
                key_path: path.to_string(),
                value_name: PKEY_FX_MODE_EFFECT_CLSID.to_string(),
                original: mode_effect,
                target: Some(guid_to_string(&CLSID_VXAPO_POST_MIX)),
            });
        }
    } else if mode_is_ms || mode_is_vxapo {
        changes.push(SysFxChange {
            key_path: path.to_string(),
            value_name: PKEY_FX_MODE_EFFECT_CLSID.to_string(),
            original: mode_effect,
            target: None,
        });
    }
    Ok(changes)
}

/// 根据安装时保存的备份生成恢复微软默认效果的变更。
///
/// 每条备份按 `key_path + value_name` 定位一个值：备份里的键可能已随端点重新枚举
/// 消失（拔插、端口迁移后 GUID 变化），那种情况下跳过该条备份。
///
/// 端点 `FxProperties` 槽位值（`{d04e05a6-...},5/6`）只回滚安装流程写入的 VxAPO
/// CLSID：当前值仍是 VxAPO 时写回原值；被第三方接管时保留接管者。
/// 模板键的 StreamEffect/ModeEffect 沿用微软 CAPX 判定。
pub fn plan_msfx_restore(backups: &[SysFxBackup]) -> Result<Vec<SysFxChange>> {
    let mut changes = Vec::new();
    for backup in backups {
        let Ok(key) = RegKey::open(HKEY_LOCAL_MACHINE, &backup.key_path) else {
            continue;
        };
        let current = key.read_sz(&backup.value_name);
        // 原值存在时：当前为空（被安装删除）或仍是 VxAPO 才写回；原值不存在时：
        // 仅当前仍是 VxAPO 才删除。两种情况下第三方接管者都保留。
        let needs_restore = match &backup.original {
            Some(_) => current.is_none() || current.as_deref().is_some_and(is_vxapo_clsid),
            None => current.as_deref().is_some_and(is_vxapo_clsid),
        };
        if !needs_restore {
            continue;
        }
        let target = backup.original.clone();
        if target == current {
            continue;
        }
        changes.push(SysFxChange {
            key_path: backup.key_path.clone(),
            value_name: backup.value_name.clone(),
            original: current,
            target,
        });
    }
    Ok(changes)
}

/// 无备份时的兜底恢复：把仍是 VxAPO 的 `MSFX\N` 恢复为微软 CAPX 默认值。
pub fn plan_msfx_restore_defaults(paths: &[String]) -> Result<Vec<SysFxChange>> {
    let mut changes = Vec::new();
    for path in paths {
        let key = RegKey::open(HKEY_LOCAL_MACHINE, path)?;
        let current_stream = key.read_sz(PKEY_FX_STREAM_EFFECT_CLSID);
        let current_mode = key.read_sz(PKEY_FX_MODE_EFFECT_CLSID);

        if current_stream.as_deref().is_some_and(is_vxapo_clsid) {
            changes.push(SysFxChange {
                key_path: path.clone(),
                value_name: PKEY_FX_STREAM_EFFECT_CLSID.to_string(),
                original: current_stream,
                target: Some(MS_CAPX_STREAM_CLSID.to_string()),
            });
            if current_mode.is_none() {
                // 安装时删除了微软 MFX；无备份也按 CAPX 默认值恢复。
                changes.push(SysFxChange {
                    key_path: path.clone(),
                    value_name: PKEY_FX_MODE_EFFECT_CLSID.to_string(),
                    original: None,
                    target: Some(MS_CAPX_MODE_CLSID.to_string()),
                });
            }
        }
        if current_mode.as_deref().is_some_and(is_vxapo_clsid) {
            changes.push(SysFxChange {
                key_path: path.clone(),
                value_name: PKEY_FX_MODE_EFFECT_CLSID.to_string(),
                original: current_mode,
                target: Some(MS_CAPX_MODE_CLSID.to_string()),
            });
        }
    }
    Ok(changes)
}

/// 卸载时把仍是 VxAPO 的端点 `FxProperties` 槽位恢复为无 APO（删除该值）。
///
/// 只处理 `,5`（SFX）与 `,6`（MFX）两个槽位：安装流程会写它们（SFX 为 VxAPO PreMix，
/// SfxMfx 模式的 MFX 为 VxAPO PostMix），卸载后残留会让 Windows 继续加载已删除的 APO。
/// 槽位已被第三方 APO 接管时保留接管者。
pub fn plan_fx_slot_restore(fx_key: &RegKey) -> Vec<SysFxChange> {
    let mut changes = Vec::new();
    for value_name in [FX_SLOT_SFX_VALUE_NAME, FX_SLOT_MFX_VALUE_NAME] {
        let current = fx_key.read_sz(value_name);
        if current.as_deref().is_some_and(is_vxapo_clsid) {
            changes.push(SysFxChange {
                key_path: String::new(),
                value_name: value_name.to_string(),
                original: current,
                target: None,
            });
        }
    }
    changes
}

/// 把变更列表转成逐值原始值备份（`key_path + value_name`，每个被改动的值一条）。
///
/// 模板键与端点 `FxProperties` 槽位都按同一格式记录：`key_path` 是完整注册表路径，
/// `value_name` 是该键下的值名，`original` 为改动前原值（None 表示当时不存在）。
pub fn changes_to_backups(changes: &[SysFxChange]) -> Vec<SysFxBackup> {
    changes
        .iter()
        .map(|change| SysFxBackup {
            key_path: change.key_path.clone(),
            value_name: change.value_name.clone(),
            original: change.original.clone(),
        })
        .collect()
}

/// 编码备份为 REG_MULTI_SZ 行（`key_path|value_name|original`，None 用 `-`）。
pub fn encode_backups(backups: &[SysFxBackup]) -> Vec<String> {
    backups
        .iter()
        .map(|b| {
            format!(
                "{}|{}|{}",
                b.key_path,
                b.value_name,
                b.original.as_deref().unwrap_or("-")
            )
        })
        .collect()
}

/// 解码 [`encode_backups`] 生成的 REG_MULTI_SZ。
pub fn decode_backups(values: &[String]) -> Vec<SysFxBackup> {
    values
        .iter()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '|');
            let key_path = parts.next()?;
            let value_name = parts.next()?;
            let original = parts.next()?;
            Some(SysFxBackup {
                key_path: key_path.to_string(),
                value_name: value_name.to_string(),
                original: (original != "-").then(|| original.to_string()),
            })
        })
        .collect()
}

// ── 内部辅助 ───────────────────────────────────────────────────────────────

/// 设备实例 ID（如 `{1}.USB\VID_...\6&...`）→ DeviceClasses 实例键的匹配片段
/// （如 `USB#VID_...#6&...`，小写）。
pub(super) fn normalize_device_id(device_id: &str) -> String {
    let trimmed = device_id.trim();
    // 去掉 Windows 实例 ID 的 `{N}.` 前缀；没有前缀时原样保留。
    // 例如 `{1}.USB\VID_...` → `USB\VID_...`；
    // `{2}.\\?\usb#...` → `\\?\usb#...`（随后 `\` 归一为 `#`）。
    let after_prefix = trimmed
        .find("}.")
        .map(|i| &trimmed[i + 2..])
        .unwrap_or(trimmed);
    after_prefix.replace('\\', "#").to_lowercase()
}

/// 判断 `MSFX\N` 是否属于指定端点的节点类型，且是微软 CAPX 效果。
fn matches_endpoint(entry_path: &str, node_type: Option<&str>) -> Result<bool> {
    let key = match RegKey::open(HKEY_LOCAL_MACHINE, entry_path) {
        Ok(k) => k,
        Err(_) => return Ok(false),
    };

    if let Some(expected) = node_type {
        let actual = key.read_sz(PKEY_FX_ASSOCIATION);
        match actual {
            Some(a) if a.eq_ignore_ascii_case(expected) => {}
            _ => return Ok(false),
        }
    }

    let has_ms_clsid = key
        .read_sz(PKEY_FX_STREAM_EFFECT_CLSID)
        .as_deref()
        .is_some_and(is_ms_stream_clsid)
        || key
            .read_sz(PKEY_FX_MODE_EFFECT_CLSID)
            .as_deref()
            .is_some_and(is_ms_mode_clsid);
    let has_context = key.key_exists_child(WMALFX_CONTEXT)?;
    Ok(has_ms_clsid || has_context)
}

pub fn is_ms_stream_clsid(v: &str) -> bool {
    v.eq_ignore_ascii_case(MS_CAPX_STREAM_CLSID)
}

pub fn is_ms_mode_clsid(v: &str) -> bool {
    v.eq_ignore_ascii_case(MS_CAPX_MODE_CLSID)
}

pub fn is_vxapo_clsid(v: &str) -> bool {
    let pre = guid_to_string(&CLSID_VXAPO_PRE_MIX);
    let post = guid_to_string(&CLSID_VXAPO_POST_MIX);
    v.eq_ignore_ascii_case(&pre) || v.eq_ignore_ascii_case(&post)
}
