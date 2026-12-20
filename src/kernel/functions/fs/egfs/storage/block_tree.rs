#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 多级块指针树: 文件数据块与元数据流共用的 COW 间接块索引.
//!
//! `level=0` 为叶子数据块; `level>0` 为间接块, 每块存放 [`HV_BTREE_FANOUT`] 个
//! [`EgfsBlockPointer`]. 空洞由空块指针表示; 写入时沿根到叶逐级分配新块, 不修改旧块.

use crate::functions::fs::egfs::arc::EgfsArcBufType;
use crate::functions::fs::egfs::bp::{EgfsBlockPointer, EgfsCksumType, EgfsCompType};
use crate::functions::fs::egfs::spa::{EgfsSpa, HV_POOL_BLOCK_SIZE};

/// 单个间接块/数据块容纳的字节数 (4 KiB).
pub const HV_BTREE_BLOCK_BYTES: usize = 4096;
/// 每个间接块可容纳的子块指针数 (块大小 / 块指针大小).
pub const HV_BTREE_FANOUT: usize = HV_BTREE_BLOCK_BYTES / EgfsBlockPointer::BYTES;
/// 支持的最大树层级; 36^5 个 4 KiB 块足以覆盖 240 GiB 级文件.
pub const HV_BTREE_MAX_LEVEL: u8 = 5;

const _: () = assert!(HV_POOL_BLOCK_SIZE == 4096);
const _: () = assert!(HV_BTREE_FANOUT >= 2);
const _: () = assert!(HV_BTREE_FANOUT * EgfsBlockPointer::BYTES <= HV_BTREE_BLOCK_BYTES);

/// 给定层级 (根为 `level`) 的树最多能索引的逻辑块数.
#[must_use]
pub fn capacity_blocks(level: u8) -> u64 {
    let mut capacity = 1u64;
    let mut i = 0u8;
    while i < level {
        capacity = capacity.saturating_mul(HV_BTREE_FANOUT as u64);
        i += 1;
    }
    capacity
}

/// 计算能容纳 `logical` 逻辑块的最小根层级 (至少 1 层).
fn required_level(logical: u64) -> Option<u8> {
    let mut level = 1u8;
    loop {
        if logical < capacity_blocks(level) {
            return Some(level);
        }
        if level >= HV_BTREE_MAX_LEVEL {
            return None;
        }
        level += 1;
    }
}

/// 读取给定层级的间接块, 返回全部子块指针; 空指针返回全空数组.
fn read_children(
    spa: &EgfsSpa,
    node: Option<&EgfsBlockPointer>,
    expected_level: u8,
) -> Option<alloc::vec::Vec<EgfsBlockPointer>> {
    let mut children = alloc::vec![EgfsBlockPointer::null(); HV_BTREE_FANOUT];
    let Some(bp) = node else {
        return Some(children);
    };
    if bp.is_null() || bp.is_hole() {
        return Some(children);
    }
    if bp.prop.level != expected_level {
        return None;
    }
    let mut buf = alloc::vec![0u8; HV_BTREE_BLOCK_BYTES];
    if spa.read_bp_cached(bp, &mut buf, EgfsArcBufType::Metadata) != 0 {
        return None;
    }
    for (i, child) in children.iter_mut().enumerate() {
        let off = i * EgfsBlockPointer::BYTES;
        *child = EgfsBlockPointer::from_bytes(&buf[off..off + EgfsBlockPointer::BYTES])?;
    }
    Some(children)
}

/// 分配并写出一个间接块, 返回带层级的块指针.
fn write_indirect(
    spa: &EgfsSpa,
    children: &[EgfsBlockPointer],
    level: u8,
    txg: u64,
) -> Option<EgfsBlockPointer> {
    if children.len() > HV_BTREE_FANOUT || level == 0 || level > HV_BTREE_MAX_LEVEL {
        return None;
    }
    let mut buf = alloc::vec![0u8; HV_BTREE_BLOCK_BYTES];
    for (i, child) in children.iter().enumerate() {
        let off = i * EgfsBlockPointer::BYTES;
        buf[off..off + EgfsBlockPointer::BYTES].copy_from_slice(child.as_bytes());
    }
    let mut bp = spa.allocate(
        HV_BTREE_BLOCK_BYTES as u64,
        EgfsCksumType::Fletcher4,
        EgfsCompType::Off,
        txg,
    )?;
    bp.prop.level = level;
    bp.compute_checksum(&buf);
    if spa.write_bp(&bp, &buf) != 0 {
        spa.free(&bp, txg);
        return None;
    }
    Some(bp)
}

