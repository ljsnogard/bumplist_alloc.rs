//! Page 头、BlockHeader、页锁与页内块链。
//!
//! # 布局
//!
//! ```text
//! Page base
//! ├── Page { links, lock, state }
//! ├── ... padding 到首个可分配 cell ...
//! ├── BlockHeader cell (order_flags, next_free, reserved)
//! ├── ... 对齐 padding ...
//! ├── user block
//! ├── ...
//! ```
//!
//! Page 内以指针宽度 `P = size_of::<usize>()` 为一个 cell。`PageState.base_` 是首个
//! 可分配 cell 的页内绝对下标（可以大于 `Page::CELLS`，页与页可以不同），`cells_`
//! 是从 `base_` 起可用的 cell 数。普通页的 `base_` 是 `Page::CELLS`；第一页在 Page
//! 头之后还内嵌了 `BumpListCore` 与底层分配器 `A`（见 `init_page_`），因此 `base_`
//! 更大、容量更小。`BlockHeader.order_flags` 的低 15 位是自身 cell
//! 的页内绝对下标，最高位表示该块已经释放；`next_free` 是本块末尾（也就是下一块头）
//! 的 cell 下标。最后一块的 `next_free` 等于 `base_ + used_`，因此扫描时不需要
//! `first_` / `last_`，直接从 `base_` 沿链走到 `base_ + used_` 即可。
//!
//! 分配时块头放在当前 bump 位置，用户数据在块头之后按 `Layout::align()` 对齐；
//! 块头与用户数据之间的 padding 属于本块。若 padding 存在，紧邻用户块之前的
//! padding cell 会写入 locator（最高位置 [`LOCATOR_BIT`]，低 15 位是到块头的 cell
//! 距离），这样 `Allocator::deallocate` / `Box::drop` 仍能从用户指针 O(1) 找到块头。
//! 没有 padding 时，紧邻用户块的 cell 就是块头的 `order_flags`（最高位为 0）。
//!
//! 释放块只设置 `FREE_BIT`，并把本块的 cell 数累加到 `PageState.returned_`；当
//! `returned_ == used_` 时整页已经全部归还。这同时支持不同页使用不同的
//! `base_` / `cells_`。

use core::{
    alloc::Layout,
    cell::UnsafeCell,
    hint::spin_loop,
    mem,
    ptr::NonNull,
    sync::atomic::{AtomicPtr, AtomicU16, Ordering},
};

use crate::{alloc_::BumpListCore, free_list_::FreeListMode, page_size_::MAX_PAGE_CELLS};

pub(crate) type CellIndex = u16;

/// 指针宽度，也是 Page 内一个 cell 的字节数。
pub(crate) const PTR: usize = mem::size_of::<usize>();

/// `order_flags` 的最高位：该块已释放。
pub(crate) const FREE_BIT: CellIndex = 1 << 15;

/// `order_flags` 中保存 cell 下标的低位掩码。
pub(crate) const ORDER_MASK: CellIndex = FREE_BIT - 1;

/// 用户块前有对齐 padding 时，紧邻用户块的 locator cell 的最高位。
///
/// locator 的低 15 位保存“紧邻用户块的 cell 到块头的 cell 距离”。没有 padding 时
/// 该 cell 就是活跃块头的 `order_flags`，最高位为 0，因此可以安全地区分。
pub(crate) const LOCATOR_BIT: CellIndex = 1 << 15;

/// 页内块头。
///
/// 字段布局在 64 位平台占 8 字节、32 位平台占 4 字节；块头位于 cell 边界，但只使用
/// 开头的两个 `u16`。64 位平台利用剩余 4 字节保存两个辅助字段：
///
/// - `prev_cell_`：物理上前一个块头的 cell 下标（`0` 表示没有前驱），用于释放时
///   O(1) 判断前邻块是否空闲并合并；
/// - `free_prev_`：本块在页内空闲链中的前驱（仅空闲块有意义），用于 O(1) 摘链。
///
/// 32 位平台没有保留字节，空闲链退化为单链表（摘链时线性查找前驱），合并时从前驱
/// 方向扫描块链定位前一个块；两者都仍是安全、正确的，只是常数更大。
#[repr(C)]
pub(crate) struct BlockHeader {
    /// 低 15 位：自身 cell 下标；最高位：已释放标记。
    pub(crate) order_flags_: CellIndex,
    /// 本块末尾（下一块头 / bump 末尾）的页内绝对 cell 下标。
    pub(crate) next_free_: CellIndex,
    /// 物理前驱块头 cell 下标；`0` 表示没有前驱（仅 64 位平台）。
    #[cfg(target_pointer_width = "64")]
    pub(crate) prev_cell_: CellIndex,
    /// 页内空闲链前驱（仅空闲块使用，仅 64 位平台）。
    #[cfg(target_pointer_width = "64")]
    pub(crate) free_prev_: CellIndex,
    /// 32 位平台的保留字节（长度为 0）。
    #[cfg(not(target_pointer_width = "64"))]
    _reserved_: [u8; PTR - 4],
}

const _: () = assert!(mem::size_of::<BlockHeader>() == PTR);

/// Page 链表的链接字段；由 `BumpListAlloc` 的链表锁保护。
#[repr(C)]
pub(crate) struct PageLinks {
    pub(crate) prev_: Option<NonNull<Page>>,
    pub(crate) next_: Option<NonNull<Page>>,
}

/// Page 的可变状态；由本页的页锁保护。
///
/// 四个字段都是 `u16`，`repr(C)` 下正好 8 字节，没有内部 padding。
///
/// - `base_` / `cells_` 是页的初始参数：首个可分配 cell 的页内绝对下标，以及从它
///   开始可用的 cell 数；
/// - `used_` 是相对 `base_` 的 bump 偏移（已消耗的 cell 数）；
/// - `returned_` 是相对 `base_` 的已归还 cell 数。
///
/// 整页是否全部归还只需比较 `returned_ == used_`；空页复用后两者都归零。
#[repr(C)]
pub(crate) struct PageState {
    /// 首个可分配 cell 的页内绝对下标。
    pub(crate) base_: CellIndex,
    /// 从 `base_` 起可分配的 cell 数。
    pub(crate) cells_: CellIndex,
    /// 相对 `base_` 的当前 bump 偏移。
    ///
    /// 变体 B 下由申请者用 CAS 推进、由释放者用 CAS 从当前值封印成 [`UNLINKING`]，
    /// 因此是原子量；其它模式仍在页锁内用 Relaxed 读写。
    pub(crate) used_: AtomicU16,
    /// 相对 `base_` 的已归还 cell 数；释放路径用 `fetch_add` 累加。
    pub(crate) returned_: AtomicU16,
}

impl PageState {
    /// 读取 bump 偏移（页锁内普通访问用 Relaxed；变体 B 的快路径显式用 Acquire）。
    #[inline]
    pub(crate) fn used_(&self) -> CellIndex {
        self.used_.load(Ordering::Relaxed)
    }

    /// 写入 bump 偏移（页锁内）。
    #[inline]
    pub(crate) fn set_used_(&self, value: CellIndex) {
        self.used_.store(value, Ordering::Relaxed);
    }

    /// 读取已归还 cell 数。
    #[inline]
    pub(crate) fn returned_(&self) -> CellIndex {
        self.returned_.load(Ordering::Relaxed)
    }

    /// 写入已归还 cell 数（页锁内）。
    #[inline]
    pub(crate) fn set_returned_(&self, value: CellIndex) {
        self.returned_.store(value, Ordering::Relaxed);
    }
}

/// Page 的 free-list 元数据；由本页的页锁保护。
///
/// 四个字段都是 `u16`，正好占一个指针宽度（8 字节），使 Page 头保持指针对齐。
/// 空闲块链按 span 升序排列（64 位平台），因此：
///
/// - `free_head_` 是最小空闲块的块头（页内绝对 cell 下标），`0` 表示空；
/// - `free_max_` 是最大空闲块 span，供页级尺寸类索引与 O(1)「能否放下」快速拒绝；
/// - `bump_prev_` 是最近一次 bump 分配的块头 cell，供新块写入物理前驱（O(1) 合并）；
/// - `index_slot_` 是页级索引槽位号（见 `page_index_`）。
///
/// 空闲链的后继指针复用空闲块自身第二个 cell；前驱指针在 64 位平台写进块头的
/// `free_prev_`，32 位平台退化为单链表。
#[repr(C)]
pub(crate) struct PageFreeList {
    /// 空闲块链头（页内绝对 cell 下标）；`0` 表示空。
    pub(crate) free_head_: CellIndex,
    /// 最大空闲块 span（0 表示没有空闲块）。
    pub(crate) free_max_: CellIndex,
    /// 最近一次 bump 分配的块头 cell（0 表示还没有 bump 块）。
    pub(crate) bump_prev_: CellIndex,
    /// 页级索引槽位号；[`INDEX_NONE`](crate::page_index_::INDEX_NONE) 表示不在索引中。
    pub(crate) index_slot_: CellIndex,
}

/// `prev_cell_` 的未知哨兵：bump 分配的块没有立即写入物理前驱，释放时再扫描确定。
pub(crate) const PREV_UNKNOWN: CellIndex = CellIndex::MAX;

/// `PageState.used_` 的哨兵：页已摘链、在 pending 队列中，禁止预约。
///
/// 只能由持有页锁的一方在**摘链之前**写入；这样快路径在页锁内读到它就会回退慢路径，
/// 不会在已摘链的页上写块头。
pub(crate) const UNLINKING: CellIndex = CellIndex::MAX;

/// `PageState.used_` 的哨兵：最后一块刚归还、等待释放者完成空页清理。
///
/// 它在「释放页锁 → 取链表锁」这段窗口内声明该页归释放者所有：
///
/// - `empty_locked_` 对 `CLEANING` 返回 `false`，于是别的线程（例如 root 变空时清理
///   tail 的线程）不会把它当空页摘链/归还；
/// - 快路径 `try_alloc_locked_` 读到 `CLEANING`（大于 `cells_`）会放弃，回退慢路径。
///
/// 只有释放最后一块的线程会在 `cleanup_empty_page_` 里清除它。哨兵取值大于
/// [`MAX_PAGE_CELLS`](crate::MAX_PAGE_CELLS)，与合法 `used_` 不会冲突。
pub(crate) const CLEANING: CellIndex = CellIndex::MAX - 1;

/// Page 头。
///
/// 字段按大小降序手动布置：`links_`（2 个指针）、`state_`（8 字节）、`free_`
/// （8 字节）、`owner_`（指向非泛型 [`BumpListCore`] 的 owner 指针，低 1 位兼作页锁；
/// 次低位保留为大页标记）。64 位下 40 字节、32 位下 28 字节，分别占 5/7 个 cell。
///
/// `links_` 由 `BumpListCore` 的链表锁保护，`state_` / `free_` 由页锁保护。owner 指针
/// 指向创建本页的 `BumpListCore`；它的最低位一定是 0（Core 至少按指针宽度对齐），因此
/// 用最低位作为页锁标记，不额外占一个锁字段。空页需要摘链 / 归还底层分配器时，
/// `release_page_` 直接调用 `BumpListCore::cleanup_empty_page_`，不需要每个 Page 保存
/// 函数指针。
///
/// Page 本身不对外暴露，只通过稳定的 Page 首地址访问；页内写入从 `NonNull<Page>` 的
/// 原始指针偏移，不依赖 `&Page` 的 provenance。
#[repr(C)]
pub(crate) struct Page {
    links_: UnsafeCell<PageLinks>,
    state_: UnsafeCell<PageState>,
    free_: UnsafeCell<PageFreeList>,
    owner_: AtomicPtr<BumpListCore>,
}

/// owner 指针的最低有效位：页锁占用标记。
const LOCK_BIT: usize = 1;

/// owner 指针的次低位：大页标记；始终保留，只有大页初始化时才置位。
pub(crate) const LARGE_BIT: usize = 1 << 1;

/// 从 owner 指针中剥离所有标记位。
const PAGE_TAG_MASK: usize = LOCK_BIT | LARGE_BIT;

const _: () = assert!(mem::size_of::<PageState>() == 8);
const _: () = assert!(mem::size_of::<PageLinks>() == 2 * PTR);
const _: () = assert!(mem::size_of::<PageFreeList>() == PTR);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(mem::size_of::<Page>() == 5 * PTR);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(mem::size_of::<Page>() == 7 * PTR);

/// 页锁的 RAII guard：最高位之外只用最低位，析构时清掉锁标记。
#[derive(Debug)]
pub(crate) struct PageGuard<'a> {
    owner_: &'a AtomicPtr<BumpListCore>,
}

impl Drop for PageGuard<'_> {
    fn drop(&mut self) {
        let mut current = self.owner_.load(Ordering::Relaxed);
        loop {
            let cleared = current.map_addr(|addr| addr & !LOCK_BIT);
            match self.owner_.compare_exchange_weak(
                current,
                cleared,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Result::Ok(_) => return,
                Result::Err(actual) => current = actual,
            }
        }
    }
}

/// `TreeFit` 的「树外 carve」返回类型：`(用户块首址, 剩余空闲块(块头 cell, span))`。
#[cfg(feature = "tree_index")]
pub(crate) type CarveOutcome = Option<(NonNull<u8>, Option<(CellIndex, CellIndex)>)>;

impl Page {
    /// Page 头占用的 cell 数。
    pub(crate) const CELLS: usize = mem::size_of::<Self>().div_ceil(PTR);

    /// 在刚申请的独占内存上初始化 Page 头。
    ///
    /// # Safety
    ///
    /// `mem` 必须是至少 `page_size` 字节、按 `align_of::<Page>()` 对齐、尚未被写入的
    /// 独占内存块；调用方保证它来自同一个 `BumpListAlloc` 的 backing allocator。
    pub(crate) unsafe fn init_in_place_(
        mem: NonNull<[u8]>,
        owner: NonNull<BumpListCore>,
        first_cell: CellIndex,
    ) -> NonNull<Self> {
        // SAFETY: 由调用方保证 init_in_place_with_tag_ 的契约；普通页不带 kind 标记。
        unsafe { Self::init_in_place_with_tag_(mem, owner, first_cell, 0) }
    }

