#!/usr/bin/env sh
# Installer. Downloads the release archive for this machine's OS/arch from
# GitHub Releases, verifies it against the release's SHA256SUMS, and places
# the binary in ~/.local/bin.
#
# Default (latest release):
#   curl -fsSL https://raw.githubusercontent.com/terrabyteian/rug/master/install.sh | sh
#
# Specific version:
#   curl -fsSL https://raw.githubusercontent.com/terrabyteian/rug/master/install.sh | RUG_VERSION=v0.13.3 sh
#
# Override the install location with RUG_INSTALL_DIR.
#
# This script is shared verbatim between the rug and vix repos apart from
# the config block below. Keep it that way: fix a bug here, copy it there.
set -eu

# --- Project config (the only lines that differ between repos) --------------
REPO="terrabyteian/rug"
BINARY="rug"
ENV_PREFIX="RUG"   # honours ${ENV_PREFIX}_VERSION and ${ENV_PREFIX}_INSTALL_DIR
# ---------------------------------------------------------------------------

eval "VERSION=\"\${${ENV_PREFIX}_VERSION:-}\""
eval "INSTALL_DIR=\"\${${ENV_PREFIX}_INSTALL_DIR:-\$HOME/.local/bin}\""

# ---------------------------------------------------------------------------
# Detect OS / architecture
# ---------------------------------------------------------------------------
OS="$(uname -s)"
case "$OS" in
  Darwin) OS="darwin" ;;
  Linux)  OS="linux"  ;;
  *)
    echo "error: unsupported OS: $OS" >&2
    exit 1
    ;;
esac

ARCH="$(uname -m)"
case "$ARCH" in
  x86_64)           ARCH="x86_64" ;;
  aarch64 | arm64)  ARCH="arm64"  ;;
  *)
    echo "error: unsupported architecture: $ARCH" >&2
    exit 1
    ;;
esac

# Only darwin-arm64 is shipped for macOS. An x86_64 shell running under
# Rosetta on Apple Silicon reports x86_64 here but runs the arm64 build
# natively; a real Intel Mac cannot run it at all (Rosetta only translates
# the other way).
if [ "$OS" = "darwin" ] && [ "$ARCH" = "x86_64" ]; then
  if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
    ARCH="arm64"
  else
    echo "error: no darwin-x86_64 build is available (Apple Silicon only)." >&2
    exit 1
  fi
fi

# ---------------------------------------------------------------------------
# Resolve version (env override or latest from GitHub API)
# ---------------------------------------------------------------------------
if [ -z "$VERSION" ]; then
  printf "==> Fetching latest release... "
  VERSION="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
    | grep '"tag_name"' \
    | sed 's/.*"tag_name": *"\([^"]*\)".*/\1/')"
  echo "$VERSION"
fi
[ -n "$VERSION" ] || { echo "error: could not determine latest release" >&2; exit 1; }

# Normalise: ensure leading 'v'.
case "$VERSION" in
  v*) ;;
  *)  VERSION="v${VERSION}" ;;
esac

echo "==> Installing ${BINARY} ${VERSION} (${OS}-${ARCH})"

# ---------------------------------------------------------------------------
# Download
# ---------------------------------------------------------------------------
ARCHIVE="${BINARY}-${VERSION}-${OS}-${ARCH}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
URL="${BASE_URL}/${ARCHIVE}"
SUMS="SHA256SUMS"
SUMS_URL="${BASE_URL}/${SUMS}"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "==> Downloading ${URL}"
curl -fsSL "$URL" -o "${TMP}/${ARCHIVE}"

