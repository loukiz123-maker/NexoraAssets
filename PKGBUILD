# Сборка из локального рабочего дерева: makepkg -si
pkgname=nexora-rec
pkgver=0.1.0
pkgrel=1
pkgdesc='Приложение для записи экрана и звука'
arch=('x86_64')
url='https://github.com/loukiz123-maker/NexoraRec'
license=('custom')
depends=('ffmpeg' 'libx11' 'libxcb' 'libxkbcommon' 'wayland' 'python' 'python-gobject' 'gstreamer' 'gst-plugins-base' 'gst-plugins-good' 'gst-plugins-bad' 'gst-plugins-ugly' 'gst-libav' 'gst-plugin-pipewire' 'xdg-desktop-portal' 'libpulse')
makedepends=('cargo')
optdepends=('xdg-desktop-portal-kde: портал KDE Plasma' 'pipewire-pulse: звук PipeWire через PulseAudio' 'wf-recorder: режим совместимости Wayland' 'slop: выбор области X11' 'xorg-xrandr: определение размера экрана X11' 'noto-fonts: шрифт с кириллицей')
build() { cd "$startdir"; cargo build --release; }
package() {
  install -Dm755 "$startdir/target/release/nexora-rec" "$pkgdir/usr/bin/nexora-rec"
  install -Dm644 "$startdir/assets/nexora-rec.desktop" "$pkgdir/usr/share/applications/nexora-rec.desktop"
  install -Dm644 "$startdir/assets/nexora-rec.svg" "$pkgdir/usr/share/icons/hicolor/scalable/apps/nexora-rec.svg"
}
