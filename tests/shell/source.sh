echo BEGIN-source
set -- outer1 outer2
X=outer
. /disk/shell/lib.sh
echo "after=$X/$1/$2"
echo END-source
