#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 元数据流按需加载: 挂载仅解码固定头部, 对象、目录与 xattr 流首次访问时加载.
//!
//! 对象表基流保持按对象编号升序的定长记录, 单对象查询用二分查找直接读区间,
//! 不把整张对象表读入内存; 目录与 xattr 表按组件整体懒加载, 同步提交后清空缓存.

use crate::functions::fs::egfs::block_tree;
use crate::functions::fs::egfs::bp::EgfsBlockPointer;
use crate::functions::fs::egfs::dmu::{EgfsDmuObject, EgfsObjSet, EgfsObjType};
use crate::functions::fs::egfs::spa::EgfsSpa;
use crate::functions::fs::egfs::zap::EgfsZap;
use alloc::vec::Vec;

/// 单条对象记录字节数.
pub const HV_META_OBJ_RECORD_BYTES: usize = 202;
/// 单次加载允许的最大对象记录数.
pub const HV_META_MAX_OBJECTS: usize = 65536;
/// 单次加载允许的最大目录/xattr 条目数.
pub const HV_META_MAX_ENTRIES: usize = 65536;

/// 单条元数据流的根指针、字节长度与条目数描述.
#[derive(Debug, Clone, Copy)]
pub struct EgfsLazyStream {
    /// 流根块指针.
    pub bp: EgfsBlockPointer,
    /// 流的字节长度.
    pub len: u32,
    /// 流的记录/条目数.
    pub count: u32,
}

impl EgfsLazyStream {
    /// 构造单条元数据流描述.
    #[must_use]
    pub const fn new(bp: EgfsBlockPointer, len: u32, count: u32) -> Self {
        Self { bp, len, count }
    }
}

/// 数据集元数据流的懒加载描述与加载状态.
#[derive(Debug, Clone)]
pub struct EgfsLazyMeta {
    obj_bp: EgfsBlockPointer,
    obj_len: u32,
    obj_count: u32,
    dir_bp: EgfsBlockPointer,
    dir_len: u32,
    entry_count: u32,
    xattr_bp: EgfsBlockPointer,
    xattr_len: u32,
    xattr_count: u32,
    objects_loaded: bool,
    dir_loaded: bool,
    xattr_loaded: bool,
}

impl EgfsLazyMeta {
    /// 由元数据 v2 头部字段构造懒加载描述.
    #[must_use]
    pub fn new(obj: EgfsLazyStream, dir: EgfsLazyStream, xattr: EgfsLazyStream) -> Self {
        Self {
            obj_bp: obj.bp,
            obj_len: obj.len,
            obj_count: obj.count,
            dir_bp: dir.bp,
            dir_len: dir.len,
            entry_count: dir.count,
            xattr_bp: xattr.bp,
            xattr_len: xattr.len,
            xattr_count: xattr.count,
            objects_loaded: false,
            dir_loaded: false,
            xattr_loaded: false,
        }
    }

    /// 对象表基流是否已完整物化.
    #[must_use]
    pub fn objects_loaded(&self) -> bool {
        self.objects_loaded
    }

    /// 元数据头部记录的目录流字节长度 (未加载目录表时的估算基准).
    #[must_use]
    pub fn dir_len_hint(&self) -> usize {
        usize::try_from(self.dir_len).unwrap_or(usize::MAX)
    }

    /// 元数据头部记录的 xattr 流字节长度 (未加载 xattr 表时的估算基准).
    #[must_use]
    pub fn xattr_len_hint(&self) -> usize {
        usize::try_from(self.xattr_len).unwrap_or(usize::MAX)
    }

    /// 目录表是否已加载.
    #[must_use]
    pub fn dir_loaded(&self) -> bool {
        self.dir_loaded
    }

    /// xattr 表是否已加载.
    #[must_use]
    pub fn xattr_loaded(&self) -> bool {
        self.xattr_loaded
    }

    /// 确保目录 ZAP 已加载到 `dir_zap`; 校验失败返回 `false`.
    pub fn ensure_dir(&mut self, spa: &EgfsSpa, dir_zap: &EgfsZap) -> bool {
        if self.dir_loaded {
            return true;
        }
        let Ok(entry_count) = usize::try_from(self.entry_count) else {
            return false;
        };
        if entry_count > HV_META_MAX_ENTRIES {
            return false;
        }
        let Ok(len) = usize::try_from(self.dir_len) else {
            return false;
        };
        let Some(buf) = block_tree::read_stream(spa, &self.dir_bp, len) else {
            return false;
        };
        let Some(zap) = EgfsZap::decode(&buf) else {
            return false;
        };
        if zap.len() != entry_count {
            return false;
        }
        dir_zap.clear();
        for (name, value) in zap.entries() {
            if !dir_zap.insert(&name, &value) {
                return false;
            }
        }
        self.dir_loaded = true;
        true
    }

