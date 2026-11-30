//! free-list 特性的集成测试。
//!
//! Integration tests for the free-list feature.

mod common;

use core::alloc::{Allocator, Layout};
use std::{ptr::NonNull, vec::Vec};

#[cfg(feature = "tree_index")]
use bumplist_alloc::TreeFit;
use bumplist_alloc::{
    BumpListAlloc, FreeListStrategy, LeastFullFirst, MostFullFirst, PageSize, SegregatedFit,
};
use common::CountingAlloc;

/// 测试目标：`free_list_enabled()` 正确反映策略的 `ENABLED` 常量。
/// Test goal: `free_list_enabled()` reflects each strategy's `ENABLED` constant.
/// - 手段 / Method: 分别用默认、`MostFullFirst`、`LeastFullFirst` 构造 arena 并查询开关。
/// - 判定 / Assertion: 默认与 `NoFreeList` 为 `false`，两个 free-list 策略为 `true`。
#[test]
fn free_list_enabled_reports_strategy() {
    let off = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持");
    assert!(!off.free_list_enabled());

    let mf = BumpListAlloc::with_strategy::<MostFullFirst, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    assert!(mf.free_list_enabled());

    let lf = BumpListAlloc::with_strategy::<LeastFullFirst, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    assert!(lf.free_list_enabled());

    let sf = BumpListAlloc::with_strategy::<SegregatedFit, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    assert!(sf.free_list_enabled());
}

/// 测试目标：释放的块会被 free-list 立即复用（返回同一个地址）。
/// Test goal: a freed block is reused immediately by the free list (same address).
/// - 手段 / Method: 分配 a、b 两块，释放 a 后再分配 c。
/// - 判定 / Assertion: `c` 的地址等于 `a` 的地址，说明释放的空洞被复用。
#[test]
fn free_list_reuses_freed_block() {
    let bump = BumpListAlloc::with_strategy::<MostFullFirst, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let layout = Layout::from_size_align(100, 8).expect("布局合法");

    let a = Allocator::allocate(&bump, layout).expect("a 分配成功");
    let _b = Allocator::allocate(&bump, layout).expect("b 分配成功");

    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, a.cast(), layout) };

    let c = Allocator::allocate(&bump, layout).expect("c 分配成功");
    assert_eq!(c.cast::<u8>().as_ptr(), a.cast::<u8>().as_ptr());

    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe {
        Allocator::deallocate(&bump, _b.cast(), layout);
        Allocator::deallocate(&bump, c.cast(), layout);
    }
}

/// 测试目标：大空闲块可拆给更小的请求，剩余部分仍可复用。
/// Test goal: a large freed block is split for smaller requests and the remainder stays
/// reusable.
/// - 手段 / Method: 释放一个 256 字节块，再依次分配两个 100 字节块。
/// - 判定 / Assertion: 第一个小块复用大块的起始地址；第二个小块落在大块的范围内，说明
///   拆分出的剩余部分被继续复用。
#[test]
fn free_list_splits_large_block() {
    let bump = BumpListAlloc::with_strategy::<MostFullFirst, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let big_layout = Layout::from_size_align(256, 8).expect("布局合法");
    let small_layout = Layout::from_size_align(100, 8).expect("布局合法");

    let big = Allocator::allocate(&bump, big_layout).expect("big 分配成功");
    let big_ptr = big.cast::<u8>().as_ptr();
    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, big.cast(), big_layout) };

    let small = Allocator::allocate(&bump, small_layout).expect("small 分配成功");
    let small2 = Allocator::allocate(&bump, small_layout).expect("small2 分配成功");

    assert_eq!(small.cast::<u8>().as_ptr(), big_ptr);
    let small2_ptr = small2.cast::<u8>().as_ptr() as usize;
    assert!(small2_ptr > big_ptr as usize);
    assert!(small2_ptr < big_ptr as usize + 256);

    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe {
        Allocator::deallocate(&bump, small.cast(), small_layout);
        Allocator::deallocate(&bump, small2.cast(), small_layout);
    }
}

