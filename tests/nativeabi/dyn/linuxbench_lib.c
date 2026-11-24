/* Linux-ABI control for the native dynamic-link benchmark.
 *
 * Built as an ordinary glibc shared object and loaded by the host's real
 * ld-linux-x86-64.so.2 through FerrumOS's Linux ABI.  The function body
 * matches libferrumdemo.so's demo_counter_add so the call overhead measured
 * by linuxbench.c is directly comparable to the native probe's PLT loop.
 */
static unsigned long counter = 3;

unsigned long bench_add(unsigned long x)
{
    counter += x;
    return counter;
}
