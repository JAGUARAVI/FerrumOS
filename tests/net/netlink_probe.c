/* FerrumOS NETLINK_ROUTE M1 probe (static glibc, Linux ABI).
 *
 * Verifies real kernel replies, not serial markers:
 *   - socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), bind, getsockname PID
 *   - RTM_GETLINK dump: eth0 + lo, names, indices, MAC, MTU, flags
 *   - RTM_GETADDR dump: IPv4 10.0.2.15/24, IPv6 link-local, SLAAC global,
 *     127.0.0.1/8 and ::1/128, with labels/scopes/indexes
 *   - RTM_GETROUTE dump: IPv4 connected/default, IPv6 on-link/default,
 *     fe80::/64 and loopback routes, with gateway/OIF/prefsrc attributes
 *   - NLM_F_DUMP terminator NLMSG_DONE, NLM_F_ACK for a non-dump GETLINK,
 *     EOPNOTSUPP for unsupported RTM_GETNEIGH, EINVAL for a short header
 *   - nlmsg length/alignment/pid/seq checks on every message
 *
 * Final line: NETLINK-GUEST-OK failures=0.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <linux/if_addr.h>
#include <linux/if_link.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <net/if_arp.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <unistd.h>

#ifndef NLA_ALIGNTO
#define NLA_ALIGNTO 4
#endif
#ifndef NLA_ALIGN
#define NLA_ALIGN(len) (((len) + NLA_ALIGNTO - 1) & ~(NLA_ALIGNTO - 1))
#endif
#ifndef NLA_DATA
#define NLA_DATA(nla) ((void *)((char *)(nla) + NLA_HDRLEN))
#endif
#ifndef NLA_PAYLOAD
#define NLA_PAYLOAD(nla) ((int)((nla)->nla_len) - NLA_HDRLEN)
#endif
#ifndef RTM_GETNEIGH
#define RTM_GETNEIGH 30
#endif

#define BUF_SIZE 8192

static int fails;
static int nl_fd = -1;
static unsigned nl_pid;
static unsigned eth_index = 1;
static unsigned lo_index = 2;
static unsigned char eth_mac[6];
static int have_mac;
static int have_v4 = 0, have_v6ll = 0, have_v6ga = 0;
static unsigned char v6ll[16], v6ga[16];
static int have_v4def = 0, have_v4conn = 0, have_v6def = 0, have_v6link = 0;
static int have_lov4 = 0, have_lov6 = 0, have_llroute = 0;

static void ok(const char *what) {
    printf("NETLINK-PROBE-OK %s\n", what);
    fflush(stdout);
}

static void bad(const char *what, const char *why) {
    printf("NETLINK-PROBE-FAIL %s (%s)\n", what, why);
    fflush(stdout);
    fails++;
}

static void check(int cond, const char *what, const char *why) {
    if (cond) {
        ok(what);
    } else {
        bad(what, why);
    }
}

static void info(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    printf("NETLINK-PROBE-INFO ");
    vprintf(fmt, ap);
    printf("\n");
    va_end(ap);
    fflush(stdout);
}

static int send_req(void *req, size_t len, const char *what) {
    struct sockaddr_nl dst;
    memset(&dst, 0, sizeof(dst));
    dst.nl_family = AF_NETLINK;
    ssize_t n = sendto(nl_fd, req, len, 0, (struct sockaddr *)&dst, sizeof(dst));
    if (n != (ssize_t)len) {
        bad(what, strerror(errno));
        return -1;
    }
    return 0;
}

static ssize_t recv_reply(unsigned char *buf, size_t cap, const char *what) {
    for (;;) {
        ssize_t n = recv(nl_fd, buf, cap, 0);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            bad(what, n < 0 ? strerror(errno) : "EOF");
            return -1;
        }
        return n;
    }
}

static struct nlattr *attr_find(struct nlmsghdr *nlh, int payload, int type) {
    int len = (int)nlh->nlmsg_len - NLMSG_HDRLEN - payload;
    if (len < 0) {
        return NULL;
    }
    unsigned char *p = (unsigned char *)nlh + NLMSG_HDRLEN + payload;
    while (len >= (int)sizeof(struct nlattr)) {
        struct nlattr *a = (struct nlattr *)p;
        if (a->nla_len < NLA_HDRLEN || (int)a->nla_len > len) {
            return NULL;
        }
        if (a->nla_type == (unsigned short)type) {
            return a;
        }
        int step = NLA_ALIGN(a->nla_len);
        p += step;
        len -= step;
    }
    return NULL;
}

static int attr_u32(struct nlmsghdr *nlh, int payload, int type, unsigned *out) {
    struct nlattr *a = attr_find(nlh, payload, type);
    if (!a || NLA_PAYLOAD(a) < 4) {
        return -1;
    }
    memcpy(out, NLA_DATA(a), 4);
    return 0;
}

static int attr_str(struct nlmsghdr *nlh, int payload, int type, char *out, size_t cap) {
    struct nlattr *a = attr_find(nlh, payload, type);
    if (!a || NLA_PAYLOAD(a) <= 0) {
        return -1;
    }
    int n = NLA_PAYLOAD(a);
    if (n > (int)cap - 1) {
        n = (int)cap - 1;
    }
    memcpy(out, NLA_DATA(a), (size_t)n);
    out[n] = 0;
    return 0;
}

static int attr_addr(struct nlmsghdr *nlh, int payload, int type, void *out, int want) {
    struct nlattr *a = attr_find(nlh, payload, type);
    if (!a || NLA_PAYLOAD(a) != want) {
        return -1;
    }
    memcpy(out, NLA_DATA(a), (size_t)want);
    return 0;
}

/* Walk a reply datagram, validating alignment/pid/seq.  Returns number of
 * messages, or -1 on a malformed reply.  The caller inspects messages via the
 * nlmsg_visit callback. */