/// 在 `bump` 上执行「分配 → 释放偶数下标 → 再分配」的碎片化 churn，返回仍然存活的块。
///
/// 释放的块形成页内空洞；`NoFreeList` 忽略空洞继续 bump，而 free-list 复用空洞。
fn churn_<S, A>(bump: &BumpListAlloc<S, A>, layout: Layout, total: usize) -> Vec<NonNull<u8>>
where
    S: FreeListStrategy,
    A: Allocator + Send,
{
    let mut blocks: Vec<NonNull<u8>> = Vec::new();
    for _ in 0..total {
        let block =
            <&BumpListAlloc<S, A> as Allocator>::allocate(&bump, layout).expect("分配应当成功");
        blocks.push(block.cast());
    }
    // 释放偶数下标，制造页内空洞。
    for (index, block) in blocks.iter().copied().enumerate() {
        if index % 2 == 0 {
            // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
            unsafe { <&BumpListAlloc<S, A> as Allocator>::deallocate(&bump, block, layout) };
        }
    }
    // 再分配同样数量，观察是否复用空洞。
    for _ in 0..(total / 2) {
        let block =
            <&BumpListAlloc<S, A> as Allocator>::allocate(&bump, layout).expect("再分配应当成功");
        blocks.push(block.cast());
    }
    blocks
}

/// 测试目标：free-list 在碎片化负载下打开的 Page 少于 `NoFreeList`。
/// Test goal: free-list opens fewer pages than `NoFreeList` under a fragmentation workload.
/// - 手段 / Method: 用 `CountingAlloc` 分别以 `NoFreeList` 与 `MostFullFirst` 跑同一份
///   churn 负载，比较累计 Page 申请次数。
/// - 判定 / Assertion: `MostFullFirst` 的累计 Page 申请次数严格小于 `NoFreeList`。
#[test]
fn free_list_opens_fewer_pages() {
    let layout = Layout::from_size_align(16, 8).expect("布局合法");
    let total = 400usize;

    let (nofree_alloc, nofree_counters) = CountingAlloc::new();
    let nofree = BumpListAlloc::new_in(nofree_alloc, PageSize::P1K).expect("1 KiB 页应当受支持");
    let _nofree_blocks = churn_(&nofree, layout, total);
    let nofree_pages = nofree_counters.allocs();

    let (mf_alloc, mf_counters) = CountingAlloc::new();
    let mf = BumpListAlloc::with_strategy::<MostFullFirst, _>(mf_alloc, PageSize::P1K)
        .expect("1 KiB 页应当受支持");
    let _mf_blocks = churn_(&mf, layout, total);
    let mf_pages = mf_counters.allocs();

    assert!(
        mf_pages < nofree_pages,
        "free-list 应复用空洞并打开更少的 Page：MostFullFirst {mf_pages} vs NoFreeList {nofree_pages}"
    );
}

/// 测试目标：多个线程并发分配/释放时，free-list 的选页/拆分裂逻辑不产生死锁或数据竞争。
/// Test goal: concurrent allocation/deallocation through a free-list arena does not
/// deadlock or race in page selection and splitting.
/// - 手段 / Method: 4 个线程在 `thread::scope` 中共享同一个 `MostFullFirst` arena，各自
///   分配 64 个块再全部释放。
/// - 判定 / Assertion: 所有线程正常结束，无死锁；释放后 arena 可正常析构。
#[test]
fn free_list_concurrent_reuse() {
    let bump = BumpListAlloc::with_strategy::<MostFullFirst, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let layout = Layout::from_size_align(64, 8).expect("布局合法");

    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut blocks = Vec::new();
                for _ in 0..64 {
                    let block = Allocator::allocate(&bump, layout).expect("分配应当成功");
                    blocks.push(block);
                }
                for block in blocks {
                    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
                    unsafe { Allocator::deallocate(&bump, block.cast(), layout) };
                }
            });
        }
    });
}

