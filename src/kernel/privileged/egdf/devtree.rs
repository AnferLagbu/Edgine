#![deny(missing_docs)]
//! EGDF设备树 (EGDF Device Tree)
//!
//! 构建内核设备拓扑层次结构，支持：
//! - 总线发现 (PCI, platform bus, virtio-mmio)
//! - compatible 字符串匹配 (驱动绑定)
//! - 设备属性 (reg, interrupts, clocks, gpios 等)
//! - 父子层级关系
//!
//! ## 与现有 EGDF 的关系
//!
//! 本模块在现有扁平 `EGDF_DEVICES` Vec 之上增加设备树层级:
//! - `EGDFNode` 代表树中的一个设备节点
//! - `EGDF_ROOT` 是根节点 (platform bus)
//! - 注册时同时添加到 `EGDF_DEVICES` (兼容已有查询) 和树中
//!
//! ## 示例
//!
//! ```text
//! root (platform bus)
//! ├── pci0 (PCI host bridge)      compatible: "pci-host-bridge"
//! │   ├── virtio-blk0             compatible: "virtio,blk"
//! │   └── e1000                   compatible: "intel,e1000"
//! ├── serial0                     compatible: "ns16550a"
//! └── timer                       compatible: "arm,armv8-timer"
//! ```

use super::{DeviceState, EGDFProto, egdf_register};
use crate::privileged::mm::PAGE_SIZE;
use crate::privileged::sync::IrqSpinLock as Mutex;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

/// 设备树节点的属性值 (支持 u32/u64/字符串/布尔及定长数组).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyValue {
    /// 32 位无符号整数属性.
    U32(u32),
    /// 64 位无符号整数属性.
    U64(u64),
    /// 静态字符串属性.
    String(&'static str),
    /// 布尔属性.
    Bool(bool),
    /// 32 位无符号整数定长数组属性.
    U32Array(&'static [u32]),
    /// 64 位无符号整数定长数组属性.
    U64Array(&'static [u64]),
}

impl PropertyValue {
    /// 以 `u32` 读取属性值; 类型不匹配时返回 `None`.
    #[must_use]
    pub fn as_u32(&self) -> Option<u32> {
        match self {
            Self::U32(v) => Some(*v),
            _ => None,
        }
    }

    /// 以 `u64` 读取属性值; 类型不匹配时返回 `None`.
    #[must_use]
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::U64(v) => Some(*v),
            _ => None,
        }
    }

    /// 以 `bool` 读取属性值; 类型不匹配时返回 `None`.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    /// 以静态字符串读取属性值; 类型不匹配时返回 `None`.
    #[must_use]
    pub fn as_str(&self) -> Option<&'static str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }
}

/// 设备树节点的单个属性 (名称 + 值).
#[derive(Debug, Clone)]
pub struct Property {
    /// 属性名.
    pub name: &'static str,
    /// 属性值.
    pub value: PropertyValue,
}

/// 设备树节点标识符.
pub type NodeId = u32;

/// 设备树中的一个设备节点 (含层级、compatible、属性与状态).
#[derive(Debug, Clone)]
pub struct EGDFNode {
    /// 节点唯一标识.
    pub id: NodeId,
    /// 节点名称.
    pub name: &'static str,
    /// compatible 字符串列表 (驱动绑定匹配).
    pub compatible: Vec<&'static str>,
    /// 设备协议类别.
    pub proto: EGDFProto,
    /// 节点属性表 (名称 → 属性值).
    pub properties: BTreeMap<&'static str, PropertyValue>,
    /// 父节点标识; 根节点为 `None`.
    pub parent: Option<NodeId>,
    /// 直接子节点标识列表.
    pub children: Vec<NodeId>,
    /// 绑定到全局设备表后的设备 id (`None` 表示尚未注册).
    pub device_id: Option<u32>,
    /// 节点生命周期状态.
    pub state: DeviceState,
    /// 已绑定该设备的用户进程 pid (`None` 表示未绑定).
    pub user_mapped: Option<u32>,
    /// 该节点是否允许用户态驱动接管（默认否，仅显式标记的设备可 bind）.
    pub user_driver_capable: bool,
    /// 用户态驱动当前 MMIO 映射 `(virt_addr, size)`；`None` 表示未映射.
    pub user_map: Option<(usize, usize)>,
    /// 随节点携带的固件 blob (如 ACPI/DTB 片段).
    pub firmware: Option<super::firmware::FirmwareBlob>,
}