typedef void (*nlmsg_visit)(struct nlmsghdr *, void *);
static int walk_reply(unsigned char *buf, ssize_t n, unsigned seq,
                      nlmsg_visit visit, void *arg, int *saw_done,
                      const char *what, int require_done) {
    int off = 0;
    int count = 0;
    *saw_done = 0;
    while (off + (int)sizeof(struct nlmsghdr) <= n) {
        struct nlmsghdr *nlh = (struct nlmsghdr *)(buf + off);
        if (nlh->nlmsg_len < sizeof(struct nlmsghdr) ||
            nlh->nlmsg_len > (unsigned)(n - off)) {
            bad(what, "nlmsg_len out of range");
            return -1;
        }
        if ((nlh->nlmsg_len & 3u) != 0) {
            bad(what, "nlmsg_len not 4-byte aligned");
            return -1;
        }
        if (nlh->nlmsg_seq != seq) {
            bad(what, "nlmsg_seq mismatch");
            return -1;
        }
        if (nlh->nlmsg_pid != nl_pid) {
            bad(what, "nlmsg_pid mismatch");
            return -1;
        }
        int step = NLMSG_ALIGN(nlh->nlmsg_len);
        if (off + step > n) {
            bad(what, "nlmsg padding overruns datagram");
            return -1;
        }
        if (visit) {
            visit(nlh, arg);
        }
        if (nlh->nlmsg_type == NLMSG_DONE) {
            *saw_done = 1;
        } else if (nlh->nlmsg_type == NLMSG_ERROR) {
            struct nlmsgerr *e = (struct nlmsgerr *)NLMSG_DATA(nlh);
            if (NLMSG_PAYLOAD(nlh, 0) >= (int)sizeof(*e)) {
                bad(what, e->error ? "dump returned an error" : "unexpected ACK");
            }
            return -1;
        }
        if (nlh->nlmsg_type == NLMSG_DONE) {
            if (off + step != n) {
                bad(what, "messages after NLMSG_DONE");
                return -1;
            }
            break;
        }
        off += step;
        count++;
    }
    if (require_done && !*saw_done) {
        bad(what, "no NLMSG_DONE");
        return -1;
    }
    return count;
}

