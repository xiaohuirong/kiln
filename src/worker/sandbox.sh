set -euo pipefail
umask 022
cp -r /config/makepkg.conf* /config/ssl /config/ca-certificates /etc/
mkdir -p /var/lib/pacman/sync /var/cache/pacman/pkg /etc/pacman.d/gnupg /var/log
cp /keys/*.gpg /etc/pacman.d/gnupg/
cat >/etc/pacman.conf <<'CONF'
[options]
Architecture = auto
SigLevel = Required DatabaseOptional
LocalFileSigLevel = Optional
NoProgressBar
[core]
Server = file:///mirror/$repo/os/$arch
[extra]
Server = file:///mirror/$repo/os/$arch
CONF
for repo in core extra; do
 cp "/mirror/$repo/os/$(uname -m)/$repo.db" "/var/lib/pacman/sync/$repo.db"
done
printf '\nPACMAN_AUTH=(fakeroot)\n' >> /etc/makepkg.conf
shopt -s nullglob
deps=(/deps/*.pkg.tar.zst /deps/*.pkg.tar.xz)
if [[ -z ${KILN_STAGE:-} || ${KILN_STAGE:-} == build_prepared ]] && ((${#deps[@]})); then
 echo "==> [kiln:stage=deps]"
 fakeroot pacman -U --noconfirm --asdeps "${deps[@]}"
fi
if [[ -n ${KILN_HOOKS:-} ]]; then exec python -I -c "$KILN_HOOKS"; fi
if command -v pacman >/dev/null 2>&1 && command -v sha256sum >/dev/null 2>&1; then
 env_hash=$(pacman -Q 2>/dev/null | sha256sum | cut -d' ' -f1 || true)
 [[ -n $env_hash ]] && echo "==> [kiln:env-digest=$env_hash]"
fi
echo "==> [kiln:stage=build]"
exec makepkg --syncdeps --noconfirm --holdver --nosign
