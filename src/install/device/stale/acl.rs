//! install/device/stale/acl.rs — 残留清理与配置目录 ACL 修复
//!
//! 一并清理无法匹配的旧记录（归档文件 + 删记录键），以及给交互用户
//! 授予 config/snapshot 的 Modify 权限。
//! 共享常量与公开类型见父模块 `install/device/stale.rs`。

use super::detect::*;
use super::*;

/// 清理一个无法匹配到活跃端点的旧 GUID 记录。
///
/// 归档成功后才删除原文件与记录键：复制失败时返回 Err，配置与快照原样保留。
pub fn cleanup_orphan(guid: &str) -> Result<()> {
    validate_guid(guid)?;
    archive_guid_files(guid)?;
    delete_child_apo_key(guid)?;
    Ok(())
}

/// 修复迁移后 config/snapshot 的 ACL：给交互用户授予 Modify。
pub fn fix_config_acl(guid: &str) -> Result<()> {
    validate_guid(guid)?;
    grant_interactive_modify(&Path::new(CONFIG_ROOT).join(guid))?;
    grant_interactive_modify(&Path::new(SNAPSHOT_DIR).join(format!("{guid}.json")))?;
    Ok(())
}

pub(super) fn delete_child_apo_key(guid: &str) -> Result<()> {
    let (root, sub) = split_key(CHILD_APO_PATH_ROOT)?;
    if sub.is_empty() {
        return Ok(());
    }
    let path = format!("{sub}\\{guid}");
    delete_tree(root, &path).map_err(|e| VxApoError::internal(format!("删除旧信息区失败：{e}")))
}

/// 给交互登录用户授予 Modify 权限（icacls SID `*S-1-5-4`）。
///
/// 目录使用 `(OI)(CI)M /T` 递归；文件直接 `M`。路径不存在时视为已满足。
/// `icacls` 的启动失败与非零退出码都转成 `Err`：调用方据此记入迁移告警，
/// App 侧另有 `stale fix-acl` 可再试一次。
pub(super) fn grant_interactive_modify(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut cmd = std::process::Command::new("icacls");
    cmd.arg(path);
    if path.is_dir() {
        cmd.args(["/grant", "*S-1-5-4:(OI)(CI)M", "/T", "/C", "/Q"]);
    } else {
        cmd.args(["/grant", "*S-1-5-4:M", "/C", "/Q"]);
    }
    let out = cmd
        .output()
        .map_err(|e| VxApoError::internal(format!("启动 icacls 失败：{e}")))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(VxApoError::internal(format!(
        "icacls 退出码 {:?}：{}",
        out.status.code(),
        stderr.trim()
    )))
}

/// 把旧 GUID 的 config 目录与 snapshot 复制到迁移备份区。
///
/// 复制失败返回 Err 且不删除任何原文件；全部复制成功后才删除原文件。
/// 目录项逐个复制，任一失败都中止并保留原目录。
pub(super) fn archive_guid_files(guid: &str) -> Result<()> {
    archive_guid_files_from(
        guid,
        Path::new(CONFIG_ROOT),
        Path::new(SNAPSHOT_DIR),
        Path::new(MIGRATION_BACKUP_DIR),
    )
}

/// 带路径参数的归档实现（测试用临时目录）。
pub(super) fn archive_guid_files_from(
    guid: &str,
    config_root: &Path,
    snapshot_dir: &Path,
    backup_root: &Path,
) -> Result<()> {
    let backup = backup_root.join(guid);
    fs::create_dir_all(&backup)
        .map_err(|e| VxApoError::internal(format!("创建归档目录失败：{e}")))?;
    let config_dir = config_root.join(guid);
    let snapshot = snapshot_dir.join(format!("{guid}.json"));

    if config_dir.exists() {
        let dst = backup.join("config_dir");
        fs::create_dir_all(&dst)
            .map_err(|e| VxApoError::internal(format!("创建归档配置目录失败：{e}")))?;
        let entries = fs::read_dir(&config_dir)
            .map_err(|e| VxApoError::internal(format!("读取配置目录失败：{e}")))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| VxApoError::internal(format!("读取配置目录项失败：{e}")))?;
            let path = entry.path();
            if path.is_file() {
                let target = dst.join(entry.file_name());
                fs::copy(&path, &target).map_err(|e| {
                    VxApoError::internal(format!("归档配置 {} 失败：{e}", path.display()))
                })?;
            }
        }
    }
    if snapshot.exists() {
        fs::copy(&snapshot, backup.join("snapshot.json"))
            .map_err(|e| VxApoError::internal(format!("归档快照失败：{e}")))?;
    }

    // 全部复制成功后才删除原文件。
    if config_dir.exists() {
        fs::remove_dir_all(&config_dir)
            .map_err(|e| VxApoError::internal(format!("删除旧配置目录失败：{e}")))?;
    }
    if snapshot.exists() {
        fs::remove_file(&snapshot)
            .map_err(|e| VxApoError::internal(format!("删除旧快照失败：{e}")))?;
    }
    Ok(())
}
