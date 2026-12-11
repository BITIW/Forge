#!/bin/sh
set -eu
root=$FORGE_TEST_ROOT
mode=$FORGE_TEST_MODE
program=${0##*/}

identity() {
    name=${1%%=*}
    name=${name%%:*}
    name=${name%.deb}
    printf '%s' "$name"
}

metadata() {
    section=libs
    case $1 in librust-*-dev) section=rust ;; esac
    priority=optional
    if test "$mode:$1" = mass-safety:build-tool; then priority=required; fi
    printf 'Package: %s\nArchitecture: amd64\nVersion: 1.0\nSection: %s\nPriority: %s\n' "$1" "$section" "$priority"
}

check_local_install() {
    source_list=
    source_parts=
    for arg do
        case $arg in
            --no-download) exit 93 ;;
            Dir::Etc::sourcelist=*) source_list=${arg#*=} ;;
            Dir::Etc::sourceparts=*) source_parts=${arg#*=} ;;
            *.deb) test "${arg#/}" != "$arg" ;;
        esac
    done
    test -f "$source_list" && test ! -s "$source_list"
    test -d "$source_parts" && test -z "$(ls -A "$source_parts")"
}

case $program in
    dpkg)
        test "$1" = --print-architecture
        echo amd64
        ;;
    dpkg-query)
        for package in demo-app demo-extra libdemo build-tool libtoolchain libsample-dev libnested-dev libsupport-dev librust-sample-dev librust-leaf-dev; do
            if test -f "$root/installed-$package"; then
                metadata "$package"
                printf 'Status: install ok installed\n\n'
            fi
        done
        ;;
    apt-mark)
        test "$1" = showauto
        for package in demo-app demo-extra libdemo build-tool libtoolchain libsample-dev libnested-dev libsupport-dev librust-sample-dev librust-leaf-dev; do
            if test -f "$root/auto-$package"; then
                echo "$package"
            fi
        done
        ;;
    apt-cache)
        case "$*" in
            *'showsrc '*)
                metadata "$3"
                case "$mode:$3" in
                    cargo-registry:demo-app) echo 'Build-Depends: librust-sample-dev' ;;
                    dev-cache:demo-app|dev-native:demo-app) echo 'Build-Depends: libsample-dev (>= 1.0), build-tool' ;;
                    dev-cache:libsample-dev|dev-native:libsample-dev) echo 'Build-Depends: libnested-dev' ;;
                esac
                ;;
            'policy missing-demo:'*) printf '  Candidate: (none)\n' ;;
            'policy '*) printf '  Candidate: 1.0\n' ;;
            'show '*) metadata "$(identity "$2")" ;;
            *) exit 91 ;;
        esac
        ;;
    apt-get)
        previous=
        local_debs=no
        for arg do
            case $arg in
                indextargets|source|download|build-dep|install|upgrade|remove) action=$arg ;;
                *.deb) local_debs=yes ;;
            esac
            previous=$arg
        done
        package=$(identity "$previous")
        case $action in
            indextargets) echo "Sources $root/sources" ;;
            source)
                mkdir -p "$package/debian"
                echo "$package" > "$package/debian/control"
                printf '#!/usr/bin/make -f\n' > "$package/debian/rules"
                printf '# test\n' > "$package/Makefile"
                echo "$PWD" >> "$root/workspaces"
                ;;
            build-dep)
                printf '%s\n' "$package" >> "$root/build-plans"
                case " $* " in *' --arch-only '*) ;; *) exit 98 ;; esac
                case "$mode:$package" in
                    self:demo-app)
                        if test ! -f "$root/installed-demo-app"; then
                            echo 'Inst demo-app (1.0 test [amd64])'
                        fi
                        ;;
                    mass-safety:demo-app) echo 'Inst build-tool (1.0 test [amd64])' ;;
                    binary-tools:demo-app)
                        echo 'Inst libtoolchain (1.0 test [amd64])'
                        echo 'Inst build-tool (1.0 test [amd64])'
                        ;;
                    binary-tools:*) exit 99 ;;
                    cargo-registry:demo-app)
                        if test ! -f "$root/installed-librust-leaf-dev"; then echo 'Inst librust-leaf-dev (1.0 test [amd64])'; fi
                        if test ! -f "$root/installed-librust-sample-dev"; then echo 'Inst librust-sample-dev (1.0 test [amd64])'; fi
                        ;;
                    dev-cache:demo-app|dev-native:demo-app)
                        if test ! -f "$root/installed-libsample-dev"; then echo 'Inst libsample-dev (1.0 test [amd64])'; fi
                        if test ! -f "$root/installed-build-tool"; then echo 'Inst build-tool (1.0 test [amd64])'; fi
                        ;;
                    dev-cache:libsample-dev|dev-native:libsample-dev)
                        if test ! -f "$root/installed-libnested-dev"; then echo 'Inst libnested-dev (1.0 test [amd64])'; fi
                        ;;
                    dev-cache:libnested-dev|dev-native:libnested-dev) exit 99 ;;
                esac
                ;;
            upgrade)
                echo 'Inst demo-app [0.9] (1.0 test [amd64])'
                echo 'Inst libdemo [0.9] (1.0 test [amd64])'
                ;;
            remove)
                echo 'Remv demo-app [1.0]'
                if test "$mode" = cascade; then echo 'Remv libdemo [1.0]'; fi
                ;;
            download)
                if test "$mode:$package" = unavailable-tracer:strace; then exit 90; fi
                echo "download $package" >> "$root/events"
                echo "$package" > "$package.deb"
                ;;
            install)
                case " $* " in *' -s '*) ;; *) exit 92 ;; esac
                if test "$local_debs" = yes; then
                    check_local_install "$@"
                    for arg do
                        case $arg in *.deb) printf 'Inst %s (1.0 local-deb [amd64])\n' "$(cat "$arg")" ;; esac
                    done
                else
                    if { test "$package" = demo-app || test "$package" = demo-extra; } && test "$mode" != self && test "$mode" != binary-tools && test "$mode" != mass-safety && test "$mode" != cargo-registry && test "$mode" != cargo-runtime && test "$mode" != dev-cache && test "$mode" != dev-native && test "$mode" != independent && test ! -f "$root/installed-libdemo"; then
                        echo 'Inst libdemo (1.0 test [amd64])'
                    fi
                    if test "$mode" = dev-cache && test "$package" = libsample-dev && test ! -f "$root/installed-libsupport-dev"; then
                        echo 'Inst libsupport-dev (1.0 test [amd64])'
                    fi
                    case "$mode:$package" in
                        cargo-runtime:demo-app)
                            if test ! -f "$root/installed-librust-sample-dev"; then echo 'Inst librust-sample-dev (1.0 test [amd64])'; fi
                            if test ! -f "$root/installed-librust-leaf-dev"; then echo 'Inst librust-leaf-dev (1.0 test [amd64])'; fi
                            ;;
                        cargo-runtime:librust-sample-dev)
                            case " $* " in
                                *' librust-leaf-dev:amd64=1.0 '*) ;;
                                *) if test ! -f "$root/installed-librust-leaf-dev"; then echo 'Inst librust-leaf-dev (1.0 test [amd64])'; fi ;;
                            esac
                            ;;
                    esac
                    for arg do
                        case $arg in
                            demo-app:amd64=1.0|demo-extra:amd64=1.0|libdemo:amd64=1.0|build-tool:amd64=1.0|libtoolchain:amd64=1.0|libsample-dev:amd64=1.0|libnested-dev:amd64=1.0|libsupport-dev:amd64=1.0|librust-sample-dev:amd64=1.0|librust-leaf-dev:amd64=1.0)
                                printf 'Inst %s (1.0 test [amd64])\n' "$(identity "$arg")"
                                ;;
                        esac
                    done
                fi
                ;;
        esac
        ;;
    dpkg-buildflags)
        echo '-g -O2'
        ;;
    dpkg-buildpackage)
        test "$1" = -B
        package=${PWD##*/}
        echo "build $package" >> "$root/events"
        echo "$package: compiling fixture"
        echo "$package: compiler diagnostic" >&2
        case "$mode:$package" in
            failure:libdemo|independent:libdemo|native-build-failure:libdemo)
                echo 'compiler failure' >&2
                exit 47
                ;;
            interrupt:libdemo) sleep 60 ;;
            verbose:libdemo)
                attempts=0
                until test -f "$root/continue"; do
                    attempts=$((attempts + 1))
                    test "$attempts" -lt 100 || exit 48
                    sleep 0.1
                done
                ;;
        esac
        echo "$package" > "../$package.deb"
        ;;
    dpkg-deb)
        case "$1" in
            --field) metadata "$(cat "$2")" ;;
            --extract)
                test "$(cat "$2")" = strace
                mkdir -p "$3/usr/bin"
                cp "$root/strace-fixture" "$3/usr/bin/strace"
                printf '%s\n' "$3" >> "$root/tracer-paths"
                ;;
            *) exit 92 ;;
        esac
        ;;
    strace)
        if test "$1" = -qq; then exit 0; fi
        while test "$1" != --; do
            if test "$1" = -o; then
                shift
                output=$1
            fi
            shift
        done
        shift
        if test "$mode" = native-ignored; then
            flag=-march=x86-64
        else
            flag=-march=native
        fi
        printf 'execve("/usr/bin/gcc", ["gcc", "%s", "-c", "fixture.c"], []) = 0\n' "$flag" > "$output.1"
        exec "$@"
        ;;
    sudo)
        if test "$1" = -v; then exit 0; fi
        test "$1" = -n
        shift 5
        case $1 in
            apt-get)
                check_local_install "$@"
                for arg do
                    case $arg in
                        *.deb)
                            package=$(cat "$arg")
                            echo "install $package" >> "$root/events"
                            touch "$root/installed-$package"
                            rm -f "$root/auto-$package"
                            ;;
                    esac
                done
                ;;
            dpkg)
                for argument do last=$argument; done
                package=$(identity "$last")
                echo "remove $package" >> "$root/events"
                rm "$root/installed-$package"
                ;;
            apt-mark)
                test "$2" = auto
                shift 2
                for arg do
                    echo "auto $arg" >> "$root/events"
                    touch "$root/auto-$(identity "$arg")"
                done
                ;;
            *) exit 95 ;;
        esac
        ;;
    *) exit 96 ;;
esac
exit 0
