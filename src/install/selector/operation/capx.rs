//! install/selector/operation/sysfx.rs — CAPX 设备默认效果接管/还原

//! 共享导入见父模块 install/selector/operation.rs。

use super::execute::*;
use super::helpers::*;
use super::*;

/// 接管指定端点的 Windows“设备默认效果”。
///
/// 两部分：
/// 1. 设备接口 `MSFX\N` 模板：微软 StreamEffect → VxAPO PreMix，删除 ModeEffect；
/// 2. 端点 FxProperties `,6`（MFX）：非 SfxMfx 模式时删除微软 MFX，避免与
///    VxAPO PostMix（`,7`）重复处理。
///
/// 所有原始值写入事务，安装失败自动回滚；成功后再持久化到 VxAPO 信息区，
/// 供卸载恢复。
pub(super) fn take_over_sysfx(
    device_guid: &str,
    endpoint_path: &str,
    fx_key: &RegKey,
    config: &InstallConfig,
    tx: &mut Transaction,
) -> Result<()> {
    let endpoint_key = RegKey::open(HKEY_LOCAL_MACHINE, endpoint_path)?;
    let (device_id, node_type) = sysfx::endpoint_identity(&endpoint_key);
    let paths = sysfx::find_msfx_entries(device_id.as_deref(), node_type.as_deref())?;
    let mut changes = sysfx::plan_msfx_takeover(
        &paths,
        config.install_mode,
        config.install_premix,
        config.install_postmix,
    )?;

    // 端点 FxProperties 上的微软 MFX 槽位：默认模式（SfxEfx）下删除。
    // 只匹配微软 CAPX ModeEffect CLSID；槽位已是第三方 APO 时保留接管者。
    if config.install_mode != InstallMode::SfxMfx {
        let fx_path = format!("{}\\{}", endpoint_path, FX_PROPERTIES_KEY);
        if let Ok(RegValue::Sz(mode)) = fx_key.read_value(sysfx::FX_SLOT_MFX_VALUE_NAME)
            && sysfx::is_ms_mode_clsid(&mode)
        {
            changes.push(sysfx::SysFxChange {
                key_path: fx_path,
                value_name: sysfx::FX_SLOT_MFX_VALUE_NAME.to_string(),
                original: Some(mode),
                target: None,
            });
        }
    }

    if changes.is_empty() {
        return Ok(());
    }

    for change in &changes {
        // 原值可能是 None（该值此前不存在）：回滚用 None 表示删除。
        let key = RegKey::open_for_write(HKEY_LOCAL_MACHINE, &change.key_path)?;
        tx.record(RollbackAction::RestoreValue {
            root: HKEY_LOCAL_MACHINE,
            key_path: change.key_path.clone(),
            name: change.value_name.clone(),
            backup: change.original.as_ref().map(|s| RegValue::Sz(s.clone())),
        });
        match &change.target {
            Some(target) => key.write_sz(&change.value_name, target)?,
            None => key.delete_value(&change.value_name)?,
        }
    }

    let backups = sysfx::changes_to_backups(&changes);
    if !backups.is_empty() {
        let info_key = format!("{}\\{}", CHILD_APO_PATH_ROOT, device_guid);
        let (root, sub_key) = split_hklm_path(&info_key)?;
        let info = RegKey::open_for_write(root, sub_key)?;
        info.write_multi_value(sysfx::SYSFX_BACKUP_VALUE, &sysfx::encode_backups(&backups))?;
    }

    Ok(())
}

/// 卸载时恢复微软默认效果（优先用信息区备份，无备份则按 CAPX 默认值兜底）。
pub(super) fn restore_sysfx(device_guid: &str, endpoint_path: &str) -> Result<()> {
    let info_key = format!("{}\\{}", CHILD_APO_PATH_ROOT, device_guid);
    let backups = match split_hklm_path(&info_key) {
        Ok((root, sub_key)) => RegKey::open(root, sub_key)
            .ok()
            .and_then(|k| k.read_multi_value(sysfx::SYSFX_BACKUP_VALUE).ok())
            .map(|values| sysfx::decode_backups(&values))
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };

    let fx_path = format!("{}\\{}", endpoint_path, FX_PROPERTIES_KEY);
    let changes = if !backups.is_empty() {
        let mut planned = sysfx::plan_msfx_restore(&backups)?;
        // 端点 FxProperties 槽位不在模板键里，备份中属于槽位的条目改为在端点键上执行。
        for change in &mut planned {
            if change.key_path.is_empty() {
                change.key_path = fx_path.clone();
            }
        }
        planned
    } else {
        let endpoint_key = RegKey::open(HKEY_LOCAL_MACHINE, endpoint_path)?;
        let (device_id, node_type) = sysfx::endpoint_identity(&endpoint_key);
        let paths = sysfx::find_msfx_entries(device_id.as_deref(), node_type.as_deref())?;
        let mut planned = sysfx::plan_msfx_restore_defaults(&paths)?;
        // 无备份时同样清理端点 FxProperties 上仍是 VxAPO 的 SFX/MFX 槽位。
        if let Ok(fx_key) = RegKey::open(HKEY_LOCAL_MACHINE, &fx_path) {
            for mut change in sysfx::plan_fx_slot_restore(&fx_key) {
                change.key_path = fx_path.clone();
                planned.push(change);
            }
        }
        planned
    };

    // 逐条尽力写回：模板键可能在读取备份与写回之间被系统删除，单条失败
    // 不该挡住其余模板值，也不该让卸载停在恢复阶段。
    for change in &changes {
        let key = match RegKey::open_for_write(HKEY_LOCAL_MACHINE, &change.key_path) {
            Ok(k) => k,
            Err(e) => {
                log::warn!(
                    "restore_sysfx: 打开模板键失败，跳过 {}：{e}",
                    change.key_path
                );
                continue;
            }
        };
        let written = match &change.target {
            Some(target) => key.write_sz(&change.value_name, target),
            None => key.delete_value(&change.value_name),
        };
        if let Err(e) = written {
            log::warn!("restore_sysfx: 写回 {} 失败：{e}", change.key_path);
        }
    }

    Ok(())
}
