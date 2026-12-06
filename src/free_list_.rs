//! free-list 与组合分配策略：trait、内置策略标记类型与 `AllocStrategy`。
//!
//! free-list 特性让用户主动归还的内存进入一个已回收列表，供后续分配复用。是否启用由
//! [`BumpListAlloc`](crate::BumpListAlloc) 的**编译期泛型参数**决定：默认
//! [`NoFreeList`] 关闭 free-list，行为与未引入该特性时完全一致（zero-cost）。用户通过
//! [`BumpListAlloc::with_strategy`](crate::BumpListAlloc::with_strategy) 显式选择策略。
//!
//! 策略类型都是零大小标记类型（ZST），通过 [`FreeListStrategy`] 的关联常量与方法参与
//! 分发：`ENABLED` 决定是否启用 free-list，`prefer_page` / `prefer_block` 分别决定页级
//! 与块级的选择顺序。用户可以通过实现 [`FreeListStrategy`] 定义自己的策略。
//!
//! [`AllocStrategy`] 是更高一层的组合维度：内置 free-list 策略通过 blanket impl 自动
//! 成为「大页关闭」的分配策略；[`BigPage`](crate::BigPage) 在任意策略之上打开大页。
//! 这样 free-list 与 big-page 两个维度可以独立组合，而无需继续增加泛型参数。
//!
//! > 注意：在到达 1.0 之前，[`FreeListStrategy`] 与 [`AllocStrategy`] 的方法面可能随
//! > 实现扩展而增加；第三方实现需要跟随更新。这是「允许用户自定义策略」与「未来可扩展」
//! > 之间的有意取舍。

/// 页级 free-list 策略。
///
/// 由 [`BumpListAlloc`](crate::BumpListAlloc) 的泛型参数选择；所有实现都应是零大小的
/// 标记类型。用户可以实现本 trait 来定义自定义策略。
///
/// # Examples
///
/// ```
/// use bumplist_alloc::{BumpListAlloc, FreeListStrategy, NoFreeList, PageSize};
///
/// // 显式选择默认策略：关闭 free-list。
/// let bump = BumpListAlloc::<NoFreeList>::new(PageSize::P4K)?;
/// assert!(!bump.free_list_enabled());
///
/// // 自定义策略：开启 free-list，且页级采用「最空页优先」（空闲 cell 更多者优先）。
/// struct MostEmpty;
/// impl FreeListStrategy for MostEmpty {
///     const ENABLED: bool = true;
///     fn prefer_page(a: u16, b: u16) -> bool { a > b }
/// }
/// let custom = BumpListAlloc::with_strategy::<MostEmpty, _>(std::alloc::Global, PageSize::P4K)?;
/// assert!(custom.free_list_enabled());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub trait FreeListStrategy {
    /// 是否启用 free-list。
    ///
    /// [`NoFreeList`] 为 `false`；启用 free-list 的策略为 `true`。该常量用于编译期消去
    /// free-list 相关代码路径，保证关闭时的 zero-cost。
    const ENABLED: bool;

    /// free-list 的实现模式：`0` = 关闭，`1` = 每页空闲链 + 线性选页（自定义策略的
    /// 默认值），`2` = B 树尺寸索引（仅 `tree_index` 特性），`3` = 页级 `free_max_`
    /// 尺寸类索引（`SegregatedFit`），`4` / `5` = 页级 `returned_` 尺寸类索引
    /// （最满页 / 最空页优先）。
    ///
    /// 该常量是 `#[doc(hidden)]` 的内部实现细节，自定义策略通常不需要覆盖它。
    /// 覆盖为 3/4/5 时要求策略的页级 / 块级偏好符合对应模式的语义。
    #[doc(hidden)]
    const MODE: u8 = 1;

    /// 页级选页：`a` 是否比 `b` 更优先。
    ///
    /// 两个参数分别是候选页的「空闲 cell 数」。默认实现是**最满页优先**：空闲 cell
    /// 更少（即离整页归还更远、活跃块更多）的页优先，从而把空闲集中到少数「快空」的
    /// 页里，尽早整页归还、降低峰值页数。
    #[inline]
    fn prefer_page(a: u16, b: u16) -> bool {
        a < b
    }

    /// 块级选块：`a` 是否比 `b` 更优先。
    ///
    /// 两个参数分别是候选空闲块的 span（cell 数）。默认实现是 **best-fit**：更小的
    /// 空闲块优先，减少拆分产生的内部碎片。
    #[inline]
    fn prefer_block(a: u16, b: u16) -> bool {
        a < b
    }
}

