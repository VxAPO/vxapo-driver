//! install/device/sysfx.rs — Windows CAPX “设备默认效果”接管
//!
//! 背景（实证）：
//! - 通用 USB 音频设备（wdma_usb.inf）会在设备接口注册表
//!   `HKLM\SYSTEM\CurrentControlSet\Control\DeviceClasses\...\Device Parameters\MSFX\N`
//!   下写入“Microsoft Audio Home Theater Effects”（CAPX 系统效果模板）。
//! - 该模板包含两个微软 APO：StreamEffectClsid（`,5`）与 ModeEffectClsid（`,6`），
//!   并带 `{B13412EE-...}` 设置上下文。
//! - 只修改端点 `FxProperties` 时，Windows 重启/重新枚举端点后可能从该模板
//!   重新灌入微软 APO，导致“设备默认效果”开启时微软 APO 与 VxAPO 同时工作。
//!
//! 本模块负责：
//! 1. 按端点设备实例 + 节点类型定位对应的 `MSFX\N` 模板；
//! 2. 将微软 StreamEffectClsid 指向 VxAPO PreMix，并清除 ModeEffectClsid
//!    （避免 VxAPO PostMix 与微软 MFX/EFX 重复处理）；
//! 3. 在 VxAPO 安装信息区保存原始值，卸载时恢复微软默认效果。

use crate::install::device::slots::ApoSlot;
use crate::install::device::slots::InstallMode;
use crate::object::vx_reg_props::{CLSID_VXAPO_POST_MIX, CLSID_VXAPO_PRE_MIX};
use crate::sys::com::prelude::guid_to_string;
use crate::sys::registry::RegKey;
use crate::utils::vx_error::Result;
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;

// ── DeviceClasses 路径与 KS 分类 GUID ──────────────────────────────────────

const DEVICE_CLASSES_ROOT: &str = r"SYSTEM\CurrentControlSet\Control\DeviceClasses";
/// KSCATEGORY_RENDER（65E8773E-...）。
const KS_RENDER_CLASS: &str = "{65E8773E-8F56-11D0-A3B9-00A0C9223196}";
/// KSCATEGORY_AUDIO（6994AD04-...）。
const KS_AUDIO_CLASS: &str = "{6994AD04-93EF-11D0-A3CC-00A0C9223196}";

// ── CAPX 模板（MSFX\N）值名（audioenginebaseapo.h 实证）────────────────────

/// `PKEY_FX_Association`（`,0`）：节点类型 GUID，用于把端点映射到 `MSFX\N`。
const PKEY_FX_ASSOCIATION: &str = "{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},0";
/// 模板键的 `PKEY_FX_StreamEffectClsid`（`,5`）：StreamEffect APO。
pub const PKEY_FX_STREAM_EFFECT_CLSID: &str = "{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},5";
/// 模板键的 `PKEY_FX_ModeEffectClsid`（`,6`）：ModeEffect APO。
pub const PKEY_FX_MODE_EFFECT_CLSID: &str = "{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},6";

// ── 端点 FxProperties 槽位值名（与模板值名字符串相同，语义是端点槽位）────────
//
// FxProperties 的 SFX（`,5`）与 MFX（`,6`）槽位与 MSFX 模板的 StreamEffect/ModeEffect
// 同名但属于不同键。模板变更只写 `MSFX\N` 键；端点槽位由安装/卸载流程按 ApoSlot 管理，
// CAPX 接管只在端点 MFX 槽位值为微软 CAPX MFX 时清理它。

/// 端点 FxProperties 的 SFX 槽位值名（`,5`）。
pub const FX_SLOT_SFX_VALUE_NAME: &str = "{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},5";
/// 端点 FxProperties 的 MFX 槽位值名（`,6`）。
pub const FX_SLOT_MFX_VALUE_NAME: &str = "{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},6";
/// 微软 WMALFXGFX APO 的设置上下文子键。
const WMALFX_CONTEXT: &str = "{B13412EE-07AF-4C57-B08B-E327F8DB085B}";

// ── 微软 CAPX APO CLSID（wdmaudio.inf FXCapX.AddReg 实证）──────────────────

/// WM LFX APO（StreamEffect）。
const MS_CAPX_STREAM_CLSID: &str = "{C9453E73-8C5C-4463-9984-AF8BAB2F5447}";
/// WM GFX APO（ModeEffect）。
const MS_CAPX_MODE_CLSID: &str = "{13AB3EBD-137E-4903-9D89-60BE8277FD17}";

