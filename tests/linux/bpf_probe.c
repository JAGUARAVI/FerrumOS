/*
 * FerrumOS eBPF subsystem probe (Linux ABI).
 *
 * Covers the bounded subset implemented by kernel/src/bpf.rs:
 *
 *   - array and hash map create/update/lookup/delete/get_next_key;
 *   - map freeze and fd/object-id lifecycle, including fork inheritance,
 *     dup and close;
 *   - BPF_PROG_LOAD of a real socket filter that reads a map value and four
 *     packet bytes through bpf_skb_load_bytes;
 *   - verifier rejection (null pointer dereference, map-value overrun,
 *     unknown helper, backward jump) with Linux errno semantics;
 *   - BPF_OBJ_GET_INFO_BY_FD for maps and programs (including map ids and
 *     translated instructions);
 *   - BPF_PROG_TEST_RUN repeat/retval/duration;
 *   - SO_ATTACH_BPF on a UDP socket: map-driven accept, drop and truncation
 *     verdicts, attachment surviving the program-fd close, then detach.
 *
 * Markers: BPF-MAP-OK BPF-MAP-ITER-OK BPF-MAP-FREEZE-OK BPF-MAP-LIFECYCLE-OK
 *          BPF-PROG-INFO-OK BPF-TESTRUN-OK BPF-VERIFIER-REJECT-OK
 *          BPF-ATTACH-OK BPF-TRUNC-OK BPF-DROP-OK BPF-ATTACH-LIFETIME-OK
 *          BPF-DETACH-OK BPF-FORK-OK BPF-OK
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#include <netinet/in.h>
#include <arpa/inet.h>

#ifndef __NR_bpf
#define __NR_bpf 321
#endif

/* ---- Linux UAPI subset ------------------------------------------------- */

enum {
    BPF_MAP_CREATE = 0,
    BPF_MAP_LOOKUP_ELEM = 1,
    BPF_MAP_UPDATE_ELEM = 2,
    BPF_MAP_DELETE_ELEM = 3,
    BPF_MAP_GET_NEXT_KEY = 4,
    BPF_PROG_LOAD = 5,
    BPF_PROG_TEST_RUN = 10,
    BPF_PROG_GET_NEXT_ID = 11,
    BPF_MAP_GET_NEXT_ID = 12,
    BPF_PROG_GET_FD_BY_ID = 13,
    BPF_MAP_GET_FD_BY_ID = 14,
    BPF_OBJ_GET_INFO_BY_FD = 15,
    BPF_MAP_FREEZE = 22,
};

enum { BPF_MAP_TYPE_ARRAY = 1, BPF_MAP_TYPE_HASH = 2 };
enum { BPF_PROG_TYPE_SOCKET_FILTER = 1 };

enum { BPF_ANY = 0, BPF_NOEXIST = 1, BPF_EXIST = 2 };

struct bpf_insn {
    uint8_t code;
    uint8_t dst_src;
    int16_t off;
    int32_t imm;
};

struct bpf_map_info {
    uint32_t type;
    uint32_t id;
    uint32_t key_size;
    uint32_t value_size;
    uint32_t max_entries;
    uint32_t map_flags;
    char name[16];
    uint32_t ifindex;
    uint32_t btf_vmlinux_value_type_id;
    uint64_t netns_dev;
    uint64_t netns_ino;
    uint32_t btf_id;
    uint32_t btf_key_type_id;
    uint32_t btf_value_type_id;
    uint32_t pad;
    uint64_t map_extra;
};

struct bpf_prog_info {
    uint32_t type;
    uint32_t id;
    uint8_t tag[8];
    uint32_t jited_prog_len;
    uint32_t xlated_prog_len;
    uint64_t jited_prog_insns;
    uint64_t xlated_prog_insns;
    uint64_t load_time;
    uint32_t created_by_uid;
    uint32_t nr_map_ids;
    uint64_t map_ids;
    char name[16];
    uint32_t ifindex;
    uint32_t gpl;
    uint64_t netns_dev;
    uint64_t netns_ino;
    uint32_t nr_jited_ksyms;
    uint32_t nr_jited_func_lens;
    uint64_t jited_ksyms;
    uint64_t jited_func_lens;
    uint32_t btf_id;
    uint32_t func_info_rec_size;
    uint64_t func_info;
    uint32_t nr_func_info;
    uint32_t nr_line_info;
    uint64_t line_info;
    uint64_t jited_line_info;
    uint32_t nr_jited_line_info;
    uint32_t line_info_rec_size;
    uint32_t jited_line_info_rec_size;
    uint32_t nr_prog_tags;
    uint64_t prog_tags;
    uint64_t run_time_ns;
    uint64_t run_cnt;
    uint64_t recursion_misses;
    uint32_t verified_insns;
    uint32_t attach_btf_obj_id;
    uint32_t attach_btf_id;
    uint32_t pad;
};

