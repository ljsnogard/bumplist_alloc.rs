//! free-list 策略：trait 与内置策略标记类型。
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
//! > 注意：在到达 1.0 之前，[`FreeListStrategy`] 的方法面可能随 free-list 的实现扩展而
//! > 增加；第三方实现需要跟随更新。这是「允许用户自定义策略」与「未来可扩展」之间的
//! > 有意取舍。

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

/// 把某个编译期 [`FreeListStrategy`] 擦除成运行时可调用的配置。
///
/// `BumpListCore` 是非泛型类型，不能直接携带 `S`；这里把 `S` 的 `ENABLED` / `MODE` 与
/// 两个选块 / 选页钩子固化为一组函数指针，构造时写入 Core。`NoFreeList` 的 `mode_` 为
/// [`FreeListMode::Off`]，因此 free-list 代码路径在运行期被一次分支跳过（时间开销可忽略）。
#[derive(Clone, Copy)]
pub(crate) struct FreeListConfig {
    /// free-list 实现模式。
    pub(crate) mode_: FreeListMode,
    /// 页级选页钩子（仅 `PerPage` 模式使用）。
    pub(crate) prefer_page_: fn(u16, u16) -> bool,
    /// 块级选块钩子（仅 `PerPage` 模式使用）。
    pub(crate) prefer_block_: fn(u16, u16) -> bool,
}

impl FreeListConfig {
    /// 由编译期策略 `S` 构造配置。
    pub(crate) fn of_<S: FreeListStrategy>() -> Self {
        Self {
            mode_: FreeListMode::from_u8_(S::MODE),
            prefer_page_: S::prefer_page,
            prefer_block_: S::prefer_block,
        }
    }
}
