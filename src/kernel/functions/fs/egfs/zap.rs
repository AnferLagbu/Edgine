#![deny(unsafe_code)]
//! EGFS ZAP 键值存储 — 可增长的变长键值哈希索引
//!
//! 提供 `ZFS` ZAP 的语义子集: 分桶哈希 + 冲突链, 支持变长名字/值、自动扩容、
//! 插入 / 覆盖 / 查询 / 删除, 以及可落盘的紧凑编码 (`EZAP`).
#![deny(missing_docs)]
use crate::functions::sync::irq_lock::IrqSpinLock as Mutex;
use alloc::string::String;
use alloc::vec::Vec;

/// 条目名的最大字节数 (变长存储的上限保护).
pub const HV_ZAP_MAX_NAME: usize = 4096;
/// 条目值的最大字节数 (变长存储的上限保护).
pub const HV_ZAP_MAX_VALUE: usize = 64 * 1024;
/// 默认哈希桶数量 (扩容前).
const HV_ZAP_DEFAULT_BUCKETS: usize = 64;
/// 落盘编码 magic.
const HV_ZAP_ENCODE_MAGIC: &[u8; 4] = b"EZAP";
/// 落盘编码版本.
const HV_ZAP_ENCODE_VERSION: u32 = 1;

/// 单个 ZAP 条目: 变长名字/值与预计算哈希.
#[derive(Debug, Clone)]
pub struct EgfsZapEntry {
    /// 条目名.
    pub name: String,
    /// 条目值.
    pub value: Vec<u8>,
    /// 条目名的 FNV-1a 哈希.
    pub hash: u64,
}

impl EgfsZapEntry {
    /// 由名字与字节值构造条目.
    #[must_use]
    pub fn new(name: &str, value: &[u8]) -> Self {
        Self {
            name: String::from(name),
            value: value.to_vec(),
            hash: Self::hash_name(name),
        }
    }

    /// 以 `&str` 形式返回条目名.
    #[must_use]
    pub fn get_name(&self) -> &str {
        &self.name
    }

    /// 返回值的字节切片.
    #[must_use]
    pub fn get_value(&self) -> &[u8] {
        &self.value
    }

    /// 将值按小端解释为 `u64` (不足 8 字节返回 0).
    #[must_use]
    pub fn get_value_u64(&self) -> u64 {
        if self.value.len() >= 8 {
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&self.value[..8]);
            u64::from_le_bytes(arr)
        } else {
            0
        }
    }

    /// 计算名字的 FNV-1a 64 位哈希.
    #[must_use]
    pub fn hash_name(name: &str) -> u64 {
        let mut h: u64 = 14_695_981_039_346_656_037;
        for &b in name.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(1_099_511_628_211);
        }
        h
    }
}

/// 哈希表内部状态 (受锁保护).
struct ZapTable {
    buckets: Vec<Vec<EgfsZapEntry>>,
    count: usize,
}

impl ZapTable {
    fn new(bucket_count: usize) -> Self {
        Self {
            buckets: alloc::vec![Vec::new(); bucket_count.max(16).next_power_of_two()],
            count: 0,
        }
    }

    fn bucket_index(&self, hash: u64) -> usize {
        let len = self.buckets.len();
        usize::try_from(hash % (len as u64)).unwrap_or(0)
    }

    fn find(&self, hash: u64, name: &str) -> Option<&EgfsZapEntry> {
        let idx = self.bucket_index(hash);
        self.buckets
            .get(idx)?
            .iter()
            .find(|e| e.hash == hash && e.name == name)
    }

    fn find_mut(&mut self, hash: u64, name: &str) -> Option<&mut EgfsZapEntry> {
        let idx = self.bucket_index(hash);
        self.buckets
            .get_mut(idx)?
            .iter_mut()
            .find(|e| e.hash == hash && e.name == name)
    }

    fn insert_entry(&mut self, entry: EgfsZapEntry) {
        let idx = self.bucket_index(entry.hash);
        self.buckets[idx].push(entry);
        self.count += 1;
    }

