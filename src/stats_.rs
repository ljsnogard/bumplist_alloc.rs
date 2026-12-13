//! `stats` 特性：每个实例的页数、存活字节与峰值计数。
//!
//! 本模块只在启用 `stats` 特性时编译。特性关闭时 [`BumpListCore`] 不包含任何统计
//! 字段，分配 / 释放热路径上也没有对应的指令，保持原有的 zero-cost 行为。
//!
//! [`BumpListCore`]: crate::alloc_::BumpListCore
//!
//! # 口径
//!
//! - [`BumpListStats::pages`]：当前普通页数量，**包含**永远保留的第一页（root）。
//!   因此刚创建、还没有追加页的实例为 1；空页回收后最小也回到 1。最后一份第一页
//!   在最后一个句柄析构时归还，之后已经无法再调用 `stats()`。
//! - [`BumpListStats::big_pages`]：当前大页数量；只有 `BigPage` 策略下才可能非零。
//! - [`BumpListStats::live_bytes`]：成功分配且尚未释放的用户请求字节数之和，即分配时
//!   `Layout::size()` 的累计值。它不包含页头、块头、对齐 padding 与页尾未使用空间。
//!   零尺寸分配没有块，不计入。
//! - [`BumpListStats::peak_bytes`]：`live_bytes` 观测到的历史最大值。并发下它可能略
//!   高于任一时刻真正同时存活的字节数，但不会低于；`reset_peak` 把它重置为当前的
//!   `live_bytes`。
//! - [`BumpListStats::allocations`] / [`BumpListStats::deallocations`]：成功分配 /
//!   释放的次数，零尺寸不计。
//!
//! 所有计数都使用 `Relaxed` 原子：单个字段的更新不会丢失，但 [`BumpListStats`] 的
//! 各字段来自不同时刻，不构成一致快照。`Clone` 出来的句柄共享同一份计数。

use core::sync::atomic::{AtomicUsize, Ordering};

/// 一个 `BumpListAlloc` 实例的统计快照。
///
/// 由 `BumpListAlloc::stats()` 返回；字段口径见[模块文档](self)。
///
/// # Examples
///
/// ```
/// use bumplist_alloc::{BumpListAlloc, BumpListStats, PageSize};
/// use core::alloc::{Allocator, Layout};
///
/// let bump = BumpListAlloc::new(PageSize::P4K)?;
/// assert_eq!(
///     bump.stats(),
///     BumpListStats {
///         pages: 1,
///         ..BumpListStats::default()
///     }
/// );
///
/// let layout = Layout::from_size_align(64, 8)?;
/// let block = Allocator::allocate(&bump, layout)?;
/// assert_eq!(bump.stats().live_bytes, 64);
/// // SAFETY: 块来自同一个 allocator 与 layout，且只释放一次。
/// unsafe { Allocator::deallocate(&bump, block.cast(), layout) };
/// assert_eq!(bump.stats().live_bytes, 0);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BumpListStats {
    /// 当前普通页数量，包含永远保留的第一页。
    pub pages: usize,

    /// 当前大页数量。
    pub big_pages: usize,

    /// 当前存活块按分配时 `Layout::size()` 累计的字节数。
    pub live_bytes: usize,

    /// `live_bytes` 观测到的历史最大值。
    pub peak_bytes: usize,

    /// 成功分配的次数（零尺寸不计）。
    pub allocations: u64,

    /// 成功释放的次数（零尺寸不计）。
    pub deallocations: u64,
}

/// 实例内部共享的原子计数；`Clone` 的句柄共用一份。
pub(crate) struct Stats {
    pages_: AtomicUsize,
    big_pages_: AtomicUsize,
    live_bytes_: AtomicUsize,
    peak_bytes_: AtomicUsize,
    allocations_: AtomicUsize,
    deallocations_: AtomicUsize,
}

impl Stats {
    /// 新建计数：第一页（root）总是存在，因此 `pages` 从 1 开始。
    pub(crate) const fn new_() -> Self {
        Self {
            pages_: AtomicUsize::new(1),
            big_pages_: AtomicUsize::new(0),
            live_bytes_: AtomicUsize::new(0),
            peak_bytes_: AtomicUsize::new(0),
            allocations_: AtomicUsize::new(0),
            deallocations_: AtomicUsize::new(0),
        }
    }

    /// 读取一份 `Relaxed` 快照；各字段不保证来自同一时刻。
    pub(crate) fn snapshot_(&self) -> BumpListStats {
        BumpListStats {
            pages: self.pages_.load(Ordering::Relaxed),
            big_pages: self.big_pages_.load(Ordering::Relaxed),
            live_bytes: self.live_bytes_.load(Ordering::Relaxed),
            peak_bytes: self.peak_bytes_.load(Ordering::Relaxed),
            allocations: self.allocations_.load(Ordering::Relaxed) as u64,
            deallocations: self.deallocations_.load(Ordering::Relaxed) as u64,
        }
    }

    /// 记录一次成功分配：分配次数 +1、存活字节增加并更新峰值。
    pub(crate) fn record_alloc_(&self, bytes: usize) {
        self.allocations_.fetch_add(1, Ordering::Relaxed);
        let live = self
            .live_bytes_
            .fetch_add(bytes, Ordering::Relaxed)
            .wrapping_add(bytes);
        self.peak_bytes_.fetch_max(live, Ordering::Relaxed);
    }

    /// 记录一次成功释放：释放次数 +1、存活字节减少。
    ///
    /// 调用方必须遵守 [`Allocator::deallocate`] 的契约（同一块只释放一次，且
    /// `layout` 与分配时一致），否则计数可能下溢。这里是普通整数回绕，不产生 UB。
    ///
    /// [`Allocator::deallocate`]: core::alloc::Allocator::deallocate
    pub(crate) fn record_dealloc_(&self, bytes: usize) {
        self.deallocations_.fetch_add(1, Ordering::Relaxed);
        self.live_bytes_.fetch_sub(bytes, Ordering::Relaxed);
    }

    /// 把峰值重置为当前存活字节数；当前没有存活块时即清零。
    pub(crate) fn reset_peak_(&self) {
        let live = self.live_bytes_.load(Ordering::Relaxed);
        self.peak_bytes_.store(live, Ordering::Relaxed);
    }

    /// 普通页创建后 +1。
    pub(crate) fn page_created_(&self) {
        self.pages_.fetch_add(1, Ordering::Relaxed);
    }

    /// 普通页归还底层分配器后 -1。
    pub(crate) fn page_released_(&self) {
        self.pages_.fetch_sub(1, Ordering::Relaxed);
    }

    /// 大页挂链后 +1。
    pub(crate) fn big_page_created_(&self) {
        self.big_pages_.fetch_add(1, Ordering::Relaxed);
    }

    /// 大页摘链并归还后 -1。
    pub(crate) fn big_page_released_(&self) {
        self.big_pages_.fetch_sub(1, Ordering::Relaxed);
    }
}
