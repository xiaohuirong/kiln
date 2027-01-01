// Narrow privileged entry point for the dedicated worker service. All paths,
// profiles and makechrootpkg options here are host policy, never recipe data.
use crate::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

const DEFAULT_CHROOTS: &str = "/var/lib/kiln-chroots";
const DEFAULT_JOBS: &str = "/var/lib/kiln-jobs";
const DEFAULT_QEMU_TOOLS: &str = "/usr/lib/kiln/qemu-user";
const POLICY_PATH: &str = "/etc/kiln/native-policy.toml";

pub const EMBEDDED_QEMU_NSPAWN: &str = include_str!("../../deploy/native/qemu-user/arch-nspawn");
pub const EMBEDDED_QEMU_PREPARE: &str = include_str!("../../deploy/native/qemu-user/prepare-build");

struct NativePolicy {
    chroots: PathBuf,
    jobs: PathBuf,
    qemu_tools: PathBuf,
    runner_user: String,
    build_user: String,
    raw: V,
}

impl NativePolicy {
    fn load() -> Result<Self> {
        let raw = match fs::symlink_metadata(POLICY_PATH) {
            Ok(meta) => {
                ensure!(
                    meta.is_file() && meta.uid() == 0 && (meta.mode() & 0o022) == 0,
                    "{POLICY_PATH} must be a root-owned non-group/world-writable regular file"
                );
                read_config(Path::new(POLICY_PATH))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(e) => return Err(e.into()),
        };
        let path_or = |key: &str, default: &str| -> Result<PathBuf> {
            let value = raw[key].as_str().unwrap_or(default);
            let path = PathBuf::from(value);
            ensure!(
                path.is_absolute(),
                "{key} in {POLICY_PATH} must be absolute"
            );
            Ok(path)
        };
        Ok(Self {
            chroots: path_or("chroots_dir", DEFAULT_CHROOTS)?,
            jobs: path_or("jobs_dir", DEFAULT_JOBS)?,
            qemu_tools: path_or("qemu_tools_dir", DEFAULT_QEMU_TOOLS)?,
            runner_user: raw["runner_user"]
                .as_str()
                .unwrap_or("kilnrunner")
                .to_owned(),
            build_user: raw["build_user"].as_str().unwrap_or("kilnbuild").to_owned(),
            raw,
        })
    }

    fn arch_configs(&self, arch: &str) -> (String, String) {
        let entry = &self.raw["arches"][arch];
        let pacman = entry["pacman_conf"]
            .as_str()
            .unwrap_or(if arch == "aarch64" {
                "/etc/kiln/arm-pacman.conf"
            } else {
                "/etc/pacman.conf"
            })
            .to_owned();
        let makepkg = entry["makepkg_conf"]
            .as_str()
            .unwrap_or(if arch == "aarch64" {
                "/etc/kiln/arm-makepkg.conf"
            } else {
                "/etc/makepkg.conf"
            })
            .to_owned();
        (pacman, makepkg)
    }

    fn profile_command(&self, profile: &str) -> Option<String> {
        if let Some(cmd) = self.raw["profiles"][profile].as_str()
            && Path::new(cmd).is_absolute()
        {
            return Some(cmd.to_owned());
        }
        match profile {
            "extra-x86_64" => Some("/usr/bin/extra-x86_64-build".into()),
            "archlinuxcn-x86_64" => Some("/usr/bin/archlinuxcn-x86_64-build".into()),
            "archoream-x86_64" => Some("/usr/bin/archoream-x86_64-build".into()),
            "multilib" => Some("/usr/bin/multilib-build".into()),
            _ => None,
        }
    }
}

pub(crate) fn policy_chroot_paths(arch: &str) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let policy = NativePolicy::load()?;
    let (pacman_conf, makepkg_conf) = policy.arch_configs(arch);
    Ok((
        policy.chroots,
        PathBuf::from(pacman_conf),
        PathBuf::from(makepkg_conf),
    ))
}

pub fn qemu_user_ready_for(arch: &str) -> Result<()> {
    ensure!(valid(arch), "invalid architecture {arch}");
    let policy = NativePolicy::load()?;
    let binfmt = format!("/proc/sys/fs/binfmt_misc/qemu-{arch}");
    let interp = format!("interpreter /usr/bin/qemu-{arch}-static");
    let rule = fs::read_to_string(&binfmt)
        .with_context(|| format!("register qemu-{arch} using qemu-user-static-binfmt"))?;
    ensure!(
        rule.lines().next() == Some("enabled")
            && rule.lines().any(|line| line == interp)
            && rule.lines().any(|line| line
                .strip_prefix("flags: ")
                .is_some_and(|flags| flags.contains('F'))),
        "qemu-{arch} requires an enabled static interpreter with the F flag"
    );
    ensure!(
        policy.qemu_tools.join("arch-nspawn").is_file()
            && policy.qemu_tools.join("prepare-build").is_file(),
        "install the qemu-user arch-nspawn wrapper in {}",
        policy.qemu_tools.display()
    );
    ensure!(
        policy
            .chroots
            .join(format!("extra-{arch}/root/.arch-chroot"))
            .is_file(),
        "initialize the {arch} chroot first"
    );
    Ok(())
}

