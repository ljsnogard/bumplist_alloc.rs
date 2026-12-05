//! `BumpListAllocRef` 受信任句柄的集成测试。
//!
//! 覆盖 `&BumpListAlloc` / `Arc<BumpListAlloc>` / `Rc<BumpListAlloc>` 三种句柄作为
//! `Vec` 与 `BTreeMap` 的 allocator：`new_in` 建容器、写入、克隆、析构都正常；同时
//! 编译期断言它们（以及包装类型）满足 `AllocatorClone` 与 `TrStableCloneHandle`。
//!
//! Integration tests for the trusted `BumpListAllocRef` handles.

#![feature(allocator_ext, btreemap_alloc)]

use std::{
    alloc::{AllocatorClone, Global},
    collections::BTreeMap,
    rc::Rc,
    sync::Arc,
    vec::Vec,
};

use bumplist_alloc::{BumpListAlloc, BumpListAllocRef, NoFreeList, PageSize, TrStableCloneHandle};

type BorrowedHandle<'a> = BumpListAllocRef<&'a BumpListAlloc>;
type ArcHandle = BumpListAllocRef<Arc<BumpListAlloc>>;
type RcHandle = BumpListAllocRef<Rc<BumpListAlloc>>;

/// 测试目标：三种受信任句柄都满足 `TrStableCloneHandle`，且由它们构造的包装满足
/// `AllocatorClone`；std 也为 `&BumpListAlloc` / `Arc` / `Rc` 提供 `AllocatorClone`。
/// Test goal: all three trusted handles implement `TrStableCloneHandle`, the wrappers
/// built from them implement `AllocatorClone`, and std already provides
/// `AllocatorClone` for `&BumpListAlloc` / `Arc` / `Rc`.
///
/// - 手段 / Means: 用 `assert_allocator_clone_::<T>()` / `assert_stable_::<D>()` 做纯
///   编译期断言；测试体本身没有运行时逻辑。
/// - 判定 / Verdict: 编译通过即说明三种句柄的 `AllocatorClone` 约束成立；若收窄
///   `AllocatorClone` 的 bound 写错（例如漏掉某个句柄的 impl），本测试会直接编译失败。
#[test]
fn trusted_handles_satisfy_allocator_clone_() {
    fn assert_allocator_clone_<T: AllocatorClone>() {}
    fn assert_stable_<D: TrStableCloneHandle<NoFreeList, Global>>() {}

    // 受信任句柄本身。
    assert_stable_::<&BumpListAlloc>();
    assert_stable_::<Arc<BumpListAlloc>>();
    assert_stable_::<Rc<BumpListAlloc>>();

    // 由受信任句柄构造的包装。
    assert_allocator_clone_::<BumpListAllocRef<&BumpListAlloc>>();
    assert_allocator_clone_::<BumpListAllocRef<Arc<BumpListAlloc>>>();
    assert_allocator_clone_::<BumpListAllocRef<Rc<BumpListAlloc>>>();

    // `BumpListAlloc` 自身的 impl 保留；`&` / `Arc` / `Rc` 由 core / std 提供。
    assert_allocator_clone_::<BumpListAlloc>();
    assert_allocator_clone_::<&BumpListAlloc>();
    assert_allocator_clone_::<Arc<BumpListAlloc>>();
    assert_allocator_clone_::<Rc<BumpListAlloc>>();
}

