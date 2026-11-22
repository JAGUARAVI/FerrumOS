PATH=/disk/bin
export PATH
echo DASH-START
echo hi | cat
echo DASH-PIPE-OK
echo DASH-REDIR-DATA > /disk/dash-redir.txt
cat /disk/dash-redir.txt
/disk/bin/echo DASH-EXTERNAL-OK
exit 0