    /// 与 [`Page::init_in_place_`] 相同，但允许在 owner 指针上附加 kind 标记。
    ///
    /// `tag` 只能是 0 或 `LARGE_BIT`；大页初始化由 `big_page_` 传入
    /// `LARGE_BIT`。
    ///
    /// # Safety
    ///
    /// 同 [`Page::init_in_place_`]；调用方必须在挂链前独占本页。
    pub(crate) unsafe fn init_in_place_with_tag_(
        mem: NonNull<[u8]>,
        owner: NonNull<BumpListCore>,
        first_cell: CellIndex,
        tag: usize,
    ) -> NonNull<Self> {
        let page_cells = mem.len() / PTR;
        let first = first_cell as usize;
        assert!(
            first >= Self::CELLS,
            "first_cell must not overlap the Page header"
        );
        assert!(
            first < page_cells,
            "first_cell must leave at least one cell"
        );
        let cells = page_cells - first;
        assert!(
            cells <= MAX_PAGE_CELLS,
            "allocatable cells exceed MAX_PAGE_CELLS"
        );
        let base = mem.cast::<Self>();
        let owner_ptr = owner.as_ptr();
        debug_assert_eq!(
            owner_ptr.addr() & PAGE_TAG_MASK,
            0,
            "owner 必须按指针宽度对齐"
        );
        debug_assert_eq!(tag & !PAGE_TAG_MASK, 0, "tag 必须是合法的 owner 标记");
        let owner_ptr = owner_ptr.map_addr(|addr| addr | tag);
        // SAFETY: 调用方保证 mem 是足够的、对齐的独占内存；Page 头写在起始处。
        unsafe {
            base.as_ptr().write(Self {
                links_: UnsafeCell::new(PageLinks {
                    prev_: None,
                    next_: None,
                }),
                state_: UnsafeCell::new(PageState {
                    base_: first_cell,
                    cells_: cells as CellIndex,
                    used_: AtomicU16::new(0),
                    returned_: AtomicU16::new(0),
                }),
                free_: UnsafeCell::new(PageFreeList {
                    free_head_: 0,
                    free_max_: 0,
                    bump_prev_: 0,
                    index_slot_: crate::page_index_::INDEX_NONE,
                }),
                owner_: AtomicPtr::new(owner_ptr),
            });
        }
        base
    }

