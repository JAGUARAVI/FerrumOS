/* dnsprobe: check the FerrumOS Linux ABI DNS path (getaddrinfo + raw UDP). */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <netdb.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

static void probe(const char *name, int family, int flags) {
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = family;
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_flags = flags;
    int e = getaddrinfo("example.com", "80", &hints, &res);
    printf("DNS-GETADDRINFO %s family=%d flags=%#x rc=%d (%s)", name, family, flags,
           e, gai_strerror(e));
    if (e == 0 && res) {
        char b[64];
        struct sockaddr_in *sin = (struct sockaddr_in *)res->ai_addr;
        if (res->ai_family == AF_INET) {
            inet_ntop(AF_INET, &sin->sin_addr, b, sizeof b);
            printf(" addr=%s family=%d", b, res->ai_family);
        } else {
            printf(" family=%d", res->ai_family);
        }
        freeaddrinfo(res);
    }
    printf("\n");
}

int main(void) {
    probe("inet", AF_INET, 0);
    probe("unspec", AF_UNSPEC, 0);
    probe("unspec-addrconfig", AF_UNSPEC, AI_ADDRCONFIG);
    probe("inet-addrconfig", AF_INET, AI_ADDRCONFIG);

    int s = socket(AF_INET, SOCK_DGRAM, 0);
    if (s < 0) { perror("socket"); return 1; }
    struct timeval tv = { 3, 0 };
    setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons(53);
    inet_pton(AF_INET, "10.0.2.3", &a.sin_addr);
    unsigned char q[] = {
        0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        7, 'e', 'x', 'a', 'm', 'p', 'l', 'e', 3, 'c', 'o', 'm', 0,
        0x00, 0x01, 0x00, 0x01
    };
    ssize_t w = sendto(s, q, sizeof q, 0, (struct sockaddr *)&a, sizeof a);
    printf("DNS-UDP-SENT %zd\n", w);
    unsigned char rb[512];
    int n = recv(s, rb, sizeof rb, 0);
    printf("DNS-UDP-RECV %d\n", n);
    close(s);
    return 0;
}
