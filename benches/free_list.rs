//! free-list 策略的对比基准（criterion）。
//!
//! 用同一份工作负载比较 `NoFreeList`（基线）、`MostFullFirst`、`LeastFullFirst` 的
//! 分配 / 释放耗时（ns/op），并用计数分配器报告峰值 Page 数。
//!
//! 运行：
//!
//! ```bash
//! cargo bench --bench free_list
//! cargo bench --features big_page --bench free_list
//! ```

use core::alloc::{AllocError, Allocator, Layout};
use std::{
    alloc::Global,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    vec::Vec,
};

#[cfg(feature = "tree_index")]
use bumplist_alloc::TreeFit;
use bumplist_alloc::{
    BumpListAlloc, FreeListStrategy, LeastFullFirst, MostFullFirst, NoFreeList, PageSize,
};
use criterion::{Criterion, black_box, criterion_group, criterion_main};

const BLOCK: Layout = match Layout::from_size_align(16, 8) {
    Ok(layout) => layout,
    Err(_) => panic!("固定布局应当合法"),
};

const TOTAL: usize = 512;

/// 计数分配器共享的观测数据（峰值页数）。
#[derive(Default)]
struct PeakState {
    allocs_: AtomicUsize,
    deallocs_: AtomicUsize,
    peak_: AtomicUsize,
}

impl PeakState {
    fn peak_(&self) -> usize {
        self.peak_.load(Ordering::Relaxed)
    }

    fn record_alloc_(&self) {
        let allocs = self.allocs_.fetch_add(1, Ordering::Relaxed) + 1;
        let deallocs = self.deallocs_.load(Ordering::Relaxed);
        let current = allocs - deallocs;
        self.peak_.fetch_max(current, Ordering::Relaxed);
    }

    fn record_dealloc_(&self) {
        self.deallocs_.fetch_add(1, Ordering::Relaxed);
    }
}

/// 记录 Page 申请 / 释放次数与峰值的计数分配器。
#[derive(Clone)]
struct PeakAlloc {
    state_: Arc<PeakState>,
}

impl PeakAlloc {
    fn new_() -> (Self, Arc<PeakState>) {
        let state = Arc::new(PeakState::default());
        (
            Self {
                state_: Arc::clone(&state),
            },
            state,
        )
    }
}

unsafe impl Allocator for PeakAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let ptr = Global.allocate(layout)?;
        self.state_.record_alloc_();
        Ok(ptr)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.state_.record_dealloc_();
        // SAFETY: 由 Allocator::deallocate 的调用方保证契约。
        unsafe { Global.deallocate(ptr, layout) };
    }
}

/// 分配 `total` 个块后全部释放（纯 bump 负载，观察 free-list 的额外开销）。
fn run_bump_<S: FreeListStrategy>(layout: Layout, total: usize) {
    let bump = BumpListAlloc::with_strategy::<S, Global>(Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let mut blocks: Vec<NonNull<u8>> = Vec::new();
    for _ in 0..total {
        let block = Allocator::allocate(&bump, layout).expect("分配应当成功");
        blocks.push(block.cast());
    }
    for block in blocks {
        // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
        unsafe { Allocator::deallocate(&bump, block, layout) };
    }
}

/// 分配 `total` 个块、释放偶数下标、再分配一半（碎片化 churn，观察复用效果）。
fn run_churn_<S: FreeListStrategy>(layout: Layout, total: usize) {
    let bump = BumpListAlloc::with_strategy::<S, Global>(Global, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let mut blocks: Vec<NonNull<u8>> = Vec::new();
    for _ in 0..total {
        let block = Allocator::allocate(&bump, layout).expect("分配应当成功");
        blocks.push(block.cast());
    }
    for (index, block) in blocks.iter().copied().enumerate() {
        if index % 2 == 0 {
            // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
            unsafe { Allocator::deallocate(&bump, block, layout) };
        }
    }
    for _ in 0..(total / 2) {
        let block = Allocator::allocate(&bump, layout).expect("再分配应当成功");
        blocks.push(block.cast());
    }
}

/// 用计数分配器跑一次 churn，返回峰值页数（不参与计时）。
fn peak_pages_<S: FreeListStrategy>(layout: Layout, total: usize) -> usize {
    let (alloc, state) = PeakAlloc::new_();
    let bump = BumpListAlloc::with_strategy::<S, PeakAlloc>(alloc, PageSize::P4K)
        .expect("4 KiB 页应当受支持");
    let mut blocks: Vec<NonNull<u8>> = Vec::new();
    for _ in 0..total {
        let block = Allocator::allocate(&bump, layout).expect("分配应当成功");
        blocks.push(block.cast());
    }
    for (index, block) in blocks.iter().copied().enumerate() {
        if index % 2 == 0 {
            // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
            unsafe { Allocator::deallocate(&bump, block, layout) };
        }
    }
    for _ in 0..(total / 2) {
        let block = Allocator::allocate(&bump, layout).expect("再分配应当成功");
        blocks.push(block.cast());
    }
    drop(blocks);
    drop(bump);
    state.peak_()
}

fn bench_strategy_<S: FreeListStrategy>(c: &mut Criterion, name: &str) {
    c.bench_function(&format!("{name}/bump"), |b| {
        b.iter(|| run_bump_::<S>(black_box(BLOCK), black_box(TOTAL)));
    });
    c.bench_function(&format!("{name}/churn"), |b| {
        b.iter(|| run_churn_::<S>(black_box(BLOCK), black_box(TOTAL)));
    });
}

fn bench_free_list_(c: &mut Criterion) {
    // 先报告峰值页数（churn 负载，不参与计时）。
    let nofree = peak_pages_::<NoFreeList>(BLOCK, TOTAL);
    let mostfull = peak_pages_::<MostFullFirst>(BLOCK, TOTAL);
    let leastfull = peak_pages_::<LeastFullFirst>(BLOCK, TOTAL);
    #[cfg(feature = "tree_index")]
    let treefit = peak_pages_::<TreeFit>(BLOCK, TOTAL);
    #[cfg(feature = "tree_index")]
    eprintln!(
        "峰值页数（churn，TOTAL={TOTAL}）：NoFreeList={nofree} MostFullFirst={mostfull} LeastFullFirst={leastfull} TreeFit={treefit}"
    );
    #[cfg(not(feature = "tree_index"))]
    eprintln!(
        "峰值页数（churn，TOTAL={TOTAL}）：NoFreeList={nofree} MostFullFirst={mostfull} LeastFullFirst={leastfull}"
    );

    bench_strategy_::<NoFreeList>(c, "nofreelist");
    bench_strategy_::<MostFullFirst>(c, "mostfullfirst");
    bench_strategy_::<LeastFullFirst>(c, "leastfullfirst");
    #[cfg(feature = "tree_index")]
    bench_strategy_::<TreeFit>(c, "treefit");
}

criterion_group!(benches, bench_free_list_);
criterion_main!(benches);