    /// 负载因子达到 3/4 时把桶数翻倍并重新散列; 空间不足返回 false.
    fn grow_if_needed(&mut self) -> bool {
        let Some(next_len) = self.buckets.len().checked_mul(2) else {
            return false;
        };
        if (self.count + 1) * 4 <= self.buckets.len() * 3 {
            return true;
        }
        let old = core::mem::take(&mut self.buckets);
        self.buckets = alloc::vec![Vec::new(); next_len];
        self.count = 0;
        for bucket in old {
            for entry in bucket {
                self.insert_entry(entry);
            }
        }
        true
    }

    fn remove(&mut self, hash: u64, name: &str) -> bool {
        let idx = self.bucket_index(hash);
        let Some(bucket) = self.buckets.get_mut(idx) else {
            return false;
        };
        let Some(pos) = bucket.iter().position(|e| e.hash == hash && e.name == name) else {
            return false;
        };
        bucket.remove(pos);
        self.count -= 1;
        true
    }
}

/// ZAP 键值表: 受锁保护的分桶哈希索引, 条目数超过默认容量后自动扩容.
pub struct EgfsZap {
    table: Mutex<ZapTable>,
}

// SAFETY (Framekernel P2.2.2): EgfsZap 仅含互斥锁保护的 Vec/String, 自动 Send + Sync.

impl EgfsZap {
    /// 创建默认桶数的空表.
    #[must_use]
    pub fn new() -> Self {
        Self {
            table: Mutex::new(ZapTable::new(HV_ZAP_DEFAULT_BUCKETS)),
        }
    }