union bpf_attr {
    struct {
        uint32_t map_type;
        uint32_t key_size;
        uint32_t value_size;
        uint32_t max_entries;
        uint32_t map_flags;
        uint32_t inner_map_fd;
        uint32_t numa_node;
        char map_name[16];
        uint32_t map_ifindex;
        uint32_t btf_fd;
        uint32_t btf_key_type_id;
        uint32_t btf_value_type_id;
        uint32_t btf_vmlinux_value_type_id;
        uint64_t map_extra;
    } map_create;
    struct {
        uint32_t map_fd;
        uint64_t key;
        union {
            uint64_t value;
            uint64_t next_key;
        };
        uint64_t flags;
    } map_elem;
    struct {
        uint32_t prog_type;
        uint32_t insn_cnt;
        uint64_t insns;
        uint64_t license;
        uint32_t log_level;
        uint32_t log_size;
        uint64_t log_buf;
        uint32_t kern_version;
        uint32_t prog_flags;
        char prog_name[16];
        uint32_t prog_ifindex;
        uint32_t expected_attach_type;
        uint32_t prog_btf_fd;
        uint32_t func_info_rec_size;
        uint64_t func_info;
        uint32_t func_info_cnt;
        uint32_t line_info_rec_size;
        uint64_t line_info;
        uint32_t line_info_cnt;
        uint32_t attach_btf_id;
        uint32_t attach_prog_fd;
        uint32_t core_relo_cnt;
        uint64_t fd_array;
        uint64_t core_relos;
        uint32_t core_relo_rec_size;
        uint32_t log_true_size;
    } prog_load;
    struct {
        uint32_t prog_fd;
        uint32_t retval;
        uint32_t data_size_in;
        uint32_t data_size_out;
        uint64_t data_in;
        uint64_t data_out;
        uint32_t repeat;
        uint32_t duration;
        uint32_t ctx_size_in;
        uint32_t ctx_size_out;
        uint64_t ctx_in;
        uint64_t ctx_out;
        uint32_t flags;
        uint32_t cpu;
        uint32_t batch_size;
    } test;
    struct {
        uint32_t bpf_fd;
        uint32_t info_len;
        uint64_t info;
    } info;
    struct {
        uint32_t start_id;
        uint32_t next_id;
        uint32_t open_flags;
    } get_id;
    uint8_t pad[144];
};

_Static_assert(sizeof(union bpf_attr) == 144, "bpf_attr size");
_Static_assert(sizeof(struct bpf_map_info) == 88, "bpf_map_info size");
_Static_assert(sizeof(struct bpf_prog_info) == 232, "bpf_prog_info size");
_Static_assert(sizeof(struct bpf_insn) == 8, "bpf_insn size");

static int bpf_call(int cmd, union bpf_attr *attr)
{
    return (int)syscall(__NR_bpf, cmd, attr, sizeof(*attr));
}

/* ---- instruction builder ------------------------------------------------ */

static struct bpf_insn P[96];
static int PN;

static int emit(uint8_t code, int dst, int src, int16_t off, int32_t imm)
{
    int i = PN++;
    P[i].code = code;
    P[i].dst_src = (uint8_t)((dst & 0xf) | ((src & 0xf) << 4));
    P[i].off = off;
    P[i].imm = imm;
    return i;
}

static int emit_ld_map(int dst, int fd)
{
    int i = emit(0x18, dst, 1, 0, fd);
    emit(0, 0, 0, 0, 0);
    return i;
}

static int emit_exit(void) { return emit(0x95, 0, 0, 0, 0); }
static int emit_mov64_reg(int dst, int src) { return emit(0xbf, dst, src, 0, 0); }
static int emit_mov64_imm(int dst, int32_t imm) { return emit(0xb7, dst, 0, 0, imm); }
static int emit_alu64_imm(uint8_t op, int dst, int32_t imm)
{
    return emit((uint8_t)(0x07 | op), dst, 0, 0, imm);
}
static int emit_ldx_w(int dst, int src, int16_t off)
{
    return emit(0x61, dst, src, off, 0);
}
static int emit_st_w_imm(int dst, int16_t off, int32_t imm)
{
    return emit(0x62, dst, 0, off, imm);
}
static int emit_call(int32_t id) { return emit(0x85, 0, 0, 0, id); }
static int emit_jmp_imm(uint8_t op, int dst, int32_t imm)
{
    return emit((uint8_t)(0x05 | op), dst, 0, 0, imm);
}
static int emit_jmp32_imm(uint8_t op, int dst, int32_t imm)
{
    return emit((uint8_t)(0x06 | op), dst, 0, 0, imm);
}
static void patch_to(int at, int target) { P[at].off = (int16_t)(target - at - 1); }

