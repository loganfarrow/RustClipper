#!/usr/bin/env bash
# Build RustClipper on Linux. --test also runs every test, and --install adds it to your home folder.
set -euo pipefail
cd "$(dirname "$0")"
die() { echo "$*" >&2; exit 1; }

test='' install=''
for option; do
    case $option in
        --test) test=1 ;;
        --install) install=1 ;;
        *) die 'Usage: ./build.sh [--test] [--install]' ;;
    esac
done

PATH="$HOME/.cargo/bin:$PATH"
command -v cargo >/dev/null || die 'Install stable Rust with rustup first: https://rustup.rs'
if [[ $test || $install ]]; then
    command -v ffmpeg >/dev/null || die 'Install FFmpeg first.'
    media=$(ffmpeg -v error -encoders; ffmpeg -v error -devices)
    [[ $media == *av1_nvenc* && $media == *pulse* && $media == *x11grab* ]] ||
        die 'FFmpeg needs av1_nvenc, pulse and x11grab support.'
fi
if [[ $test ]]; then
    RUSTCLIPPER_FFMPEG=ffmpeg cargo test --locked -- --include-ignored
fi
if [[ ! $install ]]; then
    cargo build --locked --release
    exit
fi
if pgrep -u $UID -x RustClipper >/dev/null; then
    die 'Save any replay you want to keep, then quit RustClipper from its tray menu before installing an update.'
fi
cargo install --locked --path . --root ~/.local --no-track --force
id=io.github.loganfarrow.RustClipper
data=${XDG_DATA_HOME:-$HOME/.local/share}
icons=$data/icons/hicolor/256x256/apps
mkdir -p "$icons" "$data/applications"
# The Windows icon is a PNG after a 22-byte header.
tail -c +23 assets/RustClipper.ico > "$icons/$id.png"
cat > "$data/applications/$id.desktop" <<END
[Desktop Entry]
Type=Application
Name=RustClipper
Comment=Desktop replay controls
Exec="$HOME/.local/bin/RustClipper"
Icon=$id
Categories=AudioVideo;Recorder;
END
echo 'Installed RustClipper. Open it from your app launcher and choose Resume recording in the tray to begin.'
