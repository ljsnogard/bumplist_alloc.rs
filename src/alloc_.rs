//! `BumpListAlloc`：链表锁 + 每页页锁的固定页 bump 分配器。
// qual:allow(srp, file_length=1150) reason: "BumpListCore 的方法共享私有字段与锁，拆模块会削弱封装"

use alloc::alloc::Global;
use core::{
    alloc::{AllocError, Allocator, AllocatorClone, Layout},
    cell::UnsafeCell,
    hint::spin_loop,
    marker::PhantomData,
    mem,
    num::NonZero,
    ptr::NonNull,
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
};

use crate::big_page_::{BigGeometry, BigPage, BigPageHeader};
use crate::{
    error_::BumpListAllocError,
    free_list_::{AllocStrategy, FreeListConfig, FreeListMode, FreeListStrategy, NoFreeList},
    init_page_::InitPage,
    page_::{CLEANING, CellIndex, Page, UNLINKING, needed_span_},
    page_index_::{INDEX_NONE, PAGE_CLASSES, PageIndex, class_of_},
    page_size_::PageSize,
    state_::{CoreLockGuard, CoreState},
};
#[cfg(feature = "tree_index")]
use bplustree_cmp::{BTree, OrdComparer};

/// B 树索引键：`(空闲块 span, 页地址, 块头 cell)`。按此字典序排列即以 span 为主序，
/// 从而用 `range((needed, 0, 0)..)` 直接定位最小的可容纳空闲块（best-fit）。
#[cfg(feature = "tree_index")]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct TreeKey {
    span_: CellIndex,
    cell_: CellIndex,
    page_: usize,
}

/// `TreeFit` 策略使用的 B 树：键为 [`TreeKey`]，值为 `()`。
#[cfg(feature = "tree_index")]
type FreeTree = BTree<8, OrdComparer<TreeKey>, TreeKey, ()>;

/// Page 链表的头尾；由 Core 的 list lock 保护。
struct PageList {
    head_: Option<NonNull<Page>>,
    tail_: Option<NonNull<Page>>,
}

impl PageList {
    /// 空链表；大页链表初始化使用。
    const fn empty_() -> Self {
        Self {
            head_: None,
            tail_: None,
        }
    }

    const fn with_root_(root: NonNull<Page>) -> Self {
        Self {
            head_: Some(root),
            tail_: Some(root),
        }
    }
}

/// 释放主路径：由用户块首址反查 Page 与块头，把块归还给页。
///
/// 不依赖 `BumpListCore` 的字段，因此作为自由函数放在 Core 之外；这样 Core 的
/// LCOM4 不会被一个“不碰任何字段”的方法拉成两个簇。
///
/// # Safety
///
/// 必须满足 [`Allocator::deallocate`] 的契约：`ptr` 是通过本 allocator 与 `layout`
/// 分配的当前块。
unsafe fn deallocate_(ptr: NonNull<u8>, layout: Layout) {
    if layout.size() == 0 {
        return;
    }
    // SAFETY: 块仍然活跃；由用户块首址反推 Page 与块头（含对齐 padding 的情况）。
    let (page, header_cell) = unsafe { Page::locate_block_(ptr) };
    // `release_page_` 在页变空时会通过 Page 的 owner 指针把回收升级给本分配器。
    let _ = Page::release_page_(page, header_cell);
}

/// 与 `A` 无关的分配器核心：页大小、共享状态、页链表与页 backing。
///
/// Core 位于第一页内存中的 [`InitPage<A>`] 里，Page 的 owner 指向它。它与底层分配器
/// `A` 的相对位置在构造后固定：backing 字段保存一个指向 `A` 的 `NonNull<dyn Allocator>`
/// （fat 指针，所占空间与原来的两个函数指针相同），不再需要“整分配器自指针”和
/// `offset_of!`，也不需要单态化函数指针。
///
/// [`CoreState`] 用一个 `AtomicUsize` 同时保存句柄引用计数与两把锁的标记：最高位是
/// list lock，次高位是 backing lock。`A: Send` 只保证 A 可以独占地在任意线程使用；
/// backing lock 串行化所有对 A 的 allocate / deallocate 调用，因此 A 不需要 `Sync`。
#[repr(C)]
pub(crate) struct BumpListCore {
    /// 第一页的 Page 首地址；它始终留在链表中，永远不会被归还。
    root_page_: NonNull<Page>,
    /// 指向第一页 `MaybeUninit<A>` 槽的 fat 指针；构造完成后有效，析构时先于 `A`
    /// 被移出而失效。
    backing_: NonNull<dyn Allocator>,
    inner_: UnsafeCell<PageList>,
    /// 大页链表；与 `inner_` 完全分离，和保护 `inner_` 的 list lock 共用同一把锁。
    ///
    /// 始终存在；`big_page_` 为 `false` 时保持空链表。它带来固定的 16 字节 Core 元数据，
    /// 但不会进入普通页的分配 / 释放热路径。
    big_: UnsafeCell<PageList>,
    /// 低位引用计数；最高两位分别是 list / backing lock 标记。
    state_: CoreState,
    /// tail 的原子提示：快路径只读它、不取 list lock；只在 list lock 下更新。
    ///
    /// 读侧用 `SeqCst`，与 [`BumpListCore::active_`] 的计数一起构成
    /// Dekker 排除：drain 检查到 `active_ == 0` 时，任何「读到旧 tail 提示」的快路径
    /// 读者都已经退出，因此 pending 页可以安全归还。
    tail_hint_: AtomicPtr<Page>,
    /// 已进入 allocator、还可能访问 Page / pending / tail_hint 的**分配**操作数。
    ///
    /// 只有会读 `tail_hint_` 的分配入口计入：它们可能持有已摘链的 Page 指针，
    /// pending 的归还要等 `active_ == 0`。释放路径不计数，它在页锁内串行化，
    /// 并由清理时先取链表锁来排除竞争。
    active_: AtomicUsize,
    /// 已摘链、等待 `active_ == 0` 时归还的空页链表；由 list lock 保护。
    ///
    /// 复用 `Page.links_.next_` 串链；这些页的 `used_` 都是 [`UNLINKING`]，不可从
    /// `tail_hint_` 或主链表再次到达。
    pending_: UnsafeCell<Option<NonNull<Page>>>,
    /// pending 链表的尾（最旧页）；由 list lock 保护，归还时从尾部取。
    pending_tail_: UnsafeCell<Option<NonNull<Page>>>,
    /// pending 页数；修改在 list lock 内完成，读取允许无锁（只用于廉价判断是否要 drain）。
    pending_len_: AtomicUsize,
    page_size_: PageSize,
    /// free-list 的运行时配置（模式 + 选页/选块钩子）。
    free_list_: FreeListConfig,
    /// 页级索引扩展区指针；非索引模式为 `None`。它指向第一页 backing 内、Page 区
    /// 之后的扩展区，生命周期与 Core 相同。
    index_: Option<NonNull<PageIndex>>,
    /// `TreeFit` 策略的全局 B 树索引（由 list lock 保护）。
    #[cfg(feature = "tree_index")]
    free_tree_: UnsafeCell<FreeTree>,
}

/// 强制抢占钩子（仅测试编译）：让快路径在「读到 tail_hint」与「抢页锁」之间停住。
#[cfg(test)]
pub(crate) static HINT_PAUSE_: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// 快路径已经停在钩子里的标志（仅测试编译）。
#[cfg(test)]
pub(crate) static HINT_PAUSED_: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// [`BumpListCore::active_`] 的 RAII guard：进入时 +1，最后一次 Page 访问结束后 -1。
///
/// 用 guard 而不是手工配对，保证 panic / 提前 return 不会泄漏计数（否则 `active_`
/// 永远不为 0，pending 页就再也不会被归还）。
pub(crate) struct ActiveGuard<'a> {
    /// 计数所属的 Core。
    core_: &'a BumpListCore,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        // SeqCst：与 drain 里 `active_.load(SeqCst) == 0` 的检查构成 Dekker 排除，
        // 保证「读到旧 tail_hint」的读者一定被 drain 看到（见 issue #3 的 §1.1）。
        let previous = self.core_.active_.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(previous > 0, "active 计数下溢");
    }
}

impl BumpListCore {
    /// 用页大小、第一页指针、backing fat 指针与 free-list 配置构造核心。
    ///
    /// 调用方必须已经写入 `A`，并且 `backing` 指向该 `A`；`root_page` 必须位于
    /// `backing` 所在的第一页起始处。容量校验在 [`InitPage::new_`] 中完成。
    // qual:allow(complexity, error_handling) reason: "BTree::new 只在 CHUNK_SIZE 小于节点大小时失败，BTree<8> 的默认配置在编译期恒合法"
    pub(crate) fn new_(
        page_size: PageSize,
        root_page: NonNull<Page>,
        backing: NonNull<dyn Allocator>,
        free_list: FreeListConfig,
        index: Option<NonNull<PageIndex>>,
    ) -> Self {
        Self {
            root_page_: root_page,
            backing_: backing,
            inner_: UnsafeCell::new(PageList::with_root_(root_page)),
            big_: UnsafeCell::new(PageList::empty_()),
            state_: CoreState::new(),
            tail_hint_: AtomicPtr::new(root_page.as_ptr()),
            active_: AtomicUsize::new(0),
            pending_: UnsafeCell::new(Option::None),
            pending_tail_: UnsafeCell::new(Option::None),
            pending_len_: AtomicUsize::new(0),
            page_size_: page_size,
            free_list_: free_list,
            index_: index,
            #[cfg(feature = "tree_index")]
            free_tree_: UnsafeCell::new(match FreeTree::new() {
                Ok(tree) => tree,
                Err(_) => unreachable!("TreeKey 布局总是合法"),
            }),
        }
    }

    /// 当前实例的页大小。
    pub(crate) fn page_size_(&self) -> PageSize {
        self.page_size_
    }

    /// free-list 的实现模式。
    pub(crate) fn free_list_mode_(&self) -> FreeListMode {
        self.free_list_.mode_
    }

    /// 当前实例是否启用锁自由 bump 快路径（`used_` 原子 CAS）。
    ///
    /// 只对 `NoFreeList`（free-list 关闭）且未启用大页的实例开启；其它模式保持
    /// 链表锁 + 页锁的原有语义，避免把 free-list 的块头合并 / 大页回收混进来。
    pub(crate) fn lock_free_bump_enabled_(&self) -> bool {
        self.free_list_.mode_ == FreeListMode::Off && !self.free_list_.big_page_
    }

    /// 当前实例是否启用大页策略。
    pub(crate) fn big_page_enabled_(&self) -> bool {
        self.free_list_.big_page_
    }

    /// 第一页 backing 申请 / 归还使用的字节数。
    ///
    /// 页级索引模式在 Page 区之后追加一段 [`PageIndex`] 扩展区；这段内存不属于
    /// 可分配 cell，因此不会改变第一页容量，也不会增加峰值页数。其它模式与原来的
    /// `page_size` 完全一致。
    pub(crate) fn root_alloc_bytes_(&self) -> usize {
        let extra = if self.free_list_.mode_.indexed() {
            PageIndex::BYTES
        } else {
            0
        };
        self.page_size_.bytes() + extra
    }

