//! FUSE-over-io_uring mount tests

use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use tempfile::NamedTempFile;
use tokio::process::Command;

use crate::ansi::green;
use crate::canonical_temp_dir::CanonicalTempDir;
use crate::cargo::cargo_build_example;
use crate::commands::simple::concurrent_creates;
use crate::features::Feature;
use crate::fusermount::Fusermount;
use crate::mount_util::wait_for_fuse_mount;
use crate::unmount::MountGuard;
use crate::unmount::Unmount;
use crate::unmount::kill_and_unmount;

pub(crate) const ENABLE_URING: &str = "/sys/module/fuse/parameters/enable_uring";
const QUEUE_DEPTH: &str = "2";

/// Logged by the session when it stays on `/dev/fuse` although `--io-uring` was set.
pub(crate) const FALLBACK: &str = "; using /dev/fuse";
/// The fallback reason when the kernel has FUSE-over-io_uring disabled or predates it.
const NOT_ADVERTISED: &str = "did not advertise FUSE_OVER_IO_URING";
/// The fallback reasons when the container runtime refuses the io_uring syscalls: Docker's
/// seccomp profile answers EPERM, others ENOSYS.
const SETUP_REFUSED: [&str; 2] = [
    "io_uring_setup failed (Operation not permitted",
    "io_uring_setup failed (Function not implemented",
];
/// Suffix of the request debug lines dispatched by a ring thread.
const RING_THREAD: &str = "thread=fuser-ring-";

/// Whether the fuse module has FUSE-over-io_uring enabled. A missing parameter means the
/// kernel predates it.
pub(crate) async fn uring_enabled() -> bool {
    tokio::fs::read_to_string(ENABLE_URING)
        .await
        .map(|value| value.trim() == "Y")
        .unwrap_or(false)
}

/// Logged by the session once a ring's queues are registered with the kernel:
/// `io_uring: ring <index> registered <count> entries`, the line the shell tests grep for too.
fn is_ring_ready(line: &str) -> bool {
    line.split_once("io_uring: ring ").is_some_and(|(_, rest)| {
        rest.split(' ').nth(1) == Some("registered") && rest.ends_with(" entries")
    })
}

/// Mounts `hello --io-uring` and checks which transport served the read: with `enable_uring=Y`
/// the rings must serve it unless `io_uring_setup` was refused (container seccomp profiles);
/// otherwise the session must have fallen back because the kernel did not advertise the flag.
/// Where the rings serve, the session must have buffer pools exactly when the kernel has them
/// (Linux 7.3), and a payload buffer per entry with `--no-io-uring-bufpool`; `simple` with a
/// single pool buffer per queue must take 8 concurrent 1 MiB writes and read them back; and
/// on a kernel with pools the resident ring memory of `hello` is reported for both modes.
/// On a kernel with pools, `hello` and the writers run again with the pools registered as
/// io_uring fixed buffers, and an unprivileged session that asks for registered pools beyond
/// its `RLIMIT_MEMLOCK` must fail to start with an error naming the limit, as must a root one
/// whose pools would pin more than half of memory.
pub(crate) async fn run_io_uring_tests() -> anyhow::Result<()> {
    let enable_uring = uring_enabled().await;
    let pools = kernel_has_bufpool()?;
    eprintln!("enable_uring={enable_uring} kernel_has_bufpool={pools}");
    let mode = if pools { BUFPOOL } else { PER_ENTRY };

    let hello_exe = cargo_build_example("hello", &[Feature::IoUring]).await?;
    if !hello_read(&hello_exe, enable_uring, &[], mode).await? {
        green!("All io_uring tests passed (served over /dev/fuse)!");
        return Ok(());
    }
    hello_read(
        &hello_exe,
        enable_uring,
        &["--no-io-uring-bufpool"],
        PER_ENTRY,
    )
    .await?;

    let simple_exe = cargo_build_example("simple", &[Feature::IoUring]).await?;
    concurrent_writers(&simple_exe, mode, &[]).await?;
    concurrent_creates(&simple_exe, &["--io-uring"]).await?;
    if pools {
        concurrent_creates(&simple_exe, &["--io-uring", "--no-io-uring-bufpool"]).await?;
        hello_read(&hello_exe, enable_uring, &[REGISTER], BUFPOOL).await?;
        concurrent_writers(&simple_exe, mode, &[REGISTER]).await?;
        // Below the first pool, and between one pool and all of them (finding 1 of verify-E3:
        // a partial table must not start a session that answers EFAULT)
        memlock_refusal(&simple_exe, MEMLOCK_KIB, &[]).await?;
        memlock_refusal(
            &simple_exe,
            PARTIAL_MEMLOCK_KIB,
            &["--io-uring-bufpool-buffers", "1"],
        )
        .await?;
        if nix::unistd::geteuid().is_root() {
            half_memory_refusal(&simple_exe).await?;
        }
    }

    if pools {
        // Buffers are touched only when used, so a pool of depth buffers ends up as resident
        // as a buffer per entry; a smaller pool bounds it
        let arms: [(&str, &[&str], &str); 4] = [
            ("PerEntry", &["--no-io-uring-bufpool"], PER_ENTRY),
            ("Bufpool", &[], BUFPOOL),
            (
                "Bufpool, 2 buffers",
                &["--io-uring-bufpool-buffers", "2"],
                BUFPOOL,
            ),
            // Registration pins every pool buffer
            ("Bufpool, registered", &[REGISTER], BUFPOOL),
        ];
        let mut rows = Vec::new();
        for (name, extra, mode) in arms {
            rows.push((name, ring_memory(&hello_exe, extra, mode).await?));
        }
        eprintln!("ring memory after the metadata workload (depth 8), resident kB:");
        eprintln!("  {:<20} {:>12}  {:>7}", "mode", "ring mapping", "process");
        for (name, rss) in rows {
            eprintln!("  {name:<20} {:>12}  {:>7}", rss.ring_kb, rss.process_kb);
        }
    }

    green!("All io_uring tests passed!");
    Ok(())
}