fn command(program: &str, build_user: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", "/usr/bin")
        .env("LANG", "C.UTF-8")
        .env("HOME", "/root")
        .env("USER", "root")
        .env("SUDO_USER", build_user);
    cmd
}

fn run(cmd: &mut Command) -> Result<()> {
    let s = cmd.status()?;
    ensure!(s.success(), "{}: {s}", cmd.get_program().to_string_lossy());
    Ok(())
}

fn own(work: &Path, user: &str, build_user: &str) -> Result<()> {
    run(command("/usr/bin/chown", build_user)
        .args(["-hR", user])
        .arg(work))
}

pub fn build(emulated: bool) -> Result<()> {
    build_for_arch(
        emulated,
        if emulated {
            "aarch64"
        } else {
            std::env::consts::ARCH
        },
    )
}

pub fn build_for_arch(emulated: bool, target_arch: &str) -> Result<()> {
    let policy = NativePolicy::load()?;
    ensure!(
        std::env::var("SUDO_USER").as_deref() == Ok(policy.runner_user.as_str()),
        "requires {}",
        policy.runner_user
    );
    ensure!(valid(target_arch), "invalid target architecture");
    let work = std::env::current_dir()?;
    let job = work.parent().context("missing job")?;
    ensure!(
        job.parent() == Some(policy.jobs.as_path())
            && filename(job)?.starts_with("kiln-worker-")
            && filename(&work)? == "work"
            && work.join("PKGBUILD").symlink_metadata()?.is_file(),
        "invalid working directory"
    );
    let deps = job.join("deps");
    ensure!(deps.symlink_metadata()?.is_dir(), "invalid deps");
    let mut args = vec![];
    for p in entries(&deps)? {
        let file = filename(&p)?;
        ensure!(
            valid(file) && build::package(file) && p.symlink_metadata()?.is_file(),
            "invalid dependency"
        );
        args.push(p);
    }
    if emulated {
        qemu_user_ready_for(target_arch)?;
    }
    let root = policy.chroots.as_path();
    let profile =
        fs::read_to_string(job.join("profile")).unwrap_or_else(|_| format!("extra-{target_arch}"));
    let profile = profile.trim();
    let mut cmd = if !emulated && let Some(program) = policy.profile_command(profile) {
        let mut c = command(&program, &policy.build_user);
        c.arg("-r").arg(root).arg("--");
        c
    } else {
        let dir = root.join(profile);
        ensure!(
            dir.join("root/.arch-chroot").is_file(),
            "initialize {target_arch} chroot ({}) with mkarchroot first",
            dir.display()
        );
        let (pacman_conf, makepkg_conf) = policy.arch_configs(target_arch);
        let nspawn = if emulated {
            policy
                .qemu_tools
                .join("arch-nspawn")
                .to_string_lossy()
                .into_owned()
        } else {
            "/usr/bin/arch-nspawn".to_owned()
        };
        eprintln!("==> [kiln:stage=deps]");
        {
            let root_lock = fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join("root.lock"))?;
            root_lock.lock().context("locking base chroot")?;
            run(command(&nspawn, &policy.build_user)
                .args(["-C", &pacman_conf, "-M", &makepkg_conf])
                .arg(dir.join("root"))
                .args(["pacman", "-Syuu", "--noconfirm"]))?;
        }
        let mut c = command("/usr/bin/makechrootpkg", &policy.build_user);
        if emulated {
            c.env("PATH", format!("{}:/usr/bin", policy.qemu_tools.display()));
        }
        c.arg("-r").arg(dir).arg("-c");
        c
    };
    for p in args {
        cmd.arg("-I").arg(p);
    }
    let copy = fs::read_to_string(job.join("copy"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 48
                && s.starts_with("kiln")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .unwrap_or_else(|| "kiln".to_owned());
    cmd.args([
        "-l",
        &copy,
        "-U",
        &policy.build_user,
        "--",
        "--noprogressbar",
        "--holdver",
    ]);
    eprintln!("==> [kiln:stage=build]");
    eprintln!(
        "devtools: {} {}",
        cmd.get_program().to_string_lossy(),
        cmd.get_args()
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    );
    fs::set_permissions(job, fs::Permissions::from_mode(0o711))?;
    own(
        &work,
        &format!("{}:", policy.build_user),
        &policy.build_user,
    )?;
    let result = run(&mut cmd);
    own(
        &work,
        &format!("{}:", policy.runner_user),
        &policy.build_user,
    )?;
    result
}