// ── 端点 Properties 值名（Windows 11 实证）─────────────────────────────────

/// `PKEY_DeviceInstanceId`。
const PKEY_DEVICE_INSTANCE_ID: &str = "{B3F8FA53-0004-438E-9003-51A46E139BFC},2";
/// `PKEY_AudioEndpoint_JackSubType`（`,8`）＝端点 KS 节点类型 GUID，
/// 与 `MSFX\N` 的 `PKEY_FX_Association`（`,0`）对应。
const PKEY_AUDIO_ENDPOINT_ASSOCIATION: &str = "{1DA5D803-D492-4EDD-8C23-E0C0FFEE7F0E},8";

/// VxAPO 安装信息区中保存的 MSFX 原始值（REG_MULTI_SZ）。
pub const SYSFX_BACKUP_VALUE: &str = "SysFxBackups";

// ── 变更描述 ───────────────────────────────────────────────────────────────

/// 对某个注册表值的一次接管/恢复变更。
///
/// - `original`：变更前的 REG_SZ 值（None 表示该值当时不存在）。
/// - `target`：变更后的值（None 表示删除该值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysFxChange {
    pub key_path: String,
    pub value_name: String,
    pub original: Option<String>,
    pub target: Option<String>,
}

/// 单个注册表值的原始值备份（供卸载恢复）。
///
/// 覆盖两类键：`MSFX\N` 模板键（`PKEY_FX_StreamEffectClsid` / `PKEY_FX_ModeEffectClsid`）
/// 与端点 `FxProperties` 上的 MFX 槽位值。`original` 为 None 表示该值当时不存在。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysFxBackup {
    pub key_path: String,
    pub value_name: String,
    pub original: Option<String>,
}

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
        changes.extend(plan_takeover_for_key(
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
pub(super) fn plan_takeover_for_key(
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
fn normalize_device_id(device_id: &str) -> String {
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

// ── 测试 ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_device_id_drops_prefix_and_converts_separators() {
        assert_eq!(
            normalize_device_id("{1}.USB\\VID_2D99&PID_A037&MI_00\\6&20BE7186&2&0000"),
            "usb#vid_2d99&pid_a037&mi_00#6&20be7186&2&0000"
        );
    }

    #[test]
    fn normalize_device_id_without_prefix() {
        assert_eq!(
            normalize_device_id("USB\\VID_1234&PID_5678\\1&0"),
            "usb#vid_1234&pid_5678#1&0"
        );
    }

    #[test]
    fn fast_path_candidate_matches_known_instance_name() {
        // 快速路径构造的实例键名应与安装时 SysFxBackups 实证路径一致。
        let normalized = normalize_device_id("{1}.USB\\VID_2D99&PID_A037&MI_00\\6&20BE7186&2&0000");
        let candidate =
            format!("{DEVICE_CLASSES_ROOT}\\{KS_RENDER_CLASS}\\##?#{normalized}#{KS_RENDER_CLASS}");
        let known = r"SYSTEM\CurrentControlSet\Control\DeviceClasses\{65E8773E-8F56-11D0-A3B9-00A0C9223196}\##?#USB#VID_2D99&PID_A037&MI_00#6&20BE7186&2&0000#{65e8773e-8f56-11d0-a3b9-00a0c9223196}";
        assert!(
            candidate.eq_ignore_ascii_case(known),
            "candidate={candidate}\nknown={known}"
        );
    }

    #[test]
    fn ms_clsid_matchers_case_insensitive() {
        assert!(is_ms_stream_clsid("{c9453e73-8c5c-4463-9984-af8bab2f5447}"));
        assert!(is_ms_mode_clsid("{13AB3EBD-137E-4903-9D89-60BE8277FD17}"));
        assert!(!is_ms_stream_clsid(
            "{00000000-0000-0000-0000-000000000000}"
        ));
    }

    #[test]
    fn vxapo_clsid_matcher_accepts_both_clsids() {
        assert!(is_vxapo_clsid(&guid_to_string(&CLSID_VXAPO_PRE_MIX)));
        assert!(is_vxapo_clsid(&guid_to_string(&CLSID_VXAPO_POST_MIX)));
        assert!(!is_vxapo_clsid("{C9453E73-8C5C-4463-9984-AF8BAB2F5447}"));
    }

    #[test]
    fn msfx_heal_action_replaces_only_ms_capx() {
        let ms_stream = Some(MS_CAPX_STREAM_CLSID);
        let ms_mode = Some(MS_CAPX_MODE_CLSID);
        let vx_str = guid_to_string(&CLSID_VXAPO_PRE_MIX);
        let vx = Some(vx_str.as_str());
        let third_party = Some("{6861CFDC-0461-49D5-A8DF-BE5ACD02692F}");

        // 微软 StreamEffect → 替换 + 删微软 ModeEffect。
        assert_eq!(
            msfx_heal_action(ms_stream, ms_mode, true),
            HealAction::ReplaceStreamDeleteMode
        );
        assert_eq!(
            msfx_heal_action(ms_stream, None, false),
            HealAction::ReplaceStreamDeleteMode
        );
        // StreamEffect 已是 VxAPO + 微软 ModeEffect → 只删 ModeEffect。
        assert_eq!(
            msfx_heal_action(vx, ms_mode, true),
            HealAction::DeleteModeOnly
        );
        // 只有微软 ModeEffect → 只删。
        assert_eq!(
            msfx_heal_action(None, ms_mode, false),
            HealAction::DeleteModeOnly
        );
        // 微软 StreamEffect + 第三方 ModeEffect → 只替换 stream，保留第三方 mode。
        assert_eq!(
            msfx_heal_action(ms_stream, third_party, true),
            HealAction::ReplaceStreamOnly
        );
        // 第三方一律不动（即使有 WMALFX 上下文残留，只要不是微软值也不动）。
        assert_eq!(
            msfx_heal_action(third_party, third_party, true),
            HealAction::Noop
        );
        assert_eq!(msfx_heal_action(None, None, true), HealAction::Noop);
    }

    #[test]
    fn changes_to_backups_records_key_and_value() {
        let path = r"SYSTEM\X\MSFX\0".to_string();
        let changes = vec![
            SysFxChange {
                key_path: path.clone(),
                value_name: PKEY_FX_STREAM_EFFECT_CLSID.to_string(),
                original: Some(MS_CAPX_STREAM_CLSID.to_string()),
                target: Some(guid_to_string(&CLSID_VXAPO_PRE_MIX)),
            },
            SysFxChange {
                key_path: path.clone(),
                value_name: PKEY_FX_MODE_EFFECT_CLSID.to_string(),
                original: Some(MS_CAPX_MODE_CLSID.to_string()),
                target: None,
            },
        ];
        let backups = changes_to_backups(&changes);
        assert_eq!(backups.len(), 2);
        assert_eq!(backups[0].key_path, path);
        assert_eq!(backups[0].value_name, PKEY_FX_STREAM_EFFECT_CLSID);
        assert_eq!(backups[0].original.as_deref(), Some(MS_CAPX_STREAM_CLSID));
        assert_eq!(backups[1].value_name, PKEY_FX_MODE_EFFECT_CLSID);
        assert_eq!(backups[1].original.as_deref(), Some(MS_CAPX_MODE_CLSID));
    }

    #[test]
    fn plan_msfx_restore_skips_absent_template_key() {
        // 端点重新枚举后备份指向的模板键消失：没有可恢复的值，跳过而非报错。
        let backups = vec![SysFxBackup {
            key_path: r"SOFTWARE\VxAPO\__absent_template__\FxProperties".to_string(),
            value_name: PKEY_FX_MODE_EFFECT_CLSID.to_string(),
            original: Some(MS_CAPX_MODE_CLSID.to_string()),
        }];
        let changes = plan_msfx_restore(&backups).expect("缺失的模板键不算错误");
        assert!(changes.is_empty());
    }

    #[test]
    fn backup_roundtrip() {
        let backups = vec![SysFxBackup {
            key_path: r"SYSTEM\A\MSFX\0".to_string(),
            value_name: PKEY_FX_STREAM_EFFECT_CLSID.to_string(),
            original: Some(MS_CAPX_STREAM_CLSID.to_string()),
        }];
        let encoded = encode_backups(&backups);
        let decoded = decode_backups(&encoded);
        assert_eq!(decoded, backups);
    }

    #[test]
    fn backup_decode_handles_missing_original() {
        let decoded = decode_backups(&[
            r"SYSTEM\A\MSFX\1|{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},5|-".to_string(),
        ]);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].value_name, PKEY_FX_STREAM_EFFECT_CLSID);
        assert_eq!(decoded[0].original, None);
    }

    #[test]
    fn encode_uses_dash_for_none() {
        let backups = vec![SysFxBackup {
            key_path: "K".to_string(),
            value_name: PKEY_FX_MODE_EFFECT_CLSID.to_string(),
            original: None,
        }];
        assert_eq!(
            encode_backups(&backups),
            vec!["K|{D04E05A6-594B-4FB6-A80D-01AF5EED7D1D},6|-"]
        );
    }

    #[test]
    fn takeover_plan_only_targets_template_values() {
        use windows::Win32::System::Registry::HKEY_CURRENT_USER;

        // 模拟含模板值的 MSFX 键：生成的变更只能针对模板值名，不涉及端点槽位。
        const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_SysfxTakeover";
        let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
        let key = RegKey::create(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
        key.write_sz(PKEY_FX_STREAM_EFFECT_CLSID, MS_CAPX_STREAM_CLSID)
            .unwrap();
        key.write_sz(PKEY_FX_MODE_EFFECT_CLSID, MS_CAPX_MODE_CLSID)
            .unwrap();

        let changes = plan_takeover_for_key(&key, TEST_ROOT, InstallMode::SfxEfx, true, true)
            .expect("接管计划应生成");
        assert!(!changes.is_empty());
        for change in &changes {
            assert!(
                change.value_name == PKEY_FX_STREAM_EFFECT_CLSID
                    || change.value_name == PKEY_FX_MODE_EFFECT_CLSID,
                "只允许模板值名：{}",
                change.value_name
            );
            assert_eq!(change.key_path, TEST_ROOT);
        }
        // SfxEfx：stream 换 PreMix，mode 删除。
        assert_eq!(changes.len(), 2);
        assert_eq!(
            changes[0].target,
            Some(guid_to_string(&CLSID_VXAPO_PRE_MIX))
        );
        assert_eq!(changes[1].target, None);

        drop(key);
        let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    }

    #[test]
    fn takeover_plan_skips_third_party_mode_and_vxapo_stream() {
        use windows::Win32::System::Registry::HKEY_CURRENT_USER;

        // stream 已是 VxAPO、mode 是微软 CAPX：只删 mode（D-P2-20 用例）。
        const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_SysfxTakeover2";
        let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
        let key = RegKey::create(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
        let vx = guid_to_string(&CLSID_VXAPO_PRE_MIX);
        key.write_sz(PKEY_FX_STREAM_EFFECT_CLSID, &vx).unwrap();
        key.write_sz(PKEY_FX_MODE_EFFECT_CLSID, MS_CAPX_MODE_CLSID)
            .unwrap();

        let changes = plan_takeover_for_key(&key, TEST_ROOT, InstallMode::SfxEfx, true, true)
            .expect("接管计划应生成");
        assert_eq!(changes.len(), 1, "stream 已是 VxAPO 时不重写");
        assert_eq!(changes[0].value_name, PKEY_FX_MODE_EFFECT_CLSID);
        assert_eq!(changes[0].target, None);

        // 第三方 mode：不产生任何变更（第三方 APO 一律不动）。
        let key = RegKey::open_for_write(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
        key.write_sz(
            PKEY_FX_MODE_EFFECT_CLSID,
            "{6861CFDC-0461-49D5-A8DF-BE5ACD02692F}",
        )
        .unwrap();
        let changes = plan_takeover_for_key(&key, TEST_ROOT, InstallMode::SfxEfx, true, true)
            .expect("接管计划应生成");
        assert!(changes.is_empty(), "第三方 mode 不动");

        drop(key);
        let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    }

    #[test]
    fn fx_slot_restore_only_touches_vxapo_slots() {
        use windows::Win32::System::Registry::HKEY_CURRENT_USER;

        const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_SlotRestore";
        let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
        let key = RegKey::create(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
        key.write_sz(
            FX_SLOT_SFX_VALUE_NAME,
            &guid_to_string(&CLSID_VXAPO_PRE_MIX),
        )
        .unwrap();
        key.write_sz(
            FX_SLOT_MFX_VALUE_NAME,
            "{6861CFDC-0461-49D5-A8DF-BE5ACD02692F}",
        )
        .unwrap();
        let changes = plan_fx_slot_restore(&key);
        assert_eq!(changes.len(), 1, "只清理仍是 VxAPO 的槽位");
        assert_eq!(changes[0].value_name, FX_SLOT_SFX_VALUE_NAME);
        assert_eq!(changes[0].target, None);

        drop(key);
        let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    }
}