    /// 阻塞式获取页锁。
    pub(crate) fn lock_(&self) -> PageGuard<'_> {
        loop {
            if let Option::Some(guard) = self.try_lock_() {
                return guard;
            }
            spin_loop();
        }
    }

    /// 尝试获取页锁；锁已被占用时返回 [`None`]。
    pub(crate) fn try_lock_(&self) -> Option<PageGuard<'_>> {
        let mut current = self.owner_.load(Ordering::Relaxed);
        loop {
            if current.addr() & LOCK_BIT != 0 {
                return Option::None;
            }
            let tagged = current.map_addr(|addr| addr | LOCK_BIT);
            match self.owner_.compare_exchange_weak(
                current,
                tagged,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Result::Ok(_) => {
                    return Option::Some(PageGuard {
                        owner_: &self.owner_,
                    });
                }
                Result::Err(actual) => current = actual,
            }
        }
    }

    /// owner 指针（去掉页锁与大页标记）。
    pub(crate) fn owner_ptr_(&self) -> NonNull<BumpListCore> {
        let raw = self
            .owner_
            .load(Ordering::Acquire)
            .map_addr(|addr| addr & !PAGE_TAG_MASK);
        // SAFETY: owner 指针在 Page 初始化时写入，永不为空。
        unsafe { NonNull::new_unchecked(raw) }
    }

    /// 读取 Page 链表的 `prev_`。
    ///
    /// # Safety
    ///
    /// 调用方必须持有 `BumpListAlloc` 的链表锁，或能保证没有并发写。
    pub(crate) unsafe fn prev_(&self) -> Option<NonNull<Page>> {
        // SAFETY: 由调用方保证链表锁或独占访问。
        unsafe { (*self.links_.get()).prev_ }
    }

    /// 读取 Page 链表的 `next_`。
    ///
    /// # Safety
    ///
    /// 同 [`Page::prev_`]。
    pub(crate) unsafe fn next_(&self) -> Option<NonNull<Page>> {
        // SAFETY: 由调用方保证链表锁或独占访问。
        unsafe { (*self.links_.get()).next_ }
    }

    /// 改写 Page 链表的 `prev_`。
    ///
    /// # Safety
    ///
    /// 同 [`Page::prev_`]。
    pub(crate) unsafe fn set_prev_(&self, prev: Option<NonNull<Page>>) {
        // SAFETY: 由调用方保证链表锁或独占访问。
        unsafe { (*self.links_.get()).prev_ = prev };
    }

    /// 改写 Page 链表的 `next_`。
    ///
    /// # Safety
    ///
    /// 同 [`Page::prev_`]。
    pub(crate) unsafe fn set_next_(&self, next: Option<NonNull<Page>>) {
        // SAFETY: 由调用方保证链表锁或独占访问。
        unsafe { (*self.links_.get()).next_ = next };
    }

    /// 本页是否为大页（`owner_` 的 [`LARGE_BIT`]）。
    ///
    /// kind 在 `Page` 初始化后不再变化，因此不需要页锁。
    #[inline]
    pub(crate) fn is_large_(&self) -> bool {
        self.owner_.load(Ordering::Acquire).addr() & LARGE_BIT != 0
    }

    /// 在独占初始化阶段把本页登记为“只放一个块”的页。
    ///
    /// 写入块头 `order_flags_ = header_cell`、`next_free_ = header_cell + 1`，并把
    /// `PageState.used_` 设为 1。大页的 `cells_` 由 `init_in_place_with_tag_` 计算为
    /// 1，因此现有 `release_locked_` 会把这次释放视为整页变空。
    ///
    /// # Safety
    ///
    /// 调用方必须独占本页且尚未挂链；`header_cell + 1` 必须落在页内。
    pub(crate) unsafe fn init_single_block_(&self, page: NonNull<Page>, header_cell: CellIndex) {
        let header = Self::header_at_(page, header_cell);
        // SAFETY: 调用方保证 header_cell 落在页内且独占访问。
        unsafe {
            (*header).order_flags_ = header_cell;
            (*header).next_free_ = header_cell + 1;
            #[cfg(target_pointer_width = "64")]
            {
                (*header).prev_cell_ = 0;
                (*header).free_prev_ = 0;
            }
            let state = &mut *self.state_.get();
            debug_assert_eq!(state.base_, header_cell);
            debug_assert_eq!(state.cells_, 1);
            state.set_used_(1);
            let free = &mut *self.free_.get();
            free.free_head_ = 0;
            free.free_max_ = 0;
            free.bump_prev_ = header_cell;
            free.index_slot_ = crate::page_index_::INDEX_NONE;
        }
    }

    /// 取得某个页内绝对 cell 下标处的 BlockHeader 指针。
    ///
    /// # Safety
    ///
    /// `page` 必须是有效的 Page 首指针；`cell` 必须落在页内。
    pub(crate) fn header_at_(page: NonNull<Page>, cell: CellIndex) -> *mut BlockHeader {
        let base = page.cast::<u8>().as_ptr();
        // SAFETY: 由调用方保证 cell 落在页内；page 指针带整页 provenance。
        unsafe { base.add(cell as usize * PTR).cast::<BlockHeader>() }
    }

    /// 取得某个页内绝对 cell 下标处的 `CellIndex`（u16）指针。
    ///
    /// # Safety
    ///
    /// `page` 必须是有效的 Page 首指针；`cell` 必须落在页内。
    pub(crate) unsafe fn cell_at_(page: NonNull<Page>, cell: CellIndex) -> *mut CellIndex {
        let base = page.cast::<u8>().as_ptr();
        // SAFETY: 由调用方保证 cell 落在页内；page 指针带整页 provenance。
        unsafe { base.add(cell as usize * PTR).cast::<CellIndex>() }
    }

    /// 由用户块首址反推所属 Page 与块头 cell 下标。
    ///
    /// 若块头与用户块之间存在对齐 padding，紧邻用户块的 cell 是 locator（最高位
    /// [`LOCATOR_BIT`]，低 15 位是到块头的 cell 距离）；否则该 cell 就是活跃块头的
    /// `order_flags`（最高位为 0）。
    ///
    /// # Safety
    ///
    /// `ptr` 必须指向本页一个仍然活跃的块（块头尚未设置 `FREE_BIT`）。
    pub(crate) unsafe fn locate_block_(ptr: NonNull<u8>) -> (NonNull<Page>, CellIndex) {
        // SAFETY: 调用方保证 ptr 是有效用户块首址，其前一个 cell 可读。
        let cell_addr = unsafe { ptr.as_ptr().sub(PTR) };
        // SAFETY: 同上。
        let tag = unsafe { (cell_addr as *const CellIndex).read() };
        let header_addr = if tag & LOCATOR_BIT != 0 {
            let distance = (tag & ORDER_MASK) as usize;
            // SAFETY: locator 由本页分配时写入，distance 指向本块的块头。
            unsafe { cell_addr.sub(distance * PTR) }
        } else {
            cell_addr
        };
        // SAFETY: header_addr 指向本块的块头。
        let flags = unsafe { (header_addr as *const CellIndex).read() };
        debug_assert_eq!(
            flags & FREE_BIT,
            0,
            "locate_block_ must only be used on a live block"
        );
        let order = flags & ORDER_MASK;
        // SAFETY: order 是块头自身的页内绝对 cell 下标。
        let page_addr = unsafe { header_addr.sub(order as usize * PTR) };
        // SAFETY: Page 首地址非空且落在同一页分配内。
        (
            unsafe { NonNull::new_unchecked(page_addr as *mut Page) },
            order,
        )
    }

    /// 获取页锁后尝试在页内分配。
    ///
    /// 返回用户块首址；空间不足或尺寸为零时返回 [`None`]。本入口按 owner 的
    /// free-list 模式决定是否记录物理前驱；分配热路径应使用
    /// [`Page::try_alloc_locked_tracked_`] 并传入已知的模式，避免重复读 owner。
    #[cfg(test)]
    pub(crate) fn try_alloc_(&self, page: NonNull<Page>, layout: Layout) -> Option<NonNull<u8>> {
        // SAFETY: owner 在 Page 生命周期内稳定且指向存活的 Core。
        let track_prev = unsafe { self.owner_ptr_().as_ref() }
            .free_list_mode_()
            .uses_free_chain();
        let _guard = self.lock_();
        // SAFETY: 当前线程持有页锁。
        unsafe { self.try_alloc_locked_tracked_(page, layout, track_prev) }
    }

    /// 获取页锁后尝试在页内分配，并显式指定是否记录物理前驱。
    pub(crate) fn try_alloc_tracked_(
        &self,
        page: NonNull<Page>,
        layout: Layout,
        track_prev: bool,
    ) -> Option<NonNull<u8>> {
        let _guard = self.lock_();
        // SAFETY: 当前线程持有页锁。
        unsafe { self.try_alloc_locked_tracked_(page, layout, track_prev) }
    }

    /// 在已持有页锁的前提下尝试分配（关闭 / 树索引模式，不记录物理前驱）。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，且 `page` 是有效的 Page 首指针。
    pub(crate) unsafe fn try_alloc_locked_(
        &self,
        page: NonNull<Page>,
        layout: Layout,
    ) -> Option<NonNull<u8>> {
        // SAFETY: 由调用方保证页锁与 page 有效性；`TRACK = false` 在编译期消去前驱写入。
        unsafe { self.try_alloc_locked_impl_::<false>(page, layout) }
    }

    /// 在已持有页锁的前提下尝试分配，并按 `track_prev` 记录物理前驱。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，且 `page` 是有效的 Page 首指针。
    pub(crate) unsafe fn try_alloc_locked_tracked_(
        &self,
        page: NonNull<Page>,
        layout: Layout,
        track_prev: bool,
    ) -> Option<NonNull<u8>> {
        if track_prev {
            // SAFETY: 由调用方保证页锁与 page 有效性。
            unsafe { self.try_alloc_locked_impl_::<true>(page, layout) }
        } else {
            // SAFETY: 由调用方保证页锁与 page 有效性。
            unsafe { self.try_alloc_locked_impl_::<false>(page, layout) }
        }
    }

    /// 计算 bump 分配在新块头处的几何 `(块头 cell, user_off, 新块尾 cell)`。
    ///
    /// 只做对齐与边界计算，不写内存。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁；`page` 有效，`base_cell + cells <= MAX_PAGE_CELLS`。
    #[inline]
    pub(crate) unsafe fn bump_geometry_(
        page: NonNull<Page>,
        base_cell: usize,
        cells: usize,
        used: usize,
        layout: Layout,
    ) -> Option<(usize, usize, usize)> {
        let header_cell = base_cell.checked_add(used)?;
        if header_cell >= MAX_PAGE_CELLS {
            return Option::None;
        }
        let base_addr = page.cast::<u8>().as_ptr() as usize;
        let header_start = base_addr.checked_add(header_cell.checked_add(1)?.checked_mul(PTR)?)?;
        let align = layout.align().max(PTR);
        let user_addr = align_up_(header_start, align)?;
        let user_off = user_addr.checked_sub(base_addr)?;
        if !user_off.is_multiple_of(PTR) {
            return Option::None;
        }
        let user_cell = user_off / PTR;
        if user_cell < header_cell + 1 {
            return Option::None;
        }
        let data_cells = layout.size().div_ceil(PTR);
        let end_cell = user_cell.checked_add(data_cells)?;
        let page_end = base_cell.checked_add(cells)?;
        if end_cell > page_end || end_cell > MAX_PAGE_CELLS {
            return Option::None;
        }
        Option::Some((header_cell, user_off, end_cell))
    }

    /// [`Page::try_alloc_locked_`] 的实现；`TRACK` 是编译期常量，关闭路径没有额外写入。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，且 `page` 是有效的 Page 首指针。
    unsafe fn try_alloc_locked_impl_<const TRACK: bool>(
        &self,
        page: NonNull<Page>,
        layout: Layout,
    ) -> Option<NonNull<u8>> {
        if layout.size() == 0 {
            return None;
        }
        // SAFETY: 调用方持有页锁，state_ 的访问是独占的。
        let state = unsafe { &mut *self.state_.get() };

        let base_cell = state.base_ as usize;
        let cells = state.cells_ as usize;
        let used = state.used_() as usize;
        if used >= cells {
            return None;
        }
        // SAFETY: 调用方持有页锁；page 有效，几何只读不写。
        let (header_cell, user_off, end_cell) =
            unsafe { Self::bump_geometry_(page, base_cell, cells, used, layout)? };
        let user_cell = user_off / PTR;
        let base_ptr = page.cast::<u8>().as_ptr();

        let header_off = header_cell.checked_mul(PTR)?;
        // SAFETY: header_off 已校验落在页内；从页首指针偏移保留页内 provenance，且
        // 本线程持有页锁。
        let header = unsafe { base_ptr.add(header_off).cast::<BlockHeader>() };
        // SAFETY: header 落在页内，且本线程持有页锁。
        unsafe {
            (*header).order_flags_ = header_cell as CellIndex;
            (*header).next_free_ = end_cell as CellIndex;
            #[cfg(target_pointer_width = "64")]
            if TRACK {
                // bump 块在物理上紧接上一个 bump 块，`bump_prev_` 记录其块头。
                (*header).prev_cell_ = (*self.free_.get()).bump_prev_;
                (*header).free_prev_ = 0;
            }
        }
        if TRACK {
            // SAFETY: 持有页锁；free_ 与 state_ 是不同的 UnsafeCell。
            unsafe {
                (*self.free_.get()).bump_prev_ = header_cell as CellIndex;
            }
        }

        if user_cell > header_cell + 1 {
            // 块头与用户块之间有 padding：在紧邻用户块的 cell 写入 locator，
            // 供 deallocate 从用户指针反推块头。
            let distance = (user_cell - 1 - header_cell) as CellIndex;
            debug_assert!(distance < ORDER_MASK);
            let locator_cell = user_cell.checked_sub(1)?;
            let locator_off = locator_cell.checked_mul(PTR)?;
            // SAFETY: locator_off 落在本块 padding 内，且持有页锁。
            let locator = unsafe { base_ptr.add(locator_off).cast::<CellIndex>() };
            // SAFETY: 同上。
            unsafe { locator.write(LOCATOR_BIT | distance) };
        }

        state.set_used_((end_cell - base_cell) as CellIndex);

        // SAFETY: user_off 已校验落在页内，user_addr 非零；从页首偏移保留 provenance。
        Some(unsafe { NonNull::new_unchecked(base_ptr.add(user_off)) })
    }

    /// 本页当前的空闲 cell 数（`PageState.returned_`）。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁。
    pub(crate) unsafe fn returned_locked_(&self) -> CellIndex {
        // SAFETY: 由调用方保证页锁。
        let state = unsafe { &*self.state_.get() };
        state.returned_()
    }

    /// 本页最大空闲块 span；没有空闲块时为 0。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁。
    pub(crate) unsafe fn free_max_locked_(&self) -> CellIndex {
        // SAFETY: 由调用方保证页锁。
        unsafe { (*self.free_.get()).free_max_ }
    }

    /// 本页是否有空闲块；`false` 表示满页（不再参与索引与扫描）。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁。
    pub(crate) unsafe fn has_free_locked_(&self) -> bool {
        // SAFETY: 由调用方保证页锁。
        unsafe { (*self.free_.get()).free_head_ != 0 }
    }

    /// 本页块链的 `(base_, used_)` 边界（页内绝对 cell 下标）。
    ///
    /// 供 `TreeFit` 重建索引时从 `base_` 沿 `next_free_` 走到 `base_ + used_` 扫描块链。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁。
    #[cfg(feature = "tree_index")]
    pub(crate) unsafe fn chain_bounds_locked_(&self) -> (CellIndex, CellIndex) {
        // SAFETY: 由调用方保证页锁。
        let state = unsafe { &*self.state_.get() };
        (state.base_, state.used_())
    }

    /// 本页空闲链中是否存在能容纳 `layout` 的空闲块。
    ///
    /// 由于 `free_max_` 是「单个空闲块最大 span」，而
    /// [`needed_span_`] 是任何满足 `span >= need` 的块都必然放得下的安全上界，
    /// 这里可以 O(1) 判断；满页（没有空闲链头）直接拒绝。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁。
    pub(crate) unsafe fn free_list_fits_locked_(&self, layout: Layout) -> bool {
        // SAFETY: 由调用方保证页锁。
        let free = unsafe { &*self.free_.get() };
        free.free_head_ != 0 && free.free_max_ >= needed_span_(layout)
    }

    /// 在已持有页锁的前提下，从本页空闲链挑一个块并计算几何。
    ///
    /// 返回 `(块头, 块尾, user_off, 新块尾)`。`sorted_best_fit` 为真时链按 span
    /// 升序，第一个可容纳块即 best-fit；为假时用 `prefer_block` 遍历整条链。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，且 `page` 是有效的 Page 首指针。
    #[inline]
    unsafe fn select_free_block_locked_(
        &self,
        page: NonNull<Page>,
        layout: Layout,
        prefer_block: fn(u16, u16) -> bool,
        sorted_best_fit: bool,
    ) -> Option<(CellIndex, CellIndex, usize, CellIndex)> {
        let need = needed_span_(layout);
        // SAFETY: 调用方持有页锁。
        let mut head = unsafe { (*self.free_.get()).free_head_ };
        let mut best: Option<(CellIndex, CellIndex, usize, CellIndex)> = None;
        let mut best_span: CellIndex = 0;
        while head != 0 {
            // SAFETY: head 是页内空闲块块头；持有页锁。
            if let Option::Some((end, user_off, new_end, span)) =
                unsafe { Self::free_block_geometry_(page, head, need, layout) }
            {
                let take = sorted_best_fit || best.is_none() || prefer_block(span, best_span);
                if take {
                    best = Option::Some((head, end, user_off, new_end));
                    best_span = span;
                    if sorted_best_fit {
                        break;
                    }
                }
            }
            // SAFETY: 读空闲链后继。
            head = unsafe { Self::free_next_locked_(page, head) };
        }
        best
    }

    /// 计算空闲块 `head` 放下 `layout` 的几何；放不下时返回 [`None`]。
    ///
    /// 返回 `(块尾, user_off, 新块尾, span)`。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁；`head` 是页内空闲块块头。
    #[inline]
    unsafe fn free_block_geometry_(
        page: NonNull<Page>,
        head: CellIndex,
        need: CellIndex,
        layout: Layout,
    ) -> Option<(CellIndex, usize, CellIndex, CellIndex)> {
        // SAFETY: head 是空闲块块头；持有页锁。
        let end = unsafe { (*Self::header_at_(page, head)).next_free_ };
        let span = end.saturating_sub(head);
        if span < need {
            return Option::None;
        }
        // SAFETY: 纯布局计算，不写内存。
        let (user_off, new_end) = unsafe { Self::layout_in_block_(page, head, end, layout) }?;
        Option::Some((end, user_off, new_end, span))
    }

    /// 摘链、提交新块、拆分剩余块并维护 `returned_` / `bump_prev_`。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁；几何来自同一页上成功的 [`Page::select_free_block_locked_`]。
    unsafe fn commit_free_alloc_locked_(
        &self,
        page: NonNull<Page>,
        best_head: CellIndex,
        best_end: CellIndex,
        user_off: usize,
        new_end: CellIndex,
    ) {
        // SAFETY: best_head 是空闲链上的块头；持有页锁。
        unsafe { self.remove_free_locked_(page, best_head) };

        #[cfg(target_pointer_width = "64")]
        let prev_cell = unsafe { (*Self::header_at_(page, best_head)).prev_cell_ };
        #[cfg(not(target_pointer_width = "64"))]
        let prev_cell = 0;
        // SAFETY: 几何已由 layout_in_block_ 校验；持有页锁。
        unsafe { Self::commit_block_(page, best_head, user_off, new_end, prev_cell) };

        let has_remainder = best_end.saturating_sub(new_end) >= 2;
        let consumed = if has_remainder {
            // SAFETY: 持有页锁；剩块几何已校验。
            unsafe { self.split_free_remainder_locked_(page, best_head, new_end, best_end) }
        } else {
            // 剩余 < 2 cell，无法构成空闲块：并入新块，把新块末尾扩展到 best_end。
            // SAFETY: best_head 落在页内；持有页锁。
            unsafe { (*Self::header_at_(page, best_head)).next_free_ = best_end };
            best_end.saturating_sub(best_head)
        };

        // SAFETY: 调用方持有页锁。
        let state = unsafe { &mut *self.state_.get() };
        state.set_returned_(state.returned_().saturating_sub(consumed));
        // 若被分配的块原本一直延伸到 bump 高水位，更新“最后一块”的块头：有剩余时是
        // 剩余块，否则是新分配的活跃块。否则下一次 bump 会写入错误的前驱。
        if best_end as usize == state.base_ as usize + state.used_() as usize {
            // SAFETY: 持有页锁。
            let free = unsafe { &mut *self.free_.get() };
            free.bump_prev_ = if has_remainder { new_end } else { best_head };
        }
    }

    /// 把 `[new_end, best_end)` 写成新的空闲块并按 span 顺序入链。
    ///
    /// 返回值是本次分配消耗的 cell 数（`new_end - best_head`）。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁；`best_head < new_end < best_end` 且 `best_end - new_end >= 2`。
    unsafe fn split_free_remainder_locked_(
        &self,
        page: NonNull<Page>,
        best_head: CellIndex,
        new_end: CellIndex,
        best_end: CellIndex,
    ) -> CellIndex {
        // SAFETY: new_end / best_end 落在页内；持有页锁。
        unsafe {
            let rem = Self::header_at_(page, new_end);
            (*rem).order_flags_ = new_end | FREE_BIT;
            (*rem).next_free_ = best_end;
            #[cfg(target_pointer_width = "64")]
            {
                (*rem).prev_cell_ = best_head;
                (*rem).free_prev_ = 0;
            }
        }
        // SAFETY: new_end / best_end 落在页内且 span >= 2。
        unsafe { self.insert_free_locked_(page, new_end, best_end - new_end) };
        new_end.saturating_sub(best_head)
    }

    /// 在已持有页锁的前提下，从本页空闲链分配一个块（含拆分）。
    ///
    /// `sorted_best_fit` 为真时（页级索引模式），空闲链按 span 升序排列，从链头找到
    /// 第一个能放下的块即为 best-fit；为假时（自定义 `PerPage` 策略）用
    /// `prefer_block` 遍历整条链选块。
    ///
    /// 摘链后若剩余 >= 2 cell，则拆分成新的空闲块按序重新入链；否则把剩余并入新块。
    /// `returned_` 相应扣减被占用的 cell 数，`free_max_` 由
    /// [`Page::remove_free_locked_`] / [`Page::insert_free_locked_`] 维护。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，且 `page` 是有效的 Page 首指针。
    pub(crate) unsafe fn try_alloc_free_locked_(
        &self,
        page: NonNull<Page>,
        layout: Layout,
        prefer_block: fn(u16, u16) -> bool,
        sorted_best_fit: bool,
    ) -> Option<NonNull<u8>> {
        if layout.size() == 0 {
            return Option::None;
        }
        // SAFETY: 调用方持有页锁；`page` 有效。
        let (best_head, best_end, user_off, new_end) =
            unsafe { self.select_free_block_locked_(page, layout, prefer_block, sorted_best_fit) }?;
        // SAFETY: 几何来自同一页上的成功选择；持有页锁。
        unsafe { self.commit_free_alloc_locked_(page, best_head, best_end, user_off, new_end) };
        let base_ptr = page.cast::<u8>().as_ptr();
        // SAFETY: user_off 已校验落在页内；从页首偏移保留 provenance。
        Some(unsafe { NonNull::new_unchecked(base_ptr.add(user_off)) })
    }

    /// 在已持有页锁的前提下，从指定空闲块（`header_cell`）分配一个块（含拆分）。
    ///
    /// 这是 `TreeFit` 策略用的「树外 carve」：调用方已经从全局 B 树里选中了块，这里
    /// 不再扫描页内空闲链，直接在该块内放置新块；剩余 >= 2 cell 拆成新空闲块（写块头
    /// 并置 `FREE_BIT`），否则并入新块。返回 `(用户块首址, 剩余空闲块(块头 cell, span))`，
    /// 剩余为 `None` 表示被并入。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，且 `header_cell` 是页内一个仍空闲的块头。
    #[cfg(feature = "tree_index")]
    pub(crate) unsafe fn carve_block_locked_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
        layout: Layout,
    ) -> CarveOutcome {
        if layout.size() == 0 {
            return None;
        }
        // SAFETY: 持有页锁；header_cell 是空闲块块头。
        let end = unsafe { (*Self::header_at_(page, header_cell)).next_free_ };
        let span = end.saturating_sub(header_cell);
        // SAFETY: 纯布局计算。
        let (user_off, new_end) =
            unsafe { Self::layout_in_block_(page, header_cell, end, layout) }?;
        #[cfg(target_pointer_width = "64")]
        let prev_cell = unsafe { (*Self::header_at_(page, header_cell)).prev_cell_ };
        #[cfg(not(target_pointer_width = "64"))]
        let prev_cell = 0;
        // SAFETY: 几何已校验；持有页锁。
        unsafe { Self::commit_block_(page, header_cell, user_off, new_end, prev_cell) };

        // SAFETY: 持有页锁；几何已校验。
        let remainder = unsafe { self.finish_carve_locked_(page, header_cell, end, new_end, span) };

        let base_ptr = page.cast::<u8>().as_ptr();
        // SAFETY: user_off 已校验落在页内；从页首偏移保留 provenance。
        Some((
            unsafe { NonNull::new_unchecked(base_ptr.add(user_off)) },
            remainder,
        ))
    }

    /// 更新 carve 后的剩余块、`returned_` 与 `bump_prev_`。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁；`header_cell < new_end <= end` 且几何来自同一页。
    #[cfg(feature = "tree_index")]
    unsafe fn finish_carve_locked_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
        end: CellIndex,
        new_end: CellIndex,
        span: CellIndex,
    ) -> Option<(CellIndex, CellIndex)> {
        let has_remainder = end.saturating_sub(new_end) >= 2;
        // SAFETY: 由调用方保证页锁。
        let state = unsafe { &mut *self.state_.get() };
        let remainder = if has_remainder {
            // 剩余拆成新空闲块 [new_end, end)，写块头并置 FREE_BIT。
            // SAFETY: new_end / end 落在页内；持有页锁。
            unsafe {
                let rem = Self::header_at_(page, new_end);
                (*rem).order_flags_ = new_end | FREE_BIT;
                (*rem).next_free_ = end;
                #[cfg(target_pointer_width = "64")]
                {
                    (*rem).prev_cell_ = header_cell;
                    (*rem).free_prev_ = 0;
                }
            }
            state.set_returned_(
                state
                    .returned_()
                    .saturating_sub(new_end.saturating_sub(header_cell)),
            );
            Option::Some((new_end, end.saturating_sub(new_end)))
        } else {
            // 剩余 < 2 cell：并入新块，把新块末尾扩展到 end。
            // SAFETY: header_cell 落在页内；持有页锁。
            unsafe { (*Self::header_at_(page, header_cell)).next_free_ = end };
            state.set_returned_(state.returned_().saturating_sub(span));
            Option::None
        };
        // 若空闲块延伸到 bump 高水位，更新最后一块的块头（有剩余时是剩余块）。
        if end as usize == state.base_ as usize + state.used_() as usize {
            // SAFETY: 持有页锁。
            let free = unsafe { &mut *self.free_.get() };
            free.bump_prev_ = if has_remainder { new_end } else { header_cell };
        }
        remainder
    }

    /// 读取空闲块在空闲链中的后继（存放在块头后一个 cell）。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁；`header_cell` 是页内空闲块块头（span >= 2）。
    unsafe fn free_next_locked_(page: NonNull<Page>, header_cell: CellIndex) -> CellIndex {
        // SAFETY: header_cell + 1 落在该空闲块内。
        unsafe { *Self::cell_at_(page, header_cell + 1) }
    }

    /// 写入空闲块在空闲链中的后继。
    ///
    /// # Safety
    ///
    /// 同 [`Page::free_next_locked_`]。
    unsafe fn set_free_next_locked_(page: NonNull<Page>, header_cell: CellIndex, next: CellIndex) {
        // SAFETY: header_cell + 1 落在该空闲块内。
        unsafe { (*Self::cell_at_(page, header_cell + 1)) = next };
    }

    /// 计算在 `[header_cell, limit_cell)` 内放置一个块所需的几何 `(user_off, end_cell)`。
    ///
    /// 只做计算与边界检查，不写内存。
    ///
    /// # Safety
    ///
    /// `page` 是有效的 Page 首指针；`header_cell` / `limit_cell` 都落在页内且
    /// `header_cell < limit_cell`。
    pub(crate) unsafe fn layout_in_block_(
        page: NonNull<Page>,
        header_cell: CellIndex,
        limit_cell: CellIndex,
        layout: Layout,
    ) -> Option<(usize, CellIndex)> {
        let base_ptr = page.cast::<u8>().as_ptr();
        let base_addr = base_ptr as usize;
        let header_start =
            base_addr.checked_add((header_cell as usize).checked_add(1)?.checked_mul(PTR)?)?;
        let align = layout.align().max(PTR);
        let user_addr = align_up_(header_start, align)?;
        let user_off = user_addr.checked_sub(base_addr)?;
        if !user_off.is_multiple_of(PTR) {
            return None;
        }
        let user_cell = user_off / PTR;
        if user_cell < header_cell as usize + 1 {
            return None;
        }
        let data_cells = layout.size().div_ceil(PTR);
        let end_cell = user_cell.checked_add(data_cells)?;
        if end_cell > limit_cell as usize || end_cell > MAX_PAGE_CELLS {
            return None;
        }
        Some((user_off, end_cell as CellIndex))
    }

    /// 把 [`Page::layout_in_block_`] 计算好的几何写入块头（order + next_free + prev）与
    /// locator。
    ///
    /// # Safety
    ///
    /// `(header_cell, user_off, end_cell)` 必须来自同一页上成功的
    /// [`Page::layout_in_block_`]，且调用方持有页锁。
    pub(crate) unsafe fn commit_block_(
        page: NonNull<Page>,
        header_cell: CellIndex,
        user_off: usize,
        end_cell: CellIndex,
        prev_cell: CellIndex,
    ) {
        let base_ptr = page.cast::<u8>().as_ptr();
        // SAFETY: 几何已由 layout_in_block_ 校验，header_off 不会溢出。
        let header_off = (header_cell as usize) * PTR;
        let header = unsafe { base_ptr.add(header_off).cast::<BlockHeader>() };
        // SAFETY: header 落在页内；持有页锁。
        unsafe {
            (*header).order_flags_ = header_cell;
            (*header).next_free_ = end_cell;
            #[cfg(target_pointer_width = "64")]
            {
                (*header).prev_cell_ = prev_cell;
                (*header).free_prev_ = 0;
            }
        }
        let user_cell = user_off / PTR;
        if user_cell > header_cell as usize + 1 {
            // 块头与用户块之间有 padding：写 locator，供 deallocate 反推块头。
            let distance = (user_cell - 1 - header_cell as usize) as CellIndex;
            debug_assert!(distance < ORDER_MASK);
            let locator_cell = user_cell - 1;
            let locator_off = locator_cell * PTR;
            // SAFETY: locator 落在本块 padding 内；持有页锁。
            let locator = unsafe { base_ptr.add(locator_off).cast::<CellIndex>() };
            // SAFETY: 同上。
            unsafe { locator.write(LOCATOR_BIT | distance) };
        }
    }

    /// 读取空闲块的 span。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁，且 `header_cell` 是页内一个有效块头。
    unsafe fn free_span_locked_(page: NonNull<Page>, header_cell: CellIndex) -> CellIndex {
        // SAFETY: header_cell 是页内块头；持有页锁。
        let end = unsafe { (*Self::header_at_(page, header_cell)).next_free_ };
        end.saturating_sub(header_cell)
    }

    /// 把 `[header_cell, header_cell + span)` 插入页内空闲链。
    ///
    /// 64 位平台维护按 span 升序的双向链表（`free_prev_` 在块头，后继在块头后一个
    /// cell），因此摘链 O(1)、best-fit 取链头方向第一个可容纳块；32 位平台退化为
    /// 链头插入的单链表，`free_max_` 取所有块的最大值。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁；`header_cell` 是页内空闲块块头，`span >= 2` 且块头/链指针
    /// 都已写好。
    unsafe fn insert_free_locked_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
        span: CellIndex,
    ) {
        debug_assert!(span >= 2, "空闲块至少要有 header + 1 个数据 cell");
        // SAFETY: 调用方持有页锁；free_ 由页锁保护。
        let free = unsafe { &mut *self.free_.get() };
        #[cfg(target_pointer_width = "64")]
        {
            let mut cur = free.free_head_;
            let mut prev: CellIndex = 0;
            while cur != 0 {
                // SAFETY: cur 是空闲链上的块头。
                let cur_span = unsafe { Self::free_span_locked_(page, cur) };
                if cur_span >= span {
                    break;
                }
                prev = cur;
                // SAFETY: cur 是空闲链上的块头。
                cur = unsafe { Self::free_next_locked_(page, cur) };
            }
            // SAFETY: header_cell 是空闲块块头；链指针写入块内。
            unsafe {
                Self::set_free_next_locked_(page, header_cell, cur);
                (*Self::header_at_(page, header_cell)).free_prev_ = prev;
                if cur != 0 {
                    (*Self::header_at_(page, cur)).free_prev_ = header_cell;
                }
            }
            if prev == 0 {
                free.free_head_ = header_cell;
            } else {
                // SAFETY: prev 是空闲链上的前驱。
                unsafe { Self::set_free_next_locked_(page, prev, header_cell) };
            }
            // 链表升序，新块在链尾时 span 才是新的最大值。
            free.free_max_ = free.free_max_.max(span);
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            let old_head = free.free_head_;
            // SAFETY: 头部插入；后继写在块头后一个 cell。
            unsafe { Self::set_free_next_locked_(page, header_cell, old_head) };
            free.free_head_ = header_cell;
            free.free_max_ = free.free_max_.max(span);
        }
    }

    /// 从页内空闲链摘除 `header_cell`。
    ///
    /// 64 位平台用块头的 `free_prev_` O(1) 摘链并维护 `free_max_`；32 位平台线性
    /// 查找前驱，摘到最大块时重新扫描链求最大值。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁；`header_cell` 必须在空闲链上且 `span >= 2`。
    #[inline]
    unsafe fn remove_free_locked_(&self, page: NonNull<Page>, header_cell: CellIndex) {
        #[cfg(target_pointer_width = "64")]
        // SAFETY: 调用方持有页锁，header_cell 在空闲链上。
        unsafe {
            self.remove_free_locked_64_(page, header_cell)
        }
        #[cfg(not(target_pointer_width = "64"))]
        // SAFETY: 调用方持有页锁，header_cell 在空闲链上。
        unsafe {
            self.remove_free_locked_32_(page, header_cell)
        }
    }

    /// 64 位平台的双向空闲链摘除。
    ///
    /// # Safety
    ///
    /// 同 [`Page::remove_free_locked_`]。
    #[cfg(target_pointer_width = "64")]
    unsafe fn remove_free_locked_64_(&self, page: NonNull<Page>, header_cell: CellIndex) {
        // SAFETY: 调用方持有页锁；free_ 由页锁保护。
        let free = unsafe { &mut *self.free_.get() };
        // SAFETY: header_cell 是空闲块块头。
        let (prev, next) = unsafe {
            (
                (*Self::header_at_(page, header_cell)).free_prev_,
                Self::free_next_locked_(page, header_cell),
            )
        };
        if prev == 0 {
            free.free_head_ = next;
        } else {
            // SAFETY: prev 是空闲链上的前驱。
            unsafe { Self::set_free_next_locked_(page, prev, next) };
        }
        if next != 0 {
            // SAFETY: next 是空闲链上的后继。
            unsafe { (*Self::header_at_(page, next)).free_prev_ = prev };
        }
        // 摘除链尾才可能改变最大值；升序链的新链尾是 prev。
        if next == 0 {
            free.free_max_ = if prev == 0 {
                0
            } else {
                // SAFETY: prev 是新的链尾。
                unsafe { Self::free_span_locked_(page, prev) }
            };
        }
        // SAFETY: 清空摘除块的链指针，避免误用。
        unsafe {
            (*Self::header_at_(page, header_cell)).free_prev_ = 0;
            Self::set_free_next_locked_(page, header_cell, 0);
        }
    }

    /// 32 位平台的单链表摘除：线性查找前驱，并重新扫描求最大 span。
    ///
    /// # Safety
    ///
    /// 同 [`Page::remove_free_locked_`]。
    #[cfg(not(target_pointer_width = "64"))]
    unsafe fn remove_free_locked_32_(&self, page: NonNull<Page>, header_cell: CellIndex) {
        // SAFETY: 调用方持有页锁；free_ 由页锁保护。
        let free = unsafe { &mut *self.free_.get() };
        let mut cur = free.free_head_;
        let mut prev: CellIndex = 0;
        while cur != 0 && cur != header_cell {
            prev = cur;
            // SAFETY: cur 是空闲链上的块头。
            cur = unsafe { Self::free_next_locked_(page, cur) };
        }
        debug_assert_eq!(cur, header_cell, "free block must be on the page chain");
        if prev == 0 {
            // SAFETY: header_cell 是链头。
            free.free_head_ = unsafe { Self::free_next_locked_(page, header_cell) };
        } else {
            // SAFETY: prev 是前驱，header_cell 是后继位置。
            let next = unsafe { Self::free_next_locked_(page, header_cell) };
            unsafe { Self::set_free_next_locked_(page, prev, next) };
        }
        // SAFETY: 清空摘除块的后继。
        unsafe { Self::set_free_next_locked_(page, header_cell, 0) };
        // 单链表没有前驱，重新扫描求最大 span。
        let mut max_span = 0;
        let mut cursor = free.free_head_;
        while cursor != 0 {
            // SAFETY: cursor 是空闲链上的块头。
            max_span = max_span.max(unsafe { Self::free_span_locked_(page, cursor) });
            // SAFETY: cursor 是空闲链上的块头。
            cursor = unsafe { Self::free_next_locked_(page, cursor) };
        }
        free.free_max_ = max_span;
    }

    /// 物理前驱块头 cell（仅用于合并）；没有前驱时返回 [`None`]。
    ///
    /// 64 位平台直接读块头的 `prev_cell_`；32 位平台没有保留字节，从 `base_` 沿块链
    /// 扫描到 `header_cell` 的前一个块。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁；`header_cell` 是页内有效块头。
    unsafe fn prev_header_locked_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
    ) -> Option<CellIndex> {
        #[cfg(target_pointer_width = "64")]
        // SAFETY: header_cell 是页内有效块头。
        let known = unsafe { (*Self::header_at_(page, header_cell)).prev_cell_ };
        #[cfg(not(target_pointer_width = "64"))]
        let known = PREV_UNKNOWN;

        if known != PREV_UNKNOWN {
            return if known == 0 { None } else { Some(known) };
        }

        // 未知前驱（bump 块或 32 位平台）：从 base_ 沿块链扫描到 header_cell。
        // SAFETY: 持有页锁。
        let state = unsafe { &*self.state_.get() };
        let base = state.base_;
        if header_cell <= base {
            return None;
        }
        let mut cell = base;
        let mut prev = None;
        let limit = base.saturating_add(state.used_());
        while cell < header_cell {
            // SAFETY: cell 在块链上。
            let next = unsafe { (*Self::header_at_(page, cell)).next_free_ };
            if next <= cell || next > limit {
                return None;
            }
            prev = Some(cell);
            cell = next;
        }
        if cell == header_cell { prev } else { None }
    }

    /// 归还一个块；返回该页是否刚刚变为空页。
    ///
    /// 它是关联函数而不是 `&self` 方法：页刚变空时会经 owner 回调把「空页回收」升级给
    /// [`BumpListAlloc`]，清理可能释放 Page 本身。所有 `&Page` 借用都只活在取页锁 /
    /// 读取 owner 的短作用域内，调用清理前已经结束，避免在已释放页上保留引用。
    pub(crate) fn release_page_(page: NonNull<Page>, header_cell: CellIndex) -> bool {
        // 先读 owner → Core 的 free-list 开关：决定释放路径是否把块压入空闲链。
        // SAFETY: `page` 是有效的 Page 首指针；块仍活跃，页不会被释放，owner 指向仍然
        // 存活的 Core（Page 由它创建且尚未被回收）。
        let (mode, owner, cleanup_mark, cas_bump) = {
            let page_ref = unsafe { page.as_ref() };
            // SAFETY: owner 在 Page 生命周期内稳定且指向存活的 Core。
            let owner = page_ref.owner_ptr_();
            // SAFETY: owner 在 Page 生命周期内稳定且指向存活的 Core。
            let owner_ref = unsafe { owner.as_ref() };
            let mode = owner_ref.free_list_mode_();
            // 默认 `NoFreeList`（且未开大页）走 `used_` 原子 CAS 路径：
            // 分配快路径不取页锁，释放路径持页锁串行化。
            let cas_bump = owner_ref.lock_free_bump_enabled_();
            // 大页有自己的单块回收路径，不走「放页锁 → 取链表锁」的两段式清理，
            // 因此不在这里打 CLEANING（它也不会被 cleanup_empty_page_ 清除）。
            (
                mode,
                owner,
                !owner_ref.big_page_enabled_() && !cas_bump,
                cas_bump,
            )
        };
        if mode.indexed() {
            // 页级索引模式：索引更新必须与页内元数据变更一起在链表锁内完成。
            // SAFETY: owner 仍存活；释放路径内部自行处理锁与空页升级。
            return unsafe { owner.as_ref().release_indexed_page_(page, header_cell) };
        }
        if cas_bump {
            // CAS 路径的释放：页锁只串行化「置空闲位 + 累加 returned_ + 封印」。
            // 分配快路径不取页锁，页内状态是原子的；页锁的作用是避免「最后一个释放者
            // 封印并清理后，另一个仍在释放函数里的线程访问已归还的 Page」。
            // SAFETY: owner 仍存活；块仍活跃。
            let page_ref = unsafe { page.as_ref() };
            let guard = page_ref.lock_();
            let became_empty = unsafe { page_ref.release_atomic_(page, header_cell) }.0;
            drop(guard);
            if became_empty {
                // SAFETY: 页已封印、没有存活块；清理只动链表与 pending。
                unsafe { owner.as_ref() }.cleanup_empty_page_atomic_(page);
            }
            return became_empty;
        }
        let (became_empty, span) = {
            // SAFETY: `page` 是有效的 Page 首指针；页锁在释放块期间防止并发分配。
            let page_ref = unsafe { page.as_ref() };
            let guard = page_ref.lock_();
            // SAFETY: 持有页锁，page 有效。关闭 / 树模式走不合并的旧快路径，
            // `PerPage` 走合并 + 空闲链路径。
            let outcome = if mode.uses_free_chain() {
                unsafe { page_ref.release_free_list_locked_(page, header_cell) }
            } else {
                unsafe { page_ref.release_locked_(page, header_cell) }
            };
            if outcome.0 && cleanup_mark {
                // 在放页锁之前声明清理所有权，堵住「释放页锁 → 取链表锁」窗口里
                // 被 root 变空路径摘链归还的 use-after-free（见 issue #4）。
                // SAFETY: 持有页锁，且 release_locked_ 已确认整页为空。
                unsafe { page_ref.mark_cleaning_locked_() };
            }
            drop(guard);
            outcome
        };
        if became_empty {
            // SAFETY: owner 仍存活（Page 由它创建且尚未被回收）；这里已没有 `&Page`
            // 借用，清理路径可以重新取页锁、链表锁，必要时释放 Page。
            unsafe { owner.as_ref().cleanup_empty_page_(page) };
        }
        #[cfg(not(feature = "tree_index"))]
        let _ = span;
        // 使用释放前捕获的 owner：空页 cleanup 可能已经归还 page，不能再解引用它。
        #[cfg(feature = "tree_index")]
        if mode == FreeListMode::Tree {
            // SAFETY: owner 与 Core 在整个调用期间存活；非空页的 page 仍有效。
            unsafe { Self::tree_after_release_(owner, page, header_cell, span, became_empty) };
        }
        became_empty
    }

    /// 树索引模式在释放后的索引维护：整页空掉时重建索引，否则插入刚释放的块。
    ///
    /// # Safety
    ///
    /// `page` 有效；`cleanup_empty_page_` 已经完成（若页变空）。owner 仍存活。
    #[cfg(feature = "tree_index")]
    unsafe fn tree_after_release_(
        owner: NonNull<BumpListCore>,
        page: NonNull<Page>,
        header_cell: CellIndex,
        span: CellIndex,
        became_empty: bool,
    ) {
        // SAFETY: owner 在释放前捕获，Core 在调用期间存活。
        let owner = unsafe { owner.as_ref() };
        if became_empty {
            // 整页空掉会留下指向已重置/已归还页的失效条目，重建索引清除之。
            owner.rebuild_tree_();
        } else if span != 0 {
            // 把刚释放的块插入全局 B 树（span 已在页锁内读出）；span == 0 表示
            // 重复释放/块头不一致，不能污染索引。
            owner.tree_insert_(page, header_cell, span);
        }
    }

    /// 校验待释放块并返回 `(base, used_end, span, next, returned_after)`。
    ///
    /// 重复释放、块头不一致、span 越界或 `returned_` 溢出时返回 [`None`]。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，且 `page` 是有效的 Page 首指针。
    #[inline]
    unsafe fn validate_release_locked_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
    ) -> Option<(usize, usize, CellIndex, usize, CellIndex)> {
        if header_cell >= MAX_PAGE_CELLS as CellIndex {
            return Option::None;
        }
        // SAFETY: 调用方持有页锁。
        let state = unsafe { &*self.state_.get() };
        let base = state.base_ as usize;
        let used_end = base.saturating_add(state.used_() as usize);
        let header = Self::header_at_(page, header_cell);
        // SAFETY: header_cell 已校验小于 MAX_PAGE_CELLS，且调用方持有页锁。
        let flags = unsafe { (*header).order_flags_ };
        if flags & ORDER_MASK != header_cell || flags & FREE_BIT != 0 {
            return Option::None;
        }
        // SAFETY: 同上。
        let next = unsafe { (*header).next_free_ } as usize;
        if (header_cell as usize) < base || next <= header_cell as usize || next > used_end {
            return Option::None;
        }
        let span = (next - header_cell as usize) as CellIndex;
        let returned = state.returned_().checked_add(span)?;
        if returned > state.used_() {
            return Option::None;
        }
        Option::Some((base, used_end, span, next, returned))
    }

    /// 在已持有页锁的前提下归还一个块（关闭 free-list / 树索引模式的快路径）。
    ///
    /// 只置 `FREE_BIT`、累加 `returned_`，不做合并、不碰空闲链；整页空掉时重置
    /// `used_` / `returned_`。重复释放或块头不一致时返回 `(false, 0)`。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，且 `page` 是有效的 Page 首指针。
    pub(crate) unsafe fn release_locked_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
    ) -> (bool, CellIndex) {
        // SAFETY: 调用方持有页锁。
        let Some((_base, _used_end, span, _next, returned)) =
            (unsafe { self.validate_release_locked_(page, header_cell) })
        else {
            return (false, 0);
        };
        let header = Self::header_at_(page, header_cell);
        // SAFETY: header_cell 已通过校验；持有页锁。
        unsafe { (*header).order_flags_ = header_cell | FREE_BIT };
        // SAFETY: 调用方持有页锁。
        let state = unsafe { &mut *self.state_.get() };
        state.set_returned_(returned);
        if returned == state.used_() {
            // 整页已全部归还：回到初始 bump 状态，base_ / cells_ 保持不变。
            state.set_used_(0);
            state.set_returned_(0);
            (true, span)
        } else {
            (false, span)
        }
    }

    /// 合并待释放块的前/后相邻空闲块，返回合并后的 `(起点, 终点)`。
    ///
    /// 这里只改块链与空闲链，不移动任何用户块；合并后若后面还有块，会把它的
    /// `prev_cell_` 更新为新的合并块头。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁；`header_cell` 已通过 [`Page::validate_release_locked_`]。
    #[inline]
    unsafe fn merge_free_neighbors_locked_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
        next: usize,
        used_end: usize,
        base: usize,
    ) -> (CellIndex, usize) {
        let mut start = header_cell;
        let mut merged_end = next;

        // 1. 与后继合并：next 位置是下一块头，若已 FREE 则吞并它。
        if merged_end < used_end {
            // SAFETY: merged_end 落在页内且是块头。
            let succ_flags =
                unsafe { (*Self::header_at_(page, merged_end as CellIndex)).order_flags_ };
            if succ_flags & FREE_BIT != 0 && succ_flags & ORDER_MASK == merged_end as CellIndex {
                // SAFETY: merged_end 是空闲链上的块头。
                let succ_next =
                    unsafe { (*Self::header_at_(page, merged_end as CellIndex)).next_free_ };
                if (succ_next as usize) > merged_end && succ_next as usize <= used_end {
                    // SAFETY: 持有页锁；succ 在空闲链上。
                    unsafe { self.remove_free_locked_(page, merged_end as CellIndex) };
                    merged_end = succ_next as usize;
                }
            }
        }

        // 2. 与前驱合并：物理前驱若已 FREE 且末尾正好是本块，则吞并本块。
        // SAFETY: 持有页锁；本块仍是活跃块。
        if let Some(prev) = unsafe { self.prev_header_locked_(page, header_cell) }
            && (prev as usize) >= base
        {
            // SAFETY: prev 落在页内且是块头。
            let prev_flags = unsafe { (*Self::header_at_(page, prev)).order_flags_ };
            if prev_flags & FREE_BIT != 0 && prev_flags & ORDER_MASK == prev {
                // SAFETY: prev 是空闲块块头。
                let prev_next = unsafe { (*Self::header_at_(page, prev)).next_free_ };
                if prev_next as usize == start as usize {
                    // SAFETY: prev 在空闲链上。
                    unsafe { self.remove_free_locked_(page, prev) };
                    start = prev;
                }
            }
        }

        // 合并改变了物理前驱关系：紧邻合并块之后的下一块（若存在）的 prev 必须
        // 指向新的合并块头，否则它以后释放时会把内部块误当成前驱。
        #[cfg(target_pointer_width = "64")]
        if merged_end < used_end {
            // SAFETY: merged_end 是页内下一块的块头；持有页锁。
            unsafe {
                (*Self::header_at_(page, merged_end as CellIndex)).prev_cell_ = start;
            }
        }
        (start, merged_end)
    }

    /// 在已持有页锁的前提下归还一个块（free-list 模式）。
    ///
    /// `header_cell` 是 BlockHeader 自身的页内绝对 cell 下标。函数会把块头的
    /// `FREE_BIT` 置真，按 `next_free - header_cell` 把本块占用的 cell 数累加到
    /// `returned_`；同时检查前/后相邻块是否空闲并合并成一个更大的空闲块，再按 span
    /// 顺序插入页内空闲链。这些操作只改块链与空闲链，不移动用户块头，因此 locator 与
    /// `scan_chain_` 的不变量保持不变。`returned_ == used_` 时整页重置。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，且 `page` 是有效的 Page 首指针。
    pub(crate) unsafe fn release_free_list_locked_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
    ) -> (bool, CellIndex) {
        // SAFETY: 调用方持有页锁。
        let Some((base, used_end, span, next, returned)) =
            (unsafe { self.validate_release_locked_(page, header_cell) })
        else {
            return (false, 0);
        };
        // SAFETY: 已通过校验；持有页锁。
        let (start, merged_end) =
            unsafe { self.merge_free_neighbors_locked_(page, header_cell, next, used_end, base) };

        // SAFETY: 调用方持有页锁。
        let state = unsafe { &mut *self.state_.get() };
        state.set_returned_(returned);
        if returned == state.used_() {
            state.set_used_(0);
            state.set_returned_(0);
            // SAFETY: 持有页锁。
            let free = unsafe { &mut *self.free_.get() };
            free.free_head_ = 0;
            free.free_max_ = 0;
            free.bump_prev_ = 0;
            return (true, span);
        }

        // 写合并后的块头：start 保持自己的物理前驱；被吞并的块头成为内部块。
        // SAFETY: start / merged_end 落在页内；持有页锁。
        unsafe {
            let merged = Self::header_at_(page, start);
            (*merged).order_flags_ = start | FREE_BIT;
            (*merged).next_free_ = merged_end as CellIndex;
        }
        // 若合并块一直延伸到 bump 高水位，它就是物理上的最后一块；记录其块头，
        // 下一次 bump 分配写入 prev_cell_ 时才能找到正确的前驱。
        if merged_end == used_end {
            // SAFETY: 持有页锁。
            unsafe { (*self.free_.get()).bump_prev_ = start };
        }
        // SAFETY: start 是页内空闲块块头，span >= 2。
        unsafe { self.insert_free_locked_(page, start, merged_end as CellIndex - start) };
        (false, span)
    }

    /// 页的 `(base_, cells_)`；初始化后不再变化，读取不需要页锁。
    ///
    /// # Safety
    ///
    /// 调用方必须保证 `page` 仍存活（本页至少有一个存活块，或正被本线程独占）。
    #[inline]
    pub(crate) unsafe fn base_cells_(&self) -> (CellIndex, CellIndex) {
        // SAFETY: 由调用方保证 page 存活；两字段初始化后不再修改。
        let state = unsafe { &*self.state_.get() };
        (state.base_, state.cells_)
    }

    /// 变体 B：读取 `used_`（Acquire，与 CAS 的发布配合）。
    ///
    /// # Safety
    ///
    /// 调用方必须保证 `page` 仍存活。
    #[inline]
    pub(crate) unsafe fn used_atomic_(&self) -> CellIndex {
        // SAFETY: 由调用方保证 page 存活。
        unsafe { &*self.state_.get() }.used_.load(Ordering::Acquire)
    }

    /// 变体 B：用 CAS 把 bump 偏移从 `current` 推进到 `new`（预约一段 cell）。
    ///
    /// 返回 `true` 表示预约成功；失败说明有并发申请者抢先推进，调用方应重新读取。
    ///
    /// # Safety
    ///
    /// 调用方必须保证 `page` 仍存活，且 `new` 由 [`Page::bump_geometry_`] 校验过。
    #[inline]
    pub(crate) unsafe fn reserve_bump_(&self, current: CellIndex, new: CellIndex) -> bool {
        // SAFETY: 由调用方保证 page 存活。
        let state = unsafe { &*self.state_.get() };
        state
            .used_
            .compare_exchange(current, new, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// 变体 B：把整个页从 `expected` 封印成 [`UNLINKING`]。
    ///
    /// 只有「归还最后一个块」的线程能成功；成功后本页归该线程清理，别的申请者读到
    /// `UNLINKING` 会回退慢路径。
    ///
    /// # Safety
    ///
    /// 调用方必须保证 `page` 仍存活。
    #[inline]
    pub(crate) unsafe fn seal_if_empty_(&self, expected: CellIndex) -> bool {
        // SAFETY: 由调用方保证 page 存活。
        let state = unsafe { &*self.state_.get() };
        state
            .used_
            .compare_exchange(expected, UNLINKING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// 变体 B：`returned_` 累加 `span`，返回累加后的值。
    ///
    /// # Safety
    ///
    /// 调用方必须保证 `page` 仍存活，且 `returned_ + span <= used_`。
    #[inline]
    pub(crate) unsafe fn add_returned_(&self, span: CellIndex) -> CellIndex {
        // SAFETY: 由调用方保证 page 存活。
        let state = unsafe { &*self.state_.get() };
        state.returned_.fetch_add(span, Ordering::AcqRel) + span
    }

    /// 变体 B：读取 `returned_`（Acquire）。
    ///
    /// # Safety
    ///
    /// 调用方必须保证 `page` 仍存活。
    #[inline]
    pub(crate) unsafe fn returned_atomic_(&self) -> CellIndex {
        // SAFETY: 由调用方保证 page 存活。
        unsafe { &*self.state_.get() }
            .returned_
            .load(Ordering::Acquire)
    }

    /// 变体 B：不取页锁归还一个块。
    ///
    /// 校验块头 → 置 `FREE_BIT` → `returned_ += span` → 若整页已空则 CAS 封印。
    /// 返回 `(became_empty, span)`；重复释放或块头不一致返回 `(false, 0)`。
    ///
    /// # Safety
    ///
    /// 满足 `Allocator::deallocate` 契约；`page` 是有效 Page 首指针，块仍活跃。
    pub(crate) unsafe fn release_atomic_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
    ) -> (bool, CellIndex) {
        let used = unsafe { self.used_atomic_() };
        if used == UNLINKING {
            return (false, 0);
        }
        let (base, _cells) = unsafe { self.base_cells_() };
        let base = base as usize;
        let used_end = base.saturating_add(used as usize);
        let header = Self::header_at_(page, header_cell);
        // SAFETY: header_cell 已由调用方保证落在页内；块仍活跃，只有本线程释放它。
        let flags = unsafe { (*header).order_flags_ };
        if flags & ORDER_MASK != header_cell || flags & FREE_BIT != 0 {
            return (false, 0);
        }
        // SAFETY: 同上。
        let next = unsafe { (*header).next_free_ } as usize;
        if (header_cell as usize) < base || next <= header_cell as usize || next > used_end {
            return (false, 0);
        }
        let span = (next - header_cell as usize) as CellIndex;
        // SAFETY: 块头归本线程；置 FREE_BIT 不会与其它释放者冲突。
        unsafe { (*header).order_flags_ = header_cell | FREE_BIT };
        let returned = unsafe { self.add_returned_(span) };
        // 关键：非「最后一个释放者」在此之后**不再访问本页**。
        //
        // 页只有在所有 span 都计入 returned_ 后才可能被封印/归还；而 `fetch_add` 是本线程
        // 对页的最后一次写入。若 returned_ != used_，说明还有别的存活块，本页不可能被还
        // 归，直接返回是安全的。
        if returned != used {
            return (false, span);
        }
        // 本线程是最后一个释放者：其它释放者的 span 都已计入、且它们不会再碰本页；
        // 申请者只能通过 CAS 抢占 used_。用**快照**做 CAS：若期间有申请者推进了 used_，
        // CAS 失败，本页不空；否则封印成功。
        if !unsafe { self.seal_if_empty_(used) } {
            return (false, span);
        }
        (true, span)
    }

    /// 变体 B：把封印页复位成可分配空页（`used_ = returned_ = 0`）。
    ///
    /// 先写 `returned_`、再用 Release 写 `used_`：任何通过 CAS 看到 `used_ == 0` 的
    /// 申请者，都能看到复位后的 `returned_`。
    ///
    /// # Safety
    ///
    /// 调用方必须保证 `page` 仍存活且已被封印（没有申请者能推进 `used_`）。
    #[inline]
    pub(crate) unsafe fn reset_sealed_(&self) {
        // SAFETY: 由调用方保证 page 存活。
        let state = unsafe { &*self.state_.get() };
        debug_assert_eq!(state.used_.load(Ordering::Relaxed), UNLINKING);
        state.returned_.store(0, Ordering::Relaxed);
        state.used_.store(0, Ordering::Release);
    }

    /// 变体 B：在已预约的 cell 上写 `Off` 模式的块头（不记录物理前驱）。
    ///
    /// # Safety
    ///
    /// 调用方必须已用 CAS 成功预约 `[header_cell, end_cell)`，且 `page` 存活。
    #[inline]
    pub(crate) unsafe fn write_bump_header_(
        &self,
        page: NonNull<Page>,
        header_cell: usize,
        user_off: usize,
        end_cell: usize,
    ) {
        let user_cell = user_off / PTR;
        let base_ptr = page.cast::<u8>().as_ptr();
        // SAFETY: header_cell 由 bump_geometry_ 校验落在页内；调用方持有该段预约。
        let header = unsafe { base_ptr.add(header_cell * PTR).cast::<BlockHeader>() };
        // SAFETY: 同上；`Off` 模式不需要写 prev_cell_ / free_prev_。
        unsafe {
            (*header).order_flags_ = header_cell as CellIndex;
            (*header).next_free_ = end_cell as CellIndex;
        }
        if user_cell > header_cell + 1 {
            // 块头与用户块之间有对齐 padding：在紧邻用户块的 cell 写 locator，
            // `deallocate` 才能从用户指针反推块头（与 `try_alloc_locked_impl_` 一致）。
            let distance = (user_cell - 1 - header_cell) as CellIndex;
            debug_assert!(distance < ORDER_MASK);
            let locator_cell = user_cell - 1;
            let locator_off = locator_cell * PTR;
            // SAFETY: locator_off 落在本块 padding 内，调用方持有该段预约。
            let locator = unsafe { base_ptr.add(locator_off).cast::<CellIndex>() };
            // SAFETY: 同上。
            unsafe { locator.write(LOCATOR_BIT | distance) };
        }
    }

    /// 当前页是否已经全部归还（`returned_ == used_`），且不是哨兵状态。
    ///
    /// `UNLINKING`（已摘链、在 pending）与 `CLEANING`（归释放者清理）都不算可分配的空页。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁。
    pub(crate) unsafe fn empty_locked_(&self) -> bool {
        // SAFETY: 由调用方保证页锁。
        let state = unsafe { &*self.state_.get() };
        state.used_() != UNLINKING
            && state.used_() != CLEANING
            && state.returned_() == state.used_()
    }

    /// 读取当前 `used_`（bump 偏移或哨兵值）。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁。
    pub(crate) unsafe fn used_locked_(&self) -> CellIndex {
        // SAFETY: 由调用方保证页锁。
        let state = unsafe { &*self.state_.get() };
        state.used_()
    }

    /// 把刚变空的页声明为 [`CLEANING`]：归释放最后一块的线程清理。
    ///
    /// 只应在 `release_locked_` 返回「整页已空」（此时 `used_`/`returned_` 都已归零）后
    /// 调用；重复声明是空操作。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，并且刚刚完成最后一块的归还。
    pub(crate) unsafe fn mark_cleaning_locked_(&self) {
        // SAFETY: 由调用方保证页锁。
        let state = unsafe { &mut *self.state_.get() };
        debug_assert_eq!(
            state.used_(),
            state.returned_(),
            "CLEANING 只能标在整页已空的页上"
        );
        if state.used_() != CLEANING {
            state.set_used_(CLEANING);
            state.set_returned_(0);
        }
    }

    /// 清除 [`CLEANING`] 声明，把页恢复成 `used_ == returned_ == 0` 的空页。
    ///
    /// 只有释放最后一块的线程（在 `cleanup_empty_page_` 里）会调用；对非 `CLEANING`
    /// 的页是空操作。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁。
    pub(crate) unsafe fn clear_cleaning_locked_(&self) {
        // SAFETY: 由调用方保证页锁。
        let state = unsafe { &mut *self.state_.get() };
        if state.used_() == CLEANING {
            state.set_used_(0);
            state.set_returned_(0);
        }
    }

    /// 摘链前把空页标成 [`UNLINKING`]，禁止快路径预约。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁，且已确认本页为空（`used_ == returned_ == 0`）。
    pub(crate) unsafe fn mark_unlinking_locked_(&self) {
        // SAFETY: 由调用方保证页锁。
        let state = unsafe { &mut *self.state_.get() };
        debug_assert_eq!(state.used_(), 0, "只有空页才能标记 UNLINKING");
        debug_assert_eq!(state.returned_(), 0, "只有空页才能标记 UNLINKING");
        state.set_used_(UNLINKING);
        state.set_returned_(0);
    }

    /// 本页从 `base_` 起可用的 cell 数（`PageState.cells_`）。
    ///
    /// 第一页的 `base_` 还要容纳 `Page` 之外的 Core 与 `A`，因此它的容量可能小于
    /// 普通页；分配路径据此判断“空的第一页放不下”是否可能由普通页解决。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁。
    pub(crate) unsafe fn capacity_locked_(&self) -> CellIndex {
        // SAFETY: 由调用方保证页锁。
        let state = unsafe { &*self.state_.get() };
        state.cells_
    }

    /// 读取本页的页级索引槽位号；不在索引中时返回
    /// [`INDEX_NONE`](crate::page_index_::INDEX_NONE)。
    ///
    /// # Safety
    ///
    /// 调用方必须持有链表锁（页级索引由 `BumpListCore` 的链表锁保护）。
    pub(crate) unsafe fn index_slot_(&self) -> CellIndex {
        // SAFETY: 由调用方保证链表锁。
        unsafe { (*self.free_.get()).index_slot_ }
    }

    /// 写入本页的页级索引槽位号。
    ///
    /// # Safety
    ///
    /// 同 [`Page::index_slot_`]。
    pub(crate) unsafe fn set_index_slot_(&self, slot: CellIndex) {
        // SAFETY: 由调用方保证链表锁。
        unsafe { (*self.free_.get()).index_slot_ = slot };
    }

    /// 校验页内空闲链与 `free_max_`、物理块链一致（仅测试与 debug 使用）。
    ///
    /// # Safety
    ///
    /// 调用方必须持有本 Page 的页锁。
    pub(crate) unsafe fn scan_free_chain_locked_(
        &self,
        page: NonNull<Page>,
    ) -> Result<(), &'static str> {
        // SAFETY: 持有页锁。
        let (counted, max_span) = unsafe { Self::validate_free_links_locked_(page)? };
        // SAFETY: 持有页锁。
        let free = unsafe { &*self.free_.get() };
        if max_span != free.free_max_ {
            return Err("free_max mismatch");
        }
        // 空闲块总数必须等于物理块链中 FREE_BIT 块的数量。
        // SAFETY: 持有页锁。
        let freed = unsafe { Self::count_freed_blocks_locked_(page)? };
        if freed != counted {
            return Err("free chain count differs from physical chain");
        }
        Result::Ok(())
    }

    /// 校验空闲链节点、前后链接、span 与升序关系，返回 `(节点数, 最大 span)`。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁。
    unsafe fn validate_free_links_locked_(page: NonNull<Page>) -> Result<(u16, u16), &'static str> {
        // SAFETY: 持有页锁。
        let free = unsafe { &*page.as_ref().free_.get() };
        let mut counted = 0u16;
        let mut max_span = 0u16;
        let mut prev: CellIndex = 0;
        let mut cursor = free.free_head_;
        while cursor != 0 {
            // SAFETY: cursor 是页内块头。
            let header = unsafe { &*Self::header_at_(page, cursor) };
            if header.order_flags_ & ORDER_MASK != cursor {
                return Err("free block order mismatch");
            }
            if header.order_flags_ & FREE_BIT == 0 {
                return Err("free chain points to a live block");
            }
            let span = header.next_free_.saturating_sub(cursor);
            if span < 2 {
                return Err("free block span too small");
            }
            #[cfg(target_pointer_width = "64")]
            if header.free_prev_ != prev {
                return Err("free block prev link mismatch");
            }
            counted = counted.checked_add(1).ok_or("free count overflow")?;
            max_span = max_span.max(span);
            let next = unsafe { Self::free_next_locked_(page, cursor) };
            #[cfg(target_pointer_width = "64")]
            if next != 0 {
                let next_span = unsafe { Self::free_span_locked_(page, next) };
                if next_span < span {
                    return Err("free chain is not sorted");
                }
            }
            prev = cursor;
            cursor = next;
        }
        Result::Ok((counted, max_span))
    }

    /// 统计物理块链中的 FREE 块数，并校验链能走到 `base_ + used_`。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁。
    unsafe fn count_freed_blocks_locked_(page: NonNull<Page>) -> Result<u16, &'static str> {
        // SAFETY: 持有页锁。
        let state = unsafe { &*page.as_ref().state_.get() };
        let base = state.base_ as usize;
        let end = base.saturating_add(state.used_() as usize);
        let mut cell = base;
        let mut freed = 0u16;
        while cell < end {
            // SAFETY: cell 在物理块链上。
            let header = unsafe { &*Self::header_at_(page, cell as CellIndex) };
            if header.order_flags_ & FREE_BIT != 0 {
                freed = freed.checked_add(1).ok_or("freed count overflow")?;
            }
            let next = header.next_free_ as usize;
            if next <= cell {
                return Err("block chain cycle");
            }
            cell = next;
        }
        if cell != end {
            return Err("block chain end mismatch");
        }
        Result::Ok(freed)
    }

    /// 扫描整页块链，返回 `(live, freed)`。
    ///
    /// 从 `base_` 开始，沿每个块头的 `next_free`（本块末尾 / 下一块头）走到
    /// `base_ + used_`；同时校验链范围、order 一致性，以及已归还 cell 数是否等于
    /// `state.returned_()`。用于 debug 与 `BumpListAlloc` 析构时的未释放内存警告。
    ///
    /// # Errors
    ///
    /// 链损坏、order 不一致、`next_free` 越界或已归还计数不匹配时返回错误描述。
    #[cfg(test)]
    pub(crate) fn scan_chain_(&self, page: NonNull<Page>) -> Result<(u16, u16), &'static str> {
        // 默认不校验页内空闲链：调用方（如 Page 单元测试）可能使用 Off 模式。
        self.scan_chain_with_mode_(page, FreeListMode::Off)
    }

    /// 与 [`Page::scan_chain_`] 相同，但显式指定 free-list 模式；free-list 模式会额外
    /// 校验页内空闲链与 `free_max_`。
    ///
    /// 显式传模式而不是在函数内读 owner，是为了在 `BumpListCore` 析构（持有 `&mut
    /// self`）时避免通过 owner 指针重新借用 Core，保持 Stacked Borrows 合法。
    pub(crate) fn scan_chain_with_mode_(
        &self,
        page: NonNull<Page>,
        mode: FreeListMode,
    ) -> Result<(u16, u16), &'static str> {
        let _guard = self.lock_();
        // SAFETY: 持有页锁。
        let state = unsafe { &*self.state_.get() };
        let base = state.base_ as usize;
        let cells = state.cells_ as usize;
        let used = state.used_() as usize;

        let page_end = base.checked_add(cells).ok_or("page capacity overflow")?;
        if page_end > MAX_PAGE_CELLS {
            return Err("page capacity exceeds MAX_PAGE_CELLS");
        }
        if state.returned_() > state.used_() {
            return Err("returned exceeds used");
        }
        if used == 0 {
            if state.returned_() != 0 {
                return Err("non-zero returned on empty page");
            }
            return Result::Ok((0, 0));
        }

        // SAFETY: 持有页锁。
        let (live, freed) = unsafe {
            Self::validate_block_chain_locked_(page, base, used, cells, state.returned_())
        }?;
        // free-list 模式额外校验页内空闲链与物理块链、free_max_ 一致。
        if mode.uses_free_chain() {
            // SAFETY: 持有页锁。
            unsafe { self.scan_free_chain_locked_(page)? };
        }
        Result::Ok((live, freed))
    }

    /// 校验物理块链并统计 `(live, freed)`。
    ///
    /// # Safety
    ///
    /// 调用方持有页锁；`base + used <= base + cells <= MAX_PAGE_CELLS`。
    unsafe fn validate_block_chain_locked_(
        page: NonNull<Page>,
        base: usize,
        used: usize,
        cells: usize,
        returned: CellIndex,
    ) -> Result<(u16, u16), &'static str> {
        let end = base.checked_add(used).ok_or("used overflow")?;
        let mut cell = base;
        let mut live = 0u16;
        let mut freed = 0u16;
        let mut freed_cells = 0usize;
        let mut steps = 0usize;
        while cell < end {
            if cell >= MAX_PAGE_CELLS {
                return Err("block cell out of range");
            }
            if steps > cells {
                return Err("block chain cycle");
            }
            // SAFETY: cell 已校验落在页内。
            let header = unsafe { &*Self::header_at_(page, cell as CellIndex) };
            if header.order_flags_ & ORDER_MASK != cell as CellIndex {
                return Err("block order mismatch");
            }
            let next = header.next_free_ as usize;
            if next <= cell || next > end {
                return Err("block next out of range");
            }
            if header.order_flags_ & FREE_BIT != 0 {
                freed = freed.checked_add(1).ok_or("freed count overflow")?;
                freed_cells = freed_cells
                    .checked_add(next - cell)
                    .ok_or("freed cell overflow")?;
            } else {
                live = live.checked_add(1).ok_or("live count overflow")?;
            }
            cell = next;
            steps += 1;
        }
        if cell != end {
            return Err("block chain end mismatch");
        }
        if freed_cells != returned as usize {
            return Err("returned count mismatch");
        }
        Result::Ok((live, freed))
    }
}

