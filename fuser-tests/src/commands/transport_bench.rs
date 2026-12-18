//! Transport benchmark: filesystems serving one file `data` (the `bench_fs` example over
//! `/dev/fuse` and over io_uring, optionally libfuse's `passthrough_hp` over io_uring), all
//! mounted at once and measured in turns. Each repetition runs every workload on every
//! transport back to back, in the orders of a balanced Latin square, so a noisy stretch of the
//! host lands on all columns alike. Runs as root; the numbers depend on the machine, so
//! compare transports within one run only.

use std::fmt::Write as _;
use std::fs::File;
use std::io::Write as _;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Instant;
use std::time::SystemTime;

use anyhow::Context;
use anyhow::anyhow;
use anyhow::bail;
use clap::Args;
use clap::ValueEnum;
use tempfile::NamedTempFile;
use tokio::process::Command;

use crate::canonical_temp_dir::CanonicalTempDir;
use crate::cargo::cargo_build_example_release;
use crate::command_utils::command_output;
use crate::commands::io_uring::ENABLE_URING;
use crate::commands::io_uring::FALLBACK;
use crate::commands::io_uring::kernel_has_bufpool;
use crate::commands::io_uring::logged_mode;
use crate::commands::io_uring::uring_enabled;
use crate::features::Feature;
use crate::fusermount::Fusermount;
use crate::mount_util::wait_for_fuse_mount;
use crate::unmount::MountGuard;
use crate::unmount::Unmount;
use crate::unmount::kill_and_unmount;

