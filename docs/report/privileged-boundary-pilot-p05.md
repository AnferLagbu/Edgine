# privileged 边界试点：netfilter / route

## 结论

P-05 按 Q1 完成了一次真实下沉，而不是只加接口壳：

- `netfilter` 的规则链、钩子排序、CIDR/端口匹配与 `sys_nf_*` 全部迁入 `functions::net::netfilter`，`privileged/net/netfilter.rs` 删除。
- `route` 拆成两层：路由表 CRUD、CIDR 最长前缀匹配、`sys_route_*` 迁入 `functions::net::route`；只有依赖 `raw::stack_mut` 的 smoltcp 路由同步留在 `privileged::net::route`。
- `privileged::syscall::dispatch` 的 5 个路由 / netfilter 分支迁入 `functions::syscall::dispatch::dispatch_net_policy`，由 functions 分发表承接。

这次判决推翻了 `DECISION-J` 对 netfilter / route 的归属反转。依据不是“调用位置”，而是 Q1：两项策略代码均为 0 unsafe、不碰硬件/MMU/中断；`sys_nf_*` / `sys_route_*` 被 privileged dispatch 调用只是历史接线方式，不能替代归属判据。

## 改动形态

| 项 | 迁移前 | 迁移后 |
|---|---|---|
| netfilter | `privileged/net/netfilter.rs` 509 行，functions 侧纯 re-export | `functions/net/netfilter.rs` 565 行（含新增单测），privileged 文件删除 |
| route 策略 | `privileged/net/route.rs` 398 行，含表操作 + smoltcp 同步 | `functions/net/route.rs` 330 行（表操作/CIDR/syscall/单测） |
| route 机制 | 同上 | `privileged/net/route.rs` 152 行，仅 `sync_route_to_smoltcp` / `rebuild_smoltcp_routes` |
| syscall 分发 | privileged dispatch 直接调用 | functions `dispatch_net_policy` 承接，privileged 分支删除 |

## 读数

`python3 scripts/audit_tcb_ratio.py`：

- privileged raw：144,254 → 143,477（-777）
- privileged effective：88,664 → 88,157（-507）
- TCB 占比：58.3% → 57.9%
- privileged unsafe：2,609 行不变（netfilter / route 策略本来 0 unsafe）
- privileged `pub fn`：3,037 → 3,009

`privileged/net` 模块 raw 从 12,399 降到 11,642。

## 锁序修正

迁移时同时修正了 `route_add` / `route_del` 的既有锁序缺陷：

- 策略层先释放 `KERNEL_ROUTE_TABLE`，再进入 smoltcp 同步层。
- 同步层自己获取 `NET_STATE`，满足 `raw::stack_mut` 的“调用方必须持 `NET_STATE`”契约。
- 不再存在 `KERNEL_ROUTE_TABLE -> NET_STATE` 的跨层嵌套。

## 验证

- `./ci/build.sh all`：x86_64 + aarch64 release 构建 0 error / 0 warning，host 单测 11 passed。
- `make test-kernel-host`：696 passed。
- `make test-host`：全部测试通过。
- `python3 scripts/audit_functions_boundary.py`：0 违规。
- `python3 tools/check_doc_paths.py`：23 份同步文档无路径漂移。
- `cargo clippy -p kernel --features host-test --lib -- -D warnings -D clippy::pedantic`：通过。
- `cargo clippy -p kernel --features kernel_test --lib -- -D warnings -D clippy::pedantic`：通过。
- `bash ci/audit.sh full`：见本轮门禁日志。

## 边界与后续

- netfilter 目前没有生产包路径调用者：`nf_hook` 只被同文件兼容封装 `hook()` 调用，而 `hook()` 在 `src/kernel` 内没有生产消费者。本次只改归属，不补包路径接线；这属于网络功能工程，不属边界重审。
- 没有引入 `NetfilterOps` / `RouteOps` trait。netfilter 是纯安全状态，整体下沉后没有需要 privileged 回调的策略点；route 的机制边界是“smoltcp 同步”，直接用两个函数切开比空 trait 更小。若后续出现“同一机制、多套策略实现”的真实需求，再补 trait。
- P-06 驱动试点、P-07 Process 状态矩阵、P-08 全量逐文件判决仍待推进。
