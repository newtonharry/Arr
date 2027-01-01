#!/bin/sh
# CI (Linux): what the web app's "Update now" relies on, with stand-ins for systemd (so this
# starts and stops nothing real) and for GitHub's release pages. A per-user install.sh with
# automatic updates must:
#
#   - add an arr-update.path unit that watches the state folder's request file and starts
#     arr-update.service, and enable it next to the timer;
#   - write an updater that deletes the request file first thing (so a run that fails can't
#     start itself again), and says how it went in update-status.json: up_to_date, failed;
#   - never follow a link left at the status file's name (the system updater runs as root, in a
#     folder another account owns);
#   - ask Arr on the address it listens on, also when that isn't 127.0.0.1, and when config.toml
#     was saved with Windows line endings;
#   - after going back from a release, leave that one alone in the hourly runs, until a newer one is
#     out or a person asks.
# And uninstall.sh --delete-data leaves a folder alone whose config.toml isn't Arr's.
#
# The real systemd path unit starting the real service runs in linux.sh. The macOS and Windows
# versions run in the macos and windows jobs.
#
# Usage: sh tests/installer/update-now.sh path/to/arr      (from the repository root)
set -eu
fail() { echo "FAIL: $*" >&2; exit 1; }
arr=${1:-}
[ -x "$arr" ] || fail "usage: $0 path/to/arr"
arr=$(cd "$(dirname "$arr")" && pwd)/$(basename "$arr")
repo=$(cd "$(dirname "$0")/../.." && pwd)
case "$(uname -m)" in x86_64 | amd64) target=x86_64-unknown-linux-gnu ;; aarch64 | arm64) target=aarch64-unknown-linux-gnu ;; *) fail "no target for $(uname -m)" ;; esac
freeport() { python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
port=$(freeport)
relport=$(freeport)
oldport=$(freeport)
badport=$(freeport)
bad2port=$(freeport)

w=$(mktemp -d)
trap 'pkill -f "serve --config $w/" 2>/dev/null || true; [ -z "${relpid:-}" ] || kill "$relpid" 2>/dev/null || true; [ -z "${oldpid:-}" ] || kill "$oldpid" "${badpid:-}" "${bad2pid:-}" 2>/dev/null || true; rm -rf "$w"' EXIT
export HOME="$w/home"
unset XDG_DATA_HOME XDG_CONFIG_HOME
mkdir -p "$HOME" "$w/fake/bin" "$w/dist" "$w/old"
state="$HOME/.local/share/arr"
bin="$HOME/.local/bin"
units="$HOME/.config/systemd/user"
calls="$w/fake/calls.log"
export FAKE_DIR="$w/fake"

cat >"$w/fake/bin/systemctl" <<'EOF'
#!/bin/sh
echo "systemctl $*" >>"$FAKE_DIR/calls.log"
EOF
cat >"$w/fake/bin/loginctl" <<'EOF'
#!/bin/sh
case "$*" in *show-user*) echo "Linger=yes" ;; esac
EOF
chmod +x "$w/fake/bin"/*
PATH="$w/fake/bin:$PATH"
export PATH

mkdir -p "$w/dist/arr-$target"
cp "$arr" "$w/dist/arr-$target/arr"
tar -C "$w/dist" -czf "$w/dist/arr-$target.tar.gz" "arr-$target"
(cd "$w/dist" && sha256sum "arr-$target.tar.gz" >"arr-$target.tar.gz.sha256")
python3 -m http.server "$relport" --bind 127.0.0.1 --directory "$w/dist" >/dev/null 2>&1 &
relpid=$!
# GitHub's release pages, with a newest release older than this one: nothing to install.
python3 "$repo/tests/installer/relserver.py" "$oldport" "$w/old" 0.0.1 &
oldpid=$!
# ... and two newer ones, which hold this build: it never answers as v99.0.0 or v99.0.1.
python3 "$repo/tests/installer/relserver.py" "$badport" "$w/dist" 99.0.0 &
badpid=$!
python3 "$repo/tests/installer/relserver.py" "$bad2port" "$w/dist" 99.0.1 &
bad2pid=$!
export ARR_DOWNLOAD_BASE="http://127.0.0.1:$relport"
sleep 1

# The service manager is a stand-in, so Arr is started here, once, for the health check.
"$arr" init --state-dir "$state" --listen "127.0.0.1:$port" >/dev/null
serve_on() { # serve_on ADDRESS
	"$arr" serve --config "$state/config.toml" >"$w/serve.log" 2>&1 &
	i=0
	until curl -fsS "http://$1:$port/api/v1/health" >/dev/null 2>&1; do
		i=$((i + 1)); [ "$i" -lt 30 ] || { cat "$w/serve.log"; fail "Arr didn't start"; }
		sleep 1
	done
}
serve_on 127.0.0.1

echo "== the installer adds the watcher and an updater that knows the request file"
: >"$calls"
sh "$repo/install.sh" --yes --auto-update --no-at-boot >"$w/out" 2>&1 </dev/null || { cat "$w/out"; fail "install.sh --auto-update failed"; }
[ -x "$bin/arr-update" ] || { cat "$w/out"; fail "no updater"; }
unit="$units/arr-update.path"
[ -f "$unit" ] || fail "no arr-update.path"
grep -qx "PathExists=$state/update-requested" "$unit" || { cat "$unit"; fail "the path unit watches the wrong file"; }
grep -qx 'Unit=arr-update.service' "$unit" || fail "the path unit starts the wrong service"
grep -qx 'WantedBy=paths.target' "$unit" || fail "the path unit isn't wanted by paths.target"
grep -q 'systemctl --user enable --now arr-update.path' "$calls" || { cat "$calls"; fail "the path unit wasn't enabled"; }
grep -q 'systemctl --user enable --now arr-update.timer' "$calls" || fail "the timer wasn't enabled"
# Stopping, a busy Arr may take two minutes; systemd would kill it after 90 s.
grep -qx 'TimeoutStopSec=150' "$units/arr.service" || fail "systemd doesn't give Arr time to stop"
grep -q 'arr-update-trigger' "$bin/arr-update" || fail "the updater doesn't know the request file"
if command -v systemd-analyze >/dev/null 2>&1; then
	systemd-analyze verify --user "$unit" "$units/arr-update.service" "$units/arr.service" 2>"$w/verify" || { cat "$w/verify"; fail "systemd finds a problem with the path unit"; }
fi

run_updater() { # run_updater RELEASES_URL
	ARR_RELEASES_URL="$1" sh "$bin/arr-update" >"$w/upd" 2>&1 </dev/null
}
status_is() { # status_is STATE
	python3 - "$state/update-status.json" "$1" <<'PY'
import json, sys
s = json.load(open(sys.argv[1]))
assert s["state"] == sys.argv[2], s
assert s["at"].endswith("Z") and set(s) == {"state", "from", "to", "at"}, s
PY
}

echo "== a request: the file goes first, and the status says it is up to date"
touch "$state/update-requested"
run_updater "http://127.0.0.1:$oldport/releases" || { cat "$w/upd"; fail "the updater failed with nothing to do"; }
[ ! -e "$state/update-requested" ] || fail "the updater left the request file"
status_is up_to_date || fail "the status isn't up_to_date"
grep -q '"to":"0.0.1"' "$state/update-status.json" || fail "the status doesn't name the latest version"
[ "$(stat -c %a "$state/update-status.json")" = 644 ] || fail "Arr (another account) couldn't read the status"

echo "== a failing run: the file still goes first, the status says failed, and nothing loops"
touch "$state/update-requested"
if run_updater "http://127.0.0.1:1/releases"; then cat "$w/upd"; fail "the updater passed with no release page"; fi
[ ! -e "$state/update-requested" ] || fail "a failed run left the request file (it would run again)"
status_is failed || { cat "$state/update-status.json"; fail "the status isn't failed"; }

echo "== a link left at the status file's name is replaced, never followed"
echo untouched >"$w/victim"
rm -f "$state/update-status.json"
ln -s "$w/victim" "$state/update-status.json"
run_updater "http://127.0.0.1:$oldport/releases" || { cat "$w/upd"; fail "the updater failed with a link in the way"; }
[ "$(cat "$w/victim")" = untouched ] || fail "the updater wrote through a link"
[ ! -L "$state/update-status.json" ] || fail "the link is still there"
status_is up_to_date || fail "no status after replacing the link"

echo "== the updater only removes the request's own name: it never follows or walks links in the state folder"
mkdir -p "$w/outside"
echo keep >"$w/outside/precious"
echo keep >"$w/victim2"
ln -s "$w/outside" "$state/update-queue"
ln -s "$w/victim2" "$state/update-requested"
run_updater "http://127.0.0.1:$oldport/releases" || { cat "$w/upd"; fail "the updater failed with links in the way"; }
[ "$(cat "$w/outside/precious")" = keep ] || fail "the updater reached through a link to a folder"
[ "$(cat "$w/victim2")" = keep ] || fail "the updater reached through the request's link"
[ ! -e "$state/update-requested" ] && [ ! -L "$state/update-requested" ] || fail "a link left as the request would start the updater again and again"
rm -f "$state/update-queue"

echo "== as root, everything in the state folder is done as the account Arr runs as (baked in), never by root"
# Stand-ins: id says root, and setpriv records who it was asked to become, then runs the command.
mkdir -p "$w/root/bin"
cat >"$w/root/bin/id" <<'EOF'
#!/bin/sh
if [ "$1" = -u ]; then echo 0; else exec /usr/bin/id "$@"; fi
EOF
cat >"$w/root/bin/setpriv" <<'EOF'
#!/bin/sh
echo "$1" >>"$FAKE_DIR/setpriv.log"
while [ "$1" != sh ]; do shift; done
exec "$@"
EOF
chmod +x "$w/root/bin"/*
grep -q "^OWNER='$(id -un)'$" "$bin/arr-update" || fail "the updater doesn't carry the account Arr runs as"
touch "$state/update-requested"
rm -f "$state/update-status.json" "$FAKE_DIR/setpriv.log"
PATH="$w/root/bin:$PATH" run_updater "http://127.0.0.1:$oldport/releases" || { cat "$w/upd"; fail "the updater failed as 'root'"; }
[ "$(sort -u "$FAKE_DIR/setpriv.log")" = "--reuid=$(id -un)" ] || { cat "$FAKE_DIR/setpriv.log"; fail "root wrote in the state folder without becoming the account Arr runs as"; }
[ "$(grep -c . "$FAKE_DIR/setpriv.log")" -ge 2 ] || fail "the request removal and the status were not both done as that account"
[ ! -e "$state/update-requested" ] || fail "the request wasn't removed"
status_is up_to_date || fail "no status after the run as 'root'"
# With neither tool, root does nothing there (and says nothing): no status.
rm -f "$state/update-status.json"
mkdir -p "$w/notools"
for t in sh dirname mktemp cat chmod mv rm date printf curl sed awk tr cut grep ls head sort env flock uname mkdir stat; do
	p=$(command -v "$t" 2>/dev/null) && [ -x "$p" ] && ln -sf "$p" "$w/notools/$t"
done
cp "$w/root/bin/id" "$w/notools/id"
if PATH="$w/notools" ARR_RELEASES_URL="http://127.0.0.1:$oldport/releases" /bin/sh "$bin/arr-update" >"$w/upd" 2>&1; then :; fi
[ ! -e "$state/update-status.json" ] || fail "root wrote the status itself with no way to become the account"

echo "== as root where Arr runs as root too, the status is written (by root)"
sed "s/^OWNER=.*/OWNER='root'/" "$bin/arr-update" >"$w/root-update"
rm -f "$FAKE_DIR/setpriv.log"
PATH="$w/root/bin:$PATH" ARR_RELEASES_URL="http://127.0.0.1:$oldport/releases" sh "$w/root-update" >"$w/upd" 2>&1 </dev/null || { cat "$w/upd"; fail "the updater of a root install failed"; }
[ ! -e "$FAKE_DIR/setpriv.log" ] || fail "root tried to become root"
status_is up_to_date || fail "the updater of a root install wrote no status"

