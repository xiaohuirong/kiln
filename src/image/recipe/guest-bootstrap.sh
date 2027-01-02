#!/usr/bin/bash
set -Eeuo pipefail
export LC_ALL=C
exec >/dev/ttyS0 2>&1
control=/dev/virtio-ports/org.kiln.control
trap 'printf "{\"status\":\"backend_failed\"}\n" > "$control"' ERR
destination=/var/lib/kiln-image
snapshot=/dev/disk/by-id/virtio-kiln-snapshot
output=/dev/disk/by-id/virtio-kiln-export
test -c "$control"
test -b "$snapshot"
test -b "$output"
test "$(blockdev --getro "$snapshot")" = 1
sha="$(cat /opt/kiln-image/snapshot.sha256)"
printf '%s  %s\n' "$sha" "$snapshot" | sha256sum -c -
install -d /mnt/kiln-snapshot
mount -t iso9660 -o ro,nodev,nosuid,noexec "$snapshot" /mnt/kiln-snapshot
(cd /mnt/kiln-snapshot && sha256sum -c /opt/kiln-image/db.sha256)

systemctl stop archlinux-keyring-wkd-sync.timer
pacman-key --init
pacman-key --populate archlinux
pacman -Sy --noconfirm --needed --config /opt/kiln-image/bootstrap.conf archlinux-keyring
pacman -Su --noconfirm --needed --config /opt/kiln-image/bootstrap.conf archiso grub python
test "$(pacman -Q archiso)" = 'archiso 92-1'

useradd --uid 1200 --user-group --create-home --shell /usr/bin/nologin imagebuild
grep -q '^imagebuild:.*:65536$' /etc/subuid
grep -q '^imagebuild:.*:65536$' /etc/subgid
install -d -o 1200 -g 1200 -m 0700 "$destination" "$destination/cache" "$destination/gnupg"
ln -s /usr/share/zoneinfo/UTC /opt/kiln-image/profile/airootfs/etc/localtime
setpriv --reuid=1200 --regid=1200 --clear-groups --reset-env -- \
  unshare --map-auto --map-root-user -- pacman-key --gpgdir "$destination/gnupg" --init
setpriv --reuid=1200 --regid=1200 --clear-groups --reset-env -- \
  unshare --map-auto --map-root-user -- pacman-key --gpgdir "$destination/gnupg" --populate archlinux
setpriv --reuid=1200 --regid=1200 --clear-groups --reset-env -- \
  gpgconf --homedir "$destination/gnupg" --kill all
chown -L 1200:1200 "$control" "$output"
chmod 0600 "$control" "$output"
exec setpriv --reuid=1200 --regid=1200 --clear-groups --reset-env -- \
  /usr/bin/python /opt/kiln-image/guest-build.py