const BUFPOOL: &str = "Bufpool";
const PER_ENTRY: &str = "PerEntry";
/// The examples' flag for `Config::io_uring_register_bufpool`.
const REGISTER: &str = "--io-uring-register-bufpool";

/// Whether the running kernel has io_uring buffer pools: FUSE 7.46, Linux 7.3.
pub(crate) fn kernel_has_bufpool() -> anyhow::Result<bool> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .context("Failed to read the kernel release")?;
    let mut numbers = release
        .trim()
        .split(|c: char| !c.is_ascii_digit())
        .map(str::parse::<u32>);
    match (numbers.next(), numbers.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => Ok((major, minor) >= (7, 3)),
        _ => bail!("Unparsable kernel release {release:?}"),
    }
}

/// The session's `IoUringMode` from its `io_uring: mode <mode>, <payloads>` line.
pub(crate) fn logged_mode(log: &str) -> Option<&str> {
    log.lines()
        .find_map(|line| line.split_once("io_uring: mode "))
        .and_then(|(_, rest)| rest.split(',').next())
}

/// Whether the session's mode line reports registered pools.
fn logged_registered(log: &str) -> bool {
    log.lines()
        .any(|line| line.contains("io_uring: mode ") && line.contains("registered: true"))
}

/// A filesystem process with its log, killed and unmounted on drop unless `unmount` ran.
struct Mounted {
    dir: CanonicalTempDir,
    guard: MountGuard,
    pid: u32,
    log: NamedTempFile,
}

impl Mounted {
    async fn start(command: &mut Command, dir: CanonicalTempDir) -> anyhow::Result<Self> {
        let log = NamedTempFile::new().context("Failed to create log file")?;
        let child = command
            .env(Fusermount::ENV_VAR, Fusermount::False.as_path())
            .stderr(Stdio::from(log.reopen()?))
            .kill_on_drop(true)
            .spawn()
            .context("Failed to start the filesystem")?;
        let pid = child.id().context("The filesystem exited at once")?;
        let path = dir.path().to_str().context("Mount path is not UTF-8")?;
        let guard = MountGuard::new(child, path);
        let mounted = Self {
            dir,
            guard,
            pid,
            log,
        };
        wait_for_fuse_mount(mounted.dir.path())
            .await
            .with_context(|| mounted.log())?;
        Ok(mounted)
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.log.path()).unwrap_or_default()
    }

    /// Unmounts and returns the log.
    async fn unmount(self) -> anyhow::Result<String> {
        let path = self
            .dir
            .path()
            .to_str()
            .context("Mount path is not UTF-8")?;
        kill_and_unmount(self.guard.disarm(), Unmount::Manual, path).await?;
        std::fs::read_to_string(self.log.path()).context("Failed to read the log")
    }

    /// Fails unless the session logged `mode`.
    fn check_mode(&self, mode: &str) -> anyhow::Result<()> {
        let log = self.log();
        match logged_mode(&log) {
            Some(logged) if logged == mode => Ok(()),
            logged => bail!("session mode {logged:?}, expected {mode}:\n{log}"),
        }
    }
}

