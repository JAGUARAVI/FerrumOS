// A Linux task must be able to run the Linux-task shell at /bin/sh.
// Node's execSync uses `/bin/sh -c`; the kernel resolves it to /disk/bin/sh
// while native tasks keep the initrd's native /bin/sh.
import { execSync, execFileSync } from 'node:child_process';

const a = execSync('echo CLI-SHELL-OK', { encoding: 'utf8' }).trim();
console.log(a);
const b = execFileSync('/bin/sh', ['-c', 'echo CLI-SHELL-ARGV-OK'],
  { encoding: 'utf8' }).trim();
console.log(b);
console.log('CLI-SHELL-RESULT PASS');
