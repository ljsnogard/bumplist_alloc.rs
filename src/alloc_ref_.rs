//! 把「稳定 `Deref<Target = BumpListAlloc>` 的句柄」适配成 [`Allocator`]。
//!
//! [`BumpListAlloc`] 自身已经为按值句柄实现 [`Allocator`] 与 [`AllocatorClone`]；
//! `&BumpListAlloc` 的 `Allocator` 由 core 的 `&A` 通用 impl 覆盖；
//! `Arc<BumpListAlloc>` / `Rc<BumpListAlloc>` 的 `Allocator` 与 `AllocatorClone` 由
//! std 的 `alloc` 侧直接提供。这些场景都不需要本模块转发。
//!
//! [`BumpListAllocRef`] 的真正用途是转发**本 crate 自己需要的 trait**：`denco_arena`
//! 特性下的 `TrArena` / `TrArenaBytes` / `TrAllocSource`，以及把 `Box` 等没有
//! `AllocatorClone` 的稳定 `Deref` 句柄投影成显式 allocator 类型。它不是新的 arena，
//! 也没有新的页管理；真正的分配仍然由内部的 [`BumpListAlloc`] 完成。
//!
//! # `AllocatorClone` 的约束
//!
//! [`AllocatorClone`] 是 core 的 unsafe trait：要求 clone 出来的两个 allocator 仍
//! **等价**，任一方 move / drop 不得让对方的块失效，clone 不得 unwind，且类型不可
//! `Copy`。包装的 `Clone` 只是转发 `D::clone`，而 `D: Clone` 是下游可以任意实现的
//! 安全 trait，crate 无法检查它是否仍指向同一个 arena。因此
//! `BumpListAllocRef<D, S, A>` **只在** `D: TrStableCloneHandle<S, A>` 时实现
//! [`AllocatorClone`]：crate 内建 `&BumpListAlloc` / `Arc<BumpListAlloc>` /
//! `Rc<BumpListAlloc>` 三种受信任句柄，自定义句柄必须自行 `unsafe impl`。
//!
//! # `alloc_ref_`: a local adapter for stable `Deref` handles
//!
//! `BumpListAlloc` itself implements `Allocator` / `AllocatorClone`; `&BumpListAlloc`
//! gets `Allocator` from core's blanket `&A` impl, and `Arc` / `Rc` get both traits
//! from std. `BumpListAllocRef` exists to forward this crate's own traits (the denco
//! arena traits under `denco_arena`, and explicit allocator typing for `Box`-like
//! handles). Its `AllocatorClone` impl is gated on `D: TrStableCloneHandle`, because
//! `D: Clone` alone is a safe trait that cannot promise clone equivalence.

use alloc::alloc::Global;
use core::{
    alloc::{AllocError, Allocator, AllocatorClone, Layout},
    fmt,
    marker::PhantomData,
    ops::Deref,
    ptr::NonNull,
};

use crate::{BumpListAlloc, FreeListStrategy, NoFreeList, TrStableCloneHandle};

