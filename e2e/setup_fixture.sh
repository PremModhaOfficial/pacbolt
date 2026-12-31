#!/usr/bin/env bash
set -euo pipefail

# Build reproducible local Arch repo fixtures (v1 installed, v2 served by mock mirrors)
# and local bare git AUR fixtures (2-layer dependency + split package + sudo-k canary).

FIXTURE=/opt/pacbolt-e2e/fixtures
REPO_V1="$FIXTURE/repo-v1"
REPO_V2="$FIXTURE/repo-v2"
AUR_GIT="$FIXTURE/aur-git"
BUILD_TMP=/tmp/e2e-build

mkdir -p "$REPO_V1/extra/os/x86_64" "$REPO_V2/extra/os/x86_64" \
         "$REPO_V1/custom/os/x86_64" "$REPO_V2/custom/os/x86_64" \
         "$REPO_V1/e2e-nested/os/x86_64" "$REPO_V2/e2e-nested/os/x86_64" \
         "$AUR_GIT" "$BUILD_TMP"
chown -R tester:tester "$BUILD_TMP" "$FIXTURE"

# 1. Generate a local GPG signing key for our mock repo and trust it in pacman-key.
export GNUPGHOME=/root/e2e-gnupg
mkdir -p "$GNUPGHOME"
chmod 0700 "$GNUPGHOME"
cat > "$GNUPGHOME/keyspec" <<'EOF'
%echo Generating E2E repo signing key
Key-Type: RSA
Key-Length: 2048
Name-Real: Pacbolt E2E Signer
Name-Email: e2e@pacbolt.local
Expire-Date: 0
%no-protection
%commit
EOF
gpg --batch --generate-key "$GNUPGHOME/keyspec"
KEY_FPR=$(gpg --list-keys --with-colons e2e@pacbolt.local | awk -F: '/^fpr:/ {print $10; exit}')
gpg --armor --export "$KEY_FPR" > "$FIXTURE/repo-key.asc"

pacman-key --init
pacman-key --add "$FIXTURE/repo-key.asc"
pacman-key --lsign-key "$KEY_FPR"

# Fast makepkg config for fixture generation (level-1 zstd on incompressible test payloads)
cat > "$BUILD_TMP/makepkg-e2e.conf" <<'EOF'
source /etc/makepkg.conf
COMPRESSZST=(zstd -c -T0 -1 -)
EOF

# Helper to build a real Arch package as non-root `tester` and sign it.
build_official_pkg() {
    local name="$1"
    local ver="$2"
    local size_kb="$3"
    local out_dir="$4"
    local extra_fields="${5:-}"
    local pdir="$BUILD_TMP/${name}-${ver}"
    rm -rf "$pdir"
    mkdir -p "$pdir"
    cat > "$pdir/PKGBUILD" <<EOF
pkgname=${name}
pkgver=${ver}
pkgrel=1
pkgdesc="Pacbolt E2E test package ${name}"
arch=('x86_64')
license=('MIT')
${extra_fields}
package() {
    install -dm755 "\$pkgdir/usr/share/pacbolt-e2e"
    head -c $((size_kb * 1024)) /dev/urandom > "\$pkgdir/usr/share/pacbolt-e2e/${name}.bin"
    echo "${name} ${ver}-1" > "\$pkgdir/usr/share/pacbolt-e2e/${name}.ver"
}
EOF
    chown -R tester:tester "$pdir"
    su - tester -c "cd '$pdir' && PKGDEST='$out_dir' PKGEXT='.pkg.tar.zst' makepkg --config '$BUILD_TMP/makepkg-e2e.conf' -f --noconfirm" >/dev/null
    local pkgfile="$out_dir/${name}-${ver}-1-x86_64.pkg.tar.zst"
    gpg --batch --yes --detach-sign --use-agent --local-user "$KEY_FPR" "$pkgfile"
    chown tester:tester "$pkgfile" "$pkgfile.sig"
}

# Build 6 official packages at v1 (small) and v2 (1 MiB each = 6 MiB total incompressible payload)
PKGS=(e2e-alpha e2e-beta e2e-gamma e2e-delta e2e-epsilon e2e-zeta)
for p in "${PKGS[@]}"; do
    build_official_pkg "$p" "1.0" 16 "$REPO_V1/extra/os/x86_64"
    build_official_pkg "$p" "2.0" 1024 "$REPO_V2/extra/os/x86_64"
done