/// 测试目标：`TreeFit`（B 树索引）能复用释放块并拆分大块。
/// Test goal: `TreeFit` (B-tree index) reuses freed blocks and splits large ones.
/// - 手段 / Method: 释放一个 256 字节块，再用 TreeFit 分配两个 100 字节块。
/// - 判定 / Assertion: 第一个小块复用大块起始地址，第二个落在大块范围内。
#[cfg(feature = "tree_index")]
#[test]
fn tree_fit_reuses_and_splits() {
    let bump = BumpListAlloc::with_strategy::<TreeFit, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let big_layout = Layout::from_size_align(256, 8).expect("布局合法");
    let small_layout = Layout::from_size_align(100, 8).expect("布局合法");

    let big = Allocator::allocate(&bump, big_layout).expect("big 分配成功");
    let big_ptr = big.cast::<u8>().as_ptr();
    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, big.cast(), big_layout) };

    let small = Allocator::allocate(&bump, small_layout).expect("small 分配成功");
    let small2 = Allocator::allocate(&bump, small_layout).expect("small2 分配成功");

    assert_eq!(small.cast::<u8>().as_ptr(), big_ptr);
    let small2_ptr = small2.cast::<u8>().as_ptr() as usize;
    assert!(small2_ptr > big_ptr as usize);
    assert!(small2_ptr < big_ptr as usize + 256);

    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe {
        Allocator::deallocate(&bump, small.cast(), small_layout);
        Allocator::deallocate(&bump, small2.cast(), small_layout);
    }
}

/// 测试目标：`TreeFit` 在碎片化负载下打开的 Page 少于 `NoFreeList`。
/// Test goal: `TreeFit` opens fewer pages than `NoFreeList` under fragmentation.
/// - 手段 / Method: 用 `CountingAlloc` 分别以 NoFreeList 与 TreeFit 跑 churn，比较累计
///   Page 申请次数。
/// - 判定 / Assertion: `TreeFit` 的累计 Page 申请次数严格小于 `NoFreeList`。
#[cfg(feature = "tree_index")]
#[test]
fn tree_fit_opens_fewer_pages() {
    let layout = Layout::from_size_align(16, 8).expect("布局合法");
    let total = 400usize;

    let (nofree_alloc, nofree_counters) = CountingAlloc::new();
    let nofree = BumpListAlloc::new_in(nofree_alloc, PageSize::P1K).expect("1 KiB 页应当受支持");
    let _nofree_blocks = churn_(&nofree, layout, total);
    let nofree_pages = nofree_counters.allocs();

    let (tf_alloc, tf_counters) = CountingAlloc::new();
    let tf = BumpListAlloc::with_strategy::<TreeFit, _>(tf_alloc, PageSize::P1K)
        .expect("1 KiB 页应当受支持");
    let _tf_blocks = churn_(&tf, layout, total);
    let tf_pages = tf_counters.allocs();

    assert!(
        tf_pages < nofree_pages,
        "TreeFit 应复用空洞并打开更少的 Page：TreeFit {tf_pages} vs NoFreeList {nofree_pages}"
    );
}

/// 测试目标：`SegregatedFit` 能复用释放块并拆分大块。
/// Test goal: `SegregatedFit` reuses freed blocks and splits large ones.
/// - 手段 / Method: 释放一个 256 字节块，再用 `SegregatedFit` 分配两个 100 字节块。
/// - 判定 / Assertion: 第一个小块复用大块起始地址，第二个落在大块范围内。
#[test]
fn segregated_fit_reuses_and_splits() {
    let bump = BumpListAlloc::with_strategy::<SegregatedFit, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let big_layout = Layout::from_size_align(256, 8).expect("布局合法");
    let small_layout = Layout::from_size_align(100, 8).expect("布局合法");

    let big = Allocator::allocate(&bump, big_layout).expect("big 分配成功");
    let big_ptr = big.cast::<u8>().as_ptr();
    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, big.cast(), big_layout) };

    let small = Allocator::allocate(&bump, small_layout).expect("small 分配成功");
    let small2 = Allocator::allocate(&bump, small_layout).expect("small2 分配成功");

    assert_eq!(small.cast::<u8>().as_ptr(), big_ptr);
    let small2_ptr = small2.cast::<u8>().as_ptr() as usize;
    assert!(small2_ptr > big_ptr as usize);
    assert!(small2_ptr < big_ptr as usize + 256);

    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe {
        Allocator::deallocate(&bump, small.cast(), small_layout);
        Allocator::deallocate(&bump, small2.cast(), small_layout);
    }
}