/// Compare FUSE transports on one file served by each of them.
#[derive(Args)]
pub(crate) struct TransportBenchArgs {
    /// Repetitions of each workload; the table shows the median and the min-max spread
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
    reps: u32,
    /// Transports to measure; the libfuse ones need --backing-dir
    #[arg(long, value_delimiter = ',', default_value = "dev,uring")]
    transports: Vec<Transport>,
    /// Workloads to run
    #[arg(long, value_enum, default_value_t = Suite::Classic)]
    suite: Suite,
    /// Worker threads of bench_fs; more than one over /dev/fuse also sets --clone-fd
    #[arg(long, default_value_t = 1)]
    n_threads: usize,
    /// Serve reads with reply.data() from a heap buffer instead of reply.fill()
    #[arg(long)]
    reply_data: bool,
    /// Directory holding the file `data` that every filesystem serves (bench_fs --backing,
    /// the source of passthrough_hp). Without it bench_fs serves a sparse in-memory file
    #[arg(long)]
    backing_dir: Option<PathBuf>,
    /// libfuse build tree whose example/passthrough_hp the libfuse transports run
    #[arg(long, default_value = "/opt/libfuse/build")]
    libfuse_build: PathBuf,
    /// libfuse build tree of the zero-copy draft, for the libfuse-zc transport
    #[arg(long, default_value = "/opt/libfuse-zc/build")]
    libfuse_zc_build: PathBuf,
    /// What the backing file's page cache holds before each fio run: `cold` drops every clean
    /// page (the backing file is read from its device, unless a write left it dirty), `warm`
    /// drops only the mounted file's pages and keeps the backing file cached, read once at the
    /// start
    #[arg(long, value_enum, default_value_t = BackingCache::Cold)]
    backing_cache: BackingCache,
    /// Open the backing file O_DIRECT in every server (bench_fs --backing-direct; passthrough_hp
    /// then follows the client's flags). Without it every server reads and writes the backing
    /// file through its page cache, passthrough_hp included (--backing-buffered)
    #[arg(long)]
    backing_direct: bool,
    /// Run every O_DIRECT fio workload for this many seconds over its span (fio --time_based)
    /// instead of once over it, so fast rows measure more than a few hundred ms of I/O.
    /// Buffered rows still read or write their span once, since a second pass would hit the
    /// page cache the first one filled
    #[arg(long)]
    time_based: Option<u32>,
    /// Run only the workloads whose name contains one of these, comma-separated (e.g.
    /// "read 1M direct,stat")
    #[arg(long, value_delimiter = ',')]
    workloads: Vec<String>,
    /// max_write of every filesystem, in bytes; each one's default if unset
    #[arg(long)]
    max_write: Option<u32>,
    /// Write every run (one workload, one transport, one repetition) as a TSV row here
    #[arg(long)]
    raw: Option<PathBuf>,
    /// TSV of host samples written by vm/host-load.sh, joined to the runs by time
    #[arg(long)]
    host_load: Option<PathBuf>,
    /// CPUs for the client workloads, in taskset -c syntax (e.g. 8-15). The filesystems
    /// keep the CPUs this process started with unless --server-cpus is given
    #[arg(long)]
    client_cpus: Option<String>,
    /// CPUs for the filesystem processes, in taskset -c syntax
    #[arg(long)]
    server_cpus: Option<String>,
    /// Program run as `PROG start LABEL PID` before each run and `PROG stop LABEL PID` after
    /// it, PID the run's filesystem, e.g. to profile it (vm/guest/profile.sh). Its runs pay
    /// for whatever it does, so they are for profiles, not for the rate tables
    #[arg(long)]
    around: Option<PathBuf>,
    /// Another bench_fs build, e.g. of the commit before a change, for before/after runs in one
    /// guest: `--alt-transports` mounts it next to `--transports`, as columns named "... (B)"
    #[arg(long, requires = "alt_transports")]
    alt_bench_fs: Option<PathBuf>,
    /// The bench_fs transports to mount with `--alt-bench-fs` too
    #[arg(long, value_delimiter = ',', requires = "alt_bench_fs")]
    alt_transports: Vec<Transport>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Transport {
    /// bench_fs, reads and writes on /dev/fuse
    Dev,
    /// bench_fs over FUSE-over-io_uring, with buffer pools where the kernel has them
    Uring,
    /// bench_fs over FUSE-over-io_uring with a payload buffer per entry (--no-io-uring-bufpool)
    UringEntry,
    /// bench_fs over FUSE-over-io_uring with buffer pools registered as io_uring fixed buffers
    /// (--io-uring-register-bufpool; Linux 7.3+)
    UringReg,
    /// bench_fs over FUSE-over-io_uring zero-copy queues (--io-uring-zero-copy, Linux 7.3 as
    /// root): reads of the backing file go straight into the reader's pages
    UringZc,
    /// `uring-zc` with each zero-copied request's pages moved through a pipe where a fixed
    /// operation on the file would wait in an io_uring worker (--io-uring-zero-copy-adaptive)
    UringZcAdaptive,
    /// libfuse passthrough_hp on /dev/fuse with its defaults: `--num-threads` and `--clone-fd`
    /// as bench_fs, splice for request reads, read replies and writes
    LibfuseDev,
    /// libfuse passthrough_hp on /dev/fuse with `--nosplice`: read(2) and writev(2) only, as
    /// bench_fs on /dev/fuse
    LibfuseDevNosplice,
    /// libfuse passthrough_hp over io_uring, a payload buffer per ring entry
    LibfuseUring,
    /// libfuse passthrough_hp over io_uring with kernel buffer pools (Linux 7.3+)
    LibfuseBufpool,
    /// the libfuse zero-copy draft's passthrough_hp over io_uring zero-copy queues (Linux 7.3
    /// as root, --libfuse-zc-build)
    LibfuseZc,
    /// async_zc_passthrough, an AsyncFilesystem on tokio, over zero-copy queues (Linux 7.3 as
    /// root, needs --backing-dir): reads answered with ReadResponse::from_file and writes with
    /// ZeroCopyWriteData::write_to; in the plan suite O_DIRECT opens get FOPEN_DIRECT_IO with
    /// parallel direct writes (--direct-io), as bench_fs --cached gives them
    AsyncZc,
    /// async_zc_passthrough over zero-copy queues answering from memory: ReadResponse::new and
    /// the default write_zero_copy, so the pages go through the ring's bounce file
    AsyncBounce,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BackingCache {
    Cold,
    Warm,
}

/// How each fio run is set up, apart from its workload.
#[derive(Clone, Copy)]
struct FioSetup {
    cache: BackingCache,
    /// Seconds of a time-based run for O_DIRECT workloads, `--time-based`.
    time_based: Option<u32>,
}

impl Transport {
    fn name(self) -> &'static str {
        match self {
            Transport::Dev => "/dev/fuse",
            Transport::Uring => "io_uring",
            Transport::UringEntry => "io_uring entry",
            Transport::UringReg => "io_uring reg",
            Transport::UringZc => "io_uring zc",
            Transport::UringZcAdaptive => "io_uring zc adaptive",
            Transport::LibfuseDev => "libfuse /dev/fuse",
            Transport::LibfuseDevNosplice => "libfuse nosplice",
            Transport::LibfuseUring => "libfuse io_uring",
            Transport::LibfuseBufpool => "libfuse bufpool",
            Transport::LibfuseZc => "libfuse zc",
            Transport::AsyncZc => "async zc",
            Transport::AsyncBounce => "async bounce",
        }
    }

    fn is_libfuse(self) -> bool {
        matches!(
            self,
            Transport::LibfuseDev
                | Transport::LibfuseDevNosplice
                | Transport::LibfuseUring
                | Transport::LibfuseBufpool
                | Transport::LibfuseZc
        )
    }

    fn is_async(self) -> bool {
        matches!(self, Transport::AsyncZc | Transport::AsyncBounce)
    }

    fn uses_ring(self) -> bool {
        !matches!(
            self,
            Transport::Dev | Transport::LibfuseDev | Transport::LibfuseDevNosplice
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Suite {
    /// dd streams, stat and pread loops on a file opened with FOPEN_DIRECT_IO
    Classic,
    /// fio sync-engine matrix (4k/128k/1M, read/write, O_DIRECT/buffered, 1/4 jobs), 4k random
    /// read at QD1, stat and 4k pread loops, on a file served through the page cache
    Plan,
    /// stat loops only, for the servers' resident memory after a metadata-only run on fresh
    /// mounts
    Meta,
    /// fio sync-engine sequential reads and writes, O_DIRECT, one job, at every power of two
    /// from 4k to 1M: where zero-copy starts to pay off on a backing filesystem
    Crossover,
}

/// Bytes each streaming workload covers; the in-memory `bench_fs` file is larger, so no
/// request hits its end, and a backing file must be at least this long.
const SPAN: u64 = 1 << 30;
const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const GIB: f64 = (1u64 << 30) as f64;
const DATA_FILE: &str = "data";
/// Alignment of `O_DIRECT` buffers.
const PAGE: usize = 4096;
/// Upper bound of one fio run, so a slow transport cannot stall the whole matrix; fio reports
/// the rate over the bytes it moved.
const FIO_RUNTIME_SECS: u32 = 15;
/// Clock ticks per second of the utime and stime fields of `/proc/<pid>/stat` (USER_HZ, fixed
/// by the procfs ABI on x86 and arm64).
const USER_HZ: f64 = 100.0;
const NAME_WIDTH: usize = 28;
const CELL_WIDTH: usize = 26;
const GUTTER: &str = "  ";

#[derive(Clone, Copy)]
enum Workload {
    /// One `dd` stream of `SPAN` bytes in `block`-sized blocks.
    Dd { block: u64, write: bool },
    /// `stat(2)` loops on `threads` client threads, `iters` calls each; with a zero entry TTL
    /// each call is a lookup and a getattr.
    Stat { threads: usize, iters: u64 },
    /// `pread(2)` loops of `size` bytes at scattered offsets, `iters` calls per thread, on a
    /// file opened with `O_DIRECT` if `direct`. Every thread walks the same offsets, so a
    /// buffered loop on several threads measures the page cache rather than the transport.
    Pread {
        size: usize,
        threads: usize,
        iters: u64,
        direct: bool,
    },
    /// One fio run with the sync engine over `SPAN` bytes, split evenly between the jobs.
    Fio(Fio),
}

#[derive(Clone, Copy)]
struct Fio {
    pattern: Pattern,
    block: u64,
    direct: bool,
    jobs: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pattern {
    Read,
    Write,
    RandRead,
}

impl Pattern {
    fn fio_rw(self) -> &'static str {
        match self {
            Pattern::Read => "read",
            Pattern::Write => "write",
            Pattern::RandRead => "randread",
        }
    }
}

/// The workloads of the README table, in table order. The kernel splits requests above its
/// `max_pages` (1 MiB here), so larger `dd` blocks would measure 1 MiB requests again.
fn classic_workloads() -> Vec<Workload> {
    let mut list = Vec::new();
    for block in [4 * KIB, 128 * KIB, MIB] {
        for write in [false, true] {
            list.push(Workload::Dd { block, write });
        }
    }
    for threads in [1, 8] {
        list.push(Workload::Stat {
            threads,
            iters: 100_000,
        });
    }
    for (size, iters) in [(4096, 100_000), (65536, 20_000)] {
        for threads in [1, 8] {
            list.push(Workload::Pread {
                size,
                threads,
                iters,
                direct: false,
            });
        }
    }
    list
}

/// The workloads of the zero-copy plan's benchmark section, in table order.
fn plan_workloads() -> Vec<Workload> {
    let mut list = Vec::new();
    for block in [4 * KIB, 128 * KIB, MIB] {
        for pattern in [Pattern::Read, Pattern::Write] {
            for direct in [true, false] {
                for jobs in [1, 4] {
                    list.push(Workload::Fio(Fio {
                        pattern,
                        block,
                        direct,
                        jobs,
                    }));
                }
            }
        }
    }
    list.push(Workload::Fio(Fio {
        pattern: Pattern::RandRead,
        block: 4 * KIB,
        direct: true,
        jobs: 1,
    }));
    for threads in [1, 8] {
        list.push(Workload::Stat {
            threads,
            iters: 100_000,
        });
    }
    // The single-threaded loop stays buffered, comparable with E0's baseline; eight threads
    // on the same offsets need O_DIRECT to reach the server at all
    for (threads, direct) in [(1, false), (8, true)] {
        list.push(Workload::Pread {
            size: 4096,
            threads,
            iters: 100_000,
            direct,
        });
    }
    list
}

/// The crossover sizes: sequential O_DIRECT reads, then writes, 4k to 1M.
fn crossover_workloads() -> Vec<Workload> {
    let mut list = Vec::new();
    for pattern in [Pattern::Read, Pattern::Write] {
        for shift in 12..=20 {
            list.push(Workload::Fio(Fio {
                pattern,
                block: 1 << shift,
                direct: true,
                jobs: 1,
            }));
        }
    }
    list
}

/// Metadata-only: the stat loops of the plan suite.
fn meta_workloads() -> Vec<Workload> {
    [1, 8]
        .into_iter()
        .map(|threads| Workload::Stat {
            threads,
            iters: 100_000,
        })
        .collect()
}

fn size_label(bytes: u64) -> String {
    if bytes < MIB {
        format!("{}k", bytes / KIB)
    } else {
        format!("{}M", bytes / MIB)
    }
}

/// The unit of a workload's rate, which also decides how its server CPU time is normalized.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    MegabytesPerSec,
    OpsPerSec,
}

impl Unit {
    fn label(self) -> &'static str {
        match self {
            Unit::MegabytesPerSec => "MB/s",
            Unit::OpsPerSec => "ops/s",
        }
    }

    /// The unit of [`Work::cpu_cost`] for work measured in this unit.
    fn cost_label(self) -> &'static str {
        match self {
            Unit::MegabytesPerSec => "s/GiB",
            Unit::OpsPerSec => "us/op",
        }
    }

    /// Decimals that keep the CPU cost readable: a few ms per GiB, a few us per op.
    fn cost_decimals(self) -> usize {
        match self {
            Unit::MegabytesPerSec => 3,
            Unit::OpsPerSec => 1,
        }
    }
}

/// What one run moved, for the per-byte or per-operation server CPU cost.
#[derive(Clone, Copy)]
enum Work {
    Bytes(u64),
    Ops(u64),
}

impl Work {
    /// Server CPU seconds per GiB moved, or microseconds per operation.
    fn cpu_cost(self, cpu_secs: f64) -> f64 {
        match self {
            Work::Bytes(bytes) => cpu_secs / (bytes as f64 / GIB),
            Work::Ops(ops) => cpu_secs * 1e6 / ops as f64,
        }
    }
}

impl Workload {
    fn name(&self) -> String {
        match self {
            Workload::Dd { block, write } => {
                let direction = if *write { "write" } else { "read" };
                format!("{direction} {}", size_label(*block))
            }
            Workload::Stat { threads, .. } => format!("stat (lookup+getattr) x{threads}"),
            Workload::Pread {
                size,
                threads,
                direct,
                ..
            } => {
                let mode = if *direct { " direct" } else { "" };
                format!("pread {}{mode} x{threads}", size_label(*size as u64))
            }
            Workload::Fio(Fio {
                pattern: Pattern::RandRead,
                block,
                ..
            }) => format!("randread {} direct QD1", size_label(*block)),
            Workload::Fio(fio) => {
                let mode = if fio.direct { "direct" } else { "buffered" };
                let rw = fio.pattern.fio_rw();
                format!("{rw} {} {mode} x{}", size_label(fio.block), fio.jobs)
            }
        }
    }

