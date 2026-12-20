// Narrow privileged entry point for the dedicated worker service. All paths,
// profiles and makechrootpkg options here are host policy, never recipe data.
use super::*;
use std::os::unix::fs::PermissionsExt;

const CHROOTS: &str = "/var/lib/kiln-chroots";
const QEMU_TOOLS: &str = "/usr/lib/kiln/qemu-user";
const QEMU_NSPAWN: &str = "/usr/lib/kiln/qemu-user/arch-nspawn";

pub fn qemu_user_ready() -> Result<()> {
    ensure!(
        cfg!(target_arch = "x86_64"),
        "qemu-user executor requires an x86_64 host"
    );
    let rule = fs::read_to_string("/proc/sys/fs/binfmt_misc/qemu-aarch64")
        .context("register qemu-aarch64 using qemu-user-static-binfmt")?;
    ensure!(
        rule.lines().next() == Some("enabled")
            && rule
                .lines()
                .any(|line| line == "interpreter /usr/bin/qemu-aarch64-static")
            && rule.lines().any(|line| line
                .strip_prefix("flags: ")
                .is_some_and(|flags| flags.contains('F'))),
        "qemu-aarch64 requires an enabled static interpreter with the F flag"
    );
    ensure!(
        Path::new(QEMU_NSPAWN).is_file() && Path::new(QEMU_TOOLS).join("prepare-build").is_file(),
        "install the qemu-user arch-nspawn wrapper"
    );
    ensure!(
        Path::new(CHROOTS)
            .join("extra-aarch64/root/.arch-chroot")
            .is_file(),
        "initialize the aarch64 chroot first"
    );
    Ok(())
}

fn command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", "/usr/bin")
        .env("LANG", "C.UTF-8")
        .env("HOME", "/root")
        .env("USER", "root")
        .env("SUDO_USER", "kilnbuild");
    cmd
}
fn run(cmd: &mut Command) -> Result<()> {
    let s = cmd.status()?;
    ensure!(s.success(), "{}: {s}", cmd.get_program().to_string_lossy());
    Ok(())
}
fn own(work: &Path, user: &str) -> Result<()> {
    run(command("/usr/bin/chown").args(["-hR", user]).arg(work))
}
pub fn build(emulated: bool) -> Result<()> {
    ensure!(
        std::env::args().count() == 2 && std::env::var("SUDO_USER").as_deref() == Ok("kilnrunner"),
        "requires kilnrunner"
    );
    let work = std::env::current_dir()?;
    let job = work.parent().context("missing job")?;
    ensure!(
        job.parent() == Some(Path::new("/var/lib/kiln-jobs"))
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
        qemu_user_ready()?;
    }
    let root = Path::new(CHROOTS);
    let mut cmd = match if emulated {
        "aarch64"
    } else {
        std::env::consts::ARCH
    } {
        "x86_64" => {
            let profile = fs::read_to_string(job.join("profile"))?;
            let mut c = command(match profile.as_str() {
                "extra-x86_64" => "/usr/bin/extra-x86_64-build",
                "archlinuxcn-x86_64" => "/usr/bin/archlinuxcn-x86_64-build",
                "archoream-x86_64" => "/usr/bin/archoream-x86_64-build",
                "multilib" => "/usr/bin/multilib-build",
                _ => bail!("unsupported devtools profile"),
            });
            c.arg("-r").arg(root).arg("--");
            c
        }
        "aarch64" => {
            let dir = root.join("extra-aarch64");
            ensure!(
                dir.join("root/.arch-chroot").is_file(),
                "initialize ARM chroot with mkarchroot first"
            );
            let nspawn = if emulated {
                QEMU_NSPAWN
            } else {
                "/usr/bin/arch-nspawn"
            };
            run(command(nspawn)
                .args([
                    "-C",
                    "/etc/kiln/arm-pacman.conf",
                    "-M",
                    "/etc/kiln/arm-makepkg.conf",
                ])
                .arg(dir.join("root"))
                .args(["pacman", "-Syuu", "--noconfirm"]))?;
            let mut c = command("/usr/bin/makechrootpkg");
            if emulated {
                c.env("PATH", format!("{QEMU_TOOLS}:/usr/bin"));
            }
            c.arg("-r").arg(dir).arg("-c");
            c
        }
        _ => bail!("unsupported native worker architecture"),
    };
    for p in args {
        cmd.arg("-I").arg(p);
    }
    cmd.args([
        "-l",
        "kiln",
        "-U",
        "kilnbuild",
        "--",
        "--noprogressbar",
        "--holdver",
    ]);
    eprintln!(
        "devtools: {} {}",
        cmd.get_program().to_string_lossy(),
        cmd.get_args()
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    );
    fs::set_permissions(job, fs::Permissions::from_mode(0o711))?;
    own(&work, "kilnbuild:")?;
    let result = run(&mut cmd);
    own(&work, "kilnrunner:")?;
    result
}