/// 测试目标：`BumpListAllocRef<&BumpListAlloc>` 可以作为 `Vec` 与 `BTreeMap` 的
/// allocator，且 `BTreeMap::clone` 依赖的 `AllocatorClone` 语义正确。
/// Test goal: `BumpListAllocRef<&BumpListAlloc>` works as the allocator of both `Vec`
/// and `BTreeMap`, including the `AllocatorClone` semantics used by `BTreeMap::clone`.
///
/// - 手段 / Means: 借用句柄构造 `Vec` 与 `BTreeMap`，写入数据后克隆 `BTreeMap`，
///   再依次析构原 map、克隆 map 与容器。
/// - 判定 / Verdict: 克隆前后的键值完全一致；drop 原 map 后 clone 仍可读；所有容器
///   析构后 arena 正常归还（无 panic / 无泄漏告警以外的异常）。
#[test]
fn borrowed_handle_supports_vec_and_btreemap_() {
    let bump = BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持");
    let handle: BorrowedHandle<'_> = BumpListAllocRef::new(&bump);

    let mut values: Vec<u32, BorrowedHandle<'_>> = Vec::new_in(handle.clone());
    values.extend_from_slice(&[1, 2, 3]);
    assert_eq!(&values[..], &[1, 2, 3]);

    let mut map: BTreeMap<u32, u32, BorrowedHandle<'_>> = BTreeMap::new_in(handle);
    map.insert(1, 10);
    map.insert(2, 20);

    let copy = map.clone();
    assert_eq!(copy.get(&1), Some(&10));
    assert_eq!(copy.get(&2), Some(&20));

    drop(map);
    assert_eq!(copy.get(&1), Some(&10));
    drop(copy);
    drop(values);
}

/// 测试目标：`BumpListAllocRef<Arc<BumpListAlloc>>` 可以作为 `Vec` 与 `BTreeMap`
/// 的 allocator，克隆句柄仍共享同一 arena。
/// Test goal: `BumpListAllocRef<Arc<BumpListAlloc>>` works as the allocator of `Vec`
/// and `BTreeMap`, and cloned handles still share the same arena.
///
/// - 手段 / Means: 用 `Arc<BumpListAlloc>` 构造句柄，克隆句柄后分别创建 `Vec` 与
///   `BTreeMap`，写入并克隆 map。
/// - 判定 / Verdict: 数据一致；drop 较早的句柄不影响仍存活的容器。
#[test]
fn arc_handle_supports_vec_and_btreemap_() {
    let arena = Arc::new(BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持"));
    let handle: ArcHandle = BumpListAllocRef::new(arena);

    let mut values: Vec<u32, ArcHandle> = Vec::new_in(handle.clone());
    values.extend_from_slice(&[4, 5, 6]);
    assert_eq!(&values[..], &[4, 5, 6]);

    let mut map: BTreeMap<u32, u32, ArcHandle> = BTreeMap::new_in(handle.clone());
    map.insert(3, 30);
    let copy = map.clone();
    assert_eq!(copy.get(&3), Some(&30));

    drop(handle);
    drop(map);
    assert_eq!(copy.get(&3), Some(&30));
    drop(copy);
    drop(values);
}

/// 测试目标：`BumpListAllocRef<Rc<BumpListAlloc>>` 可以作为 `Vec` 与 `BTreeMap`
/// 的 allocator，克隆句柄仍共享同一 arena。
/// Test goal: `BumpListAllocRef<Rc<BumpListAlloc>>` works as the allocator of `Vec`
/// and `BTreeMap`, and cloned handles still share the same arena.
///
/// - 手段 / Means: 用 `Rc<BumpListAlloc>` 构造句柄，克隆句柄后创建 `Vec` 与
///   `BTreeMap`，写入并克隆 map。
/// - 判定 / Verdict: 数据一致；drop 较早的句柄不影响仍存活的容器。
#[test]
fn rc_handle_supports_vec_and_btreemap_() {
    let arena = Rc::new(BumpListAlloc::new(PageSize::P4K).expect("4 KiB 页应当受支持"));
    let handle: RcHandle = BumpListAllocRef::new(arena);

    let mut values: Vec<u32, RcHandle> = Vec::new_in(handle.clone());
    values.extend_from_slice(&[7, 8, 9]);
    assert_eq!(&values[..], &[7, 8, 9]);

    let mut map: BTreeMap<u32, u32, RcHandle> = BTreeMap::new_in(handle.clone());
    map.insert(4, 40);
    let copy = map.clone();
    assert_eq!(copy.get(&4), Some(&40));

    drop(handle);
    drop(map);
    assert_eq!(copy.get(&4), Some(&40));
    drop(copy);
    drop(values);
}