const _: () = assert!(Page::CELLS <= MAX_PAGE_CELLS);

/// 一个 `layout` 放进空闲块所需的「安全 span 上界」（cell 数）。
///
/// 块头占 1 个 cell；用户块起点按 `layout.align()`（至少是 `PTR`）向上取整，最多再
/// 消耗 `align/PTR - 1` 个 padding cell；最后是数据 cell。因此
/// `align/PTR + size/PTR` 是任何能放下的块 span 的保守上界：只要空闲块
/// `span >= needed_span_(layout)`，就一定能放下。
pub(crate) fn needed_span_(layout: Layout) -> CellIndex {
    let align_cells = layout.align().max(PTR).div_ceil(PTR);
    let data_cells = layout.size().div_ceil(PTR);
    // 极端对齐可能超过 u16；饱和到最大值，使该页永远无法通过快速判断。
    align_cells.saturating_add(data_cells).min(MAX_PAGE_CELLS) as CellIndex
}

fn align_up_(addr: usize, align: usize) -> Option<usize> {
    if !align.is_power_of_two() {
        return None;
    }
    let mask = align - 1;
    addr.checked_add(mask).map(|value| value & !mask)
}

#[cfg(test)]
mod tests_ {
    use super::*;
    use std::{
        alloc::{alloc, dealloc},
        boxed::Box,
        vec::Vec,
    };

