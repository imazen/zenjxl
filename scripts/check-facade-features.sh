#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

check_backends() {
    local name=$1 expected=$2 graph backends
    shift 2
    graph=$(cargo tree --edges normal --prefix none --format '{p}' "$@")
    backends=$(awk '
        $1 == "jxl-encoder" { encode = 1 }
        $1 == "zenjxl-decoder" { decode = 1 }
        END { printf "%s%s", (encode ? " encoder" : ""), (decode ? " decoder" : "") }
    ' <<< "$graph")
    backends=${backends# }
    backends=${backends:-none}
    if [[ "$backends" != "$expected" ]]; then
        printf 'features %s: expected %s, resolved %s\n' "$name" "$expected" "$backends" >&2
        return 1
    fi
    printf 'features %s: %s\n' "$name" "$backends"
}

check_backends default 'encoder decoder'
check_backends minimal none --no-default-features
check_backends zencodec none --no-default-features --features zencodec
check_backends metadata-rewrite none --no-default-features --features metadata-rewrite
check_backends encode encoder --no-default-features --features encode
check_backends encode,zencodec encoder --no-default-features --features encode,zencodec
check_backends parallel encoder --no-default-features --features parallel
check_backends butteraugli-loop encoder --no-default-features --features butteraugli-loop
check_backends __expert encoder --no-default-features --features __expert
check_backends decode decoder --no-default-features --features decode
check_backends decode,zencodec decoder --no-default-features --features decode,zencodec
check_backends threads decoder --no-default-features --features threads
check_backends cms decoder --no-default-features --features cms
check_backends inventory decoder --no-default-features --features inventory
check_backends collections decoder --no-default-features --features collections
check_backends reconstruct-hdr decoder --no-default-features --features reconstruct-hdr
check_backends jpeg-lossy 'encoder decoder' --no-default-features --features jpeg-lossy
