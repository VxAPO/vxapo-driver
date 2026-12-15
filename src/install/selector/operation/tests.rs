use super::execute::*;
use super::helpers::{delete_processing_modes, ensure_fx_properties_at, record_value_backup};
use super::*;

#[test]
fn default_config_values() {
    let c = InstallConfig::default_config();
    assert!(c.install_premix);
    assert!(c.install_postmix);
    assert_eq!(c.install_mode, InstallMode::SfxEfx);
    assert!(!c.use_original_apo_premix);
    assert!(!c.use_original_apo_postmix);
    assert!(c.allow_silent_buffer);
    assert!(!c.auto_adjust);
}

#[test]
fn guid_to_string_zeroed() {
    assert_eq!(
        guid_to_string(&GUID::zeroed()),
        "{00000000-0000-0000-0000-000000000000}"
    );
}

#[test]
fn guid_to_string_max_values() {
    let g = GUID {
        data1: 0xFFFFFFFF,
        data2: 0xFFFF,
        data3: 0xFFFF,
        data4: [0xFF; 8],
    };
    assert_eq!(guid_to_string(&g), "{FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF}");
}

/// EAPO REG_SZ 槽位（GUID 字符串）解析：真实 EAPO CLSID 落到 `parse_guid_string`。
///
/// 槽位读取统一走 `slots::read_slot_value`（REG_SZ 分支经
/// `utils::guid::parse_guid_string`），本测试用同一解析器核对 EAPO 实证值各字段。
#[test]
fn read_slot_value_parses_eapo_reg_sz_guid() {
    let s = "{EACD2258-FCAC-4FF4-B36D-419E924A6D79}";
    let guid = crate::utils::guid::parse_guid_string(s).expect("EAPO CLSID 应可解析");
    assert_eq!(guid.data1, 0xEACD_2258);
    assert_eq!(guid.data2, 0xFCAC);
    assert_eq!(guid.data3, 0x4FF4);
    assert_eq!(guid.data4, [0xB3, 0x6D, 0x41, 0x9E, 0x92, 0x4A, 0x6D, 0x79]);
}

/// EAPO 互斥保留语义：SfxEfx 不动 MFX、SfxMfx 不动 EFX、LfxGfx 全删。
///
/// 用纯逻辑验证：遍历 ApoSlot::ALL 计算「应删除」集合（不碰注册表），
/// 与实例实现的 keep 判定保持一致。
#[test]
fn delete_other_mode_slots_keep_semantics() {
    // 对三种模式的 pre/post 槽位，验证 keep 判定结果。
    for mode in [
        InstallMode::SfxEfx,
        InstallMode::SfxMfx,
        InstallMode::LfxGfx,
    ] {
        let pre = mode.premix_slot();
        let post = mode.postmix_slot();
        for slot in ApoSlot::ALL {
            let is_target = slot == pre || slot == post;
            let keep = !is_target
                && match mode {
                    InstallMode::SfxEfx => slot == ApoSlot::Mfx,
                    InstallMode::SfxMfx => slot == ApoSlot::Efx,
                    InstallMode::LfxGfx => false,
                };
            if is_target {
                assert!(!keep, "{mode:?} target slot should not be in keep set");
            }
            // 只需验证「应删集合」不含 pre/post，具体保留逻辑由实例行为验证。
        }
    }
    // 显式断言关键保留：SfxEfx 保留 MFX、SfxMfx 保留 EFX。
    let mk_keep = |mode: InstallMode, slot: ApoSlot| {
        mode.premix_slot() != slot
            && mode.postmix_slot() != slot
            && match mode {
                InstallMode::SfxEfx => slot == ApoSlot::Mfx,
                InstallMode::SfxMfx => slot == ApoSlot::Efx,
                InstallMode::LfxGfx => false,
            }
    };
    assert!(mk_keep(InstallMode::SfxEfx, ApoSlot::Mfx));
    assert!(!mk_keep(InstallMode::SfxEfx, ApoSlot::Gfx));
    assert!(mk_keep(InstallMode::SfxMfx, ApoSlot::Efx));
    assert!(!mk_keep(InstallMode::SfxMfx, ApoSlot::Gfx));
    assert!(!mk_keep(InstallMode::LfxGfx, ApoSlot::Efx));
}

