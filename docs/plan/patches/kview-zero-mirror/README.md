# kview 零用户镜像实验（诊断 feature，默认关闭）

**状态：实验通过（2026-11-30），未转默认。**

## 用途

验证批次 9 之后 kview 不再镜像用户页时，x86_64 启动/双核/KPTI/glibc/wasm/网络 e2e 是否仍全绿。对应实现见
`src/kernel/privileged/mm/vmm_x86_64.rs` 的 `KVIEW_ZERO_USER_MIRROR`，由 kernel feature
`kview-zero-mirror` 点亮；默认构建行为不变。

## 运行

```bash
cd <repo>
KERNEL_FEATURES=kview-zero-mirror bash scripts/qemu_boot_test.sh x86_64
```

注意：`make ... all` 不重建 GRUB ISO；直接跑 QEMU 前须让脚本 `boot_module_iso_x86` 重新组包，否则会跑到旧镜像。

## 结果

- 2026-11-30 QEMU x86_64：1/1 通过、0 ✗；KPTI-09 / K-00 / K-07a / D7 S1 / A-10 / EEVDF / glibc / wasm / 双核 EL0 / TCP-UDP e2e 全过。
- 默认构建同一腿：1/1 通过、0 ✗。
- 实验暴露并修复：boot 栈上提前切 kview 的 `ret` #PF；GDT/TSS 低恒等页缺失的 `GS:[0x10]` #PF（改为 `kpti::map_gdt_head_identity` 只映射内核 leaf，U=0）。
- 生产化收尾清单见 `docs/plan/decision-d-kview-retirement.md` 批次 10。