    fn unit(&self) -> Unit {
        match self {
            Workload::Dd { .. }
            | Workload::Fio(Fio {
                pattern: Pattern::Read | Pattern::Write,
                ..
            }) => Unit::MegabytesPerSec,
            Workload::Stat { .. } | Workload::Pread { .. } | Workload::Fio(_) => Unit::OpsPerSec,
        }
    }

    /// Runs the workload once against `data` and returns its rate in `unit()` and its work.
    fn run(&self, data: &Path, setup: FioSetup) -> anyhow::Result<(f64, Work)> {
        match *self {
            Workload::Dd { block, write } => Ok((dd(data, block, write)?, Work::Bytes(SPAN))),
            Workload::Stat { threads, iters } => {
                let rate = small_ops(threads, iters, |iters| {
                    for _ in 0..iters {
                        std::fs::metadata(data).context("stat failed")?;
                    }
                    Ok(())
                })?;
                Ok((rate, Work::Ops(iters * threads as u64)))
            }
            Workload::Pread {
                size,
                threads,
                iters,
                direct,
            } => {
                let rate = small_ops(threads, iters, |iters| {
                    let flags = if direct { nix::libc::O_DIRECT } else { 0 };
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(flags)
                        .open(data)
                        .context("Failed to open data file")?;
                    // O_DIRECT wants a page-aligned buffer
                    let mut backing = vec![0u8; size + PAGE];
                    let skew = backing.as_ptr().align_offset(PAGE);
                    let buf = &mut backing[skew..skew + size];
                    let blocks = SPAN / size as u64;
                    for i in 0..iters {
                        // Odd multiplier modulo a power of two: a permutation of the blocks,
                        // so offsets are scattered and repeat only after `blocks` calls. Every
                        // thread walks the same sequence, which is harmless without caching
                        let offset = i.wrapping_mul(2_654_435_761) % blocks * size as u64;
                        let n = file.read_at(buf, offset).context("pread failed")?;
                        if n != size {
                            bail!("short pread: {n} of {size} bytes at offset {offset}");
                        }
                    }
                    Ok(())
                })?;
                Ok((rate, Work::Ops(iters * threads as u64)))
            }
            Workload::Fio(fio) => run_fio(data, fio, setup),
        }
    }
}

/// Copies `SPAN` bytes with `dd` in `block`-sized blocks, reading `data` into `/dev/null` or
/// writing zeros over it. Returns decimal MB/s over the process's wall time.
fn dd(data: &Path, block: u64, write: bool) -> anyhow::Result<f64> {
    let data = data.display();
    let mut command = std::process::Command::new("dd");
    if write {
        command
            .arg("if=/dev/zero")
            .arg(format!("of={data}"))
            .arg("conv=notrunc");
    } else {
        // Without fullblock a short read would count as a whole block
        command
            .arg(format!("if={data}"))
            .arg("of=/dev/null")
            .arg("iflag=fullblock");
    }
    command
        .arg(format!("bs={block}"))
        .arg(format!("count={}", SPAN / block));
    let start = Instant::now();
    let output = command.output().context("Failed to run dd")?;
    let secs = start.elapsed().as_secs_f64();
    if !output.status.success() {
        bail!("dd failed:\n{}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(SPAN as f64 / secs / 1e6)
}

/// Runs fio with the mounted file's page cache empty and the backing file's as `cache` says,
/// and returns decimal MB/s (ops/s for random reads) and the work.
fn run_fio(data: &Path, fio: Fio, setup: FioSetup) -> anyhow::Result<(f64, Work)> {
    // Buffered reads would otherwise be served from the page cache the previous run left
    match setup.cache {
        BackingCache::Cold => {
            std::fs::write("/proc/sys/vm/drop_caches", "3").context("Failed to drop caches")?
        }
        BackingCache::Warm => drop_file_cache(data)?,
    }
    let per_job = SPAN / fio.jobs;
    let mut command = std::process::Command::new("fio");
    match setup.time_based {
        Some(secs) if fio.direct => command.arg("--time_based").arg(format!("--runtime={secs}")),
        _ => command.arg(format!("--runtime={FIO_RUNTIME_SECS}")),
    };
    let output = command
        .arg("--name=bench")
        .arg(format!("--filename={}", data.display()))
        .args(["--ioengine=sync", "--thread", "--group_reporting"])
        .args(["--output-format=terse", "--terse-version=3"])
        .arg(format!("--rw={}", fio.pattern.fio_rw()))
        .arg(format!("--bs={}", fio.block))
        .arg(format!("--direct={}", u8::from(fio.direct)))
        .arg(format!("--numjobs={}", fio.jobs))
        .arg(format!("--size={per_job}"))
        .arg(format!("--offset_increment={per_job}"))
        .output()
        .context("Failed to run fio")?;
    if !output.status.success() {
        bail!(
            "fio failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (kib, runtime_ms) = parse_fio_terse(&stdout, fio.pattern == Pattern::Write)
        .with_context(|| format!("Unexpected fio output:\n{stdout}"))?;
    let bytes = kib * KIB;
    let secs = runtime_ms as f64 / 1e3;
    Ok(match fio.pattern {
        Pattern::RandRead => {
            let ops = bytes / fio.block;
            (ops as f64 / secs, Work::Ops(ops))
        }
        Pattern::Read | Pattern::Write => (bytes as f64 / secs / 1e6, Work::Bytes(bytes)),
    })
}

/// Drops the page cache of the mounted file `data` only, so that the next run reaches the
/// server while the backing file stays cached. The servers open it without the writeback
/// cache, so its pages are clean; an fsync would make passthrough_hp, alone, write the
/// backing file back.
fn drop_file_cache(data: &Path) -> anyhow::Result<()> {
    let file = File::open(data).with_context(|| format!("Failed to open {}", data.display()))?;
    nix::fcntl::posix_fadvise(
        &file,
        0,
        0,
        nix::fcntl::PosixFadviseAdvice::POSIX_FADV_DONTNEED,
    )
    .context("posix_fadvise(DONTNEED) failed")?;
    Ok(())
}

/// Reads `path` once, so its pages are in the page cache.
fn warm(path: &Path) -> anyhow::Result<()> {
    let mut file =
        File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    std::io::copy(&mut file, &mut std::io::sink())
        .with_context(|| format!("Failed to read {}", path.display()))?;
    Ok(())
}

/// KiB moved and runtime in ms of the read or write side of a terse v3 group line.
fn parse_fio_terse(output: &str, write: bool) -> anyhow::Result<(u64, u64)> {
    // Fields are 1-based in fio's documentation: 6 and 9 are read KiB and runtime, 47 and 50
    // the write ones
    let (kib_field, runtime_field) = if write { (46, 49) } else { (5, 8) };
    let line = output
        .lines()
        .find(|line| line.starts_with("3;"))
        .context("no terse v3 line")?;
    let fields: Vec<&str> = line.split(';').collect();
    let field = |i: usize| -> anyhow::Result<u64> {
        fields
            .get(i)
            .with_context(|| format!("no field {}", i + 1))?
            .parse()
            .with_context(|| format!("field {} is not an integer", i + 1))
    };
    let (kib, runtime_ms) = (field(kib_field)?, field(runtime_field)?);
    if kib == 0 || runtime_ms == 0 {
        bail!("fio moved {kib} KiB in {runtime_ms} ms");
    }
    Ok((kib, runtime_ms))
}

/// Runs `worker(iters)`, a loop of that many operations, on each of `threads` threads and
/// returns the aggregate ops/s over the wall time of all of them.
fn small_ops<F>(threads: usize, iters: u64, worker: F) -> anyhow::Result<f64>
where
    F: Fn(u64) -> anyhow::Result<()> + Sync,
{
    let start = Instant::now();
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| scope.spawn(|| worker(iters)))
            .collect();
        for worker in workers {
            worker
                .join()
                .map_err(|_| anyhow!("small-op thread panicked"))??;
        }
        anyhow::Ok(())
    })?;
    Ok((iters * threads as u64) as f64 / start.elapsed().as_secs_f64())
}

/// Median and spread of one workload's repetitions.
struct Stats {
    median: f64,
    min: f64,
    max: f64,
}

impl Stats {
    fn of(mut values: Vec<f64>) -> Self {
        assert!(!values.is_empty(), "stats of no values");
        values.sort_by(f64::total_cmp);
        let mid = values.len() / 2;
        let median = if values.len() % 2 == 1 {
            values[mid]
        } else {
            (values[mid - 1] + values[mid]) / 2.0
        };
        Self {
            median,
            min: values[0],
            max: values[values.len() - 1],
        }
    }

    /// `median (min-max) unit`, with `decimals` digits after the point.
    fn cell(&self, decimals: usize, unit: &str) -> String {
        let Stats { median, min, max } = self;
        format!("{median:.decimals$} ({min:.decimals$}-{max:.decimals$}) {unit}")
    }
}

/// Aggregate CPU time of the machine, from the first line of /proc/stat.
#[derive(Clone, Copy)]
struct CpuTimes {
    busy: u64,
    steal: u64,
    total: u64,
}

impl CpuTimes {
    fn now() -> anyhow::Result<Self> {
        let stat = std::fs::read_to_string("/proc/stat").context("Failed to read /proc/stat")?;
        let line = stat.lines().next().context("empty /proc/stat")?;
        // cpu user nice system idle iowait irq softirq steal guest guest_nice; guest time is
        // already in user
        let ticks: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .take(8)
            .map(str::parse)
            .collect::<Result<_, _>>()
            .with_context(|| format!("Unexpected /proc/stat line: {line}"))?;
        let [user, nice, system, idle, iowait, irq, softirq, steal] = ticks[..] else {
            bail!("Unexpected /proc/stat line: {line}");
        };
        Ok(Self {
            busy: user + nice + system + irq + softirq,
            steal,
            total: user + nice + system + idle + iowait + irq + softirq + steal,
        })
    }

    /// Busy and steal percentages of all CPUs between `self` and `later`.
    fn percent_until(self, later: Self) -> (f64, f64) {
        let total = later.total.saturating_sub(self.total).max(1) as f64;
        let busy = later.busy.saturating_sub(self.busy) as f64;
        let steal = later.steal.saturating_sub(self.steal) as f64;
        (100.0 * busy / total, 100.0 * steal / total)
    }
}

/// CPU seconds process `pid` has run so far: utime plus stime from `/proc/<pid>/stat`, in 10 ms
/// ticks. Unlike the live threads' schedstat, it keeps the time of threads that exited, such as
/// the io-wq workers io_uring starts for operations it cannot complete inline and lets go
/// after a few idle seconds.
fn process_cpu_secs(pid: u32) -> anyhow::Result<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .with_context(|| format!("Failed to read /proc/{pid}/stat"))?;
    // The command name may contain spaces; fields 14 and 15 (utime, stime) count from after it
    let (_, rest) = stat
        .rsplit_once(") ")
        .context("Unexpected /proc/<pid>/stat")?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let ticks = |i: usize| -> anyhow::Result<u64> {
        Ok(fields
            .get(i)
            .context("short /proc/<pid>/stat")?
            .parse::<u64>()?)
    };
    Ok((ticks(11)? + ticks(12)?) as f64 / USER_HZ)
}

/// CPU seconds the live threads of process `pid` have run, from `/proc/<pid>/task/*/schedstat`
/// (nanoseconds): finer than `process_cpu_secs` but blind to threads that exited, so a
/// difference of two readings undercounts, and can even be negative, when a thread exits
/// between them. A cross-check column only.
fn live_threads_cpu_secs(pid: u32) -> anyhow::Result<f64> {
    let mut nanos = 0u64;
    for task in std::fs::read_dir(format!("/proc/{pid}/task"))? {
        // A thread can exit between the listing and the read
        let Ok(schedstat) = std::fs::read_to_string(task?.path().join("schedstat")) else {
            continue;
        };
        nanos += schedstat
            .split_whitespace()
            .next()
            .and_then(|ns| ns.parse::<u64>().ok())
            .context("Unexpected schedstat")?;
    }
    Ok(nanos as f64 / 1e9)
}

/// Resident memory of a server process, in kB.
#[derive(Clone, Copy)]
struct Rss {
    /// `VmRSS`: everything resident, including the binary's and libraries' file pages, which
    /// depend on the code paths a server happened to run
    total_kb: u64,
    /// `RssAnon`: the server's private memory, buffers and heap
    anon_kb: u64,
}

/// `VmRSS` and `RssAnon` of `/proc/<pid>/status`.
fn process_rss(pid: u32) -> anyhow::Result<Rss> {
    let path = format!("/proc/{pid}/status");
    let status = std::fs::read_to_string(&path).with_context(|| format!("reading {path}"))?;
    let kb = |key: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|rest| rest.trim().strip_suffix("kB"))
            .and_then(|kb| kb.trim().parse().ok())
            .with_context(|| format!("no {key} in {path}"))
    };
    Ok(Rss {
        total_kb: kb("VmRSS:")?,
        anon_kb: kb("RssAnon:")?,
    })
}

