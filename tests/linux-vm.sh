#!/bin/sh
# End-to-end checks for Linux images (and one Haiku image) in kire.
# Run it on Renku OS (or Haiku) as the user who runs kire:
#
#   tests/linux-vm.sh                 all checks
#   tests/linux-vm.sh --tty           only the -it check (needs a terminal: ssh -tt)
#
# Environment:
#   KIRE        kire binary (default: kire in PATH)
#   KIRE_ROOT   kire's store (default: a separate test store, ~/kire-test-root,
#               so the user's images and containers are left alone)
#   KIRE_VMKIT, KIRE_VM_ACCEL   passed through to kire (the vol checks set
#               KIRE_VM_9P=0 themselves to test the read-only fallback)
#   T_TIMEOUT   seconds allowed for one kire command (default 300)
#   T_ONLY      space-separated check-name prefixes to run (default: all)
#
# Prints PASS/FAIL/SKIP per check and a summary; exits 1 if anything failed.
set -u

K=${KIRE:-kire}
export KIRE_ROOT=${KIRE_ROOT:-$HOME/kire-test-root}
TO=${T_TIMEOUT:-300}
ALPINE=alpine:3.20
DEBIAN=debian:bookworm-slim
WORK=$(mktemp -d "${TMPDIR:-/tmp}/kire-test.XXXXXX")
LOG=$WORK/log
pass=0 fail=0 skip=0 failed=""

kire() { timeout -s KILL "$TO" "$K" "$@"; }

want() { # want NAME ONLY-IF-SELECTED
	[ -z "${T_ONLY:-}" ] && return 0
	for p in $T_ONLY; do case $1 in "$p"*) return 0 ;; esac; done
	return 1
}
ok() { pass=$((pass + 1)); echo "PASS $1"; }
ko() {
	fail=$((fail + 1)); failed="$failed $1"; echo "FAIL $1: $2"
	[ -s "$LOG" ] && sed 's/^/    | /' "$LOG" | tail -n 15
	return 0
}
sk() { skip=$((skip + 1)); echo "SKIP $1: $2"; }

# check NAME EXPECTED CMD... : CMD's stdout (whitespace-trimmed) must equal EXPECTED
check() {
	name=$1 expect=$2; shift 2
	want "$name" || return 0
	got=$("$@" 2>"$LOG"); rc=$?
	got=$(printf '%s' "$got" | tr -d '\r' | sed -e 's/[[:space:]]*$//')
	if [ "$got" = "$expect" ]; then ok "$name"; else ko "$name" "rc=$rc, want '$expect', got '$got'"; fi
}
# check_rc NAME RC CMD... : CMD must exit with RC
check_rc() {
	name=$1 expect=$2; shift 2
	want "$name" || return 0
	"$@" >"$LOG" 2>&1; rc=$?
	if [ "$rc" = "$expect" ]; then ok "$name"; else ko "$name" "want exit $expect, got $rc"; fi
}

# check_fail NAME CMD... : CMD must exit non-zero
check_fail() {
	name=$1; shift
	want "$name" || return 0
	"$@" >"$LOG" 2>&1; rc=$?
	if [ "$rc" != 0 ]; then ok "$name"; else ko "$name" "want a non-zero exit, got 0"; fi
}