/// Reads `hello.txt` from `hello --io-uring <extra>`; `Ok(true)` when the rings served it in
/// `mode`, `Ok(false)` after an expected fallback to `/dev/fuse`.
async fn hello_read(
    exe: &Path,
    enable_uring: bool,
    extra: &[&str],
    mode: &str,
) -> anyhow::Result<bool> {
    let register = extra.contains(&REGISTER);
    let dir = CanonicalTempDir::new()?;
    eprintln!(
        "Starting hello --io-uring {} on {}",
        extra.join(" "),
        dir.path().display()
    );
    let mut command = Command::new(exe);
    command
        .arg(dir.path())
        .args(["--io-uring", "--io-uring-queue-depth", QUEUE_DEPTH])
        .args(extra)
        .env("RUST_LOG", "debug");
    let mounted = Mounted::start(&mut command, dir).await?;
    let read = read_hello(mounted.path()).await;
    let log = mounted.unmount().await?;
    read.with_context(|| format!("hello log:\n{log}"))?;
    let served =
        check_transport(&log, enable_uring, mode).with_context(|| format!("hello log:\n{log}"))?;
    if served && logged_registered(&log) != register {
        bail!(
            "registered pools {}, expected {register}:\n{log}",
            !register
        );
    }
    Ok(served)
}

async fn read_hello(mount: &Path) -> anyhow::Result<()> {
    // A ring that registered but never serves would block the read forever
    let content = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::fs::read_to_string(mount.join("hello.txt")),
    )
    .await
    .context("Reading hello.txt did not complete in 10s")?
    .context("Failed to read hello.txt")?;
    if content != "Hello World!\n" {
        bail!("hello.txt content mismatch: expected 'Hello World!', got '{content}'");
    }
    green!("OK read hello.txt");
    Ok(())
}

fn check_transport(log: &str, enable_uring: bool, mode: &str) -> anyhow::Result<bool> {
    let ring_ready = log.lines().any(is_ring_ready);
    let fallback = log.lines().find(|line| line.contains(FALLBACK));
    let ring_dispatch = log.lines().any(|line| line.contains(RING_THREAD));
    let ring_read = log
        .lines()
        .any(|line| line.contains(" READ ") && line.contains(RING_THREAD));
    let depth_line = format!(", depth {QUEUE_DEPTH},");
    let expected_reasons: &[&str] = if enable_uring {
        &SETUP_REFUSED
    } else {
        &[NOT_ADVERTISED]
    };
    let expected = |reason: &str| expected_reasons.iter().any(|text| reason.contains(text));
    match (ring_ready, fallback) {
        (true, None) if enable_uring && ring_read => {
            if !log.contains(&depth_line) {
                bail!("ring set up without '{depth_line}' in the log");
            }
            match logged_mode(log) {
                Some(logged) if logged == mode => {}
                logged => bail!("session mode {logged:?}, expected {mode}"),
            }
            let registered = logged_registered(log);
            green!(
                "OK read served over io_uring, queue depth {QUEUE_DEPTH}, mode {mode}, \
                 registered pools {registered}"
            );
            Ok(true)
        }
        (false, Some(reason)) if !ring_dispatch && expected(reason) => {
            green!("OK read served over /dev/fuse after: {reason}");
            Ok(false)
        }
        _ => bail!(
            "unexpected transport: enable_uring={enable_uring} ring_ready={ring_ready} \
             fallback={fallback:?} ring_dispatch={ring_dispatch} ring_read={ring_read}"
        ),
    }
}

/// Writers, and readers after a remount, running at once on `simple` with one pool buffer
/// per queue: requests that find the buffer lent wait in the kernel for it.
const WRITERS: usize = 8;
const WRITE_SIZE: usize = 1 << 20;

