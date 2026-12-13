//! `stats` 特性的集成测试。
//!
//! Integration tests for the `stats` feature.
//!
//! 整个文件只在启用 `stats` 特性时编译；默认构建看不到任何新增 API 或测试。
//! The whole file only compiles with the `stats` feature; default builds see no new API.

#![cfg(feature = "stats")]

mod common;

use core::alloc::{Allocator, Layout};
use std::{alloc::Global, vec::Vec};

use bumplist_alloc::{
    Box as BumpBox, BumpListAlloc, BumpListAllocRef, MostFullFirst, PageSize, TrBumpListAlloc,
};
use common::CountingAlloc;

/// 测试目标：统计字段随分配 / 释放精确变化，drop 后底层页全部归还。
/// Test goal: stat fields track alloc / dealloc and all backing pages are returned on drop.
/// - 手段 / Method: 用 `CountingAlloc` 构造 arena，分配两块各 3000 字节的数据（足以
///   追加第二页），再依次释放，最后 drop arena。
/// - 判定 / Assertion: 初始 `pages == 1`、其余为 0；分配后 `pages >= 2` 且
///   `live_bytes == 6000`；释放后 `live_bytes == 0`、空页回收后 `pages == 1`；
///   drop 后计数分配器的申请次数与归还次数相等。
#[test]
fn stats_track_alloc_release_and_drop() {
    let (alloc, counters) = CountingAlloc::new();
    let bump = BumpListAlloc::new_in(alloc, PageSize::P4K).expect("4 KiB 页应当受支持");

    let initial = bump.stats();
    assert_eq!(initial.pages, 1, "第一页（root）始终存在");
    assert_eq!(initial.big_pages, 0);
    assert_eq!(initial.live_bytes, 0);
    assert_eq!(initial.peak_bytes, 0);
    assert_eq!(initial.allocations, 0);
    assert_eq!(initial.deallocations, 0);

    let layout = Layout::from_size_align(3000, 8).expect("布局合法");
    let a = Allocator::allocate(&bump, layout).expect("a 分配成功");
    let b = Allocator::allocate(&bump, layout).expect("b 分配成功");

    let grown = bump.stats();
    assert!(grown.pages >= 2, "第二块应当追加普通页");
    assert_eq!(grown.live_bytes, 6000);
    assert_eq!(grown.peak_bytes, 6000);
    assert_eq!(grown.allocations, 2);

    // SAFETY: 指针来自同一个 allocator 与 layout，且各只释放一次。
    unsafe {
        Allocator::deallocate(&bump, a.cast(), layout);
        Allocator::deallocate(&bump, b.cast(), layout);
    }

    let released = bump.stats();
    assert_eq!(released.live_bytes, 0);
    assert_eq!(released.peak_bytes, 6000, "峰值不因释放而回退");
    assert_eq!(released.deallocations, 2);
    assert_eq!(released.pages, 1, "空页回收后只剩 root");

    drop(bump);
    assert_eq!(
        counters.allocs(),
        counters.deallocs(),
        "最后一个句柄析构后所有 backing 页都应归还"
    );
}

/// 测试目标：`Clone` 出来的句柄共享同一份统计。
/// Test goal: cloned handles share one set of counters.
/// - 手段 / Method: clone 出一个句柄，在其中一个上分配，再从另一个读取统计，然后
///   drop clone 句柄并再次读取。
/// - 判定 / Assertion: 两个句柄看到相同的 `live_bytes` 与 `allocations`；drop 一个
///   句柄不会改变统计，也不会归还页。
#[test]
fn clone_shares_stats() {
    let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持");
    let clone = bump.clone();
    let layout = Layout::from_size_align(256, 8).expect("布局合法");
    let block = Allocator::allocate(&bump, layout).expect("分配成功");

    assert_eq!(bump.stats().live_bytes, 256);
    assert_eq!(clone.stats().live_bytes, 256);
    assert_eq!(clone.stats().allocations, 1);

    drop(clone);
    assert_eq!(bump.stats().live_bytes, 256);
    assert_eq!(bump.stats().pages, 1);

    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, block.cast(), layout) };
    assert_eq!(bump.stats().live_bytes, 0);
}

/// 测试目标：free-list 复用释放的块时，统计仍然精确配对。
/// Test goal: free-list reuse keeps allocation / deallocation stats paired.
/// - 手段 / Method: 用 `MostFullFirst` 分配一块、释放后再分配一块。
/// - 判定 / Assertion: 第二次分配的地址等于第一次；`live_bytes` 在释放后归零、再次
///   分配后恢复；`allocations` 与 `deallocations` 各为 1。
#[test]
fn free_list_reuse_accounts_once() {
    let bump = BumpListAlloc::with_strategy::<MostFullFirst, _>(Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let layout = Layout::from_size_align(128, 8).expect("布局合法");

    let first = Allocator::allocate(&bump, layout).expect("首次分配成功");
    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, first.cast(), layout) };

    let stats = bump.stats();
    assert_eq!(stats.live_bytes, 0);
    assert_eq!(stats.allocations, 1);
    assert_eq!(stats.deallocations, 1);

    let second = Allocator::allocate(&bump, layout).expect("复用分配成功");
    assert_eq!(
        second.cast::<u8>().as_ptr(),
        first.cast::<u8>().as_ptr(),
        "free-list 应当复用刚释放的块"
    );
    assert_eq!(bump.stats().live_bytes, 128);

    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, second.cast(), layout) };
}

