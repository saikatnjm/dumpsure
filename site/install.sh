#!/bin/sh
# Downloads the newest Dumpsure, checks it, and installs or updates the service:
#   curl -fsSL https://saikatnjm.github.io/dumpsure/install.sh | sh
# To remove it and keep your backups, end the line with: sh -s -- --remove
set -eu

# Everything is in a function, so a download that is cut off runs nothing.
main() {
    from=${DUMPSURE_FROM:-https://github.com/saikatnjm/dumpsure/releases/latest/download}
    stop() { echo "$1" >&2; exit 1; }

    [ "$(uname -s)" = Linux ] || stop "Dumpsure runs on Linux only."
    case "$(uname -m)" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) stop "There is no ready-made Dumpsure for $(uname -m). Build it from source instead." ;;
    esac
    file=dumpsure-linux-$arch.tar.gz

    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    cd "$tmp"
    for f in "$file" SHA256SUMS; do
        curl -fsSLO "$from/$f" || stop "$f could not be downloaded. Check your connection, then try again."
    done
    grep " $file\$" SHA256SUMS | sha256sum -c - >/dev/null || stop "The download is damaged. Try again."
    tar -xzf "$file"

    if [ "$(id -u)" = 0 ]; then sh dumpsure/install.sh "$@"; else sudo sh dumpsure/install.sh "$@"; fi
}

main "$@"
