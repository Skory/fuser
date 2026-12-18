use std::path::PathBuf;

use fuser::Config;
use fuser::MountOption;
use fuser::SessionACL;

#[derive(clap::Parser)]
pub struct CommonArgs {
    pub mount_point: PathBuf,

    /// Automatically unmount on process exit
    #[clap(long)]
    pub auto_unmount: bool,

    /// Allow root user to access filesystem
    #[clap(long)]
    pub allow_root: bool,

    /// Number of threads to use
    #[clap(long, default_value_t = 1)]
    pub n_threads: usize,

    /// Use `FUSE_DEV_IOC_CLONE` to give each worker thread its own fd.
    /// This enables more efficient request processing
    /// when multiple threads are used. Requires Linux 4.5+.
    #[clap(long)]
    pub clone_fd: bool,

    /// Serve requests over FUSE-over-io_uring (needs the io-uring feature and enable_uring=Y).
    #[clap(long)]
    pub io_uring: bool,

    /// Ring entries per kernel queue when `--io-uring` is set
    #[clap(long, default_value_t = 8)]
    pub io_uring_queue_depth: u32,

    /// Give every ring entry its own payload buffer even when the kernel offers buffer
    /// pools (Linux 7.3)
    #[clap(long)]
    pub no_io_uring_bufpool: bool,

    /// Payload buffers per queue pool; one per entry if unset
    #[clap(long)]
    pub io_uring_bufpool_buffers: Option<u32>,

    /// Register the buffer pools as io_uring fixed buffers (pins them; RLIMIT_MEMLOCK)
    #[clap(long)]
    pub io_uring_register_bufpool: bool,
    /// Ask for zero-copy queues (Linux 7.3, CAP_SYS_ADMIN; buffer pools otherwise)
    #[clap(long)]
    pub io_uring_zero_copy: bool,
    /// With zero-copy queues, move each zero-copied request's pages through a pipe where a
    /// fixed operation on the file would wait in an io_uring worker
    #[clap(long)]
    pub io_uring_zero_copy_adaptive: bool,
    /// Milliseconds a ring waits idle before it releases its payload buffers' pages; 0 never
    /// releases them. The session's default if unset
    #[clap(long)]
    pub io_uring_idle_release_ms: Option<u64>,
    /// Extra mount option passed through verbatim, e.g. `-o noatime`
    #[clap(short = 'o', long = "option")]
    pub options: Vec<String>,
}

impl CommonArgs {
    pub fn config(&self) -> Config {
        let mut config = Config::default();
        if self.auto_unmount {
            config.mount_options.push(MountOption::AutoUnmount);
        }
        if self.allow_root {
            config.acl = SessionACL::RootAndOwner;
        }
        if config.mount_options.contains(&MountOption::AutoUnmount)
            && config.acl != SessionACL::RootAndOwner
        {
            config.acl = SessionACL::All;
        }
        config.n_threads = Some(self.n_threads);
        config.clone_fd = self.clone_fd;
        config.io_uring = self.io_uring;
        config.io_uring_queue_depth = self.io_uring_queue_depth;
        config.io_uring_bufpool = !self.no_io_uring_bufpool;
        config.io_uring_bufpool_buffers = self.io_uring_bufpool_buffers;
        config.io_uring_register_bufpool = self.io_uring_register_bufpool;
        config.io_uring_zero_copy = self.io_uring_zero_copy;
        config.io_uring_zero_copy_adaptive = self.io_uring_zero_copy_adaptive;
        if let Some(ms) = self.io_uring_idle_release_ms {
            config.io_uring_idle_release = (ms > 0).then(|| std::time::Duration::from_millis(ms));
        }
        config
            .mount_options
            .extend(self.options.iter().cloned().map(MountOption::CUSTOM));
        config
    }
}