    /// 确保 xattr ZAP 已加载到 `xattr_zap`; 校验失败返回 `false`.
    pub fn ensure_xattr(&mut self, spa: &EgfsSpa, xattr_zap: &EgfsZap) -> bool {
        if self.xattr_loaded {
            return true;
        }
        let Ok(xattr_count) = usize::try_from(self.xattr_count) else {
            return false;
        };
        if xattr_count > HV_META_MAX_ENTRIES {
            return false;
        }
        let Ok(len) = usize::try_from(self.xattr_len) else {
            return false;
        };
        let Some(buf) = block_tree::read_stream(spa, &self.xattr_bp, len) else {
            return false;
        };
        let Some(zap) = EgfsZap::decode(&buf) else {
            return false;
        };
        if zap.len() != xattr_count {
            return false;
        }
        xattr_zap.clear();
        for (name, value) in zap.entries() {
            if !xattr_zap.insert(&name, &value) {
                return false;
            }
        }
        self.xattr_loaded = true;
        true
    }

    fn record_at(&self, spa: &EgfsSpa, index: usize) -> Option<EgfsDmuObject> {
        let count = usize::try_from(self.obj_count).ok()?;
        let len = usize::try_from(self.obj_len).ok()?;
        if count > HV_META_MAX_OBJECTS || len != count.checked_mul(HV_META_OBJ_RECORD_BYTES)? {
            return None;
        }
        let offset = index.checked_mul(HV_META_OBJ_RECORD_BYTES)?;
        let mut rec = [0u8; HV_META_OBJ_RECORD_BYTES];
        if !block_tree::read_stream_range(spa, &self.obj_bp, len, offset, &mut rec) {
            return None;
        }
        let (obj, next) = parse_object_record(&rec, 0)?;
        (next == HV_META_OBJ_RECORD_BYTES).then_some(obj)
    }

    /// 按对象编号在基流中二分查找对象副本; 不存在或流损坏返回 `None`.
    pub fn load_object(&self, spa: &EgfsSpa, obj_id: u64) -> Option<EgfsDmuObject> {
        if self.objects_loaded {
            return None;
        }
        let mut lo = 0usize;
        let mut hi = usize::try_from(self.obj_count).ok()?;
        if hi > HV_META_MAX_OBJECTS {
            return None;
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let obj = self.record_at(spa, mid)?;
            match obj.obj_id.cmp(&obj_id) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => {
                    return (obj.used && obj.obj_id == obj_id).then_some(obj);
                }
            }
        }
        None
    }

    /// 完整物化对象表基流并与叠加层合并; 失败返回 `false`.
    ///
    /// 叠加层中已有对象优先 (包含新建与修改), 墓碑对象从结果中剔除.
    pub fn ensure_all_objects(&mut self, spa: &EgfsSpa, objset: &EgfsObjSet) -> bool {
        if self.objects_loaded {
            return true;
        }
        let Ok(count) = usize::try_from(self.obj_count) else {
            return false;
        };
        let Ok(len) = usize::try_from(self.obj_len) else {
            return false;
        };
        if count > HV_META_MAX_OBJECTS || len != count.saturating_mul(HV_META_OBJ_RECORD_BYTES) {
            return false;
        }
        let decoded = if len == 0 {
            Vec::new()
        } else {
            let Some(buf) = block_tree::read_stream(spa, &self.obj_bp, len) else {
                return false;
            };
            let Some(objects) = decode_object_table(&buf, count) else {
                return false;
            };
            objects
        };
        let deleted = objset.deleted_snapshot();
        {
            let mut objs = objset.objects.lock();
            for obj in decoded {
                if deleted.contains(&obj.obj_id) || objs.contains_key(&obj.obj_id) {
                    continue;
                }
                if obj.used && obj.obj_id != 0 {
                    objs.insert(obj.obj_id, obj);
                }
            }
        }
        objset.clear_tombstones();
        self.objects_loaded = true;
        true
    }
}

/// 将对象清单编码为连续定长记录流.
#[must_use]
pub fn encode_object_table(objects: &[EgfsDmuObject]) -> Option<Vec<u8>> {
    let total = objects.len().checked_mul(HV_META_OBJ_RECORD_BYTES)?;
    let mut buf = Vec::with_capacity(total);
    for obj in objects {
        write_object_record(&mut buf, obj);
    }
    Some(buf)
}

