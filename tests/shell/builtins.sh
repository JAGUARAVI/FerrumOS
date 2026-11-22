echo BEGIN-builtins
echo "a b" 'c d'
printf '%s:%03d:%x\n' x 7 255
X=hello
echo "$X ${X:-no} ${Y:-def} ${#X}"
export Z=zed
echo "Z=$Z"
unset Z
echo "Z=${Z-unset}"
set -- one two three
echo "$# $1 $2 $3"
shift
echo "$# $1 $2"
f() { echo "func:$1:$#"; return 7; }
f arg
echo "status=$?"
if false; then echo bad; elif true; then echo elif-ok; else echo bad2; fi
i=0
while [ $i -lt 3 ]; do echo "w$i"; i=$((i+1)); done
until [ $i -eq 0 ]; do i=$((i-1)); done
echo "i=$i"
for x in a b c; do echo "f$x"; done
for x; do echo "p$x"; done
case two in one) echo one;; two|three) echo two-three;; *) echo other;; esac
test 3 -gt 2 && echo test-true
[ -n abc ] && echo bracket-true
echo END-builtins
