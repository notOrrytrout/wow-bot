#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
lint=pub-use-of-private-extern-crate
if [ "${CARGO_ENCODED_RUSTFLAGS+x}" ]; then
    # Cargo gives encoded flags precedence over RUSTFLAGS, even when empty.
    sep=$(printf '\037')
    export CARGO_ENCODED_RUSTFLAGS="${CARGO_ENCODED_RUSTFLAGS:+$CARGO_ENCODED_RUSTFLAGS$sep}-D$sep$lint"
else
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-D $lint"
fi
exec cargo check --workspace --locked
