#!/usr/bin/env bash
# Fails if Cargo.lock takes any of this workspace's crate names from crates.io. A dependency
# which doesn't name our registry gets whatever crates.io has under that name, and runs its
# build script.
set -euo pipefail
cd "$(dirname "$0")/.."

names=$(sed -n 's/^name = "\(.*\)"$/\1/p' ./*/Cargo.toml services/*/Cargo.toml | tr '\n' ' ')

awk -v names="$names logrolling logrolling-core" '
    BEGIN { n = split(names, list); for (i = 1; i <= n; i++) ours[list[i]] = 1 }
    /^name = / { name = $3; gsub(/"/, "", name) }
    /^source = .*(crates\.io-index|index\.crates\.io)/ && name in ours {
        print "::error::Cargo.lock takes " name " from crates.io"
        bad = 1
    }
    END { exit bad }
' Cargo.lock