static void visit_link(struct nlmsghdr *nlh, void *arg) {
    (void)arg;
    if (nlh->nlmsg_type != RTM_NEWLINK) {
        return;
    }
    if (NLMSG_PAYLOAD(nlh, 0) < (int)sizeof(struct ifinfomsg)) {
        bad("link-message-size", "short ifinfomsg");
        return;
    }
    struct ifinfomsg *ifi = (struct ifinfomsg *)NLMSG_DATA(nlh);
    char name[IFNAMSIZ] = {0};
    if (attr_str(nlh, sizeof(*ifi), IFLA_IFNAME, name, sizeof(name)) != 0) {
        bad("link-ifname-attr", "missing");
        return;
    }
    unsigned mtu = 0;
    (void)attr_u32(nlh, sizeof(*ifi), IFLA_MTU, &mtu);
    if (ifi->ifi_index == (int)eth_index && strcmp(name, "eth0") == 0) {
        if (ifi->ifi_type != ARPHRD_ETHER) {
            bad("link-eth0-type", "not ether");
        }
        if (mtu != 1500) {
            bad("link-eth0-mtu", "not 1500");
        }
        if (!(ifi->ifi_flags & IFF_UP)) {
            bad("link-eth0-up", "IFF_UP missing");
        }
        struct nlattr *a = attr_find(nlh, sizeof(*ifi), IFLA_ADDRESS);
        if (!a || NLA_PAYLOAD(a) != 6) {
            bad("link-eth0-address", "missing/short");
        } else {
            memcpy(eth_mac, NLA_DATA(a), 6);
            have_mac = 1;
        }
        ok("link-eth0");
    } else if (ifi->ifi_index == (int)lo_index && strcmp(name, "lo") == 0) {
        if (ifi->ifi_type != ARPHRD_LOOPBACK) {
            bad("link-lo-type", "not loopback");
        }
        if (!(ifi->ifi_flags & IFF_LOOPBACK)) {
            bad("link-lo-flags", "IFF_LOOPBACK missing");
        }
        ok("link-lo");
    } else {
        bad("link-index-name", "unexpected link");
    }
}

static void test_links(void) {
    struct {
        struct nlmsghdr n;
        struct ifinfomsg i;
    } req;
    memset(&req, 0, sizeof(req));
    req.n.nlmsg_len = NLMSG_LENGTH(sizeof(req.i));
    req.n.nlmsg_type = RTM_GETLINK;
    req.n.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP | NLM_F_ACK;
    req.n.nlmsg_seq = 0x11110001u;
    req.i.ifi_family = AF_UNSPEC;
    if (send_req(&req, req.n.nlmsg_len, "link-send") != 0) {
        return;
    }
    unsigned char buf[BUF_SIZE];
    ssize_t n = recv_reply(buf, sizeof(buf), "link-recv");
    if (n < 0) {
        return;
    }
    int done = 0;
    int count = walk_reply(buf, n, req.n.nlmsg_seq, visit_link, NULL, &done, "link-reply", 1);
    if (count >= 2) {
        ok("link-dump-done");
    } else if (count >= 0) {
        bad("link-dump-count", "expected eth0 and lo");
    }
    if (have_mac) {
        info("ifname=eth0 index=%u mac=%02x:%02x:%02x:%02x:%02x:%02x",
             eth_index, eth_mac[0], eth_mac[1], eth_mac[2], eth_mac[3],
             eth_mac[4], eth_mac[5]);
    }
}

typedef struct {
    int saw_v4;
    int saw_ll;
    int saw_ga;
    int saw_lo4;
    int saw_lo6;
} addr_ctx;

