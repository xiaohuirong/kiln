use kiln_build_protocol::*;
use sha2::{Digest, Sha256 as Digest256};

pub(super) const SNAPSHOT_DBS: [(&str, &str); 2] = [
    (
        "core/core.db",
        "b969ff014576cc941cdd015bb6b0b53e94e8922d28cfcd6216e092cce50ec5fb",
    ),
    (
        "extra/extra.db",
        "4198eb4dee65b74aff99875ef12687f338bbecaeba875d7d7abba2d040a0b79e",
    ),
];
const APPROVED: &str = include_str!("recipe/approved-packages.txt");
const GROUPS: &str = include_str!("recipe/snapshot-groups.txt");

pub(super) const FILES: &[(&str, &str)] = &[
    ("profiledef.sh", include_str!("recipe/profiledef.sh")),
    ("packages.x86_64", include_str!("recipe/packages.x86_64")),
    ("pacman.conf", include_str!("recipe/pacman-build.conf")),
    ("grub/grub.cfg", include_str!("recipe/grub.cfg")),
    ("grub/loopback.cfg", include_str!("recipe/loopback.cfg")),
    (
        "airootfs/etc/pacman.conf",
        include_str!("recipe/pacman.conf"),
    ),
    (
        "airootfs/etc/mkinitcpio.conf.d/archiso.conf",
        "HOOKS=(base udev modconf archiso block filesystems)\n",
    ),
    ("airootfs/etc/locale.conf", "LANG=C.UTF-8\n"),
    ("airootfs/etc/vconsole.conf", "KEYMAP=us\n"),
    ("airootfs/etc/hostname", "arch-minimal\n"),
    ("airootfs/etc/shadow", "root::14871::::::\n"),
];

pub(super) fn recipe() -> RecipeRef {
    let mut hash = Digest256::new();
    hash.update(b"archiso=92-1\0baseline=8e3ead17e1e5cfde503534d23be918b8787d3dd3\0");
    hash.update(b"airootfs/etc/localtime->/usr/share/zoneinfo/UTC\0");
    for (path, content) in FILES.iter().chain(SNAPSHOT_DBS.iter()).chain(
        [
            ("approved-packages.txt", APPROVED),
            ("snapshot-groups.txt", GROUPS),
        ]
        .iter(),
    ) {
        hash.update(path.as_bytes());
        hash.update([0]);
        hash.update((content.len() as u64).to_be_bytes());
        hash.update(content.as_bytes());
    }
    RecipeRef {
        id: "arch-minimal".into(),
        revision: "1".into(),
        schema: 1.try_into().unwrap(),
        sha256: hex::encode(hash.finalize()).try_into().unwrap(),
    }
}

pub(super) fn capability() -> Capability {
    Capability::ArchImage {
        arch: Architecture::X86_64,
        target_format: ImageFormat::Iso,
        recipe_schema: 1.try_into().unwrap(),
    }
}

pub(super) fn admit(request: &BuildRequest) -> Result<&[String], BuildError> {
    request.validate()?;
    if request.capability() != capability() {
        return Err(
            BuildError::new(ErrorCode::UnsupportedTarget, "unsupported image target").at("/target"),
        );
    }
    if request.recipe != recipe() {
        return Err(BuildError::new(
            ErrorCode::UnknownRecipe,
            "unknown immutable recipe revision",
        )
        .at("/recipe"));
    }
    let BuildTarget::ArchImage { packages, .. } = &request.target else {
        unreachable!()
    };
    for (index, name) in packages.iter().enumerate() {
        let code = if GROUPS.lines().any(|group| group == name) {
            ErrorCode::PackageGroup
        } else if APPROVED.lines().any(|package| package == name) {
            continue;
        } else {
            ErrorCode::UnknownPackage
        };
        return Err(
            BuildError::new(code, "package is not an approved individual package")
                .at(format!("/target/packages/{index}")),
        );
    }
    Ok(packages)
}

pub(super) fn artifact_name(name: &str) -> bool {
    name.ends_with(".iso") && name.len() <= 255 && super::super::valid(name) && !name.contains('@')
}