    fn lock_list_(&self) -> CoreLockGuard<'_> {
        self.state_.lock_list_()
    }

    fn lock_backing_(&self) -> CoreLockGuard<'_> {
        self.state_.lock_backing_()
    }

    /// 增加一个 `BumpListAlloc` 句柄引用。
    pub(crate) fn clone_ref_(&self) {
        self.state_.clone_ref_()
    }

    /// 减少一个句柄引用；返回是否已经是最后一个句柄。
    pub(crate) fn release_ref_(&self) -> bool {
        self.state_.release_ref_()
    }

    /// 申请一个普通 Page 并初始化 Page 头；不挂链。
    ///
    /// 普通页按 `align_of::<Page>()` 对齐，首个可分配 cell 是 `Page::CELLS`；第一页
    /// 的元数据更多，由 [`InitPage`] 单独初始化。
    fn create_page_(&self) -> Result<NonNull<Page>, AllocError> {
        let page_bytes = self.page_size_.bytes();
        let layout =
            Layout::from_size_align(page_bytes, mem::align_of::<Page>()).map_err(|_| AllocError)?;
        // SAFETY: backing 在第一页构造后一直指向仍然存活、位于第一页内的 A；
        // backing lock 串行化所有对 A 的调用，因此 A 只需要 `Send`。
        let mem = {
            let _guard = self.lock_backing_();
            unsafe { self.backing_.as_ref() }.allocate(layout)
        }?;
        let page_mem = NonNull::slice_from_raw_parts(mem.cast::<u8>(), page_bytes);
        // SAFETY: page_mem 是刚申请、恰好 page_bytes 字节、按 Page 对齐的独占内存；
        // Page 头占用不超过 page_bytes。
        Ok(
            unsafe {
                Page::init_in_place_(page_mem, NonNull::from(self), Page::CELLS as CellIndex)
            },
        )
    }

    /// 归还一个已摘链、已 drain 的普通 Page。
    ///
    /// 第一页（root）永远不经过这里：它包含 Core 与 A，只能在
    /// [`InitPage::drop_in_place_`] 中用移出的 A 归还。
    fn dealloc_page_(&self, page: NonNull<Page>) {
        debug_assert_ne!(
            page, self.root_page_,
            "the root page must never be deallocated here"
        );
        // SAFETY: page 由 create_page_ 以同一布局申请，且调用方保证已摘链、无页锁持有者。
        let layout = unsafe {
            Layout::from_size_align_unchecked(self.page_size_.bytes(), mem::align_of::<Page>())
        };
        // SAFETY: page/layout 来自本分配器，A 先于 Core 存续；
        // backing lock 串行化所有对 A 的调用，因此 A 只需要 `Send`。
        {
            let _guard = self.lock_backing_();
            let backing = unsafe { self.backing_.as_ref() };
            // SAFETY: 由调用方保证 page/layout 契约。
            unsafe { backing.deallocate(page.cast::<u8>(), layout) };
        }
    }

    /// 进入 active 计数，返回 RAII guard。
    ///
    /// 必须在第一次可能访问 `tail_hint_` / Page 之前调用；退出（guard Drop）发生在
    /// 最后一次 Page 访问之后。
    pub(crate) fn active_enter_(&self) -> ActiveGuard<'_> {
        self.active_.fetch_add(1, Ordering::SeqCst);
        ActiveGuard { core_: self }
    }

    /// 把已摘链的空页压入 pending 链表。
    ///
    /// 调用方必须持有链表锁，且 `page` 已经标记为 [`UNLINKING`]（不可再被分配）。
    fn push_pending_(&self, page: NonNull<Page>) {
        // SAFETY: 调用方持有链表锁；page 已摘链，links_ 没有并发写。
        let head = unsafe { &mut *self.pending_.get() };
        // SAFETY: 三个 UnsafeCell 字段互不重叠，且都在链表锁保护下。
        let tail = unsafe { &mut *self.pending_tail_.get() };
        let len = &self.pending_len_;
        // SAFETY: page 已摘链，links_ 由链表锁保护；pending 链复用 links_。
        unsafe {
            page.as_ref().set_prev_(Option::None);
            page.as_ref().set_next_(*head);
        }
        match *head {
            // SAFETY: 旧头在 pending 链上，链表锁保护 links_。
            Option::Some(old_head) => unsafe { old_head.as_ref().set_prev_(Option::Some(page)) },
            Option::None => *tail = Option::Some(page),
        }
        *head = Option::Some(page);
        len.fetch_add(1, Ordering::Relaxed);
    }

    /// 从 pending 链头取最新页（用于复用）；调用方持有链表锁。
    fn detach_pending_newest_(&self) -> Option<NonNull<Page>> {
        // SAFETY: 调用方持有链表锁。
        let head = unsafe { &mut *self.pending_.get() };
        let page = (*head)?;
        // SAFETY: page 在 pending 链上；链表锁保护 links_。
        let next = unsafe { page.as_ref().next_() };
        *head = next;
        match next {
            // SAFETY: 新头在 pending 链上，链表锁保护 links_。
            Option::Some(next_page) => unsafe { next_page.as_ref().set_prev_(Option::None) },
            // SAFETY: 链表已空，尾也要清空。
            Option::None => unsafe { *self.pending_tail_.get() = Option::None },
        }
        self.pending_len_.fetch_sub(1, Ordering::Relaxed);
        // SAFETY: 链表锁保护 links_；摘下的页不再与链相连。
        unsafe {
            page.as_ref().set_prev_(Option::None);
            page.as_ref().set_next_(Option::None);
        }
        Option::Some(page)
    }

    /// 从 pending 链尾取最旧页（用于归还）；调用方持有链表锁。
    fn detach_pending_oldest_(&self) -> Option<NonNull<Page>> {
        // SAFETY: 调用方持有链表锁。
        let tail = unsafe { &mut *self.pending_tail_.get() };
        let page = (*tail)?;
        // SAFETY: page 在 pending 链上；链表锁保护 links_。
        let prev = unsafe { page.as_ref().prev_() };
        *tail = prev;
        match prev {
            // SAFETY: 新尾在 pending 链上，链表锁保护 links_。
            Option::Some(prev_page) => unsafe { prev_page.as_ref().set_next_(Option::None) },
            // SAFETY: 链表已空，头也要清空。
            Option::None => unsafe { *self.pending_.get() = Option::None },
        }
        self.pending_len_.fetch_sub(1, Ordering::Relaxed);
        // SAFETY: 链表锁保护 links_；摘下的页不再与链相连。
        unsafe {
            page.as_ref().set_prev_(Option::None);
            page.as_ref().set_next_(Option::None);
        }
        Option::Some(page)
    }

    /// 在持有链表锁的前提下尝试归还全部 pending 页。
    ///
    /// 只有 `active_ == 0` 才真正 free：此刻没有快路径读者可能还持有 pending 页指针。
    /// free 仍在链表锁内完成，因此正在 `cleanup_empty_page_` 里解引用 Page 的线程
    /// （它们先取链表锁）不会与本函数竞争。
    ///
    /// 锁序为「链表锁 → backing lock」，与析构路径一致。
    fn take_drainable_pending_locked_(&self) -> Option<NonNull<Page>> {
        if self.active_.load(Ordering::SeqCst) != 0 {
            // 有读者在窗口内：把页留在 pending，等下一次页变空时再试。
            return Option::None;
        }
        // 把 pending 里的空页全部串成待归还链。
        let mut detached = Option::None;
        while let Option::Some(page) = self.detach_pending_oldest_() {
            // SAFETY: page 已从 pending 摘下，独占其 links_；串成待归还链。
            unsafe {
                page.as_ref().set_prev_(Option::None);
                page.as_ref().set_next_(detached);
            }
            detached = Option::Some(page);
        }
        detached
    }

    /// 归还一条由 [`BumpListCore::take_drainable_pending_locked_`] 取出的链。
    ///
    /// 调用方在链表锁内调用，此时没有其它线程能访问这些页。
    fn free_detached_pages_(&self, mut cursor: Option<NonNull<Page>>) {
        while let Option::Some(page) = cursor {
            // SAFETY: page 在待归还链上，已从 pending 摘除，不再被并发访问。
            cursor = unsafe { page.as_ref().next_() };
            self.dealloc_page_(page);
        }
    }

    /// 当前 pending 页数（crate 内部 / 测试观察用）。
    #[cfg(test)]
    pub(crate) fn pending_len_(&self) -> usize {
        self.pending_len_.load(Ordering::Relaxed)
    }

    /// 析构时归还全部 pending 页（独占访问，不需要链表锁）。
    fn free_pending_exclusive_(&mut self) {
        // SAFETY: `&mut self` 且析构路径独占；pending 链不再被并发访问。
        let _ = self.pending_tail_.get_mut().take();
        self.pending_len_.store(0, Ordering::Relaxed);
        let mut cursor = core::mem::take(self.pending_.get_mut());
        while let Option::Some(page) = cursor {
            // SAFETY: page 在 pending 链上，独占访问。
            cursor = unsafe { page.as_ref().next_() };
            self.dealloc_page_(page);
        }
    }

    /// 把新页追加到 `tail` 之后，并更新 `head_` / `tail_`。
    ///
    /// 调用方必须持有链表锁。普通页链表请用 [`BumpListCore::link_normal_after_`]，
    /// 它同时同步 `tail_hint_`；大页链表用本函数，不碰普通页提示。
    fn link_after_(inner: &mut PageList, tail: Option<NonNull<Page>>, page: NonNull<Page>) {
        // SAFETY: 调用方持有链表锁；page 是新页，尚未共享。
        let page_ref = unsafe { page.as_ref() };
        unsafe {
            page_ref.set_prev_(tail);
            page_ref.set_next_(None);
        }
        match tail {
            // SAFETY: tail 仍在链表上；链表锁保证没有并发摘链。
            Some(tail_page) => unsafe { tail_page.as_ref().set_next_(Some(page)) },
            None => inner.head_ = Some(page),
        }
        inner.tail_ = Some(page);
    }

    /// 普通页链表：挂链并同步 `tail_hint_`。
    ///
    /// 调用方必须持有链表锁。`SeqCst` 与 `active_` 的计数一起构成 Dekker 排除
    /// drain 看到 `active_ == 0` 时，读到旧提示的读者都已退出。
    fn link_normal_after_(
        &self,
        inner: &mut PageList,
        tail: Option<NonNull<Page>>,
        page: NonNull<Page>,
    ) {
        Self::link_after_(inner, tail, page);
        self.tail_hint_.store(page.as_ptr(), Ordering::SeqCst);
    }

    /// 普通页链表：摘链并同步 `tail_hint_`。
    ///
    /// 调用方必须持有链表锁。摘链后 `tail_` 可能变化，因此无条件回写提示。
    fn unlink_normal_(&self, inner: &mut PageList, page: NonNull<Page>) {
        Self::unlink_(inner, page);
        self.tail_hint_.store(
            inner.tail_.map_or(core::ptr::null_mut(), NonNull::as_ptr),
            Ordering::SeqCst,
        );
    }

    /// 把 Page 从链表摘下。
    ///
    /// 调用方必须持有链表锁，且 `page` 必须在链表上。
    fn unlink_(inner: &mut PageList, page: NonNull<Page>) {
        // SAFETY: 调用方持有链表锁；page 在链表上。
        let page_ref = unsafe { page.as_ref() };
        // SAFETY: 链表锁保证 links_ 没有并发写。
        let (prev, next) = unsafe { (page_ref.prev_(), page_ref.next_()) };
        match prev {
            // SAFETY: 邻居仍在链表上。
            Some(prev_page) => unsafe { prev_page.as_ref().set_next_(next) },
            None => inner.head_ = next,
        }
        match next {
            // SAFETY: 邻居仍在链表上。
            Some(next_page) => unsafe { next_page.as_ref().set_prev_(prev) },
            None => inner.tail_ = prev,
        }
        // SAFETY: 链表锁保护；摘链后清空本页链接，避免误用。
        unsafe {
            page_ref.set_prev_(None);
            page_ref.set_next_(None);
        }
    }

    /// 从 pending 取一个空页复用；调用方持有链表锁。
    ///
    /// 返回的页已复位成空页、links 已清空，但尚未挂回主链。若没有 pending 页返回
    /// [`None`]，由调用方向 backing 申请新页。
    ///
    /// 复用安全的前提：页的内存地址在 pending 期间保持不变（不会被 free 后重分配成
    /// 另一个 Page），因此陈旧 `tail_hint` 读者即使命中本页，也只会看到复位后的
    /// `used_`，并在页锁内与本次分配串行化，不会造成双重分配。
    fn pop_pending_page_locked_(&self) -> Option<NonNull<Page>> {
        let head = self.detach_pending_newest_()?;
        // SAFETY: 页仍存活（刚从 pending 摘下），已摘链、无存活块，且处于封印状态。
        let head_ref = unsafe { head.as_ref() };
        // `used_` 是原子的，陈旧读者拿着的是旧值，CAS 会失败；直接复位。
        unsafe { head_ref.reset_sealed_() };
        Option::Some(head)
    }

    /// 在链表锁内创建新页、完成本次分配并挂到 `tail` 之后。
    fn create_page_and_alloc_locked_(
        &self,
        inner: &mut PageList,
        tail: Option<NonNull<Page>>,
        layout: Layout,
    ) -> Result<NonNull<u8>, AllocError> {
        // 慢路径优先复用 pending 里的空页，而不是向 backing 要新页。
        let reused = if self.lock_free_bump_enabled_() {
            self.pop_pending_page_locked_()
        } else {
            Option::None
        };
        let page = match reused {
            Option::Some(page) => page,
            Option::None => self.create_page_()?,
        };
        // SAFETY: page 有效（新建且独占，或刚从 pending 摘下）。
        let page_ref = unsafe { page.as_ref() };
        let tracked = self.free_list_.mode_.uses_free_chain();
        // 复用页可能仍被快路径读者的陈旧 tail_hint 指向，因此用 CAS 预约；
        // 新建页尚未共享，可以无锁独占分配。
        let ptr = if reused.is_some() {
            self.allocate_on_page_cas_(page, layout)
        } else if tracked {
            page_ref.try_alloc_tracked_(page, layout, true)
        } else {
            // SAFETY: page 刚创建、尚未挂链，独占访问。
            unsafe { page_ref.try_alloc_locked_(page, layout) }
        };
        let Some(ptr) = ptr else {
            if reused.is_some() {
                // 理论上不可达（`fits_page_` 已保证布局能放进普通页）；把页还给 pending，
                // 不能 free：陈旧 tail_hint 读者可能仍持有本页指针。
                // 复位后 used_ == 0（除非有陈旧读者抢先分配，那就不归还）。
                let used = unsafe { page_ref.used_atomic_() };
                if used != UNLINKING
                    && unsafe { page_ref.returned_atomic_() } == used
                    && unsafe { page_ref.seal_if_empty_(used) }
                {
                    self.push_pending_(page);
                }
            } else {
                self.dealloc_page_(page);
            }
            return Err(AllocError);
        };
        self.link_normal_after_(inner, tail, page);
        Ok(ptr)
    }

    /// 在链表锁内从旧页里找还有 bump 空间且能放下 `layout` 的页。
    ///
    /// 分配器通常只在 tail 页 bump；tail 放不下时旧页可能还留有不足以放当时大请求、
    /// 但足以放更小请求的空隙。按链头到链尾扫描一次，把这些残余空隙利用起来，可以
    /// 显著减少“大请求开新页后，小请求无法回填”造成的页浪费。这里只做 bump 分配，
    /// 不触碰空闲链 / 页级索引。
    ///
    /// 调用方必须持有链表锁；本方法对每页只用 `try_lock`。
    fn scan_bump_page_locked_(
        &self,
        layout: Layout,
        skip: NonNull<Page>,
    ) -> Option<(NonNull<Page>, NonNull<u8>)> {
        // SAFETY: 调用方持有链表锁。
        let inner = unsafe { &*self.inner_.get() };
        // 从 tail 向前扫：新开页通常由「放不下的大请求」触发，刚创建的旧页往往还留着
        // 可容纳小请求的 bump 空隙，反向扫描通常几步就能命中。
        let mut cursor = inner.tail_;
        while let Option::Some(page) = cursor {
            // SAFETY: 链表锁保证 page 存活。
            let page_ref = unsafe { page.as_ref() };
            // SAFETY: 链表锁保证 links_ 没有并发写。
            let prev = unsafe { page_ref.prev_() };
            if page != skip
                && let Option::Some(guard) = page_ref.try_lock_()
            {
                // SAFETY: 持有页锁，page 有效。
                let ptr = unsafe {
                    page_ref.try_alloc_locked_tracked_(
                        page,
                        layout,
                        self.free_list_.mode_.uses_free_chain(),
                    )
                };
                drop(guard);
                if let Option::Some(ptr) = ptr {
                    return Option::Some((page, ptr));
                }
            }
            cursor = prev;
        }
        Option::None
    }

    /// 单块是否能**保证**放进一个全新的普通页（含对齐 padding 的安全上界）。
    ///
    /// 普通页的可用 span 是 `page_size.cells() - Page::CELLS`；[`needed_span_`]
    /// 给出“块头 + 对齐 padding + 数据 cell”的保守上界。该判断没有分支，避免在
    /// 每次分配时按 `align` 走两条路径；`align <= PTR` 时与旧的 size-only 判断等价。
    ///
    /// 第一页因为要容纳 `InitPage<A>`，实际容量更小；它在分配失败时走
    /// “容量不足则追加普通页”的专门判断，不依赖这里。
    fn fits_page_(&self, layout: Layout) -> bool {
        let max_span = self.page_size_.cells().saturating_sub(Page::CELLS);
        (needed_span_(layout) as usize) <= max_span
    }

    /// 大页分配：超页请求独立申请一块 backing 内存并构造单块 Page。
    ///
    /// 大页挂在独立的 `big_` 链表尾部，与普通页的 `inner_` 链表完全分离；因此普通页
    /// 分配路径的 `tail_` 永远不会指向大页，空页缓存策略也看不到大页。块释放后由
    /// [`BumpListCore::cleanup_empty_big_page_`] 立即摘链归还 backing。
    #[cold]
    fn allocate_big_(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let geometry = BigGeometry::new_(layout).ok_or(AllocError)?;
        let raw = {
            let _guard = self.lock_backing_();
            // SAFETY: backing 在第一页构造后一直指向仍然存活的 A；backing lock
            // 串行化所有对 A 的调用，因此 A 只需要 `Send`。
            unsafe { self.backing_.as_ref() }.allocate(geometry.alloc_layout_())?
        };
        let raw = raw.cast::<u8>();
        // SAFETY: raw 来自 geometry.alloc_layout_ 的申请，仍然独占；几何已校验。
        let Some((base, user)) = (unsafe { geometry.place_(raw) }) else {
            // 理论上不可达；仍然按失败路径归还 raw，避免泄漏。
            let _guard = self.lock_backing_();
            // SAFETY: raw / layout 与上面的申请完全一致，且只归还一次。
            unsafe {
                self.backing_
                    .as_ref()
                    .deallocate(raw, geometry.alloc_layout_())
            };
            return Err(AllocError);
        };
        // SAFETY: base/user/raw 来自同一几何；core 位于第一页，地址在 arena 生命周期内
        // 稳定；初始化发生在挂链之前，没有并发访问。
        let page = unsafe { BigPageHeader::init_(base, raw, &geometry, NonNull::from(self)) };

        let list_guard = self.lock_list_();
        // SAFETY: 持有链表锁；big_ 只由本锁保护。
        unsafe {
            let big = &mut *self.big_.get();
            let tail = big.tail_;
            Self::link_after_(big, tail, page);
        }
        drop(list_guard);

        Ok(Self::slice_(user, layout.size()))
    }

    /// 回收一个刚变空的大页：确认空页后从 `big_` 链表摘除并立即归还 backing。
    ///
    /// 大页不参与“最多缓存一个空页”的策略：它的尺寸差异大，缓存会长期占住大块内存。
    #[cold]
    fn cleanup_empty_big_page_(&self, page: NonNull<Page>) {
        let list_guard = self.lock_list_();
        // SAFETY: 调用方保证 page 仍然有效（大页的块刚刚归还）。
        let page_ref = unsafe { page.as_ref() };
        let page_guard = page_ref.lock_();
        // SAFETY: 持有页锁；大页不在 inner_ 链表中，不会被普通分配复用。
        if unsafe { !page_ref.empty_locked_() } {
            drop(page_guard);
            drop(list_guard);
            return;
        }
        // SAFETY: 持有链表锁；大页在 big_ 链表上。
        unsafe {
            let big = &mut *self.big_.get();
            debug_assert!(
                big.head_ == Some(page) || page_ref.prev_().is_some() || page_ref.next_().is_some(),
                "the big page must be linked before cleanup"
            );
            Self::unlink_(big, page);
        }
        drop(page_guard);
        drop(list_guard);
        self.dealloc_big_page_(page);
    }

    /// 归还一个已摘链的大页。
    #[cold]
    fn dealloc_big_page_(&self, page: NonNull<Page>) {
        // SAFETY: page 是已摘链、仍然存活的大页；dealloc_parts_ 只读取页头字段。
        let (raw, layout) = unsafe { BigPageHeader::dealloc_parts_(page) };
        // SAFETY: raw/layout 来自本分配器的 backing，且只归还一次；backing lock
        // 串行化所有对 A 的调用。
        let _guard = self.lock_backing_();
        unsafe { self.backing_.as_ref().deallocate(raw, layout) };
    }

    /// 零尺寸分配：不创建 Page，返回按对齐的悬垂地址。
    fn zero_sized_(align: usize) -> Result<NonNull<[u8]>, AllocError> {
        let Some(align) = NonZero::new(align) else {
            return Err(AllocError);
        };
        let ptr = NonNull::<u8>::without_provenance(align);
        Ok(NonNull::slice_from_raw_parts(ptr, 0))
    }

    fn slice_(ptr: NonNull<u8>, len: usize) -> NonNull<[u8]> {
        NonNull::slice_from_raw_parts(ptr, len)
    }

    /// 从各页的空闲链中选页并分配（free-list 复用）。
    ///
    /// 持有链表锁扫描所有页，用 `prefer_page_` 选「最优且能容纳」的页；再 `try_lock` 该
    /// 页并在页锁内从空闲链分配（含拆分）。找不到可容纳的空闲块时返回 [`None`]，由调用
    /// 方回退到 bump 路径。
    fn allocate_free_list_(&self, layout: Layout) -> Option<NonNull<u8>> {
        loop {
            let list_guard = self.lock_list_();
            let best = self.scan_best_page_locked_(layout);
            let Some(best_page) = best else {
                drop(list_guard);
                return None;
            };
            // SAFETY: best_page 在链表上，链表锁保证其存活。
            let page_ref = unsafe { best_page.as_ref() };
            // 持有链表锁时只 try_lock；失败则释放链表锁后重试。
            let Some(page_guard) = page_ref.try_lock_() else {
                drop(list_guard);
                spin_loop();
                continue;
            };
            drop(list_guard);

            // SAFETY: 持有页锁，页不会被摘链释放；从该页空闲链分配（含拆分）。
            let ptr = unsafe {
                page_ref.try_alloc_free_locked_(
                    best_page,
                    layout,
                    self.free_list_.prefer_block_,
                    false,
                )
            };
            drop(page_guard);
            if let Some(ptr) = ptr {
                return Some(ptr);
            }
            // 竞争导致该页空闲链变化：重试。
            spin_loop();
        }
    }

    /// 在链表锁内扫描所有页，返回「最优先且空闲链能容纳 `layout`」的页。
    ///
    /// 对每页 `try_lock` 读其 `returned_` 与空闲链；拿不到页锁的页跳过（正被并发分配 /
    /// 释放）。用 `prefer_page_` 比较候选页的空闲 cell 数。没有可用页时返回 [`None`]。
    fn scan_best_page_locked_(&self, layout: Layout) -> Option<NonNull<Page>> {
        // SAFETY: 调用方持有链表锁。
        let inner = unsafe { &*self.inner_.get() };
        let mut cursor = inner.head_;
        let mut best: Option<(NonNull<Page>, CellIndex)> = None;
        while let Option::Some(page) = cursor {
            if let Option::Some(free_cells) = Self::fitting_page_key_(page, layout) {
                match best {
                    Option::None => best = Option::Some((page, free_cells)),
                    Option::Some((_, best_free)) => {
                        if (self.free_list_.prefer_page_)(free_cells, best_free) {
                            best = Option::Some((page, free_cells));
                        }
                    }
                }
            }
            // SAFETY: 链表锁保证 page 存活且 links_ 没有并发写。
            cursor = unsafe { page.as_ref().next_() };
        }
        best.map(|(page, _)| page)
    }

    /// 尝试锁住一页并返回其「可容纳 `layout`」的页级 key（空闲 cell 数）；否则 [`None`]。
    ///
    /// 拿不到页锁的页直接跳过（正被并发分配 / 释放），不阻塞链表锁。
    #[inline]
    fn fitting_page_key_(page: NonNull<Page>, layout: Layout) -> Option<CellIndex> {
        // SAFETY: 链表锁保证 page 存活。
        let page_ref = unsafe { page.as_ref() };
        let page_guard = page_ref.try_lock_()?;
        // SAFETY: 持有页锁。
        let free_cells = unsafe { page_ref.returned_locked_() };
        // SAFETY: 持有页锁；free_max_ 快速判断能否放下。
        let fits = free_cells > 0 && unsafe { page_ref.free_list_fits_locked_(layout) };
        drop(page_guard);
        if fits {
            Option::Some(free_cells)
        } else {
            Option::None
        }
    }

    /// 第一页扩展区里的页级尺寸类索引。
    ///
    /// 只有 [`FreeListMode::indexed`] 模式才会在构造时分配并初始化扩展区；其它模式
    /// 调用本方法是逻辑错误，`debug_assert` 会在测试中暴露它。
    fn page_index_(&self) -> &PageIndex {
        debug_assert!(self.free_list_.mode_.indexed());
        // SAFETY: 索引模式在构造时把第一页 backing 多申请了 `PageIndex::BYTES`
        // 字节，并在 `InitPage::new_` 中初始化；`index_` 指针在 Core 生命周期内
        // 稳定、按 `PageIndex` 对齐。
        unsafe {
            self.index_
                .expect("indexed mode must have an index")
                .as_ref()
        }
    }

    /// 第一页扩展区索引的可变视图；仅用于在链表锁内修改。
    ///
    /// # Safety
    ///
    /// 调用方必须持有链表锁（页级索引的唯一保护锁），且不得同时持有 `page_index_`
    /// 返回的共享引用。
    // 索引位于首屏扩展区、生命周期与 Core 相同；`&self` 只是访问入口，独占性由链表锁
    // 与调用方的 unsafe 契约保证，因此这里返回可变引用是安全的。
    #[allow(clippy::mut_from_ref)]
    unsafe fn page_index_mut_(&self) -> &mut PageIndex {
        debug_assert!(self.free_list_.mode_.indexed());
        // SAFETY: 由调用方保证链表锁与独占性。
        unsafe {
            self.index_
                .expect("indexed mode must have an index")
                .cast::<PageIndex>()
                .as_mut()
        }
    }

    /// 页级索引键：`Segregated` 用 `free_max_`，其它索引模式用 `returned_`。
    ///
    /// # Safety
    ///
    /// 调用方必须持有 `page` 的页锁。
    unsafe fn page_key_locked_(&self, page: NonNull<Page>) -> CellIndex {
        // SAFETY: 调用方持有页锁。
        let page_ref = unsafe { page.as_ref() };
        match self.free_list_.mode_ {
            FreeListMode::Segregated => unsafe { page_ref.free_max_locked_() },
            FreeListMode::MostFull | FreeListMode::LeastFull => unsafe {
                page_ref.returned_locked_()
            },
            _ => 0,
        }
    }

    /// 把 `page` 插入页级索引的当前尺寸类。
    ///
    /// 节点槽位用尽时页保持“未索引”状态，分配路径会回退到线性扫描；不会破坏正确性。
    ///
    /// # Safety
    ///
    /// 调用方必须同时持有链表锁与 `page` 的页锁；页级索引由链表锁保护。
    unsafe fn index_insert_(&self, page: NonNull<Page>) {
        let mode = self.free_list_.mode_;
        if !mode.indexed() {
            return;
        }
        // SAFETY: 调用方持有链表锁。
        let page_slot = unsafe { page.as_ref().index_slot_() };
        if page_slot != INDEX_NONE {
            // 已在索引中（例如同一页的重复插入防御）。
            return;
        }
        // SAFETY: 调用方持有页锁。
        let key = unsafe { self.page_key_locked_(page) };
        if key == 0 {
            return;
        }
        let class = class_of_(key);
        // SAFETY: 调用方持有链表锁。
        let index = unsafe { self.page_index_mut_() };
        let Some(slot) = index.alloc_slot_() else {
            return;
        };
        let head = index.class_head_(class);
        index.set_slot_page_(slot, page);
        index.set_slot_links_(slot, INDEX_NONE, head);
        if head != INDEX_NONE {
            let (head_prev, head_next) = index.slot_links_(head);
            debug_assert_eq!(head_prev, INDEX_NONE);
            index.set_slot_links_(head, slot, head_next);
        }
        index.set_class_head_(class, slot);
        // SAFETY: 调用方持有链表锁。
        unsafe { page.as_ref().set_index_slot_(slot) };
    }

    /// 从页级索引摘除 `page`；页不在索引中时什么也不做。
    ///
    /// # Safety
    ///
    /// 调用方必须同时持有链表锁与 `page` 的页锁。
    unsafe fn index_remove_(&self, page: NonNull<Page>) {
        // SAFETY: 调用方持有页锁。
        let slot = unsafe { page.as_ref().index_slot_() };
        if slot == INDEX_NONE {
            return;
        }
        // SAFETY: 调用方持有链表锁。
        let index = unsafe { self.page_index_mut_() };
        let Some(index_page) = index.slot_page_(slot) else {
            debug_assert!(false, "index slot has no page");
            return;
        };
        debug_assert_eq!(index_page, page);
        // SAFETY: 调用方持有页锁。
        let key = unsafe { self.page_key_locked_(page) };
        let class = class_of_(key);
        let (prev, next) = index.slot_links_(slot);
        if prev == INDEX_NONE {
            debug_assert_eq!(index.class_head_(class), slot);
            index.set_class_head_(class, next);
        } else {
            let (prev_prev, _prev_next) = index.slot_links_(prev);
            index.set_slot_links_(prev, prev_prev, next);
        }
        if next != INDEX_NONE {
            let (_next_prev, next_next) = index.slot_links_(next);
            index.set_slot_links_(next, prev, next_next);
        }
        index.free_slot_(slot);
        // SAFETY: 调用方持有链表锁。
        unsafe { page.as_ref().set_index_slot_(INDEX_NONE) };
    }

    /// 在页级索引里找「能容纳 `need` 个 cell 的最优先页」。
    ///
    /// `MostFull` / `Segregated` 从最小可用类向上找，`LeastFull` 从最大类向下找。
    fn find_indexed_page_(&self, need: CellIndex) -> Option<NonNull<Page>> {
        let start = class_of_(need);
        if self.free_list_.mode_ == FreeListMode::LeastFull {
            self.find_class_down_(start, need)
        } else {
            self.find_class_up_(start, need)
        }
    }

    /// 扫描一个尺寸类，返回该类中「最优且 `free_max_ >= need`」的页。
    #[inline]
    fn scan_indexed_class_(&self, class: usize, need: CellIndex) -> Option<NonNull<Page>> {
        let mode = self.free_list_.mode_;
        let index = self.page_index_();
        let mut best: Option<(NonNull<Page>, CellIndex)> = None;
        let mut slot = index.class_head_(class);
        while slot != INDEX_NONE {
            let next = index.slot_links_(slot).1;
            let Some(page) = index.slot_page_(slot) else {
                break;
            };
            if let Option::Some(key) = self.indexed_page_key_(page, need) {
                let better = match best {
                    Option::None => true,
                    Option::Some((_, best_key)) => match mode {
                        FreeListMode::LeastFull => key > best_key,
                        _ => key < best_key,
                    },
                };
                if better {
                    best = Option::Some((page, key));
                }
            }
            slot = next;
        }
        best.map(|(page, _)| page)
    }

    /// 尝试锁住一页并返回其页级索引 key；不满足 `free_max_ >= need` 时返回 [`None`]。
    #[inline]
    fn indexed_page_key_(&self, page: NonNull<Page>, need: CellIndex) -> Option<CellIndex> {
        // SAFETY: 链表锁保证 page 存活。
        let page_ref = unsafe { page.as_ref() };
        let page_guard = page_ref.try_lock_()?;
        // SAFETY: 持有页锁。
        let has_free = unsafe { page_ref.has_free_locked_() };
        // SAFETY: 持有页锁。
        let free_max = unsafe { page_ref.free_max_locked_() };
        let key = if has_free && free_max >= need {
            match self.free_list_.mode_ {
                FreeListMode::Segregated => Option::Some(free_max),
                _ => Option::Some(unsafe { page_ref.returned_locked_() }),
            }
        } else {
            Option::None
        };
        drop(page_guard);
        key
    }

    /// 从 `start` 类向上找第一个有可容纳页的类。
    #[inline]
    fn find_class_up_(&self, start: usize, need: CellIndex) -> Option<NonNull<Page>> {
        let mut class = self.page_index_().next_class_(start)?;
        loop {
            if let Option::Some(page) = self.scan_indexed_class_(class, need) {
                return Option::Some(page);
            }
            class += 1;
            class = self.page_index_().next_class_(class)?;
        }
    }

    /// 从 `start` 类向下找第一个有可容纳页的类（`LeastFullFirst`）。
    #[inline]
    fn find_class_down_(&self, start: usize, need: CellIndex) -> Option<NonNull<Page>> {
        let mut upper = PAGE_CLASSES - 1;
        loop {
            let class = self.page_index_().prev_class_(upper)?;
            if class < start {
                return Option::None;
            }
            if let Option::Some(page) = self.scan_indexed_class_(class, need) {
                return Option::Some(page);
            }
            if class == 0 {
                return Option::None;
            }
            upper = class - 1;
        }
    }

    /// 为索引模式选择候选页；索引槽位耗尽时允许一次线性兜底。
    ///
    /// 正常情况下索引为空意味着没有可复用页，直接回退 bump，避免每次新页分配都扫描
    /// 全部页。
    #[inline]
    fn select_indexed_page_(&self, need: CellIndex, layout: Layout) -> Option<NonNull<Page>> {
        if let Option::Some(page) = self.find_indexed_page_(need) {
            return Option::Some(page);
        }
        if !self.page_index_().overflow_() {
            return Option::None;
        }
        self.scan_best_page_locked_(layout)
    }

    /// 页级索引模式的分配入口：选页 → 摘索引 → 页锁内 best-fit 拆分 → 重新入索引。
    ///
    /// 索引节点用尽或索引里没有候选时，回退到一次线性页扫描（正确性不变，只是复杂度
    /// 退化为旧策略）。
    fn allocate_indexed_(&self, layout: Layout) -> Option<NonNull<u8>> {
        let need = needed_span_(layout);
        loop {
            let list_guard = self.lock_list_();
            let Some(page) = self.select_indexed_page_(need, layout) else {
                drop(list_guard);
                return Option::None;
            };
            // SAFETY: page 在链表上，链表锁保证其存活。
            let page_ref = unsafe { page.as_ref() };
            // 持有链表锁时只 try_lock；失败则释放链表锁后重试。
            let Some(page_guard) = page_ref.try_lock_() else {
                drop(list_guard);
                spin_loop();
                continue;
            };
            // 防御性复核：期间链表锁一直持有，其它线程无法改变空闲元数据。
            // SAFETY: 持有页锁。
            let has_free = unsafe { page_ref.has_free_locked_() };
            // SAFETY: 持有页锁。
            let free_max = unsafe { page_ref.free_max_locked_() };
            if !has_free || free_max < need {
                drop(page_guard);
                drop(list_guard);
                spin_loop();
                continue;
            }
            // SAFETY: 持有链表锁与页锁；page 若在索引中会被摘除。
            unsafe { self.index_remove_(page) };
            // SAFETY: 持有页锁；链按 span 升序，first-fit 即 best-fit。
            let ptr = unsafe {
                page_ref.try_alloc_free_locked_(page, layout, self.free_list_.prefer_block_, true)
            };
            match ptr {
                Option::Some(ptr) => {
                    // SAFETY: 持有链表锁与页锁。
                    if unsafe { page_ref.has_free_locked_() } {
                        unsafe { self.index_insert_(page) };
                    }
                    drop(page_guard);
                    drop(list_guard);
                    return Option::Some(ptr);
                }
                Option::None => {
                    // need 是安全上界，正常不会失败（例如极端对齐导致地址溢出）。
                    // 重新入索引后退出索引路径，交给 bump 路径返回错误/继续分配，
                    // 避免对同一页无限重试。
                    // SAFETY: 持有链表锁与页锁。
                    if unsafe { page_ref.has_free_locked_() } {
                        unsafe { self.index_insert_(page) };
                    }
                    drop(page_guard);
                    drop(list_guard);
                    return Option::None;
                }
            }
        }
    }

    /// 页级索引模式的释放入口：链表锁 + 页锁内「摘索引 → 合并/入链 → 重新入索引」。
    ///
    /// 锁序固定为链表锁 → 页锁；页级索引只由链表锁保护，页内空闲链只由页锁保护。
    /// 这里在持有链表锁时使用阻塞页锁：其它线程持有页锁时不会反过来等待链表锁
    /// （分配路径在持有链表锁时只使用 `try_lock`），因此不会形成 ABBA 死锁。
    ///
    /// # Safety
    ///
    /// 必须满足 `Allocator::deallocate` 的契约；`page` 是有效 Page 首指针，
    /// `header_cell` 是刚释放块的块头。
    pub(crate) unsafe fn release_indexed_page_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
    ) -> bool {
        let mode = self.free_list_.mode_;
        debug_assert!(mode.indexed());
        let list_guard = self.lock_list_();
        // SAFETY: page 有效且块刚刚释放，页不会被回收。
        let page_ref = unsafe { page.as_ref() };
        let page_guard = page_ref.lock_();
        // 若页当前在索引中，先摘除，再改空闲元数据，避免尺寸类与 key 不一致。
        // SAFETY: 持有链表锁与页锁。
        unsafe { self.index_remove_(page) };
        // SAFETY: 持有页锁；合并/入链/空页重置都在页锁内完成。
        let (became_empty, _span) =
            unsafe { page_ref.release_free_list_locked_(page, header_cell) };
        if became_empty {
            // 页级索引模式同样是「先放两把锁、再进 cleanup_empty_page_」两段式；
            // 在放页锁前声明清理所有权，防止 root 变空路径在这个窗口里把本页摘链归还。
            // SAFETY: 持有页锁，且整页已空（release_free_list_locked_ 已把 used_/returned_
            // 归零）。
            unsafe { page_ref.mark_cleaning_locked_() };
        }
        // SAFETY: 持有页锁。
        if !became_empty && unsafe { page_ref.has_free_locked_() } {
            // SAFETY: 持有链表锁与页锁。
            unsafe { self.index_insert_(page) };
        }
        drop(page_guard);
        drop(list_guard);

        if became_empty {
            // cleanup 会重新取链表锁 / 页锁并复核空页状态，必要时把页归还 backing。
            // 索引中已没有该页（free_count_ == 0）。
            self.cleanup_empty_page_(page);
        }
        became_empty
    }

    /// 把一个刚释放的块插入全局 B 树索引（`TreeFit` 模式）。
    ///
    /// 调用方必须已经释放页锁；本方法在链表锁内完成插入。
    #[cfg(feature = "tree_index")]
    pub(crate) fn tree_insert_(
        &self,
        page: NonNull<Page>,
        header_cell: CellIndex,
        span: CellIndex,
    ) {
        let _list_guard = self.lock_list_();
        // SAFETY: 持有链表锁；free_tree_ 只由链表锁保护。
        let tree = unsafe { &mut *self.free_tree_.get() };
        tree.insert(
            TreeKey {
                span_: span,
                page_: page.as_ptr() as usize,
                cell_: header_cell,
            },
            (),
        );
    }

    /// 从全局 B 树里 best-fit 选块并分配（`TreeFit` 模式）。
    ///
    /// 用 `range((min_span, 0, 0)..)` 定位最小的可容纳空闲块，摘除后页锁内 carve，拆分
    /// 出的剩余块重新入树。`min_span` 是对齐 padding 的安全上界，因此候选块必然能放下。
    #[cfg(feature = "tree_index")]
    fn allocate_tree_(&self, layout: Layout) -> Option<NonNull<u8>> {
        let min_span = (layout.align().div_ceil(crate::page_::PTR)
            + layout.size().div_ceil(crate::page_::PTR)) as CellIndex;
        loop {
            let list_guard = self.lock_list_();
            // SAFETY: 持有链表锁。
            let tree = unsafe { &mut *self.free_tree_.get() };
            let probe = TreeKey {
                span_: min_span,
                page_: 0,
                cell_: 0,
            };
            let key = tree.range(probe..).next().map(|(key, _)| *key);
            let Some(key) = key else {
                drop(list_guard);
                return None;
            };
            tree.remove(key);
            drop(list_guard);

            // 页锁内 carve。
            // SAFETY: key.page_ 来自本 allocator 的 Page 地址（树条目在链表锁内维护，
            // 且空页清理会重建树以清除失效条目）。
            let page = unsafe { NonNull::new_unchecked(key.page_ as *mut Page) };
            let page_ref = unsafe { page.as_ref() };
            let page_guard = page_ref.lock_();
            // SAFETY: 持有页锁；key.cell_ 是空闲块块头。
            let outcome = unsafe { page_ref.carve_block_locked_(page, key.cell_, layout) };
            drop(page_guard);

            let Some((ptr, remainder)) = outcome else {
                // min_span 是安全下界，理论上不会放不下；防御性重试。
                core::hint::spin_loop();
                continue;
            };
            if let Some((rem_cell, rem_span)) = remainder {
                let _list_guard = self.lock_list_();
                // SAFETY: 持有链表锁。
                let tree = unsafe { &mut *self.free_tree_.get() };
                let rem_key = TreeKey {
                    span_: rem_span,
                    cell_: rem_cell,
                    ..key
                };
                tree.insert(rem_key, ());
            }
            return Some(ptr);
        }
    }

    /// 清空并重建全局 B 树索引：扫描所有页，把 `FREE_BIT` 块重新插入。
    ///
    /// 只在整页空掉时调用，用于清除指向已重置/已归还页的失效条目。复杂度 O(总空闲块)。
    #[cfg(feature = "tree_index")]
    pub(crate) fn rebuild_tree_(&self) {
        let _list_guard = self.lock_list_();
        // SAFETY: 持有链表锁。
        let tree = unsafe { &mut *self.free_tree_.get() };
        tree.clear();
        // SAFETY: 持有链表锁。
        let inner = unsafe { &*self.inner_.get() };
        let mut cursor = inner.head_;
        while let Some(page) = cursor {
            // SAFETY: 链表锁保证 page 存活。
            let page_ref = unsafe { page.as_ref() };
            let page_guard = page_ref.lock_();
            // SAFETY: 持有页锁。
            let (base, used) = unsafe { page_ref.chain_bounds_locked_() };
            let base = base as usize;
            let end = base.saturating_add(used as usize);
            let mut cell = base;
            while cell < end {
                // SAFETY: cell 落在页内（块链不变量）。
                let header = Page::header_at_(page, cell as CellIndex);
                // SAFETY: 同上。
                let (flags, next) = unsafe { ((*header).order_flags_, (*header).next_free_) };
                if flags & crate::page_::FREE_BIT != 0 {
                    tree.insert(
                        TreeKey {
                            span_: next.saturating_sub(cell as CellIndex),
                            page_: page.as_ptr() as usize,
                            cell_: cell as CellIndex,
                        },
                        (),
                    );
                }
                cell = next as usize;
            }
            drop(page_guard);
            // SAFETY: 链表锁保证 links_ 没有并发写。
            cursor = unsafe { page_ref.next_() };
        }
    }

    /// 尝试从 free-list 复用已归还块；没有合适块时返回 [`None`]，由 bump 兜底。
    #[inline]
    fn try_allocate_free_list_(&self, layout: Layout) -> Option<NonNull<u8>> {
        match self.free_list_.mode_ {
            FreeListMode::Off => Option::None,
            FreeListMode::PerPage => self.allocate_free_list_(layout),
            FreeListMode::Segregated | FreeListMode::MostFull | FreeListMode::LeastFull => {
                self.allocate_indexed_(layout)
            }
            #[cfg(feature = "tree_index")]
            FreeListMode::Tree => self.allocate_tree_(layout),
        }
    }

    /// 分配主路径。
    ///
    /// `NoFreeList`（无大页）下，从第一次可能访问 Page 之前计入 `active_`，
    /// 直到本函数返回：这样 pending 的 free 不会发生在读者还可能持有旧 Page 指针时。
    pub(crate) fn allocate_(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Self::zero_sized_(layout.align());
        }
        let _active = if self.lock_free_bump_enabled_() {
            Option::Some(self.active_enter_())
        } else {
            Option::None
        };
        if !self.fits_page_(layout) {
            return if self.big_page_enabled_() {
                self.allocate_big_(layout)
            } else {
                Err(AllocError)
            };
        }
        if let Option::Some(ptr) = self.try_allocate_free_list_(layout) {
            return Ok(Self::slice_(ptr, layout.size()));
        }
        self.allocate_bump_(layout)
    }

    /// 在 tail 页 bump：快路径用 `used_` CAS，失败时回退持有链表锁的慢路径。
    fn allocate_bump_(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if self.lock_free_bump_enabled_()
            && let Option::Some(ptr) = self.allocate_bump_cas_(layout)
        {
            return Ok(Self::slice_(ptr, layout.size()));
        }
        self.allocate_bump_locked_(layout)
    }

    /// 默认 `NoFreeList` 的快路径：只读 `tail_hint`，用 `used_` 的 CAS 预约 bump 空间。
    ///
    /// 不取页锁、不取链表锁；拿到 `UNLINKING`（空页已封印）或页满时回退慢路径。
    ///
    /// # Safety（由调用方保证）
    ///
    /// 调用方已计入 `active_`，因此提示页在本次访问期间不会被归还 backing。
    fn allocate_bump_cas_(&self, layout: Layout) -> Option<NonNull<u8>> {
        let hint = self.tail_hint_.load(Ordering::SeqCst);
        let page = NonNull::new(hint)?;
        // SAFETY: 提示页是 tail 候选；本操作已计入 active_，drain 不会在本次访问期间
        // 把它归还 backing（pending 的 free 要求 active_ == 0）。
        let page_ref = unsafe { page.as_ref() };
        let _ = page_ref;
        #[cfg(test)]
        if HINT_PAUSE_.load(Ordering::Acquire) {
            // 测试用：停在「拿着旧 tail 指针、尚未 CAS」的窗口里。
            HINT_PAUSED_.store(true, Ordering::Release);
            while HINT_PAUSE_.load(Ordering::Acquire) {
                spin_loop();
            }
        }
        self.allocate_on_page_cas_(page, layout)
    }

    /// 在指定页上用 CAS 预约并写块头。
    ///
    /// 限次重试：并发申请者推进 `used_` 时重新读取；页满 / 已封印 / 放不下时返回 `None`。
    fn allocate_on_page_cas_(&self, page: NonNull<Page>, layout: Layout) -> Option<NonNull<u8>> {
        // SAFETY: 调用方保证 page 存活（已计入 active_ 或独占持有）。
        let page_ref = unsafe { page.as_ref() };
        let (base, cells) = unsafe { page_ref.base_cells_() };
        let base = base as usize;
        let cells = cells as usize;
        for _ in 0..8 {
            let current = unsafe { page_ref.used_atomic_() };
            if current == UNLINKING || current as usize >= cells {
                return Option::None;
            }
            // SAFETY: 只读几何，page 有效且 base/cells 已校验。
            let (header_cell, user_off, end_cell) =
                unsafe { Page::bump_geometry_(page, base, cells, current as usize, layout) }?;
            // `used_` 是相对 base_ 的偏移（与 `try_alloc_locked_impl_` 一致），
            // 所以这里存 `end_cell - base`，不是绝对 cell 下标。
            let new_used = (end_cell - base) as CellIndex;
            // SAFETY: page 存活；CAS 成功即预约了 [current, end_cell)。
            if unsafe { page_ref.reserve_bump_(current, new_used) } {
                // SAFETY: 已预约该段；`Off` 模式不需要记录物理前驱。
                unsafe { page_ref.write_bump_header_(page, header_cell, user_off, end_cell) };
                let base_ptr = page.cast::<u8>().as_ptr();
                // SAFETY: user_off 由 bump_geometry_ 校验落在页内，且本线程预约了该段。
                return Option::Some(unsafe { NonNull::new_unchecked(base_ptr.add(user_off)) });
            }
        }
        Option::None
    }

    /// 持链表锁的 bump 路径：也是快路径失败后的回退。
    fn allocate_bump_locked_(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        // 空页被释放者声明 CLEANING 时，它的清理很快就会完成；先有限次重试，
        // 避免为一个本可复用 tail 的请求白开新页。
        let mut cleaning_retries = 0usize;
        loop {
            let list_guard = self.lock_list_();
            // SAFETY: 持有链表锁。
            let tail = unsafe { (*self.inner_.get()).tail_ };
            let Option::Some(tail_page) = tail else {
                // SAFETY: 持有链表锁。
                let inner = unsafe { &mut *self.inner_.get() };
                let ptr = self.create_page_and_alloc_locked_(inner, Option::None, layout)?;
                drop(list_guard);
                return Ok(Self::slice_(ptr, layout.size()));
            };

            // SAFETY: 持有链表锁，tail 是链上的有效 Page。
            let page_ptr = tail_page.as_ptr();
            // SAFETY: 临时借用只用于 try_lock；失败后不保留引用，释放链表锁后重试。
            let Option::Some(page_guard) = (unsafe { &*page_ptr }).try_lock_() else {
                drop(list_guard);
                spin_loop();
                continue;
            };
            drop(list_guard);

            // SAFETY: 持有页锁，页不会被摘链释放。
            let page_ref = unsafe { &*page_ptr };
            // 页锁不再排除快路径，同一页上的 bump 必须统一走 CAS，否则
            // 慢路径「读 used_ 再普通写」会与快路径的 CAS 重复预约同一段 cell。
            let ptr = if self.lock_free_bump_enabled_() {
                self.allocate_on_page_cas_(tail_page, layout)
            } else if self.free_list_.mode_.uses_free_chain() {
                // SAFETY: 持有页锁。
                unsafe { page_ref.try_alloc_locked_tracked_(tail_page, layout, true) }
            } else {
                // SAFETY: 持有页锁。
                unsafe { page_ref.try_alloc_locked_(tail_page, layout) }
            };
            if let Option::Some(ptr) = ptr {
                drop(page_guard);
                return Ok(Self::slice_(ptr, layout.size()));
            }
            // 空 tail 页放不下时，普通页的同大小新页也不会容纳这个请求；保持空页复用，
            // 直接返回错误，避免把唯一空 tail 变成非 tail。第一页容量更小，例外见下。
            let was_empty = unsafe { page_ref.empty_locked_() };
            // 空页被释放者声明为 CLEANING 时，它其实马上就可复用；有限重试，避免
            // 为一个本可放下的请求白开新页（只影响内存，不影响正确性）。
            let cleaning = unsafe { page_ref.used_locked_() } == CLEANING;
            let root_capacity_limited = tail_page == self.root_page_
                && (unsafe { page_ref.capacity_locked_() } as usize)
                    < needed_span_(layout) as usize;
            drop(page_guard);
            if cleaning && cleaning_retries < 64 {
                cleaning_retries += 1;
                spin_loop();
                continue;
            }
            if was_empty && !root_capacity_limited {
                return Err(AllocError);
            }
            return match self.allocate_after_full_tail_(layout, tail_page)? {
                Option::Some(ptr) => Ok(Self::slice_(ptr, layout.size())),
                Option::None => continue,
            };
        }
    }

    /// tail 页放不下时的慢路径：确认 tail 未变，优先回填旧页 bump 空隙，否则开新页。
    fn allocate_after_full_tail_(
        &self,
        layout: Layout,
        tail_page: NonNull<Page>,
    ) -> Result<Option<NonNull<u8>>, AllocError> {
        let list_guard = self.lock_list_();
        // SAFETY: 持有链表锁。
        let current_tail = unsafe { (*self.inner_.get()).tail_ };
        if current_tail != Option::Some(tail_page) {
            // tail 已被其它线程替换：回到上层重新读取 tail，避免在陈旧页上死循环。
            drop(list_guard);
            spin_loop();
            return Ok(Option::None);
        }
        // tail 放不下，但旧页可能还有可用的 bump 空隙；页级索引策略先回填旧页，
        // 避免为一个更小的请求新开大页。`NoFreeList` / `TreeFit` 保持原路径，
        // 不引入额外扫描（`NoFreeList` 的 zero-cost 约束）。
        if self.free_list_.mode_.indexed()
            && let Option::Some((_, ptr)) = self.scan_bump_page_locked_(layout, tail_page)
        {
            drop(list_guard);
            return Ok(Option::Some(ptr));
        }
        // SAFETY: 持有链表锁；current_tail 与观察到的 tail 相同。
        let inner = unsafe { &mut *self.inner_.get() };
        let ptr = self.create_page_and_alloc_locked_(inner, Option::Some(tail_page), layout)?;
        drop(list_guard);
        Ok(Option::Some(ptr))
    }

    /// 回收一个刚变空的 Page。
    ///
    /// 启用大页策略时，大页在入口处分流到
    /// [`BumpListCore::cleanup_empty_big_page_`]；以下规则只适用于第一页与普通页。
    ///
    /// 规则：第一页（root）永远保留；除此之外最多保留一个空页。是否为空由
    /// `PageState.returned_ == used_` 判断。
    ///
    /// - root 页变空：如果 tail 已经是一个空页，先归还 tail，再把 root 挪到 tail；
    ///   这样 root 可以在下一次分配中立即复用，同时不会留下两个空页；
    /// - 普通页变空且 root 页已经为空：不能再保留第二个空页，直接摘链并归还；
    /// - 普通页变空且 root 页非空：沿用“只保留一个空 tail”的策略。
    ///
    /// 锁顺序为链表锁 → 页锁（可能再锁一次 tail 页或 root 页）。分配路径只会在持有
    /// 链表锁时用 `try_lock` 取页锁；归还路径在调用本函数前已经释放页锁，因此不会形成
    /// ABBA 死锁。未挂链的 Page（例如单元测试自己构造的 Page）不会被回收。
    pub(crate) fn cleanup_empty_page_(&self, page: NonNull<Page>) {
        if self.lock_free_bump_enabled_() {
            self.cleanup_empty_page_exp_(page);
            return;
        }
        // 默认策略短路：只有启用了大页才读取 owner tag。
        if self.big_page_enabled_() && unsafe { page.as_ref() }.is_large_() {
            self.cleanup_empty_big_page_(page);
            return;
        }
        let list_guard = self.lock_list_();
        // SAFETY: 调用方保证 page 仍然有效（活跃块刚刚归还或旧 tail）。
        let page_ref = unsafe { page.as_ref() };
        let page_guard = page_ref.lock_();
        // 清除释放者的 CLEANING 声明，把页恢复成可判空的空页。
        // SAFETY: 持有页锁。
        unsafe { page_ref.clear_cleaning_locked_() };
        // 期间可能被 tail 分配复用，需要重新确认。
        // SAFETY: 持有页锁。
        if unsafe { !page_ref.empty_locked_() } {
            drop(page_guard);
            drop(list_guard);
            return;
        }
        // SAFETY: 持有链表锁。
        let inner = unsafe { &mut *self.inner_.get() };
        let to_dealloc = if page == self.root_page_ {
            self.cleanup_empty_root_locked_(inner, page)
        } else {
            self.cleanup_empty_regular_locked_(inner, page, page_ref)
        };
        drop(page_guard);
        drop(list_guard);
        if let Option::Some(page) = to_dealloc {
            self.dealloc_page_(page);
        }
    }

    /// 回收一个已被释放者封印（`used_ == UNLINKING`）的空页。
    ///
    /// 不取页锁：封印状态本身保证没有申请者能再预约这个页；本函数只做链表策略
    /// （保留一个空 tail / 摘链进 pending），并在链表锁内完成 pending 的归还。
    pub(crate) fn cleanup_empty_page_atomic_(&self, page: NonNull<Page>) {
        let list_guard = self.lock_list_();
        // SAFETY: page 已封印，且只可能由本线程清理；链表锁保护 links_。
        let page_ref = unsafe { page.as_ref() };
        // SAFETY: 持有链表锁。
        let inner = unsafe { &mut *self.inner_.get() };
        let to_pending = if page == self.root_page_ {
            self.cleanup_empty_root_atomic_(inner, page, page_ref)
        } else {
            self.cleanup_empty_regular_atomic_(inner, page, page_ref)
        };
        if let Option::Some(extra) = to_pending {
            self.push_pending_(extra);
        }
        let drainable = self.take_drainable_pending_locked_();
        // 释放路径不计数，pending 的 free 仍在链表锁内完成（cleanup 先取链表锁再解引用）。
        self.free_detached_pages_(drainable);
        drop(list_guard);
    }

    /// 空 root 页的策略（root 保留、必要时把空 tail 摘链进 pending）。
    ///
    /// 调用方持有链表锁，`page`（root）已封印。
    fn cleanup_empty_root_atomic_(
        &self,
        inner: &mut PageList,
        page: NonNull<Page>,
        page_ref: &Page,
    ) -> Option<NonNull<Page>> {
        if inner.tail_ == Option::Some(page) {
            // root 就是 tail：保留并解除封印，下一次分配可直接复用。
            // SAFETY: 已封印，独占。
            unsafe { page_ref.reset_sealed_() };
            return Option::None;
        }
        let mut to_pending = Option::None;
        if let Option::Some(tail) = inner.tail_ {
            // SAFETY: tail 在链表上，链表锁保证存活。
            let tail_ref = unsafe { tail.as_ref() };
            // 只接手「未封印且已空」的 tail；封印中的 tail 归它的释放者清理。
            let tail_used = unsafe { tail_ref.used_atomic_() };
            if tail_used != UNLINKING
                && unsafe { tail_ref.returned_atomic_() } == tail_used
                && unsafe { tail_ref.seal_if_empty_(tail_used) }
            {
                self.unlink_normal_(inner, tail);
                to_pending = Option::Some(tail);
            }
        }
        self.unlink_normal_(inner, page);
        // SAFETY: root 已封印，独占；复位后可重新挂到 tail。
        unsafe { page_ref.reset_sealed_() };
        self.link_normal_after_(inner, inner.tail_, page);
        to_pending
    }

    /// 空普通页的策略（保留一个空 tail，其余摘链进 pending）。
    ///
    /// 调用方持有链表锁，`page` 已封印。
    fn cleanup_empty_regular_atomic_(
        &self,
        inner: &mut PageList,
        page: NonNull<Page>,
        page_ref: &Page,
    ) -> Option<NonNull<Page>> {
        // SAFETY: 链表锁保证 links_ 没有并发写。
        let linked = inner.head_ == Option::Some(page)
            || unsafe { page_ref.prev_() }.is_some()
            || unsafe { page_ref.next_() }.is_some();
        if !linked {
            // 不在本 allocator 链表上的 Page（测试辅助构造）：解除封印后返回。
            // SAFETY: 已封印，独占。
            unsafe { page_ref.reset_sealed_() };
            return Option::None;
        }
        // root 是否已经为空（未封印且 returned_ == used_）。
        let root_empty = {
            // SAFETY: root_page_ 始终在链表中，链表锁保证其存活。
            let root = unsafe { self.root_page_.as_ref() };
            let root_used = unsafe { root.used_atomic_() };
            root_used != UNLINKING && unsafe { root.returned_atomic_() } == root_used
        };
        if root_empty {
            // root 为空时不能再留下第二个空页：本页已被释放者封印，直接交 pending。
            self.unlink_normal_(inner, page);
            return Option::Some(page);
        }
        if inner.tail_ == Option::Some(page) {
            // 已经是 tail 空页：保留并解除封印，下一次分配可复用。
            // SAFETY: 已封印，独占。
            unsafe { page_ref.reset_sealed_() };
            return Option::None;
        }
        self.unlink_normal_(inner, page);
        // 检查原 tail 是否为空（未封印且 returned_ == used_）。
        let tail_is_empty = match inner.tail_ {
            Option::Some(tail) => {
                // SAFETY: tail 仍在链表上，链表锁保证其存活。
                let tail_ref = unsafe { tail.as_ref() };
                let tail_used = unsafe { tail_ref.used_atomic_() };
                tail_used != UNLINKING && unsafe { tail_ref.returned_atomic_() } == tail_used
            }
            Option::None => false,
        };
        if tail_is_empty {
            // 原 tail 已经是空页：本页作为多余空页交 pending（保持封印）。
            Option::Some(page)
        } else {
            // 还没有空页：把本页挪到 tail 保留复用，先解除封印。
            // SAFETY: 已封印，独占。
            unsafe { page_ref.reset_sealed_() };
            self.link_normal_after_(inner, inner.tail_, page);
            Option::None
        }
    }

    /// 锁自由 bump 路径（`NoFreeList`、无大页）的空页回收：空页先进 pending，安全点再归还。
    ///
    /// 安全依据：
    ///
    /// 1. 进入本函数前，释放最后一块的线程已在页锁内把页标成 [`CLEANING`]；其它线程
    ///    （包括 root 变空时清理 tail 的线程）看到它非空，不会摘链或归还；
    /// 2. 本函数在链表锁内解引用 `page` 并摘链，摘链前在页锁内把它标成
    ///    [`UNLINKING`]；此后它只能从 pending 到达；
    /// 3. `drain_pending_locked_` 只在 `active_ == 0` 时 free，因此没有快路径读者还能
    ///    持有 pending 页；free 仍在链表锁内，故正在本函数内解引用 Page 的线程也被排除。
    fn cleanup_empty_page_exp_(&self, page: NonNull<Page>) {
        let list_guard = self.lock_list_();
        // SAFETY: 调用方（release_page_ 的 became_empty 分支）保证 page 有效，并已在页锁内
        // 标成 CLEANING；因此这里解引用不会踩到已被归还的 Page。
        let page_ref = unsafe { page.as_ref() };
        let page_guard = page_ref.lock_();
        // 清除 CLEANING：只有释放最后一块的线程会走到这里，声明归本线程所有。
        // SAFETY: 持有页锁。
        unsafe { page_ref.clear_cleaning_locked_() };
        // SAFETY: 持有页锁；清除声明后，空页的 empty_locked_ 为 true。
        if unsafe { !page_ref.empty_locked_() } {
            drop(page_guard);
            return;
        }
        // SAFETY: 持有链表锁。
        let inner = unsafe { &mut *self.inner_.get() };
        let to_pending = if page == self.root_page_ {
            self.cleanup_empty_root_locked_(inner, page)
        } else {
            self.cleanup_empty_regular_locked_(inner, page, page_ref)
        };
        drop(page_guard);
        if let Option::Some(page) = to_pending {
            self.push_pending_(page);
        }
        let drainable = self.take_drainable_pending_locked_();
        // 释放路径不计数，pending 的 free 必须在链表锁内完成
        // （cleanup 先取链表锁再解引用 Page）。
        self.free_detached_pages_(drainable);
        drop(list_guard);
    }

    /// 空 root 页的处理：保留 root，必要时把旧的空 tail 摘链归还，并把 root 挪到 tail。
    ///
    /// 调用方持有链表锁与 root 页锁；返回需要归还的旧 tail（若存在）。
    fn cleanup_empty_root_locked_(
        &self,
        inner: &mut PageList,
        page: NonNull<Page>,
    ) -> Option<NonNull<Page>> {
        if inner.tail_ == Option::Some(page) {
            return Option::None;
        }
        let mut to_dealloc = Option::None;
        if let Option::Some(tail) = inner.tail_ {
            // SAFETY: tail 仍在链表上，链表锁保证其存活。
            let tail_ref = unsafe { tail.as_ref() };
            let tail_guard = tail_ref.lock_();
            // SAFETY: 持有 tail 的页锁。
            let tail_empty = unsafe { tail_ref.empty_locked_() };
            if tail_empty {
                // SAFETY: 持有 tail 页锁；空页的 used_/returned_ 均为 0。先声明
                // UNLINKING 再摘链，快路径就不会在摘链后预约它。
                unsafe { tail_ref.mark_unlinking_locked_() };
            }
            drop(tail_guard);
            if tail_empty {
                self.unlink_normal_(inner, tail);
                to_dealloc = Option::Some(tail);
            }
        }
        self.unlink_normal_(inner, page);
        self.link_normal_after_(inner, inner.tail_, page);
        to_dealloc
    }

    /// 空普通页的处理：root 已空时归还；否则保留一个空 tail。
    ///
    /// 调用方持有链表锁与 `page` 页锁；返回需要归还的页（若存在）。
    fn cleanup_empty_regular_locked_(
        &self,
        inner: &mut PageList,
        page: NonNull<Page>,
        page_ref: &Page,
    ) -> Option<NonNull<Page>> {
        // SAFETY: 链表锁保证 links_ 没有并发写。
        let linked = inner.head_ == Option::Some(page)
            || unsafe { page_ref.prev_() }.is_some()
            || unsafe { page_ref.next_() }.is_some();
        if !linked {
            // 不在本 allocator 链表上的 Page（测试辅助构造）不参与空页回收。
            return Option::None;
        }
        // root 页已经为空时不能再留下第二个空页；直接归还这个普通页。
        let root_empty = {
            // SAFETY: root_page_ 始终在链表中，链表锁保证其存活。
            let root_ref = unsafe { self.root_page_.as_ref() };
            let root_guard = root_ref.lock_();
            // SAFETY: 持有 root 的页锁。
            let empty = unsafe { root_ref.empty_locked_() };
            drop(root_guard);
            empty
        };
        if root_empty {
            self.unlink_normal_(inner, page);
            // SAFETY: 页已摘链，调用方仍持有其页锁（`page_ref` 的 guard 在
            // cleanup_empty_page_exp_ 内）。先声明 UNLINKING 再交给 pending。
            unsafe { page_ref.mark_unlinking_locked_() };
            return Option::Some(page);
        }
        if inner.tail_ == Option::Some(page) {
            // 已经是 tail 空页：保留并复用，不归还。
            return Option::None;
        }
        self.unlink_normal_(inner, page);
        // 检查原 tail 是否为空。链表锁保证 tail 不会被摘链/释放，页锁保证状态稳定。
        let tail_is_empty = match inner.tail_ {
            Option::Some(tail) => {
                // SAFETY: tail 仍在链表上，链表锁保证其存活。
                let tail_ref = unsafe { tail.as_ref() };
                let tail_guard = tail_ref.lock_();
                // SAFETY: 持有 tail 的页锁。
                let empty = unsafe { tail_ref.empty_locked_() };
                drop(tail_guard);
                empty
            }
            Option::None => false,
        };
        if tail_is_empty {
            // 已经有一个空 tail 页；这个额外的空页归还。
            // SAFETY: 页已摘链，调用方仍持有其页锁。
            unsafe { page_ref.mark_unlinking_locked_() };
            Option::Some(page)
        } else {
            // 还没有空页：把这个空页挪到 tail 保留复用，避免归还唯一空页。
            self.link_normal_after_(inner, inner.tail_, page);
            Option::None
        }
    }

    /// 析构第一步：归还所有普通页与大页，保留 root 页。
    ///
    /// 只由 [`InitPage::drop_in_place_`] 在独占访问时调用。调用前后 A 必须仍然有效；
    /// 这里通过 `backing_` 归还普通页与大页，root 页则留给调用方在移出 A 后归还。
    pub(crate) fn free_non_root_pages_(&mut self, root: NonNull<Page>) {
        debug_assert_eq!(root, self.root_page_, "root page mismatch");
        let head = {
            let inner = self.inner_.get_mut();
            let head = inner.head_.take();
            inner.tail_ = Option::None;
            head
        };
        self.tail_hint_
            .store(core::ptr::null_mut(), Ordering::SeqCst);
        self.free_pending_exclusive_();
        self.dealloc_normal_pages_(head, root);
        self.dealloc_big_pages_();

        // root 的 links 还指向已经归还的页；清空它们，避免留下悬垂指针。
        // SAFETY: root 仍然有效，独占析构期间没有并发访问。
        let root_ref = unsafe { root.as_ref() };
        // SAFETY: 独占析构期间，links_ 没有并发写。
        unsafe {
            root_ref.set_prev_(Option::None);
            root_ref.set_next_(Option::None);
        }
    }

    /// 析构时逐个归还普通页链表（保留 root）。
    fn dealloc_normal_pages_(&mut self, head: Option<NonNull<Page>>, root: NonNull<Page>) {
        let mut cursor = head;
        while let Option::Some(page) = cursor {
            // 先把 `next` 与扫描结果取出来，随后释放 `page.as_ref()` 的借用，
            // 最后才可能归还 page 本身。
            let (next, scan) = {
                // SAFETY: page 在链表上且还没有被归还；独占析构期间没有并发访问。
                let page_ref = unsafe { page.as_ref() };
                // SAFETY: 同上。
                let next = unsafe { page_ref.next_() };
                (
                    next,
                    page_ref.scan_chain_with_mode_(page, self.free_list_.mode_),
                )
            };
            Self::report_scan_(scan);
            if page != root {
                self.dealloc_page_(page);
            }
            cursor = next;
        }
    }

    /// 析构时逐个归还大页链表；大页不参与普通页的空页缓存。
    fn dealloc_big_pages_(&mut self) {
        let head = {
            let big = self.big_.get_mut();
            let head = big.head_.take();
            big.tail_ = Option::None;
            head
        };
        let mut cursor = head;
        while let Option::Some(page) = cursor {
            // 先取出 next 与扫描结果，再释放 page.as_ref() 的借用，最后才归还 page。
            let (next, scan) = {
                // SAFETY: 大页在 big_ 链表上且尚未归还；独占析构期间没有并发访问。
                let page_ref = unsafe { page.as_ref() };
                // SAFETY: 同上。
                let next = unsafe { page_ref.next_() };
                (
                    next,
                    page_ref.scan_chain_with_mode_(page, FreeListMode::Off),
                )
            };
            Self::report_scan_(scan);
            self.dealloc_big_page_(page);
            cursor = next;
        }
    }

    /// 按配置报告一次块链扫描结果：测试 / std 下打印未释放块或损坏原因，否则丢弃。
    fn report_scan_(scan: Result<(u16, u16), &'static str>) {
        #[cfg(any(test, feature = "std"))]
        match scan {
            Result::Ok((live, _freed)) if live > 0 => Self::warn_live_blocks_(live),
            Result::Ok(_) => {}
            Result::Err(reason) => Self::warn_chain_corrupt_(reason),
        }
        #[cfg(not(any(test, feature = "std")))]
        {
            let _ = scan;
        }
    }

    #[cfg(any(test, feature = "std"))]
    fn warn_live_blocks_(live: u16) {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "bumplist-alloc: dropping allocator with {live} live block(s)"
        );
    }

    #[cfg(any(test, feature = "std"))]
    fn warn_chain_corrupt_(reason: &'static str) {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "bumplist-alloc: page block chain is corrupt: {reason}"
        );
    }
}

