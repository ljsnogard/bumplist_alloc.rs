//! 小页分配 / 回收的微基准。
//!
//! 用同一份工作负载比较三种构造：
//!
//! - 默认策略（`NoFreeList`，无大页）；
//! - `BigPage` 策略，但只做小分配（不产生大页）；
//! - `BigPage` 策略，并保持一个 64 KiB 的 live 大页。
//!
//! 批量大小刻意让一批填不满 4 KiB 页，因此每批结束都会走到
//! `cleanup_empty_page_` 的空页路径，能同时观察热路径与页变空的冷路径。
//!
//! 运行：
//!
//! ```bash
//! cargo bench --bench small_alloc
//! ```

use std::{
    alloc::{Allocator, Global, Layout},
    hint::black_box,
    time::{Duration, Instant},
};

use bumplist_alloc::{AllocStrategy, BumpListAlloc, PageSize};

const BATCH: usize = 64;

fn measure_small_<S: AllocStrategy, A: Allocator + Send>(
    bump: &BumpListAlloc<S, A>,
    rounds: usize,
    batches: usize,
) -> Duration {
    let layout = Layout::from_size_align(32, 8).expect("布局合法");
    let mut best = Duration::MAX;
    for _ in 0..rounds {
        let start = Instant::now();
        for _ in 0..batches {
            let mut blocks = [None; BATCH];
            for slot in &mut blocks {
                *slot = Some(Allocator::allocate(bump, layout).expect("小页分配应当成功"));
            }
            for block in blocks.into_iter().flatten() {
                // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
                unsafe { Allocator::deallocate(bump, block.cast(), layout) };
            }
        }
        best = best.min(start.elapsed());
    }
    black_box(best);
    best
}

fn report_(name: &str, elapsed: Duration, rounds: usize, batches: usize) {
    let ops = (batches * BATCH) as f64;
    println!(
        "{name} ns/op: {:.2} (best of {rounds} rounds, {batches} batches)",
        elapsed.as_nanos() as f64 / ops
    );
}

fn main() {
    let rounds = 5;
    let batches = 4_000;

    let default = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持");
    // 预热：让 root 页、分支预测与缓存进入稳定状态。
    let _ = measure_small_(&default, 1, 200);
    let elapsed = measure_small_(&default, rounds, batches);
    report_("small_alloc", elapsed, rounds, batches);

    let big_unused =
        BumpListAlloc::with_big_page(Global, PageSize::P4K).expect("4 KiB 页应当受支持");
    let _ = measure_small_(&big_unused, 1, 200);
    let elapsed = measure_small_(&big_unused, rounds, batches);
    report_("small_alloc_big_page_unused", elapsed, rounds, batches);

    let big_layout = Layout::from_size_align(64 * 1024, 8).expect("布局合法");
    let big = Allocator::allocate(&big_unused, big_layout).expect("大页分配应当成功");
    let elapsed = measure_small_(&big_unused, rounds, batches);
    report_("small_alloc_with_live_big", elapsed, rounds, batches);
    // SAFETY: 大块来自同一 allocator 与 layout，且只释放一次。
    unsafe { Allocator::deallocate(&big_unused, big.cast(), big_layout) };
}
