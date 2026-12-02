// A Linux task must be able to run the Linux-task shell at /bin/sh.
// Node's execSync uses `/bin/sh -c`; the kernel resolves it to /disk/bin/sh
// while native tasks keep the initrd's native /bin/sh.
import { execSync, execFileSync } from 'node:child_process';

const a = execSync('echo CLI-SHELL-OK', { encoding: 'utf8' }).trim();
console.log(a);
const b = execFileSync('/bin/sh', ['-c', 'echo CLI-SHELL-ARGV-OK'],
  { encoding: 'utf8' }).trim();
console.log(b);
// A script with `#!/bin/sh` must resolve its interpreter the same way.
const c = execFileSync('/disk/cli/guest/shebang_probe.sh',
  { encoding: 'utf8' }).trim();
console.log(c);
console.log('CLI-SHELL-RESULT PASS');