impl EGDFNode {
    /// 创建一个未挂载的节点 (无父节点、无属性、状态为 `Uninit`).
    #[must_use]
    pub fn new(id: NodeId, name: &'static str, proto: EGDFProto) -> Self {
        Self {
            id,
            name,
            compatible: Vec::new(),
            proto,
            properties: BTreeMap::new(),
            parent: None,
            children: Vec::new(),
            device_id: None,
            state: DeviceState::Uninit,
            user_mapped: None,
            user_driver_capable: false,
            user_map: None,
            firmware: None,
        }
    }

    /// 添加或覆盖一个属性.
    pub fn add_prop(&mut self, name: &'static str, value: PropertyValue) {
        self.properties.insert(name, value);
    }

    /// 按名称读取属性; 不存在时返回 `None`.
    #[must_use]
    pub fn get_prop(&self, name: &str) -> Option<&PropertyValue> {
        self.properties.get(name)
    }

    /// 设置 compatible 字符串列表.
    pub fn set_compatible(&mut self, compat: Vec<&'static str>) {
        self.compatible = compat;
    }

    /// 判断本节点是否声明了给定的 compatible 字符串.
    #[must_use]
    pub fn matches_compatible(&self, needle: &str) -> bool {
        self.compatible.contains(&needle)
    }
}

// SAFETY: EGDFNode 全部字段 (u32 / &'static str / Vec / BTreeMap / Option /
// DeviceState / FirmwareBlob) 都是自有数据或 &'static 共享引用, auto Send 本可派生,
// 本 impl 只是显式化; 并发访问由 DEV_TREE (IrqSpinLock<DevTree>) 串行化.
unsafe impl Send for EGDFNode {}
// SAFETY: EGDFNode 全部字段 (u32 / &static str / Vec / BTreeMap / Option /
// DeviceState / FirmwareBlob) 都是自有数据或 static 共享引用, 无内部可变性,
// auto Sync 本可派生, 本 impl 只是显式化. 真实互斥依据: 节点只存在于 DEV_TREE
// (IrqSpinLock<DevTree>) 的 Vec 内, 改节点需 &mut self, 只能由 lock() 独占借出
// (持锁期间本核中断屏蔽); 对外暴露的 &EGDFNode 只在持锁期间经 devtree_walk
// 回调借出, devtree_get_node 只给克隆. 锁保护的是 Vec 结构与节点字段,
// 不是节点内部可变单元 (本类型无此类单元).
unsafe impl Sync for EGDFNode {}

static NEXT_NODE_ID: AtomicU32 = AtomicU32::new(1);
static ROOT_NODE_ID: AtomicU32 = AtomicU32::new(0);

pub(crate) struct DevTree {
    pub(crate) nodes: Vec<EGDFNode>,
}

pub(crate) static DEV_TREE: Mutex<DevTree> = Mutex::new(DevTree { nodes: Vec::new() });

fn devtree_init_impl() {
    let mut tree = DEV_TREE.lock();
    if ROOT_NODE_ID.load(Ordering::Acquire) != 0 {
        return;
    }
    let root_id = NEXT_NODE_ID.fetch_add(1, Ordering::Relaxed);
    let mut root = EGDFNode::new(root_id, "platform", EGDFProto::Bus);
    root.set_compatible(vec!["simple-bus"]);
    root.state = DeviceState::Ready;
    tree.nodes.push(root);
    ROOT_NODE_ID.store(root_id, Ordering::Release);
}

/// 启动期安全入口：幂等创建设备树根节点（供 crate root 在驱动注册前调用）.
pub fn devtree_init_boot() {
    devtree_init_impl();
}

/// 返回设备树根节点的 id (未初始化时为 0).
pub fn devtree_root_id() -> NodeId {
    ROOT_NODE_ID.load(Ordering::Acquire)
}

