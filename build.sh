#!/usr/bin/env bash
# Build, test or install RustClipper on Linux. Installs into your home folder without root.
set -euo pipefail
cd "$(dirname "$0")"
id=io.github.loganfarrow.RustClipper
test=0 install=0
for arg in "$@"; do
    case $arg in
        --test) test=1 ;;
        --install) install=1 ;;
        *) echo "Usage: ./build.sh [--test] [--install]" >&2; exit 2 ;;
    esac
done
die() { echo "$*" >&2; exit 1; }

PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
command -v cargo >/dev/null || die 'Install stable Rust with rustup first: https://rustup.rs'
if ((test || install)); then
    ffmpeg=$(command -v ffmpeg) || die 'Install FFmpeg first.'
    encoders=$("$ffmpeg" -hide_banner -encoders 2>/dev/null)
    filters=$("$ffmpeg" -hide_banner -filters 2>/dev/null)
    devices=$("$ffmpeg" -hide_banner -devices 2>/dev/null)
    [[ $encoders == *av1_nvenc* && $filters == *scale_cuda* && $devices == *x11grab* ]] ||
        die 'FFmpeg needs av1_nvenc, scale_cuda and x11grab support.'
    # The first CUDA scaling on a PC compiles for several seconds. Do it now, and test the GPU.
    "$ffmpeg" -nostdin -v error -init_hw_device cuda -f lavfi -i color=s=1920x1080:r=60:d=0.2 \
        -vf format=bgr0,hwupload_cuda,scale_cuda=1280:720 -c:v av1_nvenc -f null - ||
        die 'This GPU or driver cannot encode AV1 with NVENC.'
fi
if ((test)); then
    RUSTCLIPPER_FFMPEG=$ffmpeg cargo test --locked -- --include-ignored
fi
cargo build --locked --release
((install)) || exit 0

if pgrep -u "$(id -u)" -x RustClipper >/dev/null; then
    die 'Save any replay you want to keep, then quit RustClipper from its tray menu before installing an update.'
fi
if [[ ${XDG_SESSION_TYPE:-} == wayland ]]; then
    command -v gst-launch-1.0 >/dev/null && gst-inspect-1.0 --exists pipewiresrc && gst-inspect-1.0 --exists glupload ||
        die 'Wayland capture needs the GStreamer tools, OpenGL plugin and PipeWire plugin. See README.md.'
fi
target=$(cargo metadata --locked --no-deps --format-version 1 | sed -E 's/.*"target_directory":"([^"]*)".*/\1/')
data=${XDG_DATA_HOME:-$HOME/.local/share}
app=$HOME/.local/bin/RustClipper
install -Dm755 "$target/release/RustClipper" "$app"
icons=$data/icons/hicolor/256x256/apps
mkdir -p "$icons" "$data/applications"
# The Windows icon is one PNG after a 22-byte header.
tail -c +23 assets/RustClipper.ico > "$icons/$id.png"
cat > "$data/applications/$id.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=RustClipper
Comment=Desktop replay controls
Exec="$app"
Icon=$id
Categories=AudioVideo;Recorder;
StartupNotify=false
Actions=save;start;pause;quit;

[Desktop Action save]
Name=Save the replay
Exec="$app" --save

[Desktop Action start]
Name=Resume recording
Exec="$app" --start

[Desktop Action pause]
Name=Pause recording
Exec="$app" --pause

[Desktop Action quit]
Name=Quit and discard unsaved replay
Exec="$app" --quit
DESKTOP
echo 'Installed RustClipper. Open it from your app launcher and select Resume recording to begin on a new installation.'