# ---------------------------------------------------------------------------
# Verify the archive against the release's SHA256SUMS before unpacking.
#
# - SHA256SUMS present: the archive must be listed in it with a matching hash,
#   otherwise abort. A checksum file that exists but does not match is always
#   fatal.
# - SHA256SUMS absent (HTTP 404): releases cut before checksums were
#   published have none. Warn and install unverified, so pinning an older
#   version via ${ENV_PREFIX}_VERSION keeps working.
# - Any other failure fetching it (network error, 5xx, ...) is fatal, so a
#   flaky or blocked request cannot quietly skip verification.
# ---------------------------------------------------------------------------
echo "==> Downloading ${SUMS_URL}"
SUMS_STATUS="$(curl -sSL -o "${TMP}/${SUMS}" -w '%{http_code}' "$SUMS_URL")" || {
  echo "error: could not download ${SUMS_URL}" >&2
  exit 1
}

case "$SUMS_STATUS" in
  200)
    if command -v sha256sum >/dev/null 2>&1; then
      ACTUAL="$(sha256sum "${TMP}/${ARCHIVE}" | awk '{ print $1 }')"
    elif command -v shasum >/dev/null 2>&1; then
      ACTUAL="$(shasum -a 256 "${TMP}/${ARCHIVE}" | awk '{ print $1 }')"
    else
      echo "error: cannot verify ${ARCHIVE}: neither 'sha256sum' nor 'shasum' is installed." >&2
      echo "       Install one (coreutils or perl) and re-run; nothing was installed." >&2
      exit 1
    fi
    # Lines are "<hash>  <file>"; a leading '*' on the name marks binary mode.
    EXPECTED="$(awk -v f="$ARCHIVE" '$2 == f || $2 == "*" f { print $1; exit }' "${TMP}/${SUMS}")"
    if [ -z "$EXPECTED" ]; then
      echo "error: ${SUMS} for ${VERSION} has no entry for ${ARCHIVE}; nothing was installed." >&2
      exit 1
    fi
    if [ "$ACTUAL" != "$EXPECTED" ]; then
      echo "error: checksum mismatch for ${ARCHIVE}" >&2
      echo "       expected: ${EXPECTED}" >&2
      echo "       actual:   ${ACTUAL}" >&2
      echo "       The download is corrupt or has been tampered with; nothing was installed." >&2
      exit 1
    fi
    echo "==> Verified SHA-256 checksum"
    ;;
  404)
    echo "warning: ${VERSION} predates published checksums (no ${SUMS} in the release)." >&2
    echo "warning: installing ${ARCHIVE} WITHOUT integrity verification." >&2
    ;;
  *)
    echo "error: could not download ${SUMS_URL} (HTTP ${SUMS_STATUS})" >&2
    exit 1
    ;;
esac

tar -xzf "${TMP}/${ARCHIVE}" -C "$TMP"

# ---------------------------------------------------------------------------
# Install
# ---------------------------------------------------------------------------
mkdir -p "$INSTALL_DIR" 2>/dev/null || sudo mkdir -p "$INSTALL_DIR"

if [ -w "$INSTALL_DIR" ]; then
  SUDO=""
else
  echo "==> ${INSTALL_DIR} is not writable — using sudo"
  SUDO="sudo"
fi

# Stage inside INSTALL_DIR so the final step is a same-filesystem rename().
# Copying over the existing binary would reuse its inode, and macOS caches a
# binary's code signature per inode: the kernel would check the new bytes
# against the old cached hash and SIGKILL it at exec as "Code Signature
# Invalid". A rename gives the new binary its own inode.
STAGE="${INSTALL_DIR}/.${BINARY}.new.$$"
trap 'rm -rf "$TMP"; $SUDO rm -f "$STAGE"' EXIT

$SUDO cp "${TMP}/${BINARY}" "$STAGE"
$SUDO chmod 755 "$STAGE"
$SUDO mv -f "$STAGE" "${INSTALL_DIR}/${BINARY}"

echo "==> Installed: ${INSTALL_DIR}/${BINARY} ($("${INSTALL_DIR}/${BINARY}" --version))"

# Warn if the install dir isn't on PATH (common for ~/.local/bin on a fresh setup).
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo "==> note: ${INSTALL_DIR} is not on your PATH — add it with:"
    echo "         export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
