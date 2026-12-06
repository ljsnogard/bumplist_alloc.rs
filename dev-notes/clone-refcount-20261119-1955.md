# 引用计数、Clone 与共享 Core 锁位

- 状态：**已实施（2026-11-19 19:55）**；`AllocatorClone` 契约补全与 wrapper 收窄
  **定稿于 #1（2026-12-06，A2 + D）**
- 分支：`feat/move-safety`（2026-11-19）；收窄改动在 `feat/stable-clone-handle`
- 相关代码：[`src/state_.rs`](../src/state_.rs)、[`src/alloc_.rs`](../src/alloc_.rs)、
  [`src/alloc_ref_.rs`](../src/alloc_ref_.rs)、[`src/stable_handle_.rs`](../src/stable_handle_.rs)
- 相关 issue：[#1 `BumpListAllocRef<D>` 不应泛型转发 `AllocatorClone`](https://github.com/ljsnogard/bumplist_alloc.rs/issues/1)
- 目标：让 `BumpListAlloc<A>` 支持 `Clone` 与 `AllocatorClone`，并把句柄引用计数与
  Core 的两把锁放进同一个 `AtomicUsize`。

## 背景

上一提交已经让 `BumpListAlloc<A>` 成为指向第一页 `InitPage<A>` 的单指针句柄。要支持
`Clone`，必须知道“还有多少句柄共享这块 arena”：最后一个句柄析构时才归还 Page 与第一页
内存。计数天然适合放在第一页的 `BumpListCore` 里，因为 Core 的生命周期恰好与 arena
一致。

Core 还已经有两把独立自旋锁：

- list lock：保护 Page 链表与 `Page.links_`；
- backing lock：串行化对底层分配器 `A` 的调用。

把它们做成两个独立的 `SpinLock` 字段，与“新增一个原子引用计数”是三次原子状态更新。
既然引用计数必须在同一个 Core 里，且现有的 `Page` 锁已经采用“原子字段中的一位作为锁”
的位标记技巧，本次把三者合并到一个 `AtomicUsize`：

```text
64 位示例：
  bit 63          list lock
  bit 62          backing lock
  bit 61..0       BumpListAlloc 句柄引用计数（初始为 1）
```

32 位平台同理，只是计数位变成 30 位，两把锁仍占最高两位。

## `CoreState`

新增 [`src/state_.rs`](../src/state_.rs)，提供 `CoreState`：

```rust
#[repr(transparent)]
pub(crate) struct CoreState {
    state_: AtomicUsize,
}
```

- `CoreState::new()`：计数 1，锁位 0；
- `clone_ref_()`：`try_update` 增加低位计数。低位数到达掩码上限时返回 `None`，随后
  panic（`Clone` 没有 fallible 版本）；
- `release_ref_()`：`fetch_sub(1, AcqRel)` 减少计数，返回是否减到 0；锁位在高位，
  减法不会借位到这里；
- `lock_list_()` / `lock_backing_()`：在同一个原子上用 CAS 置对应锁位；guard 析构时
  `fetch_and(!bit, Release)` 清位。

关键不变量：

1. 计数增加只在低位，且先检查是否达到 `REF_COUNT_MASK`，因此不会进位覆盖锁位；
2. 计数减少只减 1，且计数在操作期间至少为 1，不会借位；
3. 锁位的 CAS / fetch_and 保留所有其它位，因此计数与另一把锁不受影响；
4. 最后一个句柄 Drop 时，计数为 1 且不可能有其它线程正在操作 Core，所以锁位必须为 0
   （debug 断言）；
5. 释放锁的 `Release` 与获取锁的 `Acquire` 配对，维持原自旋锁的同步语义。

原来的 `src/lock_.rs`（`SpinLock` / `SpinGuard`）不再需要，已删除。

## `BumpListAlloc` 的 Clone / Drop

```rust
impl<A: Allocator + Send> Clone for BumpListAlloc<A> {
    fn clone(&self) -> Self {
        self.core_().clone_ref_();
        Self { page_: self.page_, _owns_a_: PhantomData }
    }
}

impl<A: Allocator + Send> Drop for BumpListAlloc<A> {
    fn drop(&mut self) {
        if self.core_().release_ref_() {
            unsafe { InitPage::drop_in_place_(self.page_) };
        }
    }
}
```

- `Clone` 不申请 Page、不复制 `A`，只让新句柄指向同一第一页；
- 非最后 Drop 只减计数；
- 最后 Drop 才执行原有 `InitPage::drop_in_place_`（归还普通页、移出 A、归还第一页）。

`Clone` 的 panic 只在计数达到 `2^62 - 1`（64 位）时发生，实际不可达；该 panic 与
`AllocatorClone` 的 no-unwind 契约之间的偏差及接受理由见「遗留偏差」一节。

## `Allocator` 与 `AllocatorClone`

本次给 `BumpListAlloc<A>` 本身实现：

```rust
unsafe impl<A: Allocator + Send> Allocator for BumpListAlloc<A> { ... }
unsafe impl<A: Allocator + Send> AllocatorClone for BumpListAlloc<A> {}
```

`AllocatorClone`（`core::alloc`，unstable，tracking
[#163177](https://github.com/rust-lang/rust/issues/163177)）的完整契约（**定稿于 #1**）：

| # | 要求 | 本实现的满足方式 |
| --- | --- | --- |
| C1 | clone 后两个 allocator **等价**：任一方能释放另一方分配的块，块在等价关系下保持有效 | `Clone` 只增加同一 Core 的引用计数，clone 与原句柄共享同一 arena |
| C2 | move / drop 等可变访问不得让 clone 的已分配块失效 | `Drop` 只在最后一个句柄时释放 Page；移动只移动指针 |
| C3 | clone 过程中不得 unwind（与 allocate / deallocate 的 no-unwind 同规格） | 正常路径不 panic；引用计数溢出的理论偏差见下节 |
| C4 | 类型要么显式不可 `Copy`，要么 Copy 行为与 clone 一样满足等价性 | 实现了 `Drop`，因此 `!Copy` |
| C5 | `AllocatorClone: Allocator`，`Allocator` 的全部要求继续成立 | 分配 / 释放路径不主动 unwind |

> 原文只写了「clone 出来的 allocator 能释放原 allocator 分配的块」，漏掉 C2–C4 与
> 传递性；`clone` 共享同一 arena 时那条只是 C1 的一半，不能单独作为论证。此处已补全。

`Vec::clone` **不依赖** `AllocatorClone`，只要求 `A: Allocator + Clone`
（nightly `alloc/src/vec/mod.rs`）；`BTreeMap` / `BTreeSet` /
`LinkedList::split_off` 等才要求 `AllocatorClone`。

`&BumpListAlloc<A>` 的 `Allocator` 与 `AllocatorClone` 不再需要手写：`core` 已经提供

```rust
impl<A: Allocator + ?Sized> Allocator for &A
unsafe impl<A: Allocator + ?Sized> AllocatorClone for &A {}
```

一旦 `BumpListAlloc` 自身实现 `Allocator`，显式给 `&BumpListAlloc` 写 impl 会与其
冲突，因此删除了旧的两个引用 impl。对使用者而言 `&BumpListAlloc` 仍然是 allocator，
只是来源变成 core 的通用 impl。

这样一来：

- `Vec<T, BumpListAlloc<A>>` 可以使用拥有型句柄；
- `Vec<T, BumpListAlloc<A>>::clone` 通过 `Allocator + Clone` 克隆句柄，在同一 arena
  中分配新缓冲区；
- `Vec<T, &BumpListAlloc<A>>` 的借用期语义保持不变；
- `Arc<BumpListAlloc<A>>` / `Rc<BumpListAlloc<A>>` 的 `Allocator` /
  `AllocatorClone` 由 std 直接提供（`alloc/src/rcs/arc.rs`、`rcs/rc.rs`）；
- `BumpListAllocRef` 的用途是转发 `denco_arena` 的 arena trait，以及把 `Box` 等
  稳定 `Deref` 句柄适配成显式 allocator 类型——不是「让 `Arc` / `Rc` 能当
  allocator」。

## wrapper 的 `AllocatorClone` 收窄（定稿于 #1，A2）

原实现是：

```rust
unsafe impl<D, S, A> AllocatorClone for BumpListAllocRef<D, S, A>
where D: Clone + Deref<Target = BumpListAlloc<S, A>>, ... {}
```

`new` 是安全函数，`D: Clone` 是下游可以任意实现的安全 trait，crate 无法强制
「clone 指向同一个 arena」。下游安全代码可以让 `D::clone` 新建独立 arena，再借
`BTreeMap` / `LinkedList::split_off` 在**不含用户 `unsafe`** 的情况下触发
use-after-free（#1 §1.3 附 Miri 复现）。因此该 `unsafe impl` 本身不健全，问题不在
`BumpListAlloc` 自身（它合规且保留 `AllocatorClone`）。

A2 定稿：新增本地 marker trait `TrStableCloneHandle`（见
[`src/stable_handle_.rs`](../src/stable_handle_.rs)）：

```rust
/// # Safety
/// 1. `D::deref` 始终返回同一个 `BumpListAlloc`；
/// 2. `D::clone` 返回指向同一 arena 的句柄，且不使原 arena 的块失效；
/// 3. `Clone` 不得 unwind。
pub unsafe trait TrStableCloneHandle<S, A>: Clone + Deref<Target = BumpListAlloc<S, A>>
where S: FreeListStrategy, A: Allocator + Send {}

unsafe impl<S, A> TrStableCloneHandle<S, A> for &BumpListAlloc<S, A> { ... }
unsafe impl<S, A> TrStableCloneHandle<S, A> for Arc<BumpListAlloc<S, A>> { ... }
unsafe impl<S, A> TrStableCloneHandle<S, A> for Rc<BumpListAlloc<S, A>> { ... }
```

包装的 `AllocatorClone` 收窄为 `D: TrStableCloneHandle<S, A>`，并去掉多余的
`A: AllocatorClone` bound（`Allocator` impl 与 backing allocator 都不需要它）。
`BumpListAllocRef<Fresh>`（`Fresh::clone` 新建 arena）现在在**编译期**被拒绝；
`compile_fail` doctest 固定了该行为，手工验证旧代码（`main`）下同一代码可以编译。

## 遗留偏差：引用计数溢出与 no-unwind（定稿于 #1，D1）

`AllocatorClone` 的 C3 要求 clone 不得 unwind，而 `CoreState::clone_ref_` 在引用计数
达到低位掩码上限时 `panic!`（`src/state_.rs`）。两个候选：

a) 用 `core::intrinsics::abort()` 改成 abort，并把 `Clone` 文档的 `# Panics` 改成
   `# Aborts`。代价是新增 `#![feature(core_intrinsics)]`，扩大本 crate 使用的未稳定
   API 面。
b) 保留 `panic!`，在 `Clone` 文档与 `AllocatorClone` 的 SAFETY 注释中明确记录这是
   唯一理论偏差。

