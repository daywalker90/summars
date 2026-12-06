#!/bin/bash
set -x
# Get the directory of the script
script_dir=$(dirname -- "$(readlink -f -- "$0")")

cargo_toml_path="$script_dir/../Cargo.toml"

# Use grep and awk to extract the name and version
name=$(awk -F'=' '/^\[package\]/ { in_package = 1 } in_package && /^[[:space:]]*name[[:space:]]*=/ { gsub(/[" ]/, "", $2); print $2; exit }' "$cargo_toml_path")
version=$(awk -F'=' '/^\[package\]/ { in_package = 1 } in_package && /^[[:space:]]*version[[:space:]]*=/ { gsub(/[" ]/, "", $2); print $2; exit }' "$cargo_toml_path")

get_platform_file_end() {
    machine=$(uname -m)
    kernel=$(uname -s)

    case $kernel in
        Darwin)
            echo 'universal-apple-darwin.zip'
            ;;
        Linux)
            case $machine in
                x86_64)
                    echo 'x86_64-linux-gnu.tar.gz'
                    ;;
                armv7l)
                    echo 'armv7-linux-gnueabihf.tar.gz'
                    ;;
                aarch64)
                    echo 'aarch64-linux-gnu.tar.gz'
                    ;;
                *)
                    echo "No self-compiled binary found and unsupported release-architecture: $machine" >&2
                    exit 1
                    ;;
            esac
            ;;
        *)
            echo "No self-compiled binary found and unsupported OS: $kernel" >&2
            exit 1
            ;;
    esac
}
platform_file_end=$(get_platform_file_end) || exit 1
archive_file=$name-v$version-$platform_file_end

github_url="https://github.com/daywalker90/$name/releases/download/v$version/$archive_file"


# Download the archive using curl
if ! curl -fL --retry 3 --retry-delay 3 "$github_url" -o "$script_dir/$archive_file"; then
    echo "Error downloading the file from $github_url" >&2
    exit 1
fi

# Extract the contents
if [[ $archive_file == *.tar.gz ]]; then
    if ! tar -xzvf "$script_dir/$archive_file" -C "$script_dir"; then
        echo "Error extracting the contents of $archive_file" >&2
        exit 1
    fi
elif [[ $archive_file == *.zip ]]; then
    if ! unzip "$script_dir/$archive_file" -d "$script_dir"; then
        echo "Error extracting the contents of $archive_file" >&2
        exit 1
    fi
else
    echo "Unknown archive format or unsupported file extension: $archive_file" >&2
    exit 1
fi

# Need holdinvoice for some tests
HOLDINVOICE_MACOS_VERSION="0.3.3"
if [[ "$OSTYPE" == "linux-gnu"* ]]; then
    case $(uname -m) in
        x86_64)
            hold_arch="amd64"
            ;;
        aarch64)
            hold_arch="arm64"
            ;;
        *)
            echo "Unsupported Linux architecture for hold: $(uname -m)" >&2
            exit 1
            ;;
    esac
    HOLDINVOICE_ARCHIVE="hold-linux-${hold_arch}.tar.gz"
    HOLDINVOICE_BINARY="hold-linux-${hold_arch}"
    HOLDINVOICE_FILE_URL="https://github.com/BoltzExchange/hold/releases/latest/download/${HOLDINVOICE_ARCHIVE}"
elif [[ "$OSTYPE" == "darwin"* ]]; then
    HOLDINVOICE_ARCHIVE="hold-darwin-v${HOLDINVOICE_MACOS_VERSION}.tar.gz"
    HOLDINVOICE_BINARY="hold-darwin"
    HOLDINVOICE_FILE_URL="https://github.com/daywalker90/hold-macos-build/releases/download/v${HOLDINVOICE_MACOS_VERSION}/${HOLDINVOICE_ARCHIVE}"
else
    echo "Unsupported operating system: $OSTYPE" >&2
    exit 1
fi

if ! curl -fL --retry 3 --retry-delay 3 "$HOLDINVOICE_FILE_URL" -o "$script_dir/$HOLDINVOICE_ARCHIVE"; then
    echo "Error downloading the file from $HOLDINVOICE_FILE_URL" >&2
    exit 1
fi

if ! tar -xzvf "$script_dir/$HOLDINVOICE_ARCHIVE" -C "$script_dir"; then
    echo "Error extracting the contents of $HOLDINVOICE_ARCHIVE" >&2
    exit 1
fi

mv "$script_dir/build/${HOLDINVOICE_BINARY}" "$script_dir/hold"
