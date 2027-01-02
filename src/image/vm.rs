use super::{
    admission,
    config::{self, GIB},
    storage,
    worker::Control,
};
use anyhow::{Context, Result, bail, ensure};
use kiln_build_protocol::{Artifact, Sha256};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256 as Digest256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const CLOUD_SHA256: &str = "0862202617c569ddc585f8fb3376d99ff779ba95f5237b1eda6f23d9f8e0d8a5";
// Extracted from the checked cloud image above, without mounting it on the host.
const KERNEL_SHA256: &str = "9a11541559fae300004c654b53be8e4ce95555870b36f5068267eb94cad45d19";
const INITRD_SHA256: &str = "56df8080e9b4288ba063fbc5694fff8e5e6336b6f8927a1ce0b9f8459cff15bf";
const GUEST_CMDLINE: &str = concat!(
    "root=UUID=e9251a6a-6872-4d67-b9db-eb3762e7a290 rw rootflags=compress=zstd:1 console=ttyS0,115200n8 ",
    "systemd.mask=systemd-networkd-wait-online.service ",
    "systemd.mask=systemd-time-wait-sync.service systemd.mask=systemd-timesyncd.service ",
    "systemd.mask=pacman-init.service systemd.mask=archlinux-keyring-wkd-sync.timer ",
    "systemd.mask=archlinux-keyring-wkd-sync.service systemd.mask=sshd.service ",
    "systemd.mask=serial-getty@ttyS0.service"
);
const VM_DISK: u64 = 24 * GIB;
const OVMF_CODE: &str = "/usr/share/edk2/x64/OVMF_CODE.4m.fd";
const OVMF_VARS: &str = "/usr/share/edk2/x64/OVMF_VARS.4m.fd";
const ARTIFACT: &str = "arch-minimal-x86_64.iso";

