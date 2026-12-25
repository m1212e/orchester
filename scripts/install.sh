#!/bin/sh
# Installs orchester.
#
#   curl -fsSL https://raw.githubusercontent.com/m1212e/orchester/main/scripts/install.sh | sh
#
# puts the `orchester` command on this machine, to manage clusters with.
# With `sh -s -- --node` it also installs what a server needs to be a node:
# containerd, nftables and the helper service. `orchester init <server>` and
# `orchester join <server>` do that over SSH by themselves.
set -eu

REPOSITORY=https://github.com/m1212e/orchester
# A mirror has the files of a release below <mirror>/v<version>/.
DOWNLOADS=${ORCHESTER_RELEASES:-$REPOSITORY/releases/download}
RELEASES=https://api.github.com/repos/m1212e/orchester/releases?per_page=100
# The daemon's user replaces the binary in an upgrade, so on a node the
# binary is in a directory that belongs to that user.
NODE_DIR=/usr/local/lib/orchester
NODE_HOME=/var/lib/orchester
NODE_USER_FILE=/etc/orchester/node-user
CONTAINERD_AT_LEAST=1.7

usage() {
    cat <<'END'
Usage: install.sh [options]

  --node            also install what a node of a cluster needs (Linux with
                    systemd; asks sudo unless it runs as root)
  --helper          only replace the helper service of a node, which upgrades
                    of the cluster leave as it is
  --user NAME       the user the daemon of the node runs as [default: the one
                    who runs this, or `orchester`, which is created, for root]
  --version X.Y.Z   the version to install [default: the newest]
  --binary FILE     install this file instead of downloading a release
  --help            show this
END
}

say() { printf '%s\n' "$*" >&2; }
fail() {
    say "Error: $*"
    exit 1
}
has() { command -v "$1" >/dev/null 2>&1; }

as_root() {
    if [ "$(id -u)" = 0 ]; then
        "$@"
    elif has sudo; then
        sudo "$@"
    else
        fail "this needs root: run it as root, or install sudo"
    fi
}

fetch() { # url [file]
    if has curl; then
        curl -fsSL --retry 3 ${2:+-o "$2"} "$1"
    elif has wget; then
        wget -q -O "${2:--}" "$1"
    else
        fail "curl or wget is needed"
    fi
}

# Whether version $1 is $2 or newer; both are numbers with dots.
at_least() {
    [ "$(printf '%s\n%s\n' "$1" "$2" | sort -t. -k1,1n -k2,2n -k3,3n | head -n 1)" = "$2" ]
}

target() {
    case $(uname -m) in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "there is no orchester for $(uname -m)" ;;
    esac
    case $(uname -s) in
    Linux) echo "$arch-unknown-linux-musl" ;;
    Darwin) echo "$arch-apple-darwin" ;;
    *) fail "there is no orchester for $(uname -s)" ;;
    esac
}

newest_version() {
    # Other tags are releases of the node image.
    fetch "$RELEASES" | sed -n 's/.*"tag_name": *"v\([0-9][0-9.]*\)".*/\1/p' | head -n 1
}

# Downloads the binary of a release to $1 and checks it.
download() {
    if [ -z "$version" ]; then
        version=$(newest_version) || true
        [ -n "$version" ] || fail "cannot find the newest release; pass one with --version, see $REPOSITORY/releases"
    fi
    file=orchester-$(target)
    say "Downloading orchester $version"
    fetch "$DOWNLOADS/v$version/$file" "$1" ||
        fail "there is no $file in release $version"
    wanted=$(fetch "$DOWNLOADS/v$version/SHA256SUMS" |
        sed -n "s/^\([0-9a-f]\{64\}\)  $file\$/\1/p")
    if has sha256sum; then
        got=$(sha256sum <"$1")
    else
        got=$(shasum -a 256 <"$1")
    fi
    [ -n "$wanted" ] && [ "${got%% *}" = "$wanted" ] ||
        fail "the download of $file is damaged: its checksum is not the one of the release"
}

# ------------------------------------------------------------------ a node

