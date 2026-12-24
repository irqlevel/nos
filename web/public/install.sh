#!/bin/sh
# https://nos-os.tech/install.sh: nos onto this server's disk, from the Linux
# it runs now -- a provider's rescue system. It runs the installer of nos's
# newest release (scripts/installer/install.sh at the published Git tag),
# which fetches that release's system image, checks it against the
# release's SHA256SUMS and runs its dialog -- or nos-install, with the
# arguments given:
#
#   curl -fsSL https://nos-os.tech/install.sh | sh
#   curl -fsSL https://nos-os.tech/install.sh | sh -s -- disk /dev/sdb --wipe \
#       --network-here --ssh-key /root/.ssh/authorized_keys
#
# NOS_VERSION=vX.Y.Z runs that release's instead. The rest is in
# https://github.com/irqlevel/nos/blob/master/docs/install.md
#
# The whole of it is a function, called on the last line: a download cut
# short runs nothing.

nos_get() {
    set -eu
    nos_script=$(mktemp /tmp/nos-install-sh.XXXXXX)
    trap 'rm -f "$nos_script"' EXIT
    trap 'exit 1' HUP INT TERM
    nos_download() {
        if command -v curl >/dev/null 2>&1; then
            curl -fsSL --retry 3 -o "$nos_script" "$1"
        elif command -v wget >/dev/null 2>&1; then
            wget -q -O "$nos_script" "$1"
        else
            echo "nos: this needs curl or wget" >&2
            exit 1
        fi
    }
    # Pin the script and the system image to the same published tag.
    if [ -z "${NOS_VERSION:-}" ]; then
        nos_download https://api.github.com/repos/irqlevel/nos/releases/latest
        NOS_VERSION=$(sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' "$nos_script")
    fi
    case "$NOS_VERSION" in
        *[!0-9A-Za-z._+-]*|'') echo "nos: invalid release tag" >&2; exit 1 ;;
        v[0-9]*) ;;
        *) echo "nos: expected a v-prefixed release tag" >&2; exit 1 ;;
    esac
    nos_download "https://raw.githubusercontent.com/irqlevel/nos/$NOS_VERSION/scripts/installer/install.sh"
    export NOS_VERSION
    sh "$nos_script" "$@"
}

nos_get "$@"
