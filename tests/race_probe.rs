//! 并发空页回收的回归测试：两线程各自「分配一批小块 → 全部释放」时，
//! `cleanup_empty_page_` 不得解引用已被另一线程归还的 Page。
//!
//! 修复前（main @ 92b3a56）该负载可稳定触发 SIGSEGV / ASan heap-use-after-free；
//! 根因与修复见 issue #4：释放最后一块时（仍持页锁）把页标成 `CLEANING`，只有释放者
//! 能在 `cleanup_empty_page_` 里清除它，其它线程不会把这个空页摘链归还。
//!
//! 运行：`cargo test --release --test race_probe -- --nocapture`

use std::{
    alloc::{Allocator, Global, Layout},
    thread,
};

use bumplist_alloc::{
    BumpListAlloc, FreeListStrategy, MostFullFirst, NoFreeList, PageSize, SegregatedFit,
};

/// 两线程高频「整批分配 + 整批释放」，让 root 页与 tail 页同时为空的窗口反复出现。
///
/// 调试构建下慢一个数量级，因此按构建类型选择轮数；两种构建都保留足够长的竞争窗口。
fn churn_two_threads_<S>(rounds: usize)
where
    S: FreeListStrategy,
{
    let bump =
        BumpListAlloc::<NoFreeList, Global>::with_strategy::<S, Global>(Global, PageSize::P1K)
            .expect("1 KiB 页应当受支持");
    let layout = Layout::from_size_align(16, 8).expect("布局合法");
    thread::scope(|scope| {
        for _ in 0..2 {
            let bump = &bump;
            scope.spawn(move || {
                for _ in 0..rounds {
                    let mut blocks = [None; 16];
                    for slot in &mut blocks {
                        *slot = Some(Allocator::allocate(bump, layout).expect("分配应当成功"));
                    }
                    for block in blocks.into_iter().flatten() {
                        // SAFETY: 同一 allocator / layout，且每块只释放一次。
                        unsafe { Allocator::deallocate(bump, block.cast(), layout) };
                    }
                }
            });
        }
    });
}

/// 测试目标：`NoFreeList`（默认 bump 路径）在两线程整批 alloc/free 下不崩溃。
/// Test goal: `NoFreeList` (the default bump path) does not crash under two-thread
/// batch allocate/free.
///
/// - 手段 / Method: 两个线程共享同一个 P1K `BumpListAlloc<NoFreeList>`，各自循环
///   「分配 16 个 16B 块 → 全部释放」。
/// - 判定 / Assertion: 进程正常结束；修复前该负载 12/12 SIGSEGV（见 issue #4）。
#[test]
fn two_threads_alloc_free_batches_no_free_list_() {
    let rounds = if cfg!(debug_assertions) {
        20_000
    } else {
        200_000
    };
    churn_two_threads_::<NoFreeList>(rounds);
}

/// 测试目标：页级索引策略（`MostFullFirst`）在同样的两线程负载下不崩溃。
/// Test goal: The page-indexed strategy (`MostFullFirst`) does not crash under the
/// same two-thread workload.
///
/// - 手段 / Method: 同 `two_threads_alloc_free_batches_no_free_list_`，策略换成
///   `MostFullFirst`（走 `release_indexed_page_` 的两段式空页清理）。
/// - 判定 / Assertion: 进程正常结束；该路径与默认路径共用同一个「放页锁 → 取链表锁」
///   窗口，修复同样覆盖它。
#[test]
fn two_threads_alloc_free_batches_most_full_() {
    let rounds = if cfg!(debug_assertions) {
        10_000
    } else {
        100_000
    };
    churn_two_threads_::<MostFullFirst>(rounds);
}

/// 测试目标：页级尺寸类策略（`SegregatedFit`）在同样的两线程负载下不崩溃。
/// Test goal: The page-size-class strategy (`SegregatedFit`) does not crash under the
/// same two-thread workload.
///
/// - 手段 / Method: 同 `two_threads_alloc_free_batches_no_free_list_`，策略换成
///   `SegregatedFit`。
/// - 判定 / Assertion: 进程正常结束。
#[test]
fn two_threads_alloc_free_batches_segregated_() {
    let rounds = if cfg!(debug_assertions) {
        10_000
    } else {
        100_000
    };
    churn_two_threads_::<SegregatedFit>(rounds);
}