/// 组合分配策略：把 free-list 与 big-page 等维度组合成一个编译期策略。
///
/// 每个内置 [`FreeListStrategy`] 都通过 blanket impl 自动实现本 trait，且
/// [`BIG_PAGE`](AllocStrategy::BIG_PAGE) 为 `false`；[`BigPage`](crate::BigPage) 在
/// 任意 `AllocStrategy` 之上把大页打开。这样默认行为保持不变，用户可以在构造时通过
/// 类型参数显式选择组合。
///
/// # Examples
///
/// ```
/// use bumplist_alloc::{AllocStrategy, BigPage, MostFullFirst, NoFreeList};
///
/// // 内置 free-list 策略默认关闭大页。
/// assert!(!<NoFreeList as AllocStrategy>::BIG_PAGE);
/// assert!(!<MostFullFirst as AllocStrategy>::BIG_PAGE);
///
/// // 组合器打开大页，并保留 P 的 free-list 维度。
/// assert!(<BigPage<MostFullFirst> as AllocStrategy>::BIG_PAGE);
/// ```
pub trait AllocStrategy {
    /// 该策略使用的 free-list 维度。
    type FreeList: FreeListStrategy;

    /// 是否启用大页。
    ///
    /// `false` 时超过普通页容量的请求返回 [`AllocError`](core::alloc::AllocError)；
    /// `true` 时由独立的单块大页承接。
    const BIG_PAGE: bool;
}

impl<S: FreeListStrategy> AllocStrategy for S {
    type FreeList = S;
    const BIG_PAGE: bool = false;
}

/// 默认策略：关闭 free-list，等价于引入该特性之前的行为。
///
/// # Examples
///
/// ```
/// use bumplist_alloc::{BumpListAlloc, NoFreeList, PageSize};
///
/// let bump = BumpListAlloc::<NoFreeList>::new(PageSize::P4K)?;
/// assert!(!bump.free_list_enabled());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
pub struct NoFreeList;

impl FreeListStrategy for NoFreeList {
    const ENABLED: bool = false;
    const MODE: u8 = 0;
}

/// free-list 算法 A：页级 best-fit（最满页优先），块级 best-fit。
///
/// 优先从「空闲 cell 最少」的页分配，把空闲集中到少数页以便尽早整页归还；页内取最小
/// 能容纳的空闲块（best-fit）。这是针对「峰值页数」指标优化的默认推荐策略。
///
/// # Examples
///
/// ```
/// use bumplist_alloc::{BumpListAlloc, MostFullFirst, PageSize};
///
/// let bump = BumpListAlloc::with_strategy::<MostFullFirst, _>(std::alloc::Global, PageSize::P4K)?;
/// assert!(bump.free_list_enabled());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
pub struct MostFullFirst;

impl FreeListStrategy for MostFullFirst {
    const ENABLED: bool = true;
    // 页级 `returned_` 尺寸类索引：按空闲 cell 数（最满页优先）定位，块级按 span
    // 升序的空闲链做 best-fit。prefer_block 由索引路径固定为 best-fit。
    const MODE: u8 = 4;
}

/// free-list 算法 C（对照）：页级 worst-fit（最空页优先），块级 best-fit。
///
/// 与 [`MostFullFirst`] 相反，优先从「空闲 cell 最多」的页分配。作为对照基准，用于验证
/// 「最满页优先」对峰值页数的作用方向（预期页数表现更差）。
///
/// # Examples
///
/// ```
/// use bumplist_alloc::{BumpListAlloc, LeastFullFirst, PageSize};
///
/// let bump = BumpListAlloc::with_strategy::<LeastFullFirst, _>(std::alloc::Global, PageSize::P4K)?;
/// assert!(bump.free_list_enabled());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
pub struct LeastFullFirst;

impl FreeListStrategy for LeastFullFirst {
    const ENABLED: bool = true;
    // 页级 `returned_` 尺寸类索引，从最空的类开始向下找。
    const MODE: u8 = 5;

    #[inline]
    fn prefer_page(a: u16, b: u16) -> bool {
        a > b
    }
    // prefer_block 使用默认（best-fit）。
}

/// free-list 算法 B：页级 + 块级尺寸类索引（segregated fit）。
///
/// 页级按 `free_max_`（页内最大空闲块 span）分尺寸类，选页时从「能容纳请求的最小
/// 尺寸类」开始，用非空位图 O(1) 定位候选类；块级空闲链按 span 升序排列，
/// 把每个不同 span 视为一个连续尺寸类，链头方向找到的第一个可容纳块就是 best-fit。
/// 两者配合使选页 / 选块都接近 O(1)，适合页数与空闲块都很多、碎片化严重的场景。
///
/// 说明：块级没有采用固定数量的尺寸类数组，而是用有序链表达「连续尺寸类」——这样
/// 不需要在 Page 头里再塞若干个类头，仍能 O(1) 取到 best-fit 并保持精确。
///
/// 与 [`MostFullFirst`] 的区别：`MostFullFirst` 以「空闲 cell 最少」为主序（尽量让
/// 页更满、更早整页归还）；`SegregatedFit` 以「最大空闲块刚好够用」为主序（尽量
/// 减少大块被小请求切碎）。两者都使用相同的页内相邻空闲块合并。
///
/// # Examples
///
/// ```
/// use bumplist_alloc::{BumpListAlloc, PageSize, SegregatedFit};
///
/// let bump = BumpListAlloc::with_strategy::<SegregatedFit, _>(std::alloc::Global, PageSize::P4K)?;
/// assert!(bump.free_list_enabled());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
// qual:api — public API, callers live outside this crate
pub struct SegregatedFit;