/// 以固定大小 Page 链表组织的 bump 分配器。
///
/// # 策略
///
/// 泛型参数 `S` 是编译期 [`AllocStrategy`]，默认 [`NoFreeList`]（关闭 free-list 且
/// 关闭大页）。free-list 策略通过 [`BumpListAlloc::with_strategy`] 选择；大页通过
/// [`BumpListAlloc::with_big_page`] 打开；任意组合（例如
/// `BigPage<MostFullFirst>`）通过 [`BumpListAlloc::with_policy`] 选择。策略在构造时
/// 固定，之后不能切换。
///
/// # 生命周期与 Clone
///
/// [`Allocator`] 同时为 `BumpListAlloc` 与 `&BumpListAlloc` 实现：
///
/// - 按值使用（如 `Vec<u32, BumpListAlloc>`）时，容器拥有一个句柄，块的生命周期与
///   容器 / arena 句柄一致；
/// - 按借用使用（如 `Vec<u32, &BumpListAlloc>`）时，分配块携带借期。
///
/// ```
/// use bumplist_alloc::{BumpListAlloc, PageSize};
/// use std::vec::Vec;
///
/// let bump = BumpListAlloc::new(PageSize::P4K)?;
/// let mut values: Vec<u32, &BumpListAlloc> = Vec::new_in(&bump);
/// values.extend_from_slice(&[1, 2, 3]);
/// assert_eq!(&values[..], &[1, 2, 3]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// `BumpListAlloc::clone` 只增加第一页 Core 里的引用计数，不复制 Page，也不复制底层
/// 分配器 `A`；所有 clone 共享同一个 arena。最后一个句柄析构时才归还所有 Page 与
/// 第一页内存。`Arc` / `Rc` 可以直接作为外部共享句柄（std 已为它们提供
/// `Allocator` / `AllocatorClone`）；需要转发 `denco_arena` 的 arena trait 或适配
/// `Box` 等稳定 `Deref` 句柄时再用 [`BumpListAllocRef`](crate::BumpListAllocRef)。
///
/// # 线程安全
///
/// 类型参数要求 `A: Send`。所有对底层分配器 `A` 的调用（页申请 / 页归还）都由
/// Core 的 backing lock 串行化，因此 `BumpListAlloc<S, A>` 是 `Send + Sync`，不要求
/// `A: Sync`。`A: !Send` 的分配器不能用于本类型；例如需要 trait object 时，应使用
/// `&(dyn Allocator + Sync)` 而不是 `&dyn Allocator`。
///
/// # 单指针句柄与可移动性
///
/// 所有状态都放在第一页的 `InitPage<A>` 中：Page 头、非泛型 `BumpListCore` 与
/// 底层分配器 `A`。`BumpListAlloc` 只是一个 `NonNull<InitPage<A>>`（加一个零大小的
/// 所有权标记），因此与指针同宽。移动句柄只移动这个指针，不会移动第一页；Page 的
/// owner 指针始终指向第一页里稳定的 Core，所以创建 Page 之后仍然可以安全移动。
///
/// [`BumpListAlloc::new_in`] 会立即申请第一页，因此构造本身可能失败（页大小不足以
/// 容纳元数据，或底层分配器申请失败）。
#[repr(transparent)]
// qual:allow(srp, god_struct) reason: "free_list_enabled 是编译期查询，不与实例字段聚类"
pub struct BumpListAlloc<S: AllocStrategy = NoFreeList, A: Allocator + Send = Global> {
    /// 第一页：`Page`、`BumpListCore` 与 `MaybeUninit<A>` 都在它里面。
    page_: NonNull<InitPage<A>>,

