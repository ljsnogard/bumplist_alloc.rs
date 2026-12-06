# bumplist-alloc 策略对比基准报告

- 状态：**持续记录**（2026-12-01 第三版：加入 bumpalo 纯 bump 基线对比）
- 对应实现：`feat/segmented-fit` 分支（基线：`exp/free-list-tree-index` @ `e13e221`）；
  `TreeFit` 需开启 `tree_index` 特性
- 运行环境：本机 x86_64 Linux，`cargo bench`（release/bench profile），页大小 `PageSize::P1K`
- 测量波动：同一二进制重复运行约 5%；下文的“基线复测”与“新实现”均在相近时间窗口内完成

本文对比 `bumplist-alloc` 的五种分配策略在同一组工作负载下的**操作耗时**与**峰值页数**。
基准代码见 [`benches/strategies.rs`](benches/strategies.rs)（手动 harness，输出 markdown
表格）；实现说明见 [`dev-notes/segregated-fit-20261130-2247.md`](dev-notes/segregated-fit-20261130-2247.md)。

## 0. 结论速览

| 策略 | 定位 | 峰值页数 | 操作耗时 | 开 free-list | 额外依赖 |
| --- | --- | --- | --- | --- | --- |
| `NoFreeList`（默认） | 纯 bump，关闭路径 zero-cost | 最高 | **最低** | 否 | 无 |
| `MostFullFirst` | 页级 `returned_` 尺寸类（最满页优先）+ 合并 | **最低**（推荐） | 低（碎片负载 327 µs） | 是 | 无 |
| `SegregatedFit` | 页级 `free_max_` 尺寸类 + span 有序空闲链 | **最低** | **碎片负载最快**（323 µs） | 是 | 无 |
| `LeastFullFirst` | 最空页优先（对照） | 略高于最满页 | 中 | 是 | 无 |
| `TreeFit`（`tree_index`） | B 树 O(log n) best-fit，未加合并/页索引 | 低 | 中（碎片 437 µs） | 是 | `bplus_tree_cmp` |

一句话建议：**内存敏感、有中途释放 → `MostFullFirst` 或 `SegregatedFit`；
碎片化且页/空闲块很多、想优先压低查找耗时 → `SegregatedFit`；对象活到 arena 析构 →
保持默认 `NoFreeList`；需要 B 树索引对照 → `TreeFit`（`tree_index`）。**

## 1. 基准方法

- **工作负载固定**：每个场景对同一份负载（固定种子）分别跑各策略；每轮新建 arena。
- **操作耗时**：`ROUNDS = 5` 取最优的整段耗时（µs），并换算 ns/op；用 `Global` 作为
  backing，避免计数开销污染计时。
- **峰值页数**：用一个计数分配器（`PeakAlloc`）记录 `allocs - deallocs` 的最大值，即工作
  负载期间的峰值 Page 数（近似峰值内存 = 峰值页数 × 1 KiB）。
- 页级索引策略在**第一页 backing 的尾部**申请约 3 KiB 的 `PageIndex` 扩展区；扩展区属于
  同一次第一页申请，不是额外 Page，因此不计入峰值页数，也不占用任何页的可分配 cell。
- 每次运行会包含 arena 构造（申请 root 页）与析构（归还全部页）开销；对同一场景各策略
  一致，因此可直接横向比较。

> 复现：`cargo bench --features tree_index --bench strategies`（去掉 `--features tree_index`
> 则只跑前四种策略、不引入额外依赖）。

## 2. 场景设计（参考常见分配器基准）

场景参考了 mimalloc / malloc-bench / rpmalloc 等通用分配器基准套件的经典工作负载，并针对
单线程 arena 做了简化：

