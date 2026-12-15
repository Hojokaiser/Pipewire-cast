#!/bin/sh
# cargo wrapper: uses the private Rust toolchain in ~/.cache/audiodeck-build if it is there,
# so nothing has to be installed system-wide. Without it, plain `cargo` is used.
[ -f "$HOME/.cache/audiodeck-build/env.sh" ] && . "$HOME/.cache/audiodeck-build/env.sh"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/pipewire-cast-build/target}"
exec cargo "$@"