    /// 表示本句柄拥有 `A`（用于 dropck 与方差）；不占空间。
    _owns_a_: PhantomData<A>,

    /// 编译期分配策略标记；不占空间。
    _strategy_: PhantomData<fn() -> S>,
}

// SAFETY: `PageList` 与 Page 链表中的 `NonNull` 指针由 list lock 保护；Page 的
// `state_` 由页锁保护；第一页在构造后地址稳定，移动句柄只移动指针。`A` 的 `Send`
// 允许整个 allocator（包括最终从第一页移出的 A）转移线程；`S` 是零大小标记，不承载
// 状态，也不影响线程安全。
unsafe impl<S: AllocStrategy, A: Allocator + Send> Send for BumpListAlloc<S, A> {}

// SAFETY: 共享 `&BumpListAlloc` 时，链表由 list lock 保护，页状态由页锁保护；
// 所有对底层分配器 `A` 的调用都由 backing lock 串行化，`A: Send` 足以让这把锁把
// A 的独占访问安全地借给任意线程。Page 的 `links_` / `state_` 使用 `UnsafeCell`，
// 分别由两把锁保护不相交字段；第一页在句柄共享期间不会移动。
unsafe impl<S: AllocStrategy, A: Allocator + Send> Sync for BumpListAlloc<S, A> {}

