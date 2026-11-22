echo BEGIN-heredoc
X=world
read a b <<EOF
hello $X
EOF
echo "$a/$b"
while read line; do echo "L:$line"; done <<EOF
one
two
EOF
read v <<'EOF'
$X not expanded
EOF
echo "$v"
echo END-heredoc
