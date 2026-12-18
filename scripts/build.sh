#!/usr/bin/env bash
# Builds gertie inside a container (the host is atomic: no toolchain).
# Builds localhost/gertie-dev (fedora:43, containers/) on first use; rustup
# and the cargo registry live in named volumes so later builds are
# incremental. Never run two of these at once: they share target/.
#
#   ./scripts/build.sh check             # cargo check, all targets
#   ./scripts/build.sh build             # release build, installs the binary to ~/.local/bin
#   ./scripts/build.sh build --debug     # debug build (faster to compile), installed the same way
#   ./scripts/build.sh test
#   ./scripts/build.sh clippy
#   ./scripts/build.sh fmt --all --check
#   ./scripts/build.sh audit             # cargo-audit (installed in the volume)
set -euo pipefail
cd "$(dirname "$0")/.."

IMAGE=localhost/gertie-dev

# The installed binary is the one used day to day: release unless asked
# otherwise (a debug build is several times slower at rendering and
# parsing). `--debug` is ours, not cargo's, so it is consumed here.
if [ "${1:-}" = "build" ]; then
  wants_debug=false
  args=()
  for argument in "$@"; do
    case "$argument" in
      --debug) wants_debug=true ;;
      *) args+=("$argument") ;;
    esac
  done
  if ! $wants_debug && [[ ! " ${args[*]} " =~ " --release " ]]; then
    args+=(--release)
  fi
  set -- "${args[@]}"
fi

if ! podman image exists "$IMAGE"; then
  podman build -t "$IMAGE" -f containers/gertie-dev.containerfile containers/
fi

# Named, with an init, and stopped on TERM or INT (#178): a stopped
# `podman run` client does not stop its container, which then kept the
# build lock and the shared cargo volume busy for the next run. --init
# puts catatonit at PID 1 so the signal reaches cargo (a bare bash at
# PID 1 ignores SIGTERM).
container="gertie-build-$$"
trap 'podman stop --time 2 "$container" >/dev/null 2>&1; exit 143' TERM
trap 'podman stop --time 2 "$container" >/dev/null 2>&1; exit 130' INT
podman run --rm --init --name "$container" \
  -v "$PWD":/work:Z \
  -v gertie-cargo-home:/root/.cargo:Z \
  -v gertie-rustup-home:/root/.rustup:Z \
  -w /work \
  --env RUSTFLAGS='-C link-arg=-Wl,-rpath,$ORIGIN/gertie-libs' \
  "$IMAGE" \
  bash -c '
    if [ ! -x /root/.cargo/bin/cargo ]; then
      curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs |
        sh -s -- -y --profile minimal --default-toolchain 1.97.1
    fi
    export PATH=/root/.cargo/bin:$PATH
    cargo "$@"
  ' _ "$@" &
# In the background and waited on, so a trap runs while the build
# does, not after it.
wait $! || exit $?

# The binary runs on the host, where the Wayland session, Vulkan driver,
# and font stack live. The container's library set is a superset of the
# host's: any shared library the binary needs that the host lacks
# (libxkbcommon-x11 on this Wayland-only OS, today) is copied from the
# image into gertie-libs/ beside the binary, which the rpath above resolves.
if [ "${1:-}" = "build" ]; then
  profile=debug
  for argument in "$@"; do
    case "$argument" in --release) profile=release ;; esac
  done
  binary="target/$profile/gertie"
  libs="target/$profile/gertie-libs"
  mkdir -p "$libs"
  missing=$(ldd "$binary" 2>/dev/null | awk '/not found/ {print $1}' | sort -u)
  if [ -n "$missing" ]; then
    podman run --rm -v "$PWD":/work:Z "$IMAGE" bash -c "
      for lib in $missing; do cp -L \"/usr/lib64/\$lib\" /work/$libs/; done
    "
  fi
  if ldd "$binary" 2>/dev/null | grep -q 'not found'; then
    echo "error: unresolved shared libraries:" >&2
    ldd "$binary" 2>/dev/null | grep 'not found' >&2
    exit 1
  fi
  # rename(2) over a running binary works where cp fails with Text file busy
  mkdir -p ~/.local/bin
  cp "$binary" ~/.local/bin/gertie.new
  mv -f ~/.local/bin/gertie.new ~/.local/bin/gertie
  rm -rf ~/.local/bin/gertie-libs
  cp -r "$libs" ~/.local/bin/gertie-libs
  echo "installed ~/.local/bin/gertie"
fi