/// 测试目标：大页分配与释放分别计入 `big_pages`，并正确计入 `live_bytes`。
/// Test goal: big pages are counted in `big_pages` and `live_bytes`.
/// - 手段 / Method: 开启 `BigPage`，分配一个超过 4 KiB 普通页容量的 8 KiB 块，再释放。
/// - 判定 / Assertion: 存活时 `big_pages == 1`、`live_bytes == 8192`；释放后
///   `big_pages == 0`、`live_bytes == 0`。
#[test]
fn big_page_is_counted() {
    let bump = BumpListAlloc::with_big_page(Global, PageSize::P4K).expect("4 KiB 页应当受支持");
    let layout = Layout::from_size_align(8192, 8).expect("布局合法");

    let block = Allocator::allocate(&bump, layout).expect("大页分配成功");
    let stats = bump.stats();
    assert_eq!(stats.big_pages, 1);
    assert_eq!(stats.live_bytes, 8192);
    assert_eq!(stats.allocations, 1);

    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, block.cast(), layout) };

    let released = bump.stats();
    assert_eq!(released.big_pages, 0);
    assert_eq!(released.live_bytes, 0);
    assert_eq!(released.deallocations, 1);
}

/// 测试目标：`peak_bytes` 单调，`reset_peak` 重置为当前存活字节。
/// Test goal: `peak_bytes` is monotonic and `reset_peak` resets it to the current live bytes.
/// - 手段 / Method: 依次分配 100、200 字节，释放 200 字节，调用 `reset_peak`，再释放
///   100 字节并再次重置。
/// - 判定 / Assertion: 峰值先到 300；释放后峰值仍为 300；第一次重置后峰值等于当前
///   `live_bytes == 100`；全部释放后重置，峰值归零。
#[test]
fn peak_tracks_high_water_and_resets() {
    let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持");
    let small = Layout::from_size_align(100, 8).expect("布局合法");
    let large = Layout::from_size_align(200, 8).expect("布局合法");

    let a = Allocator::allocate(&bump, small).expect("a 分配成功");
    let b = Allocator::allocate(&bump, large).expect("b 分配成功");
    assert_eq!(bump.stats().peak_bytes, 300);

    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, b.cast(), large) };
    assert_eq!(bump.stats().live_bytes, 100);
    assert_eq!(bump.stats().peak_bytes, 300, "峰值不因释放而回退");

    bump.reset_peak();
    assert_eq!(bump.stats().peak_bytes, 100);

    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, a.cast(), small) };
    assert_eq!(bump.stats().live_bytes, 0);
    bump.reset_peak();
    assert_eq!(bump.stats().peak_bytes, 0);
}

/// 测试目标：crate 的 `Box` 走独立析构路径时也计入释放统计。
/// Test goal: the crate `Box` drop path also accounts for deallocation.
/// - 手段 / Method: 从 arena 分配一个 `u64` 块并交给 `Box::from_raw`，检查统计后 drop。
/// - 判定 / Assertion: 存活时 `live_bytes == 8`、`allocations == 1`；drop 后
///   `live_bytes == 0`、`deallocations == 1`。
#[test]
fn box_drop_accounts_deallocation() {
    let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持");
    let layout = Layout::new::<u64>();
    let block = <&BumpListAlloc as Allocator>::allocate(&&bump, layout).expect("分配成功");
    let raw = block.as_ptr().cast::<u64>();
    // SAFETY: raw 指向未初始化的 u64 空间，且只写入一次。
    unsafe { raw.write(7) };
    // SAFETY: raw 来自本 arena、已初始化，且当前没有其它所有者。
    let boxed: BumpBox<'_, u64> = unsafe { BumpBox::from_raw(raw) };

    assert_eq!(*boxed, 7);
    assert_eq!(bump.stats().live_bytes, 8);
    assert_eq!(bump.stats().allocations, 1);

    drop(boxed);
    assert_eq!(bump.stats().live_bytes, 0);
    assert_eq!(bump.stats().deallocations, 1);
}

