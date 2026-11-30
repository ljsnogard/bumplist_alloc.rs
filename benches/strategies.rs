//! 多种 free-list 策略的对比基准（手动 harness，输出 markdown 表格）。
//!
//! 场景参考 mimalloc-bench / malloc-bench 的经典工作负载，并针对 arena 分配器做了
//! 单线程简化：
//!
//! - `bump`：批量分配后全部释放（纯 bump 吞吐，mimalloc-bench 的 phase 分配）；
//! - `alloc_test`：小对象分配 / 释放 churn（mimalloc-bench `alloc-test` 风格）；
//! - `churn`：分配一批、释放一半、再分配一半（稳态复用）；
//! - `recommend`：短生命周期、高翻动率的稳态负载（jemalloc `recommend-like` 风格）；
//! - `fragmentation`：混合尺寸 + 随机释放（碎片压力）；
//! - `pinned`：少量长命对象 + 大量短命对象（「最满页优先」的关键场景）。
//!
//! 每个场景对同一份工作负载测量：
//! - **操作耗时**：`ROUNDS` 次取最优的整段耗时（µs）与 ns/op；
//! - **峰值页数**：用计数分配器记录 `allocs - deallocs` 的最大值（即峰值内存）。
//!
//! 末尾额外给出与 `bumpalo` 的**纯 bump 基线对比**（512×16B，只分配、最后整体释放）：
//! bumpalo 是单线程 `!Sync` 的 bump 分配器，本 crate 的 `BumpListAlloc` 是 `Send + Sync`
//! 的线程安全版本，二者差距主要反映每分配的锁/原子开销。
//!
//! 运行：
//!
//! ```bash
//! cargo bench --bench strategies
//! cargo bench --features tree_index --bench strategies
//! ```

use core::alloc::{AllocError, Allocator, Layout};
use std::{
    alloc::Global,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
    vec::Vec,
};

use bumpalo::Bump;
#[cfg(feature = "tree_index")]
use bumplist_alloc::TreeFit;
use bumplist_alloc::{
    BumpListAlloc, FreeListStrategy, LeastFullFirst, MostFullFirst, NoFreeList, PageSize,
    SegregatedFit,
};

const PAGE: PageSize = PageSize::P1K;
const ROUNDS: usize = 5;
const SEED: u64 = 0x1234_5678_9abc_def0;

#[derive(Clone, Copy, Debug)]
enum Scenario {
    Bump,
    AllocTest,
    Churn,
    Recommend,
    Fragmentation,
    Pinned,
}

impl Scenario {
    const ALL: [Scenario; 6] = [
        Scenario::Bump,
        Scenario::AllocTest,
        Scenario::Churn,
        Scenario::Recommend,
        Scenario::Fragmentation,
        Scenario::Pinned,
    ];

    fn name(self) -> &'static str {
        match self {
            Scenario::Bump => "bump",
            Scenario::AllocTest => "alloc_test",
            Scenario::Churn => "churn",
            Scenario::Recommend => "recommend",
            Scenario::Fragmentation => "fragmentation",
            Scenario::Pinned => "pinned",
        }
    }

    /// 场景内的 alloc + dealloc 总次数（用于 ns/op）。
    fn ops(self) -> usize {
        match self {
            Scenario::Bump => 1024,
            Scenario::AllocTest => 1024,
            Scenario::Churn => 1024,
            Scenario::Recommend => 1280,
            Scenario::Fragmentation => 800,
            Scenario::Pinned => 804,
        }
    }
}

#[derive(Default)]
struct PeakState {
    allocs_: AtomicUsize,
    deallocs_: AtomicUsize,
    peak_: AtomicUsize,
}

impl PeakState {
    fn peak(&self) -> usize {
        self.peak_.load(Ordering::Relaxed)
    }

    fn on_alloc(&self) {
        let allocs = self.allocs_.fetch_add(1, Ordering::Relaxed) + 1;
        let deallocs = self.deallocs_.load(Ordering::Relaxed);
        self.peak_.fetch_max(allocs - deallocs, Ordering::Relaxed);
    }

    fn on_dealloc(&self) {
        self.deallocs_.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct PeakAlloc {
    state_: Arc<PeakState>,
}

unsafe impl Allocator for PeakAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let ptr = Global.allocate(layout)?;
        self.state_.on_alloc();
        Ok(ptr)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.state_.on_dealloc();
        // SAFETY: 由 Allocator::deallocate 的调用方保证契约。
        unsafe { Global.deallocate(ptr, layout) };
    }
}

fn next_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn layout_of(size: usize) -> Layout {
    Layout::from_size_align(size, 8).expect("固定布局应当合法")
}