/// 把稳定 `Deref` 句柄适配成 [`Allocator`]（受信任句柄下还有 [`AllocatorClone`]）的
/// 薄包装。
///
/// 典型用法是拥有 per-request / per-session arena：
///
/// ```ignore
/// let arena = Arc::new(BumpListAlloc::new(PageSize::P2K)?);
/// let handle = BumpListAllocRef::new(Arc::clone(&arena));
/// let mut headers: Headers<BumpListAllocRef<Arc<BumpListAlloc>>> =
///     Headers::new_in(handle.clone());
/// ```
///
/// 包装本身不分配、不持有 Page；它只是把句柄 `Deref` 目标上的 [`Allocator`] 实现
/// 投影到包装类型上，因此 [`Allocator`] 的实现只要求
/// `D: Deref<Target = BumpListAlloc>`，**不依赖** `Deref` 的稳定性：每次调用都借用
/// `self.inner_`，目标在调用期间由 `&self` 的借期保证有效，释放则由块头反查 Page
/// owner，不依赖具体是哪一个句柄。`Clone` 克隆的是句柄，不是 arena。
///
/// 当且仅当 `D: TrStableCloneHandle`（crate 内建 `&BumpListAlloc` /
/// `Arc<BumpListAlloc>` / `Rc<BumpListAlloc>`）时，包装还实现 [`AllocatorClone`]：
/// 这是 `AllocatorClone` 对「clone 后仍等价、move / drop 不失效、clone 不 unwind」
/// 的 unsafe 要求。`BumpListAlloc` 自身可以安全移动，因此普通的 `&arena` /
/// `Arc<arena>` / `Rc<arena>` 通常不需要再包一层；本类型主要服务于 `denco_arena`
/// 的 trait 转发与 `Box` 这类需要显式 allocator 类型的场景。
///
/// # Examples
///
/// ```
/// use bumplist_alloc::{BumpListAlloc, BumpListAllocRef, PageSize};
///
/// let bump = BumpListAlloc::new(PageSize::P2K)?;
/// let handle = BumpListAllocRef::new(&bump);
/// let mut values: Vec<u32, _> = Vec::new_in(handle);
/// values.extend_from_slice(&[1, 2, 3]);
/// assert_eq!(&values[..], &[1, 2, 3]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct BumpListAllocRef<D, S = NoFreeList, A = Global>
where
    D: Deref<Target = BumpListAlloc<S, A>>,
    S: FreeListStrategy,
    A: Allocator + Send,
{
    inner_: D,
    _use_a_: PhantomData<fn() -> A>,
    _use_s_: PhantomData<fn() -> S>,
}

impl<D, S, A> BumpListAllocRef<D, S, A>
where
    D: Deref<Target = BumpListAlloc<S, A>>,
    S: FreeListStrategy,
    A: Allocator + Send,
{
    /// 由 `Deref<Target = BumpListAlloc>` 句柄构造。
    ///
    /// 本函数是安全的：[`Allocator`] 实现只在每次调用时借用 `self.inner_` 的
    /// `Deref` 目标，不要求目标地址固定，也不依赖 `Deref` 的稳定性（目标在调用期间
    /// 由 `&self` 借用保证有效）。只有需要 [`AllocatorClone`] 时才有额外的 unsafe
    /// 契约：`D` 必须实现 [`TrStableCloneHandle`]，即 `Deref` 稳定、`Clone` 返回指向
    /// 同一 arena 的句柄且不 unwind。`Box` 等只需 [`Allocator`] 的句柄无需关心该
    /// 契约。
    pub const fn new(inner: D) -> Self {
        BumpListAllocRef {
            inner_: inner,
            _use_a_: PhantomData,
            _use_s_: PhantomData,
        }
    }

    /// 借用内部的稳定句柄。
    pub const fn inner(&self) -> &D {
        &self.inner_
    }

    /// 取回内部的稳定句柄。
    // qual:api — public API, callers live outside this crate
    pub fn into_inner(self) -> D {
        self.inner_
    }
}

impl<D, S, A> Clone for BumpListAllocRef<D, S, A>
where
    D: Clone + Deref<Target = BumpListAlloc<S, A>>,
    S: FreeListStrategy,
    A: Allocator + Send,
{
    fn clone(&self) -> Self {
        BumpListAllocRef {
            inner_: self.inner_.clone(),
            _use_a_: PhantomData,
            _use_s_: PhantomData,
        }
    }
}

impl<D, S, A> Deref for BumpListAllocRef<D, S, A>
where
    D: Deref<Target = BumpListAlloc<S, A>>,
    S: FreeListStrategy,
    A: Allocator + Send,
{
    type Target = D::Target;

    fn deref(&self) -> &Self::Target {
        self.inner_.deref()
    }
}

impl<D, S, A> fmt::Debug for BumpListAllocRef<D, S, A>
where
    D: Deref<Target = BumpListAlloc<S, A>> + fmt::Debug,
    S: FreeListStrategy,
    A: Allocator + Send,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("BumpListAllocRef")
            .field(&self.inner_)
            .finish()
    }
}