fn pattern(file: usize) -> Vec<u8> {
    (0..WRITE_SIZE)
        .map(|n| (n as u8).wrapping_mul(31) ^ (n >> 12) as u8 ^ file as u8)
        .collect()
}

/// Mounts `simple <extra>` over `data` with a single buffer per pool and runs `job` on every
/// file at once, within a minute.
async fn on_every_file<F>(
    exe: &Path,
    data: &Path,
    mode: &str,
    extra: &[&str],
    job: F,
) -> anyhow::Result<()>
where
    F: Fn(PathBuf, usize) -> anyhow::Result<()> + Send + Sync + Copy + 'static,
{
    let dir = CanonicalTempDir::new()?;
    let mut command = Command::new(exe);
    command
        .arg("--data-dir")
        .arg(data)
        .arg("--mount-point")
        .arg(dir.path())
        .args(["--io-uring", "--io-uring-bufpool-buffers", "1", "-vvv"])
        .args(extra);
    let mounted = Mounted::start(&mut command, dir).await?;
    let jobs: Vec<_> = (0..WRITERS)
        .map(|file| {
            let path = mounted.path().join(format!("file{file}"));
            tokio::task::spawn_blocking(move || job(path, file))
        })
        .collect();
    let all = async {
        for job in jobs {
            job.await??;
        }
        anyhow::Ok(())
    };
    let outcome = tokio::time::timeout(Duration::from_secs(60), all)
        .await
        .context("did not complete in 60 s")
        .and_then(|done| done)
        .and_then(|()| mounted.check_mode(mode));
    let log = mounted.unmount().await?;
    outcome.with_context(|| format!("simple log:\n{log}"))?;
    let registered = extra.contains(&REGISTER);
    let pools = format!("Pool {{ nr_bufs: 1, registered: {registered}, zero_copy: false }}");
    if mode == BUFPOOL && !log.contains(&pools) {
        bail!("the pools are not {pools}:\n{log}");
    }
    Ok(())
}

async fn concurrent_writers(exe: &Path, mode: &str, extra: &[&str]) -> anyhow::Result<()> {
    let data = tempfile::tempdir().context("Failed to create the data dir")?;
    let how = if extra.contains(&REGISTER) {
        "registered pool buffer"
    } else {
        "pool buffer"
    };
    on_every_file(exe, data.path(), mode, extra, |path, file| {
        std::fs::write(&path, pattern(file)).with_context(|| format!("writing {}", path.display()))
    })
    .await?;
    green!("OK {WRITERS} concurrent 1 MiB writes with one {how} per queue");
    // A new mount has nothing cached, so every read goes to the filesystem
    on_every_file(exe, data.path(), mode, extra, |path, file| {
        let read = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        if read != pattern(file) {
            bail!("{} reads back different bytes", path.display());
        }
        Ok(())
    })
    .await?;
    green!("OK {WRITERS} concurrent 1 MiB reads back with one {how} per queue");
    Ok(())
}

/// The locked-memory limit of `memlock_refusal`, in KiB as `ulimit -l` takes it: far below
/// the pools `simple` registers (16 MiB buffers).
const MEMLOCK_KIB: u32 = 64;
/// One 16 MiB pool (one buffer per pool) fits, a second does not.
const PARTIAL_MEMLOCK_KIB: u32 = 24 << 10;
const NOBODY: u32 = 65534;

