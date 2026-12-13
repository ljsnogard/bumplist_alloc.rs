# dev-notes

## 问题跟踪与设计讨论（issue-first，2026-12-06 起）

本项目管理约定与工作区 `old-cantare/AGENTS.md` §0/§11 一致：

- **所有新问题、缺口、待决设计细节**：先在 [GitHub Issues](https://github.com/ljsnogard/bumplist_alloc.rs/issues)
  开 issue，并在 issue 内讨论、定稿；issue 是问题与设计决策的唯一事实来源。
- **dev-notes 只做三件事**：① 本文件维护的 issue 索引；② 本地想法/草稿讨论；
  ③ issue 定稿后的稳定结论摘要（标注 `定稿于 #N`）。
- **不得在本目录内定稿设计决策**；与 issue 或最新代码冲突时，以两者为准。
- 交接提示词只列「必读 dev-note + 必须跟进/关闭的 issue」，不内联易过时的方案细节。

### issue 索引

（新增 issue 时在此登记；关闭的保留编号并标注状态）

- [#1 `BumpListAllocRef<D>` 不应泛型转发 `AllocatorClone`：下游安全 `D::clone` 可使
  std 容器触发 UB](https://github.com/ljsnogard/bumplist_alloc.rs/issues/1) ——
  **已定稿（A2 + D），已在 `feat/stable-clone-handle` 实施**：保留 `BumpListAlloc`
  自身的 `AllocatorClone`；新增 `unsafe trait TrStableCloneHandle`（`&BumpListAlloc` /
  `Arc` / `Rc` 提供 impl）把 `BumpListAllocRef` 的 `AllocatorClone` 收窄为受信任句柄；
  overflow `panic!` 作为唯一理论偏差记录（D1 选 b）；`compile_fail` doctest 防回归。
  提案、Miri 复现与完整契约（C1–C5）见 issue；本地摘要见
  [`clone-refcount-20261119-1955.md`](clone-refcount-20261119-1955.md)。
- [#2 把 `big_page` 从 Cargo 特性改为代码声明的 `BigPage` 策略](https://github.com/ljsnogard/bumplist_alloc.rs/issues/2) ——
  **已实施（2026-12-07，`feat/big-page-policy`）**：`S` 提升为 `AllocStrategy`，`BigPage<P = NoFreeList>` 作为
  组合器；`with_policy` / `with_big_page` 工厂；`BumpListCore` 常驻 `big_`；
  `fits_page_` 收紧为“一定能放进全新普通页”的 span 上界；删除 `big_page` 特性，
  不升版本。本地摘要见
  [`big-page-policy-20261206-2357.md`](big-page-policy-20261206-2357.md)。
- [#5 `feature(stats)`：`BumpListAlloc` 增加页数 / live bytes / 峰值统计](https://github.com/ljsnogard/bumplist_alloc.rs/issues/5) ——
  **已实施（2026-12-13，定稿于 #5）**：新增 `stats` Cargo 特性；`BumpListStats` +
  `BumpListAlloc::stats` / `reset_peak`，并在该特性下扩展 `TrBumpListAlloc`；
  计数落在共享 `BumpListCore`，覆盖普通页 / 大页 / `Allocator::deallocate` /
  `Box::drop` 四条路径；关闭特性时零布局与零热路径开销。口径与验证见
  [`stats-20261213-1130.md`](stats-20261213-1130.md)。
- 关联：`ljsnogard/smux_v1.rs#1`（用 `bumplist_alloc` 取代 `sw-scope`）。

---

本目录存放 `bumplist-alloc` 的设计、技术决策与实验记录。正文以中文为主，
涉及代码标识符时保留原文。

## 文件命名

`[主题]-YYYYMMDD-HHMM.md`，其中日期时间为本地时间，例如：

- `bumplist-20261116-1900.md`

主题尽量短，多个词用短横线分隔。每篇文档应在开头注明状态，例如：设计草案、
待讨论、已确认、已实施、已废弃。

## 写作约定

- 先写背景与约束，再写方案；方案要能回答“为什么不是另一种做法”。
- 多轮讨论后及时把最终结论与因果链补进文档，过时讨论可以删除或压缩。
- 涉及 `unsafe`、生命周期、并发与内存布局的结论，必须写清不变量与安全论证。
