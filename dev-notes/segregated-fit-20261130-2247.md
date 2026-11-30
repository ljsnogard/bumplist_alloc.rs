# SegregatedFit 与页级尺寸类索引：P0/P1 实施记录

- 状态：**已实施**（2026-11-30 22:47，分支 `feat/segmented-fit`）
- 基线：`exp/free-list-tree-index` @ `e13e221`
- 对应计划：[`optimize-plan-20261130-2200.md`](optimize-plan-20261130-2200.md) 的 P0 / P1
- 基准结果：[`BENCHMARKS.md`](../BENCHMARKS.md)

## 1. 本轮目标与结论

目标：把「查找空闲」从 O(页数 × 块数) 降到接近 O(1)，同时降低 `fragmentation`
峰值页数，并补上 `SegregatedFit`。

结论（详见 BENCHMARKS 验收表）：

- `MostFullFirst` churn 220.1 → **102.0 µs**（目标 ≤154）；
- `MostFullFirst` fragmentation 960.2 → **326.8 µs**（目标 ≤480）；
- `SegregatedFit` fragmentation **322.8 µs**、峰值 **125 页**（目标 ≤400 / ≤139）；
- `fragmentation` 峰值页数 139 → **125**（目标 <139）；
- `NoFreeList` 峰值页数不变，关闭路径保持 zero-cost（`small_alloc` 77.0 vs 76.7 ns/op，
  在测量噪声内）；
- `cargo test --all-features`、`clippy -D warnings`、`fmt --check` 全绿；
  Miri（`-Zmiri-strict-provenance`）覆盖 lib / free_list / concurrency 非 tree 部分。

## 2. 设计

### 2.1 页级索引放在第一页扩展区，不扩大 Page 头

`Page` 头保持 40 字节（64 位，5 cell），不因为索引增加每页内存、也不减少任何页的
可分配 cell。页级索引 `PageIndex` 放在第一页 backing 申请的**尾部扩展区**：

```text
第一页 backing（page_size + 约 3.2 KiB，仅页级索引模式）
├── Page + BumpListCore + A       // 与原来完全一致
├── Page 可分配 cell 区（到 page_size 为止）
└── PageIndex 扩展区               // 不属于可分配 cell
```

- 扩展区只对 `SegregatedFit` / `MostFullFirst` / `LeastFullFirst` 申请；
  `NoFreeList` / `PerPage` / `TreeFit` 的第一页申请大小与基线一致；
- 扩展区不是额外 Page，不进入 `PeakAlloc` 的页数统计；
- `PageFreeList` 只多存一个 `u16 index_slot_`（空槽为 `NONE`），Page 头尺寸不变。

`PageIndex` 结构：

- 59 个尺寸类：`free_max_` / `returned_` ≤ 48 时精确分类，49..=32768 按 2 的幂分段；
- 每个类一条页链表，节点是固定 256 槽的数组：`pages_[slot]` + `links_[slot]`
  （低 16 位前驱槽、高 16 位后继槽），约 3.2 KiB；
- `nonempty_: u64` 位图，用 `trailing_zeros` / `leading_zeros` 找最近非空类；
- 槽位耗尽时置 `overflow_`，新页不进入索引；分配路径回退到一次线性扫描，正确性不变。

### 2.2 页选择

- `MostFullFirst`：键为 `returned_`（空闲 cell 数），从「能容纳请求的最小类」向上找；
  同一类内取 `returned_` 最小的候选页。满页（`free_head_ == 0`）不在索引中。
- `LeastFullFirst`：同一索引，从最大类向下找，同类取 `returned_` 最大者。
- `SegregatedFit`：键为 `free_max_`（最大空闲 span），从「能容纳请求的最小类」向上找，
  同一类内取 `returned_` 最小者，尽量把空闲集中到更满的页。

`needed_span_(layout) = ceil(align/PTR) + ceil(size/PTR)` 是「任何 span ≥ 它的块都
必然放得下」的安全上界；页级 `free_max_ >= needed_span_` 即可 O(1) 判断页是否可候选。

### 2.3 块级：span 有序空闲链（连续尺寸类）

没有在 Page 头里塞固定的块级类数组（空间不够），而是把页内空闲链按 **span 升序**
排列：