| 场景 | 描述 | 参考 |
| --- | --- | --- |
| `bump` | 连续分配 512×16B 后全部释放 | phase 分配 / bump 吞吐 |
| `alloc_test` | 512 个小对象（8/16/24/32/48/64B 循环）全分配后全释放 | mimalloc-bench `alloc-test` |
| `churn` | 分配 512×16B，释放偶数下标，再分配 256 | 稳态复用 |
| `recommend` | 维持 256 live，512 轮「释放随机一个 + 分配一个」 | jemalloc `recommend-like`：短生命周期、高翻动率、稳态 |
| `fragmentation` | 400 个混合尺寸（8–512B），随机释放约 1/3，再分配 133 | 碎片压力 / sh6bench 风格 |
| `pinned` | 4 个 400B 长命对象 + 200 个 16B 短命对象 churn | 少量长命 + 大量短命（最满页优先的关键场景） |

参考来源：

- [malloc-bench / mimalloc-bench 工具集](https://atomgit.com/boostkit/malloc-bench)：涵盖
  `cfrac` / `espresso` / `barnes` / `lean` / `larson` / `alloc-test` / `cscratch` /
  `recommend-like` 等。
- [rpmalloc BENCHMARKS](https://raw.gitcode.com/gh_mirrors/rp/rpmalloc/raw/develop/BENCHMARKS.md)：
  `larson` / `rptest` / `xmalloc-test` / `alloc-test` / `sh6bench` 等。
- [microsoft/mimalloc README](https://github.com/microsoft/mimalloc/tree/8fd1184272fdf5c93f4776a36086911b55fb315e)：
  `larson`、`sh6bench`、`xmalloc-test`（producer-consumer）等场景说明。
- Hoard / Sareen 论文（`sh8bench`、`cache-scratch` 的峰值 RSS 观测）：
  <https://www.steveblackburn.org/pubs/theses/sareen-2021.pdf>。

## 3. 结果

### 3.1 操作耗时（µs，best of 5，越小越好）

| 场景 | NoFreeList | MostFullFirst | LeastFullFirst | SegregatedFit | TreeFit |
| --- | ---: | ---: | ---: | ---: | ---: |
| bump | **44.9** | 95.0 | 95.8 | 90.7 | 167.1 |
| alloc_test | **50.1** | 110.2 | 105.4 | 103.2 | 189.9 |
| churn | **52.1** | **102.0** | 131.4 | 123.8 | 209.0 |
| recommend | **68.4** | 120.0 | 119.6 | 119.6 | 172.7 |
| fragmentation | **78.2** | 326.8 | 356.4 | **322.8** | 437.4 |
| pinned | **35.7** | 56.8 | 56.5 | 56.6 | 78.3 |

### 3.2 峰值页数（越小越省内存）

| 场景 | NoFreeList | MostFullFirst | LeastFullFirst | SegregatedFit | TreeFit |
| --- | ---: | ---: | ---: | ---: | ---: |
| bump | 13 | 13 | 13 | 13 | 13 |
| alloc_test | 22 | 22 | 22 | 22 | 22 |
| churn | 19 | **13** | **13** | **13** | **13** |
| recommend | 19 | **7** | **7** | **7** | **7** |
| fragmentation | 167 | **125** | 130 | **125** | 139 |
| pinned | 12 | **7** | **7** | **7** | **7** |

### 3.3 与优化计划 §5 验收指标对照

“基线”取 `exp/free-list-tree-index` 的 `BENCHMARKS.md` 原始数据；括号内为本机在相近时间
窗口复测的 `feat/segmented-fit` 实现结果（重复运行波动约 5%）。

| 指标 | 基线 | 目标 | 新实现 | 结论 |
| --- | ---: | ---: | ---: | --- |
| `NoFreeList` bump 耗时 / 页数 | 42.6 µs / 13 | 零回归 | 44.9 µs / 13（基线复测 42.5–44.6） | 页数不变；耗时在测量噪声内；`small_alloc` 77.0 vs 基线 76.7 ns/op |
| `MostFullFirst` churn 耗时 | 220.1 µs | ≤ 154 µs | **102.0 µs** | ✅（-54%） |
| `MostFullFirst` fragmentation 耗时 | 960.2 µs | ≤ 480 µs | **326.8 µs** | ✅（-66%） |
| `SegregatedFit` fragmentation 耗时 | — | ≤ 400 µs | **322.8 µs** | ✅（复跑 323–353） |
| `SegregatedFit` fragmentation 峰值页数 | — | ≤ 139 | **125** | ✅ |
| `fragmentation` 峰值页数（合并后） | 139 | < 139 | **125** | ✅ |
| `churn` / `recommend` 峰值页数 | 13 / 7 | 不劣化 | **13 / 7** | ✅ |
| 测试 / 静态检查 | 全绿 | 全绿 | 全绿（含 Miri 非 tree 部分） | ✅ |

### 3.4 与 bumpalo 的纯 bump 基线对比

同一份「512×16B、只分配、最后整体释放（无 dealloc）」负载，对比本 crate 的纯 bump
路径与 [bumpalo](https://crates.io/crates/bumpalo)（3.20.4）：

| 分配器 | 分配耗时 (µs) | 峰值内存 (KB) |
| --- | ---: | ---: |
| bumplist `NoFreeList`（P1K） | 26.8 | 13.0 |
| bumpalo（default chunk） | **2.9** | 15.2 |
| bumpalo（`with_capacity(1024)`） | **2.6** | 13.8 |

结论：

- **纯分配吞吐**：bumpalo 约 **9–10×** 快于本 crate 的 `NoFreeList`（2.9 µs vs 26.8 µs）。
  差距主要来自本 crate 每次分配都要走 `list lock → try_lock 页锁 → 释放` 的原子协议
  （约 4 次原子操作），而 bumpalo 是单线程 `!Sync`、无锁的 bump；这不是算法差异，而是
  **线程安全的价格**。
- **峰值内存**：两者相当（13.0 vs 13.8/15.2 KB）；bumpalo 默认 chunk 因指数扩容略多。
- 这是**纯 bump 基线**：bumpalo 不支持单块回收/复用（只有 `reset` 整体重置），因此无法
  参与 `churn` / `recommend` / `fragmentation` 等需要中途复用的场景；本 crate 的 free-list
  策略在这些场景的价值见 §3.1 / §3.2。

## 4. 分析

1. **页选择从 O(页数) 降到近 O(1)**：`MostFullFirst` / `SegregatedFit` 分别以
   `returned_` / `free_max_` 为键，用 59 个尺寸类（≤48 精确，其余按 2 的幂分段）与 64 位
   非空位图定位候选类；满页（`free_head_ == 0`）不进入索引。`fragmentation` 的
   `MostFullFirst` 从 960 µs 降到 327 µs（约 2.8×），`SegregatedFit` 322.8 µs 达到
   ≤400 µs 目标。
2. **块选择 + 合并**：页内空闲链按 span 升序排列，`next_free_` 之后的第一个可容纳块就是
   best-fit；64 位平台用块头保留字节保存空闲链前驱，摘链/合并 O(1)。释放时先与后继、
   再与前驱合并（32 位平台前驱退化为块链扫描），把相邻空洞合成更大的块。诊断负载中
   释放 1/3 后页数从 139 降到 120，重新分配后为 122；最终 `fragmentation` 峰值 125。
3. **bump 空隙回填**：页级索引策略在 tail 放不下时，从 tail 向前扫描旧页，把「之前因
   大请求而留下的、仍能放下当前小请求」的 bump 空隙利用起来。`fragmentation` 的前 400
   次分配（尚未发生释放）因此从 139 页降到 125 页——这是峰值页数 <139 的主要来源；
   合并则保证释放后的页能更快被复用、不再回升。
4. **索引扩展区与溢出**：`PageIndex` 固定 256 个槽位，放在第一页 backing 尾部（约
   3.2 KiB），不改变页容量、不增加峰值页数。槽位耗尽后新页不进入索引，分配路径回退到
   线性扫描；`fragmentation`（125 页）与 `churn`（13 页）都远低于上限，未触发退化。
5. **`NoFreeList` 保持 zero-cost**：关闭路径使用 `const TRACK: bool = false` 的单态化
   bump 实现与独立的 plain release 快路径，不写物理前驱、不碰空闲链/索引；
   `small_alloc` 微基准 77.0 vs 基线 76.7 ns/op，差异在噪声内。
6. **`LeastFullFirst` 对照**：与 `MostFullFirst` 共用索引机制但反向选类，`churn` 131.4 µs、
   `fragmentation` 356.4 µs / 130 页，均差于最满页优先，验证了「把空闲集中到少数页」
   对峰值页数的方向性作用。
7. **`TreeFit` 未做针对性优化**：仍走 B 树索引、无合并/页级索引，`fragmentation`
   437.4 µs、139 页（基线复测 389–427 µs；本轮块头前驱写入与释放分支可能带来少量
   开销）；在本轮改造后已不是碎片负载的最快策略，保留为实验性对照，后续可按 P2
   做批量入树 / provenance / 惰性重建。
8. **纯 bump 仍有 ~9× 差距（与 bumpalo）**：§3.4 显示纯分配路径的主要成本是每分配的
   原子锁协议（list lock + page lock），而非 bump 指针推进本身。可行的优化方向：
   - 单线程 / 独占语境的免锁快路径（缓存 tail 页与 bump 游标，或提供一个 `!Sync` 专用
     变体）；
   - 把「尝试 tail 分配」的锁交互进一步压缩（例如每个句柄缓存当前 bump 页，减少 list
     lock 获取）；
   - 仅对真正并发的路径保留页锁/原子。
   这属于 P3 的细化，下一轮可评估。

## 5. 使用建议

| 如果你的场景是… | 建议 | 理由 |
| --- | --- | --- |
| 对象生存期与 arena 一致（请求级 / 阶段级，批量释放） | **`NoFreeList`（默认）** | 无中途复用需求，关闭路径零额外写、最快、最省心 |
| 内存敏感、有一定翻动率（服务端短生命周期对象） | **`MostFullFirst`** | 峰值页数最低（`recommend` 19→7、`fragmentation` 167→125），耗时已从线性扫描降到索引选页 |
| 碎片化严重、空闲块/页很多，优先在意查找耗时 | **`SegregatedFit`** | `free_max_` 尺寸类 + best-fit 有序链，碎片负载 322.8 µs，略快于 `MostFullFirst` |
| 只想验证「最满页优先」的方向 | 用 `LeastFullFirst` 作对照 | 与 `MostFullFirst` 相反的页级策略 |
| 需要 B 树索引对照 / 已开启 `tree_index` | `TreeFit` | O(log n) best-fit；当前未合并、未加页索引，碎片负载慢于新策略 |
| 需要自定义策略 | 实现 `FreeListStrategy`（`ENABLED` / `prefer_page` / `prefer_block`） | 通过 `with_strategy::<S, _>` 接入；默认走 `PerPage` 路径 |

补充：

- `TreeFit` 依赖 `bplus_tree_cmp`，**默认不编译**；需 `--features tree_index`，且 `TreeFit`
  类型也仅在该特性下导出。它当前是实验性策略（provenance / 并发重建索引仍有已知限制，
  见 [`dev-notes/tree-index-20261130-2120.md`](dev-notes/tree-index-20261130-2120.md)）。
- 页级索引模式会为第一页多申请约 3.2 KiB 扩展区；对 P1K 这种小页 arena 是明显的内存
  开销，对 P4K 及以上可忽略。若后续需要，可把索引容量做成可配置或按页大小缩放。
- **纯 bump 与 bumpalo 对比**：本 crate 是 `Send + Sync` 线程安全实现，纯分配比无锁的
  bumpalo 慢约 9–10×（§3.4）；这属于并发安全的代价，单线程场景可关注后续免锁快路径。
- 本基准只覆盖单线程；多线程下的锁竞争（page lock / list lock）是另一维度，后续可补充
  `larson` / `xmalloc-test` 风格的并发场景。

## 6. 复现与扩展

```bash
# 全五种策略（需要 tree_index 特性与 bplus_tree_cmp 本地依赖）
cargo bench --features tree_index --bench strategies

# 前四种策略（默认构建，无额外依赖）；末尾也会输出 bumpalo 纯 bump 基线对比
cargo bench --bench strategies

# criterion 微基准（bump / churn，含 ns/op 置信区间）
cargo bench --features tree_index --bench free_list

# 默认策略的小页分配 / 回收微基准（zero-cost 对照）
cargo bench --bench small_alloc
```

要扩展场景，在 [`benches/strategies.rs`](benches/strategies.rs) 的 `Scenario` 枚举里新增
变体，并在 `run_` 中实现负载；`ops()` 用于 ns/op 归一化。

## 7. BigPage 策略化前后（2026-12-07）

- 基线：`350771011b549219b21edd4ea78cc36f94de88b7`（main head）；
  新实现：分支 `feat/big-page-policy`（`AllocStrategy` + `BigPage`，删除 `big_page`
  Cargo 特性）。
- 方法：同一台机器、`taskset -c 2`、bench profile；每个基准独立进程重复运行，
  去掉一个最好值和一个最差值后记录算术平均 / 中位数。
  - `small_alloc`：15 次运行（每次内部 best-of-5）；
  - `strategies`：21 次运行（每次内部 best-of-5）；
  - 环境：Intel Celeron J3455，4 vCPU；系统负载约 0.3（跑基准时可能升到 2 左右，
    因此同时复测了旧二进制做对照）。

### 7.1 `small_alloc`（ns/op，越小越好）

| 构造 | 平均 | 中位数 | 相对旧默认 |
| --- | ---: | ---: | ---: |
| 旧默认（无大页） | 77.24 | 77.28 | — |
| 旧 `big_page` 特性构建 / 小分配 | 77.58 | 77.49 | +0.44% |
| 新默认（`NoFreeList`，大页关闭） | 78.39 | 78.40 | **+1.49%** |
| 新 `BigPage` 策略 / 未产生大页 | 79.67 | 79.46 | +3.15% |
| 新 `BigPage` 策略 / 一个 live 大页 | 79.54 | 79.51 | +2.98% |

### 7.2 `strategies`（µs，去极值后平均 / 中位数）

| 场景 | 旧 NoFreeList 平均 | 新 NoFreeList 平均 | 新中位数 | 变化 | 峰值页数（旧/新） |
| --- | ---: | ---: | ---: | ---: | ---: |
| `bump` | 45.13 | 45.97 | 46.00 | +1.88% | 13 / 13 |
| `alloc_test` | 49.44 | 50.08 | 50.60 | +1.29% | 22 / 22 |
| `churn` | 56.52 | 56.12 | 56.30 | -0.70% | 19 / 19 |
| `recommend` | 73.66 | 73.93 | 74.70 | +0.36% | 19 / 19 |
| `fragmentation` | 83.84 | 83.96 | 84.60 | +0.14% | 167 / 167 |
| `pinned` | 36.87 | 37.44 | 37.40 | +1.53% | 12 / 12 |

free-list 策略（`MostFullFirst` / `LeastFullFirst` / `SegregatedFit`）的耗时变化在
`-3.05%` ~ `+1.47%` 之间，方向不一致，属于测量噪声；所有场景的峰值页数完全一致。

### 7.3 结论与实现取舍

- **默认路径最差约 +1.5% ~ +1.9%**（`small_alloc` / `strategies` 的 NoFreeList），
  没有出现“严重性能影响”（未达到 5% 阈值）。
- `BigPage` 策略但未产生大页时约 +3%；这是 Core 常驻大页字段 + 页空 tag 检查的
  一次性/冷路径代价，且大页是显式 opt-in。
- 最初按 `align <= PTR` 分支实现 `fits_page_`，基准显示约 3%–4% 回退；最终改为
  无分支的 `needed_span_` 上界判断（`align <= PTR` 时与旧 size-only 等价），把默认
  回退压到约 1.5%。
- 峰值页数在所有 `strategies` 场景中与旧实现完全一致；没有因为 Core +16 字节或
  `fits_page_` 收紧而增加页数。

复现：

```bash
cargo bench --bench small_alloc
cargo bench --bench strategies
```
