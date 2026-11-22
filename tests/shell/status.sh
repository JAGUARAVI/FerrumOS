echo BEGIN-status
true
echo "t=$?"
false
echo "f=$?"
! true
echo "n=$?"
( exit 7 )
echo "sub=$?"
f() { return 3; }
f
echo "ret=$?"
if false; then echo no; fi
echo "if=$?"
echo END-status
exit 5