impl<S: AllocStrategy, A: Allocator + Send> Clone for BumpListAlloc<S, A> {
    /// 克隆句柄：增加第一页 Core 中的引用计数，不申请 Page，不复制 `A`。
    ///
    /// # Panics
    ///
    /// 引用计数达到可表示上限时 panic；该上限为低位掩码（64 位平台 `2^62 - 1`），
    /// 实际使用中不可达。
    ///
    /// 这也是本 crate 对 [`AllocatorClone`] 契约「clone 不得 unwind」的**唯一理论
    /// 偏差**（见下方 `AllocatorClone` impl 的 SAFETY 注释与
    /// `dev-notes/clone-refcount-20261119-1955.md`）：64 位平台需要约 `2^62` 个同时
    /// 存活的句柄才能触达，std 的 `Arc::clone` 在同类引用计数溢出下直接 abort。
    fn clone(&self) -> Self {
        self.core_().clone_ref_();
        Self {
            page_: self.page_,
            _owns_a_: PhantomData,
            _strategy_: PhantomData,
        }
    }
}

impl<S: AllocStrategy, A: Allocator + Send> Drop for BumpListAlloc<S, A> {
    fn drop(&mut self) {
        let last = self.core_().release_ref_();
        if last {
            // SAFETY: 引用计数减到 0，说明没有其它句柄、引用或正在进行的 Core 操作；
            // `page_` 来自 `new_in` 且尚未被归还。
            unsafe { InitPage::drop_in_place_(self.page_) };
        }
    }
}