/// 为 EGDF 设备创建对应设备树节点（生产接线）.
///
/// 节点挂在 platform 根下，写入 `device_id`、`reg`、`size`、`interrupts` 属性；
/// `size` 默认一页（驱动可用 [`devtree_set_mmio_size`] 在探测后修正）。
/// 返回新节点 id；根未初始化或父节点缺失时返回 `None`。
pub fn devtree_create_device_node(
    name: &'static str,
    proto: EGDFProto,
    device_id: u32,
    io_base: Option<u64>,
    irq: Option<u8>,
    state: DeviceState,
) -> Option<NodeId> {
    // `devtree_bind_device` 先建节点再调 `egdf_register`；自动补建路径必须
    // 复用该 pending 节点（同名同协议、device_id 尚未回填），否则同一设备
    // 会出现两个节点。
    let pending = {
        let tree = DEV_TREE.lock();
        let root_id = ROOT_NODE_ID.load(Ordering::Acquire);
        tree.nodes
            .iter()
            .find(|n| {
                n.id != root_id && n.device_id.is_none() && n.name == name && n.proto == proto
            })
            .map(|n| n.id)
    };
    let node_id = match pending {
        Some(id) => id,
        None => devtree_create_node_impl(name, proto, None)?,
    };
    let mut tree = DEV_TREE.lock();
    let node = tree.nodes.iter_mut().find(|n| n.id == node_id)?;
    node.device_id = Some(device_id);
    node.state = state;
    if let Some(base) = io_base {
        node.add_prop("reg", PropertyValue::U64(base));
        node.add_prop("size", PropertyValue::U64(PAGE_SIZE));
    }
    if let Some(line) = irq {
        node.add_prop("interrupts", PropertyValue::U32(u32::from(line)));
    }
    Some(node_id)
}

/// 按 EGDF 设备 id 查设备树节点.
pub fn devtree_find_by_device_id(device_id: u32) -> Option<NodeId> {
    let tree = DEV_TREE.lock();
    tree.nodes
        .iter()
        .find(|n| n.device_id == Some(device_id))
        .map(|n| n.id)
}

/// 按中断线查设备树节点（仅匹配节点的 `interrupts` 属性）.
pub fn devtree_find_by_irq(irq: u8) -> Option<NodeId> {
    let tree = DEV_TREE.lock();
    tree.nodes
        .iter()
        .find(|n| n.get_prop("interrupts").and_then(PropertyValue::as_u32) == Some(u32::from(irq)))
        .map(|n| n.id)
}

/// 修正节点的 MMIO 窗口大小.
pub fn devtree_set_mmio_size(node_id: NodeId, size: u64) {
    let mut tree = DEV_TREE.lock();
    if let Some(node) = tree.nodes.iter_mut().find(|n| n.id == node_id) {
        node.add_prop("size", PropertyValue::U64(size));
    }
}

/// 标记节点允许用户态驱动接管（只能由内核驱动显式调用）.
pub fn devtree_set_user_driver_capable(node_id: NodeId, capable: bool) {
    let mut tree = DEV_TREE.lock();
    if let Some(node) = tree.nodes.iter_mut().find(|n| n.id == node_id) {
        node.user_driver_capable = capable;
    }
}

/// 节点是否允许用户态驱动接管.
#[must_use]
pub fn devtree_user_driver_capable(node_id: NodeId) -> bool {
    let tree = DEV_TREE.lock();
    tree.nodes
        .iter()
        .find(|n| n.id == node_id)
        .is_some_and(|n| n.user_driver_capable)
}

/// 用户态驱动可接管节点数量.
#[must_use]
pub fn devtree_user_driver_count() -> usize {
    let tree = DEV_TREE.lock();
    tree.nodes.iter().filter(|n| n.user_driver_capable).count()
}

/// 按序号取用户态驱动可接管节点 id.
#[must_use]
pub fn devtree_user_driver_node_at(index: usize) -> Option<NodeId> {
    let tree = DEV_TREE.lock();
    tree.nodes
        .iter()
        .filter(|n| n.user_driver_capable)
        .nth(index)
        .map(|n| n.id)
}

/// 记录节点当前用户态 MMIO 映射.
pub fn devtree_set_user_map(node_id: NodeId, virt: usize, size: usize) {
    let mut tree = DEV_TREE.lock();
    if let Some(node) = tree.nodes.iter_mut().find(|n| n.id == node_id) {
        node.user_map = Some((virt, size));
    }
}

