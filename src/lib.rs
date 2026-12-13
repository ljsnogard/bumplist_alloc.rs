//! `bumplist-alloc`：以固定大小 Page 链表组织的 bump 分配器。
//!
//! 设计目标：
//!
//! - 标准 [`core::alloc::Allocator`]：`BumpListAlloc` 与 `&BumpListAlloc` 都可用；
//!   `Arc` / `Rc` 的 `Allocator` / `AllocatorClone` 由 std 直接提供，`Box` 等稳定
//!   `Deref` 句柄可通过 [`BumpListAllocRef`] 适配成本地 allocator 类型。按借用使用时
//!   的块带有借用生命周期；
//! - `Clone` 只增加共享第一页 Core 的引用计数，不复制 Page 或底层分配器；最后一个
//!   句柄析构时才归还所有 Page。`A: Send` 时 `Send + Sync`（不要求 `A: Sync`）；
//! - 每个实例的所有普通 Page 大小相同，页大小从有限的 [`PageSize`] 选项中选取；
//!   选择 [`BigPage`] 策略后，超页请求由独立的大页链表承接，其布局由请求决定；
//! - Page 之间用指针串成双向链表，Page 头与块头都内嵌在 Page 内存中；
//! - 每个 Page 有独立的页锁，普通归还只需要页锁；只有空页摘链才需要 allocator 的
//!   链表锁；
//! - 普通页整页块全部释放后按策略保留一个空页或归还底层分配器；第一页承载分配器
//!   元数据，永久保留。
//!
//! # 基本用法
//!
//! ```
//! use bumplist_alloc::{BumpListAlloc, PageSize};
//! use std::vec::Vec;
//!
//! let bump = BumpListAlloc::new(PageSize::P4K)?;
//! let mut values: Vec<u32, &BumpListAlloc> = Vec::new_in(&bump);
//! values.extend_from_slice(&[1, 2, 3, 4]);
//! assert_eq!(&values[..], &[1, 2, 3, 4]);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # 固定页大小
//!
//! 同一个分配器实例的所有普通 Page 大小相同。默认策略（[`NoFreeList`]）下，一个分配
//! 块必须完整落在一个普通 Page 内；无法保证放进普通页的请求返回
//! [`core::alloc::AllocError`]，不会跨页，也不会临时申请大页。
//!
//! # `BigPage` 策略
//!
//! 大页不再是 Cargo 特性，而是和 free-list 一样通过类型参数在构造时选择：
//!
//! ```rust
//! use bumplist_alloc::{BigPage, BumpListAlloc, MostFullFirst, PageSize};
//! use std::alloc::Global;
//!
//! // 只打开大页。
//! let bump = BumpListAlloc::with_big_page(Global, PageSize::P2K)?;
//! assert!(bump.big_page_enabled());
//!
//! // 大页 + free-list。
//! let bump = BumpListAlloc::with_policy::<BigPage<MostFullFirst>>(Global, PageSize::P2K)?;
//! assert!(bump.big_page_enabled());
//! assert!(bump.free_list_enabled());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! [`BigPage`] 由 [`AllocStrategy`] 的 `BIG_PAGE` 维度控制；内置 free-list 策略通过
//! blanket impl 自动成为“大页关闭”的策略。选中大页后，超过普通页容量（包括对齐
//! padding）的请求由独立的单块 Page 承接：每次分配一块只放一个块的专用 Page，块头
//! 仍位于页内很小的 cell 下标，因此复用现有的页锁与 `returned_ == used_` 判空逻辑；
//! 块释放后整页立即摘链并归还给底层分配器。大页与普通页使用两条互不相邻的链表，
//! 普通页的分配、释放与空页缓存路径看不到大页。
//!
//! 大页代码始终参与编译；`BumpListCore` 中常驻大页链表头尾（64 位下多 16 字节），
//! 这是“默认不改 Cargo.toml、按 arena 选择”的固定元数据代价。普通分配的每块热路径
//! 不增加大页判断，只有超页 / 页变空等冷路径才会检查策略。
//!
//! # 单指针句柄与第一页元数据
//!
//! 与 `A` 无关的页链表、页大小与链表锁放在非泛型 `BumpListCore` 中；Core、Page 头
//! 与底层分配器 `A` 一起内嵌在第一页的 `InitPage<A>` 里。`BumpListAlloc<S, A>` 只是
//! `NonNull<InitPage<A>>`，与一个指针同宽，因此可以安全移动；Page 的 owner 指向第一页
//! 里地址稳定的 Core，不依赖句柄自身的地址。
//!
//! `BumpListCore` 保存一个指向 `A` 的 `NonNull<dyn Allocator>`，所有对 `A` 的
//! allocate / deallocate 都通过它转发，并由 backing lock 串行化。第一页在构造时
//! 申请；析构时先把 `A` 移出第一页，再用移出的 `A` 归还第一页本身。
//!
//! # `stats` 特性
//!
//! 启用 `stats` 后，每个实例可通过 `BumpListAlloc::stats()` 读取普通页数、大页数、
//! 存活字节、峰值字节与分配 / 释放次数，通过 `BumpListAlloc::reset_peak()` 重置
//! 峰值；clone 句柄共享同一份计数。计数使用 `Relaxed` 原子，关闭特性时 Core 不含
//! 统计字段、热路径没有额外指令。字段口径见 `BumpListStats`。
//!
//! # `no_std` 与 `std` 特性
//!
//! 默认 `no_std`，只依赖 `core` 与 `alloc`。开启 `std` 特性后，[`BumpListAlloc`]
//! 析构时会扫描页内块链，并在发现未释放块时把警告写到 stderr；默认构建不输出警告，
//! 但仍然会通过块链检查页状态。

#![feature(allocator_ext, coerce_unsized, unsize)]
#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

extern crate alloc;

#[cfg(any(test, feature = "std"))]
extern crate std;

mod alloc_;
mod alloc_ref_;
mod big_page_;
mod boxed_;
#[cfg(feature = "denco_arena")]
mod denco_arena_;
mod error_;
mod free_list_;
mod init_page_;
mod page_;
mod page_index_;
mod page_size_;
mod stable_handle_;
mod state_;
#[cfg(feature = "stats")]
mod stats_;

pub use alloc_::{BumpListAlloc, TrBumpListAlloc};
pub use alloc_ref_::BumpListAllocRef;
pub use big_page_::BigPage;
pub use boxed_::Box;
#[cfg(feature = "denco_arena")]
pub use denco_arena_::BumpListArenaError;
pub use error_::BumpListAllocError;
#[cfg(feature = "tree_index")]
pub use free_list_::TreeFit;
pub use free_list_::{
    AllocStrategy, FreeListStrategy, LeastFullFirst, MostFullFirst, NoFreeList, SegregatedFit,
};
pub use page_size_::{MAX_PAGE_BYTES, MAX_PAGE_CELLS, PageSize};
pub use stable_handle_::TrStableCloneHandle;
#[cfg(feature = "stats")]
pub use stats_::BumpListStats;

/// 导出依赖的 crate
pub mod x_deps {
    pub use abs_mm;

    #[cfg(feature = "denco_arena")]
    pub use abs_denco;
}