# Single-server custom repo fixture alongside [extra] (served only by mirror A in final config)
build_official_pkg "e2e-custom" "1.0" 16 "$REPO_V1/custom/os/x86_64"
build_official_pkg "e2e-custom" "2.0" 256 "$REPO_V2/custom/os/x86_64"

# Nested-Include custom repo fixture ([e2e-nested] opened from /etc/pacman.d/e2e-nested.conf)
build_official_pkg "e2e-nested" "1.0" 16 "$REPO_V1/e2e-nested/os/x86_64"
build_official_pkg "e2e-nested" "2.0" 256 "$REPO_V2/e2e-nested/os/x86_64"

# Replaces= fixture: e2e-legacy v1 installed, replaced by e2e-modern v2
build_official_pkg "e2e-legacy" "1.0" 16 "$REPO_V1/extra/os/x86_64"
build_official_pkg "e2e-modern" "2.0" 256 "$REPO_V2/extra/os/x86_64" "replaces=('e2e-legacy')"

# Create signed repo databases for v1 and v2 with distinct historical mtimes:
# v1 DB mtime = 2025-01-01, v2 DB mtime = 2025-06-01 (older than "now"!).
# Any updater that fails to preserve mtime when seeding isolated DB copies gets HTTP 304 and misses v2!
make_repo_db() {
    local repo_dir="$1"
    local repo_name="$2"
    local stamp="$3"
    repo-add --sign --key "$KEY_FPR" "$repo_dir/${repo_name}.db.tar.gz" "$repo_dir/"*.pkg.tar.zst >/dev/null
    # Dereference symlinks so static HTTP serving and copying are clean
    cp -L "$repo_dir/${repo_name}.db.tar.gz" "$repo_dir/${repo_name}.db.real" && mv -f "$repo_dir/${repo_name}.db.real" "$repo_dir/${repo_name}.db"
    cp -L "$repo_dir/${repo_name}.db.tar.gz.sig" "$repo_dir/${repo_name}.db.sig.real" && mv -f "$repo_dir/${repo_name}.db.sig.real" "$repo_dir/${repo_name}.db.sig"
    touch -d "$stamp" "$repo_dir/${repo_name}.db" "$repo_dir/${repo_name}.db.sig"
}
make_repo_db "$REPO_V1/extra/os/x86_64" extra "2025-01-01 00:00:00 UTC"
make_repo_db "$REPO_V2/extra/os/x86_64" extra "2025-06-01 00:00:00 UTC"
make_repo_db "$REPO_V1/custom/os/x86_64" custom "2025-01-01 00:00:00 UTC"
make_repo_db "$REPO_V2/custom/os/x86_64" custom "2025-06-01 00:00:00 UTC"
make_repo_db "$REPO_V1/e2e-nested/os/x86_64" e2e-nested "2025-01-01 00:00:00 UTC"
make_repo_db "$REPO_V2/e2e-nested/os/x86_64" e2e-nested "2025-06-01 00:00:00 UTC"

# 2. Build & pre-install v1 foreign (AUR) packages so pacman -Qm sees them!
AUR_V1_OUT="$BUILD_TMP/aur-v1-out"
mkdir -p "$AUR_V1_OUT"
chown -R tester:tester "$AUR_V1_OUT"

build_and_install_aur_v1() {
    local name="$1"
    local pdir="$BUILD_TMP/aur-v1-${name}"
    mkdir -p "$pdir"
    cat > "$pdir/PKGBUILD" <<EOF
pkgname=${name}
pkgver=1.0
pkgrel=1
pkgdesc="Mock AUR v1 ${name}"
arch=('any')
license=('MIT')
package() {
    install -dm755 "\$pkgdir/usr/share/pacbolt-aur"
    echo "${name} 1.0-1" > "\$pkgdir/usr/share/pacbolt-aur/${name}.ver"
}
EOF
    chown -R tester:tester "$pdir"
    su - tester -c "cd '$pdir' && PKGDEST='$AUR_V1_OUT' PKGEXT='.pkg.tar' makepkg -f --noconfirm" >/dev/null
    pacman -U --noconfirm "$AUR_V1_OUT/${name}-1.0-1-any.pkg.tar" >/dev/null
}

build_and_install_aur_v1 "aur-libdemo"
build_and_install_aur_v1 "aur-appdemo"
build_and_install_aur_v1 "aur-split"
build_and_install_aur_v1 "aur-srcpkg"