#define OK(m) do { printf("%s\n", (m)); fflush(stdout); } while (0)
#define FAIL(...) do { \
    printf("BPF-FAIL: "); printf(__VA_ARGS__); printf("\n"); fflush(stdout); \
    return 1; \
} while (0)

static int expect_errno(const char *what, int rc, int want)
{
    if (rc != -1) {
        printf("BPF-FAIL: %s unexpectedly succeeded (%d)\n", what, rc);
        return -1;
    }
    if (errno != want) {
        printf("BPF-FAIL: %s errno=%d want %d (%s)\n", what, errno, want,
               strerror(errno));
        return -1;
    }
    return 0;
}

static int map_create(uint32_t type, uint32_t key, uint32_t value,
                      uint32_t entries, const char *name)
{
    union bpf_attr a;
    memset(&a, 0, sizeof(a));
    a.map_create.map_type = type;
    a.map_create.key_size = key;
    a.map_create.value_size = value;
    a.map_create.max_entries = entries;
    if (name)
        snprintf(a.map_create.map_name, sizeof(a.map_create.map_name), "%s", name);
    return bpf_call(BPF_MAP_CREATE, &a);
}

static int map_update(int fd, const void *key, const void *value, uint64_t flags)
{
    union bpf_attr a;
    memset(&a, 0, sizeof(a));
    a.map_elem.map_fd = (uint32_t)fd;
    a.map_elem.key = (uint64_t)(uintptr_t)key;
    a.map_elem.value = (uint64_t)(uintptr_t)value;
    a.map_elem.flags = flags;
    return bpf_call(BPF_MAP_UPDATE_ELEM, &a);
}

static int map_lookup(int fd, const void *key, void *value)
{
    union bpf_attr a;
    memset(&a, 0, sizeof(a));
    a.map_elem.map_fd = (uint32_t)fd;
    a.map_elem.key = (uint64_t)(uintptr_t)key;
    a.map_elem.value = (uint64_t)(uintptr_t)value;
    return bpf_call(BPF_MAP_LOOKUP_ELEM, &a);
}

static int map_delete(int fd, const void *key)
{
    union bpf_attr a;
    memset(&a, 0, sizeof(a));
    a.map_elem.map_fd = (uint32_t)fd;
    a.map_elem.key = (uint64_t)(uintptr_t)key;
    return bpf_call(BPF_MAP_DELETE_ELEM, &a);
}

static int map_next_key(int fd, const void *key, void *next)
{
    union bpf_attr a;
    memset(&a, 0, sizeof(a));
    a.map_elem.map_fd = (uint32_t)fd;
    a.map_elem.key = (uint64_t)(uintptr_t)key;
    a.map_elem.next_key = (uint64_t)(uintptr_t)next;
    return bpf_call(BPF_MAP_GET_NEXT_KEY, &a);
}

static int prog_load(const struct bpf_insn *insns, int count,
                     const char *name, char *log, int log_size)
{
    union bpf_attr a;
    static const char license[] = "GPL";
    memset(&a, 0, sizeof(a));
    a.prog_load.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
    a.prog_load.insn_cnt = (uint32_t)count;
    a.prog_load.insns = (uint64_t)(uintptr_t)insns;
    a.prog_load.license = (uint64_t)(uintptr_t)license;
    a.prog_load.log_level = log && log_size > 0 ? 1 : 0;
    a.prog_load.log_size = (uint32_t)log_size;
    a.prog_load.log_buf = (uint64_t)(uintptr_t)log;
    if (name)
        snprintf(a.prog_load.prog_name, sizeof(a.prog_load.prog_name), "%s", name);
    return bpf_call(BPF_PROG_LOAD, &a);
}

