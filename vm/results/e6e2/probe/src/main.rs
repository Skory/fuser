//! User-space cost probes for comparing guest kernels: the same work, timed per operation.
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Instant;

trait Op { fn run(&self, x: u64) -> u64; }
struct A(u64);
struct B(u64);
impl Op for A { fn run(&self, x: u64) -> u64 { x.wrapping_mul(self.0) ^ 7 } }
impl Op for B { fn run(&self, x: u64) -> u64 { x.wrapping_add(self.0) ^ 3 } }

fn time(name: &str, n: u64, mut f: impl FnMut(u64)) {
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        for i in 0..n { f(i) }
        best = best.min(t.elapsed().as_nanos() as f64 / n as f64);
    }
    println!("{name:28} {best:7.2} ns");
}

fn main() {
    let n = 5_000_000u64;
    let m = Mutex::new([0u64; 8]);
    let arc = Arc::new(5u64);
    let ops: Vec<Box<dyn Op>> = vec![Box::new(A(3)), Box::new(B(5))];
    let src = vec![1u8; 4096];
    let mut dst = vec![0u8; 4096];
    let mut acc = 1u64;
    time("alu chain x100", n / 10, |i| { for _ in 0..100 { acc = acc.wrapping_mul(6364136223846793005).wrapping_add(i) } std::hint::black_box(acc); });
    time("lock pair", n, |i| { m.lock()[0] += i; std::hint::black_box(&m); });
    time("Arc clone+drop", n, |_| { std::hint::black_box(Arc::clone(&arc)); });
    time("dyn call (alternating)", n, |i| { acc = ops[(i & 1) as usize].run(acc); std::hint::black_box(acc); });
    time("4 KiB copy", n / 10, |i| { dst.copy_from_slice(&src); dst[0] = i as u8; std::hint::black_box(&dst); });
    time("thread::current", n, |_| { std::hint::black_box(std::thread::current().id()); });
    time("getppid syscall", n / 10, |_| { std::hint::black_box(unsafe { libc_getppid() }); });
}
extern "C" { #[link_name = "getppid"] fn libc_getppid() -> i32; }
