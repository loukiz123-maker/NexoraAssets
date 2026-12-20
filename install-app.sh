#!/bin/sh
set -eu
cd "$(dirname "$0")"
cargo build --release
install -Dm755 target/release/nexora-rec "$HOME/Nexora/Bin/nexora-rec"
mkdir -p "$HOME/.local/share/applications"
cat > "$HOME/.local/share/applications/nexora-rec.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=NexoraRec
Comment=Запись экрана и звука
Exec=$HOME/Nexora/Bin/nexora-rec
Icon=media-record
Categories=AudioVideo;Video;
Terminal=false
DESKTOP
printf '%s\n' 'NexoraRec установлен.'