echo "== no request, no leftover: a daily run leaves no request file behind"
run_updater "http://127.0.0.1:$oldport/releases" || fail "the daily run failed"
[ ! -e "$state/update-requested" ] || fail "a daily run made a request file"

echo "== Arr on one address that isn't 127.0.0.1: a re-run asks it there"
pkill -f "serve --config $w/"
sleep 1
sed -i "s/^listen = .*/listen = \"127.0.0.2:$port\"/" "$state/config.toml"
serve_on 127.0.0.2
sh "$repo/install.sh" --yes --auto-update --no-at-boot >"$w/out" 2>&1 </dev/null || { cat "$w/out"; fail "a re-run didn't find Arr on its own address"; }

echo "== a release that doesn't start: back to the old one (found on its address), and the hourly run skips it from then on"
restarts() { grep -c 'systemctl --user restart arr' "$calls" || true; }
tried() { grep -q "updating v.* to $1\$" "$w/upd" && grep -q "$1 didn't start; going back" "$w/upd"; }
: >"$calls"
if run_updater "http://127.0.0.1:$badport/releases"; then cat "$w/upd"; fail "the updater called a version that never answered a success"; fi
tried v99.0.0 || { cat "$w/upd"; fail "the updater didn't try v99.0.0 and go back"; }
! grep -q "didn't start either" "$w/upd" || { cat "$w/upd"; fail "the updater didn't find Arr on its own address"; }
[ "$(restarts)" = 2 ] || { cat "$calls"; fail "going back should restart Arr twice"; }
run_updater "http://127.0.0.1:$badport/releases" || { cat "$w/upd"; fail "the run that skips a release failed"; }
grep -q "v99.0.0 didn't start here before, so it is skipped" "$w/upd" || { cat "$w/upd"; fail "the next hourly run didn't skip v99.0.0"; }
[ "$(restarts)" = 2 ] || fail "the next hourly run restarted Arr"
status_is failed || fail "the status of a skipped release isn't failed"