fn load1() -> anyhow::Result<f64> {
    let loadavg =
        std::fs::read_to_string("/proc/loadavg").context("Failed to read /proc/loadavg")?;
    Ok(loadavg
        .split_whitespace()
        .next()
        .context("empty /proc/loadavg")?
        .parse()?)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// One workload on one transport in one repetition.
struct Run {
    rep: u32,
    workload: usize,
    transport: usize,
    rate: f64,
    /// Server CPU per unit of work, see [`Work::cpu_cost`].
    cpu_cost: f64,
    /// The same from the live threads' schedstat, a cross-check at nanosecond resolution.
    cpu_cost_live: f64,
    /// The server's resident memory right after the run; pages a server touched stay
    /// resident, so it grows with every earlier workload on the same mount.
    server_rss: Rss,
    start_ms: u64,
    end_ms: u64,
    guest_load1: f64,
    guest_busy: f64,
    guest_steal: f64,
    host: Option<HostLoad>,
}

/// What a filesystem under test looks like to the workload thread.
struct Target {
    data: PathBuf,
    pid: u32,
}

/// The orders of a balanced Latin square (Williams design) on `n` targets: each target takes
/// every position once over `n` rows, and follows every other target exactly once, so neither
/// the first slot after a different workload nor the target just before is always the same
/// one. Odd `n` needs the `n` mirrored rows as well for the second property.
fn williams_orders(n: usize) -> Vec<Vec<usize>> {
    // 0, 1, n-1, 2, n-2, ...
    let first: Vec<usize> = (0..n)
        .map(|j| match j {
            0 => 0,
            j if j % 2 == 1 => j.div_ceil(2),
            j => n - j / 2,
        })
        .collect();
    let mut rows: Vec<Vec<usize>> = (0..n)
        .map(|r| first.iter().map(|&t| (t + r) % n).collect())
        .collect();
    if n % 2 == 1 {
        let mirrored: Vec<Vec<usize>> = rows
            .iter()
            .map(|row| row.iter().rev().copied().collect())
            .collect();
        rows.extend(mirrored);
    }
    rows
}

/// The order of the targets for workload `w` in repetition `rep`: each workload walks the rows
/// of the square over its repetitions, starting at a different row than its neighbour, so over
/// `orders.len()` repetitions every workload has every target in every position equally often,
/// whatever the number of workloads. With fewer repetitions than rows (an odd target count
/// doubles the rows: 7 targets take 14) the balance is only partial.
fn run_order(orders: &[Vec<usize>], rep: u32, w: usize) -> &[usize] {
    &orders[(rep as usize + w) % orders.len()]
}

/// Runs every workload on every target `reps` times. Within a repetition each workload runs on
/// all targets back to back, in the orders of a balanced Latin square (`williams_orders`,
/// `run_order`).
fn run_interleaved(
    targets: &[Target],
    workloads: &[Workload],
    names: &[&str],
    reps: u32,
    setup: FioSetup,
    around: Option<&Path>,
) -> anyhow::Result<Vec<Run>> {
    let orders = williams_orders(targets.len());
    let mut runs = Vec::new();
    for rep in 0..reps {
        for (w, workload) in workloads.iter().enumerate() {
            for &t in run_order(&orders, rep, w) {
                let target = &targets[t];
                let guest_load1 = load1()?;
                let cpu_before = CpuTimes::now()?;
                let server_before = process_cpu_secs(target.pid)?;
                let live_before = live_threads_cpu_secs(target.pid)?;
                let label = run_label(&workload.name(), names[t], rep);
                if let Some(around) = around {
                    run_around(around, "start", &label, target.pid)?;
                }
                let start_ms = unix_ms();
                let (rate, work) = workload.run(&target.data, setup).with_context(|| {
                    format!("workload '{}' failed on {}", workload.name(), names[t])
                })?;
                let end_ms = unix_ms();
                if let Some(around) = around {
                    run_around(around, "stop", &label, target.pid)?;
                }
                let server_secs = process_cpu_secs(target.pid)? - server_before;
                let live_secs = live_threads_cpu_secs(target.pid)? - live_before;
                let server_rss = process_rss(target.pid)?;
                let (guest_busy, guest_steal) = cpu_before.percent_until(CpuTimes::now()?);
                eprintln!(
                    "rep {}/{reps} {:<NAME_WIDTH$} {:<17} {rate:>10.0} {}",
                    rep + 1,
                    workload.name(),
                    names[t],
                    workload.unit().label()
                );
                runs.push(Run {
                    rep,
                    workload: w,
                    transport: t,
                    rate,
                    cpu_cost: work.cpu_cost(server_secs),
                    cpu_cost_live: work.cpu_cost(live_secs),
                    server_rss,
                    start_ms,
                    end_ms,
                    guest_load1,
                    guest_busy,
                    guest_steal,
                    host: None,
                });
            }
        }
    }
    Ok(runs)
}

/// A file-name-safe name of one run, e.g. `read_1M_direct_x1.libfuse_bufpool.0`.
fn run_label(workload: &str, transport: &str, rep: u32) -> String {
    let safe = |s: &str| -> String {
        s.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect()
    };
    format!("{}.{}.{rep}", safe(workload), safe(transport))
}

/// Runs `--around`'s program, which must succeed.
fn run_around(program: &Path, phase: &str, label: &str, pid: u32) -> anyhow::Result<()> {
    let status = std::process::Command::new(program)
        .args([phase, label, &pid.to_string()])
        .status()
        .with_context(|| format!("Failed to run {}", program.display()))?;
    if !status.success() {
        bail!("{} {phase} {label} {pid}: {status}", program.display());
    }
    Ok(())
}

/// Host load over one run: the mean of the host samples inside it.
#[derive(Clone, Copy)]
struct HostLoad {
    load1: f64,
    /// Busy percentage of all host CPUs.
    busy: f64,
    /// `busy` minus the VM's own container, i.e. everything else on the host.
    other: f64,
}

/// Reads `unix_ms load1 busy other` rows written by vm/host-load.sh.
fn read_host_samples(path: &Path) -> anyhow::Result<Vec<(u64, HostLoad)>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    text.lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| {
            let parse = || -> Option<(u64, HostLoad)> {
                let mut fields = line.split('\t');
                let ms = fields.next()?.parse().ok()?;
                let mut next = || fields.next()?.parse().ok();
                let load = HostLoad {
                    load1: next()?,
                    busy: next()?,
                    other: next()?,
                };
                Some((ms, load))
            };
            parse().with_context(|| format!("Unexpected host sample: {line}"))
        })
        .collect()
}