static void visit_addr(struct nlmsghdr *nlh, void *arg) {
    addr_ctx *ctx = (addr_ctx *)arg;
    if (nlh->nlmsg_type != RTM_NEWADDR) {
        return;
    }
    if (NLMSG_PAYLOAD(nlh, 0) < (int)sizeof(struct ifaddrmsg)) {
        bad("addr-message-size", "short ifaddrmsg");
        return;
    }
    struct ifaddrmsg *ifa = (struct ifaddrmsg *)NLMSG_DATA(nlh);
    unsigned char addr[16];
    int alen = ifa->ifa_family == AF_INET ? 4 : 16;
    if (attr_addr(nlh, sizeof(*ifa), IFA_ADDRESS, addr, alen) != 0) {
        bad("addr-address-attr", "missing");
        return;
    }
    char label[IFNAMSIZ] = {0};
    (void)attr_str(nlh, sizeof(*ifa), IFA_LABEL, label, sizeof(label));
    char text[INET6_ADDRSTRLEN] = {0};
    inet_ntop(ifa->ifa_family, addr, text, sizeof(text));

    if (ifa->ifa_family == AF_INET && ifa->ifa_prefixlen == 24 &&
        ifa->ifa_index == eth_index && strcmp(label, "eth0") == 0 &&
        addr[0] == 10 && addr[1] == 0 && addr[2] == 2 && addr[3] == 15) {
        unsigned char bc[4];
        if (attr_addr(nlh, sizeof(*ifa), IFA_BROADCAST, bc, 4) == 0 &&
            bc[0] == 10 && bc[1] == 0 && bc[2] == 2 && bc[3] == 255) {
            ctx->saw_v4 = 1;
            have_v4 = 1;
            ok("addr-ipv4");
            info("addr=%s/%u dev=%s scope=%u", text, ifa->ifa_prefixlen, label,
                 ifa->ifa_scope);
        } else {
            bad("addr-ipv4-broadcast", "missing/wrong");
        }
    } else if (ifa->ifa_family == AF_INET6 && ifa->ifa_prefixlen == 64 &&
               ifa->ifa_index == eth_index && IN6_IS_ADDR_LINKLOCAL((struct in6_addr *)addr)) {
        memcpy(v6ll, addr, 16);
        have_v6ll = 1;
        ctx->saw_ll = 1;
        ok("addr-ipv6-linklocal");
        info("addr=%s/%u dev=%s scope=%u", text, ifa->ifa_prefixlen, label,
             ifa->ifa_scope);
    } else if (ifa->ifa_family == AF_INET6 && ifa->ifa_prefixlen == 64 &&
               ifa->ifa_index == eth_index && !IN6_IS_ADDR_LINKLOCAL((struct in6_addr *)addr)) {
        memcpy(v6ga, addr, 16);
        have_v6ga = 1;
        ctx->saw_ga = 1;
        ok("addr-ipv6-slaac");
        info("addr=%s/%u dev=%s scope=%u", text, ifa->ifa_prefixlen, label,
             ifa->ifa_scope);
    } else if (ifa->ifa_family == AF_INET && ifa->ifa_prefixlen == 8 &&
               ifa->ifa_index == lo_index && addr[0] == 127) {
        ctx->saw_lo4 = 1;
        ok("addr-loopback-v4");
    } else if (ifa->ifa_family == AF_INET6 && ifa->ifa_prefixlen == 128 &&
               ifa->ifa_index == lo_index && IN6_IS_ADDR_LOOPBACK((struct in6_addr *)addr)) {
        ctx->saw_lo6 = 1;
        ok("addr-loopback-v6");
    } else {
        bad("addr-unexpected", text);
    }
}

static void test_addrs(void) {
    struct {
        struct nlmsghdr n;
        struct ifaddrmsg a;
    } req;
    memset(&req, 0, sizeof(req));
    req.n.nlmsg_len = NLMSG_LENGTH(sizeof(req.a));
    req.n.nlmsg_type = RTM_GETADDR;
    req.n.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
    req.n.nlmsg_seq = 0x11110002u;
    req.a.ifa_family = AF_UNSPEC;
    if (send_req(&req, req.n.nlmsg_len, "addr-send") != 0) {
        return;
    }
    unsigned char buf[BUF_SIZE];
    ssize_t n = recv_reply(buf, sizeof(buf), "addr-recv");
    if (n < 0) {
        return;
    }
    addr_ctx ctx;
    memset(&ctx, 0, sizeof(ctx));
    int done = 0;
    (void)walk_reply(buf, n, req.n.nlmsg_seq, visit_addr, &ctx, &done, "addr-reply", 1);
    if (ctx.saw_v4 && ctx.saw_ll && ctx.saw_ga && ctx.saw_lo4 && ctx.saw_lo6) {
        ok("addr-dump-complete");
    } else {
        bad("addr-dump-complete", "missing family/scope");
    }
    if (have_v6ll && have_v6ga) {
        /* The SLAAC global must use the same modified-EUI-64 IID as the
         * link-local address derived from the NIC MAC. */
        check(memcmp(v6ll + 8, v6ga + 8, 8) == 0,
              "addr-slaac-iid-matches-linklocal", "IID mismatch");
        check(!(v6ga[0] == 0xfe && (v6ga[1] & 0xc0) == 0x80),
              "addr-slaac-global-not-linklocal", "global is fe80::/10");
    }
    if (have_mac && have_v6ll) {
        unsigned char iid[8];
        iid[0] = eth_mac[0] ^ 0x02;
        iid[1] = eth_mac[1];
        iid[2] = eth_mac[2];
        iid[3] = 0xff;
        iid[4] = 0xfe;
        iid[5] = eth_mac[3];
        iid[6] = eth_mac[4];
        iid[7] = eth_mac[5];
        check(memcmp(v6ll + 8, iid, 8) == 0,
              "addr-linklocal-eui64-from-mac", "IID not EUI-64");
    }
}

