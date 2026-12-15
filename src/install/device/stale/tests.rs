use super::acl::*;
use super::detect::*;
use super::migrate::*;
use super::*;

/// 每进程唯一的临时目录：并行跑测试的其它进程不会互相删除同一路径。
fn temp_base(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{name}_{}", std::process::id()))
}

#[test]
fn extracts_device_instance_from_sysfx_path() {
    let path = r"SYSTEM\CurrentControlSet\Control\DeviceClasses\{65E8773E-8F56-11D0-A3B9-00A0C9223196}\##?#USB#VID_2D99&PID_A037&MI_00#6&20be7186&2&0000#{65e8773e-8f56-11d0-a3b9-00a0c9223196}\#GLOBAL\Device Parameters\MSFX\0";
    assert_eq!(
        extract_device_instance_id(path).as_deref(),
        Some(r"USB\VID_2D99&PID_A037&MI_00\6&20BE7186&2&0000")
    );
}

#[test]
fn mode_inference_covers_three_modes() {
    let n = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},";
    assert_eq!(
        mode_from_slots(&format!("{n}5"), &format!("{n}7")),
        Some(InstallMode::SfxEfx)
    );
    assert_eq!(
        mode_from_slots(&format!("{n}5"), &format!("{n}6")),
        Some(InstallMode::SfxMfx)
    );
    assert_eq!(
        mode_from_slots(&format!("{n}0"), &format!("{n}3")),
        Some(InstallMode::LfxGfx)
    );
}

#[test]
fn transient_sharing_errors_are_retryable() {
    // 5 ACCESS_DENIED / 32 SHARING_VIOLATION / 33 LOCK_VIOLATION。
    for code in [5, 32, 33] {
        let e = std::io::Error::from_raw_os_error(code);
        assert!(is_transient_sharing_error(&e), "code {code} 应可重试");
    }
    // 路径不存在等确定性错误不重试（避免无意义等待）。
    let missing = std::io::Error::from_raw_os_error(2);
    assert!(!is_transient_sharing_error(&missing));
    let not_found = std::io::Error::new(std::io::ErrorKind::NotFound, "x");
    assert!(!is_transient_sharing_error(&not_found));
}

