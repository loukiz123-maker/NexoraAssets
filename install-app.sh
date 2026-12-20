#!/bin/sh
set -eu
cd "$(dirname "$0")"
cargo build --release
install -Dm755 target/release/nexora-rec "$HOME/Nexora/Bin/nexora-rec"
data_home=${XDG_DATA_HOME:-"$HOME/.local/share"}
install -Dm644 assets/nexora-rec.svg "$data_home/icons/hicolor/scalable/apps/nexora-rec.svg"
mkdir -p "$data_home/applications"
# Escape the full path for the desktop-entry Exec syntax, including literal %.
python3 - "$HOME/Nexora/Bin/nexora-rec" "$data_home/applications/nexora-rec.desktop" <<'PY'
import pathlib
import sys
binary, destination = sys.argv[1:]
if any(c in binary for c in "\n\r\0"):
    raise SystemExit('Путь приложения содержит недопустимый символ.')
# Desktop-string unescaping is followed by Exec's quoted-argument unescaping.
quoted = binary.replace("\\", "\\\\\\\\").replace('"', '\\\\"').replace('`', '\\\\`').replace('$', '\\\\$').replace('%', '%%')
template = pathlib.Path('assets/nexora-rec.desktop').read_text(encoding='utf-8')
pathlib.Path(destination).write_text(template.replace('Exec=nexora-rec\n', 'Exec="' + quoted + '"\n'), encoding='utf-8')
PY
printf '%s\n' 'NexoraRec установлен.'
