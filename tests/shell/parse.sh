echo BEGIN-parse
if true; then
  if false; then echo no; else echo nested-else; fi
fi
while false; do echo no; done
until true; do echo no; done
for a in 1 2; do for b in x y; do echo "$a$b"; done; done
case abc in a*) echo star;; *) echo other;; esac
f() { for q in "$@"; do echo "q=$q"; done; }
f "a b" c
g() { echo "g:$*"; }
g "a b" c
echo "and:$(true && echo yes || echo no)"
false || echo or-ok
true && echo and-ok
! false && echo not-ok
( echo subshell; X=inner; echo "in=$X" )
echo "out=${X-unset}"
{ echo brace; }
echo END-parse
