//! 页级尺寸类索引：把「有闲且最大空闲块足够大」的页按尺寸类组织成索引表。
//!
//! 索引本身不放在第一页的 Page 内，而是放在第一页 backing 申请尾部的一段扩展区
//! （见 `init_page_`），因此不会挤占任何页的可分配 cell，也不会影响峰值页数统计。
//! 每个页在 [`PageFreeList`](crate::page_::PageFreeList) 里只多存一个 `u16` 槽位号，
//! 页链表的前驱 / 后继放在扩展区的索引节点里，避免扩大 `Page` 头。
//!
//! # 尺寸类
//!
//! 键值 `v`（页的 `free_max_` 或 `returned_`，单位是 cell）映射到类：
//!
//! - `v <= 48`：精确类，类号等于 `v`；
//! - `v > 48`：按 2 的幂分段（49..=64、65..=128、……、16385..=32768）。
//!
//! 精确类保证小对象请求的页选择是精确 best-fit；大值段只用于粗粒度定位，选中页后
//! 仍会在页锁内核对 `free_max_ >= need`。
//!
//! `nonempty_` 位图记录哪些类非空，选类时用 `trailing_zeros` / `leading_zeros` 在
//! 常数时间内找到下一个非空类。
//!
//! # 容量与溢出
//!
//! 索引节点数固定为 [`PAGE_INDEX_NODES`]；节点用尽后新页不再进入索引，分配路径会
//! 回退到线性扫描（正确性不变，只是退化为旧策略的复杂度）。节点用 `u32` 打包
//! 前驱 / 后继（各 16 位），256 个节点约占 3 KiB 扩展区。

use core::{mem, ptr::NonNull};

use crate::page_::{CellIndex, Page};

/// 精确尺寸类的上界（含）。
pub(crate) const PAGE_CLASS_EXACT: usize = 48;

/// 第一个几何尺寸类对应的 2 的幂次；用于 `class_of_` / `class_lower_` 互推。
const CLASS_BITS_BASE: usize = 5;

/// 打包槽位前驱 / 后继时，后继所在的半字位移。
const LINK_HALF_BITS: u32 = 16;

/// 尺寸类总数：0..=48 为精确类，49..=58 为按 2 的幂分段的粗类。
pub(crate) const PAGE_CLASSES: usize = 59;

/// 索引节点数上限；超过后页回退到线性扫描。
pub(crate) const PAGE_INDEX_NODES: usize = 256;

/// 空槽位 / 空类链表标记。
pub(crate) const INDEX_NONE: u16 = u16::MAX;

const _: () = assert!(PAGE_CLASSES <= u64::BITS as usize);
const _: () = assert!(PAGE_INDEX_NODES < INDEX_NONE as usize);

/// 把 cell 数映射到尺寸类号。
///
/// `value == 0` 映射到类 0；有闲页不会用 0 作为键（`free_count_ > 0` 时
/// `free_max_ >= 2`、`returned_ >= 2`），类 0 实际保留不用。
pub(crate) fn class_of_(value: CellIndex) -> usize {
    let value = value as usize;
    if value <= PAGE_CLASS_EXACT {
        return value;
    }
    // value >= 49；`floor(log2(value - 1))` 在 5..=15 之间。正常情况下值不会超过
    // `MAX_PAGE_CELLS`；这里仍饱和到最后一个类，避免异常数据造成越界。
    let bits = (usize::BITS - 1 - (value - 1).leading_zeros()) as usize;
    (PAGE_CLASS_EXACT + 1 + bits.saturating_sub(CLASS_BITS_BASE)).min(PAGE_CLASSES - 1)
}

/// 尺寸类的下界（含）。
#[cfg(test)]
pub(crate) fn class_lower_(class: usize) -> CellIndex {
    debug_assert!(class < PAGE_CLASSES);
    if class <= PAGE_CLASS_EXACT {
        return class as CellIndex;
    }
    let bits = class - PAGE_CLASS_EXACT - 1 + CLASS_BITS_BASE;
    let geometric = (1usize << bits) + 1;
    geometric.max(PAGE_CLASS_EXACT + 1) as CellIndex
}

/// 尺寸类的上界（含）。
#[cfg(test)]
pub(crate) fn class_upper_(class: usize) -> CellIndex {
    debug_assert!(class < PAGE_CLASSES);
    if class + 1 < PAGE_CLASSES {
        class_lower_(class + 1) - 1
    } else {
        crate::page_size_::MAX_PAGE_CELLS as CellIndex
    }
}