# 3. Create local bare git repos for AUR v2 packages:
#    - aur-libdemo (layer 1, includes sudo-k security canary in prepare()!)
#    - aur-appdemo (layer 2, build() asserts aur-libdemo 2.0-1 is ALREADY installed!)
#    - aur-split   (split package producing aur-split + aur-split-extra; only aur-split should install!)
make_bare_aur_repo() {
    local base="$1"
    local pkgbuild_content="$2"
    local bare="$AUR_GIT/${base}.git"
    local work="$BUILD_TMP/git-work-${base}"
    rm -rf "$bare" "$work"
    git init --bare "$bare" >/dev/null
    git clone "$bare" "$work" >/dev/null 2>&1
    printf '%s\n' "$pkgbuild_content" > "$work/PKGBUILD"
    (
        cd "$work"
        git -c user.name="E2E" -c user.email="e2e@pacbolt.local" add PKGBUILD
        git -c user.name="E2E" -c user.email="e2e@pacbolt.local" commit -m "v2.0" >/dev/null
        git push origin HEAD >/dev/null 2>&1
    )
}

# shellcheck disable=SC2016 # literal PKGBUILD body; shell vars expand inside makepkg, not here
make_bare_aur_repo "aur-libdemo" 'pkgname=aur-libdemo
pkgver=2.0
pkgrel=1
pkgdesc="Mock AUR layer-1 library with sudo-k canary"
arch=("any")
license=("MIT")
prepare() {
    # Security canary: sudo -n true MUST fail because pacbolt must invalidate sudo before makepkg!
    if sudo -n true 2>/dev/null; then
        echo "SECURITY_CANARY_TRIPPED: sudo ticket was still warm during makepkg!" >&2
        return 1
    fi
}
package() {
    install -dm755 "$pkgdir/usr/share/pacbolt-aur"
    echo "aur-libdemo 2.0-1" > "$pkgdir/usr/share/pacbolt-aur/aur-libdemo.ver"
}'

# shellcheck disable=SC2016 # literal PKGBUILD body; shell vars expand inside makepkg, not here
make_bare_aur_repo "aur-newdep" 'pkgname=aur-newdep
pkgver=1.0
pkgrel=1
pkgdesc="Mock uninstalled transitive AUR dependency (installed --asdeps)"
arch=("any")
license=("MIT")
package() {
    install -dm755 "$pkgdir/usr/share/pacbolt-aur"
    echo "aur-newdep 1.0-1" > "$pkgdir/usr/share/pacbolt-aur/aur-newdep.ver"
}'

# shellcheck disable=SC2016 # literal PKGBUILD body; shell vars expand inside makepkg, not here
make_bare_aur_repo "aur-appdemo" 'pkgname=aur-appdemo
pkgver=2.0
pkgrel=1
pkgdesc="Mock AUR layer-2 app depending on aur-libdemo>=2.0 and uninstalled aur-newdep"
arch=("any")
license=("MIT")
depends=("aur-libdemo>=2.0" "aur-newdep")
prepare() {
    # Layer-2 security canary: sudo -n true MUST STILL fail after Layer 1 pacman -U + pacman -D!
    if sudo -n true 2>/dev/null; then
        echo "SECURITY_CANARY_L2_TRIPPED: sudo ticket survived Layer 1 install into Layer 2 makepkg!" >&2
        return 1
    fi
}
build() {
    if ! grep -q "aur-libdemo 2.0-1" /usr/share/pacbolt-aur/aur-libdemo.ver 2>/dev/null; then
        echo "LAYER_ORDER_FAIL: aur-libdemo 2.0-1 not installed before layer 2 built!" >&2
        return 1
    fi
    if ! grep -q "aur-newdep 1.0-1" /usr/share/pacbolt-aur/aur-newdep.ver 2>/dev/null; then
        echo "TRANSITIVE_DEP_FAIL: uninstalled transitive AUR dep aur-newdep 1.0-1 not installed before layer 2 built!" >&2
        return 1
    fi
}
package() {
    install -dm755 "$pkgdir/usr/share/pacbolt-aur"
    echo "aur-appdemo 2.0-1" > "$pkgdir/usr/share/pacbolt-aur/aur-appdemo.ver"
}'

# shellcheck disable=SC2016 # literal PKGBUILD body; shell vars expand inside makepkg, not here
make_bare_aur_repo "aur-split" 'pkgbase=aur-split
pkgname=("aur-split" "aur-split-extra")
pkgver=2.0
pkgrel=1
pkgdesc="Mock AUR split package"
arch=("any")
license=("MIT")
package_aur-split() {
    install -dm755 "$pkgdir/usr/share/pacbolt-aur"
    echo "aur-split 2.0-1" > "$pkgdir/usr/share/pacbolt-aur/aur-split.ver"
}
package_aur-split-extra() {
    install -dm755 "$pkgdir/usr/share/pacbolt-aur"
    echo "aur-split-extra 2.0-1" > "$pkgdir/usr/share/pacbolt-aur/aur-split-extra.ver"
}'

