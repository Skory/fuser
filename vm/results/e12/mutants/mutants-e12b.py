#!/usr/bin/env python3
"""Applies one E12b mutant, by name, to the tree in the current directory."""
import sys

MUTANTS = {
    "default-ring-thread": ("src/asynchronous.rs",
        "    #[default]\n    Runtime,\n    /// On the ring thread that read its request, for a session over io_uring. A method whose\n    /// request came over `/dev/fuse` goes on on the runtime\n    RingThread,",
        "    Runtime,\n    /// On the ring thread that read its request, for a session over io_uring. A method whose\n    /// request came over `/dev/fuse` goes on on the runtime\n    #[default]\n    RingThread,"),
    "evict-before-exited": ("src/uring/ring.rs",
        "        let _serving = tasks::Serving::new(self);\n        let outcome = self.serve_passes(io, handler);\n",
        "        let serving = tasks::Serving::new(self);\n        let outcome = self.serve_passes(io, handler);\n        drop(serving);\n"),
    "panicked-task-kept": ("src/uring/tasks.rs",
        "            Err(_) => {\n                let _ = catch_unwind(AssertUnwindSafe(|| drop(entry)));\n            }",
        "            Err(_) => TASKS.with(|tasks| {\n                if let Some(tasks) = tasks.borrow_mut().as_mut() {\n                    tasks.tasks.insert(id, entry);\n                }\n            }),"),
}

path, old, new = MUTANTS[sys.argv[1]]
text = open(path).read()
assert text.count(old) == 1, f"{sys.argv[1]}: {text.count(old)} matches"
open(path, "w").write(text.replace(old, new))
print(f"{sys.argv[1]}: {path}")
