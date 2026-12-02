// Real git + ripgrep through the FerrumOS Linux ABI, driven from Node so
// there is no native-ABI coreutils dependency.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

const home = process.env.HOME;
const repo = path.join(home, 'git-probe');
fs.rmSync(repo, { recursive: true, force: true });
fs.mkdirSync(repo, { recursive: true });
const env = {
  ...process.env,
  HOME: home,
  GIT_EXEC_PATH: '/disk/cli/git/libexec/git-core',
  GIT_TEMPLATE_DIR: '/disk/cli/git/share/git-core/templates',
  GIT_CONFIG_NOSYSTEM: '1',
  GIT_AUTHOR_NAME: 'CLI Agents',
  GIT_AUTHOR_EMAIL: 'cli-agents@ferrum.invalid',
  GIT_COMMITTER_NAME: 'CLI Agents',
  GIT_COMMITTER_EMAIL: 'cli-agents@ferrum.invalid',
};
function git(args, opts = {}) {
  return execFileSync('/disk/cli/git/bin/git', args,
    { cwd: repo, env, encoding: 'utf8', ...opts }).trim();
}
git(['init', '-q']);
fs.writeFileSync(path.join(repo, 'needle.txt'), 'needle\n');
git(['add', 'needle.txt']);
git(['commit', '-qm', 'cli-agents probe']);
const hash = git(['rev-parse', '--short', 'HEAD']);
console.log(`CLI-GIT-OK ${hash}`);
const rg = execFileSync('/disk/cli/bin/rg',
  ['--no-config', '--line-number', 'needle', 'needle.txt'],
  { cwd: repo, env, encoding: 'utf8' }).trim();
console.log(`CLI-RG-OK ${rg}`);
const log = git(['log', '--oneline']);
console.log(`CLI-GIT-LOG ${log}`);
console.log('CLI-GIT-RESULT PASS');
