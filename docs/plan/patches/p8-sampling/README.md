# P8 定向取样插桩（`init` 侧，已归档，未合并进主线）

**状态：已归档为证据（2026-11-30）。** 这是诊断装置，不是修复；P8 仍未解。

## 是什么

给 `src/user/init/src/main.rs` 加一组**只在失败时打印**的线程阶段位，用来判
`child-settid` 失败时子线程走到了哪一步：

- `static THREAD_STAGE: [AtomicU32; THREAD_COUNT]`，位定义
  bit0 = 进了 `thread_body`、bit1 = 已报到并 `futex_wake`、bit2 = 等待返回 true、
  bit3 = 等待返回 false、bit4 = 即将从 body 返回；
- `thread_body` 内四处 `fetch_or`；
- `append_hex()` + `thread_diag_dump()`，在 `thread_fail()` 收到 tag 为
  `child-settid` 时对每个线程打一行
  `[THRDIAG] i=<n> top=0x.. ctid=0x.. st=<位> proof=<n>`。

## 怎么用

```
git apply docs/plan/patches/p8-sampling/p8-instrument.patch
source scripts/boot_module.sh && boot_module_build x86_64 && boot_module_iso_x86
```

回退：`git checkout -- src/user/init/src/main.rs`。

## 实测结果（2026-11-29）

- 插桩版 **120 轮全通过（120/120）**，`[THRDIAG]` 一次都没打印，说明 100% 都没
  走到 `child-settid` 失败分支。
- 还原到主线源码重建后 **80 轮全通过**；再跑 120 轮见
  `docs/plan/tick-stall-architecture-verdict.md` §二十。
- 结论边界：这批数据**不能**证明插桩压制了复现，也**不能**证明缺陷已修；
  0/200 只说明复现率 95% 上界 ≤1.5%。取样装置保留备用。