/// The mean host load over `[start_ms, end_ms]`, or the nearest sample for runs shorter than
/// the sampling interval.
fn host_load_during(samples: &[(u64, HostLoad)], start_ms: u64, end_ms: u64) -> Option<HostLoad> {
    let inside: Vec<HostLoad> = samples
        .iter()
        .filter(|(ms, _)| (start_ms..=end_ms).contains(ms))
        .map(|(_, load)| *load)
        .collect();
    if inside.is_empty() {
        let mid = (start_ms + end_ms) / 2;
        let (ms, load) = samples.iter().min_by_key(|(ms, _)| ms.abs_diff(mid))?;
        // A sample further away than a few intervals describes some other time
        return (ms.abs_diff(mid) <= 5_000).then_some(*load);
    }
    let n = inside.len() as f64;
    Some(HostLoad {
        load1: inside.iter().map(|load| load.load1).sum::<f64>() / n,
        busy: inside.iter().map(|load| load.busy).sum::<f64>() / n,
        other: inside.iter().map(|load| load.other).sum::<f64>() / n,
    })
}

/// How to start the filesystems, apart from the transport.
struct Servers<'a> {
    bench_fs: &'a Path,
    alt_bench_fs: Option<&'a Path>,
    /// Built only when an async transport is measured
    async_zc_passthrough: Option<PathBuf>,
    passthrough_hp: PathBuf,
    passthrough_hp_zc: PathBuf,
    backing_direct: bool,
    cpus: Option<&'a str>,
    n_threads: usize,
    reply_data: bool,
    suite: Suite,
    backing_dir: Option<&'a Path>,
    max_write: Option<u32>,
}

