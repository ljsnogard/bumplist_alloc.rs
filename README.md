# bumplist-alloc

以**固定大小 Page 链表**组织的 bump 分配器，实现标准
[`core::alloc::Allocator`](https://doc.rust-lang.org/core/alloc/trait.Allocator.html)。
`BumpListAlloc` 自身和 `&BumpListAlloc` 都可以作为 allocator：按值使用时容器拥有
arena 句柄，按借用使用时每块分配带有借用生命周期。

设计目标是“不带 `Retain<T>` 的 sw-scope”：适合小对象 arena。`BumpListAlloc` 的
`Clone` 只增加第一页 Core 中的引用计数，不复制 Page 或底层分配器；最后一个句柄析构时
才归还所有页。底层分配器 `A: Send` 时 `BumpListAlloc` 是 `Send + Sync`（对 `A` 的访问
由 backing lock 串行化，不要求 `A: Sync`），空 Page 可以归还给底层分配器。

`BumpListAlloc<A>` 本身只是一个指向堆上第一页的指针（与 `usize` 同宽），因此可以安全
移动；第一页里同时保存 `Page` 头、非泛型 `BumpListCore` 与底层分配器 `A`。

## 快速开始

```rust
use bumplist_alloc::{BumpListAlloc, PageSize};
use std::vec::Vec;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bump = BumpListAlloc::new(PageSize::P4K)?;

    let mut values: Vec<u32, &BumpListAlloc> = Vec::new_in(&bump);
    values.extend_from_slice(&[1, 2, 3, 4]);
    assert_eq!(&values[..], &[1, 2, 3, 4]);

    Ok(())
}
```

`Vec` 的分配器类型是 `&BumpListAlloc`，因此 `values` 存活期间 `bump` 不能被移动或
析构；这仍然来自“每块分配带借用生命周期”，而不是 `BumpListAlloc` 自身的地址限制。
只要没有未结束的借用，`BumpListAlloc` 可以自由移动、放进结构体或返回。

也可以让容器拥有 arena 句柄；`Vec::clone` 会克隆句柄（引用计数 +1）并在同一个 arena
里分配新缓冲区（`Vec::clone` 只要求 `Allocator + Clone`，不要求 `AllocatorClone`）：

```rust
use bumplist_alloc::{BumpListAlloc, PageSize};
use std::vec::Vec;

let bump = BumpListAlloc::new(PageSize::P4K)?;
let mut values: Vec<u32, BumpListAlloc> = Vec::new_in(bump);
values.extend_from_slice(&[1, 2, 3, 4]);
let copy = values.clone();
assert_eq!(&copy[..], &[1, 2, 3, 4]);
# Ok::<(), Box<dyn std::error::Error>>(())
```

## 固定页大小

同一个 `BumpListAlloc` 实例的所有**普通 Page** 大小相同，页大小来自有限枚举；
选择 `BigPage` 策略时，超页请求使用独立的大页，其大小由请求的 `Layout` 决定：

| 选项 | 字节数 |
| --- | ---: |
| `PageSize::P1K` | 1 KiB |
| `PageSize::P2K` | 2 KiB |
| `PageSize::P4K` | 4 KiB |
| `PageSize::P8K` | 8 KiB |
| `PageSize::P16K` | 16 KiB |
| `PageSize::P32K` | 32 KiB |
| `PageSize::P64K` | 64 KiB |
| `PageSize::P128K` | 128 KiB |
| `PageSize::P256K` | 256 KiB（仅 64 位） |

`BlockHeader` 用 15 位记录自身在 Page 内的 cell 下标，因此单个 Page 最多
`1 << 15` 个 cell：

- 64 位平台上限 256 KiB；
- 32 位平台上限 128 KiB，`PageSize::P256K` 会返回
  `BumpListAllocError::UnsupportedPageSize`。

默认策略（`NoFreeList`）下，一个分配块必须完整落在一个 Page 内，**无法保证放进
普通页的请求返回 `AllocError`**。选择 `BigPage` 策略后，这类请求由独立的大页承接：

```rust
use bumplist_alloc::{BigPage, BumpListAlloc, MostFullFirst, PageSize};
use std::alloc::Global;

// 只打开大页。
let bump = BumpListAlloc::with_big_page(Global, PageSize::P2K)?;

// 大页 + free-list。
let bump = BumpListAlloc::with_policy::<BigPage<MostFullFirst>>(Global, PageSize::P2K)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

大页每次分配一个只放一个块的专用 Page，块头仍位于页内很小的 cell 下标，释放后整页
立即摘链并归还给底层分配器。大页与小页使用两条互不相邻的链表，普通页的分配、释放与
“最多保留一个空页”的策略不受影响。

默认构建适合小对象池；`Vec` / `String` 等容器在增长到超过页容量时，选择 `BigPage`
策略可以继续扩容，未选择时会走 `handle_alloc_error`，此时请选择足够大的页或只用小块。

`fits_page_` 按“一定能放进一个全新普通页”判断：统一使用 `needed_span_` 上界，
判断本身没有分支。因此空 `tail_` 页不会因为对齐 padding 而偶然失败；放不进普通页
的请求要么交给 `BigPage`，要么返回 `AllocError`。第一页因为要容纳 `InitPage<A>` 而
容量更小；如果请求只是超过第一页容量、但仍能放进普通页，分配路径会追加一个普通页。

## 结构

```text
BumpListAlloc<S, A>              // 只有一个指针（#[repr(transparent)]）
└── NonNull<InitPage<A>> ──> 第一页内存（page_size 字节）
    ├── Page                     // 页头，偏移 0
    ├── BumpListCore             // 非泛型核心；Page.owner_ 指向它
    │   ├── page_size_
    │   ├── root_page_           // 第一页；永不归还
    │   ├── backing_: NonNull<dyn Allocator>  // 指向下面的 A
    │   ├── state_: AtomicUsize  // 低位引用计数；最高两位是 list/backing lock
    │   ├── inner_: PageList
    │   │   ├── head_ ──> Page A <──> Page B <──> Page C
    │   │   └── tail_                     // 分配时优先尝试的页
    │   └── big_: PageList                // 大页链表（BigPage 策略）；默认空，与 inner_ 分离
    ├── MaybeUninit<A>           // 底层分配器
    └── ... 用户可分配区域 ...

普通页：Page 头 + 用户可分配区域
```

> **可移动性**：`BumpListAlloc` 只保存第一页指针；Page 的 owner 指向第一页里地址
> 稳定的 Core。移动句柄不会移动第一页，所以创建 Page 之后仍可自由移动；不需要
> `Box::new` / `pin`。

`BumpListCore` 不再保存 `page_cells_` / `page_bytes_`（由 `page_size_` 直接计算），
也不再有“整分配器自指针”和两个单态化函数指针。底层分配器访问统一通过
`backing_: NonNull<dyn Allocator>`，它占两个指针宽度，与原来的两个函数指针相同；
backing lock 串行化所有对 `A` 的 allocate / deallocate 调用。`CoreState` 的
`AtomicUsize` 同时保存句柄引用计数与两把锁的标记，`Clone` / Drop 只修改低位计数。

每个 Page 有：

- 页首的 Page 头：链表指针（2 个指针）、`PageState`（8 字节）、`PageFreeList`
  （8 字节）与 owner 指针（最低位兼作页锁）；`Page` / `PageLinks` / `PageState` /
  `PageFreeList` / `BlockHeader` 都是 `#[repr(C)]`，字段按大小手动编排；Page 头在
  64 位下 40 字节、32 位下 28 字节；
- `PageState` 的 4 个 `u16`：`base_` 是首个可分配 cell 的页内绝对下标，`cells_` 是
  从 `base_` 起可分配的 cell 数，`used_` 是相对 `base_` 的 bump 偏移，`returned_`
  是相对 `base_` 的已归还 cell 数；普通页的 `base_` 是 `Page::CELLS`，第一页的
  `base_` 还要越过 Core 与 `A`，因此第一页容量更小；
- `PageFreeList` 的 4 个 `u16`：`free_head_`（页内空闲链头）、`free_max_`（最大空闲
  span，供 O(1) 快速拒绝与页级尺寸类索引使用）、`bump_prev_`（最近一次 bump 块头，
  用于 O(1) 合并前驱）与 `index_slot_`（页级索引槽位，非索引模式为 `NONE`）；
- 一个内嵌的块链：每个 `BlockHeader` 保存自身 cell 下标（低 15 位）、已释放标记
  （最高位）与本块末尾（下一块头 / bump 末尾）的 cell 下标；有对齐 padding 时，
  紧邻用户块之前的 cell 是 locator，记录到块头的距离。64 位平台利用块头的保留 4
  字节额外保存物理前驱与空闲链前驱，使释放合并与摘链都是 O(1)；32 位平台退化为
  线性查找；
- 页锁：owner 指针的最低位，保护本页的 bump 游标、`PageState` 与块链状态；owner
  指向非泛型的 `BumpListCore`，它至少按指针宽度对齐，最低位必然为 0，因此不需要额外
  的锁字段；次低位保留给 `BigPage` 策略，用来标记“这是一张大页”。

`NoFreeList` 的 `deallocate` 只需要页锁。启用 free-list 后：`PerPage` 模式仍在页锁内
完成合并与入链；页级索引模式（`MostFullFirst` / `LeastFullFirst` / `SegregatedFit`）
需要同时持有链表锁（索引一致性，锁序固定为链表锁 → 页锁）。`returned_ == used_` 表示
整页已经全部归还；此时通过 Page 的 owner 指针把清理升级给 `BumpListCore`。
第一页永远保留；普通空页遵循“最多保留一个空页”的策略，root 页为空时会把多余的空页
归还。`PageList` 不需要 `tail_empty_` 标记，也不需要 `retiring` / drain。

页级索引策略在第一页 backing 的尾部额外申请一段 `PageIndex` 扩展区（约 3 KiB），
用于「尺寸类 → 页」索引；扩展区不属于可分配 cell，因此不改变任何页的容量，也不计入
峰值页数。索引槽位耗尽时分配路径回退到线性扫描，正确性不变。tail 页放不下时，这些
策略还会从 tail 向前回填旧页的 bump 空隙，减少「大请求开新页、小请求无法回填」造成
的页浪费。

大页是“只放一个块”的专用 Page：`PageState` 为 `base_ = h`、`cells_ = 1`、
`used_ ∈ {0, 1}`，块头紧贴用户块，因此小块那套 `locate_block_` / `release_locked_`
仍可直接使用。大页挂在独立的 `big_` 链表上，永不成为普通分配的 `tail_`；块释放
后整页立即摘链并按大页页头记录的原始布局归还给底层分配器，不进入空页缓存。

第一页的构造与析构是自引用的关键：构造时先申请 `page_size` 字节、按
`align_of::<InitPage<A>>()` 对齐的内存，再原地写 Page、A、Core；析构时先归还所有普通
页，销毁 Core，把 A 从第一页移出到栈上，最后用移出的 A 归还第一页。这样 A 不会在
“正在被自己释放的内存”上被析构。

## 页内块链与 debug

`BlockHeader` 的 `next_free` 是本块末尾（也就是下一块头的位置）。分配时块头放在当前
bump 位置，`next_free = end`，因此块链天然连续，可以从 `PageState.base_` 一路走到
`base_ + used_`，不需要 `first_` / `last_`。释放块只设置 `Free` 标记，并把
`next_free - header_cell` 累加到 `returned_`；`returned_ == used_` 时把两者归零，
供下一次复用。这既让 Page 可以做内部一致性检查，也用于 `BumpListAlloc` 析构时检测
未释放块。

默认构建是 `no_std`，不会打印警告；开启 `std` 特性后，析构时会扫描每个 Page 并把
未释放块数量写到 stderr：

```bash
cargo test --features std
```

## 特性

- 标准 `core::alloc::Allocator`：`BumpListAlloc` 与 `&BumpListAlloc` 都可用；句柄是
  单指针、可移动的，`BumpListAlloc` 实现引用计数式 `Clone` 与 `AllocatorClone`
  （clone 仍指向同一 arena）；`Arc<BumpListAlloc>` / `Rc<BumpListAlloc>` 的
  `Allocator` / `AllocatorClone` 由 std 的 `alloc` 侧直接提供，无需本 crate 转发；
- `BumpListAllocRef`：把稳定 `Deref` 句柄适配成本地 allocator 类型，用于
  `denco_arena` 的 `TrArena` / `TrArenaBytes` / `TrAllocSource` 转发与 `Box` 等场景；
  只有受信任句柄（`&BumpListAlloc` / `Arc<BumpListAlloc>` / `Rc<BumpListAlloc>`，
  或自定义 `unsafe impl TrStableCloneHandle`）才让包装实现 `AllocatorClone`；
- `BigPage` 策略：`BumpListAlloc::with_big_page` / `with_policy::<BigPage<...>>` 支持
  超过普通页容量的单次分配；大页使用独立链表，释放后立即归还 backing，普通页热路径
  与空页策略不变。默认策略不开启大页；
- `free-list`：通过 `BumpListAlloc` 的**泛型参数**选择策略——
  `BumpListAlloc<S: AllocStrategy = NoFreeList, A: Allocator + Send = Global>`。
  `S` 是组合策略：内置 free-list 策略默认“大页关闭”，`BigPage<P>` 在任意策略 `P` 上
  打开大页。默认 `NoFreeList` 关闭、zero-cost；
  显式 `BumpListAlloc::with_strategy::<MostFullFirst, _>(alloc, page_size)` 开启后，释放的块
  进入页内空闲链供复用（含大块拆分与相邻空闲块合并）。内置 `MostFullFirst`（最满页优先）、
  `SegregatedFit`（页级 `free_max_` 尺寸类 + 按 span 升序的页内空闲链，选页/选块接近
  O(1)）与
  `LeastFullFirst`（最空页优先，对照），并可实现 `FreeListStrategy` 自定义策略；
  `free_list_enabled()` 可查询；`MostFullFirst` / `SegregatedFit` 使用页级尺寸类索引与
  bump 空隙回填，`LeastFullFirst` 复用同一索引机制（反向选类）；
- `tree_index`（**实验，可选依赖 `bplus_tree_cmp`**）：在该特性下额外提供 `TreeFit` 策略，
  用 B 树按空闲块尺寸做 O(log n) best-fit 索引。默认构建**不引入**该依赖，`TreeFit` 也仅在
  开启该特性时导出；适合空闲块/页很多、在意查找耗时的碎片化场景。多策略对比见
  [`BENCHMARKS.md`](BENCHMARKS.md)；
- `denco_arena`：额外实现 `abs_denco::de::TrArena` / `TrArenaBytes`，让
  `MpDecoder::new_in` 可以把字符串 / 字节切片分配进同一个分配器；`TrArena::Ref<T>` 是
  `Box`，析构时运行 `T` 的析构函数并调用 `Page::release_page_` 把块归还到页内；
- `stats`（**观测，可选**）：为每个实例提供 `stats()` / `reset_peak()`，返回普通页数
  （含永远保留的第一页）、大页数、`Layout::size()` 口径的存活字节、峰值字节与成功
  分配 / 释放次数；计数由 clone 句柄共享、全部是 `Relaxed` 原子，`stats()` O(1) 且
  无锁。默认关闭时 `BumpListCore` 不含统计字段、热路径没有额外指令；开启后每次分配 /
  释放增加少量原子操作，适合长测归因与 CI 门禁，不建议放进极致性能路径。该特性下
  `TrBumpListAlloc` 额外要求 `stats` / `reset_peak` 两个方法；
- `BumpListAlloc` 的 `Clone` 只增加第一页 Core 里的引用计数，不复制 arena；`Arc` /
  `Rc` 可以直接作为外部共享句柄；
- 默认 `A = Global`；`A: Send` 时 `BumpListAlloc` 是 `Send + Sync`（`A` 的访问由
  backing lock 串行化，不要求 `A: Sync`）；
- 所有普通 Page 同大小；第一页永久保留，此外最多保留一个空 Page，其余空页归还；
  大页（`BigPage` 策略）使用独立链表，释放后立即归还，不参与空页缓存；
- 构造时立即申请第一页，因此 `new` / `new_in` 可能因页大小或底层分配失败而返回错误；
- `no_std`，无外部依赖；锁为自旋锁。

## 测试

```bash
cargo test
cargo test --features stats
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --check
python3 ../format_use_imports.py --check src tests
```

小页分配 / 回收的微基准（对比默认策略、`BigPage` 未产生大页、`BigPage` 有一个 live 大页）：

```bash
cargo bench --bench small_alloc
```

free-list 策略的对比基准（`NoFreeList` / `MostFullFirst` / `SegregatedFit` /
`LeastFullFirst` 的耗时与峰值页数）：

```bash
cargo bench --bench free_list
```

多种策略在常见分配器场景（bump / alloc_test / churn / recommend / fragmentation / pinned）
下的耗时与峰值页数对比（完整结果见 [`BENCHMARKS.md`](BENCHMARKS.md)）：

```bash
cargo bench --bench strategies
cargo bench --features tree_index --bench strategies   # 含实验性 TreeFit
```

在 Miri 下（含 `-Zmiri-strict-provenance`）：

```bash
CARGO_HOME=../.tmp/miri-cargo \
XDG_CACHE_HOME=../.tmp/miri-cache \
MIRIFLAGS="-Zmiri-strict-provenance" \
cargo miri test --tests
```

Miri 覆盖页锁/链表锁的线程交互、`BlockHeader` 的 provenance、空页清理/复用与 Drop 路径。

## 开发日志

设计与决策记录在 [`dev-notes/`](dev-notes/)。

## License

AGPL-3.0-or-later，与 sw-scope 保持一致。
