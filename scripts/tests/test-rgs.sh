#!/usr/bin/env bash
# rgs checks on synthetic files (Cyrillic, limits, flag pass-through).
set -u; R="${BIN:-$(cd "$(dirname "$0")/../bin" && pwd)}/rgs"; D=$(mktemp -d); fail=0
ok(){ if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; fail=1; fi; }
a=$(printf 'а%.0s' {1..100}); printf '%s ПУСТОЙ столбец %s\nкороткая пустая\n' "$a" "$a" > "$D/x.md"
for i in 1 2 3; do printf 'пуст %d\n' $i > "$D/f$i.md"; done
o=$("$R" -i --ctx 10 пуст "$D/x.md")
ok "window in characters: 10+4+10 with ellipses" '[[ $(sed -n 2p <<<"$o") == "1: …ааааааааа ПУСТОЙ столбец…" ]]'
ok "summary without hidden matches" '[[ $(tail -1 <<<"$o") == "rgs: matches 2, files 1" ]]'
o=$("$R" --max 2 пуст "$D")
ok "--max limit and \"not shown\" note" '[[ $(tail -1 <<<"$o") == *"not shown"* ]] && [[ $(grep -cE "^[0-9]+: " <<<"$o") -eq 2 ]]'
o=$("$R" --per-file 0 -i пуст "$D/x.md")
ok "--per-file 0 prints only the summary" '[[ $(wc -l <<<"$o") -eq 1 ]]'
ok "-l is passed through to rg" '[[ $("$R" -l -i пуст "$D" | wc -l) -eq 4 ]]'
ok "-F with brackets" '[[ $(printf "[[x|y]] пуст\n" > "$D/y.md"; "$R" -F "[[x|" "$D/y.md" | sed -n 2p) == "1: [[x|y]] пуст" ]]'
printf 'abc \xff\xfe пустой\n' > "$D/bad.txt"
ok "invalid UTF-8 does not crash" '"$R" пуст "$D/bad.txt" >/dev/null'
ok "no path and a pipe on stdin: does not hang" '(cd "$D" && sleep 5 | timeout 3 "$R" пуст >/dev/null)'
ok "no matches: exit 1" '! "$R" zzzz "$D" >/dev/null'
o=$("$R" --ctx 5 -i пуст "$D/x.md" | iconv -f UTF-8 -t UTF-8 2>&1 >/dev/null)
ok "output is valid UTF-8" '[[ -z $o ]]'
o=$("$R" -L -i --ctx 5 пуст "$D/x.md")
ok "-L (follow) does not fall through to plain rg" '[[ $(tail -1 <<<"$o") == "rgs: matches 2, files 1" ]]'
o=$("$R" пуст "$D/нет такого.md" 2>/dev/null); c=$?
ok "missing file: exit 2 and a clear summary" '[[ $c -eq 2 && $o == *"code 2"* ]]'
o=$("$R" '(' "$D/x.md" 2>/dev/null); c=$?
ok "broken pattern: exit 2" '[[ $c -eq 2 ]]'
mkdir -p "$D/с пробелом"; printf 'тут пуст\n' > "$D/с пробелом/a b.md"
ok "spaces and Cyrillic in path" '[[ $("$R" пуст "$D/с пробелом" | head -1) == "$D/с пробелом/a b.md" ]]'
node -e 'process.stdout.write(("needle " + "x".repeat(80) + "\n").repeat(3000))' > "$D/pipe.md"
o=$("$R" --max 3000 --per-file 3000 needle "$D/pipe.md" | { sleep 0.2; cat; })
ok "large piped output keeps every row and the summary" '[[ $(grep -c "^[0-9]*: needle" <<<"$o") -eq 3000 && $(tail -1 <<<"$o") == "rgs: matches 3000, files 1" ]]'
for i in 1 2 3 4 5; do node -e 'process.stdout.write("абв пуст ".repeat(300000))' > "$D/big$i.md"; done
o=$( { "$R" --max 100 --per-file 100 пуст "$D" | head -1 >/dev/null; } 2>&1)
ok "broken pipe (| head) without a stack trace" '[[ -z $o ]]'
s=$(date +%s%N); o=$("$R" пуст "$D"); ms=$(( ($(date +%s%N)-s)/1000000 ))
ok "long lines with many matches: < 10 s (took $ms ms)" '[[ $ms -lt 10000 && $(tail -1 <<<"$o") == *"not shown"* ]]'
rm -rf "$D"; exit $fail
