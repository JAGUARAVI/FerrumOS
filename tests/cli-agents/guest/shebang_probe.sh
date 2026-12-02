#!/bin/sh
# A Linux script must resolve its interpreter through the staged Linux tree
# (#!/bin/sh -> /disk/bin/sh), not the initrd's native /bin/sh.
echo CLI-SHEBANG-OK