fn run_<S: FreeListStrategy, A: Allocator + Send>(alloc: A, scenario: Scenario) {
    let bump = BumpListAlloc::with_strategy::<S, A>(alloc, PAGE).expect("1 KiB 页应当受支持");
    let mut rng = SEED;
    match scenario {
        Scenario::Bump => {
            let layout = layout_of(16);
            let mut blocks = Vec::new();
            for _ in 0..512 {
                blocks.push(Allocator::allocate(&bump, layout).expect("分配应当成功"));
            }
            for block in blocks {
                // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
                unsafe { Allocator::deallocate(&bump, block.cast(), layout) };
            }
        }
        Scenario::AllocTest => {
            let sizes = [8usize, 16, 24, 32, 48, 64];
            let mut blocks: Vec<(NonNull<u8>, Layout)> = Vec::new();
            for index in 0..512 {
                let layout = layout_of(sizes[index % sizes.len()]);
                blocks.push((
                    Allocator::allocate(&bump, layout)
                        .expect("分配应当成功")
                        .cast(),
                    layout,
                ));
            }
            for (block, layout) in blocks {
                // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
                unsafe { Allocator::deallocate(&bump, block, layout) };
            }
        }
        Scenario::Churn => {
            let layout = layout_of(16);
            let mut blocks: Vec<NonNull<u8>> = Vec::new();
            for _ in 0..512 {
                blocks.push(
                    Allocator::allocate(&bump, layout)
                        .expect("分配应当成功")
                        .cast(),
                );
            }
            for index in (0..512).step_by(2) {
                // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
                unsafe { Allocator::deallocate(&bump, blocks[index], layout) };
            }
            for _ in 0..256 {
                blocks.push(
                    Allocator::allocate(&bump, layout)
                        .expect("再分配应当成功")
                        .cast(),
                );
            }
        }
        Scenario::Recommend => {
            // 短生命周期、高翻动率：维持 256 个 live，512 轮「释放随机一个 + 分配一个」。
            let layout = layout_of(16);
            let mut live: Vec<NonNull<u8>> = Vec::new();
            for _ in 0..256 {
                live.push(
                    Allocator::allocate(&bump, layout)
                        .expect("分配应当成功")
                        .cast(),
                );
            }
            for _ in 0..512 {
                let index = (next_rand(&mut rng) as usize) % live.len();
                let victim = live.swap_remove(index);
                // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
                unsafe { Allocator::deallocate(&bump, victim, layout) };
                live.push(
                    Allocator::allocate(&bump, layout)
                        .expect("分配应当成功")
                        .cast(),
                );
            }
        }
        Scenario::Fragmentation => {
            // 混合尺寸（8..512），随机释放约 1/3，再分配约 1/3。
            let mut live: Vec<(NonNull<u8>, Layout)> = Vec::new();
            for _ in 0..400 {
                let size = 8 + (next_rand(&mut rng) as usize % 505);
                let layout = layout_of(size);
                live.push((
                    Allocator::allocate(&bump, layout)
                        .expect("分配应当成功")
                        .cast(),
                    layout,
                ));
            }
            let mut kept: Vec<(NonNull<u8>, Layout)> = Vec::new();
            for (block, layout) in live {
                if next_rand(&mut rng) % 3 == 0 {
                    // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
                    unsafe { Allocator::deallocate(&bump, block, layout) };
                } else {
                    kept.push((block, layout));
                }
            }
            for _ in 0..133 {
                let size = 8 + (next_rand(&mut rng) as usize % 505);
                let layout = layout_of(size);
                kept.push((
                    Allocator::allocate(&bump, layout)
                        .expect("再分配应当成功")
                        .cast(),
                    layout,
                ));
            }
        }
        Scenario::Pinned => {
            // 4 个 400B 长命对象 + 200 个 16B 短命对象的 churn。
            let big = layout_of(400);
            let small = layout_of(16);
            let mut pinned = Vec::new();
            for _ in 0..4 {
                pinned.push(Allocator::allocate(&bump, big).expect("分配应当成功"));
            }
            let mut live: Vec<NonNull<u8>> = Vec::new();
            for _ in 0..200 {
                live.push(
                    Allocator::allocate(&bump, small)
                        .expect("分配应当成功")
                        .cast(),
                );
            }
            for _ in 0..200 {
                let index = (next_rand(&mut rng) as usize) % live.len();
                let victim = live.swap_remove(index);
                // SAFETY: 指针来自同一 allocator 与 layout，且只释放一次。
                unsafe { Allocator::deallocate(&bump, victim, small) };
                live.push(
                    Allocator::allocate(&bump, small)
                        .expect("分配应当成功")
                        .cast(),
                );
            }
            std::hint::black_box(&pinned);
        }
    }
    // 防止 arena 被提前优化掉；drop 时归还全部页。
    std::hint::black_box(&bump);
}

fn measure_<S: FreeListStrategy>(scenario: Scenario) -> (Duration, usize) {
    let mut best = Duration::MAX;
    for _ in 0..ROUNDS {
        let start = Instant::now();
        run_::<S, Global>(Global, scenario);
        best = best.min(start.elapsed());
    }
    let state = Arc::new(PeakState::default());
    let alloc = PeakAlloc {
        state_: Arc::clone(&state),
    };
    run_::<S, PeakAlloc>(alloc, scenario);
    (best, state.peak())
}