/// 测试目标：相邻空闲块按两种释放顺序都能合并，合并后的块可满足更大的请求。
/// Test goal: adjacent free blocks coalesce in both release orders, and the merged block
/// satisfies a larger request.
/// - 手段 / Method: 分配 a/b/c 三个 100 字节块；分别在「先 b 后 c」与「先 c 后 b」
///   两个 arena 里释放 b、c，再请求 200 字节。
/// - 判定 / Assertion: 两个 arena 的 200 字节块都返回 b 的地址，说明 b+c 已合并成
///   一个足够大的空闲块（否则会从 bump 区分配、地址不同）。
#[test]
fn segregated_fit_coalesces_adjacent_blocks() {
    for free_successor_first in [true, false] {
        let bump =
            BumpListAlloc::with_strategy::<SegregatedFit, _>(std::alloc::Global, PageSize::P4K)
                .expect("4 KiB 页应当受支持");
        let layout = Layout::from_size_align(100, 8).expect("布局合法");
        let merged_layout = Layout::from_size_align(200, 8).expect("布局合法");

        let a = Allocator::allocate(&bump, layout).expect("a 分配成功");
        let b = Allocator::allocate(&bump, layout).expect("b 分配成功");
        let c = Allocator::allocate(&bump, layout).expect("c 分配成功");
        let b_ptr = b.cast::<u8>().as_ptr();

        if free_successor_first {
            // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
            unsafe {
                Allocator::deallocate(&bump, c.cast(), layout);
                Allocator::deallocate(&bump, b.cast(), layout);
            }
        } else {
            // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
            unsafe {
                Allocator::deallocate(&bump, b.cast(), layout);
                Allocator::deallocate(&bump, c.cast(), layout);
            }
        }

        let merged = Allocator::allocate(&bump, merged_layout).expect("合并块应当放得下 200 字节");
        assert_eq!(
            merged.cast::<u8>().as_ptr(),
            b_ptr,
            "合并后的空闲块应从 b 开始（successor_first = {free_successor_first}）"
        );

        // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
        unsafe {
            Allocator::deallocate(&bump, merged.cast(), merged_layout);
            Allocator::deallocate(&bump, a.cast(), layout);
        }
    }
}

/// 测试目标：前驱块合并后，后继块的物理前驱指针会更新到新的合并块头。
/// Test goal: after a predecessor coalesce, the following block's physical predecessor is
/// updated to the merged header.
/// - 手段 / Method: 分配 a/b/c 三个 100 字节块，依次释放 a、b（b 合并进 a），再释放 c。
/// - 判定 / Assertion: c 应通过 a 的前驱合并成 a+b+c；随后 300 字节请求返回 a 的地址，
///   且不触发内部块误判/索引损坏。
#[test]
fn segmented_fit_updates_following_prev_after_merge() {
    let bump = BumpListAlloc::with_strategy::<SegregatedFit, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let small = Layout::from_size_align(100, 8).expect("布局合法");
    let merged_layout = Layout::from_size_align(300, 8).expect("布局合法");

    let a = Allocator::allocate(&bump, small).expect("a 分配成功");
    let b = Allocator::allocate(&bump, small).expect("b 分配成功");
    let c = Allocator::allocate(&bump, small).expect("c 分配成功");
    let a_ptr = a.cast::<u8>().as_ptr();

    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe {
        Allocator::deallocate(&bump, a.cast(), small);
        Allocator::deallocate(&bump, b.cast(), small);
        Allocator::deallocate(&bump, c.cast(), small);
    }

    let merged = Allocator::allocate(&bump, merged_layout).expect("a+b+c 合并后应放下 300 字节");
    assert_eq!(merged.cast::<u8>().as_ptr(), a_ptr, "300 字节块应从 a 起始");

    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, merged.cast(), merged_layout) };
}