    /// 测试用 8 字节对齐、8 字节大小的布局。
    fn layout_8_() -> Layout {
        Layout::from_size_align(8, 8).expect("布局合法")
    }

    struct TestPage {
        page: NonNull<Page>,
        layout: Layout,
        first_cell: CellIndex,
        capacity: u16,
        // owner 的堆地址在 TestPage 生命周期内保持稳定；Drop 时重建 Box 释放。
        bump_ptr_: NonNull<crate::BumpListAlloc>,
    }

    impl TestPage {
        fn new_(bytes: usize) -> Self {
            Self::new_with_base_(bytes, Page::CELLS as CellIndex)
        }

        fn new_with_base_(bytes: usize, first_cell: CellIndex) -> Self {
            let layout =
                Layout::from_size_align(bytes, mem::align_of::<Page>()).expect("测试页布局合法");
            // SAFETY: 测试中直接申请一块独立内存。
            let ptr = unsafe { alloc(layout) };
            let page_ptr = NonNull::new(ptr).expect("测试页分配成功");
            let mem = NonNull::slice_from_raw_parts(page_ptr, bytes);
            // 用 Box::into_raw 固定句柄地址；`BumpListAlloc` 本身已经可以移动，这里保留
            // 这种写法只是为了不把 allocator 放进 TestPage 后参与字段析构顺序。
            let bump_ptr_ = NonNull::new(Box::into_raw(Box::new(
                crate::BumpListAlloc::new(crate::PageSize::P4K).expect("4 KiB 页应当受支持"),
            )))
            .expect("Box::into_raw 不返回空指针");
            // SAFETY: Core 位于 BumpListAlloc 的第一页内存中，地址在 allocator 析构前
            // 保持稳定；TestPage 的 Drop 会最后才析构这个 Box。
            let core_ptr_ = unsafe { NonNull::from(bump_ptr_.as_ref().core_()) };
            // SAFETY: 内存足够、按 Page 对齐且独占；owner 在 TestPage 生命周期内稳定。
            let page = unsafe { Page::init_in_place_(mem, core_ptr_, first_cell) };
            Self {
                page,
                layout,
                first_cell,
                capacity: (bytes / PTR) as u16 - first_cell,
                bump_ptr_,
            }
        }