pub(super) struct Vm {
    root: PathBuf,
    inputs: PathBuf,
    snapshot: Sha256,
    reserve: u64,
    pub limit: u64,
    budget: Duration,
    verification_pause: Option<config::VerificationPhase>,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Guest {
    Succeeded {
        bytes: std::num::NonZeroU64,
        sha256: Sha256,
    },
    Cancelled {},
    BackendFailed {},
}

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn status(path: &Path, field: &str) -> Result<u64> {
    let text = fs::read_to_string(path)?;
    let value = text
        .lines()
        .find_map(|line| line.split_once(':').filter(|(key, _)| *key == field))
        .with_context(|| format!("process status has no {field}"))?
        .1
        .trim();
    Ok(if field.starts_with("Cap") {
        u64::from_str_radix(value, 16)?
    } else {
        value.parse()?
    })
}

impl Vm {
    pub fn new(config: &config::Worker, root: PathBuf) -> Result<Self> {
        ensure!(
            cfg!(target_arch = "x86_64"),
            "the image executor requires x86_64 KVM"
        );
        let verify = config.system_account == "kiln-img-verify";
        ensure!(
            verify || config.verification_pause.is_none(),
            "phase pausing is only available in the e765 verification sandbox"
        );
        let approved_test = Path::new("/mnt/Storage/kiln-img-verify");
        let inputs = config.inputs.clone().unwrap_or_else(|| root.join("inputs"));
        ensure!(
            config.system_account == "kiln-image-worker"
                || (verify
                    && root.starts_with(approved_test.join("work"))
                    && inputs.parent() == Some(approved_test.join("inputs").as_path())
                    && inputs
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|sha| sha.len() == 40
                            && sha
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')))),
            "unsupported image executor account or verification paths"
        );
        let passwd = Command::new("/usr/bin/getent")
            .args(["passwd", &config.system_account])
            .output()?;
        ensure!(
            passwd.status.success(),
            "dedicated image executor system account is unavailable"
        );
        let entry = std::str::from_utf8(&passwd.stdout)?.trim();
        let fields: Vec<_> = entry.split(':').collect();
        ensure!(
            fields.len() == 7 && fields[0] == config.system_account,
            "invalid dedicated account record"
        );
        let uid: u32 = fields[2].parse()?;
        let gid: u32 = fields[3].parse()?;
        // These calls return scalar process credentials and do not access Rust memory.
        ensure!(
            (1..1000).contains(&uid)
                && gid > 0
                && unsafe {
                    libc::getuid() == uid
                        && libc::geteuid() == uid
                        && libc::getgid() == gid
                        && libc::getegid() == gid
                },
            "run image worker as the dedicated nonprivileged system account"
        );
        ensure!(
            fields[6].ends_with("/nologin") || fields[6].ends_with("/false"),
            "the dedicated image account must have interactive login disabled"
        );
        ensure!(
            (verify && Path::new(fields[5]) == approved_test)
                || fields[5] == root.to_str().unwrap_or_default()
                || fields[5] == "/nonexistent"
                || fields[5] == "/var/empty",
            "unexpected home directory for the dedicated image account"
        );
        let groups = Command::new("/usr/bin/id").arg("-G").output()?;
        let kvm_gid = fs::metadata("/dev/kvm")?.gid();
        ensure!(
            groups.status.success()
                && std::str::from_utf8(&groups.stdout)?
                    .split_whitespace()
                    .all(|group| group
                        .parse::<u32>()
                        .is_ok_and(|group| group == gid || (group != 0 && group == kvm_gid))),
            "image worker has unrelated supplementary groups"
        );
        for cap in ["CapPrm", "CapEff", "CapAmb"] {
            ensure!(
                status(Path::new("/proc/self/status"), cap)? == 0,
                "unexpected host image worker capability"
            );
        }
        if verify {
            ensure!(
                status(Path::new("/proc/self/status"), "NoNewPrivs")? == 1
                    && status(Path::new("/proc/self/status"), "Seccomp")? == 2,
                "the e765 executor must run inside the approved systemd sandbox"
            );
        }
        let metadata = inputs.symlink_metadata()?;
        ensure!(
            inputs.canonicalize()? == inputs
                && metadata.is_dir()
                && metadata.uid() == 0
                && metadata.gid() == gid
                && metadata.mode() & 0o777 == 0o550
                && metadata.dev() == root.metadata()?.dev(),
            "VM inputs must be an administrator-owned read-only directory on the image device"
        );
        let kvm = Path::new("/dev/kvm");
        ensure!(
            kvm.symlink_metadata()?.file_type().is_char_device(),
            "KVM character device unavailable"
        );
        fs::OpenOptions::new().read(true).write(true).open(kvm)?;
        for input in [
            inputs.join("cloud.qcow2"),
            inputs.join("snapshot.iso"),
            inputs.join("vmlinuz-linux"),
            inputs.join("initramfs-linux.img"),
            OVMF_CODE.into(),
            OVMF_VARS.into(),
        ] {
            storage::regular(&input)
                .with_context(|| format!("invalid image input {}", input.display()))?;
            ensure!(
                input.parent().is_some_and(|parent| !parent.is_symlink())
                    && (input.starts_with("/usr/share/edk2")
                        || input.metadata()?.dev() == root.metadata()?.dev()),
                "unsafe image input location"
            );
            if input.starts_with(&inputs) {
                let metadata = input.metadata()?;
                ensure!(
                    metadata.uid() == 0
                        && metadata.gid() == gid
                        && metadata.mode() & 0o777 == 0o440,
                    "unexpected ownership or permissions for a VM input"
                );
            }
        }
        ensure!(
            (60..=7200).contains(&config.build_seconds)
                && (1..=64 * GIB).contains(&config.max_artifact_bytes),
            "invalid VM build limits"
        );
        let vm = Self {
            root,
            inputs,
            snapshot: config.snapshot_sha256.clone(),
            reserve: config.min_free_bytes,
            limit: config.max_artifact_bytes,
            budget: Duration::from_secs(config.build_seconds),
            verification_pause: config.verification_pause,
        };
        vm.space()?;
        Ok(vm)
    }

    pub fn space(&self) -> Result<()> {
        let reserve = self
            .reserve
            .saturating_add(VM_DISK)
            .saturating_add(self.limit.saturating_mul(2))
            .saturating_add(4 * GIB);
        ensure!(
            storage::free(&self.root)? >= reserve,
            "insufficient dedicated VM workspace capacity"
        );
        Ok(())
    }

    pub fn build(
        &self,
        dir: &Path,
        packages: &[String],
        control: &Control,
        mut log: impl FnMut(),
    ) -> Result<Artifact> {
        ensure!(
            dir.join("control.sock").as_os_str().len() < 108,
            "image attempt path exceeds the Linux UNIX socket limit"
        );
        self.space()?;
        let start = Instant::now();
        let check = || -> Result<()> {
            control.check()?;
            ensure!(
                start.elapsed() < self.budget,
                "VM preparation or export deadline elapsed"
            );
            ensure!(
                storage::free(&self.root)? >= self.reserve,
                "VM disk water mark reached"
            );
            Ok(())
        };
        for (source, name, expected) in [
            (
                self.inputs.join("cloud.qcow2"),
                "cloud.qcow2",
                Some(CLOUD_SHA256),
            ),
            (
                self.inputs.join("snapshot.iso"),
                "snapshot.iso",
                Some(self.snapshot.as_str()),
            ),
            (
                self.inputs.join("vmlinuz-linux"),
                "vmlinuz-linux",
                Some(KERNEL_SHA256),
            ),
            (
                self.inputs.join("initramfs-linux.img"),
                "initramfs-linux.img",
                Some(INITRD_SHA256),
            ),
            (PathBuf::from(OVMF_CODE), "code.fd", None),
            (PathBuf::from(OVMF_VARS), "vars.fd", None),
        ] {
            check()?;
            let input = storage::regular(&source)?;
            ensure!(input.metadata()?.len() <= 4 * GIB, "oversized VM input");
            let mut target = create(&dir.join(name))?;
            let (_, digest) = copy_checked(input, &mut target, check)?;
            ensure!(
                expected.is_none_or(|expected| expected == digest),
                "VM input digest mismatch for {name}"
            );
            target.sync_all()?;
        }
        verify_databases(dir)?;
        create(&dir.join("export.raw"))?.set_len(self.limit.next_multiple_of(512))?;
        seed(
            dir,
            packages,
            self.limit,
            self.budget.as_secs(),
            self.snapshot.as_str(),
            self.verification_pause,
        )?;
        cmd(
            dir,
            "/usr/bin/qemu-img",
            &[
                "create",
                "-f",
                "qcow2",
                "-F",
                "qcow2",
                "-b",
                "cloud.qcow2",
                "guest.qcow2",
                "24G",
            ],
        )?;
        check()?;
        let serial = dir.join("guest.log");
        // Keep the path reserved before launch, and let QEMU write the same file.
        create(&serial)?;
        let mut child = launch(dir)?;
        let mut pipe: Option<UnixStream> = None;
        let mut message = Vec::new();
        let mut cancelled_at = None::<Instant>;
        let mut cancel_sent = false;
        let mut terminating = false;
        let mut last_log = Instant::now();
        let launch_time = Instant::now();
        let mut seccomp = false;
        let result = loop {
            if last_log.elapsed() > Duration::from_millis(500) {
                log();
                last_log = Instant::now();
            }
            if check().is_err() || fs::metadata(&serial)?.len() > 32 * 1024 * 1024 {
                terminating = true;
                let since = *cancelled_at.get_or_insert_with(Instant::now);
                // Leave time for guest TERM, bounded KILL, and cleanup. Drop kills and reaps QEMU.
                if since.elapsed() >= Duration::from_secs(30) {
                    bail!("guest stop deadline elapsed");
                }
            }
            let process_status = PathBuf::from(format!("/proc/{}/status", child.0.id()));
            if !seccomp
                && status(&process_status, "Seccomp_filters").is_ok_and(|filters| {
                    filters
                        > status(Path::new("/proc/self/status"), "Seccomp_filters")
                            .unwrap_or(u64::MAX)
                })
            {
                seccomp = true;
                for cap in ["CapPrm", "CapEff", "CapAmb"] {
                    ensure!(
                        status(&process_status, cap)? == 0,
                        "unexpected QEMU capability"
                    );
                }
                audit_descriptors(child.0.id(), dir)?;
            }
            if pipe.is_none()
                && seccomp
                && let Ok(socket) = UnixStream::connect(dir.join("control.sock"))
            {
                socket.set_nonblocking(true)?;
                pipe = Some(socket);
            }
            if let Some(socket) = &mut pipe {
                if terminating && !cancel_sent {
                    match socket.write(b"CANCEL\n") {
                        Ok(count) => cancel_sent = count > 0,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                        Err(error) => return Err(error.into()),
                    }
                }
                let mut buffer = [0u8; 1024];
                match socket.read(&mut buffer) {
                    Ok(0) => bail!("QEMU guest result channel closed"),
                    Ok(count) => {
                        message.extend_from_slice(&buffer[..count]);
                        ensure!(message.len() <= 8192, "oversized VM result");
                        if let Some(end) = message.iter().position(|&byte| byte == b'\n') {
                            break serde_json::from_slice::<Guest>(&message[..end])?;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                    Err(error) => return Err(error.into()),
                }
            }
            if let Some(status) = child.0.try_wait()? {
                bail!("QEMU exited before an image result: {status}");
            }
            ensure!(
                seccomp || launch_time.elapsed() < Duration::from_secs(10),
                "QEMU seccomp was not installed"
            );
            thread::sleep(Duration::from_millis(100));
        };
        audit_descriptors(child.0.id(), dir)?;
        drop(child);
        log();
        if matches!(result, Guest::Cancelled {}) {
            eprintln!("KILN_GUEST_CLEANUP status=cancelled");
        }
        check()?;
        let Guest::Succeeded { bytes, sha256 } = result else {
            bail!("guest did not complete the image build");
        };
        ensure!(
            bytes.get() <= self.limit,
            "guest exceeded configured ISO size"
        );
        let mut image = create(&dir.join(ARTIFACT))?;
        let source = storage::regular(&dir.join("export.raw"))?.take(bytes.get());
        let (size, actual) = copy_checked(source, &mut image, check)?;
        ensure!(
            size == bytes.get() && actual == sha256.as_str(),
            "guest export failed length or digest verification"
        );
        image.sync_all()?;
        Ok(Artifact {
            name: ARTIFACT.into(),
            bytes,
            sha256,
        })
    }
}

fn audit_descriptors(pid: u32, dir: &Path) -> Result<()> {
    let device_paths = ["/dev/kvm", "/dev/null", "/dev/urandom", "/dev/random"];
    let files = [
        "cloud.qcow2",
        "guest.qcow2",
        "code.fd",
        "vars.fd",
        "seed.iso",
        "snapshot.iso",
        "export.raw",
        "guest.log",
        "qemu.log",
        "vmlinuz-linux",
        "initramfs-linux.img",
    ];
    for entry in fs::read_dir(format!("/proc/{pid}/fd"))? {
        let entry = entry?;
        let target = match fs::read_link(entry.path()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        let text = target.to_string_lossy();
        if text.starts_with("anon_inode:")
            || text.starts_with("socket:[")
            || text.starts_with("pipe:[")
        {
            continue;
        }
        ensure!(
            device_paths.contains(&text.as_ref())
                || files.iter().any(|file| target == dir.join(file)),
            "QEMU opened a descriptor outside its attempt allowlist"
        );
    }
    Ok(())
}

fn create(path: &Path) -> Result<File> {
    Ok(fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?)
}

fn copy_checked(
    mut input: impl Read,
    mut output: impl Write,
    check: impl Fn() -> Result<()>,
) -> Result<(u64, String)> {
    let mut buffer = vec![0; storage::BUFFER];
    let mut hash = Digest256::new();
    let mut bytes = 0u64;
    let mut last = Instant::now();
    loop {
        if last.elapsed() > Duration::from_millis(200) {
            check()?;
            last = Instant::now();
        }
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
        bytes += count as u64;
    }
    check()?;
    Ok((bytes, hex::encode(hash.finalize())))
}

fn command(dir: &Path, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("HOME", dir)
        .env("TMPDIR", dir)
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    command
}

fn cmd(dir: &Path, program: &str, args: &[&str]) -> Result<()> {
    ensure!(
        command(dir, program).args(args).status()?.success(),
        "VM preparation failed: {program}"
    );
    Ok(())
}

fn verify_databases(dir: &Path) -> Result<()> {
    for (path, expected) in admission::SNAPSHOT_DBS {
        let mut child = Running(
            command(dir, "/usr/bin/bsdtar")
                .args(["-xOf", "snapshot.iso", path])
                .stdout(Stdio::piped())
                .spawn()?,
        );
        let stream = child
            .0
            .stdout
            .take()
            .context("missing snapshot database stream")?;
        let (length, digest) = storage::hash(stream.take(64 * 1024 * 1024))?;
        ensure!(
            length < 64 * 1024 * 1024 && child.0.wait()?.success() && digest == expected,
            "snapshot database verification failed for {path}"
        );
    }
    Ok(())
}

fn seed(
    dir: &Path,
    packages: &[String],
    limit: u64,
    seconds: u64,
    snapshot: &str,
    pause: Option<config::VerificationPhase>,
) -> Result<()> {
    let root = dir.join("seed");
    storage::private_dir(&root)?;
    fs::write(
        root.join("meta-data"),
        "instance-id: kiln-image-build\nlocal-hostname: kiln-image-build\n",
    )?;
    let db_sums: String = admission::SNAPSHOT_DBS
        .iter()
        .map(|(path, digest)| format!("{digest}  {path}\n"))
        .collect();
    let request = json!({"packages": packages, "limit": limit, "seconds": seconds, "verification_pause":pause}).to_string();
    let bootstrap_conf = include_str!("recipe/pacman-build.conf")
        .lines()
        .filter(|line| !line.starts_with("GPGDir") && !line.starts_with("CacheDir"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut files = vec![
        (
            "/opt/kiln-image/guest-bootstrap.sh".to_owned(),
            include_str!("recipe/guest-bootstrap.sh").to_owned(),
        ),
        (
            "/opt/kiln-image/guest-build.py".to_owned(),
            include_str!("recipe/guest-build.py").to_owned(),
        ),
        (
            "/opt/kiln-image/snapshot.sha256".to_owned(),
            snapshot.to_owned(),
        ),
        ("/opt/kiln-image/db.sha256".to_owned(), db_sums),
        ("/opt/kiln-image/job.json".to_owned(), request),
        ("/opt/kiln-image/bootstrap.conf".to_owned(), bootstrap_conf),
    ];
    files.extend(admission::FILES.iter().map(|(name, content)| {
        (
            format!("/opt/kiln-image/profile/{name}"),
            (*content).to_owned(),
        )
    }));
    let file_data: Vec<_> = files
        .into_iter()
        .map(|(path, content)| {
            json!({
                "path":path, "owner":"root:root", "permissions":"0644", "content":content,
            })
        })
        .collect();
    let cloud = json!({
        "hostname":"kiln-image-build", "users":[], "disable_root":true, "ssh_pwauth":false, "ssh_deletekeys":false,
        "bootcmd":[["/usr/bin/systemctl","--no-block","mask","--now","systemd-time-wait-sync.service","systemd-timesyncd.service","systemd-networkd-wait-online.service","sshd.service","sshd.socket","serial-getty@ttyS0.service"]],
        "write_files":file_data,
        "runcmd":[["/usr/bin/bash","/opt/kiln-image/guest-bootstrap.sh"]],
    });
    fs::write(root.join("user-data"), format!("#cloud-config\n{cloud}\n"))?;
    cmd(
        dir,
        "/usr/bin/xorriso",
        &[
            "-as", "mkisofs", "-V", "cidata", "-J", "-r", "-o", "seed.iso", "seed",
        ],
    )
}

fn launch(dir: &Path) -> Result<Running> {
    let mut qemu = command(dir, "/usr/bin/qemu-system-x86_64");
    qemu.args([
        "-no-user-config",
        "-nodefaults",
        "-machine",
        "q35,accel=kvm",
        "-cpu",
        "host",
        "-smp",
        "4",
        "-m",
        "6144",
        "-display",
        "none",
        "-monitor",
        "none",
        "-no-reboot",
        "-nic",
        "none",
        "-serial",
        "file:guest.log",
        "-kernel",
        "vmlinuz-linux",
        "-initrd",
        "initramfs-linux.img",
        "-append",
        GUEST_CMDLINE,
        "-drive",
        "if=pflash,format=raw,readonly=on,file=code.fd",
        "-drive",
        "if=pflash,format=raw,file=vars.fd",
        "-drive",
        "if=none,id=os,format=qcow2,file=guest.qcow2",
        "-device",
        "virtio-blk-pci,drive=os,bootindex=1,serial=kiln-os",
        "-drive",
        "if=none,id=seed,format=raw,readonly=on,file=seed.iso",
        "-device",
        "virtio-blk-pci,drive=seed,serial=kiln-seed",
        "-drive",
        "if=none,id=snapshot,format=raw,readonly=on,file=snapshot.iso",
        "-device",
        "virtio-blk-pci,drive=snapshot,serial=kiln-snapshot",
        "-drive",
        "if=none,id=export,format=raw,file=export.raw",
        "-device",
        "virtio-blk-pci,drive=export,serial=kiln-export",
        "-chardev",
        "socket,id=control,path=control.sock,server=on,wait=off",
        "-device",
        "virtio-serial-pci",
        "-device",
        "virtserialport,chardev=control,name=org.kiln.control",
        "-sandbox",
        "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::from(create(&dir.join("qemu.log"))?));
    let parent = std::process::id();
    // In the exec child only, arrange for entry to fail or for QEMU to die if its supervisor disappears.
    unsafe {
        qemu.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    Ok(Running(qemu.spawn()?))
}