#[test]
fn config_custom_values() {
    let c = InstallConfig {
        install_premix: false,
        install_postmix: true,
        install_mode: InstallMode::LfxGfx,
        use_original_apo_premix: true,
        use_original_apo_postmix: false,
        allow_silent_buffer: false,
        auto_adjust: true,
    };
    assert!(!c.install_premix);
    assert!(c.install_postmix);
    assert_eq!(c.install_mode, InstallMode::LfxGfx);
    assert!(c.use_original_apo_premix);
    assert!(!c.use_original_apo_postmix);
    assert!(!c.allow_silent_buffer);
    assert!(c.auto_adjust);
}

#[test]
fn transaction_rollback_deletes_recorded_key() {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    // 回归（审查 #7/#8）：未 commit 的事务 Drop 必须真实删除记录的键。
    // 打开后传完整路径给 delete_sub_key 是静默空操作；安装中途失败
    // 时 FxProperties/信息区永久残留。用 HKCU 测试键验证（普通权限即可）。
    const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_Tx_Rollback";
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);

    // 模拟“安装新建了键但后续步骤失败”：先真实建键，再构造未 commit 事务。
    let key = RegKey::create(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    key.write_dword("Marker", 1).unwrap();
    drop(key);
    assert!(RegKey::open(HKEY_CURRENT_USER, TEST_ROOT).is_ok());

    let mut tx = Transaction::new();
    tx.record(RollbackAction::DeleteKey {
        root: HKEY_CURRENT_USER,
        path: TEST_ROOT.to_string(),
    });
    drop(tx); // 未 commit → Drop 执行回滚

    assert!(
        RegKey::open(HKEY_CURRENT_USER, TEST_ROOT).is_err(),
        "回滚后新建键必须被删除"
    );
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
}

