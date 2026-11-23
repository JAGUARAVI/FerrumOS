echo BEGIN-features
cd /
alias greet='echo ALIAS-OK'
greet one two
alias greet
unalias greet
greet one 2>/dev/null
echo "alias-status=$?"
x=global
f() { local x=local y=two; echo "f:$x:$y"; g; }
g() { echo "g:$x"; }
f
echo "outer:$x"
readonly R=immutable
echo "ro:$R"
readonly
set -- -a -b val -c x y
while getopts "ab:c" o; do
  case $o in
    a) echo opt-a;;
    b) echo "opt-b=$OPTARG";;
    c) echo opt-c;;
    ?) echo opt-unknown;;
  esac
done
echo "optind=$OPTIND"
shift $((OPTIND - 1))
echo "rest=$*"
OPTIND=1
set -- -z
getopts "ab" o 2>/dev/null
echo "unknown=$? o=$o"
OPTIND=1
set -- -b
getopts "ab:" o 2>/dev/null
echo "missing=$? o=$o"
OPTIND=1
set -- -z
getopts ":ab" o 2>/dev/null
echo "silent=$? o=$o arg=$OPTARG"
CDPATH=/disk
cd shell 2>/dev/null
pwd
cd /disk
echo END-features