        fn page_ref_(&self) -> &Page {
            // SAFETY: 测试页在整个 TestPage 生命周期内有效。
            unsafe { self.page.as_ref() }
        }
    }

    impl Drop for TestPage {
        fn drop(&mut self) {
            // SAFETY: 布局与申请时一致；测试页不再被访问。
            unsafe { dealloc(self.page.as_ptr() as *mut u8, self.layout) };
            // SAFETY: `bump_ptr_` 来自 Box::into_raw，且只在这里重建一次。
            unsafe { drop(Box::from_raw(self.bump_ptr_.as_ptr())) };
        }
    }

    fn header_cell_(ptr: NonNull<u8>) -> CellIndex {
        // SAFETY: 指针来自本测试页的活跃块。
        unsafe { Page::locate_block_(ptr).1 }
    }

    fn page_of_block_(ptr: NonNull<u8>) -> NonNull<Page> {
        // SAFETY: 指针来自本测试页的活跃块。
        unsafe { Page::locate_block_(ptr).0 }
    }

    /// 测试目标：页内块链能正确记录三个块的存活/释放状态，并能由块头反查页首。
    /// Test goal: The in-page block chain tracks three blocks and each block header can
    /// recover the page base.
    /// - 手段 / Method: 在 4 KiB 测试页上分配 8/24/16 字节块，依次释放。
    /// - 判定 / Assertion: `scan_chain_` 的 `(live, freed)` 依次为 (3,0)、(2,1)、
    ///   (1,2)、(0,0)；最后一个块释放后 Page 重置，可立即复用且每个块反查出的页首
    ///   都等于测试页。
    #[test]
    fn block_chain_tracks_live_and_freed_blocks() {
        let page = TestPage::new_(4096);
        let page_ref = page.page_ref_();

        let layout_a = layout_8_();
        let layout_b = Layout::from_size_align(24, 8).expect("布局合法");
        let layout_c = Layout::from_size_align(16, 8).expect("布局合法");

        let a = page_ref.try_alloc_(page.page, layout_a).expect("a");
        let b = page_ref.try_alloc_(page.page, layout_b).expect("b");
        let c = page_ref.try_alloc_(page.page, layout_c).expect("c");
        let (cell_a, cell_b, cell_c) = (header_cell_(a), header_cell_(b), header_cell_(c));

        assert_eq!(page_of_block_(a), page.page);
        assert_eq!(page_of_block_(b), page.page);
        assert_eq!(page_of_block_(c), page.page);
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (3, 0));