containerd_version() {
    has containerd || return 0
    containerd --version | sed 's/^[^ ]* [^ ]* v\{0,1\}\([0-9.]*\).*/\1/'
}

# Runs a package manager, whose long output matters only if it fails.
quietly() {
    as_root "$@" >"$work/log" 2>&1 || {
        cat "$work/log" >&2
        fail "\`$*\` failed"
    }
}

apt_get() { quietly env DEBIAN_FRONTEND=noninteractive apt-get -q -o DPkg::Lock::Timeout=120 "$@"; }

install_packages() {
    # What the distribution calls itself, as ID and ID_LIKE.
    . /etc/os-release
    like=" $ID ${ID_LIKE:-} "
    present=$(containerd_version)
    if [ -n "$present" ] && ! at_least "$present" "$CONTAINERD_AT_LEAST"; then
        fail "containerd $present is too old: orchester needs $CONTAINERD_AT_LEAST or newer"
    fi
    say "Installing containerd, nftables, iproute2 and e2fsprogs"
    case $like in
    *" debian "* | *" ubuntu "*)
        apt_get update
        apt_get install -y ca-certificates nftables iproute2 e2fsprogs
        [ -z "$present" ] || return 0
        offered=$(apt-cache policy containerd | sed -n 's/^ *Candidate: *\([0-9.]*\).*/\1/p')
        if [ -n "$offered" ] && at_least "$offered" "$CONTAINERD_AT_LEAST"; then
            apt_get install -y containerd
        else
            docker_apt_repository
            apt_get install -y containerd.io
        fi
        ;;
    *" rhel "* | *" fedora "* | *" centos "*)
        quietly dnf -y install ca-certificates nftables iproute e2fsprogs
        [ -z "$present" ] || return 0
        if [ "$ID" = fedora ]; then
            quietly dnf -y install containerd
        else
            say "Adding Docker's package repository, for containerd"
            fetch https://download.docker.com/linux/centos/docker-ce.repo "$work/docker.repo"
            as_root install -m 0644 "$work/docker.repo" /etc/yum.repos.d/docker-ce.repo
            quietly dnf -y install containerd.io
        fi
        ;;
    *" suse "* | *" opensuse "*)
        quietly zypper --non-interactive install ca-certificates nftables iproute2 e2fsprogs containerd
        ;;
    *" arch "*)
        quietly pacman -S --needed --noconfirm ca-certificates nftables iproute2 e2fsprogs containerd runc
        ;;
    *)
        for program in containerd runc nft ip mkfs.ext4 resize2fs; do
            has "$program" || PATH=$PATH:/usr/sbin:/sbin has "$program" ||
                fail "do not know how to install packages on ${PRETTY_NAME:-this system}: install containerd, runc, nftables, iproute2 and e2fsprogs, then run this again"
        done
        ;;
    esac
}

# Debian 12 only has a containerd that is too old.
docker_apt_repository() {
    say "Adding Docker's package repository, for a newer containerd"
    case $ID in
    debian | ubuntu) from=$ID suite=$VERSION_CODENAME ;;
    # Of a derivative, such as Linux Mint.
    *) if [ -n "${UBUNTU_CODENAME:-}" ]; then
        from=ubuntu suite=$UBUNTU_CODENAME
    else
        from=debian suite=${DEBIAN_CODENAME:-$VERSION_CODENAME}
    fi ;;
    esac
    fetch "https://download.docker.com/linux/$from/gpg" "$work/docker.asc"
    as_root install -D -m 0644 "$work/docker.asc" /etc/apt/keyrings/docker.asc
    echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/$from $suite stable" >"$work/docker.list"
    as_root install -m 0644 "$work/docker.list" /etc/apt/sources.list.d/docker.list
    apt_get update
}