static int build_filter_program(int map_fd)
{
    PN = 0;
    emit_mov64_reg(6, 1);              /* r6 = ctx */
    emit_mov64_reg(2, 10);
    emit_alu64_imm(0x00, 2, -8);       /* r2 = fp - 8 (key) */
    emit_ld_map(1, map_fd);            /* r1 = map */
    emit_st_w_imm(10, -8, 0);          /* key = 0 */
    emit_call(1);                      /* map_lookup_elem */
    int j_null = emit_jmp_imm(0x10, 0, 0); /* if r0 == 0 -> reject */
    emit_ldx_w(0, 0, 0);               /* r0 = *(u32 *)value */
    int j_magic = emit_jmp32_imm(0x50, 0, 0x11223344); /* if != magic -> reject */
    emit_mov64_reg(1, 6);              /* r1 = ctx */
    emit_mov64_imm(2, 8);              /* offset = UDP payload */
    emit_mov64_reg(3, 10);
    emit_alu64_imm(0x00, 3, -16);      /* r3 = fp - 16 */
    emit_mov64_imm(4, 4);              /* length = 4 */
    emit_call(26);                     /* bpf_skb_load_bytes */
    int j_err = emit_jmp32_imm(0x50, 0, 0); /* helper failure -> reject */
    emit_ldx_w(0, 10, -16);            /* payload word */
    int j_data = emit_jmp32_imm(0x50, 0, 0xdeadbeef); /* if != tag -> reject */
    emit_mov64_imm(0, 16);             /* keep UDP header + 8 payload bytes */
    emit_exit();
    int reject = PN;
    emit_mov64_imm(0, 0);
    emit_exit();
    patch_to(j_null, reject);
    patch_to(j_magic, reject);
    patch_to(j_err, reject);
    patch_to(j_data, reject);
    return PN;
}

static int wait_recv(int fd, void *buf, size_t len, int timeout_ms)
{
    int spins = timeout_ms / 10;
    for (int i = 0; i < spins; i++) {
        ssize_t n = recvfrom(fd, buf, len, MSG_DONTWAIT, NULL, NULL);
        if (n >= 0)
            return (int)n;
        if (errno != EAGAIN && errno != EWOULDBLOCK)
            return -errno;
        usleep(10000);
    }
    return -EAGAIN;
}

static int udp_self_socket(uint16_t *port_out)
{
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    if (s < 0)
        return -1;
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = 0;
    if (bind(s, (const struct sockaddr *)&sa, sizeof(sa)) < 0) {
        close(s);
        return -1;
    }
    socklen_t sl = sizeof(sa);
    if (getsockname(s, (struct sockaddr *)&sa, &sl) < 0) {
        close(s);
        return -1;
    }
    *port_out = ntohs(sa.sin_port);
    return s;
}

static int udp_send_self(int s, uint16_t port, const void *data, size_t len)
{
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof(sa));
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = htons(port);
    return (int)sendto(s, data, len, 0, (const struct sockaddr *)&sa, sizeof(sa));
}

