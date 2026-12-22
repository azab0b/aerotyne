#!/bin/sh
# Runs the ignored pulse test against a PipeWire of its own.
#   tests/sandbox/run.sh <test binary from `cargo test --no-run`>
# bwrap gives it new pid, ipc and network namespaces and empty /run, /home, /tmp and /dev, so the
# user's sound server, Bluetooth, D-Bus and sound cards do not exist in there.
set -eu
here=$(dirname "$(realpath "$0")")
if [ "${1:-}" != --inside ]; then
	exec bwrap --unshare-all --die-with-parent --clearenv \
		--ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib /lib64 \
		--ro-bind /etc /etc --proc /proc --dev /dev --tmpfs /run --tmpfs /tmp --tmpfs /home \
		--dir /run/x --dir /home/x --chmod 0700 /run/x \
		--ro-bind "$here" /sandbox --ro-bind "$(realpath "$1")" /test \
		--setenv PATH /usr/bin --setenv HOME /home/x --setenv XDG_RUNTIME_DIR /run/x \
		--setenv RUST_LOG "${RUST_LOG:-}" \
		--setenv AEROTYNE_SANDBOX unix:/run/x/pulse/native \
		sh /sandbox/run.sh --inside
fi
[ ! -e /dev/snd ] && [ ! -e /run/user ] && [ ! -e /run/dbus ]
cd /tmp
# shellcheck disable=SC2046
gcc -O1 -w -o card /sandbox/card.c $(pkg-config --cflags --libs libpipewire-0.3)
pipewire >pipewire.log 2>&1 &
while [ ! -S /run/x/pipewire-0 ]; do sleep 0.1; done
wireplumber >wireplumber.log 2>&1 &
(while :; do pipewire-pulse >>pulse.log 2>&1 & echo $! >/run/x/pulse.pid; wait $! || :; sleep 0.3; done) &
./card &
until pactl list short cards 2>/dev/null | grep -q bluez_card; do sleep 0.2; done
pactl load-module module-null-sink sink_name=other >/dev/null
/test --ignored --nocapture private_sound_server
