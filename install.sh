#!/bin/sh
# Installs the latest git-airfield release binary into ~/.local/bin. No Rust, no build.
set -eu

# In a function, so a download cut short runs nothing.
main() {
    repo=rokartur/git-airfield
    dir=$HOME/.local/bin
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64) target=aarch64-apple-darwin ;;
        Darwin-x86_64) target=x86_64-apple-darwin ;;
        Linux-x86_64) target=x86_64-unknown-linux-musl ;;
        Linux-aarch64 | Linux-arm64) target=aarch64-unknown-linux-musl ;;
        *)
            echo "git-airfield: no release binary for $(uname -s) $(uname -m)." >&2
            echo "  from source: cargo install --git https://github.com/$repo" >&2
            exit 1
            ;;
    esac
    # Unpacked next to the old binary first: a failed download leaves that one as it was.
    mkdir -p "$dir"
    tmp=$(mktemp -d "$dir/.git-airfield.XXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    url=https://github.com/$repo/releases/latest/download/git-airfield-$target.tar.gz
    if ! curl -fsSL "$url" | tar -xzf - -C "$tmp" git-airfield; then
        echo "git-airfield: no binary at $url" >&2
        echo "  from source: cargo install --git https://github.com/$repo" >&2
        exit 1
    fi
    mv "$tmp/git-airfield" "$dir/git-airfield"
    # The name of the tool up to v0.2.0, for hooks and scripts that still use it.
    ln -sf git-airfield "$dir/git-runway"
    echo "installed $dir/git-airfield"
    case ":$PATH:" in
        *":$dir:"*) ;;
        *) echo "add $dir to PATH" ;;
    esac
    echo "next, in your repository: git airfield init"
}

main