/// 读取节点当前用户态 MMIO 映射.
#[must_use]
pub fn devtree_get_user_map(node_id: NodeId) -> Option<(usize, usize)> {
    let tree = DEV_TREE.lock();
    tree.nodes
        .iter()
        .find(|n| n.id == node_id)
        .and_then(|n| n.user_map)
}

/// 清除节点用户态 MMIO 映射记录.
pub fn devtree_clear_user_map(node_id: NodeId) {
    let mut tree = DEV_TREE.lock();
    if let Some(node) = tree.nodes.iter_mut().find(|n| n.id == node_id) {
        node.user_map = None;
    }
}

/// 创建新的设备树节点
pub fn devtree_create_node_impl(
    name: &'static str,
    proto: EGDFProto,
    parent_id: Option<NodeId>,
) -> Option<NodeId> {
    let mut tree = DEV_TREE.lock();
    let id = NEXT_NODE_ID.fetch_add(1, Ordering::Relaxed);

    let mut node = EGDFNode::new(id, name, proto);
    node.parent = parent_id;

    if let Some(pid) = parent_id {
        {
            let parent = tree.nodes.iter_mut().find(|n| n.id == pid)?;
            parent.children.push(id);
        }
    } else {
        let root = ROOT_NODE_ID.load(Ordering::Acquire);
        if root != 0
            && let Some(root_node) = tree.nodes.iter_mut().find(|n| n.id == root)
        {
            root_node.children.push(id);
            node.parent = Some(root);
        }
    }

    tree.nodes.push(node);
    Some(id)
}

/// 向指定节点添加或覆盖一个属性.
pub fn devtree_add_prop(node_id: NodeId, name: &'static str, value: PropertyValue) {
    let mut tree = DEV_TREE.lock();
    if let Some(node) = tree.nodes.iter_mut().find(|n| n.id == node_id) {
        node.add_prop(name, value);
    }
}

/// 设置指定节点的 compatible 字符串列表.
pub fn devtree_set_compatible(node_id: NodeId, compat: Vec<&'static str>) {
    let mut tree = DEV_TREE.lock();
    if let Some(node) = tree.nodes.iter_mut().find(|n| n.id == node_id) {
        node.set_compatible(compat);
    }
}

/// 设置指定节点的生命周期状态.
pub fn devtree_set_state(node_id: NodeId, state: DeviceState) {
    let mut tree = DEV_TREE.lock();
    if let Some(node) = tree.nodes.iter_mut().find(|n| n.id == node_id) {
        node.state = state;
    }
}

/// 将指定节点标记为已绑定到用户进程 `pid`.
pub fn devtree_set_user_mapped(node_id: NodeId, pid: u32) {
    let mut tree = DEV_TREE.lock();
    if let Some(node) = tree.nodes.iter_mut().find(|n| n.id == node_id) {
        node.user_mapped = Some(pid);
    }
}

/// 清除指定节点的用户进程绑定标记.
pub fn devtree_clear_user_mapped(node_id: NodeId) {
    let mut tree = DEV_TREE.lock();
    if let Some(node) = tree.nodes.iter_mut().find(|n| n.id == node_id) {
        node.user_mapped = None;
    }
}

/// 清除指定 PID 在所有设备节点上的绑定标记
/// 在进程退出时调用, 防止 `user_mapped` 残留导致设备节点无法重新绑定
pub fn devtree_clear_user_mapped_by_pid(pid: u32) {
    let mut tree = DEV_TREE.lock();
    for node in &mut tree.nodes {
        if node.user_mapped == Some(pid) {
            node.user_mapped = None;
        }
    }
}

/// 返回指定节点当前绑定的用户进程 pid (未绑定时为 `None`).
pub fn devtree_get_user_mapped(node_id: NodeId) -> Option<u32> {
    let tree = DEV_TREE.lock();
    tree.nodes
        .iter()
        .find(|n| n.id == node_id)
        .and_then(|n| n.user_mapped)
}

