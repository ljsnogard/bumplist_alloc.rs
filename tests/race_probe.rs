//! 最小复现：两线程各自「分配一批小块 → 全部释放」时，`cleanup_empty_page_` 可能
//! 解引用已被另一线程归还的 Page。
//!
//! 运行：`cargo test --release --test race_probe -- --nocapture`
//!
//! 现象：偶发 SIGSEGV（栈在 `BumpListCore::unlink_` 写 `prev_.set_next_`）。

use std::{
    alloc::{Allocator, Layout},
    thread,
};

use bumplist_alloc::{BumpListAlloc, PageSize};

/// 测试目标：两线程高频「整批分配 + 整批释放」时不应出现越界/悬垂访问。
/// Test goal: two threads doing repeated "allocate a batch, free the batch" must not
/// trigger dangling-page access.
///
/// - 手段 / Method: 两个线程各自在共享 `BumpListAlloc`（P1K）上循环
///   「分配 16 个 16B 块 → 全部释放」`rounds` 次，让页频繁变空、root 页与 tail 页
///   同时为空的窗口反复出现。
/// - 判定 / Assertion: 进程正常结束且不崩溃；若出现 SIGSEGV，即证明空页回收路径存在
///   并发缺陷（`cleanup_empty_page_` 对已归还 Page 的解引用）。
#[test]
fn two_threads_alloc_free_batches_() {
    let bump = BumpListAlloc::new(PageSize::P1K).expect("1 KiB 页应当受支持");
    let layout = Layout::from_size_align(16, 8).expect("布局合法");
    // 调试构建下慢一个数量级；两种构建都保留足够长的竞争窗口。
    let rounds = if cfg!(debug_assertions) {
        20_000
    } else {
        200_000
    };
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