/// 页级尺寸类索引；由 `BumpListCore` 的链表锁保护。
///
/// 节点数组按槽位号访问；`pages_[slot] == None` 表示槽位空闲，`links_[slot]` 此时
/// 保存空闲槽位链的下一项。活动槽位的 `links_` 低 16 位是前驱槽位、高 16 位是后继
/// 槽位。
#[repr(C)]
pub(crate) struct PageIndex {
    /// 槽位 → 页；`None` 表示空闲槽位。
    pages_: [Option<NonNull<Page>>; PAGE_INDEX_NODES],
    /// 槽位 → (前驱槽位 | 后继槽位 << 16)；空闲槽位时是空闲链后继。
    links_: [u32; PAGE_INDEX_NODES],
    /// 每个尺寸类的链表头槽位。
    class_heads_: [u16; PAGE_CLASSES],
    /// 非空类位图；第 `class` 位为 1 表示 `class_heads_[class]` 非空。
    nonempty_: u64,
    /// 空闲槽位链头。
    free_node_: u16,
    /// 是否曾经发生槽位耗尽；一旦发生，分配路径需要允许线性扫描兜底。
    overflow_: bool,
}

impl PageIndex {
    /// 索引在首屏扩展区中占用的字节数。
    pub(crate) const BYTES: usize = mem::size_of::<Self>();

    /// 空索引；所有槽位串成空闲链。
    pub(crate) fn new_() -> Self {
        let mut links = [0u32; PAGE_INDEX_NODES];
        let mut slot = 0usize;
        while slot + 1 < PAGE_INDEX_NODES {
            links[slot] = (slot + 1) as u32;
            slot += 1;
        }
        links[PAGE_INDEX_NODES - 1] = INDEX_NONE as u32;
        Self {
            pages_: [None; PAGE_INDEX_NODES],
            links_: links,
            class_heads_: [INDEX_NONE; PAGE_CLASSES],
            nonempty_: 0,
            free_node_: 0,
            overflow_: false,
        }
    }

    /// 分配一个空闲槽位；用尽时返回 [`None`] 并记录溢出。
    pub(crate) fn alloc_slot_(&mut self) -> Option<u16> {
        let slot = self.free_node_;
        if slot == INDEX_NONE {
            self.overflow_ = true;
            return None;
        }
        debug_assert!((slot as usize) < PAGE_INDEX_NODES);
        self.free_node_ = self.links_[slot as usize] as u16;
        Some(slot)
    }

    /// 归还一个槽位。
    pub(crate) fn free_slot_(&mut self, slot: u16) {
        let index = slot as usize;
        debug_assert!(index < PAGE_INDEX_NODES);
        self.pages_[index] = None;
        self.links_[index] = self.free_node_ as u32;
        self.free_node_ = slot;
    }

    /// 槽位对应的页；空闲槽位返回 [`None`]。
    pub(crate) fn slot_page_(&self, slot: u16) -> Option<NonNull<Page>> {
        debug_assert!((slot as usize) < PAGE_INDEX_NODES);
        self.pages_[slot as usize]
    }

    /// 设置槽位对应的页。
    pub(crate) fn set_slot_page_(&mut self, slot: u16, page: NonNull<Page>) {
        debug_assert!((slot as usize) < PAGE_INDEX_NODES);
        self.pages_[slot as usize] = Some(page);
    }

    /// 槽位的前驱 / 后继。
    pub(crate) fn slot_links_(&self, slot: u16) -> (u16, u16) {
        debug_assert!((slot as usize) < PAGE_INDEX_NODES);
        let packed = self.links_[slot as usize];
        (packed as u16, (packed >> LINK_HALF_BITS) as u16)
    }

    /// 写入槽位的前驱 / 后继。
    pub(crate) fn set_slot_links_(&mut self, slot: u16, prev: u16, next: u16) {
        debug_assert!((slot as usize) < PAGE_INDEX_NODES);
        self.links_[slot as usize] = (prev as u32) | ((next as u32) << LINK_HALF_BITS);
    }

    /// 某个尺寸类的链表头槽位。
    pub(crate) fn class_head_(&self, class: usize) -> u16 {
        self.class_heads_[class]
    }

    /// 写入某个尺寸类的链表头槽位，并同步非空位图。
    pub(crate) fn set_class_head_(&mut self, class: usize, head: u16) {
        self.class_heads_[class] = head;
        if head == INDEX_NONE {
            self.nonempty_ &= !(1u64 << class);
        } else {
            self.nonempty_ |= 1u64 << class;
        }
    }

    /// 是否发生过槽位耗尽。
    pub(crate) fn overflow_(&self) -> bool {
        self.overflow_
    }

    /// 返回第一个 `>= start` 的非空类。
    pub(crate) fn next_class_(&self, start: usize) -> Option<usize> {
        if start >= PAGE_CLASSES {
            return None;
        }
        let mask = self.nonempty_ & (u64::MAX << start);
        if mask == 0 {
            None
        } else {
            Some(mask.trailing_zeros() as usize)
        }
    }

    /// 返回最后一个 `<= start` 的非空类。
    pub(crate) fn prev_class_(&self, start: usize) -> Option<usize> {
        if start >= PAGE_CLASSES {
            return None;
        }
        let mask = self.nonempty_ & (u64::MAX >> (u64::BITS as usize - 1 - start));
        if mask == 0 {
            None
        } else {
            Some((u64::BITS - 1 - mask.leading_zeros()) as usize)
        }
    }
}