- 分配：从链头向后走，第一个 span ≥ need 的块就是精确 best-fit；
- 插入：按 span 找到位置后双向链接；
- 摘链：64 位平台 O(1)（块头保留字节存前驱），32 位平台线性查找前驱并重扫最大 span。

`BlockHeader` 在 64 位平台利用原来的 4 字节保留区保存：

- `prev_cell_`：物理前驱块头（`0` 表示无，`PREV_UNKNOWN` 表示 bump 块未记录）；
- `free_prev_`：空闲链前驱。

bump 分配时用 `PageFreeList.bump_prev_` 记录上一个 bump 块头，新块直接写入
`prev_cell_`；从空闲块 carve 时复制该空闲块的 `prev_cell_`，剩余块的前驱是新块头。
32 位平台没有保留字节：`prev_header_locked_` 从 `base_` 沿块链扫描，空闲链退化为
单链表（摘链线性），功能正确、常数更大。

### 2.4 相邻空闲块合并

`release_free_list_locked_` 在页锁内：

1. 校验块头、span 与 `returned_`；
2. 后继合并：`next_free_` 处若已 `FREE_BIT`，从空闲链摘除并吞并；
3. 前驱合并：物理前驱若空闲且 `prev.next_free_ == 本块头`，摘除前驱并前移起点；
   合并后若后面还有块，把它的 `prev_cell_` 更新为新的合并块头（否则它会指向已变成
   内部块的旧头，未来释放时误判前驱）；
4. 若合并块延伸到 bump 高水位，把 `bump_prev_` 更新为合并块头（`bump_prev_` 必须始终
   是物理最后一块的头）；若 `returned_ == used_`，整页重置（清空空闲链、bump_prev、
   returned/used）；
5. 否则写合并后的块头，按 span 插入空闲链；`returned_` 只增加本次释放块的 span。

不变量：

- **locator**：合并只改块头/块尾与空闲链，不移动任何活跃块的用户数据或 locator；
  `locate_block_` 仍从用户指针前一个 cell 反推块头；
- **物理块链**：合并后的块 `next_free_` 直接跳到后继的末尾，被吞并的块头成为内部
  字节，不再被 `scan_chain_` 访问；
- **空闲链**：节点一定是 `FREE_BIT` 且 order 匹配的块头；64 位链按 span 升序，前驱/
  后继一致；`free_max_` 等于链尾 span；`returned_` 等于物理链中所有 FREE 块 span 之和。
- `scan_chain_with_mode_` 在 free-list 模式下额外调用 `scan_free_chain_locked_`，
  在析构与测试中校验上述不变量。

`TreeFit` 模式不合并（树索引不感知合并），`NoFreeList` 也不合并。

### 2.5 bump 空隙回填（峰值页数的关键）

页级索引策略在 tail 页放不下、即将开新页时，从 tail 向前扫描旧页，尝试在旧页
`used_ < cells_` 的 bump 空隙里放下当前请求。它不触碰空闲链/页级索引，只复用
「之前因大请求而留下的小空隙」。

`fragmentation` 的前 400 次分配发生在任何释放之前，纯 bump 需要 139 页；回填后
降到 125 页，这是「合并后峰值页数 <139」的主要来源。合并则保证释放后的页能更快
被复用，重新分配后页数不回升。

该优化只对页级索引模式启用；`NoFreeList` 保持原路径，避免额外扫描与 zero-cost
回归。

### 2.6 锁序与并发

- `NoFreeList` / `TreeFit`：普通释放只拿页锁（与基线一致）；
- `PerPage`（自定义策略默认）：普通释放只拿页锁，合并/入链都在页锁内；
- 页级索引模式：释放需要「链表锁 → 页锁」——索引一致性要求索引更新与页内空闲
  元数据变更在同一链表锁临界区内完成；
- 分配路径持有链表锁时只对页锁 `try_lock`，失败则释放链表锁后重试；释放路径在
  持有链表锁时阻塞拿页锁，但页锁持有者不会反过来等待链表锁，因此无 ABBA 死锁；
- 整页空掉后释放两把锁，再调用 `cleanup_empty_page_`；清理会重新取锁并复核空页
  状态，期间页若被复用则直接返回。

## 3. 公开 API 变更

- 新增公开类型 `SegregatedFit`（`FreeListStrategy` 实现）；这是上一轮已确认的内置
  策略集合之一，无新增依赖。
