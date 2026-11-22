echo BEGIN-expand
HOME=/home/test; export HOME
X=abc
echo "$X"
echo '${X}'
echo ${X#a} ${X%bc} ${#X}
echo ${UNSET:-default} ${UNSET-default}
echo "${NEW:=assigned}" "$NEW"
Y=
echo "${Y:-colon-default}" "${Y-noncolon}"
echo $((2 + 3 * 4)) $(( (2+3)*4 )) $((1<<4)) $((7/2)) $((7%2))
n=2
echo $((n+1))
echo $(printf sub)
echo `printf bt`
echo "a b" c
IFS=:
X=a:b:c
for i in $X; do echo "i=$i"; done
IFS=' '
echo ~
echo /etc/mot*
printf '%s\n' "$@"
echo END-expand