# 4. Pre-install v1 packages from file:// repos, then point /etc/pacman.conf at the final
# HTTP mock mirrors with single-server [custom] + nested Include opening [e2e-nested].
cat > /etc/pacman.conf <<'EOF'
[options]
HoldPkg     = pacman glibc
Architecture = auto
Color
CheckSpace
ParallelDownloads = 2
DownloadUser = alpm
DisableSandboxFilesystem
SigLevel    = Required DatabaseRequired
LocalFileSigLevel = Optional

[extra]
Include = /etc/pacman.d/mirrorlist

[custom]
Include = /etc/pacman.d/mirrorlist

[e2e-nested]
Include = /etc/pacman.d/mirrorlist
EOF

# Clear old official sync DBs (which are unsigned) before syncing our GPG-signed local repos.
rm -rf /var/lib/pacman/sync/*
# Temporarily install v1 from file:// repos so local DB has v1 packages and v1 sync DB with 2025-01-01 mtime!
# shellcheck disable=SC2016 # pacman mirrorlist placeholder $repo/$arch must stay literal
printf 'Server = file://%s/$repo/os/$arch\n' "$REPO_V1" > /etc/pacman.d/mirrorlist
pacman -Sy --noconfirm >/dev/null
pacman -S --noconfirm "${PKGS[@]}" e2e-custom e2e-legacy e2e-nested >/dev/null
# Restore exact 2025-01-01 mtime on all v1 sync DBs and clear pacman pkg cache!
for r in extra custom e2e-nested; do
    cp -a "$REPO_V1/$r/os/x86_64/$r.db" "/var/lib/pacman/sync/$r.db"
    cp -a "$REPO_V1/$r/os/x86_64/$r.db.sig" "/var/lib/pacman/sync/$r.db.sig"
done
rm -rf /var/cache/pacman/pkg/*

# Final /etc/pacman.conf: [extra] mirrorlist + single-server [custom] with nested Include
# opening a new [e2e-nested] section (mirrors real Arch hosts like /etc/pacman.d/rex.conf).
cat > /etc/pacman.conf <<'EOF'
[options]
HoldPkg     = pacman glibc
Architecture = auto
Color
CheckSpace
ParallelDownloads = 2
DownloadUser = alpm
# Kiri's host boundary blocks Landlock rulesets; keep DownloadUser=alpm while disabling
# only the filesystem sandbox so live pacman -Syu works inside the E2E container.
DisableSandboxFilesystem
SigLevel    = Required DatabaseRequired
LocalFileSigLevel = Optional

[extra]
Include = /etc/pacman.d/mirrorlist

[custom]
Server = http://127.0.0.1:18081/custom/os/$arch
Include = /etc/pacman.d/e2e-nested.conf
EOF

cat > /etc/pacman.d/e2e-nested.conf <<'EOF'
[e2e-nested]
SigLevel = Required DatabaseRequired
Server = http://127.0.0.1:18081/e2e-nested/os/$arch
EOF

# Configure initial mirrorlist: broken 503 #1, healthy mirrors #2 & #3, captive portal #4.
# (Putting 503 before healthy lets real `fakeroot pacman -Sy` fail over cleanly without libalpm
# aborting on an HTTP 200 HTML DB, while both `mirrors` and `update`'s multi-mirror downloader
# still exercise 503 + HTML captive-portal rejection and circuit breaking!)
cat > /etc/pacman.d/mirrorlist <<'EOF'
# E2E initial mirrorlist: broken 503, healthy A & B, HTML captive portal
Server = http://127.0.0.1:18083/$repo/os/$arch
Server = http://127.0.0.1:18081/$repo/os/$arch
Server = http://127.0.0.1:18082/$repo/os/$arch
Server = http://127.0.0.1:18084/$repo/os/$arch
EOF

# Create realistic un-tuned reflector.conf for `pacbolt tune` testing.
mkdir -p /etc/xdg/reflector
cat > /etc/xdg/reflector/reflector.conf <<'EOF'
# E2E reflector config
--save /etc/pacman.d/mirrorlist
--protocol https
--sort age --ipv4 # keep-me
--latest 5
EOF

# Clean build temp and ensure permissions
rm -rf "$BUILD_TMP"
chown -R tester:tester "$FIXTURE"
echo "E2E fixture build complete."
