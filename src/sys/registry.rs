//! sys/registry 模块根：注册表读写、导出与键值类型。

mod error;
mod export;
mod key;
mod value;

pub(crate) use error::is_not_found_error;
pub use export::{delete_tree, is_windows_version_at_least, save_to_file, split_key};
pub use key::RegKey;
pub use value::RegValue;

#[cfg(test)]
mod tests;
