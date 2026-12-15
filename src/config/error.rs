//! config/error.rs — 配置解析专用错误类型

/// 配置解析错误类型。
///
/// 变体名与 Display 文案为对外错误信息契约，调整需同步 CLI/App 文案。
#[derive(Debug, Clone, thiserror::Error)]
// 变体名沿用 IoError/TomlError/ModelError，与既有错误文案与调用方匹配。
#[allow(clippy::enum_variant_names)]
pub enum ConfigError {
    /// 文件 I/O 错误。
    #[error("I/O error reading {path}: {message}")]
    IoError { path: String, message: String },
    /// TOML 反序列化失败。
    #[error("TOML error in {file}: {message}")]
    TomlError { file: String, message: String },
    /// FileModel → ChainModel 转换/校验失败。
    #[error("Config model error in {file}: {message}")]
    ModelError { file: String, message: String },
}

impl From<ConfigError> for crate::utils::vx_error::VxApoError {
    fn from(err: ConfigError) -> Self {
        crate::utils::vx_error::VxApoError::config(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_io_error() {
        let err = ConfigError::IoError {
            path: "config.toml".into(),
            message: "not found".into(),
        };
        let msg = format!("{err}");
        assert!(msg.contains("config.toml"));
        assert!(msg.contains("not found"));
    }

    #[test]
    fn display_toml_error() {
        let err = ConfigError::TomlError {
            file: "config.toml".into(),
            message: "expected `=`".into(),
        };
        let msg = format!("{err}");
        assert!(msg.contains("config.toml"));
        assert!(msg.contains("expected `=`"));
    }

    #[test]
    fn error_trait_impl() {
        let err: Box<dyn std::error::Error> = Box::new(ConfigError::TomlError {
            file: "config.toml".into(),
            message: "bad".into(),
        });
        assert!(err.to_string().contains("TOML error"));
    }

    #[test]
    fn converts_to_vxapo_error_as_config() {
        let err = ConfigError::ModelError {
            file: "config.toml".into(),
            message: "bad value".into(),
        };
        let vx: crate::utils::vx_error::VxApoError = err.into();
        assert!(matches!(vx, crate::utils::vx_error::VxApoError::Config(_)));
        assert!(vx.to_string().contains("bad value"));
    }
}