install_node() {
    [ "$(uname -s)" = Linux ] || fail "only Linux machines can be nodes"
    [ -d /run/systemd/system ] || fail "a node needs systemd to run its services"
    install_packages
    quietly systemctl enable --now containerd

    if [ -z "$user" ]; then
        user=$(id -un)
        # Nothing that the network reaches should be root.
        [ "$user" != root ] || user=orchester
    fi
    if ! id "$user" >/dev/null 2>&1; then
        as_root useradd --system --user-group --create-home --home-dir "$NODE_HOME" \
            --shell /usr/sbin/nologin "$user"
        as_root chmod 0700 "$NODE_HOME"
    fi
    if [ "$(id -u)" = 0 ] && [ "$user" != root ]; then
        # `orchester` run by root on this machine acts as that user.
        mkdir -p "${NODE_USER_FILE%/*}"
        echo "$user" >"$NODE_USER_FILE"
    else
        # Its services run while it is not logged in.
        as_root loginctl enable-linger "$user"
    fi

    as_root install -d -o "$user" -g "$(id -gn "$user")" "$NODE_DIR"
    as_root install -o "$user" -g "$(id -gn "$user")" -m 0755 "$1" "$NODE_DIR/orchester.new"
    as_root mv "$NODE_DIR/orchester.new" "$NODE_DIR/orchester"
    as_root mkdir -p /usr/local/bin
    as_root ln -sf "$NODE_DIR/orchester" /usr/local/bin/orchester
    # Only the new helper knows what the new daemon asks of it.
    quietly "$NODE_DIR/orchester" helper install --user "$user"
    # On a machine that was a node before.
    as_root systemctl try-restart orchester.service 2>/dev/null || true
    [ "$(id -u)" = 0 ] || systemctl --user try-restart orchester.service 2>/dev/null || true
    say "Installed $("$NODE_DIR/orchester" --version) for a node, which runs as $user"
}

# -------------------------------------------------------------- its helper

HELPER_UNIT=/etc/systemd/system/orchester-helper.service
HELPER_CONFIG=/etc/orchester/helper.toml

install_helper() {
    user=$(as_root sed -n 's/^user = "\(.*\)"$/\1/p' "$HELPER_CONFIG")
    [ -n "$user" ] || fail "$HELPER_CONFIG does not say whom the helper serves"
    # Where only root can change it before it runs.
    new=/usr/local/libexec/orchester-helper.next
    as_root install -D -o root -g root -m 0755 "$1" "$new"
    quietly "$new" helper install --user "$user"
    say "Installed the helper of $("$new" --version)"
    as_root rm -f "$new"
}

# --------------------------------------------------------- the command only

install_command() {
    if [ "$(id -u)" = 0 ] || [ -w /usr/local/bin ]; then
        directory=/usr/local/bin
    else
        directory=$HOME/.local/bin
    fi
    mkdir -p "$directory"
    # A running one goes on with the old file.
    cp "$1" "$directory/.orchester.new"
    chmod 0755 "$directory/.orchester.new"
    mv "$directory/.orchester.new" "$directory/orchester"
    say "Installed $("$directory/orchester" --version) as $directory/orchester"
    case :$PATH: in
    *:"$directory":*) ;;
    *) say "Add $directory to your PATH to run it as \`orchester\`" ;;
    esac
    say "Next: \`orchester init root@<server>\` makes a server the first node of a cluster"
}

main() {
    node='' helper='' version='' binary='' user=''
    while [ $# -gt 0 ]; do
        case $1 in
        --node) node=1 ;;
        --helper) helper=1 ;;
        --user | --version | --binary)
            [ $# -gt 1 ] || fail "$1 needs a value"
            case $1 in
            --user) user=$2 ;;
            --version) version=${2#v} ;;
            --binary) binary=$2 ;;
            esac
            shift
            ;;
        --help | -h)
            usage
            exit 0
            ;;
        *)
            usage >&2
            exit 2
            ;;
        esac
        shift
    done

    if [ -n "$helper" ] && ! [ -e "$HELPER_UNIT" ]; then
        say "There is no helper service to replace on this machine"
        exit 0
    fi
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    trap 'exit 1' INT TERM
    if [ -z "$binary" ]; then
        binary=$work/orchester
        download "$binary"
    fi
    chmod +x "$binary" 2>/dev/null || true
    if [ -n "$helper" ]; then
        install_helper "$binary"
    elif [ -n "$node" ]; then
        install_node "$binary"
    else
        install_command "$binary"
    fi
}

# Only once all of it arrived.
main "$@"