impl FreeListStrategy for SegregatedFit {
    const ENABLED: bool = true;
    // 页级 `free_max_` 尺寸类索引 + 页内按 span 升序的 best-fit 链。
    const MODE: u8 = 3;
}

/// free-list 算法 B（实验，`tree_index` 特性）：用 B 树按空闲块尺寸做 O(log n) best-fit
/// 索引。
///
/// 与 [`MostFullFirst`] / [`LeastFullFirst`] 的「线性扫描所有页」不同，本策略把每个空闲
/// 块的 `(span, page, cell)` 作为键插入一棵 [`bplustree_cmp::BTree`]，分配时用
/// `range(lower_bound..)` 直接定位最小的可容纳空闲块，把查找复杂度从 O(页数 × 块数)
/// 降到 O(log n)。适合空闲块数量大、页数多的场景。
///
/// 这是实验性策略：树的节点由 bplus_tree_cmp 内部的 SlabList 分块分配（不会随使用产生
/// 内存碎片），但整页空掉时通过「重建索引」回收失效条目，代价是偶发的 O(总空闲块)。
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
#[cfg(feature = "tree_index")]
// qual:api — public API, callers live outside this crate
pub struct TreeFit;

#[cfg(feature = "tree_index")]
impl FreeListStrategy for TreeFit {
    const ENABLED: bool = true;
    const MODE: u8 = 2;
    // prefer_page / prefer_block 不会被树模式使用。
}

/// free-list 的实现模式（内部）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FreeListMode {
    /// 关闭 free-list。
    Off,
    /// 每页空闲链 + 线性选页（自定义策略的默认路径）。
    PerPage,
    /// B 树尺寸索引（`TreeFit`，仅 `tree_index` 特性）。
    #[cfg(feature = "tree_index")]
    Tree,
    /// 页级 `free_max_` 尺寸类索引（`SegregatedFit`）。
    Segregated,
    /// 页级 `returned_` 尺寸类索引，最满页优先（`MostFullFirst`）。
    MostFull,
    /// 页级 `returned_` 尺寸类索引，最空页优先（`LeastFullFirst`）。
    LeastFull,
}

impl FreeListMode {
    /// 由 [`FreeListStrategy::MODE`] 的 u8 值还原。
    pub(crate) const fn from_u8_(mode: u8) -> Self {
        match mode {
            0 => Self::Off,
            #[cfg(feature = "tree_index")]
            2 => Self::Tree,
            3 => Self::Segregated,
            4 => Self::MostFull,
            5 => Self::LeastFull,
            _ => Self::PerPage,
        }
    }

    /// 是否使用页级尺寸类索引（需要第一页扩展区中的 `PageIndex`）。
    pub(crate) const fn indexed(self) -> bool {
        matches!(self, Self::Segregated | Self::MostFull | Self::LeastFull)
    }

    /// 是否使用页内空闲链（`PerPage` 与所有页级索引模式）。
    pub(crate) const fn uses_free_chain(self) -> bool {
        match self {
            Self::Off => false,
            #[cfg(feature = "tree_index")]
            Self::Tree => false,
            _ => true,
        }
    }
}

/// 把某个编译期 [`AllocStrategy`] 擦除成运行时可调用的配置。
///
/// `BumpListCore` 是非泛型类型，不能直接携带 `S`；这里把 `S::FreeList` 的
/// `ENABLED` / `MODE` 与两个选块 / 选页钩子，以及 `S::BIG_PAGE`，固化为一组运行期
/// 字段，构造时写入 Core。`NoFreeList` 的 `mode_` 为 [`FreeListMode::Off`]、
/// `big_page_` 为 `false`，因此相关代码路径在运行期被一次分支跳过。
#[derive(Clone, Copy)]
pub(crate) struct FreeListConfig {
    /// free-list 实现模式。
    pub(crate) mode_: FreeListMode,
    /// 是否启用大页策略；紧跟在 `mode_` 后面以复用 padding，保持配置仍为 24 字节。
    pub(crate) big_page_: bool,
    /// 页级选页钩子（仅 `PerPage` 模式使用）。
    pub(crate) prefer_page_: fn(u16, u16) -> bool,
    /// 块级选块钩子（仅 `PerPage` 模式使用）。
    pub(crate) prefer_block_: fn(u16, u16) -> bool,
}

impl FreeListConfig {
    /// 由编译期策略 `S` 构造配置。
    pub(crate) fn of_<S: AllocStrategy>() -> Self {
        Self {
            mode_: FreeListMode::from_u8_(S::FreeList::MODE),
            big_page_: S::BIG_PAGE,
            prefer_page_: S::FreeList::prefer_page,
            prefer_block_: S::FreeList::prefer_block,
        }
    }
}
