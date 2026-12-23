#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: Copyright the Vortex contributors

set -eu
here=$(cd "$(dirname "$0")" && pwd)
work=$(cd "${1:?Pass a new temporary directory}" && pwd)
base=f2139052d2723330360a3bf984cf5feea29acfd7
head=bf59bad801919cef8bf0eb5e0ef10349171567e8
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16

mkdir "$work/base" "$work/head" "$work/fixtures"
for rev in base head; do
    sha=$base
    if [ "$rev" = head ]; then sha=$head; fi
    echo "$rev $sha" | tee -a "$work/revisions.txt"
    git -C "$here/../.." archive -o "$work/tree.tar" "$sha"
    tar -xf "$work/tree.tar" -C "$work/$rev"
    rm "$work/tree.tar"
    (
        cd "$work/$rev"
        mkdir -p vortex-file/examples
        cp "$here/dict_filter.rs" vortex-file/examples/
        CARGO_TARGET_DIR="$PWD/target" cargo build --release --locked -p vortex-file \
            --example dict_filter --features object_store,object_store/aws
    )
done

cd "$work/fixtures"
for n in 1 16 64 256; do
    "$work/base/target/release/examples/dict_filter" "$n" "fixture-$n.vortex" write \
        </dev/null > "fixture-$n.txt" 2> "layout-$n.log" || { tail -30 "layout-$n.log"; exit 1; }
    cat "fixture-$n.txt"
done
echo "Generated files in $work/fixtures"