impl<S: AllocStrategy, A: Allocator + Send> BumpListAlloc<S, A> {
    /// 当前实例的页大小。
    ///
    /// # Examples
    ///
    /// ```
    /// use bumplist_alloc::{BumpListAlloc, PageSize};
    ///
    /// let bump = BumpListAlloc::new(PageSize::P1K)?;
    /// assert_eq!(bump.page_size(), PageSize::P1K);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn page_size(&self) -> PageSize {
        self.core_().page_size_()
    }

    /// 当前实例是否启用了 free-list。
    ///
    /// 等于策略类型 `S` 的 [`FreeListStrategy::ENABLED`]。默认 [`NoFreeList`] 返回
    /// `false`。
    ///
    /// # Examples
    ///
    /// ```
    /// use bumplist_alloc::{BumpListAlloc, PageSize};
    ///
    /// let bump = BumpListAlloc::new(PageSize::P1K)?;
    /// assert!(!bump.free_list_enabled());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    // qual:api — public API, callers live outside this crate
    // qual:allow(srp, slm) reason: "public const API 保留 &self，便于与其它方法保持一致的调用形式"
    pub const fn free_list_enabled(&self) -> bool {
        S::FreeList::ENABLED
    }

    /// 当前实例是否启用了大页策略。
    ///
    /// 等于策略类型 `S` 的 [`AllocStrategy::BIG_PAGE`]。默认 [`NoFreeList`] 返回
    /// `false`；选择 [`BigPage`](crate::BigPage) 策略后返回 `true`。
    ///
    /// # Examples
    ///
    /// ```
    /// use bumplist_alloc::{BumpListAlloc, PageSize};
    /// use std::alloc::Global;
    ///
    /// let bump = BumpListAlloc::new(PageSize::P1K)?;
    /// assert!(!bump.big_page_enabled());
    ///
    /// let bump = BumpListAlloc::with_big_page(Global, PageSize::P1K)?;
    /// assert!(bump.big_page_enabled());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    // qual:api — public API, callers live outside this crate
    pub const fn big_page_enabled(&self) -> bool {
        S::BIG_PAGE
    }

    /// 第一页的只读视图。
    fn init_page_(&self) -> &InitPage<A> {
        // SAFETY: `page_` 由构造器申请，指向一块按 `InitPage<A>` 对齐的独占内存；
        // 它在 `Drop` 之前一直有效，且 `BumpListAlloc` 只保存这个指针。
        unsafe { self.page_.as_ref() }
    }

    /// 非泛型核心的只读视图。
    pub(crate) fn core_(&self) -> &BumpListCore {
        &self.init_page_().core_
    }
}

