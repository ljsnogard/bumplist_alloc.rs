# 下一会话提示词（复制到新会话使用）

> 说明：本文件是给「下一个会话」的自包含任务提示词。下一会话可直接从下面 ``` 代码块
> 开始执行；也可复制到 DSH 新会话的输入框。

```text
# 任务：为 bumplist_alloc 添加 SegregatedFit 等策略，并按优化计划验证效果

## 背景与位置
- 仓库：/root/projects/me.noli/old-cantare/bumplist_alloc.rs（git 仓库，当前分支 exp/free-list-tree-index）。
- 同目录有 AGENTS.md，务必先读并遵守：公开 API 变更先讨论；测试函数用中英双语 /// 注释；
  改代码前先 git status；临时文件放 ./.tmp；所有 unsafe 需安全论证；不擅自对全仓库 cargo fmt。
- 先读以下文档（了解现状与目标）：
  - dev-notes/free-list-20261130-1936.md（free-list 设计、已确认决策）
  - dev-notes/tree-index-20261130-2120.md（TreeFit 实验与已知限制）
  - dev-notes/optimize-plan-20261130-2200.md（本轮优化计划，P0-P3）
  - BENCHMARKS.md（当前基线数据）
- 已实现策略：NoFreeList（默认、zero-cost）、MostFullFirst、LeastFullFirst、TreeFit（仅 tree_index 特性）。
- 关键 API：BumpListAlloc<S = NoFreeList, A = Global>；用 BumpListAlloc::with_strategy::<S, _>(alloc, page_size)
  选择策略；free_list_enabled() 查询；TreeFit 依赖 bplus_tree_cmp，只能通过 tree_index 特性启用。

## 任务（按优先级）
1) 实现 SegregatedFit（必做）：页级 + 块级尺寸类空闲索引，选页/选块接近 O(1)。
   - 优先新增独立策略类型（如 SegregatedFit），复用现有 FreeListMode 机制或增加模式；
   - 若新增公开 API 或依赖，先说明理由再实施（AGENTS.md 纪律 1）。
2) 落地 dev-notes/optimize-plan-20261130-2200.md 的 P0/P1：
   - P0：PageFreeList 增 free_max_ / free_count_；Core 增页级尺寸类索引；满页移出扫描集。
   - P1：页内块尺寸类 + 相邻空闲块合并（重点：合并不得破坏 locator 与 scan_chain_ 不变量）。
3) 可选（按时间）：TlsfFit、FirstFit、WorstFit、FullPageList 等对照策略。
4) 补测试（中英双语 /// 注释）：复用、拆分、合并、尺寸类边界、空页回收、并发（若加）。
5) 复跑基准并更新 BENCHMARKS.md：
   - cargo bench --features tree_index --bench strategies
   - 对照 optimize-plan §5 验收指标逐项给出前后对比。

## 基线（来自 BENCHMARKS.md）
- MostFullFirst：churn 220.1 µs；fragmentation 960.2 µs；fragmentation 峰值页数 139。
- NoFreeList：bump 42.6 µs / 13 页；必须零回归。
- 验收目标：MostFullFirst churn ≤154 µs、fragmentation ≤480 µs；SegregatedFit fragmentation ≤400 µs
  且峰值页数 ≤139；合并后 fragmentation 峰值页数 <139；churn/recommend 峰值页数不劣化。

## 约束
- 默认构建零回归、零额外依赖；TreeFit 仍由 tree_index 门控。
- 每阶段先 cargo test --all-features、cargo clippy --all-targets --all-features、cargo fmt --check；
  非 tree 部分尽量跑 Miri（MIRIFLAGS="-Zmiri-strict-provenance"）。
- 先在新分支实施（如 feat/segmented-fit），exp/free-list-tree-index 作为回退点；不通过不合并。

## 交付
- 代码（新策略 + 优化）、测试、更新的 BENCHMARKS.md、必要的 dev-notes 更新。
- 最终报告：实现了什么、基准前后对比（耗时/峰值页数）、与验收指标的差距、剩余风险与后续建议。
```