/// 测试目标：合并/拆分改变「物理最后一块」后，bump 分配仍能找到正确的前驱并在释放时合并。
/// Test goal: after coalescing/splitting changes the physical last block, a bump
/// allocation still records the correct predecessor and coalesces on release.
/// - 手段 / Method: 分配 a/b/c 三个 100 字节块，释放 c、b 使 b+c 合并到 bump 高水位；
///   再 bump 一个 2000 字节块并释放它（应合并到 b），最后请求 500 字节。
/// - 判定 / Assertion: 500 字节块返回 b 的地址，说明 2000 字节块的前驱被正确记录为
///   合并块 b，而不是内部的 c 头。
#[test]
fn segmented_fit_bump_prev_tracks_last_block() {
    let bump = BumpListAlloc::with_strategy::<SegregatedFit, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let small = Layout::from_size_align(100, 8).expect("布局合法");
    let big = Layout::from_size_align(2000, 8).expect("布局合法");
    let medium = Layout::from_size_align(500, 8).expect("布局合法");

    let a = Allocator::allocate(&bump, small).expect("a 分配成功");
    let b = Allocator::allocate(&bump, small).expect("b 分配成功");
    let c = Allocator::allocate(&bump, small).expect("c 分配成功");
    let b_ptr = b.cast::<u8>().as_ptr();

    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe {
        Allocator::deallocate(&bump, c.cast(), small);
        Allocator::deallocate(&bump, b.cast(), small);
    }

    let big_block = Allocator::allocate(&bump, big).expect("2000 字节块应走 bump");
    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, big_block.cast(), big) };

    let merged = Allocator::allocate(&bump, medium).expect("合并块应能放下 500 字节");
    assert_eq!(
        merged.cast::<u8>().as_ptr(),
        b_ptr,
        "500 字节块应从合并块 b 起始"
    );

    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe {
        Allocator::deallocate(&bump, merged.cast(), medium);
        Allocator::deallocate(&bump, a.cast(), small);
    }
}

/// 测试目标：尺寸类边界附近（48/49、64/65 cell）释放的块仍能被同尺寸请求精确复用。
/// Test goal: blocks around size-class boundaries (48/49 and 64/65 cells) are reused
/// exactly by requests of the same size.
/// - 手段 / Method: 在独立 arena 中依次对 8、384、392、512、520 字节块执行
///   「分配 → 释放 → 再分配」。
/// - 判定 / Assertion: 再分配的地址等于首次分配地址，且不追加新页。
#[test]
fn segregated_fit_size_class_boundaries_reuse_exactly() {
    for size in [8usize, 384, 392, 512, 520] {
        let (alloc, counters) = CountingAlloc::new();
        let bump = BumpListAlloc::with_strategy::<SegregatedFit, _>(alloc, PageSize::P4K)
            .expect("4 KiB 页应当受支持");
        let layout = Layout::from_size_align(size, 8).expect("布局合法");

        let first = Allocator::allocate(&bump, layout).expect("首次分配成功");
        let first_ptr = first.cast::<u8>().as_ptr();
        // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
        unsafe { Allocator::deallocate(&bump, first.cast(), layout) };
        let allocs_after_free = counters.allocs();

        let second = Allocator::allocate(&bump, layout).expect("再分配成功");
        assert_eq!(second.cast::<u8>().as_ptr(), first_ptr, "size = {size}");
        assert_eq!(
            counters.allocs(),
            allocs_after_free,
            "size = {size} 不应追加新页"
        );

        // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
        unsafe { Allocator::deallocate(&bump, second.cast(), layout) };
    }
}

