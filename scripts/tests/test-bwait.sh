#!/usr/bin/env bash
# Тесты bwait на реальных фоновых процессах. Всё в одном вызове: в песочнице Claude Code
# отсоединённые процессы гибнут вместе с вызовом Bash.
set -u
B=${BIN:-$(cd "$(dirname "$0")/../bin" && pwd)}/bwait
export BWAIT_DIR=$(mktemp -d "${TMPDIR:-/tmp}/bwait-test.XXXX")
W=$BWAIT_DIR/w; mkdir -p "$W"
pass=0 fail=0
expect() { # имя ожидаемый_код фактический_код вывод [regex по выводу]
  local ok=1 re=${5:-} nl=$'\n'; re=${re//\\n/$nl}; [ "$3" = "$2" ] || ok=0
  if [ -n "$re" ] && ! [[ $4 =~ $re ]]; then ok=0; fi
  if [ $ok = 1 ]; then pass=$((pass+1)); echo "PASS $1 (rc=$3)"; else fail=$((fail+1)); echo "FAIL $1: expected rc=$2 and /${5:-}/, got rc=$3"; printf '%s\n' "$4" | sed 's/^/    /'; fi
}

# 1. start + ожидание успешной задачи: sleep и запись в лог
"$B" start ok -- 'for i in 1 2 3; do echo "step $i"; sleep 1; done; echo "tests 12 passed"' >/dev/null
out=$("$B" ok --max 30 --tail 2); expect start-ok 0 $? "$out" 'DONE.*exit 0[^\n]*\n--- log tail \(2\) ---\nstep 3\ntests 12 passed'

# 2. упавшая задача: код 1, в тексте настоящий код 7
"$B" start bad -- bash -c 'echo boom; sleep 1; exit 7' >/dev/null
out=$("$B" bad --max 30); expect start-fail 1 $? "$out" 'exit 7'

# 3. предел --max: 75 и «вызови снова», затем повторный вызов дожидается
"$B" start long -- bash -c 'echo begin; sleep 6; echo end' >/dev/null
out=$("$B" long --max 2); expect max-75 75 $? "$out" 'STILL RUNNING.*Run the same command again.*\nlast line: begin'
out=$("$B" long --max 30 --tail 1); expect max-again 0 $? "$out" 'DONE.*\nend$'

# 4. чужой PID (не потомок bwait): код неизвестен
( sleep 3 ) & p=$!
out=$("$B" --pid $p --max 30); expect pid 0 $? "$out" 'exit code unknown'
wait $p

# 5. .done-файл и --code-file с текстом «exit 3»
( sleep 2; echo "exit 3" > "$W/x.done" ) &
out=$("$B" --file "$W/x.done" --code-file "$W/x.done" --max 30); expect done-file 1 $? "$out" 'exit 3'

# 6. строка в логе, приходящая частями (без перевода строки посередине)
: > "$W/srv.log"
( sleep 1; printf 'VITE v8 Rea' >> "$W/srv.log"; sleep 2; printf 'dy in 300 ms\nmore\n' >> "$W/srv.log" ) &
out=$("$B" --log "$W/srv.log" --until 'Ready in' --max 30 --tail 0); expect until-partial 0 $? "$out" 'DONE'
wait

# 7. --fail срабатывает раньше --until
: > "$W/run.log"
( sleep 1; echo "Error: port 3000 is in use" >> "$W/run.log"; sleep 5; echo "Ready in" >> "$W/run.log" ) & p=$!
out=$("$B" --log "$W/run.log" --until 'Ready in' --fail '^Error' --max 30); expect fail-re 3 $? "$out" 'STOPPED.*\nline: Error: port'
kill $p 2>/dev/null; wait 2>/dev/null

# 8. задача убита до записи кода: 4
"$B" start killed -- sleep 30 >/dev/null
sleep 0.5; read -r kp _ < "$BWAIT_DIR/killed.pid"; kill -9 "$kp"   # в .pid: «PID starttime»
out=$("$B" killed --max 30); expect vanished 4 $? "$out" 'vanished without an exit code'
pkill -f 'sleep 30$' 2>/dev/null

# 9. несколько задач сразу: одна упала → 1, коды по каждой
"$B" start a -- bash -c 'sleep 1; exit 0' >/dev/null
"$B" start b -- bash -c 'sleep 2; exit 5' >/dev/null
out=$("$B" a b --max 30 --tail 0); expect multi 1 $? "$out" 'a: exit 0\n  b: exit 5'

# 10. --any: хватает первого
( sleep 1; touch "$W/first" ) &
out=$("$B" --any --file "$W/first" --file "$W/never" --max 30); expect any 0 $? "$out" 'DONE'
wait

# 11. heartbeat (минимум снижен только для теста)
"$B" start hb -- bash -c 'for i in 1 2 3 4 5; do echo "tick $i"; sleep 1; done' >/dev/null
out=$(BWAIT_MIN_BEAT=2 "$B" hb --beat 2 --max 30 --tail 0); expect beat 0 $? "$out" 'bwait: running [0-9]+s · tick'
n=0; while IFS= read -r x; do [[ $x == 'bwait: running'* ]] && n=$((n+1)); done <<< "$out"; [ "$n" -le 3 ] && { pass=$((pass+1)); echo "PASS beat-rate ($n lines in ~5 s)"; } || { fail=$((fail+1)); echo "FAIL beat-rate $n"; }

# 12. --grep вместо хвоста, обрезка длинных строк
"$B" start g -- bash -c 'echo "ok 1 - a"; echo "not ok 2 - b"; printf "%0500d\n" 0; echo "# pass 1"; echo "# fail 1"' >/dev/null
out=$("$B" g --grep '^(not ok|# (pass|fail))' --max 30 --width 50); expect grep 0 $? "$out" 'not ok 2 - b\n# pass 1\n# fail 1$'
out=$("$B" g --max 30 --tail 3 --width 40); expect width 0 $? "$out" '0{40}…'

# 13. связка с qrun: итог qrun — последние строки лога задачи
if command -v qrun >/dev/null; then
  export QRUN_DIR=$BWAIT_DIR/qrun
  "$B" start q -- qrun --no-digest --tag bwait-test -- 'echo "ℹ tests 3"; echo "ℹ pass 3"; sleep 2' >/dev/null
  out=$("$B" q --max 60 --tail 6); expect qrun 0 $? "$out" 'qrun: exit 0'
else echo "SKIP qrun (not in PATH)"; fi

# 14. ошибки аргументов
out=$("$B" 2>&1); expect usage 2 $? "$out" 'nothing to wait for'
out=$("$B" --max x --file y 2>&1); expect usage-num 2 $? "$out" 'expected a number'

# 15. краевые случаи, найденные при проверке
# 15a. --any по именам: одна задача ещё идёт — это не провал
"$B" start a2 -- 'sleep 1' >/dev/null; "$B" start b2 -- 'sleep 8' >/dev/null
out=$("$B" a2 b2 --any --max 30 --tail 0); expect any-names 0 $? "$out" 'a2: exit 0\n  b2: still running'
# 15b. .done создан пустым и дописан позже: код не теряется
( sleep 1; : > "$W/r.done"; sleep 1.5; echo "exit 5" > "$W/r.done" ) &
out=$("$B" --file "$W/r.done" --code-file "$W/r.done" --max 30); expect done-race 1 $? "$out" 'exit 5'; wait
# 15c. в .done дата перед кодом: берётся число после «exit»
echo "2026-12-19 finished, exit 0" > "$W/d.done"
out=$("$B" --file "$W/d.done" --code-file "$W/d.done" --max 5); expect done-date 0 $? "$out" 'exit 0'
echo "готово, код выхода: 4" > "$W/ru.done"   # старые .done на русском по-прежнему разбираются
out=$("$B" --file "$W/ru.done" --code-file "$W/ru.done" --max 5); expect done-ru 1 $? "$out" 'DONE.*exit 4'
echo "finished" > "$W/e.done"
out=$("$B" --file "$W/e.done" --code-file "$W/e.done" --max 5); expect done-nocode 0 $? "$out" 'no exit code in [^:]*: "finished'
# 15d. зомби считается завершённым
if command -v perl >/dev/null; then
  perl -e 'my $p=fork(); if(!$p){exit 0} sleep 6; waitpid($p,0)' & pp=$!; sleep 1; z=$(cat /proc/$pp/task/$pp/children); z=${z%% *}
  out=$("$B" --pid "$z" --max 4 --tail 0); expect zombie 0 $? "$out" 'DONE'; wait $pp
fi
# 15e. путь с пробелами и кириллицей, последняя строка без перевода строки
mkdir -p "$W/мой каталог"; printf 'старт\nготово: 3 из 3' > "$W/мой каталог/лог 1.log"
( sleep 1; printf '\n' >> "$W/мой каталог/лог 1.log" ) &
out=$("$B" --log "$W/мой каталог/лог 1.log" --until 'готово' --max 10 --tail 1); expect cyr-space 0 $? "$out" 'log tail \(1\) ---\nготово: 3 из 3$'; wait
"$B" start nl -- printf '%s|' "a b" "в г" >/dev/null
out=$("$B" nl --max 10 --tail 1); expect no-trailing-nl 0 $? "$out" 'a b\|в г\|$'
# 15f. старая строка ошибки: без --new стоп сразу, с --new ждём новых строк
printf 'Error: старое\n' > "$W/o.log"; ( sleep 1; echo "DONE" >> "$W/o.log" ) &
out=$("$B" --log "$W/o.log" --until DONE --fail '^Error' --max 10 --tail 0); expect old-fail 3 $? "$out" 'with --new'
out=$("$B" --log "$W/o.log" --until DONE --fail '^Error' --new --max 10 --tail 0); expect new-flag 0 $? "$out" 'DONE'; wait
# 15g. CR-прогресс, ANSI и NUL в выводе
printf '10%%\r50%%\r\e[32m100%% ok\e[0m\na\0b\n' > "$W/c.log"
out=$("$B" --log "$W/c.log" --until ok --max 5 --tail 2 2>&1); expect cr-ansi-nul 0 $? "$out" 'log tail \(2\) ---\n100% ok\nab$'
# 15h. нет значения у флага; опечатка в каталоге
out=$("$B" --pid 2>&1); expect flag-noval 2 $? "$out" 'value required'
out=$("$B" --file "$W/нет такого/x.done" --max 1 2>&1); expect typo-dir 75 $? "$out" 'warning: no directory'
# 15i. повтор PID: в .pid записан starttime, чужой процесс с тем же PID не считается задачей
"$B" start reuse -- 'sleep 1' >/dev/null; sleep 2; read -r rp _ < "$BWAIT_DIR/reuse.pid"; rm -f "$BWAIT_DIR/reuse.code"
echo "$$ 1" > "$BWAIT_DIR/reuse.pid"   # PID живого процесса (этот shell), но другой starttime
out=$("$B" reuse --max 5 --tail 0); expect pid-reuse 4 $? "$out" 'vanished without an exit code'

echo "total: $pass PASS, $fail FAIL"; rm -rf "$BWAIT_DIR"; [ $fail -eq 0 ]