cleanup() {
	for c in kt-detach kt-web kt-m1 kt-m2 kt-vol kt-swap; do "$K" rm -f "$c" >/dev/null 2>&1; done
	rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

if [ "${1:-}" = --tty ]; then
	TO=${T_TIMEOUT:-90}
	# timeout(1) puts kire in a background process group unless --foreground:
	# reading the terminal would then stop it with SIGTTIN.
	kire() { timeout --foreground -s KILL "$TO" "$K" "$@"; }
	# kire run -it: the command must see a terminal, and its size.
	if [ -t 0 ] && [ -t 1 ]; then
		check tty.isatty "tty-yes" kire run --rm -it "$ALPINE" sh -c '[ -t 0 ] && [ -t 1 ] && echo tty-yes'
		check tty.term-size-nonzero "ok" kire run --rm -it "$ALPINE" sh -c 'set -- $(stty size); [ "${1:-0}" -gt 0 ] && echo ok'
	else
		sk tty.isatty "no terminal (run with ssh -tt)"
	fi
	echo "SUMMARY: $pass passed, $fail failed, $skip skipped"
	[ "$fail" = 0 ]; exit
fi

echo "kire: $(command -v "$K" || echo "$K"), store $KIRE_ROOT"
"$K" info 2>&1 | grep -E 'VM kit|Accelerator|QEMU|Volumes' | sed 's/^/  /'
echo

# --- VM kit: the released kit downloads and verifies (skipped with KIRE_VMKIT)
if want kit; then
	if [ -n "${KIRE_VMKIT:-}" ]; then sk kit.fetch "KIRE_VMKIT is set"
	elif kire vm fetch >"$LOG" 2>&1 && "$K" info 2>/dev/null | grep -q 'VM kit: *[0-9]' && ! "$K" info 2>/dev/null | grep -q 'not downloaded'; then ok kit.fetch
	else ko kit.fetch "kire vm fetch failed or kire info doesn't show the kit"; fi
fi

# --- images
if want pull; then
	for img in "$ALPINE" "$DEBIAN"; do
		if kire pull "$img" >"$LOG" 2>&1; then ok "pull.$img"; else ko "pull.$img" "kire pull failed"; fi
	done
fi

# --- basic runs (the first run also builds the image disk)
check run.echo "hi" kire run --rm "$ALPINE" echo hi
check run.args "a b|c" kire run --rm "$ALPINE" sh -c 'echo "$1|$2"' sh "a b" c
check run.os "alpine" kire run --rm "$ALPINE" sh -c '. /etc/os-release; echo $ID'
check run.env "v1" kire run --rm -e KT_X=v1 "$ALPINE" sh -c 'echo $KT_X'
check run.workdir "/tmp" kire run --rm -w /tmp "$ALPINE" pwd
check run.user "1234" kire run --rm -u 1234 "$ALPINE" id -u
check run.user-name "nobody" kire run --rm -u nobody "$ALPINE" id -un
check run.stderr-separate "out" kire run --rm "$ALPINE" sh -c 'echo out; echo err >&2'
check run.stderr-content "err" sh -c "timeout $TO $K run --rm $ALPINE sh -c 'echo out; echo err >&2' 2>&1 >/dev/null | grep -v '^kire:'"
check run.stdout-large "100000 588895" sh -c "timeout $TO $K run --rm $ALPINE seq 1 100000 | wc -l -c | awk '{print \$1, \$2}'"
check run.debian "12" kire run --rm "$DEBIAN" sh -c 'cut -d. -f1 /etc/debian_version'
check run.debian-bash "bash" kire run --rm "$DEBIAN" bash -c 'echo ${BASH##*/}'

# --- exit codes
check_rc exit.0 0 kire run --rm "$ALPINE" true
check_rc exit.3 3 kire run --rm "$ALPINE" sh -c 'exit 3'
check_rc exit.signal-kill 137 kire run --rm "$ALPINE" sh -c 'kill -KILL $$'
check_rc exit.signal-term 143 kire run --rm "$ALPINE" sh -c 'kill -TERM $$'
check_rc exit.not-found 127 kire run --rm "$ALPINE" /no/such/binary

# --- stdin
check stdin.pipe "x" sh -c "echo x | timeout $TO $K run -i --rm $ALPINE cat"
check stdin.large "20000 108894" sh -c "seq 1 20000 | timeout $TO $K run -i --rm $ALPINE sh -c 'wc -l -c' | awk '{print \$1, \$2}'"
check stdin.late-read "x" sh -c "echo x | timeout $TO $K run -i --rm $ALPINE sh -c 'sleep 3; cat'"
if want stdin.exit-while-open; then
	# time kire itself: the shell waits for the whole pipeline, sleep included
	t0=$(date +%s); out=$(sleep 60 | { timeout $TO "$K" run -i --rm "$ALPINE" echo done 2>"$LOG"; date +%s > "$WORK/t1"; }); t1=$(cat "$WORK/t1")
	if [ "$out" = done ] && [ $((t1 - t0)) -lt 45 ]; then ok stdin.exit-while-open
	else ko stdin.exit-while-open "got '$out' after $((t1 - t0)) s: kire should return when the command exits, not wait for stdin EOF"; fi
fi
check stdin.not-interactive "0" sh -c "echo x | timeout $TO $K run --rm $ALPINE sh -c 'cat | wc -c' | tr -d ' '"

# --- detached: ps, logs, exec, stop, rm
if want detach; then
	"$K" rm -f kt-detach >/dev/null 2>&1
	if id=$(kire run -d --name kt-detach "$ALPINE" sh -c 'echo started; trap "echo got-term; exit 0" TERM; while :; do sleep 1; done' 2>"$LOG"); then
		ok detach.run
		sleep 1
		for i in $(seq 1 60); do "$K" logs kt-detach 2>/dev/null | grep -q started && break; sleep 1; done
		check detach.ps "kt-detach" sh -c "$K ps | awk 'NR>1 {print \$NF}' | grep -x kt-detach"
		check detach.logs "started" sh -c "$K logs kt-detach | head -n1"
		check detach.exec "3.20" sh -c "timeout $TO $K exec kt-detach cat /etc/alpine-release | cut -d. -f1,2"
		check_rc detach.exec-rc 5 kire exec kt-detach sh -c 'exit 5'
		check detach.exec-stdin "piped" sh -c "echo piped | timeout $TO $K exec -i kt-detach cat"
		check detach.exec-sees-files "here" sh -c "timeout $TO $K exec kt-detach sh -c 'echo here > /tmp/f'; timeout $TO $K exec kt-detach cat /tmp/f"
		t0=$(date +%s)
		check_rc detach.stop 0 kire stop kt-detach
		t1=$(date +%s)
		[ $((t1 - t0)) -lt 15 ] && ok detach.stop-fast || ko detach.stop-fast "stop took $((t1 - t0)) s (TERM should end it at once)"
		# stdout and stderr travel on separate channels, so sh's "Terminated" (stderr)
		# and the trap's echo (stdout) may come in either order
		check detach.logs-after-stop "got-term" sh -c "$K logs kt-detach | grep -x got-term"
		check detach.ps-gone "" sh -c "$K ps | awk 'NR>1 {print \$NF}' | grep -x kt-detach"
		check detach.ps-a-exited "kt-detach" sh -c "$K ps -a | awk 'NR>1 {print \$NF}' | grep -x kt-detach"
		check detach.restart-keeps-disk "here" sh -c "timeout $TO $K start kt-detach >/dev/null; sleep 2; timeout $TO $K exec kt-detach cat /tmp/f"
		"$K" stop kt-detach >/dev/null 2>&1
		check_rc detach.rm 0 kire rm kt-detach
		check detach.ps-a-gone "" sh -c "$K ps -a | awk 'NR>1 {print \$NF}' | grep -x kt-detach"
	else
		ko detach.run "kire run -d failed"
	fi
fi

# --- two VMs at once, rm -f of a running one
if want multi; then
	for c in kt-m1 kt-m2; do "$K" rm -f $c >/dev/null 2>&1; kire run -d --name $c "$ALPINE" sleep 600 >"$LOG" 2>&1; done
	check multi.exec-both "m1 m2" sh -c "(timeout $TO $K exec kt-m1 echo m1; timeout $TO $K exec kt-m2 echo m2) | tr '\\n' ' '"
	check_rc multi.rm-force-running 0 kire rm -f kt-m1 kt-m2
	check multi.gone "" sh -c "$K ps -a | awk 'NR>1 {print \$NF}' | grep -E -x 'kt-m1|kt-m2'"
fi

# --- networking (alpine's busybox has nc but no httpd)
if want net; then
	check net.user-dns "ok" kire run --rm "$ALPINE" sh -c 'nslookup dl-cdn.alpinelinux.org >/dev/null && echo ok'
	check net.user-http "ok" kire run --rm "$ALPINE" sh -c 'wget -q -T 20 -O /dev/null http://dl-cdn.alpinelinux.org/alpine/ && echo ok'
	check net.none-no-eth0 "none" kire run --rm --network none "$ALPINE" sh -c '[ -e /sys/class/net/eth0 ] && echo eth0 || echo none'
	check net.none-no-http "fail" kire run --rm --network none "$ALPINE" sh -c 'wget -q -T 5 -O /dev/null http://dl-cdn.alpinelinux.org/ 2>/dev/null && echo reached || echo fail'
	check net.hostname-set "ok" kire run --rm "$ALPINE" sh -c 'h=$(hostname); [ -n "$h" ] && [ "$h" != localhost ] && grep -q "$h" /etc/hosts && echo ok'
	"$K" rm -f kt-web >/dev/null 2>&1
	if kire run -d --name kt-web -p 18080:80 "$ALPINE" sh -c 'while :; do printf "HTTP/1.0 200 OK\r\nContent-Length: 7\r\n\r\nweb-ok\n" | nc -l -p 80 >/dev/null; done' >"$LOG" 2>&1; then
		got=""
		for i in $(seq 1 90); do got=$(curl -s -m 3 http://127.0.0.1:18080/ 2>/dev/null) && [ -n "$got" ] && break; sleep 1; done
		[ "$got" = web-ok ] && ok net.publish-tcp || ko net.publish-tcp "curl http://127.0.0.1:18080/ gave '$got' after ${i}s"
		"$K" rm -f kt-web >/dev/null 2>&1
	else
		ko net.publish-tcp "kire run -d -p failed"
	fi
	check_fail net.publish-haiku-refused kire run --rm -p 18081:80 haiku:latest /boot/system/bin/true
fi

# --- volumes: live (9p) where kire's info says so, else read-only copies
if want vol; then
	V=$WORK/vol; mkdir -p "$V/sub"; echo in-ro > "$V/a.txt"; echo keep > "$V/sub/k.txt"
	check vol.ro-read "in-ro" kire run --rm -v "$V:/data:ro" "$ALPINE" cat /data/a.txt
	check vol.ro-subdir "keep" kire run --rm -v "$V:/data:ro" "$ALPINE" cat /data/sub/k.txt
	check vol.ro-write-fails "denied" kire run --rm -v "$V:/data:ro" "$ALPINE" sh -c 'echo x > /data/new 2>/dev/null && echo written || echo denied'
	[ ! -e "$V/new" ] && ok vol.ro-host-untouched || ko vol.ro-host-untouched "$V/new appeared"
	W2=$WORK/vol2; mkdir -p "$W2"; echo two > "$W2/b.txt"
	check vol.two-volumes "in-ro|two" kire run --rm -v "$V:/a:ro" -v "$W2:/b:ro" "$ALPINE" sh -c 'printf "%s|" "$(cat /a/a.txt)"; cat /b/b.txt'
	# Without 9p (forced off here) read-write volumes are refused.
	check_fail vol.copy-rw-refused env KIRE_VM_9P=0 timeout -s KILL "$TO" "$K" run --rm -v "$V:/data" "$ALPINE" true
	grep -q "needs a QEMU with 9p (virtfs) support" "$LOG" && ok vol.copy-rw-refused-message || ko vol.copy-rw-refused-message "$(cat "$LOG")"
	check vol.copy-ro-read "in-ro" env KIRE_VM_9P=0 timeout -s KILL "$TO" "$K" run --rm -v "$V:/data:ro" "$ALPINE" cat /data/a.txt
	if "$K" info 2>/dev/null | grep -q 'Volumes: *live'; then
		L=$WORK/live; mkdir -p "$L"; echo host > "$L/h.txt"
		check vol.rw-read-write "host" kire run --rm -v "$L:/data" "$ALPINE" sh -c 'cat /data/h.txt; echo from-container > /data/c.txt; mkdir /data/d; echo "#!/bin/sh" > /data/d/run.sh; chmod 755 /data/d/run.sh'
		[ "$(cat "$L/c.txt" 2>/dev/null)" = from-container ] && ok vol.rw-host-sees-write || ko vol.rw-host-sees-write "$L/c.txt: $(cat "$L/c.txt" 2>&1)"
		owner=$(ls -ln "$L/c.txt" | awk '{print $3}'); mode=$(ls -l "$L/d/run.sh" | cut -c1-10)
		[ "$owner" = "$(id -u)" ] && [ "$mode" = "-rwxr-xr-x" ] && ok vol.rw-owner-mode || ko vol.rw-owner-mode "owner $owner (want $(id -u)), run.sh $mode"
		# The running container sees a host edit.
		if kire run -d --name kt-vol -v "$L:/data" "$ALPINE" sh -c 'for i in $(seq 120); do [ "$(cat /data/edit 2>/dev/null)" = changed ] && { echo seen > /data/seen; exit 0; }; sleep 0.5; done; exit 1' >"$LOG" 2>&1; then
			sleep 2; echo changed > "$L/edit"
			i=0; while [ ! -s "$L/seen" ] && [ $i -lt 60 ]; do sleep 1; i=$((i + 1)); done
			[ -s "$L/seen" ] && ok vol.rw-host-edit-live || ko vol.rw-host-edit-live "the container didn't see the edit in ${i}s"
			"$K" rm -f kt-vol >/dev/null 2>&1
		else
			ko vol.rw-host-edit-live "kire run -d failed"
		fi
		# Symlinks made in the container resolve in the container: no way out.
		echo secret > "$WORK/outside.txt"
		check vol.rw-symlink-escape "blocked" kire run --rm -v "$L:/data" "$ALPINE" sh -c "ln -s / /data/root; ln -s ../.. /data/up; echo x > /data/up/escaped; echo x > /data/root/escaped2; cat /data/up/$(basename "$WORK")/outside.txt /data/../outside.txt 2>/dev/null || echo blocked"
		[ ! -e "$WORK/escaped" ] && [ ! -e "$(dirname "$WORK")/escaped" ] && [ ! -e /escaped2 ] && ok vol.rw-symlink-no-write || ko vol.rw-symlink-no-write "a write went outside $L"
		# A source swapped for a symlink (through another rw volume) is refused
		# at the next start instead of exporting where the symlink points.
		mkdir -p "$L/out" "$WORK/secret"; echo secret > "$WORK/secret/s.txt"
		if kire run --name kt-swap -v "$L:/src" -v "$L/out:/out" "$ALPINE" sh -c "umount /out && rmdir /src/out && ln -s $WORK/secret /src/out" >"$LOG" 2>&1 && [ -L "$L/out" ]; then
			kire start kt-swap >"$LOG" 2>&1; sleep 2
			"$K" inspect kt-swap >>"$LOG" 2>&1
			grep -q "now resolves to" "$LOG" && ok vol.rw-symlink-swap-refused || ko vol.rw-symlink-swap-refused "the start didn't refuse the swapped source"
		else
			ko vol.rw-symlink-swap-refused "couldn't swap /src/out for a symlink"
		fi
		"$K" rm -f kt-swap >/dev/null 2>&1; rm -f "$L/out"
		# kire's store: refused read-write, copied without it read-only (a
		# small store of its own, so the folder holding it is small).
		SP=$(mktemp -d /tmp/kt-sp.XXXXXX); echo near > "$SP/near.txt" # short: socket paths
		if KIRE_ROOT=$SP/store timeout -s KILL "$TO" "$K" pull "$ALPINE" >"$LOG" 2>&1; then
			check_fail vol.rw-store-refused env KIRE_ROOT="$SP/store" timeout -s KILL "$TO" "$K" run --rm -v "$SP:/data" "$ALPINE" true
			grep -q "contains kire's store" "$LOG" && ok vol.rw-store-refused-message || ko vol.rw-store-refused-message "$(cat "$LOG")"
			check vol.ro-store-copied "near.txt tmpfs 1" env KIRE_ROOT="$SP/store" timeout -s KILL "$TO" "$K" run --rm -v "$SP:/data:ro" -v "$L:/live" "$ALPINE" sh -c 'echo $(ls /data) $(grep " /data " /proc/mounts | cut -d" " -f3) $(grep -c " /live 9p " /proc/mounts)'
		else
			ko vol.rw-store-refused "kire pull into a second store failed"
		fi
		rm -rf "$SP"
		check vol.rw-ro-share "denied" kire run --rm -v "$L:/data:ro" "$ALPINE" sh -c 'echo x > /data/ro-new 2>/dev/null && echo written || echo denied'
		# A build in a volume: untar, make, run; then a host edit is rebuilt.
		BS=$WORK/bsrc; mkdir -p "$BS/hello"
		printf '#include <stdio.h>\nint main(void) { puts("v1"); return 0; }\n' > "$BS/hello/hello.c"
		printf 'hello: hello.o\n\t$(CC) -o $@ hello.o\n' > "$BS/hello/Makefile"
		tar -C "$BS" -czf "$L/hello.tgz" hello
		B4=$WORK/ctx4; mkdir -p "$B4"
		printf 'FROM %s\nRUN apk add --no-cache make gcc musl-dev\n' "$ALPINE" > "$B4/Containerfile"
		if kire build -t kt/cc:1 "$B4" >"$LOG" 2>&1; then
			check vol.rw-build "v1" kire run --rm -v "$L:/src" -w /src kt/cc:1 sh -c 'tar xzf hello.tgz && make -C hello -s && ./hello/hello'
			sleep 1; printf '#include <stdio.h>\nint main(void) { puts("v2"); return 0; }\n' > "$L/hello/hello.c"
			check vol.rw-rebuild "v2" kire run --rm -v "$L:/src" -w /src kt/cc:1 sh -c 'make -C hello -s && ./hello/hello'
		else
			ko vol.rw-build "kire build of a cc image failed"
		fi
	else
		sk vol.live "kire info: volumes are read-only copies here (QEMU without 9p, or an older VM kit)"
		sk vol.rw-store-refused "the store rule for live volumes needs 9p"
		check_fail vol.rw-refused kire run --rm -v "$V:/data" "$ALPINE" true
		grep -q "needs a QEMU with 9p (virtfs) support" "$LOG" && ok vol.rw-refused-message || ko vol.rw-refused-message "$(cat "$LOG")"
	fi
fi

# --- build
if want build; then
	B=$WORK/ctx; mkdir -p "$B"; echo copied-file > "$B/hello.txt"
	cat > "$B/Containerfile" <<-EOF
	FROM $ALPINE
	COPY hello.txt /opt/hello.txt
	RUN cat /opt/hello.txt > /opt/built && echo run-step >> /opt/built
	WORKDIR /work
	RUN pwd > /opt/wd && touch /etc/kt-marker && rm -f /etc/motd
	ENV KT_ENV=from-env
	CMD ["sh", "-c", "cat /opt/built; cat /opt/wd; echo \$KT_ENV; [ -e /etc/motd ] && echo motd || echo no-motd"]
	EOF
	if kire build -t kt/built:1 "$B" >"$LOG" 2>&1; then
		ok build.alpine
		check build.run "copied-file run-step /work from-env no-motd" sh -c "timeout $TO $K run --rm kt/built:1 | tr '\n' ' '"
		check build.workdir "/work" kire run --rm kt/built:1 pwd
		check build.images "linux" sh -c "$K images | grep '^kt/built:1' | grep -o linux | head -n1"
	else
		ko build.alpine "kire build failed"
	fi
	B3=$WORK/ctx3; mkdir -p "$B3"
	printf 'FROM %s\nRUN apk add --no-cache jq\n' "$ALPINE" > "$B3/Containerfile"
	if kire build -t kt/apk:1 "$B3" >"$LOG" 2>&1; then
		ok build.network-apk-add
		check build.apk-run "ok" kire run --rm kt/apk:1 sh -c 'echo "{\"a\":\"ok\"}" | jq -r .a'
	else
		ko build.network-apk-add "kire build with RUN apk add failed"
	fi
	B2=$WORK/ctx2; mkdir -p "$B2"
	printf 'FROM %s\nRUN exit 7\n' "$ALPINE" > "$B2/Containerfile"
	check_fail build.failing-run-fails kire build -t kt/bad:1 "$B2"
fi

# --- save / load
if want save; then
	if kire save -o "$WORK/a.tar" "$ALPINE" >"$LOG" 2>&1; then ok save.linux; else ko save.linux "kire save failed"; fi
	if kire load -i "$WORK/a.tar" -t kt/alpine:loaded >"$LOG" 2>&1; then ok load.linux; else ko load.linux "kire load failed"; fi
	check load.run "loaded" kire run --rm kt/alpine:loaded echo loaded
fi

# --- Haiku images keep working
if want haiku; then
	if ! "$K" images 2>/dev/null | grep -q '^haiku:latest'; then
		kire bootstrap >"$LOG" 2>&1 || ko haiku.bootstrap "kire bootstrap failed"
	fi
	check haiku.run "hello" kire run --rm haiku:latest /boot/system/bin/bash -c 'echo hello'
	check_rc haiku.exit-3 3 kire run --rm haiku:latest /boot/system/bin/bash -c 'exit 3'
	check haiku.uname "Haiku" kire run --rm haiku:latest /boot/system/bin/uname -s
fi

# --- leftovers
if want leftover; then
	check leftover.no-qemu "0" sh -c "ps | grep -c '[q]emu-system'"
fi

echo
echo "SUMMARY: $pass passed, $fail failed, $skip skipped${failed:+ (failed:$failed)}"
[ "$fail" = 0 ]