    /// 按预期条目数创建空表 (容量仅是初始桶数提示, 超出后自动扩容).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let hint = capacity
            .min(1 << 20)
            .saturating_mul(2)
            .max(HV_ZAP_DEFAULT_BUCKETS);
        Self {
            table: Mutex::new(ZapTable::new(hint)),
        }
    }

    /// 插入条目 (同名则覆盖); 名字/值超过上限或扩容失败返回 false.
    pub fn insert(&self, name: &str, value: &[u8]) -> bool {
        if name.len() > HV_ZAP_MAX_NAME || value.len() > HV_ZAP_MAX_VALUE {
            return false;
        }
        let hash = EgfsZapEntry::hash_name(name);
        let mut table = self.table.lock();
        if let Some(existing) = table.find_mut(hash, name) {
            existing.value.clear();
            existing.value.extend_from_slice(value);
            return true;
        }
        if !table.grow_if_needed() {
            return false;
        }
        table.insert_entry(EgfsZapEntry {
            name: String::from(name),
            value: value.to_vec(),
            hash,
        });
        true
    }

    /// 以小端 `u64` 值插入条目.
    pub fn insert_u64(&self, name: &str, value: u64) -> bool {
        self.insert(name, &value.to_le_bytes())
    }

    /// 按名查询条目值 (不存在返回 `None`).
    #[must_use]
    pub fn lookup(&self, name: &str) -> Option<Vec<u8>> {
        let hash = EgfsZapEntry::hash_name(name);
        let table = self.table.lock();
        table.find(hash, name).map(|e| e.value.clone())
    }

    /// 按名查询 `u64` 值 (不存在返回 `None`).
    #[must_use]
    pub fn lookup_u64(&self, name: &str) -> Option<u64> {
        let hash = EgfsZapEntry::hash_name(name);
        let table = self.table.lock();
        table.find(hash, name).map(EgfsZapEntry::get_value_u64)
    }

    /// 删除指定名字的条目 (不存在返回 false).
    pub fn remove(&self, name: &str) -> bool {
        let hash = EgfsZapEntry::hash_name(name);
        self.table.lock().remove(hash, name)
    }

    /// 判断指定名字的条目是否存在.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        let hash = EgfsZapEntry::hash_name(name);
        self.table.lock().find(hash, name).is_some()
    }

    /// 返回当前条目数.
    #[must_use]
    pub fn len(&self) -> usize {
        self.table.lock().count
    }

    /// 表是否为空 (无条目).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 返回全部条目名.
    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        let table = self.table.lock();
        let mut out = Vec::with_capacity(table.count);
        for bucket in &table.buckets {
            for entry in bucket {
                out.push(entry.name.clone());
            }
        }
        out
    }

    /// 返回全部 (名字, 值) 对.
    #[must_use]
    pub fn entries(&self) -> Vec<(String, Vec<u8>)> {
        let table = self.table.lock();
        let mut out = Vec::with_capacity(table.count);
        for bucket in &table.buckets {
            for entry in bucket {
                out.push((entry.name.clone(), entry.value.clone()));
            }
        }
        out
    }

    /// 清空全部条目但保留当前桶数组.
    pub fn clear(&self) {
        let mut table = self.table.lock();
        for bucket in &mut table.buckets {
            bucket.clear();
        }
        table.count = 0;
    }

    /// 估算当前表编码后的字节长度 (不分配内存, 与 [`EgfsZap::encode`] 口径一致).
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        let table = self.table.lock();
        let mut total = 12usize;
        for bucket in &table.buckets {
            for entry in bucket {
                total = total
                    .saturating_add(2)
                    .saturating_add(entry.name.len())
                    .saturating_add(4)
                    .saturating_add(entry.value.len());
            }
        }
        total
    }

    /// 编码为可落盘字节流 (`EZAP` 头 + 变长条目序列).
    #[must_use]
    pub fn encode(&self) -> Option<Vec<u8>> {
        let table = self.table.lock();
        let mut total = 12usize;
        for bucket in &table.buckets {
            for entry in bucket {
                let name_len = u16::try_from(entry.name.len()).ok()?;
                let value_len = u32::try_from(entry.value.len()).ok()?;
                total = total
                    .checked_add(2)?
                    .checked_add(usize::from(name_len))?
                    .checked_add(4)?
                    .checked_add(usize::try_from(value_len).ok()?)?;
            }
        }
        let mut buf = Vec::with_capacity(total);
        buf.extend_from_slice(HV_ZAP_ENCODE_MAGIC);
        buf.extend_from_slice(&HV_ZAP_ENCODE_VERSION.to_le_bytes());
        let count = u32::try_from(table.count).ok()?;
        buf.extend_from_slice(&count.to_le_bytes());
        for bucket in &table.buckets {
            for entry in bucket {
                let name_len = u16::try_from(entry.name.len()).ok()?;
                let value_len = u32::try_from(entry.value.len()).ok()?;
                buf.extend_from_slice(&name_len.to_le_bytes());
                buf.extend_from_slice(entry.name.as_bytes());
                buf.extend_from_slice(&value_len.to_le_bytes());
                buf.extend_from_slice(&entry.value);
            }
        }
        Some(buf)
    }

    /// 从 `EZAP` 字节流重建哈希索引; 格式非法返回 `None`.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 12 || &bytes[..4] != HV_ZAP_ENCODE_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        if version != HV_ZAP_ENCODE_VERSION {
            return None;
        }
        let count = usize::try_from(u32::from_le_bytes(bytes[8..12].try_into().ok()?)).ok()?;
        let zap = Self::with_capacity(count);
        let mut off = 12usize;
        for _ in 0..count {
            if off + 2 > bytes.len() {
                return None;
            }
            let name_len = usize::from(u16::from_le_bytes(bytes[off..off + 2].try_into().ok()?));
            off += 2;
            if name_len > HV_ZAP_MAX_NAME || off + name_len + 4 > bytes.len() {
                return None;
            }
            let name = core::str::from_utf8(&bytes[off..off + name_len]).ok()?;
            off += name_len;
            let value_len =
                usize::try_from(u32::from_le_bytes(bytes[off..off + 4].try_into().ok()?)).ok()?;
            off += 4;
            if value_len > HV_ZAP_MAX_VALUE || off + value_len > bytes.len() {
                return None;
            }
            let value = &bytes[off..off + value_len];
            off += value_len;
            if !zap.insert(name, value) {
                return None;
            }
        }
        (off == bytes.len()).then_some(zap)
    }
}