/// 按 compatible 字符串查找节点
pub fn devtree_find_compatible(compat: &str) -> Option<NodeId> {
    let tree = DEV_TREE.lock();
    tree.nodes
        .iter()
        .find(|n| n.matches_compatible(compat))
        .map(|n| n.id)
}

/// 按名称查找节点
pub fn devtree_find_by_name(name: &str) -> Option<NodeId> {
    let tree = DEV_TREE.lock();
    tree.nodes.iter().find(|n| n.name == name).map(|n| n.id)
}

/// 获取节点的所有直接子节点
pub fn devtree_children(node_id: NodeId) -> Vec<NodeId> {
    let tree = DEV_TREE.lock();
    tree.nodes
        .iter()
        .find(|n| n.id == node_id)
        .map_or_default(|n| n.children.clone())
}

/// 获取节点
pub fn devtree_get_node(node_id: NodeId) -> Option<EGDFNode> {
    let tree = DEV_TREE.lock();
    tree.nodes.iter().find(|n| n.id == node_id).cloned()
}

/// 将设备树节点绑定到 `EGDFDevice` (注册到全局设备表)
pub fn devtree_bind_device(
    node_id: NodeId,
    io_base: Option<u64>,
    irq: Option<u8>,
    driver_data: *mut u8,
) -> Option<u32> {
    // 必须先释放设备树锁再调 `egdf_register`：注册路径会自动补建/回填
    // 设备树节点并再次取 `DEV_TREE` 锁，持锁调用会自死锁。
    let (name, proto) = {
        let tree = DEV_TREE.lock();
        let node = tree.nodes.iter().find(|n| n.id == node_id)?;
        (node.name, node.proto)
    };

    let device_id = egdf_register(name, proto, io_base, irq, driver_data);

    let mut tree = DEV_TREE.lock();
    if let Some(node) = tree.nodes.iter_mut().find(|n| n.id == node_id) {
        node.device_id.get_or_insert(device_id);
        node.state = DeviceState::Ready;
    }

    Some(device_id)
}

/// 遍历设备树 (DFS)，对每个节点调用回调
pub fn devtree_walk<F>(mut f: F)
where
    F: FnMut(&EGDFNode),
{
    fn walk_children<F: FnMut(&EGDFNode)>(nodes: &[EGDFNode], id: NodeId, f: &mut F) {
        if let Some(node) = nodes.iter().find(|n| n.id == id) {
            f(node);
            for child_id in &node.children {
                walk_children(nodes, *child_id, f);
            }
        }
    }
    let tree = DEV_TREE.lock();
    let root_id = ROOT_NODE_ID.load(Ordering::Acquire);
    if root_id == 0 {
        return;
    }

    walk_children(&tree.nodes, root_id, &mut f);
}

/// 从设备树节点读取 "reg" 属性的地址部分
/// reg 格式: `<addr size>` 对, 返回第一个 addr
pub fn devtree_read_addr(node_id: NodeId) -> Option<u64> {
    let tree = DEV_TREE.lock();
    let node = tree.nodes.iter().find(|n| n.id == node_id)?;
    node.get_prop("reg").and_then(PropertyValue::as_u64)
}

/// 从设备树节点读取 "interrupts" 属性
pub fn devtree_read_irq(node_id: NodeId) -> Option<u32> {
    let tree = DEV_TREE.lock();
    let node = tree.nodes.iter().find(|n| n.id == node_id)?;
    node.get_prop("interrupts").and_then(PropertyValue::as_u32)
}

/// 返回设备树中的节点总数.
pub fn devtree_count() -> usize {
    DEV_TREE.lock().nodes.len()
}

fn devtree_print_impl() {
    fn print_node(nodes: &[EGDFNode], id: NodeId, depth: usize) {
        if let Some(node) = nodes.iter().find(|n| n.id == id) {
            let _ = depth;
            crate::serial_println!("[{}] {} (proto={:?})", node.id, node.name, node.proto);
            for child_id in &node.children {
                print_node(nodes, *child_id, depth + 1);
            }
        }
    }
    let tree = DEV_TREE.lock();
    let root_id = ROOT_NODE_ID.load(Ordering::Acquire);

    if root_id != 0 {
        print_node(&tree.nodes, root_id, 0);
    }
}