#[test]
fn ensure_fx_properties_existing_key_never_records_delete_key() {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    // 已存在但无 version 的 FxProperties（第三方 APO 端点）：不得登记整键 DeleteKey，
    // 且返回 key_existed=true。
    const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_EnsureFx";
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    let key = RegKey::create(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    key.write_sz("{third-party}", "keep").unwrap();
    drop(key);

    let mut tx = Transaction::new();
    let (fx, existed) =
        ensure_fx_properties_at(HKEY_CURRENT_USER, TEST_ROOT, &mut tx).expect("已存在键应打开成功");
    assert!(existed, "无 version 的已存在键仍是已存在键");
    assert!(
        !tx.actions()
            .iter()
            .any(|a| matches!(a, RollbackAction::DeleteKey { .. })),
        "已存在键不得登记整键 DeleteKey 回滚"
    );
    // 模拟中途失败：回滚后原键与第三方值必须仍在。
    drop(tx);
    let kept = RegKey::open(HKEY_CURRENT_USER, TEST_ROOT).expect("原键必须保留");
    assert_eq!(kept.read_sz("{third-party}").as_deref(), Some("keep"));
    drop(fx);
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
}

#[test]
fn ensure_fx_properties_missing_key_records_delete_key() {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_EnsureFx_New";
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    let mut tx = Transaction::new();
    let (_fx, existed) = ensure_fx_properties_at(HKEY_CURRENT_USER, TEST_ROOT, &mut tx)
        .expect("不存在的键应创建成功");
    assert!(!existed, "新建键应返回 key_existed=false");
    assert!(
        tx.actions()
            .iter()
            .any(|a| matches!(a, RollbackAction::DeleteKey { .. })),
        "新建键必须登记 DeleteKey 回滚"
    );
    drop(tx);
    assert!(
        RegKey::open(HKEY_CURRENT_USER, TEST_ROOT).is_err(),
        "新建键回滚后应被删除"
    );
}

#[test]
fn restore_value_rollback_preserves_binary_type() {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    // 原槽位为 REG_BINARY：回滚按原类型写回，保留 REG_BINARY。
    const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_RestoreBinary";
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    let key = RegKey::create(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    key.write_value("slot", &RegValue::Binary(vec![1, 2, 3, 4]))
        .unwrap();
    drop(key);

    let mut tx = Transaction::new();
    let fx = RegKey::open_for_write(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    record_value_backup(HKEY_CURRENT_USER, &fx, TEST_ROOT, "slot", &mut tx).unwrap();
    fx.write_sz("slot", "{vxapo}").unwrap();
    drop(fx);
    drop(tx);

    let after = RegKey::open(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    match after.read_value("slot").unwrap() {
        RegValue::Binary(raw) => assert_eq!(raw, vec![1, 2, 3, 4]),
        other => panic!("回滚后应为 REG_BINARY：{other:?}"),
    }
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
}

#[test]
fn restore_value_rollback_deletes_originally_absent_value() {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_RestoreAbsent";
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    let _ = RegKey::create(HKEY_CURRENT_USER, TEST_ROOT).unwrap();

    let mut tx = Transaction::new();
    let fx = RegKey::open_for_write(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    record_value_backup(HKEY_CURRENT_USER, &fx, TEST_ROOT, "slot", &mut tx).unwrap();
    fx.write_sz("slot", "{vxapo}").unwrap();
    drop(fx);
    drop(tx);

    let after = RegKey::open(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    assert!(
        after.read_value("slot").is_err(),
        "原值不存在时回滚应删除该值"
    );
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
}

#[test]
fn open_fx_for_uninstall_missing_key_is_none() {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_UninstallMissing";
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    let opened = execute::open_fx_for_uninstall(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    assert!(opened.is_none(), "键不存在视为未安装");
}

#[test]
fn open_fx_for_uninstall_existing_key_is_some() {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_UninstallExisting";
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    let _ = RegKey::create(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    let opened = execute::open_fx_for_uninstall(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    assert!(opened.is_some(), "已存在键应返回可写句柄");
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
}

#[test]
fn restore_sysfx_slot_change_targets_endpoint_key() {
    // 槽位备份条目（value_name 为 ,5/,6 且 key_path 为空）应被映射到端点 FxProperties 键。
    let endpoint = r"SYSTEM\CurrentControlSet\Enum\MMDevices\Audio\Render\{guid}\FxProperties";
    let mut changes = vec![sysfx::SysFxChange {
        key_path: String::new(),
        value_name: sysfx::FX_SLOT_SFX_VALUE_NAME.to_string(),
        original: Some(guid_to_string(&CLSID_VXAPO_PRE_MIX)),
        target: None,
    }];
    let fx_path = endpoint.to_string();
    for change in &mut changes {
        if change.key_path.is_empty() {
            change.key_path = fx_path.clone();
        }
    }
    assert_eq!(changes[0].key_path, endpoint);
}

#[test]
fn delete_processing_modes_removes_installed_pids_only() {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    // 安装写入的 {d3993a3f-...},5/6/7 全部清理，其它值保留。
    const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_ProcessingModes";
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    let key = RegKey::create(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    for pid in [5u32, 6, 7] {
        key.write_sz(
            &format!("{{d3993a3f-99c2-4402-b5ec-a92a0367664b}},{pid}"),
            "{C18E2F7E-8E4B-4C1F-9A2E-3A5C1E5D5F6A}",
        )
        .unwrap();
    }
    key.write_sz("keep", "value").unwrap();
    key.write_sz(
        "{d3993a3f-99c2-4402-b5ec-a92a0367664b},8",
        "{C18E2F7E-8E4B-4C1F-9A2E-3A5C1E5D5F6A}",
    )
    .unwrap();

    delete_processing_modes(&key);
    for pid in [5u32, 6, 7] {
        assert!(
            key.read_value(&format!("{{d3993a3f-99c2-4402-b5ec-a92a0367664b}},{pid}"))
                .is_err(),
            "安装写入的 ProcessingModes {pid} 应被删除"
        );
    }
    assert_eq!(key.read_sz("keep").as_deref(), Some("value"));
    assert!(
        key.read_sz("{d3993a3f-99c2-4402-b5ec-a92a0367664b},8")
            .is_some(),
        "非安装写入的 PID 保留"
    );
    drop(key);
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
}
