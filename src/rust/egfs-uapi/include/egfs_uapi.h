/*
 * EGFS 控制面 UAPI（用户态 C 头）.
 *
 * 与 src/rust/egfs-uapi/src/lib.rs 逐字段对应；请求号沿用 Linux _IOC 编码，
 * x86_64 与 aarch64 同用 asm-generic 布局。
 */
#ifndef EGFS_UAPI_H
#define EGFS_UAPI_H

#include <stdint.h>
#include <linux/ioctl.h>

#define EGFS_UAPI_VERSION 1u
#define EGFS_SNAPSHOT_NAME_MAX 128u
#define EGFS_SNAPSHOT_NAME_LEN_MAX 127u
#define EGFS_IOC_TYPE 0xE6

#define EGFS_SNAPSHOT_INFO_FLAG_CLONE (1u << 0)
#define EGFS_SNAPSHOT_INFO_FLAG_LIVE (1u << 1)

#define EGFS_SNAPSHOT_STATE_LIVE 0u
#define EGFS_SNAPSHOT_STATE_DELETING 1u

struct egfs_snapshot_create {
    uint32_t version;
    uint32_t flags;
    uint8_t name[EGFS_SNAPSHOT_NAME_MAX];
    uint64_t snap_id;
};

struct egfs_snapshot_destroy {
    uint32_t version;
    uint32_t flags;
    uint64_t snap_id;
};

struct egfs_snapshot_rollback {
    uint32_t version;
    uint32_t flags;
    uint64_t snap_id;
};

struct egfs_snapshot_clone {
    uint32_t version;
    uint32_t flags;
    uint64_t snap_id;
    uint8_t name[EGFS_SNAPSHOT_NAME_MAX];
    uint64_t dataset_id;
};

struct egfs_snapshot_info {
    uint64_t snap_id;
    uint64_t ds_id;
    uint64_t birth_txg;
    uint64_t used_space;
    uint64_t ref_count;
    uint64_t origin_snap;
    uint8_t name[EGFS_SNAPSHOT_NAME_MAX];
    uint32_t flags;
    uint32_t state;
    uint32_t reserved[2];
};

struct egfs_snapshot_list {
    uint32_t version;
    uint32_t flags;
    uint32_t count;
    uint32_t total;
    uint64_t entries;
};

#define EGFS_IOC_SNAPSHOT_CREATE \
    _IOWR(EGFS_IOC_TYPE, 0x01, struct egfs_snapshot_create)
#define EGFS_IOC_SNAPSHOT_DESTROY \
    _IOW(EGFS_IOC_TYPE, 0x02, struct egfs_snapshot_destroy)
#define EGFS_IOC_SNAPSHOT_ROLLBACK \
    _IOW(EGFS_IOC_TYPE, 0x03, struct egfs_snapshot_rollback)
#define EGFS_IOC_SNAPSHOT_CLONE \
    _IOWR(EGFS_IOC_TYPE, 0x04, struct egfs_snapshot_clone)
#define EGFS_IOC_SNAPSHOT_LIST \
    _IOWR(EGFS_IOC_TYPE, 0x05, struct egfs_snapshot_list)

#endif /* EGFS_UAPI_H */