// SAFETY: 所有方法都转发给 `&*self.inner_` 的 `Allocator` 实现；`D` 的 `Deref`
// 必须交出同一个 `BumpListAlloc`，而 `BumpListAlloc` 的页与 Core 都在堆上，句柄移动
// 不会影响它们。
unsafe impl<D, S, A> Allocator for BumpListAllocRef<D, S, A>
where
    D: Deref<Target = BumpListAlloc<S, A>>,
    S: FreeListStrategy,
    A: Allocator + Send,
{
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let bump: &BumpListAlloc<S, A> = self.inner_.deref();
        <&BumpListAlloc<S, A> as Allocator>::allocate(&bump, layout)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        let bump: &BumpListAlloc<S, A> = self.inner_.deref();
        // SAFETY: 调用方保证 ptr/layout 来自本分配器；本实现转发给同一个底层分配器。
        unsafe { <&BumpListAlloc<S, A> as Allocator>::deallocate(&bump, ptr, layout) }
    }
}

// SAFETY: `D: TrStableCloneHandle<S, A>` 的 unsafe 契约保证：① `D::deref` 始终交出
// 同一个 `BumpListAlloc`；② `D::clone` 返回指向同一 arena 的句柄、不复制 / 新建
// arena，也不因此让原 arena 的块失效；③ `Clone` 不 unwind。于是 clone 出来的包装与
// 原包装共享同一 arena、互相等价（C1：任一方可释放另一方分配的块）；包装 Drop 只
// 减少共享 Core 的引用计数，只在最后一个句柄时才释放 Page（C2）；包装的 `Clone` 只
// 转发 `D::clone`，不额外 panic（C3）；包装未实现 `Copy`（C4）。
unsafe impl<D, S, A> AllocatorClone for BumpListAllocRef<D, S, A>
where
    D: TrStableCloneHandle<S, A>,
    S: FreeListStrategy,
    A: Allocator + Send,
{
}

#[cfg(feature = "denco_arena")]
mod denco_impls_ {
    //! `denco_arena` 特性下的 arena 转发。

    use abs_denco::de::{TrAllocSource, TrArena, TrArenaBytes};
    use core::{alloc::Allocator, ops::Deref};

    use super::BumpListAllocRef;
    use crate::{BumpListAlloc, FreeListStrategy};

    impl<'alloc, D, S, A> TrArena<'alloc> for BumpListAllocRef<D, S, A>
    where
        D: 'alloc + Deref<Target = BumpListAlloc<S, A>>,
        S: 'alloc + FreeListStrategy,
        A: 'alloc + Allocator + Send,
    {
        type Error = <BumpListAlloc<S, A> as TrArena<'alloc>>::Error;

        type Ref<T: 'alloc>
            = <BumpListAlloc<S, A> as TrArena<'alloc>>::Ref<T>
        where
            Self: 'alloc;

        type AllocValueAsync<'a, T>
            = <BumpListAlloc<S, A> as TrArena<'alloc>>::AllocValueAsync<'a, T>
        where
            'alloc: 'a,
            T: 'alloc + 'a,
            Self: 'alloc + 'a;

        fn alloc_value_async<'a, T>(&'alloc self, value: T) -> Self::AllocValueAsync<'a, T>
        where
            'alloc: 'a,
            T: 'alloc + 'a,
            Self: 'alloc + 'a,
        {
            let bump: &'alloc BumpListAlloc<S, A> = self.inner_.deref();
            TrArena::alloc_value_async(bump, value)
        }
    }

    impl<'alloc, D, S, A> TrArenaBytes<'alloc> for BumpListAllocRef<D, S, A>
    where
        D: 'alloc + Deref<Target = BumpListAlloc<S, A>>,
        S: 'alloc + FreeListStrategy,
        A: 'alloc + Allocator + Send,
    {
        type AllocBytesAsync<'a>
            = <BumpListAlloc<S, A> as TrArenaBytes<'alloc>>::AllocBytesAsync<'a>
        where
            'alloc: 'a,
            Self: 'alloc + 'a;

        fn alloc_bytes_async<'a>(&'alloc self, src: &'a [u8]) -> Self::AllocBytesAsync<'a>
        where
            'alloc: 'a,
            Self: 'alloc + 'a,
        {
            let bump: &'alloc BumpListAlloc<S, A> = self.inner_.deref();
            TrArenaBytes::alloc_bytes_async(bump, src)
        }
    }

    impl<'alloc, D, S, A> TrAllocSource<'alloc, BumpListAllocRef<D, S, A>> for BumpListAllocRef<D, S, A>
    where
        D: 'alloc + Clone + Deref<Target = BumpListAlloc<S, A>>,
        S: 'alloc + FreeListStrategy,
        A: 'alloc + Allocator + Send,
    {
        fn alloc_from(arena: &'alloc BumpListAllocRef<D, S, A>) -> Self {
            arena.clone()
        }
    }
}

