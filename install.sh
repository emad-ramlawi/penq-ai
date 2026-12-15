#!/usr/bin/env bash
# penq-ai installer: builds from source on this machine and installs for the
# current user. Works on any Linux with PipeWire (Fedora, Ubuntu/Debian, Arch,
# openSUSE, ...).
#
#   ./install.sh               install build tools, build, install
#   ./install.sh --no-deps     don't install system packages (you did it already)
#   ./install.sh --uninstall   remove penq-ai (keeps your settings)
#   ./install.sh --purge       remove penq-ai and its settings / API key
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"

APP=penq-ai
MIN_RUST=1.96
BIN_DIR="$HOME/.local/bin"
APPS_DIR="$HOME/.local/share/applications"
ICON_DIR="$HOME/.local/share/icons/hicolor/scalable/apps"
DESKTOP_DIR=$(xdg-user-dir DESKTOP 2>/dev/null || echo "$HOME/Desktop")

say()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

NO_DEPS=0 MODE=install
for a in "$@"; do
  case "$a" in
    --no-deps) NO_DEPS=1 ;;
    --uninstall) MODE=uninstall ;;
    --purge) MODE=purge ;;
    -h|--help) sed -n '2,11p' "$0"; exit 0 ;;
    *) die "unknown option: $a" ;;
  esac
done

[ "$(id -u)" -ne 0 ] || die "run this as your normal user, not root (it asks for sudo when needed)"

