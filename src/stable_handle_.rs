//! 受信任的稳定 clone 句柄 marker trait。
//!
//! [`AllocatorClone`](core::alloc::AllocatorClone) 是 core 的 unsafe trait：要求 `Clone`
//! 之后两个 allocator 仍然**等价**（任一方能释放另一方分配的块；任一方 move / drop
//! 都不得让另一方的块失效），并且 clone 不得 unwind。
//!
//! [`BumpListAlloc`] 自身满足该契约（引用计数句柄共享同一个 arena），但
//! [`BumpListAllocRef<D>`](crate::BumpListAllocRef) 的 `Clone` 只是转发下游的
//! `D::clone`。`D: Clone` 是安全 trait，crate 无法在类型系统里证明 `D::clone` 仍指向
//! 同一个 arena，因此包装的 `AllocatorClone` 实现必须再要求一个 **unsafe marker
//! trait**：把「clone 后仍等价」的责任交回给实现 `Clone` 的一侧。
//!
//! 本 crate 已为 `&BumpListAlloc`、`Arc<BumpListAlloc>`、`Rc<BumpListAlloc>` 提供实现；
//! 自定义句柄必须自行 `unsafe impl` 并遵守 [`TrStableCloneHandle`] 的 `# Safety`
//! 契约，或直接改用上述标准句柄。
//!
//! # `stable_handle_`: trusted stable clone handles
//!
//! `AllocatorClone` requires clones to be *equivalent* allocators. `BumpListAlloc`
//! satisfies this by sharing one arena through its refcounted handles, but
//! `BumpListAllocRef<D>` forwards `D::clone`, and `D: Clone` is a safe trait that can
//! clone into a fresh arena. This module therefore provides the local unsafe marker
//! trait `TrStableCloneHandle`, implemented only for `&BumpListAlloc`,
//! `Arc<BumpListAlloc>`, and `Rc<BumpListAlloc>`.

use alloc::{rc::Rc, sync::Arc};
use core::{alloc::Allocator, ops::Deref};

use crate::{BumpListAlloc, FreeListStrategy};