impl Servers<'_> {
    fn command(&self, arm: Arm, mount_path: &str) -> anyhow::Result<Command> {
        let Arm { transport, alt } = arm;
        let exe = match transport {
            Transport::LibfuseZc => self.passthrough_hp_zc.as_path(),
            _ if transport.is_libfuse() => self.passthrough_hp.as_path(),
            _ if transport.is_async() => self
                .async_zc_passthrough
                .as_deref()
                .context("async_zc_passthrough was not built")?,
            _ if alt => self.alt_bench_fs.context("no --alt-bench-fs")?,
            _ => self.bench_fs,
        };
        let mut command = match self.cpus {
            Some(cpus) => {
                let mut command = Command::new("taskset");
                command.args(["-c", cpus]).arg(exe);
                command
            }
            None => Command::new(exe),
        };
        if transport.is_libfuse() {
            let backing_dir = self
                .backing_dir
                .context("the libfuse transports need --backing-dir")?;
            // --nocache: zero attribute and entry TTLs and no FOPEN_KEEP_CACHE, as bench_fs
            command.args(["--foreground", "--nocache", "--nopassthrough"]);
            if self.suite == Suite::Classic {
                command.arg("--direct-io");
            }
            if !self.backing_direct {
                command.arg("--backing-buffered");
            }
            if let Some(max_write) = self.max_write {
                command.arg(format!("--max-write={max_write}"));
            }
            if !transport.uses_ring() {
                // bench_fs's readers on /dev/fuse: n_threads, each on its own cloned fd
                command.arg(format!("--num-threads={}", self.n_threads));
                if self.n_threads > 1 {
                    command.arg("--clone-fd");
                }
                if transport == Transport::LibfuseDevNosplice {
                    command.arg("--nosplice");
                }
                command.arg(backing_dir).arg(mount_path);
                command.env("FUSE_INIT_STATUS", "1");
                return Ok(command);
            }
            command.args(["-o", "io_uring"]);
            match transport {
                Transport::LibfuseBufpool => {
                    command.args(["-o", "io_uring_bufpool"]);
                }
                Transport::LibfuseZc => {
                    command.args(["-o", "io_uring_zero_copy"]);
                }
                _ => {}
            }
            // The depth of bench_fs and of libfuse master's default. It goes last: the
            // zero-copy draft stores its boolean options as ints into adjacent bool fields,
            // and io_uring_bufpool or io_uring_zero_copy given after it would zero the depth
            command.args(["-o", "io_uring_q_depth=8"]);
            command.arg(backing_dir).arg(mount_path);
            command.env("FUSE_INIT_STATUS", "1");
            return Ok(command);
        }
        let n_threads = self.n_threads.to_string();
        command.args([mount_path, "--n-threads", &n_threads]);
        if transport.is_async() {
            let backing_dir = self
                .backing_dir
                .context("the async transports need --backing-dir")?;
            command.arg("--zero-copy").arg("--backing").arg(backing_dir);
            if transport == Transport::AsyncBounce {
                command.args(["--reply-data", "--bounce-writes"]);
            }
            // O_DIRECT opens get FOPEN_DIRECT_IO with parallel direct writes, as bench_fs
            // --cached gives them
            if self.suite == Suite::Plan {
                command.arg("--direct-io");
            }
            if let Some(max_write) = self.max_write {
                command.arg(format!("--max-write={max_write}"));
            }
            command.env("RUST_LOG", "warn,fuser::session=debug");
            return Ok(command);
        }
        match transport {
            Transport::Dev if self.n_threads > 1 => {
                command.arg("--clone-fd");
            }
            Transport::Dev => {}
            Transport::UringEntry => {
                command.args(["--io-uring", "--no-io-uring-bufpool"]);
            }
            Transport::UringReg => {
                command.args(["--io-uring", "--io-uring-register-bufpool"]);
            }
            Transport::UringZc => {
                command.args(["--io-uring", "--io-uring-zero-copy"]);
            }
            Transport::UringZcAdaptive => {
                command.args([
                    "--io-uring",
                    "--io-uring-zero-copy",
                    "--io-uring-zero-copy-adaptive",
                ]);
            }
            _ => {
                command.arg("--io-uring");
            }
        }
        if self.reply_data {
            command.arg("--reply-data");
        }
        if self.suite == Suite::Plan {
            command.arg("--cached");
        }
        if let Some(backing_dir) = self.backing_dir {
            command.arg("--backing").arg(backing_dir.join(DATA_FILE));
            if self.backing_direct {
                command.arg("--backing-direct");
            }
        }
        if let Some(max_write) = self.max_write {
            command.arg(format!("--max-write={max_write}"));
        }
        // The session logs its io_uring mode once, at debug
        command.env("RUST_LOG", "warn,fuser::session=debug");
        Ok(command)
    }
}

/// A mounted filesystem under test.
struct Mount {
    transport: Transport,
    dir: CanonicalTempDir,
    guard: MountGuard,
    pid: u32,
    log: NamedTempFile,
}

impl Mount {
    fn path_str(&self) -> anyhow::Result<&str> {
        self.dir.path().to_str().context("Mount path is not UTF-8")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.log.path()).unwrap_or_default()
    }

    /// Fails if the filesystem is not on the transport its column names.
    fn check_transport(&self) -> anyhow::Result<()> {
        let log = self.log();
        match self.transport {
            Transport::Dev => Ok(()),
            Transport::Uring
            | Transport::UringEntry
            | Transport::UringReg
            | Transport::UringZc
            | Transport::UringZcAdaptive
            | Transport::AsyncZc
            | Transport::AsyncBounce
                if log.contains(FALLBACK) =>
            {
                bail!("bench_fs fell back to /dev/fuse:\n{log}")
            }
            Transport::Uring
            | Transport::UringEntry
            | Transport::UringReg
            | Transport::UringZc
            | Transport::UringZcAdaptive
            | Transport::AsyncZc
            | Transport::AsyncBounce => {
                let expected = match self.transport {
                    Transport::UringZc
                    | Transport::UringZcAdaptive
                    | Transport::AsyncZc
                    | Transport::AsyncBounce => "ZeroCopy",
                    Transport::Uring | Transport::UringReg if kernel_has_bufpool()? => "Bufpool",
                    _ => "PerEntry",
                };
                match logged_mode(&log) {
                    Some(mode) if mode == expected => {}
                    mode => bail!("bench_fs runs in mode {mode:?}, not {expected}:\n{log}"),
                }
                let registered = log.contains("registered: true");
                let wanted = self.transport == Transport::UringReg && expected == "Bufpool";
                if registered != wanted {
                    bail!("bench_fs has registered pools {registered}, not {wanted}:\n{log}");
                }
                Ok(())
            }
            // The draft prints no INIT status; its rings show as io_uring descriptors with
            // the zero-copy slots registered
            Transport::LibfuseZc => match registered_buffers(self.pid)? {
                0 => bail!("the libfuse zero-copy draft registered no buffers:\n{log}"),
                _ => Ok(()),
            },
            Transport::LibfuseDev | Transport::LibfuseDevNosplice
                if log.contains("io_uring=on") =>
            {
                bail!("passthrough_hp is on io_uring:\n{log}")
            }
            Transport::LibfuseDev | Transport::LibfuseDevNosplice => Ok(()),
            _ if !log.contains("io_uring=on") => {
                bail!("passthrough_hp is not on io_uring:\n{log}")
            }
            Transport::LibfuseBufpool if log.contains("io_uring_bufpool=off") => {
                bail!("passthrough_hp runs without buffer pools:\n{log}")
            }
            _ => Ok(()),
        }
    }
}

/// Buffers registered on the io_uring instances of process `pid`, the sum of the `UserBufs`
/// lines of their fdinfo.
fn registered_buffers(pid: u32) -> anyhow::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(format!("/proc/{pid}/fdinfo"))? {
        let Ok(info) = std::fs::read_to_string(entry?.path()) else {
            continue;
        };
        total += info
            .lines()
            .find_map(|line| line.strip_prefix("UserBufs:"))
            .and_then(|n| n.trim().parse::<u64>().ok())
            .unwrap_or(0);
    }
    Ok(total)
}

/// One column: a transport, served by `--alt-bench-fs` when `alt`.
#[derive(Clone, Copy)]
struct Arm {
    transport: Transport,
    alt: bool,
}

impl Arm {
    fn name(self) -> &'static str {
        if self.alt {
            // A handful per process, alive until it exits
            String::leak(format!("{} (B)", self.transport.name()))
        } else {
            self.transport.name()
        }
    }
}

async fn mount(servers: &Servers<'_>, arm: Arm) -> anyhow::Result<Mount> {
    let transport = arm.transport;
    let dir = CanonicalTempDir::new()?;
    let log = NamedTempFile::new().context("Failed to create log file")?;
    let mount_path = dir.path().to_str().context("Mount path is not UTF-8")?;
    let mut command = servers.command(arm, mount_path)?;
    let child = command
        .env(Fusermount::ENV_VAR, Fusermount::False.as_path())
        .stdout(Stdio::from(log.reopen()?))
        .stderr(Stdio::from(log.reopen()?))
        .kill_on_drop(true)
        .spawn()
        .with_context(|| {
            let program = command.as_std().get_program().to_string_lossy();
            format!("Failed to start {program}")
        })?;
    let pid = child.id().context("filesystem exited at once")?;
    let guard = MountGuard::new(child, mount_path);
    let mount = Mount {
        transport,
        dir,
        guard,
        pid,
        log,
    };
    let ready = async {
        wait_for_fuse_mount(mount.dir.path()).await?;
        // The mount is visible before the session has answered INIT, which is where it
        // settles on the transport; the first request cannot complete until then, so after it
        // the transport is in the log
        tokio::fs::metadata(mount.dir.path().join(DATA_FILE))
            .await
            .context("Failed to stat the data file")?;
        mount.check_transport()
    };
    ready
        .await
        .with_context(|| format!("{} log:\n{}", arm.name(), mount.log()))?;
    Ok(mount)
}