/// 测试目标：`SegregatedFit` 在整页空掉时按「只保留一个空 tail 页」回收其它页。
/// Test goal: `SegregatedFit` reclaims all but one empty tail page when a page empties.
/// - 手段 / Method: 用 `CountingAlloc` 在 1 KiB 页上分配 300 个 16 字节块并全部释放。
/// - 判定 / Assertion: 释放后 Page 申请次数减释放次数等于 1（root/tail 保留）；析构
///   arena 后申请与释放次数完全配平。
#[test]
fn segregated_fit_reclaims_empty_pages() {
    let (alloc, counters) = CountingAlloc::new();
    let bump = BumpListAlloc::with_strategy::<SegregatedFit, _>(alloc, PageSize::P1K)
        .expect("1 KiB 页应当受支持");
    let layout = Layout::from_size_align(16, 8).expect("布局合法");

    let mut blocks = Vec::new();
    for _ in 0..300 {
        blocks.push(
            Allocator::allocate(&bump, layout)
                .expect("分配应当成功")
                .cast::<u8>(),
        );
    }
    for block in blocks {
        // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
        unsafe { Allocator::deallocate(&bump, block, layout) };
    }
    assert_eq!(counters.allocs() - counters.deallocs(), 1);
    drop(bump);
    assert_eq!(counters.allocs(), counters.deallocs());
}

/// 测试目标：页级索引策略在 tail 放不下时回填旧页的 bump 空隙，避免为小请求开新页。
/// Test goal: an indexed strategy backfills an older page's bump gap instead of opening a
/// new page for a smaller request.
/// - 手段 / Method: 1 KiB 页上先分配两个 500 字节块（第二个触发新页），再在 tail 上
///   分配一个 300 字节块和一个 100 字节块，使 tail 只剩 6 cell；随后再请求 100 字节。
/// - 判定 / Assertion: 最后一个 100 字节块回填 root 页的 43-cell 空隙，Page 申请次数
///   仍为 2。
#[test]
fn indexed_strategy_backfills_bump_gaps() {
    let (alloc, counters) = CountingAlloc::new();
    let bump = BumpListAlloc::with_strategy::<SegregatedFit, _>(alloc, PageSize::P1K)
        .expect("1 KiB 页应当受支持");
    let big = Layout::from_size_align(500, 8).expect("布局合法");
    let medium = Layout::from_size_align(300, 8).expect("布局合法");
    let small = Layout::from_size_align(100, 8).expect("布局合法");

    let _first = Allocator::allocate(&bump, big).expect("首个 500 字节块放入 root");
    assert_eq!(counters.allocs(), 1);
    let _second = Allocator::allocate(&bump, big).expect("第二个 500 字节块开新页");
    assert_eq!(counters.allocs(), 2);

    let medium_block = Allocator::allocate(&bump, medium).expect("300 字节块放入 tail");
    let first_small = Allocator::allocate(&bump, small).expect("100 字节块放入 tail 剩余");
    assert_eq!(counters.allocs(), 2);

    // 此时 tail 只剩约 6 cell，放不下 100 字节；root 仍有 ~43 cell，应被回填。
    let small_block = Allocator::allocate(&bump, small).expect("100 字节块应回填 root 空隙");
    assert_eq!(counters.allocs(), 2, "回填成功时不应追加 Page");

    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe {
        Allocator::deallocate(&bump, small_block.cast(), small);
        Allocator::deallocate(&bump, first_small.cast(), small);
        Allocator::deallocate(&bump, medium_block.cast(), medium);
    }
}

