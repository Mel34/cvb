# Maintainer: Petar Margetić

pkgname=cvb
pkgver=0.9.1
pkgrel=1
pkgdesc='Capture, View, Bridge — terminal-to-LLM exchange utility'
arch=('x86_64')
url='https://github.com/Mel34/cvb'
license=('GPL-3.0-or-later')
# build.rs links libinput, libudev (systemd-libs) and libcanberra, so all three
# are runtime dependencies. The clipboard is CVB's own Wayland client
# (cvb-service); wl-clipboard is no longer used.
depends=('bash' 'gcc-libs' 'glibc' 'libinput' 'systemd-libs' 'libcanberra')
makedepends=('cargo' 'git')
# The cc-built C parts do not survive makepkg's -flto=auto.
options=('!lto')

# Release builds use the tag. To build a candidate from a local checkout:
#   CVB_SOURCE="git+file://$HOME/Projects/cvb-0.9-remove-wl-clipboard" \
#   CVB_REF="branch=feat/cvb-0.9-remove-wl-clipboard" makepkg -sCf
# Only committed and pushed-to-checkout changes are built; makepkg clones.
source=("$pkgname::${CVB_SOURCE:-git+https://github.com/Mel34/cvb.git}#${CVB_REF:-tag=v$pkgver}")
sha256sums=('SKIP')

prepare() {
    cd "$pkgname"
    export RUSTUP_TOOLCHAIN=stable
    cargo fetch --locked --target "$(rustc -vV | sed -n 's/host: //p')"
}

build() {
    cd "$pkgname"
    export RUSTUP_TOOLCHAIN=stable
    export CARGO_TARGET_DIR=target
    cargo build --frozen --release --bin cvb --bin cvb-service
}

check() {
    cd "$pkgname"
    export RUSTUP_TOOLCHAIN=stable
    export CARGO_TARGET_DIR=target
    cargo test --frozen
}

package() {
    cd "$pkgname"
    install -Dm755 target/release/cvb "$pkgdir/usr/bin/cvb"
    install -Dm755 target/release/cvb-service "$pkgdir/usr/bin/cvb-service"
    install -Dm644 systemd/cvb.service "$pkgdir/usr/lib/systemd/user/cvb.service"
    install -Dm644 data/cvb.bash "$pkgdir/usr/share/cvb/cvb.bash"
    install -Dm644 data/cvb-control.bash "$pkgdir/usr/share/cvb/cvb-control.bash"
    install -Dm644 manual.md "$pkgdir/usr/share/cvb/manual.md"
    install -Dm644 README.md "$pkgdir/usr/share/doc/cvb/README.md"
    install -Dm644 cvb.1 "$pkgdir/usr/share/man/man1/cvb.1"
}
