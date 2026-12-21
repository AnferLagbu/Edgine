//! 扩展属性读写与校验。
//!
//! 提供两套入口：路径入口先解析到对象号，再委托对象号入口；`Inode` 的
//! `f*xattr` 直接走对象号入口，因此 unlink/rename 之后仍能操作已打开对象的
//! 扩展属性，而不依赖路径快照。

use super::{EgfsData, EgfsMetaProjection, KernelError, Vec};

const XATTR_MISSING: i32 = -61; // -ENODATA
const XATTR_RANGE: i32 = -34; // -ERANGE

impl EgfsData {
    fn xattr_key(obj_id: u64, name: &str) -> alloc::string::String {
        alloc::format!("{obj_id}:{name}")
    }

    fn validate_xattr_name(name: &str) -> Result<(), KernelError> {
        if name.is_empty() || name.as_bytes().contains(&0) {
            return Err(KernelError::InvalidArgument);
        }
        if name.len() > 255 {
            return Err(KernelError::NameTooLong);
        }
        Ok(())
    }

    /// 查询 fd 对应的对象号（fd 失效时返回 `None`）.
    #[must_use]
    pub fn fd_obj_id(&self, fd: u32) -> Option<u64> {
        let idx = fd as usize;
        let fds = self.fds.lock();
        (idx < super::EGFS_MAX_FDS && fds[idx].used).then_some(fds[idx].obj_id)
    }

    /// 按对象号设置扩展属性，支持 `XATTR_CREATE`/`XATTR_REPLACE` 标志.
    ///
    /// `flags` 仅接受 0/1/2；属性已存在时 `XATTR_CREATE` 返回 `-EEXIST`，
    /// 属性不存在时 `XATTR_REPLACE` 返回 `-ENODATA`.
    pub fn setxattr_obj_flags(
        &self,
        obj_id: u64,
        name: &str,
        value: &[u8],
        flags: u32,
        _pwm: u64,
    ) -> i32 {
        if flags & !3 != 0 || flags == 3 {
            return KernelError::InvalidArgument.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        if value.len() > 64 * 1024 {
            return KernelError::NoSpace.as_i32();
        }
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
        let exists = datasets[0].xattr_zap.lookup(&key).is_some();
        if flags & 1 != 0 && exists {
            return KernelError::AlreadyExists.as_i32();
        }
        if flags & 2 != 0 && !exists {
            return KernelError::NoData.as_i32();
        }
        if datasets[0].xattr_zap.insert(&key, value) {
            self.mark_meta_xattr(datasets[0].xattr_zap.encoded_len());
            0
        } else {
            KernelError::NoSpace.as_i32()
        }
    }

    /// 按对象号读取扩展属性；`buf` 为空表示查询长度，缓冲不足返回 `-ERANGE`.
    pub fn getxattr_obj(&self, obj_id: u64, name: &str, buf: &mut [u8], _pwm: u64) -> i32 {
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        let key = Self::xattr_key(obj_id, name);
        let value = {
            let datasets = self.datasets.lock();
            if !datasets[0].ensure_xattr_loaded(&self.spa) {
                return KernelError::Io.as_i32();
            }
            datasets[0].xattr_zap.lookup(&key)
        };
        let Some(value) = value else {
            return XATTR_MISSING;
        };
        let len = value.len();
        if buf.is_empty() {
            return crate::functions::intcast::low_i32_from_usize(len);
        }
        if buf.len() < len {
            return XATTR_RANGE;
        }
        buf[..len].copy_from_slice(&value);
        crate::functions::intcast::low_i32_from_usize(len)
    }

    /// 按对象号列出扩展属性名 (NUL 分隔)；`buf` 为空表示查询长度.
    pub fn listxattr_obj(&self, obj_id: u64, buf: &mut [u8], _pwm: u64) -> i32 {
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
        if buf.is_empty() {
            return crate::functions::intcast::low_i32_from_usize(total);
        }
        if buf.len() < total {
            return XATTR_RANGE;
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

    /// 按对象号删除扩展属性；不存在返回 `-ENODATA`.
    pub fn removexattr_obj(&self, obj_id: u64, name: &str, _pwm: u64) -> i32 {
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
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
            XATTR_MISSING
        }
    }

    /// 按路径设置扩展属性 (`flags == 0`); 成功返回 0.
    pub fn setxattr(&self, path: &str, name: &str, value: &[u8], pwm: u64) -> i32 {
        self.setxattr_with_flags(path, name, value, 0, pwm)
    }

    /// 按路径设置扩展属性并传递 `XATTR_CREATE`/`XATTR_REPLACE` 标志.
    pub fn setxattr_with_flags(
        &self,
        path: &str,
        name: &str,
        value: &[u8],
        flags: u32,
        pwm: u64,
    ) -> i32 {
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        self.setxattr_obj_flags(obj_id, name, value, flags, pwm)
    }

    /// 按路径获取扩展属性；`buf` 为空查询长度，缓冲不足返回 `-ERANGE`.
    pub fn getxattr(&self, path: &str, name: &str, buf: &mut [u8], pwm: u64) -> i32 {
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        self.getxattr_obj(obj_id, name, buf, pwm)
    }

    /// 按路径列出对象全部扩展属性名 (NUL 分隔)；缓冲不足返回 `-ERANGE`.
    pub fn listxattr(&self, path: &str, buf: &mut [u8], pwm: u64) -> i32 {
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        self.listxattr_obj(obj_id, buf, pwm)
    }

    /// 按路径删除扩展属性；属性不存在返回 `-ENODATA`.
    pub fn removexattr(&self, path: &str, name: &str, pwm: u64) -> i32 {
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        self.removexattr_obj(obj_id, name, pwm)
    }
}