impl Default for EgfsZap {
    /// 委托 [`EgfsZap::new`] 创建默认空表.
    fn default() -> Self {
        Self::new()
    }
}

// DECISION-080: ZAP 纯逻辑断言 (插入/查询/删除/扩容/编码) 以本文件源侧 #[cfg(test)] 为唯一归属.
#[cfg(test)]
mod tests {
    use super::*;

    /// 插入后应能按名查回同一值.
    #[test]
    fn test_zap_insert_lookup() {
        let zap = EgfsZap::new();
        zap.insert_u64("key1", 42);
        let Some(val) = zap.lookup_u64("key1") else {
            panic!("key1 not found");
        };
        assert_eq!(val, 42, "value mismatch");
    }

    /// 重复插入同名键应覆盖旧值.
    #[test]
    fn test_zap_overwrite() {
        let zap = EgfsZap::new();
        zap.insert_u64("key1", 10);
        zap.insert_u64("key1", 99);
        let Some(val) = zap.lookup_u64("key1") else {
            panic!("key1 not found after overwrite");
        };
        assert_eq!(val, 99, "overwrite should set 99");
    }

    /// 查询不存在的键应返回 None.
    #[test]
    fn test_zap_nonexistent() {
        let zap = EgfsZap::new();
        assert!(
            zap.lookup_u64("no_such_key").is_none(),
            "nonexistent should be None"
        );
    }

    /// remove 后键应不可查, 删除前应可查.
    #[test]
    fn test_zap_remove() {
        let zap = EgfsZap::new();
        zap.insert_u64("rm_me", 7);
        assert!(
            zap.lookup_u64("rm_me").is_some(),
            "should exist before remove"
        );
        zap.remove("rm_me");
        assert!(
            zap.lookup_u64("rm_me").is_none(),
            "should not exist after remove"
        );
    }

    /// 超过固定 256 项与 64B 名字限制后仍可插入并查回.
    #[test]
    fn test_zap_grows_and_supports_long_names() {
        let zap = EgfsZap::with_capacity(2);
        for i in 0..600u64 {
            let key = alloc::format!("{}_{i}", "x".repeat(96));
            assert!(zap.insert_u64(&key, i), "growable zap must accept entry");
        }
        assert_eq!(zap.len(), 600, "zap should retain all grown entries");
        for i in 0..600u64 {
            let key = alloc::format!("{}_{i}", "x".repeat(96));
            assert_eq!(zap.lookup_u64(&key), Some(i), "value mismatch after grow");
        }
    }

    /// contains 与 clear 语义应一致.
    #[test]
    fn test_zap_contains_clear() {
        let zap = EgfsZap::new();
        zap.insert_u64("test", 42);
        assert!(zap.contains("test"), "should contain test");
        assert!(!zap.contains("other"), "should not contain other");
        assert!(!zap.is_empty(), "should not be empty");

        zap.clear();
        assert!(zap.is_empty(), "should be empty after clear");
        assert!(!zap.contains("test"), "should not contain after clear");
    }

    /// 编码后解码应保持全部键值与条目数.
    #[test]
    fn test_zap_encode_decode_roundtrip() {
        let zap = EgfsZap::new();
        assert!(zap.insert("alpha", &[1, 2, 3]));
        assert!(zap.insert("", &[]));
        assert!(zap.insert(&"n".repeat(300), b"value"));
        let encoded = zap.encode().expect("encode must succeed");
        let decoded = EgfsZap::decode(&encoded).expect("decode must succeed");
        assert_eq!(decoded.len(), zap.len(), "entry count mismatch");
        assert_eq!(decoded.lookup("alpha"), Some(alloc::vec![1, 2, 3]));
        assert_eq!(decoded.lookup(""), Some(Vec::new()));
        assert_eq!(decoded.lookup(&"n".repeat(300)), Some(b"value".to_vec()));
    }
}