/// 写出一个 4 KiB 数据块, 返回叶子块指针.
fn write_leaf(spa: &EgfsSpa, data: &[u8], txg: u64) -> Option<EgfsBlockPointer> {
    if data.len() != HV_BTREE_BLOCK_BYTES {
        return None;
    }
    let Some(mut bp) = spa.allocate(
        HV_BTREE_BLOCK_BYTES as u64,
        EgfsCksumType::Fletcher4,
        EgfsCompType::Off,
        txg,
    ) else {
        crate::slog_err!(FS, "[EGFS] block_tree: leaf allocate failed");
        return None;
    };
    bp.compute_checksum(data);
    let rc = spa.write_bp(&bp, data);
    if rc != 0 {
        spa.free(&bp, txg);
        crate::slog_err!(FS, "[EGFS] block_tree: leaf write failed rc={}", rc);
        return None;
    }
    Some(bp)
}

/// 按逻辑块号在块树中查找叶子数据块指针; 空洞或越界返回 `None`.
#[must_use]
pub fn lookup_block(
    spa: &EgfsSpa,
    root: &EgfsBlockPointer,
    logical: u64,
) -> Option<EgfsBlockPointer> {
    if root.is_null() || root.is_hole() {
        return None;
    }
    let mut level = root.prop.level;
    if level == 0 {
        return (logical == 0).then_some(*root);
    }
    if level > HV_BTREE_MAX_LEVEL || logical >= capacity_blocks(level) {
        return None;
    }
    let mut cur = *root;
    while level > 0 {
        let children = read_children(spa, Some(&cur), level)?;
        let stride = capacity_blocks(level - 1);
        let idx = usize::try_from((logical / stride) % (HV_BTREE_FANOUT as u64)).ok()?;
        let child = children.get(idx)?;
        if child.is_null() || child.is_hole() {
            return None;
        }
        if child.prop.level != level - 1 {
            return None;
        }
        cur = *child;
        level -= 1;
    }
    Some(cur)
}

/// 在已有根下沿 COW 路径写入一个 4 KiB 叶子块, 返回新的树根.
fn cow_update(
    spa: &EgfsSpa,
    old: Option<&EgfsBlockPointer>,
    level: u8,
    logical: u64,
    data: &[u8],
    txg: u64,
) -> Option<EgfsBlockPointer> {
    if level == 0 {
        let new_leaf = write_leaf(spa, data, txg)?;
        if let Some(old_bp) = old {
            spa.defer_free_block(old_bp);
        }
        return Some(new_leaf);
    }
    let mut children = read_children(spa, old, level)?;
    let stride = capacity_blocks(level - 1);
    let idx = usize::try_from((logical / stride) % (HV_BTREE_FANOUT as u64)).ok()?;
    let child_old = if children[idx].is_null() || children[idx].is_hole() {
        None
    } else {
        Some(&children[idx])
    };
    let child_new = cow_update(spa, child_old, level - 1, logical % stride, data, txg)?;
    children[idx] = child_new;
    let new_indirect = write_indirect(spa, &children, level, txg)?;
    if let Some(old_bp) = old {
        spa.defer_free_block(old_bp);
    }
    Some(new_indirect)
}

/// 将 `logical` 对应的 4 KiB 叶子块写入块树, 返回新的根块指针.
///
/// 旧路径保持不变 (COW); 需要更高层级时自动用新的间接根包住旧根.
#[must_use]
pub fn write_block(
    spa: &EgfsSpa,
    root: &EgfsBlockPointer,
    logical: u64,
    data: &[u8],
    txg: u64,
) -> Option<EgfsBlockPointer> {
    let target_level = required_level(logical)?;
    let mut cur = *root;
    if !cur.is_null() && !cur.is_hole() && cur.prop.level > HV_BTREE_MAX_LEVEL {
        return None;
    }
    if cur.is_null() || cur.is_hole() {
        return cow_update(spa, None, target_level, logical, data, txg);
    }
    let mut cur_level = cur.prop.level;
    while cur_level < target_level {
        let next_level = cur_level + 1;
        let mut children = alloc::vec![EgfsBlockPointer::null(); HV_BTREE_FANOUT];
        children[0] = cur;
        cur = write_indirect(spa, &children, next_level, txg)?;
        cur_level = next_level;
    }
    cow_update(spa, Some(&cur), cur_level, logical, data, txg)
}

/// 把任意字节流写成块树 (按 4 KiB 分块, 尾块补零), 返回根块指针; 空流返回空指针.
#[must_use]
pub fn write_stream(spa: &EgfsSpa, bytes: &[u8], txg: u64) -> Option<EgfsBlockPointer> {
    if bytes.is_empty() {
        return Some(EgfsBlockPointer::null());
    }
    let mut level = 0u8;
    let mut nodes = alloc::vec::Vec::new();
    for chunk in bytes.chunks(HV_BTREE_BLOCK_BYTES) {
        let mut block = alloc::vec![0u8; HV_BTREE_BLOCK_BYTES];
        block[..chunk.len()].copy_from_slice(chunk);
        nodes.push(write_leaf(spa, &block, txg)?);
    }
    while nodes.len() > 1 {
        if level >= HV_BTREE_MAX_LEVEL {
            return None;
        }
        level += 1;
        let mut next = alloc::vec::Vec::new();
        for group in nodes.chunks(HV_BTREE_FANOUT) {
            next.push(write_indirect(spa, group, level, txg)?);
        }
        nodes = next;
    }
    nodes.first().copied()
}

