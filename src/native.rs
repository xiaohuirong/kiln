// Narrow privileged entry point for the dedicated worker service. All paths,
// profiles and makechrootpkg options here are host policy, never recipe data.
use super::*;
use std::os::unix::fs::PermissionsExt;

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
pub fn build() -> Result<()> {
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
    let root = Path::new("/var/lib/kiln-chroots");
    let mut cmd = match std::env::consts::ARCH {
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
            run(command("/usr/bin/arch-nspawn")
                .args([
                    "-C",
                    "/etc/kiln/arm-pacman.conf",
                    "-M",
                    "/etc/kiln/arm-makepkg.conf",
                ])
                .arg(dir.join("root"))
                .args(["pacman", "-Syuu", "--noconfirm"]))?;
            let mut c = command("/usr/bin/makechrootpkg");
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
