echo BEGIN-control
for i in 1 2 3; do
  if [ $i = 2 ]; then continue; fi
  echo "c$i"
done
for i in 1 2 3; do
  if [ $i = 2 ]; then break; fi
  echo "b$i"
done
f() { echo start; return 4; echo no; }
f
echo "r=$?"
g() { echo G; }
g
echo END-control