/// 递归释放一棵不再被任何根引用的块树, 返回释放的块数.
///
/// 仅用于整棵树都已过期的场景 (旧元数据流、最后硬链接删除后的文件树);
/// COW 路径上被替换的单个间接块不得按整树释放, 因为其兄弟子树仍被新树共享.
pub fn free_bp_tree(spa: &EgfsSpa, root: &EgfsBlockPointer, txg: u64) -> usize {
    fn walk(spa: &EgfsSpa, bp: &EgfsBlockPointer, depth: usize, txg: u64) -> usize {
        if bp.is_null() || bp.is_hole() || depth > usize::from(HV_BTREE_MAX_LEVEL) + 1 {
            return 0;
        }
        let mut freed = 0usize;
        if bp.prop.level > 0
            && bp.prop.level <= HV_BTREE_MAX_LEVEL
            && let Some(children) = read_children(spa, Some(bp), bp.prop.level)
        {
            for child in &children {
                freed = freed.saturating_add(walk(spa, child, depth + 1, txg));
            }
        }
        spa.free(bp, txg);
        freed.saturating_add(1)
    }
    walk(spa, root, 0, txg)
}

/// 从块树字节流的指定逻辑偏移读取一段区间, 仅访问覆盖到的叶子块.
///
/// `total_len` 为流的逻辑总长度; 越界、根指针非法或任一叶子块读取失败返回 `false`.
pub fn read_stream_range(
    spa: &EgfsSpa,
    root: &EgfsBlockPointer,
    total_len: usize,
    offset: usize,
    out: &mut [u8],
) -> bool {
    if out.is_empty() {
        return offset <= total_len;
    }
    let Some(end) = offset.checked_add(out.len()) else {
        return false;
    };
    if end > total_len || root.is_null() || root.is_hole() {
        return false;
    }
    let mut block_buf = alloc::vec![0u8; HV_BTREE_BLOCK_BYTES];
    let mut done = 0usize;
    while done < out.len() {
        let pos = offset + done;
        let logical = (pos / HV_BTREE_BLOCK_BYTES) as u64;
        let intra = pos % HV_BTREE_BLOCK_BYTES;
        let Some(bp) = lookup_block(spa, root, logical) else {
            return false;
        };
        if spa.read_bp_cached(&bp, &mut block_buf, EgfsArcBufType::Metadata) != 0 {
            return false;
        }
        let take = (out.len() - done).min(HV_BTREE_BLOCK_BYTES - intra);
        out[done..done + take].copy_from_slice(&block_buf[intra..intra + take]);
        done += take;
    }
    true
}

/// 读取由 [`write_stream`] 写出的完整字节流 (按 `len` 截断); 读取失败返回 `None`.
#[must_use]
pub fn read_stream(
    spa: &EgfsSpa,
    root: &EgfsBlockPointer,
    len: usize,
) -> Option<alloc::vec::Vec<u8>> {
    if len == 0 {
        return Some(alloc::vec::Vec::new());
    }
    if root.is_null() || root.is_hole() {
        return None;
    }
    let mut out = alloc::vec![0u8; len];
    let mut block_buf = alloc::vec![0u8; HV_BTREE_BLOCK_BYTES];
    let mut logical = 0u64;
    let mut off = 0usize;
    while off < len {
        let bp = lookup_block(spa, root, logical)?;
        if spa.read_bp_cached(&bp, &mut block_buf, EgfsArcBufType::Metadata) != 0 {
            return None;
        }
        let take = (len - off).min(HV_BTREE_BLOCK_BYTES);
        out[off..off + take].copy_from_slice(&block_buf[..take]);
        off += take;
        logical += 1;
    }
    Some(out)
}

// DECISION-080: 块树纯逻辑断言以本文件源侧 #[cfg(test)] 为唯一归属.
#[cfg(test)]
mod tests {
    use super::*;

    /// 扇出与最大层级必须覆盖多 GB 逻辑块空间.
    #[test]
    fn test_fanout_and_capacity() {
        assert!(HV_BTREE_FANOUT >= 2, "fanout must be at least 2");
        let max_blocks = capacity_blocks(HV_BTREE_MAX_LEVEL);
        let max_bytes = max_blocks.saturating_mul(HV_BTREE_BLOCK_BYTES as u64);
        assert!(
            max_bytes >= 8 * 1024 * 1024 * 1024,
            "max tree span should cover multi-GB files"
        );
    }

    /// 计算最小根层级时应正确跨越单块/一级/二级边界.
    #[test]
    fn test_required_level_boundaries() {
        assert_eq!(
            required_level(0),
            Some(1),
            "block 0 needs one indirect level"
        );
        assert_eq!(
            required_level((HV_BTREE_FANOUT - 1) as u64),
            Some(1),
            "last level-1 block should stay at level 1"
        );
        assert_eq!(
            required_level(HV_BTREE_FANOUT as u64),
            Some(2),
            "first level-2 block should promote root height"
        );
    }
}