echo "== asked for in the web app, or a newer release: tried again"
touch "$state/update-requested"
if run_updater "http://127.0.0.1:$badport/releases"; then :; fi
tried v99.0.0 || { cat "$w/upd"; fail "a request didn't try the release again"; }
if run_updater "http://127.0.0.1:$bad2port/releases"; then :; fi
tried v99.0.1 || { cat "$w/upd"; fail "a newer release wasn't tried"; }
run_updater "http://127.0.0.1:$bad2port/releases" || { cat "$w/upd"; fail "the newer release isn't skipped in its turn"; }
# At a terminal a person is asking.
if ARR_RELEASES_URL="http://127.0.0.1:$bad2port/releases" python3 "$repo/tests/installer/fakepty.py" sh "$bin/arr-update" >"$w/upd.tty" 2>&1; then :; fi
tr -d '\r' <"$w/upd.tty" >"$w/upd"
tried v99.0.1 || { cat "$w/upd"; fail "a run at a terminal didn't try the release again"; }

echo "== config.toml saved with Windows line endings: Arr is still asked on its own address"
cp "$state/config.toml" "$w/config.lf"
sed -i 's/$/\r/' "$state/config.toml"
touch "$state/update-requested"
if run_updater "http://127.0.0.1:$bad2port/releases"; then :; fi
tried v99.0.1 || { cat "$w/upd"; fail "the updater didn't try the release again"; }
! grep -q "didn't start either" "$w/upd" || { cat "$w/upd"; fail "the updater didn't find Arr's address in a config with Windows line endings"; }
sh "$repo/install.sh" --yes --auto-update --no-at-boot >"$w/out" 2>&1 </dev/null || { cat "$w/out"; fail "a re-run didn't find Arr's address in a config with Windows line endings"; }
cat "$w/config.lf" >"$state/config.toml"