impl<A: Allocator + Send> BumpListAlloc<NoFreeList, A> {
    /// 使用指定的底层分配器与页大小创建 allocator（默认策略：关闭 free-list）。
    ///
    /// 底层分配器 `A` 必须满足 `Send`。构造时会立即申请第一页，并在其中原地初始化
    /// Page 头、Core 与 `alloc`；第一页同时是该 allocator 的第一个可分配页。
    ///
    /// 要显式打开 free-list，请使用 [`BumpListAlloc::with_strategy`]；要打开大页，
    /// 请使用 [`BumpListAlloc::with_big_page`] 或 [`BumpListAlloc::with_policy`]。
    ///
    /// # Errors
    ///
    /// - 页大小在当前平台不受支持，或普通页内连 Page 头、一个块头与一个数据 cell 都
    ///   放不下时返回 [`BumpListAllocError::UnsupportedPageSize`]；
    /// - 页大小放不下第一页的 `Page`、Core、`A` 与一个最小分配块时返回
    ///   [`BumpListAllocError::PageSizeTooSmallForAllocator`]；
    /// - 底层分配器无法提供第一页时返回
    ///   [`BumpListAllocError::InitPageAllocationFailed`]。
    ///
    /// # Examples
    ///
    /// ```
    /// use bumplist_alloc::{BumpListAlloc, PageSize};
    /// use std::alloc::Global;
    ///
    /// let bump = BumpListAlloc::new_in(Global, PageSize::P2K)?;
    /// assert_eq!(bump.page_size(), PageSize::P2K);
    /// assert!(!bump.free_list_enabled());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn new_in(alloc: A, page_size: PageSize) -> Result<Self, BumpListAllocError> {
        let page_ = InitPage::new_(alloc, page_size, FreeListConfig::of_::<NoFreeList>())?;
        Ok(Self {
            page_,
            _owns_a_: PhantomData,
            _strategy_: PhantomData,
        })
    }

    /// 使用任意组合策略 `P` 创建 allocator。
    ///
    /// `P` 可以是任意 [`AllocStrategy`]：内置 free-list 策略（例如
    /// [`MostFullFirst`](crate::MostFullFirst)）、[`BigPage`](crate::BigPage)，或两者的
    /// 组合 `BigPage<MostFullFirst>`。策略在构造时固定，之后不能切换。
    ///
    /// # Errors
    ///
    /// 同 [`BumpListAlloc::new_in`]。
    ///
    /// # Examples
    ///
    /// ```
    /// use bumplist_alloc::{BigPage, BumpListAlloc, MostFullFirst, PageSize};
    /// use std::alloc::Global;
    ///
    /// let bump = BumpListAlloc::with_policy::<BigPage<MostFullFirst>>(
    ///     Global,
    ///     PageSize::P2K,
    /// )?;
    /// assert!(bump.big_page_enabled());
    /// assert!(bump.free_list_enabled());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    // qual:api — public API, callers live outside this crate
    pub fn with_policy<P: AllocStrategy>(
        alloc: A,
        page_size: PageSize,
    ) -> Result<BumpListAlloc<P, A>, BumpListAllocError> {
        let page_ = InitPage::new_(alloc, page_size, FreeListConfig::of_::<P>())?;
        Ok(BumpListAlloc {
            page_,
            _owns_a_: PhantomData,
            _strategy_: PhantomData,
        })
    }

    /// 在默认 free-list 策略（关闭）的基础上打开大页。
    ///
    /// 等价于 `with_policy::<BigPage>(...)`。大页只影响超过普通页容量的单次分配；
    /// 普通分配与释放路径不受影响。
    ///
    /// # Errors
    ///
    /// 同 [`BumpListAlloc::new_in`]。
    ///
    /// # Examples
    ///
    /// ```
    /// use bumplist_alloc::{BumpListAlloc, PageSize};
    /// use std::alloc::Global;
    ///
    /// let bump = BumpListAlloc::with_big_page(Global, PageSize::P2K)?;
    /// assert!(bump.big_page_enabled());
    /// assert!(!bump.free_list_enabled());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    // qual:api — public API, callers live outside this crate
    pub fn with_big_page(
        alloc: A,
        page_size: PageSize,
    ) -> Result<BumpListAlloc<BigPage, A>, BumpListAllocError> {
        Self::with_policy::<BigPage>(alloc, page_size)
    }
}

impl BumpListAlloc<NoFreeList, Global> {
    /// 使用 `Global` 作为底层分配器创建 allocator（默认策略：关闭 free-list）。
    ///
    /// # Errors
    ///
    /// 同 [`BumpListAlloc::new_in`]。
    ///
    /// # Examples
    ///
    /// ```
    /// use bumplist_alloc::{BumpListAlloc, PageSize};
    ///
    /// let bump = BumpListAlloc::new(PageSize::P1K)?;
    /// assert_eq!(bump.page_size(), PageSize::P1K);
    /// assert!(!bump.free_list_enabled());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn new(page_size: PageSize) -> Result<Self, BumpListAllocError> {
        Self::new_in(Global, page_size)
    }

    /// 使用显式指定的 free-list 策略 `S` 创建 allocator。
    ///
    /// 底层分配器 `A` 由 `alloc` 参数推断；策略 `S` 通过方法的 turbofish 指定。这是
    /// 「在构造时通过泛型参数打开 free-list」的入口：`S` 默认策略（关闭）之外的实现会
    /// 启用对应策略。
    ///
    /// # Examples
    ///
    /// ```
    /// use bumplist_alloc::{BumpListAlloc, NoFreeList, PageSize};
    /// use std::alloc::Global;
    ///
    /// // 显式选择默认策略（等价于 BumpListAlloc::new / new_in）。
    /// let bump = BumpListAlloc::with_strategy::<NoFreeList, _>(Global, PageSize::P2K)?;
    /// assert!(!bump.free_list_enabled());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    // qual:api — public API, callers live outside this crate
    pub fn with_strategy<S: FreeListStrategy, A: Allocator + Send>(
        alloc: A,
        page_size: PageSize,
    ) -> Result<BumpListAlloc<S, A>, BumpListAllocError> {
        let page_ = InitPage::new_(alloc, page_size, FreeListConfig::of_::<S>())?;
        Ok(BumpListAlloc {
            page_,
            _owns_a_: PhantomData,
            _strategy_: PhantomData,
        })
    }
}

unsafe impl<S: AllocStrategy, A: Allocator + Send> Allocator for BumpListAlloc<S, A> {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.core_().allocate_(layout)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: 由 Allocator::deallocate 的调用方保证契约。
        unsafe { deallocate_(ptr, layout) };
    }
}

// SAFETY: `Clone` 只增加共享 Core 的引用计数，clone 与原来的句柄指向同一个 arena，
// 因此任意 clone 都能释放另一 clone 分配的块（C1）；`Clone` 不申请 / 不复制 Page，
// `Drop` 只在最后一个句柄时释放 Page，所以 move / drop 不会让其它 clone 的块失效
// （C2）；类型实现了 `Drop`，因此 `!Copy`（C4）。
//
// 唯一理论偏差是 C3（clone 不得 unwind）：引用计数溢出时 `clone_ref_` 会 `panic!`
// （`src/state_.rs`）。64 位平台需要约 `2^62` 个同时存活的句柄才能触达，实际不可达；
// 32 位平台也需要约 `2^30` 次 `mem::forget(clone)` 的病态程序。std 的 `Arc::clone`
// 在同样溢出下直接 abort。考虑到改 abort 需要新增 `#![feature(core_intrinsics)]`、
// 扩大未稳定 API 面，本 crate 选择保留 `panic!` 并在文档中明确记录该偏差，理由见
// `dev-notes/clone-refcount-20261119-1955.md`。
unsafe impl<S: AllocStrategy, A: Allocator + Send> AllocatorClone for BumpListAlloc<S, A> {}

#[cfg(test)]
mod tests_ {
    use super::*;
    use crate::page_::Page;
    use std::vec::Vec;

    /// 测试 `TrArena` 的 `Box` 析构后把块归还给页。
    /// Test that dropping a `TrArena` `Box` releases its block back to the page.
    ///
    /// - 手段：用 `TrArena::alloc_value_async` 分配一个 `u64`，检查 live 为 1；drop 句柄后再检查。
    /// - 判定：drop 后 live 回到 0，且唯一空页仍被保留为 tail（页数为 1）。
    ///
    /// - Means: allocate a `u64` through `TrArena::alloc_value_async`, observe live == 1,
    ///   then drop the handle.
    /// - Verdict: live returns to 0 and the single empty page is kept as the tail (page
    ///   count stays 1).
    #[cfg(feature = "denco_arena")]
    #[test]
    fn denco_arena_box_release_returns_block_() {
        use core::{
            future::Future,
            pin::pin,
            task::{Context, Poll, Waker},
        };

        use abs_denco::de::TrArena;

        fn block_on_<TyFut>(future: TyFut) -> TyFut::Output
        where
            TyFut: Future,
        {
            let mut cx = Context::from_waker(Waker::noop());
            let mut future = pin!(future);
            loop {
                match future.as_mut().poll(&mut cx) {
                    Poll::Ready(output) => return output,
                    Poll::Pending => core::hint::spin_loop(),
                }
            }
        }

        let bump = BumpListAlloc::new(crate::PageSize::P4K).expect("4 KiB 页应当受支持");
        let value = block_on_(bump.alloc_value_async(7u64)).expect("arena 分配应当成功");
        assert_eq!(count_live_(&bump), 1u16);
        drop(value);
        assert_eq!(count_live_(&bump), 0u16);
        assert_eq!(count_pages_(&bump), 1usize);
    }

    fn count_pages_(bump: &BumpListAlloc<NoFreeList, Global>) -> usize {
        // SAFETY: 单线程测试，没有并发访问。
        let inner = unsafe { &*bump.core_().inner_.get() };
        let mut cursor = inner.head_;
        let mut count = 0;
        while let Some(page) = cursor {
            count += 1;
            // SAFETY: 单线程测试，链表有效。
            cursor = unsafe { page.as_ref().next_() };
        }
        count
    }

    fn count_live_(bump: &BumpListAlloc<NoFreeList, Global>) -> u16 {
        // SAFETY: 单线程测试，没有并发访问。
        let inner = unsafe { &*bump.core_().inner_.get() };
        let mut cursor = inner.head_;
        let mut total = 0u16;
        while let Some(page) = cursor {
            // SAFETY: 单线程测试，Page 有效。
            let page_ref = unsafe { page.as_ref() };
            let (live, _freed) = page_ref
                .scan_chain_with_mode_(page, bump.core_().free_list_mode_())
                .expect("链应当有效");
            total = total.checked_add(live).expect("live 计数不溢出");
            // SAFETY: 单线程测试，链表有效。
            cursor = unsafe { page_ref.next_() };
        }
        total
    }

    fn page_of_block_(ptr: NonNull<u8>) -> NonNull<Page> {
        // SAFETY: 块仍然活跃，由 locator/块头反推页首。
        unsafe { Page::locate_block_(ptr).0 }
    }

    fn block_ptr_(block: NonNull<[u8]>) -> NonNull<u8> {
        block.cast::<u8>()
    }

    /// 测试目标：构造时创建第一页；第一次分配复用它，释放最后一个块后仍保留这一页。
    /// Test goal: Construction creates the first page; the first allocation reuses it and
    /// releasing the last block keeps it.
    /// - 手段 / Method: 构造 4 KiB 页后检查页数，分配一个 8 字节块并释放，再分配一次。
    /// - 判定 / Assertion: 页数始终为 1，live 数 1→0→1；块头反查出的页首等于链头。
    #[test]
    fn first_allocation_reuses_root_page() {
        let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页");
        assert_eq!(count_pages_(&bump), 1);

        let layout = Layout::from_size_align(8, 8).expect("布局合法");
        let block = bump.core_().allocate_(layout).expect("分配成功");
        let ptr = block_ptr_(block);
        assert_eq!(count_pages_(&bump), 1);
        assert_eq!(count_live_(&bump), 1);

        // SAFETY: 单线程测试，链头有效。
        let head = unsafe { (*bump.core_().inner_.get()).head_ }.expect("有页");
        assert_eq!(page_of_block_(ptr), head);

        // SAFETY: 指针来自同一 allocator 与 layout。
        unsafe { deallocate_(ptr, layout) };
        // 唯一空 Page 被保留为 tail，不归还；它应该可以直接复用。
        assert_eq!(count_pages_(&bump), 1);
        assert_eq!(count_live_(&bump), 0);

        let block_again = bump.core_().allocate_(layout).expect("空页应当可复用");
        assert_eq!(count_pages_(&bump), 1);
        assert_eq!(count_live_(&bump), 1);
        assert_eq!(page_of_block_(block_ptr_(block_again)), head);

        // SAFETY: 指针来自同一 allocator 与 layout。
        unsafe { deallocate_(block_ptr_(block_again), layout) };
        assert_eq!(count_pages_(&bump), 1);
        assert_eq!(count_live_(&bump), 0);
    }

    /// 测试目标：多页分配、乱序释放时页不会提前消失，全部释放后只保留 root 页。
    /// Test goal: With multiple pages and out-of-order release, pages stay alive until
    /// all their blocks are freed; only the root page remains at the end.
    /// - 手段 / Method: 1 KiB 页上分配 12 个 200 字节块，先释放偶数下标，再释放奇数。
    /// - 判定 / Assertion: 页数至少为 2；中间 live=6；最后 live=0，且只保留 root 页。
    #[test]
    fn multiple_pages_and_out_of_order_release() {
        let bump = BumpListAlloc::new(PageSize::P1K).expect("1 KiB 页");
        let layout = Layout::from_size_align(200, 8).expect("布局合法");
        let mut blocks = Vec::new();

        for _ in 0..12 {
            let block = bump.core_().allocate_(layout).expect("块应当放得下");
            blocks.push(block_ptr_(block));
        }
        assert!(count_pages_(&bump) >= 2);
        assert_eq!(count_live_(&bump), 12);

        for index in (0..12).step_by(2) {
            // SAFETY: 指针来自同一 allocator 与 layout。
            unsafe { deallocate_(blocks[index], layout) };
        }
        assert_eq!(count_live_(&bump), 6);

        for index in (1..12).step_by(2) {
            // SAFETY: 指针来自同一 allocator 与 layout。
            unsafe { deallocate_(blocks[index], layout) };
        }
        assert_eq!(count_live_(&bump), 0);
        // 多页都空掉后只保留 root 页，其余归还。
        assert_eq!(count_pages_(&bump), 1);
    }

