#!/bin/sh
set -eu
cd "$(dirname "$0")"
cargo build --release --locked
bin_dir="${HOME}/.local/bin"
data_home=${XDG_DATA_HOME:-"${HOME}/.local/share"}
case "$data_home" in /*) ;; *) echo 'XDG_DATA_HOME должен быть абсолютным путём.' >&2; exit 1;; esac
mkdir -p "$bin_dir" "$data_home/applications" "$data_home/icons/hicolor/scalable/apps"
# Avoid overwriting user-managed launchers or symbolic links.
for path in "$bin_dir/nexora-assets" "$data_home/applications/nexora-assets.desktop" "$data_home/icons/hicolor/scalable/apps/nexora-assets.svg"; do
    if [ -e "$path" ] || [ -L "$path" ]; then echo "Установка остановлена: $path уже существует. Проверьте его вручную; файл не изменён." >&2; exit 1; fi
done
install -m755 target/release/nexora-assets "$bin_dir/nexora-assets"
install -m644 assets/nexora-assets.svg "$data_home/icons/hicolor/scalable/apps/nexora-assets.svg"
# Use a quoted full path instead of relying on KDE's PATH.
python3 - "$bin_dir/nexora-assets" "$data_home/applications/nexora-assets.desktop" <<'PY'
import pathlib, sys
binary, destination = sys.argv[1:]
if any(c in binary for c in '\n\r\0'):
    raise SystemExit('Недопустимый символ в пути запуска')
quoted = binary.replace('\\', '\\\\\\\\').replace('"', '\\\\"').replace('`', '\\\\`').replace('$', '\\\\$').replace('%', '%%')
template = pathlib.Path('assets/nexora-assets.desktop').read_text(encoding='utf-8')
pathlib.Path(destination).write_text(template.replace('Exec=nexora-assets --gui', 'Exec="' + quoted + '" --gui'), encoding='utf-8')
PY
printf '%s\n' 'NexoraAssets установлен. Для интерфейса нужны kdialog и xdg-utils.'
