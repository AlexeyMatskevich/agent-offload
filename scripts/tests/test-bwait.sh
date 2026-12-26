#!/usr/bin/env bash
# bwait tests on real background processes. Everything in one call: in the Claude Code sandbox
# detached processes die together with the Bash call.
set -u
B=${BIN:-$(cd "$(dirname "$0")/../bin" && pwd)}/bwait
export BWAIT_DIR=$(mktemp -d "${TMPDIR:-/tmp}/bwait-test.XXXX")
W=$BWAIT_DIR/w; mkdir -p "$W"
pass=0 fail=0 fails=
failed() { fail=$((fail+1)); fails+="FAIL $1"$'\n'; echo "FAIL $1"; }
expect() { # name expected_code actual_code output [regex on output]
  local ok=1 re=${5:-} nl=$'\n'; re=${re//\\n/$nl}; [ "$3" = "$2" ] || ok=0
  if [ -n "$re" ] && ! [[ $4 =~ $re ]]; then ok=0; fi
  if [ $ok = 1 ]; then pass=$((pass+1)); echo "PASS $1 (rc=$3)"; else failed "$1: expected rc=$2 and /${5:-}/, got rc=$3"$'\n'"$(printf '%s\n' "$4" | sed 's/^/    /')"; fi
}

# 1. start + waiting for a successful job: sleep and writing to the log
"$B" start ok -- 'for i in 1 2 3; do echo "step $i"; sleep 1; done; echo "tests 12 passed"' >/dev/null
out=$("$B" ok --max 30 --tail 2); expect start-ok 0 $? "$out" 'DONE.*exit 0[^\n]*\n--- log tail \(2\) ---\nstep 3\ntests 12 passed'

# 2. failed job: exit 1, the real code 7 in the text
"$B" start bad -- bash -c 'echo boom; sleep 1; exit 7' >/dev/null
out=$("$B" bad --max 30); expect start-fail 1 $? "$out" 'exit 7'

# 3. --max limit: 75 and "call again", then a repeated call waits it out
"$B" start long -- bash -c 'echo begin; sleep 6; echo end' >/dev/null
out=$("$B" long --max 2); expect max-75 75 $? "$out" 'STILL RUNNING.*Run the same command again.*\nlast line: begin'
out=$("$B" long --max 30 --tail 1); expect max-again 0 $? "$out" 'DONE.*\nend$'

# 4. foreign PID (not a child of bwait): code unknown
( sleep 3 ) & p=$!
out=$("$B" --pid $p --max 30); expect pid 0 $? "$out" 'exit code unknown'
wait $p
# the state ps shows changes when the process becomes a session leader
( sleep 1; exec setsid sleep 2 ) & p=$!
out=$("$B" --pid $p --max 30); rc=$?; kill -0 $p 2>/dev/null && rc="$rc, process still alive"
expect pid-setsid 0 "$rc" "$out" 'exit code unknown'
wait $p

# 5. .done file and --code-file with the text "exit 3"
( sleep 2; echo "exit 3" > "$W/x.done" ) &
out=$("$B" --file "$W/x.done" --code-file "$W/x.done" --max 30); expect done-file 1 $? "$out" 'exit 3'

# 6. a log line arriving in parts (no newline in the middle)
: > "$W/srv.log"
( sleep 1; printf 'VITE v8 Rea' >> "$W/srv.log"; sleep 2; printf 'dy in 300 ms\nmore\n' >> "$W/srv.log" ) &
out=$("$B" --log "$W/srv.log" --until 'Ready in' --max 30 --tail 0); expect until-partial 0 $? "$out" 'DONE'
wait

# 7. --fail fires before --until
: > "$W/run.log"
( sleep 1; echo "Error: port 3000 is in use" >> "$W/run.log"; sleep 5; echo "Ready in" >> "$W/run.log" ) & p=$!
out=$("$B" --log "$W/run.log" --until 'Ready in' --fail '^Error' --max 30); expect fail-re 3 $? "$out" 'STOPPED.*\nline: Error: port'
kill $p 2>/dev/null; wait 2>/dev/null

# 8. job killed before writing its code: 4
"$B" start killed -- sleep 30 >/dev/null
read -r kp _ < "$BWAIT_DIR/killed.pid" && [[ $kp =~ ^[1-9][0-9]+$ ]] && {
  for _ in {1..100}; do kill -0 -- "-$kp" 2>/dev/null && break; sleep 0.1; done   # setsid may start slowly on a busy machine
  kill -KILL -- "-$kp"   # only the test session created by setsid
}
out=$("$B" killed --max 30); expect vanished 4 $? "$out" 'vanished without an exit code'

# 9. several jobs at once: one failed -> 1, a code for each
"$B" start a -- bash -c 'sleep 1; exit 0' >/dev/null
"$B" start b -- bash -c 'sleep 2; exit 5' >/dev/null
out=$("$B" a b --max 30 --tail 0); expect multi 1 $? "$out" 'a: exit 0\n  b: exit 5'

# 10. --any: the first one is enough
( sleep 1; touch "$W/first" ) &
out=$("$B" --any --file "$W/first" --file "$W/never" --max 30); expect any 0 $? "$out" 'DONE'
wait

# 11. heartbeat (minimum lowered for the test only)
"$B" start hb -- bash -c 'for i in 1 2 3 4 5; do echo "tick $i"; sleep 1; done' >/dev/null
out=$(BWAIT_MIN_BEAT=2 "$B" hb --beat 2 --max 30 --tail 0); expect beat 0 $? "$out" 'bwait: running [0-9]+s · tick'
n=0; while IFS= read -r x; do [[ $x == 'bwait: running'* ]] && n=$((n+1)); done <<< "$out"; [ "$n" -le 3 ] && { pass=$((pass+1)); echo "PASS beat-rate ($n lines in ~5 s)"; } || failed "beat-rate $n"

# 12. --grep instead of the tail, truncation of long lines
"$B" start g -- bash -c 'echo "ok 1 - a"; echo "not ok 2 - b"; printf "%0500d\n" 0; echo "# pass 1"; echo "# fail 1"' >/dev/null
out=$("$B" g --grep '^(not ok|# (pass|fail))' --max 30 --width 50); expect grep 0 $? "$out" 'not ok 2 - b\n# pass 1\n# fail 1$'
out=$("$B" g --max 30 --tail 3 --width 40); expect width 0 $? "$out" '0{40}…'

# 13. combined with run-summary: its summary is the last lines of the job log
if command -v run-summary >/dev/null; then
  export RUN_SUMMARY_DIR=$BWAIT_DIR/runs
  "$B" start q -- run-summary --no-digest --tag bwait-test -- 'echo "ℹ tests 3"; echo "ℹ pass 3"; sleep 2' >/dev/null
  out=$("$B" q --max 60 --tail 6); expect run-summary 0 $? "$out" 'run-summary: exit 0'
else echo "SKIP run-summary (not in PATH)"; fi

# 14. argument errors
out=$("$B" 2>&1); expect usage 2 $? "$out" 'nothing to wait for'
out=$("$B" --max x --file y 2>&1); expect usage-num 2 $? "$out" 'expected a number'

# 15. edge cases found during review
# 15a. --any by names: one job still running is not a failure
"$B" start a2 -- 'sleep 1' >/dev/null; "$B" start b2 -- 'sleep 8' >/dev/null
out=$("$B" a2 b2 --any --max 30 --tail 0); expect any-names 0 $? "$out" 'a2: exit 0\n  b2: still running'
# 15b. .done created empty and written later: the code is not lost
( sleep 1; : > "$W/r.done"; sleep 1.5; echo "exit 5" > "$W/r.done" ) &
out=$("$B" --file "$W/r.done" --code-file "$W/r.done" --max 30); expect done-race 1 $? "$out" 'exit 5'; wait
# 15c. a date before the code in .done: the number after "exit" is taken
echo "2026-12-19 finished, exit 0" > "$W/d.done"
out=$("$B" --file "$W/d.done" --code-file "$W/d.done" --max 5); expect done-date 0 $? "$out" 'exit 0'
echo "готово, код выхода: 4" > "$W/ru.done"   # legacy Russian .done files are still parsed
out=$("$B" --file "$W/ru.done" --code-file "$W/ru.done" --max 5); expect done-ru 1 $? "$out" 'DONE.*exit 4'
echo "finished" > "$W/e.done"
out=$("$B" --file "$W/e.done" --code-file "$W/e.done" --max 5); expect done-nocode 0 $? "$out" 'no exit code in [^:]*: "finished'
# 15d. a zombie counts as finished
if command -v perl >/dev/null; then
  perl -e 'my $p=fork(); if(!$p){exit 0} print $p; close STDOUT; sleep 6; waitpid($p,0)' > "$W/z" & pp=$!; sleep 1; z=$(cat "$W/z")
  out=$("$B" --pid "$z" --max 4 --tail 0); expect zombie 0 $? "$out" 'DONE'; wait $pp
fi
# 15e. path with spaces and Cyrillic, last line without a trailing newline
mkdir -p "$W/мой каталог"; printf 'старт\nготово: 3 из 3' > "$W/мой каталог/лог 1.log"
( sleep 1; printf '\n' >> "$W/мой каталог/лог 1.log" ) &
out=$("$B" --log "$W/мой каталог/лог 1.log" --until 'готово' --max 10 --tail 1); expect cyr-space 0 $? "$out" 'log tail \(1\) ---\nготово: 3 из 3$'; wait
"$B" start nl -- printf '%s|' "a b" "в г" >/dev/null
out=$("$B" nl --max 10 --tail 1); expect no-trailing-nl 0 $? "$out" 'a b\|в г\|$'
# 15f. old error line: without --new stop at once, with --new wait for new lines
printf 'Error: старое\n' > "$W/o.log"; ( sleep 1; echo "DONE" >> "$W/o.log" ) &
out=$("$B" --log "$W/o.log" --until DONE --fail '^Error' --max 10 --tail 0); expect old-fail 3 $? "$out" 'with --new'
out=$("$B" --log "$W/o.log" --until DONE --fail '^Error' --new --max 10 --tail 0); expect new-flag 0 $? "$out" 'DONE'; wait
# 15g. CR progress, ANSI and NUL in the output
printf '10%%\r50%%\r\e[32m100%% ok\e[0m\na\0b\n' > "$W/c.log"
out=$("$B" --log "$W/c.log" --until ok --max 5 --tail 2 2>&1); expect cr-ansi-nul 0 $? "$out" 'log tail \(2\) ---\n100% ok\nab$'
# 15h. flag without a value; typo in the directory
out=$("$B" --pid 2>&1); expect flag-noval 2 $? "$out" 'value required'
out=$("$B" --file "$W/нет такого/x.done" --max 1 2>&1); expect typo-dir 75 $? "$out" 'warning: no directory'
# 15i. PID reuse: .pid stores starttime, a foreign process with the same PID is not the job
"$B" start reuse -- 'sleep 1' >/dev/null; sleep 2; read -r rp _ < "$BWAIT_DIR/reuse.pid"; rm -f "$BWAIT_DIR/reuse.code"
echo "$$ 1" > "$BWAIT_DIR/reuse.pid"   # PID of a live process (this shell), but a different starttime
out=$("$B" reuse --max 5 --tail 0); expect pid-reuse 4 $? "$out" 'vanished without an exit code'

# The scripts package can be tested without installing the Rust package.
for name in run-summary qrun; do
  printf '#!%s\nprintf "%%s\\n" "${0##*/}" "$@"\nexit 76\n' "$(command -v bash)" > "$W/$name"
  chmod +x "$W/$name"
done
out=$(PATH="$W:$PATH" "$B" --run unique-14 --after 2 --max 0)
expect watch 76 $? "$out" '^run-summary\n--wait\nunique-14\n--after\n2\n--max\n0$'
out=$(PATH="$W:$PATH" "$B" --qrun unique-14)
expect watch-old-name 76 $? "$out" '^qrun\n--wait\nunique-14$'

printf "%s" "$fails"   # once more: a failed Nix build shows only the last lines
echo "total: $pass PASS, $fail FAIL"; rm -rf "$BWAIT_DIR"; [ $fail -eq 0 ]
