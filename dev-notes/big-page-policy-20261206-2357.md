# BigPage 策略定稿摘要

- 状态：**已实施（2026-12-07，分支 `feat/big-page-policy`）**
- 日期：`2026-12-06 23:57`（2026-12-07 补实施与基准记录）
- 定稿 issue：<https://github.com/ljsnogard/bumplist_alloc.rs/issues/2>

本文只记录 #2 的稳定结论摘要；完整设计、候选方案与验收标准以 issue 为准。

## 为什么

`big_page` 目前是 Cargo 级特性：开启要改 `Cargo.toml`，工作区特性统一会让一个 crate
的开启影响所有使用者，也无法在同一个二进制里按 arena 选择。把它改为与
`FreeListStrategy` 同级的**代码声明策略**后：

- 默认仍然关闭大页；
- 每个 arena 在构造时显式选择；
- 不需要改 `Cargo.toml`；
- 测试与基准不再分两套构建。

## 定稿结论

1. **单策略参数 + 组合器**：`S` 从 `FreeListStrategy` 提升为 `AllocStrategy`；
   现有 free-list 策略通过 blanket impl 自动成为“大页关闭”的策略；
   `BigPage<P = NoFreeList>` 在任意策略 `P` 之上打开大页。
2. **工厂方法**：
   - `new` / `new_in`：默认策略，行为不变；
   - `with_strategy::<S, _>`：free-list 策略（语义不变）；
   - `with_policy::<P>`：通用入口，可传 `BigPage<...>`；
   - `with_big_page`：等价于 `with_policy::<BigPage>`。
3. **默认布局**：`BumpListCore` 常驻 `big_: UnsafeCell<PageList>`。64 位下 Core +16B、
   `InitPage<A>` +2 cell、第一页可分配容量少 16B；`Page` 不加字段，仍复用 owner 的
   `LARGE_BIT`。
4. **分配边界**：`fits_page_` 收紧为「一定能放进一个全新普通页」：
   统一使用 `needed_span_` 上界（`align <= PTR` 时与旧 size-only 判断等价）；
   `root_capacity_limited` 同步改用 `needed_span_`。BigPage 只接管 `!fits_page_`，
   OOM / 内部错误不回退。
5. **Cargo 特性**：删除 `big_page`，不升版本（`0.1.0` 保持）；README / 提交信息明确
   这是 breaking change 及迁移方式。

## 性能结论

`BumpListCore` 非泛型，策略在构造时擦除为 Core 里的布尔配置，因此 zero-cost 靠
**检查位置**而不是单态化：

- 普通分配成功路径、非最后块的释放路径：不增加大页判断；
- 超页分配：只进入原本就失败的 `!fits_page_` 分支；
- 页变空：多一次 `big_page_ && is_large_` 检查，O(1/页)；
- 大页实现保持 `#[cold]`；大页代码常编译，有少量冷代码体积；
- 默认 Core +16B / 第一页 -2 cell 是一次性代价，已由定稿接受。

无法做到绝对零：页空路径始终有一个可预测分支；要消除它只能依赖 Cargo 特性或泛型化
Core，均与“代码声明、不改 Cargo.toml”的目标冲突。

实施后的基准（详见 `BENCHMARKS.md` §7）：

- 默认路径最差约 +1.5% ~ +1.9%（`small_alloc` / `strategies` 的 NoFreeList）；
- `BigPage` 策略但未产生大页约 +3%（Core 常驻字段 + 页空 tag 检查）；
- 峰值页数与旧实现完全一致；
- 初版按 `align` 分支实现 `fits_page_`，基准显示约 3%–4% 回退；最终改为无分支
  `needed_span_`，把默认回退压到约 1.5%。

## 迁移

| 现在 | 迁移后 |
|---|---|
| `cargo build --features big_page` | `BumpListAlloc::with_big_page(...)` |
| 大页 + free-list | `with_policy::<BigPage<...>>(...)` |
| 依赖特性统一开大页 | 每个 arena 构造处显式选择 |

详见 issue #2 的「迁移」「验收标准」「实施拆分」。