fn put_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_object_record(buf: &mut Vec<u8>, obj: &EgfsDmuObject) {
    put_u64(buf, obj.obj_id);
    buf.push(obj.obj_type as u8);
    put_u32(buf, obj.block_size);
    put_u64(buf, obj.nblocks);
    put_u64(buf, obj.size);
    buf.extend_from_slice(obj.bp.as_bytes());
    put_u64(buf, obj.atime);
    put_u64(buf, obj.mtime);
    put_u64(buf, obj.ctime);
    put_u64(buf, obj.owner_subject);
    put_u64(buf, obj.group_subject);
    buf.push(obj.label_level);
    put_u16(buf, obj.access_bits);
    put_u32(buf, obj.link_count);
    put_u32(buf, obj.flags);
    put_u64(buf, obj.birth_txg);
    buf.push(u8::from(obj.used));
    buf.push(0);
}

/// 解码完整对象记录流; 记录数或字段非法返回 `None`.
#[must_use]
pub fn decode_object_table(buf: &[u8], obj_count: usize) -> Option<Vec<EgfsDmuObject>> {
    if obj_count > HV_META_MAX_OBJECTS
        || buf.len() != obj_count.checked_mul(HV_META_OBJ_RECORD_BYTES)?
    {
        return None;
    }
    let mut objects = Vec::with_capacity(obj_count);
    let mut off = 0usize;
    for _ in 0..obj_count {
        let (obj, next_off) = parse_object_record(buf, off)?;
        objects.push(obj);
        off = next_off;
    }
    (off == buf.len()).then_some(objects)
}

/// 解析单条对象记录, 返回 `(对象, 下一个偏移)`.
#[must_use]
pub fn parse_object_record(buf: &[u8], mut off: usize) -> Option<(EgfsDmuObject, usize)> {
    if off + HV_META_OBJ_RECORD_BYTES > buf.len() {
        return None;
    }
    let obj_id = read_u64(buf, off)?;
    off += 8;
    let obj_type = EgfsObjType::from_u8(buf[off]);
    off += 1;
    let block_size = read_u32(buf, off)?;
    off += 4;
    let nblocks = read_u64(buf, off)?;
    off += 8;
    let size = read_u64(buf, off)?;
    off += 8;
    let bp_val = EgfsBlockPointer::from_bytes(&buf[off..off + EgfsBlockPointer::BYTES])?;
    off += EgfsBlockPointer::BYTES;
    let atime = read_u64(buf, off)?;
    off += 8;
    let mtime = read_u64(buf, off)?;
    off += 8;
    let ctime = read_u64(buf, off)?;
    off += 8;
    let owner_subject = read_u64(buf, off)?;
    off += 8;
    let group_subject = read_u64(buf, off)?;
    off += 8;
    let label_level = buf[off];
    off += 1;
    let access_bits = read_u16(buf, off)?;
    off += 2;
    let link_count = read_u32(buf, off)?;
    off += 4;
    let flags = read_u32(buf, off)?;
    off += 4;
    let birth_txg = read_u64(buf, off)?;
    off += 8;
    let used = buf[off] != 0;
    off += 1;
    off += 1;
    Some((
        EgfsDmuObject {
            obj_id,
            obj_type,
            block_size,
            nblocks,
            size,
            bp: bp_val,
            atime,
            mtime,
            ctime,
            owner_subject,
            group_subject,
            label_level,
            access_bits,
            link_count,
            flags,
            birth_txg,
            data_hash: [0; 4],
            fill: 0,
            dirty: false,
            used,
        },
        off,
    ))
}

fn read_u16(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(off..off + 2)?.try_into().ok()?))
}

fn read_u32(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

fn read_u64(buf: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(buf.get(off..off + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_table_roundtrip() {
        let mut a = EgfsDmuObject::new_file(3, 7);
        a.size = 1234;
        a.dirty = true;
        let b = EgfsDmuObject::new_dir(4, 9);
        let buf = encode_object_table(&[a, b]).expect("encode must succeed");
        assert_eq!(buf.len(), 2 * HV_META_OBJ_RECORD_BYTES);
        let out = decode_object_table(&buf, 2).expect("decode must succeed");
        assert_eq!(out[0].obj_id, 3);
        assert_eq!(out[0].size, 1234);
        assert_eq!(out[1].obj_type, EgfsObjType::Dir);
    }
}
