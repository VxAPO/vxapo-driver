//! install/selector/operation/restore.rs — 快照基线槽位恢复原语
//!
//! 职责：先由 [`restore_snapshot_baseline`] 卸载 VxAPO，再以事务把快照基线中
//! 非 VxAPO 的第三方 APO GUID 写回当前为空的 FxProperties 槽位。
//! 恢复范围限定在 5 个槽位；Child APOs 信息区、ProcessingModes、配置开关
//! 保持卸载后的状态。

use super::execute::Transaction;
use super::helpers::record_value_backup;
use super::*;

/// 一次快照基线恢复的结果。
///
/// `restored_slots` 仅记录本次实际写入的槽位；当前值与基线相等的槽位视为已满足，
/// 不计入任何列表。
#[derive(Debug, Clone, Default)]
pub struct RestoreReport {
    /// 本次写回基线 GUID 的槽位值名，例如 `{d04e05a6-...},5`。
    pub restored_slots: Vec<String>,
    /// 基线为空且当前仍为空的槽位值名。
    pub empty_slots: Vec<String>,
    /// 保留现状的槽位及原因（当前值或基线为 VxAPO CLSID）。
    pub skipped_slots: Vec<(String, String)>,
    /// 未致命的告警。
    pub warnings: Vec<String>,
}

/// 按快照基线恢复设备端点的 FxProperties 槽位占用。
///
/// 流程：
/// 1. 调用 [`uninstall_endpoint`] 清除 VxAPO 槽位、恢复 SysFx 并删除 VxAPO 信息区；
/// 2. 定位端点并打开 FxProperties（键缺失时跳过槽位写入）；
/// 3. 用 [`Transaction`] 保护槽位写入，成功后提交事务；写失败时返回 `Err`，
///    事务 Drop 将已写槽位回滚到卸载后的状态。
///
/// `uninstall_endpoint` 在事务之外执行，恢复写入失败不会重新安装 VxAPO。
pub fn restore_snapshot_baseline(
    device_guid: &str,
    baseline_slots: &[SlotValue; 5],
) -> Result<RestoreReport> {
    uninstall_endpoint(device_guid)?;
    let endpoint_path = find_endpoint_path(device_guid)?;
    let fx_path = format!("{}\\{}", endpoint_path, FX_PROPERTIES_KEY);
    let fx_key = match RegKey::open_if_exists(HKEY_LOCAL_MACHINE, &fx_path)? {
        Some(_) => Some(RegKey::open_for_write(HKEY_LOCAL_MACHINE, &fx_path)?),
        None => None,
    };
    let mut tx = Transaction::new();
    let report = restore_slots_at(
        HKEY_LOCAL_MACHINE,
        fx_key.as_ref(),
        &fx_path,
        baseline_slots,
        &mut tx,
    )?;
    tx.commit();
    Ok(report)
}

/// 在指定根键与 FxProperties 上执行槽位恢复，由调用方负责事务提交。
///
/// `fx_key` 为 `None` 表示 FxProperties 键缺失：不创建键，基线 GUID 槽位记入
/// `empty_slots`，VxAPO 基线槽位记入 `skipped_slots`。
///
/// 每个实际写入的槽位在写入前经 [`record_value_backup`] 登记当前原始值，
/// 写失败立即返回 `Err`，由未提交的 `tx` 回滚。
pub(super) fn restore_slots_at(
    root: windows::Win32::System::Registry::HKEY,
    fx_key: Option<&RegKey>,
    fx_path: &str,
    baseline_slots: &[SlotValue; 5],
    tx: &mut Transaction,
) -> Result<RestoreReport> {
    let mut report = RestoreReport::default();
    for (index, slot) in ApoSlot::ALL.iter().enumerate() {
        let name = slot.value_name();
        let target = match baseline_slots[index] {
            SlotValue::Guid(g) if is_vxapo_clsid(&g) => {
                report.skipped_slots.push((
                    name,
                    format!(
                        "基线记录为 VxAPO CLSID {}，请运行 install 重新安装 VxAPO。",
                        guid_to_string(&g)
                    ),
                ));
                continue;
            }
            SlotValue::Guid(g) if crate::utils::guid::is_zero_guid(&g) => None,
            SlotValue::Guid(g) => Some(g),
            SlotValue::NoKey | SlotValue::NoValue => None,
        };
        let Some(key) = fx_key else {
            report.empty_slots.push(name);
            continue;
        };
        let current = read_current_guid(key, &name)?;
        let Some(target) = target else {
            match current {
                None => report.empty_slots.push(name),
                Some(guid) => report.skipped_slots.push((
                    name,
                    format!(
                        "基线为空，当前由第三方 APO 占用（当前值 {}），保留现状。",
                        guid_to_string(&guid)
                    ),
                )),
            }
            continue;
        };
        match current {
            Some(guid) if guid == target => {}
            Some(guid) => report.skipped_slots.push((
                name,
                format!(
                    "当前槽位已被其他 APO 占用（当前值 {}），保留现状。",
                    guid_to_string(&guid)
                ),
            )),
            None => {
                let text = guid_to_string(&target);
                let backup = record_value_backup(root, key, fx_path, &name, tx);
                if let Err(e) = backup {
                    return Err(VxApoError::internal(format!(
                        "恢复快照槽位失败：{fx_path}\\{name} 读取原值出错：{e}"
                    )));
                }
                if let Err(e) = key.write_sz(&name, &text) {
                    return Err(VxApoError::internal(format!(
                        "恢复快照槽位失败：写入 {fx_path}\\{name} = {text} 出错：{e}"
                    )));
                }
                report.restored_slots.push(name);
            }
        }
    }
    Ok(report)
}

/// 判断 CLSID 是否属于 VxAPO 自身（PreMix 或 PostMix）。
fn is_vxapo_clsid(guid: &GUID) -> bool {
    *guid == CLSID_VXAPO_PRE_MIX || *guid == CLSID_VXAPO_POST_MIX
}

/// 读取槽位当前 GUID：缺失或无法解析为非零 GUID 时返回 `Ok(None)`。
///
/// 注册表访问错误（权限等）原样返回 `Err`，与值缺失区分。
fn read_current_guid(key: &RegKey, name: &str) -> Result<Option<GUID>> {
    let raw = match key.read_value(name) {
        Ok(value) => value,
        Err(e) if crate::sys::registry::is_not_found_error(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let guid = match raw {
        RegValue::Sz(text) => crate::utils::guid::parse_guid_string(text.trim()),
        RegValue::Binary(bytes) if bytes.len() >= 16 => crate::utils::guid::guid_from_bytes(&bytes),
        _ => None,
    };
    Ok(guid.filter(|g| !crate::utils::guid::is_zero_guid(g)))
}
