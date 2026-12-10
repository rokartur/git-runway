#!/bin/sh
# Installs the latest git-runway release binary into ~/.local/bin. No Rust, no build.
set -eu

# In a function, so a download cut short runs nothing.
main() {
    repo=rokartur/git-runway
    dir=$HOME/.local/bin
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64) target=aarch64-apple-darwin ;;
        Darwin-x86_64) target=x86_64-apple-darwin ;;
        Linux-x86_64) target=x86_64-unknown-linux-musl ;;
        Linux-aarch64 | Linux-arm64) target=aarch64-unknown-linux-musl ;;
        *)
            echo "git-runway: no release binary for $(uname -s) $(uname -m)." >&2
            echo "  from source: cargo install --git https://github.com/$repo" >&2
            exit 1
            ;;
    esac
    # Unpacked next to the old binary first: a failed download leaves that one as it was.
    mkdir -p "$dir"
    tmp=$(mktemp -d "$dir/.git-runway.XXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    curl -fsSL "https://github.com/$repo/releases/latest/download/git-runway-$target.tar.gz" | tar -xzf - -C "$tmp" git-runway
    mv "$tmp/git-runway" "$dir/git-runway"
    echo "installed $dir/git-runway"
    case ":$PATH:" in
        *":$dir:"*) ;;
        *) echo "add $dir to PATH" ;;
    esac
    echo "next, in your repository: git runway init"
}

main
