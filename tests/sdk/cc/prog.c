#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>

struct point { int x, y; };
static int cmp(const void *a, const void *b) {
    const struct point *pa = a, *pb = b;
    return (pa->x - pb->x) ?: (pa->y - pb->y);
}
static int add(int a, int b) { return a + b; }
typedef int (*binop)(int, int);

static double mean(const double *v, int n) {
    double s = 0;
    for (int i = 0; i < n; i++) s += v[i];
    return s / n;
}

int main(void) {
    struct point pts[] = { {3,1}, {1,2}, {2,3}, {1,1} };
    int n = sizeof pts / sizeof pts[0];
    qsort(pts, n, sizeof pts[0], cmp);
    printf("sorted:");
    for (int i = 0; i < n; i++) printf(" (%d,%d)", pts[i].x, pts[i].y);
    printf("\n");

    binop f = add;
    printf("fnptr 20+22=%d\n", f(20, 22));

    char *s = malloc(64);
    snprintf(s, 64, "%s-%d", "tcc", 42);
    printf("string=%s len=%zu\n", s, strlen(s));
    free(s);

    double v[] = { 1.5, 2.5, 3.0, 4.0 };
    printf("mean=%.3f sqrt=%.4f\n", mean(v, 4), sqrt(2.0));

    FILE *fp = fopen("/disk/tcc-note.txt", "w");
    if (!fp) { printf("fopen failed\n"); return 1; }
    fprintf(fp, "written by a guest-compiled program\n");
    fclose(fp);
    fp = fopen("/disk/tcc-note.txt", "r");
    char line[128] = {0};
    fgets(line, sizeof line, fp);
    fclose(fp);
    printf("file=%s", line);

    long sum = 0;
    for (int i = 1; i <= 100; i++) sum += i;
    printf("sum=%ld\n", sum);
    printf("PROG OK\n");
    return 0;
}