/// 测试目标：多线程并发分配 / 释放时 `Relaxed` 计数不丢失。
/// Test goal: concurrent alloc / dealloc under `Relaxed` atomics does not lose counts.
/// - 手段 / Method: 4 个线程各 clone 一个句柄，每个线程分配 500 个 64 字节块后全部
///   释放。
/// - 判定 / Assertion: 结束后 `allocations == deallocations == 2000`、
///   `live_bytes == 0`，页回收后只剩 root。
#[test]
fn concurrent_counts_do_not_lose_updates() {
    const THREADS: usize = 4;
    const PER_THREAD: usize = 500;

    let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持");
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            let handle = bump.clone();
            scope.spawn(move || {
                let layout = Layout::from_size_align(64, 8).expect("布局合法");
                let mut blocks = Vec::with_capacity(PER_THREAD);
                for _ in 0..PER_THREAD {
                    blocks.push(Allocator::allocate(&handle, layout).expect("分配成功"));
                }
                for block in blocks {
                    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
                    unsafe { Allocator::deallocate(&handle, block.cast(), layout) };
                }
            });
        }
    });

    let stats = bump.stats();
    assert_eq!(stats.allocations, (THREADS * PER_THREAD) as u64);
    assert_eq!(stats.deallocations, (THREADS * PER_THREAD) as u64);
    assert_eq!(stats.live_bytes, 0);
    assert_eq!(stats.pages, 1);
}

/// 测试目标：零尺寸分配（没有块）不改变任何计数。
/// Test goal: zero-sized allocations (no block) change no counters.
/// - 手段 / Method: 分配并释放一个 size 为 0 的块。
/// - 判定 / Assertion: `allocations`、`deallocations`、`live_bytes` 都保持 0。
#[test]
fn zero_sized_is_not_counted() {
    let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持");
    let layout = Layout::from_size_align(0, 1).expect("布局合法");
    let block = Allocator::allocate(&bump, layout).expect("零尺寸分配成功");
    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, block.cast(), layout) };

    let stats = bump.stats();
    assert_eq!(stats.allocations, 0);
    assert_eq!(stats.deallocations, 0);
    assert_eq!(stats.live_bytes, 0);
    assert_eq!(stats.pages, 1);
}

/// 测试目标：`TrBumpListAlloc` 暴露的 `stats` / `reset_peak` 可经泛型调用。
/// Test goal: `TrBumpListAlloc::stats` / `reset_peak` are callable through generics.
/// - 手段 / Method: 写一个只约束 `T: TrBumpListAlloc` 的泛型函数，传入 arena。
/// - 判定 / Assertion: 泛型函数读到的 `live_bytes` 与直接调用一致，重置后峰值为 0。
#[test]
fn stats_are_available_through_trait() {
    fn live_bytes_of<T: TrBumpListAlloc>(arena: &T) -> usize {
        arena.stats().live_bytes
    }

    let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持");
    let layout = Layout::from_size_align(32, 8).expect("布局合法");
    let block = Allocator::allocate(&bump, layout).expect("分配成功");
    assert_eq!(live_bytes_of(&bump), 32);

    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, block.cast(), layout) };
    TrBumpListAlloc::reset_peak(&bump);
    assert_eq!(live_bytes_of(&bump), 0);
    assert_eq!(bump.stats().peak_bytes, 0);
}

/// 测试目标：统计元数据不改变最小页大小的可用性。
/// Test goal: stats metadata does not make the smallest supported page unusable.
/// - 手段 / Method: 在 `stats` 特性下用 `PageSize::P1K` 构造 arena 并分配一个 `u64`。
/// - 判定 / Assertion: 构造与分配成功，`pages == 1`、`live_bytes == 8`。
#[test]
fn smallest_page_still_fits_stats() {
    let bump = BumpListAlloc::new(PageSize::P1K).expect("统计元数据不应挤爆 1 KiB 页");
    let layout = Layout::new::<u64>();
    let block = Allocator::allocate(&bump, layout).expect("1 KiB 页应当能分配 u64");

    assert_eq!(bump.stats().pages, 1);
    assert_eq!(bump.stats().live_bytes, 8);

    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, block.cast(), layout) };
}

/// 测试目标：`BumpListAllocRef` 通过 `Deref` 也能读取同一个 arena 的统计。
/// Test goal: `BumpListAllocRef` exposes the same stats through `Deref`.
/// - 手段 / Method: 用 `&bump` 构造 `BumpListAllocRef`，在 bump 上分配并读取包装。
/// - 判定 / Assertion: 包装读到的 `live_bytes` 与直接读取一致。
#[test]
fn alloc_ref_sees_same_stats() {
    let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持");
    let handle = BumpListAllocRef::new(&bump);
    let layout = Layout::from_size_align(64, 8).expect("布局合法");
    let block = Allocator::allocate(&bump, layout).expect("分配成功");

    assert_eq!(handle.stats().live_bytes, 64);
    assert_eq!(handle.stats().pages, 1);

    // SAFETY: 指针来自同一个 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, block.cast(), layout) };
    assert_eq!(handle.stats().live_bytes, 0);
}
