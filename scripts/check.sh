#!/bin/sh
set -eu
cargo test --offline --locked
cargo build --release --offline --locked --bins
