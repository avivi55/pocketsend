binary := "target/armv7-unknown-linux-gnueabi/release/pocketsend"
app_out := "dist/pocketsend.app"

# Run host unit/integration tests and clippy with warnings as errors
host-test:
    cargo test
    cargo clippy --all-targets -- -D warnings

# Run the native host mock CLI harness
host-run *ARGS:
    cargo run -- {{ARGS}}

# Cross-compile release binary targeting ARMv7 glibc 2.23 via cargo-zigbuild (non-PIE ET_EXEC, execstack for dlopen of libinkview.so)
build-armv7:
    RUSTFLAGS="-C relocation-model=static -C link-arg=-no-pie" cargo zigbuild --release --target armv7-unknown-linux-gnueabi.2.23
    patchelf --set-execstack "{{binary}}"

# Verify DT_NEEDED shared libraries and max GLIBC_ symbol version <= 2.23
check-abi:
    #!/usr/bin/env bash
    set -euo pipefail
    bin="{{binary}}"
    if [ ! -f "$bin" ]; then
        echo "Binary not found: $bin (run 'just build-armv7' first)" >&2
        exit 1
    fi

    echo "=== ELF header type ==="
    elf_type=$(readelf -h "$bin" | awk '/Type:/{print $2}')
    echo "Type: $elf_type"
    if [ "$elf_type" != "EXEC" ]; then
        echo "ERROR: Expected non-PIE ET_EXEC binary for PocketBook compatibility, got: $elf_type" >&2
        exit 1
    fi

    echo "=== GNU_STACK flags ==="
    stack_flags=$(readelf -l "$bin" | awk '/GNU_STACK/{print $7}')
    echo "GNU_STACK: $stack_flags"
    if [ "$stack_flags" != "RWE" ]; then
        echo "ERROR: Expected GNU_STACK RWE (required to dlopen libinkview.so on glibc 2.41+), got: $stack_flags" >&2
        exit 1
    fi

    echo "=== DT_NEEDED libraries ==="
    needed=$(readelf -d "$bin" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p')
    echo "$needed"
    allowed=" libc.so.6 libm.so.6 libdl.so.2 libpthread.so.0 libgcc_s.so.1 ld-linux.so.3 "
    for lib in $needed; do
        case "$allowed" in
            *" $lib "*) ;;
            *)
                echo "ERROR: Unexpected shared library dependency: $lib" >&2
                exit 1
                ;;
        esac
    done

    echo "=== GLIBC symbol versions (max allowed: 2.23) ==="
    versions=$(readelf -V "$bin" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sort -uV || true)
    echo "$versions"
    if [ -n "$versions" ]; then
        echo "$versions" | awk -F'[_.]' '
            {
                maj = $2 + 0; min = $3 + 0; pat = ($4 == "" ? 0 : $4 + 0);
                if (maj > 2 || (maj == 2 && min > 23) || (maj == 2 && min == 23 && pat > 0)) {
                    print "ERROR: Symbol version exceeds GLIBC_2.23: " $0 > "/dev/stderr";
                    bad = 1;
                }
            }
            END { exit bad }
        '
    fi
    echo "ABI check passed."

# Build, verify ABI, and package dist/pocketsend.app
package-app: build-armv7 check-abi
    mkdir -p dist
    cp "{{binary}}" "{{app_out}}"
    chmod +x "{{app_out}}"
    ls -lh "{{app_out}}"