pub(crate) async fn run_transport_bench(args: TransportBenchArgs) -> anyhow::Result<()> {
    let TransportBenchArgs {
        reps,
        mut transports,
        suite,
        n_threads,
        reply_data,
        backing_dir,
        libfuse_build,
        libfuse_zc_build,
        backing_cache,
        backing_direct,
        time_based,
        workloads: workload_filter,
        max_write,
        raw,
        host_load,
        client_cpus,
        server_cpus,
        around,
        alt_bench_fs,
        mut alt_transports,
    } = args;
    if let Some(libfuse) = alt_transports.iter().find(|t| t.is_libfuse()) {
        bail!(
            "--alt-transports takes bench_fs transports, not {}",
            libfuse.name()
        );
    }
    let any_ring = transports
        .iter()
        .chain(&alt_transports)
        .any(|t| t.uses_ring());
    if any_ring && !uring_enabled().await {
        eprintln!("note: {ENABLE_URING} is not Y, skipping the io_uring transports");
        transports.retain(|transport| !transport.uses_ring());
        alt_transports.retain(|transport| !transport.uses_ring());
    }
    if transports.is_empty() {
        bail!("No transport to measure");
    }
    if let Some(dir) = &backing_dir {
        let len = std::fs::metadata(dir.join(DATA_FILE))
            .with_context(|| format!("No {DATA_FILE} in {}", dir.display()))?
            .len();
        if len < SPAN {
            bail!(
                "{DATA_FILE} in {} has {len} bytes, at least {SPAN} needed",
                dir.display()
            );
        }
    }

    let bench_fs = cargo_build_example_release("bench_fs", &[Feature::IoUring]).await?;
    let async_zc_passthrough = if transports.iter().any(|t| t.is_async()) {
        let features = [Feature::IoUring, Feature::Tokio];
        Some(cargo_build_example_release("async_zc_passthrough", &features).await?)
    } else {
        None
    };

    // Pinning this process also pins what it spawns, so without their own CPUs the filesystems
    // are given the mask the process started with
    let server_cpus = match (&client_cpus, server_cpus) {
        (Some(_), None) => Some(current_affinity().await?),
        (_, server_cpus) => server_cpus,
    };
    match &client_cpus {
        Some(cpus) => {
            let pid = std::process::id().to_string();
            command_output(["taskset", "-a", "-c", "-p", cpus, &pid]).await?;
        }
        None => eprintln!(
            "note: unpinned; on multi-socket hosts the scheduler spreads client and \
             filesystem over the nodes, which makes the numbers noisy and can reverse the \
             ordering. Pin both, e.g. --client-cpus 8-15 --server-cpus 16-31 on one node"
        ),
    }
    let servers = Servers {
        bench_fs: &bench_fs,
        alt_bench_fs: alt_bench_fs.as_deref(),
        async_zc_passthrough,
        passthrough_hp: libfuse_build.join("example/passthrough_hp"),
        passthrough_hp_zc: libfuse_zc_build.join("example/passthrough_hp"),
        backing_direct,
        cpus: server_cpus.as_deref(),
        n_threads,
        reply_data,
        suite,
        backing_dir: backing_dir.as_deref(),
        max_write,
    };

    let arms: Vec<Arm> = transports
        .iter()
        .map(|&transport| Arm {
            transport,
            alt: false,
        })
        .chain(alt_transports.iter().map(|&transport| Arm {
            transport,
            alt: true,
        }))
        .collect();
    let mut mounts = Vec::new();
    for &arm in &arms {
        eprintln!("mounting {}", arm.name());
        mounts.push(mount(&servers, arm).await?);
    }
    let mut workloads = match suite {
        Suite::Classic => classic_workloads(),
        Suite::Plan => plan_workloads(),
        Suite::Meta => meta_workloads(),
        Suite::Crossover => crossover_workloads(),
    };
    if !workload_filter.is_empty() {
        workloads.retain(|w| {
            workload_filter
                .iter()
                .any(|f| w.name().contains(f.as_str()))
        });
        if workloads.is_empty() {
            bail!("No workload matches {workload_filter:?}");
        }
    }
    if backing_cache == BackingCache::Warm {
        let dir = backing_dir
            .as_deref()
            .context("--backing-cache warm needs --backing-dir")?;
        warm(&dir.join(DATA_FILE))?;
    }
    let targets: Vec<Target> = mounts
        .iter()
        .map(|mount| Target {
            data: mount.dir.path().join(DATA_FILE),
            pid: mount.pid,
        })
        .collect();
    let names: Vec<&'static str> = arms.iter().map(|arm| arm.name()).collect();
    let mut runs = {
        let workloads = workloads.clone();
        let names = names.clone();
        tokio::task::spawn_blocking(move || {
            let setup = FioSetup {
                cache: backing_cache,
                time_based,
            };
            run_interleaved(&targets, &workloads, &names, reps, setup, around.as_deref())
        })
        .await
        .context("workload thread panicked")??
    };

    for mount in mounts {
        // A fallback after the first request would have changed the numbers too
        mount.check_transport()?;
        let path = mount.path_str()?.to_owned();
        kill_and_unmount(mount.guard.disarm(), Unmount::Manual, &path).await?;
    }

    if let Some(path) = &host_load {
        let samples = read_host_samples(path)?;
        for run in &mut runs {
            run.host = host_load_during(&samples, run.start_ms, run.end_ms);
        }
    }
    if let Some(path) = &raw {
        write_raw(path, &runs, &workloads, &names)?;
    }
    println!("{}", report(&runs, &workloads, &names, reps)?);
    Ok(())
}

#[derive(Clone, Copy)]
enum Table {
    Rate,
    Cpu,
    Rss,
    Anon,
}

