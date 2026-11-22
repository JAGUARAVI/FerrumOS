echo BEGIN-redir
echo one > /disk/shell-r1
printf 'two\n' >> /disk/shell-r1
{ read x; read y; } < /disk/shell-r1
echo "$x/$y"
{ echo out1; echo out2; } > /disk/shell-r2
{ read a; read b; } < /disk/shell-r2
echo "$a/$b"
echo err 2> /disk/shell-r3 >&2
read e < /disk/shell-r3
echo "e=$e"
{ echo out; echo err >&2; } > /disk/shell-r5 2>&1
{ read a; read b; } < /disk/shell-r5
echo "$a/$b"
test -s /disk/shell-r1 && echo nonempty
echo END-redir