#[cfg(test)]
mod tests_ {
    use alloc::{rc::Rc, sync::Arc, vec::Vec};

    use super::*;
    use crate::PageSize;

    /// 测试 `BumpListAllocRef<&BumpListAlloc>` 可以作为容器 allocator。
    /// Test that `BumpListAllocRef<&BumpListAlloc>` works as a container allocator.
    ///
    /// - 手段 / Means: 用 `BumpListAllocRef::new(&bump)` 构造句柄，创建带该 allocator 的
    ///   `Vec` 并写入三个值。
    /// - 判定 / Verdict: `Vec` 的内容与写入值完全一致。
    #[test]
    fn alloc_ref_borrowed_supports_containers_() {
        let bump = BumpListAlloc::new(PageSize::P2K).expect("P2K 应当受支持");
        let handle = BumpListAllocRef::new(&bump);
        let mut values: Vec<u32, BumpListAllocRef<&BumpListAlloc>> = Vec::new_in(handle);
        values.extend_from_slice(&[1u32, 2u32, 3u32]);
        assert_eq!(&values[..], &[1u32, 2u32, 3u32]);
    }

    /// 测试 `Arc` / `Rc` 句柄的 `Clone` 仍共享同一个 arena。
    /// Test that cloned `Arc` / `Rc` handles still share the same arena.
    ///
    /// - 手段 / Means: 分别用 `Arc<BumpListAlloc>` 与 `Rc<BumpListAlloc>` 构造句柄，
    ///   克隆句柄后创建 `Vec` 并写入数据。
    /// - 判定 / Verdict: 两种容器都保留写入的数据，说明 clone 后仍能正确使用同一 arena。
    #[test]
    fn alloc_ref_arc_and_rc_clone_share_arena_() {
        let arc_handle = BumpListAllocRef::new(Arc::new(
            BumpListAlloc::new(PageSize::P2K).expect("P2K 应当受支持"),
        ));
        let arc_clone = arc_handle.clone();
        let mut arc_values: Vec<u32, _> = Vec::new_in(arc_handle);
        arc_values.extend_from_slice(&[4u32, 5u32]);
        drop(arc_clone);
        assert_eq!(&arc_values[..], &[4u32, 5u32]);

        let rc_handle = BumpListAllocRef::new(Rc::new(
            BumpListAlloc::new(PageSize::P2K).expect("P2K 应当受支持"),
        ));
        let rc_clone = rc_handle.clone();
        let mut rc_values: Vec<u32, _> = Vec::new_in(rc_handle);
        rc_values.extend_from_slice(&[6u32, 7u32]);
        drop(rc_clone);
        assert_eq!(&rc_values[..], &[6u32, 7u32]);
    }
    /// 测试 denco 的 `TrAllocSource` / `TrArena` 转发到内部 `BumpListAlloc`。
    /// Test that denco's `TrAllocSource` / `TrArena` forward to the inner `BumpListAlloc`.
    ///
    /// - 手段 / Means: 用 `BumpListAllocRef` 克隆出 `TrAllocSource`，再通过 `TrArena`
    ///   分配一个 `u32` 并立即驱动 future 完成。
    /// - 判定 / Verdict: 克隆句柄可用；分配回来的 `Box` deref 后等于原值。
    #[cfg(feature = "denco_arena")]
    #[test]
    fn alloc_ref_denco_traits_forward_() {
        use core::{
            future::Future,
            pin::pin,
            task::{Context, Poll, Waker},
        };

        use abs_denco::de::{TrAllocSource, TrArena};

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

        let bump = BumpListAlloc::new(PageSize::P2K).expect("P2K 应当受支持");
        let handle = BumpListAllocRef::new(&bump);
        let copy = <BumpListAllocRef<&BumpListAlloc> as TrAllocSource<
            '_,
            BumpListAllocRef<&BumpListAlloc>,
        >>::alloc_from(&handle);
        let value =
            block_on_(TrArena::alloc_value_async(&copy, 42u32)).expect("arena 分配应当成功");
        assert_eq!(*value, 42u32);
    }
}