#[cfg(test)]
mod tests_ {
    use super::*;

    /// 测试目标：尺寸类映射在精确区、分段边界与最大值处都可逆。
    /// Test goal: the size-class mapping is invertible in the exact range and at
    /// segmentation boundaries.
    /// - 手段 / Method: 遍历 1..=MAX_PAGE_CELLS，检查 `class_of_` 落在合法类内，
    ///   且 `class_lower_ <= value <= class_upper_`。
    /// - 判定 / Assertion: 每个值都满足区间约束；边界处的类号与预期一致。
    #[test]
    fn class_mapping_is_consistent() {
        for value in 1..=crate::page_size_::MAX_PAGE_CELLS as CellIndex {
            let class = class_of_(value);
            assert!(class < PAGE_CLASSES);
            assert!(class_lower_(class) <= value, "value={value} class={class}");
            assert!(value <= class_upper_(class), "value={value} class={class}");
        }
        assert_eq!(class_of_(1), 1);
        assert_eq!(class_of_(48), 48);
        assert_eq!(class_of_(49), 49);
        assert_eq!(class_of_(64), 49);
        assert_eq!(class_of_(65), 50);
        assert_eq!(class_of_(128), 50);
        assert_eq!(class_of_(129), 51);
        assert_eq!(
            class_of_(crate::page_size_::MAX_PAGE_CELLS as CellIndex),
            58
        );
        assert_eq!(class_lower_(49), 49);
        assert_eq!(class_upper_(49), 64);
        assert_eq!(class_lower_(50), 65);
        assert_eq!(
            class_upper_(58),
            crate::page_size_::MAX_PAGE_CELLS as CellIndex
        );
    }

    /// 测试目标：非空位图能向两个方向定位最近的类。
    /// Test goal: the non-empty bitmap finds the nearest class in both directions.
    /// - 手段 / Method: 只在类 10、20、30 置位，分别查询向前 / 向后。
    /// - 判定 / Assertion: 命中预期的 10/20/30 或 `None`。
    #[test]
    fn bitmap_finds_next_and_prev_class() {
        let mut index = PageIndex::new_();
        index.set_class_head_(10, 1);
        index.set_class_head_(20, 2);
        index.set_class_head_(30, 3);
        assert_eq!(index.next_class_(0), Some(10));
        assert_eq!(index.next_class_(10), Some(10));
        assert_eq!(index.next_class_(11), Some(20));
        assert_eq!(index.next_class_(21), Some(30));
        assert_eq!(index.next_class_(31), None);
        assert_eq!(index.prev_class_(31), Some(30));
        assert_eq!(index.prev_class_(30), Some(30));
        assert_eq!(index.prev_class_(29), Some(20));
        assert_eq!(index.prev_class_(19), Some(10));
        assert_eq!(index.prev_class_(9), None);
    }

    /// 测试目标：槽位耗尽后返回 `None` 并置位溢出标记，归还后可以继续分配。
    /// Test goal: exhausted slots return `None`, set the overflow flag, and become
    /// allocatable again after a slot is freed.
    /// - 手段 / Method: 连续分配 `PAGE_INDEX_NODES` 个槽位，再分配一次；归还一个槽位
    ///   后再分配一次。
    /// - 判定 / Assertion: 第 N+1 次分配返回 `None` 且 `overflow_()` 为真；归还后
    ///   分配成功。
    #[test]
    fn slot_exhaustion_sets_overflow_() {
        let mut index = PageIndex::new_();
        for _ in 0..PAGE_INDEX_NODES {
            assert!(index.alloc_slot_().is_some());
        }
        assert!(index.alloc_slot_().is_none());
        assert!(index.overflow_());
        index.free_slot_(7);
        assert!(index.alloc_slot_().is_some());
    }

    /// 测试目标：槽位分配与归还可重复使用，且空闲链不会成环。
    /// Test goal: slot allocation and recycling reuse slots without corrupting the free
    /// chain.
    /// - 手段 / Method: 分配两个槽位再依次归还，再分配两次。
    /// - 判定 / Assertion: 槽位号可复用，归还后的槽位 `slot_page_` 为 `None`。
    #[test]
    fn slot_recycling_works() {
        let mut index = PageIndex::new_();
        let a = index.alloc_slot_().expect("有空槽");
        let b = index.alloc_slot_().expect("有空槽");
        assert_ne!(a, b);
        index.free_slot_(a);
        index.free_slot_(b);
        assert_eq!(index.slot_page_(a), None);
        let c = index.alloc_slot_().expect("有空槽");
        let d = index.alloc_slot_().expect("有空槽");
        assert!(c == b || c == a);
        assert!(d == b || d == a);
        assert_ne!(c, d);
    }
}