#[test]
fn rename_with_retry_replaces_destination() {
    let dir = std::env::temp_dir().join("vxapo_stale_rename_test");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.tmp");
    let dst = dir.join("dst.toml");
    fs::write(&src, b"new-content").unwrap();
    fs::write(&dst, b"old-content").unwrap();
    rename_with_retry(&src, &dst).unwrap();
    assert_eq!(fs::read_to_string(&dst).unwrap(), "new-content");
    assert!(!src.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn transient_error_classification_uses_win32_codes_only() {
    // 只有 Windows 错误码 5/32/33 可重试；无错误码的 PermissionDenied 视为确定性失败。
    for code in [5, 32, 33] {
        let e = std::io::Error::from_raw_os_error(code);
        assert!(is_transient_sharing_error(&e), "错误码 {code} 应可重试");
    }
    let no_code = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
    assert!(!is_transient_sharing_error(&no_code));
    let other = std::io::Error::from_raw_os_error(87);
    assert!(!is_transient_sharing_error(&other));
}

#[test]
fn archive_guid_files_keeps_source_when_copy_fails() {
    // 归档目录不可创建（父路径是文件）→ 返回 Err，原配置与快照保留。
    let base = temp_base("vxapo_stale_archive_fail_test");
    let _ = fs::remove_dir_all(&base);
    let config_root = base.join("config");
    let snapshot_dir = base.join("snapshots");
    let guid = "{11111111-2222-3333-4444-555555555555}";
    fs::create_dir_all(config_root.join(guid)).unwrap();
    fs::create_dir_all(&snapshot_dir).unwrap();
    fs::write(config_root.join(guid).join("config.toml"), b"data").unwrap();
    fs::write(snapshot_dir.join(format!("{guid}.json")), b"snap").unwrap();
    // 备份根路径指向一个已存在的文件，无法创建归档子目录。
    let blocked_backup = base.join("blocked");
    fs::write(&blocked_backup, b"not a dir").unwrap();

    let result = archive_guid_files_from(guid, &config_root, &snapshot_dir, &blocked_backup);
    assert!(result.is_err(), "归档目录不可创建时应返回 Err");
    assert!(
        config_root.join(guid).join("config.toml").exists(),
        "复制失败时原配置必须保留"
    );
    assert!(
        snapshot_dir.join(format!("{guid}.json")).exists(),
        "复制失败时原快照必须保留"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn archive_guid_files_moves_files_after_success() {
    let base = temp_base("vxapo_stale_archive_ok_test");
    let _ = fs::remove_dir_all(&base);
    let config_root = base.join("config");
    let snapshot_dir = base.join("snapshots");
    let backup_root = base.join("backup");
    let guid = "{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}";
    fs::create_dir_all(config_root.join(guid)).unwrap();
    fs::create_dir_all(&snapshot_dir).unwrap();
    fs::write(config_root.join(guid).join("config.toml"), b"data").unwrap();
    fs::write(snapshot_dir.join(format!("{guid}.json")), b"snap").unwrap();

    archive_guid_files_from(guid, &config_root, &snapshot_dir, &backup_root).unwrap();
    assert!(!config_root.join(guid).exists(), "归档成功后原目录应删除");
    assert!(
        !snapshot_dir.join(format!("{guid}.json")).exists(),
        "归档成功后原快照应删除"
    );
    assert_eq!(
        fs::read_to_string(
            backup_root
                .join(guid)
                .join("config_dir")
                .join("config.toml")
        )
        .unwrap(),
        "data"
    );
    assert_eq!(
        fs::read_to_string(backup_root.join(guid).join("snapshot.json")).unwrap(),
        "snap"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn target_health_requires_vxapo_slot() {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    // version + 信息区齐全，但槽位被第三方接管 → 不健康。
    const TEST_ROOT: &str = r"SOFTWARE\VxAPO_Test_TargetHealth";
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
    let key = RegKey::create(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    key.write_sz("version", INSTALL_VERSION).unwrap();
    key.write_sz("{third-party}", "{6861CFDC-0461-49D5-A8DF-BE5ACD02692F}")
        .unwrap();
    drop(key);
    assert!(
        !target_health_at(HKEY_CURRENT_USER, TEST_ROOT, true).unwrap(),
        "槽位全为第三方时不应判健康"
    );

    let key = RegKey::open_for_write(HKEY_CURRENT_USER, TEST_ROOT).unwrap();
    let pre =
        crate::sys::com::prelude::guid_to_string(&crate::object::vx_reg_props::CLSID_VXAPO_PRE_MIX);
    key.write_sz(&ApoSlot::Sfx.value_name(), &pre).unwrap();
    drop(key);
    assert!(
        target_health_at(HKEY_CURRENT_USER, TEST_ROOT, true).unwrap(),
        "存在 VxAPO 槽位且版本/信息区齐全应判健康"
    );
    assert!(
        !target_health_at(HKEY_CURRENT_USER, TEST_ROOT, false).unwrap(),
        "信息区缺失不健康"
    );
    let _ = crate::sys::registry::delete_tree(HKEY_CURRENT_USER, TEST_ROOT);
}

#[test]
fn mode_from_slots_roundtrip_covers_install_modes() {
    for mode in [
        InstallMode::LfxGfx,
        InstallMode::SfxMfx,
        InstallMode::SfxEfx,
    ] {
        let pre = mode.premix_slot().value_name();
        let post = mode.postmix_slot().value_name();
        assert_eq!(mode_from_slots(&pre, &post), Some(mode), "{mode:?}");
    }
}

#[test]
fn rollback_copied_files_removes_only_created_files() {
    let base = temp_base("vxapo_stale_rollback_test");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let created = base.join("config.toml");
    let missing = base.join("snapshot.json");
    fs::write(&created, b"data").unwrap();

    // 已复制文件被删除；不存在的文件不报错。
    rollback_copied_files(&[created.clone(), missing.clone()]);
    assert!(!created.exists(), "已复制文件应被删除");
    assert!(!missing.exists());
    let _ = fs::remove_dir_all(&base);
}
