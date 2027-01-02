#!/usr/bin/env bash
# Derived from the GPL-3.0-or-later Arch Linux archiso v92 baseline.
iso_name="arch-minimal"
iso_label="KILN_ARCH_MINIMAL"
iso_publisher="Kiln"
iso_application="Arch Linux minimal live image"
iso_version="1"
install_dir="arch"
bootmodes=('uefi.grub')
pacman_conf="pacman.conf"
airootfs_image_type="erofs"
airootfs_image_tool_options=('-zlzma,109' -E 'ztailpacking')
file_permissions=(
  ["/etc/shadow"]="0:0:400"
)
