# Real bash loadable-builtin matrix, run by a real dynamic /bin/bash under the
# FerrumOS Linux ABI.  Every check prints a marker the host test asserts on.
# Only bash builtins are used: the FerrumFS image has no grep/cat utilities.
echo "BASH-VERSION=$BASH_VERSION"
echo "BASH-VERSINFO=${BASH_VERSINFO[0]}.${BASH_VERSINFO[1]}.${BASH_VERSINFO[2]}"

# 1. No-API plugin: enable -f, invoke, success status, load hook.
enable -f /disk/plugins/hello.so hello
echo "HELLO-ENABLE-STATUS=$?"
hello
echo "HELLO-STATUS=$?"

# 2. Unload the object (runs hello_builtin_unload), then load and run again.
enable -d hello
echo "HELLO-DELETE-STATUS=$?"
enable -f /disk/plugins/hello.so hello
echo "HELLO-RELOAD-ENABLE-STATUS=$?"
hello
echo "HELLO-RELOAD-STATUS=$?"

# 3. Plugin that calls the exported bash helper builtin_error plus libc printf.
enable -f /disk/plugins/hello_api.so api
echo "API-ENABLE-STATUS=$?"
api XYZ
echo "API-STATUS=$?"

# 4. Second independent object walking WORD_LIST and returning a status.
enable -f /disk/plugins/second.so second
echo "SECOND-ENABLE-STATUS=$?"
second a
echo "SECOND-ONE-STATUS=$?"
second a b
echo "SECOND-TWO-STATUS=$?"

# 5. help uses the struct builtin long_doc/short_doc fields.
help hello >/tmp/hello-help.txt 2>&1
echo "HELP-STATUS=$?"
doc=$(</tmp/hello-help.txt)
case "$doc" in
  *"FerrumOS real-bash loadable builtin fixture"*) echo "HELP-DOC-STATUS=0" ;;
  *) echo "HELP-DOC-STATUS=1" ;;
esac

# 6. enable -a must list the loaded builtins.
list=$(enable -a)
echo "ENABLE-LIST-STATUS=$?"
case "$list" in
  *$'\n'"enable hello"$'\n'*|"enable hello"$'\n'*) echo "ENABLE-LIST-HELLO-STATUS=0" ;;
  *) echo "ENABLE-LIST-HELLO-STATUS=1" ;;
esac
case "$list" in
  *$'\n'"enable second"$'\n'*) echo "ENABLE-LIST-SECOND-STATUS=0" ;;
  *) echo "ENABLE-LIST-SECOND-STATUS=1" ;;
esac

# 7. A valid ELF shared object with no NAME_struct must be rejected.
msg=$(enable -f /disk/plugins/no_such_struct.so missing 2>&1)
echo "MISSING-SYMBOL-STATUS=$?"
case "$msg" in
  *missing_struct*) echo "MISSING-SYMBOL-MSG-STATUS=0" ;;
  *) echo "MISSING-SYMBOL-MSG-STATUS=1; msg=$msg" ;;
esac

# 8. A non-ELF file must be rejected cleanly.
enable -f /disk/plugins/bad.so bad >/tmp/bad.out 2>&1
echo "BAD-ELF-STATUS=$?"

# 9. A missing file must be rejected cleanly.
enable -f /disk/plugins/absent.so absent >/tmp/absent.out 2>&1
echo "MISSING-FILE-STATUS=$?"

# 10. Delete every plugin and prove the builtins are gone.
enable -d api
enable -d second
enable -d hello
echo "DELETE-ALL-STATUS=$?"
list2=$(enable -a)
case "$list2" in
  *$'\n'"enable hello"$'\n'*) echo "HELLO-GONE-STATUS=1" ;;
  *) echo "HELLO-GONE-STATUS=0" ;;
esac
case "$list2" in
  *$'\n'"enable second"$'\n'*) echo "SECOND-GONE-STATUS=1" ;;
  *) echo "SECOND-GONE-STATUS=0" ;;
esac

echo "PLUGIN-CASES-DONE"