**定稿选 b**：64 位平台需要约 `2^62` 个同时存活的句柄才能触达（32 位约 `2^30` 次
`mem::forget(clone)` 的病态程序），std 的 `Arc::clone` 在同类溢出下直接 abort
（`alloc/src/rcs/arc.rs`，注释明确说这种程序极度病态）。为一条实际不可达的路径新增
内部 feature 不划算，记录偏差即可；若将来 `core::intrinsics` 之外的稳定 abort API
可用，可再零成本切换。

## 并发与锁

- `Clone` / Drop 只碰低位计数；分配 / 归还路径只碰锁位；两者可以在同一个原子字上并发；
- 锁顺序保持不变：list lock → backing lock；Page 锁是独立字段（owner 指针最低位）；
- 最后一个 Drop 不获取任何 Core 锁，因为此时不可能还有合法操作在进行；
- backing lock 仍保证 `A: Send` 足够（不需要 `A: Sync`）。

## 验证

新增 / 更新的测试：

- `state_::tests_::ref_count_and_lock_bits_share_word_`：持锁 clone 不破坏锁位；
- `state_::tests_::list_and_backing_locks_are_independent_`：两把锁标记互不干扰；
- `allocator_is_clone_and_allocator_clone`：编译期断言 `Clone + AllocatorClone`；
- `cloned_handles_share_arena`：Clone 不申请 Page，clone 与原句柄可互相释放块；
- `owned_allocator_supports_vec_clone`：`Vec<T, BumpListAlloc>` 与 `Vec::clone`；
- `concurrent_clones_keep_arena_alive`：多线程并发 clone + 拥有型 `Vec`；
- `tests/stable_handle_.rs::trusted_handles_satisfy_allocator_clone_`：三种受信任
  句柄与包装的 `AllocatorClone` / `TrStableCloneHandle` 编译期断言；
- `tests/stable_handle_.rs::{borrowed,arc,rc}_handle_supports_vec_and_btreemap_`：
  三种句柄作为 `Vec` / `BTreeMap` allocator 的 `new_in` / insert / clone / drop；
- `TrStableCloneHandle` 的 `compile_fail` doctest：`Fresh`（`Clone` 新建 arena）不能
  让 `BumpListAllocRef<Fresh>` 满足 `AllocatorClone`（旧代码可编译，新代码编译失败）。

全部测试、`cargo test --features std`、`cargo test --doc`、`cargo clippy --all-targets`、
Miri（`-Zmiri-strict-provenance`）与 `format_use_imports.py --check` 通过。详见
[`init-page-20261119-1920.md`](init-page-20261119-1920.md) 了解第一页布局与析构顺序。