/// 测试目标：极端对齐请求失败后不会破坏索引/空闲链，后续正常分配仍可复用。
/// Test goal: a request with an extreme alignment fails cleanly without corrupting the
/// index/free chain, and later normal allocations still reuse blocks.
/// - 手段 / Method: `SegregatedFit` 下分配并释放一个 8 字节块，再请求 1 TiB 对齐的 8
///   字节块，最后再分配一个 16 字节块。
/// - 判定 / Assertion: 极端对齐请求返回错误；后续 16 字节分配成功（不挂起、不 panic）。
#[test]
fn segregated_fit_extreme_alignment_fails_cleanly() {
    let bump = BumpListAlloc::with_strategy::<SegregatedFit, _>(std::alloc::Global, PageSize::P1K)
        .expect("1 KiB 页应当受支持");
    let small = Layout::from_size_align(8, 8).expect("布局合法");
    let later = Layout::from_size_align(16, 8).expect("布局合法");

    let block = Allocator::allocate(&bump, small).expect("8 字节块分配成功");
    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, block.cast(), small) };

    let extreme = Layout::from_size_align(8, 1 << 40).expect("布局合法");
    assert!(Allocator::allocate(&bump, extreme).is_err());

    let later_block = Allocator::allocate(&bump, later).expect("后续 16 字节分配应当成功");
    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&bump, later_block.cast(), later) };
}

/// 测试目标：页级索引节点耗尽后仍能通过线性兜底正确复用空闲块。
/// Test goal: after index-node exhaustion, allocation still reuses free blocks through the
/// linear fallback.
/// - 手段 / Method: 在 1 KiB 页上分配 11_000 个 16 字节块，使普通页数量超过索引节点
///   上限；释放每页约一个块制造空闲页，再分配同样数量的块。
/// - 判定 / Assertion: 再分配全部成功，且 Page 申请总数不超过释放后的页数加 1；
///   这证明溢出没有导致无限开新页或索引损坏。
#[test]
fn segregated_fit_index_overflow_falls_back_safely() {
    if cfg!(miri) {
        // 该压力测试需要一万次分配，Miri 下耗时过长；溢出逻辑另由 `page_index_`
        // 的单元测试覆盖，这里在 Miri 下跳过。
        return;
    }
    let (alloc, counters) = CountingAlloc::new();
    let bump = BumpListAlloc::with_strategy::<SegregatedFit, _>(alloc, PageSize::P1K)
        .expect("1 KiB 页应当受支持");
    let layout = Layout::from_size_align(16, 8).expect("布局合法");

    let mut blocks = Vec::new();
    for _ in 0..11_000 {
        blocks.push(
            Allocator::allocate(&bump, layout)
                .expect("分配应当成功")
                .cast::<u8>(),
        );
    }
    let pages_before = counters.allocs();
    assert!(pages_before > 256, "测试需要超过索引节点的页数");

    // 每页大约 41 个块；按步长释放一块，制造大量有闲页并触发槽位耗尽。
    let mut freed = Vec::new();
    for index in (0..blocks.len()).step_by(41) {
        // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
        unsafe { Allocator::deallocate(&bump, blocks[index], layout) };
        freed.push(index);
    }

    for _ in 0..freed.len() {
        let block = Allocator::allocate(&bump, layout).expect("再分配应当成功");
        // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
        unsafe { Allocator::deallocate(&bump, block.cast(), layout) };
    }
    let pages_after = counters.allocs();
    assert!(
        pages_after <= pages_before + 1,
        "索引溢出后不应持续开新页：before={pages_before} after={pages_after}"
    );
}

/// 测试目标：多个线程并发使用 `SegregatedFit` 时选页 / 合并 / 索引更新不产生死锁或数据竞争。
/// Test goal: concurrent `SegregatedFit` allocation, coalescing and index updates do not
/// deadlock or race.
/// - 手段 / Method: 4 个线程共享同一个 `SegregatedFit` arena，各自分配 64 个块并释放。
/// - 判定 / Assertion: 所有线程正常结束，arena 可正常析构。
#[test]
fn segregated_fit_concurrent_reuse() {
    let bump = BumpListAlloc::with_strategy::<SegregatedFit, _>(std::alloc::Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let layout = Layout::from_size_align(64, 8).expect("布局合法");

    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut blocks = Vec::new();
                for _ in 0..64 {
                    blocks.push(Allocator::allocate(&bump, layout).expect("分配应当成功"));
                }
                for block in blocks {
                    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
                    unsafe { Allocator::deallocate(&bump, block.cast(), layout) };
                }
            });
        }
    });
}
