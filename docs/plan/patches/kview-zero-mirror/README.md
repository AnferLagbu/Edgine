# kview 零用户镜像（已转默认，历史实验记录）

**状态：2026-11-30 实验通过并转默认；诊断 feature 与用户镜像/同步代码已删除，零用户镜像是唯一路径。**

## 用途

记录批次 9 之后「kview 不再镜像用户页」的实验证据。当前实现见
`src/kernel/privileged/mm/vmm_x86_64.rs` 的
`build_kernel_view_for_user_root_locked`：
kview 低半区只保留 `PML4[0] → 私有 PDPT → 私有 PD` 骨架与 GDT 头区/TSS 恒等页，
不再镜像任何用户页，也不在 map/unmap 时同步用户页表。

## 运行（现在的默认行为）

```bash
cd <repo>
bash scripts/qemu_boot_test.sh x86_64
```

注意：`make ... all` 不重建 GRUB ISO；直接跑 QEMU 前须让脚本 `boot_module_iso_x86` 重新组包，否则会跑到旧镜像。

## 结果

- 2026-11-30 QEMU x86_64：1/1 通过、0 ✗；KPTI-09 / K-00 / K-07a / D7 S1 / A-10 / EEVDF / glibc / wasm / 双核 EL0 / TCP-UDP e2e 全过。
- 默认构建同一腿：1/1 通过、0 ✗。
- 实验暴露并修复：boot 栈上提前切 kview 的 `ret` #PF；GDT/TSS 低恒等页缺失的 `GS:[0x10]` #PF（改为 `kpti::map_gdt_head_identity` 只映射内核 leaf，U=0）。
- 转默认实现与验证见 `docs/plan/decision-d-kview-retirement.md` 批次 11。