echo "== uninstall.sh --delete-data (dry run): Arr's folder, but not one whose config.toml isn't Arr's"
mkdir -p "$w/fresh" "$w/other"
cp "$state/config.toml" "$w/fresh/"
printf '[window]\nwidth = 80\n' >"$w/other/config.toml"
for d in fresh other; do
	sh "$repo/uninstall.sh" --yes --arr --delete-data --dry-run --bin-dir "$w/none" --state-dir "$w/$d" >"$w/$d.out" 2>&1 </dev/null || { cat "$w/$d.out"; fail "the uninstall dry run failed"; }
done
grep -q "would run: .*rm -rf -- $w/fresh" "$w/fresh.out" || { cat "$w/fresh.out"; fail "Arr's own folder wouldn't be deleted"; }
! grep -q 'rm -rf' "$w/other.out" && grep -q "config.toml isn't Arr's" "$w/other.out" || { cat "$w/other.out"; fail "another program's folder would be deleted"; }

echo "== turning automatic updates off removes the watcher too"
sh "$repo/install.sh" --yes --no-auto-update --no-at-boot >"$w/out" 2>&1 </dev/null || { cat "$w/out"; fail "install.sh --no-auto-update failed"; }
for f in arr-update.path arr-update.timer arr-update.service; do
	[ ! -e "$units/$f" ] || fail "$f is still installed"
done
[ ! -e "$bin/arr-update" ] && [ ! -e "$bin/arr.update-failed" ] || fail "the updater is still installed"

echo "update-now: all checks passed"
