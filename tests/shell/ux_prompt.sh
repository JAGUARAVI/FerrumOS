# Interactive UX checks used by posix_core_test.py.  This file is not part of
# the dash-oracle script list: it drives a nested `/bin/sh -i` through a pipe
# to observe the PS1 escapes, including the FerrumOS `\?` last-status escape.
export PS1='[\?]\$ '
printf 'false\necho status=$?\nexit\n' | /bin/sh -i
echo UX-PROMPT-END
