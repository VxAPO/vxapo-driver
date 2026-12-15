use super::heal::{HealAction, msfx_heal_action};
use super::plan::{
    changes_to_backups, decode_backups, encode_backups, is_ms_mode_clsid, is_ms_stream_clsid,
    is_vxapo_clsid, normalize_device_id, plan_fx_slot_restore, plan_msfx_restore,
};
use super::plan_takeover_for_key;
use super::types::{
    DEVICE_CLASSES_ROOT, FX_SLOT_MFX_VALUE_NAME, FX_SLOT_SFX_VALUE_NAME, KS_RENDER_CLASS,
    MS_CAPX_MODE_CLSID, MS_CAPX_STREAM_CLSID, PKEY_FX_MODE_EFFECT_CLSID,
    PKEY_FX_STREAM_EFFECT_CLSID, SysFxBackup, SysFxChange,
};
use crate::install::device::slots::InstallMode;
use crate::object::vx_reg_props::{CLSID_VXAPO_POST_MIX, CLSID_VXAPO_PRE_MIX};
use crate::sys::com::prelude::guid_to_string;
use crate::sys::registry::RegKey;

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
