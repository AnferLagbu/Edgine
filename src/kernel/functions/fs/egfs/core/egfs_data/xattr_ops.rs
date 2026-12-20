//! 扩展属性读写与校验。

use super::{EgfsData, EgfsMetaProjection, KernelError, Vec};

impl EgfsData {
    pub(super) fn xattr_key(obj_id: u64, name: &str) -> alloc::string::String {
        alloc::format!("{obj_id}:{name}")
    }

    pub(super) fn validate_xattr_name(name: &str) -> Result<(), KernelError> {
        if name.is_empty() || name.as_bytes().contains(&0) {
            return Err(KernelError::InvalidArgument);
        }
        if name.len() > 255 {
            return Err(KernelError::NameTooLong);
        }
        Ok(())
    }

    /// 设置扩展属性 (真实值存入独立 xattr 表); 成功返回 0.
    pub fn setxattr(&self, path: &str, name: &str, value: &[u8], _pwm: u64) -> i32 {
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        if value.len() > 64 * 1024 {
            return KernelError::NoSpace.as_i32();
        }
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        let key = Self::xattr_key(obj_id, name);
        let xattr_projected = self
            .xattr_len_estimate()
            .saturating_add(key.len())
            .saturating_add(value.len())
            .saturating_add(6);
        let projection = EgfsMetaProjection {
            xattr_bytes: Some(xattr_projected),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }
        let datasets = self.datasets.lock();
        if !datasets[0].ensure_xattr_loaded(&self.spa) {
            return KernelError::Io.as_i32();
        }
        if datasets[0].xattr_zap.insert(&key, value) {
            self.mark_meta_xattr(datasets[0].xattr_zap.encoded_len());
            0
        } else {
            KernelError::NoSpace.as_i32()
        }
    }

    /// 获取扩展属性; 缓冲不足返回 `-ERANGE` (-34).
    pub fn getxattr(&self, path: &str, name: &str, buf: &mut [u8], _pwm: u64) -> i32 {
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        let key = Self::xattr_key(obj_id, name);
        let value = {
            let datasets = self.datasets.lock();
            if !datasets[0].ensure_xattr_loaded(&self.spa) {
                return KernelError::Io.as_i32();
            }
            datasets[0].xattr_zap.lookup(&key)
        };
        let Some(value) = value else {
            return KernelError::FileNotFound.as_i32();
        };
        if buf.len() < value.len() {
            return -34;
        }
        buf[..value.len()].copy_from_slice(&value);
        crate::functions::intcast::low_i32_from_usize(value.len())
    }

    /// 列出对象全部扩展属性名 (NUL 分隔); 缓冲不足返回 `-ERANGE` (-34).
    pub fn listxattr(&self, path: &str, buf: &mut [u8], _pwm: u64) -> i32 {
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        let prefix = alloc::format!("{obj_id}:");
        let (names, total) = {
            let datasets = self.datasets.lock();
            if !datasets[0].ensure_xattr_loaded(&self.spa) {
                return KernelError::Io.as_i32();
            }
            let mut names = Vec::new();
            let mut total = 0usize;
            for key in datasets[0].xattr_zap.keys() {
                if let Some(name) = key.strip_prefix(&prefix) {
                    total = total.saturating_add(name.len() + 1);
                    names.push(alloc::string::String::from(name));
                }
            }
            names.sort();
            (names, total)
        };
        if buf.len() < total {
            return -34;
        }
        let mut offset = 0usize;
        for name in names {
            let bytes = name.as_bytes();
            buf[offset..offset + bytes.len()].copy_from_slice(bytes);
            buf[offset + bytes.len()] = 0;
            offset += bytes.len() + 1;
        }
        crate::functions::intcast::low_i32_from_usize(offset)
    }

    /// 删除扩展属性; 不存在返回 `FileNotFound`.
    pub fn removexattr(&self, path: &str, name: &str, _pwm: u64) -> i32 {
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        let key = Self::xattr_key(obj_id, name);
        let projection = EgfsMetaProjection {
            xattr_bytes: Some(self.xattr_len_estimate()),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }
        let datasets = self.datasets.lock();
        if !datasets[0].ensure_xattr_loaded(&self.spa) {
            return KernelError::Io.as_i32();
        }
        if datasets[0].xattr_zap.remove(&key) {
            self.mark_meta_xattr(datasets[0].xattr_zap.encoded_len());
            0
        } else {
            KernelError::FileNotFound.as_i32()
        }
    }
}