typedef struct {
    int saw_v4def;
    int saw_v4conn;
    int saw_v6def;
    int saw_v6link;
    int saw_lov4;
    int saw_lov6;
    int saw_llroute;
} route_ctx;

static void visit_route(struct nlmsghdr *nlh, void *arg) {
    route_ctx *ctx = (route_ctx *)arg;
    if (nlh->nlmsg_type != RTM_NEWROUTE) {
        return;
    }
    if (NLMSG_PAYLOAD(nlh, 0) < (int)sizeof(struct rtmsg)) {
        bad("route-message-size", "short rtmsg");
        return;
    }
    struct rtmsg *rtm = (struct rtmsg *)NLMSG_DATA(nlh);
    unsigned oif = 0;
    (void)attr_u32(nlh, sizeof(*rtm), RTA_OIF, &oif);
    if (rtm->rtm_table != RT_TABLE_MAIN) {
        bad("route-table", "not main");
        return;
    }
    unsigned char dst[16];
    unsigned char gw[16];
    unsigned char src[16];
    int have_dst = attr_addr(nlh, sizeof(*rtm), RTA_DST, dst,
                             rtm->rtm_family == AF_INET ? 4 : 16) == 0;
    int have_gw = attr_addr(nlh, sizeof(*rtm), RTA_GATEWAY, gw,
                            rtm->rtm_family == AF_INET ? 4 : 16) == 0;
    int have_src = attr_addr(nlh, sizeof(*rtm), RTA_PREFSRC, src,
                             rtm->rtm_family == AF_INET ? 4 : 16) == 0;

    if (rtm->rtm_family == AF_INET && rtm->rtm_dst_len == 0 && have_gw &&
        gw[0] == 10 && gw[1] == 0 && gw[2] == 2 && gw[3] == 2 &&
        oif == eth_index && rtm->rtm_protocol == RTPROT_BOOT) {
        ctx->saw_v4def = 1;
        have_v4def = 1;
        ok("route-ipv4-default");
    } else if (rtm->rtm_family == AF_INET && rtm->rtm_dst_len == 24 &&
               have_dst && dst[0] == 10 && dst[1] == 0 && dst[2] == 2 &&
               dst[3] == 0 && have_src && src[0] == 10 && src[1] == 0 &&
               src[2] == 2 && src[3] == 15 && oif == eth_index) {
        ctx->saw_v4conn = 1;
        have_v4conn = 1;
        ok("route-ipv4-connected");
    } else if (rtm->rtm_family == AF_INET6 && rtm->rtm_dst_len == 0 && have_gw &&
               gw[0] == 0xfe && (gw[1] & 0xc0) == 0x80 &&
               oif == eth_index && rtm->rtm_protocol == RTPROT_RA) {
        /* QEMU/slirp advertises fe80::2; accept any fe80:: router but print
         * the exact address for evidence. */
        char g[INET6_ADDRSTRLEN] = {0};
        inet_ntop(AF_INET6, gw, g, sizeof(g));
        ctx->saw_v6def = 1;
        have_v6def = 1;
        ok("route-ipv6-default");
        info("route=default via %s dev=eth0 proto=ra", g);
    } else if (rtm->rtm_family == AF_INET6 && rtm->rtm_dst_len == 64 &&
               have_dst && have_src && oif == eth_index &&
               memcmp(dst, v6ga, 8) == 0) {
        ctx->saw_v6link = 1;
        have_v6link = 1;
        ok("route-ipv6-slaac-prefix");
    } else if (rtm->rtm_family == AF_INET6 && rtm->rtm_dst_len == 64 &&
               have_dst && dst[0] == 0xfe && (dst[1] & 0xc0) == 0x80 &&
               oif == eth_index) {
        ctx->saw_llroute = 1;
        have_llroute = 1;
        ok("route-ipv6-linklocal-prefix");
    } else if (rtm->rtm_family == AF_INET && rtm->rtm_dst_len == 8 &&
               have_dst && dst[0] == 127 && oif == lo_index &&
               rtm->rtm_type == RTN_LOCAL) {
        ctx->saw_lov4 = 1;
        have_lov4 = 1;
        ok("route-loopback-v4");
    } else if (rtm->rtm_family == AF_INET6 && rtm->rtm_dst_len == 128 &&
               have_dst && IN6_IS_ADDR_LOOPBACK((struct in6_addr *)dst) &&
               oif == lo_index && rtm->rtm_type == RTN_LOCAL) {
        ctx->saw_lov6 = 1;
        have_lov6 = 1;
        ok("route-loopback-v6");
    } else {
        char d[INET6_ADDRSTRLEN] = {0};
        if (have_dst) {
            inet_ntop(rtm->rtm_family, dst, d, sizeof(d));
        }
        bad("route-unexpected", d);
    }
}

