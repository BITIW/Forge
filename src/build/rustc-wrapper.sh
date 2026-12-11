#!/bin/sh
set -eu
compiler=$1
shift
compile=no
target=$FORGE_RUSTC_HOST
next=argument
for arg do
    if [ "$next" = target ]; then
        target=$arg
        next=argument
        continue
    fi
    case $arg in
        --crate-name|--crate-name=*) compile=yes ;;
        --target) next=target ;;
        --target=*) target=${arg#--target=} ;;
        --print|--print=*|--version|-V|-vV|--help|-h|@*|--)
            compile=no
            break
            ;;
    esac
done
if [ "$compile" = yes ] && [ "$next" = argument ] && [ "$target" = "$FORGE_RUSTC_HOST" ]; then
    set -- "$@" -C target-cpu=native
fi
if [ -n "${FORGE_RUSTC_INNER_WRAPPER:-}" ]; then
    exec "$FORGE_RUSTC_INNER_WRAPPER" "$compiler" "$@"
fi
exec "$compiler" "$@"