- `FreeListStrategy::MODE` 仍是 `#[doc(hidden)]` 内部细节，新增取值 3/4/5；自定义
  策略保持默认 1（`PerPage` 旧路径）。
- `BumpListAlloc<S, A>` 签名不变，`NoFreeList` 默认、zero-cost 不变。

## 4. 验证

- `cargo test --all-features`：全部通过（含新增 10 个集成测试、4 个 `PageIndex` 单元
  测试、`needed_span_` 上界测试）；
- `cargo test`（默认特性）：全部通过；
- `cargo clippy --all-targets --all-features -- -D warnings`：干净；
- `cargo fmt --check`：干净；
- Miri：
  - `MIRIFLAGS="-Zmiri-strict-provenance" cargo miri test --lib`：35 passed；
  - `... --test free_list_`：15 passed（不含 `tree_index` 的 2 个 TreeFit 测试；索引
    溢出压力测试在 Miri 下跳过，逻辑由 `page_index_` 单元测试覆盖）；
  - `... --test concurrency_`：3 passed。
- 索引溢出压力测试（非 Miri）：11,000 个 16B 块、超过 256 页，释放每页约一个块后
  再分配，页数不持续增长。

## 5. 基准与验收

见 [`BENCHMARKS.md`](../BENCHMARKS.md) §3.3。关键数字：

| 指标 | 基线 | 新实现 | 目标 |
| --- | ---: | ---: | ---: |
| MostFullFirst churn | 220.1 µs | 102.0 µs | ≤154 |
| MostFullFirst fragmentation | 960.2 µs | 326.8 µs | ≤480 |
| SegregatedFit fragmentation | — | 322.8 µs | ≤400 |
| SegregatedFit fragmentation 峰值 | — | 125 页 | ≤139 |
| fragmentation 峰值（合并后） | 139 | 125 | <139 |
| churn / recommend 峰值 | 13 / 7 | 13 / 7 | 不劣化 |

## 6. 已知限制与后续

1. **索引扩展区内存**：约 3.2 KiB/arena，对 P1K 小页 arena 是明显开销。可选后续：
   按页大小缩放容量、提供编译期容量参数、或溢出时把未索引页批量回填索引。
2. **索引容量 256 页**：超过后回退线性扫描；`fragmentation`（125 页）与 `churn`
   （13 页）远低于上限，但超大 arena 需要关注。
3. **块级是「连续尺寸类」而非固定类数组**：受 Page 头空间限制，用 span 有序链实现；
   若未来 Page 头可扩展，可换成固定类头 + 位图，进一步减少大尺寸类的链长。
4. **32 位平台**：无块头保留字节，前驱合并与空闲链摘除退化为线性扫描；功能正确，
   常数更大，未做 32 位基准。
5. **并发**：页级索引模式的释放需要链表锁，可能成为多线程争用点；本轮未做多线程
   基准（P3 的原子页状态 / 编译期分发未实施）。
6. **TreeFit 未受益**：仍是 B 树 + 无合并，碎片负载 437.4 µs，已慢于新策略；后续
   可按 P2 做批量入树 / provenance / 惰性重建，或直接标记为对照实验。
7. **NoFreeList 的基准差异**：`strategies` 的 bump 45.5 vs 原始记录 42.6 µs，但在
   同机复测基线为 42.5–44.6 µs、`small_alloc` 77.0 vs 76.7 ns/op，判定为测量噪声；
   关闭路径没有新增写或堆分配。

## 7. 改动文件

- `src/page_index_.rs`（新增）：尺寸类映射、`PageIndex` 槽位表、位图；
- `src/free_list_.rs`：`SegregatedFit`、索引模式、`uses_free_chain` / `indexed`；
- `src/page_.rs`：`BlockHeader` 前驱/空闲链前驱、`PageFreeList` 字段、span 有序链、
  合并、`scan_free_chain_locked_`、`needed_span_`；
- `src/alloc_.rs`：页级索引选页/分配/释放、溢出兜底、bump 空隙回填、zero-cost 快路径；
- `src/init_page_.rs`：第一页扩展区的申请/初始化/归还；
- `src/lib.rs`、`src/big_page_.rs`：导出与初始化签名；
- `tests/free_list_.rs`、`benches/strategies.rs`、`BENCHMARKS.md`、`README.md`。