    /// 测试目标：root 空页因对齐放不下时直接返回 `AllocError`，不追加新页，也不破坏
    /// 空页的复用状态。
    /// Test goal: When the empty root page cannot satisfy an alignment, return `AllocError`
    /// without appending a new page or losing the cached empty page.
    /// - 手段 / Method: 1 KiB 页先分配/释放一个块得到空 root，再请求 1 MiB 对齐的块。
    /// - 判定 / Assertion: 请求失败；页数仍为 1，live 仍为 0，空页仍可复用。
    #[test]
    fn empty_tail_alignment_failure_does_not_append() {
        let bump = BumpListAlloc::new(PageSize::P1K).expect("1 KiB 页");
        let layout = Layout::from_size_align(8, 8).expect("布局合法");
        let block = bump.core_().allocate_(layout).expect("分配成功");
        let ptr = block_ptr_(block);
        // SAFETY: 指针来自同一 allocator 与 layout。
        unsafe { deallocate_(ptr, layout) };
        assert_eq!(count_pages_(&bump), 1);
        assert_eq!(count_live_(&bump), 0);

        let over_aligned = Layout::from_size_align(8, 1 << 20).expect("布局合法");
        assert!(bump.core_().allocate_(over_aligned).is_err());
        assert_eq!(count_pages_(&bump), 1);
        assert_eq!(count_live_(&bump), 0);

        // 空页仍然可用。
        let again = bump.core_().allocate_(layout).expect("空页应当仍可复用");
        assert_eq!(count_live_(&bump), 1);
        // SAFETY: 指针来自同一 allocator 与 layout。
        unsafe { deallocate_(block_ptr_(again), layout) };
        assert_eq!(count_pages_(&bump), 1);
    }

    /// 测试目标：root 页容量不足、但请求能放进普通页时会追加普通页。
    /// Test goal: When the root page is too small but the request fits a normal page, a
    /// normal page is appended.
    /// - 手段 / Method: 在 1 KiB 页上分配一个 960 字节块（超过 root 可用容量，但小于
    ///   普通页容量）。
    /// - 判定 / Assertion: 分配成功且页数为 2；释放后普通页被归还，只保留 root 页。
    #[test]
    fn root_capacity_spills_to_normal_page() {
        let bump = BumpListAlloc::new(PageSize::P1K).expect("1 KiB 页");
        let layout = Layout::from_size_align(960, 8).expect("布局合法");
        let block = bump
            .core_()
            .allocate_(layout)
            .expect("普通页应当放得下 960 字节");
        assert_eq!(count_pages_(&bump), 2);
        assert_eq!(count_live_(&bump), 1);
        // SAFETY: 指针来自同一 allocator 与 layout。
        unsafe { deallocate_(block_ptr_(block), layout) };
        assert_eq!(count_live_(&bump), 0);
        assert_eq!(count_pages_(&bump), 1);
    }

    /// 测试目标：默认策略下，超过页容量的请求直接返回 `AllocError`，不追加 Page。
    /// Test goal: Under the default policy, a request larger than the page returns
    /// `AllocError` without appending a page.
    /// - 手段 / Method: 1 KiB 页上请求 8 KiB。
    /// - 判定 / Assertion: `allocate_` 返回错误，页数仍为构造时的 1。
    #[test]
    fn oversized_request_is_rejected_without_page() {
        let bump = BumpListAlloc::new(PageSize::P1K).expect("1 KiB 页");
        let layout = Layout::from_size_align(8 * 1024, 8).expect("布局合法");
        assert!(bump.core_().allocate_(layout).is_err());
        assert_eq!(count_pages_(&bump), 1);
        assert_eq!(count_live_(&bump), 0);
    }

    /// 测试目标：零尺寸分配不追加 Page，释放也不改变链表。
    /// Test goal: A zero-sized allocation appends no page and its deallocation leaves the
    /// list unchanged.
    /// - 手段 / Method: 1 KiB 页上分配/释放 `Layout::new::<()>()`。
    /// - 判定 / Assertion: 页数始终为 1（root 页），返回地址按对齐。
    #[test]
    fn zero_sized_allocation_has_no_page() {
        let bump = BumpListAlloc::new(PageSize::P1K).expect("1 KiB 页");
        let layout = Layout::new::<()>();
        let block = bump.core_().allocate_(layout).expect("零尺寸分配成功");
        let ptr = block_ptr_(block);
        assert_eq!(count_pages_(&bump), 1);
        assert_eq!(ptr.as_ptr() as usize % layout.align(), 0);

        // SAFETY: 同一 allocator 与 layout 的零尺寸分配。
        unsafe { deallocate_(ptr, layout) };
        assert_eq!(count_pages_(&bump), 1);
    }

    /// 测试目标：64 位下 256 KiB 页可用，页内 cell 数达到上限；32 位下构造失败。
    /// Test goal: The 256 KiB page is usable on 64-bit and rejected on 32-bit.
    /// - 手段 / Method: 按目标指针宽度构造 `PageSize::P256K`。
    /// - 判定 / Assertion: 64 位页 cell 数为 32768，且可完成一次分配/释放；32 位返回错误。
    #[test]
    fn p256k_page_boundary() {
        #[cfg(target_pointer_width = "64")]
        {
            let bump = BumpListAlloc::new(PageSize::P256K).expect("64 位支持 256 KiB 页");
            assert_eq!(PageSize::P256K.cells(), 1usize << 15);
            let layout = Layout::from_size_align(8, 8).expect("布局合法");
            let block = bump.core_().allocate_(layout).expect("分配成功");
            let ptr = block_ptr_(block);
            assert_eq!(count_live_(&bump), 1);
            // SAFETY: 指针来自同一 allocator 与 layout。
            unsafe { deallocate_(ptr, layout) };
            // 256 KiB 页也遵循“只保留 root 空页”的策略。
            assert_eq!(count_pages_(&bump), 1);
            assert_eq!(count_live_(&bump), 0);
        }

        #[cfg(target_pointer_width = "32")]
        {
            assert!(BumpListAlloc::new(PageSize::P256K).is_err());
        }
    }

    /// 测试目标：`BumpListAlloc` 句柄与一个指针同宽。
    /// Test goal: The `BumpListAlloc` handle is exactly one pointer wide.
    /// - 手段 / Method: 编译期/运行期比较 `size_of::<BumpListAlloc<NoFreeList, Global>>()` 与
    ///   `size_of::<usize>()`。
    /// - 判定 / Assertion: 两者相等。
    #[test]
    fn allocator_handle_is_one_pointer() {
        let handle = BumpListAlloc::new(PageSize::P1K).expect("1 KiB 页应当受支持");
        assert_eq!(
            core::mem::size_of::<BumpListAlloc<NoFreeList, Global>>(),
            core::mem::size_of::<usize>()
        );
        assert_eq!(
            core::mem::size_of_val(&handle),
            core::mem::size_of::<usize>()
        );
    }

    /// 测试目标：持有活跃块时移动 `BumpListAlloc`，块仍能正确归还。
    /// Test goal: Moving `BumpListAlloc` while a block is live keeps the block and its
    /// page valid.
    /// - 手段 / Method: 通过 `&bump` 分配并写入一个 64 字节块，结束借用后把句柄移动到
    ///   新变量，再从新位置读取数据并通过 `&moved` 归还。
    /// - 判定 / Assertion: 移动后读回原值，归还成功且不崩溃；这依赖 Page owner 指向
    ///   堆上稳定的第一页而不是句柄地址。
    #[test]
    fn moving_allocator_keeps_pages_valid() {
        let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页");
        let layout = Layout::from_size_align(64, 8).expect("布局合法");
        let ptr = {
            let alloc: &BumpListAlloc = &bump;
            let block = Allocator::allocate(&alloc, layout).expect("分配成功");
            block.cast::<u8>()
        };
        // SAFETY: 块至少 8 字节，写入一个 u64 不越界。
        unsafe { ptr.cast::<u64>().write(0xA5A5_5A5A_1234_5678) };

        let moved = bump;
        let alloc: &BumpListAlloc = &moved;
        // SAFETY: 块仍然活跃，读取之前写入的 u64。
        assert_eq!(unsafe { ptr.cast::<u64>().read() }, 0xA5A5_5A5A_1234_5678);
        // SAFETY: 指针来自同一 allocator 与 layout。
        unsafe { Allocator::deallocate(&alloc, ptr, layout) };
        drop(moved);
    }

    /// 2 KiB 的底层分配器，用来触发“第一页放不下全部元数据”。
    struct BigAlloc {
        _padding: [u8; 2048],
    }

    unsafe impl Allocator for BigAlloc {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            Global.allocate(layout)
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            // SAFETY: 由 Allocator::deallocate 的调用方保证契约。
            unsafe { Global.deallocate(ptr, layout) }
        }
    }

    /// 测试目标：第一页无法容纳 `A` 时返回 `PageSizeTooSmallForAllocator`。
    /// Test goal: When the first page cannot hold `A`, `PageSizeTooSmallForAllocator` is
    /// returned.
    /// - 手段 / Method: 用 2 KiB 的 `BigAlloc` 在 1 KiB 页上构造 allocator。
    /// - 判定 / Assertion: 返回 `PageSizeTooSmallForAllocator { page_size: P1K }`，且
    ///   不会尝试申请第一页。
    #[test]
    fn page_size_too_small_for_big_allocator() {
        let result = BumpListAlloc::new_in(
            BigAlloc {
                _padding: [0u8; 2048],
            },
            PageSize::P1K,
        );
        assert!(matches!(
            result,
            Err(crate::BumpListAllocError::PageSizeTooSmallForAllocator {
                page_size: PageSize::P1K
            })
        ));
    }

    /// 测试目标：拥有型 `BumpListAlloc` 可以直接使用方法语法调用 `Allocator`。
    /// Test goal: An owned `BumpListAlloc` can call `Allocator` methods with method
    /// syntax.
    /// - 手段 / Method: `bump.allocate(layout)` 分配一个 `u8`，再用
    ///   `bump.deallocate(...)` 归还。
    /// - 判定 / Assertion: 两次调用都成功，说明方法解析没有因 `&BumpListAlloc` 的
    ///   通用 impl 产生歧义。
    #[test]
    fn owned_allocator_method_syntax() {
        let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页");
        let layout = Layout::new::<u8>();
        let block = bump.allocate(layout).expect("分配成功");
        // SAFETY: 指针来自同一 allocator 与 layout。
        unsafe { bump.deallocate(block.cast(), layout) };
    }

    /// 测试目标：`BumpListAlloc` 与 `&BumpListAlloc` 都实现 `Clone` 与
    /// `AllocatorClone`。
    /// Test goal: Both `BumpListAlloc` and `&BumpListAlloc` implement `Clone` and
    /// `AllocatorClone`.
    /// - 手段 / Method: 编译期 trait 断言。
    /// - 判定 / Assertion: 断言通过。
    #[test]
    fn allocator_is_clone_and_allocator_clone() {
        fn assert_allocator_clone<T: Allocator + AllocatorClone + Clone>() {}
        assert_allocator_clone::<BumpListAlloc<NoFreeList, Global>>();
        assert_allocator_clone::<&BumpListAlloc<NoFreeList, Global>>();
    }

    /// 测试目标：慢路径优先复用 pending 缓存页，而不是向 backing 申请新页。
    /// Test goal: The slow path reuses cached pending pages instead of allocating new
    /// ones from the backing allocator.
    /// - 手段 / Method: 先制造 pending 缓存，再一次性分配 512 个 16B 块（需要十多页，
    ///   远多于缓存数），最后检查 pending 长度。
    /// - 判定 / Assertion: 第二轮分配后 pending 归零，说明缓存页已被复用；若不复用，
    ///   纯分配阶段不会有页变空，pending 会保持原值。
    #[test]
    fn slow_path_reuses_cached_pages_() {
        let bump = BumpListAlloc::new(PageSize::P1K).expect("1 KiB 页");
        let core = bump.core_();
        let layout = Layout::from_size_align(16, 8).expect("布局合法");

        let mut blocks = [None; 512];
        for slot in &mut blocks {
            *slot = Option::Some(bump.allocate(layout).expect("分配成功"));
        }
        let reader = core.active_enter_();
        for block in blocks.into_iter().flatten() {
            // SAFETY: 同一 allocator / layout，且每块只释放一次。
            unsafe { bump.deallocate(block.cast(), layout) };
        }
        drop(reader);
        let cached = core.pending_len_();
        assert!(cached > 0, "前置条件：应有缓存页");

        let mut blocks = [None; 512];
        for slot in &mut blocks {
            *slot = Option::Some(bump.allocate(layout).expect("分配成功"));
        }
        assert_eq!(
            core.pending_len_(),
            0,
            "慢路径应把缓存页全部复用掉（纯分配阶段不会有新的空页）"
        );
    }

    /// 测试目标：强制抢占下，释放路径只能在 `active_ == 0` 时归还空页；负对照开关
    /// 打开时（模拟 CAP/时间到期立即归还）会读到已归还的 Page。
    /// Test goal: Under forced preemption the release path may free an empty page only
    /// when `active_ == 0`; with the negative-control switch on (immediate free) the
    /// paused reader touches an already-freed page.
    /// - 手段 / Method: 分配 12 个 200B 块（至少两页）；让一个线程在快路径读到
    ///   `tail_hint` 后停住（`HINT_PAUSE_` 钩子），主线程按分配顺序释放全部块，使
    ///   tail 页在 root 已空后被摘链；随后放开钩子让读者继续。
    /// - 判定 / Assertion: 默认协议下读者看到 `UNLINKING` 并回退慢路径，测试正常结束；
    ///   把 `EXPERIMENT_IMMEDIATE_FREE_` 置为 `true` 再用 ASan 跑，同一测试会报
    ///   heap-use-after-free。本测试本身只验证「默认协议不崩、不阻塞」。
    #[test]
    fn forced_preemption_keeps_pending_page_alive_() {
        use std::{sync::atomic::Ordering as StdOrdering, thread};

        let bump = BumpListAlloc::new(PageSize::P1K).expect("1 KiB 页");
        let layout = Layout::from_size_align(200, 8).expect("布局合法");
        let mut blocks = [None; 12];
        for slot in &mut blocks {
            *slot = Option::Some(bump.allocate(layout).expect("分配成功"));
        }

        HINT_PAUSED_.store(false, StdOrdering::Release);
        HINT_PAUSE_.store(true, StdOrdering::Release);
        thread::scope(|scope| {
            let bump = &bump;
            let reader = scope.spawn(move || bump.allocate(layout).is_ok());
            // 等读者停在「已拿到 tail 指针、尚未抢页锁」的窗口里。
            let mut spins = 0u64;
            while !HINT_PAUSED_.load(StdOrdering::Acquire) {
                spins += 1;
                assert!(spins < 1_000_000_000, "读者没有进入快路径窗口");
                core::hint::spin_loop();
            }
            // 按分配顺序释放：root 先空、tail 页后空，tail 页会被 root 空路径摘链。
            for slot in blocks.iter_mut() {
                if let Option::Some(block) = slot.take() {
                    // SAFETY: 同一 allocator / layout，且每块只释放一次。
                    unsafe { bump.deallocate(block.cast(), layout) };
                }
            }
            HINT_PAUSE_.store(false, StdOrdering::Release);
            let allocated = reader.join().expect("读者线程不应 panic");
            assert!(allocated, "读者应回退到慢路径并分配成功");
        });
    }

    /// 测试目标：`BumpListAlloc` 及其共享引用满足 `Send + Sync`。
    /// Test goal: `BumpListAlloc` and its shared reference are `Send + Sync`.
    /// - 手段 / Method: 编译期 trait 断言。
    /// - 判定 / Assertion: 断言通过。
    #[test]
    fn allocator_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<BumpListAlloc<NoFreeList, Global>>();
        assert_send_sync::<&BumpListAlloc<NoFreeList, Global>>();
    }
}
