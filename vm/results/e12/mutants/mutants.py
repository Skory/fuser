#!/usr/bin/env python3
"""Applies one E12 mutant, by name, to the tree in the current directory; prints what it did."""
import sys

MUTANTS = {
    # Ring::wake_task
    "eventfd-never": ("src/uring/ring.rs",
        "if first && self.ring_thread.get() != Some(&thread::current().id()) {",
        "if false {"),
    "eventfd-every-wake": ("src/uring/ring.rs",
        "if first && self.ring_thread.get() != Some(&thread::current().id()) {",
        "if self.ring_thread.get() != Some(&thread::current().id()) {"),
    "eventfd-on-ring-thread": ("src/uring/ring.rs",
        "if first && self.ring_thread.get() != Some(&thread::current().id()) {",
        "if first {"),
    # Ring::serve_passes
    "no-run-woken": ("src/uring/ring.rs",
        "            tasks::run_woken(self);\n", ""),
    "wait-while-woken": ("src/uring/ring.rs",
        "let woken = !self.woken.lock().is_empty();", "let woken = false;"),
    # tasks.rs
    "no-dedup": ("src/uring/tasks.rs",
        "        if self.queued.swap(true, Ordering::AcqRel) {\n            return;\n        }\n",
        "        self.queued.store(true, Ordering::Release);\n"),
    "no-clear-before-poll": ("src/uring/tasks.rs",
        "        entry.wake.queued.store(false, Ordering::Release);\n", ""),
    "spawn-not-queued": ("src/uring/tasks.rs",
        "        waker.wake_by_ref();\n", ""),
    "pending-dropped": ("src/uring/tasks.rs",
        "                    tasks.tasks.insert(id, entry);\n", ""),
    "no-catch-unwind": ("src/uring/tasks.rs",
        "match catch_unwind(AssertUnwindSafe(|| entry.task.as_mut().poll(&mut cx))) {",
        "match Ok::<_, ()>(entry.task.as_mut().poll(&mut cx)) {"),
    "no-evict-on-stop": ("src/uring/tasks.rs",
        "    fn drop(&mut self) {\n        evict_all();\n", "    fn drop(&mut self) {\n"),
    # asynchronous.rs executor
    "never-ring": ("src/asynchronous.rs",
        "if self.resume == Resume::RingThread {", "if self.resume == Resume::RingThread && false {"),
    "fallback-dropped": ("src/asynchronous.rs",
        "                        on_ring.evict();\n", "                        drop(on_ring);\n"),
    "finish-no-evict": ("src/asynchronous.rs",
        "            #[cfg(all(feature = \"io-uring\", target_os = \"linux\"))]\n            crate::uring::tasks::evict_all();\n", ""),
    "no-alive-check": ("src/asynchronous.rs",
        "if !self.alive.load(Ordering::Acquire) {", "if false {"),
}

name = sys.argv[1]
path, old, new = MUTANTS[name]
text = open(path).read()
assert text.count(old) == 1, f"{name}: {text.count(old)} matches in {path}"
open(path, "w").write(text.replace(old, new))
print(f"{name}: {path}")