int main(void)
{
    union bpf_attr attr;
    setvbuf(stdout, NULL, _IONBF, 0);

    /* ---- array map: CRUD, iteration, info, id lookup, dup/close ---------- */
    int array = map_create(BPF_MAP_TYPE_ARRAY, 4, 8, 4, "arr0");
    if (array < 0)
        FAIL("array map create errno=%d (%s)", errno, strerror(errno));

    uint32_t key0 = 0, key1 = 1, key3 = 3, key4 = 4;
    uint32_t magic = 0x11223344u, counter = 0x55667788u;
    uint32_t value[2] = { magic, counter };
    uint32_t got[2] = { 0, 0 };

    if (map_update(array, &key0, value, BPF_ANY) < 0)
        FAIL("array update errno=%d", errno);
    if (map_lookup(array, &key0, got) < 0 || got[0] != magic || got[1] != counter)
        FAIL("array lookup mismatch errno=%d value=%08x/%08x", errno, got[0], got[1]);
    /* Array maps are preallocated: an untouched key is a real zero value. */
    memset(got, 0xff, sizeof(got));
    if (map_lookup(array, &key1, got) < 0 || got[0] != 0 || got[1] != 0)
        FAIL("array zero entry errno=%d value=%08x/%08x", errno, got[0], got[1]);
    if (expect_errno("array update out of range", map_update(array, &key4, value, BPF_ANY), E2BIG))
        return 1;
    if (expect_errno("array update noexist", map_update(array, &key0, value, BPF_NOEXIST), EEXIST))
        return 1;
    if (map_update(array, &key0, value, BPF_EXIST) < 0)
        FAIL("array update exist errno=%d", errno);
    if (expect_errno("array delete", map_delete(array, &key0), EINVAL))
        return 1;

    uint32_t next = 0xffffffffu;
    if (map_next_key(array, NULL, &next) < 0 || next != 0)
        FAIL("array next_key(NULL) errno=%d next=%u", errno, next);
    next = 0xffffffffu;
    if (map_next_key(array, &key0, &next) < 0 || next != 1)
        FAIL("array next_key(0) errno=%d next=%u", errno, next);
    if (expect_errno("array next_key(end)", map_next_key(array, &key3, &next), ENOENT))
        return 1;
    OK("BPF-MAP-ITER-OK");

    struct bpf_map_info minfo;
    memset(&minfo, 0, sizeof(minfo));
    memset(&attr, 0, sizeof(attr));
    attr.info.bpf_fd = (uint32_t)array;
    attr.info.info_len = sizeof(minfo);
    attr.info.info = (uint64_t)(uintptr_t)&minfo;
    if (bpf_call(BPF_OBJ_GET_INFO_BY_FD, &attr) < 0)
        FAIL("array get_info errno=%d", errno);
    if (minfo.type != BPF_MAP_TYPE_ARRAY || minfo.key_size != 4 ||
        minfo.value_size != 8 || minfo.max_entries != 4 || minfo.id == 0 ||
        strcmp(minfo.name, "arr0") != 0)
        FAIL("array map info wrong type=%u key=%u value=%u entries=%u id=%u name=%s",
             minfo.type, minfo.key_size, minfo.value_size, minfo.max_entries,
             minfo.id, minfo.name);

    int array2 = -1;
    memset(&attr, 0, sizeof(attr));
    attr.get_id.start_id = minfo.id;
    array2 = bpf_call(BPF_MAP_GET_FD_BY_ID, &attr);
    if (array2 < 0)
        FAIL("map get_fd_by_id errno=%d", errno);
    if (map_lookup(array2, &key0, got) < 0 || got[0] != magic)
        FAIL("map get_fd_by_id lookup errno=%d", errno);
    close(array2);

    int dupfd = dup(array);
    if (dupfd < 0)
        FAIL("map dup errno=%d", errno);
    close(array);
    if (map_lookup(dupfd, &key0, got) < 0)
        FAIL("map lookup after dup/close errno=%d", errno);
    array = dupfd;

    /* ---- hash map: CRUD + freeze ---------------------------------------- */
    int hash = map_create(BPF_MAP_TYPE_HASH, 8, 8, 16, "hash0");
    if (hash < 0)
        FAIL("hash map create errno=%d", errno);
    uint64_t hkey = 0x1122334455667788ull, hgot = 0;
    uint64_t hval = 0xaabbccddeeff0011ull;
    if (map_update(hash, &hkey, &hval, BPF_NOEXIST) < 0)
        FAIL("hash update errno=%d", errno);
    if (map_update(hash, &hkey, &hval, BPF_NOEXIST) == 0 || errno != EEXIST)
        FAIL("hash duplicate update errno=%d", errno);
    if (map_lookup(hash, &hkey, &hgot) < 0 || hgot != hval)
        FAIL("hash lookup errno=%d", errno);
    uint64_t hnext = 0;
    if (map_next_key(hash, NULL, &hnext) < 0 || hnext != hkey)
        FAIL("hash next_key(NULL) errno=%d", errno);
    if (map_delete(hash, &hkey) < 0)
        FAIL("hash delete errno=%d", errno);
    if (expect_errno("hash lookup deleted", map_lookup(hash, &hkey, &hgot), ENOENT))
        return 1;
    if (expect_errno("hash delete deleted", map_delete(hash, &hkey), ENOENT))
        return 1;
    if (map_update(hash, &hkey, &hval, BPF_ANY) < 0)
        FAIL("hash reinsert errno=%d", errno);

    memset(&attr, 0, sizeof(attr));
    attr.map_elem.map_fd = (uint32_t)hash;
    attr.map_elem.key = (uint64_t)(uintptr_t)&hkey;
    if (bpf_call(BPF_MAP_FREEZE, &attr) < 0)
        FAIL("map freeze errno=%d", errno);
    if (expect_errno("frozen update", map_update(hash, &hkey, &hval, BPF_ANY), EPERM))
        return 1;
    if (map_lookup(hash, &hkey, &hgot) < 0 || hgot != hval)
        FAIL("frozen lookup errno=%d", errno);
    OK("BPF-MAP-FREEZE-OK");
    OK("BPF-MAP-OK");

    /* ---- load the real socket filter ------------------------------------ */
    char log[1024];
    memset(log, 0, sizeof(log));
    int count = build_filter_program(array);
    int prog = prog_load(P, count, "sockflt", log, sizeof(log));
    log[sizeof(log) - 1] = 0;
    if (prog < 0)
        FAIL("program load errno=%d (%s) log=%s", errno, strerror(errno), log);
    if (log[0] == '\0')
        FAIL("successful load produced an empty verifier log");

    struct bpf_prog_info pinfo;
    uint32_t map_ids[4];
    struct bpf_insn xlated[64];
    memset(&pinfo, 0, sizeof(pinfo));
    memset(map_ids, 0, sizeof(map_ids));
    memset(xlated, 0, sizeof(xlated));
    pinfo.nr_map_ids = 4;
    pinfo.map_ids = (uint64_t)(uintptr_t)map_ids;
    pinfo.xlated_prog_len = (uint32_t)sizeof(xlated);
    pinfo.xlated_prog_insns = (uint64_t)(uintptr_t)xlated;
    memset(&attr, 0, sizeof(attr));
    attr.info.bpf_fd = (uint32_t)prog;
    attr.info.info_len = sizeof(pinfo);
    attr.info.info = (uint64_t)(uintptr_t)&pinfo;
    if (bpf_call(BPF_OBJ_GET_INFO_BY_FD, &attr) < 0)
        FAIL("program get_info errno=%d", errno);
    if (pinfo.type != BPF_PROG_TYPE_SOCKET_FILTER || pinfo.id == 0 ||
        pinfo.xlated_prog_len != (uint32_t)(count * 8) ||
        pinfo.verified_insns != (uint32_t)count || pinfo.nr_map_ids != 1 ||
        map_ids[0] != minfo.id || strcmp(pinfo.name, "sockflt") != 0)
        FAIL("program info wrong type=%u id=%u xlen=%u ver=%u maps=%u map0=%u name=%s",
             pinfo.type, pinfo.id, pinfo.xlated_prog_len, pinfo.verified_insns,
             pinfo.nr_map_ids, map_ids[0], pinfo.name);
    if (xlated[0].code != 0xbf || xlated[count - 1].code != 0x95)
        FAIL("xlated instruction copy looks wrong (%02x..%02x)",
             xlated[0].code, xlated[count - 1].code);
    OK("BPF-PROG-INFO-OK");

    /* ---- BPF_PROG_TEST_RUN --------------------------------------------- */
    {
        uint8_t packet[12];
        uint8_t out[32];
        memset(packet, 0, sizeof(packet));
        /* UDP header: source/dest port, length 12, zero checksum. */
        packet[2] = 0x12;
        packet[3] = 0x34;
        packet[4] = 0;
        packet[5] = 12;
        uint32_t tag = 0xdeadbeefu;
        memcpy(packet + 8, &tag, 4);
        memset(&attr, 0, sizeof(attr));
        attr.test.prog_fd = (uint32_t)prog;
        attr.test.data_size_in = sizeof(packet);
        attr.test.data_size_out = sizeof(out);
        attr.test.data_in = (uint64_t)(uintptr_t)packet;
        attr.test.data_out = (uint64_t)(uintptr_t)out;
        attr.test.repeat = 3;
        if (bpf_call(BPF_PROG_TEST_RUN, &attr) < 0)
            FAIL("test_run errno=%d", errno);
        if (attr.test.retval != 16)
            FAIL("test_run retval=%u want 16", attr.test.retval);
        if (attr.test.data_size_out != sizeof(packet))
            FAIL("test_run data_size_out=%u want %zu", attr.test.data_size_out,
                 sizeof(packet));
        if (memcmp(out, packet, sizeof(packet)) != 0)
            FAIL("test_run data_out mismatch");

        tag = 0xcafebabeu;
        memcpy(packet + 8, &tag, 4);
        memset(&attr, 0, sizeof(attr));
        attr.test.prog_fd = (uint32_t)prog;
        attr.test.data_size_in = sizeof(packet);
        attr.test.data_in = (uint64_t)(uintptr_t)packet;
        if (bpf_call(BPF_PROG_TEST_RUN, &attr) < 0)
            FAIL("test_run reject errno=%d", errno);
        if (attr.test.retval != 0)
            FAIL("test_run reject retval=%u want 0", attr.test.retval);

        memset(&pinfo, 0, sizeof(pinfo));
        memset(&attr, 0, sizeof(attr));
        attr.info.bpf_fd = (uint32_t)prog;
        attr.info.info_len = sizeof(pinfo);
        attr.info.info = (uint64_t)(uintptr_t)&pinfo;
        if (bpf_call(BPF_OBJ_GET_INFO_BY_FD, &attr) < 0)
            FAIL("program get_info after run errno=%d", errno);
        if (pinfo.run_cnt < 4)
            FAIL("run counter cnt=%llu", (unsigned long long)pinfo.run_cnt);
    }
    OK("BPF-TESTRUN-OK");

    /* ---- verifier rejection -------------------------------------------- */
    {
        char vlog[1024];

        /* Invalid memory access through a scalar. */
        PN = 0;
        emit_mov64_imm(0, 0);
        emit(0x79, 0, 0, 0, 0); /* r0 = *(u64 *)(r0 + 0) */
        emit_exit();
        memset(vlog, 0, sizeof(vlog));
        if (expect_errno("verifier null deref",
                         prog_load(P, PN, "badmem", vlog, sizeof(vlog)),
                         EACCES))
            return 1;
        if (vlog[0] == '\0')
            FAIL("verifier rejection produced an empty log");

        /* Out-of-bounds map value access (value_size is 8). */
        PN = 0;
        emit_mov64_reg(6, 1);
        emit_mov64_reg(2, 10);
        emit_alu64_imm(0x00, 2, -8);
        emit_ld_map(1, array);
        emit_st_w_imm(10, -8, 0);
        emit_call(1);
        int jn = emit_jmp_imm(0x10, 0, 0);
        emit(0x79, 0, 0, 8, 0); /* r0 = *(u64 *)(r0 + 8) -- past value */
        emit_mov64_imm(0, 0);
        emit_exit();
        int rej = PN;
        emit_mov64_imm(0, 0);
        emit_exit();
        patch_to(jn, rej);
        memset(vlog, 0, sizeof(vlog));
        if (expect_errno("verifier map-value overrun",
                         prog_load(P, PN, "badmap", vlog, sizeof(vlog)),
                         EACCES))
            return 1;

        /* Unknown helper. */
        PN = 0;
        emit_call(999);
        emit_exit();
        memset(vlog, 0, sizeof(vlog));
        if (expect_errno("verifier unknown helper",
                         prog_load(P, PN, "badh", vlog, sizeof(vlog)),
                         EINVAL))
            return 1;

        /* Backward jump (loops are not part of this verifier subset). */
        PN = 0;
        emit(0x05, 0, 0, -1, 0); /* ja -1 */
        emit_exit();
        if (expect_errno("verifier backward jump",
                         prog_load(P, PN, "badloop", NULL, 0),
                         EINVAL))
            return 1;

        /* Unsupported program type. */
        memset(&attr, 0, sizeof(attr));
        static struct bpf_insn trivial[] = {
            { 0xb7, 0, 0, 0 }, { 0x95, 0, 0, 0 },
        };
        static const char gpl[] = "GPL";
        attr.prog_load.prog_type = 2; /* BPF_PROG_TYPE_KPROBE */
        attr.prog_load.insn_cnt = 2;
        attr.prog_load.insns = (uint64_t)(uintptr_t)trivial;
        attr.prog_load.license = (uint64_t)(uintptr_t)gpl;
        if (expect_errno("unsupported program type",
                         bpf_call(BPF_PROG_LOAD, &attr), EINVAL))
            return 1;

        /* An undersized attribute is rejected, not silently accepted. */
        {
            uint8_t tiny[64];
            memset(tiny, 0, sizeof(tiny));
            errno = 0;
            if (syscall(__NR_bpf, BPF_MAP_CREATE, tiny, sizeof(tiny)) != -1 ||
                errno != EINVAL)
                FAIL("undersized map-create attr errno=%d", errno);
        }

        /* Unsupported map type and an inner-map request. */
        if (expect_errno("unsupported map type",
                         map_create(3 /* LPM_TRIE */, 4, 8, 4, "bad"), EINVAL))
            return 1;
        memset(&attr, 0, sizeof(attr));
        attr.map_create.map_type = BPF_MAP_TYPE_ARRAY;
        attr.map_create.key_size = 4;
        attr.map_create.value_size = 8;
        attr.map_create.max_entries = 4;
        attr.map_create.inner_map_fd = array;
        if (expect_errno("map-in-map", bpf_call(BPF_MAP_CREATE, &attr), EINVAL))
            return 1;
    }
    OK("BPF-VERIFIER-REJECT-OK");

    /* ---- real socket attach -------------------------------------------- */
    uint16_t port = 0;
    int sock = udp_self_socket(&port);
    if (sock < 0)
        FAIL("udp socket errno=%d", errno);

    /* Attaching a map fd is not a program. */
    if (setsockopt(sock, SOL_SOCKET, 50, &array, sizeof(array)) == 0 ||
        errno != EINVAL)
        FAIL("SO_ATTACH_BPF map fd accepted errno=%d", errno);
    /* TCP attach is not claimed. */
    int tcps = socket(AF_INET, SOCK_STREAM, 0);
    if (tcps >= 0) {
        if (setsockopt(tcps, SOL_SOCKET, 50, &prog, sizeof(prog)) == 0 ||
            errno != EOPNOTSUPP)
            FAIL("SO_ATTACH_BPF on TCP errno=%d", errno);
        close(tcps);
    }
    if (setsockopt(sock, SOL_SOCKET, 50, &prog, sizeof(prog)) < 0)
        FAIL("SO_ATTACH_BPF errno=%d", errno);
    OK("BPF-ATTACH-OK");

    /* A 20-byte payload whose first word is the expected tag is truncated to
     * 8 payload bytes by the verdict 16 (8-byte UDP header + 8 payload). */
    uint8_t payload[20];
    uint32_t tag = 0xdeadbeefu;
    memset(payload, 0x41, sizeof(payload));
    memcpy(payload, &tag, 4);
    if (udp_send_self(sock, port, payload, sizeof(payload)) < 0)
        FAIL("udp send trunc errno=%d", errno);
    uint8_t rx[64];
    int n = wait_recv(sock, rx, sizeof(rx), 1000);
    if (n != 8 || memcmp(rx, payload, 8) != 0)
        FAIL("filter truncation n=%d errno=%d", n, errno);
    OK("BPF-TRUNC-OK");

    /* A map value change makes the same program return 0. */
    uint32_t wrong[2] = { 0x55667788u, 0 };
    if (map_update(array, &key0, wrong, BPF_ANY) < 0)
        FAIL("map update wrong magic errno=%d", errno);
    if (udp_send_self(sock, port, payload, sizeof(payload)) < 0)
        FAIL("udp send drop errno=%d", errno);
    n = wait_recv(sock, rx, sizeof(rx), 300);
    if (n != -EAGAIN)
        FAIL("filter drop returned n=%d (want EAGAIN)", n);
    OK("BPF-DROP-OK");

    if (map_update(array, &key0, value, BPF_ANY) < 0)
        FAIL("map restore magic errno=%d", errno);

    /* The attachment holds its own program reference: closing the program fd
     * must not disable the filter. */
    close(prog);
    prog = -1;
    {
        struct bpf_prog_info dead;
        memset(&dead, 0, sizeof(dead));
        memset(&attr, 0, sizeof(attr));
        attr.info.bpf_fd = 0xffffffffu;
        attr.info.info_len = sizeof(dead);
        attr.info.info = (uint64_t)(uintptr_t)&dead;
        if (expect_errno("closed prog fd info",
                         bpf_call(BPF_OBJ_GET_INFO_BY_FD, &attr), EBADF))
            return 1;
    }
    if (udp_send_self(sock, port, payload, sizeof(payload)) < 0)
        FAIL("udp send lifetime errno=%d", errno);
    n = wait_recv(sock, rx, sizeof(rx), 1000);
    if (n != 8)
        FAIL("filter did not survive program close n=%d errno=%d", n, errno);
    OK("BPF-ATTACH-LIFETIME-OK");

    if (setsockopt(sock, SOL_SOCKET, 27, NULL, 0) < 0)
        FAIL("SO_DETACH_BPF errno=%d", errno);
    if (udp_send_self(sock, port, payload, sizeof(payload)) < 0)
        FAIL("udp send detached errno=%d", errno);
    n = wait_recv(sock, rx, sizeof(rx), 1000);
    if (n != (int)sizeof(payload))
        FAIL("detached receive n=%d errno=%d", n, errno);
    OK("BPF-DETACH-OK");

    /* ---- fork inheritance ---------------------------------------------- */
    {
        uint32_t fval[2] = { 0x01020304u, 0x05060708u };
        pid_t pid = fork();
        if (pid < 0)
            FAIL("fork errno=%d", errno);
        if (pid == 0) {
            uint32_t child_key = 1;
            uint32_t child_val[2] = { 0x10101010u, 0x20202020u };
            int rc = map_update(array, &child_key, child_val, BPF_ANY);
            _exit(rc == 0 ? 0 : 1);
        }
        int st = 0;
        if (waitpid(pid, &st, 0) != pid || !WIFEXITED(st) || WEXITSTATUS(st) != 0)
            FAIL("child map update failed status=%d", st);
        uint32_t child_key = 1;
        if (map_lookup(array, &child_key, fval) < 0 || fval[0] != 0x10101010u ||
            fval[1] != 0x20202020u)
            FAIL("parent did not see child update errno=%d value=%08x",
                 errno, fval[0]);
    }
    OK("BPF-FORK-OK");

    /* A closed map fd is EBADF, while the still-open dup keeps the map alive. */
    int doomed = dup(array);
    if (doomed < 0)
        FAIL("map dup2 errno=%d", errno);
    close(doomed);
    memset(&attr, 0, sizeof(attr));
    attr.map_elem.map_fd = (uint32_t)doomed;
    attr.map_elem.key = (uint64_t)(uintptr_t)&key0;
    attr.map_elem.value = (uint64_t)(uintptr_t)got;
    if (expect_errno("closed map fd lookup", bpf_call(BPF_MAP_LOOKUP_ELEM, &attr), EBADF))
        return 1;
    if (map_lookup(array, &key0, got) < 0)
        FAIL("map died with dup close errno=%d", errno);
    OK("BPF-MAP-LIFECYCLE-OK");

    close(sock);
    close(array);
    close(hash);
    OK("BPF-OK");
    return 0;
}
