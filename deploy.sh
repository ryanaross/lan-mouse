#!/usr/bin/env bash
# Build + deploy lan-mouse to the Mac and/or the desktop.
#
#   ./deploy.sh            # both machines (default)
#   ./deploy.sh mac        # Mac only
#   ./deploy.sh desktop    # desktop only (syncs source over ssh, builds remotely)
#   ./deploy.sh both
#
# Options:
#   --no-restart   build + install but don't restart the service
#   --no-sync      desktop: skip the rsync, build whatever source is already there
#
# This script never touches `enable_clipboard` in either config — flip that
# yourself when you're ready. It also can't re-grant macOS TCC (Accessibility /
# Input Monitoring); if the cdhash changed it prints a reminder.
set -euo pipefail

# ---- config -----------------------------------------------------------------
MAC_REPO="$HOME/git/lan-mouse"
MAC_BIN="$HOME/.local/bin/lan-mouse"
MAC_SIGN_ID="LanMouse Dev"          # stable identity so TCC survives rebuilds
MAC_IDENTIFIER="de.feschber.LanMouse"

DESK_HOST="home"                                   # ssh alias (LAN/VPN only)
DESK_REPO="Documents/git/lan-mouse"                # relative to remote $HOME
DESK_BIN="/usr/local/bin/lan-mouse"
DESK_FEATURES="libei_capture,libei_emulation"
DESK_SERVICE="lan-mouse.service"

# ---- args -------------------------------------------------------------------
TARGET="both"
RESTART=1
SYNC=1
MAC_OK=1        # cleared if the Mac's backends don't come up after restart
for arg in "$@"; do
  case "$arg" in
    mac|desktop|both) TARGET="$arg" ;;
    --no-restart)     RESTART=0 ;;
    --no-sync)        SYNC=0 ;;
    *) echo "unknown arg: $arg" >&2; exit 2 ;;
  esac
done

say() { printf '\n\033[1;36m==> %s\033[0m\n' "$*"; }
ok()  { printf '\033[1;32m    %s\033[0m\n' "$*"; }

# ---- Mac --------------------------------------------------------------------
deploy_mac() {
  say "Mac: building release binary"
  ( cd "$MAC_REPO" && cargo build --release )

  say "Mac: installing to $MAC_BIN (fresh inode)"
  rm -f "$MAC_BIN"                                 # avoid SIGKILL-137 stale-codesign trap
  cp "$MAC_REPO/target/release/lan-mouse" "$MAC_BIN"
  ok "installed"

  say "Mac: signing with stable identity"
  if security find-identity -p codesigning | grep -q "$MAC_SIGN_ID"; then
    # Fixed identity + identifier => stable designated requirement => TCC grants
    # persist across rebuilds (no more re-granting every deploy).
    codesign -f -s "$MAC_SIGN_ID" --identifier "$MAC_IDENTIFIER" "$MAC_BIN"
    ok "signed as $MAC_IDENTIFIER"
  else
    printf '\033[1;33m    no "%s" identity found — binary stays ad-hoc and TCC will break on rebuild.\n    Run ./setup-signing.sh once, then re-deploy.\033[0m\n' "$MAC_SIGN_ID"
  fi

  if [ "$RESTART" = 1 ]; then
    say "Mac: restarting LaunchAgent"
    lanmouse restart
    lanmouse status

    # Freeze guard: if capture/emulation can't come up (e.g. TCC voided by a
    # re-sign), the Mac becomes a black hole — crossing to it strands the cursor
    # and freezes the sending machine. Detect it here and DON'T bring up the
    # desktop against a dead Mac.
    say "Mac: waiting for input backends"
    sleep 6
    local log="$HOME/Library/Logs/lan-mouse.log" last_cap
    last_cap="$(grep -E 'using capture backend|accessibility permission is required' "$log" 2>/dev/null | tail -1)"
    if [[ "$last_cap" == *"using capture backend: MacOS"* ]]; then
      ok "Mac capture + emulation healthy"
    else
      MAC_OK=0
      printf '\033[1;31m    Mac backends did NOT come up — likely needs a TCC re-grant.\n    Last log line: %s\n    Re-grant Accessibility + Input Monitoring for ~/.local/bin/lan-mouse, then re-run.\033[0m\n' "${last_cap:-<none>}"
    fi
  fi
}

# ---- desktop ----------------------------------------------------------------
deploy_desktop() {
  if [ "$SYNC" = 1 ]; then
    say "Desktop: syncing source -> $DESK_HOST:$DESK_REPO"
    rsync -az --delete \
      --exclude '/target' --exclude '/.git' \
      "$MAC_REPO/" "$DESK_HOST:$DESK_REPO/"
    ok "synced"
  fi

  say "Desktop: building release binary (features: $DESK_FEATURES)"
  ssh "$DESK_HOST" "cd ~/$DESK_REPO && source ~/.cargo/env && \
    cargo build --release --features $DESK_FEATURES"

  say "Desktop: installing to $DESK_BIN"
  ssh "$DESK_HOST" "sudo install -m755 ~/$DESK_REPO/target/release/lan-mouse $DESK_BIN"
  ok "installed"

  if [ "$RESTART" = 1 ]; then
    say "Desktop: restarting $DESK_SERVICE"
    ssh "$DESK_HOST" "systemctl --user restart $DESK_SERVICE && \
      systemctl --user is-active $DESK_SERVICE"
  fi
}

# ---- run --------------------------------------------------------------------
case "$TARGET" in
  mac)     deploy_mac ;;
  desktop) deploy_desktop ;;
  both)
    deploy_mac
    if [ "$MAC_OK" = 1 ]; then
      deploy_desktop
    else
      printf '\n\033[1;31m==> SKIPPING desktop — Mac is unhealthy; starting the desktop now would\n    strand the cursor on the Mac and freeze desktop input. Fix the Mac first.\033[0m\n'
      exit 1
    fi
    ;;
esac

say "done ($TARGET)"