/// 打印整棵设备树 (DFS 顺序) 到内核日志.
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn devtree_print() {
    devtree_print_impl();
}

/// 初始化设备树 (创建 platform 根节点).
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn devtree_init() {
    devtree_init_impl();
}

/// 从 C 字符串创建节点, 返回新节点 id (失败时返回 0).
///
/// `proto` 为协议类别编号 (1=Block / 2=Char / 3=Net / 4=Input / 5=Bus, 其他为 `Other`);
/// `parent_id` 为 0 时挂载到根节点.
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn devtree_create_node(name: *const u8, proto: u32, parent_id: u32) -> u32 {
    let name_str = if name.is_null() {
        "unknown"
    } else {
        // SAFETY: name 为 FFI 入参, 契约要求其指向 NUL 结尾字符串且在
        // devtree_create_node 执行期间有效; 非 NUL 结尾的后果由 CStr::from_ptr
        // 的 UB 风险承担, 属 FFI 边界契约.
        unsafe {
            let bytes = core::ffi::CStr::from_ptr(name.cast::<core::ffi::c_char>());
            bytes.to_str().unwrap_or("unknown")
        }
    };

    // 泄漏字符串以获得 `'static` 生命周期 —— 内核设备名采用此做法.
    let static_name: &'static str = name_str;

    let proto = match proto {
        1 => EGDFProto::Block,
        2 => EGDFProto::Char,
        3 => EGDFProto::Net,
        4 => EGDFProto::Input,
        5 => EGDFProto::Bus,
        _ => EGDFProto::Other,
    };

    let parent = if parent_id == 0 {
        None
    } else {
        Some(parent_id)
    };

    devtree_create_node_impl(static_name, proto, parent).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_devtree_create_and_find() {
        devtree_init();
        let node_id = devtree_create_node_impl("test", EGDFProto::Char, None).unwrap();
        assert!(node_id > 0);

        devtree_set_compatible(node_id, vec!["vendor,test-device"]);
        let found = devtree_find_compatible("vendor,test-device");
        assert_eq!(found, Some(node_id));

        // UT-07 (2026-09-26): 注册侧 devtree 组独有断言迁入 —
        // devtree_get_node 可达性 (源侧原仅经 find_compatible 间接验证).
        assert!(devtree_get_node(node_id).is_some());
    }

    #[test]
    fn test_devtree_hierarchy() {
        devtree_init();
        let root = devtree_root_id();
        let child = devtree_create_node_impl("child", EGDFProto::Char, Some(root)).unwrap();
        let grandchild =
            devtree_create_node_impl("grandchild", EGDFProto::Char, Some(child)).unwrap();

        let children = devtree_children(child);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0], grandchild);
    }

    #[test]
    fn test_devtree_properties() {
        devtree_init();
        let node = devtree_create_node_impl("prop_test", EGDFProto::Block, None).unwrap();
        devtree_add_prop(node, "reg", PropertyValue::U64(0xF0000000));
        devtree_add_prop(node, "interrupts", PropertyValue::U32(42));

        assert_eq!(devtree_read_addr(node), Some(0xF0000000));
        assert_eq!(devtree_read_irq(node), Some(42));
    }

    #[test]
    fn test_device_node_user_driver_lifecycle() {
        devtree_init();
        let node = devtree_create_device_node(
            "dp3_userdev",
            EGDFProto::Other,
            0xD0D0,
            Some(0xFE000000),
            Some(77),
            DeviceState::Ready,
        )
        .unwrap();

        assert_eq!(devtree_find_by_device_id(0xD0D0), Some(node));
        assert_eq!(devtree_find_by_irq(77), Some(node));
        assert!(!devtree_user_driver_capable(node));

        devtree_set_user_driver_capable(node, true);
        assert!(devtree_user_driver_capable(node));
        assert!(devtree_user_driver_count() >= 1);
        assert!(devtree_user_driver_node_at(0).is_some());

        devtree_set_user_map(node, 0x4000_0000, 0x2000);
        assert_eq!(devtree_get_user_map(node), Some((0x4000_0000, 0x2000)));
        devtree_clear_user_map(node);
        assert_eq!(devtree_get_user_map(node), None);
    }
}
