echo BEGIN-cwd
pwd
cd /disk
pwd
cd shell
pwd
cd ..
pwd
cd /
pwd
cd /no-such-dir 2> /disk/cwd-err
echo "cdstatus=$?"
test -s /disk/cwd-err && echo errnonempty
echo END-cwd