/// `simple` with registered pools as an unprivileged user (nobody, when run as root) under a
/// 64 KiB `RLIMIT_MEMLOCK`: the session must not start, the error must name the limit, and
/// nothing may stay mounted.
async fn memlock_refusal(exe: &Path, limit_kib: u32, extra: &[&str]) -> anyhow::Result<()> {
    let data = tempfile::tempdir().context("Failed to create the data dir")?;
    let dir = CanonicalTempDir::new()?;
    let root = nix::unistd::geteuid().is_root();
    if root {
        let nobody = Some(nix::unistd::Uid::from_raw(NOBODY));
        let group = Some(nix::unistd::Gid::from_raw(NOBODY));
        for path in [data.path(), dir.path()] {
            nix::unistd::chown(path, nobody, group)
                .with_context(|| format!("chown nobody {}", path.display()))?;
        }
    }
    // The limit is set before dropping to nobody: as root, `ulimit -l` sets
    // the hard limit too, so a limit above the default hard limit (8 MiB on
    // most systems) still applies to the unprivileged server.
    let drop_privileges = if root {
        format!("setpriv --reuid {NOBODY} --regid {NOBODY} --clear-groups --inh-caps=-all ")
    } else {
        String::new()
    };
    let script = format!(
        "ulimit -l {limit_kib} && exec {drop_privileges}{} -v --data-dir {} --mount-point {} --io-uring {REGISTER} {}",
        exe.display(),
        data.path().display(),
        dir.path().display(),
        extra.join(" ")
    );
    let mut command = Command::new("sh");
    command.args(["-c", &script]);
    eprintln!(
        "Starting simple {REGISTER} {} with RLIMIT_MEMLOCK {limit_kib} KiB as uid {}",
        extra.join(" "),
        if root {
            NOBODY
        } else {
            nix::unistd::geteuid().as_raw()
        }
    );
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        command
            .env("RUST_LOG", "info")
            .env(Fusermount::ENV_VAR, Fusermount::Fusermount3.as_path())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("simple did not exit in 30 s")?
    .context("Failed to run simple")?;
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mounts = std::fs::read_to_string("/proc/self/mounts").context("reading mounts")?;
    let path = dir.path().to_str().context("Mount path is not UTF-8")?;
    if mounts
        .lines()
        .any(|line| line.split(' ').nth(1) == Some(path))
    {
        bail!("{path} is still mounted after the refused start:\n{log}");
    }
    if out.status.success() {
        bail!("simple started with registered pools beyond RLIMIT_MEMLOCK:\n{log}");
    }
    // The check before pinning says what the pools would pin; the kernel's refusal, which
    // comes after pinning what fits, names the limit too but not that
    let Some(refusal) = log.lines().find(|line| {
        line.contains("registered buffer pools would pin")
            && line.contains(&format!("RLIMIT_MEMLOCK is {} bytes", limit_kib * 1024))
    }) else {
        bail!(
            "the error is not the refusal before pinning that names RLIMIT_MEMLOCK ({}):\n{log}",
            out.status
        );
    };
    green!("OK registered pools beyond a {limit_kib} KiB RLIMIT_MEMLOCK refused: {refusal}");
    Ok(())
}

/// The payload buffer `simple` registers: its 16 MiB `max_write`.
const SIMPLE_BUF: u64 = 16 << 20;

/// `simple` with registered pools of enough buffers to pin more than half of memory, as root,
/// whom `RLIMIT_MEMLOCK` does not limit: the session must not start, the error must give the
/// bytes, and nothing may stay mounted.
async fn half_memory_refusal(exe: &Path) -> anyhow::Result<()> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").context("reading meminfo")?;
    let mem_kb: u64 = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.trim().strip_suffix("kB"))
        .and_then(|v| v.trim().parse().ok())
        .context("no MemTotal")?;
    let possible = std::fs::read_to_string("/sys/devices/system/cpu/possible")
        .context("reading the possible CPUs")?;
    let queues: u64 = possible
        .trim()
        .rsplit(['-', ','])
        .next()
        .and_then(|last| last.parse::<u64>().ok())
        .context("unparsable possible CPUs")?
        + 1;
    let bufs = mem_kb * 1024 / 2 / (queues * SIMPLE_BUF) + 1;
    if bufs > 255 {
        eprintln!("skipping the half-memory refusal: it needs {bufs} buffers per pool");
        return Ok(());
    }
    let data = tempfile::tempdir().context("Failed to create the data dir")?;
    let dir = CanonicalTempDir::new()?;
    let bufs = bufs.to_string();
    eprintln!("Starting simple {REGISTER} with {queues} queues x {bufs} buffers of 16 MiB");
    let out = tokio::time::timeout(
        Duration::from_secs(60),
        Command::new(exe)
            .arg("--data-dir")
            .arg(data.path())
            .arg("--mount-point")
            .arg(dir.path())
            .args(["--io-uring", REGISTER, "--io-uring-queue-depth", &bufs])
            .args(["--io-uring-bufpool-buffers", &bufs])
            .env(Fusermount::ENV_VAR, Fusermount::False.as_path())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("simple did not exit in 60 s")?
    .context("Failed to run simple")?;
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mounts = std::fs::read_to_string("/proc/self/mounts").context("reading mounts")?;
    let path = dir.path().to_str().context("Mount path is not UTF-8")?;
    if mounts
        .lines()
        .any(|line| line.split(' ').nth(1) == Some(path))
    {
        let _ = std::process::Command::new("umount").arg(path).status();
        bail!("{path} is still mounted after the refused start:\n{log}");
    }
    if out.status.success() {
        bail!("simple started with registered pools of more than half of memory:\n{log}");
    }
    let Some(refusal) = log
        .lines()
        .find(|line| line.contains("more than half of the"))
    else {
        bail!(
            "the error does not give the memory ({}):\n{log}",
            out.status
        );
    };
    green!("OK registered pools of more than half of memory refused: {refusal}");
    Ok(())
}

