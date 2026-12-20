# Сборка из локального рабочего дерева: makepkg -si
pkgname=nexora-rec
pkgver=0.1.0
pkgrel=1
pkgdesc='Приложение для записи экрана и звука'
arch=('x86_64')
url='https://github.com/loukiz123-maker/NexoraRec'
license=('custom')
depends=('ffmpeg' 'libx11' 'libxcb' 'libxkbcommon' 'wayland')
makedepends=('cargo')
optdepends=('wf-recorder: запись Wayland' 'slop: выбор области X11' 'pulseaudio-utils: выбор источников звука')
build() { cd "$startdir"; cargo build --release; }
package() { install -Dm755 "$startdir/target/release/nexora-rec" "$pkgdir/usr/bin/nexora-rec"; }
