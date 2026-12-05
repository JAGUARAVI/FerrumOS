/* qs-nssprobe: test the glibc NSS calls Qt's QStandardPaths uses.
 *
 * A hang here (rather than an error) is what makes QuickShell appear to
 * stall after "Saving logs": QStandardPaths::writableLocation(HomeLocation)
 * resolves the uid through getpwuid_r, which reads /etc/nsswitch.conf and
 * opens the configured databases.
 */
#include <pwd.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

int main(void)
{
    printf("QS-NSS uid=%d\n", (int)getuid());
    fflush(stdout);

    struct passwd *pw = getpwuid(getuid());
    printf("QS-NSS getpwuid %s\n", pw ? pw->pw_name : "(null)");
    fflush(stdout);

    pw = getpwnam("root");
    printf("QS-NSS getpwnam %s\n", pw ? pw->pw_name : "(null)");
    fflush(stdout);

    const char *home = getenv("HOME");
    printf("QS-NSS HOME %s\n", home ? home : "(null)");
    fflush(stdout);

    printf("QS-NSS DONE\n");
    return 0;
}