# --- remove old copies --------------------------------------------------------
remove_installed() {
  pkill -x "$APP" 2>/dev/null && sleep 1 || true
  rm -f "$BIN_DIR/$APP" "$APPS_DIR/$APP.desktop" "$ICON_DIR/$APP.svg" \
        "$DESKTOP_DIR/$APP.desktop" "$HOME/Desktop/$APP.desktop"
  # Older versions were called "Computer Helper".
  for d in "$APPS_DIR" "$DESKTOP_DIR" "$HOME/Desktop"; do
    [ -d "$d" ] || continue
    grep -l -s -e '^Name=Computer Helper$' -e "^Exec=.*$APP" "$d"/*.desktop 2>/dev/null \
      | xargs -r rm -f || true
  done
  update-desktop-database "$APPS_DIR" 2>/dev/null || true
  gtk-update-icon-cache -q "$HOME/.local/share/icons/hicolor" 2>/dev/null || true
}

if [ "$MODE" != install ]; then
  say "Removing $APP"
  remove_installed
  if [ "$MODE" = purge ]; then
    rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/$APP"
    say "Settings and API key removed"
  fi
  say "Done"
  exit 0
fi

# --- system packages ----------------------------------------------------------
have_build_deps() {
  command -v cc >/dev/null && command -v clang >/dev/null && command -v pkg-config >/dev/null &&
    pkg-config --exists libpipewire-0.3 alsa 2>/dev/null
}

install_deps() {
  local SUDO=""; [ "$(id -u)" -eq 0 ] || SUDO=sudo
  if command -v dnf >/dev/null; then
    $SUDO dnf install -y gcc clang pkgconf-pkg-config pipewire-devel alsa-lib-devel curl
  elif command -v apt-get >/dev/null; then
    $SUDO apt-get update
    $SUDO apt-get install -y build-essential clang libclang-dev pkg-config \
      libpipewire-0.3-dev libspa-0.2-dev libasound2-dev curl
  elif command -v pacman >/dev/null; then
    $SUDO pacman -S --needed --noconfirm base-devel clang pkgconf pipewire alsa-lib curl
  elif command -v zypper >/dev/null; then
    $SUDO zypper install -y gcc clang pkgconf pipewire-devel alsa-devel curl
  elif command -v xbps-install >/dev/null; then
    $SUDO xbps-install -Sy base-devel clang pkg-config pipewire-devel alsa-lib-devel curl
  elif command -v apk >/dev/null; then
    $SUDO apk add build-base clang-dev pkgconf pipewire-dev alsa-lib-dev curl
  elif command -v eopkg >/dev/null; then
    $SUDO eopkg install -y -c system.devel clang pipewire-devel alsa-lib-devel curl
  else
    die "unknown package manager. Install: a C compiler, clang, pkg-config, PipeWire and ALSA development headers, then rerun with --no-deps"
  fi
}

if have_build_deps; then
  say "Build tools already installed"
elif [ "$NO_DEPS" = 1 ]; then
  die "missing build tools (C compiler, clang, pkg-config, libpipewire-0.3 / alsa headers)"
else
  say "Installing build tools (needs your password)"
  install_deps
  have_build_deps || die "build tools still missing after install"
fi

# --- Rust ---------------------------------------------------------------------
version_ok() { [ "$(printf '%s\n%s\n' "$MIN_RUST" "$1" | sort -V | head -1)" = "$MIN_RUST" ]; }
rust_version() { "$@" --version 2>/dev/null | awk '{print $2}' | cut -d- -f1; }

CARGO=()
if command -v cargo >/dev/null && v=$(rust_version rustc) && version_ok "$v"; then
  CARGO=(cargo)
elif [ -x "$HOME/.cargo/bin/rustup" ] || command -v rustup >/dev/null; then
  RUSTUP=$(command -v rustup || echo "$HOME/.cargo/bin/rustup")
  say "Updating Rust (need $MIN_RUST or newer)"
  "$RUSTUP" toolchain install stable --profile minimal
  CARGO=("$RUSTUP" run stable cargo)
else
  say "Installing Rust in your home folder with rustup (need $MIN_RUST or newer)"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
    sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path
  CARGO=("$HOME/.cargo/bin/rustup" run stable cargo)
fi
say "Using $("${CARGO[@]}" --version)"

# --- build --------------------------------------------------------------------
say "Building $APP (first build takes a few minutes)"
"${CARGO[@]}" build --release --locked
BUILT="target/release/$APP"
[ -x "$BUILT" ] || die "build did not produce $BUILT"

# --- install ------------------------------------------------------------------
say "Removing older copies"
remove_installed

say "Installing"
install -Dm755 "$BUILT" "$BIN_DIR/$APP"
install -Dm644 packaging/$APP.svg "$ICON_DIR/$APP.svg"
mkdir -p "$APPS_DIR"
sed "s|^Exec=.*|Exec=$BIN_DIR/$APP|" packaging/$APP.desktop > "$APPS_DIR/$APP.desktop"
chmod 644 "$APPS_DIR/$APP.desktop"
update-desktop-database "$APPS_DIR" 2>/dev/null || true
gtk-update-icon-cache -q "$HOME/.local/share/icons/hicolor" 2>/dev/null || true

if [ "${DESKTOP_ICON:-1}" = 1 ] && [ -d "$DESKTOP_DIR" ]; then
  install -m755 "$APPS_DIR/$APP.desktop" "$DESKTOP_DIR/$APP.desktop"
  gio set "$DESKTOP_DIR/$APP.desktop" metadata::trusted true 2>/dev/null || true
fi

# --- runtime checks (warnings only) -------------------------------------------
[ -S "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/pipewire-0" ] ||
  warn "PipeWire doesn't seem to be running: sound and screen sharing need it"
if ! busctl --user status org.freedesktop.portal.Desktop >/dev/null 2>&1 &&
   ! ls /usr/libexec/xdg-desktop-portal /usr/lib/xdg-desktop-portal >/dev/null 2>&1; then
  warn "xdg-desktop-portal not found: screen sharing needs it (plus the portal for your desktop, e.g. xdg-desktop-portal-gnome or -kde)"
fi

say "Installed $("$BIN_DIR/$APP" --version 2>/dev/null || echo "$APP")"
echo "    Open \"$APP\" from the app menu, or run: $BIN_DIR/$APP"