/// 受信任的稳定 clone 句柄：`D::clone` 必须返回指向**同一个** arena 的句柄。
///
/// [`BumpListAllocRef<D>`](crate::BumpListAllocRef) 的
/// [`AllocatorClone`](core::alloc::AllocatorClone) 实现以本 trait 为前置条件。
/// `AllocatorClone` 是 core 的 unsafe trait，要求 clone 出来的两个 allocator 等价；
/// 而包装自身无法检查 `D::clone` 的语义，因此把这份责任通过本 marker trait 交回给
/// 实现 `Clone` 的一侧。
///
/// 本 crate 为 `&BumpListAlloc`、`Arc<BumpListAlloc>`、`Rc<BumpListAlloc>` 提供实现；
/// 自定义句柄（例如 `Pin<Arc<BumpListAlloc>>`）必须自行 `unsafe impl`。
///
/// # Safety
///
/// 实现者必须保证以下三条。违反其中任何一条，都会让
/// `unsafe impl AllocatorClone for BumpListAllocRef<D, S, A>` 的承诺失效，进而使
/// std 容器在**不含用户 `unsafe`** 的代码中触发 use-after-free（参见
/// [issue #1](https://github.com/ljsnogard/bumplist_alloc.rs/issues/1)）：
///
/// 1. `D::deref` 始终返回**同一个** `BumpListAlloc`，不会在不同调用之间跳到另一份
///    arena；
/// 2. `D::clone` 返回指向**同一个** arena 的句柄：不得复制 / 新建 arena，也不得因此
///    使原 arena 的块失效；clone 与原来的句柄必须互相等价（任一方可释放对方分配的
///    块）；
/// 3. `Clone` 实现不得 unwind（不得 `panic!`、`unwrap`、断言失败等）。
///
/// 此外，`D` 的 `Deref` 目标必须在 `D` 存活期间保持有效（普通安全 `Deref` 已经隐含
/// 这一点，因为返回的引用借自 `D` 自身）。
///
/// # Examples
///
/// 借用句柄满足契约，可以配合 `BTreeMap` 等类型参数要求 `AllocatorClone` 的容器：
///
/// ```
/// #![feature(allocator_ext, btreemap_alloc)]
/// use std::collections::BTreeMap;
///
/// use bumplist_alloc::{BumpListAlloc, BumpListAllocRef, PageSize};
///
/// let bump = BumpListAlloc::new(PageSize::P2K)?;
/// let handle = BumpListAllocRef::new(&bump);
///
/// let mut map: BTreeMap<u32, u32, _> = BTreeMap::new_in(handle.clone());
/// map.insert(1, 10);
/// let copy = map.clone();
/// assert_eq!(copy.get(&1), Some(&10));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// `Arc` / `Rc` 句柄同样满足契约：
///
/// ```
/// use std::{rc::Rc, sync::Arc, vec::Vec};
///
/// use bumplist_alloc::{BumpListAlloc, BumpListAllocRef, PageSize};
///
/// let arc = Arc::new(BumpListAlloc::new(PageSize::P2K)?);
/// let mut values: Vec<u32, BumpListAllocRef<Arc<BumpListAlloc>>> =
///     Vec::new_in(BumpListAllocRef::new(arc));
/// values.extend_from_slice(&[1, 2, 3]);
/// assert_eq!(&values[..], &[1, 2, 3]);
///
/// let rc = Rc::new(BumpListAlloc::new(PageSize::P2K)?);
/// let mut more: Vec<u32, BumpListAllocRef<Rc<BumpListAlloc>>> =
///     Vec::new_in(BumpListAllocRef::new(rc));
/// more.extend_from_slice(&[4, 5, 6]);
/// assert_eq!(&more[..], &[4, 5, 6]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// 反之，一个 `Deref` 稳定、但 `Clone` 会新建独立 arena 的安全句柄**不能**让包装
/// 获得 `AllocatorClone`。下面的代码应当**编译失败**：`Fresh` 没有实现本 trait。
///
/// ```compile_fail
/// #![feature(allocator_ext, btreemap_alloc)]
/// use std::collections::BTreeMap;
///
/// use bumplist_alloc::{BumpListAlloc, BumpListAllocRef, PageSize};
///
/// struct Fresh(BumpListAlloc);
///
/// impl core::ops::Deref for Fresh {
///     type Target = BumpListAlloc;
///
///     fn deref(&self) -> &BumpListAlloc {
///         &self.0
///     }
/// }
///
/// impl Clone for Fresh {
///     fn clone(&self) -> Self {
///         // 全部是安全 API，但 clone 出一份独立的新 arena。
///         Fresh(BumpListAlloc::new(self.0.page_size()).expect("P2K 应当受支持"))
///     }
/// }
///
/// let bump = BumpListAlloc::new(PageSize::P2K).expect("P2K 应当受支持");
/// let handle = BumpListAllocRef::new(Fresh(bump));
/// // 编译失败：`Fresh: TrStableCloneHandle` 不成立，因此
/// // `BumpListAllocRef<Fresh>: AllocatorClone` 也不成立。
/// let map: BTreeMap<u32, u32, BumpListAllocRef<Fresh>> = BTreeMap::new_in(handle);
/// ```
pub unsafe trait TrStableCloneHandle<S, A>:
    Clone + Deref<Target = BumpListAlloc<S, A>>
where
    S: FreeListStrategy,
    A: Allocator + Send,
{
}

// SAFETY: `&'a BumpListAlloc` 的 `Deref` 返回它借用的那个 `BumpListAlloc`（同一
// arena，借期 `'a` 内有效）；`Copy` / `Clone` 只是复制引用，仍指向同一个 arena，
// 不新建 arena、不 unwind。
unsafe impl<S, A> TrStableCloneHandle<S, A> for &BumpListAlloc<S, A>
where
    S: FreeListStrategy,
    A: Allocator + Send,
{
}

// SAFETY: `Arc<BumpListAlloc>` 的 `Deref` 返回 `Arc` 内部的同一 `BumpListAlloc`；
// `Arc::clone` 只增加 `Arc` 的强引用计数，仍指向同一个 arena，不复制 arena，且在
// 计数溢出时 abort 而非 unwind。
unsafe impl<S, A> TrStableCloneHandle<S, A> for Arc<BumpListAlloc<S, A>>
where
    S: FreeListStrategy,
    A: Allocator + Send,
{
}

// SAFETY: `Rc<BumpListAlloc>` 的 `Deref` 返回 `Rc` 内部的同一 `BumpListAlloc`；
// `Rc::clone` 只增加 `Rc` 的强引用计数，仍指向同一个 arena，不复制 arena。`Rc` 的
// 计数溢出会 abort 而不是 unwind。
unsafe impl<S, A> TrStableCloneHandle<S, A> for Rc<BumpListAlloc<S, A>>
where
    S: FreeListStrategy,
    A: Allocator + Send,
{
}