        assert!(!Page::release_page_(page.page, cell_a));
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (2, 1));

        assert!(!Page::release_page_(page.page, cell_b));
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (1, 2));

        assert!(Page::release_page_(page.page, cell_c));
        // 最后一个块释放后 Page 回到初始 bump 状态，旧块链被清空。
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (0, 0));

        // 空页可以立即复用，不需要先归还。
        let d = page_ref
            .try_alloc_(page.page, layout_a)
            .expect("空页应当可复用");
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (1, 0));
        assert_eq!(page_of_block_(d), page.page);
    }

    /// 测试目标：页内分配同时满足用户块的最小指针对齐和 `Layout::align()`，包括高对齐。
    /// Test goal: In-page allocation satisfies pointer alignment and `Layout::align()`,
    /// including higher alignment.
    /// - 手段 / Method: 在 8 KiB 页上依次分配 align 为 1/2/4/8/16/64/4096 的 1 字节块。
    /// - 判定 / Assertion: 每个用户地址都满足对应 align 且至少是指针宽度倍数；分配后
    ///   块链统计为 7 个存活、0 个已释放；全部释放后空页重置为 (0,0)。
    #[test]
    fn allocation_alignment_is_respected() {
        let page = TestPage::new_(8192);
        let page_ref = page.page_ref_();
        let aligns = [1usize, 2, 4, 8, 16, 64, 4096];
        let mut cells = Vec::new();

        for align in aligns {
            let layout = Layout::from_size_align(1, align).expect("布局合法");
            let ptr = page_ref.try_alloc_(page.page, layout).expect("应当放得下");
            assert_eq!(ptr.as_ptr() as usize % align, 0);
            assert_eq!(ptr.as_ptr() as usize % PTR, 0);
            cells.push(header_cell_(ptr));
        }

        assert_eq!(
            page_ref.scan_chain_(page.page).expect("链有效"),
            (aligns.len() as u16, 0)
        );

        for (index, cell) in cells.iter().enumerate() {
            let empty = Page::release_page_(page.page, *cell);
            assert_eq!(empty, index + 1 == cells.len());
        }
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (0, 0));
    }

    /// 测试目标：释放中间块后再分配，块链仍能覆盖新旧块并统计正确的存活/释放数量。
    /// Test goal: Allocating after freeing a middle block keeps the chain coherent and
    /// reports the right live/freed counts.
    /// - 手段 / Method: 分配 a/b/c，释放 b，再分配 d。
    /// - 判定 / Assertion: 扫描结果为 3 存活、1 已释放；全部释放后空页重置为 (0,0)。
    #[test]
    fn chain_survives_free_then_allocate() {
        let page = TestPage::new_(4096);
        let page_ref = page.page_ref_();
        let layout = layout_8_();

        let a = page_ref.try_alloc_(page.page, layout).expect("a");
        let b = page_ref.try_alloc_(page.page, layout).expect("b");
        let c = page_ref.try_alloc_(page.page, layout).expect("c");
        let cell_a = header_cell_(a);
        let cell_b = header_cell_(b);
        let cell_c = header_cell_(c);

        assert!(!Page::release_page_(page.page, cell_b));
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (2, 1));

        let d = page_ref.try_alloc_(page.page, layout).expect("d");
        assert_eq!(page_of_block_(d), page.page);
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (3, 1));

        assert!(!Page::release_page_(page.page, cell_a));
        assert!(!Page::release_page_(page.page, cell_c));
        assert!(Page::release_page_(page.page, header_cell_(d)));
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (0, 0));
    }

    /// 测试目标：1 KiB 页填满时不会越界，order 与 used 都保持在页内，链扫描仍有效。
    /// Test goal: Filling a 1 KiB page does not overflow; order/used stay in range and
    /// chain scanning remains valid.
    /// - 手段 / Method: 反复分配 8 字节块直到 `try_alloc_` 返回 `None`。
    /// - 判定 / Assertion: 分配数大于 0 且不超过页 cell 数；扫描为 (N,0)，全部释放后
    ///   空页重置为 (0,0)。
    #[test]
    fn full_page_boundary_is_safe() {
        let page = TestPage::new_(1024);
        let page_ref = page.page_ref_();
        let layout = layout_8_();
        let mut cells = Vec::new();

        while let Some(ptr) = page_ref.try_alloc_(page.page, layout) {
            cells.push(header_cell_(ptr));
            assert!(cells.len() <= page.capacity as usize);
        }

        let live = cells.len() as u16;
        assert!(live > 0);
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (live, 0));

        for (index, cell) in cells.iter().enumerate() {
            let empty = Page::release_page_(page.page, *cell);
            assert_eq!(empty, index + 1 == cells.len());
        }
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (0, 0));
    }

    /// 测试目标：零尺寸请求不会在页内分配，也不会改变块链。
    /// Test goal: A zero-sized request allocates nothing in the page and leaves the
    /// block chain unchanged.
    /// - 手段 / Method: 对 1 KiB 页调用 `try_alloc_(Layout::new::<()>(), ...)`。
    /// - 判定 / Assertion: 返回 `None`；页状态没有新增块。
    #[test]
    fn zero_sized_request_does_not_allocate() {
        let page = TestPage::new_(1024);
        let page_ref = page.page_ref_();
        assert!(
            page_ref
                .try_alloc_(page.page, Layout::new::<()>())
                .is_none()
        );
    }

    /// 测试目标：`PageState.base_` / `cells_` 可以按页不同，容量随首个可分配 cell
    /// 后移而缩小，且整页仍然按 `returned_ == used_` 判定为空。
    /// Test goal: `PageState.base_` / `cells_` are per-page; moving the first allocatable
    /// cell later reduces capacity, and emptiness is still derived from `returned_ ==
    /// used_`.
    ///
    /// - 手段：用比 `Page::CELLS` 大 10 个 cell 的 `first_cell` 构造 1 KiB 测试页，
    ///   分配 8 字节块直到放不下，记录首块块头与扫描结果，再全部释放。
    /// - 判定：首块块头正好在 `first_cell`；容量等于总 cell 数减 `first_cell`；释放
    ///   完毕后 `used_` / `returned_` 归零、`empty_locked_` 为真、链扫描为 (0,0)。
    ///
    /// - Means: build a 1 KiB test page with `first_cell = Page::CELLS + 10`, allocate
    ///   8-byte blocks until full, check the first header and the scan, then release all.
    /// - Verdict: the first header is exactly at `first_cell`; capacity is total cells
    ///   minus `first_cell`; after releasing everything `used_` / `returned_` are zero,
    ///   `empty_locked_` is true and the chain scans as (0, 0).
    #[test]
    fn variable_first_cell_reduces_capacity_() {
        let first_cell = (Page::CELLS + 10) as CellIndex;
        let page = TestPage::new_with_base_(1024, first_cell);
        let page_ref = page.page_ref_();
        assert_eq!(page.first_cell, first_cell);
        assert_eq!(
            page.capacity,
            (page.layout.size() / PTR) as u16 - first_cell
        );

        let layout = layout_8_();
        let first = page_ref
            .try_alloc_(page.page, layout)
            .expect("首个块应当放得下");
        assert_eq!(header_cell_(first), first_cell);
        assert_eq!(page_of_block_(first), page.page);

        let mut ptrs = Vec::new();
        ptrs.push(first);
        while let Some(ptr) = page_ref.try_alloc_(page.page, layout) {
            ptrs.push(ptr);
            assert!(ptrs.len() <= page.capacity as usize);
        }
        assert_eq!(
            page_ref.scan_chain_(page.page).expect("链有效"),
            (ptrs.len() as u16, 0)
        );

        let state = unsafe { &*page_ref.state_.get() };
        assert_eq!((state.base_, state.cells_), (first_cell, page.capacity));
        assert_eq!(state.returned_(), 0);
        assert!(!unsafe { page_ref.empty_locked_() });

        for (index, ptr) in ptrs.iter().enumerate() {
            let cell = header_cell_(*ptr);
            let empty = Page::release_page_(page.page, cell);
            assert_eq!(empty, index + 1 == ptrs.len());
        }
        let state = unsafe { &*page_ref.state_.get() };
        assert_eq!((state.used_(), state.returned_()), (0, 0));
        assert!(unsafe { page_ref.empty_locked_() });
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (0, 0));
    }

    /// 测试目标：对齐 padding 存在时，用户块前的 locator 能 O(1) 找回块头。
    /// Test goal: when alignment padding exists, the locator immediately before the
    /// user block recovers the header in O(1).
    ///
    /// - 手段：在 4 KiB 页上分配一个 64 字节对齐的 1 字节块，读取紧邻用户块之前的
    ///   cell 与 `locate_block_` 的结果。
    /// - 判定：locator 最高位为 1，距离与用户 cell/块头 cell 一致；`header_cell_` /
    ///   `page_of_block_` 都能正确反推；释放后页变空。
    ///
    /// - Means: allocate a 64-byte-aligned 1-byte block on a 4 KiB page and inspect the
    ///   cell immediately before the user block plus `locate_block_`.
    /// - Verdict: the locator tag bit is set and its distance matches the user/header
    ///   cells; `header_cell_` / `page_of_block_` recover correctly; releasing empties the
    ///   page.
    #[test]
    fn locator_recovers_header_with_alignment_padding_() {
        // 找一个让首个块头不落在 64 字节边界的 base，强制产生对齐 padding。
        let mut first_cell = Page::CELLS as CellIndex;
        let page = loop {
            let page = TestPage::new_with_base_(4096, first_cell);
            let header_start = page.page.as_ptr() as usize + (first_cell as usize + 1) * PTR;
            if header_start % 64 != 0 {
                break page;
            }
            first_cell += 1;
            assert!(first_cell < 1024, "测试页容量不足以找到非对齐块头");
        };
        let page_ref = page.page_ref_();
        let layout = Layout::from_size_align(1, 64).expect("布局合法");
        let ptr = page_ref.try_alloc_(page.page, layout).expect("应当放得下");
        assert_eq!(ptr.as_ptr() as usize % 64, 0);

        let header_cell = header_cell_(ptr);
        assert_eq!(header_cell, page.first_cell);
        assert_eq!(page_of_block_(ptr), page.page);

        // SAFETY: 用户块前面的 cell 可读。
        let locator = unsafe { (ptr.as_ptr().sub(PTR) as *const CellIndex).read() };
        assert_ne!(locator & LOCATOR_BIT, 0);
        let user_cell = (ptr.as_ptr() as usize - page.page.as_ptr() as usize) / PTR;
        let distance = locator & ORDER_MASK;
        assert_eq!(header_cell as usize + distance as usize, user_cell - 1);

        assert!(Page::release_page_(page.page, header_cell));
    }

    /// 测试目标：重复释放同一个块会被忽略，不破坏 `used_` / `returned_` 计数。
    /// Test goal: releasing the same block twice is ignored and does not corrupt the
    /// `used_` / `returned_` counters.
    ///
    /// - 手段：分配一个 8 字节块，连续调用两次 `Page::release_page_`。
    /// - 判定：第一次返回 true（页变空），第二次返回 false；页状态回到 (0,0)，
    ///   链扫描为 (0,0)。
    ///
    /// - Means: allocate an 8-byte block and call `Page::release_page_` twice.
    /// - Verdict: the first call returns true, the second false; page state is (0,0) and
    ///   the chain scans as (0,0).
    #[test]
    fn double_release_is_ignored_() {
        let page = TestPage::new_(1024);
        let page_ref = page.page_ref_();
        let layout = layout_8_();
        let ptr = page_ref.try_alloc_(page.page, layout).expect("应当放得下");
        let cell = header_cell_(ptr);

        assert!(Page::release_page_(page.page, cell));
        assert!(!Page::release_page_(page.page, cell));
        let state = unsafe { &*page_ref.state_.get() };
        assert_eq!((state.used_(), state.returned_()), (0, 0));
        assert!(unsafe { page_ref.empty_locked_() });
        assert_eq!(page_ref.scan_chain_(page.page).expect("链有效"), (0, 0));
    }

    /// 测试目标：`returned_` 随释放 cell 数增长，`returned_ == used_` 时才判定为空页。
    /// Test goal: `returned_` grows with released cells and the page is empty only when
    /// `returned_ == used_`.
    ///
    /// - 手段：分配两个 8 字节块，先释放第一个，再释放第二个。
    /// - 判定：释放第一个后 `returned_ > 0` 且小于 `used_`，`empty_locked_` 为假；
    ///   释放第二个后两者归零，`empty_locked_` 为真。
    ///
    /// - Means: allocate two 8-byte blocks and release them one by one.
    /// - Verdict: after the first release `returned_ > 0` but `< used_` and the page is
    ///   not empty; after the second both are zero and the page is empty.
    #[test]
    fn returned_count_derives_empty_() {
        let page = TestPage::new_(1024);
        let page_ref = page.page_ref_();
        let layout = layout_8_();
        let a = page_ref.try_alloc_(page.page, layout).expect("a");
        let b = page_ref.try_alloc_(page.page, layout).expect("b");
        let (cell_a, cell_b) = (header_cell_(a), header_cell_(b));

        let state = unsafe { &*page_ref.state_.get() };
        assert!(state.used_() > 0);
        assert_eq!(state.returned_(), 0);
        assert!(!unsafe { page_ref.empty_locked_() });

        assert!(!Page::release_page_(page.page, cell_a));
        let state = unsafe { &*page_ref.state_.get() };
        assert!(state.returned_() > 0);
        assert!(state.returned_() < state.used_());
        assert!(!unsafe { page_ref.empty_locked_() });

        assert!(Page::release_page_(page.page, cell_b));
        let state = unsafe { &*page_ref.state_.get() };
        assert_eq!((state.used_(), state.returned_()), (0, 0));
        assert!(unsafe { page_ref.empty_locked_() });
    }

    /// 测试目标：`needed_span_` 是「任何该 span 的块都必然放得下 layout」的安全上界。
    /// Test goal: `needed_span_` is a safe upper bound such that any block with that span
    /// can hold the layout.
    /// - 手段 / Method: 在 4 KiB 页上对 align=64、size=100 的布局计算 `need`，再以
    ///   `[base, base + need)` 调用 `layout_in_block_`。
    /// - 判定 / Assertion: 几何计算成功，且算出的用户块末尾不超过 `base + need`。
    #[test]
    fn needed_span_is_safe_upper_bound_() {
        let page = TestPage::new_(4096);
        let page_ref = page.page_ref_();
        let layout = Layout::from_size_align(100, 64).expect("布局合法");
        let need = needed_span_(layout);
        // SAFETY: 页与 cell 范围由测试页保证。
        let base = unsafe { (*page_ref.state_.get()).base_ };
        let end = base.checked_add(need).expect("不溢出");
        // SAFETY: base 是首个可分配 cell，end 不超过页容量。
        let geometry = unsafe { Page::layout_in_block_(page.page, base, end, layout) };
        let (_, end_cell) = geometry.expect("need 上界内应当能放下");
        assert!(end_cell <= end);
    }

    /// 测试目标：BlockHeader 与 Page 头的静态尺寸约定成立。
    /// Test goal: The static size assumptions for BlockHeader and Page hold.
    /// - 手段 / Method: 检查 `size_of::<BlockHeader>()` 与 `Page::CELLS`。
    /// - 判定 / Assertion: BlockHeader 大小等于指针宽度；Page 头 cell 数在 1 到
    ///   `MAX_PAGE_CELLS` 之间，且与向上取整公式一致。
    #[test]
    fn layout_constants_are_consistent() {
        assert_eq!(mem::size_of::<BlockHeader>(), PTR);
        assert_eq!(Page::CELLS, mem::size_of::<Page>().div_ceil(PTR));
        assert_eq!(mem::size_of::<PageState>(), 8);
        assert_eq!(ORDER_MASK, 0x7FFF);
        assert_eq!(FREE_BIT, 0x8000);
    }
}
