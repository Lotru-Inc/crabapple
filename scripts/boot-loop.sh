#!/usr/bin/env bash
# Phase 1 reliability check: boot one x86sim device N times and record, per boot,
# when it became usable and whether a tap worked.
#
# "Usable" is not x86sim's `wait home`. That signal reads the framebuffer and was
# seen returning ~8 s before the accessibility reader answered (x86sim v0.12.8,
# 2026-12-10), so a tap issued right after it fails with "no app answers". A boot
# counts as ready once `snapshot` reports SpringBoard in front and lists the
# Settings icon by name. Requiring only "SpringBoard in front" gave 1 failed tap
# in 10 boots; also requiring the named icon gave 0 in 10. The failed tap's output
# was not captured, so the cause (icons not yet labelled) is a likely reading of
# x86sim's docs, not a confirmed one.
#
# Usage: X86SIM=/path/to/x86sim scripts/boot-loop.sh DEVICE [COUNT] [OUT.csv]
set -u

x86sim="${X86SIM:?set X86SIM to the x86sim binary or AppImage}"
device="${1:?device name}"
count="${2:-10}"
out="${3:-boot-loop.csv}"
boot_timeout="${BOOT_TIMEOUT:-300}"
ready_timeout="${READY_TIMEOUT:-60}"

now_ms() { date +%s%3N; }

echo "boot,home_ok,home_ms,ready_ok,ready_ms,tap_ok,tap_ms" > "$out"
failures=0

for i in $(seq 1 "$count"); do
  "$x86sim" stop "$device" >/dev/null 2>&1
  sleep 3

  t0=$(now_ms)
  "$x86sim" start "$device" >/dev/null 2>&1
  if timeout "$((boot_timeout + 20))" "$x86sim" --phone "$device" wait home "$boot_timeout" >/dev/null 2>&1; then
    home_ok=1
  else
    home_ok=0
  fi
  home_ms=$(( $(now_ms) - t0 ))

  ready_ok=0
  ready_ms=0
  tap_ok=0
  tap_ms=0
  if [ "$home_ok" = 1 ]; then
    deadline=$(( $(now_ms) + ready_timeout * 1000 ))
    while [ "$(now_ms)" -lt "$deadline" ]; do
      snap=$(timeout 60 "$x86sim" --phone "$device" snapshot 2>/dev/null)
      if grep -q "front com.apple.springboard" <<<"$snap" && grep -q 'icon "Settings"' <<<"$snap"; then
        ready_ok=1
        break
      fi
      sleep 1
    done
    ready_ms=$(( $(now_ms) - t0 ))

    if [ "$ready_ok" = 1 ]; then
      t1=$(now_ms)
      tap_out=$(timeout 90 "$x86sim" --phone "$device" tap "Settings" 2>&1)
      if grep -q "front com.apple.Preferences" <<<"$tap_out"; then
        tap_ok=1
      else
        printf '== boot %s: tap failed ==\n%s\n' "$i" "$tap_out" >> "$out.failures.log"
      fi
      tap_ms=$(( $(now_ms) - t1 ))
    fi
  fi

  echo "$i,$home_ok,$home_ms,$ready_ok,$ready_ms,$tap_ok,$tap_ms" | tee -a "$out"
  if [ "$home_ok$ready_ok$tap_ok" != "111" ]; then
    failures=$((failures + 1))
  fi
done

echo "failures: $failures of $count"
[ "$failures" = 0 ]