/// 纯分配吞吐（只分配、不 dealloc，最后整体释放）：512×16B。
///
/// 用于和 bumpalo 做「纯 bump」基线对比；返回 `(best-of-ROUNDS 耗时, 峰值内存字节)`。
fn measure_alloc_only_<S: FreeListStrategy>() -> (Duration, usize) {
    let layout = layout_of(16);
    let mut best = Duration::MAX;
    for _ in 0..ROUNDS {
        let bump =
            BumpListAlloc::with_strategy::<S, Global>(Global, PAGE).expect("1 KiB 页应当受支持");
        let start = Instant::now();
        for _ in 0..512 {
            std::hint::black_box(Allocator::allocate(&bump, layout).expect("分配应当成功"));
        }
        best = best.min(start.elapsed());
        drop(bump);
    }

    let state = Arc::new(PeakState::default());
    let alloc = PeakAlloc {
        state_: Arc::clone(&state),
    };
    let bump =
        BumpListAlloc::with_strategy::<S, PeakAlloc>(alloc, PAGE).expect("1 KiB 页应当受支持");
    for _ in 0..512 {
        std::hint::black_box(Allocator::allocate(&bump, layout).expect("分配应当成功"));
    }
    let bytes = state.peak() * PAGE.bytes();
    drop(bump);
    (best, bytes)
}

/// 用 bumpalo 跑同一份纯 bump 负载；`capacity` 为 `None` 时用 bumpalo 默认 chunk 策略。
fn measure_bumpalo_(capacity: Option<usize>) -> (Duration, usize) {
    let layout = layout_of(16);
    let mut best = Duration::MAX;
    let mut bytes = 0;
    for _ in 0..ROUNDS {
        let bump = match capacity {
            Some(capacity) => Bump::with_capacity(capacity),
            None => Bump::new(),
        };
        let start = Instant::now();
        for _ in 0..512 {
            std::hint::black_box(bump.alloc_layout(layout));
        }
        best = best.min(start.elapsed());
        bytes = bump.allocated_bytes();
        drop(bump);
    }
    (best, bytes)
}

struct Row {
    strategy: &'static str,
    elapsed: Duration,
    peak: usize,
}

fn strategy_rows_(scenario: Scenario) -> Vec<Row> {
    let mut rows = Vec::new();
    let off = measure_::<NoFreeList>(scenario);
    rows.push(Row {
        strategy: "NoFreeList",
        elapsed: off.0,
        peak: off.1,
    });
    let mf = measure_::<MostFullFirst>(scenario);
    rows.push(Row {
        strategy: "MostFullFirst",
        elapsed: mf.0,
        peak: mf.1,
    });
    let lf = measure_::<LeastFullFirst>(scenario);
    rows.push(Row {
        strategy: "LeastFullFirst",
        elapsed: lf.0,
        peak: lf.1,
    });
    let sf = measure_::<SegregatedFit>(scenario);
    rows.push(Row {
        strategy: "SegregatedFit",
        elapsed: sf.0,
        peak: sf.1,
    });
    #[cfg(feature = "tree_index")]
    {
        let tf = measure_::<TreeFit>(scenario);
        rows.push(Row {
            strategy: "TreeFit",
            elapsed: tf.0,
            peak: tf.1,
        });
    }
    rows
}

fn main() {
    println!("页大小 = {PAGE:?}，ROUNDS = {ROUNDS}，场景为固定负载（各策略相同）");
    println!();
    println!("| 场景 | 策略 | 耗时 (µs) | ns/op | 峰值页数 |");
    println!("| --- | --- | ---: | ---: | ---: |");
    for scenario in Scenario::ALL {
        for row in strategy_rows_(scenario) {
            let us = row.elapsed.as_secs_f64() * 1e6;
            let ns_op = row.elapsed.as_nanos() as f64 / scenario.ops() as f64;
            println!(
                "| {} | {} | {:.1} | {:.1} | {} |",
                scenario.name(),
                row.strategy,
                us,
                ns_op,
                row.peak
            );
        }
    }

    // bumpalo 基线：同一份「512×16B、只分配、最后整体释放」负载。
    println!();
    println!("### 纯 bump 基线对比（512×16B，只分配、最后整体释放，无 dealloc）");
    println!();
    println!("| 分配器 | 分配耗时 (µs) | 峰值内存 (KB) |");
    println!("| --- | ---: | ---: |");
    let (n_us, n_bytes) = measure_alloc_only_::<NoFreeList>();
    println!(
        "| bumplist NoFreeList (P1K) | {:.1} | {:.1} |",
        n_us.as_secs_f64() * 1e6,
        n_bytes as f64 / 1024.0
    );
    let (b_us, b_bytes) = measure_bumpalo_(None);
    println!(
        "| bumpalo (default chunk) | {:.1} | {:.1} |",
        b_us.as_secs_f64() * 1e6,
        b_bytes as f64 / 1024.0
    );
    let (b1_us, b1_bytes) = measure_bumpalo_(Some(1024));
    println!(
        "| bumpalo (with_capacity 1KiB) | {:.1} | {:.1} |",
        b1_us.as_secs_f64() * 1e6,
        b1_bytes as f64 / 1024.0
    );
}