/// Resident memory after a metadata-only workload, in kB.
#[derive(Clone, Copy)]
struct Resident {
    /// Of the ring's buffer mapping
    ring_kb: u64,
    /// Of the whole process, `VmRSS`
    process_kb: u64,
}

/// Concurrent clients per CPU of the metadata workload, and their rounds of `stat`,
/// `readdir` and a failed lookup each.
const CLIENTS: usize = 16;
const ROUNDS: usize = 300;

/// Runs a metadata-only workload on `hello --io-uring <extra>`, which must be in `mode`, and
/// measures what of its single ring's mapping became resident.
async fn ring_memory(exe: &Path, extra: &[&str], mode: &str) -> anyhow::Result<Resident> {
    let dir = CanonicalTempDir::new()?;
    let mut command = Command::new(exe);
    command
        .arg(dir.path())
        .args(["--io-uring", "--io-uring-queue-depth", "8"])
        .args(extra)
        .env("RUST_LOG", "debug");
    let mounted = Mounted::start(&mut command, dir).await?;
    let measured = async {
        let clients: Vec<_> = (0..CLIENTS)
            .map(|client| {
                let root = mounted.path().to_owned();
                tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    for round in 0..ROUNDS {
                        std::fs::metadata(root.join("hello.txt"))?;
                        std::fs::read_dir(&root)?.try_for_each(|e| e.map(drop))?;
                        let missing = root.join(format!("missing-{client}-{round}"));
                        if std::fs::metadata(missing).is_ok() {
                            bail!("a missing file exists");
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        for client in clients {
            client.await??;
        }
        // Only now: a session pinning registered pools logs its mode after the mount shows
        mounted.check_mode(mode)?;
        let reserved = logged_reserved(&mounted.log())?;
        resident(mounted.pid, reserved)
    }
    .await;
    let log = mounted.unmount().await?;
    measured.with_context(|| format!("hello log:\n{log}"))
}

/// The ring's address space from `... <n> bytes reserved ...`.
fn logged_reserved(log: &str) -> anyhow::Result<u64> {
    log.lines()
        .find_map(|line| {
            let (before, _) = line.split_once(" bytes reserved")?;
            before.rsplit(' ').next()?.parse().ok()
        })
        .context("no 'bytes reserved' line")
}

/// The `Rss` of the mapping of `reserved` bytes in `/proc/<pid>/smaps`, and `VmRSS`.
fn resident(pid: u32, reserved: u64) -> anyhow::Result<Resident> {
    let kb = |line: &str, key: &str| -> Option<u64> {
        line.strip_prefix(key)?
            .trim()
            .strip_suffix("kB")?
            .trim()
            .parse()
            .ok()
    };
    let smaps = std::fs::read_to_string(format!("/proc/{pid}/smaps"))?;
    let mut lines = smaps.lines();
    let mut ring_kb = None;
    while let Some(line) = lines.next() {
        if kb(line, "Size:") == Some(reserved / 1024) {
            ring_kb = lines.find_map(|line| kb(line, "Rss:"));
            break;
        }
    }
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    Ok(Resident {
        ring_kb: ring_kb.context("no mapping of the reserved size in smaps")?,
        process_kb: status
            .lines()
            .find_map(|line| kb(line, "VmRSS:"))
            .context("no VmRSS")?,
    })
}