/// The rate, server CPU and server RSS tables and the load of each repetition.
fn report(
    runs: &[Run],
    workloads: &[Workload],
    names: &[&str],
    reps: u32,
) -> anyhow::Result<String> {
    let cell = |w: usize, t: usize, table: Table| -> String {
        let values: Vec<f64> = runs
            .iter()
            .filter(|run| run.workload == w && run.transport == t)
            .map(|run| match table {
                Table::Rate => run.rate,
                Table::Cpu => run.cpu_cost,
                Table::Rss => run.server_rss.total_kb as f64 / 1024.0,
                Table::Anon => run.server_rss.anon_kb as f64 / 1024.0,
            })
            .collect();
        let unit = workloads[w].unit();
        match table {
            Table::Rate => Stats::of(values).cell(0, unit.label()),
            Table::Cpu => Stats::of(values).cell(unit.cost_decimals(), unit.cost_label()),
            Table::Rss | Table::Anon => Stats::of(values).cell(1, "MiB"),
        }
    };
    let mut out = String::new();
    for (title, table) in [
        ("rate", Table::Rate),
        ("server CPU", Table::Cpu),
        ("server RSS after", Table::Rss),
        ("server anon RSS after", Table::Anon),
    ] {
        write!(out, "\n{:<NAME_WIDTH$}", format!("workload ({title})"))?;
        for name in names {
            write!(out, "{GUTTER}{name:>CELL_WIDTH$}")?;
        }
        for (w, workload) in workloads.iter().enumerate() {
            write!(out, "\n{:<NAME_WIDTH$}", workload.name())?;
            for t in 0..names.len() {
                write!(out, "{GUTTER}{:>CELL_WIDTH$}", cell(w, t, table))?;
            }
        }
        writeln!(out, "\nmedian (min-max) of {reps} runs")?;
    }

    writeln!(
        out,
        "\nload per repetition, mean (max) over its runs: guest busy % and steal % of all \
         vCPUs during each run, guest load1 at each run's start; host busy % of all CPUs and \
         'other', host busy minus this VM's container"
    )?;
    writeln!(
        out,
        "{:>4}{GUTTER}{:>8}{GUTTER}{:>14}{GUTTER}{:>14}{GUTTER}{:>12}{GUTTER}{:>12}{GUTTER}{:>14}{GUTTER}{:>14}",
        "rep",
        "seconds",
        "guest busy",
        "guest steal",
        "guest load1",
        "host load1",
        "host busy",
        "host other"
    )?;
    for rep in 0..reps {
        let rep_runs: Vec<&Run> = runs.iter().filter(|run| run.rep == rep).collect();
        let seconds = match (rep_runs.first(), rep_runs.last()) {
            (Some(first), Some(last)) => (last.end_ms - first.start_ms) as f64 / 1e3,
            _ => continue,
        };
        let mean_max = |values: Vec<f64>| -> String {
            if values.is_empty() {
                return "-".to_owned();
            }
            let mean = values.iter().sum::<f64>() / values.len() as f64;
            let max = values.iter().copied().fold(f64::MIN, f64::max);
            format!("{mean:.1} ({max:.1})")
        };
        let host = |field: fn(&HostLoad) -> f64| -> String {
            mean_max(
                rep_runs
                    .iter()
                    .filter_map(|run| run.host.as_ref().map(field))
                    .collect(),
            )
        };
        writeln!(
            out,
            "{:>4}{GUTTER}{seconds:>8.0}{GUTTER}{:>14}{GUTTER}{:>14}{GUTTER}{:>12}{GUTTER}{:>12}{GUTTER}{:>14}{GUTTER}{:>14}",
            rep + 1,
            mean_max(rep_runs.iter().map(|run| run.guest_busy).collect()),
            mean_max(rep_runs.iter().map(|run| run.guest_steal).collect()),
            mean_max(rep_runs.iter().map(|run| run.guest_load1).collect()),
            host(|load| load.load1),
            host(|load| load.busy),
            host(|load| load.other),
        )?;
    }
    Ok(out)
}

fn write_raw(
    path: &Path,
    runs: &[Run],
    workloads: &[Workload],
    names: &[&str],
) -> anyhow::Result<()> {
    let mut out = String::from(
        "rep\tworkload\ttransport\trate\tunit\tserver_cpu\tcpu_unit\tstart_unix_ms\tend_unix_ms\t\
         guest_load1\tguest_busy_pct\tguest_steal_pct\thost_load1\thost_busy_pct\thost_other_pct\t\
         server_rss_kb\tserver_anon_kb\tserver_cpu_live\n",
    );
    for run in runs {
        let workload = &workloads[run.workload];
        let host = match run.host {
            Some(host) => format!("{:.2}\t{:.1}\t{:.1}", host.load1, host.busy, host.other),
            None => "\t\t".to_owned(),
        };
        writeln!(
            out,
            "{}\t{}\t{}\t{:.1}\t{}\t{:.4}\t{}\t{}\t{}\t{:.2}\t{:.1}\t{:.2}\t{host}\t{}\t{}\t{:.4}",
            run.rep + 1,
            workload.name(),
            names[run.transport],
            run.rate,
            workload.unit().label(),
            run.cpu_cost,
            workload.unit().cost_label(),
            run.start_ms,
            run.end_ms,
            run.guest_load1,
            run.guest_busy,
            run.guest_steal,
            run.server_rss.total_kb,
            run.server_rss.anon_kb,
            run.cpu_cost_live,
        )?;
    }
    File::create(path)
        .and_then(|mut file| file.write_all(out.as_bytes()))
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// The CPU list this process may run on, in `taskset -c` syntax.
async fn current_affinity() -> anyhow::Result<String> {
    let pid = std::process::id().to_string();
    let output = command_output(["taskset", "-c", "-p", &pid]).await?;
    // "pid 123's current affinity list: 0-447"
    let (_, cpus) = output
        .trim()
        .rsplit_once(": ")
        .context("Unexpected taskset output")?;
    Ok(cpus.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fio_terse_read_and_write_sides() {
        let mut fields = vec!["0"; 130];
        fields[0] = "3";
        fields[5] = "1048576";
        fields[8] = "512";
        fields[46] = "2048";
        fields[49] = "4";
        let line = fields.join(";");
        assert_eq!(parse_fio_terse(&line, false).unwrap(), (1_048_576, 512));
        assert_eq!(parse_fio_terse(&line, true).unwrap(), (2048, 4));
        fields[46] = "0";
        assert!(parse_fio_terse(&fields.join(";"), true).is_err());
    }

    #[test]
    fn host_load_is_the_mean_inside_a_run_or_the_nearest_sample() {
        let load = |busy| HostLoad {
            load1: 1.0,
            busy,
            other: busy / 2.0,
        };
        let samples = [
            (1_000, load(10.0)),
            (2_000, load(30.0)),
            (9_000, load(50.0)),
        ];
        let inside = host_load_during(&samples, 500, 2_500).unwrap();
        assert_eq!(inside.busy, 20.0);
        let nearest = host_load_during(&samples, 8_700, 8_800).unwrap();
        assert_eq!(nearest.busy, 50.0);
        assert!(host_load_during(&samples, 20_000, 20_100).is_none());
    }

    #[test]
    fn williams_orders_are_balanced() {
        for n in 1..=8 {
            let rows = williams_orders(n);
            assert_eq!(rows.len(), if n % 2 == 1 { 2 * n } else { n }, "n={n}");
            for row in &rows {
                let mut sorted = row.clone();
                sorted.sort_unstable();
                assert_eq!(sorted, (0..n).collect::<Vec<_>>(), "n={n}: {row:?}");
            }
            // Every target in every position equally often, and every ordered pair of
            // neighbours equally often
            for pos in 0..n {
                for t in 0..n {
                    let k = rows.iter().filter(|row| row[pos] == t).count();
                    assert_eq!(k, rows.len() / n, "n={n} pos={pos} t={t}");
                }
            }
            let per_pair = if n % 2 == 1 { 2 } else { 1 };
            for a in 0..n {
                for b in (0..n).filter(|&b| b != a) {
                    let k = rows
                        .iter()
                        .filter(|row| row.windows(2).any(|w| w == [a, b]))
                        .count();
                    assert_eq!(k, per_pair, "n={n}: {a} before {b}");
                }
            }
        }
    }

    /// What the runs see: for every workload, over one pass of the square's rows, each target
    /// is in each position equally often, for any number of workloads, including multiples of
    /// the row count (where indexing by rep * workloads + w gave a workload one fixed order)
    #[test]
    fn every_workload_rotates_its_target_order() {
        for n in 1..=7 {
            let orders = williams_orders(n);
            let rows = orders.len() as u32;
            for workloads in [1, 2, 3, 4, 6, 9, 12, 18, 29] {
                for w in 0..workloads {
                    let mut seen = vec![vec![0u32; n]; n];
                    for rep in 0..rows {
                        for (pos, &t) in run_order(&orders, rep, w).iter().enumerate() {
                            seen[pos][t] += 1;
                        }
                    }
                    let even = rows / n as u32;
                    assert!(
                        seen.iter().flatten().all(|&k| k == even),
                        "n={n} workloads={workloads} w={w}: {seen:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn stats_median_of_even_and_odd_counts() {
        let odd = Stats::of(vec![3.0, 1.0, 2.0]);
        assert_eq!((odd.median, odd.min, odd.max), (2.0, 1.0, 3.0));
        let even = Stats::of(vec![4.0, 1.0, 2.0, 3.0]);
        assert_eq!(even.median, 2.5);
    }
}
