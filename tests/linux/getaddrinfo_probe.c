/* glibc getaddrinfo probe: /etc/hosts and DNS through Linux AF_INET sockets. */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <netdb.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>

static int lookup(const char *name, const char *label) {
    struct addrinfo hints;
    struct addrinfo *res = NULL;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    int r = getaddrinfo(name, "80", &hints, &res);
    if (r != 0) {
        printf("GETADDRINFO-%s-FAIL %s\n", label, gai_strerror(r));
        return 1;
    }
    char ip[INET_ADDRSTRLEN] = "?";
    struct sockaddr_in *sin = (struct sockaddr_in *)res->ai_addr;
    inet_ntop(AF_INET, &sin->sin_addr, ip, sizeof(ip));
    printf("GETADDRINFO-%s-OK %s\n", label, ip);
    freeaddrinfo(res);
    return 0;
}

int main(void) {
    int fail = 0;
    fail += lookup("localhost", "HOSTS");
    fail += lookup("example.com", "DNS");
    printf(fail ? "GETADDRINFO-FAIL\n" : "GETADDRINFO-OK\n");
    return fail ? 1 : 0;
}