static void test_routes(void) {
    struct {
        struct nlmsghdr n;
        struct rtmsg r;
    } req;
    memset(&req, 0, sizeof(req));
    req.n.nlmsg_len = NLMSG_LENGTH(sizeof(req.r));
    req.n.nlmsg_type = RTM_GETROUTE;
    req.n.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
    req.n.nlmsg_seq = 0x11110003u;
    req.r.rtm_family = AF_UNSPEC;
    if (send_req(&req, req.n.nlmsg_len, "route-send") != 0) {
        return;
    }
    unsigned char buf[BUF_SIZE];
    ssize_t n = recv_reply(buf, sizeof(buf), "route-recv");
    if (n < 0) {
        return;
    }
    route_ctx ctx;
    memset(&ctx, 0, sizeof(ctx));
    int done = 0;
    (void)walk_reply(buf, n, req.n.nlmsg_seq, visit_route, &ctx, &done, "route-reply", 1);
    if (ctx.saw_v4def && ctx.saw_v4conn && ctx.saw_v6def && ctx.saw_v6link &&
        ctx.saw_lov4 && ctx.saw_lov6 && ctx.saw_llroute) {
        ok("route-dump-complete");
    } else {
        bad("route-dump-complete", "missing expected route");
    }
}

static void test_ack_and_errors(void) {
    struct {
        struct nlmsghdr n;
        struct ifinfomsg i;
    } req;
    memset(&req, 0, sizeof(req));
    req.n.nlmsg_len = NLMSG_LENGTH(sizeof(req.i));
    req.n.nlmsg_type = RTM_GETLINK;
    req.n.nlmsg_flags = NLM_F_REQUEST | NLM_F_ACK;
    req.n.nlmsg_seq = 0x11110004u;
    req.i.ifi_family = AF_UNSPEC;
    req.i.ifi_index = (int)eth_index;
    if (send_req(&req, req.n.nlmsg_len, "ack-send") != 0) {
        return;
    }
    unsigned char buf[BUF_SIZE];
    ssize_t n = recv_reply(buf, sizeof(buf), "ack-recv");
    if (n < 0) {
        return;
    }
    int off = 0, links = 0, ack = 0;
    while (off + (int)sizeof(struct nlmsghdr) <= n) {
        struct nlmsghdr *nlh = (struct nlmsghdr *)(buf + off);
        if (nlh->nlmsg_len < sizeof(*nlh) || off + (int)NLMSG_ALIGN(nlh->nlmsg_len) > n) {
            bad("ack-parse", "bad length");
            return;
        }
        if (nlh->nlmsg_seq != req.n.nlmsg_seq || nlh->nlmsg_pid != nl_pid) {
            bad("ack-seq-pid", "mismatch");
            return;
        }
        if (nlh->nlmsg_type == RTM_NEWLINK) {
            links++;
        } else if (nlh->nlmsg_type == NLMSG_ERROR) {
            struct nlmsgerr *e = (struct nlmsgerr *)NLMSG_DATA(nlh);
            if (NLMSG_PAYLOAD(nlh, 0) >= (int)sizeof(*e) && e->error == 0) {
                ack++;
            } else {
                bad("ack-error-value", "nonzero");
            }
        }
        off += NLMSG_ALIGN(nlh->nlmsg_len);
    }
    check(links == 1 && ack == 1, "ack-nondump-getlink",
          "expected one NEWLINK and one ACK");

    /* Unsupported family/type still gets an explicit negative error. */
    memset(&req, 0, sizeof(req));
    req.n.nlmsg_len = NLMSG_LENGTH(sizeof(req.i));
    req.n.nlmsg_type = RTM_GETNEIGH;
    req.n.nlmsg_flags = NLM_F_REQUEST | NLM_F_ACK;
    req.n.nlmsg_seq = 0x11110005u;
    if (send_req(&req, req.n.nlmsg_len, "neigh-send") != 0) {
        return;
    }
    n = recv_reply(buf, sizeof(buf), "neigh-recv");
    if (n < 0) {
        return;
    }
    struct nlmsghdr *nlh = (struct nlmsghdr *)buf;
    int good = nlh->nlmsg_type == NLMSG_ERROR &&
               nlh->nlmsg_seq == 0x11110005u &&
               NLMSG_PAYLOAD(nlh, 0) >= (int)sizeof(struct nlmsgerr);
    if (good) {
        struct nlmsgerr *e = (struct nlmsgerr *)NLMSG_DATA(nlh);
        good = e->error == -EOPNOTSUPP;
    }
    check(good, "error-unsupported-eopnotsupp", "wrong type/errno");

    /* Short nlmsg_len must produce EINVAL, not read past the request. */
    unsigned char shortreq[16];
    memset(shortreq, 0, sizeof(shortreq));
    struct nlmsghdr *sn = (struct nlmsghdr *)shortreq;
    sn->nlmsg_len = 8;
    sn->nlmsg_type = RTM_GETLINK;
    sn->nlmsg_flags = NLM_F_REQUEST;
    sn->nlmsg_seq = 0x11110006u;
    if (send_req(shortreq, sizeof(shortreq), "short-send") != 0) {
        return;
    }
    n = recv_reply(buf, sizeof(buf), "short-recv");
    if (n < 0) {
        return;
    }
    nlh = (struct nlmsghdr *)buf;
    good = nlh->nlmsg_type == NLMSG_ERROR &&
           nlh->nlmsg_seq == 0x11110006u &&
           NLMSG_PAYLOAD(nlh, 0) >= (int)sizeof(struct nlmsgerr);
    if (good) {
        struct nlmsgerr *e = (struct nlmsgerr *)NLMSG_DATA(nlh);
        good = e->error == -EINVAL;
    }
    check(good, "error-short-header-einval", "wrong type/errno");
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    nl_fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    if (nl_fd < 0) {
        printf("NETLINK-GUEST-FAIL failures=1 socket errno=%d\n", errno);
        return 1;
    }
    ok("socket-af-netlink-route");

    struct sockaddr_nl sa;
    memset(&sa, 0, sizeof(sa));
    sa.nl_family = AF_NETLINK;
    if (bind(nl_fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        bad("bind", strerror(errno));
    } else {
        ok("bind");
    }
    memset(&sa, 0, sizeof(sa));
    socklen_t sl = sizeof(sa);
    if (getsockname(nl_fd, (struct sockaddr *)&sa, &sl) != 0 ||
        sa.nl_family != AF_NETLINK || sa.nl_pid == 0 || sl != sizeof(sa)) {
        bad("getsockname-pid", "missing/zero PID");
    } else {
        nl_pid = sa.nl_pid;
        ok("getsockname-pid");
        info("netlink-pid=%u", nl_pid);
    }

    int type = 0;
    socklen_t tl = sizeof(type);
    if (getsockopt(nl_fd, SOL_SOCKET, SO_DOMAIN, &type, &tl) == 0 &&
        type == AF_NETLINK) {
        ok("so-domain-af-netlink");
    } else {
        bad("so-domain-af-netlink", "wrong domain");
    }
    type = 0;
    tl = sizeof(type);
    if (getsockopt(nl_fd, SOL_SOCKET, SO_TYPE, &type, &tl) == 0 &&
        type == SOCK_RAW) {
        ok("so-type-sock-raw");
    } else {
        bad("so-type-sock-raw", "wrong type");
    }

    test_links();
    test_addrs();
    test_routes();
    test_ack_and_errors();
    close(nl_fd);

    if (fails == 0) {
        printf("NETLINK-GUEST-OK failures=0\n");
        return 0;
    }
    printf("NETLINK-GUEST-FAIL failures=%d\n", fails);
    return 1;
}
